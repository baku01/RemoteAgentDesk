//! What the model says during a turn. The app-server streams each item in deltas and then sends
//! it whole; here each part becomes an event once, and each item one block of the conversation.

use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::agent::{AgentEvent, Usage};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Thinking,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Streaming,
    /// Something else came after it: no more events.
    Closed,
    /// Whole, and in the conversation.
    Recorded,
}

struct Item {
    id: String,
    kind: Kind,
    /// What was shown so far.
    text: String,
    /// Of a summary: the part being streamed.
    part: u64,
    /// Before its text: a new paragraph, when it comes right after another text.
    gap: &'static str,
    state: State,
}

/// The output of one turn.
pub(super) struct Output<'a> {
    events: &'a UnboundedSender<AgentEvent>,
    items: Vec<Item>,
    /// The last thing shown was text.
    after_text: bool,
}

impl<'a> Output<'a> {
    pub fn new(events: &'a UnboundedSender<AgentEvent>) -> Self {
        Self {
            events,
            items: Vec::new(),
            after_text: false,
        }
    }

    fn emit(&self, event: AgentEvent) {
        let _ = self.events.send(event);
    }

    /// The item's place in `items`. A new one closes those before it.
    fn open(&mut self, id: &str, kind: Kind) -> usize {
        if let Some(index) = self.items.iter().position(|item| item.id == id) {
            return index;
        }
        self.close();
        if kind == Kind::Thinking {
            self.emit(AgentEvent::ThinkingStarted);
        }
        self.items.push(Item {
            id: id.to_string(),
            kind,
            text: String::new(),
            part: 0,
            gap: if kind == Kind::Text && self.after_text { "\n\n" } else { "" },
            state: State::Streaming,
        });
        self.items.len() - 1
    }

    /// Nothing more is shown of the items so far.
    fn close(&mut self) {
        for index in 0..self.items.len() {
            if self.items[index].state == State::Streaming {
                self.items[index].state = State::Closed;
                if self.items[index].kind == Kind::Thinking {
                    self.emit(AgentEvent::ThinkingFinished);
                }
            }
        }
    }

    fn append(&mut self, index: usize, text: &str) {
        let item = &mut self.items[index];
        if text.is_empty() || item.state != State::Streaming {
            return;
        }
        let shown = if item.text.is_empty() {
            format!("{}{text}", item.gap)
        } else {
            text.to_string()
        };
        item.text.push_str(text);
        let kind = item.kind;
        self.after_text = kind == Kind::Text;
        self.emit(match kind {
            Kind::Text => AgentEvent::TextDelta(shown),
            Kind::Thinking => AgentEvent::ThinkingDelta(shown),
        });
    }

    /// `item/started`.
    pub fn started(&mut self, item: &Value) {
        if let (Some("reasoning"), Some(id)) = (item["type"].as_str(), item["id"].as_str()) {
            self.open(id, Kind::Thinking);
        }
    }

    /// `item/agentMessage/delta`.
    pub fn text_delta(&mut self, params: &Value) {
        if let (Some(id), Some(delta)) = (params["itemId"].as_str(), params["delta"].as_str()) {
            let index = self.open(id, Kind::Text);
            self.append(index, delta);
        }
    }

    /// `item/reasoning/summaryTextDelta`. The parts of a summary become paragraphs.
    pub fn summary_delta(&mut self, params: &Value) {
        if let (Some(id), Some(delta)) = (params["itemId"].as_str(), params["delta"].as_str()) {
            let index = self.open(id, Kind::Thinking);
            let part = params["summaryIndex"].as_u64().unwrap_or_default();
            let item = &mut self.items[index];
            let next = part != item.part && !item.text.is_empty();
            item.part = part;
            if next {
                self.append(index, "\n\n");
            }
            self.append(index, delta);
        }
    }

    /// `item/completed`: shows what the deltas did not, and returns the block to keep. Once per
    /// item.
    pub fn completed(&mut self, item: &Value) -> Option<Value> {
        let id = item["id"].as_str()?;
        let (kind, whole) = match item["type"].as_str()? {
            "agentMessage" => (Kind::Text, item["text"].as_str().unwrap_or_default().to_string()),
            "reasoning" => {
                let parts = item["summary"].as_array().into_iter().flatten().filter_map(Value::as_str);
                (
                    Kind::Thinking,
                    parts.filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n"),
                )
            }
            _ => return None,
        };
        let index = self.open(id, kind);
        if self.items[index].state == State::Recorded {
            return None;
        }
        // If it is not what was streamed, what was shown stays; the conversation gets the final one.
        if let Some(rest) = whole.strip_prefix(self.items[index].text.as_str()) {
            let rest = rest.to_string();
            self.append(index, &rest);
        }
        if kind == Kind::Thinking && self.items[index].state == State::Streaming {
            self.emit(AgentEvent::ThinkingFinished);
        }
        let item = &mut self.items[index];
        item.state = State::Recorded;
        block(kind, item.gap, &whole)
    }

    /// A tool call comes next.
    pub fn tool(&mut self) {
        self.close();
        self.after_text = false;
    }

    /// The turn is over: what was shown of items that never came whole.
    pub fn finish(&mut self) -> Vec<Value> {
        self.close();
        let unfinished = self.items.iter_mut().filter(|item| item.state == State::Closed);
        unfinished
            .filter_map(|item| {
                item.state = State::Recorded;
                block(item.kind, item.gap, &item.text)
            })
            .collect()
    }
}

/// In the terms of the saved conversation.
fn block(kind: Kind, gap: &str, text: &str) -> Option<Value> {
    if text.is_empty() {
        return None;
    }
    Some(match kind {
        Kind::Text => json!({ "type": "text", "text": format!("{gap}{text}") }),
        Kind::Thinking => json!({ "type": "thinking", "thinking": text }),
    })
}

/// A thread's running totals: `thread/tokenUsage/updated` repeats them, so only what they grew by
/// is counted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Totals {
    /// Cached or not.
    input: u64,
    cached: u64,
    written: u64,
    output: u64,
    reasoning: u64,
}

impl Totals {
    /// What was spent since the last call, if anything. `total`: `tokenUsage.total`.
    pub fn count(&mut self, total: &Value) -> Option<Usage> {
        let read = |key: &str| total[key].as_u64().unwrap_or_default();
        let now = Self {
            input: read("inputTokens"),
            cached: read("cachedInputTokens"),
            written: read("cacheWriteInputTokens"),
            output: read("outputTokens"),
            reasoning: read("reasoningOutputTokens"),
        };
        let before = std::mem::replace(self, now);
        // Smaller totals are a new count, from an unknown point.
        let input = now.input.checked_sub(before.input)?;
        let cache_read = now.cached.checked_sub(before.cached)?;
        let cache_write = now.written.checked_sub(before.written)?;
        let usage = Usage {
            input: input.saturating_sub(cache_read + cache_write),
            cache_read,
            cache_write,
            output: now.output.checked_sub(before.output)?,
            reasoning: now.reasoning.checked_sub(before.reasoning)?,
        };
        (usage != Usage::default()).then_some(usage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn message(id: &str, text: &str) -> Value {
        json!({ "type": "agentMessage", "id": id, "text": text })
    }

    fn text(text: &str) -> Value {
        json!({ "type": "text", "text": text })
    }

    #[test]
    fn each_part_is_shown_once_and_each_item_kept_once() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut output = Output::new(&tx);
        output.started(&json!({ "type": "reasoning", "id": "r" }));
        let summary = |part: u64, delta: &str| json!({ "itemId": "r", "summaryIndex": part, "delta": delta });
        output.summary_delta(&summary(0, "um"));
        output.summary_delta(&summary(1, "dois"));
        let whole = json!({ "type": "reasoning", "id": "r", "summary": ["um", "dois"] });
        let thinking = json!({ "type": "thinking", "thinking": "um\n\ndois" });
        assert_eq!(output.completed(&whole), Some(thinking));
        assert_eq!(output.completed(&whole), None);
        output.text_delta(&json!({ "itemId": "a", "delta": "Olá" }));
        assert_eq!(output.completed(&message("a", "Olá, mundo")), Some(text("Olá, mundo")));
        output.text_delta(&json!({ "itemId": "a", "delta": "tarde" }));
        // Never streamed, right after another text.
        assert_eq!(output.completed(&message("b", "Fim")), Some(text("\n\nFim")));
        output.tool();
        output.text_delta(&json!({ "itemId": "c", "delta": "cortad" }));
        assert_eq!(output.finish(), [text("cortad")]);
        assert!(output.finish().is_empty());

        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        let expected = [
            AgentEvent::ThinkingStarted,
            AgentEvent::ThinkingDelta("um".into()),
            AgentEvent::ThinkingDelta("\n\n".into()),
            AgentEvent::ThinkingDelta("dois".into()),
            AgentEvent::ThinkingFinished,
            AgentEvent::TextDelta("Olá".into()),
            AgentEvent::TextDelta(", mundo".into()),
            AgentEvent::TextDelta("\n\nFim".into()),
            AgentEvent::TextDelta("cortad".into()),
        ];
        assert_eq!(events, expected);
    }

    #[test]
    fn totals_count_what_they_grew_by() {
        let total = |input: u64, cached: u64, output: u64| json!({ "inputTokens": input, "cachedInputTokens": cached, "outputTokens": output, "reasoningOutputTokens": 1 });
        let mut totals = Totals::default();
        let first = Usage {
            input: 60,
            cache_read: 40,
            output: 10,
            reasoning: 1,
            ..Usage::default()
        };
        assert_eq!(totals.count(&total(100, 40, 10)), Some(first));
        assert_eq!(totals.count(&total(100, 40, 10)), None);
        let second = Usage {
            input: 10,
            cache_read: 90,
            output: 5,
            ..Usage::default()
        };
        assert_eq!(totals.count(&total(200, 130, 15)), Some(second));
        assert_eq!(totals.count(&total(50, 0, 1)), None, "a new count");
    }
}
