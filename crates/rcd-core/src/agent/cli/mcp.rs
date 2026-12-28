//! The SDK control channel stays open between turns. Only a live turn has a tool runner.

use std::time::Duration;

use serde_json::{json, Value};
use tokio::process::ChildStdin;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use super::{check_init, write_line, SERVER, TOOL_PREFIX};
use crate::protocol::Op;

const CURRENT: &str = "2025-11-25";
const PREVIOUS: &str = "2025-06-18";
const INIT_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 60 });

pub(super) enum Incoming {
    Frame(Value),
    Call(Call),
    CancelControl(Value),
    CancelRpc(Value),
    Failed(anyhow::Error),
}

pub(super) struct Call {
    pub control_id: Value,
    pub rpc_id: Value,
    pub tool_id: String,
    pub name: String,
    pub input: Value,
}

impl Call {
    pub fn reply(&self, result: Value) -> Value {
        let body = json!({ "jsonrpc": "2.0", "id": self.rpc_id, "result": result });
        rpc(&self.control_id, body)
    }
}

fn success(id: &Value, response: Value) -> Value {
    json!({ "type": "control_response", "response": { "subtype": "success", "request_id": id, "response": response } })
}

fn rpc(control: &Value, response: Value) -> Value {
    success(control, json!({ "mcp_response": response }))
}

fn valid_id(id: &Value) -> bool {
    id.is_string() || id.is_i64() || id.is_u64()
}

struct Server {
    tools: Vec<Value>,
    version: &'static str,
    active: bool,
}

impl Server {
    fn control(&mut self, frame: &Value, tx: &UnboundedSender<Incoming>) -> Option<Value> {
        let id = &frame["request_id"];
        let request = &frame["request"];
        match request["subtype"].as_str().unwrap_or_default() {
            "mcp_message" if request["server_name"] == SERVER => self.message(id, &request["message"], tx),
            "can_use_tool" => {
                let name = request["tool_name"].as_str().and_then(|s| s.strip_prefix(TOOL_PREFIX));
                let response = if name.is_some_and(|n| self.tools.iter().any(|t| t["name"] == n)) {
                    json!({ "behavior": "allow", "updatedInput": request["input"] })
                } else {
                    json!({ "behavior": "deny", "message": "Only the RemoteAgentDesk tools are available." })
                };
                Some(success(id, response))
            }
            other => Some(json!({
                "type": "control_response",
                "response": { "subtype": "error", "request_id": id, "error": format!("unsupported request: {other}") },
            })),
        }
    }

    fn message(&mut self, control: &Value, message: &Value, tx: &UnboundedSender<Incoming>) -> Option<Value> {
        let id = &message["id"];
        let error = |code: i32, reason: &str| {
            let id = valid_id(id).then_some(id);
            let body = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": reason } });
            Some(rpc(control, body))
        };
        let method = message["method"].as_str().unwrap_or_default();
        let params = &message["params"];
        if message["jsonrpc"] != "2.0" || method.is_empty() {
            return error(-32600, "Invalid request");
        }
        if message.get("id").is_none() && method.starts_with("notifications/") {
            if self.active && method == "notifications/cancelled" && valid_id(&params["requestId"]) {
                let _ = tx.send(Incoming::CancelRpc(params["requestId"].clone()));
            }
            // The SDK expects an acknowledgement of the envelope, without an RPC id.
            return Some(rpc(control, json!({ "jsonrpc": "2.0", "result": {} })));
        }
        if !valid_id(id) {
            return error(-32600, "Invalid request id");
        }
        if message.get("params").is_some() && !params.is_object() {
            return error(-32602, "Invalid params");
        }
        if params.get("_meta").is_some_and(|meta| !meta.is_object()) {
            return error(-32602, "Invalid metadata");
        }
        let result = match method {
            "initialize" => {
                let Some(version) = params["protocolVersion"].as_str().filter(|v| !v.trim().is_empty()) else {
                    return error(-32602, "Invalid protocolVersion");
                };
                let client = &params["clientInfo"];
                if !params["capabilities"].is_object() || !client["name"].is_string() || !client["version"].is_string() {
                    return error(-32602, "Invalid clientInfo or capabilities");
                }
                self.version = if version == PREVIOUS { PREVIOUS } else { CURRENT };
                json!({
                    "protocolVersion": self.version,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": SERVER, "version": env!("CARGO_PKG_VERSION") },
                })
            }
            "tools/list" => json!({ "tools": self.tools }),
            "tools/call" => {
                let advertised = |n: &&str| self.tools.iter().any(|t| t["name"] == *n);
                let Some(name) = params["name"].as_str().filter(advertised) else {
                    return error(-32602, "Unknown or missing tool");
                };
                let input = match params.get("arguments") {
                    None => json!({}),
                    Some(value) if value.is_object() => value.clone(),
                    _ => return error(-32602, "Expected an arguments object"),
                };
                if self.version == PREVIOUS {
                    let invalid = match name {
                        "todo" => !input["items"].is_array(),
                        _ => Op::from_tool_call(name, &input).is_err(),
                    };
                    if invalid {
                        return error(-32602, "Invalid tool arguments");
                    }
                }
                if !self.active {
                    return error(-32000, "No active turn");
                }
                let tool_id = params["_meta"]["claudecode/toolUseId"]
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| format!("rcd_{:016x}", rand::random::<u64>()));
                let _ = tx.send(Incoming::Call(Call {
                    control_id: control.clone(),
                    rpc_id: id.clone(),
                    tool_id,
                    name: name.into(),
                    input,
                }));
                return None;
            }
            "ping" => json!({}),
            _ => return error(-32601, "Method not found"),
        };
        Some(rpc(control, json!({ "jsonrpc": "2.0", "id": id, "result": result })))
    }
}

/// One writer for prompts, immediate control responses and asynchronous tool results.
pub(super) async fn serve(
    mut stdin: ChildStdin,
    mut lines: UnboundedReceiver<Value>,
    mut outgoing: UnboundedReceiver<Value>,
    tx: UnboundedSender<Incoming>,
    tools: Vec<Value>,
) {
    let mut server = Server {
        tools,
        version: CURRENT,
        active: false,
    };
    let mut initializing = true;
    let deadline = tokio::time::sleep(INIT_TIMEOUT);
    tokio::pin!(deadline);
    loop {
        let reply = tokio::select! {
            _ = &mut deadline, if initializing => {
                let _ = tx.send(Incoming::Failed(anyhow::anyhow!("o Claude Code CLI não concluiu a inicialização a tempo")));
                return;
            }
            value = outgoing.recv() => {
                let Some(value) = value else { return };
                if value["type"] == "user" {
                    server.active = true;
                } else if !server.active {
                    continue;
                }
                value
            }
            frame = lines.recv() => {
                let Some(frame) = frame else { return };
                match frame["type"].as_str().unwrap_or_default() {
                    "control_request" => match server.control(&frame, &tx) {
                        Some(reply) => reply,
                        None => {
                            // A tool was dispatched to the active turn.
                            initializing = false;
                            continue;
                        }
                    },
                    "control_response" => {
                        if frame["response"]["request_id"] == "init" {
                            if let Err(error) = check_init(&frame["response"]) {
                                let _ = tx.send(Incoming::Failed(error));
                                return;
                            }
                            initializing = false;
                        }
                        continue;
                    }
                    "control_cancel_request" => {
                        if server.active && valid_id(&frame["request_id"]) {
                            let _ = tx.send(Incoming::CancelControl(frame["request_id"].clone()));
                        }
                        continue;
                    }
                    kind => {
                        // Some CLIs start the turn without a separate initialize response.
                        if matches!(kind, "stream_event" | "assistant" | "result" | "rate_limit_event")
                            || (kind == "system" && matches!(frame["subtype"].as_str(), Some("init" | "api_retry")))
                        {
                            initializing = false;
                        }
                        if server.active {
                            if frame["type"] == "result" {
                                server.active = false;
                            }
                            if tx.send(Incoming::Frame(frame)).is_err() {
                                return;
                            }
                        }
                        continue;
                    }
                }
            }
        };
        if let Err(error) = write_line(&mut stdin, &reply).await {
            let _ = tx.send(Incoming::Failed(error));
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn server() -> Server {
        Server {
            tools: super::super::mcp_tools(&crate::agent::tool_definitions(false)),
            version: CURRENT,
            active: true,
        }
    }

    #[test]
    fn negotiates_only_known_revisions_and_acknowledges_notifications_without_an_id() {
        let mut server = server();
        let (tx, _rx) = mpsc::unbounded_channel();
        let control = json!("outer");
        let mut init = json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": { "clientInfo": { "name": "test", "version": "1" }, "capabilities": {} },
        });
        let reply = server.message(&control, &init, &tx).unwrap();
        assert_eq!(reply["response"]["response"]["mcp_response"]["error"]["code"], -32602);
        for (offered, expected) in [(PREVIOUS, PREVIOUS), ("2099-10-01", CURRENT), (CURRENT, CURRENT)] {
            init["params"]["protocolVersion"] = json!(offered);
            let reply = server.message(&control, &init, &tx).unwrap();
            let rpc = &reply["response"]["response"]["mcp_response"];
            assert_eq!(rpc["id"], 0);
            assert_eq!(rpc["result"]["protocolVersion"], expected);
        }
        let notice = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        let ack = server.message(&control, &notice, &tx).unwrap();
        assert_eq!(ack["response"]["request_id"], control);
        assert!(ack["response"]["response"]["mcp_response"].get("id").is_none());
        for id in [Value::Null, json!(false), json!([])] {
            init["id"] = id;
            let reply = server.message(&control, &init, &tx).unwrap();
            assert_eq!(reply["response"]["response"]["mcp_response"]["error"]["code"], -32600);
        }
    }

    #[test]
    fn invalid_calls_do_not_reach_the_runner() {
        let mut server = server();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let control = json!("outer");
        let mut request = json!({ "jsonrpc": "2.0", "id": "rpc", "method": "tools/call" });
        for params in [
            json!({}),
            json!({ "name": "unknown" }),
            json!({ "name": "screen_act" }),
            json!({ "name": "list", "arguments": [] }),
            json!({ "name": "list", "arguments": null }),
            json!({ "name": "list", "_meta": [] }),
        ] {
            request["params"] = params;
            let reply = server.message(&control, &request, &tx).unwrap();
            let rpc = &reply["response"]["response"]["mcp_response"];
            assert_eq!(rpc["id"], "rpc");
            assert_eq!(rpc["error"]["code"], -32602);
            assert!(rpc.get("result").is_none());
        }
        request["params"] = json!({ "name": "read" });
        server.version = PREVIOUS;
        assert!(server.message(&control, &request, &tx).is_some());
        assert!(rx.try_recv().is_err());
        server.version = CURRENT;
        assert!(server.message(&control, &request, &tx).is_none());
        assert!(matches!(rx.try_recv(), Ok(Incoming::Call(_))));
        request["params"] = json!({ "name": "list" });
        assert!(server.message(&control, &request, &tx).is_none());
        assert!(matches!(rx.try_recv(), Ok(Incoming::Call(call)) if call.input == json!({})));
    }
}
