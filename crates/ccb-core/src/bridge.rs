use crate::broadcast::{plan_broadcast, plan_reply_broadcast};
use crate::error::CoreError;
use crate::profile::{decode_avatar, normalize_name, normalize_public_url, sha256_hex};
use crate::query::{MessageQuery, MessageQueryResult};
use crate::repository::Repository;
use ccb_proto::content::MessagePartRef;
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{
    AdapterId, MergedRoomId, MessageId, RoomId, RoomSnapshotId, SenderId, SenderSnapshotId,
};
use ccb_proto::message::{
    Delivery, DeliveryKey, DeliveryPart, DeliveryStatus, Message, MessageRemoval,
    MessageRemovalKind,
};
use ccb_proto::port::{
    DeliverOutcome, DeliverRequest, InboundEnvelope, IngestOutcome, PortError, ReplyTarget,
};
use ccb_proto::profile::{
    AvatarData, AvatarInput, AvatarRef, AvatarRepresentation, AvatarSet, AvatarUrl, RoomSnapshot,
    SenderProfile, SenderSnapshot,
};
use ccb_proto::room::{MergedRoom, MergedRoomMembership, Room};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FlushReport {
    pub attempted: usize,
    pub sent: usize,
    pub failed: usize,
    pub unknown: usize,
    pub skipped: usize,
    /// 仍为 Pending、下次可重试（可重试失败或端口可重试错误）。
    pub pending_retry: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeliveryEffect {
    Sent,
    Failed,
    Pending,
    Unknown,
    Skipped,
}

fn apply_sent_parts<R: Repository>(repo: &R, delivery: &mut Delivery, parts: Vec<DeliveryPart>) {
    let mut cleaned: Vec<DeliveryPart> = Vec::new();
    let mut error: Option<String> = None;
    if parts.is_empty() {
        error = Some("adapter returned Sent with no native_id".to_string());
    }
    for part in parts {
        let native_id = part.native_id.trim();
        if native_id.is_empty() {
            error = Some("adapter returned Sent with empty native_id".to_string());
            break;
        }
        if cleaned
            .iter()
            .any(|existing| existing.native_id == native_id)
        {
            continue;
        }
        if let Some(existing) = repo
            .delivery_by_native_id(&delivery.target_room_id, native_id)
            .filter(|existing| existing != &delivery.key())
        {
            error = Some(format!(
                "adapter returned duplicate native_id {native_id} in {} (already used by {})",
                delivery.target_room_id, existing.message_id
            ));
            break;
        }
        cleaned.push(DeliveryPart {
            native_id: native_id.to_string(),
            part: part.part,
        });
    }
    if let Some(error) = error {
        delivery.status = DeliveryStatus::Failed;
        delivery.clear_parts();
        delivery.error = Some(error);
        delivery.skip_reason = None;
    } else {
        delivery.parts = cleaned;
        delivery.status = DeliveryStatus::Sent;
        delivery.error = None;
        delivery.skip_reason = None;
    }
}

fn apply_delivery_outcome<R: Repository>(
    repo: &R,
    delivery: &mut Delivery,
    outcome: DeliverOutcome,
) -> DeliveryEffect {
    match outcome {
        DeliverOutcome::Sent { parts } => {
            apply_sent_parts(repo, delivery, parts);
            if delivery.status == DeliveryStatus::Sent {
                DeliveryEffect::Sent
            } else {
                DeliveryEffect::Failed
            }
        }
        DeliverOutcome::Failed { error, retryable } => {
            delivery.clear_parts();
            delivery.error = Some(error);
            delivery.skip_reason = None;
            if retryable {
                delivery.status = DeliveryStatus::Pending;
                DeliveryEffect::Pending
            } else {
                delivery.status = DeliveryStatus::Failed;
                DeliveryEffect::Failed
            }
        }
        DeliverOutcome::Unknown { error } => {
            delivery.status = DeliveryStatus::Unknown;
            delivery.clear_parts();
            delivery.error = error;
            delivery.skip_reason = None;
            DeliveryEffect::Unknown
        }
        DeliverOutcome::Skipped { reason } => {
            delivery.status = DeliveryStatus::Skipped;
            delivery.clear_parts();
            delivery.error = None;
            delivery.skip_reason = Some(reason);
            DeliveryEffect::Skipped
        }
    }
}

fn part_covers(target: &MessagePartRef, source: &MessagePartRef) -> bool {
    match (target, source) {
        (MessagePartRef::Attribution, MessagePartRef::Attribution) => true,
        (MessagePartRef::File { segment: a }, MessagePartRef::File { segment: b }) => a == b,
        (MessagePartRef::Body { segments: a }, MessagePartRef::Body { segments: b }) => {
            b.iter().all(|segment| a.contains(segment))
        }
        (MessagePartRef::Body { segments: a }, MessagePartRef::File { segment }) => {
            a.contains(segment)
        }
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedReplyTarget {
    message_id: MessageId,
    part: Option<MessagePartRef>,
}

fn is_quote_segment(segment: &Value) -> bool {
    segment.get("type").and_then(Value::as_str) == Some("quote")
}

fn set_canonical_quotes(
    content: &Value,
    targets: &[ResolvedReplyTarget],
    strip_existing: bool,
) -> Result<Value, CoreError> {
    let canonical = ccb_proto::content::canonicalize_content(content).map_err(|message| {
        CoreError::new(
            ErrorCode::InvalidArgument,
            format!("invalid canonical content: {message}"),
        )
    })?;
    let mut object = canonical
        .as_object()
        .cloned()
        .ok_or_else(|| CoreError::new(ErrorCode::InvalidArgument, "content must be an object"))?;
    let mut segments = object
        .get("segments")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| {
            CoreError::new(
                ErrorCode::InvalidArgument,
                "content.segments must be an array",
            )
        })?;
    if strip_existing {
        segments.retain(|segment| !is_quote_segment(segment));
    }
    for target in targets.iter().rev() {
        let already_present = segments.iter().any(|segment| {
            is_quote_segment(segment)
                && segment.get("message_id").and_then(Value::as_str)
                    == Some(target.message_id.as_str())
                && ccb_proto::content::quote_part(segment) == target.part
        });
        if !already_present {
            let mut quote = json!({"type": "quote", "message_id": target.message_id.as_str()});
            if let Some(part) = &target.part {
                if let Ok(value) = serde_json::to_value(part) {
                    quote["part"] = value;
                }
            }
            segments.insert(0, quote);
        }
    }
    object.insert("segments".into(), Value::Array(segments));
    let content = Value::Object(object);
    ccb_proto::content::canonicalize_content(&content).map_err(|message| {
        CoreError::new(
            ErrorCode::InvalidArgument,
            format!("invalid canonical content: {message}"),
        )
    })
}

pub struct Bridge<R: Repository> {
    bridge_id: String,
    repo: R,
    next_id: Arc<AtomicU64>,
    next_snapshot_id: Arc<AtomicU64>,
}

impl<R: Repository> Bridge<R> {
    pub fn new(bridge_id: impl Into<String>, repo: R) -> Self {
        Self {
            bridge_id: bridge_id.into(),
            repo,
            next_id: Arc::new(AtomicU64::new(0)),
            next_snapshot_id: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn fork_with_repo(&self, repo: R) -> Self {
        Self {
            bridge_id: self.bridge_id.clone(),
            repo,
            next_id: self.next_id.clone(),
            next_snapshot_id: self.next_snapshot_id.clone(),
        }
    }

    pub fn bridge_id(&self) -> &str {
        &self.bridge_id
    }

    pub fn repository(&self) -> &R {
        &self.repo
    }

    pub fn repository_mut(&mut self) -> &mut R {
        &mut self.repo
    }

    fn allocate_message_id(&mut self) -> MessageId {
        loop {
            let seq = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
            let candidate = MessageId::new(format!("{}-msg-{}", self.bridge_id, seq));
            if self.repo.get_message(&candidate).is_none() {
                return candidate;
            }
        }
    }

    pub fn register_room(&mut self, room: Room) {
        self.repo.upsert_room(room);
    }
    fn allocate_room_snapshot_id(&mut self) -> RoomSnapshotId {
        loop {
            let seq = self.next_snapshot_id.fetch_add(1, Ordering::SeqCst) + 1;
            let candidate = RoomSnapshotId::new(format!("{}-rs-{}", self.bridge_id, seq));
            if self.repo.get_room_snapshot(&candidate).is_none() {
                return candidate;
            }
        }
    }

    fn allocate_sender_snapshot_id(&mut self) -> SenderSnapshotId {
        loop {
            let seq = self.next_snapshot_id.fetch_add(1, Ordering::SeqCst) + 1;
            let candidate = SenderSnapshotId::new(format!("{}-ss-{}", self.bridge_id, seq));
            if self.repo.get_sender_snapshot(&candidate).is_none() {
                return candidate;
            }
        }
    }

    fn store_avatar(
        &mut self,
        avatar: Option<AvatarSet<AvatarInput>>,
    ) -> Result<Option<AvatarSet<AvatarRef>>, CoreError> {
        let Some(avatar) = avatar else {
            return Ok(None);
        };
        let mut representations = Vec::new();
        for representation in avatar.into_vec() {
            let reference = match representation {
                AvatarInput::Blob {
                    media_type,
                    data_base64,
                } => {
                    let blob = decode_avatar(&AvatarData {
                        media_type,
                        data_base64,
                    })
                    .map_err(|message| CoreError::new(ErrorCode::InvalidArgument, message))?;
                    let reference = AvatarRef::Blob {
                        hash: blob.hash.clone(),
                        media_type: blob.media_type.clone(),
                    };
                    self.repo.put_avatar_blob(blob);
                    reference
                }
                AvatarInput::PublicUrl { url } => {
                    let url = normalize_public_url(&url)
                        .map_err(|message| CoreError::new(ErrorCode::InvalidArgument, message))?;
                    let hash = sha256_hex(url.as_bytes());
                    let reference = AvatarRef::PublicUrl { hash: hash.clone() };
                    self.repo.put_avatar_url(AvatarUrl { hash, url });
                    reference
                }
            };
            if !representations.contains(&reference) {
                representations.push(reference);
            }
        }
        if representations.is_empty() {
            Ok(None)
        } else {
            Ok(Some(AvatarSet::new(representations)))
        }
    }

    fn resolve_avatar(
        &self,
        avatar: Option<&AvatarSet<AvatarRef>>,
    ) -> Option<AvatarSet<AvatarRepresentation>> {
        let avatar = avatar?;
        let mut representations = Vec::new();
        for reference in &avatar.representations {
            match reference {
                AvatarRef::Blob { hash, media_type } => {
                    representations.push(AvatarRepresentation::Blob {
                        hash: hash.clone(),
                        media_type: media_type.clone(),
                    });
                }
                AvatarRef::PublicUrl { hash } => {
                    if let Some(url) = self.repo.get_avatar_url(hash) {
                        representations.push(AvatarRepresentation::PublicUrl { url: url.url });
                    }
                }
            }
        }
        if representations.is_empty() {
            None
        } else {
            Some(AvatarSet::new(representations))
        }
    }

    /// 应用适配器上报的完整房间展示资料；资料未变化时复用最新快照。
    pub fn apply_room_profile(
        &mut self,
        room_id: &RoomId,
        name: Option<String>,
        avatar: Option<AvatarSet<AvatarInput>>,
    ) -> Result<RoomSnapshot, CoreError> {
        let mut room = self.repo.get_room(room_id).ok_or_else(|| {
            CoreError::new(ErrorCode::TargetNotFound, format!("unknown room {room_id}"))
        })?;
        let name = normalize_name(name);
        let avatar = self.store_avatar(avatar)?;
        let snapshot = match self.repo.latest_room_snapshot(room_id) {
            Some(latest) if latest.name == name && latest.avatar == avatar => latest,
            _ => {
                let snapshot = RoomSnapshot {
                    id: self.allocate_room_snapshot_id(),
                    room_id: room_id.clone(),
                    name: name.clone(),
                    avatar: avatar.clone(),
                };
                self.repo.put_room_snapshot(snapshot.clone());
                snapshot
            }
        };
        room.name = name;
        room.avatar = avatar;
        self.repo.upsert_room(room);
        Ok(snapshot)
    }

    /// 确保房间已有快照，使后续消息即使遇到资料缺失也固定引用一个历史值。
    pub fn ensure_room_snapshot(&mut self, room_id: &RoomId) -> Result<RoomSnapshot, CoreError> {
        if let Some(latest) = self.repo.latest_room_snapshot(room_id) {
            return Ok(latest);
        }
        let room = self.repo.get_room(room_id).ok_or_else(|| {
            CoreError::new(ErrorCode::TargetNotFound, format!("unknown room {room_id}"))
        })?;
        let snapshot = RoomSnapshot {
            id: self.allocate_room_snapshot_id(),
            room_id: room_id.clone(),
            name: normalize_name(room.name),
            avatar: room.avatar,
        };
        self.repo.put_room_snapshot(snapshot.clone());
        Ok(snapshot)
    }

    /// 应用发送者展示资料；资料未变化时复用最新快照。
    pub fn apply_sender_profile(
        &mut self,
        room_id: &RoomId,
        sender_id: &SenderId,
        profile: SenderProfile,
    ) -> Result<SenderSnapshot, CoreError> {
        let nickname = normalize_name(profile.nickname);
        let card = normalize_name(profile.card);
        let avatar = self.store_avatar(profile.avatar)?;
        let snapshot = match self.repo.latest_sender_snapshot(room_id, sender_id) {
            Some(latest)
                if latest.nickname == nickname
                    && latest.card == card
                    && latest.avatar == avatar =>
            {
                latest
            }
            _ => {
                let snapshot = SenderSnapshot {
                    id: self.allocate_sender_snapshot_id(),
                    room_id: room_id.clone(),
                    sender_id: sender_id.clone(),
                    nickname,
                    card,
                    avatar,
                };
                self.repo.put_sender_snapshot(snapshot.clone());
                snapshot
            }
        };
        Ok(snapshot)
    }

    /// 确保发送者有快照；不覆盖已有资料。
    pub fn ensure_sender_snapshot(
        &mut self,
        room_id: &RoomId,
        sender_id: &SenderId,
    ) -> Result<SenderSnapshot, CoreError> {
        if let Some(latest) = self.repo.latest_sender_snapshot(room_id, sender_id) {
            return Ok(latest);
        }
        let snapshot = SenderSnapshot {
            id: self.allocate_sender_snapshot_id(),
            room_id: room_id.clone(),
            sender_id: sender_id.clone(),
            nickname: None,
            card: None,
            avatar: None,
        };
        self.repo.put_sender_snapshot(snapshot.clone());
        Ok(snapshot)
    }

    pub fn register_merged_room(&mut self, merged: MergedRoom) {
        self.repo.put_merged_room(merged);
    }

    pub fn link_room(
        &mut self,
        merged_room_id: MergedRoomId,
        room_id: RoomId,
    ) -> Result<(), CoreError> {
        self.repo
            .add_membership(MergedRoomMembership {
                merged_room_id,
                room_id,
            })
            .map_err(|e| CoreError::new(ErrorCode::InvalidArgument, e.to_string()))
    }

    /// 解析平台原生回复目标：先查该房间自己的入站消息，再查该房间内的历史投递，
    /// 并保留该原生消息承载的 canonical 语义部分。
    fn resolve_reply_target(
        &self,
        room_id: &RoomId,
        native_id: &str,
    ) -> Option<ResolvedReplyTarget> {
        if let Some(message_id) = self.repo.message_by_native(room_id, native_id) {
            return Some(ResolvedReplyTarget {
                message_id,
                part: None,
            });
        }
        let key = self.repo.delivery_by_native_id(room_id, native_id)?;
        let part = self
            .repo
            .get_delivery(&key)
            .and_then(|delivery| {
                delivery
                    .part_for_native_id(native_id)
                    .map(|part| part.part.clone())
            })
            .flatten();
        Some(ResolvedReplyTarget {
            message_id: key.message_id,
            part,
        })
    }

    /// 取一条 canonical Message 在目标房间中承载指定语义部分的原生消息 ID。
    fn quote_native_id_in_room(
        &self,
        message: &Message,
        target_room_id: &RoomId,
        source_part: Option<&MessagePartRef>,
    ) -> Option<String> {
        if &message.origin_room_id == target_room_id {
            return message
                .native_message_id
                .clone()
                .filter(|id| !id.trim().is_empty());
        }
        let delivery = self
            .repo
            .get_delivery(&DeliveryKey {
                message_id: message.id.clone(),
                target_room_id: target_room_id.clone(),
            })
            .filter(|delivery| delivery.status == DeliveryStatus::Sent)?;
        let primary = || {
            delivery
                .primary_native_id()
                .map(str::to_string)
                .filter(|id| !id.trim().is_empty())
        };
        let Some(source_part) = source_part else {
            return primary();
        };
        if let Some(exact) = delivery
            .parts
            .iter()
            .find(|part| part.part.as_ref() == Some(source_part))
            .filter(|part| !part.native_id.trim().is_empty())
        {
            return Some(exact.native_id.clone());
        }
        let mut covering: Vec<(usize, usize, &DeliveryPart)> = Vec::new();
        for (index, part) in delivery.parts.iter().enumerate() {
            if part.native_id.trim().is_empty() {
                continue;
            }
            let cost = match &part.part {
                None => usize::MAX / 2,
                Some(target_part) if part_covers(target_part, source_part) => match target_part {
                    MessagePartRef::Body { segments } => segments.len(),
                    MessagePartRef::Attribution => 0,
                    MessagePartRef::File { .. } => 1,
                },
                Some(_) => continue,
            };
            covering.push((cost, index, part));
        }
        covering.sort_by_key(|(cost, index, _)| (*cost, *index));
        covering
            .first()
            .map(|(_, _, part)| part.native_id.clone())
            .or_else(primary)
    }

    /// 构造投递到目标房间的 `quote` 段；目标房间无法原生引用时返回 `None`。
    fn quote_segment_for(
        &self,
        referenced: &Message,
        target_room_id: &RoomId,
        source_part: Option<&MessagePartRef>,
    ) -> Option<Value> {
        let target_native_id =
            self.quote_native_id_in_room(referenced, target_room_id, source_part)?;
        let sender = referenced
            .sender_snapshot_id
            .as_ref()
            .and_then(|id| self.repo.get_sender_snapshot(id))
            .and_then(|snapshot| snapshot.display_name().map(str::to_string))
            .unwrap_or_else(|| referenced.speaker.clone());
        let (preview, _) = ccb_proto::content::quote_preview_for_part_with_truncated(
            &referenced.content,
            source_part,
        );
        let mut segment = json!({
            "type": "quote",
            "message_id": target_native_id,
            "sender": sender,
        });
        if !preview.is_empty() {
            segment["text"] = json!(preview);
        }
        Some(segment)
    }
    /// 收集本次投递应携带的 canonical 回复目标摘要。
    /// 引用关系完全来自 canonical `content.segments` 中的 `quote` 段。
    fn reply_targets_for(&self, message: &Message) -> Vec<ReplyTarget> {
        let mut targets = Vec::new();
        for id in ccb_proto::content::quote_message_ids(&message.content) {
            let referenced_id = MessageId::new(id);
            let Some(referenced) = self.repo.get_message(&referenced_id) else {
                continue;
            };
            let sender_name = referenced
                .sender_snapshot_id
                .as_ref()
                .and_then(|snapshot_id| self.repo.get_sender_snapshot(snapshot_id))
                .and_then(|snapshot| snapshot.display_name().map(str::to_string));
            let (preview, truncated) =
                ccb_proto::content::quote_preview_with_truncated(&referenced.content);
            let text = if preview.is_empty() {
                None
            } else if truncated {
                Some(format!(
                    "{preview}（内容过长已截断；原始消息 ID：{}，可用 ccb:query_messages 查询完整原文）",
                    referenced.id.as_str()
                ))
            } else {
                Some(preview)
            };
            targets.push(ReplyTarget {
                message_id: referenced.id,
                speaker: referenced.speaker,
                sender_name,
                text,
            });
        }
        targets
    }

    /// 为一次具体投递重写正文里的 `quote` 段，并给出与最终 segments 平行的原 canonical 下标映射。
    /// 引用关系只由 core 这一处按目标房间解析成该房间的原生消息 ID，
    /// 适配器不需要知道来源平台，也不会看到目标平台无法解析的外部 ID。
    fn content_for_target(
        &self,
        message: &Message,
        target_room_id: &RoomId,
    ) -> (Value, Vec<Option<u32>>) {
        let Some(segments) = message.content.get("segments").and_then(Value::as_array) else {
            return (
                message.content.clone(),
                ccb_proto::port::identity_content_sources(&message.content),
            );
        };
        let identity = || {
            (0..segments.len())
                .map(|index| Some(index as u32))
                .collect()
        };
        if !segments.iter().any(is_quote_segment) {
            return (message.content.clone(), identity());
        }
        let mut rewritten = Vec::with_capacity(segments.len());
        let mut sources: Vec<Option<u32>> = Vec::with_capacity(segments.len());
        for (index, segment) in segments.iter().enumerate() {
            if !is_quote_segment(segment) {
                rewritten.push(segment.clone());
                sources.push(Some(index as u32));
                continue;
            }
            let Some(quoted_id) = segment
                .get("message_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let Some(referenced) = self.repo.get_message(&MessageId::new(quoted_id)) else {
                continue;
            };
            let part = ccb_proto::content::quote_part(segment);
            if let Some(quote) = self.quote_segment_for(&referenced, target_room_id, part.as_ref())
            {
                rewritten.push(quote);
                sources.push(Some(index as u32));
            }
        }
        if rewritten.is_empty() {
            let text = message
                .content
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            return (ccb_proto::content::text_content(text), vec![None]);
        }
        let mut out = message.content.clone();
        if let Some(object) = out.as_object_mut() {
            object.insert("segments".into(), Value::Array(rewritten));
        }
        (
            ccb_proto::content::canonicalize_content(&out).unwrap_or(out),
            sources,
        )
    }

    /// 目标房间显式声明不支持 `card` 时（`capabilities.card = false` 或
    /// `capabilities.card.supported = false`），在投递前把卡片段降级为文本段，
    /// 同时保持 `content_sources` 与 segments 的平行映射。
    fn downgrade_unsupported_cards(
        &self,
        content: Value,
        sources: Vec<Option<u32>>,
        target_room_id: &RoomId,
    ) -> (Value, Vec<Option<u32>>) {
        let Some(room) = self.repo.get_room(target_room_id) else {
            return (content, sources);
        };
        let supported = match room.capabilities.get("card") {
            None => true,
            Some(Value::Bool(value)) => *value,
            Some(Value::Object(object)) => object
                .get("supported")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            Some(_) => true,
        };
        if supported {
            return (content, sources);
        }
        let Some(segments) = content.get("segments").and_then(Value::as_array) else {
            return (content, sources);
        };
        if !segments
            .iter()
            .any(|segment| segment.get("type").and_then(Value::as_str) == Some("card"))
        {
            return (content, sources);
        }
        let mut rewritten = Vec::with_capacity(segments.len());
        let mut rewritten_sources = Vec::with_capacity(sources.len());
        for (index, segment) in segments.iter().enumerate() {
            let source = sources.get(index).copied().flatten();
            if segment.get("type").and_then(Value::as_str) == Some("card") {
                let Some(card_value) = segment.get("card") else {
                    continue;
                };
                let Ok(card) = serde_json::from_value::<ccb_proto::card::Card>(card_value.clone())
                else {
                    continue;
                };
                rewritten.push(json!({"type": "text", "text": card.plain_text()}));
                rewritten_sources.push(source);
            } else {
                rewritten.push(segment.clone());
                rewritten_sources.push(source);
            }
        }
        let mut out = content;
        if let Some(object) = out.as_object_mut() {
            object.insert("segments".into(), Value::Array(rewritten));
        }
        (
            ccb_proto::content::canonicalize_content(&out).unwrap_or(out),
            rewritten_sources,
        )
    }

    /// 入站消息：落 canonical Message、按 origin_room 投影并创建投递。
    /// Delivery 不是 Message，不会触发二次广播。
    pub fn ingest(&mut self, envelope: InboundEnvelope) -> Result<IngestOutcome, CoreError> {
        if envelope.origin_bridge_id.as_deref() == Some(self.bridge_id.as_str())
            || self
                .repo
                .delivery_by_native_id(&envelope.room_id, &envelope.native_message_id)
                .is_some()
        {
            return Ok(IngestOutcome::IgnoredEcho);
        }

        let room = self.repo.get_room(&envelope.room_id).ok_or_else(|| {
            CoreError::new(
                ErrorCode::TargetNotFound,
                format!("unknown room {}", envelope.room_id),
            )
        })?;

        if let Some(message_id) = self
            .repo
            .message_by_native(&room.id, &envelope.native_message_id)
        {
            return Ok(IngestOutcome::Duplicate { message_id });
        }

        let message_id = self.allocate_message_id();
        let mut reply_targets: Vec<ResolvedReplyTarget> = Vec::new();
        for raw in &envelope.reply_to_native_ids {
            let native_id = raw.trim();
            if native_id.is_empty() {
                continue;
            }
            if let Some(resolved) = self.resolve_reply_target(&room.id, native_id)
                && !reply_targets.contains(&resolved)
            {
                reply_targets.push(resolved);
            }
        }
        let content = set_canonical_quotes(&envelope.content, &reply_targets, true)?;
        let room_snapshot = self.ensure_room_snapshot(&room.id)?;
        let sender_snapshot = match envelope.sender_profile.clone() {
            Some(profile) => self.apply_sender_profile(&room.id, &envelope.sender_id, profile)?,
            None => self.ensure_sender_snapshot(&room.id, &envelope.sender_id)?,
        };
        let message = Message {
            id: message_id.clone(),
            origin_room_id: room.id.clone(),
            speaker: envelope.sender_id.to_string(),
            content,
            origin_bridge_id: envelope.origin_bridge_id.clone(),
            native_message_id: Some(envelope.native_message_id),
            origin_room_snapshot_id: Some(room_snapshot.id),
            sender_snapshot_id: Some(sender_snapshot.id),
            ephemeral: false,
            removals: Vec::new(),
        };

        let origin_memberships = self.repo.memberships_for_room(&room.id);
        let plan = plan_broadcast(&room.id, &origin_memberships, |merged| {
            self.repo.rooms_in_merged_room(merged)
        });
        let deliveries = self.build_deliveries(&message_id, plan.target_rooms)?;
        self.repo
            .commit_new_message(message, &plan.projection_merged_rooms, deliveries)
            .map_err(|e| CoreError::new(ErrorCode::Conflict, e.to_string()))?;

        Ok(IngestOutcome::Accepted { message_id })
    }

    /// 生成一条 CCB 自己的新消息（如指令的工具返回值）并投递：
    /// 广播域与同源房间的消息相同，但**包含源房间自身**。
    /// 该消息不经过入站管线，不会被再次当作新消息或重复匹配指令。
    pub fn publish_reply(
        &mut self,
        origin_room_id: &RoomId,
        speaker: impl Into<String>,
        content: Value,
        reply_to: Option<MessageId>,
    ) -> Result<MessageId, CoreError> {
        let room = self.repo.get_room(origin_room_id).ok_or_else(|| {
            CoreError::new(
                ErrorCode::TargetNotFound,
                format!("unknown room {origin_room_id}"),
            )
        })?;

        let message_id = self.allocate_message_id();
        let speaker = speaker.into();
        let room_snapshot = self.ensure_room_snapshot(&room.id)?;
        let sender_snapshot =
            self.ensure_sender_snapshot(&room.id, &SenderId::new(speaker.clone()))?;
        let content = match reply_to {
            Some(target) => set_canonical_quotes(
                &content,
                &[ResolvedReplyTarget {
                    message_id: target,
                    part: None,
                }],
                false,
            )?,
            None => ccb_proto::content::canonicalize_content(&content).map_err(|message| {
                CoreError::new(
                    ErrorCode::InvalidArgument,
                    format!("invalid canonical content: {message}"),
                )
            })?,
        };
        let message = Message {
            id: message_id.clone(),
            origin_room_id: room.id.clone(),
            speaker,
            content,
            origin_bridge_id: Some(self.bridge_id.clone()),
            native_message_id: None,
            origin_room_snapshot_id: Some(room_snapshot.id),
            sender_snapshot_id: Some(sender_snapshot.id),
            ephemeral: false,
            removals: Vec::new(),
        };

        let origin_memberships = self.repo.memberships_for_room(&room.id);
        let plan = plan_reply_broadcast(&room.id, &origin_memberships, |merged| {
            self.repo.rooms_in_merged_room(merged)
        });
        let deliveries = self.build_deliveries(&message_id, plan.target_rooms)?;
        self.repo
            .commit_new_message(message, &plan.projection_merged_rooms, deliveries)
            .map_err(|e| CoreError::new(ErrorCode::Conflict, e.to_string()))?;

        Ok(message_id)
    }

    fn build_generated_message(
        &mut self,
        origin_room_id: &RoomId,
        speaker: String,
        content: Value,
    ) -> Result<Message, CoreError> {
        self.repo.get_room(origin_room_id).ok_or_else(|| {
            CoreError::new(
                ErrorCode::TargetNotFound,
                format!("unknown room {origin_room_id}"),
            )
        })?;
        let message_id = self.allocate_message_id();
        let room_snapshot = self.ensure_room_snapshot(origin_room_id)?;
        let sender_snapshot =
            self.ensure_sender_snapshot(origin_room_id, &SenderId::new(speaker.clone()))?;
        let content = ccb_proto::content::canonicalize_content(&content).map_err(|message| {
            CoreError::new(
                ErrorCode::InvalidArgument,
                format!("invalid canonical content: {message}"),
            )
        })?;
        Ok(Message {
            id: message_id,
            origin_room_id: origin_room_id.clone(),
            speaker,
            content,
            origin_bridge_id: Some(self.bridge_id.clone()),
            native_message_id: None,
            origin_room_snapshot_id: Some(room_snapshot.id),
            sender_snapshot_id: Some(sender_snapshot.id),
            ephemeral: false,
            removals: Vec::new(),
        })
    }

    fn build_deliveries(
        &self,
        message_id: &MessageId,
        target_rooms: impl IntoIterator<Item = RoomId>,
    ) -> Result<Vec<Delivery>, CoreError> {
        let mut deliveries = Vec::new();
        for target_room_id in target_rooms {
            let target_room = self.repo.get_room(&target_room_id).ok_or_else(|| {
                CoreError::new(
                    ErrorCode::TargetNotFound,
                    format!("unknown room {target_room_id}"),
                )
            })?;
            deliveries.push(Delivery {
                message_id: message_id.clone(),
                target_room_id: target_room.id,
                status: DeliveryStatus::Pending,
                parts: Vec::new(),
                error: None,
                skip_reason: None,
            });
        }
        Ok(deliveries)
    }

    /// `ccb:send`：以源房间身份正常发言，按源房间所属 MergedRoom 投影并广播。
    /// 投影到所有包含源房间的 MergedRoom，投递给这些集合成员的并集减去源房间自身。
    pub fn send_from_room(
        &mut self,
        origin_room_id: &RoomId,
        speaker: impl Into<String>,
        content: Value,
    ) -> Result<MessageId, CoreError> {
        let message = self.build_generated_message(origin_room_id, speaker.into(), content)?;
        let origin_memberships = self.repo.memberships_for_room(origin_room_id);
        let plan = plan_broadcast(origin_room_id, &origin_memberships, |merged| {
            self.repo.rooms_in_merged_room(merged)
        });
        let deliveries = self.build_deliveries(&message.id, plan.target_rooms)?;
        let message_id = message.id.clone();
        self.repo
            .commit_new_message(message, &plan.projection_merged_rooms, deliveries)
            .map_err(|e| CoreError::new(ErrorCode::Conflict, e.to_string()))?;
        Ok(message_id)
    }

    /// 底层单房间定向投递（不写投影），仅供 `ccb:dispatch` 等特殊工具使用；
    /// 普通发言应走 `send_from_room`。
    pub fn send_to_room(
        &mut self,
        source_room_id: &RoomId,
        target_room_id: &RoomId,
        speaker: impl Into<String>,
        content: Value,
    ) -> Result<MessageId, CoreError> {
        let message = self.build_generated_message(source_room_id, speaker.into(), content)?;
        let deliveries =
            self.build_deliveries(&message.id, std::iter::once(target_room_id.clone()))?;
        let message_id = message.id.clone();
        self.repo
            .commit_new_message(message, &BTreeSet::new(), deliveries)
            .map_err(|e| CoreError::new(ErrorCode::Conflict, e.to_string()))?;
        Ok(message_id)
    }

    /// 发布一条可撤回的临时广播（如“正在处理”）：像普通回复一样落库、投影并
    /// 生成投递记录，标记 `ephemeral`；返回按房间准备好的投递请求，由网关直接
    /// 交给支持临时消息能力的适配器发送，完成后再回写撤回状态。
    pub fn publish_ephemeral_broadcast(
        &mut self,
        reply_to: &MessageId,
        command: &str,
    ) -> Result<(MessageId, Vec<(AdapterId, DeliveryKey, DeliverRequest)>), CoreError> {
        let referenced = self.repo.get_message(reply_to).ok_or_else(|| {
            CoreError::new(
                ErrorCode::TargetNotFound,
                format!("unknown message {reply_to}"),
            )
        })?;
        let text = format!("正在处理 /{command}，请稍候…");
        let content = json!({
            "text": text,
            "segments": [
                {"type": "quote", "message_id": reply_to.as_str()},
                {"type": "text", "text": text}
            ]
        });
        let mut message =
            self.build_generated_message(&referenced.origin_room_id, "content".into(), content)?;
        message.ephemeral = true;
        let message_id = message.id.clone();
        let origin_memberships = self.repo.memberships_for_room(&referenced.origin_room_id);
        let plan =
            plan_reply_broadcast(&referenced.origin_room_id, &origin_memberships, |merged| {
                self.repo.rooms_in_merged_room(merged)
            });
        let deliveries = self.build_deliveries(&message_id, plan.target_rooms)?;
        let keys: Vec<DeliveryKey> = deliveries.iter().map(Delivery::key).collect();
        self.repo
            .commit_new_message(message, &plan.projection_merged_rooms, deliveries)
            .map_err(|e| CoreError::new(ErrorCode::Conflict, e.to_string()))?;
        let mut prepared = Vec::new();
        for key in keys {
            let (adapter_id, request) = self.prepare_delivery_request(&key)?;
            prepared.push((adapter_id, key, request));
        }
        Ok((message_id, prepared))
    }

    /// 标记某房间的原生消息已被删除/撤回，更新 canonical Message 的
    /// `removals`（同一房间同一条原生消息幂等）。
    pub fn mark_message_removed(
        &mut self,
        room_id: &RoomId,
        native_message_id: &str,
        kind: MessageRemovalKind,
    ) -> Result<Option<MessageId>, CoreError> {
        let message_id = self
            .repo
            .message_by_native(room_id, native_message_id)
            .or_else(|| {
                self.repo
                    .delivery_by_native_id(room_id, native_message_id)
                    .map(|key| key.message_id)
            });
        let Some(message_id) = message_id else {
            return Ok(None);
        };
        let Some(mut message) = self.repo.get_message(&message_id) else {
            return Ok(None);
        };
        let already_recorded = message.removals.iter().any(|removal| {
            &removal.room_id == room_id && removal.native_message_id == native_message_id
        });
        if !already_recorded {
            message.removals.push(MessageRemoval {
                room_id: room_id.clone(),
                native_message_id: native_message_id.to_string(),
                kind,
            });
            self.repo
                .update_message(message)
                .map_err(|e| CoreError::new(ErrorCode::Conflict, e.to_string()))?;
        }
        Ok(Some(message_id))
    }

    /// 把一条 delivery 置为异步直发中，阻止 outbox 将其当作普通 Pending 重投。
    pub fn set_delivery_sending(&mut self, key: &DeliveryKey) -> Result<(), CoreError> {
        let Some(mut delivery) = self.repo.get_delivery(key) else {
            return Err(CoreError::new(
                ErrorCode::TargetNotFound,
                format!(
                    "unknown delivery {} -> {}",
                    key.message_id, key.target_room_id
                ),
            ));
        };
        delivery.status = DeliveryStatus::Sending;
        delivery.clear_parts();
        delivery.error = None;
        delivery.skip_reason = None;
        self.repo.put_delivery(delivery);
        Ok(())
    }

    pub fn prepare_delivery_request(
        &self,
        key: &DeliveryKey,
    ) -> Result<(AdapterId, DeliverRequest), CoreError> {
        let delivery = self.repo.get_delivery(key).ok_or_else(|| {
            CoreError::new(
                ErrorCode::TargetNotFound,
                format!(
                    "unknown delivery {} -> {}",
                    key.message_id, key.target_room_id
                ),
            )
        })?;
        let room = self
            .repo
            .get_room(&delivery.target_room_id)
            .ok_or_else(|| {
                CoreError::new(
                    ErrorCode::TargetNotFound,
                    format!("delivery target room {} missing", delivery.target_room_id),
                )
            })?;
        let message = self.repo.get_message(&delivery.message_id).ok_or_else(|| {
            CoreError::new(
                ErrorCode::Internal,
                format!("delivery message {} missing", delivery.message_id),
            )
        })?;
        let room_snapshot = message
            .origin_room_snapshot_id
            .as_ref()
            .and_then(|id| self.repo.get_room_snapshot(id));
        let sender_snapshot = message
            .sender_snapshot_id
            .as_ref()
            .and_then(|id| self.repo.get_sender_snapshot(id));
        let origin_memberships = self.repo.memberships_for_room(&message.origin_room_id);
        let target_memberships = self.repo.memberships_for_room(&delivery.target_room_id);
        let merged_room_ids: Vec<MergedRoomId> = origin_memberships
            .intersection(&target_memberships)
            .cloned()
            .collect();
        let (content, content_sources) =
            self.content_for_target(&message, &delivery.target_room_id);
        let (content, content_sources) =
            self.downgrade_unsupported_cards(content, content_sources, &delivery.target_room_id);
        let reply_targets = self.reply_targets_for(&message);
        let request = DeliverRequest {
            message_id: delivery.message_id.clone(),
            target_room_id: delivery.target_room_id.clone(),
            origin_room_id: message.origin_room_id,
            speaker: message.speaker,
            content,
            content_sources,
            origin_room_name: room_snapshot.as_ref().and_then(|s| s.name.clone()),
            origin_room_avatar: self.resolve_avatar(
                room_snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.avatar.as_ref()),
            ),
            sender_name: sender_snapshot
                .as_ref()
                .and_then(|s| s.display_name().map(str::to_string)),
            sender_avatar: self.resolve_avatar(
                sender_snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.avatar.as_ref()),
            ),
            merged_room_ids,
            reply_targets,
        };
        Ok((room.adapter_id, request))
    }

    /// 处理 outbox 里所有 Pending 投递，每次从 canonical `Message` 组装请求；
    /// 得到 `Unknown` 的投递不再自动重试（桥级 at-most-once）。
    pub fn flush_outbox<F>(&mut self, mut deliver: F) -> Result<FlushReport, CoreError>
    where
        F: FnMut(&AdapterId, DeliverRequest) -> Result<DeliverOutcome, PortError>,
    {
        let pending: Vec<Delivery> = self
            .repo
            .all_deliveries()
            .into_iter()
            .filter(|d| d.status == DeliveryStatus::Pending)
            .collect();
        let mut report = FlushReport::default();

        for mut delivery in pending {
            let room = self
                .repo
                .get_room(&delivery.target_room_id)
                .ok_or_else(|| {
                    CoreError::new(
                        ErrorCode::TargetNotFound,
                        format!("delivery target room {} missing", delivery.target_room_id),
                    )
                })?;
            let message = self.repo.get_message(&delivery.message_id).ok_or_else(|| {
                CoreError::new(
                    ErrorCode::Internal,
                    format!("delivery message {} missing", delivery.message_id),
                )
            })?;
            let room_snapshot = message
                .origin_room_snapshot_id
                .as_ref()
                .and_then(|id| self.repo.get_room_snapshot(id));
            let sender_snapshot = message
                .sender_snapshot_id
                .as_ref()
                .and_then(|id| self.repo.get_sender_snapshot(id));
            let origin_memberships = self.repo.memberships_for_room(&message.origin_room_id);
            let target_memberships = self.repo.memberships_for_room(&delivery.target_room_id);
            let merged_room_ids: Vec<MergedRoomId> = origin_memberships
                .intersection(&target_memberships)
                .cloned()
                .collect();
            let (content, content_sources) =
                self.content_for_target(&message, &delivery.target_room_id);
            let (content, content_sources) = self.downgrade_unsupported_cards(
                content,
                content_sources,
                &delivery.target_room_id,
            );
            let reply_targets = self.reply_targets_for(&message);
            let request = DeliverRequest {
                message_id: delivery.message_id.clone(),
                target_room_id: delivery.target_room_id.clone(),
                origin_room_id: message.origin_room_id,
                speaker: message.speaker,
                content,
                content_sources,
                origin_room_name: room_snapshot.as_ref().and_then(|s| s.name.clone()),
                origin_room_avatar: self.resolve_avatar(
                    room_snapshot
                        .as_ref()
                        .and_then(|snapshot| snapshot.avatar.as_ref()),
                ),
                sender_name: sender_snapshot
                    .as_ref()
                    .and_then(|s| s.display_name().map(str::to_string)),
                sender_avatar: self.resolve_avatar(
                    sender_snapshot
                        .as_ref()
                        .and_then(|snapshot| snapshot.avatar.as_ref()),
                ),
                merged_room_ids,
                reply_targets,
            };
            report.attempted += 1;

            match deliver(&room.adapter_id, request) {
                Ok(outcome) => match apply_delivery_outcome(&self.repo, &mut delivery, outcome) {
                    DeliveryEffect::Sent => report.sent += 1,
                    DeliveryEffect::Failed => report.failed += 1,
                    DeliveryEffect::Pending => report.pending_retry += 1,
                    DeliveryEffect::Unknown => report.unknown += 1,
                    DeliveryEffect::Skipped => report.skipped += 1,
                },
                Err(port_error) => {
                    delivery.clear_parts();
                    delivery.error = Some(port_error.message);
                    delivery.skip_reason = None;
                    if port_error.retryable {
                        delivery.status = DeliveryStatus::Pending;
                        report.pending_retry += 1;
                    } else {
                        delivery.status = DeliveryStatus::Failed;
                        report.failed += 1;
                    }
                }
            }
            self.repo.put_delivery(delivery);
        }

        Ok(report)
    }

    /// 适配器在 `DeliverResult::Sent` 后异步报告后台执行结果（如 ACP 会话恢复失败）。
    /// 已为 `Failed` / `Skipped` 终态的投递不接受迟到更新。
    pub fn apply_delivery_update(
        &mut self,
        key: DeliveryKey,
        outcome: DeliverOutcome,
    ) -> Result<Delivery, CoreError> {
        let Some(mut delivery) = self.repo.get_delivery(&key) else {
            return Err(CoreError::new(
                ErrorCode::TargetNotFound,
                format!(
                    "unknown delivery {} -> {}",
                    key.message_id, key.target_room_id
                ),
            ));
        };
        if matches!(
            delivery.status,
            DeliveryStatus::Failed | DeliveryStatus::Skipped
        ) {
            return Ok(delivery);
        }
        apply_delivery_outcome(&self.repo, &mut delivery, outcome);
        self.repo.put_delivery(delivery.clone());
        Ok(delivery)
    }

    /// 显式把一条 `Unknown` 投递重新放回 `Pending`，由下一次 flush 重投。
    /// 仅人工/工具触发，不改变 `Unknown` 默认不自动重试的语义。
    pub fn retry_delivery(&mut self, key: DeliveryKey) -> Result<Delivery, CoreError> {
        let Some(mut delivery) = self.repo.get_delivery(&key) else {
            return Err(CoreError::new(
                ErrorCode::TargetNotFound,
                format!(
                    "unknown delivery {} -> {}",
                    key.message_id, key.target_room_id
                ),
            ));
        };
        if delivery.status != DeliveryStatus::Unknown {
            return Err(CoreError::new(
                ErrorCode::Conflict,
                format!(
                    "delivery {} -> {} is {:?}, only Unknown can be retried",
                    key.message_id, key.target_room_id, delivery.status
                ),
            ));
        }
        delivery.status = DeliveryStatus::Pending;
        delivery.clear_parts();
        delivery.error = None;
        delivery.skip_reason = None;
        self.repo.put_delivery(delivery.clone());
        Ok(delivery)
    }

    /// 按调用者所在房间的 MergedRoom 成员资格查询集合历史。
    pub fn query_messages(
        &self,
        caller_room_id: &RoomId,
        query: MessageQuery,
    ) -> Result<MessageQueryResult, CoreError> {
        query
            .validate()
            .map_err(|error| CoreError::new(ErrorCode::InvalidArgument, error))?;
        if !self
            .repo
            .memberships_for_room(caller_room_id)
            .contains(&query.merged_room_id)
        {
            return Err(CoreError::new(
                ErrorCode::RoomNotInMergedRoom,
                format!(
                    "room {caller_room_id} is not a member of merged room {}",
                    query.merged_room_id
                ),
            ));
        }
        self.repo
            .query_messages(&query)
            .map_err(|error| CoreError::new(ErrorCode::Internal, error.to_string()))
    }
}
