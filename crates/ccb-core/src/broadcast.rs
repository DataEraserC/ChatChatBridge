use ccb_proto::ids::{MergedRoomId, RoomId};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BroadcastPlan {
    /// 包含 `origin_room` 的 MergedRoom；消息只投影到这些集合。
    pub projection_merged_rooms: BTreeSet<MergedRoomId>,
    /// 广播目标 = 上述 MergedRoom 所有成员的并集，去掉 `origin_room` 自身。
    pub target_rooms: BTreeSet<RoomId>,
}

/// 计算一次新消息的广播域。只做一层：结果是目标房间，不含传递转发。
pub fn plan_broadcast(
    origin_room: &RoomId,
    merged_rooms_of_origin: &BTreeSet<MergedRoomId>,
    rooms_in_merged_room: impl Fn(&MergedRoomId) -> BTreeSet<RoomId>,
) -> BroadcastPlan {
    let mut target_rooms = BTreeSet::new();
    for merged_room_id in merged_rooms_of_origin {
        for room_id in rooms_in_merged_room(merged_room_id) {
            if &room_id != origin_room {
                target_rooms.insert(room_id);
            }
        }
    }
    BroadcastPlan {
        projection_merged_rooms: merged_rooms_of_origin.clone(),
        target_rooms,
    }
}

/// 回复类消息（如指令的工具返回值）的广播域：包含源房间自身；
/// 源房间没有 MergedRoom 时就是源房间。
pub fn plan_reply_broadcast(
    origin_room: &RoomId,
    merged_rooms_of_origin: &BTreeSet<MergedRoomId>,
    rooms_in_merged_room: impl Fn(&MergedRoomId) -> BTreeSet<RoomId>,
) -> BroadcastPlan {
    let mut target_rooms = BTreeSet::new();
    target_rooms.insert(origin_room.clone());
    for merged_room_id in merged_rooms_of_origin {
        for room_id in rooms_in_merged_room(merged_room_id) {
            target_rooms.insert(room_id);
        }
    }
    BroadcastPlan {
        projection_merged_rooms: merged_rooms_of_origin.clone(),
        target_rooms,
    }
}
