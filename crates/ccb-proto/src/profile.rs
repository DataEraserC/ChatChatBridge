//! 展示资料与快照：房间名/头像、发送者昵称/群名片/头像。
//!
//! 适配器上报头像原始字节（`AvatarData`）；core 按内容哈希去重后存为
//! `AvatarBlob`，快照与投递只引用 `AvatarRef`。名称与头像都通过不可变快照
//! 关联到消息，投递时使用消息对应的历史快照，而不是按时间反查。

use crate::ids::{RoomId, RoomSnapshotId, SenderId, SenderSnapshotId};
use serde::{Deserialize, Serialize};

/// 适配器上报的头像原始数据（base64 编码）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AvatarData {
    pub media_type: String,
    pub data_base64: String,
}

/// 头像内容引用：内容哈希（SHA-256 小写十六进制）+ media type。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AvatarRef {
    pub hash: String,
    pub media_type: String,
}

/// core 持久化的头像二进制；按 `hash` 去重。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AvatarBlob {
    pub hash: String,
    pub media_type: String,
    pub data: Vec<u8>,
}

/// 适配器上报的发送者展示资料。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SenderProfile {
    #[serde(default)]
    pub nickname: Option<String>,
    #[serde(default)]
    pub card: Option<String>,
    #[serde(default)]
    pub avatar: Option<AvatarData>,
}

impl SenderProfile {
    /// 群聊优先群名片，空则全局昵称；都没有返回 `None`。
    pub fn display_name(&self) -> Option<&str> {
        non_empty(self.card.as_deref()).or_else(|| non_empty(self.nickname.as_deref()))
    }
}

/// 适配器在注册或 `update_room` 中上报的完整房间展示资料。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomProfile {
    pub room_id: RoomId,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub avatar: Option<AvatarData>,
}

/// 房间展示资料快照；`name` 为空时展示层回退房间 ID。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomSnapshot {
    pub id: RoomSnapshotId,
    pub room_id: RoomId,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub avatar: Option<AvatarRef>,
}

/// 发送者展示资料快照；`card`/`nickname` 为空时展示层回退 sender ID。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SenderSnapshot {
    pub id: SenderSnapshotId,
    pub room_id: RoomId,
    pub sender_id: SenderId,
    #[serde(default)]
    pub nickname: Option<String>,
    #[serde(default)]
    pub card: Option<String>,
    #[serde(default)]
    pub avatar: Option<AvatarRef>,
}

impl SenderSnapshot {
    pub fn display_name(&self) -> Option<&str> {
        non_empty(self.card.as_deref()).or_else(|| non_empty(self.nickname.as_deref()))
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}
