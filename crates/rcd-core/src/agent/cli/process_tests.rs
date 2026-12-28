//! Run the test binary itself as the CLI on both platforms. Only the isolated driver has
//! synthetic credentials, a private config directory and a replacement for the located CLI.

use std::ffi::OsString;

use super::*;
use crate::agent::dispatch::limit_result;
use crate::agent::secrets::OpenAiKey;
use crate::agent::{AgentConfig, Backend, ClaudeSettings, Target};
use crate::history::snapshot;
use crate::history::{self, Entry, SessionMeta};
use crate::protocol::{HostInfo, Op};

const DRIVER: &str = "RCD_TEST_CLI_DRIVER";

fn host() -> HostInfo {
    HostInfo {
        id: "123456789".into(),
        name: "host".into(),
        os: "Windows".into(),
        root: "C:\\".into(),
        shell: "cmd".into(),
        screen: false,
    }
}

fn tool_reply(outcome: Outcome) -> Value {
    let mut agent = Agent::new(AgentConfig::from_env(), &host());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let call = Call {
        control_id: json!("control"),
        rpc_id: json!("request"),
        tool_id: "tool".into(),
        name: "read".into(),
        input: json!({}),
    };
    let result = agent.finish_tool(&mut TurnState::default(), &call.tool_id, outcome, &tx);
    let reply = call.reply(result);
    let rpc = &reply["response"]["response"]["mcp_response"];
    assert_eq!(rpc["id"], "request");
    assert!(rpc.get("error").is_none());
    let result = &rpc["result"];
    let text = &result["content"][0]["text"];
    assert_eq!(*text, agent.messages()[0]["content"][0]["content"][0]["text"]);
    let event = rx.try_recv().unwrap();
    assert!(matches!(event, AgentEvent::ToolFinished { output, .. } if *text == output));
    result.clone()
}

#[test]
fn result_limit_includes_the_marker_and_counts_surrogate_pairs() {
    for (ch, count) in [('x', 49_999), ('á', 50_000), ('x', 50_001), ('á', 150_000), ('🦀', 25_001)] {
        let text = ch.to_string().repeat(count);
        let result = tool_reply(Outcome::ok(&text));
        let output = result["content"][0]["text"].as_str().unwrap();
        assert!(output.encode_utf16().count() <= MAX_RESULT_CHARS);
        if text.encode_utf16().count() <= MAX_RESULT_CHARS {
            assert_eq!(output, text);
        } else {
            let retained = output.matches(ch).count();
            let omitted = count - retained;
            assert!(output.contains(&format!("[... {omitted} characters omitted ...]")));
            assert!(output.starts_with(ch) && output.ends_with(ch));
        }
    }
    assert_eq!(limit_result("abc".into(), 1), "…");
    assert!(limit_result("abc".into(), 0).is_empty());
}

#[test]
fn execution_errors_and_images_stay_in_the_result() {
    let failure = tool_reply(Outcome::err("read failed"));
    assert_eq!(failure["isError"], true);
    let success = tool_reply(Outcome {
        ok: true,
        output: "picture".into(),
        image: Some(Image {
            media_type: "image/png".into(),
            data: "AA==".into(),
        }),
    });
    assert_eq!(success["isError"], false);
    let expected = json!({ "type": "image", "mimeType": "image/png", "data": "AA==" });
    assert_eq!(success["content"][1], expected);
}

#[tokio::test]
async fn blocked_pipe_times_out() {
    let (mut stdin, _reader) = tokio::io::duplex(1);
    let init = json!({ "type": "control_request", "request_id": "init" });
    let write = write_line(&mut stdin, &init);
    let error = tokio::time::timeout(Duration::from_secs(15), write).await.unwrap().unwrap_err();
    assert!(error.to_string().contains("parou de ler"));
}

#[test]
fn remote_deadline_leaves_room_for_the_longest_command() {
    let tools = mcp_tools(&crate::agent::tool_definitions(false));
    let bash = tools.iter().find(|tool| tool["name"] == "bash").unwrap();
    let maximum = bash["inputSchema"]["properties"]["timeout_ms"]["maximum"].as_u64().unwrap();
    assert!(TOOL_TIMEOUT >= Duration::from_millis(maximum) + Duration::from_secs(30));
}

#[tokio::test]
async fn stalled_call_times_out() {
    let runner = Runner::default();
    let (tx, _rx) = mpsc::unbounded_channel();
    let call = Call {
        control_id: json!("outer"),
        rpc_id: json!(0),
        tool_id: "slow".into(),
        name: "read".into(),
        input: json!({ "path": "slow" }),
    };
    let mut pending = [Pending::new(call, &runner, &tx, Duration::ZERO)];
    let (index, outcome) = next_result(&mut pending).await;
    assert_eq!(index, 0);
    assert!(!outcome.ok && outcome.output.contains("tempo máximo"));
}

#[test]
fn isolated_cli() {
    for gateway in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "agent::cli::process_tests::driver", "--nocapture"])
            .env(DRIVER, "1")
            .env("RCD_CONFIG_DIR", dir.path())
            .env_remove("RCD_BACKEND")
            .env("RCD_MODEL", "test-model")
            .env("ANTHROPIC_API_KEY", "test-key")
            .env("ANTHROPIC_AUTH_TOKEN", "test-bearer")
            .env("ANTHROPIC_CUSTOM_HEADERS", "X-Test: test")
            .env("ANTHROPIC_PROFILE", "test-profile")
            .env("CLAUDE_CODE_OAUTH_TOKEN", "test-oauth")
            .env("ANTHROPIC_FOUNDRY_API_KEY", "test-provider")
            .env("SHELL", "/bin/sh");
        let url = if gateway {
            "https://gateway.invalid"
        } else {
            "https://api.anthropic.com/"
        };
        assert!(command.env("ANTHROPIC_BASE_URL", url).status().unwrap().success());
        assert!(dir.path().join("done").exists());
    }
}

#[tokio::test]
async fn driver() {
    if std::env::var_os(DRIVER).is_none() {
        return;
    }
    let exe = Executable {
        program: std::env::current_exe().unwrap(),
        prefix: ["--exact", "agent::cli::process_tests::fake_cli", "--nocapture", "--"]
            .map(OsString::from)
            .to_vec(),
    };
    *CLAUDE.found.lock().unwrap() = Some(exe.clone());
    let anthropic = ClaudeSettings {
        backend: Backend::Anthropic,
        api_key: None,
    };
    let mut direct = AgentConfig::from_settings(&anthropic, &OpenAiKey::default());
    assert_eq!(direct.api().unwrap().1, "test-key");
    assert!(version_of(command(&exe)).await.is_some());
    let config = AgentConfig::from_env();
    assert_eq!(config.backend, Backend::ClaudeCode);
    assert!(config.api().is_none());
    assert_eq!(crate::agent::models::list(&config).await.unwrap()[0].id, "test-model");
    let mut host = host();
    host.screen = true;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut runner = Runner::default();
    let mut agent = Agent::new(config.clone(), &host);
    let turn = agent.run_turn("first", &[], &runner, &tx);
    tokio::time::timeout(Duration::from_secs(15), turn).await.unwrap().unwrap();
    // The reads overlap; the last one waits for both writes before it.
    let order = ["read", "list", "first", "drop read", "drop first", "second", "list"];
    assert_eq!(*runner.log.lock().unwrap(), order);
    let mut finished = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let AgentEvent::ToolFinished { id, ok, .. } = event {
            finished.push((id, ok));
        }
    }
    finished.sort();
    let expected = [("a", false), ("b", true), ("c", false), ("d", true), ("e", true)];
    assert_eq!(finished, expected.map(|(id, ok)| (id.to_string(), ok)));
    let entries = history::transcript(agent.messages());
    for (id, ok) in finished {
        let found = entries.iter().any(|entry| match entry {
            Entry::Tool { id: tool, result, .. } => *tool == id && result.as_ref().is_some_and(|r| r.ok == ok),
            _ => false,
        });
        assert!(found, "{id}");
    }

    // The process must answer a ping while no run_turn future is being polled.
    let root = crate::identity::config_dir().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !root.join("idle").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    agent.run_turn("second", &[], &runner, &tx).await.unwrap();
    assert_eq!(agent.cli_session(), Some("old"));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !agent.cli.as_ref().unwrap().frames.is_closed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    agent.run_turn("restart", &[], &runner, &tx).await.unwrap();
    assert_eq!(agent.cli_session(), Some("old"));
    runner.revoked = true;
    agent.run_turn("revoked", &[], &runner, &tx).await.unwrap();
    assert_eq!(agent.cli_session(), Some("old"));

    let mut meta = SessionMeta::new(&host, "first", 0, "test-model");
    meta.cli_session = agent.cli_session().map(str::to_owned);
    history::save(&meta, &agent.shared_messages()).unwrap();

    // A conversation from before the current format goes on in a fork of its session, which may
    // not know what was done through the API since: old versions kept its ID all the same.
    let mut messages = agent.messages().to_vec();
    let call = json!({ "type": "tool_use", "id": "api", "name": "write", "input": { "path": "by the API" } });
    messages.extend([
        json!({ "role": "user", "content": [{ "type": "text", "text": "asked of the API" }] }),
        json!({ "role": "assistant", "content": [call] }),
        json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "api", "content": "written" }] }),
        json!({ "role": "assistant", "content": [{ "type": "text", "text": "Done." }] }),
    ]);
    let mut stale = SessionMeta::new(&host, "first", 0, "test-model");
    stale.cli_session = Some("old".into());
    history::save(&stale, &messages).unwrap();
    let saved = snapshot::open_in(&history::dir().unwrap(), &stale.id).unwrap();
    let mut forked = Agent::new(config.clone(), &host);
    forked.resume(saved.upgrade(Backend::ClaudeCode, None).unwrap(), None).unwrap();
    // Stopped after the CLI named the fork, and then failed: it may not be on disk.
    let (seen, mut shown) = mpsc::unbounded_channel();
    tokio::select! {
        result = forked.run_turn("stopped", &[], &runner, &seen) => panic!("{result:?}"),
        event = shown.recv() => assert_eq!(event, Some(AgentEvent::TextDelta("Writing.".into()))),
    }
    assert_eq!((forked.cli_session(), forked.forks_session()), (Some("old"), true));
    assert!(forked.run_turn("failed", &[], &runner, &tx).await.is_err());
    assert_eq!((forked.cli_session(), forked.forks_session()), (Some("old"), true));
    forked.run_turn("forked", &[], &runner, &tx).await.unwrap();
    assert_eq!((forked.cli_session(), forked.forks_session()), (Some("forked"), false));
    // From then on it has a session of its own. Another model takes another process.
    forked.set_model("other-model".into(), None);
    forked.run_turn("after the fork", &[], &runner, &tx).await.unwrap();
    assert_eq!(forked.cli_session(), Some("forked"));

    let (mut meta, messages) = history::load(&meta.id).unwrap();
    direct.target = Target::Http {
        base_url: String::new(),
        api_key: None,
    };
    let mut api = Agent::new(direct, &host);
    api.restore(messages);
    api.set_cli_session(meta.cli_session.clone());
    // Told of a gap a while ago, as the CLI will have to be.
    api.push_user_blocks(vec![json!({ "type": "text", "text": LOST_PART })]);
    api.push_assistant(vec![json!({ "type": "text", "text": "I will check." })]);
    // Even an interrupted API turn adds the user's decision to the persisted history.
    assert!(api.run_turn("decisão exclusiva", &[], &runner, &tx).await.is_err());
    assert_eq!(api.cli_session(), None);
    meta.cli_session = api.cli_session().map(str::to_owned);
    history::save(&meta, &api.shared_messages()).unwrap();
    let (meta, messages) = history::load(&meta.id).unwrap();
    let mut resumed = Agent::new(config.clone(), &host);
    resumed.restore(messages);
    resumed.set_cli_session(meta.cli_session);
    if custom_gateway() {
        resumed.set_cli_session(Some("missing".into()));
        resumed.fork_session = true;
    }
    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(event, AgentEvent::Notice(_)), "{event:?}");
    }
    resumed.run_turn("continue", &[], &runner, &tx).await.unwrap();
    assert_eq!((resumed.cli_session(), resumed.forks_session()), (Some("new"), false));
    // The user is told that the session was gone and what went in its place.
    let mut notices = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let AgentEvent::Notice(text) = event {
            notices.push(text);
        }
    }
    assert_eq!(notices.len(), usize::from(custom_gateway()));
    assert!(notices.iter().all(|text| text.contains(SENT_AS_TEXT)), "{notices:?}");

    if !custom_gateway() {
        let failures = [("refuse", "negada"), ("no-init", "a tempo"), ("exit", "encerrou")];
        for (model, expected) in failures {
            let mut agent = Agent::new(config.clone(), &host);
            agent.set_model(model.into(), None);
            let turn = agent.run_turn("test", &[], &runner, &tx);
            let error = tokio::time::timeout(Duration::from_secs(15), turn).await.unwrap().unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }
    let model = if custom_gateway() { "retry" } else { "silent" };
    let mut quiet = Agent::new(config, &host);
    quiet.set_model(model.into(), None);
    let turn = quiet.run_turn("test", &[], &runner, &tx);
    tokio::time::timeout(Duration::from_secs(15), turn).await.unwrap().unwrap();
    assert_eq!(quiet.cli_session(), Some("finished"));
    std::fs::write(root.join("done"), []).unwrap();
}

#[derive(Default)]
struct Runner {
    log: Mutex<Vec<String>>,
    revoked: bool,
}

struct InFlight<'a>(&'a Runner, String);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.log.lock().unwrap().push(format!("drop {}", self.1));
    }
}

impl ToolRunner for Runner {
    fn screen_revoked(&self) -> bool {
        self.revoked
    }

    fn run(&self, op: Op) -> BoxFuture<'_, Result<Outcome>> {
        Box::pin(async move {
            let name = match op {
                Op::Write { path, .. } => path,
                Op::Read { .. } => "read".into(),
                Op::List { .. } => "list".into(),
                _ => panic!("unexpected tool"),
            };
            self.log.lock().unwrap().push(name.clone());
            if name == "first" || name == "read" {
                let _guard = InFlight(self, name);
                std::future::pending().await
            } else {
                Ok(Outcome::ok(name))
            }
        })
    }
}

fn read() -> Value {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn send(value: Value) {
    println!("{value}");
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
}

fn mcp(control: &str, message: Value) {
    send(json!({
        "type": "control_request", "request_id": control,
        "request": { "subtype": "mcp_message", "server_name": SERVER, "message": message },
    }));
}

fn check_reply(reply: &Value, control: &str, rpc: u64) {
    assert_eq!(reply["response"]["request_id"], control);
    let response = &reply["response"]["response"]["mcp_response"];
    assert_eq!(response["id"], rpc);
    assert!(response.get("error").is_none());
}

#[test]
fn fake_cli() {
    if std::env::var_os(DRIVER).is_none() {
        return;
    }
    // Start on a fresh line after libtest's test name.
    println!();
    let has = |key: &str| std::env::var_os(key).is_some();
    for key in ["ANTHROPIC_API_KEY", "ANTHROPIC_PROFILE", "CLAUDE_CODE_OAUTH_TOKEN"] {
        assert!(!has(key));
    }
    let gateway = std::env::var("ANTHROPIC_BASE_URL").unwrap() == "https://gateway.invalid";
    assert_eq!(has("ANTHROPIC_AUTH_TOKEN"), gateway);
    assert_eq!(has("ANTHROPIC_CUSTOM_HEADERS"), gateway);
    assert!(has("ANTHROPIC_FOUNDRY_API_KEY"));
    let arg = |flag: &str| std::env::args().any(|a| a == flag);
    if arg("--version") {
        println!("2.1.0");
        return;
    }
    let init = read();
    send(json!({ "type": "control_response", "response": { "request_id": "other", "subtype": "error" } }));
    if init["request_id"] == "models" {
        send(json!({ "type": "control_response", "response": {
            "request_id": "models", "subtype": "success", "response": { "models": [{ "value": "test-model" }] }
        } }));
        return;
    }
    assert_eq!(init["request_id"], "init");
    if arg("--resume=missing") {
        let _ = read();
        send(json!({ "type": "control_response", "response": {
            "request_id": "init", "subtype": "error", "error": "No conversation found"
        } }));
        return;
    }
    if arg("--model=refuse") {
        send(json!({ "type": "control_response", "response": { "request_id": "init", "subtype": "error", "error": "negada" } }));
        std::thread::sleep(Duration::from_secs(20));
        return;
    }
    if arg("--model=no-init") {
        for _ in 0..20 {
            send(json!({ "type": "keep_alive" }));
            std::thread::sleep(Duration::from_secs(1));
        }
        return;
    }
    if !arg("--model=retry") {
        send(json!({ "type": "control_response", "response": { "request_id": "init", "subtype": "success" } }));
    }
    let user = read();
    if arg("--model=exit") {
        return;
    }
    if arg("--model=retry") {
        send(json!({ "type": "system", "subtype": "init" }));
        send(json!({ "type": "rate_limit_event" }));
        send(json!({ "type": "system", "subtype": "api_retry", "error": "overloaded", "retry_delay_ms": 6000 }));
    }
    if arg("--model=silent") || arg("--model=retry") {
        // Longer than the initialization deadline in tests. No heartbeat during the wait.
        std::thread::sleep(Duration::from_secs(6));
        send(json!({ "type": "result", "is_error": false, "session_id": "finished" }));
        return;
    }
    let text = user["message"]["content"][0]["text"].as_str().unwrap();
    let prompt = init["request"]["systemPrompt"].as_str().unwrap();
    if text == "restart" {
        assert!(arg("--resume=old"));
        assert!(prompt.contains("screen_state"));
        send(json!({ "type": "result", "session_id": "old" }));
        // Still available for reuse, but revocation must replace this process.
        let _ = std::io::stdin().read_line(&mut String::new());
        return;
    }
    // The prompt comes after what the app has to tell.
    let last = text.rsplit("\n\n").next().unwrap();
    if ["stopped", "failed", "forked"].contains(&last) {
        assert!(arg("--resume=old") && arg("--fork-session"));
        assert_eq!(text.matches("User: asked of the API").count(), 1, "{text}");
        assert!(text.contains(r#"Tool write {"path":"by the API"} -> ok: written"#), "{text}");
        let ending = format!("</earlier_conversation>\n\n{MAY_BE_KNOWN}\n\n{last}");
        assert!(text.ends_with(&ending), "{text}");
        send(json!({ "type": "system", "subtype": "init", "session_id": last }));
        if last == "stopped" {
            let call = json!({ "type": "tool_use", "id": "w", "name": "mcp__rcd__write", "input": { "path": "half" } });
            let content = json!([{ "type": "text", "text": "Writing." }, call]);
            send(json!({ "type": "assistant", "message": { "id": "m", "content": content } }));
            let _ = std::io::stdin().read_line(&mut String::new());
            return;
        }
        assert!(text.contains("User: stopped"), "{text}");
        assert!(text.contains(r#"Tool write {"path":"half"} -> error: "#), "{text}");
        send(json!({ "type": "result", "is_error": last == "failed", "session_id": last }));
        return;
    }
    // Told once: from here on the session has it all.
    if text == "after the fork" {
        assert!(arg("--resume=forked") && !arg("--fork-session"));
        send(json!({ "type": "result", "session_id": "forked" }));
        return;
    }
    if text == "revoked" {
        assert!(arg("--resume=old"));
        assert!(!prompt.contains("screen_state"));
        mcp("tools", json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/list" }));
        let reply = read();
        check_reply(&reply, "tools", 6);
        let tools = &reply["response"]["response"]["mcp_response"]["result"]["tools"];
        assert_eq!(*tools, Value::Array(mcp_tools(&crate::agent::tool_definitions(false))));
        send(json!({ "type": "result", "session_id": "old" }));
        return;
    }
    if text != "first" {
        assert!(!arg("--resume=old"));
        assert_eq!(text.matches("decisão exclusiva").count(), 1);
        assert_eq!(text.matches("continue").count(), 1);
        assert_eq!(text.matches(LOST_PART).count(), 1);
        assert!(!text.contains(MAY_BE_KNOWN), "a new session knows nothing");
        send(json!({ "type": "result", "session_id": "new" }));
        return;
    }
    let calls = [
        ("c", "read", json!({ "path": "slow" })),
        ("d", "list", json!({})),
        ("a", "write", json!({ "path": "first", "content": "" })),
        ("b", "write", json!({ "path": "second", "content": "" })),
        ("e", "list", json!({})),
    ];
    let mut blocks = Vec::new();
    for (id, name, input) in &calls {
        blocks.push(json!({ "type": "tool_use", "name": name, "id": id, "input": input }));
    }
    send(json!({ "type": "assistant", "message": { "id": "m", "content": blocks } }));
    for (index, (id, name, input)) in calls.into_iter().enumerate() {
        mcp(
            id,
            json!({ "jsonrpc": "2.0", "id": index, "method": "tools/call",
                "params": { "name": name, "arguments": input, "_meta": { "claudecode/toolUseId": id } } }),
        );
    }
    mcp("ping", json!({ "jsonrpc": "2.0", "id": 7, "method": "ping" }));
    let mut replies = [read(), read()];
    replies.sort_by_key(|r| r["response"]["request_id"].as_str().unwrap().to_string());
    check_reply(&replies[0], "d", 1);
    check_reply(&replies[1], "ping", 7);
    let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 0 } });
    mcp("stop", cancel);
    assert_eq!(read()["response"]["request_id"], "stop");
    send(json!({ "type": "control_cancel_request", "request_id": "a" }));
    check_reply(&read(), "b", 3);
    check_reply(&read(), "e", 4);
    send(json!({ "type": "result", "session_id": "old" }));
    mcp("idle", json!({ "jsonrpc": "2.0", "id": 5, "method": "ping" }));
    check_reply(&read(), "idle", 5);
    std::fs::write(crate::identity::config_dir().unwrap().join("idle"), []).unwrap();
    assert_eq!(read()["message"]["content"][0]["text"], "second");
    send(json!({ "type": "result", "session_id": "old" }));
}
