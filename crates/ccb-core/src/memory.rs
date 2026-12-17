use crate::repository::{Repository, StoreError};
use ccb_proto::ids::{MergedRoomId, MessageId, RoomId};
use ccb_proto::message::{Delivery, DeliveryKey, Message, MessageProjection};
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
            .find(|d| &d.target_room_id == room_id && d.native_id.as_deref() == Some(native_id))
            .map(Delivery::key)
    }
}
