//! MCP stdio 服务端（最小集合）：initialize / notifications/initialized /
//! ping / tools/list / tools/call。传输：stdin/stdout 一行一条 JSON-RPC。

use serde_json::{Value, json};
use std::io::{self, BufRead, Write};

pub const PROTOCOL_VERSION: &str = "2024-11-05";

pub trait McpBackend {
    fn list_tools(&mut self) -> Result<Vec<Value>, String>;
    fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, String>;
}

pub struct McpServer<B: McpBackend> {
    backend: B,
}

impl<B: McpBackend> McpServer<B> {
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    /// 处理一条 JSON-RPC 消息；通知（无 id）返回 `None`。
    pub fn handle(&mut self, message: &Value) -> Option<Value> {
        let method = message.get("method").and_then(Value::as_str)?;
        let id = message.get("id")?.clone();
        if id.is_null() {
            return None;
        }
        match method {
            "initialize" => Some(success(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "ccb", "version": env!("CARGO_PKG_VERSION")}
                }),
            )),
            "ping" => Some(success(id, json!({}))),
            "tools/list" => match self.backend.list_tools() {
                Ok(tools) => Some(success(id, json!({"tools": tools}))),
                Err(message) => Some(failure(id, -32603, message)),
            },
            "tools/call" => {
                let Some(name) = message
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                else {
                    return Some(failure(id, -32602, "tools/call requires params.name"));
                };
                let arguments = message
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let (text, is_error) = match self.backend.call_tool(name, arguments) {
                    Ok(value) => (
                        match value {
                            Value::String(text) => text,
                            other => other.to_string(),
                        },
                        false,
                    ),
                    Err(message) => (message, true),
                };
                Some(success(
                    id,
                    json!({
                        "content": [{"type": "text", "text": text}],
                        "isError": is_error
                    }),
                ))
            }
            other => Some(failure(id, -32601, format!("method not found: {other}"))),
        }
    }

    pub fn serve_stdio<R: BufRead, W: Write>(
        &mut self,
        mut reader: R,
        writer: &mut W,
    ) -> io::Result<()> {
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let response = match serde_json::from_str::<Value>(trimmed) {
                Ok(message) => self.handle(&message),
                Err(error) => Some(failure(
                    Value::Null,
                    -32700,
                    format!("parse error: {error}"),
                )),
            };
            if let Some(response) = response {
                writeln!(writer, "{response}")?;
                writer.flush()?;
            }
        }
        Ok(())
    }
}

fn success(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn failure(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct StubBackend;

    impl McpBackend for StubBackend {
        fn list_tools(&mut self) -> Result<Vec<Value>, String> {
            Ok(vec![json!({
                "name": "ccb:send",
                "description": "send a message",
                "inputSchema": {"type": "object"}
            })])
        }

        fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
            if name == "ccb:send" {
                Ok(json!({"message_id": "m-1", "echo": arguments}))
            } else {
                Err(format!("unknown tool {name}"))
            }
        }
    }

    fn run(lines: &str) -> Vec<Value> {
        let mut server = McpServer::new(StubBackend);
        let mut output = Vec::new();
        server.serve_stdio(Cursor::new(lines), &mut output).unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn initialize_list_and_call() {
        let input = [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "ccb:send", "arguments": {"content": {"text": "hi"}}}}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "ccb:nope", "arguments": {}}}),
            json!({"jsonrpc": "2.0", "id": 5, "method": "ping"}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        let responses = run(&input);
        assert_eq!(responses.len(), 5);

        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(responses[0]["result"]["capabilities"]["tools"], json!({}));

        assert_eq!(responses[1]["id"], 2);
        assert_eq!(responses[1]["result"]["tools"][0]["name"], "ccb:send");

        assert_eq!(responses[2]["id"], 3);
        assert_eq!(responses[2]["result"]["isError"], false);
        let text = responses[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(text.contains("\"message_id\":\"m-1\""));

        assert_eq!(responses[3]["id"], 4);
        assert_eq!(responses[3]["result"]["isError"], true);
        assert!(
            responses[3]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("unknown tool")
        );

        assert_eq!(responses[4]["id"], 5);
        assert_eq!(responses[4]["result"], json!({}));
    }

    #[test]
    fn unknown_method_and_bad_json_are_errors() {
        let input = [
            json!({"jsonrpc": "2.0", "id": 1, "method": "nope"}).to_string(),
            "{not json".to_string(),
        ]
        .join("\n");
        let responses = run(&input);
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["error"]["code"], -32601);
        assert_eq!(responses[1]["error"]["code"], -32700);
    }
}
