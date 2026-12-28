//! Turns through the Codex CLI, played by a fake: what is sent and when, tool calls, refusals and
//! stopping. The remote host is a fake too, and records what it is asked to do.

use std::sync::Mutex;
use std::time::Duration;

use futures_util::future::BoxFuture;
use rcd_core::agent::codex::{Conversation, Prompt, Refusal};
use rcd_core::agent::{AgentEvent, ToolRunner, Usage};
use rcd_core::protocol::{HostInfo, Image, Op};
use rcd_core::tools::Outcome;
use serde_json::{json, Value};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::Notify;

#[path = "fixtures/codex/fake.rs"]
mod fake;

use fake::{notify, usual, Fake};

const MODEL: &str = "test-codex";
const SECRET: &str = "o segredo da pessoa";
const HOST: &str = "pc-remoto";

#[derive(Default)]
struct Host {
    log: Mutex<Vec<String>>,
    /// Something that never ends has started.
    stuck: Notify,
    screen_revoked: bool,
}

impl Host {
    fn note(&self, entry: String) {
        self.log.lock().unwrap().push(entry);
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

struct Stuck<'a>(&'a Host);

impl Drop for Stuck<'_> {
    fn drop(&mut self) {
        self.0.note("cancelled".into());
    }
}

impl ToolRunner for Host {
    /// Listing `stuck` never ends; reading gives a picture.
    fn run(&self, op: Op) -> BoxFuture<'_, anyhow::Result<Outcome>> {
        Box::pin(async move {
            self.note(op.summary());
            let mut outcome = Outcome::ok(op.summary());
            match op {
                Op::List { path } if path == "stuck" => {
                    let _guard = Stuck(self);
                    self.stuck.notify_one();
                    std::future::pending::<()>().await;
                }
                Op::Read { .. } => outcome.image = Some(png()),
                _ => {}
            }
            Ok(outcome)
        })
    }

    fn screen_revoked(&self) -> bool {
        self.screen_revoked
    }
}

fn png() -> Image {
    Image {
        media_type: "image/png".into(),
        data: "iVBORw0KGgo=".into(),
    }
}

fn prompt(text: &str) -> Prompt<'_> {
    Prompt {
        text,
        images: &[],
        model: MODEL,
        effort: None,
    }
}

/// A conversation with the fake CLI about the fake host.
struct Session {
    fake: Fake,
    conversation: Conversation,
    messages: Vec<Value>,
    host: Host,
    events: UnboundedSender<AgentEvent>,
    received: UnboundedReceiver<AgentEvent>,
}

impl Session {
    fn new(answers: Value) -> Self {
        Self::with(Fake::new(answers))
    }

    fn with(fake: Fake) -> Self {
        let host = HostInfo {
            id: "123456789".into(),
            name: HOST.into(),
            os: "Windows".into(),
            root: "C:\\".into(),
            shell: "powershell".into(),
            screen: true,
        };
        let (events, received) = unbounded_channel();
        Self {
            conversation: Conversation::new(fake.codex.clone(), &host),
            fake,
            messages: Vec::new(),
            host: Host::default(),
            events,
            received,
        }
    }

    async fn send(&mut self, prompt: Prompt<'_>) -> anyhow::Result<()> {
        let turn = self.conversation.run_turn(prompt, &mut self.messages, &self.host, &self.events);
        tokio::time::timeout(Duration::from_secs(60), turn).await.expect("it never ended")
    }

    async fn refused(&mut self, text: &str) -> Refusal {
        let error = self.send(prompt(text)).await.expect_err("it should refuse");
        error.downcast().expect("a refusal")
    }

    /// Stops the turn once the host is stuck.
    async fn stop(&mut self, text: &str) {
        let prompt = prompt(text);
        let turn = self.conversation.run_turn(prompt, &mut self.messages, &self.host, &self.events);
        tokio::select! {
            ended = turn => panic!("it ended by itself: {ended:?}"),
            _ = self.host.stuck.notified() => {}
        }
    }

    fn events(&mut self) -> Vec<AgentEvent> {
        std::iter::from_fn(|| self.received.try_recv().ok()).collect()
    }

    fn usage(&mut self) -> Vec<Usage> {
        let usage = |event: AgentEvent| match event {
            AgentEvent::Usage(usage) => Some(usage),
            _ => None,
        };
        self.events().into_iter().filter_map(usage).collect()
    }

    /// What the fake was answered, by the ID of its request.
    fn replies(&self) -> Vec<(String, Value)> {
        let log = self.fake.log().into_iter().map(|mut entry| entry["frame"].take());
        let replies = log.filter(|frame| frame["method"].is_null() && frame["id"].is_string());
        replies.map(|frame| (frame["id"].as_str().unwrap().to_string(), frame)).collect()
    }

    /// Nothing of the user's or about the host left this app.
    fn assert_nothing_sent(&self) {
        assert!(self.fake.received("turn/start").is_empty());
        let log = Value::from(self.fake.log()).to_string();
        assert!(!log.contains(SECRET) && !log.contains(HOST));
        assert!(self.host.log().is_empty() && self.messages.is_empty());
    }
}

/// The start of a turn, as the app-server announces it.
fn started(turn: &str) -> Vec<Value> {
    let turn = json!({ "id": turn, "status": "inProgress", "items": [], "error": null });
    vec![
        json!({ "result": { "turn": turn } }),
        notify("turn/started", json!({ "threadId": "thread-1", "turn": turn })),
    ]
}

fn ended(turn: &str, status: &str, error: Value) -> Value {
    let turn = json!({ "id": turn, "status": status, "items": [], "error": error });
    notify("turn/completed", json!({ "threadId": "thread-1", "turn": turn }))
}

fn done(turn: &str) -> Value {
    ended(turn, "completed", Value::Null)
}

fn delta(turn: &str, method: &str, item: &str, delta: &str) -> Value {
    let params = json!({ "threadId": "thread-1", "turnId": turn, "itemId": item, "delta": delta, "summaryIndex": 0 });
    notify(method, params)
}

fn item(turn: &str, stage: &str, item: Value) -> Value {
    notify(stage, json!({ "threadId": "thread-1", "turnId": turn, "item": item }))
}

fn said(turn: &str, id: &str, text: &str) -> Value {
    item(turn, "item/completed", json!({ "type": "agentMessage", "id": id, "text": text }))
}

/// The thread's totals so far.
fn usage(turn: &str, input: u64, cached: u64, output: u64) -> Value {
    let total = json!({
        "totalTokens": input + output, "inputTokens": input, "cachedInputTokens": cached,
        "outputTokens": output, "reasoningOutputTokens": 0,
    });
    let params = json!({ "threadId": "thread-1", "turnId": turn, "tokenUsage": { "total": total, "last": total } });
    notify("thread/tokenUsage/updated", params)
}

fn call(id: &str, params: Value) -> Value {
    json!({ "send": { "id": id, "method": "item/tool/call", "params": params } })
}

fn tool(call_id: &str, tool: &str, path: &str) -> Value {
    json!({
        "threadId": "thread-1", "turnId": "turn-1", "callId": call_id, "namespace": null,
        "tool": tool, "arguments": { "path": path },
    })
}

fn list(id: &str, call_id: &str, path: &str) -> Value {
    call(id, tool(call_id, "rcd_list", path))
}

/// The usual start of a turn, and these steps.
fn turn(steps: Vec<Value>) -> Vec<Value> {
    [started("turn-1"), steps].concat()
}

/// A turn that only says this.
fn saying(id: &str, text: &str) -> Vec<Value> {
    [started(id), vec![said(id, "message", text), done(id)]].concat()
}

#[tokio::test]
async fn turns_share_a_thread_and_nothing_happens_twice() {
    let empty = json!({ "type": "reasoning", "id": "r", "summary": [], "content": [] });
    let reasoning = json!({ "type": "reasoning", "id": "r", "summary": ["Pensando"], "content": [] });
    let first = turn(vec![
        item("turn-1", "item/started", empty),
        delta("turn-1", "item/reasoning/summaryTextDelta", "r", "Pensando"),
        item("turn-1", "item/completed", reasoning),
        delta("turn-1", "item/agentMessage/delta", "m1", "Vou "),
        delta("turn-1", "item/agentMessage/delta", "m1", "olhar."),
        said("turn-1", "m1", "Vou olhar."),
        usage("turn-1", 100, 40, 10),
        list("rpc-1", "call-1", "a"),
    ]);
    let mut second = started("turn-2");
    second.push(usage("turn-2", 250, 140, 20));
    second.push(usage("turn-2", 300, 180, 25));
    second.push(said("turn-2", "m3", "De nada."));
    second.push(done("turn-2"));
    let mut session = Session::new(json!({
        "turn/start": [first, second],
        // The same call again, with another.
        "reply:rpc-1": [[list("rpc-2", "call-1", "a"), list("rpc-3", "call-2", "b")]],
        "reply:rpc-3": [[usage("turn-1", 250, 140, 20), said("turn-1", "m2", "Pronto."), done("turn-1")]],
    }));
    session.send(prompt(SECRET)).await.unwrap();
    session.send(prompt("obrigado")).await.unwrap();

    // One execution and one answer for each call, to who asked.
    assert_eq!(session.host.log(), ["list a", "list b"]);
    let replies = session.replies();
    let ids: Vec<&str> = replies.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["rpc-1", "rpc-2", "rpc-3"]);
    let result = |text: &str| json!({ "success": true, "contentItems": [{ "type": "inputText", "text": text }] });
    assert_eq!(replies[0].1["result"], result("list a"));
    assert_eq!(replies[1].1["result"], result("list a"));
    assert_eq!(replies[2].1["result"], result("list b"));

    // One process and one thread, isolated and told nothing before confirming it.
    let fake = &session.fake;
    for method in ["initialize", "initialized", "thread/start"] {
        assert_eq!(fake.received(method).len(), 1, "{method}");
    }
    assert_eq!(fake.received("initialize")[0]["capabilities"]["experimentalApi"], true);
    let thread = &fake.received("thread/start")[0];
    assert_eq!(thread["isolatedDynamicTools"], true);
    assert_eq!(thread["ephemeral"], true);
    assert_eq!(thread["environments"], json!([]));
    assert_eq!(thread["modelProvider"], "openai");
    assert!(thread["baseInstructions"].is_string() && thread["developerInstructions"].is_string());
    let tools = thread["dynamicTools"].as_array().unwrap();
    assert!(tools.iter().all(|tool| tool["name"].as_str().unwrap().starts_with("rcd_")));
    assert!(!thread.to_string().contains(HOST) && !thread.to_string().contains(SECRET));

    // The host and the prompt come in the first turn, and only the prompt after that.
    let turns = fake.received("turn/start");
    assert_eq!(turns.len(), 2);
    let opening = turns[0]["input"][0]["text"].as_str().unwrap();
    assert!(opening.contains(HOST) && !opening.contains("<earlier_conversation>"));
    assert_eq!(turns[0]["input"][1], json!({ "type": "text", "text": SECRET }));
    assert_eq!(turns[0]["effort"], "medium");
    assert_eq!(turns[1]["input"], json!([{ "type": "text", "text": "obrigado" }]));

    let roles: Vec<&str> = session.messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
    let alternating = ["user", "assistant"].repeat(4);
    assert_eq!(roles, alternating);
    let blocks = session.messages[1]["content"].as_array().unwrap();
    let kinds: Vec<&Value> = blocks.iter().map(|block| &block["type"]).collect();
    assert_eq!(kinds, ["thinking", "text", "tool_use"]);
    assert_eq!(blocks[2]["name"], "list");
    assert_eq!(session.messages[2]["content"][0]["tool_use_id"], "call-1");

    let events = session.events();
    let text = |event: &AgentEvent| match event {
        AgentEvent::TextDelta(text) => Some(text.clone()),
        _ => None,
    };
    let shown: String = events.iter().filter_map(text).collect();
    assert_eq!(shown, "Vou olhar.Pronto.De nada.");
    let thoughts = events.iter().filter(|e| matches!(e, AgentEvent::ThinkingDelta(_))).count();
    let finished = |event: &&AgentEvent| matches!(event, AgentEvent::ToolFinished { ok: true, .. });
    let finished = events.iter().filter(finished).count();
    assert_eq!((thoughts, finished), (1, 2));
    let mut spent = Usage::default();
    for event in &events {
        if let AgentEvent::Usage(usage) = event {
            spent.add(usage);
        }
    }
    // The last totals, whose repetition in the second turn is not counted.
    assert_eq!((spent.input, spent.cache_read, spent.output), (120, 180, 25));
}

#[tokio::test]
async fn nothing_is_sent_without_isolation() {
    for confirmation in [Value::Null, json!(false), json!("true"), json!(1)] {
        let mut answer = usual("thread/start");
        answer["isolatedDynamicTools"] = confirmation;
        let mut session = Session::new(json!({ "thread/start": [[{ "result": answer }]] }));
        assert_eq!(session.refused(SECRET).await, Refusal::NotIsolated);
        session.assert_nothing_sent();
    }
    for (key, value) in [("modelProvider", "other"), ("model", "test-text"), ("thread", "")] {
        let mut answer = usual("thread/start");
        answer[key] = json!(value);
        let mut session = Session::new(json!({ "thread/start": [[{ "result": answer }]] }));
        let error = session.send(prompt(SECRET)).await.unwrap_err().to_string();
        assert!(error.contains("nada foi enviado"), "{key}: {error}");
        session.assert_nothing_sent();
    }
    // An older one that knows nothing of it.
    let mut session = Session::new(json!({ "thread/start": [[{ "error": "unknown field" }]] }));
    assert!(session.send(prompt(SECRET)).await.is_err());
    session.assert_nothing_sent();
}

#[tokio::test]
async fn nothing_is_sent_without_a_chatgpt_account() {
    for account in [Value::Null, json!({ "type": "apiKey" })] {
        let mut answer = usual("account/read");
        answer["account"] = account;
        let mut session = Session::new(json!({ "account/read": [[{ "result": answer }]] }));
        assert_eq!(session.refused(SECRET).await, Refusal::SignedOut);
        assert!(session.fake.received("thread/start").is_empty());
        session.assert_nothing_sent();
    }
}

#[tokio::test]
async fn nothing_is_sent_that_the_model_does_not_take() {
    let images = [png()];
    let long = "x".repeat(1 << 20);
    let usual = prompt(SECRET);
    let mut session = Session::new(json!({}));
    for refused in [
        Prompt { model: "other", ..usual },
        Prompt {
            effort: Some("max"),
            ..usual
        },
        Prompt {
            model: "test-text",
            images: &images,
            ..usual
        },
        Prompt { text: &long, ..usual },
    ] {
        assert!(session.send(refused).await.is_err());
        session.assert_nothing_sent();
    }
}

#[tokio::test]
async fn requests_to_act_here_are_refused_and_end_the_turn() {
    let approval = json!({ "decision": "cancel" });
    let cases = [
        ("item/commandExecution/requestApproval", approval.clone()),
        ("item/fileChange/requestApproval", approval),
        ("item/permissions/requestApproval", json!({ "permissions": {}, "scope": "turn" })),
        ("item/tool/requestUserInput", json!({ "answers": {} })),
        (
            "mcpServer/elicitation/request",
            json!({ "action": "cancel", "content": null, "_meta": null }),
        ),
        ("execCommandApproval", Value::Null),
        ("applyPatchApproval", Value::Null),
    ];
    for (method, answer) in cases {
        let params = json!({ "threadId": "thread-1", "turnId": "turn-1", "itemId": "x" });
        let request = json!({ "send": { "id": "rpc-1", "method": method, "params": params } });
        // A call after it must not run.
        let mut session = Session::new(json!({ "turn/start": [turn(vec![request, list("rpc-2", "call-1", "a")])] }));
        assert_eq!(session.refused("olá").await, Refusal::Breach(method.into()));
        session.fake.closed().await;
        let replies = session.replies();
        assert_eq!(replies[0].0, "rpc-1");
        assert_eq!(replies[0].1["result"], answer, "{method}");
        assert_eq!(replies[0].1["error"].is_object(), answer.is_null(), "{method}");
        assert!(session.host.log().is_empty());
    }
}

#[tokio::test]
async fn calls_that_are_not_ours_are_refused() {
    let usual = tool("call-1", "rcd_list", "a");
    for (key, value) in [
        ("threadId", "thread-2"),
        ("turnId", "turn-0"),
        ("namespace", "files"),
        ("tool", "list"),
        ("tool", "rcd_shell"),
        ("callId", ""),
    ] {
        let mut params = usual.clone();
        params[key] = json!(value);
        let mut session = Session::new(json!({ "turn/start": [turn(vec![call("rpc-1", params)])] }));
        let refusal = session.refused("olá").await;
        assert_eq!(refusal, Refusal::Breach("item/tool/call".into()), "{key}");
        session.fake.closed().await;
        assert!(session.replies()[0].1["error"].is_object(), "{key}");
        assert!(session.host.log().is_empty(), "{key}");
    }

    // Another call under a known ID.
    let mut session = Session::new(json!({
        "turn/start": [turn(vec![list("rpc-1", "call-1", "a")])],
        "reply:rpc-1": [[list("rpc-2", "call-1", "b")]],
    }));
    assert_eq!(session.refused("olá").await, Refusal::Breach("item/tool/call".into()));
    assert_eq!(session.host.log(), ["list a"]);
}

#[tokio::test]
async fn its_own_tools_get_it_killed() {
    for kind in ["commandExecution", "fileChange", "mcpToolCall", "webSearch", "collabAgentToolCall"] {
        // Even in a thread that is not ours.
        let params = json!({ "threadId": "thread-2", "turnId": "turn-9", "item": { "type": kind, "id": "x" } });
        let acted = notify("item/started", params);
        let steps = vec![json!({ "beat": true }), acted, list("rpc-1", "call-1", "a")];
        let mut session = Session::new(json!({ "turn/start": [turn(steps)] }));
        assert_eq!(session.refused("olá").await, Refusal::Breach(kind.into()));
        session.fake.quiet().await;
        assert!(session.host.log().is_empty());
    }
}

#[tokio::test]
async fn stopping_interrupts_the_turn_and_starts_nothing_else() {
    let mut session = Session::new(json!({
        "turn/start": [turn(vec![list("rpc-1", "call-1", "stuck"), list("rpc-2", "call-2", "a")])],
        "turn/interrupt": [[
            list("rpc-3", "call-3", "b"),
            { "result": {} },
            ended("turn-1", "interrupted", Value::Null),
        ]],
    }));
    session.stop("olhe").await;
    session.fake.closed().await;
    assert_eq!(session.host.log(), ["list stuck", "cancelled"]);
    let interrupt = json!({ "threadId": "thread-1", "turnId": "turn-1" });
    assert_eq!(session.fake.received("turn/interrupt"), [interrupt]);
    assert!(session.replies().iter().all(|(_, reply)| reply["error"].is_object()));

    // The next turn tells a new thread what happened.
    session.fake.script(json!({ "turn/start": [saying("turn-1", "Certo.")] }));
    session.send(prompt("continue")).await.unwrap();
    assert_eq!(session.fake.received("thread/start").len(), 2);
    let turns = session.fake.received("turn/start");
    let opening = turns[1]["input"][0]["text"].as_str().unwrap();
    assert!(opening.contains("User: olhe"), "{opening}");
    assert!(opening.contains(r#"Tool list {"path":"stuck"} -> interrupted"#), "{opening}");
    assert_eq!(turns[1]["input"][1]["text"], "continue");
}

#[tokio::test]
async fn stopping_kills_what_does_not_answer() {
    let mut fake = Fake::new(json!({
        "turn/start": [turn(vec![json!({ "beat": true }), list("rpc-1", "call-1", "stuck")])],
        "turn/interrupt": [[{ "hang": true }]],
    }));
    fake.codex.limits.interrupt = Duration::from_millis(300);
    fake.codex.limits.exit = Duration::from_millis(300);
    let mut session = Session::with(fake);
    session.stop("olhe").await;
    session.fake.quiet().await;
    assert_eq!(session.host.log(), ["list stuck", "cancelled"]);
}

#[tokio::test]
async fn a_tool_that_takes_too_long_fails() {
    let mut fake = Fake::new(json!({
        "turn/start": [turn(vec![list("rpc-1", "call-1", "stuck")])],
        "reply:rpc-1": [[done("turn-1")]],
    }));
    fake.codex.limits.tool = Duration::from_millis(100);
    let mut session = Session::with(fake);
    session.send(prompt("olhe")).await.unwrap();
    assert_eq!(session.host.log(), ["list stuck", "cancelled"]);
    assert_eq!(session.replies()[0].1["result"]["success"], false);
}

#[tokio::test]
async fn pictures_go_only_to_models_that_take_them() {
    let picture = "data:image/png;base64,iVBORw0KGgo=";
    let images = [png()];
    for (model, takes) in [(MODEL, true), ("test-text", false)] {
        let mut thread = usual("thread/start");
        thread["model"] = json!(model);
        let mut session = Session::new(json!({
            "thread/start": [[{ "result": thread }]],
            "turn/start": [turn(vec![call("rpc-1", tool("call-1", "rcd_read", "a.png"))])],
            "reply:rpc-1": [[done("turn-1")]],
        }));
        let sent = Prompt {
            model,
            images: if takes { &images } else { &[] },
            ..prompt("veja")
        };
        session.send(sent).await.unwrap();
        let input = &session.fake.received("turn/start")[0]["input"];
        let result = &session.replies()[0].1["result"]["contentItems"][1];
        if takes {
            assert_eq!(input[1], json!({ "type": "image", "url": picture }));
            assert_eq!(*result, json!({ "type": "inputImage", "imageUrl": picture }));
        } else {
            assert_eq!(input.as_array().unwrap().len(), 2);
            assert_eq!(result["type"], "inputText");
        }
        // The conversation has it anyway.
        assert_eq!(session.messages[2]["content"][0]["content"][1]["type"], "image");
    }
}

#[tokio::test]
async fn failures_are_explained_and_the_next_turn_recovers() {
    let failed = |info: &str| ended("turn-1", "failed", json!({ "message": "detalhe", "codexErrorInfo": info }));
    let rerouted = json!({ "threadId": "thread-1", "turnId": "turn-1", "fromModel": MODEL, "toModel": "mini", "reason": "x" });
    for (step, expected) in [
        (failed("usageLimitExceeded"), "limite de uso"),
        (failed("contextWindowExceeded"), "não cabe"),
        (failed("unauthorized"), "não está conectado"),
        (failed("other"), "detalhe"),
        (ended("turn-1", "interrupted", Value::Null), "interrompeu"),
        (notify("model/rerouted", rerouted), "mini"),
        (json!({ "fail": "sem memória" }), "sem memória"),
    ] {
        let partial = delta("turn-1", "item/agentMessage/delta", "m", "Pela metade");
        let mut session = Session::new(json!({ "turn/start": [turn(vec![partial, step])] }));
        let error = session.send(prompt("um")).await.unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
        assert_eq!(session.messages[1]["content"][0]["text"], "Pela metade");

        session.fake.script(json!({ "turn/start": [saying("turn-1", "Certo.")] }));
        session.send(prompt("dois")).await.unwrap();
        assert_eq!(session.fake.received("thread/start").len(), 2);
        let opening = session.fake.received("turn/start")[1]["input"][0]["text"].to_string();
        assert!(opening.contains("User: um") && opening.contains("Pela metade"));
    }
}

#[tokio::test]
async fn a_process_gone_between_turns_is_replaced() {
    let mut steps = saying("turn-1", "Olá.");
    steps.push(json!({ "fail": "adeus" }));
    let mut session = Session::new(json!({ "turn/start": [steps] }));
    session.send(prompt("um")).await.unwrap();
    session.fake.script(json!({ "turn/start": [saying("turn-1", "De novo.")] }));
    session.send(prompt("dois")).await.unwrap();
    assert_eq!(session.fake.received("thread/start").len(), 2);
    assert!(session.usage().is_empty());
}

#[tokio::test]
async fn a_conversation_stays_with_its_account() {
    let mut other = usual("account/read");
    other["userId"] = json!("user-2");
    let accounts = json!([[{ "result": usual("account/read") }], [{ "result": other }]]);

    // Between turns.
    let mut session = Session::new(json!({ "account/read": accounts, "turn/start": [saying("turn-1", "Olá.")] }));
    session.send(prompt("um")).await.unwrap();
    assert_eq!(session.refused(SECRET).await, Refusal::AccountChanged);
    assert_eq!(session.fake.received("turn/start").len(), 1);
    // Another conversation may be the other account's.
    session
        .fake
        .script(json!({ "account/read": [[{ "result": other }]], "turn/start": [saying("turn-1", "Olá.")] }));
    assert_eq!(session.refused(SECRET).await, Refusal::AccountChanged);
    session.conversation.reset();
    session.messages.clear();
    session.send(prompt("dois")).await.unwrap();

    // During one: the call waits for the answer.
    let updated = |mode: Value| notify("account/updated", json!({ "authMode": mode, "planType": "plus", "reason": null }));
    let steps = |mode: Value| turn(vec![updated(mode), list("rpc-1", "call-1", "a")]);
    let mut session = Session::new(json!({ "account/read": accounts, "turn/start": [steps(json!("chatgpt"))] }));
    assert_eq!(session.refused("um").await, Refusal::AccountChanged);
    assert!(session.host.log().is_empty());

    let mut session = Session::new(json!({ "turn/start": [steps(Value::Null)] }));
    assert_eq!(session.refused("um").await, Refusal::SignedOut);
    assert!(session.host.log().is_empty());

    let mut session = Session::new(json!({
        "turn/start": [steps(json!("chatgpt"))],
        "reply:rpc-1": [[done("turn-1")]],
    }));
    session.send(prompt("um")).await.unwrap();
    assert_eq!(session.host.log(), ["list a"]);
}

#[tokio::test]
async fn a_revoked_screen_takes_its_tools_away() {
    let mut session = Session::new(json!({ "turn/start": [saying("turn-1", "Olá."), saying("turn-2", "Olá.")] }));
    session.send(prompt("um")).await.unwrap();
    session.host.screen_revoked = true;
    session.send(prompt("dois")).await.unwrap();
    session.send(prompt("três")).await.unwrap();
    let threads = session.fake.received("thread/start");
    let screen = |thread: &Value| thread["dynamicTools"].to_string().contains("rcd_screenshot");
    assert_eq!(threads.iter().map(screen).collect::<Vec<_>>(), [true, false]);
}
