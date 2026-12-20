use crate::query::{MessageQuery, MessageQueryResult};
use ccb_proto::ids::{MergedRoomId, MessageId, RoomId};
use ccb_proto::message::{Delivery, DeliveryKey, Message, MessageProjection};
use ccb_proto::permission::{PersistedApprovalState, PersistedJournalRecord};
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
    fn get_message(&self, id: &MessageId) -> Option<Message>;

    /// 给 `target=merged_room` 的消息追加投影，返回该 MergedRoom 内的 seq。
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
}

/// 审批与审计持久化接口。core 只定义契约；具体存储由下层实现（SQLite）。
pub trait ApprovalAuditStore {
    fn load_approval_state(&self) -> Result<PersistedApprovalState, StoreError>;
    fn save_approval_state(&self, state: &PersistedApprovalState) -> Result<(), StoreError>;
    fn load_journal_records(&self) -> Result<Vec<PersistedJournalRecord>, StoreError>;
    fn append_journal_record(&self, record: &PersistedJournalRecord) -> Result<(), StoreError>;
}
