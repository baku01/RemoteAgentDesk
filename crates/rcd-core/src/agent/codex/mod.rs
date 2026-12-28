//! `Backend::CodexCli`: the Codex CLI on the user's ChatGPT account.
//!
//! We run `codex app-server` and speak its protocol, one JSON object per line over stdin and
//! stdout (see `transport`). As of 0.180.0:
//! - `initialize`, then `account/read`: only a ChatGPT login will do (see `account`).
//! - `thread/start` with `isolatedDynamicTools` leaves the model with our functions only: none of
//!   the CLI's own tools, MCP servers or instructions, which act on or describe this machine. An
//!   older server ignores the field, so nothing of the user's is sent until the answer confirms
//!   it (see `turn`).
//! - The CLI runs the rounds. Each `item/tool/call` goes to the remote host through `dispatch`,
//!   like the calls of every other service. Anything else it asks to do is refused, and ends the
//!   turn.
//! - Threads are ephemeral and cannot be resumed: after a stop, a failure or a restart, a new one
//!   gets the conversation so far as text (see `context`).
//!
//! It has a `CODEX_HOME` of its own, with its own login. The user's `~/.codex` is never used.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::json;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;

use super::process::Program;
use super::Ready;
use crate::tools::CommandTree;

mod account;
mod context;
mod models;
mod output;
mod tools;
mod transport;
mod turn;

pub use super::process::Executable;
pub use account::{sign_in, Account, AccountId, Login};
pub use models::Model;
pub use transport::quit;
pub use turn::{Conversation, Prompt};

use transport::{quitting, Connection, Counted};

/// The version whose protocol this follows. Newer ones pass if they confirm the isolation.
const MINIMUM: (u64, u64, u64) = (0, 180, 0);

const ARGUMENTS: [&str; 5] = ["app-server", "--stdio", "--forced-login-method", "chatgpt", "--strict-config"];

/// All it gets of this app's environment, besides `PATH` and `CODEX_HOME`: what any program needs,
/// and the proxy and certificates of a corporate network, in the names it reads as of 0.180.0. No
/// keys, addresses or settings of any service, its own included (`OPENAI_API_KEY`,
/// `CODEX_ACCESS_TOKEN`...). A proxy's address may have a password: see `transport::redact`.
const INHERITED: &[&str] = if cfg!(windows) {
    &[
        "SystemRoot",
        "SystemDrive",
        "windir",
        "ComSpec",
        "PATHEXT",
        "OS",
        "PROCESSOR_ARCHITECTURE",
        "NUMBER_OF_PROCESSORS",
        "USERNAME",
        "USERDOMAIN",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "APPDATA",
        "LOCALAPPDATA",
        "ProgramData",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "TEMP",
        "TMP",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "CODEX_CA_CERTIFICATE",
    ]
} else {
    &[
        "HOME",
        "USER",
        "LOGNAME",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "CODEX_CA_CERTIFICATE",
    ]
};

static CODEX: Program = Program {
    name: "codex",
    variable: "RCD_CODEX_PATH",
    home: &[
        ".local/bin",
        "AppData/Local/Programs/OpenAI/Codex/bin",
        ".npm-global/bin",
        ".bun/bin",
        ".volta/bin",
    ],
    package: &["@openai", "codex"],
    native: &[
        "node_modules",
        "@openai",
        "codex-win32-x64",
        "vendor",
        "x86_64-pc-windows-msvc",
        "bin",
        "codex.exe",
    ],
    script: &["bin", "codex.js"],
    found: Mutex::new(None),
};

/// The CLI where it was last found, if it was. Does not search.
pub fn located() -> Option<Codex> {
    Codex::installed(CODEX.located()?).ok()
}

/// Why this service cannot be used, for the app to offer a way out. The `anyhow` errors of this
/// module can be downcast to it. Another service is never used instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    NotInstalled,
    /// Found only as a batch file, which would need `cmd.exe`.
    Shim(PathBuf),
    /// The version it reports.
    Outdated(String),
    /// It did not take the `CODEX_HOME` it was given.
    WrongHome,
    SignedOut,
    /// The turn's own process says so, in the middle of it. Signing in to another account in the app
    /// does not end a turn: it stays with its account, and the next one goes with the new one.
    AccountChanged,
    NotIsolated,
    /// It tried to act on this machine, or outside our tools: what it tried. Or it is a newer
    /// `version`, which says something else by that.
    Breach {
        what: String,
        version: String,
    },
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInstalled => f.write_str(
                "o Codex CLI (`codex`) não foi encontrado neste computador. Instale-o \
                 (https://developers.openai.com/codex/cli) e tente de novo. Se ele estiver num lugar incomum, \
                 informe o caminho em RCD_CODEX_PATH.",
            ),
            Self::Shim(path) => write!(
                f,
                "não encontrei o programa do Codex CLI a partir de {}. Informe o caminho do codex.exe em RCD_CODEX_PATH.",
                path.display()
            ),
            Self::Outdated(version) => {
                let (major, minor, patch) = MINIMUM;
                write!(
                    f,
                    "o RemoteAgentDesk precisa do Codex CLI {major}.{minor}.{patch} ou mais novo (instalado: {version}). \
                     Atualize-o e tente de novo."
                )
            }
            Self::WrongHome => f.write_str("o Codex CLI não usou a pasta própria do RemoteAgentDesk; nada foi enviado"),
            Self::SignedOut => f.write_str("o Codex CLI do RemoteAgentDesk não está conectado a uma conta ChatGPT: entre com ela"),
            Self::AccountChanged => f.write_str("a conta ChatGPT mudou durante o turno, que foi encerrado; a próxima mensagem usa a nova"),
            Self::NotIsolated => f.write_str("o Codex CLI não confirmou que só usaria as ferramentas do RemoteAgentDesk; nada foi enviado"),
            Self::Breach { what, version } => write!(
                f,
                "o Codex CLI {version} tentou agir fora das ferramentas do RemoteAgentDesk ({what}); o pedido foi \
                 recusado e o turno, encerrado"
            ),
        }
    }
}

impl std::error::Error for Refusal {}

/// How long to wait for the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// For the answer to a request.
    pub reply: Duration,
    /// For a stopped turn to end by itself.
    pub interrupt: Duration,
    /// For the process to quit once its stdin is closed, in the background. It may be renewing the
    /// login: killed before saving it, it would need another one.
    pub exit: Duration,
    /// Instead of `exit`, when it asked to act outside our tools: enough to hear the refusal.
    pub refused: Duration,
    /// For a tool.
    pub tool: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            reply: Duration::from_secs(30),
            interrupt: Duration::from_secs(5),
            exit: Duration::from_secs(30),
            refused: Duration::from_secs(2),
            // The host allows commands up to ten minutes. Leave room for the round trip.
            tool: Duration::from_secs(630),
        }
    }
}

/// The installed CLI and the app's folder for it. Each operation runs a process of its own; a
/// `Conversation` keeps one between turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Codex {
    exe: Executable,
    root: PathBuf,
    pub limits: Limits,
}

impl Codex {
    /// Searches this machine for the CLI, again each time: it may have been installed or updated.
    pub async fn find() -> Result<Self> {
        Self::installed(CODEX.search().await.ok_or(Refusal::NotInstalled)?)
    }

    /// With its data in the app's config directory.
    fn installed(exe: Executable) -> Result<Self> {
        Ok(Self::new(exe, crate::identity::config_dir()?.join("codex")))
    }

    /// `root` holds its `CODEX_HOME` and an empty working directory.
    pub fn new(exe: Executable, root: PathBuf) -> Self {
        Self {
            exe,
            root,
            limits: Limits::default(),
        }
    }

    /// Where the program is, for showing.
    pub fn program(&self) -> String {
        self.exe.display()
    }

    /// Its `CODEX_HOME`.
    pub fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    /// How many times someone signed in, here or in another process of this app.
    pub fn logins(&self) -> u64 {
        account::logins(&self.home())
    }

    fn command(&self) -> Result<Command> {
        let shim = self.exe.program.extension().and_then(OsStr::to_str);
        if shim.is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat")) {
            return Err(Refusal::Shim(self.exe.program.clone()).into());
        }
        let workdir = self.root.join("work");
        for dir in [&self.root, &self.home(), &workdir] {
            private_dir(dir).with_context(|| format!("criando {}", dir.display()))?;
        }
        let mut cmd = self.exe.command();
        // `Executable` adds the login shell's PATH, which clearing the environment also removes.
        let path = cmd
            .as_std()
            .get_envs()
            .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
            .and_then(|(_, value)| value.map(OsStr::to_os_string));
        cmd.env_clear();
        // An app opened from the Dock or Finder does not get what the user's shell profile sets.
        let login = crate::tools::login_environment().unwrap_or_default();
        let from_login = |key: &str| login.iter().find(|(name, _)| name == key).map(|(_, value)| value.into());
        for key in INHERITED {
            if let Some(value) = std::env::var_os(key).or_else(|| from_login(key)) {
                cmd.env(key, value);
            }
        }
        if let Some(path) = path {
            cmd.env("PATH", path);
        }
        cmd.env("CODEX_HOME", self.home()).current_dir(workdir);
        Ok(cmd)
    }

    fn not_started(&self) -> String {
        format!("não consegui iniciar o Codex CLI ({})", self.exe.display())
    }

    /// The installed version (e.g. `0.180.0`), if this app can use it.
    pub async fn version(&self) -> Result<String> {
        let mut cmd = self.command()?;
        cmd.arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let _counted = Counted::begin();
        // npm's program runs the real one as its child: dropped, the tree takes both.
        let (mut child, _tree) = CommandTree::spawn(&mut cmd).with_context(|| self.not_started())?;
        let mut stdout = child.stdout.take().context("sem stdout")?;
        let mut said = Vec::new();
        let told = async { tokio::try_join!(child.wait(), stdout.read_to_end(&mut said)) };
        tokio::select! {
            biased;
            _ = quitting() => bail!("o app está fechando"),
            told = tokio::time::timeout(self.limits.reply, told) => told
                .map_err(|_| anyhow!("o Codex CLI não informou a versão a tempo"))?
                .with_context(|| self.not_started())?,
        };
        let text = String::from_utf8_lossy(&said);
        let version = text.lines().find_map(|line| line.trim().strip_prefix("codex-cli "));
        match version.map(str::trim) {
            Some(version) if supported(version) => Ok(version.to_string()),
            version => Err(Refusal::Outdated(version.unwrap_or("versão desconhecida").to_string()).into()),
        }
    }

    /// Everything the app shows of it, asked at once. Nothing is generated.
    pub async fn ready(&self) -> Result<Ready> {
        let mut conn = self.connect().await?;
        let account = account::signed_in(&mut conn).await?;
        let models = models::list(&mut conn).await?;
        Ok(Ready {
            version: Some(conn.version.clone()),
            account: Some(account),
            models: super::models::from_codex(models),
        })
    }

    /// Who is signed in with ChatGPT, if anyone.
    pub async fn account(&self) -> Result<Option<Account>> {
        account::read(&mut self.connect().await?).await
    }

    /// The models the signed-in account can use. Nothing is generated.
    pub async fn models(&self) -> Result<Vec<Model>> {
        let mut conn = self.connect().await?;
        account::signed_in(&mut conn).await?;
        models::list(&mut conn).await
    }

    /// Starts signing in with ChatGPT; see `Login`.
    pub async fn login(&self) -> Result<Login> {
        Login::start(self.connect().await?, self.home()).await
    }

    /// A running app-server, past its handshake. It has been told nothing about the user.
    async fn connect(&self) -> Result<Connection> {
        let version = self.version().await?;
        let mut cmd = self.command()?;
        cmd.args(ARGUMENTS);
        let mut conn = Connection::spawn(cmd, version, self.limits).with_context(|| self.not_started())?;
        let hello = json!({
            "clientInfo": { "name": "remote_agent_desk", "title": "RemoteAgentDesk", "version": crate::update::CURRENT_VERSION },
            "capabilities": { "experimentalApi": true },
        });
        let answer = conn.request("initialize", hello).await?;
        let home = Path::new(answer["codexHome"].as_str().unwrap_or_default()).canonicalize();
        if !home.is_ok_and(|home| self.home().canonicalize().is_ok_and(|ours| ours == home)) {
            return Err(Refusal::WrongHome.into());
        }
        conn.send(json!({ "method": "initialized" }))?;
        Ok(conn)
    }
}

/// Only this user can look inside: the login is in there.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// `MINIMUM` or newer. A pre-release comes before its release.
fn supported(version: &str) -> bool {
    let version = version.split('+').next().unwrap_or_default();
    let (numbers, released) = match version.split_once('-') {
        Some((numbers, _)) => (numbers, false),
        None => (version, true),
    };
    let numbers: Option<Vec<u64>> = numbers.split('.').map(|n| n.parse().ok()).collect();
    match numbers.as_deref() {
        Some(&[major, minor, patch]) => {
            let version = (major, minor, patch);
            version > MINIMUM || (version == MINIMUM && released)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_from_the_minimum_on_are_supported() {
        for version in ["0.180.0", "0.180.1", "0.181.0-alpha.33", "0.181.0", "1.0.0", "0.180.0+build"] {
            assert!(supported(version), "{version}");
        }
        for version in ["0.179.9", "0.180.0-alpha.1", "0.99.0", "0.0.0", "0.180", "0.180.0.1", "x", ""] {
            assert!(!supported(version), "{version}");
        }
    }

    #[test]
    fn windows_npm_shims_resolve_to_the_program() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("codex.cmd");
        std::fs::write(&shim, "@echo off").unwrap();
        // Not npm's layout: refused rather than run through `cmd.exe`.
        let codex = Codex::new(CODEX.resolve(shim.clone()), dir.path().join("root"));
        let error = codex.command().unwrap_err();
        assert_eq!(error.downcast_ref::<Refusal>(), Some(&Refusal::Shim(shim.clone())));

        let package = dir.path().join("node_modules/@openai/codex");
        std::fs::create_dir_all(package.join("bin")).unwrap();
        std::fs::write(package.join("bin/codex.js"), "").unwrap();
        let exe = CODEX.resolve(shim.clone());
        assert_eq!(exe.prefix.len(), 1);
        assert_eq!(PathBuf::from(&exe.prefix[0]), package.join("bin/codex.js"));

        let native = package.join("node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::write(native.join("codex.exe"), "").unwrap();
        let exe = CODEX.resolve(shim);
        assert!(exe.program.ends_with("codex.exe") && exe.prefix.is_empty());
    }
}
