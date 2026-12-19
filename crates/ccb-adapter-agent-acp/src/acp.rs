//! ACP（Agent Client Protocol）stdio 客户端：一行一条 JSON-RPC 2.0。
//!
//! 只做桥需要的最小集合：initialize / session/new / session/load /
//! session/prompt / session/cancel / session/close，以及应答 agent 发来的
//! `session/request_permission` 与拒绝其它未声明支持的请求（fs/terminal）。
//! 同时解析 `session/update` 里的 mode / config 变更通知供适配器对账。

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

pub const PROTOCOL_VERSION: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionPolicy {
    Allow,
    Reject,
}

/// `session/new` 返回的会话模式状态；是否支持由 Agent 自行声明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionModes {
    pub current_mode_id: Option<String>,
    pub available_modes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SessionConfigValue {
    Select(String),
    Boolean(bool),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionConfigOptionKind {
    Select {
        current: String,
        values: Vec<String>,
    },
    Boolean {
        current: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConfigOption {
    pub id: String,
    pub name: String,
    pub category: Option<String>,
    pub kind: SessionConfigOptionKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub session_id: String,
    pub modes: Option<SessionModes>,
    pub config_options: Vec<SessionConfigOption>,
}

/// Agent 主动推送的会话配置变更通知；其它 `session/update` 类型忽略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionUpdate {
    CurrentMode {
        session_id: String,
        mode_id: String,
    },
    ConfigOptions {
        session_id: String,
        config_options: Vec<SessionConfigOption>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitializeInfo {
    pub load_session: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpError {
    Spawn(String),
    Closed,
    Timeout(String),
    Protocol(String),
    Rpc { code: i64, message: String },
    UnsupportedVersion(String),
}

impl std::fmt::Display for AcpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AcpError::Spawn(m) => write!(f, "agent spawn failed: {m}"),
            AcpError::Closed => f.write_str("agent connection closed"),
            AcpError::Timeout(m) => write!(f, "acp timeout: {m}"),
            AcpError::Protocol(m) => write!(f, "acp protocol error: {m}"),
            AcpError::Rpc { code, message } => write!(f, "acp rpc error {code}: {message}"),
            AcpError::UnsupportedVersion(v) => {
                write!(f, "unsupported ACP protocol version: {v}")
            }
        }
    }
}

impl std::error::Error for AcpError {}

/// ACP `session/new` 的 `mcpServers` 条目（stdio 形态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerSpec {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl McpServerSpec {
    pub fn to_json(&self) -> Value {
        let env: Vec<Value> = self
            .env
            .iter()
            .map(|(name, value)| json!({"name": name, "value": value}))
            .collect();
        json!({
            "name": self.name,
            "command": self.command,
            "args": self.args,
            "env": env,
        })
    }
}

type Pending = Arc<Mutex<HashMap<u64, mpsc::Sender<Result<Value, AcpError>>>>>;

pub struct AcpConnection {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Pending,
    closed: Arc<AtomicBool>,
    next_id: u64,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    updates: Arc<Mutex<VecDeque<SessionUpdate>>>,
}

impl AcpConnection {
    pub fn spawn(
        argv: &[String],
        cwd: Option<&Path>,
        envs: &[(String, String)],
        permission: PermissionPolicy,
    ) -> Result<Self, AcpError> {
        Self::spawn_with_update_hook(argv, cwd, envs, permission, None)
    }

    pub fn spawn_with_update_hook(
        argv: &[String],
        cwd: Option<&Path>,
        envs: &[(String, String)],
        permission: PermissionPolicy,
        on_update: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, AcpError> {
        let Some((program, args)) = argv.split_first() else {
            return Err(AcpError::Spawn("empty argv".into()));
        };
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command
            .spawn()
            .map_err(|e| AcpError::Spawn(format!("{program}: {e}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AcpError::Spawn("missing child stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AcpError::Spawn("missing child stdout".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| AcpError::Spawn("missing child stderr".into()))?;

        let stdin = Arc::new(Mutex::new(stdin));
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        let updates = Arc::new(Mutex::new(VecDeque::new()));

        let reader_stdin = stdin.clone();
        let reader_pending = pending.clone();
        let reader_closed = closed.clone();
        let reader_updates = updates.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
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
                let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                handle_incoming(
                    value,
                    permission,
                    &reader_stdin,
                    &reader_pending,
                    &reader_closed,
                    &reader_updates,
                    on_update.as_ref(),
                );
            }
            reader_closed.store(true, Ordering::SeqCst);
            let mut map = reader_pending.lock().unwrap();
            for (_, tx) in map.drain() {
                let _ = tx.send(Err(AcpError::Closed));
            }
        });

        let tail = stderr_tail.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let mut tail = tail.lock().unwrap();
                tail.push_back(line);
                if tail.len() > 20 {
                    tail.pop_front();
                }
            }
        });

        Ok(Self {
            child,
            stdin,
            pending,
            closed,
            next_id: 0,
            stderr_tail,
            updates,
        })
    }

    pub fn drain_updates(&mut self) -> Vec<SessionUpdate> {
        let mut updates = self.updates.lock().unwrap();
        updates.drain(..).collect()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, AcpError> {
        if self.is_closed() {
            return Err(AcpError::Closed);
        }
        self.next_id += 1;
        let id = self.next_id;
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(error) = write_frame(&self.stdin, &frame) {
            self.pending.lock().unwrap().remove(&id);
            return Err(error);
        }
        match rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending.lock().unwrap().remove(&id);
                Err(AcpError::Timeout(format!(
                    "{method} after {}ms",
                    timeout.as_millis()
                )))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(AcpError::Closed),
        }
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        let frame = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let _ = write_frame(&self.stdin, &frame);
    }

    pub fn initialize(&mut self, timeout: Duration) -> Result<InitializeInfo, AcpError> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "clientCapabilities": {
                "fs": {"readTextFile": false, "writeTextFile": false},
                "terminal": false
            },
            "clientInfo": {"name": "ccb-acp", "version": env!("CARGO_PKG_VERSION")}
        });
        let result = self.request("initialize", params, timeout)?;
        let version = result.get("protocolVersion").and_then(Value::as_u64);
        if version != Some(PROTOCOL_VERSION) {
            let theirs = result
                .get("protocolVersion")
                .map(Value::to_string)
                .unwrap_or_else(|| "null".into());
            return Err(AcpError::UnsupportedVersion(theirs));
        }
        let load_session = result
            .pointer("/agentCapabilities/loadSession")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(InitializeInfo { load_session })
    }

    pub fn session_new(
        &mut self,
        cwd: &str,
        mcp_servers: &[McpServerSpec],
        timeout: Duration,
    ) -> Result<SessionInfo, AcpError> {
        let servers: Vec<Value> = mcp_servers.iter().map(McpServerSpec::to_json).collect();
        let params = json!({"cwd": cwd, "mcpServers": servers});
        let result = self.request("session/new", params, timeout)?;
        parse_session_info(&result, None)
    }

    pub fn set_mode(
        &mut self,
        session_id: &str,
        mode_id: &str,
        timeout: Duration,
    ) -> Result<(), AcpError> {
        self.request(
            "session/set_mode",
            json!({"sessionId": session_id, "modeId": mode_id}),
            timeout,
        )?;
        Ok(())
    }

    pub fn set_config_option(
        &mut self,
        session_id: &str,
        config_id: &str,
        value: &SessionConfigValue,
        timeout: Duration,
    ) -> Result<Vec<SessionConfigOption>, AcpError> {
        let params = match value {
            SessionConfigValue::Select(value) => {
                json!({"sessionId": session_id, "configId": config_id, "value": value})
            }
            SessionConfigValue::Boolean(value) => json!({
                "sessionId": session_id,
                "configId": config_id,
                "type": "boolean",
                "value": value
            }),
        };
        let result = self.request("session/set_config_option", params, timeout)?;
        let options = result
            .get("configOptions")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                AcpError::Protocol("session/set_config_option missing configOptions".into())
            })?;
        Ok(parse_config_options(options))
    }

    pub fn session_load(
        &mut self,
        session_id: &str,
        cwd: &str,
        mcp_servers: &[McpServerSpec],
        timeout: Duration,
    ) -> Result<SessionInfo, AcpError> {
        let servers: Vec<Value> = mcp_servers.iter().map(McpServerSpec::to_json).collect();
        let params = json!({"sessionId": session_id, "cwd": cwd, "mcpServers": servers});
        let result = self.request("session/load", params, timeout)?;
        parse_session_info(&result, Some(session_id))
    }

    pub fn prompt(
        &mut self,
        session_id: &str,
        text: &str,
        timeout: Duration,
    ) -> Result<String, AcpError> {
        let params = json!({
            "sessionId": session_id,
            "prompt": [{"type": "text", "text": text}]
        });
        let result = self.request("session/prompt", params, timeout)?;
        Ok(result
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string())
    }

    pub fn cancel(&mut self, session_id: &str) {
        self.notify("session/cancel", json!({"sessionId": session_id}));
    }

    pub fn close_session(&mut self, session_id: &str, timeout: Duration) -> Result<(), AcpError> {
        self.request("session/close", json!({"sessionId": session_id}), timeout)?;
        Ok(())
    }

    pub fn stderr_tail(&self) -> Vec<String> {
        self.stderr_tail.lock().unwrap().iter().cloned().collect()
    }

    pub fn stop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut map = self.pending.lock().unwrap();
        for (_, tx) in map.drain() {
            let _ = tx.send(Err(AcpError::Closed));
        }
    }
}

impl Drop for AcpConnection {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn parse_session_info(
    result: &Value,
    fallback_session_id: Option<&str>,
) -> Result<SessionInfo, AcpError> {
    let session_id = result
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| fallback_session_id.map(str::to_string))
        .ok_or_else(|| AcpError::Protocol("session response missing sessionId".into()))?;
    let modes = result.get("modes").and_then(Value::as_object).map(|modes| {
        let current_mode_id = modes
            .get("currentModeId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let available_modes = modes
            .get("availableModes")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        SessionModes {
            current_mode_id,
            available_modes,
        }
    });
    let config_options = result
        .get("configOptions")
        .and_then(Value::as_array)
        .map(|items| parse_config_options(items))
        .unwrap_or_default();
    Ok(SessionInfo {
        session_id,
        modes,
        config_options,
    })
}

fn parse_config_options(items: &[Value]) -> Vec<SessionConfigOption> {
    items.iter().filter_map(parse_config_option).collect()
}

fn parse_config_option(item: &Value) -> Option<SessionConfigOption> {
    let id = item.get("id")?.as_str()?.to_string();
    let name = item.get("name")?.as_str()?.to_string();
    let category = item
        .get("category")
        .and_then(Value::as_str)
        .map(str::to_string);
    let kind = match item.get("type")?.as_str()? {
        "select" => {
            let current = item.get("currentValue")?.as_str()?.to_string();
            let values = parse_select_values(item.get("options")?);
            SessionConfigOptionKind::Select { current, values }
        }
        "boolean" => {
            let current = item.get("currentValue")?.as_bool()?;
            SessionConfigOptionKind::Boolean { current }
        }
        _ => return None,
    };
    Some(SessionConfigOption {
        id,
        name,
        category,
        kind,
    })
}

fn parse_select_values(value: &Value) -> Vec<String> {
    let mut values = Vec::new();
    let Some(items) = value.as_array() else {
        return values;
    };
    for item in items {
        if let Some(group_options) = item.get("options").and_then(Value::as_array) {
            for option in group_options {
                if let Some(value) = option.get("value").and_then(Value::as_str) {
                    values.push(value.to_string());
                }
            }
        } else if let Some(value) = item.get("value").and_then(Value::as_str) {
            values.push(value.to_string());
        }
    }
    values
}

impl SessionConfigValue {
    pub fn describe(&self) -> String {
        match self {
            SessionConfigValue::Select(value) => value.clone(),
            SessionConfigValue::Boolean(value) => value.to_string(),
        }
    }
}

fn write_frame(stdin: &Arc<Mutex<ChildStdin>>, value: &Value) -> Result<(), AcpError> {
    let mut text = serde_json::to_string(value)
        .map_err(|e| AcpError::Protocol(format!("serialize frame: {e}")))?;
    text.push('\n');
    let mut guard = stdin.lock().unwrap();
    guard
        .write_all(text.as_bytes())
        .and_then(|()| guard.flush())
        .map_err(|_| AcpError::Closed)
}

fn handle_incoming(
    value: Value,
    permission: PermissionPolicy,
    stdin: &Arc<Mutex<ChildStdin>>,
    pending: &Pending,
    closed: &Arc<AtomicBool>,
    updates: &Arc<Mutex<VecDeque<SessionUpdate>>>,
    on_update: Option<&Arc<dyn Fn() + Send + Sync>>,
) {
    let method = value.get("method").and_then(Value::as_str);
    let id = value.get("id").cloned();
    match (method, id) {
        (Some(method), Some(id)) if !id.is_null() => {
            let params = value.get("params").cloned().unwrap_or(Value::Null);
            let (result, error) = if method == "session/request_permission" {
                (Some(answer_permission(&params, permission)), None)
            } else {
                (
                    None,
                    Some(json!({"code": -32601, "message": format!("method not found: {method}")})),
                )
            };
            let mut response = json!({"jsonrpc": "2.0", "id": id});
            if let Some(result) = result {
                response["result"] = result;
            }
            if let Some(error) = error {
                response["error"] = error;
            }
            let _ = write_frame(stdin, &response);
        }
        (Some(method), _) if method == "session/update" => {
            let params = value.get("params").cloned().unwrap_or(Value::Null);
            if let Some(update) = parse_session_update(&params) {
                updates.lock().unwrap().push_back(update);
                if let Some(on_update) = on_update {
                    on_update();
                }
            }
        }
        (Some(_), _) => {}
        (None, Some(id)) => {
            let Some(key) = id.as_u64() else {
                return;
            };
            let Some(tx) = pending.lock().unwrap().remove(&key) else {
                return;
            };
            let outcome = if let Some(error) = value.get("error") {
                let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603);
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("agent error")
                    .to_string();
                Err(AcpError::Rpc { code, message })
            } else if closed.load(Ordering::SeqCst) {
                Err(AcpError::Closed)
            } else {
                Ok(value.get("result").cloned().unwrap_or(Value::Null))
            };
            let _ = tx.send(outcome);
        }
        _ => {}
    }
}

fn parse_session_update(params: &Value) -> Option<SessionUpdate> {
    let session_id = params.get("sessionId")?.as_str()?.to_string();
    let update = params.get("update")?;
    match update.get("sessionUpdate")?.as_str()? {
        "current_mode_update" => {
            let mode_id = update.get("currentModeId")?.as_str()?.to_string();
            Some(SessionUpdate::CurrentMode {
                session_id,
                mode_id,
            })
        }
        "config_option_update" => {
            let items = update.get("configOptions")?.as_array()?;
            Some(SessionUpdate::ConfigOptions {
                session_id,
                config_options: parse_config_options(items),
            })
        }
        _ => None,
    }
}

fn answer_permission(params: &Value, policy: PermissionPolicy) -> Value {
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let prefix = match policy {
        PermissionPolicy::Allow => "allow",
        PermissionPolicy::Reject => "reject",
    };
    let kind_of = |option: &Value| {
        option
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let picked = options
        .iter()
        .find(|option| kind_of(option).starts_with(prefix))
        .or_else(|| options.iter().find(|o| kind_of(o).starts_with("allow")))
        .or_else(|| options.first());
    match picked.and_then(|option| option.get("optionId").and_then(Value::as_str)) {
        Some(option_id) => json!({
            "outcome": {"outcome": "selected", "optionId": option_id}
        }),
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_answer_picks_by_policy() {
        let params = json!({
            "options": [
                {"optionId": "allow-once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject-once", "name": "Reject", "kind": "reject_once"}
            ]
        });
        assert_eq!(
            answer_permission(&params, PermissionPolicy::Allow),
            json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}})
        );
        assert_eq!(
            answer_permission(&params, PermissionPolicy::Reject),
            json!({"outcome": {"outcome": "selected", "optionId": "reject-once"}})
        );
        assert_eq!(
            answer_permission(&json!({}), PermissionPolicy::Allow),
            json!({"outcome": {"outcome": "cancelled"}})
        );
    }

    #[test]
    fn parses_session_config_update_notifications() {
        assert_eq!(
            parse_session_update(&json!({
                "sessionId": "s1",
                "update": {"sessionUpdate": "current_mode_update", "currentModeId": "plan"}
            })),
            Some(SessionUpdate::CurrentMode {
                session_id: "s1".into(),
                mode_id: "plan".into()
            })
        );
        assert_eq!(
            parse_session_update(&json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": [{
                        "id": "trace",
                        "name": "Trace",
                        "type": "boolean",
                        "currentValue": true
                    }]
                }
            })),
            Some(SessionUpdate::ConfigOptions {
                session_id: "s1".into(),
                config_options: vec![SessionConfigOption {
                    id: "trace".into(),
                    name: "Trace".into(),
                    category: None,
                    kind: SessionConfigOptionKind::Boolean { current: true }
                }]
            })
        );
        assert_eq!(
            parse_session_update(&json!({
                "sessionId": "s1",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hi"}}
            })),
            None
        );
    }

    #[test]
    fn mcp_spec_json_shape() {
        let spec = McpServerSpec {
            name: "ccb".into(),
            command: "/bin/ccb-mcp-stdio".into(),
            args: vec!["--flag".into()],
            env: vec![("A".into(), "1".into())],
        };
        assert_eq!(
            spec.to_json(),
            json!({
                "name": "ccb",
                "command": "/bin/ccb-mcp-stdio",
                "args": ["--flag"],
                "env": [{"name": "A", "value": "1"}]
            })
        );
    }
}
