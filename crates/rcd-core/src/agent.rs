//! The agent loop. RemoteAgentDesk is the *harness*: the model is driven from this machine, and
//! every tool it calls is executed on the remote host through the accepted session.
//!
//! It runs one of these ways (`service` says which, and where its requests go):
//! - `Backend::ClaudeCode` (the default): the CLI uses its configured login or provider.
//!   It drives the conversation and calls our tools through an in-process MCP server (see `cli`).
//! - `Backend::Anthropic`: `round` calls the Messages API directly (see `anthropic`), billed per
//!   token to the user's API key. We request automatic prompt caching and a thinking summary,
//!   cap tool results and drop old screenshots from the history.
//! - `Backend::CodexCli`: the CLI drives the conversation on the user's ChatGPT account, with our
//!   tools as its only ones (see `codex`).
//! - `Backend::OpenAi`: `round` calls the Responses API (see `openai`), billed per token to the
//!   user's OpenAI key.
//!
//! Every way, `dispatch` turns the calls into remote operations. `Agent` holds one conversation
//! with one service; `chat` is what changes service and saves.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::controller::RemoteSession;
use crate::history::snapshot::{Conversation, Native};
use crate::protocol::{HostInfo, Image, Op};
use crate::tools::Outcome;

mod anthropic;
mod cli;
pub mod codex;
mod dispatch;
mod earlier;
pub mod models;
pub mod openai;
mod process;
mod round;
pub mod secrets;
mod service;

pub(crate) use cli::SENT_AS_TEXT;
pub(crate) use earlier::has_note;
pub use service::{AgentConfig, Backend, ClaudeSettings, Target};

pub const ANTHROPIC_API_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
/// Opus 5.5's own default on the API; `high` makes Claude think more on every request, and
/// thinking is billed as output, the dearest token.
pub const DEFAULT_EFFORT: &str = "medium";
const INTERRUPTED: &str = "[Request interrupted by user for tool use]";

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    TextDelta(String),
    /// The model started a thinking block (or the summary of one).
    ThinkingStarted,
    /// A streamed chunk of its text.
    ThinkingDelta(String),
    /// It finished the current thinking block.
    ThinkingFinished,
    ToolStarted {
        id: String,
        name: String,
        input: Value,
    },
    ToolFinished {
        id: String,
        ok: bool,
        output: String,
        /// The screenshot the model was given, if any.
        image: Option<crate::protocol::Image>,
    },
    /// Tokens of one request (one per tool round), as the API reported them.
    Usage(Usage),
    /// What the user should know of how the conversation went on, in one line.
    Notice(String),
}

/// What one request cost, in the API's terms. Input is split three ways: `input` at full price,
/// `cache_read` at a tenth, `cache_write` at 1.25 times.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    /// The part of `output` spent on reasoning, when the service says so. Not to be added to it.
    pub reasoning: u64,
}

impl Usage {
    /// Every input token, cached or not.
    pub fn total_input(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }

    pub fn add(&mut self, other: &Usage) {
        self.input += other.input;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.output += other.output;
        self.reasoning += other.reasoning;
    }

    /// Takes the fields present in a `usage` object (`message_start` has all of them,
    /// `message_delta` the running totals).
    fn merge(&mut self, usage: &Value) {
        let set = |field: &mut u64, key: &str| {
            if let Some(n) = usage[key].as_u64() {
                *field = n;
            }
        };
        set(&mut self.input, "input_tokens");
        set(&mut self.cache_read, "cache_read_input_tokens");
        set(&mut self.cache_write, "cache_creation_input_tokens");
        set(&mut self.output, "output_tokens");
    }
}

/// What a service that can be used told of itself (see `check`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ready {
    /// A CLI's.
    pub version: Option<String>,
    /// `Backend::CodexCli`: who is signed in.
    pub account: Option<codex::Account>,
    /// `Backend::CodexCli`: what `models::list` would say, asked of the same process.
    pub models: Vec<models::ModelInfo>,
}

/// Whether the service can be used as configured, without spending tokens: the CLI is installed
/// and runs, or the API accepts the key (listing models is free). The error is why not; for the
/// Codex CLI it can be a `codex::Refusal`.
pub async fn check(config: &AgentConfig) -> Result<Ready> {
    if let Some(problem) = config.problem() {
        bail!("{problem}");
    }
    match config.backend {
        Backend::ClaudeCode => {
            let version = cli::version().await;
            let version = version.context("o Claude Code CLI não foi encontrado ou não respondeu")?;
            Ok(Ready {
                version: Some(version),
                ..Ready::default()
            })
        }
        Backend::Anthropic => {
            let (base_url, key) = config.api().context("o serviço escolhido não é uma API")?;
            let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build()?;
            let url = format!("{}/v1/models?limit=1", base_url.trim_end_matches('/'));
            let request = client.get(url).header("x-api-key", key);
            let answer = request.header("anthropic-version", "2023-06-01").send().await?;
            answer.error_for_status()?;
            Ok(Ready::default())
        }
        Backend::CodexCli => config.codex().await?.ready().await,
        Backend::OpenAi => models::list(config).await.map(|_| Ready::default()),
    }
}

/// Runs remote operations; implemented by `RemoteSession`, and by fakes in tests.
pub trait ToolRunner: Send + Sync {
    fn run(&self, op: Op) -> BoxFuture<'_, Result<Outcome>>;

    /// A runner can withdraw the host's initial grant, never extend it.
    fn screen_revoked(&self) -> bool {
        false
    }
}

impl ToolRunner for RemoteSession {
    fn run(&self, op: Op) -> BoxFuture<'_, Result<Outcome>> {
        Box::pin(self.call(op))
    }

    fn screen_revoked(&self) -> bool {
        !self.screen_allowed()
    }
}

pub struct Agent {
    config: AgentConfig,
    client: reqwest::Client,
    host: HostInfo,
    tools: Value,
    /// The conversation, unless the service keeps it in terms of its own (`openai`).
    messages: Arc<Vec<Value>>,
    /// `Backend::ClaudeCode`: the running CLI, between turns.
    cli: Option<cli::Process>,
    /// `Backend::ClaudeCode`: the CLI's session holding this conversation.
    cli_session: Option<String>,
    /// `cli_session` is another conversation's, to go on from in a fork (`Index::fork_session`).
    fork_session: bool,
    /// `Backend::CodexCli`: its side of the conversation, once a prompt was meant for it.
    codex: Option<codex::Conversation>,
    /// `Backend::CodexCli`: the account of a saved conversation, until `codex` takes it.
    account: Option<codex::AccountId>,
    /// `Backend::OpenAi`: the conversation, once a prompt was sent with this key.
    openai: Option<openai::Conversation>,
    /// `Backend::OpenAi`: the items the next `openai` starts from.
    items: Arc<Vec<Value>>,
}

impl Agent {
    pub fn new(config: AgentConfig, host: &HostInfo) -> Self {
        Self {
            host: host.clone(),
            config,
            client: reqwest::Client::new(),
            tools: tool_definitions(host.screen),
            messages: Arc::default(),
            cli: None,
            cli_session: None,
            fork_session: false,
            codex: None,
            account: None,
            openai: None,
            items: Arc::default(),
        }
    }

    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    /// Between turns: what the next one runs with. The service stays the same, since the
    /// conversation is in its terms.
    pub fn set_config(&mut self, config: AgentConfig) -> Result<()> {
        if config.backend != self.config.backend {
            bail!("a conversa é de outro serviço: continue em uma cópia");
        }
        if config.target != self.config.target {
            // Another key: the next prompt makes another client.
            if let Some(openai) = self.openai.take() {
                self.items = openai.shared_items();
            }
        }
        self.config = config;
        Ok(())
    }

    /// The model in use: the chosen one, or the one the Codex CLI used when it was left to it.
    /// Empty while it is not known.
    pub fn model(&self) -> &str {
        if !self.config.model.is_empty() {
            return &self.config.model;
        }
        let used = self.codex.as_ref().and_then(codex::Conversation::sent_to);
        used.unwrap_or_default()
    }

    /// Whether the last turn ended before its prompt went anywhere, or into the conversation. The
    /// Codex CLI checks the installation and the account first; the others are just asked.
    pub fn unsent(&self) -> bool {
        let sent = self.codex.as_ref().is_some_and(|codex| codex.sent_to().is_some());
        self.config.backend == Backend::CodexCli && !sent
    }

    /// `Backend::CodexCli`: the account of the last turn, to save with the conversation.
    pub fn account(&self) -> Option<&codex::AccountId> {
        self.codex.as_ref()?.account()
    }

    /// Between turns, after someone signed in to a service: see `codex::Conversation::renew`.
    pub fn renew(&mut self) {
        if let Some(codex) = &mut self.codex {
            codex.renew();
        }
    }

    /// Model and effort can change between turns (the CLI is restarted with them, continuing
    /// its session).
    pub fn set_model(&mut self, model: String, effort: Option<String>) {
        self.config.model = model;
        self.config.effort = effort;
    }

    /// Between turns, withdraw screen access for the rest of this connection. The CLI
    /// reads the prompt and MCP tool list at startup, so resume its session in a new process.
    fn revoke_screen(&mut self) {
        if self.host.screen {
            self.host.screen = false;
            self.tools = tool_definitions(false);
            self.cli = None;
        }
    }

    /// Starts a fresh conversation on the same remote host.
    pub fn clear_history(&mut self) {
        self.messages = Arc::default();
        self.cli = None;
        self.cli_session = None;
        self.fork_session = false;
        self.forget_thread();
        self.openai = None;
        self.items = Arc::default();
    }

    /// The Codex CLI's thread knows a conversation that is no longer this one.
    fn forget_thread(&mut self) {
        self.account = None;
        if let Some(codex) = &mut self.codex {
            codex.reset();
        }
    }

    /// The conversation so far, to save or to copy to another service: in the terms
    /// `history::transcript` reads, and in the service's own.
    pub fn conversation(&self) -> (Arc<Vec<Value>>, Native) {
        let native = self.native();
        let messages = match &native {
            Native::OpenAi { input } => Arc::new(openai::messages(input)),
            _ => self.shared_messages(),
        };
        (messages, native)
    }

    /// The conversation in the service's own terms, shared as in `shared_messages`.
    pub fn native(&self) -> Native {
        match self.config.backend {
            Backend::ClaudeCode => Native::ClaudeCode,
            Backend::Anthropic => Native::Anthropic,
            Backend::CodexCli => Native::CodexCli,
            Backend::OpenAi => {
                let started = self.openai.as_ref().map(openai::Conversation::shared_items);
                Native::OpenAi {
                    input: started.unwrap_or_else(|| self.items.clone()),
                }
            }
        }
    }

    /// How many messages `conversation` gives.
    pub fn message_count(&self) -> usize {
        match self.native() {
            Native::OpenAi { input } => openai::message_count(&input),
            _ => self.messages.len(),
        }
    }

    /// Continues a saved conversation of this same service, from its own state. `note` goes to
    /// the model before the next prompt, and `history::transcript` leaves it out.
    pub fn resume(&mut self, conversation: Conversation, note: Option<&str>) -> Result<()> {
        if conversation.native.as_ref().map(Native::backend) != Some(self.config.backend) {
            bail!("a conversa é de outro serviço: continue em uma cópia");
        }
        self.clear_history();
        if let Some(Native::OpenAi { input }) = conversation.native {
            self.items = input;
            Arc::make_mut(&mut self.items).extend(note.map(openai::note));
            return Ok(());
        }
        self.messages = Arc::new(conversation.messages);
        if self.config.backend == Backend::ClaudeCode {
            self.cli_session = conversation.index.meta.cli_session;
            self.fork_session = conversation.index.fork_session;
        }
        self.account = conversation.index.account;
        if let Some(note) = note {
            // After the results: the Messages API wants them first.
            self.close_dangling_tool_calls();
            self.push_user_blocks(vec![json!({ "type": "text", "text": note })]);
        }
        Ok(())
    }

    /// The conversation so far with a Claude service, in the Messages API's terms (see
    /// `conversation`).
    pub fn messages(&self) -> &[Value] {
        &self.messages
    }

    /// Share a snapshot with a blocking writer. Finish the save before the next mutation
    /// so the agent retains sole ownership and can keep appending in place.
    pub fn shared_messages(&self) -> Arc<Vec<Value>> {
        self.messages.clone()
    }

    fn messages_mut(&mut self) -> &mut Vec<Value> {
        Arc::make_mut(&mut self.messages)
    }

    /// Continues a saved conversation (see `history`). A tool round cut short when it was saved
    /// is answered as interrupted before the next prompt.
    pub fn restore(&mut self, messages: Vec<Value>) {
        self.messages = Arc::new(messages);
        self.cli = None;
        self.cli_session = None;
        self.fork_session = false;
        self.forget_thread();
    }

    /// `Backend::ClaudeCode`: the CLI session that holds this conversation (saved with it, see
    /// `history`), so a reopened conversation continues there.
    pub fn cli_session(&self) -> Option<&str> {
        self.cli_session.as_deref()
    }

    /// Whether `cli_session` is still that of the conversation this one was made from.
    pub fn forks_session(&self) -> bool {
        self.fork_session
    }

    /// After `restore`: the conversation's CLI session, if it had one.
    pub fn set_cli_session(&mut self, session: Option<String>) {
        if self.cli_session != session {
            self.cli = None;
        }
        self.cli_session = session;
        self.fork_session = false;
    }

    /// One user prompt, with the images attached to it, through every tool round, until the
    /// model ends its turn.
    ///
    /// Cancelling (dropping the future) is safe: the conversation only grows at points where it
    /// is valid, and an interrupted tool round is repaired before the next prompt.
    pub async fn run_turn(
        &mut self,
        prompt: &str,
        images: &[Image],
        runner: &dyn ToolRunner,
        events: &UnboundedSender<AgentEvent>,
    ) -> Result<()> {
        if let Some(reason) = self.config.blocked() {
            bail!("{reason}");
        }
        if runner.screen_revoked() {
            self.revoke_screen();
        }
        match self.config.backend {
            Backend::ClaudeCode => self.run_turn_cli(prompt, images, runner, events).await,
            Backend::Anthropic => {
                self.set_cli_session(None);
                self.close_dangling_tool_calls();
                self.push_user_blocks(prompt_blocks(prompt, images));
                round::run(&mut anthropic::Messages(self), anthropic::MAX_RESULT_CHARS, runner, events).await
            }
            Backend::OpenAi => {
                let (model, effort) = (self.config.model.clone(), self.config.effort.clone());
                let openai = match &mut self.openai {
                    Some(openai) => openai,
                    none => {
                        let client = openai::client(&self.config)?;
                        let mut new = openai::Conversation::new(client, &self.host, model.clone(), effort.clone());
                        new.restore(std::mem::take(&mut self.items));
                        none.insert(new)
                    }
                };
                openai.set_model(model, effort);
                openai.run_turn(prompt, images, runner, events).await
            }
            Backend::CodexCli => {
                self.close_dangling_tool_calls();
                if let Some(conversation) = &mut self.codex {
                    conversation.begin();
                }
                let codex = self.config.codex().await?;
                let conversation = match &mut self.codex {
                    Some(conversation) => {
                        conversation.set_codex(codex);
                        conversation
                    }
                    none => none.insert(codex::Conversation::new(codex, &self.host)),
                };
                if let Some(account) = self.account.take() {
                    conversation.set_account(account);
                }
                let prompt = codex::Prompt {
                    text: prompt,
                    images,
                    model: &self.config.model,
                    effort: self.config.effort.as_deref(),
                };
                let messages = Arc::make_mut(&mut self.messages);
                conversation.run_turn(prompt, messages, runner, events).await
            }
        }
    }

    /// After a cancelled tool round the history ends with `tool_use` blocks that have no
    /// results, which no Messages endpoint accepts; answer them as interrupted.
    fn close_dangling_tool_calls(&mut self) {
        // Concurrent tools may have returned only some of the results before cancellation.
        let (last, answered): (&Value, &[Value]) = match self.messages.as_slice() {
            [.., last] if last["role"] == "assistant" => (last, &[]),
            [.., last, user] if last["role"] == "assistant" && user["role"] == "user" => {
                let Some(blocks) = user["content"].as_array() else { return };
                (last, blocks.as_slice())
            }
            _ => return,
        };
        let ids: Vec<String> = last["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == "tool_use")
            .filter_map(|b| b["id"].as_str())
            .filter(|id| !answered.iter().any(|r| r["tool_use_id"] == *id))
            .map(String::from)
            .collect();
        if ids.is_empty() {
            return;
        }
        // Claude Code's words, which the model knows.
        let results = ids
            .into_iter()
            .map(|id| json!({ "type": "tool_result", "tool_use_id": id, "is_error": true, "content": [{ "type": "text", "text": INTERRUPTED }] }))
            .collect();
        self.push_user_blocks(results);
    }

    /// Appends to the trailing user message if there is one (a prompt after a cancelled
    /// request), so roles keep alternating.
    fn push_user_blocks(&mut self, blocks: Vec<Value>) {
        if let Some(last) = self.messages_mut().last_mut() {
            if last["role"] == "user" {
                if let Some(content) = last["content"].as_array_mut() {
                    content.extend(blocks);
                    return;
                }
            }
        }
        self.messages_mut().push(json!({ "role": "user", "content": blocks }));
    }
}

/// A prompt as user content: the images first, as the vision docs advise, then the text.
fn prompt_blocks(prompt: &str, images: &[Image]) -> Vec<Value> {
    let mut blocks: Vec<Value> = images
        .iter()
        .map(|image| json!({ "type": "image", "source": { "type": "base64", "media_type": image.media_type, "data": image.data } }))
        .collect();
    if !prompt.trim().is_empty() || blocks.is_empty() {
        blocks.push(json!({ "type": "text", "text": prompt }));
    }
    blocks
}

/// A finished call as user content.
fn tool_result(id: &str, outcome: &Outcome) -> Value {
    let mut content = vec![json!({ "type": "text", "text": outcome.output })];
    if let Some(image) = &outcome.image {
        content.push(json!({
            "type": "image",
            "source": { "type": "base64", "media_type": image.media_type, "data": image.data },
        }));
    }
    let mut result = json!({ "type": "tool_result", "tool_use_id": id, "content": content });
    if !outcome.ok {
        result["is_error"] = json!(true);
    }
    result
}

/// `assistant` is who the model is told it is.
pub fn system_prompt(assistant: &str, host: &HostInfo) -> String {
    format!(
        "You are {assistant}, working through RemoteAgentDesk. You run on the user's machine, but every tool you have \
         acts on a REMOTE computer that its owner has allowed you to use:\n\n\
         - Remote computer: {name} (ID {id})\n\
         - Operating system: {os}\n\
         - Working directory: {root}\n\
         - Shell used by the bash tool: {shell}\n\n\
         Relative paths resolve against the working directory. Each bash call is a fresh process that starts in the \
         working directory; `cd` and environment changes do not persist between calls. Write commands for the remote \
         operating system and shell above, not for the user's machine.\n\n\
         Read a file before editing it, and prefer `edit` with an exact snippet over rewriting whole files. Interactive \
         programs (editors, pagers, prompts) cannot be driven through bash; use non-interactive flags. Everything you do \
         is shown live to the remote computer's owner, who can end the session at any time.\n\n\
         Find things with grep and glob rather than reading or listing everything. Office files and images need \
         no other program: read shows images to you, Word and PDF as text; xlsx_read/xlsx_write and docx_write read and change workbooks \
         and documents in place.\n\n\
         The person you talk to chooses the access mode: usually full access, or a narrower one (read only, or changes \
         in the working directory), which the remote computer enforces. When a tool is refused because of it, do not look \
         for a way around: say what you need and ask them to change the mode.\n\n\
         Tool results over 50,000 characters are cut in the middle, and every result stays in the \
         conversation: read large files in parts (offset/limit) and filter command output (grep, Select-String, \
         head) instead of printing everything.\n\n\
         {powershell}Reply in the language the user writes in.{screen}",
        powershell = powershell_prompt(&host.shell),
        screen = if host.screen { SCREEN_PROMPT } else { "" },
        name = host.name,
        id = crate::identity::format_id(&host.id),
        os = host.os,
        root = host.root,
        shell = host.shell,
    )
}

/// How to write commands for a Windows host (`HostInfo::shell`; plain `powershell` from hosts
/// older than `powershell`, which run Windows PowerShell).
fn powershell_prompt(shell: &str) -> String {
    let shell = shell.to_lowercase();
    if !shell.contains("powershell") {
        return String::new();
    }
    let core = shell.contains("powershell 7");
    // By name in 5.1; PowerShell 7 dropped that name's meaning and takes a code page.
    let ansi = if core { "1252" } else { "Default" };
    let version = if core {
        ""
    } else {
        "- This is Windows PowerShell 5.1: `&&`, `||`, `??`, `?.` and `a ? b : c` are syntax errors there. Use `;` and \
         `if`, and check `$LASTEXITCODE` after a program.\n"
    };
    format!(
        "Writing PowerShell for this computer:\n\
         {version}\
         - The bash tool takes a whole script, of any length, as `command`. Do not save a .ps1 only to run it, and do \
         not wrap commands in `powershell -Command` or `-File`.\n\
         - To run a script file that is there already: `& '.\\folder\\name.ps1' -Param value`. A bare `name.ps1` is not \
         looked up in the current folder.\n\
         - Quote every path, in single quotes when it has no variable, and use -LiteralPath for names with [ ]. Use \
         `$env:USERPROFILE` and `[Environment]::GetFolderPath('Desktop')` instead of guessing a folder: Desktop and \
         Documents are often inside OneDrive, and their names may be translated.\n\
         - Read text files with the read tool, which recognizes their encoding. Get-Content assumes UTF-8 here: if \
         accents come out as `�`, the file is ANSI, so pass `-Encoding {ansi}`, also when writing it back.\n\
         - Prefer edit for existing files. With Add-Content, specify the original encoding explicitly, including \
         -Encoding UTF8 for BOM-less UTF-8 or -Encoding {ansi} for ANSI.\n\
         - In double quotes write `${{name}}:` when a colon follows a variable. The escape character is the backtick, \
         not the backslash.\n\
         - After an error, read the line and column it names and fix that; do not resend the same script.\n\n"
    )
}

/// Added when the host allowed screen control, which accepting in the app does. Text first keeps
/// it cheap: an element list is a few hundred tokens, a screenshot about 1,300, and every one
/// stays in the conversation.
const SCREEN_PROMPT: &str = "\n\n\
    The remote computer's owner also allowed you to see its screen and use its mouse and keyboard, for \
    programs that have no command line. Prefer bash when a command can do the job. For windows:\n\
    - Start with screen_state: it lists the open windows and the numbered elements of the focused one, as \
      text. Act on elements by number with screen_act, and batch the steps of one form into one call.\n\
    - screen_act answers with what changed, so you rarely need to read the window again.\n\
    - To start a program, or open a file or URL in its program, use screen_act's open action, not bash: \
      it finds programs by their usual name (\"Excel\", \"Calculadora\") and waits for the window.\n\
    - Take a screenshot only when the elements do not show what you need (games, canvases, images, apps \
      that list nothing). Screenshots are costly; to read small text, zoom into a region of the last one \
      instead of taking another.\n\
    - Windows' administrator prompt (UAC) and the lock screen cannot be controlled: ask the remote owner \
      to click Yes or unlock, and wait.\n\
    - The owner may be using the computer too; do not fight for the mouse, and stop if asked.";

/// The tools offered to the model: the screen ones only when the host allowed them. Names and
/// formats follow DeepSeek Harness's (see `tools.rs`).
pub fn tool_definitions(screen: bool) -> Value {
    let mut tools = file_tool_definitions();
    if screen {
        if let (Some(all), Value::Array(more)) = (tools.as_array_mut(), screen_tool_definitions()) {
            all.extend(more);
        }
    }
    tools
}

/// The screen tools; their inputs map onto `Op::ScreenState`, `Op::Screenshot` and
/// `Op::ScreenAct` (`protocol::ScreenAction`).
fn screen_tool_definitions() -> Value {
    let target = json!({
        "element": { "type": "integer", "description": "Element number from the latest screen_state." },
        "x": { "type": "integer", "description": "x in the last screenshot (with y), when there is no element." },
        "y": { "type": "integer" }
    });
    let with_target = |extra: Value| {
        let mut props = target.clone();
        if let (Some(p), Value::Object(e)) = (props.as_object_mut(), extra) {
            p.extend(e);
        }
        props
    };
    json!([
        {
            "name": "screen_state",
            "description": "List the open windows on the remote computer and the numbered elements (buttons, fields, checkboxes, menu items, text) of the focused window or of `window`. Cheap text; use it before acting. Numbers stay the same while an element is unchanged.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "window": { "type": "string", "description": "Part of the title or app name of the window to read (default: the focused one). Reading does not bring it to the front." },
                    "query": { "type": "string", "description": "Only list elements whose name, role or value contains this." }
                }
            }
        },
        {
            "name": "screenshot",
            "description": "Picture of the remote screen (the one with the focused window), at most 1280x800. Costs about 1,300 tokens: use only when screen_state does not show what you need. With `region`, returns that part of the last screenshot at full resolution, to read small text cheaply.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "region": { "type": "array", "items": { "type": "integer" }, "minItems": 4, "maxItems": 4, "description": "[x1, y1, x2, y2] in the last screenshot." }
                }
            }
        },
        {
            "name": "screen_act",
            "description": "Act on the remote screen: the actions run in order, then it answers with the elements that changed in the focused window. Batch the steps of a form into one call. Targets are element numbers from screen_state (clicked through accessibility, so covered windows work and the pointer stays put), or x/y in the last screenshot (real mouse).",
            "input_schema": {
                "type": "object",
                "properties": {
                    "actions": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "anyOf": [
                                { "type": "object", "description": "Click an element or point.", "properties": with_target(json!({
                                    "action": { "const": "click" },
                                    "button": { "enum": ["left", "right", "middle"] },
                                    "clicks": { "type": "integer", "minimum": 1, "maximum": 3, "description": "2 for a double click." }
                                })), "required": ["action"] },
                                { "type": "object", "description": "Move the pointer without clicking (to open hover menus or tooltips).", "properties": with_target(json!({
                                    "action": { "const": "move" }
                                })), "required": ["action"] },
                                { "type": "object", "description": "Open a program by name (Excel, Calculadora, Visual Studio Code), a file or folder path in its default program, or a URL; waits for the window and brings it to the front.", "properties": {
                                    "action": { "const": "open" },
                                    "target": { "type": "string" }
                                }, "required": ["action", "target"] },
                                { "type": "object", "description": "Type text (newlines press Enter); clicks `element` first when given.", "properties": {
                                    "action": { "const": "type" },
                                    "text": { "type": "string" },
                                    "element": { "type": "integer" }
                                }, "required": ["action", "text"] },
                                { "type": "object", "description": "Press a key or combination: enter, tab, esc, ctrl+s, alt+f4, cmd+space (cmd/win = Command on macOS, Windows key on Windows).", "properties": {
                                    "action": { "const": "key" },
                                    "keys": { "type": "string" }
                                }, "required": ["action", "keys"] },
                                { "type": "object", "description": "Scroll, over an element or point if given.", "properties": with_target(json!({
                                    "action": { "const": "scroll" },
                                    "direction": { "enum": ["up", "down", "left", "right"] },
                                    "amount": { "type": "integer", "minimum": 1, "maximum": 30, "description": "Wheel notches (default 3)." }
                                })), "required": ["action", "direction"] },
                                { "type": "object", "description": "Drag with the left button between two points of the last screenshot.", "properties": {
                                    "action": { "const": "drag" },
                                    "from": { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                                    "to": { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 }
                                }, "required": ["action", "from", "to"] },
                                { "type": "object", "description": "Bring the window whose title or app contains `window` to the front.", "properties": {
                                    "action": { "const": "focus" },
                                    "window": { "type": "string" }
                                }, "required": ["action", "window"] },
                                { "type": "object", "description": "Wait for the interface (installers, loading), at most 10000 ms.", "properties": {
                                    "action": { "const": "wait" },
                                    "ms": { "type": "integer", "minimum": 1, "maximum": 10000 }
                                }, "required": ["action", "ms"] }
                            ]
                        }
                    }
                },
                "required": ["actions"]
            }
        }
    ])
}

fn file_tool_definitions() -> Value {
    json!([
        {
            "name": "read",
            "description": "Read a file on the remote computer. Returns numbered lines (`N: text`). Without offset/limit it returns up to 2000 lines from the start; for large files, read a window with offset (1-based first line) and limit. Reading a directory lists it. Image files (PNG, JPEG, GIF, WebP, BMP, TIFF) come back as the image itself, which you see; large ones are scaled down, and the result says how to map coordinates back. Word (.docx) and PDF files come back as their text (headings as #, table rows as | a | b |, PDF pages marked); a workbook (.xlsx) as its sheets and first rows, as xlsx_read does.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, absolute or relative to the working directory." },
                    "offset": { "type": "integer", "minimum": 1, "description": "First line to read (1-based)." },
                    "limit": { "type": "integer", "minimum": 1, "description": "Number of lines to read." }
                },
                "required": ["path"]
            }
        },
        {
            "name": "write",
            "description": "Create or overwrite a file on the remote computer with the given content. Parent directories are created. Prefer edit for changes to existing files.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, absolute or relative to the working directory." },
                    "content": { "type": "string", "description": "The complete new file content." }
                },
                "required": ["path", "content"]
            }
        },
        {
            "name": "edit",
            "description": "Replace an exact snippet in a file on the remote computer. old_string must match the file exactly (without the `N: ` line-number prefixes shown by read) and occur once, unless replace_all is true.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, absolute or relative to the working directory." },
                    "old_string": { "type": "string", "description": "Exact text to replace." },
                    "new_string": { "type": "string", "description": "Replacement text." },
                    "replace_all": { "type": "boolean", "description": "Replace every occurrence instead of exactly one." }
                },
                "required": ["path", "old_string", "new_string"]
            }
        },
        {
            "name": "bash",
            "description": "Run a non-interactive shell command on the remote computer, in the working directory, and return its stdout, stderr and exit code. Uses the remote shell named in the system prompt (PowerShell on Windows). The command can be a whole multi-line script; it is run exactly as written, with no extra quoting or escaping needed.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "The command to run." },
                    "timeout_ms": { "type": "integer", "minimum": 1000, "maximum": 600000, "description": "Request termination of the managed process tree after this many milliseconds (default 120000). Processes outside it may continue." }
                },
                "required": ["command"]
            }
        },
        {
            "name": "list",
            "description": "List a directory on the remote computer. Directories end with /.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Directory path, absolute or relative to the working directory (default: the working directory)." }
                }
            }
        },
        {
            "name": "grep",
            "description": "Search file contents on the remote computer with a regular expression. Returns `path:line: text` for each match, paths relative to `path`. Skips hidden files, binary files (so .xlsx, .docx and .pdf are not searched: use xlsx_read with query, or read) and what .gitignore excludes. Much cheaper than reading files to find something.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Regular expression (Rust syntax), or plain text with literal." },
                    "path": { "type": "string", "description": "Directory to search (default: the working directory)." },
                    "include": { "type": "string", "description": "Only files matching this glob, such as *.rs or src/**/*.ts." },
                    "literal": { "type": "boolean", "description": "Treat pattern as plain text." },
                    "ignore_case": { "type": "boolean" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "Maximum matches (default 100)." }
                },
                "required": ["pattern"]
            }
        },
        {
            "name": "glob",
            "description": "Find files on the remote computer by name pattern, newest first. A pattern without / matches names in any folder (*.xlsx); with / it matches paths (src/**/*.rs). Skips hidden files and what .gitignore excludes.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "path": { "type": "string", "description": "Directory to search (default: the working directory)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "Maximum paths (default 200)." }
                },
                "required": ["pattern"]
            }
        },
        {
            "name": "xlsx_read",
            "description": "Read an Excel workbook (.xlsx, .xlsm) on the remote computer: its sheets with their used ranges, then the cells of a range, one line per row, each cell with its address (`B2: 31`; a formula as `C2: =B2*2 → 62`, with its last calculated value). Without range: the first 60 rows. With query: every cell containing that text, in all sheets or in `sheet`. Use the addresses to edit with xlsx_write.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "sheet": { "type": "string", "description": "Sheet name (default: the first)." },
                    "range": { "type": "string", "description": "A1 notation: A1:F40, B2, or whole columns A:C." },
                    "query": { "type": "string", "description": "Find the cells containing this text." }
                },
                "required": ["path"]
            }
        },
        {
            "name": "xlsx_write",
            "description": "Set cells of an Excel workbook (.xlsx) on the remote computer and save it, keeping everything else (formatting, other sheets, charts). Creates the file, or the sheet, when missing. Values: text, numbers, true/false, formulas as \"=SUM(B2:B9)\" (prefer formulas to computed numbers so the sheet stays live), or null to clear. Formulas are calculated when the file is opened in Excel. If the workbook is open in Excel, close it first or Excel may overwrite the change.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "sheet": { "type": "string", "description": "Sheet name (default: the first; created if missing)." },
                    "cells": { "type": "object", "description": "Address to value, such as {\"A1\": \"Total\", \"B1\": \"=SUM(B2:B9)\", \"C3\": 12.5, \"D4\": null}.", "additionalProperties": true }
                },
                "required": ["path", "cells"]
            }
        },
        {
            "name": "docx_write",
            "description": "Write a Word document (.docx) on the remote computer. create: a new file (never overwrites). append: add paragraphs at the end, in the document's own heading styles. replace: change text inside one paragraph, keeping the rest of the document (tables, images, formatting) untouched; read the document first and copy old_text exactly. In content, each line is a paragraph; # , ## , ### make headings and - makes a bullet.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "mode": { "enum": ["create", "append", "replace"] },
                    "content": { "type": "string", "description": "The paragraphs to write, or for replace the new text (one line)." },
                    "old_text": { "type": "string", "description": "For replace: text inside the one paragraph to change." }
                },
                "required": ["path", "mode", "content"]
            }
        },
        {
            "name": "todo",
            "description": "Keep a short checklist for a task with several steps, shown to the user. Send the whole list each time, with each item's status; mark an item in_progress before starting it and done right after. Skip it for simple one-step tasks.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": { "type": "string" },
                                "status": { "enum": ["pending", "in_progress", "done"] }
                            },
                            "required": ["content", "status"]
                        }
                    }
                },
                "required": ["items"]
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::anthropic::PRUNED_SCREENSHOT;
    use super::*;

    fn agent(backend: Backend) -> Agent {
        let host = HostInfo {
            id: "123456789".into(),
            name: "pc".into(),
            os: "Windows".into(),
            root: "C:\\".into(),
            shell: "powershell".into(),
            screen: true,
        };
        let config = AgentConfig {
            backend,
            target: Target::Http {
                base_url: String::new(),
                api_key: None,
            },
            model: DEFAULT_MODEL.into(),
            effort: None,
        };
        Agent::new(config, &host)
    }

    #[test]
    fn screen_revocation_preserves_the_conversation() {
        for backend in [Backend::Anthropic, Backend::ClaudeCode] {
            let mut agent = agent(backend);
            screenshot_round(&mut agent, 1);
            agent.set_cli_session(Some("session".into()));
            let messages = agent.shared_messages();
            assert_eq!(agent.tools, tool_definitions(true));
            assert!(system_prompt("Claude", &agent.host).ends_with(SCREEN_PROMPT));
            agent.revoke_screen();
            agent.revoke_screen();
            let body = agent.request_body();
            assert_eq!(body["tools"], tool_definitions(false));
            assert!(!body["system"].as_str().unwrap().contains("screen_state"));
            assert_eq!(agent.cli_session(), Some("session"));
            assert!(Arc::ptr_eq(&messages, &agent.shared_messages()));
        }
    }

    #[test]
    fn attached_images_come_before_the_prompt() {
        let image = Image {
            media_type: "image/jpeg".into(),
            data: "abc".into(),
        };
        let blocks = prompt_blocks("o que é isto?", std::slice::from_ref(&image));
        assert_eq!(
            blocks,
            [
                json!({ "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": "abc" } }),
                json!({ "type": "text", "text": "o que é isto?" }),
            ]
        );
        // An image alone is a prompt too; nothing at all is still a (blank) text.
        assert_eq!(prompt_blocks("  ", std::slice::from_ref(&image)).len(), 1);
        assert_eq!(prompt_blocks("", &[]), [json!({ "type": "text", "text": "" })]);
    }

    #[test]
    fn a_restored_conversation_continues_where_it_stopped() {
        let mut first = agent(Backend::Anthropic);
        first.push_user_blocks(prompt_blocks("oi", &[]));
        first
            .messages_mut()
            .push(json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "t1", "name": "read", "input": {} }] }));
        let saved = first.messages().to_vec();

        let mut second = agent(Backend::Anthropic);
        second.restore(saved.clone());
        assert_eq!(second.messages(), saved.as_slice());
        // The tool call that never got its result is closed before the next prompt.
        second.close_dangling_tool_calls();
        assert_eq!(second.messages().last().unwrap()["content"][0]["tool_use_id"], "t1");
    }

    #[test]
    fn a_note_reaches_the_model_and_not_the_thread() {
        use crate::history::snapshot::{Index, LOST_PART};
        use crate::history::{transcript, SessionMeta};

        for backend in [Backend::Anthropic, Backend::ClaudeCode, Backend::CodexCli] {
            let mut agent = agent(backend);
            let meta = SessionMeta::new(&agent.host, "oi", 0, "m");
            let native = Some(agent.conversation().1);
            let saved = Conversation {
                index: Index::new(meta, backend, None),
                messages: vec![
                    json!({ "role": "user", "content": "oi" }),
                    json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "t1", "name": "read", "input": {} }] }),
                ],
                native,
                recovered: true,
            };
            let other = Conversation {
                native: Some(Native::OpenAi { input: Arc::default() }),
                ..saved.clone()
            };
            assert!(agent.resume(other, None).is_err());
            let shown = transcript(&saved.messages).len();
            agent.resume(saved, Some(LOST_PART)).unwrap();
            let last = &agent.messages()[2]["content"];
            assert_eq!(last[0]["tool_use_id"], "t1", "the results come first");
            assert_eq!(last[1]["text"], LOST_PART);
            assert_eq!(transcript(agent.messages()).len(), shown);
        }
    }

    fn screenshot_round(agent: &mut Agent, n: usize) {
        let id = format!("toolu_{n}");
        agent
            .messages_mut()
            .push(json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": id, "name": "screenshot", "input": {} }] }));
        agent.messages_mut().push(
            json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": id, "content": [
            { "type": "text", "text": "Screenshot" },
            { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": format!("img{n}") } },
        ] }] }),
        );
    }

    fn images(agent: &Agent) -> Vec<String> {
        agent
            .messages
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .flat_map(|r| r["content"].as_array().cloned().unwrap_or_default())
            .filter(|p| p["type"] == "image")
            .map(|p| p["source"]["data"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    #[test]
    fn old_screenshots_leave_the_api_history_in_batches() {
        let mut api = agent(Backend::Anthropic);
        for n in 0..7 {
            screenshot_round(&mut api, n);
        }
        api.prune_old_screenshots();
        assert_eq!(
            images(&api).len(),
            7,
            "below keep + batch nothing changes, so the cache keeps hitting"
        );
        screenshot_round(&mut api, 7);
        api.prune_old_screenshots();
        assert_eq!(images(&api), ["img5", "img6", "img7"]);
        let first = &api.messages[1]["content"][0]["content"];
        assert_eq!(first[0]["text"], "Screenshot", "the caption stays");
        assert_eq!(first[1], json!({ "type": "text", "text": PRUNED_SCREENSHOT }));

        // The CLI keeps its own context; what is saved here stays whole.
        let mut cli = agent(Backend::ClaudeCode);
        for n in 0..12 {
            screenshot_round(&mut cli, n);
        }
        cli.prune_old_screenshots();
        assert_eq!(images(&cli).len(), 12);
    }

    #[test]
    fn interrupted_parallel_calls_keep_completed_results() {
        let mut agent = agent(Backend::Anthropic);
        agent.restore(vec![
            json!({ "role": "assistant", "content": [
                { "type": "tool_use", "id": "slow", "name": "list" },
                { "type": "tool_use", "id": "fast", "name": "list" }
            ] }),
            json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "fast", "content": "ok" }] }),
        ]);
        agent.close_dangling_tool_calls();
        agent.close_dangling_tool_calls();
        let results = agent.messages()[1]["content"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["content"], "ok");
        assert_eq!(results[1]["tool_use_id"], "slow");
        assert_eq!(results[1]["is_error"], true);
    }

    #[test]
    fn saving_shares_the_history_until_the_writer_finishes() {
        let mut agent = agent(Backend::Anthropic);
        for n in 0..8 {
            screenshot_round(&mut agent, n);
        }
        let snapshot = agent.shared_messages();
        assert_eq!(snapshot.as_ptr(), agent.messages().as_ptr());
        // The image of round 5, inside its tool result: the oldest one that pruning keeps.
        let result = &snapshot[11]["content"][0]["content"];
        let data = result[1]["source"]["data"].as_str().unwrap().as_ptr();
        drop(snapshot);
        agent.prune_old_screenshots();
        assert_eq!(images(&agent), ["img5", "img6", "img7"]);
        let result = &agent.messages()[11]["content"][0]["content"];
        let retained = result[1]["source"]["data"].as_str().unwrap();
        assert_eq!(retained.as_ptr(), data);
    }

    #[test]
    fn reasoning_is_part_of_the_output() {
        let mut total: Usage = serde_json::from_str(r#"{"input":0,"output":0}"#).unwrap();
        assert_eq!(total, Usage::default(), "saved before reasoning was counted");
        total.add(&Usage {
            input: 60,
            cache_read: 40,
            output: 25,
            reasoning: 10,
            ..Usage::default()
        });
        assert_eq!((total.total_input() + total.output, total.reasoning), (125, 10));
    }

    struct NoTools;

    impl ToolRunner for NoTools {
        fn run(&self, op: Op) -> BoxFuture<'_, Result<Outcome>> {
            panic!("nothing should run: {op:?}")
        }
    }

    #[tokio::test]
    async fn a_blocked_service_leaves_the_conversation_alone() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for backend in [Backend::ClaudeCode, Backend::Anthropic, Backend::CodexCli, Backend::OpenAi] {
            let mut agent = agent(backend);
            agent.config.target = Target::Blocked("motivo".into());
            agent.set_cli_session(Some("session".into()));
            let error = agent.run_turn("oi", &[], &NoTools, &tx).await.unwrap_err();
            assert_eq!(error.to_string(), "motivo");
            assert_eq!(check(&agent.config).await.unwrap_err().to_string(), "motivo");
            assert_eq!(models::list(&agent.config).await.unwrap_err().to_string(), "motivo");
            assert!(agent.messages().is_empty() && rx.try_recv().is_err());
            assert_eq!(agent.cli_session(), Some("session"));
        }
    }

    #[test]
    fn windows_hosts_get_the_powershell_rules_of_their_version() {
        assert_eq!(powershell_prompt("/bin/zsh"), "");
        for old in ["powershell", "Windows PowerShell 5.1"] {
            let prompt = powershell_prompt(old);
            assert!(prompt.contains("syntax errors there"), "{old}");
            assert!(prompt.contains("Add-Content"), "{old}");
            assert!(prompt.contains("-Encoding Default for ANSI"), "{old}");
        }
        let new = powershell_prompt("PowerShell 7 (pwsh)");
        assert!(new.contains("-Encoding UTF8 for BOM-less UTF-8 or -Encoding 1252 for ANSI"));
        assert!(
            !new.contains("5.1") && new.contains("${name}:") && new.contains(r"'.\folder\name.ps1'"),
            "{new}"
        );
    }
}
