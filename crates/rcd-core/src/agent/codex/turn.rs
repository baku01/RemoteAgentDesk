//! A conversation with the Codex CLI: one app-server thread, kept between turns while all goes
//! well, and what happens during each turn.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use tokio::runtime::Handle;
use tokio::sync::mpsc::UnboundedSender;

use super::account::{self, Account};
use super::context;
use super::models::{self, Model};
use super::output::{Output, Totals};
use super::tools::{self, Tools};
use super::transport::{redact, Connection, Incoming};
use super::{Codex, Refusal};
use crate::agent::dispatch::{self, ToolCall};
use crate::agent::{prompt_blocks, tool_result, AgentEvent, ToolRunner, INTERRUPTED};
use crate::protocol::{HostInfo, Image};
use crate::tools::Outcome;

/// OpenAI's own service in the CLI's configuration; the ChatGPT login is only for it.
const PROVIDER: &str = "openai";
/// What `turn/start` takes, in characters.
const MAX_INPUT_CHARS: usize = 1 << 20;
/// Of a tool result, as with the Claude Code CLI.
const MAX_RESULT_CHARS: usize = 50_000;

/// What the user asks for in one turn.
#[derive(Debug, Clone, Copy)]
pub struct Prompt<'a> {
    pub text: &'a str,
    pub images: &'a [Image],
    /// One of `Codex::models`; empty for the one the CLI recommends.
    pub model: &'a str,
    /// One of the model's efforts; `None` is the model's default.
    pub effort: Option<&'a str>,
}

/// The app-server's side of a conversation. The conversation itself is the caller's.
pub struct Conversation {
    codex: Codex,
    host: HostInfo,
    /// Whose it is, once something was sent.
    account: Option<Account>,
    /// Between turns.
    live: Option<Live>,
    /// The model that got the last prompt.
    sent_to: Option<String>,
}

/// A thread confirmed as isolated, and its process.
struct Live {
    conn: Connection,
    thread: String,
    account: Account,
    models: Vec<Model>,
    tools: Tools,
    /// It knows the host and the conversation so far.
    told: bool,
    counted: Totals,
}

impl Conversation {
    pub fn new(codex: Codex, host: &HostInfo) -> Self {
        Self {
            codex,
            host: host.clone(),
            account: None,
            live: None,
            sent_to: None,
        }
    }

    pub fn codex(&self) -> &Codex {
        &self.codex
    }

    /// The model that got the prompt of the last `run_turn`; `None` if nothing was sent.
    pub fn sent_to(&self) -> Option<&str> {
        self.sent_to.as_deref()
    }

    /// Forgets the thread and the account, for another conversation. The next turn tells a new
    /// thread whatever `messages` it gets.
    pub fn reset(&mut self) {
        self.account = None;
        self.sent_to = None;
        self.retire();
    }

    /// Lets the process quit by itself, if there is still a runtime to wait for it.
    fn retire(&mut self) {
        if let (Some(live), Ok(runtime)) = (self.live.take(), Handle::try_current()) {
            runtime.spawn(live.conn.close());
        }
    }

    /// One user prompt, through every tool call, until the model ends its turn. `messages` is the
    /// conversation, in the Messages API's terms, and gets what the turn adds to it. A refusal
    /// before anything is sent (see `Refusal`) leaves it untouched.
    ///
    /// Dropping the future stops the turn: the running tool is cancelled, no other starts, and the
    /// process is told to stop, then killed. A tool call left without a result in `messages` is
    /// the caller's to close.
    pub async fn run_turn(
        &mut self,
        prompt: Prompt<'_>,
        messages: &mut Vec<Value>,
        runner: &dyn ToolRunner,
        events: &UnboundedSender<AgentEvent>,
    ) -> Result<()> {
        self.sent_to = None;
        if self.host.screen && runner.screen_revoked() {
            // A thread keeps its tools for life.
            self.host.screen = false;
            self.retire();
        }
        let mut live = self.ready(&prompt, events).await?;
        let model = usable(&live.models, &prompt)?.clone();
        let opening = (!live.told).then(|| context::opening(&self.host, messages));
        let length = |text: &str| text.chars().count();
        if length(prompt.text) + opening.as_deref().map_or(0, length) > MAX_INPUT_CHARS {
            self.live = Some(live);
            bail!("a mensagem é longa demais para o Codex CLI");
        }
        let params = json!({
            "threadId": live.thread,
            "input": input(&prompt, opening),
            "model": model.info.id,
            // Always told: the thread would keep the last turn's.
            "effort": prompt.effort.or(model.default_effort.as_deref()),
            "summary": "auto",
        });
        let start = live.conn.start("turn/start", params)?;
        push(messages, "user", prompt_blocks(prompt.text, prompt.images));
        self.account = Some(live.account.clone());
        self.sent_to = Some(model.info.id.clone());

        let Live {
            conn,
            thread,
            account,
            models,
            tools,
            mut counted,
            ..
        } = live;
        let (ended, conn, acted) = {
            let mut turn = Turn {
                active: Active {
                    conn: Some(conn),
                    thread: thread.clone(),
                    start,
                    turn: None,
                    runtime: Handle::current(),
                },
                account: &account,
                tools: &tools,
                images: model.images,
                counted: &mut counted,
                messages,
                runner,
                events,
                output: Output::new(events),
                calls: HashMap::new(),
                queue: VecDeque::new(),
                running: None,
                checking: None,
                acted: false,
            };
            let ended = turn.run().await;
            turn.settle();
            (ended, turn.active.conn.take(), turn.acted)
        };
        let Some(conn) = conn else { return ended };
        match ended {
            Ok(()) => {
                self.live = Some(Live {
                    conn,
                    thread,
                    account,
                    models,
                    tools,
                    told: true,
                    counted,
                });
                Ok(())
            }
            // Dropped at once, which kills it: it may be doing something to this machine.
            Err(e) if acted => Err(e),
            Err(e) => {
                conn.close().await;
                Err(e)
            }
        }
    }

    /// The thread for the next turn: the one between turns, or a new one. Nothing of the user's
    /// is sent here.
    async fn ready(&mut self, prompt: &Prompt<'_>, events: &UnboundedSender<AgentEvent>) -> Result<Live> {
        if let Some(mut live) = self.live.take() {
            match live.resume(events).await {
                Ok(()) => {
                    recognize(self.account.as_ref(), &live.account)?;
                    let fits = live.check(prompt).await;
                    if let Err(e) = fits {
                        self.live = Some(live);
                        return Err(e);
                    }
                    return Ok(live);
                }
                Err(e) if e.is::<Refusal>() => return Err(e),
                // The process ended meanwhile. A new one continues the conversation.
                Err(_) => {}
            }
        }
        let mut conn = self.codex.connect().await?;
        match self.open(&mut conn, prompt).await {
            Ok((thread, account, models, tools)) => Ok(Live {
                conn,
                thread,
                account,
                models,
                tools,
                told: false,
                counted: Totals::default(),
            }),
            Err(e) => {
                conn.close().await;
                Err(e)
            }
        }
    }

    /// Starts an isolated thread, with everything about it checked.
    async fn open(&self, conn: &mut Connection, prompt: &Prompt<'_>) -> Result<(String, Account, Vec<Model>, Tools)> {
        let account = account::signed_in(conn).await?;
        recognize(self.account.as_ref(), &account)?;
        let models = models::list(conn).await?;
        let asked = usable(&models, prompt)?.info.id.clone();
        let tools = Tools::new(self.host.screen);
        let params = json!({
            "model": asked,
            "modelProvider": PROVIDER,
            "sandbox": "read-only",
            "ephemeral": true,
            "isolatedDynamicTools": true,
            "environments": [],
            "baseInstructions": context::BASE_INSTRUCTIONS,
            "developerInstructions": context::DEVELOPER_INSTRUCTIONS,
            "dynamicTools": tools.offered,
        });
        let answer = conn.request("thread/start", params).await?;
        if answer["isolatedDynamicTools"] != true {
            return Err(Refusal::NotIsolated.into());
        }
        let told = |key: &str| answer[key].as_str().unwrap_or_default().to_string();
        let (provider, model) = (told("modelProvider"), told("model"));
        if provider != PROVIDER || model != asked {
            bail!("o Codex CLI escolheu outro serviço ou modelo ({provider}, {model}); nada foi enviado");
        }
        match answer["thread"]["id"].as_str() {
            Some(thread) if !thread.is_empty() => Ok((thread.to_string(), account, models, tools)),
            _ => bail!("o Codex CLI não identificou a conversa; nada foi enviado"),
        }
    }
}

impl Drop for Conversation {
    fn drop(&mut self) {
        self.retire();
    }
}

impl Live {
    /// Catches up with what it said since the last turn, and asks again who is signed in.
    async fn resume(&mut self, events: &UnboundedSender<AgentEvent>) -> Result<()> {
        while let Some(incoming) = self.conn.try_recv()? {
            match incoming {
                Incoming::Request { id, method, .. } => self.conn.refuse(id, &method)?,
                Incoming::Notification { method, params } => {
                    if let Some(what) = native(&method, &params["item"]) {
                        return Err(Refusal::Breach(what).into());
                    }
                    if params["threadId"] != self.thread.as_str() {
                        continue;
                    }
                    match method.as_str() {
                        "thread/tokenUsage/updated" => count(&mut self.counted, &params, events),
                        "thread/closed" => bail!("o Codex CLI fechou a conversa"),
                        _ => {}
                    }
                }
                Incoming::Reply { .. } => {}
            }
        }
        self.account = account::signed_in(&mut self.conn).await?;
        Ok(())
    }

    /// Whether the prompt can be sent, by a newer list if this one does not have its model.
    async fn check(&mut self, prompt: &Prompt<'_>) -> Result<()> {
        if find(&self.models, prompt.model).is_none() {
            self.models = models::list(&mut self.conn).await?;
        }
        usable(&self.models, prompt).map(|_| ())
    }
}

/// A conversation stays with the account that started it.
fn recognize(known: Option<&Account>, account: &Account) -> Result<()> {
    match known {
        Some(known) if !known.same(account) => Err(Refusal::AccountChanged.into()),
        _ => Ok(()),
    }
}

/// The model with this ID, or the recommended one when no model was chosen.
fn find<'a>(models: &'a [Model], id: &str) -> Option<&'a Model> {
    if id.is_empty() {
        return models.iter().find(|model| model.recommended).or(models.first());
    }
    models.iter().find(|model| model.info.id == id)
}

/// The prompt's model, if it can take the prompt.
fn usable<'a>(models: &'a [Model], prompt: &Prompt<'_>) -> Result<&'a Model> {
    let Some(model) = find(models, prompt.model) else {
        bail!("o modelo {} não está disponível nesta conta ChatGPT", prompt.model);
    };
    if let Some(effort) = prompt.effort.filter(|effort| !model.info.accepts_effort(effort)) {
        bail!("o modelo {} não aceita o esforço {effort}", model.info.name);
    }
    if !prompt.images.is_empty() && !model.images {
        bail!("o modelo {} não aceita imagens", model.info.name);
    }
    Ok(model)
}

/// `turn/start`'s input: the opening of a new thread, then the images and the text.
fn input(prompt: &Prompt<'_>, opening: Option<String>) -> Vec<Value> {
    let text = |text: &str| json!({ "type": "text", "text": text });
    let mut input: Vec<Value> = opening.iter().map(|opening| text(opening)).collect();
    for image in prompt.images {
        input.push(json!({ "type": "image", "url": tools::data_url(image) }));
    }
    if !prompt.text.trim().is_empty() || prompt.images.is_empty() {
        input.push(text(prompt.text));
    }
    input
}

/// Appends to the last message if it has the same role, so that roles keep alternating.
fn push(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if let Some(last) = messages.last_mut().filter(|last| last["role"] == role) {
        if let Some(content) = last["content"].as_array_mut() {
            content.extend(blocks);
            return;
        }
    }
    messages.push(json!({ "role": role, "content": blocks }));
}

fn count(counted: &mut Totals, params: &Value, events: &UnboundedSender<AgentEvent>) {
    if let Some(usage) = counted.count(&params["tokenUsage"]["total"]) {
        let _ = events.send(AgentEvent::Usage(usage));
    }
}

/// What a notification says the CLI did by itself, on this machine or elsewhere, which an isolated
/// thread cannot do. Hooks are the exception: the ones an administrator requires still run.
fn native(method: &str, item: &Value) -> Option<String> {
    const HARMLESS: [&str; 7] = [
        "userMessage",
        "hookPrompt",
        "agentMessage",
        "reasoning",
        "dynamicToolCall",
        "functionCallOutput",
        "contextCompaction",
    ];
    const TOOLS: [&str; 5] = [
        "item/commandExecution/",
        "item/fileChange/",
        "item/mcpToolCall/",
        "item/plan/",
        "turn/plan/",
    ];
    if TOOLS.iter().any(|tool| method.starts_with(tool)) {
        return Some(method.to_string());
    }
    if method != "item/started" && method != "item/completed" {
        return None;
    }
    let kind = item["type"].as_str().unwrap_or("item sem tipo");
    (!HARMLESS.contains(&kind)).then(|| kind.to_string())
}

/// The connection during a turn. Dropping it with the connection still inside stops the turn.
struct Active {
    conn: Option<Connection>,
    thread: String,
    /// The ID of our `turn/start`.
    start: u64,
    /// The turn's ID, once told.
    turn: Option<String>,
    runtime: Handle,
}

impl Active {
    fn conn(&mut self) -> Result<&mut Connection> {
        self.conn.as_mut().ok_or_else(|| anyhow!("o turno já terminou"))
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let thread = std::mem::take(&mut self.thread);
            self.runtime.spawn(interrupt(conn, thread, self.start, self.turn.take()));
        }
    }
}

/// Stops a turn nobody follows anymore: asks for it, refuses whatever else it wants to do, and
/// ends the process, which kills what the turn left running.
async fn interrupt(mut conn: Connection, thread: String, start: u64, mut turn: Option<String>) {
    let limit = conn.limits.interrupt;
    let stopped = async {
        let mut asked = false;
        loop {
            if let Some(turn) = turn.as_ref().filter(|_| !asked) {
                conn.start("turn/interrupt", json!({ "threadId": thread, "turnId": turn }))?;
                asked = true;
            }
            match conn.recv().await? {
                Incoming::Reply { id, result } if id == start => match result {
                    Ok(answer) => turn = turn.or_else(|| answer["turn"]["id"].as_str().map(String::from)),
                    Err(_) => return Ok(()),
                },
                Incoming::Request { id, method, .. } => {
                    // Already being stopped, whatever it asked.
                    let _ = conn.refuse(id, &method);
                }
                Incoming::Notification { method, params } if params["threadId"] == thread.as_str() => match method.as_str() {
                    "turn/started" => turn = turn.or_else(|| params["turn"]["id"].as_str().map(String::from)),
                    "turn/completed" => return Ok(()),
                    _ => {}
                },
                _ => {}
            }
        }
    };
    let _: Result<Result<()>, _> = tokio::time::timeout(limit, stopped).await;
    conn.close().await;
}

/// A tool call of this turn, by its `callId`.
struct Call {
    /// Our name for the tool.
    name: String,
    input: Value,
    /// Requests to answer with its result: more than one if the call was repeated.
    waiting: Vec<Value>,
    reply: Option<Value>,
}

struct Running<'a> {
    id: String,
    outcome: BoxFuture<'a, Outcome>,
}

/// The running tool's result; never, if there is none. Dropping it loses nothing.
async fn finished(running: &mut Option<Running<'_>>) -> Outcome {
    match running {
        Some(running) => running.outcome.as_mut().await,
        None => std::future::pending().await,
    }
}

struct Turn<'a> {
    active: Active,
    account: &'a Account,
    tools: &'a Tools,
    /// The model takes images.
    images: bool,
    counted: &'a mut Totals,
    messages: &'a mut Vec<Value>,
    runner: &'a dyn ToolRunner,
    events: &'a UnboundedSender<AgentEvent>,
    output: Output<'a>,
    calls: HashMap<String, Call>,
    /// Calls yet to run, one at a time and in order.
    queue: VecDeque<String>,
    running: Option<Running<'a>>,
    /// The `account/read` whose answer must come before another tool runs.
    checking: Option<u64>,
    /// The CLI did something by itself.
    acted: bool,
}

impl Turn<'_> {
    async fn run(&mut self) -> Result<()> {
        loop {
            self.next_call()?;
            let conn = self.active.conn()?;
            let incoming = tokio::select! {
                biased;
                incoming = conn.recv() => Ok(incoming?),
                outcome = finished(&mut self.running) => Err(outcome),
            };
            match incoming {
                Ok(incoming) => {
                    if self.on_incoming(incoming)? {
                        return Ok(());
                    }
                }
                Err(outcome) => self.finish_call(outcome)?,
            }
        }
    }

    /// Starts the next call, if nothing holds it.
    fn next_call(&mut self) -> Result<()> {
        if self.running.is_some() || self.checking.is_some() {
            return Ok(());
        }
        let Some(id) = self.queue.pop_front() else { return Ok(()) };
        let limit: Duration = self.active.conn()?.limits.tool;
        let Some(call) = self.calls.get(&id) else { return Ok(()) };
        let block = json!({ "type": "tool_use", "id": id, "name": call.name, "input": call.input });
        let call = ToolCall {
            id: id.clone(),
            name: call.name.clone(),
            input: call.input.clone(),
        };
        self.output.tool();
        push(self.messages, "assistant", vec![block]);
        let outcome = dispatch::start(call, self.runner, self.events);
        let outcome = Box::pin(async move {
            tokio::time::timeout(limit, outcome)
                .await
                .unwrap_or_else(|_| Outcome::err("A ferramenta excedeu o tempo máximo de execução."))
        });
        self.running = Some(Running { id, outcome });
        Ok(())
    }

    /// The running call is over: its result goes to the conversation and to whoever asked for it.
    fn finish_call(&mut self, outcome: Outcome) -> Result<()> {
        let Some(Running { id, .. }) = self.running.take() else {
            return Ok(());
        };
        let outcome = dispatch::finish(&id, outcome, MAX_RESULT_CHARS, self.events);
        push(self.messages, "user", vec![tool_result(&id, &outcome)]);
        if let Some(call) = self.calls.get_mut(&id) {
            let reply = tools::result(&outcome, self.images);
            let conn = self.active.conn()?;
            for request in call.waiting.drain(..) {
                conn.reply(request, reply.clone())?;
            }
            call.reply = Some(reply);
        }
        Ok(())
    }

    /// Whether the turn ended well.
    fn on_incoming(&mut self, incoming: Incoming) -> Result<bool> {
        match incoming {
            Incoming::Reply { id, result } => {
                if id == self.active.start {
                    let answer = result.map_err(|e| anyhow!("o Codex CLI recusou o turno: {e}"))?;
                    self.learn(&answer["turn"]["id"]);
                } else if self.checking == Some(id) {
                    let answer = result.map_err(|e| anyhow!("o Codex CLI não informou a conta ChatGPT: {e}"))?;
                    let account = Account::parse(&answer).ok_or(Refusal::SignedOut)?;
                    recognize(Some(self.account), &account)?;
                    self.checking = None;
                }
                Ok(false)
            }
            Incoming::Request { id, method, params } => {
                if method == "item/tool/call" {
                    self.on_call(id, &params)?;
                } else {
                    self.active.conn()?.refuse(id, &method)?;
                }
                Ok(false)
            }
            Incoming::Notification { method, params } => self.on_notification(&method, &params),
        }
    }

    fn learn(&mut self, turn: &Value) {
        if self.active.turn.is_none() {
            self.active.turn = turn.as_str().map(String::from);
        }
    }

    /// Whether `turn` is this one.
    fn current(&self, turn: &Value) -> bool {
        self.active.turn.is_some() && self.active.turn.as_deref() == turn.as_str()
    }

    fn on_call(&mut self, request: Value, params: &Value) -> Result<()> {
        let ours = params["threadId"] == self.active.thread.as_str() && self.current(&params["turnId"]) && params["namespace"].is_null();
        let tools = self.tools;
        let name = params["tool"].as_str().and_then(|tool| tools.own_name(tool));
        let id = params["callId"].as_str().filter(|id| !id.is_empty());
        let (true, Some(name), Some(id)) = (ours, name, id) else {
            return self.active.conn()?.refuse(request, "item/tool/call");
        };
        let input = &params["arguments"];
        let Some(call) = self.calls.get_mut(id) else {
            let call = Call {
                name: name.to_string(),
                input: input.clone(),
                waiting: vec![request],
                reply: None,
            };
            self.calls.insert(id.to_string(), call);
            self.queue.push_back(id.to_string());
            return Ok(());
        };
        // The same call again gets the same result. Another one under its ID is not answered.
        if call.name != name || call.input != *input {
            return self.active.conn()?.refuse(request, "item/tool/call");
        }
        match &call.reply {
            Some(reply) => self.active.conn()?.reply(request, reply.clone())?,
            None => call.waiting.push(request),
        }
        Ok(())
    }

    fn on_notification(&mut self, method: &str, params: &Value) -> Result<bool> {
        // Whatever thread it is about: there should be no other.
        if let Some(what) = native(method, &params["item"]) {
            self.acted = true;
            return Err(Refusal::Breach(what).into());
        }
        if method == "account/updated" {
            self.on_account(params)?;
            return Ok(false);
        }
        if params["threadId"] != self.active.thread.as_str() {
            return Ok(false);
        }
        match method {
            "turn/started" => self.learn(&params["turn"]["id"]),
            "turn/completed" if self.current(&params["turn"]["id"]) => return completed(&params["turn"]),
            "thread/tokenUsage/updated" => count(self.counted, params, self.events),
            "thread/closed" => bail!("o Codex CLI fechou a conversa"),
            "model/rerouted" => {
                let model = params["toModel"].as_str().unwrap_or("outro modelo");
                bail!("o Codex CLI trocou o modelo para {model}; o turno foi encerrado");
            }
            _ if !self.current(&params["turnId"]) => {}
            "item/started" => self.output.started(&params["item"]),
            "item/agentMessage/delta" => self.output.text_delta(params),
            "item/reasoning/summaryTextDelta" => self.output.summary_delta(params),
            "item/completed" => {
                if let Some(block) = self.output.completed(&params["item"]) {
                    push(self.messages, "assistant", vec![block]);
                }
            }
            _ => {}
        }
        Ok(false)
    }

    /// The login changed. No other tool runs until it is known to be the same account.
    fn on_account(&mut self, params: &Value) -> Result<()> {
        if params["authMode"] != "chatgpt" {
            return Err(Refusal::SignedOut.into());
        }
        if params["reason"] != "workspaceRoutingReady" {
            let id = self.active.conn()?.start("account/read", account::read_params())?;
            self.checking = Some(id);
        }
        Ok(())
    }

    /// The turn is over, well or not: nothing is left open in the conversation or on the screen.
    fn settle(&mut self) {
        for block in self.output.finish() {
            push(self.messages, "assistant", vec![block]);
        }
        if let Some(Running { id, .. }) = self.running.take() {
            let outcome = dispatch::finish(&id, Outcome::err(INTERRUPTED), MAX_RESULT_CHARS, self.events);
            push(self.messages, "user", vec![tool_result(&id, &outcome)]);
        }
    }
}

/// How `turn/completed` says it went.
fn completed(turn: &Value) -> Result<bool> {
    if turn["status"] == "completed" {
        return Ok(true);
    }
    if turn["status"] == "interrupted" {
        bail!("o Codex CLI interrompeu o turno");
    }
    let error = &turn["error"];
    let message = redact(error["message"].as_str().unwrap_or("erro sem descrição"));
    match error["codexErrorInfo"].as_str() {
        Some("unauthorized") => Err(Refusal::SignedOut.into()),
        Some("usageLimitExceeded") => bail!("o limite de uso da conta ChatGPT foi atingido: {message}"),
        Some("contextWindowExceeded") => bail!("a conversa não cabe mais no modelo: {message}"),
        Some("serverOverloaded") => bail!("o serviço da OpenAI está sobrecarregado; tente de novo em instantes: {message}"),
        _ => bail!("o Codex CLI não concluiu o turno: {message}"),
    }
}
