//! A conversation from the choice of service to the disk and back, against local servers and a
//! fake credential store. The remote computer is a fake too.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use futures_util::future::BoxFuture;
use rcd_core::agent::secrets::{KeySource, OpenAiKey, Secret, Vault, VaultError};
use rcd_core::agent::{self, openai, AgentConfig, Backend, ClaudeSettings, Target, ToolRunner, Usage};
use rcd_core::chat::Chat;
use rcd_core::history::snapshot::{self, Conversation, Native};
use rcd_core::history::{transcript, Entry};
use rcd_core::protocol::{HostInfo, Op};
use rcd_core::tools::Outcome;
use serde_json::{json, Value};
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::Notify;

mod support {
    pub mod http;
}

use support::http::fake_api;

const KEY: &str = "sk-proj-synthetic-0123456789";
const ANTHROPIC_KEY: &str = "sk-ant-synthetic";
/// A conversation of the fixtures, saved before there was more than one service.
const LEGACY: &str = "0069300000-0000000b";

#[derive(Default)]
struct FakeVault {
    saved: Mutex<Option<Secret>>,
    failure: Option<VaultError>,
}

impl FakeVault {
    fn failing(failure: VaultError) -> Self {
        Self {
            failure: Some(failure),
            ..Self::default()
        }
    }

    fn check(&self) -> Result<(), VaultError> {
        self.failure.map_or(Ok(()), Err)
    }
}

impl Vault for FakeVault {
    fn read(&self, _: &str) -> Result<Option<Secret>, VaultError> {
        self.check()?;
        Ok(self.saved.lock().unwrap().clone())
    }

    fn write(&self, _: &str, secret: &Secret) -> Result<(), VaultError> {
        self.check()?;
        *self.saved.lock().unwrap() = Some(secret.clone());
        Ok(())
    }

    fn remove(&self, _: &str) -> Result<(), VaultError> {
        self.check()?;
        *self.saved.lock().unwrap() = None;
        Ok(())
    }
}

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

/// The user's choice, with an Anthropic key saved too.
fn chosen(backend: Backend, key: &OpenAiKey) -> AgentConfig {
    let settings = ClaudeSettings {
        backend,
        api_key: Some(ANTHROPIC_KEY.into()),
    };
    AgentConfig::from_settings(&settings, key)
}

/// The same choice, with a local server in place of the service.
fn at(url: &str, mut config: AgentConfig) -> AgentConfig {
    let Target::Http { base_url, .. } = &mut config.target else {
        panic!("not an API");
    };
    *base_url = url.into();
    config
}

fn with_key() -> OpenAiKey {
    OpenAiKey::save(&FakeVault::default(), KEY).unwrap()
}

fn sse(events: &[Value]) -> (u16, String) {
    let event = |event: &Value| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap());
    (200, events.iter().map(event).collect())
}

/// An answer of the Responses API: 100 tokens in, 40 of them cached; 25 out, 10 of them
/// reasoning.
fn openai_answer(output: Value) -> (u16, String) {
    let usage = json!({
        "input_tokens": 100,
        "input_tokens_details": { "cached_tokens": 40 },
        "output_tokens": 25,
        "output_tokens_details": { "reasoning_tokens": 10 },
    });
    let response = json!({ "status": "completed", "output": output, "usage": usage });
    sse(&[json!({ "type": "response.completed", "response": response })])
}

fn message(text: &str) -> Value {
    json!({ "type": "message", "role": "assistant", "status": "completed", "content": [{ "type": "output_text", "text": text }] })
}

fn list_call(id: &str) -> Value {
    json!({ "type": "function_call", "status": "completed", "call_id": id, "name": "list", "arguments": r#"{"path":"."}"# })
}

fn reasoning() -> Value {
    let summary = json!([{ "type": "summary_text", "text": "Vou listar." }]);
    json!({ "type": "reasoning", "id": "rs_1", "summary": summary, "encrypted_content": "CIPHER" })
}

/// An answer of the Messages API.
fn anthropic_answer(text: &str) -> (u16, String) {
    sse(&[
        json!({ "type": "message_start", "message": { "id": "m1", "usage": { "input_tokens": 7 } } }),
        json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
        json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": text } }),
        json!({ "type": "content_block_stop", "index": 0 }),
        json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" }, "usage": { "output_tokens": 3 } }),
        json!({ "type": "message_stop" }),
    ])
}

/// A whole turn as the app runs it. Returns what the user is told.
async fn turn(chat: &mut Chat, config: AgentConfig, prompt: &str, host: &Host, root: &Path) -> Option<String> {
    let notice = chat.prepare(config, prompt, 0).unwrap();
    let (tx, mut rx) = unbounded_channel();
    chat.run_turn(prompt, &[], host, &tx).await.unwrap();
    let mut usage = Usage::default();
    while let Ok(event) = rx.try_recv() {
        if let agent::AgentEvent::Usage(request) = event {
            usage.add(&request);
        }
    }
    chat.save(root, &usage, true).await.unwrap().unwrap();
    notice
}

fn reopened(conversation: Conversation) -> Chat {
    let mut chat = Chat::new(info());
    chat.open(conversation);
    chat
}

fn id(chat: &Chat) -> String {
    chat.meta().unwrap().id.clone()
}

fn answers(entries: &[Entry]) -> Vec<&str> {
    let mut answers = Vec::new();
    for entry in entries {
        if let Entry::Assistant(text) = entry {
            answers.push(text.as_str());
        }
    }
    answers
}

/// The legacy fixture, where the test can write.
fn legacy() -> tempfile::TempDir {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/legacy/sessions");
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(LEGACY)).unwrap();
    for (name, bytes) in files(&fixtures.join(LEGACY)) {
        std::fs::write(root.path().join(LEGACY).join(name), bytes).unwrap();
    }
    root
}

fn files(folder: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let paths = std::fs::read_dir(folder).unwrap().map(|entry| entry.unwrap().path());
    let mut files: Vec<_> = paths
        .map(|path| (path.file_name().unwrap().into(), std::fs::read(&path).unwrap()))
        .collect();
    files.sort();
    files
}

#[tokio::test]
async fn the_openai_api_is_chosen_used_and_resumed() {
    let vault = FakeVault::default();
    let settings = chosen(Backend::OpenAi, &OpenAiKey::save(&vault, KEY).unwrap());
    assert_eq!(settings.api(), Some((openai::API_URL, KEY)), "the real address, and only its key");
    // Another run of the app finds the key where the first one left it.
    assert_eq!(chosen(Backend::OpenAi, &OpenAiKey::read(&vault)).api(), settings.api());

    let replies = vec![
        openai_answer(json!([reasoning(), list_call("call_1")])),
        openai_answer(json!([message("Há um arquivo.")])),
        openai_answer(json!([message("Texto.")])),
    ];
    let (url, mut requests) = fake_api(replies).await;
    let config = at(&url, settings);
    let root = tempfile::tempdir().unwrap();
    let host = Host::default();
    let mut chat = Chat::new(info());
    assert_eq!(turn(&mut chat, config.clone(), "o que há aqui?", &host, root.path()).await, None);
    assert_eq!(*host.ops.lock().unwrap(), [Op::List { path: ".".into() }]);
    let once = Usage {
        input: 120,
        cache_read: 80,
        cache_write: 0,
        output: 50,
        reasoning: 20,
    };
    let meta = chat.meta().unwrap().clone();
    // Each request once, and the reasoning is inside the output.
    assert_eq!((meta.turns, meta.usage), (1, once));

    // Closed and opened again, it goes on in the same conversation from the same items.
    let saved = snapshot::open_in(root.path(), &meta.id).unwrap();
    assert_eq!((saved.index.backend, saved.index.interrupted), (Some(Backend::OpenAi), false));
    let entries = transcript(&saved.messages);
    assert!(matches!(&entries[1], Entry::Thinking(text) if text == "Vou listar."), "{entries:?}");
    let Entry::Tool { result: Some(result), .. } = &entries[2] else {
        panic!("{entries:?}");
    };
    assert_eq!((result.ok, result.output.as_str()), (true, "a.txt"));
    assert!(matches!(&entries[3], Entry::Assistant(text) if text == "Há um arquivo."));
    let stretches = saved.stretches();
    assert_eq!(stretches.len(), 1);
    let author = &stretches[0].0;
    assert_eq!((author.backend, &author.model), (Some(Backend::OpenAi), &config.model));

    let mut chat = reopened(saved);
    assert_eq!(turn(&mut chat, config, "de que tipo?", &host, root.path()).await, None);
    assert_eq!((id(&chat), chat.meta().unwrap().turns), (meta.id, 2));
    assert_eq!(chat.meta().unwrap().usage.total_input(), 300);
    assert_eq!(snapshot::list_in(root.path()).len(), 1);

    let mut bodies = Vec::new();
    while let Ok((head, body)) = requests.try_recv() {
        assert!(head.contains(&format!("authorization: bearer {KEY}")), "{head}");
        assert!(!head.contains(ANTHROPIC_KEY), "{head}");
        bodies.push(body);
    }
    let (before, after) = (bodies[1]["input"].as_array().unwrap(), bodies[2]["input"].as_array().unwrap());
    assert_eq!(after[..before.len()], before[..]);
    assert_eq!(after[1], reasoning(), "as it came");
    assert_eq!(after[before.len()], message("Há um arquivo."));
    assert_eq!(after.len(), before.len() + 2);
}

#[tokio::test]
async fn an_interrupted_turn_is_saved_and_not_run_again() {
    let replies = vec![
        openai_answer(json!([list_call("call_1")])),
        openai_answer(json!([message("Pronto.")])),
    ];
    let (url, mut requests) = fake_api(replies).await;
    let config = at(&url, chosen(Backend::OpenAi, &with_key()));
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

    let saved = snapshot::open_in(root.path(), &meta.id).unwrap();
    assert!(saved.index.interrupted);
    let mut chat = reopened(saved);
    let host = Host::default();
    assert_eq!(turn(&mut chat, config, "e agora?", &host, root.path()).await, None);
    assert!(host.ops.lock().unwrap().is_empty());
    assert!(!snapshot::open_in(root.path(), &meta.id).unwrap().index.interrupted);

    requests.recv().await.unwrap();
    let (_, body) = requests.recv().await.unwrap();
    let input = body["input"].as_array().unwrap();
    assert_eq!((&input[1]["call_id"], &input[2]["call_id"]), (&json!("call_1"), &json!("call_1")));
    let unknown = input[2]["output"].as_str().unwrap();
    assert!(unknown.contains("may or may not have taken effect"), "{unknown}");
    assert_eq!(input[3]["content"][0]["text"], "e agora?");
}

#[tokio::test]
async fn changing_service_goes_on_in_a_copy() {
    let first = openai_answer(json!([reasoning(), list_call("call_1")]));
    let (openai_url, mut openai_requests) = fake_api(vec![first, openai_answer(json!([message("Há um arquivo.")]))]).await;
    let (anthropic_url, mut requests) = fake_api(vec![anthropic_answer("Sou outro."), anthropic_answer("Ainda eu.")]).await;
    let key = with_key();
    let root = tempfile::tempdir().unwrap();
    let host = Host::default();
    let mut chat = Chat::new(info());
    let config = at(&openai_url, chosen(Backend::OpenAi, &key));
    let openai_model = config.model.clone();
    turn(&mut chat, config, "o que há aqui?", &host, root.path()).await;
    let original = id(&chat);
    let before = files(&root.path().join(&original));

    let config = at(&anthropic_url, chosen(Backend::Anthropic, &key));
    let told = turn(&mut chat, config.clone(), "e você?", &host, root.path()).await.unwrap();
    assert_eq!(
        told,
        "A conversa continua em uma cópia na API da Anthropic, que recebe o texto anterior."
    );
    // Told once.
    assert_eq!(turn(&mut chat, config.clone(), "e agora?", &host, root.path()).await, None);

    // One destination for each prompt, with that service's key and nothing of the other's.
    assert_eq!(std::iter::from_fn(|| openai_requests.try_recv().ok()).count(), 2);
    let (head, body) = requests.recv().await.unwrap();
    assert!(head.starts_with("post /v1/messages ") && head.contains(ANTHROPIC_KEY), "{head}");
    let sent = body.to_string();
    for private in [KEY, "CIPHER", "call_1", "rs_1", "Vou listar."] {
        assert!(!head.contains(private) && !sent.contains(private), "{private} in {sent}");
    }
    for said in ["o que há aqui?", "Ação já executada: list", "Há um arquivo.", "e você?"] {
        assert!(sent.contains(said), "{said} not in {sent}");
    }

    let copy = snapshot::open_in(root.path(), &id(&chat)).unwrap();
    assert_ne!(copy.index.meta.id, original);
    assert_eq!(copy.index.parent_id.as_ref(), Some(&original));
    let spent = copy.index.meta.usage;
    assert_eq!((spent.total_input(), spent.output), (14, 6), "its own requests only");
    assert_eq!((copy.index.meta.turns, &copy.native), (2, &Some(Native::Anthropic)));
    assert_eq!(files(&root.path().join(&original)), before, "the original stays as it was");

    let stretches = copy.stretches();
    assert_eq!(stretches.len(), 2);
    let [(earlier, first), (now, second)] = [&stretches[0], &stretches[1]];
    assert_eq!((earlier.backend, &earlier.model), (Some(Backend::OpenAi), &openai_model));
    assert_eq!((now.backend, &now.model), (Some(Backend::Anthropic), &config.model));
    let first = answers(first);
    assert!(first.len() == 1 && first[0].ends_with("Há um arquivo."), "{first:?}");
    assert_eq!(answers(second), ["Sou outro.", "Ainda eu."]);
}

#[tokio::test]
async fn an_old_conversation_goes_on_with_the_service_in_use() {
    let root = legacy();
    let before = files(&root.path().join(LEGACY));
    let old = snapshot::open_in(root.path(), LEGACY).unwrap();
    let host = Host::default();

    // With Claude it simply continues, whole.
    let (url, mut requests) = fake_api(vec![anthropic_answer("Continuo.")]).await;
    let mut chat = reopened(old.clone());
    let config = at(&url, chosen(Backend::Anthropic, &OpenAiKey::default()));
    assert_eq!(turn(&mut chat, config, "continue", &host, root.path()).await, None);
    let (_, body) = requests.recv().await.unwrap();
    assert_eq!(body["messages"][1], old.messages[1]);
    assert_eq!(chat.meta().unwrap().turns, old.index.meta.turns + 1);

    // With the CLI too, from its own session, which stays with the old one.
    let mut chat = reopened(old.clone());
    let cli = chosen(Backend::ClaudeCode, &OpenAiKey::default());
    assert_eq!(chat.prepare(cli.clone(), "continue", 0).unwrap(), None);
    let meta = chat.save(root.path(), &Usage::default(), false).await.unwrap().unwrap();
    let forked = snapshot::open_in(root.path(), &meta.id).unwrap();
    assert_eq!(forked.index.meta.cli_session, old.index.meta.cli_session);
    assert!(forked.index.fork_session && meta.cli_session.is_some());
    // Without a session, the user is told what does not go.
    let mut lost = old.clone();
    lost.index.meta.cli_session = None;
    let told = reopened(lost).prepare(cli, "continue", 0).unwrap().unwrap();
    assert!(told.contains("em texto") && told.contains("sem imagens"), "{told}");

    // With another it is a copy, as any other conversation.
    let (url, mut requests) = fake_api(vec![openai_answer(json!([message("Olá.")]))]).await;
    let mut chat = reopened(old);
    let config = at(&url, chosen(Backend::OpenAi, &with_key()));
    let told = turn(&mut chat, config, "continue", &host, root.path()).await.unwrap();
    assert!(told.contains("na API da OpenAI"), "{told}");
    let (_, body) = requests.recv().await.unwrap();
    assert!(body["input"].to_string().contains("Um quadrado."));
    let stretches = snapshot::open_in(root.path(), &id(&chat)).unwrap().stretches();
    let authors: Vec<_> = stretches.iter().map(|(author, _)| author.backend).collect();
    assert_eq!(authors, [Some(Backend::ClaudeCode), Some(Backend::OpenAi)]);

    assert!(host.ops.lock().unwrap().is_empty());
    assert_eq!(files(&root.path().join(LEGACY)), before);
}

#[tokio::test]
async fn between_the_claude_services_every_message_goes() {
    let root = legacy();
    let old = snapshot::open_in(root.path(), LEGACY).unwrap();
    let messages = old.messages.clone();
    let mut api = old.upgrade(Backend::Anthropic, None).unwrap();
    snapshot::save_in(root.path(), &mut api.index, &messages, &Native::Anthropic).unwrap();
    let before = files(&root.path().join(&api.index.meta.id));

    // The CLI only takes text, and the user is told so. The app still has it all.
    let mut chat = reopened(api.clone());
    let config = chosen(Backend::ClaudeCode, &OpenAiKey::default());
    let told = chat.prepare(config, "e agora?", 0).unwrap().unwrap();
    assert!(told.contains("cópia no Claude Code CLI") && told.contains("sem imagens"), "{told}");
    chat.save(root.path(), &Usage::default(), false).await.unwrap().unwrap();
    let cli = snapshot::open_in(root.path(), &id(&chat)).unwrap();
    assert_eq!((&cli.messages, &cli.native), (&messages, &Some(Native::ClaudeCode)));
    assert_eq!(cli.index.parent_id.as_ref(), Some(&api.index.meta.id));

    // And the API gets it all, the images included.
    let (url, mut requests) = fake_api(vec![anthropic_answer("Continuo.")]).await;
    let config = at(&url, chosen(Backend::Anthropic, &OpenAiKey::default()));
    let mut chat = reopened(cli.clone());
    let told = turn(&mut chat, config, "e você?", &Host::default(), root.path()).await.unwrap();
    assert!(told.ends_with("na API da Anthropic, com todas as mensagens anteriores."), "{told}");
    let (_, body) = requests.recv().await.unwrap();
    assert_eq!(body["messages"][0]["content"][0], messages[0]["content"][0], "the user's image");
    assert_eq!(body["messages"][1], messages[1]);
    assert_eq!(chat.meta().unwrap().turns, cli.index.meta.turns + 1);
    assert_ne!(id(&chat), cli.index.meta.id);
    assert_eq!(files(&root.path().join(&api.index.meta.id)), before);
}

#[tokio::test]
async fn another_folder_starts_over() {
    let (url, mut requests) = fake_api(vec![openai_answer(json!([message("Oi.")]))]).await;
    let root = legacy();
    let old = snapshot::open_in(root.path(), LEGACY).unwrap();
    let mut chat = Chat::new(HostInfo {
        root: "D:\\outra".into(),
        ..info()
    });
    chat.open(old);
    let config = at(&url, chosen(Backend::OpenAi, &with_key()));
    let told = turn(&mut chat, config, "olá", &Host::default(), root.path()).await.unwrap();
    assert!(told.contains("começa do zero"), "{told}");
    let (_, body) = requests.recv().await.unwrap();
    assert_eq!(body["input"].as_array().unwrap().len(), 1);
    assert_eq!(chat.meta().unwrap().title, "olá");
}

#[tokio::test]
async fn the_model_is_told_of_a_part_that_was_lost() {
    let replies = ["um", "dois", "três"].map(|text| openai_answer(json!([message(text)])));
    let (url, mut requests) = fake_api(replies.to_vec()).await;
    let config = at(&url, chosen(Backend::OpenAi, &with_key()));
    let root = tempfile::tempdir().unwrap();
    let host = Host::default();
    let mut chat = Chat::new(info());
    turn(&mut chat, config.clone(), "primeiro", &host, root.path()).await;
    turn(&mut chat, config.clone(), "segundo", &host, root.path()).await;
    std::fs::write(root.path().join(id(&chat)).join("snapshot-2.json"), "{").unwrap();

    let saved = snapshot::open_in(root.path(), &id(&chat)).unwrap();
    assert!(saved.recovered);
    let mut copied = reopened(saved.clone());
    let mut chat = reopened(saved);
    turn(&mut chat, config, "terceiro", &host, root.path()).await;
    let bodies: Vec<Value> = std::iter::from_fn(|| requests.try_recv().ok()).map(|(_, body)| body).collect();
    let input = bodies[2]["input"].as_array().unwrap();
    assert_eq!(input.len(), 4);
    assert_eq!(input[2]["role"], "developer");
    assert!(input[2].to_string().contains("could not read the last saved part"), "{}", input[2]);
    assert_eq!(input[3]["content"][0]["text"], "terceiro");

    // It is not something the user said.
    let saved = snapshot::open_in(root.path(), &id(&chat)).unwrap();
    let user = |text: &str| Entry::User {
        text: text.into(),
        images: vec![],
    };
    let said = |text: &str| Entry::Assistant(text.into());
    let expected = [user("primeiro"), said("um"), user("terceiro"), said("três")];
    assert_eq!(transcript(&saved.messages), expected);

    // The gap is there for another service too.
    let (url, mut requests) = fake_api(vec![anthropic_answer("quatro")]).await;
    let config = at(&url, chosen(Backend::Anthropic, &OpenAiKey::default()));
    turn(&mut copied, config, "terceiro", &host, root.path()).await.unwrap();
    let (_, body) = requests.recv().await.unwrap();
    let sent = body["messages"].to_string();
    assert!(sent.contains("could not read the last saved part"), "{sent}");
    assert!(sent.contains("primeiro"), "{sent}");
}

#[tokio::test]
async fn every_service_is_told_once_of_a_part_that_was_lost() {
    let replies = ["um", "dois", "três", "cinco"].map(|text| openai_answer(json!([message(text)])));
    let (openai_url, mut openai_requests) = fake_api(replies.to_vec()).await;
    let replies = ["quatro", "seis", "sete"].map(anthropic_answer);
    let (anthropic_url, mut anthropic_requests) = fake_api(replies.to_vec()).await;
    let openai = at(&openai_url, chosen(Backend::OpenAi, &with_key()));
    let anthropic = at(&anthropic_url, chosen(Backend::Anthropic, &OpenAiKey::default()));
    let root = tempfile::tempdir().unwrap();
    let host = Host::default();
    let mut chat = Chat::new(info());
    turn(&mut chat, openai.clone(), "primeiro", &host, root.path()).await;
    turn(&mut chat, openai.clone(), "segundo", &host, root.path()).await;
    std::fs::write(root.path().join(id(&chat)).join("snapshot-2.json"), "{").unwrap();

    // The gap is an old one by the time the service changes, and changes back.
    let mut chat = reopened(snapshot::open_in(root.path(), &id(&chat)).unwrap());
    turn(&mut chat, openai.clone(), "terceiro", &host, root.path()).await;
    turn(&mut chat, anthropic.clone(), "quarto", &host, root.path()).await.unwrap();
    turn(&mut chat, openai, "quinto", &host, root.path()).await.unwrap();
    // So it is in another run of the app.
    let mut chat = reopened(snapshot::open_in(root.path(), &id(&chat)).unwrap());
    turn(&mut chat, anthropic.clone(), "sexto", &host, root.path()).await.unwrap();

    // Among the Claude services the note goes with the messages, and is not repeated.
    let config = chosen(Backend::ClaudeCode, &OpenAiKey::default());
    chat.prepare(config, "e agora?", 0).unwrap().unwrap();
    chat.save(root.path(), &Usage::default(), false).await.unwrap().unwrap();
    turn(&mut chat, anthropic, "sétimo", &host, root.path()).await.unwrap();

    let told = |body: &Value| body.to_string().matches("could not read the last saved part").count();
    let openai: Vec<usize> = std::iter::from_fn(|| openai_requests.try_recv().ok())
        .map(|(_, body)| told(&body["input"]))
        .collect();
    assert_eq!(openai, [0, 0, 1, 1]);
    let anthropic: Vec<usize> = std::iter::from_fn(|| anthropic_requests.try_recv().ok())
        .map(|(_, body)| told(&body["messages"]))
        .collect();
    assert_eq!(anthropic, [1, 1, 1]);
}

#[tokio::test]
async fn a_prompt_without_a_key_goes_nowhere() {
    let (url, mut requests) = fake_api(vec![anthropic_answer("Olá.")]).await;
    let root = tempfile::tempdir().unwrap();
    let mut chat = Chat::new(info());
    let anthropic = at(&url, chosen(Backend::Anthropic, &OpenAiKey::default()));
    turn(&mut chat, anthropic.clone(), "oi", &Host::default(), root.path()).await;
    let before = id(&chat);

    // As the settings are resolved with no key anywhere.
    let mut config = chosen(Backend::OpenAi, &OpenAiKey::default());
    config.target = Target::Http {
        base_url: url,
        api_key: None,
    };
    let error = chat.prepare(config.clone(), "e agora?", 0).unwrap_err().to_string();
    assert!(error.contains("Falta a chave da API da OpenAI"), "{error}");
    assert!(agent::models::list(&config).await.is_err());
    assert_eq!(id(&chat), before, "the conversation did not move");
    assert_eq!(chat.prepare(anthropic, "e agora?", 0).unwrap(), None);
    assert!(requests.try_recv().is_ok());
    assert!(requests.try_recv().is_err(), "nothing else was sent, to either service");
}

#[tokio::test]
async fn without_the_store_a_key_lasts_until_the_app_closes() {
    let vault = FakeVault::failing(VaultError::Unavailable(-25291));
    let key = OpenAiKey::save(&vault, KEY).unwrap();
    assert_eq!(key.failure(), Some(VaultError::Unavailable(-25291)), "for the warning");
    let (secret, source) = key.in_use().unwrap().unwrap();
    assert_eq!((secret.expose(), source), (KEY, KeySource::Memory));

    let (url, mut requests) = fake_api(vec![openai_answer(json!([message("Oi.")]))]).await;
    let root = tempfile::tempdir().unwrap();
    let mut chat = Chat::new(info());
    let config = at(&url, chosen(Backend::OpenAi, &key));
    turn(&mut chat, config, "oi", &Host::default(), root.path()).await;
    let (head, _) = requests.recv().await.unwrap();
    assert!(head.contains(KEY), "{head}");
    for (name, bytes) in files(&root.path().join(id(&chat))) {
        assert!(!String::from_utf8_lossy(&bytes).contains(KEY), "{name:?}");
    }

    // What cannot be a key is refused, not kept.
    assert_eq!(OpenAiKey::save(&vault, "two words"), Err(VaultError::InvalidKey));
    // Only a key that is not here is worth looking for again.
    assert!(OpenAiKey::read(&vault).is_missing() && !key.is_missing());
    // Out of the app even when the store does not answer.
    assert_eq!(OpenAiKey::remove(&vault).failure(), Some(VaultError::Unavailable(-25291)));
    let vault = FakeVault::default();
    OpenAiKey::save(&vault, KEY).unwrap();
    assert_eq!(OpenAiKey::remove(&vault), OpenAiKey::default());
    assert_eq!(vault.read("").unwrap(), None);
}
