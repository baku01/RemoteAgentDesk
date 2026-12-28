//! What the CLIs this app drives have in common: finding the program, starting it without a
//! console window, and JSON lines over its pipes. Each CLI decides its own arguments and which
//! variables it may inherit (see `cli`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::process::{ChildStderr, Command};
use tokio::sync::mpsc::UnboundedSender;

use crate::tools;

/// Of a CLI's stderr, kept for error messages.
const STDERR_TAIL: usize = 4096;
const WRITE_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 30 });

/// How to start a CLI: its program and the arguments that come before ours (`node cli.js`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Executable {
    pub program: PathBuf,
    pub prefix: Vec<OsString>,
}

impl Executable {
    fn plain(program: PathBuf) -> Self {
        Self {
            program,
            prefix: Vec::new(),
        }
    }

    /// For showing where it is.
    pub fn display(&self) -> String {
        match self.prefix.last() {
            Some(script) => PathBuf::from(script).display().to_string(),
            None => self.program.display().to_string(),
        }
    }

    /// Inherits this app's environment: the caller removes what the CLI must not see.
    pub fn command(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.args(&self.prefix);
        if let Some(path) = search_path() {
            c.env("PATH", path);
        }
        // The app has no console; without this the CLI would open a console window.
        #[cfg(windows)]
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        c
    }
}

/// A CLI to look for.
pub(super) struct Program {
    /// Its command (`claude`).
    pub name: &'static str,
    /// The variable with its path, for one in an unusual place.
    pub variable: &'static str,
    /// Where its installers put it, in the user's home.
    pub home: &'static [&'static str],
    /// Its npm package, and in it the native program and the script, for Windows' `.cmd` shim.
    pub package: &'static [&'static str],
    pub native: &'static [&'static str],
    pub script: &'static [&'static str],
    /// The last `locate` result, so the UI can show it without searching again.
    pub found: Mutex<Option<Executable>>,
}

impl Program {
    /// Where `locate` last found it, if it did.
    pub fn located(&self) -> Option<Executable> {
        self.found.lock().unwrap().clone()
    }

    /// Finds it: its variable, then the PATH of the user's login shell (an app opened from the
    /// Dock or Finder does not get it), then where its installers put it. Blocks (it may run
    /// the login shell once).
    fn locate(&self) -> Option<Executable> {
        let found = self.locate_uncached();
        (*self.found.lock().unwrap()).clone_from(&found);
        found
    }

    /// `locate`, off the async threads.
    pub async fn search(&'static self) -> Option<Executable> {
        tokio::task::spawn_blocking(move || self.locate()).await.ok().flatten()
    }

    fn locate_uncached(&self) -> Option<Executable> {
        // Read here, off the async threads, so starting the CLI later does not wait for it.
        let _ = tools::login_environment();
        if let Some(path) = std::env::var_os(self.variable).filter(|p| !p.is_empty()) {
            let path = PathBuf::from(path);
            return path.is_file().then(|| self.resolve(path));
        }
        let names = if cfg!(windows) {
            vec![format!("{}.exe", self.name), format!("{}.cmd", self.name)]
        } else {
            vec![self.name.to_string()]
        };
        if let Some(path) = search_path() {
            for dir in std::env::split_paths(&path) {
                for name in &names {
                    let candidate = dir.join(name);
                    if candidate.is_file() {
                        return Some(self.resolve(candidate));
                    }
                }
            }
        }
        let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
        let mut known: Vec<PathBuf> = self.home.iter().map(|dir| home.join(dir)).collect();
        if cfg!(windows) {
            if let Some(appdata) = std::env::var_os("APPDATA") {
                known.push(PathBuf::from(appdata).join("npm"));
            }
        } else {
            known.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from));
        }
        known
            .iter()
            .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
            .find(|p| p.is_file())
            .map(|p| self.resolve(p))
    }

    /// npm's `.cmd` on Windows is a batch shim around `node <script>` (or the package's own
    /// native program); starting those directly avoids `cmd.exe` and its quoting.
    pub fn resolve(&self, path: PathBuf) -> Executable {
        let is_cmd = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
        if !is_cmd {
            return Executable::plain(path);
        }
        let mut package = path.parent().unwrap_or(Path::new(".")).join("node_modules");
        package.extend(self.package);
        let inside = |parts: &[&str]| {
            let mut file = package.clone();
            file.extend(parts);
            Some(file).filter(|f| f.is_file())
        };
        if let Some(native) = inside(self.native) {
            return Executable::plain(native);
        }
        if let Some(script) = inside(self.script) {
            let node = path.parent().map(|d| d.join("node.exe")).filter(|n| n.is_file());
            return Executable {
                program: node.unwrap_or_else(|| PathBuf::from("node")),
                prefix: vec![script.into_os_string()],
            };
        }
        Executable::plain(path)
    }
}

/// The app's PATH, after the login shell's (which has the user's profile additions).
fn search_path() -> Option<OsString> {
    let login = tools::login_environment()
        .and_then(|env| env.iter().find(|(k, _)| k == "PATH"))
        .map(|(_, v)| OsString::from(v));
    let own = std::env::var_os("PATH");
    match (login, own) {
        (Some(login), Some(own)) => {
            let paths: Vec<PathBuf> = std::env::split_paths(&login).chain(std::env::split_paths(&own)).collect();
            std::env::join_paths(paths).ok().or(Some(login))
        }
        (login, own) => login.or(own),
    }
}

/// The version `cmd` prints with `--version` (e.g. `2.1.345`), if it runs.
pub(super) async fn version_of(mut cmd: Command) -> Option<String> {
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(15), cmd.output()).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace()
        .find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .map(String::from)
}

pub(super) async fn write_line(stdin: &mut (impl AsyncWrite + Unpin), value: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    let write = async {
        stdin.write_all(&line).await?;
        stdin.flush().await
    };
    tokio::time::timeout(WRITE_TIMEOUT, write).await??;
    Ok(())
}

/// One JSON object per line; anything else (a stray log line) is skipped. The channel closes
/// when the process closes its stdout.
pub(super) async fn read_frames(stdout: impl AsyncRead + Unpin, tx: UnboundedSender<Value>) {
    let mut reader = BufReader::with_capacity(1 << 16, stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let text = String::from_utf8_lossy(&line);
                let text = text.trim();
                if !text.starts_with('{') {
                    continue;
                }
                if let Ok(value) = serde_json::from_str::<Value>(text) {
                    if tx.send(value).is_err() {
                        return;
                    }
                }
            }
        }
    }
}

/// The end of what a CLI wrote to stderr, drained so it never blocks on a full pipe.
pub(super) struct StderrTail(Arc<Mutex<String>>);

impl StderrTail {
    pub fn drain(mut pipe: ChildStderr) -> Self {
        let stderr = Arc::new(Mutex::new(String::new()));
        let sink = stderr.clone();
        tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            while let Ok(n @ 1..) = pipe.read(&mut chunk).await {
                let mut tail = sink.lock().unwrap();
                tail.push_str(&String::from_utf8_lossy(&chunk[..n]));
                if tail.len() > STDERR_TAIL * 2 {
                    let cut = tail.len() - STDERR_TAIL;
                    let cut = (cut..tail.len()).find(|&i| tail.is_char_boundary(i)).unwrap_or(0);
                    tail.replace_range(..cut, "");
                }
            }
        });
        Self(stderr)
    }

    pub fn text(&self) -> String {
        let tail = self.0.lock().unwrap();
        let tail = tail.trim();
        let start = tail.len().saturating_sub(STDERR_TAIL);
        let start = (start..tail.len()).find(|&i| tail.is_char_boundary(i)).unwrap_or(0);
        tail[start..].to_string()
    }
}
