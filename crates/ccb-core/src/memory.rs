use crate::query::{
    MessageQuery, MessageQueryItem, MessageQueryResult, QueryField, QueryFilter, QueryOrder,
    QueryScalar,
};
use crate::repository::{Repository, StoreError};
use ccb_proto::ids::{MergedRoomId, MessageId, RoomId, RoomSnapshotId, SenderId, SenderSnapshotId};
use ccb_proto::message::{Delivery, DeliveryKey, Message, MessageProjection};
use ccb_proto::profile::{AvatarBlob, AvatarUrl, RoomSnapshot, SenderSnapshot};
use ccb_proto::room::{MergedRoom, MergedRoomMembership, Room};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default, Clone)]
pub struct MemoryRepository {
    rooms: BTreeMap<RoomId, Room>,
    merged_rooms: BTreeSet<MergedRoomId>,
    memberships: BTreeMap<RoomId, BTreeSet<MergedRoomId>>,
    messages: BTreeMap<MessageId, Message>,
    native_index: BTreeMap<(RoomId, String), MessageId>,
    projections: BTreeMap<MessageId, Vec<MessageProjection>>,
    projection_seq: BTreeMap<MergedRoomId, i64>,
    deliveries: BTreeMap<DeliveryKey, Delivery>,
    avatar_blobs: BTreeMap<String, AvatarBlob>,
    avatar_urls: BTreeMap<String, AvatarUrl>,
    room_snapshots: BTreeMap<RoomSnapshotId, RoomSnapshot>,
    latest_room_snapshots: BTreeMap<RoomId, RoomSnapshotId>,
    sender_snapshots: BTreeMap<SenderSnapshotId, SenderSnapshot>,
    latest_sender_snapshots: BTreeMap<(RoomId, SenderId), SenderSnapshotId>,
}

impl MemoryRepository {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Repository for MemoryRepository {
    fn upsert_room(&mut self, room: Room) {
        self.rooms.insert(room.id.clone(), room);
    }

    fn get_room(&self, id: &RoomId) -> Option<Room> {
        self.rooms.get(id).cloned()
    }

    fn put_merged_room(&mut self, merged: MergedRoom) {
        self.merged_rooms.insert(merged.id);
    }

    fn merged_room_exists(&self, id: &MergedRoomId) -> bool {
        self.merged_rooms.contains(id)
    }

    fn add_membership(&mut self, membership: MergedRoomMembership) -> Result<(), StoreError> {
        if !self.rooms.contains_key(&membership.room_id) {
            return Err(StoreError(format!("unknown room {}", membership.room_id)));
        }
        if !self.merged_rooms.contains(&membership.merged_room_id) {
            return Err(StoreError(format!(
                "unknown merged room {}",
                membership.merged_room_id
            )));
        }
        self.memberships
            .entry(membership.room_id)
            .or_default()
            .insert(membership.merged_room_id);
        Ok(())
    }

    fn memberships_for_room(&self, room_id: &RoomId) -> BTreeSet<MergedRoomId> {
        self.memberships.get(room_id).cloned().unwrap_or_default()
    }

    fn rooms_in_merged_room(&self, merged_room_id: &MergedRoomId) -> BTreeSet<RoomId> {
        self.memberships
            .iter()
            .filter(|(_, merged)| merged.contains(merged_room_id))
            .map(|(room, _)| room.clone())
            .collect()
    }

    fn message_by_native(&self, room_id: &RoomId, native_message_id: &str) -> Option<MessageId> {
        self.native_index
            .get(&(room_id.clone(), native_message_id.to_owned()))
            .cloned()
    }

    fn insert_message(&mut self, message: Message) -> Result<(), StoreError> {
        if self.messages.contains_key(&message.id) {
            return Err(StoreError(format!("duplicate message id {}", message.id)));
        }
        if let Some(native_id) = &message.native_message_id {
            let key = (message.origin_room_id.clone(), native_id.clone());
            if self.native_index.contains_key(&key) {
                return Err(StoreError(format!(
                    "duplicate native message {native_id} in {}",
                    message.origin_room_id
                )));
            }
            self.native_index.insert(key, message.id.clone());
        }
        self.messages.insert(message.id.clone(), message);
        Ok(())
    }

    fn get_message(&self, id: &MessageId) -> Option<Message> {
        self.messages.get(id).cloned()
    }

    fn update_message(&mut self, message: Message) -> Result<(), StoreError> {
        if !self.messages.contains_key(&message.id) {
            return Err(StoreError(format!("unknown message id {}", message.id)));
        }
        self.messages.insert(message.id.clone(), message);
        Ok(())
    }

    fn append_projection(&mut self, merged_room_id: MergedRoomId, message_id: MessageId) -> i64 {
        let seq = self
            .projection_seq
            .entry(merged_room_id.clone())
            .or_insert(0);
        *seq += 1;
        let seq = *seq;
        self.projections
            .entry(message_id.clone())
            .or_default()
            .push(MessageProjection {
                merged_room_id,
                message_id,
                seq,
            });
        seq
    }

    fn projections_for_message(&self, message_id: &MessageId) -> Vec<MessageProjection> {
        self.projections
            .get(message_id)
            .cloned()
            .unwrap_or_default()
    }

    fn insert_delivery(&mut self, delivery: Delivery) -> bool {
        let key = delivery.key();
        if self.deliveries.contains_key(&key) {
            return false;
        }
        self.deliveries.insert(key, delivery);
        true
    }

    fn get_delivery(&self, key: &DeliveryKey) -> Option<Delivery> {
        self.deliveries.get(key).cloned()
    }

    fn put_delivery(&mut self, delivery: Delivery) {
        self.deliveries.insert(delivery.key(), delivery);
    }

    fn all_deliveries(&self) -> Vec<Delivery> {
        self.deliveries.values().cloned().collect()
    }

    fn delivery_by_native_id(&self, room_id: &RoomId, native_id: &str) -> Option<DeliveryKey> {
        self.deliveries
            .values()
            .find(|d| &d.target_room_id == room_id && d.native_ids.iter().any(|id| id == native_id))
            .map(Delivery::key)
    }

    fn put_avatar_blob(&mut self, blob: AvatarBlob) -> bool {
        if self.avatar_blobs.contains_key(&blob.hash) {
            return false;
        }
        self.avatar_blobs.insert(blob.hash.clone(), blob);
        true
    }

    fn get_avatar_blob(&self, hash: &str) -> Option<AvatarBlob> {
        self.avatar_blobs.get(hash).cloned()
    }

    fn put_avatar_url(&mut self, avatar_url: AvatarUrl) -> bool {
        if self.avatar_urls.contains_key(&avatar_url.hash) {
            return false;
        }
        self.avatar_urls.insert(avatar_url.hash.clone(), avatar_url);
        true
    }

    fn get_avatar_url(&self, hash: &str) -> Option<AvatarUrl> {
        self.avatar_urls.get(hash).cloned()
    }

    fn put_room_snapshot(&mut self, snapshot: RoomSnapshot) {
        let room_id = snapshot.room_id.clone();
        let id = snapshot.id.clone();
        self.room_snapshots.entry(id.clone()).or_insert(snapshot);
        self.latest_room_snapshots.insert(room_id, id);
    }

    fn get_room_snapshot(&self, id: &RoomSnapshotId) -> Option<RoomSnapshot> {
        self.room_snapshots.get(id).cloned()
    }

    fn latest_room_snapshot(&self, room_id: &RoomId) -> Option<RoomSnapshot> {
        let id = self.latest_room_snapshots.get(room_id)?;
        self.room_snapshots.get(id).cloned()
    }

    fn put_sender_snapshot(&mut self, snapshot: SenderSnapshot) {
        let key = (snapshot.room_id.clone(), snapshot.sender_id.clone());
        let id = snapshot.id.clone();
        self.sender_snapshots.entry(id.clone()).or_insert(snapshot);
        self.latest_sender_snapshots.insert(key, id);
    }

    fn get_sender_snapshot(&self, id: &SenderSnapshotId) -> Option<SenderSnapshot> {
        self.sender_snapshots.get(id).cloned()
    }

    fn latest_sender_snapshot(
        &self,
        room_id: &RoomId,
        sender_id: &SenderId,
    ) -> Option<SenderSnapshot> {
        let id = self
            .latest_sender_snapshots
            .get(&(room_id.clone(), sender_id.clone()))?;
        self.sender_snapshots.get(id).cloned()
    }

    fn query_messages(&self, query: &MessageQuery) -> Result<MessageQueryResult, StoreError> {
        query
            .validate()
            .map_err(|error| StoreError(format!("invalid message query: {error}")))?;
        let mut matched: Vec<(i64, Message)> = Vec::new();
        for projections in self.projections.values() {
            for projection in projections {
                if projection.merged_room_id != query.merged_room_id {
                    continue;
                }
                if query.after_seq.is_some_and(|after| projection.seq <= after) {
                    continue;
                }
                if query
                    .before_seq
                    .is_some_and(|before| projection.seq >= before)
                {
                    continue;
                }
                let message = self.messages.get(&projection.message_id).ok_or_else(|| {
                    StoreError(format!(
                        "projection references missing message {}",
                        projection.message_id
                    ))
                })?;
                if let Some(filter) = &query.filter
                    && !filter_matches(filter, projection.seq, message)
                {
                    continue;
                }
                matched.push((projection.seq, message.clone()));
            }
        }
        matched.sort_by_key(|(seq, _)| *seq);
        if query.order == QueryOrder::Desc {
            matched.reverse();
        }
        let has_more = matched.len() > query.limit;
        matched.truncate(query.limit);
        let mut messages = Vec::with_capacity(matched.len());
        for (seq, message) in matched {
            let deliveries = if query.include_deliveries {
                let mut deliveries: Vec<Delivery> = self
                    .deliveries
                    .values()
                    .filter(|delivery| delivery.message_id == message.id)
                    .cloned()
                    .collect();
                deliveries.sort_by(|left, right| left.target_room_id.cmp(&right.target_room_id));
                Some(deliveries)
            } else {
                None
            };
            messages.push(MessageQueryItem {
                seq,
                message,
                deliveries,
            });
        }
        Ok(MessageQueryResult::finish(messages, has_more, query.order))
    }
}

fn filter_matches(filter: &QueryFilter, seq: i64, message: &Message) -> bool {
    match filter {
        QueryFilter::And { clauses } => clauses
            .iter()
            .all(|clause| filter_matches(clause, seq, message)),
        QueryFilter::Or { clauses } => clauses
            .iter()
            .any(|clause| filter_matches(clause, seq, message)),
        QueryFilter::Not { clause } => !filter_matches(clause, seq, message),
        QueryFilter::Eq { field, value } => scalar_matches(*field, value, seq, message),
        QueryFilter::Ne { field, value } => !scalar_matches(*field, value, seq, message),
        QueryFilter::Gt { field, value } => {
            compare_ordered(*field, value, seq, message, |a, b| a > b)
        }
        QueryFilter::Gte { field, value } => {
            compare_ordered(*field, value, seq, message, |a, b| a >= b)
        }
        QueryFilter::Lt { field, value } => {
            compare_ordered(*field, value, seq, message, |a, b| a < b)
        }
        QueryFilter::Lte { field, value } => {
            compare_ordered(*field, value, seq, message, |a, b| a <= b)
        }
        QueryFilter::In { field, value } => value
            .iter()
            .any(|scalar| scalar_matches(*field, scalar, seq, message)),
        QueryFilter::Contains { field, value } => {
            if *field == QueryField::ReplyTo {
                reply_targets(message).any(|target| target.contains(value))
            } else {
                field_string(*field, message).contains(value)
            }
        }
    }
}

fn compare_ordered(
    field: QueryField,
    value: &QueryScalar,
    seq: i64,
    _message: &Message,
    predicate: impl FnOnce(i64, i64) -> bool,
) -> bool {
    if field != QueryField::Seq {
        return false;
    }
    match value {
        QueryScalar::Integer(right) => predicate(seq, *right),
        QueryScalar::String(_) => false,
    }
}

fn scalar_matches(field: QueryField, scalar: &QueryScalar, seq: i64, message: &Message) -> bool {
    if field == QueryField::Seq {
        return match scalar {
            QueryScalar::Integer(right) => seq == *right,
            QueryScalar::String(_) => false,
        };
    }
    match scalar_string(scalar) {
        Some(text) => {
            if field == QueryField::ReplyTo {
                reply_targets(message).any(|target| target.as_str() == text)
            } else {
                field_string(field, message) == text
            }
        }
        None => false,
    }
}

fn reply_targets(message: &Message) -> impl Iterator<Item = String> {
    let mut targets = ccb_proto::content::quote_message_ids(&message.content);
    if targets.is_empty() {
        targets.push(String::new());
    }
    targets.into_iter()
}

fn scalar_string(scalar: &QueryScalar) -> Option<&str> {
    match scalar {
        QueryScalar::String(text) => Some(text),
        QueryScalar::Integer(_) => None,
    }
}

fn field_string(field: QueryField, message: &Message) -> &str {
    match field {
        QueryField::Seq => "",
        QueryField::MessageId => message.id.as_str(),
        QueryField::OriginRoomId => message.origin_room_id.as_str(),
        QueryField::Speaker => message.speaker.as_str(),
        QueryField::NativeMessageId => message.native_message_id.as_deref().unwrap_or(""),
        QueryField::ReplyTo => first_quote_target(&message.content),
        QueryField::ContentText => content_text(&message.content),
    }
}

fn first_quote_target(content: &serde_json::Value) -> &str {
    content
        .get("segments")
        .and_then(serde_json::Value::as_array)
        .and_then(|segments| {
            segments.iter().find(|segment| {
                segment.get("type").and_then(serde_json::Value::as_str) == Some("quote")
            })
        })
        .and_then(|segment| segment.get("message_id"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

fn content_text(content: &serde_json::Value) -> &str {
    content
        .get("text")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
}
