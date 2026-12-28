//! What the fake `codex` says during a turn, as steps of its script (see `fake`), for the tests that
//! run turns. The shapes are those of Codex 0.180.0.

use serde_json::{json, Value};

use super::fake::notify;

/// The start of a turn, as the app-server announces it.
pub fn started(turn: &str) -> Vec<Value> {
    let turn = json!({ "id": turn, "status": "inProgress", "items": [], "error": null });
    vec![
        json!({ "result": { "turn": turn } }),
        notify("turn/started", json!({ "threadId": "thread-1", "turn": turn })),
    ]
}

pub fn ended(turn: &str, status: &str, error: Value) -> Value {
    let turn = json!({ "id": turn, "status": status, "items": [], "error": error });
    notify("turn/completed", json!({ "threadId": "thread-1", "turn": turn }))
}

pub fn done(turn: &str) -> Value {
    ended(turn, "completed", Value::Null)
}

pub fn item(turn: &str, stage: &str, item: Value) -> Value {
    notify(stage, json!({ "threadId": "thread-1", "turnId": turn, "item": item }))
}

pub fn said(turn: &str, id: &str, text: &str) -> Value {
    item(turn, "item/completed", json!({ "type": "agentMessage", "id": id, "text": text }))
}

/// The thread's totals so far.
pub fn usage(turn: &str, input: u64, cached: u64, output: u64) -> Value {
    let total = json!({
        "totalTokens": input + output, "inputTokens": input, "cachedInputTokens": cached,
        "outputTokens": output, "reasoningOutputTokens": 0,
    });
    let params = json!({ "threadId": "thread-1", "turnId": turn, "tokenUsage": { "total": total, "last": total } });
    notify("thread/tokenUsage/updated", params)
}

pub fn call(id: &str, params: Value) -> Value {
    json!({ "send": { "id": id, "method": "item/tool/call", "params": params } })
}

pub fn tool(call_id: &str, tool: &str, path: &str) -> Value {
    json!({
        "threadId": "thread-1", "turnId": "turn-1", "callId": call_id, "namespace": null,
        "tool": tool, "arguments": { "path": path },
    })
}

pub fn list(id: &str, call_id: &str, path: &str) -> Value {
    call(id, tool(call_id, "rcd_list", path))
}

/// The usual start of a turn, and these steps.
pub fn turn(steps: Vec<Value>) -> Vec<Value> {
    [started("turn-1"), steps].concat()
}

/// A turn that only says this.
pub fn saying(id: &str, text: &str) -> Vec<Value> {
    [started(id), vec![said(id, "message", text), done(id)]].concat()
}
