//! `Backend::OpenAi`: the OpenAI Responses API with the user's key. Until `Agent` runs it,
//! `AgentConfig` blocks this service.
//!
//! The conversation stays on this machine, in the API's own items (`Conversation::items`), and
//! goes whole with every request: nothing is stored there for the next one to refer to.

mod client;
pub mod models;
mod round;
mod stream;

pub use client::{Client, API_URL};
pub use round::Conversation;
