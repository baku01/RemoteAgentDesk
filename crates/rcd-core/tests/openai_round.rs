//! Turns through the OpenAI Responses API against a local server that follows a script, in the
//! format of its streaming events. The host is a fake that records what it is asked to do.

use std::io::Cursor;
use std::sync::Mutex;

use base64::Engine as _;
use futures_util::future::BoxFuture;
use rcd_core::agent::openai::models::DEFAULT_MODEL;
use rcd_core::agent::openai::{Client, Conversation};
use rcd_core::agent::{tool_definitions, AgentEvent, ToolRunner, Usage};
use rcd_core::protocol::{HostInfo, Image, Op};
use rcd_core::tools::Outcome;
use serde_json::{json, Value};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::sync::Notify;

mod support {
    pub mod http;
}

use support::http::fake_api;

const KEY: &str = "sk-proj-Synthetic-0123456789";

/// Answers every operation with the same outcome.
struct Host {
    ops: Mutex<Vec<Op>>,
    outcome: Outcome,
    screen_revoked: bool,
}

impl Host {
    fn new(outcome: Outcome) -> Self {
        Self {
            ops: Mutex::default(),
            outcome,
            screen_revoked: false,
        }
    }

    fn ops(&self) -> Vec<Op> {
        self.ops.lock().unwrap().clone()
    }
}

impl ToolRunner for Host {
    fn run(&self, op: Op) -> BoxFuture<'_, anyhow::Result<Outcome>> {
        self.ops.lock().unwrap().push(op);
        Box::pin(async move { Ok(self.outcome.clone()) })
    }

    fn screen_revoked(&self) -> bool {
        self.screen_revoked
    }
}

fn conversation(url: &str) -> Conversation {
    let host = HostInfo {
        id: "123456789".into(),
        name: "pc".into(),
        os: "Windows".into(),
        root: "C:\\".into(),
        shell: "powershell".into(),
        screen: true,
    };
    Conversation::new(Client::at(url, KEY).unwrap(), &host, DEFAULT_MODEL.into(), None)
}

fn received<T>(channel: &mut UnboundedReceiver<T>) -> Vec<T> {
    std::iter::from_fn(|| channel.try_recv().ok()).collect()
}

fn sse(events: &[Value]) -> (u16, String) {
    let mut stream = String::new();
    for event in events {
        let kind = event["type"].as_str().unwrap();
        stream.push_str(&format!("event: {kind}\ndata: {event}\n\n"));
    }
    (200, stream)
}

/// A complete answer with these items.
fn answer(output: Value) -> (u16, String) {
    let items = output.as_array().unwrap().iter().enumerate();
    let mut events: Vec<Value> = items
        .map(|(i, item)| json!({ "type": "response.output_item.done", "output_index": i, "item": item }))
        .collect();
    events.push(json!({ "type": "response.completed", "response": { "status": "completed", "output": output, "usage": null } }));
    sse(&events)
}

fn message(text: &str) -> Value {
    json!({ "type": "message", "role": "assistant", "status": "completed", "content": [{ "type": "output_text", "text": text }] })
}

fn call(id: &str, name: &str, arguments: &str) -> Value {
    json!({ "type": "function_call", "status": "completed", "call_id": id, "name": name, "arguments": arguments })
}

fn list(id: &str, path: &str) -> Value {
    call(id, "list", &json!({ "path": path }).to_string())
}

fn png() -> Image {
    Image {
        media_type: "image/png".into(),
        data: "iVBORw0KGgo=".into(),
    }
}

fn tool_round() -> Vec<Value> {
    serde_json::from_str(include_str!("fixtures/openai/tool_round.json")).unwrap()
}

#[tokio::test]
async fn a_tool_round_goes_back_whole_and_in_order() {
    let done = || answer(json!([message("É um gato.")]));
    let (url, mut requests) = fake_api(vec![sse(&tool_round()), done(), done()]).await;
    let (tx, mut events) = unbounded_channel();
    let host = Host::new(Outcome {
        image: Some(png()),
        ..Outcome::ok("foto é.png: PNG")
    });
    let mut first = conversation(&url);
    first.run_turn("o que é a foto?", &[], &host, &tx).await.unwrap();

    let expected = Op::Read {
        path: "foto é.png".into(),
        offset: None,
        limit: None,
    };
    assert_eq!(host.ops(), [expected]);
    let events = received(&mut events);
    assert_eq!(
        events,
        [
            AgentEvent::ThinkingStarted,
            AgentEvent::ThinkingDelta("Vou abrir ".into()),
            AgentEvent::ThinkingDelta("a imagem.".into()),
            AgentEvent::ThinkingDelta("\n\n".into()),
            AgentEvent::ThinkingDelta("Depois descrevo.".into()),
            AgentEvent::ThinkingFinished,
            AgentEvent::TextDelta("Já olho".into()),
            AgentEvent::TextDelta(" a foto.".into()),
            // 100 in, 40 of them cached; 25 out, 10 of them reasoning.
            AgentEvent::Usage(Usage {
                input: 60,
                cache_read: 40,
                cache_write: 0,
                output: 25,
                reasoning: 10,
            }),
            AgentEvent::ToolStarted {
                id: "call_1".into(),
                name: "read".into(),
                input: json!({ "path": "foto é.png" }),
            },
            AgentEvent::ToolFinished {
                id: "call_1".into(),
                ok: true,
                output: "foto é.png: PNG".into(),
                image: Some(png()),
            },
        ]
    );

    // Reopened, it goes on from the same items.
    let mut second = conversation(&url);
    second.restore(first.items().to_vec());
    second.run_turn("e a cor?", &[], &host, &tx).await.unwrap();

    let requests = received(&mut requests);
    assert_eq!(requests.len(), 3);
    for (head, body) in &requests {
        assert!(head.starts_with("post /v1/responses "), "{head}");
        let key = format!("authorization: bearer {}", KEY.to_ascii_lowercase());
        assert!(head.contains(&key), "{head}");
        assert_eq!((&body["stream"], &body["store"]), (&json!(true), &json!(false)));
        assert_eq!(body["parallel_tool_calls"], false);
        assert_eq!(body["reasoning"], json!({ "summary": "auto" }), "the model's own effort");
        assert!(body.get("previous_response_id").is_none());
        assert!(!body.to_string().contains(KEY));
    }
    let answered = &tool_round()[17]["response"]["output"];
    let result = json!({ "type": "function_call_output", "call_id": "call_1", "output": [
        { "type": "input_text", "text": "foto é.png: PNG" },
        { "type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo=", "detail": "auto" },
    ] });
    let prompt = |text: &str| json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] });
    let mut input = vec![prompt("o que é a foto?")];
    assert_eq!(requests[0].1["input"], json!(input));
    input.extend(answered.as_array().unwrap().iter().cloned());
    input.push(result);
    assert_eq!(requests[1].1["input"], json!(input));
    input.extend([message("É um gato."), prompt("e a cor?")]);
    assert_eq!(requests[2].1["input"], json!(input));
}

#[tokio::test]
async fn the_tools_are_ours_and_follow_the_screen_permission() {
    let done = || answer(json!([message("ok")]));
    let (url, mut requests) = fake_api(vec![done(), done()]).await;
    let (tx, _events) = unbounded_channel();
    let mut host = Host::new(Outcome::ok(""));
    let mut conversation = conversation(&url);
    conversation.run_turn("oi", &[], &host, &tx).await.unwrap();
    host.screen_revoked = true;
    conversation.set_model("gpt-5.4".into(), Some("none".into()));
    conversation.run_turn("oi", &[], &host, &tx).await.unwrap();

    let requests = received(&mut requests);
    for ((_, body), screen) in requests.iter().zip([true, false]) {
        let expected: Vec<Value> = tool_definitions(screen)
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool["name"],
                    "description": tool["description"],
                    "parameters": tool["input_schema"],
                    "strict": false,
                })
            })
            .collect();
        assert_eq!(body["tools"], json!(expected));
        assert_eq!(body["instructions"].as_str().unwrap().contains("screen_state"), screen);
    }
    assert_eq!(requests[0].1["model"], DEFAULT_MODEL);
    assert_eq!(requests[1].1["model"], "gpt-5.4");
    assert_eq!(requests[1].1["reasoning"]["effort"], "none", "not the same as the default");
}

#[tokio::test]
async fn attached_images_reach_the_model() {
    let (url, mut requests) = fake_api(vec![answer(json!([message("ok")]))]).await;
    let (tx, _events) = unbounded_channel();
    let mut gif = Cursor::new(Vec::new());
    let picture = image::DynamicImage::new_rgba8(2, 2);
    picture.write_to(&mut gif, image::ImageFormat::Gif).unwrap();
    let gif = Image {
        media_type: "image/gif".into(),
        data: base64::engine::general_purpose::STANDARD.encode(gif.into_inner()),
    };
    let host = Host::new(Outcome::ok(""));
    let images = [png(), gif];
    conversation(&url).run_turn("compare", &images, &host, &tx).await.unwrap();
    let (_, body) = requests.recv().await.unwrap();
    let content = &body["input"][0]["content"];
    assert_eq!(content[0]["image_url"], "data:image/png;base64,iVBORw0KGgo=", "as it was");
    // The API takes no animated GIF: a PNG of the first frame goes instead.
    let still = content[1]["image_url"].as_str().unwrap();
    assert!(still.starts_with("data:image/png;base64,iVBORw0KGgo"), "{still}");
    assert_eq!(content[2], json!({ "type": "input_text", "text": "compare" }));
}

#[tokio::test]
async fn nothing_runs_from_an_answer_that_did_not_complete() {
    let round = tool_round();
    let without_end = &round[..round.len() - 1];
    let ending = |last: Value| [without_end, &[last]].concat();
    let usage = json!({ "input_tokens": 9, "output_tokens": 1 });
    let cut_at = |reason: &str| {
        let details = json!({ "reason": reason });
        json!({ "type": "response.incomplete", "response": { "status": "incomplete", "incomplete_details": details, "usage": usage } })
    };
    let error = json!({ "code": "server_error", "message": format!("Failed for {KEY}.") });
    let failed = json!({ "type": "response.failed", "response": { "status": "failed", "error": error } });
    let nested = json!({ "type": "error", "error": error });
    let flat = json!({ "type": "error", "code": "ERR", "message": "Something went wrong" });
    let mut other_call = round[17].clone();
    other_call["response"]["output"][2]["arguments"] = json!("{\"path\":\"outra.png\"}");
    let mut unfinished = round[17].clone();
    unfinished["response"]["status"] = json!("in_progress");
    for (events, expected, charged) in [
        (without_end.to_vec(), "terminou antes do fim", false),
        (ending(cut_at("max_output_tokens")), "limite de tokens", true),
        (ending(cut_at("content_filter")), "filtro de conteúdo", true),
        (ending(failed), "server_error", false),
        (ending(flat), "Something went wrong", false),
        (ending(nested), "server_error", false),
        (ending(other_call), "não conferem", true),
        (ending(unfinished), "sem concluí-la", true),
    ] {
        let (url, mut requests) = fake_api(vec![sse(&events), answer(json!([message("ok")]))]).await;
        let (tx, mut events) = unbounded_channel();
        let host = Host::new(Outcome::ok(""));
        let mut conversation = conversation(&url);
        let error = conversation.run_turn("oi", &[], &host, &tx).await.unwrap_err();
        let shown = format!("{error:#} {error:?}");
        assert!(shown.contains(expected) && !shown.contains(KEY), "{shown}");
        assert!(host.ops().is_empty(), "{expected}");
        assert_eq!(received(&mut requests).len(), 1, "not sent again: {expected}");
        let usages = received(&mut events).iter().filter(|e| matches!(e, AgentEvent::Usage(_))).count();
        assert_eq!(usages, usize::from(charged), "{expected}");
        // The prompt stays, nothing of the answer does, and the user can go on.
        assert_eq!(conversation.items().len(), 1, "{expected}");
        conversation.run_turn("de novo", &[], &host, &tx).await.unwrap();
    }
}

/// What the API answers, what runs on the host and the error the turn ends with.
type CallCase = (Vec<(u16, String)>, &'static [&'static str], Option<&'static str>);

#[tokio::test]
async fn each_call_runs_once() {
    let done = || answer(json!([message("ok")]));
    let paths = |host: &Host| -> Vec<String> {
        let ops = host.ops();
        let paths = ops.iter().map(|op| match op {
            Op::List { path } => path.clone(),
            other => panic!("unexpected {other:?}"),
        });
        paths.collect()
    };
    let ask = |calls: &[(&str, &str)]| {
        let calls: Vec<Value> = calls.iter().map(|(id, path)| list(id, path)).collect();
        answer(json!(calls))
    };
    let cases: [CallCase; 5] = [
        (vec![ask(&[("1", "a"), ("2", "b")]), done()], &["a", "b"], None),
        (vec![ask(&[("1", "a"), ("1", "a")]), done()], &["a"], None),
        (vec![ask(&[("1", "a"), ("1", "b")])], &[], Some("duas chamadas")),
        (vec![ask(&[("1", "a")]), ask(&[("1", "a")])], &["a"], Some("já tem resultado")),
        (vec![ask(&[("", "a")])], &[], Some("incompleta")),
    ];
    for (answers, ran, failure) in cases {
        let (url, mut requests) = fake_api(answers).await;
        let (tx, _events) = unbounded_channel();
        let host = Host::new(Outcome::ok("feito"));
        let result = conversation(&url).run_turn("oi", &[], &host, &tx).await;
        assert_eq!(paths(&host), ran);
        match failure {
            Some(text) => assert!(result.unwrap_err().to_string().contains(text), "{text}"),
            None => {
                result.unwrap();
                let (_, last) = received(&mut requests).pop().unwrap();
                let input = last["input"].as_array().unwrap();
                let ids = |kind: &str| -> Vec<Value> {
                    let items = input.iter().filter(|item| item["type"] == kind);
                    items.map(|item| item["call_id"].clone()).collect()
                };
                assert_eq!(ids("function_call").len(), ran.len());
                assert_eq!(ids("function_call"), ids("function_call_output"));
            }
        }
    }
}

#[tokio::test]
async fn the_model_is_told_when_a_call_fails() {
    let first = answer(json!([call("1", "read", "{\"path\":"), list("2", "x")]));
    let (url, mut requests) = fake_api(vec![first, answer(json!([message("ok")]))]).await;
    let (tx, _events) = unbounded_channel();
    let host = Host::new(Outcome::err("access denied"));
    conversation(&url).run_turn("oi", &[], &host, &tx).await.unwrap();
    assert_eq!(host.ops().len(), 1, "broken arguments never reach the host");
    let (_, body) = received(&mut requests).pop().unwrap();
    let broken = body["input"][3]["output"].as_str().unwrap();
    assert!(broken.starts_with("The tool call failed.\ntool input must be"), "{broken}");
    assert_eq!(body["input"][4]["output"], "The tool call failed.\naccess denied");
}

/// Takes the operation and never answers.
#[derive(Default)]
struct Stuck(Notify);

impl ToolRunner for Stuck {
    fn run(&self, _op: Op) -> BoxFuture<'_, anyhow::Result<Outcome>> {
        self.0.notify_one();
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn a_cancelled_call_is_answered_before_the_next_prompt() {
    let (url, mut requests) = fake_api(vec![answer(json!([list("1", "a")])), answer(json!([message("ok")]))]).await;
    let (tx, _events) = unbounded_channel();
    let mut conversation = conversation(&url);
    let stuck = Stuck::default();
    tokio::select! {
        result = conversation.run_turn("oi", &[], &stuck, &tx) => panic!("ended on its own: {result:?}"),
        _ = stuck.0.notified() => {}
    }
    let host = Host::new(Outcome::ok(""));
    conversation.run_turn("continue", &[], &host, &tx).await.unwrap();
    assert!(host.ops().is_empty(), "the interrupted action is not repeated");
    let (_, body) = received(&mut requests).pop().unwrap();
    let input = body["input"].as_array().unwrap();
    let kinds: Vec<&Value> = input.iter().map(|item| &item["type"]).collect();
    assert_eq!(kinds, ["message", "function_call", "function_call_output", "message"]);
    assert!(body["input"][2]["output"].as_str().unwrap().contains("may have taken effect"));
}

fn thought(id: &str) -> Value {
    let summary = json!([{ "type": "summary_text", "text": "Vou listar." }]);
    json!({ "type": "reasoning", "id": id, "summary": summary, "encrypted_content": "CIPHER" })
}

#[tokio::test]
async fn reasoning_the_api_cannot_read_is_left_out_once() {
    let refused = || {
        let error = json!({ "type": "invalid_request_error", "code": "invalid_encrypted_content", "message": "Not verified" });
        (400, json!({ "error": error }).to_string())
    };
    let mut asked = list("1", "a");
    asked["id"] = json!("fc_1");
    let replies = vec![
        answer(json!([thought("rs_1"), asked])),
        refused(),
        answer(json!([thought("rs_2"), message("ok")])),
        refused(),
        refused(),
    ];
    let (url, mut requests) = fake_api(replies).await;
    let (tx, _events) = unbounded_channel();
    let host = Host::new(Outcome::ok("a.txt"));
    let mut conversation = conversation(&url);
    conversation.run_turn("oi", &[], &host, &tx).await.unwrap();
    assert_eq!(host.ops().len(), 1, "what ran does not run again");

    // Refused again with nothing left to take out, it is an error.
    let error = conversation.run_turn("e agora?", &[], &host, &tx).await.unwrap_err();
    assert!(error.to_string().contains("400"), "{error}");
    assert_eq!(host.ops().len(), 1);

    let requests = received(&mut requests);
    assert_eq!(requests.len(), 5);
    let kinds = |n: usize| -> Vec<&str> {
        let input = requests[n].1["input"].as_array().unwrap();
        input.iter().map(|item| item["type"].as_str().unwrap()).collect()
    };
    assert_eq!(kinds(1), ["message", "reasoning", "function_call", "function_call_output"]);
    assert_eq!(kinds(2), ["message", "function_call", "function_call_output"]);
    assert_eq!(requests[1].1["input"][2]["id"], "fc_1");
    assert!(requests[2].1["input"][1].get("id").is_none(), "it would ask for its reasoning");
    // What came later is sent, until it is refused too.
    assert_eq!(kinds(3)[3..], ["reasoning", "message", "message"]);
    assert_eq!(kinds(4)[3..], ["message", "message"]);
    // The user still has what was shown of it.
    let items = conversation.items().iter();
    let summaries = items.filter(|item| item["summary"][0]["text"] == "Vou listar.");
    assert_eq!(summaries.count(), 2);
}

#[tokio::test]
async fn reasoning_that_led_to_nothing_is_not_sent() {
    let replies = vec![answer(json!([thought("rs_1")])), answer(json!([message("ok")]))];
    let (url, mut requests) = fake_api(replies).await;
    let (tx, _events) = unbounded_channel();
    let host = Host::new(Outcome::ok(""));
    let mut conversation = conversation(&url);
    conversation.run_turn("oi", &[], &host, &tx).await.unwrap();
    conversation.run_turn("continue", &[], &host, &tx).await.unwrap();
    let (_, body) = received(&mut requests).pop().unwrap();
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 2);
    assert!(input.iter().all(|item| item["role"] == "user"), "{input:?}");
}

#[tokio::test]
async fn an_account_without_summaries_still_works() {
    let refused = json!({ "message": "Not verified", "type": "invalid_request_error", "param": "reasoning.summary", "code": null });
    let refused = json!({ "error": refused });
    let done = || answer(json!([message("ok")]));
    let (url, mut requests) = fake_api(vec![(400, refused.to_string()), done(), done()]).await;
    let (tx, _events) = unbounded_channel();
    let host = Host::new(Outcome::ok(""));
    let mut conversation = conversation(&url);
    conversation.run_turn("oi", &[], &host, &tx).await.unwrap();
    conversation.run_turn("oi", &[], &host, &tx).await.unwrap();
    let requests = received(&mut requests);
    let asked: Vec<&Value> = requests.iter().map(|(_, body)| &body["reasoning"]["summary"]).collect();
    assert_eq!(asked, [&json!("auto"), &Value::Null, &Value::Null]);
}

#[tokio::test]
async fn a_busy_api_is_asked_again_and_the_action_runs_once() {
    let busy = json!({ "error": { "message": "Slow down", "type": "rate_limit_error", "param": null, "code": "slow_down" } });
    let busy = || (429, busy.to_string());
    let replies = vec![busy(), busy(), answer(json!([list("1", "a")])), answer(json!([message("ok")]))];
    let (url, mut requests) = fake_api(replies).await;
    let (tx, _events) = unbounded_channel();
    let host = Host::new(Outcome::ok(""));
    conversation(&url).run_turn("oi", &[], &host, &tx).await.unwrap();
    let bodies = received(&mut requests);
    assert_eq!((bodies.len(), host.ops().len()), (4, 1));
    assert_eq!(bodies[0].1, bodies[2].1);
}

#[tokio::test]
async fn a_choice_the_api_would_refuse_is_not_sent() {
    let (url, mut requests) = fake_api(vec![answer(json!([message("ok")]))]).await;
    let (tx, _events) = unbounded_channel();
    let host = Host::new(Outcome::ok(""));
    let mut conversation = conversation(&url);
    for (model, effort) in [("claude-opus-5-5", "high"), (DEFAULT_MODEL, "none"), (DEFAULT_MODEL, "ultra")] {
        conversation.set_model(model.into(), Some(effort.into()));
        let result = conversation.run_turn("oi", &[], &host, &tx).await;
        assert!(result.is_err(), "{model} {effort}");
    }
    assert!(conversation.items().is_empty() && received(&mut requests).is_empty());
}
