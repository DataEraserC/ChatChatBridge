//! 组合根：core + extension + OneBot 平台适配器 + ACP agent 适配器 + MCP 回连入口。
//!
//! 单线程主循环：`tick` 轮询平台入站 → 入站管线/指令 → 处理 MCP 子进程的回连请求
//! → flush outbox（平台发送 + agent push）。

mod adapter_process;

use adapter_process::{AdapterEvent, ExternalAdapter};
use ccb_adapter_agent_acp::acp::{McpServerSpec, PermissionPolicy};
use ccb_adapter_agent_acp::adapter::{AcpAgentAdapter, AgentAdapterConfig};
use ccb_adapter_agent_acp::session::SharedAgentSessionStore;
use ccb_adapter_agent_acp::sqlite_session::SqliteAgentSessionStore;
use ccb_adapter_onebot::client::{OneBotClient, SEND_TIMEOUT};
use ccb_adapter_onebot::event::parse_event;
use ccb_core::bridge::Bridge;
use ccb_core::render::CanonicalRenderer;
use ccb_extension::approval::approval_command_handler;
use ccb_extension::bootstrap::{BootstrapConfig, PermissionMode};
use ccb_extension::bus::{ActionBus, ActionResult};
use ccb_extension::commands::{CommandEngine, CommandOutcome};
use ccb_extension::permission::PermissionService;
use ccb_extension::registry::ToolRegistry;
use ccb_extension::runtime::Runtime;
use ccb_extension::send::{CCB_DISPATCH, CCB_SEND, register_builtin_descriptors};
use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::adapter_wire::{AdapterToHost, WireResult};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{ActionId, AdapterId, MergedRoomId, RoomId, SenderId};
use ccb_proto::port::{DeliverOutcome, DeliverRequest, PortError};
use ccb_proto::room::{MergedRoom, Room, SenderRef};
use ccb_proto::tool::ToolDescriptor;
use ccb_store::SqliteStore;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    #[serde(default = "default_bridge_id")]
    pub bridge_id: String,
    #[serde(default)]
    pub rooms: Vec<RoomConfig>,
    #[serde(default)]
    pub merged_rooms: Vec<MergedRoomConfig>,
    #[serde(default)]
    pub onebot: Option<OneBotConfig>,
    #[serde(default)]
    pub agents: Vec<AgentConfig>,
    #[serde(default)]
    pub adapters: Vec<AdapterProcessConfig>,
    #[serde(default)]
    pub mcp_listen: Option<String>,
    #[serde(default)]
    pub mcp_command: Option<String>,
    #[serde(default = "default_poll_ms")]
    pub poll_interval_ms: u64,
    #[serde(default = "default_flush_ms")]
    pub flush_interval_ms: u64,
    #[serde(default = "default_database_path")]
    pub database_path: String,
    #[serde(default = "default_agent_sessions_path")]
    pub agent_sessions_path: String,
}

fn default_bridge_id() -> String {
    "bridge-1".into()
}

fn default_database_path() -> String {
    "state/ccb.sqlite3".into()
}

fn default_agent_sessions_path() -> String {
    "state/agent_sessions.sqlite3".into()
}

fn default_poll_ms() -> u64 {
    50
}

fn default_flush_ms() -> u64 {
    1000
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            bridge_id: default_bridge_id(),
            rooms: Vec::new(),
            merged_rooms: Vec::new(),
            onebot: None,
            agents: Vec::new(),
            adapters: Vec::new(),
            mcp_listen: None,
            mcp_command: None,
            poll_interval_ms: default_poll_ms(),
            flush_interval_ms: default_flush_ms(),
            database_path: default_database_path(),
            agent_sessions_path: default_agent_sessions_path(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomConfig {
    pub id: String,
    pub adapter_id: String,
    #[serde(default)]
    pub capabilities: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergedRoomConfig {
    pub id: String,
    pub rooms: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OneBotConfig {
    pub url: String,
    #[serde(default = "default_onebot_account")]
    pub account: String,
    #[serde(default = "default_onebot_adapter")]
    pub adapter_id: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub send_timeout_ms: Option<u64>,
}

fn default_onebot_account() -> String {
    "qq".into()
}

fn default_onebot_adapter() -> String {
    "qq".into()
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentPermission {
    #[default]
    Allow,
    Reject,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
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
    pub initialize_timeout_secs: Option<u64>,
    #[serde(default)]
    pub session_timeout_secs: Option<u64>,
    #[serde(default)]
    pub prompt_timeout_secs: Option<u64>,
}

impl GatewayConfig {
    pub fn from_toml_str(input: &str) -> Result<Self, String> {
        toml::from_str(input).map_err(|e| format!("invalid gateway config: {e}"))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterProcessConfig {
    pub adapter_id: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub startup_timeout_secs: Option<u64>,
    #[serde(default)]
    pub deliver_timeout_secs: Option<u64>,
}

struct OneBotLink {
    adapter_id: String,
    account: String,
    url: String,
    token: Option<String>,
    timeout: Duration,
    client: Option<OneBotClient>,
    next_connect: Instant,
}

impl OneBotLink {
    fn new(config: &OneBotConfig) -> Self {
        Self {
            adapter_id: config.adapter_id.clone(),
            account: config.account.clone(),
            url: config.url.clone(),
            token: config.token.clone(),
            timeout: config
                .send_timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(SEND_TIMEOUT),
            client: None,
            next_connect: Instant::now(),
        }
    }

    fn ensure_client(&mut self, wait: Duration) -> Option<&mut OneBotClient> {
        if self.client.is_none() {
            let now = Instant::now();
            if now < self.next_connect {
                std::thread::sleep(wait);
                return None;
            }
            match OneBotClient::connect(&self.url, self.token.as_deref()) {
                Ok(client) => {
                    self.client = Some(client);
                    eprintln!("ccb-gateway: onebot connected to {}", self.url);
                }
                Err(error) => {
                    eprintln!("ccb-gateway: onebot connect failed: {error}");
                    self.next_connect = Instant::now() + Duration::from_secs(1);
                    std::thread::sleep(wait);
                    return None;
                }
            }
        }
        self.client.as_mut()
    }

    fn poll(&mut self, wait: Duration) -> Vec<Value> {
        let events = match self.ensure_client(wait) {
            Some(client) => client.poll_events(wait),
            None => Vec::new(),
        };
        if self.client.as_ref().is_some_and(OneBotClient::is_closed) {
            eprintln!("ccb-gateway: onebot connection closed");
            self.client = None;
            self.next_connect = Instant::now() + Duration::from_millis(500);
        }
        events
    }

    fn deliver(
        &mut self,
        request: DeliverRequest,
        wait: Duration,
    ) -> Result<DeliverOutcome, PortError> {
        let timeout = self.timeout;
        let Some(client) = self.ensure_client(wait) else {
            return Err(PortError {
                code: ErrorCode::Internal,
                message: "onebot is not connected".into(),
                retryable: true,
            });
        };
        let outcome = client.deliver(request, timeout);
        if client.is_closed() {
            self.client = None;
            self.next_connect = Instant::now() + Duration::from_millis(500);
        }
        outcome
    }
}

pub struct Gateway {
    runtime: Runtime<SqliteStore>,
    engine: CommandEngine,
    onebot: Option<OneBotLink>,
    agents: BTreeMap<String, AcpAgentAdapter>,
    external_adapters: BTreeMap<String, ExternalAdapter>,
    agent_senders: HashMap<String, String>,
    mcp_listener: TcpListener,
    mcp_endpoint: String,
    mcp_token: String,
    action_seq: u64,
    poll_interval: Duration,
    flush_interval: Duration,
    last_flush: Instant,
}

impl Gateway {
    pub fn new(config: GatewayConfig, bootstrap: &BootstrapConfig) -> Result<Self, String> {
        let store = SqliteStore::open(&config.database_path)
            .map_err(|error| format!("open database {}: {error}", config.database_path))?;
        let agent_sessions =
            SqliteAgentSessionStore::open(&config.agent_sessions_path).map_err(|error| {
                format!(
                    "open agent session database {}: {error}",
                    config.agent_sessions_path
                )
            })?;
        let session_store: SharedAgentSessionStore = Arc::new(agent_sessions);
        let mut bridge = Bridge::new(config.bridge_id.clone(), store, Box::new(CanonicalRenderer));
        let mut registered_rooms: BTreeMap<String, String> = BTreeMap::new();
        for room in &config.rooms {
            let mut built = Room::new(
                RoomId::new(room.id.clone()),
                AdapterId::new(room.adapter_id.clone()),
            );
            built.capabilities = room.capabilities.clone();
            bridge.register_room(built);
            registered_rooms.insert(room.id.clone(), room.adapter_id.clone());
        }
        for agent in &config.agents {
            if let Some(existing) = registered_rooms.get(&agent.room_id)
                && existing != &agent.adapter_id
            {
                return Err(format!(
                    "agent room {} already configured with adapter {existing}",
                    agent.room_id
                ));
            }
            if !registered_rooms.contains_key(&agent.room_id) {
                bridge.register_room(Room::new(
                    RoomId::new(agent.room_id.clone()),
                    AdapterId::new(agent.adapter_id.clone()),
                ));
                registered_rooms.insert(agent.room_id.clone(), agent.adapter_id.clone());
            }
        }
        let mut external_adapters = BTreeMap::new();
        for adapter_config in &config.adapters {
            if adapter_config.adapter_id.is_empty() {
                return Err("adapter adapter_id must not be empty".into());
            }
            let duplicate_agent = config
                .agents
                .iter()
                .any(|agent| agent.adapter_id == adapter_config.adapter_id);
            let duplicate_onebot = config
                .onebot
                .as_ref()
                .is_some_and(|onebot| onebot.adapter_id == adapter_config.adapter_id);
            if external_adapters.contains_key(&adapter_config.adapter_id)
                || duplicate_agent
                || duplicate_onebot
            {
                return Err(format!(
                    "duplicate adapter_id {}",
                    adapter_config.adapter_id
                ));
            }
            let startup_timeout =
                Duration::from_secs(adapter_config.startup_timeout_secs.unwrap_or(5));
            let deliver_timeout =
                Duration::from_secs(adapter_config.deliver_timeout_secs.unwrap_or(10));
            let mut started =
                ExternalAdapter::start(adapter_config, startup_timeout, deliver_timeout)?;
            for room in &started.rooms {
                if let Some(existing) = registered_rooms.get(room.id.as_str())
                    && existing != room.adapter_id.as_str()
                {
                    started.adapter.shutdown();
                    return Err(format!(
                        "adapter room {} already configured with adapter {existing}",
                        room.id
                    ));
                }
                bridge.register_room(room.clone());
                registered_rooms.insert(
                    room.id.as_str().to_string(),
                    room.adapter_id.as_str().to_string(),
                );
            }
            external_adapters.insert(adapter_config.adapter_id.clone(), started.adapter);
        }
        for merged in &config.merged_rooms {
            let merged_id = MergedRoomId::new(merged.id.clone());
            bridge.register_merged_room(MergedRoom {
                id: merged_id.clone(),
            });
            for room_id in &merged.rooms {
                bridge
                    .link_room(merged_id.clone(), RoomId::new(room_id.clone()))
                    .map_err(|e| format!("merged room {}: {}", merged.id, e.message))?;
            }
        }

        let mut registry = ToolRegistry::new();
        register_builtin_descriptors(&mut registry)
            .map_err(|e| format!("register builtin tools: {e}"))?;
        let bus = ActionBus::new(registry, PermissionService::from_bootstrap(bootstrap));
        let mut runtime = Runtime::new(bridge, bus);

        let engine = build_command_engine(&mut runtime, bootstrap)?;

        let listen = config
            .mcp_listen
            .clone()
            .unwrap_or_else(|| "127.0.0.1:0".to_string());
        let mcp_listener =
            TcpListener::bind(&listen).map_err(|e| format!("bind mcp endpoint {listen}: {e}"))?;
        mcp_listener
            .set_nonblocking(true)
            .map_err(|e| format!("set mcp listener nonblocking: {e}"))?;
        let mcp_endpoint = mcp_listener
            .local_addr()
            .map_err(|e| format!("mcp endpoint local_addr: {e}"))?
            .to_string();
        let mcp_token = generate_token();

        let mcp_command = config
            .mcp_command
            .clone()
            .unwrap_or_else(default_mcp_command);

        let mut agents = BTreeMap::new();
        let mut agent_senders = HashMap::new();
        for agent in &config.agents {
            if agents.contains_key(&agent.adapter_id) {
                return Err(format!("duplicate agent adapter_id {}", agent.adapter_id));
            }
            let mut adapter_config = AgentAdapterConfig::with_default_timeouts(
                agent.room_id.clone(),
                agent.sender_id.clone(),
                agent.argv.clone(),
            );
            adapter_config.cwd = agent.cwd.as_ref().map(PathBuf::from);
            adapter_config.envs = agent
                .env
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            adapter_config.permission = match agent.permission {
                AgentPermission::Allow => PermissionPolicy::Allow,
                AgentPermission::Reject => PermissionPolicy::Reject,
            };
            if let Some(secs) = agent.initialize_timeout_secs {
                adapter_config.initialize_timeout = Duration::from_secs(secs);
            }
            if let Some(secs) = agent.session_timeout_secs {
                adapter_config.session_timeout = Duration::from_secs(secs);
            }
            if let Some(secs) = agent.prompt_timeout_secs {
                adapter_config.prompt_timeout = Duration::from_secs(secs);
            }
            let mut mcp_env = adapter_config.envs.clone();
            mcp_env.push(("CCB_MCP_ENDPOINT".into(), mcp_endpoint.clone()));
            mcp_env.push(("CCB_MCP_TOKEN".into(), mcp_token.clone()));
            mcp_env.push(("CCB_AGENT_ROOM_ID".into(), agent.room_id.clone()));
            mcp_env.push(("CCB_AGENT_SENDER_ID".into(), agent.sender_id.clone()));
            adapter_config.mcp_server = Some(McpServerSpec {
                name: "ccb".into(),
                command: mcp_command.clone(),
                args: Vec::new(),
                env: mcp_env,
            });
            let log = Arc::new(|message: &str| eprintln!("ccb-gateway: {message}"));
            let adapter =
                AcpAgentAdapter::start_with_log(adapter_config, session_store.clone(), log);
            agents.insert(agent.adapter_id.clone(), adapter);
            agent_senders.insert(agent.room_id.clone(), agent.sender_id.clone());
        }

        let onebot = config.onebot.as_ref().map(OneBotLink::new);
        let poll_interval = Duration::from_millis(config.poll_interval_ms.max(1));
        let flush_interval = Duration::from_millis(config.flush_interval_ms.max(1));

        Ok(Self {
            runtime,
            engine,
            onebot,
            agents,
            external_adapters,
            agent_senders,
            mcp_listener,
            mcp_endpoint,
            mcp_token,
            action_seq: 0,
            poll_interval,
            flush_interval,
            last_flush: Instant::now(),
        })
    }

    pub fn mcp_endpoint(&self) -> &str {
        &self.mcp_endpoint
    }

    pub fn runtime(&self) -> &Runtime<SqliteStore> {
        &self.runtime
    }

    /// 跑一轮主循环。`poll_timeout` 用于等待平台入站事件（有事件会提前返回）。
    pub fn tick(&mut self, poll_timeout: Duration) -> Result<(), String> {
        let mut dirty = false;
        let events = match &mut self.onebot {
            Some(link) => link.poll(poll_timeout),
            None => {
                std::thread::sleep(poll_timeout);
                Vec::new()
            }
        };
        if !events.is_empty() {
            dirty = true;
            let account = self
                .onebot
                .as_ref()
                .map(|link| link.account.clone())
                .unwrap_or_default();
            for event in events {
                match parse_event(&event, &account) {
                    Ok(Some(parsed)) => {
                        let log_room = parsed.envelope.room_id.clone();
                        let log_sender = parsed.envelope.sender_id.clone();
                        eprintln!(
                            "ccb-gateway: inbound onebot room={log_room} sender={log_sender}"
                        );
                        match self
                            .runtime
                            .ingest_with_commands(&self.engine, parsed.envelope)
                        {
                            Ok(outcome) => {
                                if let Some(CommandOutcome::Failed { command, error }) =
                                    outcome.command.command
                                {
                                    eprintln!(
                                        "ccb-gateway: command /{command} failed: {:?} {}",
                                        error.code, error.message
                                    );
                                }
                            }
                            Err(error) => {
                                eprintln!(
                                    "ccb-gateway: ingest failed: {:?} {}",
                                    error.code, error.message
                                );
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => eprintln!("ccb-gateway: bad onebot event: {error}"),
                }
            }
        }

        if self.poll_external_adapters() {
            dirty = true;
        }

        if self.serve_mcp() {
            dirty = true;
        }

        if dirty || self.last_flush.elapsed() >= self.flush_interval {
            self.flush_outbox();
            self.last_flush = Instant::now();
        }
        Ok(())
    }

    pub fn run(&mut self) -> Result<(), String> {
        loop {
            self.tick(self.poll_interval)?;
        }
    }

    pub fn shutdown(self) {
        let Self {
            agents,
            mut onebot,
            mut external_adapters,
            ..
        } = self;
        drop(agents);
        for (_, adapter) in external_adapters.iter_mut() {
            adapter.shutdown();
        }
        if let Some(link) = onebot.as_mut() {
            link.client.take();
        }
    }

    fn poll_external_adapters(&mut self) -> bool {
        let adapter_ids: Vec<String> = self.external_adapters.keys().cloned().collect();
        let mut dirty = false;
        for adapter_id in adapter_ids {
            let events = match self.external_adapters.get_mut(&adapter_id) {
                Some(adapter) => adapter.poll(),
                None => Vec::new(),
            };
            for event in events {
                match event {
                    AdapterEvent::Message(AdapterToHost::Ingest {
                        request_id,
                        envelope,
                    }) => {
                        let log_room = envelope.room_id.clone();
                        let log_sender = envelope.sender_id.clone();
                        eprintln!(
                            "ccb-gateway: inbound adapter={adapter_id} room={log_room} sender={log_sender}"
                        );
                        let result = match self.runtime.ingest_with_commands(&self.engine, envelope)
                        {
                            Ok(outcome) => {
                                if let Some(CommandOutcome::Failed { command, error }) =
                                    &outcome.command.command
                                {
                                    eprintln!(
                                        "ccb-gateway: command /{command} failed: {:?} {}",
                                        error.code, error.message
                                    );
                                }
                                WireResult::Ok {
                                    value: outcome.command.ingest,
                                }
                            }
                            Err(error) => {
                                eprintln!(
                                    "ccb-gateway: ingest failed: {:?} {}",
                                    error.code, error.message
                                );
                                WireResult::Err {
                                    error: PortError {
                                        code: error.code,
                                        message: error.message,
                                        retryable: false,
                                    },
                                }
                            }
                        };
                        dirty = true;
                        if let Some(adapter) = self.external_adapters.get_mut(&adapter_id)
                            && let Err(error) = adapter.send_ingest_result(request_id, result)
                        {
                            eprintln!(
                                "ccb-gateway: adapter {adapter_id}: {:?} {}",
                                error.code, error.message
                            );
                        }
                    }
                    AdapterEvent::Message(AdapterToHost::Log { message }) => {
                        eprintln!("ccb-gateway: adapter {adapter_id}: {message}");
                    }
                    AdapterEvent::Message(AdapterToHost::Register { .. }) => {
                        eprintln!("ccb-gateway: adapter {adapter_id} sent duplicate register");
                    }
                    AdapterEvent::Message(AdapterToHost::DeliverResult { .. }) => {
                        eprintln!(
                            "ccb-gateway: adapter {adapter_id} sent unexpected deliver result"
                        );
                    }
                    AdapterEvent::Error(error) => {
                        eprintln!("ccb-gateway: adapter {adapter_id}: {error}");
                    }
                    AdapterEvent::Exited => {
                        eprintln!("ccb-gateway: adapter {adapter_id} exited");
                    }
                }
            }
        }
        dirty
    }

    fn serve_mcp(&mut self) -> bool {
        let mut called = false;
        loop {
            match self.mcp_listener.accept() {
                Ok((stream, _)) => {
                    if self.handle_mcp_connection(stream) {
                        called = true;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        called
    }

    fn handle_mcp_connection(&mut self, mut stream: TcpStream) -> bool {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let request = {
            let mut line = String::new();
            let mut reader = BufReader::new(&mut stream);
            if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                return false;
            }
            match serde_json::from_str::<Value>(line.trim()) {
                Ok(value) => value,
                Err(error) => {
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": {"code": "bad_request", "message": format!("bad json: {error}")}
                    });
                    let _ = stream.write_all(format!("{response}\n").as_bytes());
                    return false;
                }
            }
        };
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let params = request.get("params").cloned().unwrap_or(Value::Null);
        let token_ok =
            request.get("token").and_then(Value::as_str) == Some(self.mcp_token.as_str());
        let mut called = false;
        let response = if !token_ok {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": "unauthorized", "message": "invalid mcp endpoint token"}
            })
        } else {
            match method.as_str() {
                "tools/list" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": self.list_mcp_tools()
                }),
                "tools/call" => {
                    called = true;
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": self.call_mcp_tool(&params)
                    })
                }
                other => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": "unknown_method", "message": format!("method not found: {other}")}
                }),
            }
        };
        let _ = stream.write_all(format!("{response}\n").as_bytes());
        let _ = stream.flush();
        called
    }

    fn list_mcp_tools(&self) -> Vec<Value> {
        let mut tools: Vec<Value> = self
            .runtime
            .bus()
            .registry()
            .descriptors()
            .map(mcp_tool_descriptor)
            .collect();
        tools.sort_by(|a, b| {
            a.get("name")
                .and_then(Value::as_str)
                .cmp(&b.get("name").and_then(Value::as_str))
        });
        tools
    }

    fn call_mcp_tool(&mut self, params: &Value) -> Value {
        let Some(room_id) = params.get("room_id").and_then(Value::as_str) else {
            return tool_error("invalid_argument", "tools/call requires room_id");
        };
        let Some(sender_id) = params.get("sender_id").and_then(Value::as_str) else {
            return tool_error("invalid_argument", "tools/call requires sender_id");
        };
        let Some(name) = params
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        else {
            return tool_error("invalid_argument", "tools/call requires name");
        };
        let Some(expected_sender) = self.agent_senders.get(room_id) else {
            return tool_error(
                "invalid_argument",
                format!("room {room_id} is not a configured agent room"),
            );
        };
        if expected_sender != sender_id {
            return tool_error(
                "forbidden",
                format!("room {room_id} is not bound to sender {sender_id}"),
            );
        }
        let raw_args = params.get("args").cloned().unwrap_or_else(|| json!({}));
        let (target_kind, target_id, args) = match build_action_target(name, room_id, raw_args) {
            Ok(parts) => parts,
            Err(message) => return tool_error("invalid_argument", message),
        };
        self.action_seq += 1;
        let sender = SenderRef::new(RoomId::new(room_id), SenderId::new(sender_id.to_string()));
        let action = Action {
            id: ActionId::new(format!("mcp-action-{}", self.action_seq)),
            action_type: name.to_string(),
            source_room_id: RoomId::new(room_id),
            sender,
            effective_sender: SenderRef::new(
                RoomId::new(room_id),
                SenderId::new(sender_id.to_string()),
            ),
            target_kind,
            target_id,
            args,
            permission_chars: Default::default(),
            status: ActionStatus::Pending,
        };
        let outcome = match self.runtime.call_tool(action) {
            ActionResult::Succeeded { value } => json!({"ok": true, "value": value}),
            ActionResult::Denied { request_id } => json!({
                "ok": false,
                "code": "permission_denied",
                "message": format!("permission denied: {}", request_id.as_str())
            }),
            ActionResult::Failed { code, message } => json!({
                "ok": false,
                "code": serde_json::to_value(code).unwrap_or(Value::Null),
                "message": message
            }),
        };
        let ok = outcome.get("ok").and_then(Value::as_bool).unwrap_or(false);
        eprintln!("ccb-gateway: mcp call {name} from {room_id}/{sender_id} ok={ok}");
        outcome
    }

    fn flush_outbox(&mut self) {
        let Self {
            runtime,
            onebot,
            agents,
            external_adapters,
            ..
        } = self;
        let poll_wait = Duration::from_millis(5);
        let result = runtime.bridge_mut().flush_outbox(|adapter_id, request| {
            let key = adapter_id.as_str();
            if let Some(link) = onebot.as_mut()
                && link.adapter_id == key
            {
                return link.deliver(request, poll_wait);
            }
            if let Some(agent) = agents.get(key) {
                return Ok(agent.push(request));
            }
            if let Some(adapter) = external_adapters.get_mut(key) {
                return adapter.deliver(request);
            }
            Err(PortError {
                code: ErrorCode::TargetNotFound,
                message: format!("no adapter registered for {key}"),
                retryable: false,
            })
        });
        match result {
            Ok(report) => {
                if report.attempted > 0 && (report.failed > 0 || report.unknown > 0) {
                    eprintln!(
                        "ccb-gateway: flush sent={} failed={} unknown={} pending_retry={}",
                        report.sent, report.failed, report.unknown, report.pending_retry
                    );
                }
            }
            Err(error) => {
                eprintln!(
                    "ccb-gateway: flush failed: {:?} {}",
                    error.code, error.message
                );
            }
        }
    }
}

fn build_command_engine(
    runtime: &mut Runtime<SqliteStore>,
    bootstrap: &BootstrapConfig,
) -> Result<CommandEngine, String> {
    let approvals = runtime.approvals();
    let permission = bootstrap.permission.clone();
    let mut engine = CommandEngine::new();
    engine
        .register(
            "approve",
            approval_command_handler(approvals, move |approval, who| match permission.mode {
                PermissionMode::Wide => Ok(who == &approval.approver),
                PermissionMode::Strict => Ok(permission.admins.contains(who)),
                PermissionMode::Plugin => {
                    Err("plugin mode authority is not loaded by gateway".into())
                }
            }),
        )
        .map_err(|e| format!("register /approve: {e}"))?;
    Ok(engine)
}

fn mcp_tool_descriptor(descriptor: &ToolDescriptor) -> Value {
    let schema = if descriptor.name == CCB_SEND {
        let content_schema = descriptor
            .input_schema
            .get("properties")
            .and_then(|properties| properties.get("content"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        json!({
            "type": "object",
            "required": ["target_kind", "target_id", "content"],
            "properties": {
                "target_kind": {"type": "string", "enum": ["merged_room", "room"]},
                "target_id": {"type": "string"},
                "content": content_schema
            }
        })
    } else {
        descriptor.input_schema.clone()
    };
    json!({
        "name": descriptor.name,
        "description": format!("CCB tool {}", descriptor.name),
        "inputSchema": schema
    })
}

fn build_action_target(
    name: &str,
    source_room_id: &str,
    args: Value,
) -> Result<(TargetKind, String, Value), String> {
    if name == CCB_SEND {
        let mut object = args
            .as_object()
            .cloned()
            .ok_or_else(|| "ccb:send arguments must be an object".to_string())?;
        let kind = object
            .remove("target_kind")
            .and_then(|value| value.as_str().map(str::to_string))
            .ok_or_else(|| "ccb:send requires target_kind (room|merged_room)".to_string())?;
        let target_kind = match kind.as_str() {
            "merged_room" => TargetKind::MergedRoom,
            "room" => TargetKind::Room,
            other => {
                return Err(format!(
                    "ccb:send target_kind must be room or merged_room, got {other}"
                ));
            }
        };
        let target_id = object
            .remove("target_id")
            .and_then(|value| value.as_str().map(str::to_string))
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "ccb:send requires non-empty target_id".to_string())?;
        return Ok((target_kind, target_id, Value::Object(object)));
    }
    if name == CCB_DISPATCH
        && let Some(merged) = args
            .get("merged_room_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
    {
        return Ok((TargetKind::MergedRoom, merged.to_string(), args));
    }
    Ok((TargetKind::Room, source_room_id.to_string(), args))
}

fn tool_error(code: &str, message: impl Into<String>) -> Value {
    json!({"ok": false, "code": code, "message": message.into()})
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

fn generate_token() -> String {
    let mut bytes = [0u8; 16];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !filled {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        bytes = nanos.to_le_bytes();
        let pid = std::process::id().to_le_bytes();
        bytes[8..12].copy_from_slice(&pid);
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_parses_rooms_agents_and_onebot() {
        let config = GatewayConfig::from_toml_str(
            r#"
bridge_id = "b-test"
poll_interval_ms = 10
mcp_listen = "127.0.0.1:0"
database_path = "/tmp/ccb-test.sqlite3"
agent_sessions_path = "/tmp/ccb-agent-sessions.sqlite3"

[[rooms]]
id = "qq:group/123"
adapter_id = "qq"

[[rooms]]
id = "agent:doubao/room-1"
adapter_id = "doubao"

[[merged_rooms]]
id = "M"
rooms = ["qq:group/123", "agent:doubao/room-1"]

[onebot]
url = "ws://127.0.0.1:53001/"
account = "qq"

[[agents]]
adapter_id = "doubao"
room_id = "agent:doubao/room-1"
sender_id = "doubao"
argv = ["multi-instance", "doubao-cli", "1", "doubao", "acp", "serve"]
"#,
        )
        .unwrap();
        assert_eq!(config.bridge_id, "b-test");
        assert_eq!(config.rooms.len(), 2);
        assert_eq!(config.merged_rooms[0].rooms.len(), 2);
        assert_eq!(config.onebot.unwrap().account, "qq");
        assert_eq!(config.agents[0].adapter_id, "doubao");
        assert_eq!(config.database_path, "/tmp/ccb-test.sqlite3");
        assert_eq!(
            config.agent_sessions_path,
            "/tmp/ccb-agent-sessions.sqlite3"
        );
    }

    #[test]
    fn config_rejects_acp_session_options_in_gateway_toml() {
        let error = GatewayConfig::from_toml_str(
            r#"
[[agents]]
adapter_id = "doubao"
room_id = "agent:doubao/room-1"
sender_id = "doubao"
argv = ["agent"]
session_mode = "plan"
"#,
        )
        .unwrap_err();
        assert!(error.contains("unknown field"), "{error}");
    }

    #[test]
    fn config_parses_external_adapter_processes() {
        let config = GatewayConfig::from_toml_str(
            r#"
[[adapters]]
adapter_id = "fixture"
command = "/opt/ccb/ccb-adapter-fixture"
args = ["--adapter-id", "fixture"]
startup_timeout_secs = 3
"#,
        )
        .unwrap();
        assert_eq!(config.adapters.len(), 1);
        assert_eq!(config.adapters[0].adapter_id, "fixture");
        assert_eq!(config.adapters[0].command, "/opt/ccb/ccb-adapter-fixture");
        assert_eq!(config.adapters[0].args, ["--adapter-id", "fixture"]);
        assert_eq!(config.adapters[0].startup_timeout_secs, Some(3));
    }

    #[test]
    fn config_rejects_unknown_fields() {
        assert!(GatewayConfig::from_toml_str("nope = 1").is_err());
    }

    #[test]
    fn example_configs_stay_parseable() {
        let gateway =
            GatewayConfig::from_toml_str(include_str!("../../../deploy/gateway.example.toml"))
                .unwrap();
        assert_eq!(gateway.rooms.len(), 1);
        assert_eq!(gateway.agents.len(), 1);
        let bootstrap =
            BootstrapConfig::from_toml_str(include_str!("../../../deploy/bootstrap.example.toml"))
                .unwrap();
        assert_eq!(bootstrap.permission.mode, PermissionMode::Wide);
    }

    #[test]
    fn ccb_send_mcp_args_map_target_out_of_action_args() {
        let (kind, id, args) = build_action_target(
            CCB_SEND,
            "agent:r",
            json!({
                "target_kind": "merged_room",
                "target_id": "M",
                "content": {"text": "hi"}
            }),
        )
        .unwrap();
        assert_eq!(kind, TargetKind::MergedRoom);
        assert_eq!(id, "M");
        assert_eq!(args, json!({"content": {"text": "hi"}}));

        let error = build_action_target(CCB_SEND, "agent:r", json!({"content": {"text": "hi"}}))
            .unwrap_err();
        assert!(error.contains("target_kind"));
    }

    #[test]
    fn mcp_tool_descriptor_exposes_send_target() {
        let mut registry = ToolRegistry::new();
        register_builtin_descriptors(&mut registry).unwrap();
        let send = registry.get(CCB_SEND).unwrap();
        let value = mcp_tool_descriptor(send);
        assert_eq!(
            value["inputSchema"]["required"],
            json!(["target_kind", "target_id", "content"])
        );
        assert_eq!(value["name"], "ccb:send");
    }
}
