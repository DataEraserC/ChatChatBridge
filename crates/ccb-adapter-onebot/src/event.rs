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
            "file" | "video" => {
                let url = data
                    .get("url")
                    .or_else(|| data.get("file"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim();
                if ccb_proto::content::validate_media_url(url).is_ok() {
                    let mut segment = json!({"type": "file", "url": url});
                    let mut name = data
                        .get("name")
                        .or_else(|| data.get("file_name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_string);
                    if kind == "video" && name.is_none() {
                        let raw_file = field("file");
                        let candidate = if raw_file.starts_with("http://")
                            || raw_file.starts_with("https://")
                        {
                            String::new()
                        } else {
                            raw_file
                                .rsplit(['/', '\\'])
                                .next()
                                .unwrap_or_default()
                                .to_string()
                        };
                        name = Some(if candidate.is_empty() {
                            "video.mp4".into()
                        } else {
                            candidate
                        });
                    }
                    if let Some(name) = name.as_deref() {
                        segment["name"] = json!(name);
                    }
                    if kind == "video" {
                        let lower = name.as_deref().unwrap_or("video.mp4").to_ascii_lowercase();
                        let mime = if lower.ends_with(".webm") {
                            "video/webm"
                        } else if lower.ends_with(".mov") {
                            "video/quicktime"
                        } else if lower.ends_with(".mkv") {
                            "video/x-matroska"
                        } else {
                            "video/mp4"
                        };
                        segment["mime"] = json!(mime);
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
            "forward" => {
                let messages = item
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .filter(|messages| !messages.is_empty());
                if let Some(messages) = messages {
                    segments.push(json!({"type": "forward", "messages": messages}));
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

const MAX_ONEBOT_FORWARD_DEPTH: usize = 4;

/// 将入站事件里的 OneBot `forward` 段通过 `get_forward_msg` 展开为 canonical `forward` 段。
/// 取回失败或超出嵌套深度时保留原段，后续仍按 opaque 占位降级，不丢消息。
pub fn expand_onebot_forwards<F>(event: &mut Value, mut fetch: F)
where
    F: FnMut(&str) -> Result<Value, String>,
{
    let Some(message) = event.get("message").cloned() else {
        return;
    };
    let items = match message {
        Value::Array(items) => items,
        Value::String(text) => parse_cq(&text),
        _ => return,
    };
    let resolved = resolve_forward_items(items, &mut fetch, 0);
    event["message"] = Value::Array(resolved);
}

fn resolve_forward_items<F>(items: Vec<Value>, fetch: &mut F, depth: usize) -> Vec<Value>
where
    F: FnMut(&str) -> Result<Value, String>,
{
    items
        .into_iter()
        .map(|item| {
            if depth < MAX_ONEBOT_FORWARD_DEPTH
                && item.get("type").and_then(Value::as_str) == Some("forward")
            {
                let id = item
                    .pointer("/data/id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                if !id.is_empty() {
                    match fetch(id) {
                        Ok(data) => {
                            let messages = forward_messages_from_data(&data, fetch, depth + 1);
                            if !messages.is_empty() {
                                return json!({"type": "forward", "messages": messages});
                            }
                        }
                        Err(error) => {
                            eprintln!("ccb-adapter-onebot: get_forward_msg {id} failed: {error}");
                        }
                    }
                }
            }
            item
        })
        .collect()
}

fn forward_messages_from_data<F>(data: &Value, fetch: &mut F, depth: usize) -> Vec<Value>
where
    F: FnMut(&str) -> Result<Value, String>,
{
    let Some(nodes) = data
        .get("messages")
        .or_else(|| data.get("message"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    for node in nodes {
        let Some((sender_name, sender_id, message)) = forward_node_parts(node) else {
            continue;
        };
        let items = match message {
            Value::Array(items) => items.clone(),
            Value::String(text) => parse_cq(&text),
            _ => Vec::new(),
        };
        if items.is_empty() {
            continue;
        }
        let items = resolve_forward_items(items, fetch, depth);
        let (content, _) = content_from_onebot(&Value::Array(items));
        let mut message = serde_json::Map::new();
        if let Some(name) = sender_name {
            message.insert("sender_name".into(), Value::String(name));
        }
        if let Some(id) = sender_id {
            message.insert("sender_id".into(), Value::String(id));
        }
        message.insert("content".into(), content);
        messages.push(Value::Object(message));
    }
    messages
}

fn forward_node_parts(node: &Value) -> Option<(Option<String>, Option<String>, Value)> {
    if node.get("type").and_then(Value::as_str) == Some("node") {
        let data = node.get("data")?;
        let sender_name = ["nickname", "name"]
            .iter()
            .find_map(|key| nonempty_str(data.get(*key)));
        let sender_id = ["user_id", "uin", "id"]
            .iter()
            .find_map(|key| scalar_id(data.get(*key)));
        let message = data
            .get("message")
            .or_else(|| data.get("content"))
            .cloned()?;
        return Some((sender_name, sender_id, message));
    }
    let sender = node.get("sender");
    let sender_name = sender
        .and_then(|sender| nonempty_str(sender.get("card")))
        .or_else(|| sender.and_then(|sender| nonempty_str(sender.get("nickname"))))
        .or_else(|| nonempty_str(node.get("nickname")))
        .or_else(|| nonempty_str(node.get("name")));
    let sender_id = sender
        .and_then(|sender| scalar_id(sender.get("user_id")))
        .or_else(|| scalar_id(node.get("user_id")))
        .or_else(|| scalar_id(node.get("uin")));
    let message = node
        .get("message")
        .or_else(|| node.get("raw_message"))
        .cloned()?;
    Some((sender_name, sender_id, message))
}

fn nonempty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn scalar_id(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(value)) => {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_string())
        }
        Some(Value::Number(value)) => Some(value.to_string()),
        _ => None,
    }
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

/// OneBot / QQ 侧把数字目标按 JavaScript `Number` 处理；超过安全整数范围的 ID
/// （例如广播过来的 Discord snowflake）不能作为原生 `at` 段发送。
const ONEBOT_MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

fn is_safe_qq_at_target(target: &str) -> bool {
    !target.is_empty()
        && target.chars().all(|ch| ch.is_ascii_digit())
        && target
            .parse::<u64>()
            .is_ok_and(|id| id > 0 && id <= ONEBOT_MAX_SAFE_INTEGER)
}

fn segment_to_onebot(segment: &ccb_proto::content::ContentSegment) -> Value {
    use ccb_proto::content::ContentSegment;
    match segment {
        ContentSegment::Text { text } => json!({"type": "text", "data": {"text": text}}),
        ContentSegment::At { target, all } => {
            if *all {
                json!({"type": "at", "data": {"qq": "all"}})
            } else if is_safe_qq_at_target(target) {
                json!({"type": "at", "data": {"qq": target}})
            } else {
                // 跨平台广播过来的 @ 目标不属于 QQ 值域，降级为纯文本，避免 OneBot 拒绝整条消息。
                json!({"type": "text", "data": {"text": format!("@{target}")}})
            }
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

/// canonical `forward` → OneBot 合并转发 `node` 列表（QQ 原生 merge-forward）。
///
/// 节点正文继续保留文本/图片/文件段；嵌套 `forward`、引用、opaque 与未知段在节点内降级为文本占位，
/// 避免依赖 OneBot/QQ 对嵌套合并转发的非标准支持。
pub fn forward_to_onebot_nodes(
    forward: &ccb_proto::content::Forward,
    default_name: &str,
    default_uin: &str,
) -> Vec<Value> {
    use ccb_proto::content::ContentSegment;
    let mut nodes = Vec::new();
    for message in &forward.messages {
        let name = message
            .sender_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(default_name);
        let uin = message
            .sender_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty() && id.chars().all(|ch| ch.is_ascii_digit()))
            .unwrap_or(default_uin);
        // QQ 合并转发限制：一个 node 只能承载一个媒体元素（私聊还限制 file 数量）；
        // 因此图片、视频、meta 文件分别拆成独立的同发送者 node，避免客户端只显示其中一项。
        let mut chunks: Vec<Vec<Value>> = vec![Vec::new()];
        let mut chunk_has_media = false;
        for segment in &message.content.segments {
            let is_media = matches!(segment, ContentSegment::Image(_) | ContentSegment::File(_));
            if is_media && chunk_has_media {
                chunks.push(Vec::new());
                chunk_has_media = false;
            }
            let value = match segment {
                ContentSegment::Text { .. }
                | ContentSegment::At { .. }
                | ContentSegment::Image(_) => segment_to_onebot(segment),
                ContentSegment::File(file) => json!({
                    "type": "file",
                    "data": {
                        "file": file.source(),
                        "name": file.display_name()
                    }
                }),
                ContentSegment::Card(card) => json!({
                    "type": "text",
                    "data": {"text": card.plain_text()}
                }),
                other => json!({
                    "type": "text",
                    "data": {"text": other.placeholder_text()}
                }),
            };
            if is_media {
                chunk_has_media = true;
            }
            if let Some(chunk) = chunks.last_mut() {
                chunk.push(value);
            }
        }
        for mut content in chunks {
            if content.is_empty() {
                content.push(json!({"type": "text", "data": {"text": "[空消息]"}}));
            }
            nodes.push(json!({
                "type": "node",
                "data": {
                    "name": name,
                    "uin": uin,
                    "content": content
                }
            }));
        }
    }
    nodes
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_forward_segment_into_canonical_forward_messages() {
        let mut event = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 1770747317,
            "user_id": 323622442,
            "group_id": 1093015329,
            "message_id": 2470,
            "message": [{"type": "forward", "data": {"id": "fid-1"}}]
        });
        expand_onebot_forwards(&mut event, |id| {
            assert_eq!(id, "fid-1");
            Ok(json!({
                "messages": [
                    {
                        "sender": {"user_id": 1094950020, "nickname": "豆包"},
                        "message": [
                            {"type": "text", "data": {"text": "第一段"}},
                            {"type": "image", "data": {"url": "https://example.com/a.png"}}
                        ]
                    },
                    {
                        "type": "node",
                        "data": {
                            "user_id": 323622442,
                            "nickname": "测试用户",
                            "content": [{"type": "text", "data": {"text": "第二段"}}]
                        }
                    }
                ]
            }))
        });
        let parsed = parse_event(&event, "1770747317").unwrap().unwrap();
        let segments = parsed.envelope.content["segments"].as_array().unwrap();
        assert_eq!(segments.len(), 1);
        let forward = &segments[0];
        assert_eq!(forward["type"], "forward");
        let messages = forward["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["sender_name"], "豆包");
        assert_eq!(messages[0]["sender_id"], "1094950020");
        assert_eq!(
            messages[0]["content"]["segments"][1]["url"],
            "https://example.com/a.png"
        );
        assert_eq!(messages[1]["sender_name"], "测试用户");
        assert_eq!(messages[1]["sender_id"], "323622442");
        assert_eq!(messages[1]["content"]["text"], "第二段");
        let rendered = ccb_proto::content::render_text(&parsed.envelope.content);
        assert!(rendered.starts_with("[合并转发]\n1. 豆包: 第一段[图片: "));
        assert!(rendered.contains("\n2. 测试用户: 第二段"));
        assert!(!rendered.contains("qq 消息段: forward"));
    }

    #[test]
    fn forward_fetch_failure_keeps_opaque_placeholder() {
        let mut event = json!({
            "post_type": "message",
            "message_type": "private",
            "self_id": 1770747317,
            "user_id": 323622442,
            "message_id": 2471,
            "message": [{"type": "forward", "data": {"id": "missing"}}]
        });
        expand_onebot_forwards(&mut event, |_| Err("not found".into()));
        let parsed = parse_event(&event, "1770747317").unwrap().unwrap();
        let rendered = ccb_proto::content::render_text(&parsed.envelope.content);
        assert_eq!(rendered, "[qq 消息段: forward]");
    }

    #[test]
    fn forward_to_onebot_nodes_splits_nodes_with_multiple_files() {
        let content = json!({
            "text": "",
            "segments": [{
                "type": "forward",
                "messages": [{
                    "sender_name": "豆包",
                    "sender_id": "1094950020",
                    "content": {
                        "text": "附件",
                        "segments": [
                            {"type": "text", "text": "附件"},
                            {"type": "image", "url": "https://example.com/card.png"},
                            {"type": "file", "url": "https://example.com/video.mp4", "name": "video.mp4"},
                            {"type": "file", "url": "https://example.com/meta.json", "name": "meta.json"},
                            {"type": "text", "text": "（尾注）"}
                        ]
                    }
                }]
            }]
        });
        let parsed = ccb_proto::content::parse_content(&content).unwrap();
        let ccb_proto::content::ContentSegment::Forward(forward) = &parsed.segments[0] else {
            panic!("expected forward");
        };
        let nodes = forward_to_onebot_nodes(forward, "CCB", "10000");
        assert_eq!(nodes.len(), 3);
        let first = nodes[0]["data"]["content"].as_array().unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(first[1]["type"], "image");
        let second = nodes[1]["data"]["content"].as_array().unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0]["data"]["name"], "video.mp4");
        let third = nodes[2]["data"]["content"].as_array().unwrap();
        assert_eq!(third[0]["data"]["name"], "meta.json");
        assert_eq!(third[1]["data"]["text"], "（尾注）");
        assert_eq!(nodes[0]["data"]["name"], nodes[1]["data"]["name"]);
        assert_eq!(nodes[1]["data"]["name"], nodes[2]["data"]["name"]);
    }

    #[test]
    fn forward_to_onebot_nodes_preserves_media_and_degrades_nested_forward() {
        let content = json!({
            "text": "",
            "segments": [{
                "type": "forward",
                "messages": [
                    {
                        "sender_name": "豆包",
                        "sender_id": "1094950020",
                        "content": {
                            "text": "图片",
                            "segments": [
                                {"type": "text", "text": "图片"},
                                {"type": "image", "url": "https://example.com/a.png"}
                            ]
                        }
                    },
                    {
                        "sender_name": "用户",
                        "sender_id": "323622442",
                        "content": {
                            "text": "文件",
                            "segments": [
                                {"type": "text", "text": "文件"},
                                {"type": "file", "url": "https://example.com/a.mp4", "name": "a.mp4"}
                            ]
                        }
                    },
                    {
                        "sender_name": "嵌套",
                        "content": {
                            "text": "",
                            "segments": [{
                                "type": "forward",
                                "messages": [{
                                    "sender_name": "内层",
                                    "content": {
                                        "text": "内层",
                                        "segments": [{"type": "text", "text": "内层"}]
                                    }
                                }]
                            }]
                        }
                    }
                ]
            }]
        });
        let parsed = ccb_proto::content::parse_content(&content).unwrap();
        let ccb_proto::content::ContentSegment::Forward(forward) = &parsed.segments[0] else {
            panic!("expected forward");
        };
        let nodes = forward_to_onebot_nodes(forward, "CCB", "10000");
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes[0]["data"]["name"], "豆包");
        assert_eq!(nodes[0]["data"]["uin"], "1094950020");
        assert_eq!(
            nodes[0]["data"]["content"][1],
            json!({"type": "image", "data": {"file": "https://example.com/a.png"}})
        );
        assert_eq!(
            nodes[1]["data"]["content"][1],
            json!({"type": "file", "data": {"file": "https://example.com/a.mp4", "name": "a.mp4"}})
        );
        assert_eq!(nodes[2]["data"]["name"], "嵌套");
        assert_eq!(nodes[2]["data"]["uin"], "10000");
        let nested_text = nodes[2]["data"]["content"][0]["data"]["text"]
            .as_str()
            .unwrap();
        assert!(nested_text.contains("[合并转发]"));
        assert!(nested_text.contains("内层: 内层"));
    }

    #[test]
    fn qq_video_segment_maps_to_canonical_file() {
        let (content, _) = content_from_onebot(&json!([
            {"type": "text", "data": {"text": "看视频"}},
            {
                "type": "video",
                "data": {
                    "file": "BV1VU3z6AEnr.mp4",
                    "url": "https://example.com/download?fileid=1",
                    "file_size": "12345"
                }
            }
        ]));
        let parsed = ccb_proto::content::parse_content(&content).unwrap();
        let ccb_proto::content::ContentSegment::File(file) = &parsed.segments[1] else {
            panic!("expected file segment, got {:?}", content);
        };
        assert_eq!(
            file.url.as_deref(),
            Some("https://example.com/download?fileid=1")
        );
        assert_eq!(file.name.as_deref(), Some("BV1VU3z6AEnr.mp4"));
        assert_eq!(file.mime.as_deref(), Some("video/mp4"));
        assert_eq!(file.size, Some(12345));
    }
}
