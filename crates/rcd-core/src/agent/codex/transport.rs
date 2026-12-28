//! A running `codex app-server`. Its protocol is JSON-RPC without the `jsonrpc` member: requests
//! and notifications both ways, one per line.

use std::process::{ExitStatus, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use serde_json::{json, Value};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::{self, error::TryRecvError, UnboundedReceiver, UnboundedSender};
use tokio::sync::{oneshot, watch, Semaphore};

use super::{Limits, Refusal};
use crate::agent::process::{read_frames, write_line, StderrTail};
use crate::tools::CommandTree;

/// JSON-RPC's "method not found".
const NOT_SUPPORTED: i64 = -32601;

/// How long a process has to quit by itself when the app does.
const LAST_CHANCE: Duration = Duration::from_secs(3);
/// For the system to report the end of a killed process.
const KILLED: Duration = Duration::from_secs(2);

/// Closed when the app quits.
static OPEN: Semaphore = Semaphore::const_new(0);
/// How many processes there are, and when one is gone.
static PROCESSES: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// Ends every process of the Codex CLI, which gets a moment to do it by itself, and blocks until
/// they are gone. No other can be used after this. Returns whether they are.
pub fn quit() -> bool {
    OPEN.close();
    let (count, gone) = &PROCESSES;
    let limit = LAST_CHANCE + KILLED;
    let (count, _) = gone.wait_timeout_while(count.lock().unwrap(), limit, |n| *n > 0).unwrap();
    *count == 0
}

/// Returns only when the app quits.
pub(super) async fn quitting() {
    let _ = OPEN.acquire().await;
}

/// A process that `quit` waits for, until this drops.
pub(super) struct Counted(());

impl Counted {
    pub fn begin() -> Self {
        *PROCESSES.0.lock().unwrap() += 1;
        Self(())
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        let (count, gone) = &PROCESSES;
        *count.lock().unwrap() -= 1;
        gone.notify_all();
    }
}

/// The answer to a request of ours (the error is its message), a request that waits for our answer
/// under the same ID, or a notification.
pub(super) enum Incoming {
    Reply { id: u64, result: Result<Value, String> },
    Request { id: Value, method: String, params: Value },
    Notification { method: String, params: Value },
}

impl Incoming {
    fn parse(mut frame: Value) -> Option<Self> {
        let id = frame["id"].take();
        let params = frame["params"].take();
        match (frame["method"].as_str().map(String::from), id) {
            (Some(method), Value::Null) => Some(Self::Notification { method, params }),
            (Some(method), id) => Some(Self::Request { id, method, params }),
            (None, id) => {
                let id = id.as_u64()?;
                let error = &frame["error"];
                let result = if error.is_null() {
                    Ok(frame["result"].take())
                } else {
                    Err(redact(error["message"].as_str().unwrap_or("erro sem descrição")))
                };
                Some(Self::Reply { id, result })
            }
        }
    }
}

/// Dropping it closes the process's stdin, on which it quits by itself: it may be saving a renewed
/// login, which would be lost. What is left of it after `Limits::exit` is killed. None of this
/// holds whoever drops it.
pub(super) struct Connection {
    /// To the task that writes to stdin, so a cancelled turn never leaves half a line there.
    input: UnboundedSender<Value>,
    frames: UnboundedReceiver<Value>,
    stderr: StderrTail,
    /// For `supervise`: how long the process has to quit; dropped, `Limits::exit`.
    hold: Option<oneshot::Sender<Duration>>,
    ended: Ended,
    last_id: u64,
    lost: bool,
    /// The last request got no answer in time.
    pub silent: bool,
    /// The CLI's.
    pub version: String,
    pub limits: Limits,
}

/// How the process ended, once nothing is left of it.
type Ended = watch::Receiver<Option<ExitStatus>>;

/// Waits for the end; `None` if the system did not tell how it was.
async fn end(ended: &mut Ended) -> Option<ExitStatus> {
    let status = ended.wait_for(Option::is_some).await;
    status.ok().and_then(|status| *status)
}

/// Follows the process to its end, whoever else gives it up, and leaves none of its children.
async fn supervise(
    mut child: Child,
    mut tree: CommandTree,
    hold: oneshot::Receiver<Duration>,
    ended: watch::Sender<Option<ExitStatus>>,
    exit: Duration,
) {
    let leave = tokio::select! {
        _ = child.wait() => None,
        limit = hold => Some(limit.unwrap_or(exit)),
        _ = quitting() => Some(LAST_CHANCE),
    };
    if let Some(limit) = leave {
        let hurry = async {
            quitting().await;
            tokio::time::sleep(LAST_CHANCE).await;
        };
        tokio::select! {
            _ = tokio::time::timeout(limit, child.wait()) => {}
            _ = hurry => {}
        }
    }
    let _ = tree.terminate();
    let status = tokio::time::timeout(KILLED, child.wait()).await;
    ended.send_replace(status.ok().and_then(Result::ok));
}

impl Connection {
    pub fn spawn(mut cmd: Command, version: String, limits: Limits) -> Result<Self> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let counted = Counted::begin();
        let (mut child, tree) = CommandTree::spawn(&mut cmd)?;
        let mut stdin = child.stdin.take().context("sem stdin")?;
        let mut stdout = child.stdout.take().context("sem stdout")?;
        let stderr = StderrTail::drain(child.stderr.take().context("sem stderr")?);
        let (tx, frames) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            read_frames(&mut stdout, tx).await;
            // Given up, it must still be able to write while it quits.
            let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
        });
        let (input, mut outgoing) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    frame = outgoing.recv() => frame,
                    _ = quitting() => None,
                };
                let Some(frame) = frame else { return };
                if write_line(&mut stdin, &frame).await.is_err() {
                    return;
                }
            }
        });
        let (hold, held) = oneshot::channel();
        let (tell, ended) = watch::channel(None);
        tokio::spawn(async move {
            supervise(child, tree, held, tell, limits.exit).await;
            drop(counted);
        });
        Ok(Self {
            input,
            frames,
            stderr,
            hold: Some(hold),
            ended,
            last_id: 0,
            lost: false,
            silent: false,
            version,
            limits,
        })
    }

    /// Whether it ended, or can no longer be talked to.
    pub fn lost(&self) -> bool {
        self.lost || self.input.is_closed()
    }

    pub fn send(&self, frame: Value) -> Result<()> {
        self.input.send(frame).map_err(|_| anyhow!("o Codex CLI parou de ler a entrada"))
    }

    /// Sends a request and returns its ID, which the answer carries.
    pub fn start(&mut self, method: &str, params: Value) -> Result<u64> {
        self.last_id += 1;
        self.send(json!({ "id": self.last_id, "method": method, "params": params }))?;
        Ok(self.last_id)
    }

    pub fn reply(&self, id: Value, result: Value) -> Result<()> {
        self.send(json!({ "id": id, "result": result }))
    }

    /// Fails when the process ends.
    pub async fn recv(&mut self) -> Result<Incoming> {
        loop {
            let frame = tokio::select! {
                biased;
                frame = self.frames.recv() => frame,
                // Drain what it last said, even if a child of its own still holds the pipe.
                _ = end(&mut self.ended) => tokio::time::timeout(Duration::from_secs(1), self.frames.recv()).await.ok().flatten(),
                _ = self.input.closed() => None,
            };
            match frame.map(Incoming::parse) {
                Some(Some(incoming)) => return Ok(incoming),
                Some(None) => {}
                None => return Err(self.exit_error().await),
            }
        }
    }

    /// What arrived since the last `recv`, without waiting; `None` when there is nothing.
    pub fn try_recv(&mut self) -> Result<Option<Incoming>> {
        loop {
            match self.frames.try_recv() {
                Ok(frame) => {
                    if let Some(incoming) = Incoming::parse(frame) {
                        return Ok(Some(incoming));
                    }
                }
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => {
                    self.lost = true;
                    return Err(anyhow!("o Codex CLI encerrou"));
                }
            }
        }
    }

    /// For requests outside a turn: waits for the answer, refusing whatever is asked meanwhile.
    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let limit = self.limits.reply;
        let id = self.start(method, params)?;
        let answer = async {
            loop {
                match self.recv().await? {
                    Incoming::Reply { id: other, result } if other == id => {
                        return result.map_err(|e| anyhow!("o Codex CLI recusou {method}: {e}"));
                    }
                    Incoming::Request { id, method, .. } => self.refuse(id, &method)?,
                    _ => {}
                }
            }
        };
        let answer = tokio::time::timeout(limit, answer).await;
        self.silent = answer.is_err();
        answer.map_err(|_| anyhow!("o Codex CLI não respondeu a {method} a tempo"))?
    }

    /// Turns down a request of the app-server's. Fails if it was about acting: with our tools alone
    /// it has no reason to ask, so the thread is not isolated, and the process has little time left.
    pub fn refuse(&mut self, id: Value, method: &str) -> Result<()> {
        if self.turn_down(id, method)? {
            self.end_in(self.limits.refused);
            return Err(self.breach(method));
        }
        Ok(())
    }

    /// The refusal alone, in the terms of each request. Returns whether it was about acting.
    pub fn turn_down(&self, id: Value, method: &str) -> Result<bool> {
        let refusal = match method {
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => json!({ "decision": "cancel" }),
            "item/permissions/requestApproval" => json!({ "permissions": {}, "scope": "turn" }),
            "item/tool/requestUserInput" => json!({ "answers": {} }),
            "mcpServer/elicitation/request" => json!({ "action": "cancel", "content": null, "_meta": null }),
            _ => Value::Null,
        };
        if refusal.is_null() {
            let error = json!({ "code": NOT_SUPPORTED, "message": "not supported by RemoteAgentDesk" });
            self.send(json!({ "id": id, "error": error }))?;
        } else {
            self.reply(id, refusal)?;
        }
        Ok(method.starts_with("item/") || method.starts_with("mcpServer/") || method.ends_with("Approval"))
    }

    /// It did `what`, or tried to, which an isolated thread cannot.
    pub fn breach(&self, what: impl Into<String>) -> anyhow::Error {
        let (what, version) = (what.into(), self.version.clone());
        Refusal::Breach { what, version }.into()
    }

    /// Kills it now, with its children: it may be doing something to this machine.
    pub fn kill(&mut self) {
        self.end_in(Duration::ZERO);
    }

    /// Kills it after `limit`, unless it quits first. It is no longer to be used.
    fn end_in(&mut self, limit: Duration) {
        self.lost = true;
        if let Some(hold) = self.hold.take() {
            let _ = hold.send(limit);
        }
    }

    /// Drops it and waits until nothing is left of it. Giving up the wait changes nothing.
    pub async fn close(self) {
        let mut ended = self.ended.clone();
        drop(self);
        end(&mut ended).await;
    }

    /// Why the process ended: its exit code and the end of its stderr.
    async fn exit_error(&mut self) -> anyhow::Error {
        self.lost = true;
        let status = tokio::time::timeout(Duration::from_secs(3), end(&mut self.ended)).await;
        // The stderr reader may still be catching up.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let code = match status {
            Ok(Some(status)) => status.code().map_or_else(|| "sem código".to_string(), |c| c.to_string()),
            _ => return anyhow!("o Codex CLI parou de responder"),
        };
        let stderr = redact(&self.stderr.text());
        if stderr.is_empty() {
            anyhow!("o Codex CLI encerrou (código {code})")
        } else {
            anyhow!("o Codex CLI encerrou (código {code}): {stderr}")
        }
    }
}

/// For showing what the CLI says: without the words that look like an API key or a login token, and
/// without the user and password of an address, such as the proxy's.
pub(super) fn redact(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for (index, word) in text.split_inclusive(char::is_whitespace).enumerate() {
        let mut parts = word.split(|c: char| !c.is_alphanumeric() && c != '-');
        if word.contains("_token") || parts.any(|part| part.starts_with("sk-") || part.starts_with("eyJ")) {
            shown.push_str("[…] ");
            continue;
        }
        let (before, rest) = word.split_at(word.rfind('@').unwrap_or(0));
        let (scheme, user) = before.split_at(before.find("://").map_or(0, |at| at + 3));
        // The address may have no scheme, or have lost it: the text can be the end of a longer one.
        // `/@` alone is the path of an npm package.
        let cut = index == 0 && !user.is_empty();
        if cut || user.contains(':') || (!scheme.is_empty() && !user.ends_with('/')) {
            shown.push_str(&format!("{scheme}[…]{rest}"));
        } else {
            shown.push_str(word);
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_told_apart_by_id_and_method() {
        let request = json!({ "id": "a", "method": "item/tool/call", "params": { "tool": "x" } });
        assert!(matches!(Incoming::parse(request), Some(Incoming::Request { id, params, .. }) if id == "a" && params["tool"] == "x"));
        let notification = json!({ "method": "turn/started", "emittedAtMs": 1 });
        assert!(matches!(Incoming::parse(notification), Some(Incoming::Notification { method, .. }) if method == "turn/started"));
        let answer = json!({ "id": 7, "result": {} });
        assert!(matches!(Incoming::parse(answer), Some(Incoming::Reply { id: 7, result: Ok(_) })));
        let error = json!({ "id": 7, "error": { "code": -32600, "message": "no" } });
        assert!(matches!(Incoming::parse(error), Some(Incoming::Reply { id: 7, result: Err(e) }) if e == "no"));
        assert!(Incoming::parse(json!({ "id": "not ours", "result": {} })).is_none());
        assert!(Incoming::parse(json!({})).is_none());
    }

    #[test]
    fn secrets_do_not_reach_the_error() {
        let text = redact("failed with sk-proj-abc and Bearer eyJhbGciOi.x\nrefresh_token=zzz here");
        assert_eq!(text, "failed with […] and Bearer […] […] here");
        assert_eq!(redact("a task-based error"), "a task-based error");
    }

    #[test]
    fn a_proxy_password_does_not_reach_the_error() {
        for (said, shown) in [
            ("proxy http://ana:senha@host:8080 failed\n", "proxy http://[…]@host:8080 failed\n"),
            ("in Some(\"socks5://ana:s@n/h:a@10.0.0.1\")", "in Some(\"socks5://[…]@10.0.0.1\")"),
            ("HTTPS_PROXY=http://token@proxy.example", "HTTPS_PROXY=http://[…]@proxy.example"),
            ("invalid ana:senha@proxy.example", "invalid […]@proxy.example"),
            ("nha@proxy.example failed", "[…]@proxy.example failed"),
        ] {
            assert_eq!(redact(said), shown);
        }
        for harmless in [
            "at file:///usr/lib/node_modules/@openai/codex/bin/codex.js:1",
            "@openai/codex is missing",
            "signed in as ana@example.com",
            "GET https://chatgpt.com/backend-api failed",
        ] {
            assert_eq!(redact(harmless), harmless);
        }
    }
}
