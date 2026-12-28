//! The conversation in the API's own items, and its rounds.

use std::collections::HashSet;
use std::io::Cursor;

use anyhow::{anyhow, bail, Result};
use base64::Engine as _;
use futures_util::future::BoxFuture;
use image::ImageFormat;
use reqwest::Response;
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use super::client::Refusal;
use super::stream::Answer;
use super::{models, Client};
use crate::agent::anthropic::MAX_RESULT_CHARS;
use crate::agent::dispatch::ToolCall;
use crate::agent::round::{self, Round};
use crate::agent::{system_prompt, tool_definitions, AgentEvent, ToolRunner};
use crate::protocol::{HostInfo, Image};
use crate::tools::Outcome;

const ASSISTANT: &str = "an AI assistant";
pub(super) const INTERRUPTED: &str = "Interrupted by the user with no result. The action may have taken effect: check before repeating it.";
/// Starts the result of a call that failed: the API has no field for it.
pub(super) const FAILED: &str = "The tool call failed.\n";

/// A conversation about one remote host.
///
/// Its items are only ever added to. The API leaves out the reasoning that follows a change in
/// earlier items, and its cache starts over there, so old screenshots stay (unlike `anthropic`).
pub struct Conversation {
    client: Client,
    host: HostInfo,
    model: String,
    effort: Option<String>,
    items: Vec<Value>,
    /// Cleared if the account may not have reasoning summaries.
    summaries: bool,
}

impl Conversation {
    /// `effort`: one of the model's (`models::known`), or `None` for its default.
    pub fn new(client: Client, host: &HostInfo, model: String, effort: Option<String>) -> Self {
        Self {
            client,
            host: host.clone(),
            model,
            effort,
            items: Vec::new(),
            summaries: true,
        }
    }

    /// Between turns.
    pub fn set_model(&mut self, model: String, effort: Option<String>) {
        self.model = model;
        self.effort = effort;
    }

    /// The conversation so far, to be saved. Its reasoning items are encrypted for the account
    /// that got them: opaque, not to be shown, changed or sent anywhere else.
    pub fn items(&self) -> &[Value] {
        &self.items
    }

    /// Continues a saved conversation.
    pub fn restore(&mut self, items: Vec<Value>) {
        self.items = items;
    }

    /// One user prompt, through every tool round. Cancelling (dropping the future) and errors
    /// leave a conversation that the next prompt continues.
    pub async fn run_turn(
        &mut self,
        prompt: &str,
        images: &[Image],
        runner: &dyn ToolRunner,
        events: &UnboundedSender<AgentEvent>,
    ) -> Result<()> {
        models::check(&self.model, self.effort.as_deref())?;
        // A runner can only withdraw the screen.
        self.host.screen &= !runner.screen_revoked();
        self.answer_interrupted_calls();
        self.items.push(user_message(prompt, images));
        round::run(self, MAX_RESULT_CHARS, runner, events).await
    }

    /// The API refuses a conversation with a call that has no result.
    fn answer_interrupted_calls(&mut self) {
        let ids = |kind: &'static str| {
            let items = self.items.iter().filter(move |item| item["type"] == kind);
            items.filter_map(|item| item["call_id"].as_str())
        };
        let answered: HashSet<&str> = ids("function_call_output").collect();
        let results: Vec<Value> = ids("function_call")
            .filter(|id| !answered.contains(id))
            .map(|id| call_output(id, json!(INTERRUPTED)))
            .collect();
        self.items.extend(results);
    }

    fn body(&self) -> Value {
        let mut reasoning = json!({});
        if self.summaries {
            reasoning["summary"] = json!("auto");
        }
        if let Some(effort) = &self.effort {
            reasoning["effort"] = json!(effort);
        }
        json!({
            "model": self.model,
            "instructions": system_prompt(ASSISTANT, &self.host),
            "input": self.items,
            "tools": functions(self.host.screen),
            // One at a time, so a cancelled turn has at most one action in doubt.
            "parallel_tool_calls": false,
            "reasoning": reasoning,
            "include": ["reasoning.encrypted_content"],
            "stream": true,
            "store": false,
        })
    }

    async fn send(&mut self) -> Result<Response> {
        loop {
            let body = self.body();
            let sent = self.client.send(self.client.url("/v1/responses")?, Some(&body)).await;
            let error = match sent {
                Ok(response) => return Ok(response),
                Err(error) => error,
            };
            // Some accounts must be verified before they get summaries; the rest works without.
            let refused = error.downcast_ref::<Refusal>().is_some_and(|r| r.is_about("reasoning.summary"));
            if !refused || !self.summaries {
                return Err(error);
            }
            self.summaries = false;
        }
    }

    /// The answer as it is to be kept, and its calls: each ID once, never one already in the
    /// conversation.
    fn take_calls(&self, answer: Vec<Value>) -> Result<(Vec<Value>, Vec<ToolCall>)> {
        let mut items: Vec<Value> = Vec::with_capacity(answer.len());
        let mut calls = Vec::new();
        for item in answer {
            if item["type"] == "function_call" {
                let text = |key: &str| item[key].as_str().unwrap_or_default();
                let (id, name) = (text("call_id"), text("name"));
                let finished = item["status"].as_str().is_none_or(|status| status == "completed");
                if id.is_empty() || name.is_empty() || !finished {
                    bail!("a API da OpenAI enviou uma chamada de ferramenta incompleta");
                }
                let same_id = |other: &&Value| other["type"] == "function_call" && other["call_id"] == id;
                if let Some(first) = items.iter().find(same_id) {
                    if first["name"] == item["name"] && first["arguments"] == item["arguments"] {
                        continue;
                    }
                    bail!("a API da OpenAI usou o mesmo ID em duas chamadas de ferramenta diferentes");
                }
                if self.items.iter().any(|other| same_id(&other)) {
                    bail!("a API da OpenAI repetiu uma chamada de ferramenta que já tem resultado");
                }
                calls.push(ToolCall {
                    id: id.to_string(),
                    name: name.to_string(),
                    input: arguments(text("arguments")),
                });
            }
            items.push(item);
        }
        Ok((items, calls))
    }
}

impl Round for Conversation {
    fn request<'a>(&'a mut self, events: &'a UnboundedSender<AgentEvent>) -> BoxFuture<'a, Result<Vec<ToolCall>>> {
        Box::pin(async move {
            let response = self.send().await?;
            let answer = Answer::default().read(response, events).await;
            let answer = answer.map_err(|e| anyhow!(self.client.redact(&format!("{e:#}"))))?;
            let (items, calls) = self.take_calls(answer)?;
            self.items.extend(items);
            Ok(calls)
        })
    }

    fn record(&mut self, id: &str, outcome: Outcome) {
        let text = if outcome.ok {
            outcome.output
        } else {
            format!("{FAILED}{}", outcome.output)
        };
        let output = match &outcome.image {
            Some(image) => json!([{ "type": "input_text", "text": text }, input_image(image)]),
            None => json!(text),
        };
        self.items.push(call_output(id, output));
    }
}

/// What is not JSON goes on as text, which the executor refuses: the model reads why and can
/// try again.
pub(super) fn arguments(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(raw).unwrap_or_else(|_| json!(raw))
}

fn functions(screen: bool) -> Vec<Value> {
    let catalog = tool_definitions(screen);
    let tools = catalog.as_array().into_iter().flatten();
    tools
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool["name"],
                "description": tool["description"],
                "parameters": tool["input_schema"],
                // The strict mode takes no optional properties or open objects, and unless told
                // so the API converts the schemas that it can.
                "strict": false,
            })
        })
        .collect()
}

/// The images first, then the text, as in the other services.
fn user_message(prompt: &str, images: &[Image]) -> Value {
    let mut content: Vec<Value> = images.iter().map(input_image).collect();
    if !prompt.trim().is_empty() || content.is_empty() {
        content.push(json!({ "type": "input_text", "text": prompt }));
    }
    json!({ "type": "message", "role": "user", "content": content })
}

/// Something the app tells the model, not the user's words.
pub(in crate::agent) fn note(text: &str) -> Value {
    json!({ "type": "message", "role": "developer", "content": [{ "type": "input_text", "text": text }] })
}

fn call_output(id: &str, output: Value) -> Value {
    json!({ "type": "function_call_output", "call_id": id, "output": output })
}

fn input_image(image: &Image) -> Value {
    let still = (image.media_type == "image/gif").then(|| first_frame(image)).flatten();
    let Image { media_type, data } = still.as_ref().unwrap_or(image);
    json!({ "type": "input_image", "image_url": format!("data:{media_type};base64,{data}"), "detail": "auto" })
}

/// The API refuses animated GIFs, and one kept in the conversation would fail every request
/// from then on.
fn first_frame(gif: &Image) -> Option<Image> {
    let frame = image::load_from_memory_with_format(&gif.bytes()?, ImageFormat::Gif).ok()?;
    let mut png = Cursor::new(Vec::new());
    frame.write_to(&mut png, ImageFormat::Png).ok()?;
    Some(Image {
        media_type: "image/png".into(),
        data: base64::engine::general_purpose::STANDARD.encode(png.into_inner()),
    })
}
