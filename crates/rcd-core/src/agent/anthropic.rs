//! `Backend::Anthropic`: rounds of the Messages API, and its stream, which the Claude Code CLI
//! repeats. The conversation is `Agent::messages`, already in this API's format.

use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use futures_util::future::BoxFuture;
use futures_util::StreamExt as _;
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use super::dispatch::ToolCall;
use super::round::{Round, SseParser};
use super::{system_prompt, tool_result, Agent, AgentEvent, Backend, Usage};
use crate::tools::Outcome;

const MAX_TOKENS: u32 = 32_000;
/// Straight to the API, where every character is paid for and then re-read from cache on every
/// later request: about 12,000 tokens, close to Claude Code's own limits. The system prompt
/// (`system_prompt`) states this number.
pub(super) const MAX_RESULT_CHARS: usize = 50_000;
/// Retries of an API request refused for load (429, 5xx, 529) before anything streamed.
const MAX_RETRIES: u32 = 3;
/// Screenshots kept whole in the history sent to the API; older ones become a note.
const KEEP_SCREENSHOTS: usize = 3;
/// Older screenshots go this many at a time. Each removal changes the history before the cache
/// point, so the rest is cached anew once; in batches that happens once every few screenshots
/// instead of on every one (as in Anthropic's computer-use demo, `loop.py`, MIT).
const PRUNE_BATCH: usize = 5;
pub(super) const PRUNED_SCREENSHOT: &str =
    "[Older image removed to save tokens. Take a new screenshot or read the file again if you need to see it.]";

/// Models from before adaptive thinking: the API answers 400 to `thinking: adaptive` and, but
/// for Opus 4.5, to `output_config.effort`.
const PRE_ADAPTIVE: [&str; 7] = [
    "claude-3",
    "claude-haiku-4",
    "claude-sonnet-4-2",
    "claude-sonnet-4-5",
    "claude-opus-4-2",
    "claude-opus-4-1",
    "claude-opus-4-5",
];

pub(super) fn adaptive_thinking(model: &str) -> bool {
    !PRE_ADAPTIVE.iter().any(|p| model.starts_with(p))
}

pub(super) fn effort_supported(model: &str) -> bool {
    adaptive_thinking(model) || model.starts_with("claude-opus-4-5")
}

pub(super) struct Messages<'a>(pub &'a mut Agent);

impl Round for Messages<'_> {
    fn request<'a>(&'a mut self, events: &'a UnboundedSender<AgentEvent>) -> BoxFuture<'a, Result<Vec<ToolCall>>> {
        Box::pin(async move {
            self.0.prune_old_screenshots();
            let (content, stop_reason) = self.0.request(events).await?;
            let calls: Vec<ToolCall> = content
                .iter()
                .filter(|b| b["type"] == "tool_use" && stop_reason == "tool_use")
                .map(|b| ToolCall {
                    id: b["id"].as_str().unwrap_or_default().to_string(),
                    name: b["name"].as_str().unwrap_or_default().to_string(),
                    input: b["input"].clone(),
                })
                .collect();
            if !content.is_empty() {
                self.0.messages_mut().push(json!({ "role": "assistant", "content": content }));
            }
            Ok(calls)
        })
    }

    fn record(&mut self, id: &str, outcome: Outcome) {
        self.0.push_user_blocks(vec![tool_result(id, &outcome)]);
    }
}

impl Agent {
    /// API only: all but the newest `KEEP_SCREENSHOTS` screenshots become a short note, in
    /// batches of `PRUNE_BATCH` (so the cached prefix changes rarely). The CLI manages its own
    /// context.
    pub(super) fn prune_old_screenshots(&mut self) {
        if self.config.backend != Backend::Anthropic {
            return;
        }
        // (message, tool result, part) of every image, oldest first.
        let mut images = Vec::new();
        for (m, message) in self.messages.iter().enumerate().filter(|(_, m)| m["role"] == "user") {
            for (r, result) in message["content"].as_array().into_iter().flatten().enumerate() {
                for (p, part) in result["content"].as_array().into_iter().flatten().enumerate() {
                    if result["type"] == "tool_result" && part["type"] == "image" {
                        images.push((m, r, p));
                    }
                }
            }
        }
        let excess = images.len().saturating_sub(KEEP_SCREENSHOTS);
        for &(m, r, p) in &images[..excess - excess % PRUNE_BATCH] {
            self.messages_mut()[m]["content"][r]["content"][p] = json!({ "type": "text", "text": PRUNED_SCREENSHOT });
        }
    }

    pub(super) fn request_body(&self) -> Value {
        let mut body = json!({
            "model": self.config.model,
            "max_tokens": MAX_TOKENS,
            "stream": true,
            "system": system_prompt("Claude", &self.host),
            "tools": self.tools,
        });
        body["messages"] = replayable(self.messages()).into();
        let model = self.config.model.as_str();
        if let Some(effort) = self.config.effort.as_ref().filter(|_| effort_supported(model)) {
            body["output_config"] = json!({ "effort": effort });
        }
        // Automatic caching: everything up to the newest block is cached, and the next request
        // (same system, tools and history, plus more) reads it at 10% of the price.
        body["cache_control"] = json!({ "type": "ephemeral" });
        // Claude 5 models think by default but hide it; ask for the summary the thread shows
        // (billed the same). Older Opus and Sonnet 4.x think only when asked.
        if adaptive_thinking(model) {
            body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
        }
        body
    }

    fn send(&self, base_url: &str, key: &str) -> reqwest::RequestBuilder {
        let url = format!("{}/v1/messages", base_url.trim_end_matches('/'));
        self.client
            .post(&url)
            .header("anthropic-version", "2023-06-01")
            .json(&self.request_body())
            .header("x-api-key", key)
    }

    /// One streamed request; returns the assistant content blocks and the stop reason.
    async fn request(&self, events: &UnboundedSender<AgentEvent>) -> Result<(Vec<Value>, String)> {
        let Some((base_url, key)) = self.config.api() else {
            bail!("falta a chave da API da Anthropic: informe-a na tela inicial (Claude → API da Anthropic)");
        };
        let service = self.config.backend.service();
        let mut attempt = 0;
        let resp = loop {
            let sent = self.send(base_url, key).send().await;
            let resp = sent.map_err(|e| anyhow!("falha ao chamar {service}: {e}"))?;
            let status = resp.status();
            if status.is_success() {
                break resp;
            }
            // Overloaded or rate limited: the API asks to come back shortly.
            if matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504 | 529) && attempt < MAX_RETRIES {
                let wait = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
                    .map(Duration::from_secs)
                    .unwrap_or(Duration::from_secs(2 << attempt))
                    .min(Duration::from_secs(30));
                attempt += 1;
                tokio::time::sleep(wait).await;
                continue;
            }
            let text = resp.text().await.unwrap_or_default();
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(String::from))
                .unwrap_or(text);
            if status.as_u16() == 401 {
                bail!("a API da Anthropic recusou a chave (401): {message}");
            }
            bail!("{service} respondeu {status}: {message}");
        };

        let done = |turn: StreamedTurn| {
            if turn.usage != Usage::default() {
                let _ = events.send(AgentEvent::Usage(turn.usage));
            }
            turn.finish()
        };
        let mut turn = StreamedTurn::default();
        let mut parser = SseParser::default();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| anyhow!("a resposta de {service} foi interrompida: {e}"))?;
            for (event, data) in parser.push(&chunk) {
                if turn.apply(&event, &data, events)? {
                    return Ok(done(turn));
                }
            }
        }
        if turn.stop_reason.is_some() {
            return Ok(done(turn));
        }
        bail!("a resposta de {service} terminou antes do fim da mensagem")
    }
}

/// Thinking is only replayable with its signature.
fn is_replayable(block: &Value) -> bool {
    block["type"] != "thinking" || block["signature"].as_str().is_some_and(|s| !s.is_empty())
}

/// The conversation as the API takes it. Every request goes through here, so thinking from another
/// service, which has no signature, stays in the saved conversation and never gets to the API.
fn replayable(messages: &[Value]) -> Vec<Value> {
    let mut replayable = messages.to_vec();
    replayable.retain_mut(|message| {
        let Some(blocks) = message["content"].as_array_mut() else {
            return true;
        };
        blocks.retain(is_replayable);
        // The API refuses a message without content, and joins two of the same role.
        !blocks.is_empty()
    });
    replayable
}

/// Accumulates one streamed assistant message.
#[derive(Default)]
pub(super) struct StreamedTurn {
    blocks: Vec<Option<Value>>,
    partial_json: Vec<String>,
    stop_reason: Option<String>,
    pub usage: Usage,
}

impl StreamedTurn {
    /// Returns true at `message_stop`.
    fn apply(&mut self, event: &str, data: &str, events: &UnboundedSender<AgentEvent>) -> Result<bool> {
        if data.is_empty() {
            return Ok(false);
        }
        let mut v: Value = serde_json::from_str(data).map_err(|e| anyhow!("evento SSE inválido ({event}): {e}"))?;
        if !v["type"].is_string() {
            v["type"] = json!(event);
        }
        self.apply_value(&v, events)
    }

    /// One already-parsed stream event (the CLI's `stream_event`s carry them as JSON).
    pub fn apply_value(&mut self, v: &Value, events: &UnboundedSender<AgentEvent>) -> Result<bool> {
        let kind = v["type"].as_str().unwrap_or_default();
        match kind {
            "content_block_start" => {
                let index = v["index"].as_u64().unwrap_or(0) as usize;
                if self.blocks.len() <= index {
                    self.blocks.resize(index + 1, None);
                    self.partial_json.resize(index + 1, String::new());
                }
                let block = v["content_block"].clone();
                if block["type"] == "thinking" {
                    let _ = events.send(AgentEvent::ThinkingStarted);
                    if let Some(initial) = block["thinking"].as_str().filter(|s| !s.is_empty()) {
                        let _ = events.send(AgentEvent::ThinkingDelta(initial.to_string()));
                    }
                }
                self.blocks[index] = Some(block);
            }
            "content_block_delta" => {
                let index = v["index"].as_u64().unwrap_or(0) as usize;
                let delta = &v["delta"];
                let Some(Some(block)) = self.blocks.get_mut(index) else {
                    return Ok(false);
                };
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        let text = delta["text"].as_str().unwrap_or_default();
                        append(block, "text", text);
                        let _ = events.send(AgentEvent::TextDelta(text.to_string()));
                    }
                    Some("input_json_delta") => self.partial_json[index].push_str(delta["partial_json"].as_str().unwrap_or_default()),
                    Some("thinking_delta") => {
                        let text = delta["thinking"].as_str().unwrap_or_default();
                        append(block, "thinking", text);
                        if !text.is_empty() {
                            let _ = events.send(AgentEvent::ThinkingDelta(text.to_string()));
                        }
                    }
                    Some("signature_delta") => block["signature"] = delta["signature"].clone(),
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = v["index"].as_u64().unwrap_or(0) as usize;
                if let Some(Some(block)) = self.blocks.get_mut(index) {
                    if block["type"] == "thinking" {
                        let _ = events.send(AgentEvent::ThinkingFinished);
                    } else if block["type"] == "tool_use" {
                        let raw = self.partial_json[index].trim();
                        if !raw.is_empty() {
                            block["input"] = serde_json::from_str(raw).map_err(|e| anyhow!("entrada de ferramenta inválida: {e}"))?;
                        } else if !block["input"].is_object() {
                            block["input"] = json!({});
                        }
                    }
                }
            }
            "message_start" => self.usage.merge(&v["message"]["usage"]),
            "message_delta" => {
                if let Some(reason) = v["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_string());
                }
                self.usage.merge(&v["usage"]);
            }
            "message_stop" => return Ok(true),
            "error" => bail!("{}", v["error"]["message"].as_str().unwrap_or("erro no stream")),
            _ => {} // ping
        }
        Ok(false)
    }

    pub fn finish(self) -> (Vec<Value>, String) {
        let content = self
            .blocks
            .into_iter()
            .flatten()
            .filter(|b| match b["type"].as_str() {
                Some("text") => !b["text"].as_str().unwrap_or_default().is_empty(),
                Some("thinking") => is_replayable(b),
                // Encrypted thinking: the API wants it back untouched, like signed thinking.
                Some("redacted_thinking") => true,
                Some("tool_use") => true,
                _ => false,
            })
            .collect();
        (content, self.stop_reason.unwrap_or_else(|| "end_turn".into()))
    }
}

fn append(block: &mut Value, field: &str, text: &str) {
    match &mut block[field] {
        Value::String(current) => current.push_str(text),
        other => *other = Value::String(text.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentConfig, Target, DEFAULT_MODEL};
    use crate::protocol::HostInfo;

    #[test]
    fn usage_comes_from_message_start_and_delta() {
        let mut turn = StreamedTurn::default();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let start = r#"{"type":"message_start","message":{"usage":{"input_tokens":12,"cache_read_input_tokens":3000,"cache_creation_input_tokens":200,"output_tokens":1}}}"#;
        let delta = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":345}}"#;
        turn.apply("message_start", start, &tx).unwrap();
        turn.apply("message_delta", delta, &tx).unwrap();
        let expected = Usage {
            input: 12,
            cache_read: 3000,
            cache_write: 200,
            output: 345,
            ..Usage::default()
        };
        assert_eq!(turn.usage, expected);
        assert_eq!(turn.usage.total_input(), 3212);
    }

    #[test]
    fn api_options_follow_what_each_model_accepts() {
        for model in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5", "claude-opus-4-7"] {
            assert!(adaptive_thinking(model) && effort_supported(model), "{model}");
        }
        assert!(!adaptive_thinking("claude-haiku-4-5-20251001") && !effort_supported("claude-haiku-4-5-20251001"));
        assert!(!adaptive_thinking("claude-opus-4-5-20251101") && effort_supported("claude-opus-4-5-20251101"));
    }

    #[test]
    fn thinking_of_another_service_does_not_get_to_the_api() {
        let host = HostInfo {
            id: "123456789".into(),
            name: "pc".into(),
            os: "Windows".into(),
            root: "C:\\".into(),
            shell: "powershell".into(),
            screen: false,
        };
        let config = AgentConfig {
            backend: Backend::Anthropic,
            target: Target::Http {
                base_url: String::new(),
                api_key: None,
            },
            model: DEFAULT_MODEL.into(),
            effort: None,
        };
        let mut agent = Agent::new(config, &host);
        let user = json!({ "role": "user", "content": [{ "type": "text", "text": "oi" }] });
        let foreign = json!({ "type": "thinking", "thinking": "de outro serviço" });
        let blank = json!({ "type": "thinking", "thinking": "", "signature": "" });
        let signed = json!({ "type": "thinking", "thinking": "do Claude", "signature": "s" });
        let hidden = json!({ "type": "redacted_thinking", "data": "x" });
        let text = json!({ "type": "text", "text": "Olá." });
        let saved = vec![
            user.clone(),
            json!({ "role": "assistant", "content": [foreign, text, blank, signed, hidden] }),
            user.clone(),
            json!({ "role": "assistant", "content": [foreign] }),
        ];
        agent.restore(saved.clone());
        let sent = json!([user, { "role": "assistant", "content": [text, signed, hidden] }, user]);
        assert_eq!(agent.request_body()["messages"], sent);
        assert_eq!(agent.messages(), saved, "the conversation keeps it");
    }

    #[test]
    fn deltas_reuse_the_block_buffer() {
        for field in ["text", "thinking"] {
            let mut block = json!({});
            append(&mut block, field, "início");
            let mut value = block[field].as_str().unwrap().to_string();
            let delta = "á🦀\n";
            value.reserve(delta.len() * 5000);
            let address = value.as_ptr();
            block[field] = Value::String(value);
            for _ in 0..5000 {
                append(&mut block, field, delta);
            }
            let result = block[field].as_str().unwrap();
            assert_eq!(result.as_ptr(), address);
            assert_eq!(result, format!("início{}", delta.repeat(5000)));
        }
    }

    #[test]
    fn streamed_turn_emits_thinking_deltas() {
        let mut turn = StreamedTurn::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let events = [
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Analisando "}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"o arquivo."}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig123"}}"#,
            ),
            ("content_block_stop", r#"{"type":"content_block_stop","index":0}"#),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Feito."}}"#,
            ),
            ("content_block_stop", r#"{"type":"content_block_stop","index":1}"#),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ];
        for (ev, data) in events {
            turn.apply(ev, data, &tx).unwrap();
        }
        let mut got = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            got.push(ev);
        }
        assert_eq!(
            got,
            vec![
                AgentEvent::ThinkingStarted,
                AgentEvent::ThinkingDelta("Analisando ".into()),
                AgentEvent::ThinkingDelta("o arquivo.".into()),
                AgentEvent::ThinkingFinished,
                AgentEvent::TextDelta("Feito.".into()),
            ]
        );
        let (blocks, _) = turn.finish();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["thinking"], "Analisando o arquivo.");
        assert_eq!(blocks[0]["signature"], "sig123");
    }
}
