//! The models the account can use, as the CLI lists them. Listing generates nothing.

use std::collections::HashSet;

use anyhow::{bail, Result};
use serde_json::{json, Value};

use super::transport::Connection;
use crate::agent::models::ModelInfo;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    /// Its efforts are always known; `None` as the effort of a prompt uses `default_effort`.
    pub info: ModelInfo,
    /// The one the CLI recommends.
    pub recommended: bool,
    pub default_effort: Option<String>,
    /// Whether it takes images.
    pub images: bool,
}

impl Model {
    fn parse(model: &Value) -> Option<Self> {
        let id = model["model"].as_str()?;
        if model["hidden"] == true {
            return None;
        }
        let efforts = model["supportedReasoningEfforts"].as_array().into_iter().flatten();
        let efforts = efforts.filter_map(|effort| effort["reasoningEffort"].as_str());
        Some(Self {
            info: ModelInfo {
                id: id.into(),
                name: model["displayName"].as_str().unwrap_or(id).into(),
                efforts: Some(efforts.map(String::from).collect()),
            },
            recommended: model["isDefault"] == true,
            default_effort: model["defaultReasoningEffort"].as_str().map(String::from),
            // Absent from older catalogs, which the protocol reads as text and images.
            images: model["inputModalities"]
                .as_array()
                .is_none_or(|kinds| kinds.iter().any(|kind| kind == "image")),
        })
    }
}

/// Every page; never an empty list.
pub(super) async fn list(conn: &mut Connection) -> Result<Vec<Model>> {
    let mut models: Vec<Model> = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor = Value::Null;
    loop {
        let page = conn
            .request("model/list", json!({ "includeHidden": false, "cursor": cursor }))
            .await?;
        for model in page["data"].as_array().into_iter().flatten().filter_map(Model::parse) {
            if models.iter().all(|known| known.info.id != model.info.id) {
                models.push(model);
            }
        }
        match page["nextCursor"].as_str() {
            Some(next) if seen.insert(next.to_string()) => cursor = json!(next),
            _ => break,
        }
    }
    if models.is_empty() {
        bail!("o Codex CLI não informou nenhum modelo");
    }
    Ok(models)
}
