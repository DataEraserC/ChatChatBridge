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
    let mut sessions: HashMap<String, SessionState> = HashMap::new();
    let args: Vec<String> = std::env::args().collect();
    let config_mode_only = args.iter().any(|arg| arg == "--config-mode-only");
    let load_session = !args.iter().any(|arg| arg == "--no-load-session");
    let load_fails = args.iter().any(|arg| arg == "--load-fails");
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
                            "agentCapabilities": {"loadSession": load_session},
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
                let state = SessionState {
                    servers,
                    legacy_modes: !config_mode_only,
                    mode: "default".into(),
                    model: "fast".into(),
                    permissions: "ask_always".into(),
                    trace: false,
                };
                let config_options = config_options_json(&state);
                let mut result = json!({
                    "sessionId": session_id,
                    "configOptions": config_options
                });
                if !config_mode_only {
                    result["modes"] = json!({
                        "currentModeId": "default",
                        "availableModes": [
                            {"id": "default", "name": "Default"},
                            {"id": "plan", "name": "Plan"}
                        ]
                    });
                }
                sessions.insert(session_id.clone(), state);
                write_frame(
                    &mut out,
                    json!({"jsonrpc": "2.0", "id": id, "result": result}),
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
                if let Some(state) = sessions.get_mut(&session_id)
                    && (mode_id == "default" || mode_id == "plan")
                {
                    state.mode = mode_id;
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
            "session/set_config_option" => {
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let config_id = params
                    .get("configId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let value = params.get("value").cloned().unwrap_or(Value::Null);
                let value_type = params.get("type").and_then(Value::as_str);
                let Some(state) = sessions.get_mut(&session_id) else {
                    write_frame(
                        &mut out,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32602, "message": "unknown session"}
                        }),
                    );
                    continue;
                };
                let outcome = match config_id {
                    "mode" if !state.legacy_modes => match value.as_str() {
                        Some(v) if value_type.is_none() && (v == "default" || v == "plan") => {
                            state.mode = v.to_string();
                            Ok(())
                        }
                        _ => Err("unknown mode value"),
                    },
                    "model" => match value.as_str() {
                        Some(v) if value_type.is_none() && (v == "fast" || v == "smart") => {
                            state.model = v.to_string();
                            Ok(())
                        }
                        _ => Err("unknown model value"),
                    },
                    "_permissions" => match value.as_str() {
                        Some(v)
                            if value_type.is_none()
                                && (v == "ask_always"
                                    || v == "ask_risky"
                                    || v == "always_allow") =>
                        {
                            state.permissions = v.to_string();
                            Ok(())
                        }
                        _ => Err("unknown permissions value"),
                    },
                    "trace" => match (value_type, value.as_bool()) {
                        (Some("boolean"), Some(v)) => {
                            state.trace = v;
                            Ok(())
                        }
                        _ => Err("trace expects boolean value with type=boolean"),
                    },
                    _ => Err("unknown config option"),
                };
                match outcome {
                    Ok(()) => {
                        let config_options = config_options_json(state);
                        write_frame(
                            &mut out,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {"configOptions": config_options}
                            }),
                        );
                    }
                    Err(message) => {
                        write_frame(
                            &mut out,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {"code": -32602, "message": message}
                            }),
                        );
                    }
                }
            }
            "session/prompt" => {
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let text = prompt_text(&params);
                let delivery_text = text
                    .rsplit_once("当前投递：\n")
                    .map(|(_, rest)| rest)
                    .unwrap_or(&text);
                let command_text = delivery_text
                    .strip_prefix('[')
                    .and_then(|rest| rest.split_once("] "))
                    .map(|(_, rest)| rest)
                    .unwrap_or(delivery_text);
                let result = if command_text.starts_with("MODE:") {
                    let mode = sessions
                        .get(&session_id)
                        .map(|state| state.mode.clone())
                        .unwrap_or_else(|| "none".into());
                    json!({"stopReason": format!("mode:{mode}")})
                } else if command_text.starts_with("CONFIG:") {
                    let summary = sessions
                        .get(&session_id)
                        .map(|state| {
                            format!(
                                "config:{}:{}:{}",
                                state.model, state.permissions, state.trace
                            )
                        })
                        .unwrap_or_else(|| "config:none".into());
                    json!({"stopReason": summary})
                } else if let Some(mode) = command_text.strip_prefix("AUTO_MODE:") {
                    let mode = mode.trim().to_string();
                    let accepted = if let Some(state) = sessions.get_mut(&session_id) {
                        if mode == "default" || mode == "plan" {
                            state.mode = mode.clone();
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if accepted {
                        write_frame(
                            &mut out,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": session_id,
                                    "update": {
                                        "sessionUpdate": "current_mode_update",
                                        "currentModeId": mode
                                    }
                                }
                            }),
                        );
                        json!({"stopReason": format!("auto-mode:{mode}")})
                    } else {
                        json!({"stopReason": "auto-mode:error"})
                    }
                } else if let Some(rest) = command_text.strip_prefix("AUTO_CONFIG:") {
                    let mut parts = rest.trim().splitn(2, ':');
                    let config_id = parts.next().unwrap_or_default();
                    let raw = parts.next().unwrap_or_default();
                    let changed = if let Some(state) = sessions.get_mut(&session_id) {
                        match config_id {
                            "model" if raw == "fast" || raw == "smart" => {
                                state.model = raw.to_string();
                                true
                            }
                            "_permissions"
                                if raw == "ask_always"
                                    || raw == "ask_risky"
                                    || raw == "always_allow" =>
                            {
                                state.permissions = raw.to_string();
                                true
                            }
                            "trace" => match raw.parse::<bool>() {
                                Ok(value) => {
                                    state.trace = value;
                                    true
                                }
                                Err(_) => false,
                            },
                            "mode"
                                if !state.legacy_modes && (raw == "default" || raw == "plan") =>
                            {
                                state.mode = raw.to_string();
                                true
                            }
                            _ => false,
                        }
                    } else {
                        false
                    };
                    if changed {
                        if let Some(state) = sessions.get(&session_id) {
                            let config_options = config_options_json(state);
                            write_frame(
                                &mut out,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": session_id,
                                        "update": {
                                            "sessionUpdate": "config_option_update",
                                            "configOptions": config_options
                                        }
                                    }
                                }),
                            );
                        }
                        json!({"stopReason": format!("auto-config:{config_id}")})
                    } else {
                        json!({"stopReason": "auto-config:error"})
                    }
                } else if command_text.starts_with("SESSION:") {
                    json!({"stopReason": format!("session:{session_id}")})
                } else if let Some(rest) = command_text.strip_prefix("PERMISSION:") {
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
                } else if let Some(server) = sessions
                    .get(&session_id)
                    .and_then(|state| state.servers.first())
                {
                    let meta = call_mcp_tool(server, &command_text);
                    json!({"stopReason": "end_turn", "_meta": meta})
                } else {
                    json!({"stopReason": "end_turn"})
                };
                write_frame(
                    &mut out,
                    json!({"jsonrpc": "2.0", "id": id, "result": result}),
                );
            }
            "session/load" => {
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if load_fails {
                    write_frame(
                        &mut out,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32002, "message": "session not found"}
                        }),
                    );
                    continue;
                }
                let servers = params
                    .get("mcpServers")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let state = SessionState {
                    servers,
                    legacy_modes: !config_mode_only,
                    mode: "default".into(),
                    model: "fast".into(),
                    permissions: "ask_always".into(),
                    trace: false,
                };
                let config_options = config_options_json(&state);
                let mut result = json!({"configOptions": config_options});
                if !config_mode_only {
                    result["modes"] = json!({
                        "currentModeId": "default",
                        "availableModes": [
                            {"id": "default", "name": "Default"},
                            {"id": "plan", "name": "Plan"}
                        ]
                    });
                }
                sessions.insert(session_id, state);
                write_frame(
                    &mut out,
                    json!({"jsonrpc": "2.0", "id": id, "result": result}),
                );
            }
            "session/close" => {
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                sessions.remove(session_id);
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

struct SessionState {
    servers: Vec<Value>,
    legacy_modes: bool,
    mode: String,
    model: String,
    permissions: String,
    trace: bool,
}

fn config_options_json(state: &SessionState) -> Value {
    let mut options = Vec::new();
    if !state.legacy_modes {
        options.push(json!({
            "id": "mode",
            "name": "Mode",
            "category": "mode",
            "type": "select",
            "currentValue": state.mode,
            "options": [
                {"value": "default", "name": "Default"},
                {"value": "plan", "name": "Plan"}
            ]
        }));
    }
    options.push(json!({
        "id": "model",
        "name": "Model",
        "category": "model",
        "type": "select",
        "currentValue": state.model,
        "options": [{
            "group": "builtin",
            "name": "Built-in",
            "options": [
                {"value": "fast", "name": "Fast"},
                {"value": "smart", "name": "Smart"}
            ]
        }]
    }));
    options.push(json!({
        "id": "_permissions",
        "name": "Permissions",
        "category": "_permissions",
        "type": "select",
        "currentValue": state.permissions,
        "options": [
            {"value": "ask_always", "name": "Ask always"},
            {"value": "ask_risky", "name": "Ask risky"},
            {"value": "always_allow", "name": "Always allow"}
        ]
    }));
    options.push(json!({
        "id": "trace",
        "name": "Trace",
        "type": "boolean",
        "currentValue": state.trace
    }));
    Value::Array(options)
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
                        "content": ccb_proto::content::text_content(prompt_text)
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
