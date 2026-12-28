//! The conversation in the terms `history::transcript` reads: the Messages API's. Only to show it
//! and to copy it to another service as text; this one continues from its own items, the only
//! ones that are saved.

use serde_json::{json, Value};

use super::round::{arguments, FAILED, INTERRUPTED};
use crate::history::snapshot::UNKNOWN_EFFECT;

/// One message for each item that has something to show. Encrypted reasoning stays behind.
pub(crate) fn messages(items: &[Value]) -> Vec<Value> {
    items.iter().filter_map(message).collect()
}

/// How many `messages` gives, without making them: they have copies of the images.
pub(in crate::agent) fn message_count(items: &[Value]) -> usize {
    let shown = |item: &&Value| match item["type"].as_str().unwrap_or("message") {
        "message" => {
            let content = &item["content"];
            let has_content = content.is_string() || content.as_array().is_some_and(|parts| parts.iter().any(is_shown));
            has_content && matches!(item["role"].as_str(), Some("user" | "assistant"))
        }
        kind => matches!(kind, "reasoning" | "function_call" | "function_call_output"),
    };
    items.iter().filter(shown).count()
}

/// Whether `blocks` has something for this part.
fn is_shown(part: &Value) -> bool {
    match part["type"].as_str() {
        Some("input_text" | "output_text" | "refusal") => true,
        Some("input_image") => part["image_url"].as_str().and_then(data_url).is_some(),
        _ => false,
    }
}

fn message(item: &Value) -> Option<Value> {
    let text = |key: &str| item[key].as_str().unwrap_or_default();
    // Messages copied from another conversation have no type.
    let (role, content) = match item["type"].as_str().unwrap_or("message") {
        "message" => (item["role"].as_str()?, blocks(&item["content"])),
        "reasoning" => {
            let parts = item["summary"].as_array().into_iter().flatten();
            let summary: Vec<&str> = parts.filter_map(|part| part["text"].as_str()).collect();
            ("assistant", vec![json!({ "type": "thinking", "thinking": summary.join("\n\n") })])
        }
        "function_call" => {
            let input = arguments(text("arguments"));
            let call = json!({ "type": "tool_use", "id": text("call_id"), "name": text("name"), "input": input });
            ("assistant", vec![call])
        }
        "function_call_output" => ("user", vec![result(text("call_id"), &item["output"])]),
        _ => return None,
    };
    // Those of other roles are the app's own (see `round::note`).
    let shown = matches!(role, "user" | "assistant") && !content.is_empty();
    shown.then(|| json!({ "role": role, "content": content }))
}

fn result(id: &str, output: &Value) -> Value {
    let mut content = blocks(output);
    let mut failed = false;
    if let Some(first) = content.first_mut() {
        let text = first["text"].as_str().unwrap_or_default();
        failed = text == INTERRUPTED || text == UNKNOWN_EFFECT;
        if let Some(rest) = text.strip_prefix(FAILED) {
            failed = true;
            *first = json!({ "type": "text", "text": rest });
        }
    }
    let mut result = json!({ "type": "tool_result", "tool_use_id": id, "content": content });
    if failed {
        result["is_error"] = json!(true);
    }
    result
}

/// Text and images, whether they are the user's, the model's or a tool's.
fn blocks(content: &Value) -> Vec<Value> {
    if let Some(text) = content.as_str() {
        return vec![json!({ "type": "text", "text": text })];
    }
    let parts = content.as_array().into_iter().flatten();
    parts
        .filter_map(|part| match part["type"].as_str()? {
            "input_text" | "output_text" => Some(json!({ "type": "text", "text": part["text"] })),
            "refusal" => Some(json!({ "type": "text", "text": part["refusal"] })),
            "input_image" => image(part["image_url"].as_str()?),
            _ => None,
        })
        .collect()
}

/// The media type and the base64 data.
fn data_url(url: &str) -> Option<(&str, &str)> {
    url.strip_prefix("data:")?.split_once(";base64,")
}

fn image(url: &str) -> Option<Value> {
    let (media_type, data) = data_url(url)?;
    Some(json!({ "type": "image", "source": { "type": "base64", "media_type": media_type, "data": data } }))
}

#[cfg(test)]
mod tests {
    use super::super::round::note;
    use super::*;
    use crate::history::{transcript, Entry, ToolResult};
    use crate::protocol::Image;

    #[test]
    fn a_conversation_reads_as_the_thread_showed_it() {
        let text = |text: &str| json!([{ "type": "output_text", "text": text }]);
        let call = |id: &str, arguments: &str| json!({ "type": "function_call", "call_id": id, "name": "bash", "arguments": arguments });
        let output = |id: &str, output: Value| json!({ "type": "function_call_output", "call_id": id, "output": output });
        let picture = json!({ "type": "input_image", "image_url": "data:image/png;base64,iVBOR", "detail": "auto" });
        let items = [
            json!({ "role": "user", "content": "antes" }),
            json!({ "role": "assistant", "content": "copiado" }),
            note("Not the user's words."),
            json!({ "type": "message", "role": "user", "content": [picture, { "type": "input_text", "text": "o que é?" }] }),
            json!({ "type": "reasoning", "encrypted_content": "CIPHER", "summary": [
                { "type": "summary_text", "text": "Vou ver." },
                { "type": "summary_text", "text": "Depois digo." },
            ] }),
            json!({ "type": "message", "role": "assistant", "content": text("Vejamos.") }),
            call("a", r#"{"command":"ls"}"#),
            output("a", json!([{ "type": "input_text", "text": "a.txt" }, picture])),
            call("b", "{broken"),
            output("b", json!(format!("{FAILED}exit 1"))),
            call("c", ""),
            output("c", json!(INTERRUPTED)),
            json!({ "type": "message", "role": "assistant", "content": [{ "type": "refusal", "refusal": "Não posso." }] }),
            json!({ "type": "reasoning", "encrypted_content": "CIPHER", "summary": [] }),
            json!({ "type": "message", "role": "user", "content": [] }),
            json!({ "type": "message", "role": "user", "content": [{ "type": "input_image", "image_url": "https://x" }] }),
            json!({ "type": "other" }),
        ];
        let messages = messages(&items);
        // Neither the note nor the three with nothing to show.
        assert_eq!((message_count(&items), messages.len()), (13, 13));
        assert!(!json!(messages).to_string().contains("CIPHER"));

        let image = || Image {
            media_type: "image/png".into(),
            data: "iVBOR".into(),
        };
        let user = |text: &str, images| Entry::User { text: text.into(), images };
        let tool = |id: &str, input: Value, ok: bool, output: &str, image| Entry::Tool {
            id: id.into(),
            name: "bash".into(),
            input,
            result: Some(ToolResult {
                ok,
                output: output.into(),
                image,
            }),
        };
        let expected = [
            user("antes", vec![]),
            Entry::Assistant("copiado".into()),
            user("o que é?", vec![image()]),
            Entry::Thinking("Vou ver.\n\nDepois digo.".into()),
            Entry::Assistant("Vejamos.".into()),
            tool("a", json!({ "command": "ls" }), true, "a.txt", Some(image())),
            tool("b", json!("{broken"), false, "exit 1", None),
            tool("c", json!({}), false, INTERRUPTED, None),
            Entry::Assistant("Não posso.".into()),
        ];
        assert_eq!(transcript(&messages), expected);
    }
}
