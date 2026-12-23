use crate::content::MessagePartRef;
use crate::ids::{MergedRoomId, MessageId, RoomId, RoomSnapshotId, SenderSnapshotId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 落库的规范消息。平台展示由适配器决定，不写回这里。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub id: MessageId,
    pub origin_room_id: RoomId,
    pub speaker: String,
    pub content: Value,
    pub origin_bridge_id: Option<String>,
    pub native_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_room_snapshot_id: Option<RoomSnapshotId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_snapshot_id: Option<SenderSnapshotId>,
    /// 由宿主生成的临时状态消息（如“正在处理”）；不是人类对话内容。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ephemeral: bool,
    /// 平台侧删除/撤回记录，按房间记录原生消息 ID 与类型。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removals: Vec<MessageRemoval>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRemovalKind {
    Recalled,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageRemoval {
    pub room_id: RoomId,
    pub native_message_id: String,
    pub kind: MessageRemovalKind,
}

impl Message {
    pub fn new(id: MessageId, origin_room_id: RoomId, speaker: String, content: Value) -> Self {
        Self {
            id,
            origin_room_id,
            speaker,
            content,
            origin_bridge_id: None,
            native_message_id: None,
            origin_room_snapshot_id: None,
            sender_snapshot_id: None,
            ephemeral: false,
            removals: Vec::new(),
        }
    }
}

/// 消息进入 MergedRoom 历史的投影；`seq` 在 MergedRoom 内单调递增。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageProjection {
    pub merged_room_id: MergedRoomId,
    pub message_id: MessageId,
    pub seq: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Pending,
    /// 已交给适配器直接发送（如临时状态消息），不参与 outbox 重试。
    Sending,
    Sent,
    Failed,
    /// 丢失确认（at-most-once 下的不确定态）。
    Unknown,
    /// 目标适配器按自身策略明确未呈现/触发，不是发送失败。
    Skipped,
}

/// 去重键 `(message_id, target_room_id)`。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DeliveryKey {
    pub message_id: MessageId,
    pub target_room_id: RoomId,
}

/// 目标房间中的一条平台原生消息（或文件上传）及其语义归属。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryPart {
    pub native_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<MessagePartRef>,
}

impl DeliveryPart {
    pub fn whole(native_id: impl Into<String>) -> Self {
        Self {
            native_id: native_id.into().trim().to_string(),
            part: None,
        }
    }

    pub fn new(native_id: impl Into<String>, part: MessagePartRef) -> Self {
        Self {
            native_id: native_id.into().trim().to_string(),
            part: Some(part),
        }
    }
}

/// 用平台原生消息 ID 列表构造 `Delivery.parts`（每项视为整条 canonical 消息）。
pub fn whole_parts(ids: Vec<String>) -> Vec<DeliveryPart> {
    ids.into_iter().map(DeliveryPart::whole).collect()
}

/// 按目标房间的投递记录；不含平台呈现快照，也不影响去重键。
/// `parts` 按主消息在前排序，记录每个平台原生消息承载 canonical 消息的哪个语义部分。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub message_id: MessageId,
    pub target_room_id: RoomId,
    pub status: DeliveryStatus,
    pub parts: Vec<DeliveryPart>,
    pub error: Option<String>,
    #[serde(default)]
    pub skip_reason: Option<String>,
}

impl Delivery {
    pub fn key(&self) -> DeliveryKey {
        DeliveryKey {
            message_id: self.message_id.clone(),
            target_room_id: self.target_room_id.clone(),
        }
    }

    pub fn native_ids(&self) -> Vec<String> {
        self.parts
            .iter()
            .map(|part| part.native_id.clone())
            .collect()
    }

    pub fn has_native_id(&self, native_id: &str) -> bool {
        self.parts.iter().any(|part| part.native_id == native_id)
    }

    pub fn part_for_native_id(&self, native_id: &str) -> Option<&DeliveryPart> {
        self.parts.iter().find(|part| part.native_id == native_id)
    }

    pub fn primary_native_id(&self) -> Option<&str> {
        self.parts.first().map(|part| part.native_id.as_str())
    }

    pub fn clear_parts(&mut self) {
        self.parts.clear();
    }
}
