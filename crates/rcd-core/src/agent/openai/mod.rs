//! `Backend::OpenAi`: the OpenAI Responses API with the user's key.
//!
//! The conversation stays on this machine, in the API's own items (`Conversation::items`), and
//! goes whole with every request: nothing is stored there for the next one to refer to.
//! `transcript` turns it into what `history` shows and hands to other services.

mod client;
pub mod models;
mod round;
mod stream;
mod transcript;

use anyhow::{bail, Result};

use super::AgentConfig;

pub use client::{Client, API_URL};
pub use round::Conversation;

pub(super) use round::note;
pub(super) use transcript::message_count;
pub(crate) use transcript::messages;

/// With the key and the address of `config`, which are this service's.
pub(super) fn client(config: &AgentConfig) -> Result<Client> {
    match (config.api(), config.problem()) {
        (Some((base_url, key)), None) => Client::at(base_url, key),
        (_, problem) => bail!("{}", problem.unwrap_or_else(|| "o serviço escolhido não é a API da OpenAI".into())),
    }
}
