//! 测试/演示用的假 ACP agent：
//! - initialize / session/new / session/prompt 最小实现；
//! - prompt 文本以 `PERMISSION:` 开头时，向客户端发 `session/request_permission`；
//! - 否则若 `session/new` 下发了 `mcpServers`（stdio），就拉起它做
//!   initialize → tools/list → tools/call，并把 prompt 文本作为 content 发出去。

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn main() {
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut sessions: HashMap<String, Vec<Value>> = HashMap::new();
    let mut session_modes: HashMap<String, String> = HashMap::new();
    let mut counter = 0u64;
    let mut next_request_id = 100u64;
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            continue;
        };
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        if id.is_null() {
            continue;
        }
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "initialize" => {
                write_frame(
                    &mut out,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": 1,
                            "agentCapabilities": {},
                            "agentInfo": {"name": "ccb-fake-acp", "version": "0.1.0"},
                            "authMethods": []
                        }
                    }),
                );
            }
            "session/new" => {
                counter += 1;
                let session_id = format!("fake-session-{counter}");
                let servers = params
                    .get("mcpServers")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                sessions.insert(session_id.clone(), servers);
                session_modes.insert(session_id.clone(), "default".into());
                write_frame(
                    &mut out,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "sessionId": session_id,
                            "modes": {
                                "currentModeId": "default",
                                "availableModes": [
                                    {"id": "default", "name": "Default"},
                                    {"id": "plan", "name": "Plan"}
                                ]
                            }
                        }
                    }),
                );
            }
            "session/set_mode" => {
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let mode_id = params
                    .get("modeId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if mode_id == "default" || mode_id == "plan" {
                    session_modes.insert(session_id, mode_id);
                    write_frame(&mut out, json!({"jsonrpc": "2.0", "id": id, "result": {}}));
                } else {
                    write_frame(
                        &mut out,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32602, "message": "unknown mode"}
                        }),
                    );
                }
            }
            "session/prompt" => {
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let text = prompt_text(&params);
                let result = if text.starts_with("MODE:") {
                    let mode = session_modes
                        .get(&session_id)
                        .cloned()
                        .unwrap_or_else(|| "none".into());
                    json!({"stopReason": format!("mode:{mode}")})
                } else if let Some(rest) = text.strip_prefix("PERMISSION:") {
                    let _ = rest;
                    next_request_id += 1;
                    let request_id = next_request_id;
                    write_frame(
                        &mut out,
                        json!({
                            "jsonrpc": "2.0",
                            "id": request_id,
                            "method": "session/request_permission",
                            "params": {
                                "sessionId": session_id,
                                "toolCall": {"toolCallId": "call-1", "title": "FakeTool"},
                                "options": [
                                    {"optionId": "allow-once", "name": "Allow once", "kind": "allow_once"},
                                    {"optionId": "reject-once", "name": "Reject", "kind": "reject_once"}
                                ]
                            }
                        }),
                    );
                    let chosen = await_response(&mut reader, request_id);
                    json!({"stopReason": format!("chosen:{chosen}")})
                } else if let Some(server) = sessions.get(&session_id).and_then(|s| s.first()) {
                    let meta = call_mcp_tool(server, &text);
                    json!({"stopReason": "end_turn", "_meta": meta})
                } else {
                    json!({"stopReason": "end_turn"})
                };
                write_frame(
                    &mut out,
                    json!({"jsonrpc": "2.0", "id": id, "result": result}),
                );
            }
            "session/load" | "session/close" => {
                write_frame(&mut out, json!({"jsonrpc": "2.0", "id": id, "result": {}}));
            }
            other => {
                write_frame(
                    &mut out,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32601, "message": format!("method not found: {other}")}
                    }),
                );
            }
        }
    }
}

fn prompt_text(params: &Value) -> String {
    params
        .get("prompt")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

fn await_response<R: BufRead>(reader: &mut R, request_id: u64) -> String {
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return "none".into(),
            Ok(_) => {}
        }
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if value.get("id").and_then(Value::as_u64) != Some(request_id) {
            continue;
        }
        if let Some(error) = value.get("error") {
            return format!(
                "error:{}",
                error.get("code").and_then(Value::as_i64).unwrap_or(0)
            );
        }
        return value
            .pointer("/result/outcome/optionId")
            .and_then(Value::as_str)
            .unwrap_or("none")
            .to_string();
    }
}

fn call_mcp_tool(server: &Value, prompt_text: &str) -> Value {
    let command = server
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if command.is_empty() {
        return json!({"error": "mcp server missing command"});
    }
    let args: Vec<String> = server
        .get("args")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mut cmd = Command::new(command);
    cmd.args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(envs) = server.get("env").and_then(Value::as_array) {
        for env in envs {
            if let (Some(name), Some(value)) = (
                env.get("name").and_then(Value::as_str),
                env.get("value").and_then(Value::as_str),
            ) {
                cmd.env(name, value);
            }
        }
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => return json!({"error": format!("spawn mcp: {error}")}),
    };
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return json!({"error": "mcp stdin unavailable"});
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return json!({"error": "mcp stdout unavailable"});
    };
    let mut reader = BufReader::new(stdout);
    let result = (|| -> Result<Value, String> {
        mcp_request(
            &mut stdin,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "ccb-fake-acp", "version": "0.1.0"}}
            }),
        )?;
        let notification =
            json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}});
        writeln!(stdin, "{notification}").map_err(|e| e.to_string())?;
        let list = mcp_request(
            &mut stdin,
            &mut reader,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
        )?;
        let tool_name = list
            .pointer("/result/tools")
            .and_then(Value::as_array)
            .and_then(|tools| {
                tools
                    .iter()
                    .find(|tool| tool.get("name").and_then(Value::as_str) == Some("ccb:send"))
                    .or_else(|| tools.first())
            })
            .and_then(|tool| tool.get("name").and_then(Value::as_str))
            .unwrap_or("ccb:send")
            .to_string();
        let call = mcp_request(
            &mut stdin,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": tool_name,
                    "arguments": {
                        "target_kind": "merged_room",
                        "target_id": "fake-target",
                        "content": {"text": prompt_text}
                    }
                }
            }),
        )?;
        Ok(call)
    })();
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    match result {
        Ok(value) => value,
        Err(error) => json!({"error": error}),
    }
}

fn mcp_request<W: Write, R: BufRead>(
    writer: &mut W,
    reader: &mut R,
    request: Value,
) -> Result<Value, String> {
    writeln!(writer, "{request}").map_err(|e| format!("write mcp: {e}"))?;
    writer.flush().map_err(|e| format!("flush mcp: {e}"))?;
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("read mcp: {e}"))?;
    if n == 0 {
        return Err("mcp server closed stdout".into());
    }
    serde_json::from_str(line.trim()).map_err(|e| format!("bad mcp response: {e}"))
}

fn write_frame<W: Write>(writer: &mut W, value: Value) {
    let _ = writeln!(writer, "{value}");
    let _ = writer.flush();
}
