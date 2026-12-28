//! A fake `codex` for the test binaries that include this file: each runs itself again as the
//! program, on both platforms, with `fake_codex` as its `main`. What it answers comes from a
//! script, and everything it sees goes to a log.
//!
//! The script has, for each method, the answers to its first request, its second and so on (the
//! last one repeats); `reply:<id>` is the answer to our reply to a request of its own. An answer
//! is a list of steps, each an object with one key (see `Server::step`). `protocol.json` has the
//! usual answers, in the shapes of Codex 0.180.0. `--version` can have steps too, before it
//! answers, and `leaving` is how many milliseconds it takes to quit.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::Duration;

use rcd_core::agent::codex::{Codex, Executable, Limits};
use serde_json::{json, Value};

const SCRIPT: &str = "script.json";
const LOG: &str = "log.jsonl";
/// Grows while a descendant of the fake is running.
const BEAT: &str = "beat";

fn protocol() -> Value {
    serde_json::from_str(include_str!("protocol.json")).unwrap()
}

/// The usual result of a method.
pub fn usual(method: &str) -> Value {
    protocol()[method][0][0]["result"].clone()
}

/// The step that sends a notification.
pub fn notify(method: &str, params: Value) -> Value {
    json!({ "send": { "method": method, "params": params } })
}

pub struct Fake {
    dir: tempfile::TempDir,
    pub codex: Codex,
}

impl Fake {
    /// `answers` replace the usual ones.
    pub fn new(answers: Value) -> Self {
        let dir = tempfile::Builder::new().prefix("rcd codex ação ").tempdir().unwrap();
        let mut prefix = ["--exact", "fake::fake_codex", "--nocapture", "--"].map(OsString::from).to_vec();
        prefix.push(dir.path().into());
        let program = std::env::current_exe().unwrap();
        let mut codex = Codex::new(Executable { program, prefix }, dir.path().join("app"));
        codex.limits = Limits {
            reply: Duration::from_secs(30),
            interrupt: Duration::from_secs(10),
            exit: Duration::from_secs(10),
            refused: Duration::from_secs(10),
            tool: Duration::from_secs(30),
        };
        let fake = Self { dir, codex };
        fake.script(answers);
        fake
    }

    /// Replaces the script, for the processes started from now on.
    pub fn script(&self, answers: Value) {
        let mut script = protocol();
        for (method, answer) in answers.as_object().unwrap() {
            script[method] = answer.clone();
        }
        std::fs::write(self.dir.path().join(SCRIPT), script.to_string()).unwrap();
    }

    /// Its starts (`args`, `env`, `cwd`), the lines it read (`frame`) and its clean exits
    /// (`closed`).
    pub fn log(&self) -> Vec<Value> {
        let log = std::fs::read_to_string(self.dir.path().join(LOG)).unwrap_or_default();
        // The last line may still be on its way.
        log.lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
    }

    /// The parameters of each request or notification it got with this method.
    pub fn received(&self, method: &str) -> Vec<Value> {
        let log = self.log().into_iter();
        log.filter(|entry| entry["frame"]["method"] == method)
            .map(|entry| entry["frame"]["params"].clone())
            .collect()
    }

    /// Waits for it to quit by itself.
    pub async fn closed(&self) {
        let closed = async {
            while !self.log().iter().any(|entry| entry["closed"] == true) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), closed).await.expect("still running");
    }

    /// Waits for it to have a descendant.
    pub async fn beating(&self) {
        let beating = async {
            while !self.dir.path().join(BEAT).exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), beating).await.expect("never started");
    }

    /// Waits for the descendant it started to be gone.
    pub async fn quiet(&self) {
        self.beating().await;
        let beats = || std::fs::metadata(self.dir.path().join(BEAT)).unwrap().len();
        let quiet = async {
            loop {
                let before = beats();
                tokio::time::sleep(Duration::from_millis(500)).await;
                if beats() == before {
                    return;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), quiet).await.expect("still running");
    }
}

fn append(file: &Path, bytes: &[u8]) {
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(file).unwrap();
    file.write_all(bytes).unwrap();
}

/// Does nothing in a normal test run, which has no `--` among its arguments.
#[test]
fn fake_codex() {
    let args: Vec<String> = std::env::args().skip_while(|arg| arg != "--").skip(1).collect();
    match args.as_slice() {
        [] => {}
        [mode, file] if mode == BEAT => {
            // Not forever, in case nothing stops it.
            for _ in 0..3000 {
                append(Path::new(file), b".");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        [dir, args @ ..] => serve(Path::new(dir), args),
    }
}

fn serve(dir: &Path, args: &[String]) -> ! {
    // The test harness left a line unfinished.
    println!();
    let script: Value = serde_json::from_slice(&std::fs::read(dir.join(SCRIPT)).unwrap()).unwrap();
    let text = |value: OsString| value.to_string_lossy().into_owned();
    let env: BTreeMap<String, String> = std::env::vars_os().map(|(key, value)| (text(key), text(value))).collect();
    let log = dir.join(LOG);
    let note = |entry: Value| append(&log, format!("{entry}\n").as_bytes());
    note(json!({ "args": args, "env": env, "cwd": std::env::current_dir().unwrap() }));
    let mut server = Server {
        beat: dir.join(BEAT),
        children: Vec::new(),
    };
    if args == ["--version"] {
        for step in script["--version"].as_array().into_iter().flatten() {
            server.step(step, &Value::Null);
        }
        println!("codex-cli {}", script["version"].as_str().unwrap());
        std::process::exit(0);
    }
    let mut times: HashMap<String, usize> = HashMap::new();
    for line in std::io::stdin().lock().lines() {
        let frame: Value = serde_json::from_str(&line.unwrap()).unwrap();
        note(json!({ "frame": frame }));
        let key = match frame["method"].as_str() {
            Some(method) => method.to_string(),
            None => format!("reply:{}", frame["id"].as_str().unwrap_or_default()),
        };
        let Some(answers) = script[&key].as_array() else {
            continue;
        };
        let time = times.entry(key).or_default();
        let answer = &answers[(*time).min(answers.len() - 1)];
        *time += 1;
        for step in answer.as_array().unwrap() {
            server.step(step, &frame["id"]);
        }
    }
    std::thread::sleep(Duration::from_millis(script["leaving"].as_u64().unwrap_or(0)));
    note(json!({ "closed": true }));
    std::process::exit(0);
}

struct Server {
    beat: PathBuf,
    children: Vec<Child>,
}

impl Server {
    /// `id`: of the request being answered.
    fn step(&mut self, step: &Value, id: &Value) {
        let (kind, value) = step.as_object().unwrap().iter().next().unwrap();
        match kind.as_str() {
            "result" => println!("{}", json!({ "id": id, "result": value })),
            "error" => println!("{}", json!({ "id": id, "error": { "code": -32600, "message": value } })),
            "send" => println!("{value}"),
            // The result of `initialize`.
            "home" => {
                let home = std::env::var("CODEX_HOME").unwrap();
                println!("{}", json!({ "id": id, "result": { "userAgent": "fake", "codexHome": home } }));
            }
            // Leaves a descendant running, with the same stdout.
            "beat" => {
                let mut command = std::process::Command::new(std::env::current_exe().unwrap());
                command.args(["--exact", "fake::fake_codex", "--nocapture", "--", BEAT]);
                command.arg(&self.beat).stdin(std::process::Stdio::null());
                self.children.push(command.spawn().unwrap());
                while !self.beat.exists() {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            // Quits with this on stderr.
            "fail" => {
                eprintln!("{}", value.as_str().unwrap());
                std::process::exit(3);
            }
            // Never reads again, not even the end of its stdin.
            "hang" => loop {
                std::thread::sleep(Duration::from_secs(1));
            },
            other => panic!("unknown step {other}"),
        }
    }
}
