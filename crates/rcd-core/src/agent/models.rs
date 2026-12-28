//! The models this account can use, asked of the service that runs them, so a new model shows up
//! without an update of the app. Neither way spends tokens.
//! - `Backend::ClaudeCode`: the CLI's answer to `initialize` lists them (see `cli::models`).
//! - `Backend::Anthropic`: the Models API (`GET /v1/models`).
//! - `Backend::CodexCli`: the CLI's own list for the signed-in account (see `codex::Model`).
//! - `Backend::OpenAi`: the same path there, limited to the models in `openai::models`.

use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde_json::Value;

use super::{cli, codex, openai, AgentConfig, Backend, DEFAULT_MODEL};

const TIMEOUT: Duration = Duration::from_secs(30);

/// Every effort level, from the least.
const EFFORTS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    /// What is sent as `model`: `claude-opus-5-5`.
    pub id: String,
    /// `Opus 5.5`.
    pub name: String,
    /// The effort levels it accepts, none if it has no such setting; `None` when the service
    /// does not say.
    pub efforts: Option<Vec<String>>,
}

impl ModelInfo {
    /// A model known only by its ID.
    pub fn unlisted(id: &str) -> Self {
        Self {
            id: id.into(),
            name: id.into(),
            efforts: None,
        }
    }

    pub fn accepts_effort(&self, effort: &str) -> bool {
        self.efforts.as_ref().is_none_or(|levels| levels.iter().any(|e| e == effort))
    }
}

/// The efforts to choose from, the service's default first. `None` is the model's own default,
/// which only OpenAI's services tell from every level.
pub fn efforts(backend: Backend, model: &ModelInfo) -> Vec<Option<&'static str>> {
    let default = backend.default_effort();
    let claude = matches!(backend, Backend::ClaudeCode | Backend::Anthropic);
    let levels = EFFORTS.into_iter().filter(|e| *e != "none" || !claude);
    let others = levels.map(Some).filter(|e| *e != default);
    std::iter::once(default)
        .chain(others)
        .filter(|e| e.is_none_or(|e| model.accepts_effort(e)))
        .collect()
}

/// The effort to use: the chosen one, or the nearest below (else above) that the model accepts.
/// One that is no level at all is the service's default.
pub fn effort(backend: Backend, model: &ModelInfo, chosen: Option<&str>) -> Option<&'static str> {
    let level = |effort: &str| EFFORTS.iter().position(|e| *e == effort);
    let wanted = chosen.and_then(level).or_else(|| backend.default_effort().and_then(level))?;
    let choices = efforts(backend, model);
    let accepted = |ix: &usize| choices.contains(&Some(EFFORTS[*ix]));
    let nearest = (0..=wanted).rev().chain(wanted + 1..EFFORTS.len()).find(accepted);
    Some(EFFORTS[nearest.unwrap_or(wanted)])
}

/// The name to show for a model of a saved conversation.
pub fn name(id: &str) -> String {
    if let Some(model) = openai::models::known(id) {
        return model.name.into();
    }
    let claude = fallback(Backend::ClaudeCode).into_iter().find(|m| m.id == id);
    claude.map_or_else(|| id.into(), |m| m.name)
}

/// Shown until the service answers, or if it does not.
pub fn fallback(backend: Backend) -> Vec<ModelInfo> {
    if backend == Backend::OpenAi {
        return openai::models::all();
    }
    if backend == Backend::CodexCli {
        // Only the account's list tells which there are, and their efforts.
        return vec![ModelInfo {
            id: backend.default_model().into(),
            name: "Modelo recomendado".into(),
            efforts: Some(Vec::new()),
        }];
    }
    [
        (DEFAULT_MODEL, "Opus 5.5"),
        ("claude-sonnet-5-5", "Sonnet 5.5"),
        ("claude-haiku-5-5", "Haiku 5.5"),
    ]
    .map(|(id, name)| ModelInfo {
        name: name.into(),
        ..ModelInfo::unlisted(id)
    })
    .to_vec()
}

/// Asks the configured service; never an empty list.
pub async fn list(config: &AgentConfig) -> Result<Vec<ModelInfo>> {
    if let Some(reason) = config.blocked() {
        bail!("{reason}");
    }
    let asked = async {
        match config.backend {
            Backend::ClaudeCode => cli::models().await.map(|answer| from_cli(&answer)),
            Backend::Anthropic => from_api(config).await,
            Backend::OpenAi => openai::client(config)?.models().await,
            Backend::CodexCli => Ok(from_codex(config.codex().await?.models().await?)),
        }
    };
    let models = tokio::time::timeout(TIMEOUT, asked)
        .await
        .map_err(|_| anyhow!("sem resposta em {} s", TIMEOUT.as_secs()))??;
    if models.is_empty() {
        bail!("{} não informou nenhum modelo", config.backend.service());
    }
    Ok(models)
}

/// The model to use when the chosen one is not in the list: the service's default, else the
/// newest Opus (the Claude services list the newest first), else the first (see `from_codex`).
pub fn preferred(backend: Backend, models: &[ModelInfo]) -> Option<&ModelInfo> {
    models
        .iter()
        .find(|m| m.id == backend.default_model())
        .or_else(|| models.iter().find(|m| m.id.starts_with("claude-opus")))
        .or_else(|| models.first())
}

/// The CLI lists aliases (`opus`, and `default` for the recommended one) with the model each
/// stands for, then older models by ID. The app shows and sends the model itself, once.
fn from_cli(models: &Value) -> Vec<ModelInfo> {
    let mut out: Vec<ModelInfo> = Vec::new();
    for m in models.as_array().into_iter().flatten() {
        let Some(value) = m["value"].as_str() else { continue };
        // Older CLIs do not say what `default` stands for; it is among the others anyway.
        if value == "default" {
            continue;
        }
        let id = m["resolvedModel"].as_str().unwrap_or(value);
        if out.iter().any(|known| known.id == id) {
            continue;
        }
        out.push(ModelInfo {
            id: id.into(),
            name: m["displayName"].as_str().unwrap_or(id).into(),
            efforts: known(strings(&m["supportedEffortLevels"])),
        });
    }
    out
}

/// The recommended one first, which makes it the `preferred` one.
pub(super) fn from_codex(mut models: Vec<codex::Model>) -> Vec<ModelInfo> {
    models.sort_by_key(|model| !model.recommended);
    models.into_iter().map(|model| model.info).collect()
}

/// Neither service tells a model without the setting from one it says nothing about.
fn known(levels: Vec<String>) -> Option<Vec<String>> {
    Some(levels).filter(|l| !l.is_empty())
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(String::from))
        .collect()
}

async fn from_api(config: &AgentConfig) -> Result<Vec<ModelInfo>> {
    let Some((base_url, key)) = config.api() else {
        bail!("falta a chave da API");
    };
    let url = format!("{}/v1/models?limit=1000", base_url.trim_end_matches('/'));
    let resp = reqwest::Client::new()
        .get(url)
        .header("x-api-key", key)
        .header("anthropic-version", "2023-06-01")
        .send()
        .await?
        .error_for_status()?;
    Ok(parse_api(&resp.json::<Value>().await?))
}

fn parse_api(answer: &Value) -> Vec<ModelInfo> {
    answer["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m["id"].as_str()?;
            let name = m["display_name"].as_str().unwrap_or(id);
            let levels = m["capabilities"]["effort"].as_object();
            Some(ModelInfo {
                id: id.into(),
                name: name.strip_prefix("Claude ").unwrap_or(name).into(),
                // Next to the levels there is `supported`, a plain boolean.
                efforts: known(
                    levels
                        .into_iter()
                        .flatten()
                        .filter(|(_, level)| level["supported"] == true)
                        .map(|(name, _)| name.clone())
                        .collect(),
                ),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cli_aliases_become_the_models_they_stand_for() {
        // As Claude Code 2.1.356 answers, shortened.
        let models = from_cli(&json!([
            { "value": "default", "resolvedModel": "claude-opus-5-6", "displayName": "Default (recommended)" },
            { "value": "opus", "resolvedModel": "claude-opus-5-6", "displayName": "Opus 5.6", "supportedEffortLevels": ["low", "max"] },
            { "value": "claude-opus-5-6", "resolvedModel": "claude-opus-5-6", "displayName": "Opus 5.6" },
            { "value": "claude-haiku-4-5-20251001", "displayName": "Haiku 4.5" },
        ]));
        assert_eq!(models.len(), 2);
        assert_eq!((models[0].id.as_str(), models[0].name.as_str()), ("claude-opus-5-6", "Opus 5.6"));
        assert!(models[0].accepts_effort("max") && !models[0].accepts_effort("xhigh"));
        assert_eq!(models[1].id, "claude-haiku-4-5-20251001");
        assert_eq!(preferred(Backend::ClaudeCode, &models).unwrap().id, "claude-opus-5-6");
        assert!(from_cli(&Value::Null).is_empty());
    }

    #[test]
    fn api_models_carry_their_effort_levels() {
        let models = parse_api(&json!({ "data": [
            { "id": "claude-fable-5-2", "display_name": "Claude Fable 5.2" },
            { "id": DEFAULT_MODEL, "display_name": "Claude Opus 5.5", "capabilities": { "effort": {
                "supported": true, "low": { "supported": true }, "xhigh": { "supported": false }
            } } },
        ] }));
        assert_eq!(models[0].name, "Fable 5.2");
        assert!(models[0].accepts_effort("max"), "nothing said, nothing refused");
        assert_eq!(models[1].efforts, Some(vec!["low".to_string()]));
        let without = ModelInfo {
            efforts: Some(Vec::new()),
            ..ModelInfo::unlisted("m")
        };
        assert!(!without.accepts_effort("low"));
        assert_eq!(preferred(Backend::Anthropic, &models).unwrap().id, DEFAULT_MODEL);
    }

    #[test]
    fn the_fallback_has_the_default() {
        for backend in Backend::OFFERED {
            let models = fallback(backend);
            assert_eq!(preferred(backend, &models).unwrap().id, backend.default_model());
        }
        assert_eq!(name(DEFAULT_MODEL), "Opus 5.5");
        assert_eq!(name(openai::models::DEFAULT_MODEL), "GPT-6.2 Sol");
        assert_eq!(name("claude-novo"), "claude-novo");
    }

    #[test]
    fn efforts_are_the_models_and_the_default_comes_first() {
        let any = ModelInfo::unlisted("m");
        let some = ModelInfo {
            efforts: Some(vec!["low".into(), "high".into()]),
            ..any.clone()
        };
        for backend in [Backend::ClaudeCode, Backend::Anthropic] {
            assert_eq!(efforts(backend, &any), ["medium", "low", "high", "xhigh", "max"].map(Some));
            assert_eq!(efforts(backend, &some), ["low", "high"].map(Some));
            assert_eq!(effort(backend, &any, None), Some(crate::agent::DEFAULT_EFFORT));
            assert_eq!(effort(backend, &any, Some("typo")), Some("medium"));
            assert_eq!(effort(backend, &some, Some("medium")), Some("low"), "the nearest below");
            assert_eq!(effort(backend, &any, Some("none")), Some("low"), "Claude has no such level");
        }

        let openai = Backend::OpenAi;
        let listed = fallback(openai);
        let model = |id: &str| listed.iter().find(|m| m.id == id).unwrap();
        let (sol, older) = (model("gpt-6.2-sol"), model("gpt-5.4"));
        let levels = [None, Some("low"), Some("medium"), Some("high"), Some("xhigh"), Some("max")];
        assert_eq!(efforts(openai, sol), levels);
        assert_eq!(efforts(openai, older)[..2], [None, Some("none")]);
        assert_eq!(effort(openai, older, None), None, "left to the model");
        assert_eq!(effort(openai, older, Some("none")), Some("none"), "which is not the same");
        assert_eq!(effort(openai, older, Some("max")), Some("xhigh"));
        assert_eq!(effort(openai, sol, Some("none")), Some("low"));
    }

    #[test]
    fn codex_starts_with_what_it_recommends() {
        let codex = Backend::CodexCli;
        let unknown = &fallback(codex)[0];
        assert_eq!((unknown.id.as_str(), efforts(codex, unknown)), ("", vec![None]));
        let model = |id: &str, recommended| codex::Model {
            info: ModelInfo {
                efforts: Some(vec!["low".into(), "high".into()]),
                ..ModelInfo::unlisted(id)
            },
            recommended,
            default_effort: Some("high".into()),
            images: true,
        };
        let models = from_codex(vec![model("a", false), model("b", true), model("c", false)]);
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["b", "a", "c"]);
        let chosen = preferred(codex, &models).unwrap();
        assert_eq!(chosen.id, "b");
        assert_eq!(efforts(codex, chosen), [None, Some("low"), Some("high")]);
        assert_eq!(effort(codex, chosen, None), None, "left to the model");
        assert_eq!(effort(codex, chosen, Some("medium")), Some("low"));
    }
}
