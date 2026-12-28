//! Our tools as the app-server's "dynamic tools", and their results.

use serde_json::{json, Value};

use crate::agent::tool_definitions;
use crate::protocol::Image;
use crate::tools::Outcome;

/// Before our tools' names, so that none is taken for one of the CLI's or the model's own. The
/// conversation has them without it, like those of the other services.
pub(super) const PREFIX: &str = "rcd_";

/// The tools of one thread, which cannot change during it.
pub(super) struct Tools {
    /// `dynamicTools`, as `thread/start` takes them.
    pub offered: Vec<Value>,
    names: Vec<String>,
}

impl Tools {
    pub fn new(screen: bool) -> Self {
        let mut offered = Vec::new();
        let mut names = Vec::new();
        for tool in tool_definitions(screen).as_array().into_iter().flatten() {
            let name = tool["name"].as_str().unwrap_or_default();
            offered.push(json!({
                "type": "function",
                "name": format!("{PREFIX}{name}"),
                "description": tool["description"],
                "inputSchema": tool["input_schema"],
            }));
            names.push(name.to_string());
        }
        Self { offered, names }
    }

    /// Our name for a tool of this thread.
    pub fn own_name(&self, tool: &str) -> Option<&str> {
        let name = tool.strip_prefix(PREFIX)?;
        self.names.iter().map(String::as_str).find(|known| *known == name)
    }
}

/// Images go inline: the app-server takes no remote address, and a path would be of this machine.
pub(super) fn data_url(image: &Image) -> String {
    format!("data:{};base64,{}", image.media_type, image.data)
}

/// The answer to `item/tool/call`. `images`: whether the model takes them.
pub(super) fn result(outcome: &Outcome, images: bool) -> Value {
    let mut items = vec![json!({ "type": "inputText", "text": outcome.output })];
    match &outcome.image {
        Some(image) if images => items.push(json!({ "type": "inputImage", "imageUrl": data_url(image) })),
        Some(_) => items.push(json!({ "type": "inputText", "text": "[image omitted: this model does not take images]" })),
        None => {}
    }
    json!({ "success": outcome.ok, "contentItems": items })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_have_names_the_app_server_takes() {
        for screen in [false, true] {
            let tools = Tools::new(screen);
            assert_eq!(tools.own_name("rcd_read"), Some("read"));
            assert_eq!(tools.own_name("rcd_screenshot").is_some(), screen);
            for other in ["read", "rcd_", "rcd_shell", "shell"] {
                assert_eq!(tools.own_name(other), None, "{other}");
            }
            for tool in &tools.offered {
                assert_eq!(tool["type"], "function");
                assert_eq!(tool["inputSchema"]["type"], "object");
                let name = tool["name"].as_str().unwrap();
                assert!(name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'), "{name}");
            }
        }
    }

    #[test]
    fn a_result_keeps_its_picture_only_for_models_that_see() {
        let outcome = Outcome {
            ok: true,
            output: "tela".into(),
            image: Some(Image {
                media_type: "image/png".into(),
                data: "AA==".into(),
            }),
        };
        let seen = result(&outcome, true);
        let picture = json!({ "type": "inputImage", "imageUrl": "data:image/png;base64,AA==" });
        assert_eq!(seen["contentItems"][1], picture);
        let unseen = result(&outcome, false);
        assert_eq!(unseen["contentItems"][1]["type"], "inputText");
        assert_eq!(result(&Outcome::err("não"), true)["success"], false);
    }
}
