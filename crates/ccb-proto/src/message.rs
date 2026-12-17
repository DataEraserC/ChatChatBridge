use crate::ids::{MergedRoomId, MessageId, RoomId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 落库的规范消息。渲染与平台降级不写回这里。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub id: MessageId,
    pub origin_room_id: RoomId,
    pub speaker: String,
    pub content: Value,
    pub reply_to: Option<MessageId>,
    pub origin_bridge_id: Option<String>,
    pub native_message_id: Option<String>,
}

impl Message {
    pub fn new(id: MessageId, origin_room_id: RoomId, speaker: String, content: Value) -> Self {
        Self {
            id,
            origin_room_id,
            speaker,
            content,
            reply_to: None,
            origin_bridge_id: None,
            native_message_id: None,
        }
    }
}

/// 只给 `target=merged_room` 的消息；`seq` 在 MergedRoom 内单调递增。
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
    Sent,
    Failed,
    /// 丢失确认（at-most-once 下的不确定态）。
    Unknown,
}

/// 去重键 `(message_id, target_room_id)`。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DeliveryKey {
    pub message_id: MessageId,
    pub target_room_id: RoomId,
}

/// 按目标房间的投递记录；`rendered_content` 是本房间的渲染结果，
/// 不回写 `Message.content`，也不影响去重键。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub message_id: MessageId,
    pub target_room_id: RoomId,
    pub status: DeliveryStatus,
    pub native_id: Option<String>,
    pub error: Option<String>,
    pub rendered_content: Option<Value>,
}

impl Delivery {
    pub fn key(&self) -> DeliveryKey {
        DeliveryKey {
            message_id: self.message_id.clone(),
            target_room_id: self.target_room_id.clone(),
        }
    }
}
