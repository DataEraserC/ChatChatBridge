//! OneBot 11 事件 → CCB 入站形状，以及 CCB 投递 → OneBot 消息段。

use ccb_proto::ids::{RoomId, SenderId};
use ccb_proto::port::{DeliverRequest, InboundEnvelope};
use ccb_proto::profile::SenderProfile;
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedMessage {
    pub envelope: InboundEnvelope,
}

/// 解析 OneBot 11 上报事件。非房间消息（心跳、自己消息、通知）返回 `None`。
///
/// 房间编号：`<account>:group/<群号>` / `<account>:private/<对方号>`。
pub fn parse_event(event: &Value, account: &str) -> Result<Option<ParsedMessage>, String> {
    match event.get("post_type").and_then(Value::as_str) {
        Some("message") => {}
        _ => return Ok(None),
    }
    let self_id = id_string(event.get("self_id"));
    let sender_id = id_string(event.get("user_id"));
    if sender_id.is_empty() {
        return Err("message event missing user_id".into());
    }
    if !self_id.is_empty() && sender_id == self_id {
        return Ok(None);
    }
    let message_type = event
        .get("message_type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let target = match message_type {
        "group" => id_string(event.get("group_id")),
        "private" => sender_id.clone(),
        other => return Err(format!("unsupported message_type {other}")),
    };
    if target.is_empty() {
        return Err("message event missing group_id".into());
    }
    let native_message_id = id_string(event.get("message_id"));
    let message = event
        .get("message")
        .or_else(|| event.get("raw_message"))
        .unwrap_or(&Value::Null);
    let (content, reply_to_native_id) = content_from_onebot(message);
    let sender_profile = sender_profile_from_event(event, message_type);
    Ok(Some(ParsedMessage {
        envelope: InboundEnvelope {
            room_id: RoomId::new(format!("{account}:{message_type}/{target}")),
            sender_id: SenderId::new(sender_id),
            native_message_id,
            content,
            reply_to_native_id,
            origin_bridge_id: None,
            sender_profile,
        },
    }))
}

fn sender_profile_from_event(event: &Value, message_type: &str) -> Option<SenderProfile> {
    let sender = event.get("sender")?;
    let nickname = non_empty_string(sender.get("nickname"));
    let card = if message_type == "group" {
        non_empty_string(sender.get("card"))
    } else {
        None
    };
    if nickname.is_none() && card.is_none() {
        return None;
    }
    Some(SenderProfile {
        nickname,
        card,
        avatar: None,
    })
}

fn non_empty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn id_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// OneBot 消息（段数组或 CQ 串）→ canonical `{text, segments}`。
pub fn content_from_onebot(message: &Value) -> (Value, Option<String>) {
    let items: Vec<Value> = match message {
        Value::Array(items) => items.clone(),
        Value::String(text) => parse_cq(text),
        _ => Vec::new(),
    };
    let mut text = String::new();
    let mut segments = Vec::new();
    let mut reply_to = None;
    for item in items {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
        let data = item.get("data").cloned().unwrap_or(Value::Null);
        let field = |key: &str| {
            data.get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        match kind {
            "text" => {
                let t = field("text");
                text.push_str(&t);
                segments.push(json!({"type": "text", "text": t}));
            }
            "at" => {
                let qq = field("qq");
                let all = qq == "all";
                segments
                    .push(json!({"type": "at", "target": if all { "" } else { &qq }, "all": all}));
            }
            "reply" => {
                let id = field("id");
                if reply_to.is_none() && !id.is_empty() {
                    reply_to = Some(id.clone());
                }
                segments.push(json!({"type": "quote", "message_id": id}));
            }
            "image" => {
                let url = data
                    .get("url")
                    .or_else(|| data.get("file"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                segments.push(json!({"type": "image", "url": url}));
            }
            other => {
                segments.push(json!({"type": "opaque", "platform": "qq", "payload": {"type": other, "data": data}}));
            }
        }
    }
    (json!({"text": text, "segments": segments}), reply_to)
}

fn parse_cq(text: &str) -> Vec<Value> {
    let mut items = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("[CQ:") {
        let (before, marked) = rest.split_at(start);
        if !before.is_empty() {
            items.push(json!({"type": "text", "data": {"text": unescape_cq(before)}}));
        }
        let body_and_rest = &marked[4..];
        let Some(end) = body_and_rest.find(']') else {
            items.push(json!({"type": "text", "data": {"text": unescape_cq(marked)}}));
            return items;
        };
        let body = &body_and_rest[..end];
        let (kind, params) = match body.split_once(',') {
            Some((k, p)) => (k.trim(), Some(p)),
            None => (body.trim(), None),
        };
        let mut data = serde_json::Map::new();
        if let Some(params) = params {
            for pair in params.split(',') {
                if let Some((key, value)) = pair.split_once('=') {
                    data.insert(key.trim().to_string(), json!(unescape_cq(value)));
                }
            }
        }
        items.push(json!({"type": kind, "data": Value::Object(data)}));
        rest = &body_and_rest[end + 1..];
    }
    if !rest.is_empty() {
        items.push(json!({"type": "text", "data": {"text": unescape_cq(rest)}}));
    }
    items
}

fn unescape_cq(text: &str) -> String {
    text.replace("&#91;", "[")
        .replace("&#93;", "]")
        .replace("&#44;", ",")
        .replace("&amp;", "&")
}

/// CCB 规范内容 → OneBot 消息段数组。
pub fn content_to_onebot(content: &Value) -> Result<Vec<Value>, String> {
    if let Some(text) = content.as_str() {
        return Ok(vec![json!({"type": "text", "data": {"text": text}})]);
    }
    let object = content
        .as_object()
        .ok_or_else(|| "rendered content must be object or string".to_string())?;
    if let Some(segments) = object.get("segments").and_then(Value::as_array) {
        if segments.is_empty() {
            return Err("segments must not be empty".into());
        }
        return segments.iter().map(neutral_segment_to_onebot).collect();
    }
    let text = object
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| "rendered content requires text or segments".to_string())?;
    Ok(vec![json!({"type": "text", "data": {"text": text}})])
}

/// CCB 投递 → OneBot 消息段：在内容前加上逻辑来源归属。
pub fn render_delivery(request: &DeliverRequest) -> Result<Vec<Value>, String> {
    let mut segments = content_to_onebot(&request.content)?;
    let room = display_side(
        request.origin_room_name.as_deref(),
        request.origin_room_id.as_str(),
    );
    let sender = display_side(request.sender_name.as_deref(), &request.speaker);
    let attribution = format!(
        "[{room}/{sender}]{} ",
        merged_suffix(&request.merged_room_ids)
    );
    if let Some(segment) = segments
        .iter_mut()
        .find(|segment| segment.get("type").and_then(Value::as_str) == Some("text"))
        && let Some(data) = segment.get_mut("data").and_then(Value::as_object_mut)
    {
        let text = data
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        data.insert("text".into(), Value::String(format!("{attribution}{text}")));
        return Ok(segments);
    }
    segments.insert(0, json!({"type": "text", "data": {"text": attribution}}));
    Ok(segments)
}

fn display_side(name: Option<&str>, id: &str) -> String {
    match name.map(str::trim).filter(|value| !value.is_empty()) {
        Some(name) => format!("{name}({id})"),
        None => format!("({id})"),
    }
}

/// 同一次投递属于多个 MergedRoom 时追加 `@M1,M2`；唯一时不显示。
fn merged_suffix(ids: &[ccb_proto::ids::MergedRoomId]) -> String {
    if ids.len() < 2 {
        return String::new();
    }
    let names: Vec<&str> = ids.iter().map(|id| id.as_str()).collect();
    format!("@{}", names.join(","))
}

fn neutral_segment_to_onebot(segment: &Value) -> Result<Value, String> {
    let kind = segment
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "segment missing type".to_string())?;
    let field = |key: &str| {
        segment
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Ok(match kind {
        "text" => json!({"type": "text", "data": {"text": field("text")}}),
        "at" => {
            let all = segment.get("all").and_then(Value::as_bool).unwrap_or(false);
            let qq = if all {
                "all".to_string()
            } else {
                field("target")
            };
            json!({"type": "at", "data": {"qq": qq}})
        }
        "quote" => json!({"type": "reply", "data": {"id": field("message_id")}}),
        "image" => json!({"type": "image", "data": {"file": field("url")}}),
        "opaque" if field("platform") == "qq" => segment
            .get("payload")
            .cloned()
            .ok_or_else(|| "opaque segment missing payload".to_string())?,
        other => return Err(format!("unsupported segment type {other}")),
    })
}

/// 房间编号 → OneBot 发送动作与目标参数。
pub fn send_action_for_room(room_id: &RoomId) -> Result<(&'static str, Value), String> {
    let raw = room_id.as_str();
    let (_, rest) = raw
        .split_once(':')
        .ok_or_else(|| format!("room {raw} missing account prefix"))?;
    let (kind, id) = rest
        .split_once('/')
        .ok_or_else(|| format!("room {raw} missing group/private path"))?;
    if id.is_empty() {
        return Err(format!("room {raw} missing target id"));
    }
    match kind {
        "group" => Ok(("send_group_msg", json!({"group_id": id}))),
        "private" => Ok(("send_private_msg", json!({"user_id": id}))),
        other => Err(format!("unsupported room kind {other}")),
    }
}
