//! MCP stdio uses one UTF-8 JSON-RPC message per line. No console diagnostics
//! or offline file operations are routed through this protocol.
use super::{Action, MAX_REQUEST, error, is_error};
use serde_json::{Value, json};
use std::io::{self, BufRead, Read, Write};

const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

fn schema(key: &str) -> Value {
    match key {
        "base_revision" | "draft_revision" => json!({"type":"integer","minimum":0}),
        "mode" => json!({"type":"string","enum":["copy","paired","style","auto"]}),
        "strength" => json!({"type":"number","minimum":0,"maximum":1}),
        "protect_skin" => json!({"type":"boolean"}),
        "path" => {
            json!({"type":"string","minLength":1,"maxLength":4096,"description":"Relative to the directory selected by the user in Chromora."})
        }
        "set" => {
            json!({"type":"object","description":"Absolute native values; curves use channel arrays of normalized [x,y] pairs."})
        }
        "add" => {
            json!({"type":"object","additionalProperties":{"type":"number"},"description":"Relative increments to unlocked numeric settings."})
        }
        "fields" | "locked" => json!({"type":"array","items":{"type":"string"},"uniqueItems":true}),
        _ => json!({"type":"string","minLength":1,"maxLength":128,"pattern":"^[A-Za-z0-9_.-]+$"}),
    }
}
fn tools() -> Vec<Value> {
    Action::ALL.into_iter().map(|(action,key,description)| {
        let (required,optional)=action.fields();
        let mut properties=json!({});
        for name in required.iter().chain(optional.iter()) {
            properties[*name]=schema(name);
        }
        // Optional version eases clients sharing the exact live request structure.
        properties["version"]=json!({"type":"integer","enum":[2]});
        json!({"name":format!("chromora_{key}"),"description":description,
            "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
    }).collect()
}

fn result(value: Value, structured: bool) -> Value {
    let failed = is_error(&value);
    let mut json = value;
    let image = json.as_object_mut().and_then(|o| o.remove("png_base64"));
    let mut parts = vec![json!({"type":"text","text":json.to_string()})];
    if !failed && let Some(Value::String(png)) = image {
        parts.push(json!({"type":"image","mimeType":"image/png","data":png}));
    }
    let mut result = json!({"isError":failed,"content":parts});
    if structured && json.is_object() {
        result["structuredContent"] = json;
    }
    result
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

#[derive(Default)]
struct Session {
    protocol: Option<&'static str>,
    ready: bool,
}
impl Session {
    fn handle(&mut self, message: Value, dispatch: impl FnOnce(&Value) -> Value) -> Option<Value> {
        let Some(method) = message["method"]
            .as_str()
            .filter(|_| message["jsonrpc"] == "2.0")
        else {
            return Some(rpc_error(&Value::Null, -32600, "Invalid Request"));
        };
        let Some(id) = message.get("id") else {
            if method == "notifications/initialized" && self.protocol.is_some() {
                self.ready = true;
            }
            // Notifications, even malformed tools/call notifications, never perform an edit.
            return None;
        };
        if !id.is_string() && !id.is_i64() && !id.is_u64() {
            return Some(rpc_error(&Value::Null, -32600, "Invalid request ID"));
        }
        let params = &message["params"];
        let reply = match method {
            "initialize" => {
                if self.protocol.is_some() {
                    return Some(rpc_error(id, -32600, "Already initialized"));
                }
                let Some(version) = params["protocolVersion"].as_str() else {
                    return Some(rpc_error(id, -32602, "Missing protocolVersion"));
                };
                let version = VERSIONS
                    .iter()
                    .copied()
                    .find(|&candidate| candidate == version)
                    .unwrap_or(VERSIONS[0]);
                self.protocol = Some(version);
                json!({"protocolVersion":version,"capabilities":{"tools":{"listChanged":false}},
                    "serverInfo":{"name":"chromora","version":env!("CARGO_PKG_VERSION")},
                    "instructions":"Only the user can enable a workspace in Chromora. Ask for the workspace ID, then use chromora_get_context. Always read revisions before editing. Never reuse a request_id with different arguments."})
            }
            "ping" => json!({}),
            _ if !self.ready => return Some(rpc_error(id, -32002, "Server not initialized")),
            "tools/list" => json!({"tools":tools()}),
            "tools/call" => {
                let Some(action) = params["name"]
                    .as_str()
                    .and_then(|s| s.strip_prefix("chromora_"))
                    .filter(|s| Action::parse(s).is_some())
                else {
                    return Some(rpc_error(id, -32602, "Unknown tool"));
                };
                let Some(object) = params["arguments"].as_object() else {
                    return Some(rpc_error(id, -32602, "Expected an arguments object"));
                };
                let mut request = Value::Object(object.clone());
                let response = if object.contains_key("action")
                    || object.get("version").is_some_and(|v| v != 2)
                {
                    error(
                        "INVALID_REQUEST",
                        "Action and protocol are defined by this tool.",
                    )
                } else {
                    request["action"] = Value::String(action.to_string());
                    request["version"] = json!(2);
                    dispatch(&request)
                };
                result(
                    response,
                    matches!(self.protocol, Some("2025-11-25" | "2025-06-18")),
                )
            }
            _ => return Some(rpc_error(id, -32601, "Method not found")),
        };
        Some(json!({"jsonrpc":"2.0","id":id,"result":reply}))
    }
}
pub fn serve(mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let mut session = Session::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        if input
            .by_ref()
            .take((MAX_REQUEST + 1) as u64)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        let response = if line.len() > MAX_REQUEST {
            if line.last() != Some(&b'\n') {
                input.skip_until(b'\n')?;
            }
            Some(rpc_error(&Value::Null, -32600, "Request exceeds 1 MiB"))
        } else {
            match serde_json::from_slice::<Value>(&line) {
                Ok(message) => session.handle(message, super::send),
                Err(_) => Some(rpc_error(&Value::Null, -32700, "Parse error")),
            }
        };
        if let Some(reply) = response {
            serde_json::to_writer(&mut output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn structured_stdio_and_notifications() {
        let input=[
            json!({"jsonrpc":"2.0","id":"init","method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"chromora_apply_draft"}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"chromora_get_context","arguments":{"workspace_id":"no-window","request_id":"r1"}}}),
        ].map(|v|v.to_string()).join("\n");
        let mut output = Vec::new();
        serve(input.as_bytes(), &mut output).unwrap();
        let lines: Vec<Value> = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(lines[1]["result"]["tools"].as_array().unwrap().len(), 9);
        assert_eq!(lines[2]["result"]["isError"], true);
        assert_eq!(
            lines[2]["result"]["structuredContent"]["code"],
            "NO_WORKSPACE"
        );
    }
    #[test]
    fn malformed_messages_recover_without_dispatching() {
        let mut input = vec![b'x'; MAX_REQUEST + 1];
        input.extend_from_slice(b"\ninvalid\n{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"ping\"}\n");
        let mut output = Vec::new();
        serve(input.as_slice(), &mut output).unwrap();
        assert_eq!(String::from_utf8(output).unwrap().lines().count(), 3);
        let mut rpc = Session {
            protocol: Some("2025-06-18"),
            ready: true,
        };
        let reply=rpc.handle(json!({"jsonrpc":"2.0","id":0,"method":"tools/call","params":{"name":"chromora_get_context","arguments":{"action":"apply_draft"}}}),|_|panic!("must not dispatch")).unwrap();
        assert_eq!(
            reply["result"]["structuredContent"]["code"],
            "INVALID_REQUEST"
        );
    }
}
