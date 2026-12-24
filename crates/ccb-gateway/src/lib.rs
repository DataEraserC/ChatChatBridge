//! 组合根：core + extension + 外部适配器宿主 + MCP 回连入口。
//!
//! 单线程主循环：`tick` 轮询平台入站 → 入站管线/指令 → 处理 MCP 子进程的回连请求
//! → flush outbox（平台发送 + agent push）。

mod adapter_process;

use adapter_process::{
    AdapterEvent, ExternalAdapter, StartedExternalAdapter, validate_registration,
};
use ccb_core::bridge::Bridge;
use ccb_core::repository::{ApprovalAuditStore, Repository};
use ccb_extension::approval::{
    approval_command_handler, approval_reject_command_handler, new_approval_handle_with_store,
};
use ccb_extension::bootstrap::{BootstrapConfig, PermissionConfig, PermissionMode};
use ccb_extension::bus::{ActionBus, ActionResult};
use ccb_extension::commands::{CommandEngine, CommandOutcome};
use ccb_extension::journal::AuditJournal;
use ccb_extension::permission::PermissionService;
use ccb_extension::plugin_host::{
    PluginHandle, PluginProcessConfig, PluginToolExecutor, RemoteCommandHandler,
    RemotePermissionPlugin, start_plugin,
};
use ccb_extension::registry::ToolRegistry;
use ccb_extension::runtime::Runtime;
use ccb_extension::send::{CCB_DISPATCH, register_builtin_descriptors};
use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::adapter_wire::{
    ADAPTER_WIRE_VERSION, AdapterToHost, RecallOutcome, SenderBinding, WireResult,
};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{ActionId, AdapterId, MergedRoomId, MessageId, RoomId, SenderId};
use ccb_proto::message::{DeliveryKey, DeliveryStatus, MessageRemovalKind};
use ccb_proto::permission::Approval;
use ccb_proto::plugin::{PluginCapability, PluginManifest};
use ccb_proto::port::{DeliverOutcome, PortError};
use ccb_proto::profile::{AvatarData, RoomProfile};
use ccb_proto::room::{AdapterConnectionConfig, AdapterRoomConfig, MergedRoom, Room, SenderRef};
use ccb_proto::tool::ToolDescriptor;
use ccb_store::SqliteStore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigMode {
    #[default]
    Managed,
    Mutable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    #[serde(default = "default_bridge_id")]
    pub bridge_id: String,
    #[serde(default)]
    pub config_mode: ConfigMode,
    #[serde(default)]
    pub rooms: Vec<RoomConfig>,
    #[serde(default)]
    pub adapter_connections: Vec<AdapterConnectionConfig>,
    #[serde(default)]
    pub adapter_rooms: Vec<AdapterRoomConfig>,
    #[serde(default)]
    pub merged_rooms: Vec<MergedRoomConfig>,
    #[serde(default)]
    pub adapters: Vec<AdapterProcessConfig>,
    #[serde(default)]
    pub plugins: Vec<PluginConfig>,
    #[serde(default)]
    pub mcp_listen: Option<String>,
    #[serde(default = "default_poll_ms")]
    pub poll_interval_ms: u64,
    #[serde(default = "default_flush_ms")]
    pub flush_interval_ms: u64,
    #[serde(default = "default_database_path")]
    pub database_path: String,
    #[serde(default)]
    pub media: MediaConfig,
}

fn default_bridge_id() -> String {
    "bridge-1".into()
}

fn default_database_path() -> String {
    "state/ccb.sqlite3".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaConfig {
    #[serde(default = "default_media_retention_days")]
    pub retention_days: u64,
    #[serde(default = "default_media_max_bytes")]
    pub max_bytes: u64,
}

fn default_media_retention_days() -> u64 {
    3
}

fn default_media_max_bytes() -> u64 {
    3 * 1024 * 1024 * 1024
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            retention_days: default_media_retention_days(),
            max_bytes: default_media_max_bytes(),
        }
    }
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
            config_mode: ConfigMode::default(),
            rooms: Vec::new(),
            adapter_connections: Vec::new(),
            adapter_rooms: Vec::new(),
            merged_rooms: Vec::new(),
            adapters: Vec::new(),
            plugins: Vec::new(),
            mcp_listen: None,
            poll_interval_ms: default_poll_ms(),
            flush_interval_ms: default_flush_ms(),
            database_path: default_database_path(),
            media: MediaConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomConfig {
    pub id: String,
    pub adapter_id: String,
    #[serde(default)]
    pub capabilities: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergedRoomConfig {
    pub id: String,
    pub rooms: Vec<String>,
}

impl GatewayConfig {
    pub fn from_toml_str(input: &str) -> Result<Self, String> {
        toml::from_str(input).map_err(|e| format!("invalid gateway config: {e}"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginConfig {
    pub plugin_id: String,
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
    pub request_timeout_secs: Option<u64>,
}

const RESTART_BACKOFF_INITIAL: Duration = Duration::from_millis(500);
const RESTART_BACKOFF_MAX: Duration = Duration::from_secs(10);

struct AdapterSlot {
    config: AdapterProcessConfig,
    startup_timeout: Duration,
    deliver_timeout: Duration,
    expected_rooms: Vec<Room>,
    expected_senders: Vec<SenderBinding>,
    adapter: Option<ExternalAdapter>,
    restart_at: Option<Instant>,
    backoff: Duration,
    config_fingerprint: String,
    uses_db_config: bool,
    accept_new_registration: bool,
}

impl AdapterSlot {
    fn schedule_restart(&mut self, now: Instant) -> Duration {
        let delay = self.backoff;
        self.restart_at = Some(now + delay);
        self.backoff = (self.backoff * 2).min(RESTART_BACKOFF_MAX);
        delay
    }
}

struct PluginSlot {
    config: PluginProcessConfig,
    expected_manifest: PluginManifest,
    handle: PluginHandle,
    restart_at: Option<Instant>,
    backoff: Duration,
}

impl PluginSlot {
    fn schedule_restart(&mut self, now: Instant) -> Duration {
        let delay = self.backoff;
        self.restart_at = Some(now + delay);
        self.backoff = (self.backoff * 2).min(RESTART_BACKOFF_MAX);
        delay
    }
}

struct InflightDelivery {
    adapter_id: String,
    request_id: u64,
    key: DeliveryKey,
    started_at: Instant,
}

struct ProcessingIndicator {
    /// 触发本次处理的用户指令消息 ID，用于匹配处理完成信号。
    source_message_id: MessageId,
    /// “正在处理”临时消息在 CCB 消息库中的 canonical ID。
    message_id: MessageId,
    adapter_id: String,
    request_id: u64,
    room_id: RoomId,
    delivery_key: DeliveryKey,
    native_id: Option<String>,
    completed: bool,
    started_at: Instant,
}

struct PendingRecall {
    adapter_id: String,
    request_id: u64,
    room_id: RoomId,
    native_message_id: String,
    message_id: MessageId,
    kind: MessageRemovalKind,
}

pub struct Gateway {
    runtime: Runtime<SqliteStore>,
    external_adapters: BTreeMap<String, AdapterSlot>,
    plugins: BTreeMap<String, PluginSlot>,
    mcp_senders: HashMap<String, String>,
    plugin_tools: BTreeSet<String>,
    mcp_listener: TcpListener,
    mcp_endpoint: String,
    mcp_token: String,
    action_seq: u64,
    poll_interval: Duration,
    flush_interval: Duration,
    last_flush: Instant,
    config: GatewayConfig,
    database_path: String,
    last_config_fingerprint: String,
    last_reload_error: Option<String>,
    inflight_deliveries: Vec<InflightDelivery>,
    processing_indicators: Vec<ProcessingIndicator>,
    pending_recalls: Vec<PendingRecall>,
    processing_done: Arc<Mutex<HashSet<MessageId>>>,
}

fn resolve_config_text(input: &str, vars: &BTreeMap<String, String>) -> Result<String, String> {
    ccb_store::resolve_config_string(input, vars).map_err(|error| error.0)
}

fn resolve_config_value(value: &mut Value, vars: &BTreeMap<String, String>) -> Result<(), String> {
    ccb_store::resolve_config_json(value, vars).map_err(|error| error.0)
}

fn resolve_gateway_config(
    config: &GatewayConfig,
    vars: &BTreeMap<String, String>,
) -> Result<GatewayConfig, String> {
    let mut resolved = config.clone();
    resolved.bridge_id = resolve_config_text(&resolved.bridge_id, vars)?;
    if let Some(listen) = &resolved.mcp_listen {
        resolved.mcp_listen = Some(resolve_config_text(listen, vars)?);
    }
    for room in &mut resolved.rooms {
        room.id = resolve_config_text(&room.id, vars)?;
        room.adapter_id = resolve_config_text(&room.adapter_id, vars)?;
        for value in room.capabilities.values_mut() {
            resolve_config_value(value, vars)?;
        }
    }
    for merged in &mut resolved.merged_rooms {
        merged.id = resolve_config_text(&merged.id, vars)?;
        for room_id in &mut merged.rooms {
            *room_id = resolve_config_text(room_id, vars)?;
        }
    }
    for connection in &mut resolved.adapter_connections {
        connection.id = resolve_config_text(&connection.id, vars)?;
        connection.adapter_id = resolve_config_text(&connection.adapter_id, vars)?;
        resolve_config_value(&mut connection.settings, vars)?;
    }
    for room in &mut resolved.adapter_rooms {
        room.room_id = resolve_config_text(&room.room_id, vars)?;
        room.adapter_id = resolve_config_text(&room.adapter_id, vars)?;
        room.connection_id = resolve_config_text(&room.connection_id, vars)?;
        resolve_config_value(&mut room.settings, vars)?;
    }
    for adapter in &mut resolved.adapters {
        adapter.adapter_id = resolve_config_text(&adapter.adapter_id, vars)?;
        adapter.command = resolve_config_text(&adapter.command, vars)?;
        for arg in &mut adapter.args {
            *arg = resolve_config_text(arg, vars)?;
        }
        for value in adapter.env.values_mut() {
            *value = resolve_config_text(value, vars)?;
        }
        if let Some(cwd) = &adapter.cwd {
            adapter.cwd = Some(resolve_config_text(cwd, vars)?);
        }
    }
    for plugin in &mut resolved.plugins {
        plugin.plugin_id = resolve_config_text(&plugin.plugin_id, vars)?;
        plugin.command = resolve_config_text(&plugin.command, vars)?;
        for arg in &mut plugin.args {
            *arg = resolve_config_text(arg, vars)?;
        }
        for value in plugin.env.values_mut() {
            *value = resolve_config_text(value, vars)?;
        }
        if let Some(cwd) = &plugin.cwd {
            plugin.cwd = Some(resolve_config_text(cwd, vars)?);
        }
    }
    // database_path 用于打开配置数据库本身，不能依赖数据库里的变量。
    Ok(resolved)
}

fn resolve_permission_config(
    permission: &PermissionConfig,
    vars: &BTreeMap<String, String>,
) -> Result<PermissionConfig, String> {
    let mut resolved = permission.clone();
    if let Some(authority) = &resolved.authority {
        resolved.authority = Some(ccb_proto::ids::PluginId::new(resolve_config_text(
            authority.as_str(),
            vars,
        )?));
    }
    let allowlist = std::mem::take(&mut resolved.strict.allowlist.0);
    for permission_char in allowlist {
        resolved
            .strict
            .allowlist
            .0
            .insert(resolve_config_text(&permission_char, vars)?);
    }
    for admin in &mut resolved.admins {
        admin.room_id = RoomId::new(resolve_config_text(admin.room_id.as_str(), vars)?);
        admin.sender_id = SenderId::new(resolve_config_text(admin.sender_id.as_str(), vars)?);
    }
    Ok(resolved)
}

fn resolve_runtime_configs(
    store: &mut SqliteStore,
    config: &GatewayConfig,
    bootstrap: &BootstrapConfig,
) -> Result<(GatewayConfig, BootstrapConfig, bool, String), String> {
    let (raw_config, raw_bootstrap, apply_topology) = match config.config_mode {
        ConfigMode::Managed => {
            store
                .clear_topology()
                .map_err(|error| format!("clear topology in managed mode: {error}"))?;
            store
                .replace_adapter_config(&config.adapter_connections, &config.adapter_rooms)
                .map_err(|error| format!("persist adapter config: {error}"))?;
            let gateway_json = serde_json::to_string(config)
                .map_err(|error| format!("serialize gateway config: {error}"))?;
            let permission_json = serde_json::to_string(&bootstrap.permission)
                .map_err(|error| format!("serialize permission config: {error}"))?;
            store
                .set_runtime_config("gateway", &gateway_json)
                .map_err(|error| format!("persist gateway config: {error}"))?;
            store
                .set_runtime_config("permission", &permission_json)
                .map_err(|error| format!("persist permission config: {error}"))?;
            (config.clone(), bootstrap.clone(), true)
        }
        ConfigMode::Mutable => {
            let (mut effective_config, apply_topology) = match store
                .get_runtime_config("gateway")
                .map_err(|error| {
                format!("load gateway config: {error}")
            })? {
                Some(raw) => {
                    let mut stored: GatewayConfig = serde_json::from_str(&raw)
                        .map_err(|error| format!("decode stored gateway config: {error}"))?;
                    stored.database_path = config.database_path.clone();
                    stored.config_mode = config.config_mode;
                    (stored, false)
                }
                None => {
                    let gateway_json = serde_json::to_string(config)
                        .map_err(|error| format!("serialize gateway config: {error}"))?;
                    store
                        .set_runtime_config("gateway", &gateway_json)
                        .map_err(|error| format!("persist gateway config: {error}"))?;
                    (config.clone(), true)
                }
            };
            let stored_connections = store
                .list_adapter_connections()
                .map_err(|error| format!("load adapter connections: {error}"))?;
            let stored_rooms = store
                .list_adapter_rooms()
                .map_err(|error| format!("load adapter rooms: {error}"))?;
            if stored_connections.is_empty() && stored_rooms.is_empty() {
                store
                    .replace_adapter_config(
                        &effective_config.adapter_connections,
                        &effective_config.adapter_rooms,
                    )
                    .map_err(|error| format!("persist adapter config: {error}"))?;
            } else {
                effective_config.adapter_connections = stored_connections;
                effective_config.adapter_rooms = stored_rooms;
            }
            let effective_bootstrap = match store
                .get_runtime_config("permission")
                .map_err(|error| format!("load permission config: {error}"))?
            {
                Some(raw) => {
                    let permission: PermissionConfig = serde_json::from_str(&raw)
                        .map_err(|error| format!("decode stored permission config: {error}"))?;
                    let loaded = BootstrapConfig { permission };
                    loaded
                        .validate()
                        .map_err(|error| format!("invalid stored permission config: {error}"))?;
                    loaded
                }
                None => {
                    let permission_json = serde_json::to_string(&bootstrap.permission)
                        .map_err(|error| format!("serialize permission config: {error}"))?;
                    store
                        .set_runtime_config("permission", &permission_json)
                        .map_err(|error| format!("persist permission config: {error}"))?;
                    bootstrap.clone()
                }
            };
            (effective_config, effective_bootstrap, apply_topology)
        }
    };
    let vars = store
        .load_config_vars()
        .map_err(|error| format!("load config vars: {error}"))?;
    let resolved_config = resolve_gateway_config(&raw_config, &vars)?;
    let resolved_permission = resolve_permission_config(&raw_bootstrap.permission, &vars)?;
    let vars_digest = store
        .config_vars_digest()
        .map_err(|error| format!("digest config vars: {error}"))?;
    Ok((
        resolved_config,
        BootstrapConfig {
            permission: resolved_permission,
        },
        apply_topology,
        vars_digest,
    ))
}

fn validate_adapter_config(config: &GatewayConfig) -> Result<(), String> {
    if config.media.retention_days == 0 {
        return Err("media.retention_days must be greater than 0".into());
    }
    if config.media.max_bytes == 0 {
        return Err("media.max_bytes must be greater than 0".into());
    }
    let mut connections = BTreeMap::new();
    for connection in &config.adapter_connections {
        if connection.id.trim().is_empty() || connection.adapter_id.trim().is_empty() {
            return Err("adapter connection id and adapter_id must not be empty".into());
        }
        if connections
            .insert(connection.id.as_str(), connection.adapter_id.as_str())
            .is_some()
        {
            return Err(format!("duplicate adapter connection id {}", connection.id));
        }
    }
    let mut rooms = BTreeMap::new();
    for room in &config.adapter_rooms {
        if room.room_id.trim().is_empty() {
            return Err("adapter room room_id must not be empty".into());
        }
        let Some(connection_adapter) = connections.get(room.connection_id.as_str()) else {
            return Err(format!(
                "adapter room {} references unknown connection {}",
                room.room_id, room.connection_id
            ));
        };
        if *connection_adapter != room.adapter_id {
            return Err(format!(
                "adapter room {} adapter_id {} does not match connection {} adapter_id {}",
                room.room_id, room.adapter_id, room.connection_id, connection_adapter
            ));
        }
        if rooms.insert(room.room_id.as_str(), ()).is_some() {
            return Err(format!("duplicate adapter room {}", room.room_id));
        }
    }
    Ok(())
}

fn adapter_config_fingerprint(config: &GatewayConfig, adapter_id: &str) -> String {
    let mut connections: Vec<AdapterConnectionConfig> = config
        .adapter_connections
        .iter()
        .filter(|connection| connection.adapter_id == adapter_id)
        .cloned()
        .collect();
    connections.sort_by(|a, b| a.id.cmp(&b.id));
    let mut rooms: Vec<AdapterRoomConfig> = config
        .adapter_rooms
        .iter()
        .filter(|room| room.adapter_id == adapter_id)
        .cloned()
        .collect();
    rooms.sort_by(|a, b| a.room_id.cmp(&b.room_id));
    serde_json::to_string(&(connections, rooms)).unwrap_or_default()
}

fn runtime_config_fingerprint(
    config: &GatewayConfig,
    permission: &PermissionConfig,
    vars_digest: &str,
) -> String {
    serde_json::to_string(&(config, permission, vars_digest)).unwrap_or_default()
}

fn adapter_env(
    mcp_endpoint: &str,
    mcp_token: &str,
    database_path: &str,
    adapter_id: &str,
    uses_db_config: bool,
    media: &MediaConfig,
) -> Vec<(String, String)> {
    let state_dir = std::path::Path::new(database_path)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut env = vec![
        ("CCB_GATEWAY_MCP_ENDPOINT".into(), mcp_endpoint.to_string()),
        ("CCB_GATEWAY_MCP_TOKEN".into(), mcp_token.to_string()),
        (
            "CCB_ATTACHMENT_STAGING_DIR".into(),
            state_dir.join("attachments").to_string_lossy().into_owned(),
        ),
        (
            "CCB_MEDIA_CACHE_DIR".into(),
            state_dir.join("media-cache").to_string_lossy().into_owned(),
        ),
        (
            "CCB_MEDIA_RETENTION_SECS".into(),
            media
                .retention_days
                .saturating_mul(24 * 60 * 60)
                .to_string(),
        ),
        ("CCB_MEDIA_MAX_BYTES".into(), media.max_bytes.to_string()),
    ];
    if uses_db_config {
        env.push(("CCB_ADAPTER_CONFIG_DB".into(), database_path.to_string()));
        env.push(("CCB_ADAPTER_ID".into(), adapter_id.to_string()));
    }
    env
}

fn load_runtime_state(
    store: &SqliteStore,
    database_path: &str,
    fallback_permission: &PermissionConfig,
) -> Result<(GatewayConfig, PermissionConfig, String), String> {
    let raw = store
        .get_runtime_config("gateway")
        .map_err(|error| format!("load gateway config: {error}"))?
        .ok_or_else(|| "runtime_config gateway is missing".to_string())?;
    let mut config: GatewayConfig = serde_json::from_str(&raw)
        .map_err(|error| format!("decode stored gateway config: {error}"))?;
    config.database_path = database_path.to_string();
    config.adapter_connections = store
        .list_adapter_connections()
        .map_err(|error| format!("load adapter connections: {error}"))?;
    config.adapter_rooms = store
        .list_adapter_rooms()
        .map_err(|error| format!("load adapter rooms: {error}"))?;
    let permission = match store
        .get_runtime_config("permission")
        .map_err(|error| format!("load permission config: {error}"))?
    {
        Some(raw) => {
            let permission: PermissionConfig = serde_json::from_str(&raw)
                .map_err(|error| format!("decode stored permission config: {error}"))?;
            let loaded = BootstrapConfig { permission };
            loaded
                .validate()
                .map_err(|error| format!("invalid stored permission config: {error}"))?;
            loaded.permission
        }
        None => fallback_permission.clone(),
    };
    let vars = store
        .load_config_vars()
        .map_err(|error| format!("load config vars: {error}"))?;
    let config = resolve_gateway_config(&config, &vars)?;
    let permission = resolve_permission_config(&permission, &vars)?;
    validate_adapter_config(&config)?;
    let vars_digest = store
        .config_vars_digest()
        .map_err(|error| format!("digest config vars: {error}"))?;
    let fingerprint = runtime_config_fingerprint(&config, &permission, &vars_digest);
    Ok((config, permission, fingerprint))
}

impl Gateway {
    pub fn new(config: GatewayConfig, bootstrap: &BootstrapConfig) -> Result<Self, String> {
        let mut store = SqliteStore::open(&config.database_path)
            .map_err(|error| format!("open database {}: {error}", config.database_path))?;
        let (config, bootstrap, apply_topology, vars_digest) =
            resolve_runtime_configs(&mut store, &config, bootstrap)?;
        validate_adapter_config(&config)?;
        let bootstrap = &bootstrap;
        let state_store: Arc<dyn ApprovalAuditStore> = Arc::new(store.clone());
        let mut bridge = Bridge::new(config.bridge_id.clone(), store);
        let mut registered_rooms: BTreeMap<String, String> = BTreeMap::new();
        for room in &config.rooms {
            if apply_topology {
                let mut built = Room::new(
                    RoomId::new(room.id.clone()),
                    AdapterId::new(room.adapter_id.clone()),
                );
                built.capabilities = room.capabilities.clone();
                bridge.register_room(built);
                registered_rooms.insert(room.id.clone(), room.adapter_id.clone());
            } else if let Some(existing) =
                bridge.repository().get_room(&RoomId::new(room.id.clone()))
            {
                registered_rooms.insert(
                    existing.id.as_str().to_string(),
                    existing.adapter_id.as_str().to_string(),
                );
            }
        }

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

        let mut external_adapters = BTreeMap::new();
        let mut mcp_senders = HashMap::new();
        for adapter_config in &config.adapters {
            if adapter_config.adapter_id.is_empty() {
                return Err("adapter adapter_id must not be empty".into());
            }
            if external_adapters.contains_key(&adapter_config.adapter_id) {
                return Err(format!(
                    "duplicate adapter_id {}",
                    adapter_config.adapter_id
                ));
            }
            let startup_timeout =
                Duration::from_secs(adapter_config.startup_timeout_secs.unwrap_or(5));
            let deliver_timeout =
                Duration::from_secs(adapter_config.deliver_timeout_secs.unwrap_or(300));
            let uses_db_config = config
                .adapter_connections
                .iter()
                .any(|connection| connection.adapter_id == adapter_config.adapter_id);
            let adapter_env = adapter_env(
                &mcp_endpoint,
                &mcp_token,
                &config.database_path,
                &adapter_config.adapter_id,
                uses_db_config,
                &config.media,
            );
            let mut started = ExternalAdapter::start(
                adapter_config,
                &adapter_env,
                startup_timeout,
                deliver_timeout,
            )?;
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
                let mut updated_room = room.clone();
                if let Some(existing) = bridge.repository().get_room(&updated_room.id) {
                    if updated_room.name.is_none() {
                        updated_room.name = existing.name;
                    }
                    if updated_room.avatar.is_none() {
                        updated_room.avatar = existing.avatar;
                    }
                }
                bridge.register_room(updated_room);
                registered_rooms.insert(
                    room.id.as_str().to_string(),
                    room.adapter_id.as_str().to_string(),
                );
            }
            for binding in &started.senders {
                if let Some(existing) = mcp_senders.insert(
                    binding.room_id.as_str().to_string(),
                    binding.sender_id.as_str().to_string(),
                ) {
                    started.adapter.shutdown();
                    return Err(format!(
                        "multiple adapters registered MCP sender for room {} (existing {existing})",
                        binding.room_id
                    ));
                }
            }
            if let Err(error) =
                apply_registration_profiles(&mut bridge, &started.room_profiles, &started.senders)
            {
                started.adapter.shutdown();
                return Err(error);
            }
            external_adapters.insert(
                adapter_config.adapter_id.clone(),
                AdapterSlot {
                    config: adapter_config.clone(),
                    startup_timeout,
                    deliver_timeout,
                    expected_rooms: normalized_rooms(started.rooms),
                    expected_senders: normalized_senders(started.senders),
                    adapter: Some(started.adapter),
                    restart_at: None,
                    backoff: RESTART_BACKOFF_INITIAL,
                    config_fingerprint: adapter_config_fingerprint(
                        &config,
                        &adapter_config.adapter_id,
                    ),
                    uses_db_config,
                    accept_new_registration: false,
                },
            );
        }
        if apply_topology {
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
        }

        let mut plugins = BTreeMap::new();
        let mut plugin_manifests: BTreeMap<String, PluginManifest> = BTreeMap::new();
        for plugin_config in &config.plugins {
            if plugin_config.plugin_id.trim().is_empty() {
                return Err("plugin plugin_id must not be empty".into());
            }
            if plugins.contains_key(&plugin_config.plugin_id) {
                return Err(format!("duplicate plugin_id {}", plugin_config.plugin_id));
            }
            let launch = PluginProcessConfig {
                plugin_id: plugin_config.plugin_id.clone(),
                command: plugin_config.command.clone(),
                args: plugin_config.args.clone(),
                env: plugin_config.env.clone(),
                cwd: plugin_config.cwd.clone(),
                startup_timeout: Duration::from_secs(
                    plugin_config.startup_timeout_secs.unwrap_or(5),
                ),
                request_timeout: Duration::from_secs(
                    plugin_config.request_timeout_secs.unwrap_or(5),
                ),
            };
            let started = start_plugin(&launch)?;
            plugin_manifests.insert(plugin_config.plugin_id.clone(), started.manifest.clone());
            plugins.insert(
                plugin_config.plugin_id.clone(),
                PluginSlot {
                    config: launch,
                    expected_manifest: started.manifest,
                    handle: started.handle,
                    restart_at: None,
                    backoff: RESTART_BACKOFF_INITIAL,
                },
            );
        }

        let mut registry = ToolRegistry::new();
        register_builtin_descriptors(&mut registry)
            .map_err(|e| format!("register builtin tools: {e}"))?;
        for (plugin_id, manifest) in &plugin_manifests {
            let handle = plugins
                .get(plugin_id)
                .map(|slot| slot.handle.clone())
                .expect("plugin manifest registered with handle");
            for descriptor in &manifest.tools {
                registry
                    .register(
                        descriptor.clone(),
                        Box::new(PluginToolExecutor::new(handle.clone())),
                    )
                    .map_err(|e| {
                        format!("register plugin {plugin_id} tool {}: {e}", descriptor.name)
                    })?;
            }
        }
        let authority_plugin = match bootstrap.permission.mode {
            PermissionMode::Plugin => {
                let authority = bootstrap.permission.authority.as_ref().ok_or_else(|| {
                    "permission.mode=plugin requires permission.authority".to_string()
                })?;
                let plugin_id = authority.as_str();
                let manifest = plugin_manifests.get(plugin_id).ok_or_else(|| {
                    format!(
                        "permission authority plugin {plugin_id} is not configured in [[plugins]]"
                    )
                })?;
                if !manifest
                    .capabilities
                    .contains(&PluginCapability::Permission)
                {
                    return Err(format!(
                        "permission authority plugin {plugin_id} does not declare permission capability"
                    ));
                }
                let handle = plugins
                    .get(plugin_id)
                    .map(|slot| slot.handle.clone())
                    .expect("plugin manifest registered with handle");
                let remote = RemotePermissionPlugin::new(handle);
                (
                    PermissionService::with_plugin(
                        bootstrap.permission.clone(),
                        Box::new(remote.clone()),
                    ),
                    Some(remote),
                )
            }
            _ => (PermissionService::from_bootstrap(bootstrap), None),
        };
        let journal = AuditJournal::with_store(state_store.clone())
            .map_err(|error| format!("load audit journal: {error}"))?;
        let mut permissions = authority_plugin.0;
        permissions.set_journal(journal);
        let approvals = new_approval_handle_with_store(state_store.clone())
            .map_err(|error| format!("load approvals: {error}"))?;
        let bus = ActionBus::with_approvals(registry, permissions, approvals);
        let mut runtime = Runtime::new(bridge, bus);

        let engine = build_command_engine(&mut runtime, &plugins, &plugin_manifests)?;
        runtime.set_command_engine(engine);

        let (approved_tx, approved_rx) =
            std::sync::mpsc::channel::<ccb_extension::approval::ApprovedAction>();
        runtime.set_approved_sink(approved_tx);
        let mut approved_runtime = runtime.fork_worker();
        std::thread::Builder::new()
            .name("ccb-approved-executor".into())
            .spawn(move || {
                while let Ok(item) = approved_rx.recv() {
                    let result = approved_runtime.execute_approved_action(&item.action);
                    if !matches!(result, ActionResult::Succeeded { .. }) {
                        eprintln!(
                            "ccb-gateway: approved action {} ({}) for ticket {} returned {:?}",
                            item.action.id, item.action.action_type, item.ticket_id, result
                        );
                    }
                }
            })
            .map_err(|error| format!("spawn approved execution worker: {error}"))?;

        let poll_interval = Duration::from_millis(config.poll_interval_ms.max(1));
        let flush_interval = Duration::from_millis(config.flush_interval_ms.max(1));
        let last_config_fingerprint =
            runtime_config_fingerprint(&config, &bootstrap.permission, &vars_digest);
        let database_path = config.database_path.clone();

        let plugin_tools: BTreeSet<String> = plugins
            .values()
            .flat_map(|slot| {
                slot.expected_manifest
                    .tools
                    .iter()
                    .map(|tool| tool.name.clone())
            })
            .collect();
        Ok(Self {
            runtime,
            external_adapters,
            plugins,
            mcp_senders,
            plugin_tools,
            mcp_listener,
            mcp_endpoint,
            mcp_token,
            action_seq: 0,
            poll_interval,
            flush_interval,
            last_flush: Instant::now(),
            config,
            database_path,
            last_config_fingerprint,
            last_reload_error: None,
            inflight_deliveries: Vec::new(),
            processing_indicators: Vec::new(),
            pending_recalls: Vec::new(),
            processing_done: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    pub fn mcp_endpoint(&self) -> &str {
        &self.mcp_endpoint
    }

    pub fn mcp_token(&self) -> &str {
        &self.mcp_token
    }

    pub fn runtime(&self) -> &Runtime<SqliteStore> {
        &self.runtime
    }

    /// 跑一轮主循环。`poll_timeout` 用于等待平台入站事件（有事件会提前返回）。
    pub fn tick(&mut self, poll_timeout: Duration) -> Result<(), String> {
        let mut dirty = false;
        std::thread::sleep(poll_timeout);

        self.supervise_plugins();

        match self.reload_runtime_config() {
            Ok(true) => dirty = true,
            Ok(false) => self.last_reload_error = None,
            Err(error) => {
                if self.last_reload_error.as_deref() != Some(error.as_str()) {
                    eprintln!("ccb-gateway: config reload failed: {error}");
                    self.last_reload_error = Some(error);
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
            let started = self.dispatch_outbox();
            self.last_flush = Instant::now();
            if started > 0 {
                // Give adapters that answer immediately a moment to post their
                // DeliverResult; slow deliveries continue asynchronously.
                std::thread::sleep(Duration::from_millis(3));
                self.poll_external_adapters();
            }
        }
        self.drive_processing_indicators();
        self.expire_inflight_deliveries();
        Ok(())
    }

    pub fn run(&mut self) -> Result<(), String> {
        loop {
            self.tick(self.poll_interval)?;
        }
    }

    pub fn shutdown(self) {
        let Self {
            mut external_adapters,
            plugins,
            ..
        } = self;
        for (_, plugin) in &plugins {
            plugin.handle.shutdown();
        }
        for (_, adapter) in external_adapters.iter_mut() {
            if let Some(adapter) = adapter.adapter.as_mut() {
                adapter.shutdown();
            }
        }
    }

    fn supervise_plugins(&mut self) {
        let now = Instant::now();
        for (plugin_id, slot) in &mut self.plugins {
            if slot.restart_at.is_none() && !slot.handle.is_running() {
                let delay = slot.schedule_restart(now);
                eprintln!("ccb-gateway: plugin {plugin_id} exited; restarting in {delay:?}");
            }
        }
        let due: Vec<String> = self
            .plugins
            .iter()
            .filter(|(_, slot)| slot.restart_at.is_some_and(|at| at <= now))
            .map(|(plugin_id, _)| plugin_id.clone())
            .collect();
        for plugin_id in due {
            match self.restart_plugin(&plugin_id) {
                Ok(()) => {}
                Err(error) => {
                    let delay = match self.plugins.get_mut(&plugin_id) {
                        Some(slot) => slot.schedule_restart(Instant::now()),
                        None => RESTART_BACKOFF_INITIAL,
                    };
                    eprintln!("ccb-gateway: {error}; retrying in {delay:?}");
                }
            }
        }
    }

    fn restart_plugin(&mut self, plugin_id: &str) -> Result<(), String> {
        let (config, expected_manifest, handle) = {
            let slot = self
                .plugins
                .get(plugin_id)
                .ok_or_else(|| format!("unknown plugin {plugin_id}"))?;
            (
                slot.config.clone(),
                slot.expected_manifest.clone(),
                slot.handle.clone(),
            )
        };
        handle
            .restart(&config, &expected_manifest)
            .map_err(|error| format!("plugin {plugin_id} restart failed: {error}"))?;
        let slot = self.plugins.get_mut(plugin_id).expect("plugin slot exists");
        slot.restart_at = None;
        slot.backoff = RESTART_BACKOFF_INITIAL;
        eprintln!("ccb-gateway: plugin {plugin_id} restarted");
        Ok(())
    }

    fn poll_external_adapters(&mut self) -> bool {
        let adapter_ids: Vec<String> = self.external_adapters.keys().cloned().collect();
        let mut dirty = false;
        for adapter_id in adapter_ids {
            let events = match self.external_adapters.get_mut(&adapter_id) {
                Some(slot) => slot
                    .adapter
                    .as_mut()
                    .map(ExternalAdapter::poll)
                    .unwrap_or_default(),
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
                        let result = match self.runtime.ingest_inbound(envelope) {
                            Ok(outcome) => {
                                if let Some(CommandOutcome::Failed { command, error }) =
                                    &outcome.command.command
                                {
                                    eprintln!(
                                        "ccb-gateway: command /{command} failed: {:?} {}",
                                        error.code, error.message
                                    );
                                }
                                if let Some(CommandOutcome::Deferred {
                                    command,
                                    message_id,
                                }) = &outcome.command.command
                                {
                                    let command = command.clone();
                                    let worker_command = command.clone();
                                    let message_id = message_id.clone();
                                    if let Err(error) =
                                        self.start_processing_indicators(&message_id, &command)
                                    {
                                        eprintln!(
                                            "ccb-gateway: cannot send processing indicator for /{command}: {error}"
                                        );
                                    }
                                    let done_id = message_id.clone();
                                    let spawn_fallback_id = message_id.clone();
                                    let processing_done = self.processing_done.clone();
                                    let mut worker = self.runtime.fork_worker();
                                    let spawned = std::thread::Builder::new()
                                        .name(format!("ccb-command-{command}"))
                                        .spawn(move || {
                                            if let Err(error) =
                                                worker.execute_deferred_command(&message_id)
                                            {
                                                eprintln!(
                                                    "ccb-gateway: command /{worker_command} failed: {:?} {}",
                                                    error.code, error.message
                                                );
                                            }
                                            if let Ok(mut done) = processing_done.lock() {
                                                done.insert(done_id);
                                            }
                                        });
                                    if let Err(error) = spawned {
                                        if let Ok(mut done) = self.processing_done.lock() {
                                            done.insert(spawn_fallback_id);
                                        }
                                        eprintln!(
                                            "ccb-gateway: cannot spawn command worker for /{command}: {error}"
                                        );
                                    }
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
                        let sent = self
                            .external_adapters
                            .get_mut(&adapter_id)
                            .and_then(|slot| slot.adapter.as_mut())
                            .map(|adapter| adapter.send_ingest_result(request_id, result));
                        if let Some(Err(error)) = sent {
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
                    AdapterEvent::Message(AdapterToHost::Reloaded { .. }) => {
                        eprintln!(
                            "ccb-gateway: adapter {adapter_id} sent unexpected reload result"
                        );
                    }
                    AdapterEvent::Message(AdapterToHost::FetchAvatar { request_id, hash }) => {
                        let result = avatar_data_result(self.runtime.bridge().repository(), &hash);
                        let sent = self
                            .external_adapters
                            .get_mut(&adapter_id)
                            .and_then(|slot| slot.adapter.as_mut())
                            .map(|adapter| adapter.send_avatar_blob(request_id, result));
                        if let Some(Err(error)) = sent {
                            eprintln!(
                                "ccb-gateway: adapter {adapter_id}: {:?} {}",
                                error.code, error.message
                            );
                        }
                    }
                    AdapterEvent::Message(AdapterToHost::UpdateRoom {
                        room_id,
                        name,
                        avatar,
                    }) => {
                        let owned = self
                            .runtime
                            .bridge()
                            .repository()
                            .get_room(&room_id)
                            .is_some_and(|room| room.adapter_id.as_str() == adapter_id.as_str());
                        if !owned {
                            eprintln!(
                                "ccb-gateway: adapter {adapter_id} sent room profile update for room {room_id} it does not own"
                            );
                            continue;
                        }
                        if let Err(error) = self
                            .runtime
                            .bridge_mut()
                            .apply_room_profile(&room_id, name, avatar)
                        {
                            eprintln!(
                                "ccb-gateway: room profile update for {room_id} failed: {:?} {}",
                                error.code, error.message
                            );
                        }
                    }
                    AdapterEvent::Message(AdapterToHost::DeliverResult { request_id, result }) => {
                        let matched = self
                            .inflight_deliveries
                            .iter()
                            .position(|inflight| {
                                inflight.adapter_id == adapter_id
                                    && inflight.request_id == request_id
                            })
                            .map(|index| self.inflight_deliveries.remove(index).key);
                        if let Some(key) = matched {
                            let outcome = match result {
                                WireResult::Ok { value } => value,
                                WireResult::Err { error } => DeliverOutcome::Failed {
                                    error: error.message,
                                    retryable: error.retryable,
                                },
                            };
                            self.complete_delivery(key, outcome);
                            dirty = true;
                        } else {
                            eprintln!(
                                "ccb-gateway: adapter {adapter_id} sent unexpected deliver result"
                            );
                        }
                    }
                    AdapterEvent::Message(AdapterToHost::EphemeralReplyResult {
                        request_id,
                        result,
                    }) => {
                        let index = self.processing_indicators.iter().position(|indicator| {
                            indicator.adapter_id == adapter_id && indicator.request_id == request_id
                        });
                        if let Some(index) = index {
                            let indicator_message_id =
                                self.processing_indicators[index].message_id.clone();
                            let room_id = self.processing_indicators[index].room_id.clone();
                            let delivery_key =
                                self.processing_indicators[index].delivery_key.clone();
                            let outcome = match result {
                                WireResult::Ok { value } => value,
                                WireResult::Err { error } => {
                                    eprintln!(
                                        "ccb-gateway: adapter {adapter_id} ephemeral reply failed: {:?} {}",
                                        error.code, error.message
                                    );
                                    DeliverOutcome::Failed {
                                        error: error.message,
                                        retryable: false,
                                    }
                                }
                            };
                            let sent_native_id = match &outcome {
                                DeliverOutcome::Sent { parts } if parts.len() == 1 => parts
                                    .first()
                                    .map(|part| part.native_id.trim().to_string())
                                    .filter(|id| !id.is_empty()),
                                _ => None,
                            };
                            if let Some(native_id) = sent_native_id {
                                self.processing_indicators[index].native_id =
                                    Some(native_id.clone());
                                eprintln!(
                                    "ccb-gateway: processing indicator sent for {indicator_message_id} room={room_id} ({native_id})"
                                );
                            } else {
                                eprintln!(
                                    "ccb-gateway: adapter {adapter_id} ephemeral reply not sent: {outcome:?}"
                                );
                                self.processing_indicators.remove(index);
                            }
                            if let Err(error) = self
                                .runtime
                                .bridge_mut()
                                .apply_delivery_update(delivery_key, outcome)
                            {
                                eprintln!(
                                    "ccb-gateway: cannot update ephemeral delivery: {:?} {}",
                                    error.code, error.message
                                );
                            }
                        } else {
                            eprintln!(
                                "ccb-gateway: adapter {adapter_id} sent unexpected ephemeral reply result"
                            );
                        }
                    }
                    AdapterEvent::Message(AdapterToHost::RecallMessageResult {
                        request_id,
                        result,
                    }) => {
                        let index = self.pending_recalls.iter().position(|recall| {
                            recall.adapter_id == adapter_id && recall.request_id == request_id
                        });
                        let Some(index) = index else {
                            eprintln!(
                                "ccb-gateway: adapter {adapter_id} sent unexpected recall result {request_id}"
                            );
                            continue;
                        };
                        let recall = self.pending_recalls.remove(index);
                        match result {
                            WireResult::Ok {
                                value: RecallOutcome::Recalled,
                            } => match self.runtime.bridge_mut().mark_message_removed(
                                &recall.room_id,
                                &recall.native_message_id,
                                recall.kind,
                            ) {
                                Ok(Some(message_id)) => {
                                    eprintln!(
                                        "ccb-gateway: recalled message {message_id} room={} ({}) as {:?}",
                                        recall.room_id, recall.native_message_id, recall.kind
                                    );
                                    self.schedule_message_recalls(&message_id, recall.kind);
                                }
                                Ok(None) => eprintln!(
                                    "ccb-gateway: recalled message room={} ({}) no longer exists in CCB",
                                    recall.room_id, recall.native_message_id
                                ),
                                Err(error) => eprintln!(
                                    "ccb-gateway: cannot mark recalled message {}: {:?} {}",
                                    recall.message_id, error.code, error.message
                                ),
                            },
                            WireResult::Err { error } => {
                                eprintln!(
                                    "ccb-gateway: adapter {adapter_id} recall {request_id} failed: {:?} {}",
                                    error.code, error.message
                                );
                            }
                        }
                    }
                    AdapterEvent::Message(AdapterToHost::DeliveryUpdate {
                        message_id,
                        target_room_id,
                        outcome,
                    }) => {
                        let owned = self
                            .runtime
                            .bridge()
                            .repository()
                            .get_room(&target_room_id)
                            .is_some_and(|room| room.adapter_id.as_str() == adapter_id.as_str());
                        if !owned {
                            eprintln!(
                                "ccb-gateway: adapter {adapter_id} sent delivery update for room {target_room_id} it does not own"
                            );
                            continue;
                        }
                        let key = DeliveryKey {
                            message_id,
                            target_room_id,
                        };
                        match self
                            .runtime
                            .bridge_mut()
                            .apply_delivery_update(key.clone(), outcome)
                        {
                            Ok(delivery) => {
                                self.inflight_deliveries
                                    .retain(|inflight| inflight.key != key);
                                let detail = delivery
                                    .error
                                    .as_deref()
                                    .map(|error| format!(": {error}"))
                                    .or_else(|| {
                                        delivery
                                            .skip_reason
                                            .as_deref()
                                            .map(|reason| format!(" (skipped: {reason})"))
                                    })
                                    .unwrap_or_default();
                                eprintln!(
                                    "ccb-gateway: delivery {} -> {} status {:?}{detail}",
                                    delivery.message_id, delivery.target_room_id, delivery.status
                                );
                            }
                            Err(error) => eprintln!(
                                "ccb-gateway: delivery update failed: {:?} {}",
                                error.code, error.message
                            ),
                        }
                    }
                    AdapterEvent::Message(AdapterToHost::MessageRemoved {
                        room_id,
                        native_message_id,
                        kind,
                    }) => {
                        let owned = self
                            .runtime
                            .bridge()
                            .repository()
                            .get_room(&room_id)
                            .is_some_and(|room| room.adapter_id.as_str() == adapter_id.as_str());
                        if !owned {
                            eprintln!(
                                "ccb-gateway: adapter {adapter_id} reported removal for room {room_id} it does not own"
                            );
                            continue;
                        }
                        match self.runtime.bridge_mut().mark_message_removed(
                            &room_id,
                            &native_message_id,
                            kind,
                        ) {
                            Ok(Some(message_id)) => {
                                eprintln!(
                                    "ccb-gateway: marked message {message_id} room={room_id} native={native_message_id} as {kind:?}"
                                );
                                self.schedule_message_recalls(&message_id, kind);
                            }
                            Ok(None) => eprintln!(
                                "ccb-gateway: removal event for unknown message room={room_id} native={native_message_id}"
                            ),
                            Err(error) => eprintln!(
                                "ccb-gateway: cannot mark message removed: {:?} {}",
                                error.code, error.message
                            ),
                        }
                    }
                    AdapterEvent::Error(error) => {
                        eprintln!("ccb-gateway: adapter {adapter_id}: {error}");
                    }
                    AdapterEvent::Exited => {}
                }
            }
            let running = self
                .external_adapters
                .get(&adapter_id)
                .and_then(|slot| slot.adapter.as_ref())
                .is_some_and(ExternalAdapter::is_running);
            if !running {
                self.fail_inflight_for_adapter(
                    &adapter_id,
                    &format!("adapter {adapter_id} exited before delivery result"),
                );
                if let Some(slot) = self.external_adapters.get_mut(&adapter_id)
                    && slot.adapter.take().is_some()
                {
                    let delay = slot.schedule_restart(Instant::now());
                    eprintln!("ccb-gateway: adapter {adapter_id} exited; restarting in {delay:?}");
                }
            }
        }

        let now = Instant::now();
        let due: Vec<String> = self
            .external_adapters
            .iter()
            .filter(|(_, slot)| {
                slot.adapter.is_none() && slot.restart_at.is_some_and(|at| at <= now)
            })
            .map(|(adapter_id, _)| adapter_id.clone())
            .collect();
        for adapter_id in due {
            match self.restart_adapter(&adapter_id) {
                Ok(()) => {
                    dirty = true;
                }
                Err(error) => {
                    let delay = match self.external_adapters.get_mut(&adapter_id) {
                        Some(slot) => slot.schedule_restart(Instant::now()),
                        None => RESTART_BACKOFF_INITIAL,
                    };
                    eprintln!(
                        "ccb-gateway: adapter {adapter_id} restart failed: {error}; retrying in {delay:?}"
                    );
                }
            }
        }
        dirty
    }

    fn spawn_adapter(
        &self,
        config: &AdapterProcessConfig,
        uses_db_config: bool,
        startup_timeout: Duration,
        deliver_timeout: Duration,
    ) -> Result<StartedExternalAdapter, String> {
        let env = adapter_env(
            &self.mcp_endpoint,
            &self.mcp_token,
            &self.database_path,
            &config.adapter_id,
            uses_db_config,
            &self.config.media,
        );
        ExternalAdapter::start(config, &env, startup_timeout, deliver_timeout)
    }

    fn restart_adapter(&mut self, adapter_id: &str) -> Result<(), String> {
        let (
            config,
            startup_timeout,
            deliver_timeout,
            expected_rooms,
            expected_senders,
            uses_db_config,
            accept_new_registration,
        ) = {
            let slot = self
                .external_adapters
                .get(adapter_id)
                .ok_or_else(|| format!("unknown adapter {adapter_id}"))?;
            (
                slot.config.clone(),
                slot.startup_timeout,
                slot.deliver_timeout,
                slot.expected_rooms.clone(),
                slot.expected_senders.clone(),
                slot.uses_db_config,
                slot.accept_new_registration,
            )
        };
        let mut started =
            self.spawn_adapter(&config, uses_db_config, startup_timeout, deliver_timeout)?;
        if !accept_new_registration
            && let Err(error) = validate_restart_registration(
                &expected_rooms,
                &expected_senders,
                &started.rooms,
                &started.senders,
            )
        {
            started.adapter.shutdown();
            return Err(format!("restart registration rejected: {error}"));
        }
        if accept_new_registration {
            let slot = self
                .external_adapters
                .get_mut(adapter_id)
                .expect("adapter slot exists");
            slot.expected_rooms = normalized_rooms(started.rooms.clone());
            slot.expected_senders = normalized_senders(started.senders.clone());
            let config_snapshot = self.config.clone();
            if let Err(error) = self.rebuild_topology(&config_snapshot) {
                started.adapter.shutdown();
                return Err(error);
            }
        }
        if let Err(error) = apply_registration_profiles(
            self.runtime.bridge_mut(),
            &started.room_profiles,
            &started.senders,
        ) {
            started.adapter.shutdown();
            return Err(error);
        }
        let slot = self
            .external_adapters
            .get_mut(adapter_id)
            .expect("adapter slot exists");
        slot.adapter = Some(started.adapter);
        slot.restart_at = None;
        slot.backoff = RESTART_BACKOFF_INITIAL;
        slot.accept_new_registration = false;
        eprintln!("ccb-gateway: adapter {adapter_id} restarted");
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_adapter_restart(
        &mut self,
        adapter_id: &str,
        desired: &AdapterProcessConfig,
        desired_startup: Duration,
        desired_deliver: Duration,
        desired_fingerprint: String,
        desired_uses_db: bool,
        old_rooms: Vec<Room>,
        old_senders: Vec<SenderBinding>,
    ) {
        if let Some(mut old) = self.external_adapters.remove(adapter_id)
            && let Some(mut adapter) = old.adapter.take()
        {
            adapter.shutdown();
        }
        let now = Instant::now();
        self.external_adapters.insert(
            adapter_id.to_string(),
            AdapterSlot {
                config: desired.clone(),
                startup_timeout: desired_startup,
                deliver_timeout: desired_deliver,
                expected_rooms: old_rooms,
                expected_senders: old_senders,
                adapter: None,
                restart_at: Some(now + RESTART_BACKOFF_INITIAL),
                backoff: RESTART_BACKOFF_INITIAL,
                config_fingerprint: desired_fingerprint,
                uses_db_config: desired_uses_db,
                accept_new_registration: true,
            },
        );
    }

    pub fn reload_runtime_config(&mut self) -> Result<bool, String> {
        let current_permission = self.runtime.bus().permissions().config().clone();
        let (config, permission, fingerprint) = {
            let store = self.runtime.bridge().repository();
            load_runtime_state(store, &self.database_path, &current_permission)?
        };
        if fingerprint == self.last_config_fingerprint {
            return Ok(false);
        }
        self.apply_runtime_state(config, permission)?;
        self.last_config_fingerprint = fingerprint;
        self.last_reload_error = None;
        eprintln!("ccb-gateway: runtime config reloaded");
        Ok(true)
    }

    fn apply_runtime_state(
        &mut self,
        config: GatewayConfig,
        permission: PermissionConfig,
    ) -> Result<(), String> {
        validate_adapter_config(&config)?;
        self.config.media = config.media.clone();
        let mut desired_adapters: BTreeMap<String, AdapterProcessConfig> = BTreeMap::new();
        for adapter in &config.adapters {
            if adapter.adapter_id.trim().is_empty() {
                return Err("adapter adapter_id must not be empty".into());
            }
            if desired_adapters
                .insert(adapter.adapter_id.clone(), adapter.clone())
                .is_some()
            {
                return Err(format!("duplicate adapter_id {}", adapter.adapter_id));
            }
        }
        if permission.mode == PermissionMode::Plugin {
            let authority = permission.authority.as_ref().ok_or_else(|| {
                "permission.mode=plugin requires permission.authority".to_string()
            })?;
            let manifest = self
                .plugins
                .get(authority.as_str())
                .map(|slot| &slot.expected_manifest)
                .ok_or_else(|| {
                    format!(
                        "permission authority plugin {authority} is not configured in [[plugins]]"
                    )
                })?;
            if !manifest
                .capabilities
                .contains(&PluginCapability::Permission)
            {
                return Err(format!(
                    "permission authority plugin {authority} does not declare permission capability"
                ));
            }
        }

        let mut profiles_to_apply: Vec<(Vec<RoomProfile>, Vec<SenderBinding>)> = Vec::new();
        let adapter_ids: Vec<String> = desired_adapters.keys().cloned().collect();
        for adapter_id in adapter_ids {
            let desired = desired_adapters
                .get(&adapter_id)
                .expect("adapter id collected from keys");
            let desired_startup = Duration::from_secs(desired.startup_timeout_secs.unwrap_or(5));
            let desired_deliver = Duration::from_secs(desired.deliver_timeout_secs.unwrap_or(300));
            let desired_uses_db = config
                .adapter_connections
                .iter()
                .any(|connection| connection.adapter_id == adapter_id);
            let desired_fingerprint = adapter_config_fingerprint(&config, &adapter_id);
            let existing = self.external_adapters.get(&adapter_id).map(|slot| {
                (
                    slot.config.clone(),
                    slot.startup_timeout,
                    slot.deliver_timeout,
                    slot.expected_rooms.clone(),
                    slot.expected_senders.clone(),
                    slot.uses_db_config,
                    slot.config_fingerprint.clone(),
                )
            });
            match existing {
                None => {
                    let started = self.spawn_adapter(
                        desired,
                        desired_uses_db,
                        desired_startup,
                        desired_deliver,
                    )?;
                    let expected_rooms = normalized_rooms(started.rooms);
                    let expected_senders = normalized_senders(started.senders.clone());
                    profiles_to_apply.push((started.room_profiles, started.senders));
                    self.external_adapters.insert(
                        adapter_id.clone(),
                        AdapterSlot {
                            config: desired.clone(),
                            startup_timeout: desired_startup,
                            deliver_timeout: desired_deliver,
                            expected_rooms,
                            expected_senders,
                            adapter: Some(started.adapter),
                            restart_at: None,
                            backoff: RESTART_BACKOFF_INITIAL,
                            config_fingerprint: desired_fingerprint,
                            uses_db_config: desired_uses_db,
                            accept_new_registration: false,
                        },
                    );
                }
                Some((
                    old_config,
                    old_startup,
                    old_deliver,
                    old_rooms,
                    old_senders,
                    old_uses_db,
                    old_fingerprint,
                )) => {
                    let process_changed = old_config != *desired
                        || old_startup != desired_startup
                        || old_deliver != desired_deliver
                        || old_uses_db != desired_uses_db;
                    if process_changed {
                        if let Some(mut old) = self.external_adapters.remove(&adapter_id)
                            && let Some(mut adapter) = old.adapter.take()
                        {
                            adapter.shutdown();
                        }
                        match self.spawn_adapter(
                            desired,
                            desired_uses_db,
                            desired_startup,
                            desired_deliver,
                        ) {
                            Ok(started) => {
                                let expected_rooms = normalized_rooms(started.rooms);
                                let expected_senders = normalized_senders(started.senders.clone());
                                profiles_to_apply.push((started.room_profiles, started.senders));
                                self.external_adapters.insert(
                                    adapter_id.clone(),
                                    AdapterSlot {
                                        config: desired.clone(),
                                        startup_timeout: desired_startup,
                                        deliver_timeout: desired_deliver,
                                        expected_rooms,
                                        expected_senders,
                                        adapter: Some(started.adapter),
                                        restart_at: None,
                                        backoff: RESTART_BACKOFF_INITIAL,
                                        config_fingerprint: desired_fingerprint,
                                        uses_db_config: desired_uses_db,
                                        accept_new_registration: false,
                                    },
                                );
                            }
                            Err(error) => {
                                eprintln!(
                                    "ccb-gateway: adapter {adapter_id} restart for config change failed: {error}"
                                );
                                self.schedule_adapter_restart(
                                    &adapter_id,
                                    desired,
                                    desired_startup,
                                    desired_deliver,
                                    desired_fingerprint,
                                    desired_uses_db,
                                    old_rooms,
                                    old_senders,
                                );
                            }
                        }
                    } else if old_fingerprint != desired_fingerprint {
                        let reload_result = self
                            .external_adapters
                            .get_mut(&adapter_id)
                            .and_then(|slot| slot.adapter.as_mut())
                            .map(|adapter| adapter.reload_config(desired_deliver));
                        match reload_result {
                            Some(Ok(outcome)) => {
                                let adapter = AdapterId::new(adapter_id.clone());
                                if let Err(error) = validate_registration(
                                    &adapter_id,
                                    ADAPTER_WIRE_VERSION,
                                    &adapter,
                                    &outcome.registration.rooms,
                                    &outcome.registration.senders,
                                    &outcome.registration.room_profiles,
                                ) {
                                    eprintln!(
                                        "ccb-gateway: adapter {adapter_id} config reload registration rejected: {error}"
                                    );
                                    self.schedule_adapter_restart(
                                        &adapter_id,
                                        desired,
                                        desired_startup,
                                        desired_deliver,
                                        desired_fingerprint,
                                        desired_uses_db,
                                        old_rooms,
                                        old_senders,
                                    );
                                } else if outcome.restart_required {
                                    if let Some(mut old) =
                                        self.external_adapters.remove(&adapter_id)
                                        && let Some(mut adapter) = old.adapter.take()
                                    {
                                        adapter.shutdown();
                                    }
                                    match self.spawn_adapter(
                                        desired,
                                        desired_uses_db,
                                        desired_startup,
                                        desired_deliver,
                                    ) {
                                        Ok(started) => {
                                            let expected_rooms = normalized_rooms(started.rooms);
                                            let expected_senders =
                                                normalized_senders(started.senders.clone());
                                            profiles_to_apply
                                                .push((started.room_profiles, started.senders));
                                            self.external_adapters.insert(
                                                adapter_id.clone(),
                                                AdapterSlot {
                                                    config: desired.clone(),
                                                    startup_timeout: desired_startup,
                                                    deliver_timeout: desired_deliver,
                                                    expected_rooms,
                                                    expected_senders,
                                                    adapter: Some(started.adapter),
                                                    restart_at: None,
                                                    backoff: RESTART_BACKOFF_INITIAL,
                                                    config_fingerprint: desired_fingerprint,
                                                    uses_db_config: desired_uses_db,
                                                    accept_new_registration: false,
                                                },
                                            );
                                        }
                                        Err(error) => {
                                            eprintln!(
                                                "ccb-gateway: adapter {adapter_id} restart for config reload failed: {error}"
                                            );
                                            self.schedule_adapter_restart(
                                                &adapter_id,
                                                desired,
                                                desired_startup,
                                                desired_deliver,
                                                desired_fingerprint,
                                                desired_uses_db,
                                                old_rooms,
                                                old_senders,
                                            );
                                        }
                                    }
                                } else {
                                    if let Some(slot) = self.external_adapters.get_mut(&adapter_id)
                                    {
                                        slot.expected_rooms =
                                            normalized_rooms(outcome.registration.rooms.clone());
                                        slot.expected_senders = normalized_senders(
                                            outcome.registration.senders.clone(),
                                        );
                                        slot.config_fingerprint = desired_fingerprint;
                                        slot.accept_new_registration = false;
                                    }
                                    profiles_to_apply.push((
                                        outcome.registration.room_profiles,
                                        outcome.registration.senders,
                                    ));
                                }
                            }
                            Some(Err(error)) => {
                                eprintln!(
                                    "ccb-gateway: adapter {adapter_id} config reload failed: {:?} {}; restarting",
                                    error.code, error.message
                                );
                                self.schedule_adapter_restart(
                                    &adapter_id,
                                    desired,
                                    desired_startup,
                                    desired_deliver,
                                    desired_fingerprint,
                                    desired_uses_db,
                                    old_rooms,
                                    old_senders,
                                );
                            }
                            None => {
                                if let Some(slot) = self.external_adapters.get_mut(&adapter_id) {
                                    slot.config_fingerprint = desired_fingerprint;
                                    slot.accept_new_registration = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        let removed: Vec<String> = self
            .external_adapters
            .keys()
            .filter(|adapter_id| !desired_adapters.contains_key(*adapter_id))
            .cloned()
            .collect();
        for adapter_id in removed {
            if let Some(mut slot) = self.external_adapters.remove(&adapter_id)
                && let Some(mut adapter) = slot.adapter.take()
            {
                adapter.shutdown();
            }
        }

        self.rebuild_topology(&config)?;
        for (room_profiles, senders) in profiles_to_apply {
            apply_registration_profiles(self.runtime.bridge_mut(), &room_profiles, &senders)?;
        }
        if self.runtime.bus().permissions().config() != &permission {
            if permission.mode == PermissionMode::Plugin {
                let authority = permission.authority.as_ref().ok_or_else(|| {
                    "permission.mode=plugin requires permission.authority".to_string()
                })?;
                let handle = self
                    .plugins
                    .get(authority.as_str())
                    .map(|slot| slot.handle.clone())
                    .ok_or_else(|| format!("unknown permission authority plugin {authority}"))?;
                let remote = RemotePermissionPlugin::new(handle);
                let permissions = self.runtime.bus_mut().permissions_mut();
                permissions.set_plugin(Some(Box::new(remote)));
                permissions.set_config(permission);
            } else {
                let permissions = self.runtime.bus_mut().permissions_mut();
                permissions.set_plugin(None);
                permissions.set_config(permission);
            }
        }
        self.config = config;
        Ok(())
    }

    fn rebuild_topology(&mut self, config: &GatewayConfig) -> Result<(), String> {
        let mut desired: BTreeMap<String, Room> = BTreeMap::new();
        for room_config in &config.rooms {
            let mut room = Room::new(
                RoomId::new(room_config.id.clone()),
                AdapterId::new(room_config.adapter_id.clone()),
            );
            room.capabilities = room_config.capabilities.clone();
            if let Some(existing) = self.runtime.bridge().repository().get_room(&room.id) {
                room.name = existing.name;
                room.avatar = existing.avatar;
            }
            if let Some(previous) = desired.insert(room_config.id.clone(), room) {
                if previous.adapter_id.as_str() != room_config.adapter_id {
                    return Err(format!(
                        "duplicate room {} configured with different adapters",
                        room_config.id
                    ));
                }
            }
        }
        for (adapter_id, slot) in &self.external_adapters {
            for room in &slot.expected_rooms {
                if let Some(existing) = desired.get(room.id.as_str()) {
                    if existing.adapter_id.as_str() != adapter_id {
                        return Err(format!(
                            "adapter room {} already configured with adapter {}",
                            room.id, existing.adapter_id
                        ));
                    }
                    continue;
                }
                let mut built = room.clone();
                if let Some(existing) = self.runtime.bridge().repository().get_room(&built.id) {
                    built.name = existing.name;
                    built.avatar = existing.avatar;
                }
                desired.insert(room.id.as_str().to_string(), built);
            }
        }
        let mut merged_ids = BTreeSet::new();
        for merged in &config.merged_rooms {
            if merged.id.trim().is_empty() {
                return Err("merged room id must not be empty".into());
            }
            if !merged_ids.insert(merged.id.clone()) {
                return Err(format!("duplicate merged room {}", merged.id));
            }
            for room_id in &merged.rooms {
                if !desired.contains_key(room_id) {
                    return Err(format!(
                        "merged room {} references unknown room {}",
                        merged.id, room_id
                    ));
                }
            }
        }
        let mut new_senders = HashMap::new();
        for slot in self.external_adapters.values() {
            for binding in &slot.expected_senders {
                if let Some(existing) = new_senders.insert(
                    binding.room_id.as_str().to_string(),
                    binding.sender_id.as_str().to_string(),
                ) {
                    return Err(format!(
                        "multiple adapters registered MCP sender for room {} (existing {existing})",
                        binding.room_id
                    ));
                }
            }
        }
        self.runtime
            .bridge_mut()
            .repository_mut()
            .clear_topology()
            .map_err(|error| format!("clear topology: {error}"))?;
        for room in desired.into_values() {
            self.runtime.bridge_mut().register_room(room);
        }
        for merged in &config.merged_rooms {
            let merged_id = MergedRoomId::new(merged.id.clone());
            self.runtime.bridge_mut().register_merged_room(MergedRoom {
                id: merged_id.clone(),
            });
            for room_id in &merged.rooms {
                self.runtime
                    .bridge_mut()
                    .link_room(merged_id.clone(), RoomId::new(room_id.clone()))
                    .map_err(|error| format!("merged room {}: {}", merged.id, error.message))?;
            }
        }
        self.mcp_senders = new_senders;
        Ok(())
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
                    let plugin_tool = params
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| self.plugin_tools.contains(name));
                    if plugin_tool {
                        match self.prepare_mcp_action(&params) {
                            Ok(action) => {
                                let name = action.action_type.clone();
                                let worker_name = name.clone();
                                let room = action.source_room_id.as_str().to_string();
                                let sender = action.sender.sender_id.as_str().to_string();
                                let response_id = id.clone();
                                let mut worker = self.runtime.fork_worker();
                                let write_result = std::thread::Builder::new()
                                    .name(format!("ccb-plugin-{name}"))
                                    .spawn(move || {
                                        let outcome = worker.call_tool(action);
                                        let result = action_result_to_mcp(outcome);
                                        let ok = result
                                            .get("ok")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false);
                                        eprintln!(
                                            "ccb-gateway: mcp call {worker_name} from {room}/{sender} ok={ok}"
                                        );
                                        let response = json!({
                                            "jsonrpc": "2.0",
                                            "id": response_id,
                                            "result": result
                                        });
                                        let _ = stream.write_all(format!("{response}\n").as_bytes());
                                        let _ = stream.flush();
                                    });
                                if let Err(error) = write_result {
                                    eprintln!(
                                        "ccb-gateway: cannot spawn plugin tool worker for {name}: {error}"
                                    );
                                }
                                return true;
                            }
                            Err(error_value) => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": error_value
                            }),
                        }
                    } else {
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": self.call_mcp_tool(&params)
                        })
                    }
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

    fn prepare_mcp_action(&mut self, params: &Value) -> Result<Action, Value> {
        let Some(room_id) = params.get("room_id").and_then(Value::as_str) else {
            return Err(tool_error(
                "invalid_argument",
                "tools/call requires room_id",
            ));
        };
        let Some(sender_id) = params.get("sender_id").and_then(Value::as_str) else {
            return Err(tool_error(
                "invalid_argument",
                "tools/call requires sender_id",
            ));
        };
        let Some(name) = params
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        else {
            return Err(tool_error("invalid_argument", "tools/call requires name"));
        };
        let Some(expected_sender) = self.mcp_senders.get(room_id) else {
            return Err(tool_error(
                "invalid_argument",
                format!("room {room_id} has no registered adapter sender"),
            ));
        };
        if expected_sender != sender_id {
            return Err(tool_error(
                "forbidden",
                format!("room {room_id} is not bound to sender {sender_id}"),
            ));
        }
        let raw_args = params.get("args").cloned().unwrap_or_else(|| json!({}));
        let (target_kind, target_id, args) = build_action_target(name, room_id, raw_args)
            .map_err(|message| tool_error("invalid_argument", message))?;
        self.action_seq += 1;
        let sender = SenderRef::new(RoomId::new(room_id), SenderId::new(sender_id.to_string()));
        Ok(Action {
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
        })
    }

    fn call_mcp_tool(&mut self, params: &Value) -> Value {
        let action = match self.prepare_mcp_action(params) {
            Ok(action) => action,
            Err(error) => return error,
        };
        let name = action.action_type.clone();
        let room_id = action.source_room_id.as_str().to_string();
        let sender_id = action.sender.sender_id.as_str().to_string();
        let outcome = self.runtime.call_tool(action);
        let result = action_result_to_mcp(outcome);
        let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
        eprintln!("ccb-gateway: mcp call {name} from {room_id}/{sender_id} ok={ok}");
        result
    }

    fn dispatch_outbox(&mut self) -> usize {
        let pending: Vec<DeliveryKey> = self
            .runtime
            .bridge()
            .repository()
            .all_deliveries()
            .into_iter()
            .filter(|delivery| delivery.status == DeliveryStatus::Pending)
            .map(|delivery| delivery.key())
            .collect();
        let mut started = 0;
        for key in pending {
            if self.inflight_deliveries.iter().any(|inflight| {
                inflight.key == key || inflight.key.target_room_id == key.target_room_id
            }) {
                continue;
            }
            let (adapter_id, request) = match self.runtime.bridge().prepare_delivery_request(&key) {
                Ok(prepared) => prepared,
                Err(error) => {
                    eprintln!(
                        "ccb-gateway: prepare delivery {} -> {} failed: {:?} {}",
                        key.message_id, key.target_room_id, error.code, error.message
                    );
                    self.complete_delivery(
                        key,
                        DeliverOutcome::Failed {
                            error: error.message,
                            retryable: false,
                        },
                    );
                    continue;
                }
            };
            let adapter_key = adapter_id.as_str();
            let Some(slot) = self.external_adapters.get_mut(adapter_key) else {
                self.complete_delivery(
                    key,
                    DeliverOutcome::Failed {
                        error: format!("no adapter registered for {adapter_key}"),
                        retryable: false,
                    },
                );
                continue;
            };
            let Some(adapter) = slot.adapter.as_mut() else {
                // Adapter is restarting; leave the delivery pending and retry later.
                continue;
            };
            match adapter.start_deliver(request) {
                Ok(request_id) => {
                    self.inflight_deliveries.push(InflightDelivery {
                        adapter_id: adapter_key.to_string(),
                        request_id,
                        key,
                        started_at: Instant::now(),
                    });
                    started += 1;
                }
                Err(error) => {
                    self.complete_delivery(
                        key,
                        DeliverOutcome::Failed {
                            error: error.message,
                            retryable: error.retryable,
                        },
                    );
                }
            }
        }
        started
    }

    fn complete_delivery(&mut self, key: DeliveryKey, outcome: DeliverOutcome) {
        match self
            .runtime
            .bridge_mut()
            .apply_delivery_update(key.clone(), outcome)
        {
            Ok(delivery) => {
                let detail = delivery
                    .error
                    .as_deref()
                    .map(|error| format!(": {error}"))
                    .or_else(|| {
                        delivery
                            .skip_reason
                            .as_deref()
                            .map(|reason| format!(" (skipped: {reason})"))
                    })
                    .unwrap_or_default();
                if delivery.status != DeliveryStatus::Pending {
                    eprintln!(
                        "ccb-gateway: delivery {} -> {} status {:?}{detail}",
                        delivery.message_id, delivery.target_room_id, delivery.status
                    );
                }
            }
            Err(error) => eprintln!(
                "ccb-gateway: delivery result for {} -> {} failed: {:?} {}",
                key.message_id, key.target_room_id, error.code, error.message
            ),
        }
    }

    fn start_processing_indicators(
        &mut self,
        source_message_id: &MessageId,
        command: &str,
    ) -> Result<(), String> {
        let published = self
            .runtime
            .bridge_mut()
            .publish_ephemeral_broadcast(source_message_id, command);
        let (indicator_message_id, prepared) = match published {
            Ok(published) => published,
            Err(error) => {
                eprintln!(
                    "ccb-gateway: cannot persist processing indicator: {:?} {}",
                    error.code, error.message
                );
                return Ok(());
            }
        };
        let mut first_error = None;
        for (adapter_id, delivery_key, request) in prepared {
            let adapter_key = adapter_id.as_str().to_string();
            let room_id = request.target_room_id.clone();
            let supported = self
                .external_adapters
                .get(&adapter_key)
                .and_then(|slot| slot.adapter.as_ref())
                .is_some_and(|adapter| {
                    adapter.supports("ephemeral_reply") && adapter.supports("recall")
                });
            if !supported {
                let _ = self.runtime.bridge_mut().apply_delivery_update(
                    delivery_key,
                    DeliverOutcome::Skipped {
                        reason: "adapter does not support ephemeral_reply/recall".into(),
                    },
                );
                continue;
            }
            if let Err(error) = self
                .runtime
                .bridge_mut()
                .set_delivery_sending(&delivery_key)
            {
                eprintln!(
                    "ccb-gateway: cannot mark indicator delivery sending: {:?} {}",
                    error.code, error.message
                );
                continue;
            }
            let start_result = self
                .external_adapters
                .get_mut(adapter_key.as_str())
                .and_then(|slot| slot.adapter.as_mut())
                .ok_or_else(|| "adapter is not running".to_string())
                .and_then(|adapter| {
                    adapter
                        .start_ephemeral_reply(request)
                        .map_err(|error| error.message)
                });
            let request_id = match start_result {
                Ok(request_id) => request_id,
                Err(error) => {
                    let _ = self.runtime.bridge_mut().apply_delivery_update(
                        delivery_key.clone(),
                        DeliverOutcome::Failed {
                            error: error.clone(),
                            retryable: false,
                        },
                    );
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                    continue;
                }
            };
            self.processing_indicators.push(ProcessingIndicator {
                source_message_id: source_message_id.clone(),
                message_id: indicator_message_id.clone(),
                adapter_id: adapter_key,
                request_id,
                room_id,
                delivery_key,
                native_id: None,
                completed: false,
                started_at: Instant::now(),
            });
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn drive_processing_indicators(&mut self) {
        const ACK_TIMEOUT: Duration = Duration::from_secs(30);
        const MAX_AGE: Duration = Duration::from_secs(30 * 60);
        let completed: HashSet<MessageId> = match self.processing_done.lock() {
            Ok(mut done) => done.drain().collect(),
            Err(_) => HashSet::new(),
        };
        if !completed.is_empty() {
            for indicator in &mut self.processing_indicators {
                if completed.contains(&indicator.source_message_id) {
                    indicator.completed = true;
                }
            }
        }
        let now = Instant::now();
        let mut index = 0;
        while index < self.processing_indicators.len() {
            let (ready, elapsed) = {
                let indicator = &self.processing_indicators[index];
                let elapsed = now.duration_since(indicator.started_at);
                let ready = (indicator.completed
                    && (indicator.native_id.is_some() || elapsed >= ACK_TIMEOUT))
                    || (!indicator.completed && elapsed >= MAX_AGE);
                (ready, elapsed)
            };
            if !ready {
                index += 1;
                continue;
            }
            let indicator = self.processing_indicators.remove(index);
            if indicator.completed && indicator.native_id.is_none() && elapsed >= ACK_TIMEOUT {
                eprintln!(
                    "ccb-gateway: processing indicator send timed out for {} room={}",
                    indicator.message_id, indicator.room_id
                );
                let _ = self.runtime.bridge_mut().apply_delivery_update(
                    indicator.delivery_key,
                    DeliverOutcome::Unknown {
                        error: Some("ephemeral reply result timed out".into()),
                    },
                );
                continue;
            }
            let Some(native_id) = indicator.native_id.clone() else {
                eprintln!(
                    "ccb-gateway: processing indicator expired without delivery for {} room={}",
                    indicator.message_id, indicator.room_id
                );
                let _ = self.runtime.bridge_mut().apply_delivery_update(
                    indicator.delivery_key,
                    DeliverOutcome::Unknown {
                        error: Some("processing indicator expired before delivery ack".into()),
                    },
                );
                continue;
            };
            self.start_tracked_recall(
                indicator.message_id.clone(),
                MessageRemovalKind::Recalled,
                indicator.room_id.clone(),
                native_id,
            );
        }
    }

    fn start_tracked_recall(
        &mut self,
        message_id: MessageId,
        kind: MessageRemovalKind,
        room_id: RoomId,
        native_message_id: String,
    ) {
        if self.pending_recalls.iter().any(|recall| {
            recall.message_id == message_id
                && recall.room_id == room_id
                && recall.native_message_id == native_message_id
        }) {
            return;
        }
        let Some(adapter_id) = self
            .runtime
            .bridge()
            .repository()
            .get_room(&room_id)
            .map(|room| room.adapter_id.as_str().to_string())
        else {
            eprintln!("ccb-gateway: cannot recall message {message_id} in unknown room {room_id}");
            return;
        };
        let recall_result = {
            let Some(adapter) = self
                .external_adapters
                .get_mut(adapter_id.as_str())
                .and_then(|slot| slot.adapter.as_mut())
            else {
                eprintln!(
                    "ccb-gateway: cannot recall message {message_id} in room {room_id}: adapter {adapter_id} is not running"
                );
                return;
            };
            if !adapter.supports("recall") {
                eprintln!(
                    "ccb-gateway: cannot recall message {message_id} in room {room_id}: adapter {adapter_id} does not support recall"
                );
                return;
            }
            adapter
                .start_recall(room_id.clone(), native_message_id.clone())
                .map_err(|error| error.message)
        };
        match recall_result {
            Ok(request_id) => {
                eprintln!(
                    "ccb-gateway: recalling message {message_id} room={room_id} ({native_message_id})"
                );
                self.pending_recalls.push(PendingRecall {
                    adapter_id,
                    request_id,
                    room_id,
                    native_message_id,
                    message_id,
                    kind,
                });
            }
            Err(error) => {
                eprintln!("ccb-gateway: cannot recall message {message_id} room={room_id}: {error}")
            }
        }
    }

    /// 一条消息在某个 native room 被撤回后，级联撤回该消息在其他房间的副本。
    /// 只对仍为 Sent 且已有 native 消息 ID、尚未标记删除且没有待处理 recall 的房间发起请求。
    /// 注意：入站消息的“来源房间原始消息”不属于投递副本；如果只是某个目标房间的转发副本
    /// 被撤回，不会反向撤回来源房间的人类原始消息。来源房间自身被撤回时，仍会向下游所有副本传播。
    /// 对于 CCB 生成的消息（origin 房间也是投递目标之一），所有房间都是投递副本，会一并同步。
    fn schedule_message_recalls(&mut self, message_id: &MessageId, kind: MessageRemovalKind) {
        let targets: Vec<(RoomId, String)> = {
            let repo = self.runtime.bridge().repository();
            let Some(message) = repo.get_message(message_id) else {
                return;
            };
            let mut targets: Vec<(RoomId, String)> = Vec::new();
            for delivery in repo.all_deliveries() {
                if &delivery.message_id != message_id || delivery.status != DeliveryStatus::Sent {
                    continue;
                }
                for part in &delivery.parts {
                    let native_id = part.native_id.clone();
                    if message.removals.iter().any(|removal| {
                        removal.room_id == delivery.target_room_id
                            && removal.native_message_id == native_id
                    }) || targets.iter().any(|(room_id, existing)| {
                        room_id == &delivery.target_room_id && existing == &native_id
                    }) {
                        continue;
                    }
                    targets.push((delivery.target_room_id.clone(), native_id));
                }
            }
            // 不把入站消息的来源房间原始消息加入目标：目标房间副本被撤回只同步其他投递副本，
            // 来源房间只有在它自己上报撤回时才作为权威来源向下游传播。
            targets
        };
        for (room_id, native_message_id) in targets {
            self.start_tracked_recall(message_id.clone(), kind, room_id, native_message_id);
        }
    }

    fn expire_inflight_deliveries(&mut self) {
        let now = Instant::now();
        let mut expired = Vec::new();
        let mut index = 0;
        while index < self.inflight_deliveries.len() {
            let inflight = &self.inflight_deliveries[index];
            let timeout = self
                .external_adapters
                .get(&inflight.adapter_id)
                .map(|slot| slot.deliver_timeout)
                .unwrap_or_else(|| Duration::from_secs(10));
            if now.duration_since(inflight.started_at) >= timeout {
                expired.push(self.inflight_deliveries.remove(index));
            } else {
                index += 1;
            }
        }
        for inflight in expired {
            eprintln!(
                "ccb-gateway: adapter {} deliver timed out",
                inflight.adapter_id
            );
            self.complete_delivery(
                inflight.key,
                DeliverOutcome::Unknown {
                    error: Some(format!("adapter {} deliver timed out", inflight.adapter_id)),
                },
            );
        }
    }

    fn fail_inflight_for_adapter(&mut self, adapter_id: &str, reason: &str) {
        let mut failed = Vec::new();
        let mut index = 0;
        while index < self.inflight_deliveries.len() {
            if self.inflight_deliveries[index].adapter_id == adapter_id {
                failed.push(self.inflight_deliveries.remove(index));
            } else {
                index += 1;
            }
        }
        for inflight in failed {
            self.complete_delivery(
                inflight.key,
                DeliverOutcome::Unknown {
                    error: Some(reason.to_string()),
                },
            );
        }
    }
}

fn avatar_data_result(store: &SqliteStore, hash: &str) -> WireResult<AvatarData> {
    use base64::Engine as _;
    match store.get_avatar_blob(hash) {
        Some(blob) => WireResult::Ok {
            value: AvatarData {
                media_type: blob.media_type,
                data_base64: base64::engine::general_purpose::STANDARD.encode(blob.data),
            },
        },
        None => WireResult::Err {
            error: PortError {
                code: ErrorCode::TargetNotFound,
                message: format!("avatar {hash} not found"),
                retryable: false,
            },
        },
    }
}

fn build_command_engine(
    runtime: &mut Runtime<SqliteStore>,
    plugins: &BTreeMap<String, PluginSlot>,
    plugin_manifests: &BTreeMap<String, PluginManifest>,
) -> Result<CommandEngine, String> {
    let approvals = runtime.approvals();
    let mut engine = CommandEngine::new();
    let built_in_approval_commands = runtime.bus().permissions().mode() != PermissionMode::Plugin;
    if built_in_approval_commands {
        let approve_handle = approvals.clone();
        engine
            .register(
                "approve",
                approval_command_handler(approve_handle, |approval: &Approval, who| {
                    Ok(approval.snapshot.tool == "ccb:su" && approval.approver == *who)
                }),
            )
            .map_err(|e| format!("register built-in /approve: {e}"))?;
        let reject_handle = approvals.clone();
        engine
            .register(
                "reject",
                approval_reject_command_handler(reject_handle, |approval: &Approval, who| {
                    Ok(approval.snapshot.tool == "ccb:su" && approval.approver == *who)
                }),
            )
            .map_err(|e| format!("register built-in /reject: {e}"))?;
    }
    for (plugin_id, manifest) in plugin_manifests {
        let handle = plugins
            .get(plugin_id)
            .map(|slot| slot.handle.clone())
            .expect("plugin manifest registered with handle");
        for command in &manifest.commands {
            if built_in_approval_commands
                && matches!(command.pattern.as_str(), "approve" | "reject")
                && engine.has(&command.pattern)
            {
                continue;
            }
            engine
                .register(
                    command.pattern.clone(),
                    Box::new(
                        RemoteCommandHandler::new(
                            handle.clone(),
                            command.handler.clone(),
                            approvals.clone(),
                        )
                        .deferred(true),
                    ),
                )
                .map_err(|e| {
                    format!(
                        "register plugin {plugin_id} command /{}: {e}",
                        command.pattern
                    )
                })?;
        }
    }
    Ok(engine)
}

fn mcp_tool_descriptor(descriptor: &ToolDescriptor) -> Value {
    json!({
        "name": descriptor.name,
        "description": format!("CCB tool {}", descriptor.name),
        "inputSchema": descriptor.input_schema.clone()
    })
}

fn build_action_target(
    name: &str,
    source_room_id: &str,
    args: Value,
) -> Result<(TargetKind, String, Value), String> {
    if (name == CCB_DISPATCH || name == "permission:manage")
        && let Some(merged) = args
            .get("merged_room_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
    {
        return Ok((TargetKind::MergedRoom, merged.to_string(), args));
    }
    Ok((TargetKind::Room, source_room_id.to_string(), args))
}

fn action_result_to_mcp(outcome: ActionResult) -> Value {
    match outcome {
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
    }
}

fn tool_error(code: &str, message: impl Into<String>) -> Value {
    json!({"ok": false, "code": code, "message": message.into()})
}

fn normalized_rooms(mut rooms: Vec<Room>) -> Vec<Room> {
    for room in &mut rooms {
        room.name = None;
        room.avatar = None;
    }
    rooms.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
    rooms
}

fn normalized_senders(mut senders: Vec<SenderBinding>) -> Vec<SenderBinding> {
    for binding in &mut senders {
        binding.profile = None;
    }
    senders.sort_by(|a, b| a.room_id.as_str().cmp(b.room_id.as_str()));
    senders
}

fn apply_registration_profiles(
    bridge: &mut Bridge<SqliteStore>,
    room_profiles: &[RoomProfile],
    senders: &[SenderBinding],
) -> Result<(), String> {
    for profile in room_profiles {
        bridge
            .apply_room_profile(
                &profile.room_id,
                profile.name.clone(),
                profile.avatar.clone(),
            )
            .map_err(|error| {
                format!(
                    "apply room profile {}: {:?} {}",
                    profile.room_id, error.code, error.message
                )
            })?;
    }
    for binding in senders {
        if let Some(profile) = &binding.profile {
            bridge
                .apply_sender_profile(&binding.room_id, &binding.sender_id, profile.clone())
                .map_err(|error| {
                    format!(
                        "apply sender profile {}/{}: {:?} {}",
                        binding.room_id, binding.sender_id, error.code, error.message
                    )
                })?;
        }
    }
    Ok(())
}

fn validate_restart_registration(
    expected_rooms: &[Room],
    expected_senders: &[SenderBinding],
    rooms: &[Room],
    senders: &[SenderBinding],
) -> Result<(), String> {
    if normalized_rooms(rooms.to_vec()) != expected_rooms {
        return Err("registered rooms differ from initial registration".into());
    }
    if normalized_senders(senders.to_vec()) != expected_senders {
        return Err("registered senders differ from initial registration".into());
    }
    Ok(())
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
    use ccb_extension::send::CCB_SEND;

    #[test]
    fn media_config_defaults_to_three_days_and_three_gib_and_validates() {
        let defaults = GatewayConfig::default();
        assert_eq!(defaults.media.retention_days, 3);
        assert_eq!(defaults.media.max_bytes, 3 * 1024 * 1024 * 1024);
        let mut invalid = GatewayConfig::default();
        invalid.media.retention_days = 0;
        assert!(validate_adapter_config(&invalid).is_err());
        let mut invalid = GatewayConfig::default();
        invalid.media.max_bytes = 0;
        assert!(validate_adapter_config(&invalid).is_err());
        let env = adapter_env(
            "http://mcp",
            "token",
            "/tmp/state/ccb.sqlite3",
            "qq",
            false,
            &defaults.media,
        );
        let map: BTreeMap<_, _> = env.into_iter().collect();
        assert_eq!(
            map.get("CCB_MEDIA_CACHE_DIR").map(String::as_str),
            Some("/tmp/state/media-cache")
        );
        assert_eq!(
            map.get("CCB_MEDIA_RETENTION_SECS").map(String::as_str),
            Some("259200")
        );
        assert_eq!(
            map.get("CCB_MEDIA_MAX_BYTES").map(String::as_str),
            Some("3221225472")
        );
    }

    #[test]
    fn config_parses_rooms_and_external_adapters() {
        let config = GatewayConfig::from_toml_str(
            r#"
bridge_id = "b-test"
poll_interval_ms = 10
mcp_listen = "127.0.0.1:0"
database_path = "/tmp/ccb-test.sqlite3"

[[rooms]]
id = "qq:group/123"
adapter_id = "qq"

[[merged_rooms]]
id = "M"
rooms = ["qq:group/123", "agent:doubao/room-1"]

[[adapters]]
adapter_id = "doubao"
command = "/opt/ccb/ccb-adapter-agent-acp"
args = ["--config", "/opt/ccb/agent-acp.toml"]
"#,
        )
        .unwrap();
        assert_eq!(config.bridge_id, "b-test");
        assert_eq!(config.rooms.len(), 1);
        assert_eq!(config.merged_rooms[0].rooms.len(), 2);
        assert_eq!(config.adapters[0].adapter_id, "doubao");
        assert_eq!(config.database_path, "/tmp/ccb-test.sqlite3");
    }

    #[test]
    fn config_rejects_embedded_agents() {
        let error = GatewayConfig::from_toml_str(
            r#"
[[agents]]
adapter_id = "doubao"
room_id = "agent:doubao/room-1"
sender_id = "doubao"
argv = ["agent"]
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
    fn config_parses_external_plugins() {
        let config = GatewayConfig::from_toml_str(
            r#"
[[plugins]]
plugin_id = "official.permission"
command = "/opt/ccb/ccb-plugin-permission"
args = ["--config", "/opt/ccb/permission.toml"]
startup_timeout_secs = 3
request_timeout_secs = 2
"#,
        )
        .unwrap();
        assert_eq!(config.plugins.len(), 1);
        assert_eq!(config.plugins[0].plugin_id, "official.permission");
        assert_eq!(config.plugins[0].command, "/opt/ccb/ccb-plugin-permission");
        assert_eq!(
            config.plugins[0].args,
            ["--config", "/opt/ccb/permission.toml"]
        );
        assert_eq!(config.plugins[0].startup_timeout_secs, Some(3));
        assert_eq!(config.plugins[0].request_timeout_secs, Some(2));
    }

    #[test]
    fn restart_registration_accepts_same_rooms_and_rejects_changes() {
        let adapter = AdapterId::new("fixture");
        let room = |id: &str| Room::new(RoomId::new(id), adapter.clone());
        let rooms = normalized_rooms(vec![room("fixture:room/2"), room("fixture:room/1")]);
        let senders = normalized_senders(vec![SenderBinding {
            room_id: RoomId::new("fixture:room/1"),
            sender_id: SenderId::new("alice"),
            profile: None,
        }]);
        validate_restart_registration(
            &rooms,
            &senders,
            &[room("fixture:room/1"), room("fixture:room/2")],
            &senders,
        )
        .unwrap();
        let error =
            validate_restart_registration(&rooms, &senders, &[room("fixture:room/1")], &senders)
                .unwrap_err();
        assert!(error.contains("rooms differ"), "{error}");
        let error = validate_restart_registration(&rooms, &senders, &rooms, &[]).unwrap_err();
        assert!(error.contains("senders differ"), "{error}");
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
        assert_eq!(gateway.rooms.len(), 2);
        assert_eq!(gateway.adapters.len(), 2);
        assert_eq!(gateway.adapter_connections.len(), 3);
        assert_eq!(gateway.adapter_rooms.len(), 3);
        let bootstrap =
            BootstrapConfig::from_toml_str(include_str!("../../../deploy/bootstrap.example.toml"))
                .unwrap();
        assert_eq!(bootstrap.permission.mode, PermissionMode::Wide);
    }

    #[test]
    fn ccb_send_mcp_args_use_source_room_and_keep_content_only() {
        let (kind, id, args) =
            build_action_target(CCB_SEND, "agent:r", json!({"content": {"text": "hi"}})).unwrap();
        assert_eq!(kind, TargetKind::Room);
        assert_eq!(id, "agent:r");
        assert_eq!(args, json!({"content": {"text": "hi"}}));
    }

    #[test]
    fn permission_manage_mcp_args_target_merged_room() {
        let (kind, id, args) = build_action_target(
            "permission:manage",
            "agent:r",
            json!({"op": "member_list", "merged_room_id": "M1"}),
        )
        .unwrap();
        assert_eq!(kind, TargetKind::MergedRoom);
        assert_eq!(id, "M1");
        assert_eq!(args["op"], "member_list");
    }

    #[test]
    fn mcp_tool_descriptor_exposes_send_content_only() {
        let mut registry = ToolRegistry::new();
        register_builtin_descriptors(&mut registry).unwrap();
        let send = registry.get(CCB_SEND).unwrap();
        let value = mcp_tool_descriptor(send);
        assert_eq!(value["inputSchema"]["required"], json!(["content"]));
        assert!(
            value["inputSchema"]["properties"]
                .get("target_kind")
                .is_none()
        );
        assert!(
            value["inputSchema"]["properties"]
                .get("target_id")
                .is_none()
        );
        assert_eq!(value["name"], "ccb:send");
    }

    #[test]
    fn mcp_query_messages_tool_is_listed_and_callable() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!(
            "ccb-gateway-query-{}-{nonce}.sqlite3",
            std::process::id()
        ));
        let config = GatewayConfig::from_toml_str(&format!(
            r#"
bridge_id = "bridge-query"
database_path = "{db_path}"

[[rooms]]
id = "P1"
adapter_id = "a1"

[[rooms]]
id = "P2"
adapter_id = "a2"

[[rooms]]
id = "P3"
adapter_id = "a3"

[[merged_rooms]]
id = "M"
rooms = ["P1", "P2"]
"#,
            db_path = db_path.display()
        ))
        .unwrap();
        let bootstrap = BootstrapConfig::from_toml_str("[permission]\nmode = \"wide\"\n").unwrap();
        let mut gateway = Gateway::new(config, &bootstrap).unwrap();
        gateway
            .runtime
            .bridge_mut()
            .ingest(ccb_proto::port::InboundEnvelope {
                room_id: RoomId::new("P1"),
                sender_id: SenderId::new("alice"),
                native_message_id: "n1".into(),
                content: ccb_proto::content::text_content("hello via mcp"),
                reply_to_native_ids: Vec::new(),
                origin_bridge_id: None,
                sender_profile: None,
            })
            .unwrap();
        gateway
            .mcp_senders
            .insert("P1".to_string(), "alice".to_string());
        gateway
            .mcp_senders
            .insert("P3".to_string(), "carol".to_string());

        let tools = gateway.list_mcp_tools();
        assert!(
            tools
                .iter()
                .any(|tool| tool["name"] == "ccb:query_messages"),
            "{tools:?}"
        );
        let result = gateway.call_mcp_tool(&json!({
            "room_id": "P1",
            "sender_id": "alice",
            "name": "ccb:query_messages",
            "args": {
                "merged_room_id": "M",
                "filter": {"op": "contains", "field": "content.text", "value": "mcp"}
            }
        }));
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(
            result["value"]["messages"][0]["message"]["content"]["text"],
            json!("hello via mcp")
        );
        assert!(result["value"]["messages"][0].get("deliveries").is_none());

        let out_of_scope = gateway.call_mcp_tool(&json!({
            "room_id": "P3",
            "sender_id": "carol",
            "name": "ccb:query_messages",
            "args": {"merged_room_id": "M"}
        }));
        assert_eq!(out_of_scope["ok"], false);
        assert_eq!(out_of_scope["code"], "room_not_in_merged_room");

        let forbidden = gateway.call_mcp_tool(&json!({
            "room_id": "P3",
            "sender_id": "alice",
            "name": "ccb:query_messages",
            "args": {"merged_room_id": "M"}
        }));
        assert_eq!(forbidden["ok"], false);
        assert_eq!(forbidden["code"], "forbidden");

        gateway.shutdown();
        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn config_vars_resolve_gateway_config_and_survive_managed_reload() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!(
            "ccb-gateway-config-vars-{}-{nonce}.sqlite3",
            std::process::id()
        ));
        {
            let mut store = ccb_store::SqliteStore::open(&db_path).unwrap();
            store
                .set_config_var("room_id", "R1", false, false, None)
                .unwrap();
            store
                .set_config_var("perm", "s", false, false, None)
                .unwrap();
        }
        let config = GatewayConfig::from_toml_str(&format!(
            r#"
bridge_id = "bridge-vars"
config_mode = "managed"
database_path = "{db_path}"

[[rooms]]
id = "qq:group/${{var:room_id}}"
adapter_id = "qq"

[[merged_rooms]]
id = "M"
rooms = ["qq:group/${{var:room_id}}"]
"#,
            db_path = db_path.display()
        ))
        .unwrap();
        let bootstrap = BootstrapConfig::from_toml_str(
            "[permission]\nmode = \"strict\"\nstrict = { allowlist = [\"${var:perm}\"] }\n",
        )
        .unwrap();
        let mut gateway = Gateway::new(config, &bootstrap).unwrap();
        assert!(
            gateway
                .runtime()
                .bridge()
                .repository()
                .get_room(&RoomId::new("qq:group/R1"))
                .is_some()
        );
        assert!(
            gateway
                .runtime()
                .bus()
                .permissions()
                .config()
                .strict
                .allowlist
                .contains("s")
        );
        let store = ccb_store::SqliteStore::open(&db_path).unwrap();
        let raw = store.get_runtime_config("gateway").unwrap().unwrap();
        assert!(raw.contains("${var:room_id}"));
        assert_eq!(store.list_config_vars().unwrap().len(), 2);
        drop(store);

        let mut store = ccb_store::SqliteStore::open(&db_path).unwrap();
        store
            .set_config_var("room_id", "R2", false, false, None)
            .unwrap();
        drop(store);
        assert!(gateway.reload_runtime_config().unwrap());
        assert!(
            gateway
                .runtime()
                .bridge()
                .repository()
                .get_room(&RoomId::new("qq:group/R2"))
                .is_some()
        );
        assert!(
            gateway
                .runtime()
                .bridge()
                .repository()
                .get_room(&RoomId::new("qq:group/R1"))
                .is_none()
        );
        gateway.shutdown();

        let mut store = ccb_store::SqliteStore::open(&db_path).unwrap();
        assert!(store.delete_config_var("room_id").unwrap());
        drop(store);
        let missing_config = GatewayConfig::from_toml_str(&format!(
            r#"
bridge_id = "bridge-vars"
config_mode = "managed"
database_path = "{db_path}"

[[rooms]]
id = "qq:group/${{var:room_id}}"
adapter_id = "qq"
"#,
            db_path = db_path.display()
        ))
        .unwrap();
        let error = match Gateway::new(missing_config, &bootstrap) {
            Ok(gateway) => {
                gateway.shutdown();
                panic!("missing config var must fail startup");
            }
            Err(error) => error,
        };
        assert!(error.contains("room_id"), "{error}");
        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn adapter_config_validation_rejects_bad_references() {
        let mut config = GatewayConfig::default();
        config.adapter_connections.push(AdapterConnectionConfig {
            id: "c1".into(),
            adapter_id: "discord".into(),
            settings: serde_json::json!({}),
        });
        assert!(validate_adapter_config(&config).is_ok());
        config.adapter_rooms.push(AdapterRoomConfig {
            room_id: "discord:channel/1".into(),
            adapter_id: "discord".into(),
            connection_id: "missing".into(),
            settings: serde_json::json!({}),
        });
        assert!(validate_adapter_config(&config).is_err());
        config.adapter_rooms[0].connection_id = "c1".into();
        config.adapter_rooms[0].adapter_id = "qq".into();
        assert!(validate_adapter_config(&config).is_err());
        config.adapter_rooms[0].adapter_id = "discord".into();
        config.adapter_rooms.push(config.adapter_rooms[0].clone());
        assert!(validate_adapter_config(&config).is_err());
    }

    #[test]
    fn managed_mode_replaces_db_config_and_topology_on_restart() {
        let db_path = std::env::temp_dir().join(format!(
            "ccb-gateway-managed-{}.sqlite3",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&db_path);

        let initial_config = GatewayConfig::from_toml_str(&format!(
            r#"
bridge_id = "bridge-initial"
config_mode = "managed"
database_path = "{db_path}"

[[rooms]]
id = "R1"
adapter_id = "a1"

[[rooms]]
id = "R2"
adapter_id = "a2"

[[merged_rooms]]
id = "M1"
rooms = ["R1", "R2"]
"#,
            db_path = db_path.display()
        ))
        .unwrap();
        let initial_bootstrap = BootstrapConfig::from_toml_str(
            "[permission]\nmode = \"strict\"\nstrict = { allowlist = [\"s\"] }\n",
        )
        .unwrap();
        let gateway = Gateway::new(initial_config, &initial_bootstrap).unwrap();
        gateway.shutdown();

        let updated_config = GatewayConfig::from_toml_str(&format!(
            r#"
bridge_id = "bridge-updated"
config_mode = "managed"
database_path = "{db_path}"

[[rooms]]
id = "R1"
adapter_id = "a1"
"#,
            db_path = db_path.display()
        ))
        .unwrap();
        let updated_bootstrap = BootstrapConfig::from_toml_str(
            "[permission]\nmode = \"strict\"\nstrict = { allowlist = [\"r\"] }\n",
        )
        .unwrap();
        let gateway = Gateway::new(updated_config, &updated_bootstrap).unwrap();
        assert_eq!(gateway.runtime().bridge().bridge_id(), "bridge-updated");
        assert!(
            gateway
                .runtime()
                .bridge()
                .repository()
                .get_room(&RoomId::new("R2"))
                .is_none()
        );
        assert!(
            !gateway
                .runtime()
                .bridge()
                .repository()
                .merged_room_exists(&MergedRoomId::new("M1"))
        );
        assert!(
            gateway
                .runtime()
                .bus()
                .permissions()
                .config()
                .strict
                .allowlist
                .contains("r")
        );
        assert!(
            !gateway
                .runtime()
                .bus()
                .permissions()
                .config()
                .strict
                .allowlist
                .contains("s")
        );
        gateway.shutdown();
        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn mutable_mode_preserves_db_config_and_topology_across_restarts() {
        let db_path = std::env::temp_dir().join(format!(
            "ccb-gateway-mutable-{}.sqlite3",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&db_path);

        let initial_config = GatewayConfig::from_toml_str(&format!(
            r#"
bridge_id = "bridge-seed"
config_mode = "mutable"
database_path = "{db_path}"

[[rooms]]
id = "R1"
adapter_id = "a1"

[[merged_rooms]]
id = "M1"
rooms = ["R1"]
"#,
            db_path = db_path.display()
        ))
        .unwrap();
        let initial_bootstrap = BootstrapConfig::from_toml_str(
            "[permission]\nmode = \"strict\"\nstrict = { allowlist = [\"s\"] }\n",
        )
        .unwrap();
        let gateway = Gateway::new(initial_config, &initial_bootstrap).unwrap();
        gateway.shutdown();

        let different_config = GatewayConfig::from_toml_str(&format!(
            r#"
bridge_id = "bridge-ignored"
config_mode = "mutable"
database_path = "{db_path}"
"#,
            db_path = db_path.display()
        ))
        .unwrap();
        let different_bootstrap = BootstrapConfig::from_toml_str(
            "[permission]\nmode = \"strict\"\nstrict = { allowlist = [\"r\"] }\n",
        )
        .unwrap();
        let gateway = Gateway::new(different_config, &different_bootstrap).unwrap();
        assert_eq!(gateway.runtime().bridge().bridge_id(), "bridge-seed");
        assert!(
            gateway
                .runtime()
                .bridge()
                .repository()
                .get_room(&RoomId::new("R1"))
                .is_some()
        );
        assert!(
            gateway
                .runtime()
                .bridge()
                .repository()
                .merged_room_exists(&MergedRoomId::new("M1"))
        );
        assert!(
            gateway
                .runtime()
                .bus()
                .permissions()
                .config()
                .strict
                .allowlist
                .contains("s")
        );
        gateway.shutdown();
        let _ = std::fs::remove_file(&db_path);
    }
}
