//! The conversation so far as text, for the CLIs: neither can be given it in its own terms when a
//! session or thread of theirs starts mid-way.

use serde_json::Value;

use crate::history::snapshot::{ACTION_CHARS, LOST_PART};
use crate::history::{self, Entry};
use crate::tools;

/// The newest part is kept.
const EARLIER_MAX_CHARS: usize = 60_000;

/// A saved conversation as text, newest part kept, for a session that starts mid-way.
pub(super) fn earlier_conversation(messages: &[Value]) -> Option<String> {
    let mut lines = Vec::new();
    for entry in history::transcript(messages) {
        match entry {
            Entry::User { text, images } => {
                let pics = if images.is_empty() {
                    String::new()
                } else {
                    format!(" [{} imagem(ns)]", images.len())
                };
                lines.push(format!("User:{pics} {}", text.trim()));
            }
            Entry::Assistant(text) => lines.push(format!("Assistant: {}", text.trim())),
            Entry::Thinking(_) => {}
            Entry::Tool { name, input, result, .. } => {
                let outcome = match result {
                    Some(r) => format!(
                        "{}: {}",
                        if r.ok { "ok" } else { "error" },
                        tools::truncate_middle(r.output.trim(), ACTION_CHARS)
                    ),
                    None => "interrupted".into(),
                };
                lines.push(format!("Tool {name} {} -> {outcome}", brief(&input)));
            }
        }
    }
    if lines.is_empty() {
        return None;
    }
    let mut text = lines.join("\n\n");
    if text.len() > EARLIER_MAX_CHARS {
        let start = text.len() - EARLIER_MAX_CHARS;
        let start = (start..text.len()).find(|&i| text.is_char_boundary(i)).unwrap_or(0);
        text = format!("[…]{}", &text[start..]);
    }
    Some(format!(
        "<earlier_conversation>\nThis conversation began before this session. What was said and done so far, \
         for context (the remote computer may have changed since):\n\n{text}\n</earlier_conversation>"
    ))
}

/// The input of an action with each long field cut on its own, so that the short ones, such as the
/// path of a file, are there wherever they come.
fn brief(input: &Value) -> String {
    let Some(fields) = input.as_object() else {
        return cut(input).to_string();
    };
    let fields: Value = fields.iter().map(|(name, value)| (name.as_str(), cut(value))).collect();
    fields.to_string()
}

fn cut(value: &Value) -> Value {
    let text = value.as_str().map_or_else(|| value.to_string(), String::from);
    if text.chars().count() <= ACTION_CHARS {
        return value.clone();
    }
    tools::truncate_middle(&text, ACTION_CHARS).into()
}

/// Whether this user message carries the note of `Agent::resume`, which `earlier_conversation`
/// leaves out.
pub(crate) fn has_note(message: &Value) -> bool {
    let mut blocks = message["content"].as_array().into_iter().flatten();
    message["role"] == "user" && blocks.any(|block| block["text"] == LOST_PART)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn earlier_conversation_is_text() {
        let messages = vec![
            json!({ "role": "user", "content": [{ "type": "text", "text": "liste os arquivos" }] }),
            json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "t1", "name": "bash", "input": { "command": "ls" } }] }),
            json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": [{ "type": "text", "text": "a.txt" }] }] }),
            json!({ "role": "assistant", "content": [{ "type": "text", "text": "Há um arquivo." }] }),
        ];
        let text = earlier_conversation(&messages).unwrap();
        assert!(text.contains("User: liste os arquivos"));
        assert!(text.contains("Tool bash"));
        assert!(text.contains("ok: a.txt"));
        assert!(text.contains("Assistant: Há um arquivo."));
        assert!(earlier_conversation(&[]).is_none());
    }

    #[test]
    fn the_newest_part_of_a_long_conversation_is_kept() {
        let message = |text: String| json!({ "role": "user", "content": [{ "type": "text", "text": text }] });
        let long = "á".repeat(EARLIER_MAX_CHARS);
        let text = earlier_conversation(&[message("início".into()), message(long), message("fim".into())]).unwrap();
        assert!(text.contains("\n\n[…]á") && !text.contains("início"));
        assert!(text.ends_with("User: fim\n</earlier_conversation>"));
    }

    #[test]
    fn a_large_action_leaves_room_for_the_rest() {
        let long = "x".repeat(80_000);
        for input in [
            json!({ "content": long, "path": "notas/plano.txt" }),
            json!({ "old_string": long, "path": "notas/plano.txt", "new_string": long }),
            json!({ "path": "notas/plano.txt", "edits": [{ "text": long }] }),
        ] {
            let mut messages: Vec<Value> = (0..5)
                .map(|n| json!({ "role": "user", "content": [{ "type": "text", "text": format!("pedido {n}.") }] }))
                .collect();
            let call = json!({ "type": "tool_use", "id": "t1", "name": "write", "input": input });
            let result = json!({ "type": "tool_result", "tool_use_id": "t1", "content": "gravado" });
            messages.push(json!({ "role": "assistant", "content": [call] }));
            messages.push(json!({ "role": "user", "content": [result] }));
            let text = earlier_conversation(&messages).unwrap();
            for n in 0..5 {
                assert!(text.contains(&format!("User: pedido {n}.")), "{n} not in {text}");
            }
            let action = &text[text.find("Tool write {").unwrap()..];
            assert!(action.contains(r#""path":"notas/plano.txt""#), "{action}");
            assert!(action.contains("characters omitted ...]"), "{action}");
            assert!(action.contains("} -> ok: gravado"), "{action}");
            assert!(action.len() < 2000, "{action}");
        }
        // What a model sent that is not even an object.
        assert!(brief(&json!(long)).len() < 1000);
    }

    #[test]
    fn unfinished_actions_are_told_apart() {
        let call = |id: &str| json!({ "type": "tool_use", "id": id, "name": "bash", "input": { "command": id } });
        let result = json!({ "type": "tool_result", "tool_use_id": "a", "is_error": true, "content": "falhou" });
        let messages = [
            json!({ "role": "assistant", "content": [call("a"), call("b")] }),
            json!({ "role": "user", "content": [result] }),
        ];
        let text = earlier_conversation(&messages).unwrap();
        assert!(text.contains(r#"Tool bash {"command":"a"} -> error: falhou"#), "{text}");
        assert!(text.contains(r#"Tool bash {"command":"b"} -> interrupted"#), "{text}");
    }
}
