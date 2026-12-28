//! Which service runs the conversation, and where its requests go.

use std::fmt;
use std::path::PathBuf;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::codex::{self, Codex};
use super::secrets::{OpenAiKey, VaultError};
use super::{cli, openai, ANTHROPIC_API_URL, DEFAULT_EFFORT, DEFAULT_MODEL};

const SETTINGS_FILE: &str = "claude.json";

/// Where the model runs. The names are in saved settings: keep them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    /// The Claude Code CLI (`claude`) on this machine, on the user's own Claude login. Settings
    /// from before it chose the local proxy it replaced.
    #[default]
    #[serde(alias = "proxy")]
    ClaudeCode,
    /// The Anthropic Messages API, billed per token to the user's API key.
    Anthropic,
    /// The Codex CLI on this machine, on the user's ChatGPT account.
    CodexCli,
    /// The OpenAI Responses API, billed per token to the user's OpenAI key (see `secrets`).
    #[serde(rename = "openai")]
    OpenAi,
}

impl Backend {
    /// What the app offers, in this order.
    pub const OFFERED: [Self; 4] = [Self::ClaudeCode, Self::Anthropic, Self::CodexCli, Self::OpenAi];

    /// For buttons and lists.
    pub fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code CLI",
            Self::Anthropic => "API da Anthropic",
            Self::CodexCli => "Codex CLI",
            Self::OpenAi => "API da OpenAI",
        }
    }

    /// With its article, for sentences.
    pub fn service(self) -> &'static str {
        match self {
            Self::ClaudeCode => "o Claude Code CLI",
            Self::Anthropic => "a API da Anthropic",
            Self::CodexCli => "o Codex CLI",
            Self::OpenAi => "a API da OpenAI",
        }
    }

    /// Whether the user should be told that it may still change or fail.
    pub fn experimental(self) -> bool {
        self == Self::CodexCli
    }

    /// Empty for the Codex CLI: the one it recommends to the account, known once it is asked.
    pub(super) fn default_model(self) -> &'static str {
        match self {
            Self::ClaudeCode | Self::Anthropic => DEFAULT_MODEL,
            Self::CodexCli => "",
            Self::OpenAi => openai::models::DEFAULT_MODEL,
        }
    }

    /// `None` leaves it to the model.
    pub(super) fn default_effort(self) -> Option<&'static str> {
        match self {
            Self::ClaudeCode | Self::Anthropic => Some(DEFAULT_EFFORT),
            Self::CodexCli | Self::OpenAi => None,
        }
    }
}

/// The user's choice in the app, in `claude.json` in the config directory.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "SavedSettings", into = "SavedSettings")]
pub struct ClaudeSettings {
    pub backend: Backend,
    /// The Anthropic API key, kept in a file only this user can read and never sent anywhere
    /// but the API. The OpenAI key is never here (see `secrets`).
    pub api_key: Option<String>,
}

/// `claude.json`. Versions that only had Claude refuse the whole file, the key with it, for any
/// other name in `backend`: the newer services go in `service`, which they do not look at.
#[derive(Serialize, Deserialize)]
struct SavedSettings {
    #[serde(default)]
    backend: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    service: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_key: Option<String>,
}

impl From<SavedSettings> for ClaudeSettings {
    /// A name that this version does not know is no reason to lose the key either.
    fn from(saved: SavedSettings) -> Self {
        let mut names = saved.service.iter().chain([&saved.backend]);
        let backend = names.find_map(|name| Backend::deserialize(name).ok());
        Self {
            backend: backend.unwrap_or_default(),
            api_key: saved.api_key,
        }
    }
}

impl From<ClaudeSettings> for SavedSettings {
    fn from(settings: ClaudeSettings) -> Self {
        let (backend, service) = match settings.backend {
            claude @ (Backend::ClaudeCode | Backend::Anthropic) => (claude, None),
            other => (Backend::ClaudeCode, Some(json!(other))),
        };
        Self {
            backend: json!(backend),
            service,
            api_key: settings.api_key,
        }
    }
}

impl fmt::Debug for ClaudeSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaudeSettings")
            .field("backend", &self.backend)
            .field("api_key", &self.key_hint())
            .finish()
    }
}

impl ClaudeSettings {
    pub fn path() -> Result<PathBuf> {
        Ok(crate::identity::config_dir()?.join(SETTINGS_FILE))
    }

    /// The saved settings, or the defaults (the Claude Code CLI) when there are none.
    pub fn load() -> Self {
        Self::path()
            .ok()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_vec_pretty(self)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        // `mode` only applies to new files; an older one is narrowed too.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        std::io::Write::write_all(&mut file, &json)?;
        Ok(())
    }

    /// `sk-ant-…WXYZ`, to show which key is saved without showing it.
    pub fn key_hint(&self) -> Option<String> {
        let key = self.api_key.as_deref()?.trim();
        let chars: Vec<char> = key.chars().collect();
        if chars.len() < 12 {
            return Some("…".into());
        }
        let head: String = chars[..7].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        Some(format!("{head}…{tail}"))
    }
}

/// Where the requests go, with the only credential that goes there. No `Debug`: it has the key.
#[derive(Clone, PartialEq)]
pub enum Target {
    /// The Claude Code CLI, by where it was found. It has its own login.
    Process(String),
    /// The Codex CLI, with the login this app keeps for it; `None` until a search finds it.
    Codex(Option<Codex>),
    /// An API: its base URL and its own key.
    Http { base_url: String, api_key: Option<String> },
    /// Nowhere, for this reason. Another service is never used instead.
    Blocked(String),
}

#[derive(Clone)]
pub struct AgentConfig {
    pub backend: Backend,
    pub target: Target,
    pub model: String,
    /// One of `models::efforts`; `None` leaves it to the model.
    pub effort: Option<String>,
}

impl AgentConfig {
    /// The defaults and the environment only (see `from_settings`).
    pub fn from_env() -> Self {
        Self::from_settings(&ClaudeSettings::default(), &OpenAiKey::default())
    }

    /// The user's settings, overridden by the environment: `RCD_BACKEND` (`cli`, `anthropic`,
    /// `codex` or `openai`; anything else blocks), `RCD_CLAUDE_PATH` and `RCD_CODEX_PATH` (see
    /// `process`), `ANTHROPIC_API_KEY` and `OPENAI_API_KEY` (each when its service has no key
    /// saved), `ANTHROPIC_BASE_URL`, `RCD_MODEL`, `RCD_EFFORT`. The OpenAI address cannot be
    /// changed.
    pub fn from_settings(settings: &ClaudeSettings, openai: &OpenAiKey) -> Self {
        Self::resolve(settings, openai, |k| std::env::var(k).ok())
    }

    fn resolve(settings: &ClaudeSettings, openai: &OpenAiKey, var: impl Fn(&str) -> Option<String>) -> Self {
        let var = |k: &str| var(k).filter(|v| !v.trim().is_empty());
        let mut unknown = None;
        let backend = match var("RCD_BACKEND").as_deref().map(str::trim) {
            None => settings.backend,
            Some("cli" | "claude" | "claude-code" | "claude_code") => Backend::ClaudeCode,
            Some("anthropic" | "api") => Backend::Anthropic,
            Some("codex" | "codex-cli" | "codex_cli") => Backend::CodexCli,
            Some("openai") => Backend::OpenAi,
            Some(other) => {
                unknown = Some(format!("RCD_BACKEND desconhecido ({other}): use cli, anthropic, codex ou openai."));
                settings.backend
            }
        };
        let target = match (unknown, backend) {
            (Some(reason), _) => Target::Blocked(reason),
            (None, Backend::ClaudeCode) => Target::Process(cli::located().map_or_else(|| "claude".into(), |e| e.display())),
            (None, Backend::Anthropic) => Target::Http {
                base_url: var("ANTHROPIC_BASE_URL").unwrap_or_else(|| ANTHROPIC_API_URL.into()),
                api_key: settings
                    .api_key
                    .clone()
                    .filter(|k| !k.trim().is_empty())
                    .or_else(|| var("ANTHROPIC_API_KEY"))
                    .map(|k| k.trim().to_string()),
            },
            (None, Backend::OpenAi) => match openai.resolve(var) {
                Ok(key) => Target::Http {
                    base_url: openai::API_URL.into(),
                    api_key: key.map(|(key, _)| key.expose().to_string()),
                },
                // Only the variable can have one: the others were checked when they were typed.
                Err(e @ VaultError::InvalidKey) => Target::Blocked(format!("OPENAI_API_KEY: {e}.")),
                Err(e) => Target::Blocked(format!("Não consegui usar a chave da OpenAI: {e}.")),
            },
            (None, Backend::CodexCli) => Target::Codex(codex::located()),
        };
        Self {
            backend,
            target,
            model: var("RCD_MODEL").unwrap_or_else(|| backend.default_model().into()),
            effort: var("RCD_EFFORT").or_else(|| backend.default_effort().map(String::from)),
        }
    }

    /// Why nothing can be sent, if so.
    pub fn blocked(&self) -> Option<&str> {
        match &self.target {
            Target::Blocked(reason) => Some(reason.as_str()),
            Target::Process(_) | Target::Codex(_) | Target::Http { .. } => None,
        }
    }

    /// Why a prompt cannot be sent as things are, if so: blocked, or an API without its key.
    pub fn problem(&self) -> Option<String> {
        match &self.target {
            Target::Blocked(reason) => Some(reason.clone()),
            Target::Http { api_key: None, .. } => Some(format!("Falta a chave d{}: informe-a na tela inicial.", self.backend.service())),
            Target::Process(_) | Target::Codex(_) | Target::Http { .. } => None,
        }
    }

    /// The API's base URL and key, when there is a key.
    pub fn api(&self) -> Option<(&str, &str)> {
        match &self.target {
            Target::Http { base_url, api_key } => Some((base_url.as_str(), api_key.as_deref()?)),
            Target::Process(_) | Target::Codex(_) | Target::Blocked(_) => None,
        }
    }

    /// The Codex CLI to use: the one already found, or what a search finds now.
    pub async fn codex(&self) -> Result<Codex> {
        match &self.target {
            Target::Codex(Some(codex)) => Ok(codex.clone()),
            Target::Codex(None) => Codex::find().await,
            Target::Blocked(reason) => bail!("{reason}"),
            Target::Process(_) | Target::Http { .. } => bail!("o serviço escolhido não é o Codex CLI"),
        }
    }

    /// The target, for showing.
    pub fn address(&self) -> String {
        match &self.target {
            Target::Process(program) => program.clone(),
            Target::Codex(codex) => codex.as_ref().map_or_else(|| "codex".into(), Codex::program),
            Target::Http { base_url, .. } => base_url.clone(),
            Target::Blocked(_) => "—".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::secrets::{Secret, Vault, OPENAI_KEY};
    use super::*;

    #[test]
    fn saved_key_is_shown_by_its_ends_only() {
        let settings = ClaudeSettings {
            backend: Backend::Anthropic,
            api_key: Some("sk-ant-api03-SECRETSECRET-WXYZ".into()),
        };
        assert_eq!(settings.key_hint().as_deref(), Some("sk-ant-…WXYZ"));
        let shown = format!("{settings:?}");
        assert!(shown.contains("sk-ant-…WXYZ") && !shown.contains("SECRET"), "{shown}");
        let json = serde_json::to_string(&settings).unwrap();
        assert_eq!(serde_json::from_str::<ClaudeSettings>(&json).unwrap(), settings);
        // An empty file means the CLI, and so does the local proxy it replaced.
        assert_eq!(serde_json::from_str::<ClaudeSettings>("{}").unwrap().backend, Backend::ClaudeCode);
        let old: ClaudeSettings = serde_json::from_str(r#"{"backend":"proxy","api_key":"k"}"#).unwrap();
        assert_eq!((old.backend, old.api_key.as_deref()), (Backend::ClaudeCode, Some("k")));
    }

    #[test]
    fn earlier_versions_still_read_the_settings_and_the_key() {
        /// As the versions before the OpenAI API had it.
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum OldBackend {
            ClaudeCode,
            Anthropic,
        }
        #[derive(Deserialize)]
        struct OldSettings {
            backend: OldBackend,
            api_key: Option<String>,
        }
        for (backend, name, service) in [
            (Backend::ClaudeCode, "claude_code", None),
            (Backend::Anthropic, "anthropic", None),
            (Backend::OpenAi, "claude_code", Some("openai")),
            (Backend::CodexCli, "claude_code", Some("codex_cli")),
        ] {
            let settings = ClaudeSettings {
                backend,
                api_key: Some("k".into()),
            };
            let mut file = json!({ "backend": name, "api_key": "k" });
            if let Some(service) = service {
                file["service"] = json!(service);
            }
            assert_eq!(serde_json::to_value(&settings).unwrap(), file);
            assert_eq!(serde_json::from_value::<ClaudeSettings>(file.clone()).unwrap(), settings);
            let old: OldSettings = serde_json::from_value(file).unwrap();
            assert_eq!(old.api_key.as_deref(), Some("k"));
            let expected = match old.backend {
                OldBackend::ClaudeCode => "claude_code",
                OldBackend::Anthropic => "anthropic",
            };
            assert_eq!(name, expected);
        }
    }

    #[test]
    fn an_unknown_service_does_not_lose_the_key() {
        for (file, backend) in [
            (r#"{"backend":"from_the_future","api_key":"k"}"#, Backend::ClaudeCode),
            (r#"{"backend":7,"api_key":"k"}"#, Backend::ClaudeCode),
            (r#"{"backend":"anthropic","service":"new","api_key":"k"}"#, Backend::Anthropic),
        ] {
            let read: ClaudeSettings = serde_json::from_str(file).unwrap();
            assert_eq!((read.backend, read.api_key.as_deref()), (backend, Some("k")), "{file}");
        }
    }

    fn resolve(settings: &ClaudeSettings, env: &[(&str, &str)]) -> AgentConfig {
        resolve_with(settings, &OpenAiKey::default(), env)
    }

    fn resolve_with(settings: &ClaudeSettings, openai: &OpenAiKey, env: &[(&str, &str)]) -> AgentConfig {
        let var = |k: &str| env.iter().find(|(name, _)| *name == k).map(|(_, v)| v.to_string());
        AgentConfig::resolve(settings, openai, var)
    }

    /// A store with a key, or one that fails.
    struct Store(Result<Option<Secret>, VaultError>);

    impl Vault for Store {
        fn read(&self, entry: &str) -> Result<Option<Secret>, VaultError> {
            assert_eq!(entry, OPENAI_KEY);
            self.0.clone()
        }

        fn write(&self, _: &str, _: &Secret) -> Result<(), VaultError> {
            self.0.clone().map(|_| ())
        }

        fn remove(&self, _: &str) -> Result<(), VaultError> {
            self.0.clone().map(|_| ())
        }
    }

    #[test]
    fn the_environment_wins_over_the_settings() {
        let saved = ClaudeSettings {
            backend: Backend::Anthropic,
            api_key: Some(" saved ".into()),
        };
        for name in ["cli", "claude", "claude-code", "claude_code", " cli "] {
            let config = resolve(&saved, &[("RCD_BACKEND", name), ("ANTHROPIC_API_KEY", "env")]);
            assert_eq!(config.backend, Backend::ClaudeCode, "{name}");
            assert!(matches!(config.target, Target::Process(_)), "{name}");
        }
        for name in ["anthropic", "api"] {
            let config = resolve(&ClaudeSettings::default(), &[("RCD_BACKEND", name), ("ANTHROPIC_API_KEY", "env")]);
            assert_eq!(config.backend, Backend::Anthropic, "{name}");
            assert_eq!(config.api(), Some((ANTHROPIC_API_URL, "env")), "{name}");
        }
        let config = resolve(&saved, &[("RCD_BACKEND", " "), ("ANTHROPIC_API_KEY", "env"), ("RCD_MODEL", "m")]);
        assert_eq!(config.api(), Some((ANTHROPIC_API_URL, "saved")), "a blank variable is none");
        assert_eq!((config.model.as_str(), config.effort.as_deref()), ("m", Some(DEFAULT_EFFORT)));
    }

    #[test]
    fn the_codex_cli_gets_no_key_and_nothing_of_claude_s() {
        let keys = [("ANTHROPIC_API_KEY", "a"), ("OPENAI_API_KEY", "o")];
        let saved: ClaudeSettings = serde_json::from_str(r#"{"backend":"codex_cli","api_key":"k"}"#).unwrap();
        assert_eq!(serde_json::to_value(&saved).unwrap()["api_key"], "k");
        let by_variable = resolve(&ClaudeSettings::default(), &[keys[0], keys[1], ("RCD_BACKEND", "codex")]);
        for config in [resolve(&saved, &keys), by_variable] {
            assert_eq!(config.backend, Backend::CodexCli);
            assert!(matches!(config.target, Target::Codex(_)));
            // It is only looked for later, so not having found it does not block.
            assert!(config.api().is_none() && config.problem().is_none());
            assert_eq!((config.model.as_str(), config.effort), ("", None), "its own choice");
        }
        let config = resolve(&saved, &[("RCD_MODEL", "m"), ("RCD_EFFORT", "low")]);
        assert_eq!((config.model.as_str(), config.effort.as_deref()), ("m", Some("low")));
    }

    #[test]
    fn a_service_that_does_not_work_blocks_instead_of_falling_back() {
        let keys = [("ANTHROPIC_API_KEY", "a"), ("OPENAI_API_KEY", "o")];
        let config = resolve(&ClaudeSettings::default(), &[("RCD_BACKEND", "antropic")]);
        assert!(config.blocked().unwrap().contains("antropic"));

        // The store failing is a reason, with or without another service ready to answer.
        let openai: ClaudeSettings = serde_json::from_str(r#"{"backend":"openai","api_key":"k"}"#).unwrap();
        let failed = OpenAiKey::read(&Store(Err(VaultError::Denied(-128))));
        let config = resolve_with(&openai, &failed, &keys[..1]);
        assert_eq!(config.backend, Backend::OpenAi);
        assert!(config.blocked().unwrap().contains("negou o acesso"));
        let config = resolve(&openai, &[("OPENAI_API_KEY", "two words")]);
        assert!(config.blocked().unwrap().starts_with("OPENAI_API_KEY: "));
    }

    #[test]
    fn the_openai_api_gets_its_own_key_and_defaults() {
        let settings: ClaudeSettings = serde_json::from_str(r#"{"backend":"openai","api_key":"anthropic"}"#).unwrap();
        assert_eq!(serde_json::to_value(&settings).unwrap()["api_key"], "anthropic");
        let env = [("ANTHROPIC_API_KEY", "a"), ("OPENAI_BASE_URL", "http://elsewhere")];
        for config in [
            resolve(&settings, &env),
            resolve(&ClaudeSettings::default(), &[env[0], env[1], ("RCD_BACKEND", "openai")]),
        ] {
            assert_eq!((config.backend, config.address().as_str()), (Backend::OpenAi, openai::API_URL));
            assert!(config.api().is_none() && config.blocked().is_none(), "never the Anthropic key");
            assert_eq!(
                config.problem().unwrap(),
                "Falta a chave da API da OpenAI: informe-a na tela inicial."
            );
            assert_eq!((config.model.as_str(), config.effort), (openai::models::DEFAULT_MODEL, None));
        }

        let env = [("OPENAI_API_KEY", " env "), ("RCD_EFFORT", "none")];
        let config = resolve(&settings, &env);
        assert_eq!(config.api(), Some((openai::API_URL, "env")));
        assert_eq!((config.problem(), config.effort.as_deref()), (None, Some("none")));
        let saved = OpenAiKey::read(&Store(Ok(Some(Secret::new("saved").unwrap()))));
        assert_eq!(resolve_with(&settings, &saved, &env).api(), Some((openai::API_URL, "saved")));

        // Nor does the OpenAI key go to Anthropic.
        let anthropic = ClaudeSettings {
            backend: Backend::Anthropic,
            api_key: None,
        };
        let config = resolve_with(&anthropic, &saved, &env);
        assert!(config.api().is_none());
        assert!(config.problem().unwrap().contains("API da Anthropic"));
    }
}
