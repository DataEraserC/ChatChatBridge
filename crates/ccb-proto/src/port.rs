use crate::action::Action;
use crate::error::ErrorCode;
use crate::ids::{ActionId, MergedRoomId, MessageId, RoomId, SenderId};
use crate::message::DeliveryPart;
use crate::profile::{AvatarRepresentation, AvatarSet, SenderProfile};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 适配器 → CCB 的入站消息（平台/agent 原生事件标准化后的形状）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboundEnvelope {
    pub room_id: RoomId,
    pub sender_id: SenderId,
    pub native_message_id: String,
    pub content: Value,
    /// 本消息回复的平台原生消息 ID（按顺序；由 core 解析为 canonical MessageId 并写入 quote 段）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reply_to_native_ids: Vec<String>,
    #[serde(default)]
    pub origin_bridge_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_profile: Option<SenderProfile>,
}

/// 入站结果。适配器回显桥自己的投递时应得到 `IgnoredEcho`，不产生新消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum IngestOutcome {
    Accepted { message_id: MessageId },
    Duplicate { message_id: MessageId },
    IgnoredEcho,
}

/// 端口调用失败；`retryable` 决定调用方是否可重试。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
}

/// 一条被回复消息的 canonical 摘要，供需要识别“回复了谁”的消费者使用。
/// `message_id` 是 canonical `MessageId`，不是任何平台原生消息 ID。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplyTarget {
    pub message_id: MessageId,
    /// 被回复消息的 canonical 发送者 ID（与 `Message.speaker` 一致）。
    pub speaker: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_name: Option<String>,
    /// 被回复消息的纯文本摘要；因过长截断时附带原始 canonical MessageId 与查询提示。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// CCB → 适配器的一次投递：规范内容与逻辑来源，展示由适配器自行决定。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliverRequest {
    pub message_id: MessageId,
    pub target_room_id: RoomId,
    pub origin_room_id: RoomId,
    pub speaker: String,
    pub content: Value,
    /// 与 `content.segments` 平行的原始 canonical segment 下标映射。
    /// `None` 表示该段由 core 合成（例如引用被丢弃后回落的文本），不对应原 canonical 段。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content_sources: Vec<Option<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_room_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_room_avatar: Option<AvatarSet<AvatarRepresentation>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_avatar: Option<AvatarSet<AvatarRepresentation>>,
    /// 这次投递同时属于的 MergedRoom（来源与目标的共同成员资格，按 ID 排序）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merged_room_ids: Vec<MergedRoomId>,
    /// 本条消息回复的 canonical 目标（按引用顺序去重）。
    /// `content` 中的 `quote` 段用于平台展示；本字段独立携带原发送者身份，
    /// 用于唤醒/识别被回复者，不代表平台原生消息 ID。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reply_targets: Vec<ReplyTarget>,
}

/// 投递来源归属文本：`[房间名(id)/发送者名(id)]@M1,M2`（不含尾随空格）。
///
/// 适配器约定把这段文字作为独立消息发送（Discord 额外加 spoiler 遮罩），不再拼进正文。
pub fn attribution_text(request: &DeliverRequest) -> String {
    fn display_side(name: Option<&str>, id: &str) -> String {
        match name.map(str::trim).filter(|value| !value.is_empty()) {
            Some(name) => format!("{name}({id})"),
            None => format!("({id})"),
        }
    }
    let room = display_side(
        request.origin_room_name.as_deref(),
        request.origin_room_id.as_str(),
    );
    let sender = display_side(request.sender_name.as_deref(), &request.speaker);
    let merged = if request.merged_room_ids.len() < 2 {
        String::new()
    } else {
        format!(
            "@{}",
            request
                .merged_room_ids
                .iter()
                .map(|id| id.as_str())
                .collect::<Vec<_>>()
                .join(",")
        )
    };
    format!("[{room}/{sender}]{merged}")
}

/// 展示层 sticky 归属：按目标房间记忆上一次成功发送的归属。
///
/// 首次（或重启后）发送完整归属；来源不变时返回 `None` 不再重复刷屏；
/// 来源变化时发送 `来源变更：原 <旧>；现 <新>`，由调用方在发送成功后自行更新记忆。
pub fn sticky_attribution_message(previous: Option<&str>, current: &str) -> Option<String> {
    match previous {
        Some(previous) if previous == current => None,
        Some(previous) => Some(format!("来源变更：原 {previous}；现 {current}")),
        None => Some(current.to_string()),
    }
}

/// 投递结果；丢确认时返回 `Unknown`，桥级 at-most-once。
/// `Skipped` 表示目标适配器按自身策略明确未呈现/触发，必须带上原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeliverOutcome {
    /// 一次投递产生的平台原生消息及各自承载的 canonical 语义部分；第一项为主消息。
    Sent {
        parts: Vec<DeliveryPart>,
    },
    Failed {
        error: String,
        retryable: bool,
    },
    Unknown {
        error: Option<String>,
    },
    Skipped {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ActionAck {
    Accepted { action_id: ActionId },
    Rejected { action_id: ActionId, reason: String },
}

/// 为当前 canonical 内容的每个 segment 生成恒等来源映射（尚未经过目标房间改写时）。
pub fn identity_content_sources(content: &Value) -> Vec<Option<u32>> {
    let count = content
        .get("segments")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    (0..count as u32).map(Some).collect()
}

/// 适配器接收核心投递的端口（平台适配器实现 `OutboundPort`）。
pub trait OutboundPort {
    fn deliver(&self, request: DeliverRequest) -> Result<DeliverOutcome, PortError>;
}

/// 核心接收适配器入站消息的端口（core 实现，适配器调用）。
pub trait InboundPort {
    fn ingest(&self, envelope: InboundEnvelope) -> Result<IngestOutcome, PortError>;
}

/// AgentRoom 的 CCB→agent 投递是 push；插话/唤醒/排队由适配器内部决定。
/// Turn / Wake / Trigger 不属于 core 契约。
pub trait AgentPushPort {
    fn push(&self, request: DeliverRequest) -> Result<DeliverOutcome, PortError>;
}

/// Agent 调工具产生的 Action 进入 CCB 的入口（core 实现，适配器调用）。
/// assistant 文本不走这里，也永远不会自动变成 Action。
pub trait ActionSubmitPort {
    fn submit(&self, action: Action) -> Result<ActionAck, PortError>;
}

#[cfg(test)]
mod tests {
    use super::sticky_attribution_message;

    #[test]
    fn sticky_attribution_only_emits_on_first_or_change() {
        assert_eq!(
            sticky_attribution_message(None, "[a(x)/b(y)]"),
            Some("[a(x)/b(y)]".to_string())
        );
        assert_eq!(
            sticky_attribution_message(Some("[a(x)/b(y)]"), "[a(x)/b(y)]"),
            None
        );
        assert_eq!(
            sticky_attribution_message(Some("[a(x)/b(y)]"), "[c(z)/d(w)]"),
            Some("来源变更：原 [a(x)/b(y)]；现 [c(z)/d(w)]".to_string())
        );
    }
}
