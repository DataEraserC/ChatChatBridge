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
    /// 第一引用目标，保持旧查询/插件兼容；完整列表见 `reply_to_message_ids`。
    pub reply_to: Option<MessageId>,
    /// 完整引用目标列表（第一项与 `reply_to` 相同）；为空时按 `reply_to` 单值兼容。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reply_to_message_ids: Vec<MessageId>,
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
            reply_to: None,
            reply_to_message_ids: Vec::new(),
            origin_bridge_id: None,
            native_message_id: None,
            origin_room_snapshot_id: None,
            sender_snapshot_id: None,
            ephemeral: false,
            removals: Vec::new(),
        }
    }

    /// 读取全部引用目标；旧数据只有 `reply_to` 时退化为单元素列表。
    pub fn reply_targets(&self) -> Vec<&MessageId> {
        if self.reply_to_message_ids.is_empty() {
            self.reply_to.iter().collect()
        } else {
            self.reply_to_message_ids.iter().collect()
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

/// 按目标房间的投递记录；不含平台呈现快照，也不影响去重键。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub message_id: MessageId,
    pub target_room_id: RoomId,
    pub status: DeliveryStatus,
    pub native_id: Option<String>,
    /// 同一 canonical 消息在该房间产生的其他平台原生消息 ID（归属、附件等）。
    /// `native_id` 仍是主消息 ID，用于回复/引用定位；这里保存同一次投递的其余消息。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_native_ids: Vec<String>,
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

    /// 返回该投递在平台上的全部原生消息 ID（主消息在前，去重、忽略空白）。
    pub fn native_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        for id in self
            .native_id
            .iter()
            .chain(self.additional_native_ids.iter())
        {
            if !id.trim().is_empty() && !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids
    }

    pub fn clear_native_ids(&mut self) {
        self.native_id = None;
        self.additional_native_ids.clear();
    }
}
