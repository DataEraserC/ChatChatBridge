use crate::ids::{ActionId, MergedRoomId, RoomId};
use crate::permission::PermissionChars;
use crate::room::SenderRef;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Action / `ccb:send` 的唯一允许目标类型。
/// `MergedRoom` 进集合历史并投影；`Room` 只投该房间、不进集合历史。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    MergedRoom,
    Room,
}

/// 供需要解析目标 ID 的调用方使用；ID 本身在 `Action.target_id`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedTarget {
    MergedRoom(MergedRoomId),
    Room(RoomId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    Pending,
    AwaitingApproval,
    Executing,
    Succeeded,
    Failed,
    Denied,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub id: ActionId,
    pub action_type: String,
    pub source_room_id: RoomId,
    pub sender: SenderRef,
    pub effective_sender: SenderRef,
    pub target_kind: TargetKind,
    pub target_id: String,
    pub args: Value,
    #[serde(default)]
    pub permission_chars: PermissionChars,
    pub status: ActionStatus,
}

impl Action {
    pub fn resolved_target(&self) -> ResolvedTarget {
        match self.target_kind {
            TargetKind::MergedRoom => {
                ResolvedTarget::MergedRoom(MergedRoomId::new(self.target_id.clone()))
            }
            TargetKind::Room => ResolvedTarget::Room(RoomId::new(self.target_id.clone())),
        }
    }
}
