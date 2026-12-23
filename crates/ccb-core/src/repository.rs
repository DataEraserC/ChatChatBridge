use crate::query::{MessageQuery, MessageQueryResult};
use ccb_proto::ids::{MergedRoomId, MessageId, RoomId, RoomSnapshotId, SenderId, SenderSnapshotId};
use ccb_proto::message::{Delivery, DeliveryKey, Message, MessageProjection};
use ccb_proto::permission::{PersistedApprovalState, PersistedJournalRecord};
use ccb_proto::profile::{AvatarBlob, AvatarUrl, RoomSnapshot, SenderSnapshot};
use ccb_proto::room::{MergedRoom, MergedRoomMembership, Room};
use std::collections::BTreeSet;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError(pub String);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

/// 存储接口。P1 用 `MemoryRepository`；以后 SQLite 实现同一套接口。
pub trait Repository {
    fn upsert_room(&mut self, room: Room);
    fn get_room(&self, id: &RoomId) -> Option<Room>;

    fn put_merged_room(&mut self, merged: MergedRoom);
    fn merged_room_exists(&self, id: &MergedRoomId) -> bool;
    fn add_membership(&mut self, membership: MergedRoomMembership) -> Result<(), StoreError>;
    fn memberships_for_room(&self, room_id: &RoomId) -> BTreeSet<MergedRoomId>;
    fn rooms_in_merged_room(&self, merged_room_id: &MergedRoomId) -> BTreeSet<RoomId>;

    fn message_by_native(&self, room_id: &RoomId, native_message_id: &str) -> Option<MessageId>;
    fn insert_message(&mut self, message: Message) -> Result<(), StoreError>;
    fn update_message(&mut self, message: Message) -> Result<(), StoreError>;
    fn get_message(&self, id: &MessageId) -> Option<Message>;

    /// 原子写入一条新消息及其 MergedRoom 投影和初始投递记录。
    /// 任何一步失败都不应留下半写入状态；SQLite 实现必须使用单事务。
    fn commit_new_message(
        &mut self,
        message: Message,
        projection_merged_rooms: &BTreeSet<MergedRoomId>,
        deliveries: Vec<Delivery>,
    ) -> Result<(), StoreError> {
        let message_id = message.id.clone();
        self.insert_message(message)?;
        for merged_room_id in projection_merged_rooms {
            self.append_projection(merged_room_id.clone(), message_id.clone());
        }
        for delivery in deliveries {
            self.insert_delivery(delivery);
        }
        Ok(())
    }

    /// 回填历史消息缺失的 canonical 回复关系（旧数据兼容），返回修改的消息条数。
    /// 默认实现不做任何事；SQLite 实现应在启动时幂等执行。
    fn backfill_reply_relations(&mut self) -> Result<usize, StoreError> {
        Ok(0)
    }

    /// 给消息追加 MergedRoom 投影，返回该 MergedRoom 内的 seq。
    fn append_projection(&mut self, merged_room_id: MergedRoomId, message_id: MessageId) -> i64;
    fn projections_for_message(&self, message_id: &MessageId) -> Vec<MessageProjection>;

    /// 按 `(message_id, target_room_id)` 去重；已存在返回 `false` 且不覆盖。
    fn insert_delivery(&mut self, delivery: Delivery) -> bool;
    fn get_delivery(&self, key: &DeliveryKey) -> Option<Delivery>;
    fn put_delivery(&mut self, delivery: Delivery);
    fn all_deliveries(&self) -> Vec<Delivery>;
    fn delivery_by_native_id(&self, room_id: &RoomId, native_id: &str) -> Option<DeliveryKey>;

    /// 按 MergedRoom 投影历史查询消息；不返回未投影到该集合的消息。
    fn query_messages(&self, query: &MessageQuery) -> Result<MessageQueryResult, StoreError>;

    /// 按内容哈希去重保存头像二进制；已存在返回 `false` 且不覆盖。
    fn put_avatar_blob(&mut self, blob: AvatarBlob) -> bool;
    fn get_avatar_blob(&self, hash: &str) -> Option<AvatarBlob>;

    /// 按 URL 内容哈希去重保存公网头像 URL；已存在返回 `false` 且不覆盖。
    fn put_avatar_url(&mut self, avatar_url: AvatarUrl) -> bool;
    fn get_avatar_url(&self, hash: &str) -> Option<AvatarUrl>;

    /// 保存房间展示快照并更新该房间的最新快照指针。
    fn put_room_snapshot(&mut self, snapshot: RoomSnapshot);
    fn get_room_snapshot(&self, id: &RoomSnapshotId) -> Option<RoomSnapshot>;
    fn latest_room_snapshot(&self, room_id: &RoomId) -> Option<RoomSnapshot>;

    /// 保存发送者展示快照并更新该 `(room_id, sender_id)` 的最新快照指针。
    fn put_sender_snapshot(&mut self, snapshot: SenderSnapshot);
    fn get_sender_snapshot(&self, id: &SenderSnapshotId) -> Option<SenderSnapshot>;
    fn latest_sender_snapshot(
        &self,
        room_id: &RoomId,
        sender_id: &SenderId,
    ) -> Option<SenderSnapshot>;
}

/// 审批与审计持久化接口。core 只定义契约；具体存储由下层实现（SQLite）。
pub trait ApprovalAuditStore: Send + Sync {
    fn load_approval_state(&self) -> Result<PersistedApprovalState, StoreError>;
    fn save_approval_state(&self, state: &PersistedApprovalState) -> Result<(), StoreError>;
    fn load_journal_records(&self) -> Result<Vec<PersistedJournalRecord>, StoreError>;
    fn append_journal_record(&self, record: &PersistedJournalRecord) -> Result<(), StoreError>;
}
