//! The one place where a model's tool call becomes an operation on the remote host, whichever
//! service asked for it. The host has the last word on what is allowed (see `permissions`).

use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use super::{AgentEvent, ToolRunner};
use crate::protocol::Op;
use crate::tools::Outcome;

/// A complete call: never one whose input is still being streamed.
pub(super) struct ToolCall {
    /// The service's ID for the call, which its result carries back.
    pub id: String,
    /// Our name for the tool (`read`), without any prefix the service needs.
    pub name: String,
    pub input: Value,
}

/// Announces the call. It runs as the returned future is polled; dropping that cancels it,
/// on the host too.
pub(super) fn start<'a>(call: ToolCall, runner: &'a dyn ToolRunner, events: &UnboundedSender<AgentEvent>) -> BoxFuture<'a, Outcome> {
    let ToolCall { id, name, input } = call;
    let _ = events.send(AgentEvent::ToolStarted {
        id,
        name: name.clone(),
        input: input.clone(),
    });
    Box::pin(async move {
        if name == "todo" {
            todo(&input)
        } else {
            run_tool(&name, &input, runner).await
        }
    })
}

/// Announces the result, cut to `limit`, and returns it as the model must see it. Once per call.
pub(super) fn finish(id: &str, mut outcome: Outcome, limit: usize, events: &UnboundedSender<AgentEvent>) -> Outcome {
    outcome.output = limit_result(outcome.output, limit);
    let _ = events.send(AgentEvent::ToolFinished {
        id: id.to_string(),
        ok: outcome.ok,
        output: outcome.output.clone(),
        image: outcome.image.clone(),
    });
    outcome
}

/// The `todo` tool runs here, not on the host: the list lives in the conversation, and its
/// result is what the user sees.
fn todo(input: &Value) -> Outcome {
    let Some(items) = input["items"].as_array() else {
        return Outcome::err("items must be a list of {content, status}");
    };
    let mut out = String::new();
    for item in items {
        let content = item["content"].as_str().unwrap_or_default().trim();
        if content.is_empty() {
            continue;
        }
        let mark = match item["status"].as_str() {
            Some("done") => "[x]",
            Some("in_progress") => "[>]",
            _ => "[ ]",
        };
        out.push_str(&format!("{mark} {content}\n"));
    }
    if out.is_empty() {
        out = "(empty list)".into();
    }
    Outcome::ok(out)
}

async fn run_tool(name: &str, input: &Value, runner: &dyn ToolRunner) -> Outcome {
    let op = match Op::from_tool_call(name, input) {
        Ok(op) => op,
        Err(e) => {
            return Outcome::err(format!("{e:#}"));
        }
    };
    match runner.run(op).await {
        Ok(outcome) => outcome,
        Err(e) => Outcome::err(format!("{e:#}")),
    }
}

/// Budget in UTF-16 units for JS clients, but report omitted Unicode scalar values.
pub(super) fn limit_result(text: String, limit: usize) -> String {
    if text.len() <= limit || text.encode_utf16().count() <= limit {
        return text;
    }
    let marker = |n: usize| format!("\n\n[... {n} characters omitted ...]\n\n");
    let reserved = marker(text.len()).len();
    if reserved > limit {
        return "…".repeat(limit.min(1));
    }
    let half = (limit - reserved) / 2;
    let fits = || {
        let mut used = 0;
        move |c: &char| {
            used += c.len_utf16();
            used <= half
        }
    };
    let head: usize = text.chars().take_while(fits()).map(char::len_utf8).sum();
    let tail: usize = text.chars().rev().take_while(fits()).map(char::len_utf8).sum();
    let end = text.len() - tail;
    let omitted = text[head..end].chars().count();
    format!("{}{}{}", &text[..head], marker(omitted), &text[end..])
}
