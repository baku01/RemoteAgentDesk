//! The conversation in the API's own items, and its rounds.

use std::collections::HashSet;
use std::io::Cursor;
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use base64::Engine as _;
use futures_util::future::BoxFuture;
use image::ImageFormat;
use reqwest::Response;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use super::client::Refusal;
use super::stream::Answer;
use super::{models, Client};
use crate::agent::anthropic::{MAX_RESULT_CHARS, PRUNED_SCREENSHOT};
use crate::agent::dispatch::ToolCall;
use crate::agent::round::{self, Round};
use crate::agent::{system_prompt, tool_definitions, AgentEvent, ToolRunner};
use crate::protocol::{HostInfo, Image};
use crate::tools::Outcome;

const ASSISTANT: &str = "an AI assistant";
pub(super) const INTERRUPTED: &str = "Interrupted by the user with no result. The action may have taken effect: check before repeating it.";
/// Starts the result of a call that failed: the API has no field for it.
pub(super) const FAILED: &str = "The tool call failed.\n";

/// Images from tools go again with every request. Past one of these limits, the older ones
/// become a note, down to what is kept. The two are far apart so that this is rare: the API
/// drops the reasoning that follows a change, and its cache starts over there.
const MAX_IMAGES: usize = 100;
const MAX_IMAGE_BYTES: usize = 24 * 1024 * 1024;
const KEPT_IMAGES: usize = 25;
const KEPT_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// A conversation about one remote host.
///
/// Its items are only added to, but for old images (see `MAX_IMAGES`) and for reasoning that the
/// API cannot use.
pub struct Conversation {
    client: Client,
    host: HostInfo,
    model: String,
    effort: Option<String>,
    /// Shared with whoever saves them, between turns.
    items: Arc<Vec<Value>>,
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
            items: Arc::default(),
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

    /// The same, to keep without a copy. Let go of them before the next turn.
    pub fn shared_items(&self) -> Arc<Vec<Value>> {
        self.items.clone()
    }

    fn items_mut(&mut self) -> &mut Vec<Value> {
        Arc::make_mut(&mut self.items)
    }

    /// Continues a saved conversation.
    pub fn restore(&mut self, items: impl Into<Arc<Vec<Value>>>) {
        self.items = items.into();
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
        self.close_last_turn();
        self.items_mut().push(user_message(prompt, images));
        round::run(self, MAX_RESULT_CHARS, runner, events).await
    }

    /// The API refuses a conversation with a call that has no result, or with reasoning that led
    /// to nothing.
    fn close_last_turn(&mut self) {
        let last = self.items.iter().rposition(|item| item["type"] != "reasoning");
        self.items_mut().truncate(last.map_or(0, |last| last + 1));
        let ids = |kind: &'static str| {
            let items = self.items.iter().filter(move |item| item["type"] == kind);
            items.filter_map(|item| item["call_id"].as_str())
        };
        let answered: HashSet<&str> = ids("function_call_output").collect();
        let results: Vec<Value> = ids("function_call")
            .filter(|id| !answered.contains(id))
            .map(|id| call_output(id, json!(INTERRUPTED)))
            .collect();
        self.items_mut().extend(results);
    }

    fn drop_old_images(&mut self) {
        // (item, part, size) of every image, oldest first.
        let mut images = Vec::new();
        let items = self.items.iter().enumerate();
        for (i, item) in items.filter(|(_, item)| item["type"] == "function_call_output") {
            for (p, part) in item["output"].as_array().into_iter().flatten().enumerate() {
                if let Some(url) = part["image_url"].as_str() {
                    images.push((i, p, url.len()));
                }
            }
        }
        let size: usize = images.iter().map(|(_, _, size)| size).sum();
        if images.len() <= MAX_IMAGES && size <= MAX_IMAGE_BYTES {
            return;
        }
        let mut kept = 0;
        for (newer, (i, p, size)) in images.into_iter().rev().enumerate() {
            kept += size;
            // The newest stays, whatever its size.
            if newer >= KEPT_IMAGES || (newer > 0 && kept > KEPT_IMAGE_BYTES) {
                self.items_mut()[i]["output"][p] = json!({ "type": "input_text", "text": PRUNED_SCREENSHOT });
            }
        }
    }

    /// Makes the reasoning so far, which the API said it cannot read, stay here. What the user
    /// saw of it is still in the conversation. Whether there was any.
    fn withhold_reasoning(&mut self) -> bool {
        if !self.items.iter().any(|item| item["encrypted_content"].is_string()) {
            return false;
        }
        for item in self.items_mut().iter_mut().filter_map(Value::as_object_mut) {
            item.remove("encrypted_content");
            // By their IDs, the API would ask for the reasoning that came with them.
            item.remove("id");
        }
        true
    }

    fn body(&self) -> Body<'_> {
        let mut reasoning = json!({});
        if self.summaries {
            reasoning["summary"] = json!("auto");
        }
        if let Some(effort) = &self.effort {
            reasoning["effort"] = json!(effort);
        }
        // See `withhold_reasoning`.
        let is_sent = |item: &&Value| item["type"] != "reasoning" || item["encrypted_content"].is_string();
        let options = json!({
            "model": self.model,
            "instructions": system_prompt(ASSISTANT, &self.host),
            "tools": functions(self.host.screen),
            // One at a time, so a cancelled turn has at most one action in doubt.
            "parallel_tool_calls": false,
            "reasoning": reasoning,
            "include": ["reasoning.encrypted_content"],
            "stream": true,
            "store": false,
        });
        Body {
            options,
            input: self.items.iter().filter(is_sent).collect(),
        }
    }

    /// Sends the conversation. Refused before anything was generated, it goes again without what
    /// the API did not take, once for each reason.
    async fn send(&mut self) -> Result<Response> {
        loop {
            let body = self.body();
            let sent = self.client.send(self.client.url("/v1/responses")?, Some(&body)).await;
            drop(body);
            let error = match sent {
                Ok(response) => return Ok(response),
                Err(error) => error,
            };
            let refusal = error.downcast_ref::<Refusal>();
            if self.summaries && refusal.is_some_and(|r| r.is_about("reasoning.summary")) {
                // Some accounts must be verified before they get summaries; the rest works without.
                self.summaries = false;
            } else if !(refusal.is_some_and(Refusal::is_unreadable_reasoning) && self.withhold_reasoning()) {
                return Err(error);
            }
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
            self.drop_old_images();
            let response = self.send().await?;
            let answer = Answer::default().read(response, events).await;
            let answer = answer.map_err(|e| anyhow!(self.client.redact(&format!("{e:#}"))))?;
            let (items, calls) = self.take_calls(answer)?;
            self.items_mut().extend(items);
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
        self.items_mut().push(call_output(id, output));
    }
}

/// A request, with the conversation by reference: its images can be many megabytes.
#[derive(Serialize)]
struct Body<'a> {
    #[serde(flatten)]
    options: Value,
    input: Vec<&'a Value>,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn conversation(items: Vec<Value>) -> Conversation {
        let host = HostInfo {
            id: "123456789".into(),
            name: "pc".into(),
            os: "Windows".into(),
            root: "C:\\".into(),
            shell: "powershell".into(),
            screen: true,
        };
        let client = Client::at("http://127.0.0.1:1", "key").unwrap();
        let mut conversation = Conversation::new(client, &host, models::DEFAULT_MODEL.into(), None);
        conversation.restore(items);
        conversation
    }

    fn capture(n: usize, size: usize) -> Value {
        let image = Image {
            media_type: "image/png".into(),
            data: "A".repeat(size),
        };
        let output = json!([{ "type": "input_text", "text": "screen" }, input_image(&image)]);
        call_output(&n.to_string(), output)
    }

    /// Which captures still have their image.
    fn whole(conversation: &Conversation) -> Vec<&str> {
        let items = conversation.items().iter();
        let whole = items.filter(|item| item["output"][1]["type"] == "input_image");
        whole.map(|item| item["call_id"].as_str().unwrap()).collect()
    }

    #[test]
    fn old_images_go_in_rare_batches_by_number_or_by_size() {
        let attached = Image {
            media_type: "image/png".into(),
            data: "B".repeat(KEPT_IMAGE_BYTES),
        };
        let start = || vec![user_message("veja", std::slice::from_ref(&attached))];

        let mut many = conversation([start(), (0..MAX_IMAGES).map(|n| capture(n, 4)).collect()].concat());
        let before = many.items().to_vec();
        many.drop_old_images();
        assert_eq!(many.items(), before, "up to the limit nothing changes");
        many.items_mut().push(capture(MAX_IMAGES, 4));
        many.drop_old_images();
        assert_eq!(whole(&many).len(), KEPT_IMAGES);
        assert_eq!(whole(&many).last(), Some(&"100"));
        assert_eq!(many.items()[0], before[0], "what the user attached stays");
        assert_eq!(many.items()[1]["output"][0], before[1]["output"][0]);
        assert_eq!(many.items()[1]["output"][1]["text"], PRUNED_SCREENSHOT);
        // The next batch is far away.
        let after = many.items().to_vec();
        many.drop_old_images();
        assert_eq!(many.items(), after);

        let large = KEPT_IMAGE_BYTES / 2 - 1000;
        let mut heavy = conversation((0..7).map(|n| capture(n, large)).collect());
        heavy.drop_old_images();
        assert_eq!(whole(&heavy), ["5", "6"]);
        let mut one = conversation(vec![capture(0, 4), capture(1, MAX_IMAGE_BYTES)]);
        one.drop_old_images();
        assert_eq!(whole(&one), ["1"], "the newest is what the model is looking at");
    }
}
