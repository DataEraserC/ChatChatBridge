//! Discord 适配器：Webhook 出站呈现，Bot Token 走 Gateway 入站。
//!
//! 网关投递的 `DeliverRequest` 只带逻辑来源与资料快照，本适配器负责把它映射为
//! Discord Webhook 的 `username` / `avatar_url` / `content`，core 不需要平台分支。
//! 房间与连接配置来自网关写入的 SQLite 表（`adapter_connections` / `adapter_rooms`），
//! 或本地参数/环境变量（独立运行与测试用）。

mod gateway;
mod r2;

use base64::Engine as _;
use ccb_card_render::{CardRenderMode, CardRenderOptions, render_mode_from_settings};
use ccb_media::MediaCache;
use ccb_proto::adapter_wire::{
    ADAPTER_WIRE_VERSION, AdapterRegistration, AdapterReloadOutcome, AdapterToHost, HostToAdapter,
    RecallOutcome, WireResult,
};
use ccb_proto::content::MessagePartRef;
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{AdapterId, RoomId};
use ccb_proto::message::{DeliveryPart, MessageRemovalKind};
use ccb_proto::port::{DeliverOutcome, DeliverRequest, InboundEnvelope, PortError};
use ccb_proto::profile::{AvatarData, AvatarInput, AvatarRepresentation, AvatarSet, SenderProfile};
use ccb_proto::room::Room;
use gateway::GatewayEvent;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

const WEBHOOK_URL_ENV: &str = "CCB_DISCORD_WEBHOOK_URL";
const BOT_TOKEN_ENV: &str = "CCB_DISCORD_BOT_TOKEN";
const R2_ENDPOINT_ENV: &str = "CCB_DISCORD_R2_ENDPOINT";
const R2_BUCKET_ENV: &str = "CCB_DISCORD_R2_BUCKET";
const R2_PUBLIC_BASE_URL_ENV: &str = "CCB_DISCORD_R2_PUBLIC_BASE_URL";
const R2_ACCESS_KEY_ID_ENV: &str = "CCB_DISCORD_R2_ACCESS_KEY_ID";
const R2_SECRET_ACCESS_KEY_ENV: &str = "CCB_DISCORD_R2_SECRET_ACCESS_KEY";
const CONTENT_LIMIT: usize = 2000;
const MAX_IMAGES: usize = 10;
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGE_TOTAL_BYTES: usize = 24 * 1024 * 1024;
const USERNAME_LIMIT: usize = 80;
const MAX_RESPONSE_BYTES: u64 = 64 * 1024;
const MAX_AVATAR_BYTES: u64 = 512 * 1024;
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const DISCORD_API: &str = "https://discord.com/api/v10";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AvatarSource {
    PublicUrl,
    Blob,
}

impl AvatarSource {
    fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "public_url" | "public-url" | "url" => Ok(Self::PublicUrl),
            "blob" | "bytes" | "snapshot" => Ok(Self::Blob),
            other => Err(format!(
                "invalid avatar preference {other:?}; expected public_url or blob"
            )),
        }
    }
}

fn default_avatar_preference() -> Vec<AvatarSource> {
    vec![AvatarSource::PublicUrl, AvatarSource::Blob]
}

fn parse_avatar_preference(value: &str) -> Result<Vec<AvatarSource>, String> {
    let mut preference = Vec::new();
    for item in value.split(',') {
        let item = item.trim();
        if item.is_empty() {
            return Err("avatar preference must not contain empty entries".into());
        }
        let source = AvatarSource::parse(item)?;
        if !preference.contains(&source) {
            preference.push(source);
        }
    }
    if preference.is_empty() {
        return Err("avatar preference must not be empty".into());
    }
    Ok(preference)
}

fn avatar_preference_from_settings(settings: &Value) -> Result<Option<Vec<AvatarSource>>, String> {
    match settings.get("avatar_preference") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => parse_avatar_preference(value).map(Some),
        Some(Value::Array(items)) => {
            let mut parts = Vec::new();
            for item in items {
                let value = item.as_str().ok_or_else(|| {
                    "settings.avatar_preference entries must be strings".to_string()
                })?;
                parts.push(value.trim());
            }
            parse_avatar_preference(&parts.join(",")).map(Some)
        }
        Some(_) => Err(
            "settings.avatar_preference must be a comma-separated string or array of tags".into(),
        ),
    }
}

#[derive(Debug, Clone)]
struct Config {
    adapter_id: String,
    rooms: Vec<String>,
    webhooks: BTreeMap<String, String>,
    card_render_modes: BTreeMap<String, CardRenderMode>,
    avatar_url_template: Option<String>,
    avatar_preference: Vec<AvatarSource>,
    r2: Option<r2::R2Config>,
    timeout: Duration,
    bot_token: Option<String>,
}

impl Config {
    fn parse(
        args: impl IntoIterator<Item = String>,
        webhook_url: impl FnOnce() -> Option<String>,
    ) -> Result<Self, String> {
        let mut adapter_id = std::env::var("CCB_ADAPTER_ID")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "discord".to_string());
        let mut rooms: Option<Vec<String>> = None;
        let mut avatar_url_template = None;
        let mut avatar_preference = default_avatar_preference();
        let mut timeout_ms = DEFAULT_TIMEOUT_MS;
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let mut next = || args.next().ok_or_else(|| format!("{arg} requires a value"));
            match arg.as_str() {
                "--adapter-id" => adapter_id = next()?,
                "--rooms" => {
                    let list: Vec<String> = next()?
                        .split(',')
                        .map(str::trim)
                        .filter(|room| !room.is_empty())
                        .map(str::to_string)
                        .collect();
                    if list.is_empty() {
                        return Err("--rooms requires at least one room id".into());
                    }
                    rooms = Some(list);
                }
                "--avatar-url-template" => {
                    let template = next()?;
                    if template.trim().is_empty() {
                        return Err("--avatar-url-template requires a non-empty value".into());
                    }
                    avatar_url_template = Some(template);
                }
                "--avatar-preference" => {
                    avatar_preference = parse_avatar_preference(&next()?)?;
                }
                "--timeout-ms" => {
                    let value = next()?;
                    timeout_ms = value
                        .parse::<u64>()
                        .map_err(|error| format!("invalid --timeout-ms {value:?}: {error}"))?;
                    if timeout_ms == 0 {
                        return Err("--timeout-ms must be greater than zero".into());
                    }
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        let rooms = rooms.ok_or_else(|| "missing --rooms".to_string())?;
        let webhook_url = webhook_url()
            .map(|url| url.trim().to_string())
            .filter(|url| !url.is_empty())
            .ok_or_else(|| format!("{WEBHOOK_URL_ENV} is required"))?;
        validate_webhook_url(&webhook_url, WEBHOOK_URL_ENV)?;
        let webhooks = rooms
            .iter()
            .map(|room| (room.clone(), webhook_url.clone()))
            .collect();
        let card_render_modes = rooms
            .iter()
            .map(|room| (room.clone(), CardRenderMode::Text))
            .collect();
        let bot_token = env_text(BOT_TOKEN_ENV);
        let r2 = r2::resolve_r2(
            env_text(R2_ENDPOINT_ENV),
            env_text(R2_BUCKET_ENV),
            env_text(R2_PUBLIC_BASE_URL_ENV),
            env_text(R2_ACCESS_KEY_ID_ENV),
            env_text(R2_SECRET_ACCESS_KEY_ENV),
        )?;
        Ok(Self {
            adapter_id,
            rooms,
            webhooks,
            card_render_modes,
            avatar_url_template,
            avatar_preference,
            r2,
            timeout: Duration::from_millis(timeout_ms),
            bot_token,
        })
    }

    /// 从网关维护的适配器配置表加载：一个 bot 连接 + 多个频道房间（每房间 Webhook）。
    fn from_db(adapter_id: &str, db_path: &str) -> Result<Self, String> {
        let (connections, adapter_rooms) = ccb_store::load_adapter_config(db_path, adapter_id)
            .map_err(|error| format!("load adapter config: {error}"))?;
        if connections.len() != 1 {
            return Err(format!(
                "discord adapter {adapter_id} requires exactly one adapter connection, found {}",
                connections.len()
            ));
        }
        let connection = &connections[0];
        let text_field = |key: &str| {
            connection
                .settings
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let bot_token = text_field("bot_token");
        let avatar_url_template = text_field("avatar_url_template");
        let avatar_preference = avatar_preference_from_settings(&connection.settings)?
            .unwrap_or_else(default_avatar_preference);
        let r2 = r2::resolve_r2(
            r2::settings_text(&connection.settings, "r2_endpoint")
                .or_else(|| env_text(R2_ENDPOINT_ENV)),
            r2::settings_text(&connection.settings, "r2_bucket")
                .or_else(|| env_text(R2_BUCKET_ENV)),
            r2::settings_text(&connection.settings, "r2_public_base_url")
                .or_else(|| env_text(R2_PUBLIC_BASE_URL_ENV)),
            r2::settings_text(&connection.settings, "r2_access_key_id")
                .or_else(|| env_text(R2_ACCESS_KEY_ID_ENV)),
            r2::settings_text(&connection.settings, "r2_secret_access_key")
                .or_else(|| env_text(R2_SECRET_ACCESS_KEY_ENV)),
        )?;
        let timeout_ms = connection
            .settings
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TIMEOUT_MS);
        if timeout_ms == 0 {
            return Err("connection settings.timeout_ms must be greater than zero".into());
        }
        let mut rooms = Vec::new();
        let mut webhooks = BTreeMap::new();
        let mut card_render_modes = BTreeMap::new();
        for room in &adapter_rooms {
            if room.connection_id != connection.id {
                return Err(format!(
                    "room {} is bound to connection {}, expected {}",
                    room.room_id, room.connection_id, connection.id
                ));
            }
            let webhook_url = room
                .settings
                .get("webhook_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("room {} settings.webhook_url is required", room.room_id))?
                .to_string();
            validate_webhook_url(&webhook_url, "room settings.webhook_url")?;
            let card_mode = render_mode_from_settings(&room.settings)
                .map_err(|error| format!("room {} settings.card invalid: {error}", room.room_id))?;
            rooms.push(room.room_id.clone());
            webhooks.insert(room.room_id.clone(), webhook_url);
            card_render_modes.insert(room.room_id.clone(), card_mode);
        }
        if rooms.is_empty() {
            return Err(format!(
                "discord adapter {adapter_id} has no rooms in adapter_rooms"
            ));
        }
        Ok(Self {
            adapter_id: adapter_id.to_string(),
            rooms,
            webhooks,
            card_render_modes,
            avatar_url_template,
            avatar_preference,
            r2,
            timeout: Duration::from_millis(timeout_ms),
            bot_token,
        })
    }
}

fn env_text(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn validate_webhook_url(url: &str, field: &str) -> Result<(), String> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(format!("{field} must be an http or https URL"));
    }
    Ok(())
}

fn send(out: &mut impl Write, message: &AdapterToHost) -> Result<(), String> {
    let line = serde_json::to_string(message)
        .map_err(|error| format!("encode adapter message: {error}"))?;
    writeln!(out, "{line}").map_err(|error| format!("write adapter message: {error}"))?;
    out.flush()
        .map_err(|error| format!("flush adapter message: {error}"))
}

fn main() {
    if let Err(error) = run() {
        eprintln!("ccb-adapter-discord: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let config_db = std::env::var("CCB_ADAPTER_CONFIG_DB")
        .ok()
        .filter(|path| !path.trim().is_empty())
        .map(|db_path| {
            let adapter_id = std::env::var("CCB_ADAPTER_ID")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "discord".to_string());
            (db_path, adapter_id)
        });
    let mut config = if let Some((db_path, adapter_id)) = &config_db {
        Config::from_db(adapter_id, db_path)?
    } else {
        Config::parse(std::env::args().skip(1), || {
            std::env::var(WEBHOOK_URL_ENV).ok()
        })?
    };
    let adapter_id = AdapterId::new(config.adapter_id.clone());
    let rooms = config
        .rooms
        .iter()
        .map(|room| Room::new(RoomId::new(room.clone()), adapter_id.clone()))
        .collect::<Vec<_>>();
    let media_cache = MediaCache::from_env();
    let mut agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(config.timeout))
            .http_status_as_error(false)
            .build(),
    );

    let stdout = io::stdout();
    let mut writer = BufWriter::new(stdout.lock());
    send(
        &mut writer,
        &AdapterToHost::Register {
            version: ADAPTER_WIRE_VERSION,
            adapter_id,
            rooms,
            senders: Vec::new(),
            room_profiles: Vec::new(),
            features: vec!["ephemeral_reply".into(), "recall".into()],
        },
    )?;

    let (host_tx, host_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("ccb-discord-stdin".into())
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

    let (gateway_tx, gateway_rx) = mpsc::channel();
    let mut gateway_thread = config
        .bot_token
        .clone()
        .map(|token| gateway::spawn(token, gateway_tx.clone()));
    let mut inbound = config
        .bot_token
        .clone()
        .map(|token| Inbound::new(agent.clone(), token, config.rooms.iter().cloned().collect()));
    if let Some(inbound) = inbound.as_ref() {
        for room in &config.rooms {
            if let Some((name, avatar)) = inbound.room_profile(room) {
                send(
                    &mut writer,
                    &AdapterToHost::UpdateRoom {
                        room_id: RoomId::new(room.clone()),
                        name,
                        avatar,
                    },
                )?;
            }
        }
    }

    let mut ingest_seq = 0u64;
    let mut avatar_request_id = 0u64;
    let mut uploader = r2::AvatarUploader::default();
    let mut sticky_attributions: HashMap<String, String> = HashMap::new();
    loop {
        match host_rx.try_recv() {
            Ok(Ok(message)) => match message {
                HostToAdapter::Deliver {
                    request_id,
                    request,
                } => {
                    let timeout = config.timeout;
                    let mut fetch_avatar = |hash: &str| {
                        avatar_request_id += 1;
                        request_avatar(hash, avatar_request_id, &mut writer, &host_rx, timeout)
                    };
                    let result = match deliver(
                        &agent,
                        &config,
                        &mut uploader,
                        &media_cache,
                        &mut sticky_attributions,
                        request,
                        &mut fetch_avatar,
                    ) {
                        Ok(outcome) => WireResult::Ok { value: outcome },
                        Err(error) => WireResult::Err { error },
                    };
                    send(
                        &mut writer,
                        &AdapterToHost::DeliverResult { request_id, result },
                    )?;
                }
                HostToAdapter::EphemeralReply {
                    request_id,
                    request,
                } => {
                    let result = match deliver_ephemeral(&agent, &config, &request) {
                        Ok(outcome) => WireResult::Ok { value: outcome },
                        Err(error) => WireResult::Err { error },
                    };
                    send(
                        &mut writer,
                        &AdapterToHost::EphemeralReplyResult { request_id, result },
                    )?;
                }
                HostToAdapter::RecallMessage {
                    request_id,
                    room_id,
                    native_message_id,
                } => {
                    let result = match recall_message(&agent, &config, &room_id, &native_message_id)
                    {
                        Ok(()) => WireResult::Ok {
                            value: RecallOutcome::Recalled,
                        },
                        Err(error) => WireResult::Err { error },
                    };
                    send(
                        &mut writer,
                        &AdapterToHost::RecallMessageResult { request_id, result },
                    )?;
                }
                HostToAdapter::IngestResult { .. } | HostToAdapter::AvatarBlob { .. } => {}
                HostToAdapter::ReloadConfig { request_id } => {
                    let result = (|| -> Result<AdapterReloadOutcome, String> {
                        let next = if let Some((db_path, db_adapter_id)) = &config_db {
                            Config::from_db(db_adapter_id, db_path)?
                        } else {
                            config.clone()
                        };
                        let next_agent = ureq::Agent::new_with_config(
                            ureq::Agent::config_builder()
                                .timeout_global(Some(next.timeout))
                                .http_status_as_error(false)
                                .build(),
                        );
                        let token_changed = next.bot_token != config.bot_token;
                        if token_changed {
                            if let Some((thread, stop)) = gateway_thread.take() {
                                let _ = stop.send(true);
                                let _ = thread.join();
                            }
                            gateway_thread = next
                                .bot_token
                                .clone()
                                .map(|token| gateway::spawn(token, gateway_tx.clone()));
                            inbound = next.bot_token.clone().map(|token| {
                                Inbound::new(
                                    next_agent.clone(),
                                    token,
                                    next.rooms.iter().cloned().collect(),
                                )
                            });
                        } else if let Some(state) = inbound.as_mut() {
                            state.rooms = next.rooms.iter().cloned().collect();
                            state.agent = next_agent.clone();
                        }
                        if next.r2 != config.r2 {
                            uploader.clear();
                        }
                        config = next;
                        agent = next_agent;
                        if let Some(state) = inbound.as_ref() {
                            for room in &config.rooms {
                                if let Some((name, avatar)) = state.room_profile(room) {
                                    send(
                                        &mut writer,
                                        &AdapterToHost::UpdateRoom {
                                            room_id: RoomId::new(room.clone()),
                                            name,
                                            avatar,
                                        },
                                    )?;
                                }
                            }
                        }
                        let adapter_id = AdapterId::new(config.adapter_id.clone());
                        let rooms = config
                            .rooms
                            .iter()
                            .map(|room| Room::new(RoomId::new(room.clone()), adapter_id.clone()))
                            .collect();
                        Ok(AdapterReloadOutcome {
                            registration: AdapterRegistration {
                                rooms,
                                senders: Vec::new(),
                                room_profiles: Vec::new(),
                            },
                            restart_required: false,
                        })
                    })();
                    let result = match result {
                        Ok(outcome) => WireResult::Ok { value: outcome },
                        Err(message) => WireResult::Err {
                            error: PortError {
                                code: ErrorCode::InvalidArgument,
                                message,
                                retryable: false,
                            },
                        },
                    };
                    send(&mut writer, &AdapterToHost::Reloaded { request_id, result })?;
                }
                HostToAdapter::Shutdown => break,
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
        loop {
            match gateway_rx.try_recv() {
                Ok(GatewayEvent::Message(data)) => {
                    if let Some(envelope) = inbound.as_mut().and_then(|state| state.message(&data))
                    {
                        ingest_seq += 1;
                        send(
                            &mut writer,
                            &AdapterToHost::Ingest {
                                request_id: ingest_seq,
                                envelope,
                            },
                        )?;
                    }
                }
                Ok(GatewayEvent::MessageDelete(data)) => {
                    if let Some((room_id, native_message_id)) = inbound
                        .as_ref()
                        .and_then(|state| state.removed_message(&data))
                    {
                        send(
                            &mut writer,
                            &AdapterToHost::MessageRemoved {
                                room_id,
                                native_message_id,
                                kind: MessageRemovalKind::Deleted,
                            },
                        )?;
                    }
                }
                Ok(GatewayEvent::MessageDeleteBulk(data)) => {
                    if let Some(state) = inbound.as_ref() {
                        for (room_id, native_message_id) in state.removed_messages_bulk(&data) {
                            send(
                                &mut writer,
                                &AdapterToHost::MessageRemoved {
                                    room_id,
                                    native_message_id,
                                    kind: MessageRemovalKind::Deleted,
                                },
                            )?;
                        }
                    }
                }
                Ok(GatewayEvent::Log(message)) => {
                    send(&mut writer, &AdapterToHost::Log { message })?;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(gateway_tx);
    if let Some((thread, stop)) = gateway_thread {
        let _ = stop.send(true);
        let _ = thread.join();
    }
    Ok(())
}

/// 入站消息处理：Bot Token 的 REST 查询（频道资料、发送者头像）与过滤规则。
struct Inbound {
    agent: ureq::Agent,
    token: String,
    rooms: BTreeSet<String>,
    avatars: HashMap<String, Option<AvatarData>>,
}

impl Inbound {
    fn new(agent: ureq::Agent, token: String, rooms: BTreeSet<String>) -> Self {
        Self {
            agent,
            token,
            rooms,
            avatars: HashMap::new(),
        }
    }

    fn api_get(&self, path: &str) -> Result<Value, String> {
        let url = format!("{DISCORD_API}{path}");
        let mut response = self
            .agent
            .get(&url)
            .header("Authorization", &format!("Bot {}", self.token))
            .header("User-Agent", "DiscordBot (ccb, 0.1)")
            .call()
            .map_err(|error| format!("discord API {path}: {error}"))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(format!("discord API {path} HTTP {status}"));
        }
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE_BYTES)
            .read_to_string()
            .map_err(|error| format!("discord API {path} body: {error}"))?;
        serde_json::from_str(&body).map_err(|error| format!("discord API {path} JSON: {error}"))
    }

    fn fetch_avatar(&self, url: &str) -> Option<AvatarData> {
        let mut response = self
            .agent
            .get(url)
            .header("User-Agent", "DiscordBot (ccb, 0.1)")
            .call()
            .ok()?;
        if !(200..300).contains(&response.status().as_u16()) {
            return None;
        }
        let media_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("image/png")
            .to_string();
        let bytes = response
            .body_mut()
            .with_config()
            .limit(MAX_AVATAR_BYTES)
            .read_to_vec()
            .ok()?;
        if bytes.is_empty() {
            return None;
        }
        Some(AvatarData {
            media_type,
            data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        })
    }

    fn room_profile(&self, room: &str) -> Option<(Option<String>, Option<AvatarSet<AvatarInput>>)> {
        let channel_id = room.strip_prefix("discord:channel/")?;
        let channel = self.api_get(&format!("/channels/{channel_id}")).ok()?;
        let name = channel
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string);
        let avatar = channel
            .get("guild_id")
            .and_then(Value::as_str)
            .and_then(|guild_id| self.api_get(&format!("/guilds/{guild_id}")).ok())
            .and_then(|guild| {
                let icon = guild.get("icon").and_then(Value::as_str)?;
                let guild_id = guild.get("id").and_then(Value::as_str)?;
                self.fetch_avatar(&format!(
                    "https://cdn.discordapp.com/icons/{guild_id}/{icon}.png?size=64"
                ))
                .map(|avatar| AvatarSet::new(vec![AvatarInput::blob(avatar)]))
            });
        Some((name, avatar))
    }

    fn sender_avatar(&mut self, author_id: &str, avatar_hash: Option<&str>) -> Option<AvatarData> {
        let key = format!("{author_id}:{}", avatar_hash.unwrap_or("-"));
        if let Some(cached) = self.avatars.get(&key) {
            return cached.clone();
        }
        let url = match avatar_hash {
            Some(hash) => {
                format!("https://cdn.discordapp.com/avatars/{author_id}/{hash}.png?size=64")
            }
            None => {
                let index = author_id
                    .parse::<u64>()
                    .map(|id| (id >> 22) % 6)
                    .unwrap_or(0);
                format!("https://cdn.discordapp.com/embed/avatars/{index}.png")
            }
        };
        let avatar = self.fetch_avatar(&url);
        self.avatars.insert(key, avatar.clone());
        avatar
    }

    fn removed_message(&self, data: &Value) -> Option<(RoomId, String)> {
        let channel_id = data.get("channel_id")?.as_str()?;
        let native_message_id = data.get("id")?.as_str()?.trim();
        if native_message_id.is_empty() {
            return None;
        }
        let room_id = format!("discord:channel/{channel_id}");
        self.rooms
            .contains(&room_id)
            .then(|| (RoomId::new(room_id), native_message_id.to_string()))
    }

    fn removed_messages_bulk(&self, data: &Value) -> Vec<(RoomId, String)> {
        let Some(channel_id) = data.get("channel_id").and_then(Value::as_str) else {
            return Vec::new();
        };
        let room_id = format!("discord:channel/{channel_id}");
        if !self.rooms.contains(&room_id) {
            return Vec::new();
        }
        let Some(ids) = data.get("ids").and_then(Value::as_array) else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|id| id.as_str().map(str::trim))
            .filter(|id| !id.is_empty())
            .map(|id| (RoomId::new(room_id.clone()), id.to_string()))
            .collect()
    }

    fn message(&mut self, data: &Value) -> Option<InboundEnvelope> {
        if data.get("webhook_id").and_then(Value::as_str).is_some() {
            return None;
        }
        let author = data.get("author")?;
        if author.get("bot").and_then(Value::as_bool).unwrap_or(false) {
            return None;
        }
        let channel_id = data.get("channel_id")?.as_str()?;
        let room_id = format!("discord:channel/{channel_id}");
        if !self.rooms.contains(&room_id) {
            return None;
        }
        let author_id = author.get("id")?.as_str()?;
        let message_id = data.get("id")?.as_str()?;
        let mut segments: Vec<Value> = Vec::new();
        push_discord_message_segments(data, &mut segments);
        if let Some(snapshots) = data.get("message_snapshots").and_then(Value::as_array) {
            let mut messages: Vec<Value> = Vec::new();
            for snapshot in snapshots {
                let snapshot_message = snapshot.get("message").unwrap_or(snapshot);
                let mut snapshot_segments: Vec<Value> = Vec::new();
                push_discord_message_segments(snapshot_message, &mut snapshot_segments);
                if snapshot_segments.is_empty() {
                    continue;
                }
                let mut forwarded = serde_json::Map::new();
                if let Some(name) = snapshot_message
                    .pointer("/author/global_name")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        snapshot_message
                            .pointer("/author/username")
                            .and_then(Value::as_str)
                    })
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                {
                    forwarded.insert("sender_name".into(), json!(name));
                }
                if let Some(id) = snapshot_message
                    .pointer("/author/id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                {
                    forwarded.insert("sender_id".into(), json!(id));
                }
                forwarded.insert(
                    "content".into(),
                    ccb_proto::content::segments_content(snapshot_segments),
                );
                messages.push(Value::Object(forwarded));
            }
            if !messages.is_empty() {
                segments.push(json!({"type": "forward", "messages": messages}));
            }
        }
        if segments.is_empty() {
            return None;
        }
        let content = ccb_proto::content::segments_content(segments);
        let display_name = author
            .get("global_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| author.get("username").and_then(Value::as_str))
            .map(str::to_string);
        let avatar = self
            .sender_avatar(author_id, author.get("avatar").and_then(Value::as_str))
            .map(|avatar| AvatarSet::new(vec![AvatarInput::blob(avatar)]));
        Some(InboundEnvelope {
            room_id: RoomId::new(room_id),
            sender_id: ccb_proto::ids::SenderId::new(author_id),
            native_message_id: message_id.to_string(),
            content,
            reply_to_native_ids: if data
                .pointer("/message_reference/type")
                .and_then(Value::as_u64)
                == Some(1)
            {
                // type=1 (FORWARD) 指向原频道被转发的消息，不是本房间的回复目标。
                Vec::new()
            } else {
                data.pointer("/message_reference/message_id")
                    .and_then(Value::as_str)
                    .map(|id| vec![id.to_string()])
                    .unwrap_or_default()
            },
            origin_bridge_id: None,
            sender_profile: Some(SenderProfile {
                nickname: display_name,
                card: None,
                avatar,
            }),
        })
    }
}

fn push_discord_message_segments(data: &Value, segments: &mut Vec<Value>) {
    let content = data
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if !content.is_empty() {
        segments.push(json!({"type": "text", "text": content}));
    }
    let Some(attachments) = data.get("attachments").and_then(Value::as_array) else {
        return;
    };
    for attachment in attachments {
        let Some(url) = attachment
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| ccb_proto::content::validate_media_url(url).is_ok())
        else {
            continue;
        };
        let content_type = attachment
            .get("content_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let filename = attachment
            .get("filename")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let is_image = content_type.starts_with("image/")
            || (content_type.is_empty() && filename.is_some_and(is_image_filename));
        let mut segment = if is_image {
            json!({"type": "image", "url": url})
        } else {
            json!({"type": "file", "url": url})
        };
        if let Some(name) = filename {
            segment["name"] = json!(name);
        }
        if !content_type.is_empty() {
            segment["mime"] = json!(content_type);
        }
        if is_image {
            for field in ["width", "height"] {
                if let Some(value) = attachment.get(field).and_then(Value::as_u64) {
                    segment[field] = json!(value);
                }
            }
        }
        if let Some(value) = attachment.get("size").and_then(Value::as_u64) {
            segment["size"] = json!(value);
        }
        segments.push(segment);
    }
}

/// 测试用：不下载附件；图片按 URL 兜底进 embeds，文件按文本链接兜底。
#[cfg(test)]
fn webhook_payloads(
    request: &DeliverRequest,
    avatar_url_template: Option<&str>,
) -> Result<(Value, Value), String> {
    let rendered = render_content(&request.content)?;
    let url = templated_avatar_url(avatar_url_template, request);
    let mut embed_urls = Vec::new();
    let mut notes = Vec::new();
    for item in &rendered.media {
        match item {
            MediaSegment::Image(image) => embed_urls.push(image.url.clone()),
            MediaSegment::File(file) => notes.push(file_fallback_note(file)),
            MediaSegment::LocalImage { .. } => {}
        }
    }
    let body_text = body_text_with_notes(&rendered, &notes);
    Ok((
        attribution_payload(request, url.as_deref()),
        body_payload(request, url.as_deref(), &body_text, &embed_urls, &[]),
    ))
}

#[cfg(test)]
fn attribution_payload(request: &DeliverRequest, avatar_url: Option<&str>) -> Value {
    attribution_payload_with_text(
        request,
        avatar_url,
        &ccb_proto::port::attribution_text(request),
    )
}

fn attribution_payload_with_text(
    request: &DeliverRequest,
    avatar_url: Option<&str>,
    text: &str,
) -> Value {
    let name = sanitize_username(
        request.sender_name.as_deref().unwrap_or_default(),
        &request.speaker,
    );
    let mut payload = json!({
        "username": name,
        // 归属独立成一条消息；Discord 保持 spoiler 遮罩。
        "content": spoiler(text),
    });
    if let Some(url) = avatar_url.map(str::trim).filter(|url| !url.is_empty()) {
        payload["avatar_url"] = json!(url);
    }
    payload
}

fn body_payload(
    request: &DeliverRequest,
    avatar_url: Option<&str>,
    body_text: &str,
    embed_urls: &[String],
    attachments: &[DownloadedAttachment],
) -> Value {
    let name = sanitize_username(
        request.sender_name.as_deref().unwrap_or_default(),
        &request.speaker,
    );
    let body = truncate_chars(body_text.trim_end(), CONTENT_LIMIT);
    let mut payload = json!({"username": name});
    if !body.is_empty() {
        payload["content"] = json!(body);
    }
    if let Some(url) = avatar_url.map(str::trim).filter(|url| !url.is_empty()) {
        payload["avatar_url"] = json!(url);
    }
    if !attachments.is_empty() {
        payload["attachments"] = json!(
            attachments
                .iter()
                .enumerate()
                .map(|(id, file)| json!({"id": id, "filename": file.filename}))
                .collect::<Vec<_>>()
        );
    }
    // 自己下载失败的图片保留为 embed URL 兜底，由 Discord 尝试抓取。
    if !embed_urls.is_empty() {
        payload["embeds"] = json!(
            embed_urls
                .iter()
                .map(|url| json!({"image": {"url": url}}))
                .collect::<Vec<_>>()
        );
    }
    payload
}

fn body_text_with_notes(rendered: &RenderedContent, notes: &[String]) -> String {
    let mut text = rendered.text.clone();
    if !notes.is_empty() {
        let trimmed_len = text.trim_end().len();
        text.truncate(trimmed_len);
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&notes.join("\n"));
    }
    text
}

fn file_fallback_note(file: &ccb_proto::content::FileSegment) -> String {
    let name = file.display_name();
    match file.url.as_deref() {
        Some(url) => format!("[文件: {name}]({url})"),
        None => format!("[文件不可用: {name}]"),
    }
}

fn file_fallback_note_with_reason(file: &ccb_proto::content::FileSegment, reason: &str) -> String {
    let name = file.display_name();
    match file.url.as_deref() {
        Some(url) => format!("[文件: {name}]({url})"),
        None => format!("[文件不可用: {name}（{reason}）]"),
    }
}

#[derive(Debug, Clone)]
enum MediaSegment {
    Image(ccb_proto::content::ImageSegment),
    File(ccb_proto::content::FileSegment),
    LocalImage { bytes: Vec<u8> },
}

struct RenderedContent {
    text: String,
    card_fallback_text: String,
    media: Vec<MediaSegment>,
}

/// 测试用：默认文本模式渲染。
#[cfg(test)]
fn render_content(content: &Value) -> Result<RenderedContent, String> {
    render_content_with_card_mode(content, CardRenderMode::Text, &CardRenderOptions::default())
}

fn render_content_with_card_mode(
    content: &Value,
    card_mode: CardRenderMode,
    card_options: &CardRenderOptions,
) -> Result<RenderedContent, String> {
    use ccb_proto::content::ContentSegment;
    let parsed = ccb_proto::content::parse_content(content)?;
    let mut text = String::new();
    let mut media = Vec::new();
    let mut card_fallback_text = String::new();
    for segment in parsed.segments {
        match segment {
            ContentSegment::Text { text: part } => text.push_str(&part),
            ContentSegment::At { target, all } => {
                if all {
                    text.push_str("@everyone");
                } else {
                    text.push('@');
                    text.push_str(&target);
                }
            }
            ContentSegment::Quote {
                message_id,
                sender,
                text: preview,
            } => append_quote_block(
                &mut text,
                &message_id,
                sender.as_deref(),
                preview.as_deref(),
            ),
            ContentSegment::Image(image) => {
                if media.len() < MAX_IMAGES {
                    media.push(MediaSegment::Image(image));
                }
            }
            ContentSegment::File(file) => {
                if media.len() < MAX_IMAGES {
                    media.push(MediaSegment::File(file));
                }
            }
            ContentSegment::Card(card) => {
                let fallback = card.plain_text();
                if !card_fallback_text.is_empty() {
                    card_fallback_text.push('\n');
                }
                card_fallback_text.push_str(&fallback);
                let mut rendered = false;
                if card_mode == CardRenderMode::Image && media.len() < MAX_IMAGES {
                    match ccb_card_render::render_png(&card, card_options) {
                        Ok(bytes) => {
                            media.push(MediaSegment::LocalImage { bytes });
                            rendered = true;
                        }
                        Err(error) => {
                            eprintln!(
                                "ccb-adapter-discord: card image render failed, falling back to text: {error}"
                            );
                        }
                    }
                }
                if !rendered {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&fallback);
                }
            }
            ContentSegment::Forward(forward) => {
                append_forward(&forward, 0, &mut text, &mut media, card_mode, card_options)
            }
            other => text.push_str(&other.placeholder_text()),
        }
    }
    Ok(RenderedContent {
        text,
        card_fallback_text,
        media,
    })
}

fn append_forward(
    forward: &ccb_proto::content::Forward,
    depth: usize,
    text: &mut String,
    media: &mut Vec<MediaSegment>,
    card_mode: CardRenderMode,
    card_options: &CardRenderOptions,
) {
    let indent = "  ".repeat(depth);
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&indent);
    text.push_str("[合并转发]");
    for (index, message) in forward.messages.iter().enumerate() {
        text.push('\n');
        text.push_str(&indent);
        text.push_str(&format!("{}. ", index + 1));
        if let Some(name) = message
            .sender_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            text.push_str(name);
            text.push_str(": ");
        }
        append_forward_segments(
            &message.content.segments,
            depth + 1,
            text,
            media,
            card_mode,
            card_options,
        );
    }
}

fn append_forward_segments(
    segments: &[ccb_proto::content::ContentSegment],
    depth: usize,
    text: &mut String,
    media: &mut Vec<MediaSegment>,
    card_mode: CardRenderMode,
    card_options: &CardRenderOptions,
) {
    use ccb_proto::content::ContentSegment;
    for segment in segments {
        match segment {
            ContentSegment::Text { text: part } => text.push_str(part),
            ContentSegment::At { target, all } => {
                if *all {
                    text.push_str("@everyone");
                } else {
                    text.push('@');
                    text.push_str(target);
                }
            }
            ContentSegment::Quote {
                message_id,
                sender,
                text: preview,
            } => {
                let summary = match (
                    sender.as_deref().map(str::trim).filter(|v| !v.is_empty()),
                    preview.as_deref().map(str::trim).filter(|v| !v.is_empty()),
                ) {
                    (Some(sender), Some(preview)) => format!("{sender}: {preview}"),
                    (Some(sender), None) => format!("{sender}: [引用消息 {message_id}]"),
                    (None, Some(preview)) => preview.to_string(),
                    (None, None) => format!("[引用消息 {message_id}]"),
                };
                text.push_str(&format!("[引用: {summary}]"));
            }
            ContentSegment::Image(image) => {
                if media.len() < MAX_IMAGES {
                    media.push(MediaSegment::Image(image.clone()));
                    text.push_str("[图片]");
                } else {
                    text.push_str(&ContentSegment::Image(image.clone()).placeholder_text());
                }
            }
            ContentSegment::File(file) => {
                if media.len() < MAX_IMAGES {
                    media.push(MediaSegment::File(file.clone()));
                    text.push_str(&format!("[文件: {}]", file.display_name()));
                } else {
                    text.push_str(&ContentSegment::File(file.clone()).placeholder_text());
                }
            }
            ContentSegment::Card(card) => text.push_str(&card.plain_text()),
            ContentSegment::Forward(forward) => {
                append_forward(forward, depth, text, media, card_mode, card_options);
            }
            other => text.push_str(&other.placeholder_text()),
        }
    }
}

fn append_quote_block(
    text: &mut String,
    message_id: &str,
    sender: Option<&str>,
    preview: Option<&str>,
) {
    let sender = sender.map(str::trim).filter(|value| !value.is_empty());
    let preview = preview.map(str::trim).filter(|value| !value.is_empty());
    let summary = match (sender, preview) {
        (Some(sender), Some(preview)) => format!("{sender}: {preview}"),
        (Some(sender), None) => format!("{sender}: [引用消息 {message_id}]"),
        (None, Some(preview)) => preview.to_string(),
        (None, None) => format!("[引用消息 {message_id}]"),
    };
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    // Discord Webhook 暂不支持原生 message_reference；用引用块把被引用消息展示在正文消息开头。
    for line in summary.lines() {
        text.push_str("> ");
        text.push_str(line);
        text.push('\n');
    }
}

#[derive(Debug, Clone)]
struct DownloadedAttachment {
    filename: String,
    mime: String,
    bytes: Vec<u8>,
}

struct PreparedMedia {
    attachments: Vec<DownloadedAttachment>,
    embed_urls: Vec<String>,
    notes: Vec<String>,
}

/// 按规范媒体契约取回附件字节：图片/文件均自己读取或下载后作为 multipart 附件上传。
/// 失败时图片回落为 embed URL，文件回落为文本链接占位，不影响整条投递。
fn prepare_media(media_cache: &MediaCache, media: &[MediaSegment]) -> PreparedMedia {
    let mut prepared = PreparedMedia {
        attachments: Vec::new(),
        embed_urls: Vec::new(),
        notes: Vec::new(),
    };
    let mut total_bytes = 0usize;
    for (index, item) in media.iter().enumerate() {
        let (attachment, fallback) = match item {
            MediaSegment::Image(image) => {
                match download_image(media_cache, &image.url, index, image.name.as_deref()) {
                    Some(attachment) => (attachment, Fallback::Embed(image.url.clone())),
                    None => {
                        prepared.embed_urls.push(image.url.clone());
                        continue;
                    }
                }
            }
            MediaSegment::File(file) => match load_file(media_cache, file, index) {
                Ok(attachment) => (attachment, Fallback::Note(file_fallback_note(file))),
                Err(reason) => {
                    prepared
                        .notes
                        .push(file_fallback_note_with_reason(file, &reason));
                    continue;
                }
            },
            MediaSegment::LocalImage { bytes } => (
                DownloadedAttachment {
                    filename: format!("card-{index}.png"),
                    mime: "image/png".into(),
                    bytes: bytes.clone(),
                },
                Fallback::Note("[卡片图片过大，无法上传]".into()),
            ),
        };
        if total_bytes + attachment.bytes.len() > MAX_IMAGE_TOTAL_BYTES {
            match fallback {
                Fallback::Embed(url) => prepared.embed_urls.push(url),
                Fallback::Note(note) => prepared.notes.push(note),
            }
            continue;
        }
        total_bytes += attachment.bytes.len();
        prepared.attachments.push(attachment);
    }
    prepared
}

enum Fallback {
    Embed(String),
    Note(String),
}

fn download_image(
    media_cache: &MediaCache,
    url: &str,
    index: usize,
    name: Option<&str>,
) -> Option<DownloadedAttachment> {
    let media = media_cache.materialize(url, MAX_IMAGE_BYTES as u64).ok()?;
    let bytes = std::fs::read(&media.path).ok()?;
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let mime = sniff_image_mime(&bytes, media.content_type.as_deref())?;
    let filename = name
        .map(sanitize_image_filename)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("image-{index}.{}", image_extension(&mime)));
    Some(DownloadedAttachment {
        filename,
        mime,
        bytes,
    })
}

fn load_file(
    media_cache: &MediaCache,
    file: &ccb_proto::content::FileSegment,
    index: usize,
) -> Result<DownloadedAttachment, String> {
    let bytes = if let Some(path) = &file.path {
        let metadata = std::fs::metadata(path).map_err(|error| format!("无法读取文件：{error}"))?;
        if !metadata.is_file() {
            return Err("不是普通文件".into());
        }
        if metadata.len() > MAX_FILE_BYTES as u64 {
            return Err(format!(
                "文件过大：{:.1} MB，Discord 附件上限 {:.0} MB",
                metadata.len() as f64 / (1024.0 * 1024.0),
                MAX_FILE_BYTES as f64 / (1024.0 * 1024.0)
            ));
        }
        std::fs::read(path).map_err(|error| format!("读取文件失败：{error}"))?
    } else if let Some(url) = &file.url {
        let media = media_cache
            .materialize(url, MAX_FILE_BYTES as u64)
            .map_err(|error| format!("下载失败：{error}"))?;
        std::fs::read(&media.path).map_err(|error| format!("读取下载文件失败：{error}"))?
    } else {
        return Err("缺少文件来源".into());
    };
    if bytes.is_empty() {
        return Err("文件为空".into());
    }
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!(
            "文件过大：超过 Discord 附件上限 {:.0} MB",
            MAX_FILE_BYTES as f64 / (1024.0 * 1024.0)
        ));
    }
    let filename = sanitize_image_filename(&file.display_name());
    let filename = if filename.is_empty() {
        format!("file-{index}")
    } else {
        filename
    };
    let mime = file
        .mime
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    Ok(DownloadedAttachment {
        filename,
        mime,
        bytes,
    })
}

/// 先按魔数识别常见图片；未知格式再信任响应头里的 `image/*`，避免把 HTML 错误页当图片上传。
fn sniff_image_mime(bytes: &[u8], header: Option<&str>) -> Option<String> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png".into());
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg".into());
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif".into());
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp".into());
    }
    let header = header
        .map(|value| value.split(';').next().unwrap_or_default().trim())
        .map(str::to_ascii_lowercase);
    header.filter(|value| value.starts_with("image/"))
}

fn image_extension(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "img",
    }
}

fn sanitize_image_filename(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '/' | '\\' | '"'))
        .take(100)
        .collect();
    cleaned.trim().to_string()
}

fn is_image_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".webp"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

#[cfg(test)]
fn templated_avatar_url(template: Option<&str>, request: &DeliverRequest) -> Option<String> {
    let template = template.map(str::trim).filter(|value| !value.is_empty())?;
    let avatar = request.sender_avatar.as_ref()?;
    avatar
        .representations
        .iter()
        .find_map(|representation| match representation {
            AvatarRepresentation::Blob { hash, media_type } => Some(
                template
                    .replace("{sender_id}", &request.speaker)
                    .replace("{avatar_hash}", hash)
                    .replace("{avatar_media_type}", media_type),
            ),
            AvatarRepresentation::PublicUrl { .. } => None,
        })
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    if limit == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(limit - 1).collect();
    out.push('…');
    out
}

/// 剧透包裹来源归属；`|` 会破坏剧透边界，替换为全角。
fn spoiler(text: &str) -> String {
    let inner: String = text
        .chars()
        .map(|ch| if ch == '|' { '｜' } else { ch })
        .collect();
    format!("||{inner}||")
}

/// Discord 拒绝控制字符、格式字符与 `@`/`#`/`:`/反引号等用户名；清洗后为空则回退发送者 ID。
fn sanitize_username(name: &str, fallback: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .filter(|ch| !is_disallowed(*ch))
        .collect();
    let cleaned = cleaned.trim();
    let base = if cleaned.is_empty() {
        fallback
    } else {
        cleaned
    };
    let lower = base.to_lowercase();
    let base = if lower.contains("discord") || lower.contains("clyde") {
        fallback
    } else {
        base
    };
    truncate_chars(base.trim(), USERNAME_LIMIT)
}

fn is_disallowed(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '@' | '#' | ':' | '`')
        || matches!(
            ch,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

fn with_wait_param(webhook_url: &str) -> String {
    let (base, query) = webhook_url
        .split_once('?')
        .map_or((webhook_url, ""), |(base, query)| (base, query));
    if query.split('&').any(|param| param == "wait=true") {
        return webhook_url.to_string();
    }
    if query.is_empty() {
        format!("{base}?wait=true")
    } else {
        format!("{base}?{query}&wait=true")
    }
}

fn request_avatar(
    hash: &str,
    request_id: u64,
    writer: &mut impl Write,
    host_rx: &mpsc::Receiver<Result<HostToAdapter, String>>,
    timeout: Duration,
) -> Result<AvatarData, String> {
    send(
        writer,
        &AdapterToHost::FetchAvatar {
            request_id,
            hash: hash.to_string(),
        },
    )?;
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!("fetch avatar {hash}: timed out"));
        }
        match host_rx.recv_timeout(remaining) {
            Ok(Ok(HostToAdapter::AvatarBlob {
                request_id: id,
                result,
            })) if id == request_id => {
                return match result {
                    WireResult::Ok { value } => Ok(value),
                    WireResult::Err { error } => Err(format!(
                        "fetch avatar {hash}: {:?} {}",
                        error.code, error.message
                    )),
                };
            }
            Ok(Ok(HostToAdapter::IngestResult { .. })) => {}
            Ok(Ok(HostToAdapter::AvatarBlob { request_id: id, .. })) => {
                return Err(format!("fetch avatar {hash}: unexpected response id {id}"));
            }
            Ok(Ok(other)) => {
                return Err(format!(
                    "fetch avatar {hash}: unexpected host message {other:?}"
                ));
            }
            Ok(Err(error)) => return Err(error),
            Err(RecvTimeoutError::Timeout) => {
                return Err(format!("fetch avatar {hash}: timed out"));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err("host closed stdin".into());
            }
        }
    }
}

fn resolve_avatar_url(
    agent: &ureq::Agent,
    config: &Config,
    uploader: &mut r2::AvatarUploader,
    request: &DeliverRequest,
    fetch_avatar: &mut dyn FnMut(&str) -> Result<AvatarData, String>,
) -> Option<String> {
    let avatar = request.sender_avatar.as_ref()?;
    for source in &config.avatar_preference {
        let resolved = match source {
            AvatarSource::PublicUrl => {
                avatar
                    .representations
                    .iter()
                    .find_map(|representation| match representation {
                        AvatarRepresentation::PublicUrl { url } => {
                            Some(url.trim().to_string()).filter(|url| !url.is_empty())
                        }
                        AvatarRepresentation::Blob { .. } => None,
                    })
            }
            AvatarSource::Blob => avatar
                .representations
                .iter()
                .find_map(|representation| match representation {
                    AvatarRepresentation::Blob { hash, media_type } => Some((hash, media_type)),
                    AvatarRepresentation::PublicUrl { .. } => None,
                })
                .and_then(|(hash, media_type)| {
                    resolve_blob_avatar_url(
                        agent,
                        config,
                        uploader,
                        &request.speaker,
                        hash,
                        media_type,
                        fetch_avatar,
                    )
                }),
        };
        if resolved.is_some() {
            return resolved;
        }
    }
    None
}

fn resolve_blob_avatar_url(
    agent: &ureq::Agent,
    config: &Config,
    uploader: &mut r2::AvatarUploader,
    sender_id: &str,
    hash: &str,
    media_type: &str,
    fetch_avatar: &mut dyn FnMut(&str) -> Result<AvatarData, String>,
) -> Option<String> {
    if let Some(template) = config
        .avatar_url_template
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(
            template
                .replace("{sender_id}", sender_id)
                .replace("{avatar_hash}", hash)
                .replace("{avatar_media_type}", media_type),
        );
    }
    let r2_config = config.r2.as_ref()?;
    if let Some(url) = uploader.cached(hash) {
        return Some(url.to_string());
    }
    let blob = match fetch_avatar(hash) {
        Ok(blob) => blob,
        Err(error) => {
            eprintln!("ccb-adapter-discord: avatar {hash} unavailable: {error}");
            return None;
        }
    };
    let bytes = match base64::engine::general_purpose::STANDARD.decode(blob.data_base64.trim()) {
        Ok(bytes) if !bytes.is_empty() => bytes,
        Ok(_) => {
            eprintln!("ccb-adapter-discord: avatar {hash} is empty");
            return None;
        }
        Err(error) => {
            eprintln!("ccb-adapter-discord: avatar {hash} base64 invalid: {error}");
            return None;
        }
    };
    let fetched_media_type = blob.media_type.trim();
    let media_type = if fetched_media_type.is_empty() {
        media_type.trim()
    } else {
        fetched_media_type
    };
    let media_type = if media_type.is_empty() {
        "application/octet-stream"
    } else {
        media_type
    };
    match uploader.publish(agent, r2_config, hash, media_type, &bytes) {
        Ok(url) => Some(url),
        Err(error) => {
            eprintln!("ccb-adapter-discord: avatar {hash} upload failed: {error}");
            None
        }
    }
}

fn deliver_ephemeral(
    agent: &ureq::Agent,
    config: &Config,
    request: &DeliverRequest,
) -> Result<DeliverOutcome, PortError> {
    let Some(webhook_url) = config.webhooks.get(request.target_room_id.as_str()) else {
        return Ok(DeliverOutcome::Skipped {
            reason: format!(
                "room {} is not configured with a discord webhook",
                request.target_room_id.as_str()
            ),
        });
    };
    let rendered = render_content_with_card_mode(
        &request.content,
        CardRenderMode::Text,
        &CardRenderOptions::from_env(),
    )
    .map_err(|message| PortError {
        code: ErrorCode::InvalidArgument,
        message,
        retryable: false,
    })?;
    let payload = json!({
        "content": truncate_chars(
            &format!(
                "{}\n{}",
                ccb_proto::port::attribution_text(request),
                rendered.text
            ),
            1900
        ),
        "allowed_mentions": {"parse": []}
    });
    match post_webhook(agent, &with_wait_param(webhook_url), &payload, &[]) {
        Ok(id) => Ok(deliver_outcome_with_parts(vec![DeliveryPart::whole(id)])),
        Err(outcome) => Ok(outcome),
    }
}

fn recall_message(
    agent: &ureq::Agent,
    config: &Config,
    room_id: &RoomId,
    native_message_id: &str,
) -> Result<(), PortError> {
    let Some(webhook_url) = config.webhooks.get(room_id.as_str()) else {
        return Err(PortError {
            code: ErrorCode::InvalidArgument,
            message: format!(
                "room {} is not configured with a discord webhook",
                room_id.as_str()
            ),
            retryable: false,
        });
    };
    let base = webhook_url
        .split('?')
        .next()
        .unwrap_or(webhook_url)
        .trim_end_matches('/');
    let url = format!("{base}/messages/{native_message_id}");
    let mut response = match agent.delete(&url).call() {
        Ok(response) => response,
        Err(error) => {
            return Err(PortError {
                code: ErrorCode::Internal,
                message: format!("discord delete message failed: {error}"),
                retryable: true,
            });
        }
    };
    let status = response.status().as_u16();
    if (200..300).contains(&status) || status == 404 {
        Ok(())
    } else {
        let detail = response
            .body_mut()
            .with_config()
            .limit(2048)
            .read_to_string()
            .unwrap_or_default();
        Err(PortError {
            code: ErrorCode::Internal,
            message: format!(
                "discord delete message HTTP {status}: {}",
                truncate_chars(detail.trim(), 200)
            ),
            retryable: status == 429 || (500..600).contains(&status),
        })
    }
}

fn deliver(
    agent: &ureq::Agent,
    config: &Config,
    uploader: &mut r2::AvatarUploader,
    media_cache: &MediaCache,
    sticky_attributions: &mut HashMap<String, String>,
    request: DeliverRequest,
    fetch_avatar: &mut dyn FnMut(&str) -> Result<AvatarData, String>,
) -> Result<DeliverOutcome, PortError> {
    let card_mode = config
        .card_render_modes
        .get(request.target_room_id.as_str())
        .copied()
        .unwrap_or(CardRenderMode::Text);
    let card_options = CardRenderOptions::from_env();
    let rendered = render_content_with_card_mode(&request.content, card_mode, &card_options)
        .map_err(|message| PortError {
            code: ErrorCode::InvalidArgument,
            message,
            retryable: false,
        })?;
    let Some(webhook_url) = config.webhooks.get(request.target_room_id.as_str()) else {
        return Ok(DeliverOutcome::Skipped {
            reason: format!(
                "room {} is not configured with a discord webhook",
                request.target_room_id.as_str()
            ),
        });
    };
    let resolved_avatar = resolve_avatar_url(agent, config, uploader, &request, fetch_avatar);
    // 规范媒体契约：图片/文件都先取回字节再走 Webhook multipart 附件；
    // 失败时图片回落 embed URL、文件回落正文链接占位。
    let prepared = prepare_media(media_cache, &rendered.media);
    let body_text = body_text_with_notes(&rendered, &prepared.notes);
    let current_attribution = ccb_proto::port::attribution_text(&request);
    let attribution_message = ccb_proto::port::sticky_attribution_message(
        sticky_attributions
            .get(request.target_room_id.as_str())
            .map(String::as_str),
        &current_attribution,
    );
    let attribution = attribution_message
        .as_deref()
        .map(|text| attribution_payload_with_text(&request, resolved_avatar.as_deref(), text));
    let body = body_payload(
        &request,
        resolved_avatar.as_deref(),
        &body_text,
        &prepared.embed_urls,
        &prepared.attachments,
    );
    let url = with_wait_param(webhook_url);
    // 1) 归属作为独立消息先发（Discord 用 spoiler 遮罩）；按目标房间 sticky，同来源不重复刷。
    let attribution_id = match attribution {
        Some(payload) => match post_webhook(agent, &url, &payload, &[]) {
            Ok(id) => {
                sticky_attributions.insert(
                    request.target_room_id.as_str().to_string(),
                    current_attribution,
                );
                id
            }
            Err(outcome) => {
                notify_delivery_failure(agent, &url, &request, &outcome);
                return Ok(outcome);
            }
        },
        None => String::new(),
    };
    let has_body = !body_text.trim().is_empty()
        || !prepared.attachments.is_empty()
        || !prepared.embed_urls.is_empty();
    if !has_body {
        if attribution_id.trim().is_empty() {
            return Ok(DeliverOutcome::Skipped {
                reason: "sticky attribution unchanged and message body is empty".into(),
            });
        }
        return Ok(deliver_outcome_with_parts(vec![DeliveryPart::new(
            attribution_id,
            MessagePartRef::Attribution,
        )]));
    }
    // 2) 正文消息独立承载文字与附件；Discord 支持文字+附件混发，合成一条请求。
    // 返回 [主正文, 归属] 两条原生消息 ID，供撤回时一并处理。
    match post_webhook(agent, &url, &body, &prepared.attachments) {
        Ok(id) => Ok(deliver_outcome_with_parts(vec![
            DeliveryPart::whole(id),
            DeliveryPart::new(attribution_id, MessagePartRef::Attribution),
        ])),
        Err(DeliverOutcome::Failed { error, .. }) if !rendered.card_fallback_text.is_empty() => {
            eprintln!(
                "ccb-adapter-discord: card image delivery failed, falling back to text: {error}"
            );
            let fallback_text = if rendered.text.trim().is_empty() {
                rendered.card_fallback_text.clone()
            } else {
                format!("{}\n{}", rendered.text, rendered.card_fallback_text)
            };
            let fallback_body = body_payload(
                &request,
                resolved_avatar.as_deref(),
                &fallback_text,
                &[],
                &[],
            );
            match post_webhook(agent, &url, &fallback_body, &[]) {
                Ok(id) => Ok(deliver_outcome_with_parts(vec![
                    DeliveryPart::whole(id),
                    DeliveryPart::new(attribution_id, MessagePartRef::Attribution),
                ])),
                Err(fallback_outcome) => {
                    notify_delivery_failure(agent, &url, &request, &fallback_outcome);
                    Ok(fallback_outcome)
                }
            }
        }
        Err(outcome) => {
            notify_delivery_failure(agent, &url, &request, &outcome);
            Ok(outcome)
        }
    }
}

fn delivery_failure_notice(request: &DeliverRequest, outcome: &DeliverOutcome) -> Option<String> {
    let (label, detail) = match outcome {
        DeliverOutcome::Failed { error, .. } => ("消息投递失败", error.trim()),
        DeliverOutcome::Unknown { error } => (
            "消息投递结果未知，可能未完整送达",
            error.as_deref().unwrap_or_default().trim(),
        ),
        _ => return None,
    };
    let who = request
        .sender_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(request.speaker.as_str());
    let detail = if detail.is_empty() {
        "未知错误"
    } else {
        detail
    };
    Some(truncate_chars(
        &format!(
            "⚠️ {label}（{who} @ {}，消息 {}）：{detail}",
            request.origin_room_id.as_str(),
            request.message_id.as_str()
        ),
        CONTENT_LIMIT,
    ))
}

fn notify_delivery_failure(
    agent: &ureq::Agent,
    url: &str,
    request: &DeliverRequest,
    outcome: &DeliverOutcome,
) {
    let Some(content) = delivery_failure_notice(request, outcome) else {
        return;
    };
    let payload = json!({"username": "CCB", "content": content});
    if let Err(notice_outcome) = post_webhook(agent, url, &payload, &[]) {
        let detail = match notice_outcome {
            DeliverOutcome::Failed { error, .. } => error,
            DeliverOutcome::Unknown { error } => error.unwrap_or_else(|| "unknown error".into()),
            other => format!("{other:?}"),
        };
        eprintln!("ccb-adapter-discord: failed to post delivery failure notice: {detail}");
    }
}

fn deliver_outcome_with_parts(parts: Vec<DeliveryPart>) -> DeliverOutcome {
    let mut deduped: Vec<DeliveryPart> = Vec::new();
    for part in parts {
        let native_id = part.native_id.trim();
        if native_id.is_empty()
            || deduped
                .iter()
                .any(|existing| existing.native_id == native_id)
        {
            continue;
        }
        deduped.push(DeliveryPart {
            native_id: native_id.to_string(),
            part: part.part,
        });
    }
    DeliverOutcome::Sent { parts: deduped }
}

fn post_webhook(
    agent: &ureq::Agent,
    url: &str,
    payload: &Value,
    attachments: &[DownloadedAttachment],
) -> Result<String, DeliverOutcome> {
    let payload_json = serde_json::to_string(payload).map_err(|error| DeliverOutcome::Failed {
        error: format!("encode discord webhook payload: {error}"),
        retryable: false,
    })?;
    let response = if attachments.is_empty() {
        agent
            .post(url)
            .header("Content-Type", "application/json")
            .send(payload_json)
    } else {
        let part_names: Vec<String> = (0..attachments.len())
            .map(|index| format!("files[{index}]"))
            .collect();
        let mut form =
            ureq::unversioned::multipart::Form::new().text("payload_json", &payload_json);
        let mut part_error = None;
        for (name, file) in part_names.iter().zip(attachments.iter()) {
            let part = match ureq::unversioned::multipart::Part::bytes(&file.bytes)
                .file_name(&file.filename)
                .mime_str(&file.mime)
            {
                Ok(part) => part,
                Err(error) => {
                    part_error = Some(error.to_string());
                    break;
                }
            };
            form = form.part(name.as_str(), part);
        }
        if let Some(error) = part_error {
            return Err(DeliverOutcome::Failed {
                error: format!("encode discord attachment: {error}"),
                retryable: false,
            });
        }
        agent.post(url).send(form)
    };
    let mut response = match response {
        Ok(response) => response,
        Err(error) => {
            let detail = truncate_chars(error.to_string().trim(), 300);
            eprintln!("ccb-adapter-discord: webhook request failed: {detail}");
            return Err(DeliverOutcome::Unknown {
                error: Some(format!(
                    "discord webhook request failed: {detail}; delivery may have happened"
                )),
            });
        }
    };
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let retryable = status == 429 || (500..600).contains(&status);
        let detail = response
            .body_mut()
            .with_config()
            .limit(2048)
            .read_to_string()
            .unwrap_or_default();
        let detail = detail.trim();
        let error = if detail.is_empty() {
            format!("discord webhook HTTP {status}")
        } else {
            format!(
                "discord webhook HTTP {status}: {}",
                truncate_chars(detail, 200)
            )
        };
        return Err(DeliverOutcome::Failed { error, retryable });
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .read_to_string();
    let Ok(body) = body else {
        return Err(DeliverOutcome::Unknown {
            error: Some("discord webhook accepted but response body unreadable".into()),
        });
    };
    match serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| value.get("id").and_then(Value::as_str).map(str::to_string))
        .filter(|id| !id.is_empty())
    {
        Some(id) => Ok(id),
        None => Err(DeliverOutcome::Unknown {
            error: Some("discord webhook accepted but returned no message id".into()),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ccb_proto::ids::MessageId;

    fn request(sender_name: Option<&str>, speaker: &str) -> DeliverRequest {
        DeliverRequest {
            message_id: MessageId::new("msg-1"),
            target_room_id: RoomId::new("discord:channel/1"),
            origin_room_id: RoomId::new("qq:group/100"),
            speaker: speaker.to_string(),
            content: ccb_proto::content::text_content("hello"),
            content_sources: Vec::new(),
            origin_room_name: Some("Room A".into()),
            origin_room_avatar: None,
            sender_name: sender_name.map(str::to_string),
            sender_avatar: None,
            merged_room_ids: Vec::new(),
            reply_targets: Vec::new(),
        }
    }

    #[test]
    fn payload_sets_username_and_attribution_per_message() {
        let (first_attr, first) = webhook_payloads(&request(Some("Alice"), "u1"), None).unwrap();
        let (second_attr, second) = webhook_payloads(&request(Some("Bob"), "u2"), None).unwrap();
        assert_eq!(first_attr["username"], "Alice");
        assert_eq!(second_attr["username"], "Bob");
        assert_eq!(
            first_attr["content"],
            "||[Room A(qq:group/100)/Alice(u1)]||"
        );
        assert_eq!(second_attr["content"], "||[Room A(qq:group/100)/Bob(u2)]||");
        assert_eq!(first["username"], "Alice");
        assert_eq!(second["username"], "Bob");
        assert_eq!(first["content"], "hello");
        assert_eq!(second["content"], "hello");
        assert!(first.get("avatar_url").is_none());
    }

    #[test]
    fn payload_sanitizes_username_for_discord() {
        let (_, payload) = webhook_payloads(&request(Some("\u{202d}"), "42"), None).unwrap();
        assert_eq!(payload["username"], "42");
        let (_, payload) = webhook_payloads(&request(Some("a@b#c:d`e"), "42"), None).unwrap();
        assert_eq!(payload["username"], "abcde");
        let (attr, payload) = webhook_payloads(&request(Some("discord bot"), "42"), None).unwrap();
        assert_eq!(payload["username"], "42");
        assert_eq!(attr["username"], "42");
    }

    #[test]
    fn payload_falls_back_to_ids_when_names_missing() {
        let mut req = request(None, "u1");
        req.origin_room_name = None;
        let (attr, payload) = webhook_payloads(&req, None).unwrap();
        assert_eq!(payload["username"], "u1");
        assert_eq!(attr["content"], "||[(qq:group/100)/(u1)]||");
        assert_eq!(payload["content"], "hello");
    }

    #[test]
    fn payload_suffixes_only_shared_merged_rooms() {
        let mut req = request(Some("Alice"), "u1");
        req.merged_room_ids = vec![
            ccb_proto::ids::MergedRoomId::new("M1"),
            ccb_proto::ids::MergedRoomId::new("M2"),
        ];
        let (attr, payload) = webhook_payloads(&req, None).unwrap();
        assert_eq!(
            attr["content"],
            "||[Room A(qq:group/100)/Alice(u1)]@M1,M2||"
        );
        assert_eq!(payload["content"], "hello");
        req.merged_room_ids = vec![ccb_proto::ids::MergedRoomId::new("M1")];
        let (attr, _) = webhook_payloads(&req, None).unwrap();
        assert_eq!(attr["content"], "||[Room A(qq:group/100)/Alice(u1)]||");
    }

    #[test]
    fn delivery_failure_notice_includes_context_and_error() {
        let req = request(Some("Alice"), "u1");
        let unknown = DeliverOutcome::Unknown {
            error: Some("connection reset".into()),
        };
        let text = delivery_failure_notice(&req, &unknown).unwrap();
        assert!(text.contains("投递结果未知"));
        assert!(text.contains("Alice"));
        assert!(text.contains("qq:group/100"));
        assert!(text.contains("msg-1"));
        assert!(text.contains("connection reset"));
        let failed = DeliverOutcome::Failed {
            error: "discord webhook HTTP 400: bad payload".into(),
            retryable: false,
        };
        let text = delivery_failure_notice(&req, &failed).unwrap();
        assert!(text.contains("消息投递失败"));
        assert!(text.contains("HTTP 400"));
        assert!(
            delivery_failure_notice(
                &req,
                &DeliverOutcome::Skipped {
                    reason: "no".into()
                }
            )
            .is_none()
        );
    }

    #[test]
    fn attribution_spoiler_is_its_own_message() {
        let mut req = request(Some("Alice"), "u1");
        req.origin_room_name = Some("Room | A".into());
        req.content = ccb_proto::content::text_content("");
        let (attr, payload) = webhook_payloads(&req, None).unwrap();
        assert_eq!(attr["content"], "||[Room ｜ A(qq:group/100)/Alice(u1)]||");
        assert!(payload.get("content").is_none());
        req.content = ccb_proto::content::text_content("hi");
        let (attr, payload) = webhook_payloads(&req, None).unwrap();
        assert_eq!(attr["content"], "||[Room ｜ A(qq:group/100)/Alice(u1)]||");
        assert_eq!(payload["content"], "hi");
    }

    #[test]
    fn payload_maps_avatar_ref_through_template() {
        let mut req = request(Some("Alice"), "42");
        req.sender_avatar = Some(AvatarSet::new(vec![
            AvatarRepresentation::PublicUrl {
                url: "https://cdn.example/original.png".into(),
            },
            AvatarRepresentation::Blob {
                hash: "abc123".into(),
                media_type: "image/png".into(),
            },
        ]));
        let (_, payload) = webhook_payloads(
            &req,
            Some("https://cdn.example/{sender_id}/{avatar_hash}.{avatar_media_type}"),
        )
        .unwrap();
        assert_eq!(
            payload["avatar_url"],
            "https://cdn.example/42/abc123.image/png"
        );
    }

    #[test]
    fn payload_omits_avatar_without_snapshot_or_template() {
        let mut req = request(Some("Alice"), "42");
        let template = Some("https://cdn.example/{avatar_hash}");
        assert!(
            webhook_payloads(&req, template)
                .unwrap()
                .1
                .get("avatar_url")
                .is_none()
        );
        req.sender_avatar = Some(AvatarSet::new(vec![AvatarRepresentation::Blob {
            hash: "abc".into(),
            media_type: "image/png".into(),
        }]));
        assert!(
            webhook_payloads(&req, None)
                .unwrap()
                .1
                .get("avatar_url")
                .is_none()
        );
    }

    #[test]
    fn payload_renders_text_segments_and_mentions() {
        let mut req = request(Some("Alice"), "42");
        req.content = json!({
            "text": "hi  all",
            "segments": [
            {"type": "text", "text": "hi "},
            {"type": "at", "target": "7"},
            {"type": "text", "text": " all"},
            {"type": "at", "all": true}
        ]});
        let (attr, payload) = webhook_payloads(&req, None).unwrap();
        assert_eq!(payload["content"], "hi @7 all@everyone");
        assert_eq!(attr["content"], "||[Room A(qq:group/100)/Alice(42)]||");
    }

    #[test]
    fn payload_renders_quote_as_blockquote() {
        let mut req = request(Some("Alice"), "42");
        req.content = json!({
            "text": "回复",
            "segments": [
                {
                    "type": "quote",
                    "message_id": "900000000000000001",
                    "sender": "Bob",
                    "text": "原消息内容"
                },
                {"type": "text", "text": "回复"}
            ]
        });
        let (attr, payload) = webhook_payloads(&req, None).unwrap();
        assert_eq!(attr["content"], "||[Room A(qq:group/100)/Alice(42)]||");
        assert_eq!(payload["content"], "> Bob: 原消息内容\n回复");

        req.content = json!({
            "text": "再回复",
            "segments": [
                {"type": "quote", "message_id": "m-2"},
                {"type": "text", "text": "再回复"}
            ]
        });
        let (_, payload) = webhook_payloads(&req, None).unwrap();
        assert_eq!(payload["content"], "> [引用消息 m-2]\n再回复");
    }

    #[test]
    fn payload_renders_images_as_embeds() {
        let mut req = request(Some("Alice"), "42");
        req.content = json!({
            "text": "看图 ",
            "segments": [
            {"type": "text", "text": "看图 "},
            {"type": "image", "url": "https://cdn.example/a.png"},
            {"type": "image", "url": "https://cdn.example/b.png"}
        ]});
        let (_, payload) = webhook_payloads(&req, None).unwrap();
        assert_eq!(payload["content"], "看图");
        assert_eq!(
            payload["embeds"],
            json!([
                {"image": {"url": "https://cdn.example/a.png"}},
                {"image": {"url": "https://cdn.example/b.png"}}
            ])
        );

        req.content = json!({
            "text": "",
            "segments": [{"type": "image", "url": "https://cdn.example/only.png"}]
        });
        let (_, payload) = webhook_payloads(&req, None).unwrap();
        assert!(payload.get("content").is_none());
        assert_eq!(
            payload["embeds"],
            json!([{"image": {"url": "https://cdn.example/only.png"}}])
        );
    }

    #[test]
    fn payload_renders_file_segments_and_path_fallback_notes() {
        let mut req = request(Some("Alice"), "42");
        req.content = json!({
            "text": "请看 ",
            "segments": [
            {"type": "text", "text": "请看 "},
            {"type": "file", "url": "https://cdn.example/ccb_test.txt", "name": "ccb_test.txt"},
            {"type": "file", "path": "/definitely/missing.txt", "name": "missing.txt"}
        ]});
        let (attr, payload) = webhook_payloads(&req, None).unwrap();
        assert_eq!(attr["content"], "||[Room A(qq:group/100)/Alice(42)]||");
        assert_eq!(
            payload["content"],
            "请看\n[文件: ccb_test.txt](https://cdn.example/ccb_test.txt)\n[文件不可用: missing.txt]"
        );
        assert!(payload.get("attachments").is_none());
    }

    #[test]
    fn prepare_media_reads_local_file_and_keeps_text_separate() {
        let path =
            std::env::temp_dir().join(format!("ccb-discord-file-test-{}.txt", std::process::id()));
        std::fs::write(&path, b"hello file\n").unwrap();
        let content = json!({
            "text": "发文件",
            "segments": [
            {"type": "text", "text": "发文件"},
            {"type": "image", "url": "http://127.0.0.1:1/not-downloaded.png"},
            {"type": "file", "path": path.to_str().unwrap(), "name": "ccb_test.txt", "mime": "text/plain"}
        ]});
        let rendered = render_content(&content).unwrap();
        assert_eq!(rendered.text, "发文件");
        assert_eq!(rendered.media.len(), 2);
        let media_root =
            std::env::temp_dir().join(format!("ccb-discord-media-test-{}", std::process::id()));
        let media_cache = MediaCache::new(ccb_media::MediaConfig::new(
            media_root.clone(),
            Duration::from_secs(3600),
            1024 * 1024,
        ));
        let prepared = prepare_media(&media_cache, &rendered.media);
        assert_eq!(prepared.attachments.len(), 1);
        assert_eq!(prepared.attachments[0].filename, "ccb_test.txt");
        assert_eq!(prepared.attachments[0].mime, "text/plain");
        assert_eq!(prepared.attachments[0].bytes, b"hello file\n");
        assert_eq!(
            prepared.embed_urls,
            vec!["http://127.0.0.1:1/not-downloaded.png"]
        );
        assert!(prepared.notes.is_empty());
        let body = body_payload(
            &request(Some("Alice"), "42"),
            None,
            "发文件",
            &prepared.embed_urls,
            &prepared.attachments,
        );
        assert_eq!(body["content"], "发文件");
        assert_eq!(
            body["attachments"],
            json!([{"id": 0, "filename": "ccb_test.txt"}])
        );
        assert_eq!(
            body["embeds"],
            json!([{"image": {"url": "http://127.0.0.1:1/not-downloaded.png"}}])
        );
        let missing = ccb_proto::content::FileSegment {
            url: None,
            path: Some("/definitely/missing.txt".into()),
            name: Some("missing.txt".into()),
            mime: None,
            size: None,
        };
        assert!(load_file(&media_cache, &missing, 0).is_err());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&media_root);
    }

    #[test]
    fn payload_renders_forward_segments_with_nested_media() {
        let mut req = request(Some("Alice"), "42");
        req.content = json!({
            "text": "",
            "segments": [{
                "type": "forward",
                "messages": [
                    {
                        "sender_name": "豆包",
                        "content": {
                            "text": "第一张图",
                            "segments": [
                                {"type": "text", "text": "第一张图"},
                                {"type": "image", "url": "https://example.com/a.png"}
                            ]
                        }
                    },
                    {
                        "content": {
                            "text": "一个文件",
                            "segments": [
                                {"type": "text", "text": "一个文件"},
                                {"type": "file", "url": "https://example.com/a.txt", "name": "a.txt"}
                            ]
                        }
                    }
                ]
            }]
        });
        let rendered = render_content(&req.content).unwrap();
        assert_eq!(
            rendered.text,
            "[合并转发]\n1. 豆包: 第一张图[图片]\n2. 一个文件[文件: a.txt]"
        );
        assert_eq!(rendered.media.len(), 2);
        assert!(!rendered.text.contains("qq 消息段"));
    }

    #[test]
    fn payload_degrades_unknown_and_opaque_segments() {
        let mut req = request(Some("Alice"), "42");
        req.content = json!({
            "text": "",
            "segments": [
            {"type": "video", "url": "https://x"},
            {"type": "opaque", "platform": "qq", "payload": {"type": "face", "data": {}}}
        ]});
        let (attr, payload) = webhook_payloads(&req, None).unwrap();
        assert_eq!(payload["content"], "[未知消息段: video][qq 消息段: face]");
        assert_eq!(attr["content"], "||[Room A(qq:group/100)/Alice(42)]||");
    }

    #[test]
    fn payload_rejects_malformed_content() {
        let mut req = request(Some("Alice"), "42");
        req.content = json!({
            "text": "",
            "segments": [{"type": "image", "url": "ftp://x"}]
        });
        assert!(webhook_payloads(&req, None).is_err());
        req.content = json!({
            "text": "",
            "segments": [{"type": "image"}]
        });
        assert!(webhook_payloads(&req, None).is_err());
        req.content = json!({});
        assert!(webhook_payloads(&req, None).is_err());
        req.content = json!({"files": ["/tmp/x"], "text": "hi"});
        assert!(webhook_payloads(&req, None).is_err());
    }

    #[test]
    fn image_download_helpers_sniff_mime_and_sanitize_names() {
        assert_eq!(
            sniff_image_mime(b"\x89PNG\r\n\x1a\nrest", Some("text/html")).as_deref(),
            Some("image/png")
        );
        assert_eq!(
            sniff_image_mime(b"RIFF1234WEBPrest", None).as_deref(),
            Some("image/webp")
        );
        assert_eq!(
            sniff_image_mime(b"<html>nope</html>", Some("text/html")),
            None
        );
        assert_eq!(
            sniff_image_mime(b"unknown-bytes", Some("image/avif")).as_deref(),
            Some("image/avif")
        );
        assert_eq!(image_extension("image/jpeg"), "jpg");
        assert_eq!(sanitize_image_filename(" ../a\"b\r\n.png "), "..ab.png");
        assert!(is_image_filename("photo.JPEG"));
        assert!(!is_image_filename("notes.txt"));
    }

    #[test]
    fn payload_truncates_to_discord_limits() {
        let mut req = request(Some(&"名".repeat(120)), "42");
        req.content = ccb_proto::content::text_content("x".repeat(2500));
        let (attr, payload) = webhook_payloads(&req, None).unwrap();
        assert_eq!(
            attr["username"].as_str().unwrap().chars().count(),
            USERNAME_LIMIT
        );
        assert_eq!(
            payload["username"].as_str().unwrap().chars().count(),
            USERNAME_LIMIT
        );
        assert_eq!(
            payload["content"].as_str().unwrap().chars().count(),
            CONTENT_LIMIT
        );
    }

    fn config_with_preference(
        avatar_preference: Vec<AvatarSource>,
        avatar_url_template: Option<&str>,
    ) -> Config {
        Config {
            adapter_id: "discord".into(),
            rooms: vec!["discord:channel/1".into()],
            webhooks: BTreeMap::new(),
            card_render_modes: BTreeMap::new(),
            avatar_url_template: avatar_url_template.map(str::to_string),
            avatar_preference,
            r2: None,
            timeout: Duration::from_millis(100),
            bot_token: None,
        }
    }

    fn request_with_both_avatars() -> DeliverRequest {
        let mut req = request(Some("Alice"), "42");
        req.sender_avatar = Some(AvatarSet::new(vec![
            AvatarRepresentation::Blob {
                hash: "blob-hash".into(),
                media_type: "image/png".into(),
            },
            AvatarRepresentation::PublicUrl {
                url: "https://q1.qlogo.cn/g?b=qq&nk=42&s=640".into(),
            },
        ]));
        req
    }

    #[test]
    fn resolve_avatar_uses_public_url_by_default_without_fetching() {
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_millis(100)))
                .build(),
        );
        let mut uploader = r2::AvatarUploader::default();
        let fetched = std::cell::Cell::new(false);
        let mut fetch_avatar = |_hash: &str| -> Result<AvatarData, String> {
            fetched.set(true);
            Err("must not fetch avatar blob".into())
        };
        let url = resolve_avatar_url(
            &agent,
            &config_with_preference(default_avatar_preference(), None),
            &mut uploader,
            &request_with_both_avatars(),
            &mut fetch_avatar,
        );
        assert_eq!(
            url.as_deref(),
            Some("https://q1.qlogo.cn/g?b=qq&nk=42&s=640")
        );
        assert!(!fetched.get());
    }

    #[test]
    fn resolve_avatar_prefers_blob_template_when_configured() {
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_millis(100)))
                .build(),
        );
        let mut uploader = r2::AvatarUploader::default();
        let fetched = std::cell::Cell::new(false);
        let mut fetch_avatar = |_hash: &str| -> Result<AvatarData, String> {
            fetched.set(true);
            Err("must not fetch avatar blob".into())
        };
        let url = resolve_avatar_url(
            &agent,
            &config_with_preference(
                vec![AvatarSource::Blob, AvatarSource::PublicUrl],
                Some("https://cdn.example/{sender_id}/{avatar_hash}.{avatar_media_type}"),
            ),
            &mut uploader,
            &request_with_both_avatars(),
            &mut fetch_avatar,
        );
        assert_eq!(
            url.as_deref(),
            Some("https://cdn.example/42/blob-hash.image/png")
        );
        assert!(!fetched.get());

        let url = resolve_avatar_url(
            &agent,
            &config_with_preference(vec![AvatarSource::PublicUrl], None),
            &mut uploader,
            &request_with_both_avatars(),
            &mut fetch_avatar,
        );
        assert_eq!(
            url.as_deref(),
            Some("https://q1.qlogo.cn/g?b=qq&nk=42&s=640")
        );
        assert!(!fetched.get());
    }

    #[test]
    fn avatar_preference_parses_cli_and_db_settings() {
        assert_eq!(
            parse_avatar_preference("blob, public_url,blob").unwrap(),
            vec![AvatarSource::Blob, AvatarSource::PublicUrl]
        );
        assert!(parse_avatar_preference("").is_err());
        assert!(parse_avatar_preference("public_url,").is_err());
        assert!(parse_avatar_preference("bogus").is_err());
        assert_eq!(
            avatar_preference_from_settings(&json!({"avatar_preference": ["public-url", "blob"]}))
                .unwrap(),
            Some(vec![AvatarSource::PublicUrl, AvatarSource::Blob])
        );
        assert!(avatar_preference_from_settings(&json!({"avatar_preference": [1]})).is_err());
    }

    #[test]
    fn config_requires_rooms_and_webhook_env() {
        let args = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(Config::parse(args(&[]), || Some("https://example.test/hook".into())).is_err());
        assert!(Config::parse(args(&["--rooms", "discord:channel/1"]), || None).is_err());
        let config = Config::parse(
            args(&[
                "--rooms",
                "discord:channel/1, discord:channel/2",
                "--avatar-url-template",
                "https://cdn.example/{avatar_hash}",
                "--timeout-ms",
                "2500",
                "--avatar-preference",
                "blob,public_url",
            ]),
            || Some("https://example.test/hook".into()),
        )
        .unwrap();
        assert_eq!(config.adapter_id, "discord");
        assert_eq!(config.rooms, ["discord:channel/1", "discord:channel/2"]);
        assert_eq!(config.timeout, Duration::from_millis(2500));
        assert_eq!(
            config.avatar_preference,
            vec![AvatarSource::Blob, AvatarSource::PublicUrl]
        );
        assert!(
            Config::parse(
                args(&[
                    "--rooms",
                    "discord:channel/1",
                    "--avatar-preference",
                    "unknown",
                ]),
                || Some("https://example.test/hook".into()),
            )
            .is_err()
        );
    }

    #[test]
    fn config_loads_connections_and_rooms_from_database() {
        let path = std::env::temp_dir().join(format!(
            "ccb-discord-config-{}-{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let connections = vec![ccb_proto::room::AdapterConnectionConfig {
            id: "discord-main".into(),
            adapter_id: "discord".into(),
            settings: json!({
                "bot_token": "placeholder",
                "avatar_url_template": "https://cdn.example/{avatar_hash}",
                "avatar_preference": "blob, public_url"
            }),
        }];
        let rooms = vec![
            ccb_proto::room::AdapterRoomConfig {
                room_id: "discord:channel/1".into(),
                adapter_id: "discord".into(),
                connection_id: "discord-main".into(),
                settings: json!({"webhook_url": "https://example.test/hook-1"}),
            },
            ccb_proto::room::AdapterRoomConfig {
                room_id: "discord:channel/2".into(),
                adapter_id: "discord".into(),
                connection_id: "discord-main".into(),
                settings: json!({"webhook_url": "https://example.test/hook-2"}),
            },
        ];
        {
            let mut store = ccb_store::SqliteStore::open(&path).unwrap();
            store.replace_adapter_config(&connections, &rooms).unwrap();
        }
        let config = Config::from_db("discord", path.to_str().unwrap()).unwrap();
        assert_eq!(config.rooms, ["discord:channel/1", "discord:channel/2"]);
        assert_eq!(
            config.webhooks["discord:channel/2"],
            "https://example.test/hook-2"
        );
        assert_eq!(config.bot_token.as_deref(), Some("placeholder"));
        assert_eq!(
            config.avatar_url_template.as_deref(),
            Some("https://cdn.example/{avatar_hash}")
        );
        assert_eq!(
            config.avatar_preference,
            vec![AvatarSource::Blob, AvatarSource::PublicUrl]
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn config_loads_r2_settings_from_database() {
        let path = std::env::temp_dir().join(format!(
            "ccb-discord-r2-config-{}-{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let connections = vec![ccb_proto::room::AdapterConnectionConfig {
            id: "discord-main".into(),
            adapter_id: "discord".into(),
            settings: json!({
                "r2_endpoint": "https://account.r2.cloudflarestorage.com",
                "r2_bucket": "media",
                "r2_public_base_url": "https://cdn.example.test",
                "r2_access_key_id": "placeholder-access",
                "r2_secret_access_key": "placeholder-secret"
            }),
        }];
        let rooms = vec![ccb_proto::room::AdapterRoomConfig {
            room_id: "discord:channel/1".into(),
            adapter_id: "discord".into(),
            connection_id: "discord-main".into(),
            settings: json!({"webhook_url": "https://example.test/hook"}),
        }];
        {
            let mut store = ccb_store::SqliteStore::open(&path).unwrap();
            store.replace_adapter_config(&connections, &rooms).unwrap();
        }
        let config = Config::from_db("discord", path.to_str().unwrap()).unwrap();
        let r2 = config.r2.unwrap();
        assert_eq!(r2.bucket, "media");
        assert_eq!(
            r2.public_url("hash"),
            "https://cdn.example.test/avatars/hash"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn inbound_filters_bots_webhooks_and_unregistered_rooms() {
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_millis(10)))
                .build(),
        );
        let mut inbound = Inbound::new(
            agent,
            "placeholder".into(),
            BTreeSet::from(["discord:channel/1".to_string()]),
        );
        inbound.avatars.insert("42:hash".into(), None);
        let message = json!({
            "id": "m1",
            "channel_id": "1",
            "content": " hello ",
            "author": {
                "id": "42",
                "username": "alice",
                "global_name": "Alice",
                "avatar": "hash",
                "bot": false
            }
        });
        let envelope = inbound.message(&message).unwrap();
        assert_eq!(envelope.room_id.as_str(), "discord:channel/1");
        assert_eq!(envelope.sender_id.as_str(), "42");
        assert_eq!(envelope.content, ccb_proto::content::text_content("hello"));
        let profile = envelope.sender_profile.unwrap();
        assert_eq!(profile.nickname.as_deref(), Some("Alice"));
        assert!(profile.avatar.is_none());

        let mut bot = message.clone();
        bot["author"]["bot"] = json!(true);
        assert!(inbound.message(&bot).is_none());

        let mut webhook = message.clone();
        webhook["webhook_id"] = json!("999");
        assert!(inbound.message(&webhook).is_none());

        let mut other_channel = message.clone();
        other_channel["channel_id"] = json!("2");
        assert!(inbound.message(&other_channel).is_none());

        let mut empty = message.clone();
        empty["content"] = json!("  ");
        assert!(inbound.message(&empty).is_none());

        let mut with_images = message.clone();
        with_images["content"] = json!("");
        with_images["attachments"] = json!([
            {"id": "a1", "filename": "cat.png", "content_type": "image/png", "url": "https://cdn.discordapp.com/attachments/1/cat.png", "width": 64, "height": 32, "size": 123},
            {"id": "a2", "filename": "notes.txt", "content_type": "text/plain", "url": "https://cdn.discordapp.com/attachments/1/notes.txt"},
            {"id": "a3", "filename": "no-type.JPG", "content_type": null, "url": "https://cdn.discordapp.com/attachments/1/no-type.JPG"},
            {"id": "a4", "filename": "bad.png", "content_type": "image/png", "url": "ftp://cdn/bad.png"}
        ]);
        let envelope = inbound.message(&with_images).unwrap();
        assert_eq!(
            envelope.content,
            json!({"text": "", "segments": [
                {"type": "image", "url": "https://cdn.discordapp.com/attachments/1/cat.png", "name": "cat.png", "mime": "image/png", "width": 64, "height": 32, "size": 123},
                {"type": "file", "url": "https://cdn.discordapp.com/attachments/1/notes.txt", "name": "notes.txt", "mime": "text/plain"},
                {"type": "image", "url": "https://cdn.discordapp.com/attachments/1/no-type.JPG", "name": "no-type.JPG"}
            ]})
        );

        let mut mixed = message.clone();
        mixed["content"] = json!("look");
        mixed["attachments"] = with_images["attachments"].clone();
        let envelope = inbound.message(&mixed).unwrap();
        assert_eq!(envelope.content["text"], "look");
        assert_eq!(
            envelope.content["segments"][0],
            json!({"type": "text", "text": "look"})
        );
        assert_eq!(envelope.content["segments"][1]["type"], "image");

        let deleted = inbound
            .removed_message(&json!({"id": "m1", "channel_id": "1"}))
            .unwrap();
        assert_eq!(deleted.0.as_str(), "discord:channel/1");
        assert_eq!(deleted.1, "m1");
        assert!(
            inbound
                .removed_message(&json!({"id": "m1", "channel_id": "2"}))
                .is_none()
        );
        let bulk = inbound.removed_messages_bulk(&json!({
            "channel_id": "1",
            "ids": ["m1", "m2"]
        }));
        assert_eq!(bulk.len(), 2);
        assert_eq!(bulk[1].1, "m2");

        let mut reply = message.clone();
        reply["message_reference"] = json!({"type": 0, "message_id": "m0"});
        let envelope = inbound.message(&reply).unwrap();
        assert_eq!(envelope.reply_to_native_ids, vec!["m0".to_string()]);
    }

    #[test]
    fn inbound_forwarded_message_snapshot_broadcasts_content_and_ignores_source_reference() {
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_millis(10)))
                .build(),
        );
        let mut inbound = Inbound::new(
            agent,
            "placeholder".into(),
            BTreeSet::from(["discord:channel/1".to_string()]),
        );
        inbound.avatars.insert("42:hash".into(), None);
        let forwarded = json!({
            "id": "m2",
            "channel_id": "1",
            "content": "",
            "flags": 1 << 14,
            "author": {
                "id": "42",
                "username": "alice",
                "avatar": "hash",
                "bot": false
            },
            "message_reference": {
                "type": 1,
                "message_id": "source-message-from-another-channel",
                "channel_id": "999"
            },
            "message_snapshots": [{
                "message": {
                    "type": 0,
                    "content": "forwarded hello",
                    "attachments": [{
                        "id": "a1",
                        "filename": "cat.png",
                        "content_type": "image/png",
                        "url": "https://cdn.discordapp.com/attachments/999/cat.png",
                        "width": 64,
                        "height": 32,
                        "size": 123
                    }]
                }
            }]
        });
        let envelope = inbound.message(&forwarded).unwrap();
        assert_eq!(envelope.room_id.as_str(), "discord:channel/1");
        assert_eq!(envelope.sender_id.as_str(), "42");
        assert!(envelope.reply_to_native_ids.is_empty());
        assert_eq!(
            envelope.content,
            json!({
                "text": "",
                "segments": [{
                    "type": "forward",
                    "messages": [{
                        "content": {
                            "text": "forwarded hello",
                            "segments": [
                                {"type": "text", "text": "forwarded hello"},
                                {
                                    "type": "image",
                                    "url": "https://cdn.discordapp.com/attachments/999/cat.png",
                                    "name": "cat.png",
                                    "mime": "image/png",
                                    "width": 64,
                                    "height": 32,
                                    "size": 123
                                }
                            ]
                        }
                    }]
                }]
            })
        );
    }

    #[test]
    fn wait_param_is_appended_once() {
        assert_eq!(
            with_wait_param("https://discord.com/api/webhooks/1/t"),
            "https://discord.com/api/webhooks/1/t?wait=true"
        );
        assert_eq!(
            with_wait_param("https://discord.com/api/webhooks/1/t?wait=true"),
            "https://discord.com/api/webhooks/1/t?wait=true"
        );
        assert_eq!(
            with_wait_param("https://discord.com/api/webhooks/1/t?thread_id=5"),
            "https://discord.com/api/webhooks/1/t?thread_id=5&wait=true"
        );
    }
    #[test]
    fn card_segment_renders_text_or_local_image_and_falls_back_to_text() {
        let content = json!({
            "text": "权限管理帮助\n\n[当前上下文]\n当前房间：qq:group/1",
            "segments": [{
                "type": "card",
                "card": {
                    "title": "权限管理帮助",
                    "sections": [{
                        "kind": "fields",
                        "title": "当前上下文",
                        "fields": [{"label": "当前房间", "value": "qq:group/1"}]
                    }]
                }
            }]
        });
        let text = render_content_with_card_mode(
            &content,
            CardRenderMode::Text,
            &CardRenderOptions::default(),
        )
        .unwrap();
        assert!(text.text.contains("当前房间：qq:group/1"));
        assert!(text.media.is_empty());

        let image = render_content_with_card_mode(
            &content,
            CardRenderMode::Image,
            &CardRenderOptions::default(),
        )
        .unwrap();
        assert!(image.text.is_empty());
        assert_eq!(image.media.len(), 1);
        assert!(matches!(image.media[0], MediaSegment::LocalImage { .. }));
        assert!(image.card_fallback_text.contains("权限管理帮助"));

        let mut broken = CardRenderOptions::default();
        broken.magick_bin = Some("/definitely/missing/magick".into());
        let fallback =
            render_content_with_card_mode(&content, CardRenderMode::Image, &broken).unwrap();
        assert!(fallback.media.is_empty());
        assert!(fallback.text.contains("权限管理帮助"));
    }
}
