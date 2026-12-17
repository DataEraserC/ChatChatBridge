use ccb_proto::room::{RoomMember, SenderRef};
use std::collections::BTreeMap;

/// RoomMember 基础数据模型的内存目录（官方控制面在 P5）。
#[derive(Default)]
pub struct MemberDirectory {
    members: BTreeMap<SenderRef, RoomMember>,
}

impl MemberDirectory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert(&mut self, member: RoomMember) {
        self.members.insert(member.sender.clone(), member);
    }

    pub fn get(&self, sender: &SenderRef) -> Option<&RoomMember> {
        self.members.get(sender)
    }

    pub fn remove(&mut self, sender: &SenderRef) -> Option<RoomMember> {
        self.members.remove(sender)
    }

    pub fn len(&self) -> usize {
        self.members.len()
    }

    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &RoomMember> {
        self.members.values()
    }
}
