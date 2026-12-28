//! One streamed answer. Its text and reasoning summary are shown as they come; its items count
//! only once `response.completed` confirms the whole of it.

use std::collections::BTreeMap;

use anyhow::{bail, Context as _, Result};
use futures_util::StreamExt as _;
use reqwest::Response;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::agent::round::SseParser;
use crate::agent::{AgentEvent, Usage};

#[derive(Default)]
pub(super) struct Answer {
    /// Finished items, by their place in the answer.
    done: BTreeMap<u64, Value>,
    /// The reasoning item whose summary is being shown.
    thinking: Option<String>,
}

impl Answer {
    /// The items of a complete answer. Anything else, a stream cut short included, is an error.
    pub async fn read(mut self, response: Response, events: &UnboundedSender<AgentEvent>) -> Result<Vec<Value>> {
        let items = self.follow(response, events).await;
        self.finish_thinking(events);
        items
    }

    async fn follow(&mut self, response: Response, events: &UnboundedSender<AgentEvent>) -> Result<Vec<Value>> {
        let mut parser = SseParser::default();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(reqwest::Error::without_url);
            let chunk = chunk.context("a resposta da API da OpenAI foi interrompida")?;
            for (_, data) in parser.push(&chunk) {
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                let event: Value = serde_json::from_str(&data).context("a API da OpenAI enviou um evento inválido")?;
                if let Some(items) = self.apply(&event, events)? {
                    return Ok(items);
                }
            }
        }
        bail!("a resposta da API da OpenAI terminou antes do fim")
    }

    /// Returns the items at `response.completed`.
    fn apply(&mut self, event: &Value, events: &UnboundedSender<AgentEvent>) -> Result<Option<Vec<Value>>> {
        let text = |key: &str| event[key].as_str().unwrap_or_default().to_string();
        let response = &event["response"];
        match event["type"].as_str().unwrap_or_default() {
            // A refusal is the model's answer too.
            "response.output_text.delta" | "response.refusal.delta" => {
                let _ = events.send(AgentEvent::TextDelta(text("delta")));
            }
            "response.reasoning_summary_part.added" => {
                if !self.think(text("item_id"), events) {
                    let _ = events.send(AgentEvent::ThinkingDelta("\n\n".into()));
                }
            }
            "response.reasoning_summary_text.delta" => {
                self.think(text("item_id"), events);
                let _ = events.send(AgentEvent::ThinkingDelta(text("delta")));
            }
            "response.output_item.done" => {
                let item = &event["item"];
                if item["type"] == "reasoning" {
                    self.finish_thinking(events);
                }
                self.done.insert(event["output_index"].as_u64().unwrap_or_default(), item.clone());
            }
            "response.completed" => {
                report_usage(response, events);
                return self.completed(response).map(Some);
            }
            "response.incomplete" => {
                report_usage(response, events);
                match response["incomplete_details"]["reason"].as_str().unwrap_or_default() {
                    "max_output_tokens" => bail!("a resposta passou do limite de tokens do modelo e ficou incompleta"),
                    "content_filter" => bail!("o filtro de conteúdo da OpenAI interrompeu a resposta"),
                    reason => bail!("a resposta da API da OpenAI ficou incompleta ({reason})"),
                }
            }
            "response.failed" => {
                report_usage(response, events);
                bail!("{}", failure(&response["error"]));
            }
            // Documented flat; the official clients also take it nested, as in a refusal.
            "error" => bail!("{}", failure(event.get("error").unwrap_or(event))),
            // Progress, or what `response.completed` repeats: function arguments among them.
            _ => {}
        }
        Ok(None)
    }

    fn completed(&mut self, response: &Value) -> Result<Vec<Value>> {
        if response["status"] != "completed" {
            bail!("a API da OpenAI encerrou a resposta sem concluí-la");
        }
        let done: Vec<Value> = std::mem::take(&mut self.done).into_values().collect();
        let listed = response["output"].as_array().map_or(&[][..], Vec::as_slice);
        if done.is_empty() {
            return Ok(listed.to_vec());
        }
        // Which of the two to run would be a guess.
        if !listed.is_empty() && calls(&done) != calls(listed) {
            bail!("a API da OpenAI enviou chamadas de ferramenta que não conferem");
        }
        // The documentation says to send these back, for their encrypted reasoning.
        Ok(done)
    }

    /// Shows this item's summary from now on; false if it already was.
    fn think(&mut self, item: String, events: &UnboundedSender<AgentEvent>) -> bool {
        if self.thinking.as_ref() == Some(&item) {
            return false;
        }
        self.finish_thinking(events);
        self.thinking = Some(item);
        let _ = events.send(AgentEvent::ThinkingStarted);
        true
    }

    fn finish_thinking(&mut self, events: &UnboundedSender<AgentEvent>) {
        if self.thinking.take().is_some() {
            let _ = events.send(AgentEvent::ThinkingFinished);
        }
    }
}

fn calls(items: &[Value]) -> Vec<[&Value; 3]> {
    items
        .iter()
        .filter(|item| item["type"] == "function_call")
        .map(|item| ["call_id", "name", "arguments"].map(|key| &item[key]))
        .collect()
}

fn failure(error: &Value) -> String {
    let message = error["message"].as_str().unwrap_or("sem explicação");
    match error["code"].as_str() {
        Some(code) => format!("a API da OpenAI interrompeu a resposta: {message} ({code})"),
        None => format!("a API da OpenAI interrompeu a resposta: {message}"),
    }
}

/// Incomplete answers are charged too. Without numbers nothing is sent: unknown is not zero.
fn report_usage(response: &Value, events: &UnboundedSender<AgentEvent>) {
    let usage = &response["usage"];
    let (Some(input), Some(output)) = (usage["input_tokens"].as_u64(), usage["output_tokens"].as_u64()) else {
        return;
    };
    let details = &usage["input_tokens_details"];
    let cache_read = details["cached_tokens"].as_u64().unwrap_or_default();
    let cache_write = details["cache_write_tokens"].as_u64().unwrap_or_default();
    let _ = events.send(AgentEvent::Usage(Usage {
        // The API counts both inside the input.
        input: input.saturating_sub(cache_read + cache_write),
        cache_read,
        cache_write,
        output,
        reasoning: usage["output_tokens_details"]["reasoning_tokens"].as_u64().unwrap_or_default(),
    }));
}
