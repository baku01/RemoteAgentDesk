//! The models this app uses through the API. `GET /v1/models` only gives IDs, among them those
//! of models that make images, speech or embeddings, so what each one can do is written here,
//! from its page in the documentation (https://developers.openai.com/api/docs/models). All of
//! these take images and functions and stream their answers. Left out on purpose: models with a
//! shutdown date, those needing special approval, the `pro` ones (minutes per answer, meant for
//! background requests) and aliases that change models.

use std::collections::HashSet;

use anyhow::{bail, Result};
use serde_json::Value;

use super::Client;
use crate::agent::models::ModelInfo;

/// What the documentation suggests for everyday work.
pub const DEFAULT_MODEL: &str = "gpt-6.2-sol";
/// The most any of these models writes in one answer, reasoning included.
pub const MAX_OUTPUT_TOKENS: u64 = 128_000;

const NONE_TO_XHIGH: &[&str] = &["none", "low", "medium", "high", "xhigh"];
const NONE_TO_MAX: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];
const LOW_TO_MAX: &[&str] = &["low", "medium", "high", "xhigh", "max"];

pub struct Model {
    pub id: &'static str,
    pub name: &'static str,
    /// Tokens of input and output together.
    pub context_window: u64,
    pub efforts: &'static [&'static str],
}

impl Model {
    /// The most input it takes with room left for the longest answer.
    pub fn max_input(&self) -> u64 {
        self.context_window - MAX_OUTPUT_TOKENS
    }
}

const fn model(id: &'static str, name: &'static str, context_window: u64, efforts: &'static [&'static str]) -> Model {
    Model {
        id,
        name,
        context_window,
        efforts,
    }
}

/// In the order shown: the current ones, then the previous ones.
static MODELS: [Model; 15] = [
    model("gpt-6.3-astra", "GPT-6.3 Astra", 1_050_000, LOW_TO_MAX),
    model("gpt-6.2-sol", "GPT-6.2 Sol", 1_050_000, LOW_TO_MAX),
    model("gpt-6.1-terra", "GPT-6.1 Terra", 1_050_000, NONE_TO_MAX),
    model("gpt-6-luna", "GPT-6 Luna", 1_050_000, NONE_TO_MAX),
    model("gpt-6.2-astra", "GPT-6.2 Astra", 1_050_000, LOW_TO_MAX),
    model("gpt-6.1-sol", "GPT-6.1 Sol", 1_050_000, LOW_TO_MAX),
    model("gpt-6-astra", "GPT-6 Astra", 1_050_000, LOW_TO_MAX),
    model("gpt-6-sol", "GPT-6 Sol", 1_050_000, NONE_TO_MAX),
    model("gpt-5.6-sol", "GPT-5.6 Sol", 1_050_000, NONE_TO_MAX),
    model("gpt-5.6-terra", "GPT-5.6 Terra", 1_050_000, NONE_TO_MAX),
    model("gpt-5.6-luna", "GPT-5.6 Luna", 1_050_000, NONE_TO_MAX),
    model("gpt-5.5", "GPT-5.5", 1_050_000, NONE_TO_XHIGH),
    model("gpt-5.4", "GPT-5.4", 1_050_000, NONE_TO_XHIGH),
    model("gpt-5.4-mini", "GPT-5.4 mini", 400_000, NONE_TO_XHIGH),
    model("gpt-5.2", "GPT-5.2", 400_000, NONE_TO_XHIGH),
];

/// All of them, for when the account's list is not there.
pub(in crate::agent) fn all() -> Vec<ModelInfo> {
    MODELS.iter().map(info).collect()
}

pub fn known(id: &str) -> Option<&'static Model> {
    MODELS.iter().find(|m| m.id == id)
}

/// Refuses, before anything is sent, a choice the API would refuse.
pub(super) fn check(id: &str, effort: Option<&str>) -> Result<()> {
    let Some(model) = known(id) else {
        bail!("o RemoteAgentDesk não usa o modelo {id} pela API da OpenAI: escolha outro");
    };
    match effort {
        Some(effort) if !model.efforts.contains(&effort) => bail!("o modelo {} não aceita o esforço {effort}", model.name),
        _ => Ok(()),
    }
}

impl Client {
    /// The models this key gives access to, among those above. Also shows that the key works,
    /// without generating anything.
    pub async fn models(&self) -> Result<Vec<ModelInfo>> {
        let mut listed = HashSet::new();
        let mut cursors = HashSet::new();
        let mut url = self.url("/v1/models")?;
        loop {
            let response = self.send(url.clone(), None::<&Value>).await?;
            let page: Value = response.json().await.unwrap_or_default();
            let Some(models) = page["data"].as_array() else {
                bail!("a API da OpenAI respondeu algo que não é a lista de modelos");
            };
            listed.extend(models.iter().filter_map(|m| m["id"].as_str().map(String::from)));
            let next = page["last_id"].as_str().filter(|_| page["has_more"] == true);
            // A cursor seen before would go around forever.
            let Some(next) = next.filter(|id| cursors.insert(id.to_string())) else {
                break;
            };
            url.query_pairs_mut().clear().append_pair("after", next);
        }
        let usable: Vec<ModelInfo> = MODELS.iter().filter(|m| listed.contains(m.id)).map(info).collect();
        if usable.is_empty() {
            bail!("esta chave não dá acesso a nenhum modelo da OpenAI que o RemoteAgentDesk usa");
        }
        Ok(usable)
    }
}

fn info(model: &Model) -> ModelInfo {
    ModelInfo {
        id: model.id.into(),
        name: model.name.into(),
        efforts: Some(model.efforts.iter().map(|e| e.to_string()).collect()),
    }
}
