use crate::ids::{AdapterId, MergedRoomId, RoomId, SenderId};
use crate::permission::PermissionChars;
use crate::profile::{AvatarRef, AvatarSet};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// core 唯一的房间类型。平台房间与 Agent 房间都用 `Room` 表达，
/// 不按 `kind` 分支；差异由 `adapter_id` + `capabilities` 表达。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Room {
    pub id: RoomId,
    pub adapter_id: AdapterId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<AvatarSet<AvatarRef>>,
    #[serde(default)]
    pub capabilities: BTreeMap<String, Value>,
}

impl Room {
    pub fn new(id: RoomId, adapter_id: AdapterId) -> Self {
        Self {
            id,
            adapter_id,
            name: None,
            avatar: None,
            capabilities: BTreeMap::new(),
        }
    }
}

/// 适配器连接配置：`settings` 对网关不透明，语义由适配器自己解释。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterConnectionConfig {
    pub id: String,
    pub adapter_id: String,
    #[serde(default)]
    pub settings: Value,
}

/// 适配器房间配置：`room_id → connection_id`，`settings` 同样由适配器解释。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterRoomConfig {
    pub room_id: String,
    pub adapter_id: String,
    pub connection_id: String,
    #[serde(default)]
    pub settings: Value,
}

/// 逻辑合并房间；与 `Room` 多对多。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergedRoom {
    pub id: MergedRoomId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergedRoomMembership {
    pub merged_room_id: MergedRoomId,
    pub room_id: RoomId,
}

/// 权限身份的唯一形状；人类和 agent 同形。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SenderRef {
    pub room_id: RoomId,
    pub sender_id: SenderId,
}

impl SenderRef {
    pub fn new(room_id: RoomId, sender_id: SenderId) -> Self {
        Self { room_id, sender_id }
    }
}

/// sender 的权限配置事实。`is_system_admin` 是配置值（通常配给人类），
/// 不是主体类型；AI 工具调用不因它获得豁免。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomMember {
    pub sender: SenderRef,
    #[serde(default)]
    pub roles: BTreeSet<String>,
    #[serde(default)]
    pub scopes: BTreeMap<String, Value>,
    #[serde(default)]
    pub permission_chars: PermissionChars,
    #[serde(default)]
    pub is_system_admin: bool,
}
