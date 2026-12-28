//! `Backend::ClaudeCode`: Claude through the local CLI (`claude -p`) with its configured
//! login or provider. See `command` for the environment filter.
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
//!   With `--fork-session` it does so in a new session, and the first one stays as it was.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Mutex;
use std::task::Poll;
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use tokio::io::AsyncWrite;
use tokio::process::{Child, Command};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use super::anthropic::{adaptive_thinking, effort_supported, StreamedTurn};
use super::dispatch::{self, ToolCall};
use super::earlier::{earlier_conversation, has_note};
use super::process::{self, read_frames, version_of, Executable, Program, StderrTail};
use super::{prompt_blocks, system_prompt, tool_result, Agent, AgentEvent, ToolRunner, Usage, INTERRUPTED};
use crate::history::snapshot::LOST_PART;
use crate::protocol::Image;
use crate::tools::Outcome;

mod mcp;

use mcp::{Call, Incoming};

/// The in-process MCP server that carries our tools; the CLI names them `mcp__rcd__<tool>`.
/// Keep those names in sync with saved conversations and the CLI allowlist.
const SERVER: &str = "rcd";
const TOOL_PREFIX: &str = "mcp__rcd__";
/// Above this character limit the CLI may give the model a local file instead of the result.
pub(super) const MAX_RESULT_CHARS: usize = 50_000;
const ENTRYPOINT: &str = "remote-agent-desk";
/// Told to the user when the CLI got the conversation from `earlier_conversation`.
pub(crate) const SENT_AS_TEXT: &str =
    "O Claude Code recebeu em texto só a parte mais recente da conversa: sem imagens e com resultados longos cortados.";
/// Follows the text when it goes to a fork: the app may know more than the session does, since
/// other services could answer without it, and since a turn may have stopped before its end.
const MAY_BE_KNOWN: &str = "[Part of the text above may already be in this session. The text is the more recent record of the two, and \
     everything in it was already done: do not do any of it again because of it. What a stopped turn was doing, or an older part that \
     was cut, may be missing from both: check the current state of the remote computer before acting.]";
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
// The executable

static CLAUDE: Program = Program {
    name: "claude",
    variable: "RCD_CLAUDE_PATH",
    home: &[".local/bin", ".claude/local", ".npm-global/bin", ".bun/bin", ".volta/bin"],
    package: &["@anthropic-ai", "claude-code"],
    native: &["bin", "claude.exe"],
    script: &["cli.js"],
    found: Mutex::new(None),
};

fn command(exe: &Executable) -> Command {
    let mut c = exe.command();
    for key in INHERITED {
        c.env_remove(key);
    }
    // A custom gateway may require its own bearer token and routing headers.
    if !custom_gateway() {
        c.env_remove("ANTHROPIC_AUTH_TOKEN").env_remove("ANTHROPIC_CUSTOM_HEADERS");
    }
    c.env("CLAUDE_CODE_ENTRYPOINT", ENTRYPOINT);
    c
}

/// Where the CLI was last found, if it was.
pub(super) fn located() -> Option<Executable> {
    CLAUDE.located()
}

async fn installed() -> Result<Executable> {
    match located() {
        Some(exe) => Ok(exe),
        None => CLAUDE.search().await.ok_or_else(|| anyhow!(NOT_INSTALLED)),
    }
}

/// The models the CLI offers this account, as it lists them in its answer to `initialize`. No
/// prompt is sent, so nothing is spent and no session is created. The caller sets the timeout.
pub(super) async fn models() -> Result<Value> {
    let exe = installed().await?;
    let mut child = command(&exe)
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
pub(super) async fn version() -> Option<String> {
    let exe = CLAUDE.search().await?;
    version_of(command(&exe)).await
}

// -------------------------------------------------------------------------------------------
// The process

/// A running `claude -p` and its conversation.
pub(super) struct Process {
    child: Child,
    input: UnboundedSender<Value>,
    frames: UnboundedReceiver<Incoming>,
    stderr: StderrTail,
    model: String,
    effort: Option<String>,
}

impl Process {
    async fn spawn(system: &str, model: String, effort: Option<String>, session: &Session, tools: &Value) -> Result<Self> {
        let exe = installed().await?;
        let dir = workdir()?;
        let mut cmd = command(&exe);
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
        let stderr = StderrTail::drain(child.stderr.take().context("sem stderr")?);

        let (tx, lines) = mpsc::unbounded_channel();
        tokio::spawn(read_frames(stdout, tx));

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
        let stderr = self.stderr.text();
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
}

fn check_init(response: &Value) -> Result<()> {
    if response["subtype"] != "success" || !response["error"].is_null() {
        let error = response["error"].as_str().unwrap_or("resposta inválida");
        return Err(anyhow!("o Claude Code CLI recusou a inicialização: {error}"));
    }
    Ok(())
}

/// A new session under this ID, or an existing one to continue, there or in a copy of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Session {
    New(String),
    Resume(String),
    Fork(String),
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
    if adaptive_thinking(model) {
        // Claude 5 thinks by default but hides it; the summary is what the thread shows.
        args.push("--thinking=adaptive".into());
        args.push("--thinking-display=summarized".into());
    }
    if let Some(effort) = effort.filter(|_| effort_supported(model)) {
        args.push(format!("--effort={effort}"));
    }
    match session {
        Session::New(id) => args.push(format!("--session-id={id}")),
        Session::Resume(id) => args.push(format!("--resume={id}")),
        Session::Fork(id) => args.extend([format!("--resume={id}"), "--fork-session".into()]),
    }
    args
}

/// A fixed folder, so `--resume` finds the sessions (the CLI files them by working directory).
fn workdir() -> Result<PathBuf> {
    let dir = crate::identity::config_dir()?.join("claude-code");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

async fn write_line(stdin: &mut (impl AsyncWrite + Unpin), value: &Value) -> Result<()> {
    let written = process::write_line(stdin, value).await;
    written.context("o Claude Code CLI parou de ler a entrada")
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

/// Whether the CLI wrote that it has no such session, or that it is too old to fork one.
fn is_no_conversation(text: &str) -> bool {
    text.contains("No conversation found") || (text.contains("nknown option") && text.contains("--fork-session"))
}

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
        let started = ToolCall {
            id: call.tool_id.clone(),
            name: call.name.clone(),
            input: call.input.take(),
        };
        let running = dispatch::start(started, runner, events);
        let future = Box::pin(async move {
            tokio::time::timeout(timeout, running)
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

/// File reads next to each other run together; nothing starts before an earlier action ends, so
/// a read sees what the calls before it did. Screen reads count as actions: they update shared
/// state (element numbers and the last screenshot).
async fn next_result(pending: &mut [Pending<'_>]) -> (usize, Outcome) {
    std::future::poll_fn(|cx| {
        for (index, task) in pending.iter_mut().enumerate().take(MAX_CONCURRENT) {
            if let Poll::Ready(outcome) = std::future::Future::poll(task.future.as_mut(), cx) {
                return Poll::Ready((index, outcome));
            }
            if !matches!(task.call.name.as_str(), "read" | "list" | "grep" | "glob" | "xlsx_read") {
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
        let merged = self.messages.last().is_some_and(|m| m["role"] == "user");
        let mut earlier = if self.cli_session.is_none() || self.fork_session || merged {
            earlier_conversation(&self.messages)
        } else {
            None
        };
        // Until the CLI answers, what the app has to tell it is in the last message. The text
        // leaves it out, wherever it is.
        let noted = self.messages.last().is_some_and(has_note);
        let noted_before = self.messages.iter().any(has_note);
        self.push_user_blocks(prompt_blocks(prompt, images));
        let mut retried = false;
        loop {
            let text = earlier.as_deref().filter(|_| self.cli_session.is_none() || self.fork_session);
            let known = text.filter(|_| self.fork_session).map(|_| MAY_BE_KNOWN);
            let lost = noted || (noted_before && text.is_some());
            let context: Vec<&str> = text.into_iter().chain(known).chain(lost.then_some(LOST_PART)).collect();
            let message = user_message(prompt, images, &context);
            match self.cli_turn(message, runner, events).await {
                Err(e) if !retried && e.is::<NoConversation>() => {
                    retried = true;
                    self.set_cli_session(None);
                    if earlier.is_none() {
                        earlier = earlier_conversation(&self.messages[..before]);
                    }
                    if earlier.is_some() {
                        let notice = format!("A sessão anterior não foi encontrada. {SENT_AS_TEXT}");
                        let _ = events.send(AgentEvent::Notice(notice));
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
                    Some(id) if self.fork_session => Session::Fork(id.clone()),
                    Some(id) => Session::Resume(id.clone()),
                    None => Session::New(new_session_id()),
                };
                let prompt = system_prompt("Claude", &self.host);
                let p = Process::spawn(&prompt, model, effort, &session, &self.tools).await?;
                // A fork gets its ID from the CLI (see `adopt_session`).
                if let Session::New(id) = session {
                    self.cli_session = Some(id);
                }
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
                    if is_no_conversation(&error.to_string()) {
                        return Err(NoConversation.into());
                    }
                    return Err(error);
                }
                Incoming::Frame(frame) => {
                    if frame["type"] == "result" {
                        for task in pending.drain(..) {
                            self.finish_tool(&mut state, &task.call.tool_id, Outcome::err(INTERRUPTED), events);
                        }
                    }
                    if let Some(done) = self.on_frame(&mut state, frame, events)? {
                        if let Err(error) = done {
                            // The CLI writes why to stderr just before the result.
                            tokio::time::sleep(Duration::from_millis(150)).await;
                            if is_no_conversation(&process.stderr.text()) {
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
                        self.finish_tool(&mut state, &call.tool_id, Outcome::err(INTERRUPTED), events);
                    }
                }
            }
        }
        drop(pending);
        let error = process.exit_error().await;
        if is_no_conversation(&process.stderr.text()) {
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
            "system" => self.adopt_session(&frame),
            "result" => {
                self.adopt_session(&frame);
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

    /// The session the CLI says it is in. A fork takes the place of the original only when a turn
    /// ends well in it: it may not be on disk before. Until then the next process starts from the
    /// original again, and is told the rest as text.
    fn adopt_session(&mut self, frame: &Value) {
        let Some(id) = frame["session_id"].as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        let ended_well = frame["type"] == "result" && frame["is_error"] != true;
        if self.fork_session && (!ended_well || self.cli_session.as_deref() == Some(id)) {
            return;
        }
        self.cli_session = Some(id.to_string());
        self.fork_session = false;
    }

    fn finish_tool(&mut self, state: &mut TurnState, id: &str, outcome: Outcome, events: &UnboundedSender<AgentEvent>) -> Value {
        let outcome = dispatch::finish(id, outcome, MAX_RESULT_CHARS, events);
        let result = tool_result(id, &outcome);
        let mut mcp_content = vec![json!({ "type": "text", "text": outcome.output })];
        if let Some(image) = &outcome.image {
            mcp_content.push(json!({ "type": "image", "data": image.data, "mimeType": image.media_type }));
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

/// The prompt as the CLI's `user` line: images first, then the text, after what it does not
/// know of the conversation.
fn user_message(prompt: &str, images: &[Image], context: &[&str]) -> Value {
    let text = [context, &[prompt]].concat().join("\n\n");
    json!({
        "type": "user",
        "message": { "role": "user", "content": prompt_blocks(&text, images) },
        "parent_tool_use_id": null,
        "uuid": new_session_id(),
    })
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
        assert!(!args.contains(&"--fork-session".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("--effort") || a.starts_with("--thinking")));
        let args = arguments("claude-opus-5-5", None, &Session::Fork("abc".into()));
        assert!(args.ends_with(&["--resume=abc".to_string(), "--fork-session".to_string()]));
    }

    #[test]
    fn without_the_session_or_the_fork_flag_the_text_goes() {
        assert!(is_no_conversation("No conversation found with session ID: abc"));
        assert!(is_no_conversation("error: unknown option '--fork-session'"));
        assert!(!is_no_conversation("error: unknown option '--thinking-display=summarized'"));
        assert!(!is_no_conversation("To continue it here, use --fork-session"));
    }

    #[test]
    fn the_cli_gets_the_note_that_waits_for_it() {
        let text = |context: &[&str]| user_message("oi", &[], context)["message"]["content"][0]["text"].clone();
        assert_eq!(text(&[]), "oi");
        assert_eq!(text(&["before", "note"]), "before\n\nnote\n\noi");
        let message = |role: &str| json!({ "role": role, "content": [{ "type": "text", "text": LOST_PART }] });
        assert!(has_note(&message("user")) && !has_note(&message("assistant")));
        assert!(!has_note(&json!({ "role": "user", "content": LOST_PART })), "someone quoting it");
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
    fn windows_npm_shims_resolve_to_the_script() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("claude.cmd");
        std::fs::write(&shim, "@echo off").unwrap();
        assert_eq!(CLAUDE.resolve(shim.clone()).program, shim);
        let package = dir.path().join("node_modules/@anthropic-ai/claude-code");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("cli.js"), "").unwrap();
        let exe = CLAUDE.resolve(shim);
        assert_eq!(exe.prefix.len(), 1);
        assert_eq!(PathBuf::from(&exe.prefix[0]), package.join("cli.js"));
    }
}
