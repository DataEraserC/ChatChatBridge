use crate::event::{
    attribution_text, content_to_onebot_with_card_mode, forward_action_for_room,
    forward_to_onebot_nodes, send_action_for_room, upload_action_for_room,
};
use crate::relay::FileRelay;
use crate::ws::{WsClient, WsError};
use ccb_media::MediaCache;
use ccb_proto::content::{FileSegment, MessagePartRef};
use ccb_proto::error::ErrorCode;
use ccb_proto::message::DeliveryPart;
use ccb_proto::port::{DeliverOutcome, DeliverRequest, PortError};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

pub const SEND_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    Ws(WsError),
    Timeout,
    BadJson(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Ws(e) => write!(f, "{e}"),
            ClientError::Timeout => f.write_str("onebot action timed out"),
            ClientError::BadJson(m) => write!(f, "bad json frame: {m}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// OneBot 11 正向 WS 客户端：同步动作调用 + 推送事件排队。
/// 单线程使用：`call` 等待回包期间读到的其它帧会留在 `events` 里。
pub struct OneBotClient {
    ws: WsClient,
    action_seq: u64,
    events: VecDeque<Value>,
    sticky_attributions: HashMap<String, String>,
}

impl OneBotClient {
    pub fn connect(url: &str, token: Option<&str>) -> Result<Self, ClientError> {
        Ok(Self {
            ws: WsClient::connect(url, token).map_err(ClientError::Ws)?,
            action_seq: 0,
            events: VecDeque::new(),
            sticky_attributions: HashMap::new(),
        })
    }

    fn remember_attribution(&mut self, room_id: &str, attribution: &str) {
        self.sticky_attributions
            .insert(room_id.to_string(), attribution.to_string());
    }

    fn call_raw(
        &mut self,
        action: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ClientError> {
        self.action_seq += 1;
        let echo = format!("ccb-{}", self.action_seq);
        let frame = json!({"action": action, "params": params, "echo": echo});
        self.ws
            .send_text(&frame.to_string())
            .map_err(ClientError::Ws)?;
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(ClientError::Timeout);
            }
            let text = match self.ws.read_text(deadline - now).map_err(ClientError::Ws)? {
                Some(text) => text,
                None => return Err(ClientError::Timeout),
            };
            let value: Value =
                serde_json::from_str(&text).map_err(|e| ClientError::BadJson(e.to_string()))?;
            if value.get("echo").and_then(Value::as_str) == Some(echo.as_str()) {
                return Ok(value);
            }
            self.events.push_back(value);
        }
    }

    /// 调用 OneBot 动作并等待同 `echo` 的响应。
    pub fn call_action(
        &mut self,
        action: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ClientError> {
        self.call_raw(action, params, timeout)
    }

    /// 取走已排队事件并再等待最多 `timeout` 读一条新事件。返回原始事件 JSON。
    pub fn poll_events(&mut self, timeout: Duration) -> Vec<Value> {
        let mut out: Vec<Value> = self.events.drain(..).collect();
        match self.ws.read_text(timeout) {
            Ok(Some(text)) => {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    if value.get("echo").is_some() {
                        self.events.push_back(value);
                    } else {
                        out.push(value);
                    }
                }
            }
            Ok(None) => {}
            Err(WsError::Closed) => {}
            Err(_) => {}
        }
        out
    }

    pub fn is_closed(&self) -> bool {
        self.ws.is_closed()
    }

    /// 一次投递拆成多条 OneBot 动作：
    /// 1) 来源归属文本单独发一条（各平台统一，不混入正文）；
    /// 2) 正文按平台约束分段合并：单条消息最多一个 `reply` 段，出现新引用时先结束当前消息；
    /// 3) 每个文件通过 `upload_group_file` / `upload_private_file` 单独上传。
    pub fn deliver(
        &mut self,
        request: DeliverRequest,
        timeout: Duration,
        relay: Option<&FileRelay>,
        media: Option<&MediaCache>,
        card_mode: ccb_card_render::CardRenderMode,
    ) -> Result<DeliverOutcome, PortError> {
        let (send_action, send_base) =
            send_action_for_room(&request.target_room_id).map_err(|message| PortError {
                code: ErrorCode::InvalidArgument,
                message,
                retryable: false,
            })?;
        let result = self.deliver_inner(&request, timeout, relay, media, card_mode);
        let notice = match &result {
            Ok(DeliverOutcome::Failed { error, .. }) => Some(("消息投递失败", error.clone())),
            Ok(DeliverOutcome::Unknown { error }) => Some((
                "消息投递结果未知，可能未完整送达",
                error.clone().unwrap_or_else(|| "unknown error".to_string()),
            )),
            Err(error) => Some(("消息投递失败", error.message.clone())),
            _ => None,
        };
        if let Some((label, detail)) = notice {
            let who = request
                .sender_name
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(request.speaker.as_str());
            let text = truncate_notice(
                &format!(
                    "⚠️ {label}（{who} @ {}，消息 {}）\n原因：{detail}",
                    request.origin_room_id.as_str(),
                    request.message_id.as_str()
                ),
                600,
            );
            let params = with_message(
                &send_base,
                vec![json!({"type": "text", "data": {"text": text}})],
            );
            let notice_timeout = timeout.min(Duration::from_secs(10));
            match self.call_outcome(&send_action, &params, notice_timeout) {
                Ok(DeliverOutcome::Sent { .. }) => {}
                Ok(other) => {
                    eprintln!("ccb-adapter-onebot: delivery failure notice was not sent: {other:?}")
                }
                Err(error) => eprintln!(
                    "ccb-adapter-onebot: delivery failure notice failed: {}",
                    error.message
                ),
            }
        }
        result
    }

    fn deliver_inner(
        &mut self,
        request: &DeliverRequest,
        timeout: Duration,
        relay: Option<&FileRelay>,
        media: Option<&MediaCache>,
        card_mode: ccb_card_render::CardRenderMode,
    ) -> Result<DeliverOutcome, PortError> {
        let (send_action, send_base) =
            send_action_for_room(&request.target_room_id).map_err(|message| PortError {
                code: ErrorCode::InvalidArgument,
                message,
                retryable: false,
            })?;
        let (upload_action, upload_base) = upload_action_for_room(&request.target_room_id)
            .map_err(|message| PortError {
                code: ErrorCode::InvalidArgument,
                message,
                retryable: false,
            })?;
        let card_options = ccb_card_render::CardRenderOptions::from_env();
        let mut parsed =
            content_to_onebot_with_card_mode(&request.content, card_mode, &card_options).map_err(
                |message| PortError {
                    code: ErrorCode::InvalidArgument,
                    message,
                    retryable: false,
                },
            )?;
        if media.is_some() && relay.is_some() {
            for segment in &mut parsed.segments {
                rewrite_onebot_media_values(segment, relay, media);
            }
        }
        let resolve_source = |parsed_source: Option<u32>| -> Option<u32> {
            let index = parsed_source? as usize;
            match request.content_sources.get(index) {
                Some(Some(source)) => Some(*source),
                Some(None) => None,
                None => Some(index as u32),
            }
        };
        let mut parsed_segments: Vec<(Value, Option<u32>)> = parsed
            .segments
            .iter()
            .cloned()
            .zip(parsed.segment_sources.iter().copied())
            .map(|(segment, source)| (segment, resolve_source(source)))
            .collect();
        if is_private_room_id(request.target_room_id.as_str()) {
            for (segment, _) in &mut parsed_segments {
                downgrade_private_segment(segment);
            }
        }
        // 先准备好全部文件（校验本地路径并按需中继，或原样透传 URL），失败时不发送任何消息。
        let mut prepared = Vec::new();
        for (index, file) in parsed.files.iter().enumerate() {
            let source = resolve_source(parsed.file_sources.get(index).copied().flatten());
            match prepare_file(file, relay, media) {
                Ok(item) => prepared.push((item, source)),
                Err(error) => {
                    return Ok(DeliverOutcome::Failed {
                        error,
                        retryable: false,
                    });
                }
            }
        }

        let current_attribution = attribution_text(request);
        let previous_attribution = self
            .sticky_attributions
            .get(request.target_room_id.as_str())
            .cloned();
        let attribution_message = ccb_proto::port::sticky_attribution_message(
            previous_attribution.as_deref(),
            &current_attribution,
        );

        // 纯 canonical forward：优先用 QQ 原生合并转发投递；失败时回退为文本占位。
        let canonical =
            ccb_proto::content::parse_content(&request.content).map_err(|message| PortError {
                code: ErrorCode::InvalidArgument,
                message,
                retryable: false,
            })?;
        if let [ccb_proto::content::ContentSegment::Forward(forward)] =
            canonical.segments.as_slice()
        {
            let (forward_action, forward_base) = forward_action_for_room(&request.target_room_id)
                .map_err(|message| PortError {
                code: ErrorCode::InvalidArgument,
                message,
                retryable: false,
            })?;
            let node_name = request
                .sender_name
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or("CCB");
            let node_uin = if !request.speaker.trim().is_empty()
                && request.speaker.chars().all(|ch| ch.is_ascii_digit())
            {
                request.speaker.as_str()
            } else {
                "10000"
            };
            let mut nodes = forward_to_onebot_nodes(forward, node_name, node_uin);
            if media.is_some() && relay.is_some() {
                for node in &mut nodes {
                    rewrite_onebot_media_values(node, relay, media);
                }
            }
            let forward_source = resolve_source(Some(0)).unwrap_or(0);
            let attribution_id = if let Some(text) = attribution_message.as_deref() {
                let attribution_outcome = self.call_outcome(
                    send_action,
                    &with_message(
                        &send_base,
                        vec![json!({"type": "text", "data": {"text": text}})],
                    ),
                    timeout,
                )?;
                match attribution_outcome {
                    DeliverOutcome::Sent { parts } => {
                        self.remember_attribution(
                            request.target_room_id.as_str(),
                            &current_attribution,
                        );
                        parts
                            .into_iter()
                            .map(|part| part.native_id)
                            .next()
                            .unwrap_or_default()
                    }
                    other => return Ok(other),
                }
            } else {
                String::new()
            };
            let params = with_messages(&forward_base, nodes);
            match self.call_outcome(forward_action, &params, timeout)? {
                DeliverOutcome::Sent { parts } => {
                    let mut parts_out = Vec::new();
                    for part in parts {
                        let native_id = part.native_id.trim();
                        if !native_id.is_empty() {
                            parts_out.push(DeliveryPart::new(
                                native_id,
                                MessagePartRef::Body {
                                    segments: vec![forward_source],
                                },
                            ));
                        }
                    }
                    if !attribution_id.trim().is_empty()
                        && !parts_out
                            .iter()
                            .any(|part| part.native_id == attribution_id)
                    {
                        parts_out.push(DeliveryPart::new(
                            attribution_id,
                            MessagePartRef::Attribution,
                        ));
                    }
                    if parts_out.is_empty() {
                        return Ok(DeliverOutcome::Failed {
                            error: "onebot native forward returned no message id".into(),
                            retryable: true,
                        });
                    }
                    return Ok(deliver_outcome_from_parts(parts_out));
                }
                DeliverOutcome::Failed { error, .. } => {
                    eprintln!(
                        "ccb-adapter-onebot: native forward failed, falling back to text: {error}"
                    );
                    let mut body_parts = Vec::new();
                    for (group, sources) in split_onebot_message_groups(parsed_segments) {
                        if group.is_empty() {
                            continue;
                        }
                        match self.call_outcome(
                            send_action,
                            &with_message(&send_base, group),
                            timeout,
                        )? {
                            DeliverOutcome::Sent { parts } => {
                                let body_part = MessagePartRef::Body { segments: sources };
                                for part in parts {
                                    let native_id = part.native_id.trim();
                                    if !native_id.is_empty() {
                                        body_parts
                                            .push(DeliveryPart::new(native_id, body_part.clone()));
                                    }
                                }
                            }
                            other => return Ok(other),
                        }
                    }
                    let mut parts_out = body_parts;
                    if !attribution_id.trim().is_empty()
                        && !parts_out
                            .iter()
                            .any(|part| part.native_id == attribution_id)
                    {
                        parts_out.push(DeliveryPart::new(
                            attribution_id,
                            MessagePartRef::Attribution,
                        ));
                    }
                    return Ok(deliver_outcome_from_parts(parts_out));
                }
                other => return Ok(other),
            }
        }

        // Content extractor style cards with attachments would otherwise become
        // attribution + image + one upload per file. On QQ, aggregate them into
        // one merged-forward chat record instead; other adapters are unaffected.
        if parsed.has_card && !prepared.is_empty() {
            let (forward_action, forward_base) = forward_action_for_room(&request.target_room_id)
                .map_err(|message| PortError {
                code: ErrorCode::InvalidArgument,
                message,
                retryable: false,
            })?;
            let node_name = request
                .sender_name
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or("CCB");
            let node_uin = if !request.speaker.trim().is_empty()
                && request.speaker.chars().all(|ch| ch.is_ascii_digit())
            {
                request.speaker.as_str()
            } else {
                "10000"
            };
            let mut nodes = Vec::new();
            if let Some(text) = attribution_message.as_deref() {
                nodes.push(json!({
                    "type": "node",
                    "data": {
                        "name": node_name,
                        "uin": node_uin,
                        "content": [{"type": "text", "data": {"text": text}}]
                    }
                }));
            }
            nodes.push(json!({
                "type": "node",
                "data": {
                    "name": node_name,
                    "uin": node_uin,
                    "content": parsed.segments
                }
            }));
            for (file, _) in &prepared {
                nodes.push(json!({
                    "type": "node",
                    "data": {
                        "name": node_name,
                        "uin": node_uin,
                        "content": [{
                            "type": "file",
                            "data": {"file": file.source, "name": file.name}
                        }]
                    }
                }));
            }
            let params = with_messages(&forward_base, nodes);
            match self.call_outcome(forward_action, &params, timeout)? {
                DeliverOutcome::Sent { parts } => {
                    if attribution_message.is_some() {
                        self.remember_attribution(
                            request.target_room_id.as_str(),
                            &current_attribution,
                        );
                    }
                    return Ok(DeliverOutcome::Sent {
                        parts: parts
                            .into_iter()
                            .map(|part| DeliveryPart::whole(part.native_id))
                            .collect(),
                    });
                }
                DeliverOutcome::Failed { error, .. } => {
                    eprintln!(
                        "ccb-adapter-onebot: merged forward failed, falling back to separate messages: {error}"
                    );
                }
                other => return Ok(other),
            }
        }

        let attribution_id = if let Some(text) = attribution_message.as_deref() {
            let attribution_outcome = self.call_outcome(
                send_action,
                &with_message(
                    &send_base,
                    vec![json!({"type": "text", "data": {"text": text}})],
                ),
                timeout,
            )?;
            match attribution_outcome {
                DeliverOutcome::Sent { parts } => {
                    self.remember_attribution(
                        request.target_room_id.as_str(),
                        &current_attribution,
                    );
                    parts
                        .into_iter()
                        .map(|part| part.native_id)
                        .next()
                        .unwrap_or_default()
                }
                other => return Ok(other),
            }
        } else {
            String::new()
        };

        let mut body_parts = Vec::new();
        for (group, sources) in split_onebot_message_groups(parsed_segments) {
            if group.is_empty() {
                continue;
            }
            let params = with_message(&send_base, group);
            match self.call_outcome(send_action, &params, timeout)? {
                DeliverOutcome::Sent { parts } => {
                    let body_part = MessagePartRef::Body { segments: sources };
                    for part in parts {
                        let native_id = part.native_id.trim();
                        if !native_id.is_empty() {
                            body_parts.push(DeliveryPart::new(native_id, body_part.clone()));
                        }
                    }
                }
                other => return Ok(other),
            }
        }

        let mut file_parts = Vec::new();
        for (file, source) in &prepared {
            let mut params = upload_base.clone();
            if let Some(object) = params.as_object_mut() {
                object.insert("file".into(), Value::String(file.source.clone()));
                object.insert("name".into(), Value::String(file.name.clone()));
            }
            match self.call_outcome(upload_action, &params, timeout)? {
                DeliverOutcome::Sent { parts } => {
                    for part in parts {
                        let native_id = part.native_id.trim();
                        if native_id.is_empty() {
                            continue;
                        }
                        match source {
                            Some(segment) => file_parts.push(DeliveryPart::new(
                                native_id,
                                MessagePartRef::File { segment: *segment },
                            )),
                            None => file_parts.push(DeliveryPart::whole(native_id)),
                        }
                    }
                }
                other => return Ok(other),
            }
        }

        let mut parts = if body_parts.is_empty() {
            if attribution_id.trim().is_empty() {
                Vec::new()
            } else {
                vec![DeliveryPart::new(
                    attribution_id.clone(),
                    MessagePartRef::Attribution,
                )]
            }
        } else {
            body_parts
        };
        if !attribution_id.trim().is_empty()
            && !parts.iter().any(|part| part.native_id == attribution_id)
        {
            parts.push(DeliveryPart::new(
                attribution_id,
                MessagePartRef::Attribution,
            ));
        }
        parts.extend(file_parts);
        Ok(deliver_outcome_from_parts(parts))
    }

    /// 发送一条不落库的单消息临时回复（不附归属、不拆文件），用于“正在处理”提示。
    pub fn deliver_ephemeral(
        &mut self,
        request: &DeliverRequest,
        timeout: Duration,
    ) -> Result<DeliverOutcome, PortError> {
        let (send_action, send_base) =
            send_action_for_room(&request.target_room_id).map_err(|message| PortError {
                code: ErrorCode::InvalidArgument,
                message,
                retryable: false,
            })?;
        let card_options = ccb_card_render::CardRenderOptions::from_env();
        let parsed = content_to_onebot_with_card_mode(
            &request.content,
            ccb_card_render::CardRenderMode::Text,
            &card_options,
        )
        .map_err(|message| PortError {
            code: ErrorCode::InvalidArgument,
            message,
            retryable: false,
        })?;
        let mut segments = parsed.segments;
        if is_private_room_id(request.target_room_id.as_str()) {
            for segment in &mut segments {
                downgrade_private_segment(segment);
            }
        }
        let attribution_pos = segments
            .iter()
            .take_while(|segment| {
                matches!(
                    segment.get("type").and_then(Value::as_str),
                    Some("reply" | "at")
                )
            })
            .count();
        segments.insert(
            attribution_pos,
            json!({
                "type": "text",
                "data": {"text": format!("{}\n", attribution_text(request))}
            }),
        );
        self.call_outcome(send_action, &with_message(&send_base, segments), timeout)
    }

    /// 尝试通过 delete_msg 撤回一条已发送消息。
    pub fn recall_message(
        &mut self,
        native_message_id: &str,
        timeout: Duration,
    ) -> Result<(), PortError> {
        let message_id = native_message_id
            .trim()
            .parse::<i64>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::String(native_message_id.to_string()));
        let response = self
            .call_action("delete_msg", json!({"message_id": message_id}), timeout)
            .map_err(|error| PortError {
                code: ErrorCode::Internal,
                message: format!("onebot delete_msg failed: {error}"),
                retryable: true,
            })?;
        let ok = response
            .get("retcode")
            .and_then(Value::as_i64)
            .is_some_and(|code| code == 0)
            || response.get("status").and_then(Value::as_str) == Some("ok");
        if ok {
            Ok(())
        } else {
            Err(PortError {
                code: ErrorCode::Internal,
                message: format!("onebot delete_msg rejected: {response}"),
                retryable: false,
            })
        }
    }

    fn call_outcome(
        &mut self,
        action: &str,
        params: &Value,
        timeout: Duration,
    ) -> Result<DeliverOutcome, PortError> {
        match self.call_raw(action, params.clone(), timeout) {
            Ok(response) => Ok(parse_deliver_response(&response)),
            Err(ClientError::Timeout) => Ok(DeliverOutcome::Unknown {
                error: Some(format!(
                    "onebot {action} timed out; delivery may be partially sent"
                )),
            }),
            Err(error) => Err(PortError {
                code: ErrorCode::Internal,
                message: format!("onebot {action} failed: {error}"),
                retryable: true,
            }),
        }
    }
}

fn truncate_notice(text: &str, limit: usize) -> String {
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

fn is_private_room_id(room_id: &str) -> bool {
    room_id
        .split_once(':')
        .is_some_and(|(_, target)| target.starts_with("private/"))
}

fn downgrade_private_segment(segment: &mut Value) {
    if segment.get("type").and_then(Value::as_str) != Some("at") {
        return;
    }
    let qq = segment
        .get("data")
        .and_then(|data| data.get("qq"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let text = if qq == "all" {
        "@全体成员".to_string()
    } else if qq.is_empty() {
        "@".to_string()
    } else {
        format!("@{qq}")
    };
    *segment = json!({"type": "text", "data": {"text": text}});
}

fn with_messages(base: &Value, messages: Vec<Value>) -> Value {
    let mut params = base.clone();
    if let Some(object) = params.as_object_mut() {
        object.insert("messages".into(), Value::Array(messages));
    }
    params
}

fn with_message(base: &Value, message: Vec<Value>) -> Value {
    let mut params = base.clone();
    if let Some(object) = params.as_object_mut() {
        object.insert("message".into(), Value::Array(message));
    }
    params
}

struct PreparedFile {
    /// OneBot `upload_*_file` 的 `file` 参数：http(s) URL 或本地路径。
    source: String,
    name: String,
}

fn prepare_file(
    file: &FileSegment,
    relay: Option<&FileRelay>,
    media: Option<&MediaCache>,
) -> Result<PreparedFile, String> {
    let name = sanitize_upload_name(&file.display_name());
    if let Some(path) = &file.path {
        let metadata = std::fs::metadata(path)
            .map_err(|error| format!("file {} unavailable: {error}", file.display_name()))?;
        if !metadata.is_file() {
            return Err(format!(
                "file {} is not a regular file",
                file.display_name()
            ));
        }
        std::fs::File::open(path)
            .map_err(|error| format!("file {} unreadable: {error}", file.display_name()))?;
        let source = match relay {
            Some(relay) => relay.publish(Path::new(path)).map_err(|error| {
                format!("publish file {} to relay: {error}", file.display_name())
            })?,
            None => path.clone(),
        };
        return Ok(PreparedFile { source, name });
    }
    let Some(url) = &file.url else {
        return Err(format!("file {} missing url or path", file.display_name()));
    };
    let source = relay_cached_media_url(url, relay, media).unwrap_or_else(|| url.clone());
    Ok(PreparedFile { source, name })
}

fn rewrite_onebot_media_values(
    value: &mut Value,
    relay: Option<&FileRelay>,
    media: Option<&MediaCache>,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                rewrite_onebot_media_values(item, relay, media);
            }
        }
        Value::Object(object) => {
            let kind = object
                .get("type")
                .and_then(Value::as_str)
                .map(str::to_string);
            if matches!(kind.as_deref(), Some("image" | "file"))
                && let Some(data) = object.get_mut("data").and_then(Value::as_object_mut)
                && let Some(source) = data.get("file").and_then(Value::as_str).map(str::to_string)
                && let Some(relayed) = relay_cached_media_url(&source, relay, media)
            {
                data.insert("file".into(), Value::String(relayed));
            }
            for child in object.values_mut() {
                rewrite_onebot_media_values(child, relay, media);
            }
        }
        _ => {}
    }
}

fn relay_cached_media_url(
    url: &str,
    relay: Option<&FileRelay>,
    media: Option<&MediaCache>,
) -> Option<String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    let relay = relay?;
    let media = media?;
    match media.materialize(url, u64::MAX) {
        Ok(materialized) => match relay.publish(&materialized.path) {
            Ok(relayed) => Some(relayed),
            Err(error) => {
                eprintln!("ccb-adapter-onebot: relay cached media failed: {error}");
                None
            }
        },
        Err(error) => {
            eprintln!("ccb-adapter-onebot: cache media {url} failed: {error}");
            None
        }
    }
}
fn split_onebot_message_groups(segments: Vec<(Value, Option<u32>)>) -> Vec<(Vec<Value>, Vec<u32>)> {
    let mut groups: Vec<(Vec<Value>, Vec<u32>)> = Vec::new();
    for (segment, source) in segments {
        let is_reply = segment.get("type").and_then(Value::as_str) == Some("reply");
        if is_reply || groups.is_empty() {
            groups.push((vec![segment], Vec::new()));
        } else if let Some((current, _)) = groups.last_mut() {
            current.push(segment);
        }
        if let Some(source) = source {
            if let Some((_, sources)) = groups.last_mut() {
                if !sources.contains(&source) {
                    sources.push(source);
                }
            }
        }
    }
    groups
}

fn deliver_outcome_from_parts(parts: Vec<DeliveryPart>) -> DeliverOutcome {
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

fn sanitize_upload_name(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '/' | '\\' | '"'))
        .take(120)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "file".into()
    } else {
        cleaned.to_string()
    }
}

pub fn parse_deliver_response(response: &Value) -> DeliverOutcome {
    let retcode = response
        .get("retcode")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    if retcode != 0 && retcode != 1 {
        let detail = response
            .get("wording")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| response.get("message").and_then(Value::as_str))
            .unwrap_or("platform rejected");
        return DeliverOutcome::Failed {
            error: format!("{detail} (retcode {retcode})"),
            retryable: false,
        };
    }
    let native_id = response
        .get("data")
        .and_then(|data| data.get("message_id").or_else(|| data.get("id")))
        .and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_default();
    DeliverOutcome::Sent {
        parts: vec![DeliveryPart::whole(native_id)],
    }
}
