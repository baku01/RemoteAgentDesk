//! The controller side: connects to a host by ID (see `net`), waits for its user to accept,
//! then multiplexes tool calls (request/response by id) and the interactive terminal over one
//! QUIC stream.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Result};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};

use crate::identity;
use crate::net::{Node, PathKind, Progress};
use crate::protocol::{read_frame, write_frame, Access, HostInfo, Message, Op, PROTOCOL_VERSION};
use crate::pty::{PTY_CHUNK, PTY_WINDOW};
use crate::tools::{Outcome, Reply};

/// Progress while connecting, for the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum ConnectStatus {
    Searching,
    Found {
        lan: bool,
    },
    Connecting(SocketAddr),
    /// The host shows the approval dialog with the same `code`.
    WaitingForApproval {
        code: String,
    },
}

/// What the host sends outside of request/response.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    PtyOutput(TerminalBytes),
    ScreenRevoked,
    PtyExit(Option<u32>),
    Closed(String),
}

/// Keeps the frame charged until the last consumer (including the UI queue) drops it.
#[derive(Debug, Clone)]
pub struct TerminalBytes {
    data: Vec<u8>,
    credits: Vec<Arc<TerminalCredit>>,
}

impl From<Vec<u8>> for TerminalBytes {
    fn from(data: Vec<u8>) -> Self {
        let credits = Vec::new();
        Self { data, credits }
    }
}

impl TerminalBytes {
    /// Coalescing output must retain the permits of every contributing frame.
    pub fn append(&mut self, mut other: Self) {
        self.data.append(&mut other.data);
        self.credits.append(&mut other.credits);
    }
}

#[derive(Debug)]
struct TerminalCredit {
    credit: Option<mpsc::UnboundedSender<Message>>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for TerminalCredit {
    fn drop(&mut self) {
        if let Some(out) = &self.credit {
            let _ = out.send(Message::PtyConsumed);
        }
    }
}

impl std::ops::Deref for TerminalBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.data
    }
}

impl PartialEq for TerminalBytes {
    fn eq(&self, other: &Self) -> bool {
        self.data == other.data
    }
}

/// Finds the host by ID, connects directly and waits until its user decides. Dropping the
/// future cancels the request.
pub async fn connect(
    node: &Node,
    target_id: &str,
    on_status: impl Fn(ConnectStatus),
) -> Result<(RemoteSession, HostInfo, mpsc::Receiver<SessionEvent>)> {
    let connected = node
        .connect(target_id, |p| {
            on_status(match p {
                Progress::Searching => ConnectStatus::Searching,
                Progress::Found { lan } => ConnectStatus::Found { lan },
                Progress::Connecting(addr) => ConnectStatus::Connecting(addr),
            })
        })
        .await?;
    let code = identity::verification_code(&connected.host_key, &node.identity().public_key());
    let (mut wr, mut rd) = connected.conn.open_bi().await.map_err(|e| anyhow!("conexão perdida: {e}"))?;
    write_frame(
        &mut wr,
        &Message::Hello {
            version: PROTOCOL_VERSION,
            target_id: target_id.to_string(),
            client_name: identity::machine_name(),
            client_os: identity::os_name(),
            screen_revoked: true,
            pty_credit: true,
        },
    )
    .await?;

    let (host, cancel, screen_revoked, pty_credit) = loop {
        match read_frame(&mut rd).await? {
            Some(Message::Pending) => on_status(ConnectStatus::WaitingForApproval { code: code.clone() }),
            Some(Message::Accepted {
                host,
                cancel,
                screen_revoked,
                pty_credit,
            }) => {
                identity::known_hosts::remember(target_id, &connected.host_key);
                identity::known_addresses::remember(target_id, &connected.addresses);
                identity::recent_hosts::remember(&host.id, &host.name, &host.os);
                break (host, cancel, screen_revoked, pty_credit);
            }
            Some(Message::Rejected { reason }) => bail!("conexão recusada: {reason}"),
            Some(other) => bail!("resposta inesperada do host: {other:?}"),
            None => bail!("o host fechou a conexão"),
        }
    };

    let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
    // Leave room for revocation, shell exit and close even with a full terminal window.
    let (events_tx, events_rx) = mpsc::channel(PTY_WINDOW / PTY_CHUNK + 3);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
    let writer_conn = connected.conn.clone();
    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if write_frame(&mut wr, &msg).await.is_err() {
                writer_conn.close(0u32.into(), b"write failed");
                break;
            }
        }
    });
    let reader_pending = pending.clone();
    let reader_conn = connected.conn.clone();
    let screen = Arc::new(AtomicBool::new(host.screen));
    let reader_screen = screen.clone();
    let credit = pty_credit.then(|| out_tx.clone());
    tokio::spawn(async move {
        let budget = Arc::new(Semaphore::new(PTY_WINDOW / PTY_CHUNK));
        let reason = loop {
            let event = match read_frame(&mut rd).await {
                Ok(Some(Message::Response {
                    id,
                    ok,
                    output,
                    image,
                    version,
                    unchanged,
                })) => {
                    if let Some(tx) = reader_pending.lock().unwrap().as_mut().and_then(|p| p.remove(&id)) {
                        let _ = tx.send(Reply {
                            outcome: Outcome { ok, output, image },
                            version,
                            unchanged,
                        });
                    }
                    continue;
                }
                Ok(Some(Message::PtyOutput { data })) => {
                    if data.len() > PTY_CHUNK {
                        break "bloco de terminal grande demais".into();
                    }
                    // Only legacy hosts can exhaust the local window before a credit returns.
                    let permit = tokio::select! {
                        permit = budget.clone().acquire_owned() => permit.expect("budget stays open"),
                        _ = reader_conn.closed() => break "conexão encerrada".into(),
                    };
                    let guard = TerminalCredit {
                        credit: credit.clone(),
                        _permit: permit,
                    };
                    SessionEvent::PtyOutput(TerminalBytes {
                        data,
                        credits: vec![Arc::new(guard)],
                    })
                }
                Ok(Some(Message::ScreenRevoked)) if screen_revoked => {
                    reader_screen.store(false, Ordering::Relaxed);
                    SessionEvent::ScreenRevoked
                }
                Ok(Some(Message::PtyExit { code })) => SessionEvent::PtyExit(code),
                Ok(Some(Message::Closed { reason })) => break reason,
                Ok(Some(_)) => continue,
                Ok(None) => break "o computador remoto fechou a conexão".into(),
                Err(e) => break format!("conexão perdida: {e:#}"),
            };
            if let Err(mpsc::error::TrySendError::Full(event)) = events_tx.try_send(event) {
                tokio::select! {
                    _ = events_tx.send(event) => {}
                    _ = reader_conn.closed() => break "conexão encerrada".into(),
                }
            }
        };
        reader_screen.store(false, Ordering::Relaxed);
        // Calls still waiting fail instead of hanging (their senders drop here), and later
        // calls fail at once.
        reader_pending.lock().unwrap().take();
        writer.abort();
        reader_conn.close(0u32.into(), b"bye");
        let _ = events_tx.send(SessionEvent::Closed(reason)).await;
    });

    let session = RemoteSession {
        inner: Arc::new(Inner {
            out: out_tx,
            pending,
            cancel,
            screen,
            next_id: AtomicU64::new(1),
            path: connected.path,
            code,
            access: Mutex::new(Access::default()),
            conn: connected.conn,
            _endpoint: connected.endpoint,
        }),
    };
    Ok((session, host, events_rx))
}

/// Calls waiting for their response; `None` once the connection is closed.
type Pending = Arc<Mutex<Option<HashMap<u64, oneshot::Sender<Reply>>>>>;

struct PendingCall<'a> {
    pending: &'a Pending,
    cancel: Option<&'a mpsc::UnboundedSender<Message>>,
    id: u64,
}

impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        let removed = self.pending.lock().unwrap().as_mut().and_then(|p| p.remove(&self.id));
        if let (Some(_), Some(out)) = (removed, self.cancel) {
            let _ = out.send(Message::Cancel { id: self.id });
        }
    }
}

struct Inner {
    out: mpsc::UnboundedSender<Message>,
    pending: Pending,
    cancel: bool,
    screen: Arc<AtomicBool>,
    next_id: AtomicU64,
    path: PathKind,
    code: String,
    /// What Claude may do on the host; sent with every request and enforced there.
    access: Mutex<Access>,
    conn: quinn::Connection,
    /// Keeps the birthday-paradox socket's endpoint (if that is the path) alive.
    _endpoint: Option<quinn::Endpoint>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.conn.close(0u32.into(), b"bye");
    }
}

/// An accepted session. Cheap to clone; the connection closes when the last clone drops.
#[derive(Clone)]
pub struct RemoteSession {
    inner: Arc<Inner>,
}

impl RemoteSession {
    /// Ends the connection for all clones, including any running transfers.
    pub fn close(&self) {
        self.inner.screen.store(false, Ordering::Relaxed);
        self.inner.pending.lock().unwrap().take();
        self.inner.conn.close(0u32.into(), b"bye");
    }

    /// Current grant, including revocations not yet consumed by the window.
    pub fn screen_allowed(&self) -> bool {
        self.inner.screen.load(Ordering::Relaxed)
    }

    /// How the session's packets travel (LAN, IPv6, IPv4...).
    pub fn path(&self) -> PathKind {
        self.inner.path
    }

    /// The verification code both screens showed while connecting.
    pub fn code(&self) -> &str {
        &self.inner.code
    }

    /// The access mode for the next requests; takes effect from the next tool call.
    pub fn set_access(&self, access: Access) {
        *self.inner.access.lock().unwrap() = access;
    }

    pub fn access(&self) -> Access {
        *self.inner.access.lock().unwrap()
    }

    /// Runs `op` on the host, under the current access mode.
    pub async fn call(&self, op: Op) -> Result<Outcome> {
        Ok(self.call_with_version(op.unconditional()).await?.outcome)
    }

    /// The file viewer can request and validate a bodyless ReadRaw response.
    pub async fn call_with_version(&self, op: Op) -> Result<Reply> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        match self.inner.pending.lock().unwrap().as_mut() {
            Some(pending) => pending.insert(id, tx),
            None => bail!("a sessão foi encerrada"),
        };
        let _call = PendingCall {
            pending: &self.inner.pending,
            cancel: self.inner.cancel.then_some(&self.inner.out),
            id,
        };
        if self
            .inner
            .out
            .send(Message::Request {
                id,
                op,
                access: self.access(),
            })
            .is_err()
        {
            bail!("a sessão foi encerrada");
        }
        rx.await.map_err(|_| anyhow!("a sessão foi encerrada antes da resposta"))
    }

    /// A new stream on the session's connection, for one file transfer (see `transfer`).
    pub async fn open_stream(&self) -> Result<(quinn::SendStream, quinn::RecvStream)> {
        if self.inner.pending.lock().unwrap().is_none() {
            bail!("a sessão foi encerrada");
        }
        self.inner.conn.open_bi().await.map_err(|e| anyhow!("conexão perdida: {e}"))
    }

    pub fn pty_open(&self, cols: u16, rows: u16) {
        let _ = self.inner.out.send(Message::PtyOpen { cols, rows });
    }

    pub fn pty_input(&self, data: Vec<u8>) {
        let _ = self.inner.out.send(Message::PtyInput { data });
    }

    pub fn pty_resize(&self, cols: u16, rows: u16) {
        let _ = self.inner.out.send(Message::PtyResize { cols, rows });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unanswered_calls_to_capable_hosts_send_cancel() {
        for (supports, answered) in [(true, false), (false, false), (true, true)] {
            let (out, mut messages) = mpsc::unbounded_channel();
            let (tx, _rx) = oneshot::channel();
            let pending: Pending = Arc::new(Mutex::new(Some(HashMap::from([(5, tx)]))));
            let call = PendingCall {
                pending: &pending,
                cancel: supports.then_some(&out),
                id: 5,
            };
            if answered {
                pending.lock().unwrap().as_mut().unwrap().remove(&5);
            }
            drop(call);
            assert!(pending.lock().unwrap().as_ref().unwrap().is_empty());
            let expected = (supports && !answered).then_some(Message::Cancel { id: 5 });
            assert_eq!(messages.try_recv().ok(), expected);
        }
    }

    #[test]
    fn terminal_credit_waits_for_the_last_consumer() {
        let (out, mut messages) = mpsc::unbounded_channel();
        let budget = Arc::new(Semaphore::new(2));
        let frame = || TerminalBytes {
            data: vec![1; PTY_CHUNK],
            credits: vec![Arc::new(TerminalCredit {
                credit: Some(out.clone()),
                _permit: budget.clone().try_acquire_owned().unwrap(),
            })],
        };
        let mut bytes = frame();
        bytes.append(frame());
        let queued = bytes.clone();
        drop(bytes);
        assert!(messages.try_recv().is_err());
        assert_eq!(budget.available_permits(), 0);
        drop(queued);
        assert_eq!(budget.available_permits(), 2);
        assert_eq!(messages.try_recv().unwrap(), Message::PtyConsumed);
        assert_eq!(messages.try_recv().unwrap(), Message::PtyConsumed);
        assert!(messages.try_recv().is_err());
    }
}
