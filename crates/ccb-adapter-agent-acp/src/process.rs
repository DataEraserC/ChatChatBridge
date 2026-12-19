//! 独立 ACP Agent 适配器进程：读取自己的配置，向宿主注册虚拟房间与 MCP 身份，
//! 通过 `adapter_wire` 接收投递并转交 ACP worker。

use crate::acp::{McpServerSpec, PermissionPolicy};
use crate::adapter::{AcpAgentAdapter, AgentAdapterConfig};
use crate::session::SharedAgentSessionStore;
use crate::sqlite_session::SqliteAgentSessionStore;
use ccb_proto::adapter_wire::{
    ADAPTER_WIRE_VERSION, AdapterToHost, HostToAdapter, SenderBinding, WireResult,
};
use ccb_proto::ids::{AdapterId, RoomId, SenderId};
use ccb_proto::port::{DeliverOutcome, DeliverRequest};
use ccb_proto::room::Room;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MCP_ENDPOINT_ENV: &str = "CCB_GATEWAY_MCP_ENDPOINT";
const MCP_TOKEN_ENV: &str = "CCB_GATEWAY_MCP_TOKEN";

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentPermission {
    #[default]
    Allow,
    Reject,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessConfig {
    pub adapter_id: String,
    pub room_id: String,
    pub sender_id: String,
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub permission: AgentPermission,
    #[serde(default)]
    pub mcp_command: Option<String>,
    #[serde(default = "default_session_db_path")]
    pub session_db_path: String,
    #[serde(default)]
    pub initialize_timeout_secs: Option<u64>,
    #[serde(default)]
    pub session_timeout_secs: Option<u64>,
    #[serde(default)]
    pub prompt_timeout_secs: Option<u64>,
}

fn default_session_db_path() -> String {
    "state/agent_sessions.sqlite3".into()
}

impl ProcessConfig {
    pub fn from_toml_str(input: &str) -> Result<Self, String> {
        toml::from_str(input).map_err(|error| format!("invalid agent adapter config: {error}"))
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("read agent adapter config {}: {error}", path.display()))?;
        Self::from_toml_str(&text)
    }

    fn validate(&self) -> Result<(), String> {
        if self.adapter_id.trim().is_empty() {
            return Err("adapter_id must not be empty".into());
        }
        if self.room_id.trim().is_empty() {
            return Err("room_id must not be empty".into());
        }
        if self.sender_id.trim().is_empty() {
            return Err("sender_id must not be empty".into());
        }
        if self.argv.is_empty() || self.argv[0].trim().is_empty() {
            return Err("argv must contain the ACP agent command".into());
        }
        if self.session_db_path.trim().is_empty() {
            return Err("session_db_path must not be empty".into());
        }
        Ok(())
    }
}

#[derive(Clone)]
struct SharedWriter(Arc<Mutex<BufWriter<io::Stdout>>>);

impl SharedWriter {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(BufWriter::new(io::stdout()))))
    }

    fn send(&self, message: &AdapterToHost) -> io::Result<()> {
        let mut writer = self
            .0
            .lock()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "adapter stdout writer poisoned"))?;
        send(&mut *writer, message)
    }
}

pub fn run(config: ProcessConfig) -> Result<(), String> {
    config.validate()?;
    let endpoint = required_env(MCP_ENDPOINT_ENV)?;
    let token = required_env(MCP_TOKEN_ENV)?;

    let store = SqliteAgentSessionStore::open(&config.session_db_path)?;
    let session_store: SharedAgentSessionStore = Arc::new(store);

    let mut adapter_config = AgentAdapterConfig::with_default_timeouts(
        config.room_id.clone(),
        config.sender_id.clone(),
        config.argv.clone(),
    );
    adapter_config.cwd = config.cwd.as_ref().map(PathBuf::from);
    adapter_config.envs = config
        .env
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    adapter_config.permission = match config.permission {
        AgentPermission::Allow => PermissionPolicy::Allow,
        AgentPermission::Reject => PermissionPolicy::Reject,
    };
    if let Some(secs) = config.initialize_timeout_secs {
        adapter_config.initialize_timeout = Duration::from_secs(secs);
    }
    if let Some(secs) = config.session_timeout_secs {
        adapter_config.session_timeout = Duration::from_secs(secs);
    }
    if let Some(secs) = config.prompt_timeout_secs {
        adapter_config.prompt_timeout = Duration::from_secs(secs);
    }
    let mut mcp_env = adapter_config.envs.clone();
    mcp_env.push(("CCB_MCP_ENDPOINT".into(), endpoint));
    mcp_env.push(("CCB_MCP_TOKEN".into(), token));
    mcp_env.push(("CCB_AGENT_ROOM_ID".into(), config.room_id.clone()));
    mcp_env.push(("CCB_AGENT_SENDER_ID".into(), config.sender_id.clone()));
    adapter_config.mcp_server = Some(McpServerSpec {
        name: "ccb".into(),
        command: config
            .mcp_command
            .clone()
            .unwrap_or_else(default_mcp_command),
        args: Vec::new(),
        env: mcp_env,
    });

    let adapter_id = AdapterId::new(config.adapter_id);
    let room_id = RoomId::new(config.room_id);
    let sender_id = SenderId::new(config.sender_id);
    let writer = SharedWriter::new();
    writer
        .send(&AdapterToHost::Register {
            version: ADAPTER_WIRE_VERSION,
            adapter_id: adapter_id.clone(),
            rooms: vec![Room::new(room_id.clone(), adapter_id)],
            senders: vec![SenderBinding {
                room_id: room_id.clone(),
                sender_id,
            }],
        })
        .map_err(|error| format!("send register: {error}"))?;

    let log_writer = writer.clone();
    let log = Arc::new(move |message: &str| {
        let _ = log_writer.send(&AdapterToHost::Log {
            message: message.to_string(),
        });
    });
    let update_writer = writer.clone();
    let update = Arc::new(move |request: &DeliverRequest, outcome: DeliverOutcome| {
        let _ = update_writer.send(&AdapterToHost::DeliveryUpdate {
            message_id: request.message_id.clone(),
            target_room_id: request.target_room_id.clone(),
            outcome,
        });
    });
    let adapter = AcpAgentAdapter::start_with_events(adapter_config, session_store, log, update);

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| format!("read host message: {error}"))?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let message: HostToAdapter = serde_json::from_str(trimmed)
            .map_err(|error| format!("decode host message {trimmed}: {error}"))?;
        match message {
            HostToAdapter::Deliver {
                request_id,
                request,
            } => {
                let outcome: DeliverOutcome = adapter.push(request);
                writer
                    .send(&AdapterToHost::DeliverResult {
                        request_id,
                        result: WireResult::Ok { value: outcome },
                    })
                    .map_err(|error| format!("send deliver result: {error}"))?;
            }
            HostToAdapter::IngestResult { .. } => {}
            HostToAdapter::Shutdown => break,
        }
    }
    adapter.shutdown();
    Ok(())
}

fn required_env(name: &str) -> Result<String, String> {
    let value = std::env::var(name).map_err(|_| format!("{name} is not set by the gateway"))?;
    if value.trim().is_empty() {
        return Err(format!("{name} must not be empty"));
    }
    Ok(value)
}

fn default_mcp_command() -> String {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("ccb-mcp-stdio");
            if sibling.exists() {
                return sibling.to_string_lossy().into_owned();
            }
            if let Some(parent) = dir.parent() {
                let sibling = parent.join("ccb-mcp-stdio");
                if sibling.exists() {
                    return sibling.to_string_lossy().into_owned();
                }
            }
        }
    }
    "ccb-mcp-stdio".into()
}

fn send(out: &mut impl Write, message: &AdapterToHost) -> io::Result<()> {
    let line = serde_json::to_string(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    writeln!(out, "{line}")?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example_config_and_rejects_unknown_fields() {
        let config =
            ProcessConfig::from_toml_str(include_str!("../../../deploy/agent-acp.example.toml"))
                .unwrap();
        config.validate().unwrap();
        assert_eq!(config.adapter_id, "doubao");
        assert_eq!(config.room_id, "agent:doubao/room-1");
        assert_eq!(config.sender_id, "doubao");
        assert_eq!(config.session_db_path, "state/agent_sessions.sqlite3");
        let error = ProcessConfig::from_toml_str(
            r#"
adapter_id = "doubao"
room_id = "agent:doubao/room-1"
sender_id = "doubao"
argv = ["agent"]
unknown_field = 1
"#,
        )
        .unwrap_err();
        assert!(error.contains("unknown field"), "{error}");
    }

    #[test]
    fn validates_required_identity_fields() {
        let mut config = ProcessConfig {
            adapter_id: "doubao".into(),
            room_id: "agent:doubao/room-1".into(),
            sender_id: "doubao".into(),
            argv: vec!["agent".into()],
            cwd: None,
            env: BTreeMap::new(),
            permission: AgentPermission::Allow,
            mcp_command: None,
            session_db_path: "state/agent_sessions.sqlite3".into(),
            initialize_timeout_secs: None,
            session_timeout_secs: None,
            prompt_timeout_secs: None,
        };
        config.validate().unwrap();
        config.sender_id.clear();
        assert!(config.validate().unwrap_err().contains("sender_id"));
        config.sender_id = "doubao".into();
        config.argv.clear();
        assert!(config.validate().unwrap_err().contains("argv"));
    }
}
