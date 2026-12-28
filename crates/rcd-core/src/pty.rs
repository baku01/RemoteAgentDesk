//! The interactive terminal on the host: the user's default shell in a pseudo-terminal
//! (ConPTY on Windows), streamed to the controller as `PtyOutput` messages.

use std::io::{Read, Write};
use std::path::Path;
use std::sync::{mpsc as std_mpsc, Arc, Mutex};

use anyhow::{Context as _, Result};
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use tokio::sync::mpsc::Sender;

use crate::protocol::Message;

pub(crate) const PTY_CHUNK: usize = 16 * 1024;
pub(crate) const PTY_WINDOW: usize = 256 * 1024;

type Master = Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>;

pub struct Pty {
    input: std_mpsc::Sender<Vec<u8>>,
    master: Master,
    killer: Box<dyn ChildKiller + Send + Sync>,
}

impl Pty {
    /// Starts the shell; its output and exit go to `out` until the `Pty` is dropped.
    pub fn spawn(cols: u16, rows: u16, cwd: &Path, out: Sender<Message>) -> Result<Self> {
        let pair = native_pty_system()
            .openpty(size(cols, rows))
            .context("cannot open a pseudo-terminal")?;
        let mut cmd = CommandBuilder::new_default_prog();
        cmd.cwd(cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        let mut child = pair.slave.spawn_command(cmd).context("cannot start the shell")?;
        drop(pair.slave);

        let reader = pair.master.try_clone_reader()?;
        let mut writer = pair.master.take_writer()?;
        let killer = child.clone_killer();

        let output = out.clone();
        let drain = std::thread::spawn(move || stream_output(reader, output));
        let master = Arc::new(Mutex::new(Some(pair.master)));
        let console = master.clone();
        std::thread::spawn(move || {
            let code = child.wait().ok().map(|s| s.exit_code());
            // Closing ConPTY lets the reader see EOF after its final bytes.
            let closed = console.lock().unwrap().take();
            drop(closed);
            let _ = drain.join();
            let _ = out.blocking_send(Message::PtyExit { code });
        });
        let (input, input_rx) = std_mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for data in input_rx {
                if writer.write_all(&data).and_then(|_| writer.flush()).is_err() {
                    break;
                }
            }
        });

        Ok(Self {
            input,
            master,
            killer,
        })
    }

    pub fn write(&self, data: Vec<u8>) {
        let _ = self.input.send(data);
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        if let Some(master) = self.master.lock().unwrap().as_ref() {
            let _ = master.resize(size(cols, rows));
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.killer.kill();
    }
}

fn stream_output(mut reader: impl Read, output: Sender<Message>) {
    let mut buf = [0u8; PTY_CHUNK];
    while let Ok(n @ 1..) = reader.read(&mut buf) {
        let data = buf[..n].to_vec();
        if output.blocking_send(Message::PtyOutput { data }).is_err() {
            break;
        }
    }
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows: rows.max(1),
        cols: cols.max(1),
        pixel_width: 0,
        pixel_height: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_writer_backpressures_the_reader_and_close_releases_it() {
        let slots = PTY_WINDOW / PTY_CHUNK;
        let (tx, rx) = tokio::sync::mpsc::channel(slots);
        let (started, full) = std_mpsc::channel();
        let producer = std::thread::spawn(move || {
            stream_output(std::io::repeat(0).take(PTY_WINDOW as u64), tx.clone());
            started.send(()).unwrap();
            stream_output(&[1u8][..], tx);
        });
        full.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(rx.len(), slots);
        assert!(!producer.is_finished());
        drop(rx);
        producer.join().unwrap();
    }
}
