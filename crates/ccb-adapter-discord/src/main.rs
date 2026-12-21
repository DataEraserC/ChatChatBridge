//! Discord Webhook 示例适配器（仅出站）：演示每条消息可独立设置昵称与头像。
//!
//! 网关投递的 `DeliverRequest` 只带逻辑来源与资料快照，本适配器负责把它映射为
//! Discord Webhook 的 `username` / `avatar_url` / `content`，core 不需要平台分支。
//! 示例不读取频道消息、不持久化状态；Webhook URL 只从环境变量读取。

use ccb_proto::adapter_wire::{ADAPTER_WIRE_VERSION, AdapterToHost, HostToAdapter, WireResult};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{AdapterId, RoomId};
use ccb_proto::port::{DeliverOutcome, DeliverRequest, PortError};
use ccb_proto::room::Room;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::time::Duration;

const WEBHOOK_URL_ENV: &str = "CCB_DISCORD_WEBHOOK_URL";
const CONTENT_LIMIT: usize = 2000;
const USERNAME_LIMIT: usize = 80;
const MAX_RESPONSE_BYTES: u64 = 64 * 1024;
const DEFAULT_TIMEOUT_MS: u64 = 10_000;

#[derive(Debug, Clone)]
struct Config {
    adapter_id: String,
    rooms: Vec<String>,
    avatar_url_template: Option<String>,
    webhook_url: String,
    timeout: Duration,
}

impl Config {
    fn parse(
        args: impl IntoIterator<Item = String>,
        webhook_url: impl FnOnce() -> Option<String>,
    ) -> Result<Self, String> {
        let mut adapter_id = "discord".to_string();
        let mut rooms: Option<Vec<String>> = None;
        let mut avatar_url_template = None;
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
        if !webhook_url.starts_with("https://") && !webhook_url.starts_with("http://") {
            return Err(format!("{WEBHOOK_URL_ENV} must be an http or https URL"));
        }
        Ok(Self {
            adapter_id,
            rooms,
            avatar_url_template,
            webhook_url,
            timeout: Duration::from_millis(timeout_ms),
        })
    }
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
    let config = Config::parse(std::env::args().skip(1), || {
        std::env::var(WEBHOOK_URL_ENV).ok()
    })?;
    let adapter_id = AdapterId::new(config.adapter_id.clone());
    let rooms = config
        .rooms
        .iter()
        .map(|room| Room::new(RoomId::new(room.clone()), adapter_id.clone()))
        .collect::<Vec<_>>();
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(config.timeout))
            .http_status_as_error(false)
            .build(),
    );

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());
    send(
        &mut writer,
        &AdapterToHost::Register {
            version: ADAPTER_WIRE_VERSION,
            adapter_id,
            rooms,
            senders: Vec::new(),
            room_profiles: Vec::new(),
        },
    )?;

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
            .map_err(|error| format!("decode host message: {error}"))?;
        match message {
            HostToAdapter::Deliver {
                request_id,
                request,
            } => {
                let result = match deliver(&agent, &config, request) {
                    Ok(outcome) => WireResult::Ok { value: outcome },
                    Err(error) => WireResult::Err { error },
                };
                send(
                    &mut writer,
                    &AdapterToHost::DeliverResult { request_id, result },
                )?;
            }
            HostToAdapter::IngestResult { .. } => {}
            HostToAdapter::Shutdown => break,
        }
    }
    Ok(())
}

/// 把逻辑投递请求映射为 Discord Webhook JSON；示例只接受文本/提及段。
fn webhook_payload(
    request: &DeliverRequest,
    avatar_url_template: Option<&str>,
) -> Result<Value, String> {
    let body = content_text(&request.content)?;
    let room = display_side(
        request.origin_room_name.as_deref(),
        request.origin_room_id.as_str(),
    );
    let sender = display_side(request.sender_name.as_deref(), &request.speaker);
    // 来源归属放到消息末尾并做成剧透；可见位置留给发送者昵称与头像。
    let attribution = spoiler(&format!(
        "[{room}/{sender}]{}",
        merged_suffix(&request.merged_room_ids)
    ));
    let budget = CONTENT_LIMIT.saturating_sub(attribution.chars().count() + 1);
    let body = truncate_chars(body.trim_end(), budget);
    let content = if body.is_empty() {
        attribution
    } else {
        format!("{body} {attribution}")
    };
    let name = sanitize_username(
        request.sender_name.as_deref().unwrap_or_default(),
        &request.speaker,
    );
    let mut payload = json!({
        "username": name,
        "content": truncate_chars(&content, CONTENT_LIMIT),
    });
    if let Some(url) = avatar_url(avatar_url_template, request) {
        payload["avatar_url"] = json!(url);
    }
    Ok(payload)
}

fn content_text(content: &Value) -> Result<String, String> {
    if let Some(text) = content.as_str() {
        return Ok(text.to_string());
    }
    let object = content
        .as_object()
        .ok_or_else(|| "content must be string or object".to_string())?;
    if let Some(segments) = object.get("segments").and_then(Value::as_array) {
        if segments.is_empty() {
            return Err("segments must not be empty".into());
        }
        let mut out = String::new();
        for segment in segments {
            let kind = segment
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| "segment missing type".to_string())?;
            match kind {
                "text" => out.push_str(
                    segment
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                ),
                "at" => {
                    let target = if segment.get("all").and_then(Value::as_bool) == Some(true) {
                        "everyone".to_string()
                    } else {
                        segment
                            .get("target")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string()
                    };
                    out.push('@');
                    out.push_str(&target);
                }
                other => return Err(format!("unsupported segment type {other}")),
            }
        }
        return Ok(out);
    }
    object
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "content requires text or segments".to_string())
}

fn display_side(name: Option<&str>, id: &str) -> String {
    match name.map(str::trim).filter(|value| !value.is_empty()) {
        Some(name) => format!("{name}({id})"),
        None => format!("({id})"),
    }
}

fn avatar_url(template: Option<&str>, request: &DeliverRequest) -> Option<String> {
    let template = template.map(str::trim).filter(|value| !value.is_empty())?;
    let avatar = request.sender_avatar.as_ref()?;
    Some(
        template
            .replace("{sender_id}", &request.speaker)
            .replace("{avatar_hash}", &avatar.hash)
            .replace("{avatar_media_type}", &avatar.media_type),
    )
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

/// 同一次投递属于多个 MergedRoom 时追加 `@M1,M2`；唯一时不显示。
fn merged_suffix(ids: &[ccb_proto::ids::MergedRoomId]) -> String {
    if ids.len() < 2 {
        return String::new();
    }
    let names: Vec<&str> = ids.iter().map(|id| id.as_str()).collect();
    format!("@{}", names.join(","))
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

fn deliver(
    agent: &ureq::Agent,
    config: &Config,
    request: DeliverRequest,
) -> Result<DeliverOutcome, PortError> {
    let payload =
        webhook_payload(&request, config.avatar_url_template.as_deref()).map_err(|message| {
            PortError {
                code: ErrorCode::InvalidArgument,
                message,
                retryable: false,
            }
        })?;
    let body = serde_json::to_string(&payload).map_err(|error| PortError {
        code: ErrorCode::Internal,
        message: format!("encode discord webhook payload: {error}"),
        retryable: false,
    })?;
    let url = with_wait_param(&config.webhook_url);
    let response = agent
        .post(&url)
        .header("Content-Type", "application/json")
        .send(body);
    let mut response = match response {
        Ok(response) => response,
        Err(_) => {
            return Ok(DeliverOutcome::Unknown {
                error: Some("discord webhook request failed; delivery may have happened".into()),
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
        return Ok(DeliverOutcome::Failed { error, retryable });
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .read_to_string();
    let Ok(body) = body else {
        return Ok(DeliverOutcome::Unknown {
            error: Some("discord webhook accepted but response body unreadable".into()),
        });
    };
    match serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| value.get("id").and_then(Value::as_str).map(str::to_string))
        .filter(|id| !id.is_empty())
    {
        Some(id) => Ok(DeliverOutcome::Sent { native_id: id }),
        None => Ok(DeliverOutcome::Unknown {
            error: Some("discord webhook accepted but returned no message id".into()),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ccb_proto::ids::MessageId;
    use ccb_proto::profile::AvatarRef;

    fn request(sender_name: Option<&str>, speaker: &str) -> DeliverRequest {
        DeliverRequest {
            message_id: MessageId::new("msg-1"),
            target_room_id: RoomId::new("discord:channel/1"),
            origin_room_id: RoomId::new("qq:group/100"),
            speaker: speaker.to_string(),
            content: json!({"text": "hello"}),
            origin_room_name: Some("Room A".into()),
            origin_room_avatar: None,
            sender_name: sender_name.map(str::to_string),
            sender_avatar: None,
            merged_room_ids: Vec::new(),
        }
    }

    #[test]
    fn payload_sets_username_and_attribution_per_message() {
        let first = webhook_payload(&request(Some("Alice"), "u1"), None).unwrap();
        let second = webhook_payload(&request(Some("Bob"), "u2"), None).unwrap();
        assert_eq!(first["username"], "Alice");
        assert_eq!(second["username"], "Bob");
        assert_eq!(
            first["content"],
            "hello ||[Room A(qq:group/100)/Alice(u1)]||"
        );
        assert_eq!(
            second["content"],
            "hello ||[Room A(qq:group/100)/Bob(u2)]||"
        );
        assert!(first.get("avatar_url").is_none());
    }

    #[test]
    fn payload_sanitizes_username_for_discord() {
        let payload = webhook_payload(&request(Some("\u{202d}"), "42"), None).unwrap();
        assert_eq!(payload["username"], "42");
        let payload = webhook_payload(&request(Some("a@b#c:d`e"), "42"), None).unwrap();
        assert_eq!(payload["username"], "abcde");
        let payload = webhook_payload(&request(Some("discord bot"), "42"), None).unwrap();
        assert_eq!(payload["username"], "42");
    }

    #[test]
    fn payload_falls_back_to_ids_when_names_missing() {
        let mut req = request(None, "u1");
        req.origin_room_name = None;
        let payload = webhook_payload(&req, None).unwrap();
        assert_eq!(payload["username"], "u1");
        assert_eq!(payload["content"], "hello ||[(qq:group/100)/(u1)]||");
    }

    #[test]
    fn payload_suffixes_only_shared_merged_rooms() {
        let mut req = request(Some("Alice"), "u1");
        req.merged_room_ids = vec![
            ccb_proto::ids::MergedRoomId::new("M1"),
            ccb_proto::ids::MergedRoomId::new("M2"),
        ];
        let payload = webhook_payload(&req, None).unwrap();
        assert_eq!(
            payload["content"],
            "hello ||[Room A(qq:group/100)/Alice(u1)]@M1,M2||"
        );
        req.merged_room_ids = vec![ccb_proto::ids::MergedRoomId::new("M1")];
        let payload = webhook_payload(&req, None).unwrap();
        assert_eq!(
            payload["content"],
            "hello ||[Room A(qq:group/100)/Alice(u1)]||"
        );
    }

    #[test]
    fn payload_spoiler_attribution_closes_after_body() {
        let mut req = request(Some("Alice"), "u1");
        req.origin_room_name = Some("Room | A".into());
        req.content = json!({"text": ""});
        let payload = webhook_payload(&req, None).unwrap();
        assert_eq!(
            payload["content"],
            "||[Room ｜ A(qq:group/100)/Alice(u1)]||"
        );
        req.content = json!({"text": "hi"});
        let payload = webhook_payload(&req, None).unwrap();
        assert_eq!(
            payload["content"],
            "hi ||[Room ｜ A(qq:group/100)/Alice(u1)]||"
        );
    }

    #[test]
    fn payload_maps_avatar_ref_through_template() {
        let mut req = request(Some("Alice"), "42");
        req.sender_avatar = Some(AvatarRef {
            hash: "abc123".into(),
            media_type: "image/png".into(),
        });
        let payload = webhook_payload(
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
            webhook_payload(&req, template)
                .unwrap()
                .get("avatar_url")
                .is_none()
        );
        req.sender_avatar = Some(AvatarRef {
            hash: "abc".into(),
            media_type: "image/png".into(),
        });
        assert!(
            webhook_payload(&req, None)
                .unwrap()
                .get("avatar_url")
                .is_none()
        );
    }

    #[test]
    fn payload_renders_text_segments_and_mentions() {
        let mut req = request(Some("Alice"), "42");
        req.content = json!({"segments": [
            {"type": "text", "text": "hi "},
            {"type": "at", "target": "7"},
            {"type": "text", "text": " all"},
            {"type": "at", "all": true}
        ]});
        let payload = webhook_payload(&req, None).unwrap();
        assert_eq!(
            "hi @7 all@everyone ||[Room A(qq:group/100)/Alice(42)]||",
            payload["content"]
        );
    }

    #[test]
    fn payload_rejects_unsupported_content() {
        let mut req = request(Some("Alice"), "42");
        req.content = json!({"segments": [{"type": "image", "url": "https://x"}]});
        assert!(webhook_payload(&req, None).is_err());
    }

    #[test]
    fn payload_truncates_to_discord_limits() {
        let mut req = request(Some(&"名".repeat(120)), "42");
        req.content = json!({"text": "x".repeat(2500)});
        let payload = webhook_payload(&req, None).unwrap();
        assert_eq!(
            payload["username"].as_str().unwrap().chars().count(),
            USERNAME_LIMIT
        );
        assert_eq!(
            payload["content"].as_str().unwrap().chars().count(),
            CONTENT_LIMIT
        );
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
            ]),
            || Some("https://example.test/hook".into()),
        )
        .unwrap();
        assert_eq!(config.adapter_id, "discord");
        assert_eq!(config.rooms, ["discord:channel/1", "discord:channel/2"]);
        assert_eq!(config.timeout, Duration::from_millis(2500));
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
}
