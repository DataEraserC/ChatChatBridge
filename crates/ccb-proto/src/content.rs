//! 平台无关的规范消息内容模型。
//!
//! # 规范形态
//!
//! `Message.content` 与 `DeliverRequest.content` 是唯一的对象形态：
//! `{"text": "<纯文本摘要>", "segments": [Segment, ...]}`。`text` 由全部 `text` 段按顺序拼接
//! 得到，供 `content.text` 查询与只看纯文本的消费者使用；`segments` 按原顺序保存结构语义。
//! 纯文本消息也包含一个 `text` 段。所有写入路径必须通过 [`canonicalize_content`] 规范化。
//!
//! # 规范段类型
//!
//! 所有适配器按以下语义理解，不假设来源平台：
//!
//! - `text`：`{"type":"text","text":"..."}`
//! - `at`：`{"type":"at","target":"<平台用户 ID>","all":false}`（`all=true` 表示 @全体）
//! - `quote`：`{"type":"quote","message_id":"<canonical MessageId>"}`；出站投递前由 core
//!   按目标房间解析成目标平台原生消息 ID，并可附加 `sender` / `text` 展示摘要。
//!   适配器只使用投递请求里的目标房间 ID。canonical 内容支持多个有序 `quote` 段，
//!   平台组合约束（例如 QQ 单条消息只能有一个 reply）由适配器分段处理。
//! - `image`：`{"type":"image","url":"https://...", ...}`；可选 `name`、`mime`、`width`、
//!   `height`、`size` 描述媒体。
//! - `file`：`{"type":"file","url":"https://...","name":"..."}` 或
//!   `{"type":"file","path":"/abs/local/path","name":"..."}`；`url` 与 `path` 二选一，
//!   可选 `name`、`mime`、`size`。`path` 是网关/适配器同机的本地绝对路径（Agent 本地文件）。
//! - `card`：结构化卡片，目标房间不支持时由 core 降级为文本段。
//! - `opaque`：`{"type":"opaque","platform":"qq","payload":{...}}`，平台私有兜底数据。
//!
//! 未来新增的段类型对旧适配器是 `Unknown`：消费方必须占位降级，不能让整条投递失败。
//!
//! # 图片媒体契约
//!
//! `image.url` 是“投递时可由任意 CCB 适配器直接 GET 的 http(s) 取回地址”。来源适配器负责
//! 把平台私有引用转成这种地址；URL 可以是短期签名链接，只保证投递当时可访问，历史记录中
//! 的链接可能已过期。消费适配器必须自己下载字节再以目标平台的方式上传/呈现，不应假设
//! 目标平台服务器能拉取来源平台的 URL；下载失败时按降级处理（文本链接或原 URL 兜底），
//! 不能让整条投递失败。平台私有格式只放在 `opaque` 段里，其他适配器不需要理解它。

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// 平台投递分块对应的 canonical 消息语义部分。
///
/// - `Attribution`：独立来源归属消息；
/// - `Body { segments }`：承载 canonical `content.segments` 中这些下标的内容；
/// - `File { segment }`：承载 canonical `content.segments` 中该下标的文件段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MessagePartRef {
    Attribution,
    Body { segments: Vec<u32> },
    File { segment: u32 },
}

/// 规范 `image` 段的媒体描述。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageSegment {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

impl ImageSegment {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            name: None,
            mime: None,
            width: None,
            height: None,
            size: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("type".into(), Value::String("image".into()));
        object.insert("url".into(), Value::String(self.url.clone()));
        if let Some(name) = &self.name {
            object.insert("name".into(), Value::String(name.clone()));
        }
        if let Some(mime) = &self.mime {
            object.insert("mime".into(), Value::String(mime.clone()));
        }
        if let Some(width) = self.width {
            object.insert("width".into(), Value::from(width));
        }
        if let Some(height) = self.height {
            object.insert("height".into(), Value::from(height));
        }
        if let Some(size) = self.size {
            object.insert("size".into(), Value::from(size));
        }
        Value::Object(object)
    }
}

/// 规范 `file` 段的文件描述：`url` 与 `path` 二选一。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSegment {
    pub url: Option<String>,
    pub path: Option<String>,
    pub name: Option<String>,
    pub mime: Option<String>,
    pub size: Option<u64>,
}

impl FileSegment {
    /// 文件来源（http(s) URL 或本地绝对路径）。
    pub fn source(&self) -> &str {
        self.url
            .as_deref()
            .or(self.path.as_deref())
            .unwrap_or_default()
    }

    /// 展示/上传用文件名：优先 `name`，否则取路径或 URL 末段。
    pub fn display_name(&self) -> String {
        if let Some(name) = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            return name.to_string();
        }
        if let Some(path) = &self.path
            && let Some(name) = std::path::Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
        {
            return name.to_string();
        }
        if let Some(url) = &self.url {
            let without_query = url.split(['?', '#']).next().unwrap_or(url);
            if let Some(name) = without_query
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
            {
                return name.to_string();
            }
        }
        "file".into()
    }

    pub fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("type".into(), Value::String("file".into()));
        if let Some(url) = &self.url {
            object.insert("url".into(), Value::String(url.clone()));
        }
        if let Some(path) = &self.path {
            object.insert("path".into(), Value::String(path.clone()));
        }
        if let Some(name) = &self.name {
            object.insert("name".into(), Value::String(name.clone()));
        }
        if let Some(mime) = &self.mime {
            object.insert("mime".into(), Value::String(mime.clone()));
        }
        if let Some(size) = self.size {
            object.insert("size".into(), Value::from(size));
        }
        Value::Object(object)
    }
}

/// 合并转发/转发消息：按顺序承载一组完整消息。
#[derive(Debug, Clone, PartialEq)]
pub struct Forward {
    pub messages: Vec<ForwardMessage>,
}

/// 合并转发中的单条消息：可带发送者信息，正文仍是规范内容（允许嵌套 forward）。
#[derive(Debug, Clone, PartialEq)]
pub struct ForwardMessage {
    pub sender_name: Option<String>,
    pub sender_id: Option<String>,
    pub content: ParsedContent,
}

impl Forward {
    /// 纯文本 fallback：逐条展开 sender 与正文占位，供文本渠道、摘要与 Agent 使用。
    pub fn placeholder_text(&self) -> String {
        let mut out = String::from("[合并转发]");
        for (index, message) in self.messages.iter().enumerate() {
            out.push('\n');
            out.push_str(&format!("{}. ", index + 1));
            if let Some(name) = message
                .sender_name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                out.push_str(name);
                out.push_str(": ");
            }
            out.push_str(&render_parsed_segments(&message.content.segments));
        }
        out
    }
}

/// 解析后的规范段；`Unknown` 保留原始数据以便纯文本占位与转发。
#[derive(Debug, Clone, PartialEq)]
pub enum ContentSegment {
    Text {
        text: String,
    },
    At {
        target: String,
        all: bool,
    },
    Quote {
        message_id: String,
        sender: Option<String>,
        text: Option<String>,
    },
    Image(ImageSegment),
    File(FileSegment),
    /// 通用非交互式信息卡片：由目标适配器决定渲染为文本或图片。
    Card(crate::card::Card),
    /// 合并转发/转发消息，内部按顺序包含多条完整规范消息。
    Forward(Forward),
    Opaque {
        platform: String,
        payload: Value,
    },
    /// 当前版本不认识的段类型：消费方占位降级，不能失败。
    Unknown {
        kind: String,
        raw: Value,
    },
}

impl ContentSegment {
    /// 无法原生呈现的段在纯文本渠道里的占位文字。
    pub fn placeholder_text(&self) -> String {
        match self {
            ContentSegment::Opaque { platform, payload } => opaque_placeholder(platform, payload),
            ContentSegment::Unknown { kind, .. } => format!("[未知消息段: {kind}]"),
            ContentSegment::Text { text } => text.clone(),
            ContentSegment::At { target, all } => {
                if *all {
                    "@全体成员".into()
                } else {
                    format!("@{target}")
                }
            }
            ContentSegment::Quote { message_id, .. } => format!("[引用: {message_id}]"),
            ContentSegment::Image(image) => image_placeholder(image),
            ContentSegment::File(file) => {
                format!("[文件: {} {}]", file.display_name(), file.source())
            }
            ContentSegment::Card(card) => card.plain_text(),
            ContentSegment::Forward(forward) => forward.placeholder_text(),
        }
    }
}

fn render_parsed_segments(segments: &[ContentSegment]) -> String {
    segments
        .iter()
        .map(ContentSegment::placeholder_text)
        .collect::<String>()
}

/// 解析后的规范内容。
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedContent {
    /// 内容自带的纯文本摘要（`content.text` 或字符串本身）。
    pub text: String,
    /// 按顺序解析出的规范段；没有 `segments` 时是单个文本段。
    pub segments: Vec<ContentSegment>,
}

impl ParsedContent {
    pub fn images(&self) -> impl Iterator<Item = &ImageSegment> {
        self.segments.iter().filter_map(|segment| match segment {
            ContentSegment::Image(image) => Some(image),
            _ => None,
        })
    }
}

/// 被引用消息展示摘要的最大字符数。
pub const QUOTE_PREVIEW_LIMIT: usize = 160;

/// 被引用消息的展示摘要：过滤 `quote` 自身后渲染，并截断到适合引用块的短文本。
pub fn quote_preview(content: &Value) -> String {
    quote_preview_with_truncated(content).0
}

/// 与 [`quote_preview`] 相同，同时报告摘要是否因过长被截断。
pub fn quote_preview_with_truncated(content: &Value) -> (String, bool) {
    let text = match parse_content(content) {
        Ok(parsed) => parsed
            .segments
            .iter()
            .filter(|segment| !matches!(segment, ContentSegment::Quote { .. }))
            .map(ContentSegment::placeholder_text)
            .collect::<String>(),
        Err(_) => render_text(content),
    };
    let trimmed = text.trim();
    let truncated = trimmed.chars().count() > QUOTE_PREVIEW_LIMIT;
    let mut out: String = trimmed.chars().take(QUOTE_PREVIEW_LIMIT).collect();
    if truncated {
        out.push('…');
    }
    (out, truncated)
}

/// 按 canonical 语义 part 生成引用预览；`None` 表示整条消息。
pub fn quote_preview_for_part_with_truncated(
    content: &Value,
    part: Option<&MessagePartRef>,
) -> (String, bool) {
    let Some(part) = part else {
        return quote_preview_with_truncated(content);
    };
    let text = match part {
        MessagePartRef::Attribution => "来源归属".to_string(),
        MessagePartRef::Body { segments } => match parse_content(content) {
            Ok(parsed) => {
                let mut text = String::new();
                for index in segments {
                    if let Some(segment) = parsed.segments.get(*index as usize) {
                        if !matches!(segment, ContentSegment::Quote { .. }) {
                            text.push_str(&segment.placeholder_text());
                        }
                    }
                }
                if text.trim().is_empty() {
                    "引用消息".to_string()
                } else {
                    text
                }
            }
            Err(_) => render_text(content),
        },
        MessagePartRef::File { segment } => match parse_content(content) {
            Ok(parsed) => parsed
                .segments
                .get(*segment as usize)
                .map(ContentSegment::placeholder_text)
                .unwrap_or_else(|| "文件".to_string()),
            Err(_) => "文件".to_string(),
        },
    };
    let trimmed = text.trim();
    let truncated = trimmed.chars().count() > QUOTE_PREVIEW_LIMIT;
    let mut out: String = trimmed.chars().take(QUOTE_PREVIEW_LIMIT).collect();
    if truncated {
        out.push('…');
    }
    (out, truncated)
}

/// 提取 canonical 内容中所有 `quote` 段的 (message_id, part)（按顺序去重）。
pub fn quote_refs(content: &Value) -> Vec<(String, Option<MessagePartRef>)> {
    let mut refs: Vec<(String, Option<MessagePartRef>)> = Vec::new();
    let Some(segments) = content.get("segments").and_then(Value::as_array) else {
        return refs;
    };
    for segment in segments {
        if segment.get("type").and_then(Value::as_str) != Some("quote") {
            continue;
        }
        let Some(message_id) = segment
            .get("message_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let item = (message_id.to_string(), quote_part(segment));
        if !refs.contains(&item) {
            refs.push(item);
        }
    }
    refs
}

/// 校验媒体取回地址：必须是 http(s) URL。
pub fn validate_media_url(url: &str) -> Result<(), String> {
    if url.starts_with("http://") || url.starts_with("https://") {
        Ok(())
    } else {
        Err("image segment url must be http(s)".into())
    }
}

/// 构造纯文本 canonical 内容；始终包含一个 `text` 段。
pub fn text_content(text: impl Into<String>) -> Value {
    let text = text.into();
    json!({
        "text": text,
        "segments": [{"type": "text", "text": text}]
    })
}

/// 由有序 `segments` 构造 canonical 内容；`text` 是所有 `text` 段的拼接。
pub fn segments_content(mut segments: Vec<Value>) -> Value {
    let text = text_summary_from_segments(&segments);
    if segments.is_empty() {
        segments.push(json!({"type": "text", "text": ""}));
    }
    json!({"text": text, "segments": segments})
}

fn text_summary_from_segments(segments: &[Value]) -> String {
    let mut text = String::new();
    for segment in segments {
        if segment.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(part) = segment.get("text").and_then(Value::as_str) {
                text.push_str(part);
            }
        }
    }
    text
}

/// 解析 `quote` 段上可选的 canonical 语义 part 元数据；格式非法时返回 None。
pub fn quote_part(segment: &Value) -> Option<MessagePartRef> {
    segment
        .get("part")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
}

/// 提取 canonical 内容中所有 `quote` 段引用的 canonical `MessageId`（按顺序去重）。
pub fn quote_message_ids(content: &Value) -> Vec<String> {
    let Some(segments) = content.get("segments").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = Vec::new();
    for segment in segments {
        if segment.get("type").and_then(Value::as_str) != Some("quote") {
            continue;
        }
        let Some(id) = segment
            .get("message_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if !ids.iter().any(|existing| existing == id) {
            ids.push(id.to_string());
        }
    }
    ids
}

/// 校验内容为 canonical 形态并依据 `segments` 重新生成 `text` 摘要。
pub fn canonicalize_content(content: &Value) -> Result<Value, String> {
    let parsed = parse_content(content)?;
    let text = parsed
        .segments
        .iter()
        .filter_map(|segment| match segment {
            ContentSegment::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    let mut out = content.clone();
    let object = out
        .as_object_mut()
        .ok_or_else(|| "content must be a canonical object".to_string())?;
    object.insert("text".into(), Value::String(text));
    Ok(out)
}

/// 解析规范内容；结构非法时返回错误（未知段类型不算错误，解析为 `Unknown`）。
pub fn parse_content(content: &Value) -> Result<ParsedContent, String> {
    parse_content_with_depth(content, 0)
}

const MAX_FORWARD_DEPTH: usize = 8;

fn parse_content_with_depth(content: &Value, depth: usize) -> Result<ParsedContent, String> {
    let Value::Object(object) = content else {
        return Err("content must be canonical object {text, segments}".into());
    };
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "text" | "segments"))
    {
        return Err(format!(
            "unknown content field: {key}; use text/segments with canonical segment types"
        ));
    }
    let text = match object.get("text") {
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err("content.text must be a string".into()),
        None => return Err("content.text is required".into()),
    };
    let segments = object
        .get("segments")
        .ok_or_else(|| "content.segments is required".to_string())?
        .as_array()
        .ok_or_else(|| "segments must be an array".to_string())?;
    if segments.is_empty() {
        return Err("segments must not be empty".into());
    }
    let segments = segments
        .iter()
        .map(|segment| parse_segment(segment, depth))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ParsedContent { text, segments })
}

fn parse_segment(segment: &Value, depth: usize) -> Result<ContentSegment, String> {
    let object = segment
        .as_object()
        .ok_or_else(|| "segment must be an object".to_string())?;
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "segment missing type".to_string())?;
    let string_field = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Ok(match kind {
        "text" => ContentSegment::Text {
            text: string_field("text"),
        },
        "at" => ContentSegment::At {
            target: string_field("target"),
            all: object.get("all").and_then(Value::as_bool).unwrap_or(false),
        },
        "quote" => {
            let optional_field = |key: &str| {
                object
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            };
            if let Some(part) = object.get("part") {
                let _: MessagePartRef = serde_json::from_value(part.clone())
                    .map_err(|error| format!("invalid quote.part: {error}"))?;
            }
            ContentSegment::Quote {
                message_id: string_field("message_id"),
                sender: optional_field("sender"),
                text: optional_field("text"),
            }
        }
        "image" => ContentSegment::Image(parse_image_segment(object)?),
        "file" => ContentSegment::File(parse_file_segment(object)?),
        "card" => ContentSegment::Card(parse_card_segment(object)?),
        "forward" => ContentSegment::Forward(parse_forward_segment(object, depth)?),
        "opaque" => ContentSegment::Opaque {
            platform: string_field("platform"),
            payload: object.get("payload").cloned().unwrap_or(Value::Null),
        },
        other => ContentSegment::Unknown {
            kind: other.to_string(),
            raw: segment.clone(),
        },
    })
}

fn parse_forward_segment(
    object: &serde_json::Map<String, Value>,
    depth: usize,
) -> Result<Forward, String> {
    if depth >= MAX_FORWARD_DEPTH {
        return Err("forward nesting is too deep".into());
    }
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "type" | "messages"))
    {
        return Err(format!("unknown forward segment field: {key}"));
    }
    let messages = object
        .get("messages")
        .ok_or_else(|| "forward segment missing messages".to_string())?
        .as_array()
        .ok_or_else(|| "forward.messages must be an array".to_string())?;
    if messages.is_empty() {
        return Err("forward.messages must not be empty".into());
    }
    let mut parsed_messages = Vec::with_capacity(messages.len());
    for message in messages {
        let message_object = message
            .as_object()
            .ok_or_else(|| "forward message must be an object".to_string())?;
        if let Some(key) = message_object
            .keys()
            .find(|key| !matches!(key.as_str(), "sender_name" | "sender_id" | "content"))
        {
            return Err(format!("unknown forward message field: {key}"));
        }
        let optional_string = |key: &str| {
            message_object
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let content = message_object
            .get("content")
            .ok_or_else(|| "forward message missing content".to_string())?;
        parsed_messages.push(ForwardMessage {
            sender_name: optional_string("sender_name"),
            sender_id: optional_string("sender_id"),
            content: parse_content_with_depth(content, depth + 1)?,
        });
    }
    Ok(Forward {
        messages: parsed_messages,
    })
}

fn parse_card_segment(
    object: &serde_json::Map<String, Value>,
) -> Result<crate::card::Card, String> {
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "type" | "card"))
    {
        return Err(format!("unknown card segment field: {key}"));
    }
    let value = object
        .get("card")
        .ok_or_else(|| "card segment missing card".to_string())?;
    let card: crate::card::Card = serde_json::from_value(value.clone())
        .map_err(|error| format!("invalid card segment: {error}"))?;
    card.validate()?;
    Ok(card)
}

fn parse_image_segment(object: &serde_json::Map<String, Value>) -> Result<ImageSegment, String> {
    let url = object
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| "image segment missing url".to_string())?;
    validate_media_url(url)?;
    let optional_string = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let dimension = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
    };
    Ok(ImageSegment {
        url: url.to_string(),
        name: optional_string("name"),
        mime: optional_string("mime"),
        width: dimension("width"),
        height: dimension("height"),
        size: object.get("size").and_then(Value::as_u64),
    })
}

fn parse_file_segment(object: &serde_json::Map<String, Value>) -> Result<FileSegment, String> {
    let optional_string = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let url = optional_string("url");
    let path = optional_string("path");
    match (&url, &path) {
        (Some(url), None) => validate_media_url(url)?,
        (None, Some(path)) => {
            if !path.starts_with('/') {
                return Err("file segment path must be an absolute local path".into());
            }
            if path.chars().any(|ch| ch == '\0' || ch.is_control()) {
                return Err("file segment path contains control characters".into());
            }
        }
        (Some(_), Some(_)) => {
            return Err("file segment must have either url or path, not both".into());
        }
        (None, None) => return Err("file segment requires url or path".into()),
    }
    Ok(FileSegment {
        url,
        path,
        name: optional_string("name"),
        mime: optional_string("mime"),
        size: object.get("size").and_then(Value::as_u64),
    })
}

/// 规范内容 → 纯文本展示（供 Agent prompt、唤醒匹配等不看平台结构的消费者使用）。
///
/// 对无法解析的内容做宽松兜底：优先对象里的 `text`，否则返回原 JSON 文本。
pub fn render_text(content: &Value) -> String {
    match parse_content(content) {
        Ok(parsed) => parsed
            .segments
            .iter()
            .map(ContentSegment::placeholder_text)
            .collect::<String>(),
        Err(_) => content.to_string(),
    }
}

fn opaque_placeholder(platform: &str, payload: &Value) -> String {
    let kind = payload
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|kind| !kind.is_empty());
    match kind {
        Some(kind) => format!("[{platform} 消息段: {kind}]"),
        None => format!("[{platform} 消息段]"),
    }
}

fn image_placeholder(image: &ImageSegment) -> String {
    format!("[图片: {}]", image.url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builds_and_parses_canonical_content() {
        let content = text_content("hi");
        assert_eq!(
            content,
            json!({"text": "hi", "segments": [{"type": "text", "text": "hi"}]})
        );
        let parsed = parse_content(&content).unwrap();
        assert_eq!(parsed.text, "hi");
        assert_eq!(
            parsed.segments,
            vec![ContentSegment::Text { text: "hi".into() }]
        );

        let content = segments_content(vec![
            json!({"type": "quote", "message_id": "7"}),
            json!({"type": "at", "target": "42", "all": false}),
            json!({"type": "text", "text": " hi "}),
            json!({"type": "image", "url": "https://cdn.example/a.png", "name": "a.png", "mime": "image/png", "width": 640, "height": 480, "size": 12}),
            json!({"type": "sticker", "id": "x"}),
        ]);
        assert_eq!(content["text"], " hi ");
        let parsed = parse_content(&content).unwrap();
        assert_eq!(parsed.images().count(), 1);
        assert_eq!(
            parsed.segments[3],
            ContentSegment::Image(ImageSegment {
                url: "https://cdn.example/a.png".into(),
                name: Some("a.png".into()),
                mime: Some("image/png".into()),
                width: Some(640),
                height: Some(480),
                size: Some(12),
            })
        );
        assert!(matches!(
            &parsed.segments[4],
            ContentSegment::Unknown { kind, .. } if kind == "sticker"
        ));
    }

    #[test]
    fn forward_segment_parses_nested_messages_and_renders_plain_text() {
        let content = json!({
            "text": "",
            "segments": [{
                "type": "forward",
                "messages": [
                    {
                        "sender_name": "豆包",
                        "sender_id": "100",
                        "content": {
                            "text": "第一张图",
                            "segments": [
                                {"type": "text", "text": "第一张图"},
                                {"type": "image", "url": "https://cdn.example/a.png"}
                            ]
                        }
                    },
                    {
                        "content": {
                            "text": "第二段",
                            "segments": [{
                                "type": "forward",
                                "messages": [{
                                    "sender_name": "嵌套",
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
        let parsed = parse_content(&content).unwrap();
        let ContentSegment::Forward(forward) = &parsed.segments[0] else {
            panic!("expected forward segment");
        };
        assert_eq!(forward.messages.len(), 2);
        assert_eq!(forward.messages[0].sender_name.as_deref(), Some("豆包"));
        assert_eq!(forward.messages[0].sender_id.as_deref(), Some("100"));
        assert_eq!(
            parsed.text, "",
            "forward 不改变现有 text 摘要语义（只拼接顶层 text 段）"
        );
        let rendered = parsed.segments[0].placeholder_text();
        assert_eq!(
            rendered,
            "[合并转发]\n1. 豆包: 第一张图[图片: https://cdn.example/a.png]\n2. [合并转发]\n1. 嵌套: 内层"
        );
        assert!(!render_text(&content).contains("qq 消息段"));
    }

    #[test]
    fn canonicalize_recomputes_text_and_retains_segment_order() {
        let content = json!({
            "text": "stale",
            "segments": [
                {"type": "quote", "message_id": "m1"},
                {"type": "text", "text": "A"},
                {"type": "text", "text": "B"},
                {"type": "quote", "message_id": "m2"}
            ]
        });
        let canonical = canonicalize_content(&content).unwrap();
        assert_eq!(canonical["text"], "AB");
        assert_eq!(quote_message_ids(&canonical), vec!["m1", "m2"]);
        assert_eq!(
            canonical["segments"],
            json!([
                {"type": "quote", "message_id": "m1"},
                {"type": "text", "text": "A"},
                {"type": "text", "text": "B"},
                {"type": "quote", "message_id": "m2"}
            ])
        );
    }

    #[test]
    fn parses_quote_metadata_and_builds_preview_without_nested_quote() {
        let content = segments_content(vec![
            json!({"type": "quote", "message_id": "7", "sender": "Bob", "text": "原文"}),
            json!({"type": "text", "text": "回复"}),
        ]);
        let parsed = parse_content(&content).unwrap();
        assert_eq!(
            parsed.segments[0],
            ContentSegment::Quote {
                message_id: "7".into(),
                sender: Some("Bob".into()),
                text: Some("原文".into()),
            }
        );
        let preview = quote_preview(&segments_content(vec![
            json!({"type": "quote", "message_id": "old"}),
            json!({"type": "text", "text": "只保留正文"}),
        ]));
        assert_eq!(preview, "只保留正文");
    }

    #[test]
    fn quote_preview_reports_truncation() {
        let short = text_content("短消息");
        let (preview, truncated) = quote_preview_with_truncated(&short);
        assert_eq!(preview, "短消息");
        assert!(!truncated);

        let long_text = "长".repeat(QUOTE_PREVIEW_LIMIT + 5);
        let long = text_content(long_text);
        let (preview, truncated) = quote_preview_with_truncated(&long);
        assert!(truncated);
        assert_eq!(preview.chars().count(), QUOTE_PREVIEW_LIMIT + 1);
        assert!(preview.ends_with('…'));
    }

    #[test]
    fn rejects_legacy_and_malformed_content() {
        for invalid in [
            json!("hi"),
            json!({"text": "hi"}),
            json!({}),
            json!({"text": "", "segments": []}),
            json!({"text": 1, "segments": [{"type": "text", "text": "x"}]}),
            json!({"text": "", "segments": [{"type": "image"}]}),
            json!({"text": "", "segments": [{"type": "image", "url": "ftp://x"}]}),
            json!({"text": "", "segments": [{"type": "image", "url": "  "}]}),
            // 未知顶层字段（例如误用的 files）必须显式报错，不能静默忽略。
            json!({"text": "x", "segments": [{"type": "text", "text": "x"}], "files": ["/tmp/a.txt"]}),
        ] {
            assert!(parse_content(&invalid).is_err(), "should reject {invalid}");
        }
    }

    #[test]
    fn parses_file_segments_by_url_or_local_path() {
        let parsed = parse_content(&segments_content(vec![
            json!({"type": "file", "path": "/tmp/ccb_test.txt", "name": "ccb_test.txt", "mime": "text/plain", "size": 12}),
            json!({"type": "file", "url": "https://cdn.example/a/report.pdf?x=1"}),
        ]))
        .unwrap();
        let ContentSegment::File(local) = &parsed.segments[0] else {
            panic!("expected file segment");
        };
        assert_eq!(local.path.as_deref(), Some("/tmp/ccb_test.txt"));
        assert_eq!(local.display_name(), "ccb_test.txt");
        assert_eq!(local.size, Some(12));
        let ContentSegment::File(remote) = &parsed.segments[1] else {
            panic!("expected file segment");
        };
        assert_eq!(
            remote.url.as_deref(),
            Some("https://cdn.example/a/report.pdf?x=1")
        );
        assert_eq!(remote.display_name(), "report.pdf");
        assert_eq!(
            render_text(&segments_content(vec![
                json!({"type": "file", "path": "/tmp/a.txt"})
            ])),
            "[文件: a.txt /tmp/a.txt]"
        );

        assert!(parse_content(&segments_content(vec![json!({"type": "file"})])).is_err());
        assert!(
            parse_content(&segments_content(vec![
                json!({"type": "file", "path": "relative/a.txt"})
            ]))
            .is_err()
        );
        assert!(
            parse_content(&segments_content(vec![
                json!({"type": "file", "path": "/tmp/a", "url": "https://x/a"})
            ]))
            .is_err()
        );
        assert!(
            parse_content(&segments_content(vec![
                json!({"type": "file", "url": "ftp://x/a"})
            ]))
            .is_err()
        );
    }

    #[test]
    fn parses_card_segments_and_renders_text_fallback() {
        let content = segments_content(vec![json!({
            "type": "card",
            "card": {
                "title": "权限管理帮助",
                "sections": [{
                    "kind": "fields",
                    "title": "当前上下文",
                    "fields": [{"label": "当前房间", "value": "qq:group/1"}]
                }]
            }
        })]);
        let parsed = parse_content(&content).unwrap();
        let ContentSegment::Card(card) = &parsed.segments[0] else {
            panic!("expected card segment");
        };
        assert_eq!(card.title, "权限管理帮助");
        assert!(render_text(&content).contains("当前房间：qq:group/1"));
        assert!(parse_content(&segments_content(vec![json!({"type": "card"})])).is_err());
        assert!(
            parse_content(&segments_content(vec![json!({
                "type": "card",
                "card": {"title": "x", "sections": []}
            })]))
            .is_err()
        );
    }

    #[test]
    fn renders_plain_text_with_placeholders() {
        assert_eq!(render_text(&text_content("hi")), "hi");
        assert_eq!(
            render_text(&segments_content(vec![
                json!({"type": "quote", "message_id": "9"}),
                json!({"type": "text", "text": "hi "}),
                json!({"type": "at", "target": "42"}),
                json!({"type": "at", "all": true}),
                json!({"type": "image", "url": "https://cdn.example/a.png"}),
                json!({"type": "opaque", "platform": "qq", "payload": {"type": "face", "data": {}}}),
                json!({"type": "sticker", "id": "x"})
            ])),
            "[引用: 9]hi @42@全体成员[图片: https://cdn.example/a.png][qq 消息段: face][未知消息段: sticker]"
        );
        // 结构错误时原样返回 JSON 文本，不做旧形态兼容提取。
        let invalid = json!({"text": "fallback", "segments": []});
        assert_eq!(render_text(&invalid), invalid.to_string());
        assert_eq!(render_text(&json!({})), "{}");
    }
}
