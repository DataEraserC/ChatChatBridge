//! MCP 子进程回连桥进程的本地 IPC 客户端（每请求一条 TCP 连接，一行 JSON）。

use crate::mcp::McpBackend;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::time::Duration;

const RPC_TIMEOUT: Duration = Duration::from_secs(120);

pub fn call_endpoint(
    endpoint: &str,
    token: Option<&str>,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let mut stream = TcpStream::connect(endpoint)
        .map_err(|e| format!("connect ccb endpoint {endpoint}: {e}"))?;
    stream
        .set_read_timeout(Some(RPC_TIMEOUT))
        .and_then(|()| stream.set_write_timeout(Some(RPC_TIMEOUT)))
        .map_err(|e| format!("configure ccb endpoint: {e}"))?;
    let mut request = json!({"id": 1, "method": method, "params": params});
    if let Some(token) = token {
        request["token"] = json!(token);
    }
    let mut line =
        serde_json::to_string(&request).map_err(|e| format!("serialize request: {e}"))?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write ccb endpoint: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut response_line = String::new();
    let n = reader
        .read_line(&mut response_line)
        .map_err(|e| format!("read ccb endpoint: {e}"))?;
    if n == 0 {
        return Err("ccb endpoint closed without response".into());
    }
    let response: Value = serde_json::from_str(response_line.trim())
        .map_err(|e| format!("bad response from ccb endpoint: {e}"))?;
    if let Some(error) = response.get("error") {
        let code = error.get("code").and_then(Value::as_str).unwrap_or("error");
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("endpoint error");
        return Err(format!("{code}: {message}"));
    }
    Ok(response.get("result").cloned().unwrap_or(Value::Null))
}

pub struct RemoteMcpBackend {
    pub endpoint: String,
    pub token: Option<String>,
    pub room_id: String,
    pub sender_id: String,
}

impl RemoteMcpBackend {
    pub fn from_env() -> Result<Self, String> {
        let endpoint = std::env::var("CCB_MCP_ENDPOINT")
            .map_err(|_| "CCB_MCP_ENDPOINT is not set".to_string())?;
        let token = std::env::var("CCB_MCP_TOKEN")
            .ok()
            .filter(|token| !token.is_empty());
        let room_id = std::env::var("CCB_AGENT_ROOM_ID")
            .map_err(|_| "CCB_AGENT_ROOM_ID is not set".to_string())?;
        let sender_id = std::env::var("CCB_AGENT_SENDER_ID")
            .map_err(|_| "CCB_AGENT_SENDER_ID is not set".to_string())?;
        Ok(Self {
            endpoint,
            token,
            room_id,
            sender_id,
        })
    }
}

impl McpBackend for RemoteMcpBackend {
    fn list_tools(&mut self) -> Result<Vec<Value>, String> {
        let result = call_endpoint(
            &self.endpoint,
            self.token.as_deref(),
            "tools/list",
            json!({}),
        )?;
        result
            .as_array()
            .cloned()
            .ok_or_else(|| "ccb endpoint tools/list did not return an array".into())
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        let result = call_endpoint(
            &self.endpoint,
            self.token.as_deref(),
            "tools/call",
            json!({
                "room_id": self.room_id,
                "sender_id": self.sender_id,
                "name": name,
                "args": arguments
            }),
        )?;
        match result.get("ok").and_then(Value::as_bool) {
            Some(true) => Ok(result.get("value").cloned().unwrap_or(Value::Null)),
            Some(false) => {
                let code = result
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                let message = result
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("tool call failed");
                Err(format!("{code}: {message}"))
            }
            None => Err(format!("bad tools/call response: {result}")),
        }
    }
}
