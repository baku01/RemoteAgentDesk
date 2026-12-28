//! Conversations with the Codex CLI, played by a fake, from the choice of service to the disk and
//! back: resuming, changing service, refusals and stopping. The remote computer is a fake too.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use futures_util::future::BoxFuture;
use rcd_core::agent::codex::Refusal;
use rcd_core::agent::{self, models, AgentConfig, AgentEvent, Backend, Target, ToolRunner, Usage};
use rcd_core::chat::Chat;
use rcd_core::history::snapshot::{self, Conversation, Native};
use rcd_core::history::{transcript, Entry};
use rcd_core::protocol::{HostInfo, Op};
use rcd_core::tools::Outcome;
use serde_json::{json, Value};
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::Notify;

#[path = "fixtures/codex/fake.rs"]
mod fake;
#[path = "fixtures/codex/steps.rs"]
mod steps;
mod support {
    pub mod http;
}

use fake::{usual, Fake};
use steps::{account, done, ended, list, said, saying, sign_in, turn, usage};
use support::http::fake_api;

const MODEL: &str = "test-codex";
const ANTHROPIC_KEY: &str = "sk-ant-synthetic";
/// Part of `snapshot::LOST_PART`.
const LOST: &str = "could not read the last saved part";

/// Does everything it is asked, or never finishes the first thing.
#[derive(Default)]
struct Host {
    ops: Mutex<Vec<Op>>,
    stuck: bool,
    asked: Notify,
}

impl ToolRunner for Host {
    fn run(&self, op: Op) -> BoxFuture<'_, anyhow::Result<Outcome>> {
        self.ops.lock().unwrap().push(op);
        self.asked.notify_one();
        Box::pin(async move {
            if self.stuck {
                std::future::pending::<()>().await;
            }
            Ok(Outcome::ok("a.txt"))
        })
    }
}

fn info() -> HostInfo {
    HostInfo {
        id: "123456789".into(),
        name: "pc".into(),
        os: "Windows".into(),
        root: "C:\\work".into(),
        shell: "powershell".into(),
        screen: false,
    }
}

/// The service as chosen in the app before it knows the account's models.
fn codex(fake: &Fake) -> AgentConfig {
    AgentConfig {
        backend: Backend::CodexCli,
        target: Target::Codex(Some(fake.codex.clone())),
        model: String::new(),
        effort: None,
    }
}

fn anthropic(url: String) -> AgentConfig {
    AgentConfig {
        backend: Backend::Anthropic,
        target: Target::Http {
            base_url: url,
            api_key: Some(ANTHROPIC_KEY.into()),
        },
        model: "claude-test".into(),
        effort: None,
    }
}

/// An answer of the Messages API.
fn anthropic_answer(text: &str) -> (u16, String) {
    let events = [
        json!({ "type": "message_start", "message": { "id": "m1", "usage": { "input_tokens": 7 } } }),
        json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
        json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": text } }),
        json!({ "type": "content_block_stop", "index": 0 }),
        json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" }, "usage": { "output_tokens": 3 } }),
        json!({ "type": "message_stop" }),
    ];
    let event = |event: &Value| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap());
    (200, events.iter().map(event).collect())
}

/// A whole turn as the app runs it, saved however it ends. With what the user is told, before the
/// turn or during it.
async fn send(chat: &mut Chat, config: &AgentConfig, prompt: &str, host: &Host, root: &Path) -> (Option<String>, anyhow::Result<()>) {
    let mut notice = chat.prepare(config.clone(), prompt, 0).unwrap();
    let (tx, mut rx) = unbounded_channel();
    let result = chat.run_turn(prompt, &[], host, &tx).await;
    let mut usage = Usage::default();
    while let Ok(event) = rx.try_recv() {
        match event {
            AgentEvent::Usage(request) => usage.add(&request),
            AgentEvent::Notice(text) => notice = Some(text),
            _ => {}
        }
    }
    chat.save(root, &usage, result.is_ok()).await.unwrap();
    (notice, result)
}

/// One that goes well, in a conversation that simply goes on.
async fn goes_on(chat: &mut Chat, config: &AgentConfig, prompt: &str, host: &Host, root: &Path) {
    let (notice, result) = send(chat, config, prompt, host, root).await;
    result.unwrap();
    assert_eq!(notice, None);
}

fn reopened(conversation: Conversation) -> Chat {
    let mut chat = Chat::new(info());
    chat.open(conversation);
    chat
}

fn id(chat: &Chat) -> String {
    chat.meta().unwrap().id.clone()
}

/// What each turn sent, the opening of its thread included.
fn inputs(fake: &Fake) -> Vec<Vec<String>> {
    let text = |part: &Value| part["text"].as_str().unwrap().to_string();
    let turns = fake.received("turn/start");
    turns
        .iter()
        .map(|turn| turn["input"].as_array().unwrap().iter().map(text).collect())
        .collect()
}

fn files(folder: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let paths = std::fs::read_dir(folder).unwrap().map(|entry| entry.unwrap().path());
    let mut files: Vec<_> = paths.map(|path| (path.clone(), std::fs::read(&path).unwrap())).collect();
    files.sort();
    files
}

fn refusal<T>(result: anyhow::Result<T>) -> Refusal {
    result.err().expect("it should refuse").downcast().unwrap()
}

fn signed_out() -> Value {
    let mut answer = usual("account/read");
    answer["account"] = Value::Null;
    json!([[{ "result": answer }]])
}

fn user(text: &str) -> Entry {
    Entry::User {
        text: text.into(),
        images: vec![],
    }
}

fn answer(text: &str) -> Entry {
    Entry::Assistant(text.into())
}

#[tokio::test]
async fn a_conversation_is_saved_and_resumed() {
    let first = turn(vec![usage("turn-1", 100, 40, 10), list("rpc-1", "call-1", ".")]);
    let fake = Fake::new(json!({
        "turn/start": [first, saying("turn-2", "De nada.")],
        "reply:rpc-1": [[said("turn-1", "m", "Há um arquivo."), done("turn-1")]],
    }));
    let config = codex(&fake);
    let root = tempfile::tempdir().unwrap();
    let host = Host::default();
    let mut chat = Chat::new(info());
    goes_on(&mut chat, &config, "o que há aqui?", &host, root.path()).await;
    assert_eq!(*host.ops.lock().unwrap(), [Op::List { path: ".".into() }]);
    let meta = chat.meta().unwrap().clone();
    // The model was left to the CLI, and the record says which one it was.
    assert_eq!((meta.model.as_str(), meta.turns), (MODEL, 1));
    let spent = Usage {
        input: 60,
        cache_read: 40,
        output: 10,
        ..Usage::default()
    };
    assert_eq!(meta.usage, spent);
    goes_on(&mut chat, &config, "obrigado", &host, root.path()).await;
    assert_eq!(fake.received("thread/start").len(), 1, "the same thread");

    let saved = snapshot::open_in(root.path(), &meta.id).unwrap();
    assert_eq!((saved.index.backend, saved.index.interrupted), (Some(Backend::CodexCli), false));
    assert_eq!(saved.native, Some(Native::CodexCli));
    let stretches = saved.stretches();
    assert_eq!(stretches.len(), 1);
    let author = &stretches[0].0;
    assert_eq!((author.backend, author.model.as_str()), (Some(Backend::CodexCli), MODEL));
    drop(chat);

    // Opened again, it goes on in the same conversation, told as text to a new thread.
    fake.script(json!({ "turn/start": [saying("turn-1", "Texto."), saying("turn-2", "Isso.")] }));
    let mut chat = reopened(saved);
    goes_on(&mut chat, &config, "de que tipo?", &host, root.path()).await;
    goes_on(&mut chat, &config, "só texto?", &host, root.path()).await;
    assert_eq!((id(&chat), chat.meta().unwrap().turns), (meta.id, 4));
    assert_eq!(snapshot::list_in(root.path()).len(), 1);
    assert_eq!(host.ops.lock().unwrap().len(), 1, "nothing ran again");
    let inputs = inputs(&fake);
    assert_eq!(fake.received("thread/start").len(), 2);
    let opening = &inputs[2][0];
    for told in [
        "User: o que há aqui?",
        r#"Tool list {"path":"."} -> ok: a.txt"#,
        "Assistant: De nada.",
    ] {
        assert!(opening.contains(told), "{told} not in {opening}");
    }
    assert!(!opening.contains(LOST), "{opening}");
    assert_eq!(inputs[2][1], "de que tipo?");
    assert_eq!(inputs[3], ["só texto?"], "told once");
}

#[tokio::test]
async fn a_reopened_conversation_goes_on_with_the_account_in_use() {
    let fake = Fake::new(json!({ "account/read": [[account("ana")]], "turn/start": [saying("turn-1", "Olá.")] }));
    let config = codex(&fake);
    let root = tempfile::tempdir().unwrap();
    let host = Host::default();
    let mut chat = Chat::new(info());
    goes_on(&mut chat, &config, "oi", &host, root.path()).await;
    let folder = root.path().join(id(&chat));
    drop(chat);

    sign_in(&fake, "bia", vec![saying("turn-1", "Sigo aqui.")]).await;
    // The first time it is told of the change, and the second there is none.
    for expected in [Some("A conversa continua na conta bia@example.com."), None] {
        let saved = snapshot::open_in(root.path(), folder.file_name().unwrap().to_str().unwrap()).unwrap();
        let mut chat = reopened(saved);
        let (notice, result) = send(&mut chat, &config, "e agora?", &host, root.path()).await;
        result.unwrap();
        assert_eq!(notice.as_deref(), expected);
        assert!(inputs(&fake).pop().unwrap()[0].contains("User: oi"));
    }
    assert_eq!(snapshot::list_in(root.path()).len(), 1);
    // Whose accounts they were is not in the conversation.
    for (path, bytes) in files(&folder) {
        assert!(!String::from_utf8_lossy(&bytes).contains("example.com"), "{path:?}");
    }
}

#[tokio::test]
async fn a_model_that_was_refused_is_not_an_author() {
    let (url, _requests) = fake_api(vec![anthropic_answer("Olá.")]).await;
    let fake = Fake::new(json!({ "turn/start": [saying("turn-1", "Oi.")] }));
    let config = codex(&fake);
    let root = tempfile::tempdir().unwrap();
    let host = Host::default();
    let mut chat = Chat::new(info());
    goes_on(&mut chat, &config, "oi", &host, root.path()).await;
    let other = AgentConfig {
        model: "other".into(),
        ..config
    };
    let (_, result) = send(&mut chat, &other, "e aí?", &host, root.path()).await;
    assert!(result.is_err());
    assert_eq!(chat.meta().unwrap().model, MODEL);

    let (_, result) = send(&mut chat, &anthropic(url), "e agora?", &host, root.path()).await;
    result.unwrap();
    let copy = snapshot::open_in(root.path(), &id(&chat)).unwrap();
    let earlier = &copy.index.authors[0];
    assert_eq!((earlier.backend, earlier.model.as_str()), (Some(Backend::CodexCli), MODEL));
}

#[tokio::test]
async fn a_program_that_is_not_found_sends_nothing() {
    let fake = Fake::new(json!({ "turn/start": [saying("turn-1", "Oi."), saying("turn-2", "Voltei.")] }));
    let config = codex(&fake);
    let root = tempfile::tempdir().unwrap();
    let host = Host::default();
    let mut chat = Chat::new(info());
    goes_on(&mut chat, &config, "oi", &host, root.path()).await;
    let lost = AgentConfig {
        target: Target::Http {
            base_url: String::new(),
            api_key: Some(String::new()),
        },
        ..config.clone()
    };
    let (_, result) = send(&mut chat, &lost, "e aí?", &host, root.path()).await;
    assert!(result.is_err());
    assert_eq!(chat.meta().unwrap().turns, 1);
    // Found again, it is where it was.
    goes_on(&mut chat, &config, "e agora?", &host, root.path()).await;
    assert_eq!(fake.received("thread/start").len(), 1);
}

#[tokio::test]
async fn it_is_told_of_a_part_that_was_lost() {
    let answers = json!({ "turn/start": [saying("turn-1", "um"), saying("turn-2", "dois")] });
    let fake = Fake::new(answers);
    let config = codex(&fake);
    let root = tempfile::tempdir().unwrap();
    let host = Host::default();
    let mut chat = Chat::new(info());
    goes_on(&mut chat, &config, "primeiro", &host, root.path()).await;
    goes_on(&mut chat, &config, "segundo", &host, root.path()).await;
    std::fs::write(root.path().join(id(&chat)).join("snapshot-2.json"), "{").unwrap();

    let saved = snapshot::open_in(root.path(), &id(&chat)).unwrap();
    assert!(saved.recovered);
    let mut chat = reopened(saved);
    goes_on(&mut chat, &config, "terceiro", &host, root.path()).await;
    goes_on(&mut chat, &config, "quarto", &host, root.path()).await;
    let inputs = inputs(&fake);
    let opening = &inputs[2][0];
    assert_eq!(opening.matches(LOST).count(), 1, "{opening}");
    assert!(opening.contains("User: primeiro") && !opening.contains("segundo"), "{opening}");
    assert_eq!(inputs[2][1], "terceiro");
    assert_eq!(inputs[3], ["quarto"], "told once");

    // It is not something the user said.
    let saved = snapshot::open_in(root.path(), &id(&chat)).unwrap();
    let expected = [
        user("primeiro"),
        answer("um"),
        user("terceiro"),
        answer("um"),
        user("quarto"),
        answer("dois"),
    ];
    assert_eq!(transcript(&saved.messages), expected);
}

#[tokio::test]
async fn a_part_lost_before_other_changes_of_service_is_still_told() {
    let replies = ["um", "dois", "três", "cinco"].map(anthropic_answer);
    let (url, mut requests) = fake_api(replies.to_vec()).await;
    let claude = anthropic(url);
    let fake = Fake::new(json!({ "turn/start": [saying("turn-1", "certo")] }));
    let config = codex(&fake);
    let root = tempfile::tempdir().unwrap();
    let host = Host::default();
    let mut chat = Chat::new(info());
    goes_on(&mut chat, &claude, "primeiro", &host, root.path()).await;
    goes_on(&mut chat, &claude, "segundo", &host, root.path()).await;
    std::fs::write(root.path().join(id(&chat)).join("snapshot-2.json"), "{").unwrap();

    let mut chat = reopened(snapshot::open_in(root.path(), &id(&chat)).unwrap());
    goes_on(&mut chat, &claude, "terceiro", &host, root.path()).await;
    for (config, prompt) in [(&config, "quarto"), (&claude, "quinto"), (&config, "sexto")] {
        let (notice, result) = send(&mut chat, config, prompt, &host, root.path()).await;
        result.unwrap();
        assert!(notice.is_some(), "{prompt}: a copy");
        assert!(snapshot::open_in(root.path(), &id(&chat)).unwrap().index.lost_part, "{prompt}");
    }

    let inputs = inputs(&fake);
    assert_eq!(inputs.len(), 2);
    for input in &inputs {
        assert_eq!(input[0].matches(LOST).count(), 1, "{}", input[0]);
    }
    let bodies = std::iter::from_fn(|| requests.try_recv().ok()).map(|(_, body)| body["messages"].to_string());
    let told: Vec<usize> = bodies.map(|body| body.matches(LOST).count()).collect();
    assert_eq!(told, [0, 0, 1, 1]);
}

#[tokio::test]
async fn changing_service_goes_on_in_copies() {
    let replies = vec![anthropic_answer("Olá do primeiro."), anthropic_answer("Voltei.")];
    let (url, mut requests) = fake_api(replies).await;
    let claude = anthropic(url);
    let fake = Fake::new(json!({
        "turn/start": [turn(vec![list("rpc-1", "call-1", ".")])],
        "reply:rpc-1": [[said("turn-1", "m", "Há um arquivo."), done("turn-1")]],
    }));
    let root = tempfile::tempdir().unwrap();
    let host = Host::default();
    let mut chat = Chat::new(info());
    goes_on(&mut chat, &claude, "oi", &host, root.path()).await;
    let first = id(&chat);
    let before = files(&root.path().join(&first));

    let (notice, result) = send(&mut chat, &codex(&fake), "e aqui?", &host, root.path()).await;
    result.unwrap();
    let told = "A conversa continua em uma cópia no Codex CLI, que recebe o texto anterior.";
    assert_eq!(notice.as_deref(), Some(told));
    let second = id(&chat);
    let copied = files(&root.path().join(&second));
    let inputs = inputs(&fake);
    assert!(inputs[0][0].contains("User: oi") && inputs[0][0].contains("Assistant: Olá do primeiro."));
    assert_eq!(inputs[0][1], "e aqui?");
    assert!(!Value::from(fake.log()).to_string().contains(ANTHROPIC_KEY));

    let (notice, result) = send(&mut chat, &claude, "e agora?", &host, root.path()).await;
    result.unwrap();
    assert!(notice.unwrap().contains("na API da Anthropic"));
    fake.closed().await;
    requests.recv().await.unwrap();
    let (_, body) = requests.recv().await.unwrap();
    let sent = body["messages"].to_string();
    for said in ["Olá do primeiro.", "Ação já executada: list", "Há um arquivo.", "e agora?"] {
        assert!(sent.contains(said), "{said} not in {sent}");
    }
    assert!(!sent.contains("call-1"), "{sent}");

    assert_eq!(snapshot::list_in(root.path()).len(), 3);
    assert_eq!(files(&root.path().join(&first)), before);
    assert_eq!(files(&root.path().join(&second)), copied);
    let last = snapshot::open_in(root.path(), &id(&chat)).unwrap();
    assert_eq!(last.index.parent_id, Some(second));
}

#[tokio::test]
async fn signed_out_nothing_is_sent_and_the_conversation_stays_where_it_was() {
    let (url, _requests) = fake_api(vec![anthropic_answer("Olá."), anthropic_answer("Continuo.")]).await;
    let claude = anthropic(url);
    let fake = Fake::new(json!({ "account/read": signed_out() }));
    let config = codex(&fake);
    let root = tempfile::tempdir().unwrap();
    let host = Host::default();

    // A new conversation is not saved, and keeps nothing of the prompt.
    let mut chat = Chat::new(info());
    let (_, result) = send(&mut chat, &config, "segredo", &host, root.path()).await;
    assert_eq!(refusal(result), Refusal::SignedOut);
    fake.closed().await;
    assert!(chat.meta().is_none() && chat.backend().is_none());
    assert!(snapshot::list_in(root.path()).is_empty());

    // One with another service goes on there as if nothing had happened.
    goes_on(&mut chat, &claude, "oi", &host, root.path()).await;
    let original = id(&chat);
    let before = files(&root.path().join(&original));
    let (_, result) = send(&mut chat, &config, "segredo", &host, root.path()).await;
    assert_eq!(refusal(result), Refusal::SignedOut);
    assert_eq!(chat.backend(), Some(Backend::Anthropic));
    assert_eq!(files(&root.path().join(&original)), before);
    goes_on(&mut chat, &claude, "ainda aí?", &host, root.path()).await;
    assert_eq!((id(&chat), chat.meta().unwrap().turns), (original, 2));
    assert_eq!(snapshot::list_in(root.path()).len(), 1);
    assert!(fake.received("thread/start").is_empty() && !Value::from(fake.log()).to_string().contains("segredo"));

    // Signed in, the same choice works, and a login lost later saves nothing either.
    let first = json!([{ "result": usual("account/read") }]);
    let accounts = json!([first, signed_out()[0]]);
    fake.script(json!({ "account/read": accounts, "turn/start": [saying("turn-1", "Oi.")] }));
    let (notice, result) = send(&mut chat, &config, "e você?", &host, root.path()).await;
    result.unwrap();
    assert!(notice.unwrap().contains("no Codex CLI"));
    let copy = id(&chat);
    let before = files(&root.path().join(&copy));
    let (_, result) = send(&mut chat, &config, "segredo", &host, root.path()).await;
    assert_eq!(refusal(result), Refusal::SignedOut);
    assert_eq!((id(&chat), chat.backend()), (copy.clone(), Some(Backend::CodexCli)));
    assert_eq!(files(&root.path().join(&copy)), before);
}

#[tokio::test]
async fn a_stopped_turn_is_saved_and_not_run_again() {
    let steps = vec![json!({ "beat": true }), list("rpc-1", "call-1", ".")];
    let fake = Fake::new(json!({
        "turn/start": [turn(steps)],
        "turn/interrupt": [[{ "result": {} }, ended("turn-1", "interrupted", Value::Null)]],
    }));
    let config = codex(&fake);
    let root = tempfile::tempdir().unwrap();
    let mut chat = Chat::new(info());
    let host = Host {
        stuck: true,
        ..Host::default()
    };
    chat.prepare(config.clone(), "liste", 0).unwrap();
    let (tx, _events) = unbounded_channel();
    tokio::select! {
        result = chat.run_turn("liste", &[], &host, &tx) => panic!("{result:?}"),
        _ = host.asked.notified() => {}
    }
    let meta = chat.save(root.path(), &Usage::default(), false).await.unwrap().unwrap();
    assert_eq!(meta.model, MODEL);
    // Neither the CLI nor what it had started is left running.
    fake.closed().await;
    fake.quiet().await;
    assert_eq!(fake.received("turn/interrupt").len(), 1);

    let saved = snapshot::open_in(root.path(), &meta.id).unwrap();
    assert!(saved.index.interrupted);
    // Both in the same chat and after opening it again.
    for mut chat in [chat, reopened(saved)] {
        let copy = tempfile::tempdir().unwrap();
        let folder = copy.path().join(&meta.id);
        std::fs::create_dir(&folder).unwrap();
        for (path, bytes) in files(&root.path().join(&meta.id)) {
            std::fs::write(folder.join(path.file_name().unwrap()), bytes).unwrap();
        }
        fake.script(json!({ "turn/start": [saying("turn-1", "Pronto.")] }));
        let host = Host::default();
        goes_on(&mut chat, &config, "e agora?", &host, copy.path()).await;
        assert!(host.ops.lock().unwrap().is_empty());
        assert_eq!(chat.meta().unwrap().turns, 2);
        let last = inputs(&fake).pop().unwrap();
        let told = r#"Tool list {"path":"."} -> error: [Request interrupted"#;
        assert!(last[0].contains(told), "{last:?}");
        assert_eq!(last[1], "e agora?");
        assert!(!snapshot::open_in(copy.path(), &meta.id).unwrap().index.interrupted);
    }
}

#[tokio::test]
async fn checking_tells_who_is_signed_in_or_what_is_missing() {
    let fake = Fake::new(json!({}));
    let ready = agent::check(&codex(&fake)).await.unwrap();
    assert_eq!(ready.version.as_deref(), Some("0.180.0"));
    let account = ready.account.unwrap();
    let account = (account.email.as_deref(), account.plan.as_deref());
    assert_eq!(account, (Some("ana@example.com"), Some("plus")));
    let ids: Vec<&str> = ready.models.iter().map(|model| model.id.as_str()).collect();
    assert_eq!(ids, [MODEL, "test-text"]);
    assert_eq!(models::list(&codex(&fake)).await.unwrap(), ready.models);
    assert_eq!(models::preferred(Backend::CodexCli, &ready.models).unwrap().id, MODEL);
    assert!(fake.received("thread/start").is_empty(), "nothing was generated");

    let elsewhere = json!({ "userAgent": "fake", "codexHome": std::env::temp_dir() });
    for (answers, expected) in [
        (json!({ "version": "0.179.0" }), Refusal::Outdated("0.179.0".into())),
        (json!({ "initialize": [[{ "result": elsewhere }]] }), Refusal::WrongHome),
        (json!({ "account/read": signed_out() }), Refusal::SignedOut),
    ] {
        let fake = Fake::new(answers);
        assert_eq!(refusal(agent::check(&codex(&fake)).await), expected);
        assert_eq!(refusal(models::list(&codex(&fake)).await), expected);
        assert!(fake.received("model/list").is_empty());
    }
}
