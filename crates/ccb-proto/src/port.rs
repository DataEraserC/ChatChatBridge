use crate::action::Action;
use crate::error::ErrorCode;
use crate::ids::{ActionId, MergedRoomId, MessageId, RoomId, SenderId};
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
    #[serde(default)]
    pub reply_to_native_id: Option<String>,
    /// 平台一次回复多条消息时的额外回复目标（按顺序，不含第一目标）。
    /// 旧适配器只填 `reply_to_native_id`，保持双向兼容。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_reply_to_native_ids: Vec<String>,
    #[serde(default)]
    pub origin_bridge_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_profile: Option<SenderProfile>,
}

impl InboundEnvelope {
    /// 第一回复目标在前，随后是额外目标；过滤空值与重复 ID。
    pub fn reply_to_native_ids(&self) -> Vec<&str> {
        let mut ids = Vec::new();
        for raw in self.reply_to_native_id.iter().map(String::as_str).chain(
            self.additional_reply_to_native_ids
                .iter()
                .map(String::as_str),
        ) {
            let id = raw.trim();
            if !id.is_empty() && !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }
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

/// 投递结果；丢确认时返回 `Unknown`，桥级 at-most-once。
/// `Skipped` 表示目标适配器按自身策略明确未呈现/触发，必须带上原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeliverOutcome {
    Sent {
        native_id: String,
    },
    /// 一次投递拆成多条平台消息时返回全部 ID；第一项为主消息 ID。
    SentMany {
        native_ids: Vec<String>,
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
