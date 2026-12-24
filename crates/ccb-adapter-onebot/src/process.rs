//! 独立 OneBot 11 适配器进程：通过 `adapter_wire` 向 CCB 注册房间、
//! 上报入站消息并执行投递。

use crate::avatar::{AvatarCache, AvatarConfig, AvatarMode, AvatarTarget};
use crate::client::{OneBotClient, SEND_TIMEOUT};
use crate::event::{
    ParsedMessage, expand_onebot_forwards, parse_event, parse_removal_event, send_action_for_room,
};
use crate::policy::{DeliveryPolicy, DeliveryPolicyStore};
use crate::relay::{DEFAULT_MAX_PUBLISH_BYTES, FileRelay, spawn_server};
use ccb_card_render::{CardRenderMode, render_mode_from_settings};
use ccb_media::MediaCache;
use ccb_proto::adapter_wire::{
    ADAPTER_WIRE_VERSION, AdapterRegistration, AdapterReloadOutcome, AdapterToHost, HostToAdapter,
    RecallOutcome, WireResult,
};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{AdapterId, RoomId};
use ccb_proto::port::{DeliverOutcome, DeliverRequest, PortError};
use ccb_proto::profile::{AvatarInput, AvatarSet, SenderProfile};
use ccb_proto::room::Room;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

const PROFILE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionConfig {
    pub id: String,
    pub account: String,
    pub url: String,
    pub token: Option<String>,
    pub rooms: Vec<String>,
    /// 目标房间的卡片渲染模式（缺省 text）。
    pub card_render_modes: BTreeMap<String, CardRenderMode>,
    /// 该连接使用的文件中继公网基址；None 表示不中继，本地路径原样透传。
    pub file_relay_base: Option<String>,
}

/// 文件中继 HTTP 服务端配置（进程级共享；是否启用按连接决定）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRelayServerConfig {
    pub listen: String,
    pub dir: PathBuf,
    pub max_publish_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub adapter_id: String,
    pub connections: Vec<ConnectionConfig>,
    pub state_db: Option<String>,
    pub send_timeout: Duration,
    pub avatar: AvatarConfig,
    pub file_relay: FileRelayServerConfig,
    config_db: Option<String>,
    default_token: Option<String>,
}

impl Config {
    pub fn parse<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut adapter_id = std::env::var("CCB_ADAPTER_ID")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "qq".to_string());
        let mut account = "qq".to_string();
        let mut url: Option<String> = None;
        let mut rooms = Vec::new();
        let mut state_db = None;
        let mut send_timeout_ms = SEND_TIMEOUT.as_millis() as u64;
        let mut avatar = AvatarConfig::default();
        let mut file_relay_base: Option<String> = None;
        let mut file_relay_listen: Option<String> = None;
        let mut file_relay_dir: Option<String> = None;
        let mut file_relay_max_bytes: Option<u64> = None;
        let mut args = args.into_iter().map(Into::into);
        while let Some(arg) = args.next() {
            let mut next = || args.next().ok_or_else(|| format!("{arg} requires a value"));
            match arg.as_str() {
                "--adapter-id" => adapter_id = next()?,
                "--account" => account = next()?,
                "--url" => url = Some(next()?),
                "--rooms" => {
                    rooms = next()?
                        .split(',')
                        .map(str::trim)
                        .filter(|room| !room.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                "--state-db" => state_db = Some(next()?),
                "--send-timeout-ms" => {
                    send_timeout_ms = next()?
                        .parse::<u64>()
                        .map_err(|error| format!("invalid --send-timeout-ms: {error}"))?;
                }
                "--avatar-size" => {
                    avatar.size = next()?
                        .parse::<u32>()
                        .map_err(|error| format!("invalid --avatar-size: {error}"))?;
                }
                "--avatar-ttl-secs" => {
                    let secs = next()?
                        .parse::<u64>()
                        .map_err(|error| format!("invalid --avatar-ttl-secs: {error}"))?;
                    avatar.ttl = Duration::from_secs(secs);
                }
                "--avatar-timeout-ms" => {
                    let ms = next()?
                        .parse::<u64>()
                        .map_err(|error| format!("invalid --avatar-timeout-ms: {error}"))?;
                    avatar.timeout = Duration::from_millis(ms.max(1));
                }
                "--no-avatars" => avatar.enabled = false,
                "--avatar-mode" => avatar.mode = AvatarMode::parse(&next()?)?,
                "--file-relay-base" => file_relay_base = Some(next()?),
                "--file-relay-listen" => file_relay_listen = Some(next()?),
                "--file-relay-dir" => file_relay_dir = Some(next()?),
                "--file-relay-max-bytes" => {
                    file_relay_max_bytes = Some(
                        next()?
                            .parse::<u64>()
                            .map_err(|error| format!("invalid --file-relay-max-bytes: {error}"))?,
                    );
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        if adapter_id.is_empty() {
            return Err("--adapter-id must not be empty".into());
        }
        if state_db
            .as_deref()
            .is_some_and(|path| path.trim().is_empty())
        {
            return Err("--state-db must not be empty".into());
        }
        avatar.validate()?;
        let relay_server_options_set = file_relay_listen.is_some()
            || file_relay_dir.is_some()
            || file_relay_max_bytes.is_some();
        let listen = file_relay_listen.unwrap_or_else(|| "0.0.0.0:3131".to_string());
        let listen = listen.trim().to_string();
        if listen.parse::<std::net::SocketAddr>().is_err() {
            return Err(format!(
                "invalid --file-relay-listen {listen:?}: expected host:port"
            ));
        }
        let dir = match file_relay_dir {
            Some(dir) => {
                let dir = dir.trim().to_string();
                if dir.is_empty() {
                    return Err("--file-relay-dir must not be empty".into());
                }
                PathBuf::from(dir)
            }
            None => state_db
                .as_deref()
                .and_then(|path| Path::new(path).parent())
                .map(|parent| parent.join("relay"))
                .unwrap_or_else(|| PathBuf::from("state/relay")),
        };
        let max_publish_bytes = file_relay_max_bytes.unwrap_or(DEFAULT_MAX_PUBLISH_BYTES);
        if max_publish_bytes == 0 {
            return Err("--file-relay-max-bytes must be greater than 0".into());
        }
        let file_relay = FileRelayServerConfig {
            listen,
            dir,
            max_publish_bytes,
        };
        let cli_file_relay_base = file_relay_base
            .map(|base| normalize_file_relay_base(&base, "--file-relay-base"))
            .transpose()?;
        let default_token = std::env::var("CCB_ONEBOT_TOKEN")
            .ok()
            .filter(|token| !token.trim().is_empty());
        let config_db = std::env::var("CCB_ADAPTER_CONFIG_DB")
            .ok()
            .filter(|path| !path.trim().is_empty());
        let connections = if let Some(config_db) = &config_db {
            if cli_file_relay_base.is_some() {
                return Err(
                    "--file-relay-base cannot be used with CCB_ADAPTER_CONFIG_DB; set adapter_connections.settings.file_relay_base per connection"
                        .into(),
                );
            }
            load_db_connections(config_db, &adapter_id, default_token.clone())?
        } else {
            if account.is_empty() {
                return Err("account must not be empty".into());
            }
            if cli_file_relay_base.is_none() && relay_server_options_set {
                return Err(
                    "--file-relay-base is required when configuring file relay options in standalone mode"
                        .into(),
                );
            }
            let url = url.ok_or_else(|| "missing --url".to_string())?;
            vec![ConnectionConfig {
                id: "default".into(),
                account,
                url,
                token: default_token.clone(),
                rooms: rooms.clone(),
                card_render_modes: rooms
                    .into_iter()
                    .map(|room| (room, CardRenderMode::Text))
                    .collect(),
                file_relay_base: cli_file_relay_base,
            }]
        };
        validate_connections(&connections)?;
        Ok(Self {
            adapter_id,
            connections,
            state_db,
            send_timeout: Duration::from_millis(send_timeout_ms.max(1)),
            avatar,
            file_relay,
            config_db,
            default_token,
        })
    }

    fn reload_connections(&self) -> Result<Vec<ConnectionConfig>, String> {
        let Some(config_db) = &self.config_db else {
            return Ok(self.connections.clone());
        };
        let connections =
            load_db_connections(config_db, &self.adapter_id, self.default_token.clone())?;
        validate_connections(&connections)?;
        Ok(connections)
    }
}

fn load_db_connections(
    config_db: &str,
    adapter_id: &str,
    default_token: Option<String>,
) -> Result<Vec<ConnectionConfig>, String> {
    let (db_connections, adapter_rooms) = ccb_store::load_adapter_config(config_db, adapter_id)
        .map_err(|error| format!("load adapter config: {error}"))?;
    if db_connections.is_empty() {
        return Err(format!(
            "onebot adapter {adapter_id} requires at least one adapter connection"
        ));
    }
    let connection_ids: BTreeSet<String> = db_connections
        .iter()
        .map(|connection| connection.id.clone())
        .collect();
    for room in &adapter_rooms {
        if !connection_ids.contains(&room.connection_id) {
            return Err(format!(
                "room {} references unknown connection {}",
                room.room_id, room.connection_id
            ));
        }
    }
    let mut connections = Vec::new();
    for connection in &db_connections {
        let field = |key: &str| {
            connection
                .settings
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let account = field("account").ok_or_else(|| {
            format!(
                "adapter connection {} settings.account is required",
                connection.id
            )
        })?;
        let url = field("url").ok_or_else(|| {
            format!(
                "adapter connection {} settings.url is required",
                connection.id
            )
        })?;
        let token = field("token").or_else(|| default_token.clone());
        let file_relay_base = field("file_relay_base")
            .map(|base| {
                normalize_file_relay_base(
                    &base,
                    &format!(
                        "adapter connection {} settings.file_relay_base",
                        connection.id
                    ),
                )
            })
            .transpose()?;
        let rooms: Vec<String> = adapter_rooms
            .iter()
            .filter(|room| room.connection_id == connection.id)
            .map(|room| room.room_id.clone())
            .collect();
        let mut card_render_modes = BTreeMap::new();
        for room in adapter_rooms
            .iter()
            .filter(|room| room.connection_id == connection.id)
        {
            let mode = render_mode_from_settings(&room.settings).map_err(|error| {
                format!(
                    "adapter room {} settings.card invalid: {error}",
                    room.room_id
                )
            })?;
            card_render_modes.insert(room.room_id.clone(), mode);
        }
        connections.push(ConnectionConfig {
            id: connection.id.clone(),
            account,
            url,
            token,
            rooms,
            card_render_modes,
            file_relay_base,
        });
    }
    Ok(connections)
}

fn normalize_file_relay_base(base: &str, what: &str) -> Result<String, String> {
    let base = base.trim().trim_end_matches('/').to_string();
    if !base.starts_with("http://") && !base.starts_with("https://") {
        return Err(format!("{what} must start with http:// or https://"));
    }
    let host = base
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or_default();
    if host.is_empty() || host.starts_with('/') {
        return Err(format!("{what} must include a host"));
    }
    Ok(base)
}

fn validate_connections(connections: &[ConnectionConfig]) -> Result<(), String> {
    if connections.is_empty() {
        return Err("at least one onebot connection is required".into());
    }
    let mut seen = BTreeSet::new();
    let mut seen_connections = BTreeSet::new();
    for connection in connections {
        if connection.id.trim().is_empty() {
            return Err("connection id must not be empty".into());
        }
        if !seen_connections.insert(connection.id.clone()) {
            return Err(format!("duplicate connection id {}", connection.id));
        }
        if connection.account.trim().is_empty() {
            return Err(format!(
                "connection {} account must not be empty",
                connection.id
            ));
        }
        if connection.url.trim().is_empty() {
            return Err(format!(
                "connection {} url must not be empty",
                connection.id
            ));
        }
        for room in &connection.rooms {
            let room_id = room.trim();
            if !room_id.starts_with(&format!("{}:", connection.account)) {
                return Err(format!(
                    "room {room_id} does not match account prefix {}:",
                    connection.account
                ));
            }
            if !seen.insert(room_id.to_string()) {
                return Err(format!("duplicate room {room_id} across connections"));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub enum CliCommand {
    Run(Config),
    SetPolicy {
        state_db: String,
        room_id: String,
        policy: DeliveryPolicy,
    },
    GetPolicy {
        state_db: String,
        room_id: String,
    },
}

impl CliCommand {
    pub fn parse<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let args: Vec<String> = args.into_iter().map(Into::into).collect();
        if args
            .iter()
            .any(|arg| arg == "--set-policy" || arg == "--get-policy")
        {
            return Self::parse_policy_command(args);
        }
        Config::parse(args).map(Self::Run)
    }

    fn parse_policy_command(args: Vec<String>) -> Result<Self, String> {
        let mut state_db: Option<String> = None;
        let mut set_policy: Option<String> = None;
        let mut get_policy: Option<String> = None;
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let mut next = || args.next().ok_or_else(|| format!("{arg} requires a value"));
            match arg.as_str() {
                "--state-db" => state_db = Some(next()?),
                "--set-policy" => {
                    if set_policy.is_some() || get_policy.is_some() {
                        return Err("use exactly one of --set-policy or --get-policy".into());
                    }
                    set_policy = Some(next()?);
                }
                "--get-policy" => {
                    if set_policy.is_some() || get_policy.is_some() {
                        return Err("use exactly one of --set-policy or --get-policy".into());
                    }
                    get_policy = Some(next()?);
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        let state_db = state_db
            .filter(|path| !path.trim().is_empty())
            .ok_or_else(|| "missing --state-db".to_string())?;
        if let Some(value) = set_policy {
            let (room_id, policy) = value.split_once('=').ok_or_else(|| {
                format!("invalid --set-policy {value:?}; expected <room_id>=<policy>")
            })?;
            let room_id = room_id.trim();
            validate_room_id(room_id)?;
            let policy = policy.trim().parse::<DeliveryPolicy>()?;
            return Ok(Self::SetPolicy {
                state_db,
                room_id: room_id.to_string(),
                policy,
            });
        }
        if let Some(room_id) = get_policy {
            let room_id = room_id.trim();
            validate_room_id(room_id)?;
            return Ok(Self::GetPolicy {
                state_db,
                room_id: room_id.to_string(),
            });
        }
        Err("missing --set-policy or --get-policy".into())
    }

    pub fn execute(self) -> Result<(), String> {
        match self {
            Self::Run(config) => run(config),
            Self::SetPolicy {
                state_db,
                room_id,
                policy,
            } => {
                validate_room_id(&room_id)?;
                let store = DeliveryPolicyStore::open(&state_db)?;
                store.set_policy(&RoomId::new(room_id.clone()), policy)?;
                println!("{room_id}={}", policy.as_str());
                Ok(())
            }
            Self::GetPolicy { state_db, room_id } => {
                validate_room_id(&room_id)?;
                let store = DeliveryPolicyStore::open(&state_db)?;
                let policy = store.policy_for(&RoomId::new(room_id))?;
                println!("{}", policy.as_str());
                Ok(())
            }
        }
    }
}

fn validate_room_id(room_id: &str) -> Result<(), String> {
    if room_id.is_empty() {
        return Err("room_id must not be empty".into());
    }
    send_action_for_room(&RoomId::new(room_id))
        .map(|_| ())
        .map_err(|error| format!("invalid room_id {room_id:?}: {error}"))
}

struct DeliveryWorkerJob {
    host_request_id: u64,
    request: DeliverRequest,
    timeout: Duration,
    relay: Option<Arc<FileRelay>>,
    media: Option<Arc<MediaCache>>,
    card_mode: CardRenderMode,
}

struct DeliveryWorkerResult {
    host_request_id: u64,
    result: WireResult<DeliverOutcome>,
}

fn spawn_delivery_worker(
    url: String,
    token: Option<String>,
    result_tx: mpsc::Sender<DeliveryWorkerResult>,
    job_rx: mpsc::Receiver<DeliveryWorkerJob>,
) {
    let _ = std::thread::Builder::new()
        .name("ccb-onebot-delivery".into())
        .spawn(move || {
            let mut client: Option<OneBotClient> = None;
            let mut next_connect = Instant::now();
            while let Ok(job) = job_rx.recv() {
                let outcome = (|| -> Result<DeliverOutcome, PortError> {
                    if client.is_none() {
                        if Instant::now() < next_connect {
                            return Err(PortError {
                                code: ErrorCode::Internal,
                                message: "onebot is not connected".into(),
                                retryable: true,
                            });
                        }
                        match OneBotClient::connect(&url, token.as_deref()) {
                            Ok(connected) => client = Some(connected),
                            Err(error) => {
                                next_connect = Instant::now() + Duration::from_millis(500);
                                return Err(PortError {
                                    code: ErrorCode::Internal,
                                    message: format!("onebot connect failed: {error}"),
                                    retryable: true,
                                });
                            }
                        }
                    }
                    let current = client.as_mut().expect("client connected");
                    let result = current.deliver(
                        job.request,
                        job.timeout,
                        job.relay.as_deref(),
                        job.media.as_deref(),
                        job.card_mode,
                    );
                    if current.is_closed() {
                        client = None;
                        next_connect = Instant::now() + Duration::from_millis(500);
                    }
                    result
                })();
                let result = match outcome {
                    Ok(value) => WireResult::Ok { value },
                    Err(error) => WireResult::Err { error },
                };
                if result_tx
                    .send(DeliveryWorkerResult {
                        host_request_id: job.host_request_id,
                        result,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
}

struct ConnectionRuntime {
    account: String,
    rooms: Vec<Room>,
    registered_rooms: BTreeSet<String>,
    link: Link,
    room_trackers: BTreeMap<String, RoomTracker>,
}

pub fn run(config: Config) -> Result<(), String> {
    let mut config = config;
    validate_connections(&config.connections)?;
    let adapter_id = AdapterId::new(config.adapter_id.clone());
    let policy_store = match &config.state_db {
        Some(path) => Some(DeliveryPolicyStore::open(path)?),
        None => None,
    };
    let mut file_relay_started = false;
    ensure_file_relay_server(&config, &config.connections, &mut file_relay_started)?;
    let media_cache = Arc::new(MediaCache::from_env());
    let (mut connections, mut room_index, mut all_rooms) = build_connection_runtimes(
        &config.connections,
        Vec::new(),
        &adapter_id,
        &config,
        &policy_store,
        Some(&media_cache),
    );

    let stdout = io::stdout();
    let mut writer = BufWriter::new(stdout.lock());
    send(
        &mut writer,
        &AdapterToHost::Register {
            version: ADAPTER_WIRE_VERSION,
            adapter_id: adapter_id.clone(),
            rooms: all_rooms,
            senders: Vec::new(),
            room_profiles: Vec::new(),
            features: vec!["ephemeral_reply".into(), "recall".into()],
        },
    )
    .map_err(|error| format!("send register: {error}"))?;

    let (host_tx, host_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("ccb-onebot-stdin".into())
        .spawn(move || {
            let stdin = io::stdin();
            let mut reader = BufReader::new(stdin.lock());
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let message = serde_json::from_str::<HostToAdapter>(trimmed)
                            .map_err(|error| format!("decode host message {trimmed}: {error}"));
                        if host_tx.send(message).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = host_tx.send(Err(format!("read host message: {error}")));
                        break;
                    }
                }
            }
            let _ = host_tx.send(Err("host closed stdin".into()));
        })
        .map_err(|error| format!("spawn stdin reader: {error}"))?;

    let mut ingest_seq = 0u64;
    let mut ingest_accounts: BTreeMap<u64, String> = BTreeMap::new();
    let mut avatar_cache = AvatarCache::new(config.avatar.clone());
    let (delivery_result_tx, delivery_result_rx) = mpsc::channel::<DeliveryWorkerResult>();
    let mut delivery_workers: BTreeMap<String, mpsc::Sender<DeliveryWorkerJob>> = BTreeMap::new();
    loop {
        while let Ok(result) = delivery_result_rx.try_recv() {
            send(
                &mut writer,
                &AdapterToHost::DeliverResult {
                    request_id: result.host_request_id,
                    result: result.result,
                },
            )
            .map_err(|error| format!("send deliver result: {error}"))?;
        }
        match host_rx.try_recv() {
            Ok(Ok(message)) => match message {
                HostToAdapter::ReloadConfig { request_id } => {
                    let result = match config.reload_connections() {
                        Ok(new_configs) => {
                            match ensure_file_relay_server(
                                &config,
                                &new_configs,
                                &mut file_relay_started,
                            ) {
                                Ok(()) => {
                                    let existing = std::mem::take(&mut connections);
                                    let (next_connections, next_index, next_rooms) =
                                        build_connection_runtimes(
                                            &new_configs,
                                            existing,
                                            &adapter_id,
                                            &config,
                                            &policy_store,
                                            Some(&media_cache),
                                        );
                                    connections = next_connections;
                                    room_index = next_index;
                                    all_rooms = next_rooms;
                                    config.connections = new_configs;
                                    delivery_workers.clear();
                                    WireResult::Ok {
                                        value: AdapterReloadOutcome {
                                            registration: AdapterRegistration {
                                                rooms: all_rooms.clone(),
                                                senders: Vec::new(),
                                                room_profiles: Vec::new(),
                                            },
                                            restart_required: false,
                                        },
                                    }
                                }
                                Err(message) => WireResult::Err {
                                    error: PortError {
                                        code: ErrorCode::InvalidArgument,
                                        message,
                                        retryable: false,
                                    },
                                },
                            }
                        }
                        Err(message) => WireResult::Err {
                            error: PortError {
                                code: ErrorCode::InvalidArgument,
                                message,
                                retryable: false,
                            },
                        },
                    };
                    send(&mut writer, &AdapterToHost::Reloaded { request_id, result })
                        .map_err(|error| format!("send reloaded: {error}"))?;
                }
                HostToAdapter::Deliver {
                    request_id,
                    request,
                } => {
                    let Some(&connection_index) = room_index.get(request.target_room_id.as_str())
                    else {
                        let result = WireResult::Err {
                            error: PortError {
                                code: ErrorCode::InvalidArgument,
                                message: format!(
                                    "room {} is not registered by this onebot adapter",
                                    request.target_room_id.as_str()
                                ),
                                retryable: false,
                            },
                        };
                        send(
                            &mut writer,
                            &AdapterToHost::DeliverResult { request_id, result },
                        )
                        .map_err(|error| format!("send deliver result: {error}"))?;
                        continue;
                    };
                    let connection = &connections[connection_index];
                    if let Some(store) = &connection.link.policy {
                        match store.policy_for(&request.target_room_id) {
                            Ok(policy) => {
                                if let Some(reason) = policy.skip_reason(&request.content) {
                                    send(
                                        &mut writer,
                                        &AdapterToHost::DeliverResult {
                                            request_id,
                                            result: WireResult::Ok {
                                                value: DeliverOutcome::Skipped {
                                                    reason: reason.to_string(),
                                                },
                                            },
                                        },
                                    )
                                    .map_err(|error| format!("send deliver result: {error}"))?;
                                    continue;
                                }
                            }
                            Err(message) => {
                                send(
                                    &mut writer,
                                    &AdapterToHost::DeliverResult {
                                        request_id,
                                        result: WireResult::Err {
                                            error: PortError {
                                                code: ErrorCode::Internal,
                                                message: format!("load delivery policy: {message}"),
                                                retryable: false,
                                            },
                                        },
                                    },
                                )
                                .map_err(|error| format!("send deliver result: {error}"))?;
                                continue;
                            }
                        }
                    }
                    let room_key = request.target_room_id.as_str().to_string();
                    if !delivery_workers.contains_key(&room_key) {
                        let (job_tx, job_rx) = mpsc::channel();
                        spawn_delivery_worker(
                            connection.link.url.clone(),
                            connection.link.token.clone(),
                            delivery_result_tx.clone(),
                            job_rx,
                        );
                        delivery_workers.insert(room_key.clone(), job_tx);
                    }
                    let card_mode = connection
                        .link
                        .card_render_modes
                        .get(room_key.as_str())
                        .copied()
                        .unwrap_or(CardRenderMode::Text);
                    let job = DeliveryWorkerJob {
                        host_request_id: request_id,
                        request,
                        timeout: connection.link.timeout,
                        relay: connection.link.relay.clone(),
                        media: connection.link.media.clone(),
                        card_mode,
                    };
                    if delivery_workers
                        .get(&room_key)
                        .is_some_and(|sender| sender.send(job).is_err())
                    {
                        delivery_workers.remove(&room_key);
                        send(
                            &mut writer,
                            &AdapterToHost::DeliverResult {
                                request_id,
                                result: WireResult::Err {
                                    error: PortError {
                                        code: ErrorCode::Internal,
                                        message: "delivery worker is unavailable".into(),
                                        retryable: true,
                                    },
                                },
                            },
                        )
                        .map_err(|error| format!("send deliver result: {error}"))?;
                    }
                }
                message => {
                    match handle_host_message(
                        message,
                        &mut writer,
                        &mut connections,
                        &room_index,
                        &mut ingest_accounts,
                    )? {
                        HostAction::Continue => {}
                        HostAction::Shutdown => break,
                    }
                }
            },
            Ok(Err(error)) => {
                if error == "host closed stdin" {
                    break;
                }
                return Err(error);
            }
            Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => {}
        }

        while let Ok(result) = delivery_result_rx.try_recv() {
            send(
                &mut writer,
                &AdapterToHost::DeliverResult {
                    request_id: result.host_request_id,
                    result: result.result,
                },
            )
            .map_err(|error| format!("send deliver result: {error}"))?;
        }
        for connection in &mut connections {
            let events = connection.link.poll(Duration::from_millis(10));
            if connection.link.is_connected() {
                for room in &connection.rooms {
                    refresh_room_profile(
                        &mut connection.link,
                        &room.id,
                        &config.avatar,
                        &mut avatar_cache,
                        &mut connection.room_trackers,
                        &mut writer,
                    )?;
                }
            }
            if events.is_empty() {
                continue;
            }
            for mut event in events {
                expand_onebot_forwards(&mut event, |id| connection.link.get_forward_message(id));
                match parse_removal_event(&event, &connection.account) {
                    Ok(Some(removal)) => {
                        if connection
                            .registered_rooms
                            .contains(removal.room_id.as_str())
                        {
                            send(
                                &mut writer,
                                &AdapterToHost::MessageRemoved {
                                    room_id: removal.room_id,
                                    native_message_id: removal.native_message_id,
                                    kind: removal.kind,
                                },
                            )
                            .map_err(|error| format!("send removal: {error}"))?;
                        }
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        send(
                            &mut writer,
                            &AdapterToHost::Log {
                                message: format!("bad onebot removal event: {error}"),
                            },
                        )
                        .map_err(|error| format!("send log: {error}"))?;
                        continue;
                    }
                }
                match parse_event(&event, &connection.account) {
                    Ok(Some(parsed)) => {
                        if ingest_event_if_registered(
                            &connection.registered_rooms,
                            parsed,
                            &mut connection.link,
                            &config.avatar,
                            &mut avatar_cache,
                            &mut connection.room_trackers,
                            &mut ingest_seq,
                            &mut writer,
                        )? {
                            ingest_accounts.insert(ingest_seq, connection.account.clone());
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        send(
                            &mut writer,
                            &AdapterToHost::Log {
                                message: format!("bad onebot event: {error}"),
                            },
                        )
                        .map_err(|error| format!("send log: {error}"))?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn ensure_file_relay_server(
    config: &Config,
    connection_configs: &[ConnectionConfig],
    started: &mut bool,
) -> Result<(), String> {
    if *started
        || !connection_configs
            .iter()
            .any(|connection| connection.file_relay_base.is_some())
    {
        return Ok(());
    }
    let listener = TcpListener::bind(&config.file_relay.listen).map_err(|error| {
        format!(
            "bind file relay on {} failed: {error}",
            config.file_relay.listen
        )
    })?;
    let server_relay = Arc::new(FileRelay::new(
        config.file_relay.dir.clone(),
        "",
        config.file_relay.max_publish_bytes,
    ));
    let addr = spawn_server(listener, server_relay)?;
    eprintln!(
        "ccb-adapter-onebot: file relay listening on {addr} (dir {})",
        config.file_relay.dir.display()
    );
    *started = true;
    Ok(())
}

fn build_connection_runtimes(
    connection_configs: &[ConnectionConfig],
    existing: Vec<ConnectionRuntime>,
    adapter_id: &AdapterId,
    config: &Config,
    policy_store: &Option<DeliveryPolicyStore>,
    media: Option<&Arc<MediaCache>>,
) -> (Vec<ConnectionRuntime>, BTreeMap<String, usize>, Vec<Room>) {
    let mut existing_by_id: BTreeMap<String, ConnectionRuntime> = existing
        .into_iter()
        .map(|runtime| (runtime.link.id.clone(), runtime))
        .collect();
    let mut connections = Vec::new();
    let mut room_index: BTreeMap<String, usize> = BTreeMap::new();
    let mut all_rooms = Vec::new();
    for connection in connection_configs {
        let mut rooms = Vec::new();
        let mut registered_rooms = BTreeSet::new();
        for room in &connection.rooms {
            let room_id = room.trim();
            let built = Room::new(RoomId::new(room_id), adapter_id.clone());
            room_index.insert(room_id.to_string(), connections.len());
            registered_rooms.insert(room_id.to_string());
            all_rooms.push(built.clone());
            rooms.push(built);
        }
        let index = connections.len();
        let connection_relay = connection.file_relay_base.as_ref().map(|base| {
            Arc::new(FileRelay::new(
                config.file_relay.dir.clone(),
                base.clone(),
                config.file_relay.max_publish_bytes,
            ))
        });
        let reuse = existing_by_id
            .remove(&connection.id)
            .and_then(|mut runtime| {
                if runtime.link.url == connection.url && runtime.link.token == connection.token {
                    runtime.account = connection.account.clone();
                    runtime.rooms = rooms.clone();
                    let keep: BTreeSet<String> = registered_rooms.clone();
                    runtime
                        .room_trackers
                        .retain(|room_id, _| keep.contains(room_id));
                    runtime.registered_rooms = registered_rooms.clone();
                    runtime.link.timeout = config.send_timeout;
                    runtime.link.policy = policy_store.clone();
                    runtime.link.relay = connection_relay.clone();
                    runtime.link.media = media.cloned();
                    runtime.link.card_render_modes = connection.card_render_modes.clone();
                    Some(runtime)
                } else {
                    None
                }
            });
        let runtime = reuse.unwrap_or_else(|| ConnectionRuntime {
            account: connection.account.clone(),
            rooms,
            registered_rooms,
            link: Link {
                id: connection.id.clone(),
                url: connection.url.clone(),
                token: connection.token.clone(),
                timeout: config.send_timeout,
                policy: policy_store.clone(),
                relay: connection_relay,
                media: media.cloned(),
                card_render_modes: connection.card_render_modes.clone(),
                client: None,
                next_connect: Instant::now(),
                last_connect_log: Instant::now() - Duration::from_secs(10),
            },
            room_trackers: BTreeMap::new(),
        });
        // Ensure room_index points at this runtime's index even when reused.
        for room in &runtime.rooms {
            room_index.insert(room.id.as_str().to_string(), index);
        }
        connections.push(runtime);
    }
    (connections, room_index, all_rooms)
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct RoomProfileState {
    name: Option<String>,
    avatar: Option<AvatarSet<AvatarInput>>,
}

struct RoomTracker {
    state: RoomProfileState,
    sent: RoomProfileState,
    last_refresh: Option<Instant>,
}

impl Default for RoomTracker {
    fn default() -> Self {
        Self {
            state: RoomProfileState::default(),
            sent: RoomProfileState::default(),
            last_refresh: None,
        }
    }
}

fn room_target(room_id: &RoomId) -> Option<(&str, &str)> {
    let raw = room_id.as_str();
    let (_, rest) = raw.split_once(':')?;
    let (kind, id) = rest.split_once('/')?;
    (!id.is_empty()).then_some((kind, id))
}

/// 只处理已注册房间的事件；未注册房间既不上报房间资料，也不发 `Ingest`。
#[allow(clippy::too_many_arguments)]
fn ingest_event_if_registered(
    registered_rooms: &BTreeSet<String>,
    mut parsed: ParsedMessage,
    link: &mut Link,
    avatar_config: &AvatarConfig,
    avatar_cache: &mut AvatarCache,
    room_trackers: &mut BTreeMap<String, RoomTracker>,
    ingest_seq: &mut u64,
    writer: &mut impl Write,
) -> Result<bool, String> {
    if !registered_rooms.contains(parsed.envelope.room_id.as_str()) {
        return Ok(false);
    }
    refresh_room_profile(
        link,
        &parsed.envelope.room_id,
        avatar_config,
        avatar_cache,
        room_trackers,
        writer,
    )?;
    let sender_id = parsed.envelope.sender_id.as_str().to_string();
    let mut profile = parsed.envelope.sender_profile.take().unwrap_or_default();
    if profile.nickname.is_none() && profile.card.is_none() {
        if let Some(fetched) = fetch_sender_profile(link, &parsed.envelope.room_id, &sender_id) {
            profile.nickname = fetched.nickname;
            profile.card = fetched.card;
        }
    }
    if avatar_config.enabled {
        profile.avatar = avatar_cache.get(&AvatarTarget::User(sender_id.clone()));
    }
    if profile.nickname.is_some() || profile.card.is_some() || profile.avatar.is_some() {
        parsed.envelope.sender_profile = Some(profile);
    }
    *ingest_seq += 1;
    send(
        writer,
        &AdapterToHost::Ingest {
            request_id: *ingest_seq,
            envelope: parsed.envelope,
        },
    )
    .map_err(|error| format!("send ingest: {error}"))?;
    Ok(true)
}

fn refresh_room_profile(
    link: &mut Link,
    room_id: &RoomId,
    avatar_config: &AvatarConfig,
    avatar_cache: &mut AvatarCache,
    trackers: &mut BTreeMap<String, RoomTracker>,
    writer: &mut impl Write,
) -> Result<(), String> {
    let tracker = trackers.entry(room_id.as_str().to_string()).or_default();
    if tracker
        .last_refresh
        .is_some_and(|last| last.elapsed() < avatar_config.ttl)
    {
        return Ok(());
    }
    tracker.last_refresh = Some(Instant::now());
    let Some((kind, id)) = room_target(room_id) else {
        return Ok(());
    };
    match kind {
        "group" => {
            if let Some(name) = fetch_group_name(link, id) {
                tracker.state.name = Some(name);
            }
            if avatar_config.enabled {
                tracker.state.avatar = avatar_cache.get(&AvatarTarget::Group(id.to_string()));
            }
        }
        "private" => {
            tracker.state.name = None;
            tracker.state.avatar = if avatar_config.enabled {
                avatar_cache.get(&AvatarTarget::User(id.to_string()))
            } else {
                None
            };
        }
        _ => return Ok(()),
    }
    if tracker.state != tracker.sent {
        send(
            writer,
            &AdapterToHost::UpdateRoom {
                room_id: room_id.clone(),
                name: tracker.state.name.clone(),
                avatar: tracker.state.avatar.clone(),
            },
        )
        .map_err(|error| format!("send room update: {error}"))?;
        tracker.sent = tracker.state.clone();
    }
    Ok(())
}

fn fetch_group_name(link: &mut Link, group_id: &str) -> Option<String> {
    for action in ["get_group_info", "get_group_info_ex"] {
        let Ok(response) = link.call_action(action, json!({"group_id": group_id}), PROFILE_TIMEOUT)
        else {
            continue;
        };
        if let Some(name) = parse_group_name(&response) {
            return Some(name);
        }
    }
    None
}

fn parse_group_name(response: &Value) -> Option<String> {
    if !action_ok(response) {
        return None;
    }
    response
        .get("data")
        .and_then(|data| data.get("group_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

fn action_ok(response: &Value) -> bool {
    let retcode = response.get("retcode").and_then(Value::as_i64).unwrap_or(0);
    retcode == 0 || retcode == 1
}

fn fetch_sender_profile(
    link: &mut Link,
    room_id: &RoomId,
    sender_id: &str,
) -> Option<SenderProfile> {
    let (kind, id) = room_target(room_id)?;
    let (action, params) = match kind {
        "group" => (
            "get_group_member_info",
            json!({"group_id": id, "user_id": sender_id}),
        ),
        "private" => ("get_stranger_info", json!({"user_id": sender_id})),
        _ => return None,
    };
    let response = link.call_action(action, params, PROFILE_TIMEOUT).ok()?;
    if !action_ok(&response) {
        return None;
    }
    let data = response.get("data")?;
    let field = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let nickname = field("nickname");
    let card = if kind == "group" { field("card") } else { None };
    if nickname.is_none() && card.is_none() {
        return None;
    }
    Some(SenderProfile {
        nickname,
        card,
        avatar: None,
    })
}

enum HostAction {
    Continue,
    Shutdown,
}

fn handle_host_message(
    message: HostToAdapter,
    writer: &mut impl Write,
    connections: &mut [ConnectionRuntime],
    room_index: &BTreeMap<String, usize>,
    ingest_accounts: &mut BTreeMap<u64, String>,
) -> Result<HostAction, String> {
    match message {
        HostToAdapter::Deliver {
            request_id,
            request,
        } => {
            let result = match room_index.get(request.target_room_id.as_str()) {
                Some(&index) => connections[index].link.deliver(request),
                None => Err(PortError {
                    code: ErrorCode::InvalidArgument,
                    message: format!(
                        "room {} is not registered by this onebot adapter",
                        request.target_room_id.as_str()
                    ),
                    retryable: false,
                }),
            };
            let result = match result {
                Ok(outcome) => WireResult::Ok { value: outcome },
                Err(error) => WireResult::Err { error },
            };
            send(writer, &AdapterToHost::DeliverResult { request_id, result })
                .map_err(|error| format!("send deliver result: {error}"))?;
            Ok(HostAction::Continue)
        }
        HostToAdapter::EphemeralReply {
            request_id,
            request,
        } => {
            let result = match room_index.get(request.target_room_id.as_str()) {
                Some(&index) => connections[index].link.deliver_ephemeral(&request),
                None => Err(PortError {
                    code: ErrorCode::InvalidArgument,
                    message: format!(
                        "room {} is not registered by this onebot adapter",
                        request.target_room_id.as_str()
                    ),
                    retryable: false,
                }),
            };
            let result = match result {
                Ok(outcome) => WireResult::Ok { value: outcome },
                Err(error) => WireResult::Err { error },
            };
            send(
                writer,
                &AdapterToHost::EphemeralReplyResult { request_id, result },
            )
            .map_err(|error| format!("send ephemeral reply result: {error}"))?;
            Ok(HostAction::Continue)
        }
        HostToAdapter::RecallMessage {
            request_id,
            room_id,
            native_message_id,
        } => {
            let result = match room_index.get(room_id.as_str()) {
                Some(&index) => connections[index].link.recall_message(&native_message_id),
                None => Err(PortError {
                    code: ErrorCode::InvalidArgument,
                    message: format!(
                        "room {} is not registered by this onebot adapter",
                        room_id.as_str()
                    ),
                    retryable: false,
                }),
            };
            let result = match result {
                Ok(()) => WireResult::Ok {
                    value: RecallOutcome::Recalled,
                },
                Err(error) => WireResult::Err { error },
            };
            send(
                writer,
                &AdapterToHost::RecallMessageResult { request_id, result },
            )
            .map_err(|error| format!("send recall result: {error}"))?;
            Ok(HostAction::Continue)
        }
        HostToAdapter::IngestResult { request_id, result } => {
            if let WireResult::Err { error } = result {
                let account = ingest_accounts
                    .remove(&request_id)
                    .map(|account| format!(" for account {account}"))
                    .unwrap_or_default();
                let _ = send(
                    writer,
                    &AdapterToHost::Log {
                        message: format!(
                            "ingest {request_id} failed{account}: {:?} {}",
                            error.code, error.message
                        ),
                    },
                );
            }
            Ok(HostAction::Continue)
        }
        HostToAdapter::AvatarBlob { .. } => Ok(HostAction::Continue),
        HostToAdapter::ReloadConfig { .. } => {
            Err("config reload must be handled by the adapter loop".into())
        }
        HostToAdapter::Shutdown => Ok(HostAction::Shutdown),
    }
}

struct Link {
    id: String,
    url: String,
    token: Option<String>,
    timeout: Duration,
    policy: Option<DeliveryPolicyStore>,
    relay: Option<Arc<FileRelay>>,
    media: Option<Arc<MediaCache>>,
    card_render_modes: BTreeMap<String, CardRenderMode>,
    client: Option<OneBotClient>,
    next_connect: Instant,
    last_connect_log: Instant,
}

impl Link {
    fn ensure_client(&mut self) -> Result<&mut OneBotClient, PortError> {
        if self.client.is_none() {
            let now = Instant::now();
            if now < self.next_connect {
                return Err(PortError {
                    code: ErrorCode::Internal,
                    message: "onebot is not connected".into(),
                    retryable: true,
                });
            }
            match OneBotClient::connect(&self.url, self.token.as_deref()) {
                Ok(client) => {
                    self.client = Some(client);
                    eprintln!("ccb-adapter-onebot: connected to {}", self.url);
                }
                Err(error) => {
                    self.next_connect = now + Duration::from_secs(1);
                    if now.duration_since(self.last_connect_log) >= Duration::from_secs(10) {
                        self.last_connect_log = now;
                        eprintln!(
                            "ccb-adapter-onebot: connect to {} failed: {error}",
                            self.url
                        );
                    }
                    return Err(PortError {
                        code: ErrorCode::Internal,
                        message: format!("onebot connect failed: {error}"),
                        retryable: true,
                    });
                }
            }
        }
        self.client.as_mut().ok_or_else(|| PortError {
            code: ErrorCode::Internal,
            message: "onebot is not connected".into(),
            retryable: true,
        })
    }

    fn is_connected(&self) -> bool {
        self.client
            .as_ref()
            .is_some_and(|client| !client.is_closed())
    }

    fn deliver_ephemeral(&mut self, request: &DeliverRequest) -> Result<DeliverOutcome, PortError> {
        let result = self
            .ensure_client()?
            .deliver_ephemeral(request, Duration::from_secs(10));
        if self.client.as_ref().is_some_and(OneBotClient::is_closed) {
            self.client = None;
            self.next_connect = Instant::now() + Duration::from_millis(500);
        }
        result
    }

    fn recall_message(&mut self, native_message_id: &str) -> Result<(), PortError> {
        let result = self
            .ensure_client()?
            .recall_message(native_message_id, Duration::from_secs(10));
        if self.client.as_ref().is_some_and(OneBotClient::is_closed) {
            self.client = None;
            self.next_connect = Instant::now() + Duration::from_millis(500);
        }
        result
    }

    fn call_action(
        &mut self,
        action: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, PortError> {
        let result = self.ensure_client()?.call_action(action, params, timeout);
        if self.client.as_ref().is_some_and(OneBotClient::is_closed) {
            self.client = None;
            self.next_connect = Instant::now() + Duration::from_millis(500);
        }
        result.map_err(|error| PortError {
            code: ErrorCode::Internal,
            message: format!("onebot {action} failed: {error}"),
            retryable: true,
        })
    }

    fn get_forward_message(&mut self, id: &str) -> Result<Value, String> {
        let timeout = self.timeout.min(Duration::from_secs(10));
        let response = self
            .call_action("get_forward_msg", json!({"id": id}), timeout)
            .map_err(|error| error.message)?;
        let retcode = response
            .get("retcode")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        if retcode != 0 {
            let detail = response
                .get("wording")
                .or_else(|| response.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(format!("retcode {retcode}: {detail}"));
        }
        Ok(response.get("data").cloned().unwrap_or(Value::Null))
    }

    fn poll(&mut self, wait: Duration) -> Vec<Value> {
        let events = match self.ensure_client() {
            Ok(client) => client.poll_events(wait),
            Err(_) => {
                std::thread::sleep(wait);
                Vec::new()
            }
        };
        if self.client.as_ref().is_some_and(OneBotClient::is_closed) {
            eprintln!("ccb-adapter-onebot: connection closed");
            self.client = None;
            self.next_connect = Instant::now() + Duration::from_millis(500);
        }
        events
    }

    fn deliver(&mut self, request: DeliverRequest) -> Result<DeliverOutcome, PortError> {
        if let Some(store) = &self.policy {
            let policy = store
                .policy_for(&request.target_room_id)
                .map_err(|message| PortError {
                    code: ErrorCode::Internal,
                    message: format!("load delivery policy: {message}"),
                    retryable: false,
                })?;
            if let Some(reason) = policy.skip_reason(&request.content) {
                return Ok(DeliverOutcome::Skipped {
                    reason: reason.to_string(),
                });
            }
        }
        let timeout = self.timeout;
        let relay = self.relay.clone();
        let media = self.media.clone();
        let card_mode = self
            .card_render_modes
            .get(request.target_room_id.as_str())
            .copied()
            .unwrap_or(CardRenderMode::Text);
        let outcome = self.ensure_client()?.deliver(
            request,
            timeout,
            relay.as_deref(),
            media.as_deref(),
            card_mode,
        );
        if self.client.as_ref().is_some_and(OneBotClient::is_closed) {
            self.client = None;
            self.next_connect = Instant::now() + Duration::from_millis(500);
        }
        outcome
    }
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
    fn parse_flags_and_reject_missing_url() {
        let config = Config::parse([
            "--adapter-id",
            "qq2",
            "--account",
            "qq2",
            "--url",
            "ws://127.0.0.1:53021/",
            "--rooms",
            "qq2:group/1, qq2:private/2",
            "--state-db",
            "state/onebot.sqlite3",
            "--send-timeout-ms",
            "2500",
        ])
        .unwrap();
        assert_eq!(config.adapter_id, "qq2");
        let connection = &config.connections[0];
        assert_eq!(connection.account, "qq2");
        assert_eq!(connection.url, "ws://127.0.0.1:53021/");
        assert_eq!(connection.rooms, ["qq2:group/1", "qq2:private/2"]);
        assert_eq!(config.state_db.as_deref(), Some("state/onebot.sqlite3"));
        assert_eq!(config.send_timeout, Duration::from_millis(2500));
        assert!(Config::parse(["--adapter-id", "qq"]).is_err());
    }

    #[test]
    fn parse_avatar_flags_and_validate_size() {
        let config = Config::parse([
            "--url",
            "ws://127.0.0.1:53021/",
            "--avatar-size",
            "100",
            "--avatar-ttl-secs",
            "0",
            "--avatar-timeout-ms",
            "500",
            "--avatar-mode",
            "both",
        ])
        .unwrap();
        assert!(config.avatar.enabled);
        assert_eq!(config.avatar.size, 100);
        assert_eq!(config.avatar.ttl, Duration::from_secs(0));
        assert_eq!(config.avatar.timeout, Duration::from_millis(500));
        assert_eq!(config.avatar.mode, AvatarMode::Both);
        assert_eq!(
            Config::parse([
                "--url",
                "ws://127.0.0.1:53021/",
                "--avatar-mode",
                "public-url"
            ])
            .unwrap()
            .avatar
            .mode,
            AvatarMode::PublicUrl
        );
        assert!(
            Config::parse(["--url", "ws://127.0.0.1:53021/", "--avatar-mode", "bogus"]).is_err()
        );

        let disabled = Config::parse([
            "--url",
            "ws://127.0.0.1:53021/",
            "--no-avatars",
            "--avatar-size",
            "640",
        ])
        .unwrap();
        assert!(!disabled.avatar.enabled);
        assert_eq!(disabled.avatar.size, 640);
        assert!(Config::parse(["--url", "ws://127.0.0.1:53021/", "--avatar-size", "50"]).is_err());
    }

    #[test]
    fn parse_file_relay_flags_and_validate_config() {
        let config = Config::parse([
            "--url",
            "ws://127.0.0.1:53021/",
            "--state-db",
            "/var/lib/ccb/onebot.sqlite3",
            "--file-relay-base",
            "http://host.containers.internal:3131/",
            "--file-relay-listen",
            "0.0.0.0:3131",
            "--file-relay-max-bytes",
            "1048576",
        ])
        .unwrap();
        let relay = &config.file_relay;
        assert_eq!(
            config.connections[0].file_relay_base.as_deref(),
            Some("http://host.containers.internal:3131")
        );
        assert_eq!(relay.listen, "0.0.0.0:3131");
        assert_eq!(relay.dir, PathBuf::from("/var/lib/ccb/relay"));
        assert_eq!(relay.max_publish_bytes, 1_048_576);

        // 未配置 --file-relay-base 时该连接不启用中继；只给附属参数则报错，避免误开口。
        let disabled = Config::parse(["--url", "ws://127.0.0.1:53021/"]).unwrap();
        assert!(disabled.connections[0].file_relay_base.is_none());
        assert!(
            Config::parse([
                "--url",
                "ws://127.0.0.1:53021/",
                "--file-relay-listen",
                "0.0.0.0:3131"
            ])
            .is_err()
        );
        assert!(
            Config::parse([
                "--url",
                "ws://127.0.0.1:53021/",
                "--file-relay-base",
                "ftp://host:1"
            ])
            .is_err()
        );
        assert!(
            Config::parse([
                "--url",
                "ws://127.0.0.1:53021/",
                "--file-relay-base",
                "http://host:3131",
                "--file-relay-max-bytes",
                "0"
            ])
            .is_err()
        );
    }

    #[test]
    fn builds_file_relay_per_connection_from_settings_base() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ccb-onebot-connection-relay-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.txt");
        std::fs::write(&source, b"per-connection relay").unwrap();
        let config = Config {
            adapter_id: "qq".into(),
            connections: vec![
                ConnectionConfig {
                    id: "container".into(),
                    account: "qq".into(),
                    url: "ws://127.0.0.1:1/".into(),
                    token: None,
                    rooms: vec!["qq:group/1".into()],
                    card_render_modes: BTreeMap::new(),
                    file_relay_base: Some("http://host.containers.internal:3131".into()),
                },
                ConnectionConfig {
                    id: "bare".into(),
                    account: "qq".into(),
                    url: "ws://127.0.0.1:2/".into(),
                    token: None,
                    rooms: vec!["qq:group/2".into()],
                    card_render_modes: BTreeMap::new(),
                    file_relay_base: None,
                },
            ],
            state_db: None,
            send_timeout: SEND_TIMEOUT,
            avatar: AvatarConfig::default(),
            file_relay: FileRelayServerConfig {
                listen: "127.0.0.1:0".into(),
                dir: dir.join("relay"),
                max_publish_bytes: 1024 * 1024,
            },
            config_db: None,
            default_token: None,
        };
        let (runtimes, _, _) = build_connection_runtimes(
            &config.connections,
            Vec::new(),
            &AdapterId::new("qq"),
            &config,
            &None,
            None,
        );
        let container = &runtimes[0].link;
        let url = container
            .relay
            .as_ref()
            .expect("container connection relays")
            .publish(&source)
            .unwrap();
        assert!(
            url.starts_with("http://host.containers.internal:3131/f/"),
            "{url}"
        );
        let (token, name) = url.split("/f/").nth(1).unwrap().split_once('/').unwrap();
        let (stored, size) = container
            .relay
            .as_ref()
            .unwrap()
            .lookup(token, name)
            .unwrap();
        assert_eq!(size, "per-connection relay".len() as u64);
        assert_eq!(std::fs::read(stored).unwrap(), b"per-connection relay");
        assert!(runtimes[1].link.relay.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn private_room_uses_peer_personal_avatar() {
        use crate::avatar::{AvatarCache, AvatarFetcher, FetchResult};
        use std::cell::RefCell;
        use std::rc::Rc;

        struct OneFetcher {
            calls: Rc<RefCell<Vec<String>>>,
        }
        impl AvatarFetcher for OneFetcher {
            fn fetch(
                &mut self,
                url: &str,
                _etag: Option<&str>,
                _last_modified: Option<&str>,
            ) -> FetchResult {
                self.calls.borrow_mut().push(url.to_string());
                FetchResult::Updated {
                    bytes: b"avatar".to_vec(),
                    media_type: "image/png".into(),
                    etag: None,
                    last_modified: None,
                }
            }
        }

        let calls = Rc::new(RefCell::new(Vec::new()));
        let avatar_config = AvatarConfig::default();
        let mut cache = AvatarCache::with_fetcher(
            avatar_config.clone(),
            Box::new(OneFetcher {
                calls: calls.clone(),
            }),
        );
        let mut link = Link {
            id: "test".into(),
            url: "ws://127.0.0.1:1/".into(),
            token: None,
            timeout: Duration::from_secs(1),
            policy: None,
            relay: None,
            media: None,
            card_render_modes: BTreeMap::new(),
            client: None,
            next_connect: Instant::now(),
            last_connect_log: Instant::now(),
        };
        let mut trackers = BTreeMap::new();
        let mut writer = Vec::new();
        refresh_room_profile(
            &mut link,
            &RoomId::new("qq:private/42"),
            &avatar_config,
            &mut cache,
            &mut trackers,
            &mut writer,
        )
        .unwrap();
        assert_eq!(
            calls.borrow().as_slice(),
            ["https://q1.qlogo.cn/g?b=qq&nk=42&s=640"]
        );
        let message: AdapterToHost = serde_json::from_slice(&writer).unwrap();
        match message {
            AdapterToHost::UpdateRoom {
                room_id,
                name,
                avatar,
            } => {
                assert_eq!(room_id.as_str(), "qq:private/42");
                assert_eq!(name, None);
                assert_eq!(
                    avatar,
                    Some(AvatarSet::new(vec![AvatarInput::Blob {
                        media_type: "image/png".into(),
                        data_base64: "YXZhdGFy".into(),
                    }]))
                );
            }
            other => panic!("expected update room, got {other:?}"),
        }
    }

    #[test]
    fn room_profile_reports_public_url_without_fetching() {
        use crate::avatar::{AvatarCache, AvatarFetcher, FetchResult};

        struct PanicFetcher;
        impl AvatarFetcher for PanicFetcher {
            fn fetch(
                &mut self,
                _url: &str,
                _etag: Option<&str>,
                _last_modified: Option<&str>,
            ) -> FetchResult {
                panic!("public-url mode must not download avatar bytes");
            }
        }

        let avatar_config = AvatarConfig {
            mode: AvatarMode::PublicUrl,
            ..Default::default()
        };
        let mut cache = AvatarCache::with_fetcher(avatar_config.clone(), Box::new(PanicFetcher));
        let mut link = Link {
            id: "test".into(),
            url: "ws://127.0.0.1:1/".into(),
            token: None,
            timeout: Duration::from_secs(1),
            policy: None,
            relay: None,
            media: None,
            card_render_modes: BTreeMap::new(),
            client: None,
            next_connect: Instant::now(),
            last_connect_log: Instant::now(),
        };
        let mut trackers = BTreeMap::new();
        let mut writer = Vec::new();
        refresh_room_profile(
            &mut link,
            &RoomId::new("qq:private/123"),
            &avatar_config,
            &mut cache,
            &mut trackers,
            &mut writer,
        )
        .unwrap();
        let message: AdapterToHost = serde_json::from_slice(&writer).unwrap();
        match message {
            AdapterToHost::UpdateRoom {
                room_id, avatar, ..
            } => {
                assert_eq!(room_id.as_str(), "qq:private/123");
                assert_eq!(
                    avatar,
                    Some(AvatarSet::new(vec![AvatarInput::PublicUrl {
                        url: "https://q1.qlogo.cn/g?b=qq&nk=123&s=640".into(),
                    }]))
                );
            }
            other => panic!("expected update room, got {other:?}"),
        }
    }

    #[test]
    fn unregistered_room_event_is_ignored() {
        use crate::avatar::{AvatarCache, AvatarFetcher, FetchResult};
        use std::cell::RefCell;
        use std::rc::Rc;

        struct NoFetch {
            calls: Rc<RefCell<Vec<String>>>,
        }
        impl AvatarFetcher for NoFetch {
            fn fetch(
                &mut self,
                url: &str,
                _etag: Option<&str>,
                _last_modified: Option<&str>,
            ) -> FetchResult {
                self.calls.borrow_mut().push(url.to_string());
                FetchResult::Failed
            }
        }

        let calls = Rc::new(RefCell::new(Vec::new()));
        let avatar_config = AvatarConfig::default();
        let mut cache = AvatarCache::with_fetcher(
            avatar_config.clone(),
            Box::new(NoFetch {
                calls: calls.clone(),
            }),
        );
        let mut link = Link {
            id: "test".into(),
            url: "ws://127.0.0.1:1/".into(),
            token: None,
            timeout: Duration::from_secs(1),
            policy: None,
            relay: None,
            media: None,
            card_render_modes: BTreeMap::new(),
            client: None,
            next_connect: Instant::now(),
            last_connect_log: Instant::now(),
        };
        let event = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 2,
            "user_id": 42,
            "self_id": 999,
            "message_id": 1001,
            "sender": {"nickname": "Alice", "card": ""},
            "message": [{"type": "text", "data": {"text": "hi"}}]
        });
        let parsed = parse_event(&event, "qq").unwrap().unwrap();
        let registered = BTreeSet::from(["qq:group/1".to_string()]);
        let mut trackers = BTreeMap::new();
        let mut writer = Vec::new();
        let mut ingest_seq = 0;
        assert!(
            !ingest_event_if_registered(
                &registered,
                parsed,
                &mut link,
                &avatar_config,
                &mut cache,
                &mut trackers,
                &mut ingest_seq,
                &mut writer,
            )
            .unwrap()
        );
        assert_eq!(ingest_seq, 0);
        assert!(calls.borrow().is_empty());
        assert!(writer.is_empty());
    }

    #[test]
    fn loads_multiple_connections_and_rooms_from_database() {
        use ccb_proto::room::{AdapterConnectionConfig, AdapterRoomConfig};
        let path = std::env::temp_dir().join(format!(
            "ccb-onebot-multi-{}-{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let connections = vec![
            AdapterConnectionConfig {
                id: "qq-main".into(),
                adapter_id: "qq".into(),
                settings: json!({"account": "qq", "url": "ws://127.0.0.1:53001/"}),
            },
            AdapterConnectionConfig {
                id: "qq-two".into(),
                adapter_id: "qq".into(),
                settings: json!({
                    "account": "qq2",
                    "url": "ws://127.0.0.1:53021/",
                    "token": "placeholder",
                    "file_relay_base": "http://127.0.0.1:3132/"
                }),
            },
        ];
        let rooms = vec![
            AdapterRoomConfig {
                room_id: "qq:group/1".into(),
                adapter_id: "qq".into(),
                connection_id: "qq-main".into(),
                settings: json!({}),
            },
            AdapterRoomConfig {
                room_id: "qq2:private/2".into(),
                adapter_id: "qq".into(),
                connection_id: "qq-two".into(),
                settings: json!({}),
            },
        ];
        {
            let mut store = ccb_store::SqliteStore::open(&path).unwrap();
            store.replace_adapter_config(&connections, &rooms).unwrap();
        }
        let loaded =
            load_db_connections(path.to_str().unwrap(), "qq", Some("default".into())).unwrap();
        assert_eq!(loaded.len(), 2);
        let main = loaded.iter().find(|c| c.id == "qq-main").unwrap();
        assert_eq!(main.account, "qq");
        assert_eq!(main.rooms, ["qq:group/1"]);
        assert_eq!(main.token.as_deref(), Some("default"));
        assert!(main.file_relay_base.is_none());
        let two = loaded.iter().find(|c| c.id == "qq-two").unwrap();
        assert_eq!(two.account, "qq2");
        assert_eq!(two.rooms, ["qq2:private/2"]);
        assert_eq!(two.token.as_deref(), Some("placeholder"));
        assert_eq!(
            two.file_relay_base.as_deref(),
            Some("http://127.0.0.1:3132")
        );
        assert!(
            validate_connections(&[
                loaded[0].clone(),
                ConnectionConfig {
                    rooms: vec!["qq:group/1".into()],
                    ..loaded[1].clone()
                }
            ])
            .is_err()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn parse_policy_management_command() {
        match CliCommand::parse([
            "--state-db",
            "state/onebot.sqlite3",
            "--set-policy",
            "qq:group/123=mention_all_only",
        ])
        .unwrap()
        {
            CliCommand::SetPolicy {
                state_db,
                room_id,
                policy,
            } => {
                assert_eq!(state_db, "state/onebot.sqlite3");
                assert_eq!(room_id, "qq:group/123");
                assert_eq!(policy, DeliveryPolicy::MentionAllOnly);
            }
            other => panic!("expected set policy, got {other:?}"),
        }
        assert!(
            CliCommand::parse([
                "--state-db",
                "state/onebot.sqlite3",
                "--set-policy",
                "bad-room=mention_all_only",
            ])
            .is_err()
        );
        assert!(CliCommand::parse(["--set-policy", "qq:group/1=all"]).is_err());
    }
}
