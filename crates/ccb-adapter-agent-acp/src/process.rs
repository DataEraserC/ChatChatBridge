//! 独立 ACP Agent 适配器进程：读取自己的配置，向宿主注册虚拟房间与 MCP 身份，
//! 通过 `adapter_wire` 接收投递并转交 ACP worker。

use crate::acp::{McpServerSpec, PermissionPolicy};
use crate::adapter::{
    AcpAgentAdapter, AcpControlHandle, AgentAdapterConfig, ControlRequest, SessionStateView,
    WakeCondition,
};
use crate::session::SharedAgentSessionStore;
use crate::sqlite_session::SqliteAgentSessionStore;
use ccb_proto::adapter_wire::{
    ADAPTER_WIRE_VERSION, AdapterRegistration, AdapterReloadOutcome, AdapterToHost, HostToAdapter,
    SenderBinding, WireResult,
};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{AdapterId, RoomId, SenderId};
use ccb_proto::port::{DeliverOutcome, DeliverRequest, PortError};
use ccb_proto::profile::{AvatarInput, AvatarSet, RoomProfile, SenderProfile};
use ccb_proto::room::Room;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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

fn validate_prompt_file_paths(label: &str, paths: &[PathBuf]) -> Result<(), String> {
    if paths
        .iter()
        .any(|path| path.as_os_str().is_empty() || path.to_string_lossy().trim().is_empty())
    {
        return Err(format!("{label} file path must not be empty"));
    }
    Ok(())
}

fn validate_prompt_blocks(blocks: &BTreeMap<String, Vec<PathBuf>>) -> Result<(), String> {
    for (name, paths) in blocks {
        if name.is_empty()
            || !name
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || "_-.".contains(character))
        {
            return Err(format!(
                "prompt_blocks name {name:?} is invalid; allowed characters: ASCII letters, digits, '_', '-', '.'"
            ));
        }
        if paths.is_empty() {
            return Err(format!(
                "prompt_blocks.{name} must specify at least one file"
            ));
        }
        validate_prompt_file_paths(&format!("prompt_blocks.{name}"), paths)?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessConfig {
    pub adapter_id: String,
    pub room_id: String,
    pub sender_id: String,
    #[serde(default)]
    pub room_name: Option<String>,
    #[serde(default)]
    pub sender_name: Option<String>,
    #[serde(default)]
    pub room_avatar_url: Option<String>,
    #[serde(default)]
    pub sender_avatar_url: Option<String>,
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
    #[serde(default)]
    pub control_socket: Option<String>,
    #[serde(default)]
    pub instructions: Vec<PathBuf>,
    #[serde(default)]
    pub prompt_file: Option<String>,
    #[serde(default)]
    pub prompt_blocks: BTreeMap<String, Vec<PathBuf>>,
    #[serde(default)]
    pub wake_condition: Option<WakeCondition>,
    #[serde(default = "default_include_last_wake")]
    pub include_last_wake: bool,
    #[serde(default = "default_batch_max_messages")]
    pub batch_max_messages: usize,
}

fn default_include_last_wake() -> bool {
    true
}

fn default_batch_max_messages() -> usize {
    20
}

fn default_session_db_path() -> String {
    "state/agent_sessions.sqlite3".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpConnectionSettings {
    argv: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    permission: AgentPermission,
    #[serde(default)]
    mcp_command: Option<String>,
    #[serde(default = "default_session_db_path")]
    session_db_path: String,
    #[serde(default)]
    initialize_timeout_secs: Option<u64>,
    #[serde(default)]
    session_timeout_secs: Option<u64>,
    #[serde(default)]
    prompt_timeout_secs: Option<u64>,
    #[serde(default)]
    control_socket: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpRoomSettings {
    sender_id: String,
    #[serde(default)]
    room_name: Option<String>,
    #[serde(default)]
    sender_name: Option<String>,
    #[serde(default)]
    room_avatar_url: Option<String>,
    #[serde(default)]
    sender_avatar_url: Option<String>,
    #[serde(default)]
    instructions: Vec<PathBuf>,
    #[serde(default)]
    prompt_file: Option<String>,
    #[serde(default)]
    prompt_blocks: BTreeMap<String, Vec<PathBuf>>,
    #[serde(default)]
    wake_condition: Option<WakeCondition>,
    #[serde(default = "default_include_last_wake")]
    include_last_wake: bool,
    #[serde(default = "default_batch_max_messages")]
    batch_max_messages: usize,
    /// ACP 适配器当前始终用文本渲染 card；接受配置但不发送图片。
    #[serde(default)]
    card: Option<serde_json::Value>,
}

/// 适配器配置来源：独立运行时读 TOML，网关托管时读数据库。
#[derive(Debug, Clone)]
pub enum ConfigSource {
    Toml(String),
    Database { db_path: String, adapter_id: String },
}

impl ConfigSource {
    pub fn load(&self) -> Result<ProcessConfig, String> {
        match self {
            Self::Toml(path) => ProcessConfig::load(path),
            Self::Database {
                db_path,
                adapter_id,
            } => ProcessConfig::from_db(db_path, adapter_id),
        }
    }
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

    pub fn from_db(db_path: &str, adapter_id: &str) -> Result<Self, String> {
        let (connections, rooms) = ccb_store::load_adapter_config(db_path, adapter_id)
            .map_err(|error| format!("load adapter config: {error}"))?;
        if connections.len() != 1 {
            return Err(format!(
                "acp adapter {adapter_id} requires exactly one adapter connection, found {}",
                connections.len()
            ));
        }
        if rooms.len() != 1 {
            return Err(format!(
                "acp adapter {adapter_id} requires exactly one adapter room, found {}",
                rooms.len()
            ));
        }
        let connection = &connections[0];
        let room = &rooms[0];
        if room.connection_id != connection.id {
            return Err(format!(
                "room {} is bound to connection {}, expected {}",
                room.room_id, room.connection_id, connection.id
            ));
        }
        let connection_settings: AcpConnectionSettings =
            serde_json::from_value(connection.settings.clone()).map_err(|error| {
                format!(
                    "adapter connection {} invalid settings: {error}",
                    connection.id
                )
            })?;
        let room_settings: AcpRoomSettings = serde_json::from_value(room.settings.clone())
            .map_err(|error| format!("room {} invalid settings: {error}", room.room_id))?;
        let wants_card_image = room_settings.card.as_ref().is_some_and(|card| {
            card.as_str() == Some("image")
                || card.get("render").and_then(serde_json::Value::as_str) == Some("image")
        });
        if wants_card_image {
            eprintln!(
                "ccb-adapter-agent-acp: room {} configures card.render=image, but ACP only renders cards as text; using text",
                room.room_id
            );
        }
        let config = Self {
            adapter_id: adapter_id.to_string(),
            room_id: room.room_id.clone(),
            sender_id: room_settings.sender_id,
            room_name: room_settings.room_name,
            sender_name: room_settings.sender_name,
            room_avatar_url: room_settings.room_avatar_url,
            sender_avatar_url: room_settings.sender_avatar_url,
            argv: connection_settings.argv,
            cwd: connection_settings.cwd,
            env: connection_settings.env,
            permission: connection_settings.permission,
            mcp_command: connection_settings.mcp_command,
            session_db_path: connection_settings.session_db_path,
            initialize_timeout_secs: connection_settings.initialize_timeout_secs,
            session_timeout_secs: connection_settings.session_timeout_secs,
            prompt_timeout_secs: connection_settings.prompt_timeout_secs,
            control_socket: connection_settings.control_socket,
            instructions: room_settings.instructions,
            prompt_file: room_settings.prompt_file,
            prompt_blocks: room_settings.prompt_blocks,
            wake_condition: room_settings.wake_condition,
            include_last_wake: room_settings.include_last_wake,
            batch_max_messages: room_settings.batch_max_messages,
        };
        config.validate()?;
        Ok(config)
    }

    fn same_process_config(&self, other: &Self) -> bool {
        self.adapter_id == other.adapter_id
            && self.room_id == other.room_id
            && self.sender_id == other.sender_id
            && self.argv == other.argv
            && self.cwd == other.cwd
            && self.env == other.env
            && self.permission == other.permission
            && self.mcp_command == other.mcp_command
            && self.session_db_path == other.session_db_path
            && self.initialize_timeout_secs == other.initialize_timeout_secs
            && self.session_timeout_secs == other.session_timeout_secs
            && self.prompt_timeout_secs == other.prompt_timeout_secs
            && self.control_socket == other.control_socket
            && self.instructions == other.instructions
            && self.prompt_file == other.prompt_file
            && self.prompt_blocks == other.prompt_blocks
            && self.wake_condition == other.wake_condition
            && self.include_last_wake == other.include_last_wake
            && self.batch_max_messages == other.batch_max_messages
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
        if self
            .room_name
            .as_deref()
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err("room_name must not be empty".into());
        }
        if self
            .sender_name
            .as_deref()
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err("sender_name must not be empty".into());
        }
        if self.argv.is_empty() || self.argv[0].trim().is_empty() {
            return Err("argv must contain the ACP agent command".into());
        }
        if self.session_db_path.trim().is_empty() {
            return Err("session_db_path must not be empty".into());
        }
        if self
            .control_socket
            .as_deref()
            .is_some_and(|path| path.trim().is_empty())
        {
            return Err("control_socket must not be empty".into());
        }
        if self
            .prompt_file
            .as_deref()
            .is_some_and(|path| path.trim().is_empty())
        {
            return Err("prompt_file must not be empty".into());
        }
        validate_prompt_file_paths("instructions", &self.instructions)?;
        validate_prompt_blocks(&self.prompt_blocks)?;
        if let Some(condition) = &self.wake_condition {
            condition.validate()?;
        }
        validate_avatar_url("room_avatar_url", self.room_avatar_url.as_deref())?;
        validate_avatar_url("sender_avatar_url", self.sender_avatar_url.as_deref())?;
        if self.batch_max_messages == 0 {
            return Err("batch_max_messages must be at least 1".into());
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
    run_loop(config, None)
}

pub fn run_with_source(source: ConfigSource) -> Result<(), String> {
    let config = source.load()?;
    run_loop(config, Some(source))
}

fn run_loop(config: ProcessConfig, source: Option<ConfigSource>) -> Result<(), String> {
    let mut current_config = config;
    current_config.validate()?;
    let config = &current_config;
    let endpoint = required_env(MCP_ENDPOINT_ENV)?;
    let token = required_env(MCP_TOKEN_ENV)?;

    let store = SqliteAgentSessionStore::open(&config.session_db_path)?;
    let session_store: SharedAgentSessionStore = Arc::new(store);
    let control_socket = config.control_socket.clone();

    let mut adapter_config = AgentAdapterConfig::with_default_timeouts(
        config.room_id.clone(),
        config.sender_id.clone(),
        config.argv.clone(),
    );
    adapter_config.room_name = config.room_name.clone();
    adapter_config.sender_name = config.sender_name.clone();
    adapter_config.instructions = config.instructions.clone();
    adapter_config.prompt_file = config.prompt_file.as_ref().map(PathBuf::from);
    adapter_config.prompt_blocks = config.prompt_blocks.clone();
    adapter_config.wake_condition = config.wake_condition.clone();
    adapter_config.include_last_wake = config.include_last_wake;
    adapter_config.batch_max_messages = config.batch_max_messages;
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
    if let Some(cwd) = adapter_config.cwd.as_ref() {
        mcp_env.push((
            "CCB_AGENT_MEDIA_DIR".into(),
            cwd.join(".ccb-attachments").to_string_lossy().into_owned(),
        ));
    }
    if let Ok(staging_dir) = std::env::var("CCB_ATTACHMENT_STAGING_DIR")
        && !staging_dir.trim().is_empty()
    {
        mcp_env.push(("CCB_ATTACHMENT_STAGING_DIR".into(), staging_dir));
    }
    for (key, value) in std::env::vars() {
        if key.starts_with("CCB_MEDIA_") && !value.trim().is_empty() {
            mcp_env.push((key, value));
        }
    }
    adapter_config.mcp_server = Some(McpServerSpec {
        name: "ccb".into(),
        command: config
            .mcp_command
            .clone()
            .unwrap_or_else(default_mcp_command),
        args: Vec::new(),
        env: mcp_env,
    });

    let writer = SharedWriter::new();
    let registration = registration_for(config);
    let adapter_id = AdapterId::new(config.adapter_id.clone());
    writer
        .send(&AdapterToHost::Register {
            version: ADAPTER_WIRE_VERSION,
            adapter_id,
            rooms: registration.rooms,
            senders: registration.senders,
            room_profiles: registration.room_profiles,
            features: Vec::new(),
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
    let stop_control = Arc::new(AtomicBool::new(false));
    let control_thread = match control_socket {
        Some(path) => {
            let listener = bind_control_listener(&path)?;
            let handle = adapter.control_handle();
            let stop = stop_control.clone();
            Some(spawn_control_listener(listener, path, handle, stop))
        }
        None => None,
    };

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
            HostToAdapter::IngestResult { .. } | HostToAdapter::AvatarBlob { .. } => {}
            HostToAdapter::ReloadConfig { request_id } => {
                let result = match reload_config(source.as_ref(), &current_config) {
                    Ok((next_config, outcome)) => {
                        current_config = next_config;
                        WireResult::Ok { value: outcome }
                    }
                    Err(message) => WireResult::Err {
                        error: PortError {
                            code: ErrorCode::InvalidArgument,
                            message,
                            retryable: false,
                        },
                    },
                };
                writer
                    .send(&AdapterToHost::Reloaded { request_id, result })
                    .map_err(|error| format!("send reloaded: {error}"))?;
            }
            HostToAdapter::EphemeralReply { .. } | HostToAdapter::RecallMessage { .. } => {}
            HostToAdapter::Shutdown => break,
        }
    }
    if let Some(join) = control_thread {
        stop_control.store(true, Ordering::SeqCst);
        let _ = join.join();
    }
    adapter.shutdown();
    Ok(())
}

fn validate_avatar_url(field: &str, value: Option<&str>) -> Result<(), String> {
    let Some(value) = value else {
        return Ok(());
    };
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if !(value.starts_with("http://") || value.starts_with("https://")) {
        return Err(format!("{field} must be an http(s) URL"));
    }
    Ok(())
}

fn avatar_set_from_url(url: &Option<String>) -> Option<AvatarSet<AvatarInput>> {
    url.as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| AvatarSet::new(vec![AvatarInput::public_url(url)]))
}

fn registration_for(config: &ProcessConfig) -> AdapterRegistration {
    let adapter_id = AdapterId::new(config.adapter_id.clone());
    let room_id = RoomId::new(config.room_id.clone());
    let sender_id = SenderId::new(config.sender_id.clone());
    let room_avatar = avatar_set_from_url(&config.room_avatar_url);
    let sender_avatar = avatar_set_from_url(&config.sender_avatar_url);
    let room_profiles = if config.room_name.is_some() || room_avatar.is_some() {
        vec![RoomProfile {
            room_id: room_id.clone(),
            name: config
                .room_name
                .as_ref()
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty()),
            avatar: room_avatar,
        }]
    } else {
        Vec::new()
    };
    let sender_profile = if config.sender_name.is_some() || sender_avatar.is_some() {
        Some(SenderProfile {
            nickname: config
                .sender_name
                .as_ref()
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty()),
            card: None,
            avatar: sender_avatar,
        })
    } else {
        None
    };
    AdapterRegistration {
        rooms: vec![Room::new(room_id.clone(), adapter_id)],
        senders: vec![SenderBinding {
            room_id,
            sender_id,
            profile: sender_profile,
        }],
        room_profiles,
    }
}

fn reload_config(
    source: Option<&ConfigSource>,
    current: &ProcessConfig,
) -> Result<(ProcessConfig, AdapterReloadOutcome), String> {
    let Some(source) = source else {
        return Ok((
            current.clone(),
            AdapterReloadOutcome {
                registration: registration_for(current),
                restart_required: false,
            },
        ));
    };
    let next = source.load()?;
    next.validate()?;
    let restart_required = !next.same_process_config(current);
    let registration = registration_for(&next);
    Ok((
        next,
        AdapterReloadOutcome {
            registration,
            restart_required,
        },
    ))
}

#[derive(Debug, Serialize, Deserialize)]
struct ControlWireResponse {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<SessionStateView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl ControlWireResponse {
    fn from_result(result: Result<SessionStateView, String>) -> Self {
        match result {
            Ok(state) => Self {
                ok: true,
                state: Some(state),
                error: None,
            },
            Err(error) => Self {
                ok: false,
                state: None,
                error: Some(error),
            },
        }
    }
}

fn bind_control_listener(path: &str) -> Result<UnixListener, String> {
    let path_ref = Path::new(path);
    if let Some(parent) = path_ref.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "create control socket directory {}: {error}",
                parent.display()
            )
        })?;
    }
    if path_ref.exists() {
        if UnixStream::connect(path_ref).is_ok() {
            return Err(format!("control socket {path} is already in use"));
        }
        std::fs::remove_file(path_ref)
            .map_err(|error| format!("remove stale control socket {path}: {error}"))?;
    }
    let listener = UnixListener::bind(path_ref)
        .map_err(|error| format!("bind control socket {path}: {error}"))?;
    std::fs::set_permissions(path_ref, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("set control socket permissions {path}: {error}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("set control socket nonblocking {path}: {error}"))?;
    Ok(listener)
}

fn spawn_control_listener(
    listener: UnixListener,
    path: String,
    handle: AcpControlHandle,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    if let Err(error) = handle_control_connection(stream, &handle) {
                        eprintln!("ccb-adapter-agent-acp: control connection error: {error}");
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    eprintln!("ccb-adapter-agent-acp: control accept error: {error}");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        let _ = std::fs::remove_file(path);
    })
}

fn handle_control_connection(
    mut stream: UnixStream,
    handle: &AcpControlHandle,
) -> Result<(), String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| format!("set control read timeout: {error}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|error| format!("set control write timeout: {error}"))?;
    let read_stream = stream
        .try_clone()
        .map_err(|error| format!("clone control stream: {error}"))?;
    let mut reader = BufReader::new(read_stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|error| format!("read control request: {error}"))?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let response = match serde_json::from_str::<ControlRequest>(trimmed) {
        Ok(request) => ControlWireResponse::from_result(handle.control(request)),
        Err(error) => ControlWireResponse {
            ok: false,
            state: None,
            error: Some(format!("invalid control request: {error}")),
        },
    };
    let encoded = serde_json::to_string(&response)
        .map_err(|error| format!("encode control response: {error}"))?;
    writeln!(stream, "{encoded}")
        .and_then(|()| stream.flush())
        .map_err(|error| format!("write control response: {error}"))
}

pub fn run_control_client(socket_path: &str, request_text: &str) -> Result<(), String> {
    let request: ControlRequest = serde_json::from_str(request_text)
        .map_err(|error| format!("invalid control request JSON: {error}"))?;
    let encoded = serde_json::to_string(&request)
        .map_err(|error| format!("encode control request: {error}"))?;
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|error| format!("connect control socket {socket_path}: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(3600)))
        .map_err(|error| format!("set control read timeout: {error}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|error| format!("set control write timeout: {error}"))?;
    writeln!(stream, "{encoded}")
        .and_then(|()| stream.flush())
        .map_err(|error| format!("write control request: {error}"))?;
    let read_stream = stream
        .try_clone()
        .map_err(|error| format!("clone control stream: {error}"))?;
    let mut reader = BufReader::new(read_stream);
    let mut line = String::new();
    let read = reader
        .read_line(&mut line)
        .map_err(|error| format!("read control response: {error}"))?;
    if read == 0 {
        return Err("control socket closed without a response".into());
    }
    let response: ControlWireResponse = serde_json::from_str(line.trim())
        .map_err(|error| format!("decode control response: {error}"))?;
    let printable =
        serde_json::to_string(&response).map_err(|error| format!("encode response: {error}"))?;
    println!("{printable}");
    if response.ok {
        Ok(())
    } else {
        Err(response
            .error
            .unwrap_or_else(|| "control request failed".into()))
    }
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
    fn loads_process_config_from_adapter_tables() {
        use ccb_proto::room::{AdapterConnectionConfig, AdapterRoomConfig};
        let path = std::env::temp_dir().join(format!(
            "ccb-acp-config-{}-{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let connections = vec![AdapterConnectionConfig {
            id: "doubao-main".into(),
            adapter_id: "doubao".into(),
            settings: serde_json::json!({
                "argv": ["agent", "serve"],
                "cwd": "/tmp/workspace",
                "env": {"KEY": "value"},
                "permission": "allow",
                "mcp_command": "/opt/ccb/ccb-mcp-stdio",
                "session_db_path": "/tmp/sessions.sqlite3",
                "prompt_timeout_secs": 42
            }),
        }];
        let rooms = vec![AdapterRoomConfig {
            room_id: "agent:doubao/room-1".into(),
            adapter_id: "doubao".into(),
            connection_id: "doubao-main".into(),
            settings: serde_json::json!({
                "sender_id": "doubao",
                "room_name": "豆包房间",
                "sender_name": "豆包",
                "instructions": ["/opt/prompts/instructions.md"],
                "prompt_file": "/opt/ccb/agent-prompt.md",
                "prompt_blocks": {
                    "host_file_policy": ["/opt/prompts/policy-1.md", "/opt/prompts/policy-2.md"],
                    "extra": ["/opt/prompts/extra.md"]
                },
                "wake_condition": {"contains_any": ["doubao", "豆包"]}
            }),
        }];
        {
            let mut store = ccb_store::SqliteStore::open(&path).unwrap();
            store.replace_adapter_config(&connections, &rooms).unwrap();
        }
        let config = ProcessConfig::from_db(path.to_str().unwrap(), "doubao").unwrap();
        assert_eq!(config.adapter_id, "doubao");
        assert_eq!(config.room_id, "agent:doubao/room-1");
        assert_eq!(config.sender_id, "doubao");
        assert_eq!(config.room_name.as_deref(), Some("豆包房间"));
        assert_eq!(config.sender_name.as_deref(), Some("豆包"));
        assert_eq!(config.argv, ["agent", "serve"]);
        assert_eq!(config.cwd.as_deref(), Some("/tmp/workspace"));
        assert_eq!(config.env.get("KEY").map(String::as_str), Some("value"));
        assert_eq!(
            config.mcp_command.as_deref(),
            Some("/opt/ccb/ccb-mcp-stdio")
        );
        assert_eq!(config.session_db_path, "/tmp/sessions.sqlite3");
        assert_eq!(config.prompt_timeout_secs, Some(42));
        assert_eq!(
            config.instructions,
            vec![PathBuf::from("/opt/prompts/instructions.md")]
        );
        assert_eq!(
            config.prompt_file.as_deref(),
            Some("/opt/ccb/agent-prompt.md")
        );
        assert_eq!(
            config.prompt_blocks.get("host_file_policy"),
            Some(&vec![
                PathBuf::from("/opt/prompts/policy-1.md"),
                PathBuf::from("/opt/prompts/policy-2.md")
            ])
        );
        assert_eq!(
            config.prompt_blocks.get("extra"),
            Some(&vec![PathBuf::from("/opt/prompts/extra.md")])
        );
        assert_eq!(
            config
                .wake_condition
                .as_ref()
                .map(|condition| condition.contains_any.clone()),
            Some(vec!["doubao".into(), "豆包".into()])
        );
        assert!(
            config
                .wake_condition
                .as_ref()
                .is_some_and(|condition| condition.wake_on_reply)
        );
        let error = ProcessConfig::from_db(path.to_str().unwrap(), "missing").unwrap_err();
        assert!(error.contains("exactly one adapter connection"), "{error}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn validates_required_identity_fields() {
        let mut config = ProcessConfig {
            adapter_id: "doubao".into(),
            room_id: "agent:doubao/room-1".into(),
            sender_id: "doubao".into(),
            room_name: None,
            sender_name: None,
            room_avatar_url: None,
            sender_avatar_url: None,
            argv: vec!["agent".into()],
            cwd: None,
            env: BTreeMap::new(),
            permission: AgentPermission::Allow,
            mcp_command: None,
            session_db_path: "state/agent_sessions.sqlite3".into(),
            initialize_timeout_secs: None,
            session_timeout_secs: None,
            prompt_timeout_secs: None,
            control_socket: None,
            instructions: Vec::new(),
            prompt_file: None,
            prompt_blocks: BTreeMap::new(),
            wake_condition: None,
            include_last_wake: true,
            batch_max_messages: 20,
        };
        config.validate().unwrap();
        config.sender_id.clear();
        assert!(config.validate().unwrap_err().contains("sender_id"));
        config.sender_id = "doubao".into();
        config.argv.clear();
        assert!(config.validate().unwrap_err().contains("argv"));
        config.argv = vec!["agent".into()];
        config.wake_condition = Some(WakeCondition {
            contains_any: Vec::new(),
            wake_on_reply: true,
        });
        assert!(config.validate().unwrap_err().contains("wake_condition"));
        config.wake_condition = Some(WakeCondition {
            contains_any: vec![" ".into()],
            wake_on_reply: true,
        });
        assert!(config.validate().unwrap_err().contains("wake_condition"));
        config.wake_condition = None;
        config.room_avatar_url = Some("ftp://example/avatar.png".into());
        assert!(config.validate().unwrap_err().contains("room_avatar_url"));
        config.room_avatar_url = Some("https://example.com/avatar.png".into());
        config.sender_avatar_url = Some("https://example.com/avatar.png".into());
        config.validate().unwrap();
        let registration = registration_for(&config);
        let room_avatar = registration.room_profiles[0]
            .avatar
            .as_ref()
            .expect("room avatar");
        assert!(matches!(
            room_avatar.representations.as_slice(),
            [AvatarInput::PublicUrl { url }] if url == "https://example.com/avatar.png"
        ));
        let sender_avatar = registration.senders[0]
            .profile
            .as_ref()
            .and_then(|profile| profile.avatar.as_ref())
            .expect("sender avatar");
        assert!(matches!(
            sender_avatar.representations.as_slice(),
            [AvatarInput::PublicUrl { url }] if url == "https://example.com/avatar.png"
        ));
    }

    #[test]
    fn prompt_file_settings_only_accept_arrays() {
        let single_instructions = serde_json::json!({
            "sender_id": "doubao",
            "instructions": "/opt/prompts/instructions.md"
        });
        assert!(serde_json::from_value::<AcpRoomSettings>(single_instructions).is_err());

        let single_block = serde_json::json!({
            "sender_id": "doubao",
            "prompt_blocks": {"host_file_policy": "/opt/prompts/policy.md"}
        });
        assert!(serde_json::from_value::<AcpRoomSettings>(single_block).is_err());

        let arrays = serde_json::json!({
            "sender_id": "doubao",
            "instructions": ["/opt/prompts/instructions.md"],
            "prompt_blocks": {"host_file_policy": ["/opt/prompts/policy.md"]}
        });
        let settings = serde_json::from_value::<AcpRoomSettings>(arrays).unwrap();
        assert_eq!(
            settings.instructions,
            vec![PathBuf::from("/opt/prompts/instructions.md")]
        );
        assert_eq!(
            settings.prompt_blocks.get("host_file_policy"),
            Some(&vec![PathBuf::from("/opt/prompts/policy.md")])
        );
    }
}
