//! The Codex CLI as a program, played by a fake: what it is started with, which versions and
//! logins will do, its models, and signing in.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rcd_core::agent::codex::{self, located, Codex, Limits, Refusal};
use rcd_core::agent::{self, AgentConfig, Backend, Target};
use serde_json::{json, Value};
use tokio::sync::oneshot;

#[path = "fixtures/codex/fake.rs"]
mod fake;

use fake::{notify, usual, Fake};

/// Set only in the process that has the environment below.
const DRIVER: &str = "RCD_TEST_CODEX_DRIVER";
const PROGRAM: &str = "RCD_CODEX_PATH";
const SECRET: &str = "synthetic-secret";
const MARKER: &str = "rcd-path-marker";
/// What it needs in a corporate network.
const NETWORK: [&str; 7] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CODEX_CA_CERTIFICATE",
];
const LOGIN_PAGE: &str = "https://auth.openai.com/oauth/authorize?state=test";

fn refusal<T>(result: anyhow::Result<T>) -> Refusal {
    result.err().expect("it should refuse").downcast().unwrap()
}

fn message<T>(result: anyhow::Result<T>) -> String {
    format!("{:#}", result.err().expect("it should fail"))
}

/// Synthetic values for `NETWORK`, and for the names in lower case that only Unix tells apart.
fn network() -> Vec<(String, String)> {
    let mut names = NETWORK.map(String::from).to_vec();
    if cfg!(unix) {
        names.extend(NETWORK[..4].iter().map(|name| name.to_lowercase()));
    }
    let value = |name: &String| format!("http://ana:senha@network.invalid/{name}");
    names.iter().map(|name| (name.clone(), value(name))).collect()
}

/// How many times the app-server was started.
fn servers(fake: &Fake) -> usize {
    fake.log().iter().filter(|entry| entry["args"][0] == "app-server").count()
}

#[test]
fn it_gets_only_what_it_needs_from_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let own = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(std::env::split_paths(&own).chain([dir.path().join(MARKER)])).unwrap();
    for program in [std::env::current_exe().unwrap(), dir.path().join("missing")] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "driver", "--nocapture"])
            .env(DRIVER, "1")
            .env(PROGRAM, program)
            .env("RCD_CONFIG_DIR", dir.path())
            .env("RCD_BACKEND", "codex")
            .env("PATH", &path)
            .envs(network())
            .env("SHELL", "/bin/sh");
        for key in [
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "CODEX_API_KEY",
            "CODEX_ACCESS_TOKEN",
            "CODEX_HOME",
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
        ] {
            command.env(key, SECRET);
        }
        assert!(command.status().unwrap().success());
    }
}

#[tokio::test]
async fn driver() {
    if std::env::var_os(DRIVER).is_none() {
        return;
    }
    let program = PathBuf::from(std::env::var_os(PROGRAM).unwrap());
    let config = AgentConfig::from_env();
    assert_eq!((config.backend, config.problem()), (Backend::CodexCli, None));
    if !program.exists() {
        assert_eq!(refusal(Codex::find().await), Refusal::NotInstalled);
        assert_eq!(refusal(agent::check(&config).await), Refusal::NotInstalled);
        assert_eq!(refusal(agent::models::list(&config).await), Refusal::NotInstalled);
        return;
    }
    let found = Codex::find().await.unwrap();
    assert_eq!(located().as_ref(), Some(&found));
    assert_eq!(found.program(), program.display().to_string());
    // Found once, it is where the next prompt goes.
    assert_eq!(AgentConfig::from_env().address(), found.program());
    assert_eq!(config.codex().await.unwrap(), found, "searched for by whoever asked before that");
    assert!(found.home().starts_with(std::env::var_os("RCD_CONFIG_DIR").unwrap()));

    let fake = Fake::new(json!({}));
    assert!(fake.codex.account().await.unwrap().is_some());
    let home = fake.codex.home();
    let work = home.parent().unwrap().join("work").canonicalize().unwrap();
    let mut arguments = Vec::new();
    for start in fake.log().iter().filter(|entry| entry["args"].is_array()) {
        arguments.push(start["args"].clone());
        let cwd = Path::new(start["cwd"].as_str().unwrap()).canonicalize().unwrap();
        assert_eq!(cwd, work);
        let mut searches = false;
        for (key, value) in start["env"].as_object().unwrap() {
            let value = value.as_str().unwrap();
            assert!(!value.contains(SECRET) && !key.starts_with("RCD_"), "{key}");
            searches |= key.eq_ignore_ascii_case("PATH") && value.contains(MARKER);
        }
        assert!(searches, "the adjusted PATH");
        for (key, value) in network() {
            assert_eq!(start["env"][&key], value, "{key}");
        }
        assert_eq!(Path::new(start["env"]["CODEX_HOME"].as_str().unwrap()), home);
    }
    let server = json!(["app-server", "--stdio", "--forced-login-method", "chatgpt", "--strict-config"]);
    assert_eq!(arguments, [json!(["--version"]), server]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&home).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

#[tokio::test]
async fn giving_up_on_the_version_leaves_nothing_running() {
    // As npm's program does, which has the real one as its child.
    let fake = Fake::new(json!({ "--version": [{ "beat": true }, { "hang": true }] }));
    tokio::select! {
        version = fake.codex.version() => panic!("it answered: {version:?}"),
        _ = fake.beating() => {}
    }
    fake.quiet().await;

    // The app gives up by itself too.
    let mut fake = Fake::new(json!({ "--version": [{ "hang": true }] }));
    fake.codex.limits.reply = Duration::from_millis(500);
    assert!(message(fake.codex.version().await).contains("a tempo"));
}

/// Starts one that quits when asked and one that does not, and quits the app.
#[tokio::test]
async fn quitting_driver() {
    if std::env::var_os(DRIVER).is_none() {
        return;
    }
    let polite = login(LOGIN_PAGE, &[]);
    let _polite = polite.codex.login().await.unwrap();
    let stuck = login(LOGIN_PAGE, &[json!({ "hang": true })]);
    let _stuck = stuck.codex.login().await.unwrap();
    // A slow machine may take longer than the app waits to tell that they are gone.
    let gone = || tokio::task::spawn_blocking(codex::quit);
    assert!(gone().await.unwrap() || gone().await.unwrap());
    polite.closed().await;
    polite.quiet().await;
    stuck.quiet().await;
    assert!(polite.codex.account().await.is_err(), "nothing starts after that");
    assert_eq!(servers(&polite), 1);
}

#[test]
fn quitting_the_app_leaves_nothing_running() {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "quitting_driver", "--nocapture"]).env(DRIVER, "1");
    assert!(command.status().unwrap().success());
}

#[tokio::test]
async fn it_has_time_to_quit_whatever_went_wrong() {
    let elsewhere = json!({ "userAgent": "fake", "codexHome": std::env::temp_dir() });
    // It may be saving a renewed login, which takes a while.
    for answers in [
        json!({ "leaving": 3000 }),
        json!({ "leaving": 3000, "initialize": [[{ "error": "not now" }]] }),
        json!({ "leaving": 3000, "initialize": [[{ "result": elsewhere }]] }),
        json!({ "leaving": 3000, "account/read": [[{ "error": "not now" }]] }),
    ] {
        let mut fake = Fake::new(answers);
        fake.codex.limits.exit = Limits::default().exit;
        let _ = fake.codex.account().await;
        fake.closed().await;
    }
}

#[tokio::test]
async fn only_known_versions_are_started() {
    for version in ["0.179.9", "0.180.0-alpha.3", "dev"] {
        let fake = Fake::new(json!({ "version": version }));
        assert_eq!(refusal(fake.codex.version().await), Refusal::Outdated(version.into()));
        assert_eq!(refusal(fake.codex.models().await), Refusal::Outdated(version.into()));
        assert_eq!(servers(&fake), 0, "{version}");
    }
    for version in ["0.180.0", "0.181.0-alpha.2", "1.2.3"] {
        let fake = Fake::new(json!({ "version": version }));
        assert_eq!(fake.codex.version().await.unwrap(), version);
        assert!(fake.codex.account().await.unwrap().is_some());
    }
}

#[tokio::test]
async fn another_codex_home_is_refused() {
    let elsewhere = json!({ "userAgent": "fake", "codexHome": std::env::temp_dir() });
    let fake = Fake::new(json!({ "initialize": [[{ "result": elsewhere }]] }));
    assert_eq!(refusal(fake.codex.account().await), Refusal::WrongHome);
    assert!(fake.received("initialized").is_empty() && fake.received("account/read").is_empty());
}

#[tokio::test]
async fn only_a_chatgpt_login_will_do() {
    let fake = Fake::new(json!({}));
    let account = fake.codex.account().await.unwrap().unwrap();
    assert_eq!(account.email.as_deref(), Some("ana@example.com"));
    assert_eq!(account.plan.as_deref(), Some("plus"));
    assert_eq!(account.workspace, None);
    fake.closed().await;

    for other in [Value::Null, json!({ "type": "apiKey" })] {
        let mut answer = usual("account/read");
        answer["account"] = other;
        let fake = Fake::new(json!({ "account/read": [[{ "result": answer }]] }));
        assert_eq!(fake.codex.account().await.unwrap(), None);
        assert_eq!(refusal(fake.codex.models().await), Refusal::SignedOut);
        assert!(fake.received("model/list").is_empty());
    }

    let fake = Fake::new(json!({ "account/read": [[{ "error": "no workspace" }]] }));
    assert!(message(fake.codex.account().await).contains("no workspace"));
}

#[tokio::test]
async fn its_exit_is_explained_without_secrets() {
    let said = "bad config, key sk-synthetic, proxy http://ana:senha@proxy.invalid:8080";
    let fake = Fake::new(json!({ "account/read": [[{ "fail": said }]] }));
    let error = message(fake.codex.account().await);
    assert!(error.contains("código 3") && error.contains("bad config"), "{error}");
    assert!(!error.contains("sk-synthetic") && !error.contains("senha"), "{error}");
    assert!(error.contains("proxy.invalid:8080"), "{error}");
}

#[tokio::test]
async fn models_come_from_every_page() {
    let model = |id: &str, hidden: bool| {
        json!({
            "id": format!("preset-{id}"), "model": id, "displayName": id.to_uppercase(), "hidden": hidden, "isDefault": id == "b",
            "defaultReasoningEffort": "low", "supportedReasoningEfforts": [{ "reasoningEffort": "low", "description": "" }],
        })
    };
    let first = json!({ "data": [model("a", false), model("x", true)], "nextCursor": "2" });
    // It repeats a model and its own cursor.
    let second = json!({ "data": [model("a", false), model("b", false)], "nextCursor": "2" });
    let fake = Fake::new(json!({ "model/list": [[{ "result": first }], [{ "result": second }]] }));
    let models = fake.codex.models().await.unwrap();
    let ids: Vec<&str> = models.iter().map(|model| model.info.id.as_str()).collect();
    assert_eq!(ids, ["a", "b"]);
    assert_eq!(models[1].info.name, "B");
    assert!(models[1].recommended && !models[0].recommended);
    assert!(models[0].info.accepts_effort("low") && !models[0].info.accepts_effort("high"));
    assert_eq!(models[0].default_effort.as_deref(), Some("low"));
    assert!(models[0].images, "older catalogs do not say");
    let asked = fake.received("model/list");
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[1]["cursor"], "2");
    assert!(fake.received("thread/start").is_empty());

    let models = Fake::new(json!({})).codex.models().await.unwrap();
    assert!(models[0].images && !models[1].images);

    let fake = Fake::new(json!({ "model/list": [[{ "result": { "data": [], "nextCursor": null } }]] }));
    assert!(message(fake.codex.models().await).contains("nenhum modelo"));
}

/// A login at `page`, and what comes right after its start.
fn login(page: &str, then: &[Value]) -> Fake {
    let mut steps = vec![json!({ "result": { "type": "chatgpt", "loginId": "login-1", "authUrl": page } })];
    steps.extend_from_slice(then);
    Fake::new(json!({
        "initialize": [[{ "beat": true }, { "home": true }]],
        "account/login/start": [steps],
        "account/login/cancel": [[{ "result": { "status": "canceled" } }]],
    }))
}

fn login_over(id: &str, error: Option<&str>) -> Value {
    let over = json!({ "loginId": id, "success": error.is_none(), "error": error });
    notify("account/login/completed", over)
}

#[tokio::test]
async fn signing_in_ends_with_the_account() {
    let fake = login(LOGIN_PAGE, &[login_over("another", Some("old")), login_over("login-1", None)]);
    let mut login = fake.codex.login().await.unwrap();
    assert_eq!(login.url(), LOGIN_PAGE);
    let account = login.wait().await.unwrap();
    assert_eq!(account.email.as_deref(), Some("ana@example.com"));
    drop(login);
    fake.closed().await;
    assert_eq!(fake.codex.logins(), 1);
    assert_eq!(fake.received("account/login/start"), [json!({ "type": "chatgpt" })]);
}

#[tokio::test]
async fn signing_in_can_fail_or_be_given_up() {
    let fake = login(LOGIN_PAGE, &[login_over("login-1", Some("access denied"))]);
    let mut denied = fake.codex.login().await.unwrap();
    assert!(message(denied.wait().await).contains("access denied"));
    assert_eq!(fake.codex.logins(), 1, "it may have been saved before that");

    let fake = login(LOGIN_PAGE, &[]);
    let mut pending = fake.codex.login().await.unwrap();
    let wait = tokio::time::timeout(Duration::from_millis(100), pending.wait());
    assert!(wait.await.is_err());
    pending.cancel().await.unwrap();
    fake.closed().await;
    assert_eq!(fake.received("account/login/cancel"), [json!({ "loginId": "login-1" })]);

    // Dropped, it goes with everything it started.
    let fake = login(LOGIN_PAGE, &[]);
    drop(fake.codex.login().await.unwrap());
    fake.quiet().await;

    let fake = login("https://auth.openai.com.example.net/", &[]);
    assert!(message(fake.codex.login().await).contains("não é da OpenAI"));
}

/// Waits for the fake to be asked this.
async fn asked(fake: &Fake, method: &str) {
    let asked = async {
        while fake.received(method).is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), asked).await.expect("never asked");
}

#[tokio::test]
async fn the_app_gives_up_a_sign_in_at_any_point() {
    let config = |fake: &Fake| AgentConfig {
        backend: Backend::CodexCli,
        target: Target::Codex(Some(fake.codex.clone())),
        model: String::new(),
        effort: None,
    };
    // Before there is a page: the process does not stay to dispute the port with the next one.
    let mut fake = Fake::new(json!({ "account/login/start": [[{ "beat": true }]] }));
    fake.codex.limits.exit = Limits::default().exit;
    let (tell, told) = oneshot::channel();
    let (cancel, cancelled) = oneshot::channel();
    let work = tokio::spawn(codex::sign_in(config(&fake), tell, cancelled));
    asked(&fake, "account/login/start").await;
    drop(cancel);
    work.await.unwrap().unwrap();
    assert!(told.await.is_err());
    fake.closed().await;
    fake.quiet().await;
    assert_eq!(fake.codex.logins(), 0);

    // With the page open. The user may have been done just before, whatever it answers.
    for status in ["canceled", "notFound"] {
        let start = json!({ "type": "chatgpt", "loginId": "login-1", "authUrl": LOGIN_PAGE });
        let fake = Fake::new(json!({
            "account/login/start": [[{ "result": start }]],
            "account/login/cancel": [[{ "result": { "status": status } }]],
        }));
        let (tell, told) = oneshot::channel();
        let (cancel, cancelled) = oneshot::channel();
        let work = tokio::spawn(codex::sign_in(config(&fake), tell, cancelled));
        assert_eq!(told.await.unwrap(), LOGIN_PAGE);
        drop(cancel);
        work.await.unwrap().unwrap();
        fake.closed().await;
        assert_eq!(fake.received("account/login/cancel").len(), 1);
        assert_eq!(fake.codex.logins(), 1, "{status}");
    }
}
