//! OneBot 11 事件 → CCB 入站形状，以及 CCB 投递 → OneBot 消息段。

use ccb_proto::ids::{RoomId, SenderId};
use ccb_proto::message::MessageRemovalKind;
use ccb_proto::port::{DeliverRequest, InboundEnvelope};
use ccb_proto::profile::SenderProfile;
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedMessage {
    pub envelope: InboundEnvelope,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRemoval {
    pub room_id: RoomId,
    pub native_message_id: String,
    pub kind: MessageRemovalKind,
}

/// 解析 OneBot 11 的群/私聊撤回通知。其他通知返回 `None`。
pub fn parse_removal_event(event: &Value, account: &str) -> Result<Option<ParsedRemoval>, String> {
    if event.get("post_type").and_then(Value::as_str) != Some("notice") {
        return Ok(None);
    }
    let notice_type = event
        .get("notice_type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let target = match notice_type {
        "group_recall" => {
            let target = id_string(event.get("group_id"));
            if target.is_empty() {
                return Err("group_recall missing group_id".into());
            }
            format!("group/{target}")
        }
        "friend_recall" => {
            let target = id_string(event.get("user_id"));
            if target.is_empty() {
                return Err("friend_recall missing user_id".into());
            }
            format!("private/{target}")
        }
        _ => return Ok(None),
    };
    let native_message_id = id_string(event.get("message_id"));
    if native_message_id.is_empty() {
        return Err(format!("{notice_type} missing message_id"));
    }
    Ok(Some(ParsedRemoval {
        room_id: RoomId::new(format!("{account}:{target}")),
        native_message_id,
        kind: MessageRemovalKind::Recalled,
    }))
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
    let (content, reply_to_native_ids) = content_from_onebot(message);
    let sender_profile = sender_profile_from_event(event, message_type);
    Ok(Some(ParsedMessage {
        envelope: InboundEnvelope {
            room_id: RoomId::new(format!("{account}:{message_type}/{target}")),
            sender_id: SenderId::new(sender_id),
            native_message_id,
            content,
            reply_to_native_ids,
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
pub fn content_from_onebot(message: &Value) -> (Value, Vec<String>) {
    let items: Vec<Value> = match message {
        Value::Array(items) => items.clone(),
        Value::String(text) => parse_cq(text),
        _ => Vec::new(),
    };
    let mut segments = Vec::new();
    let mut reply_ids: Vec<String> = Vec::new();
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
                let id = id.trim();
                if id.is_empty() {
                    continue;
                }
                if !reply_ids.iter().any(|existing| existing == id) {
                    reply_ids.push(id.to_string());
                }
            }
            "image" => {
                let url = data
                    .get("url")
                    .or_else(|| data.get("file"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let url = url.trim();
                if ccb_proto::content::validate_media_url(url).is_ok() {
                    segments.push(json!({"type": "image", "url": url}));
                } else {
                    // 没有可用的 http(s) 取回地址时保留平台原始数据，按 opaque 占位降级。
                    segments.push(json!({
                        "type": "opaque",
                        "platform": "qq",
                        "payload": {"type": kind, "data": data.clone()}
                    }));
                }
            }
            "file" => {
                let url = data
                    .get("url")
                    .or_else(|| data.get("file"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim();
                if ccb_proto::content::validate_media_url(url).is_ok() {
                    let mut segment = json!({"type": "file", "url": url});
                    if let Some(name) = data
                        .get("name")
                        .or_else(|| data.get("file_name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                    {
                        segment["name"] = json!(name);
                    }
                    if let Some(size) =
                        data.get("file_size")
                            .or_else(|| data.get("size"))
                            .and_then(|value| {
                                value
                                    .as_u64()
                                    .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
                            })
                    {
                        segment["size"] = json!(size);
                    }
                    segments.push(segment);
                } else {
                    segments.push(json!({
                        "type": "opaque",
                        "platform": "qq",
                        "payload": {"type": kind, "data": data.clone()}
                    }));
                }
            }
            other => {
                segments.push(json!({"type": "opaque", "platform": "qq", "payload": {"type": other, "data": data}}));
            }
        }
    }
    (ccb_proto::content::segments_content(segments), reply_ids)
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

/// 规范内容解析结果：可内联进 `send_*_msg` 的非文件段，以及需要 OneBot 文件上传接口单独发送的文件段。
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedOneBotContent {
    pub segments: Vec<Value>,
    /// 与 `segments` 平行：该 OneBot 段来自 canonical `content.segments` 的下标。
    pub segment_sources: Vec<Option<u32>>,
    pub files: Vec<ccb_proto::content::FileSegment>,
    /// 与 `files` 平行：该文件来自 canonical `content.segments` 的下标。
    pub file_sources: Vec<Option<u32>>,
    pub has_card: bool,
}

/// CCB 规范内容 → OneBot 非文件消息段 + 文件段。
///
/// 文件段不混在正文消息里：OneBot 协议要求文件通过 `upload_group_file`/`upload_private_file`
/// 单独发送，适配器会先发正文/其他段，再逐个上传文件。
pub fn content_to_onebot(content: &Value) -> Result<ParsedOneBotContent, String> {
    content_to_onebot_with_card_mode(
        content,
        ccb_card_render::CardRenderMode::Text,
        &ccb_card_render::CardRenderOptions::default(),
    )
}

pub fn content_to_onebot_with_card_mode(
    content: &Value,
    card_mode: ccb_card_render::CardRenderMode,
    card_options: &ccb_card_render::CardRenderOptions,
) -> Result<ParsedOneBotContent, String> {
    use base64::Engine as _;
    use ccb_proto::content::ContentSegment;
    let parsed = ccb_proto::content::parse_content(content)?;
    let mut segments = Vec::new();
    let mut segment_sources = Vec::new();
    let mut files = Vec::new();
    let mut file_sources = Vec::new();
    let mut has_card = false;
    for (index, segment) in parsed.segments.iter().enumerate() {
        let source = Some(index as u32);
        match segment {
            ContentSegment::File(file) => {
                files.push(file.clone());
                file_sources.push(source);
            }
            ContentSegment::Card(card) => {
                has_card = true;
                let mut rendered = false;
                if card_mode == ccb_card_render::CardRenderMode::Image {
                    match ccb_card_render::render_png(card, card_options) {
                        Ok(bytes) => {
                            let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
                            segments.push(json!({
                                "type": "image",
                                "data": {"file": format!("base64://{encoded}")}
                            }));
                            rendered = true;
                        }
                        Err(error) => {
                            eprintln!(
                                "ccb-adapter-onebot: card image render failed, falling back to text: {error}"
                            );
                        }
                    }
                }
                if !rendered {
                    segments.push(json!({
                        "type": "text",
                        "data": {"text": card.plain_text()}
                    }));
                }
                segment_sources.push(source);
            }
            other => {
                segments.push(segment_to_onebot(other));
                segment_sources.push(source);
            }
        }
    }
    Ok(ParsedOneBotContent {
        segments,
        segment_sources,
        files,
        file_sources,
        has_card,
    })
}

fn segment_to_onebot(segment: &ccb_proto::content::ContentSegment) -> Value {
    use ccb_proto::content::ContentSegment;
    match segment {
        ContentSegment::Text { text } => json!({"type": "text", "data": {"text": text}}),
        ContentSegment::At { target, all } => {
            let qq = if *all { "all" } else { target.as_str() };
            json!({"type": "at", "data": {"qq": qq}})
        }
        ContentSegment::Quote { message_id, .. } => {
            json!({"type": "reply", "data": {"id": message_id}})
        }
        ContentSegment::Image(image) => json!({"type": "image", "data": {"file": image.url}}),
        ContentSegment::Opaque { platform, payload }
            if platform == "qq" && payload.get("type").is_some() =>
        {
            payload.clone()
        }
        // 文件段由调用方单独上传；这里仅作为兜底占位。
        ContentSegment::File(file) => {
            json!({"type": "text", "data": {"text": format!("[文件: {}]", file.display_name())}})
        }
        // 其他平台的 opaque 段与未知段：降级为文本占位，不让整条投递失败。
        other => json!({"type": "text", "data": {"text": other.placeholder_text()}}),
    }
}

/// 投递来源归属文本，由适配器作为独立消息发送。
pub fn attribution_text(request: &DeliverRequest) -> String {
    ccb_proto::port::attribution_text(request)
}

fn split_room(room_id: &RoomId) -> Result<(&str, &str), String> {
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
    Ok((kind, id))
}

/// 房间编号 → OneBot 发送动作与目标参数。
pub fn send_action_for_room(room_id: &RoomId) -> Result<(&'static str, Value), String> {
    let (kind, id) = split_room(room_id)?;
    match kind {
        "group" => Ok(("send_group_msg", json!({"group_id": id}))),
        "private" => Ok(("send_private_msg", json!({"user_id": id}))),
        other => Err(format!("unsupported room kind {other}")),
    }
}

/// 房间编号 → OneBot 合并转发动作与目标参数。
pub fn forward_action_for_room(room_id: &RoomId) -> Result<(&'static str, Value), String> {
    let (kind, id) = split_room(room_id)?;
    match kind {
        "group" => Ok((
            "send_group_forward_msg",
            json!({"group_id": id, "messages": []}),
        )),
        "private" => Ok((
            "send_private_forward_msg",
            json!({"user_id": id, "messages": []}),
        )),
        other => Err(format!("unsupported room kind {other}")),
    }
}

/// 房间编号 → OneBot 文件上传动作与目标参数。
pub fn upload_action_for_room(room_id: &RoomId) -> Result<(&'static str, Value), String> {
    let (kind, id) = split_room(room_id)?;
    match kind {
        "group" => Ok(("upload_group_file", json!({"group_id": id}))),
        "private" => Ok(("upload_private_file", json!({"user_id": id}))),
        other => Err(format!("unsupported room kind {other}")),
    }
}
