//! `Backend::ClaudeCode`: Claude through the local CLI (`claude -p`) with its configured
//! login or provider. See `Executable::command` for the environment filter.
//!
//! The CLI runs as one long-lived process per conversation, in its streaming JSON mode:
//! - stdin and stdout carry one JSON object per line. We write `control_request`s and `user`
//!   messages, it writes the conversation as it happens: `stream_event`s (the raw Messages API
//!   stream, which `StreamedTurn` already understands), whole `assistant`/`user` messages,
//!   `system` notices, and a `result` that ends each turn.
//! - The tools are ours. `initialize` declares an in-process ("sdk") MCP server named `rcd`; the
//!   CLI then sends its MCP traffic to us as `mcp_message` control requests (`initialize`,
//!   `tools/list`, `tools/call`), and each `tools/call` runs on the remote host like any tool of
//!   the other backends. Its built-in tools are all off (`--tools=`), the user's settings, MCP
//!   servers, CLAUDE.md, skills and slash commands are not loaded (they describe this machine,
//!   not the remote one), and our tools are pre-approved (`--allowedTools=mcp__rcd__*`).
//! - The system prompt goes in `initialize` (the CLI replaces `--system-prompt` with it).
//! - The CLI keeps the conversation itself (`~/.claude/projects/`), under a session ID we give
//!   it. A new process continues it with `--resume`, which is how a cancelled turn (the process
//!   is killed), a model change, screen revocation and a reopened saved conversation carry on.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use super::{limit_result, prompt_blocks, run_tool, todo, Agent, AgentEvent, StreamedTurn, ToolRunner, Usage};
use crate::history::{self, Entry};
use crate::protocol::Image;
use crate::tools::{self, Outcome};

mod mcp;

use mcp::{Call, Incoming};

/// The in-process MCP server that carries our tools; the CLI names them `mcp__rcd__<tool>`.
/// Keep those names in sync with saved conversations and the CLI allowlist.
const SERVER: &str = "rcd";
const TOOL_PREFIX: &str = "mcp__rcd__";
/// Above this character limit the CLI may give the model a local file instead of the result.
pub(super) const MAX_RESULT_CHARS: usize = 50_000;
/// Of the CLI's stderr, kept for error messages.
const STDERR_TAIL: usize = 4096;
/// A conversation from the other backends, given as context to a new CLI session.
const EARLIER_MAX_CHARS: usize = 60_000;
const ENTRYPOINT: &str = "remote-agent-desk";
/// Variables of an enclosing Claude Code session (when the app is started from one) that would
/// make the CLI think it is nested, or change how it runs.
const INHERITED: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_PROFILE",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_EFFORT",
    "NODE_OPTIONS",
    "DEBUG",
];

fn custom_gateway() -> bool {
    std::env::var("ANTHROPIC_BASE_URL")
        .ok()
        .and_then(|url| reqwest::Url::parse(&url).ok())
        .is_some_and(|url| {
            let host = url.host_str().unwrap_or_default().trim_end_matches('.');
            matches!(url.scheme(), "http" | "https") && !host.is_empty() && host != "api.anthropic.com"
        })
}

// -------------------------------------------------------------------------------------------
// Finding the executable

/// How to start the CLI: its program and the arguments that come before ours (`node cli.js`).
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

    fn command(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.args(&self.prefix);
        if let Some(path) = search_path() {
            c.env("PATH", path);
        }
        for key in INHERITED {
            c.env_remove(key);
        }
        // A custom gateway may require its own bearer token and routing headers.
        if !custom_gateway() {
            c.env_remove("ANTHROPIC_AUTH_TOKEN").env_remove("ANTHROPIC_CUSTOM_HEADERS");
        }
        c.env("CLAUDE_CODE_ENTRYPOINT", ENTRYPOINT);
        // The app has no console; without this the CLI would open a console window.
        #[cfg(windows)]
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        c
    }
}

/// The last `locate` result, so the UI can show it without searching again.
static LOCATED: Mutex<Option<Executable>> = Mutex::new(None);

/// Where `locate` last found the CLI, if it did.
pub fn located() -> Option<Executable> {
    LOCATED.lock().unwrap().clone()
}

/// Finds the CLI: `RCD_CLAUDE_PATH`, then the PATH of the user's login shell (an app opened
/// from the Dock or Finder does not get it), then where its installers put it. Blocks (it may
/// run the login shell once).
pub fn locate() -> Option<Executable> {
    let found = locate_uncached();
    (*LOCATED.lock().unwrap()).clone_from(&found);
    found
}

fn locate_uncached() -> Option<Executable> {
    // Read here, off the async threads, so starting the CLI later does not wait for it.
    let _ = tools::login_environment();
    if let Some(path) = std::env::var_os("RCD_CLAUDE_PATH").filter(|p| !p.is_empty()) {
        let path = PathBuf::from(path);
        return path.is_file().then(|| resolve(path));
    }
    if let Some(path) = search_path() {
        for dir in std::env::split_paths(&path) {
            for name in executable_names() {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(resolve(candidate));
                }
            }
        }
    }
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    let mut known = vec![
        home.join(".local/bin"),
        home.join(".claude/local"),
        home.join(".npm-global/bin"),
        home.join(".bun/bin"),
        home.join(".volta/bin"),
    ];
    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            known.push(PathBuf::from(appdata).join("npm"));
        }
    } else {
        known.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from));
    }
    known
        .into_iter()
        .flat_map(|dir| executable_names().iter().map(move |name| dir.join(name)))
        .find(|p| p.is_file())
        .map(resolve)
}

fn executable_names() -> &'static [&'static str] {
    if cfg!(windows) {
        &["claude.exe", "claude.cmd"]
    } else {
        &["claude"]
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

/// npm's `claude.cmd` on Windows is a batch shim around `node cli.js` (or the package's own
/// `claude.exe`); starting those directly avoids `cmd.exe` and its quoting.
fn resolve(path: PathBuf) -> Executable {
    let is_cmd = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
    if !is_cmd {
        return Executable::plain(path);
    }
    let package = path
        .parent()
        .unwrap_or(Path::new("."))
        .join("node_modules")
        .join("@anthropic-ai")
        .join("claude-code");
    let native = package.join("bin").join("claude.exe");
    if native.is_file() {
        return Executable::plain(native);
    }
    let script = package.join("cli.js");
    if script.is_file() {
        let node = path.parent().map(|d| d.join("node.exe")).filter(|n| n.is_file());
        return Executable {
            program: node.unwrap_or_else(|| PathBuf::from("node")),
            prefix: vec![script.into_os_string()],
        };
    }
    Executable::plain(path)
}

async fn installed() -> Result<Executable> {
    match located() {
        Some(exe) => Ok(exe),
        None => tokio::task::spawn_blocking(locate)
            .await
            .ok()
            .flatten()
            .ok_or_else(|| anyhow!(NOT_INSTALLED)),
    }
}

/// The models the CLI offers this account, as it lists them in its answer to `initialize`. No
/// prompt is sent, so nothing is spent and no session is created. The caller sets the timeout.
pub(super) async fn models() -> Result<Value> {
    let exe = installed().await?;
    let mut child = exe
        .command()
        .args(BASE_ARGUMENTS)
        .current_dir(workdir()?)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("não consegui iniciar o Claude Code CLI ({})", exe.display()))?;
    // Kept open until the answer: at its end the CLI quits.
    let mut stdin = child.stdin.take().context("sem stdin")?;
    let stdout = child.stdout.take().context("sem stdout")?;
    let (tx, mut frames) = mpsc::unbounded_channel();
    tokio::spawn(read_frames(stdout, tx));
    let init = json!({ "type": "control_request", "request_id": "models", "request": { "subtype": "initialize" } });
    write_line(&mut stdin, &init).await?;
    while let Some(mut frame) = frames.recv().await {
        if frame["type"] == "control_response" && frame["response"]["request_id"] == "models" {
            let response = &mut frame["response"];
            check_init(response)?;
            return Ok(response["response"]["models"].take());
        }
    }
    Err(anyhow!("o Claude Code CLI encerrou sem listar os modelos"))
}

/// `claude --version` (e.g. `2.1.345`), if the CLI is installed and runs.
pub async fn version() -> Option<String> {
    let exe = tokio::task::spawn_blocking(locate).await.ok().flatten()?;
    version_of(&exe).await
}

async fn version_of(exe: &Executable) -> Option<String> {
    let mut cmd = exe.command();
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

// -------------------------------------------------------------------------------------------
// The process

/// A running `claude -p` and its conversation.
pub(super) struct Process {
    child: Child,
    input: UnboundedSender<Value>,
    frames: UnboundedReceiver<Incoming>,
    stderr: Arc<Mutex<String>>,
    model: String,
    effort: Option<String>,
}

impl Process {
    async fn spawn(system: &str, model: String, effort: Option<String>, session: &Session, tools: &Value) -> Result<Self> {
        let exe = installed().await?;
        let dir = workdir()?;
        let mut cmd = exe.command();
        cmd.args(arguments(&model, effort.as_deref(), session))
            .current_dir(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("não consegui iniciar o Claude Code CLI ({})", exe.display()))?;
        let mut stdin = child.stdin.take().context("sem stdin")?;
        let stdout = child.stdout.take().context("sem stdout")?;
        let mut stderr_pipe = child.stderr.take().context("sem stderr")?;

        let (tx, lines) = mpsc::unbounded_channel();
        tokio::spawn(read_frames(stdout, tx));
        let stderr = Arc::new(Mutex::new(String::new()));
        let sink = stderr.clone();
        tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            while let Ok(n @ 1..) = stderr_pipe.read(&mut chunk).await {
                let mut tail = sink.lock().unwrap();
                tail.push_str(&String::from_utf8_lossy(&chunk[..n]));
                if tail.len() > STDERR_TAIL * 2 {
                    let cut = tail.len() - STDERR_TAIL;
                    let cut = (cut..tail.len()).find(|&i| tail.is_char_boundary(i)).unwrap_or(0);
                    tail.replace_range(..cut, "");
                }
            }
        });

        // The prompt may follow at once; the CLI reads `initialize` first.
        let init = json!({
            "type": "control_request",
            "request_id": "init",
            "request": { "subtype": "initialize", "sdkMcpServers": [SERVER], "systemPrompt": system },
        });
        write_line(&mut stdin, &init).await?;
        let (input, outgoing) = mpsc::unbounded_channel();
        let (tx, frames) = mpsc::unbounded_channel();
        tokio::spawn(mcp::serve(stdin, lines, outgoing, tx, mcp_tools(tools)));
        Ok(Self {
            child,
            input,
            frames,
            stderr,
            model,
            effort,
        })
    }

    fn matches(&self, model: &str, effort: Option<&str>) -> bool {
        self.model == model && self.effort.as_deref() == effort && !self.frames.is_closed()
    }

    async fn recv(&mut self) -> Option<Incoming> {
        tokio::select! {
            biased;
            frame = self.frames.recv() => frame,
            // Drain the final result, even if another process inherited the stdout pipe.
            _ = self.child.wait() => tokio::time::timeout(Duration::from_secs(1), self.frames.recv()).await.ok().flatten(),
        }
    }

    /// Why the process ended: its exit code and the end of its stderr.
    async fn exit_error(&mut self) -> anyhow::Error {
        let status = tokio::time::timeout(Duration::from_secs(3), self.child.wait()).await;
        // The stderr reader may still be catching up.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let stderr = self.stderr_tail();
        let code = match status {
            Ok(Ok(s)) => s.code().map_or_else(|| "sem código".to_string(), |c| c.to_string()),
            _ => "?".into(),
        };
        if stderr.contains("unknown option") || stderr.contains("Unknown option") {
            return anyhow!(
                "o Claude Code CLI instalado é antigo demais para o RemoteAgentDesk: atualize-o com `claude update` ({stderr})"
            );
        }
        if stderr.is_empty() {
            anyhow!("o Claude Code CLI encerrou (código {code})")
        } else {
            anyhow!("o Claude Code CLI encerrou (código {code}): {stderr}")
        }
    }

    fn stderr_tail(&self) -> String {
        let tail = self.stderr.lock().unwrap();
        let tail = tail.trim();
        let start = tail.len().saturating_sub(STDERR_TAIL);
        let start = (start..tail.len()).find(|&i| tail.is_char_boundary(i)).unwrap_or(0);
        tail[start..].to_string()
    }
}

fn check_init(response: &Value) -> Result<()> {
    if response["subtype"] != "success" || !response["error"].is_null() {
        let error = response["error"].as_str().unwrap_or("resposta inválida");
        return Err(anyhow!("o Claude Code CLI recusou a inicialização: {error}"));
    }
    Ok(())
}

/// A new session under this ID, or an existing one to continue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Session {
    New(String),
    Resume(String),
}

const BASE_ARGUMENTS: [&str; 12] = [
    "-p",
    "--output-format",
    "stream-json",
    "--input-format",
    "stream-json",
    "--verbose",
    "--include-partial-messages",
    // No built-in tools, MCP servers, settings, skills or slash commands of this machine:
    // every tool is ours, and acts on the remote one.
    "--tools=",
    "--strict-mcp-config",
    "--setting-sources=",
    "--disable-slash-commands",
    "--allowedTools=mcp__rcd__*",
];

fn arguments(model: &str, effort: Option<&str>, session: &Session) -> Vec<String> {
    let mut args = BASE_ARGUMENTS.map(String::from).to_vec();
    args.push(format!("--model={model}"));
    if super::adaptive_thinking(model) {
        // Claude 5 thinks by default but hides it; the summary is what the thread shows.
        args.push("--thinking=adaptive".into());
        args.push("--thinking-display=summarized".into());
    }
    if let Some(effort) = effort.filter(|_| super::effort_supported(model)) {
        args.push(format!("--effort={effort}"));
    }
    match session {
        Session::New(id) => args.push(format!("--session-id={id}")),
        Session::Resume(id) => args.push(format!("--resume={id}")),
    }
    args
}

/// A fixed folder, so `--resume` finds the sessions (the CLI files them by working directory).
fn workdir() -> Result<PathBuf> {
    let dir = crate::identity::config_dir()?.join("claude-code");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

const WRITE_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 30 });

async fn write_line(stdin: &mut (impl AsyncWrite + Unpin), value: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    let write = async {
        stdin.write_all(&line).await?;
        stdin.flush().await
    };
    let error = "o Claude Code CLI parou de ler a entrada";
    tokio::time::timeout(WRITE_TIMEOUT, write).await.context(error)?.context(error)
}

/// One JSON object per line; anything else (a stray log line) is skipped. The channel closes
/// when the process closes its stdout.
async fn read_frames(stdout: tokio::process::ChildStdout, tx: UnboundedSender<Value>) {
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

fn new_session_id() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let mut h = String::with_capacity(32);
    for x in b {
        use std::fmt::Write as _;
        let _ = write!(h, "{x:02x}");
    }
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

const NOT_INSTALLED: &str = "o Claude Code CLI (`claude`) não foi encontrado neste computador. Instale-o \
     (https://claude.com/claude-code: `curl -fsSL https://claude.ai/install.sh | bash`, ou \
     `npm install -g @anthropic-ai/claude-code`), entre na sua conta rodando `claude` num terminal e \
     tente de novo. Se ele estiver num lugar incomum, informe o caminho em RCD_CLAUDE_PATH.";

/// The session the CLI could not find (deleted, or made on another computer).
#[derive(Debug)]
struct NoConversation;

impl std::fmt::Display for NoConversation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("o Claude Code não encontrou a sessão desta conversa")
    }
}

impl std::error::Error for NoConversation {}

// -------------------------------------------------------------------------------------------
// Turns

// The host allows commands up to ten minutes. Leave room for the round trip.
const TOOL_TIMEOUT: Duration = Duration::from_secs(630);
const MAX_CONCURRENT: usize = 4;

struct Pending<'a> {
    call: Call,
    future: BoxFuture<'a, Outcome>,
}

impl<'a> Pending<'a> {
    fn new(mut call: Call, runner: &'a dyn ToolRunner, events: &UnboundedSender<AgentEvent>, timeout: Duration) -> Self {
        let input = call.input.take();
        let name = call.name.clone();
        let _ = events.send(AgentEvent::ToolStarted {
            id: call.tool_id.clone(),
            name: name.clone(),
            input: input.clone(),
        });
        let future = Box::pin(async move {
            if name == "todo" {
                return todo(&input);
            }
            tokio::time::timeout(timeout, run_tool(&name, &input, runner))
                .await
                .unwrap_or_else(|_| Outcome::err("A ferramenta excedeu o tempo máximo de execução."))
        });
        Self { call, future }
    }

    fn cancelled_by(&self, cancel: &Incoming) -> bool {
        match cancel {
            Incoming::CancelControl(id) => self.call.control_id == *id,
            Incoming::CancelRpc(id) => self.call.rpc_id == *id,
            _ => false,
        }
    }
}

/// Only independent file reads may bypass an earlier action. Screen reads also update
/// shared state (element numbers and the last screenshot).
async fn next_result(pending: &mut [Pending<'_>]) -> (usize, Outcome) {
    std::future::poll_fn(|cx| {
        let mut action = false;
        let mut running = 0;
        for (index, task) in pending.iter_mut().enumerate() {
            if !matches!(task.call.name.as_str(), "read" | "list" | "grep" | "glob" | "xlsx_read") {
                if action {
                    continue;
                }
                action = true;
            }
            if let Poll::Ready(outcome) = std::future::Future::poll(task.future.as_mut(), cx) {
                return Poll::Ready((index, outcome));
            }
            running += 1;
            if running == MAX_CONCURRENT {
                break;
            }
        }
        Poll::Pending
    })
    .await
}

impl Agent {
    pub(super) async fn run_turn_cli(
        &mut self,
        prompt: &str,
        images: &[Image],
        runner: &dyn ToolRunner,
        events: &UnboundedSender<AgentEvent>,
    ) -> Result<()> {
        self.close_dangling_tool_calls();
        let before = self.messages.len();
        // Appending may merge the new prompt into a previous, interrupted user message.
        let mut earlier = if self.cli_session.is_none() || self.messages.last().is_some_and(|m| m["role"] == "user") {
            earlier_conversation(&self.messages)
        } else {
            None
        };
        self.push_user_blocks(prompt_blocks(prompt, images));
        let mut retried = false;
        loop {
            let context = earlier.as_deref().filter(|_| self.cli_session.is_none());
            let message = user_message(prompt, images, context);
            match self.cli_turn(message, runner, events).await {
                Err(e) if !retried && e.is::<NoConversation>() => {
                    retried = true;
                    self.set_cli_session(None);
                    if earlier.is_none() {
                        earlier = earlier_conversation(&self.messages[..before]);
                    }
                }
                result => return result,
            }
        }
    }

    /// Dropping this future kills the CLI and drops every in-flight remote call with it.
    async fn cli_turn(&mut self, message: Value, runner: &dyn ToolRunner, events: &UnboundedSender<AgentEvent>) -> Result<()> {
        let model = self.config.model.clone();
        let effort = self.config.effort.clone();
        let mut process = match self.cli.take() {
            Some(p) if p.matches(&model, effort.as_deref()) => p,
            _ => {
                let session = match &self.cli_session {
                    Some(id) => Session::Resume(id.clone()),
                    None => Session::New(new_session_id()),
                };
                let prompt = super::system_prompt(&self.host);
                let p = Process::spawn(&prompt, model, effort, &session, &self.tools).await?;
                let (Session::New(id) | Session::Resume(id)) = session;
                self.cli_session = Some(id);
                p
            }
        };
        let mut state = TurnState::default();
        let mut pending: Vec<Pending<'_>> = Vec::new();
        // Even if the writer has already stopped, drain its initialization error.
        let _ = process.input.send(message);
        loop {
            let item = tokio::select! {
                biased;
                frame = process.recv() => match frame {
                    Some(frame) => frame,
                    None => break,
                },
                (index, outcome) = next_result(&mut pending) => {
                    let call = pending.remove(index).call;
                    let result = self.finish_tool(&mut state, &call.tool_id, outcome, events);
                    let _ = process.input.send(call.reply(result));
                    continue;
                }
            };
            match item {
                Incoming::Call(call) => pending.push(Pending::new(call, runner, events, TOOL_TIMEOUT)),
                Incoming::Failed(error) => {
                    if error.to_string().contains("No conversation found") {
                        return Err(NoConversation.into());
                    }
                    return Err(error);
                }
                Incoming::Frame(frame) => {
                    if frame["type"] == "result" {
                        for task in pending.drain(..) {
                            self.finish_tool(&mut state, &task.call.tool_id, Outcome::err(super::INTERRUPTED), events);
                        }
                    }
                    if let Some(done) = self.on_frame(&mut state, frame, events)? {
                        if let Err(error) = done {
                            // The CLI writes why to stderr just before the result.
                            tokio::time::sleep(Duration::from_millis(150)).await;
                            if process.stderr_tail().contains("No conversation found") {
                                return Err(NoConversation.into());
                            }
                            return Err(error);
                        }
                        self.cli = Some(process);
                        return Ok(());
                    }
                }
                cancel => {
                    if let Some(index) = pending.iter().position(|task| task.cancelled_by(&cancel)) {
                        let call = pending.remove(index).call;
                        self.finish_tool(&mut state, &call.tool_id, Outcome::err(super::INTERRUPTED), events);
                    }
                }
            }
        }
        drop(pending);
        let error = process.exit_error().await;
        if process.stderr_tail().contains("No conversation found") {
            return Err(NoConversation.into());
        }
        Err(error)
    }

    /// Handles one line from the CLI; `Some` when the turn ended.
    fn on_frame(&mut self, state: &mut TurnState, frame: Value, events: &UnboundedSender<AgentEvent>) -> Result<Option<Result<()>>> {
        match frame["type"].as_str().unwrap_or_default() {
            "stream_event" => {
                // Subagents' streams would carry a parent; there are none without built-ins.
                if !frame["parent_tool_use_id"].is_null() {
                    return Ok(None);
                }
                let event = &frame["event"];
                if event["type"] == "message_start" {
                    if let Some(id) = event["message"]["id"].as_str() {
                        state.streamed.insert(id.to_string());
                    }
                    state.message = Some(StreamedTurn::default());
                }
                let Some(turn) = state.message.as_mut() else {
                    return Ok(None);
                };
                if turn.apply_value(event, events)? {
                    let turn = state.message.take().unwrap_or_default();
                    if turn.usage != Usage::default() {
                        let _ = events.send(AgentEvent::Usage(turn.usage));
                    }
                    let (content, _) = turn.finish();
                    self.push_assistant(content);
                    let results = std::mem::take(&mut state.results);
                    if !results.is_empty() {
                        self.push_user_blocks(results);
                    }
                }
            }
            // Without a stream (the CLI's non-streaming fallback), the whole message still
            // comes, one block per line.
            "assistant" => {
                if let Some(error) = frame["error"].as_str() {
                    state.error = Some(error.to_string());
                }
                let message = &frame["message"];
                let id = message["id"].as_str().unwrap_or_default();
                if !frame["parent_tool_use_id"].is_null() || state.streamed.contains(id) {
                    return Ok(None);
                }
                let blocks = message["content"].as_array().cloned().unwrap_or_default();
                for block in &blocks {
                    match block["type"].as_str() {
                        Some("text") => {
                            let text = block["text"].as_str().unwrap_or_default();
                            let _ = events.send(AgentEvent::TextDelta(text.to_string()));
                        }
                        Some("thinking") => {
                            let _ = events.send(AgentEvent::ThinkingStarted);
                            let text = block["thinking"].as_str().unwrap_or_default();
                            if !text.is_empty() {
                                let _ = events.send(AgentEvent::ThinkingDelta(text.to_string()));
                            }
                            let _ = events.send(AgentEvent::ThinkingFinished);
                        }
                        _ => {}
                    }
                }
                self.push_assistant(blocks);
            }
            "system" => {
                if let Some(id) = frame["session_id"].as_str().filter(|s| !s.is_empty()) {
                    self.cli_session = Some(id.to_string());
                }
            }
            "result" => {
                if let Some(id) = frame["session_id"].as_str().filter(|s| !s.is_empty()) {
                    self.cli_session = Some(id.to_string());
                }
                // Results of tools whose message never finished streaming.
                let results = std::mem::take(&mut state.results);
                if !results.is_empty() {
                    self.push_user_blocks(results);
                }
                if frame["is_error"].as_bool() == Some(true) {
                    return Ok(Some(Err(result_error(&frame, state.error.as_deref()))));
                }
                return Ok(Some(Ok(())));
            }
            // keep_alive, rate_limit_event, user (our own tool results echoed), command_lifecycle...
            _ => {}
        }
        Ok(None)
    }

    fn finish_tool(&mut self, state: &mut TurnState, id: &str, outcome: Outcome, events: &UnboundedSender<AgentEvent>) -> Value {
        let output = limit_result(outcome.output, MAX_RESULT_CHARS);
        let _ = events.send(AgentEvent::ToolFinished {
            id: id.to_string(),
            ok: outcome.ok,
            output: output.clone(),
            image: outcome.image.clone(),
        });

        let mut content = vec![json!({ "type": "text", "text": output })];
        let mut mcp_content = vec![json!({ "type": "text", "text": output })];
        if let Some(image) = &outcome.image {
            content.push(json!({
                "type": "image",
                "source": { "type": "base64", "media_type": image.media_type, "data": image.data },
            }));
            mcp_content.push(json!({ "type": "image", "data": image.data, "mimeType": image.media_type }));
        }
        let mut result = json!({ "type": "tool_result", "tool_use_id": id, "content": content });
        if !outcome.ok {
            result["is_error"] = json!(true);
        }
        // The CLI runs tools while the message that asked for them is still streaming; its
        // result goes to the history after that message.
        if state.message.is_some() {
            state.results.push(result);
        } else {
            self.push_user_blocks(vec![result]);
        }
        json!({ "content": mcp_content, "isError": !outcome.ok })
    }

    /// An assistant message, with our tools under their own names (as the other backends save
    /// them), merged into the previous one when it continues it.
    fn push_assistant(&mut self, content: Vec<Value>) {
        let content: Vec<Value> = content
            .into_iter()
            .map(|mut block| {
                if let Some(name) = block["name"].as_str().and_then(|n| n.strip_prefix(TOOL_PREFIX)) {
                    block["name"] = json!(name);
                }
                block
            })
            .filter(|b| match b["type"].as_str() {
                Some("text") => !b["text"].as_str().unwrap_or_default().is_empty(),
                Some("thinking") => {
                    !b["thinking"].as_str().unwrap_or_default().is_empty() || b["signature"].as_str().is_some_and(|s| !s.is_empty())
                }
                Some("tool_use" | "redacted_thinking") => true,
                _ => false,
            })
            .collect();
        if content.is_empty() {
            return;
        }
        if let Some(last) = self.messages_mut().last_mut() {
            if last["role"] == "assistant" {
                if let Some(blocks) = last["content"].as_array_mut() {
                    blocks.extend(content);
                    return;
                }
            }
        }
        self.messages_mut().push(json!({ "role": "assistant", "content": content }));
    }
}

#[derive(Default)]
struct TurnState {
    /// The assistant message being streamed.
    message: Option<StreamedTurn>,
    /// Messages seen as streams, so their whole copies are not added again.
    streamed: HashSet<String>,
    /// Tool results waiting for the message that asked for them.
    results: Vec<Value>,
    /// `assistant.error`: `authentication_failed`, `rate_limit`...
    error: Option<String>,
}

/// Our tool definitions in MCP's terms.
fn mcp_tools(tools: &Value) -> Vec<Value> {
    tools
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| json!({ "name": t["name"], "description": t["description"], "inputSchema": t["input_schema"] }))
        .collect()
}

/// The prompt as the CLI's `user` line: images first, then the text, after any earlier
/// conversation it does not know.
fn user_message(prompt: &str, images: &[Image], earlier: Option<&str>) -> Value {
    let text = match earlier {
        Some(earlier) => format!("{earlier}\n\n{prompt}"),
        None => prompt.to_string(),
    };
    json!({
        "type": "user",
        "message": { "role": "user", "content": prompt_blocks(&text, images) },
        "parent_tool_use_id": null,
        "uuid": new_session_id(),
    })
}

/// A saved conversation as text, newest part kept, for a CLI session that starts mid-way.
fn earlier_conversation(messages: &[Value]) -> Option<String> {
    let mut lines = Vec::new();
    for entry in history::transcript(messages) {
        match entry {
            Entry::User { text, images } => {
                let pics = if images.is_empty() {
                    String::new()
                } else {
                    format!(" [{} imagem(ns)]", images.len())
                };
                lines.push(format!("User:{pics} {}", text.trim()));
            }
            Entry::Assistant(text) => lines.push(format!("Assistant: {}", text.trim())),
            Entry::Thinking(_) => {}
            Entry::Tool { name, input, result, .. } => {
                let outcome = match result {
                    Some(r) => format!(
                        "{}: {}",
                        if r.ok { "ok" } else { "error" },
                        tools::truncate_middle(r.output.trim(), 400)
                    ),
                    None => "interrupted".into(),
                };
                lines.push(format!("Tool {name} {input} -> {outcome}"));
            }
        }
    }
    if lines.is_empty() {
        return None;
    }
    let mut text = lines.join("\n\n");
    if text.len() > EARLIER_MAX_CHARS {
        let start = text.len() - EARLIER_MAX_CHARS;
        let start = (start..text.len()).find(|&i| text.is_char_boundary(i)).unwrap_or(0);
        text = format!("[…]{}", &text[start..]);
    }
    Some(format!(
        "<earlier_conversation>\nThis conversation began before this session. What was said and done so far, \
         for context (the remote computer may have changed since):\n\n{text}\n</earlier_conversation>"
    ))
}

/// A `result` with `is_error`, in the user's terms.
fn result_error(frame: &Value, assistant_error: Option<&str>) -> anyhow::Error {
    if frame["terminal_reason"] == "aborted_streaming" || frame["terminal_reason"] == "aborted_tools" {
        return anyhow!("Interrompido.");
    }
    let mut message = frame["result"].as_str().unwrap_or_default().trim().to_string();
    if message.is_empty() {
        message = frame["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|e| !e.starts_with("[ede_diagnostic]"))
            .collect::<Vec<_>>()
            .join("; ");
    }
    if message.is_empty() {
        message = frame["subtype"].as_str().unwrap_or("erro").to_string();
    }
    let auth = assistant_error == Some("authentication_failed")
        || message.contains("/login")
        || message.contains("Invalid API key")
        || message.contains("OAuth");
    if auth {
        return anyhow!("o Claude Code não está conectado à sua conta: abra um terminal, rode `claude` e entre (/login). ({message})");
    }
    match frame["api_error_status"].as_u64() {
        Some(429) => anyhow!("limite de uso do Claude atingido: {message}"),
        Some(529) => anyhow!("o Claude está sobrecarregado agora; tente de novo em instantes ({message})"),
        _ => anyhow!("o Claude Code respondeu com erro: {message}"),
    }
}

#[cfg(test)]
mod process_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_are_uuid_v4() {
        let id = new_session_id();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert!(matches!(&id[19..20], "8" | "9" | "a" | "b"));
        assert_ne!(id, new_session_id());
    }

    #[test]
    fn arguments_continue_or_start_a_session() {
        let args = arguments("claude-opus-5-5", Some("high"), &Session::Resume("abc".into()));
        assert!(args.contains(&"--resume=abc".to_string()));
        assert!(args.contains(&"--effort=high".to_string()));
        assert!(args.contains(&"--thinking=adaptive".to_string()));
        assert!(args.contains(&"--tools=".to_string()));
        let args = arguments("claude-haiku-4-5", Some("high"), &Session::New("x".into()));
        assert!(args.contains(&"--session-id=x".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("--effort") || a.starts_with("--thinking")));
    }

    #[test]
    fn tools_are_offered_in_mcp_terms() {
        let tools = mcp_tools(&super::super::tool_definitions(false));
        assert!(!tools.is_empty());
        for t in &tools {
            assert!(t["name"].is_string());
            assert!(t["inputSchema"].is_object());
        }
    }

    #[test]
    fn errors_name_the_cause() {
        let e = result_error(&json!({ "is_error": true, "result": "Not logged in · Please run /login" }), None);
        assert!(e.to_string().contains("/login"));
        let e = result_error(&json!({ "is_error": true, "terminal_reason": "aborted_streaming" }), None);
        assert_eq!(e.to_string(), "Interrompido.");
        let e = result_error(&json!({ "is_error": true, "result": "x", "api_error_status": 429 }), None);
        assert!(e.to_string().starts_with("limite"));
    }

    #[test]
    fn earlier_conversation_is_text() {
        let messages = vec![
            json!({ "role": "user", "content": [{ "type": "text", "text": "liste os arquivos" }] }),
            json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "t1", "name": "bash", "input": { "command": "ls" } }] }),
            json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": [{ "type": "text", "text": "a.txt" }] }] }),
            json!({ "role": "assistant", "content": [{ "type": "text", "text": "Há um arquivo." }] }),
        ];
        let text = earlier_conversation(&messages).unwrap();
        assert!(text.contains("User: liste os arquivos"));
        assert!(text.contains("Tool bash"));
        assert!(text.contains("ok: a.txt"));
        assert!(text.contains("Assistant: Há um arquivo."));
        assert!(earlier_conversation(&[]).is_none());
    }

    #[test]
    fn windows_npm_shims_resolve_to_the_script() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("claude.cmd");
        std::fs::write(&shim, "@echo off").unwrap();
        assert_eq!(resolve(shim.clone()).program, shim);
        let package = dir.path().join("node_modules/@anthropic-ai/claude-code");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("cli.js"), "").unwrap();
        let exe = resolve(shim);
        assert_eq!(exe.prefix.len(), 1);
        assert_eq!(PathBuf::from(&exe.prefix[0]), package.join("cli.js"));
    }
}
