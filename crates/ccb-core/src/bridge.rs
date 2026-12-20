use crate::broadcast::{plan_broadcast, plan_reply_broadcast};
use crate::error::CoreError;
use crate::query::{MessageQuery, MessageQueryResult};
use crate::repository::Repository;
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{AdapterId, MergedRoomId, MessageId, RoomId};
use ccb_proto::message::{Delivery, DeliveryKey, DeliveryStatus, Message};
use ccb_proto::port::{DeliverOutcome, DeliverRequest, InboundEnvelope, IngestOutcome, PortError};
use ccb_proto::room::{MergedRoom, MergedRoomMembership, Room};
use serde_json::Value;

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

fn apply_delivery_outcome<R: Repository>(
    repo: &R,
    delivery: &mut Delivery,
    outcome: DeliverOutcome,
) -> DeliveryEffect {
    match outcome {
        DeliverOutcome::Sent { native_id } => {
            let error = if native_id.trim().is_empty() {
                Some("adapter returned Sent with empty native_id".to_string())
            } else {
                repo.delivery_by_native_id(&delivery.target_room_id, &native_id)
                    .filter(|existing| existing != &delivery.key())
                    .map(|existing| {
                        format!(
                            "adapter returned duplicate native_id {native_id} in {} (already used by {})",
                            delivery.target_room_id, existing.message_id
                        )
                    })
            };
            if let Some(error) = error {
                delivery.status = DeliveryStatus::Failed;
                delivery.native_id = None;
                delivery.error = Some(error);
                delivery.skip_reason = None;
                DeliveryEffect::Failed
            } else {
                delivery.status = DeliveryStatus::Sent;
                delivery.native_id = Some(native_id);
                delivery.error = None;
                delivery.skip_reason = None;
                DeliveryEffect::Sent
            }
        }
        DeliverOutcome::Failed { error, retryable } => {
            delivery.native_id = None;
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
            delivery.native_id = None;
            delivery.error = error;
            delivery.skip_reason = None;
            DeliveryEffect::Unknown
        }
        DeliverOutcome::Skipped { reason } => {
            delivery.status = DeliveryStatus::Skipped;
            delivery.native_id = None;
            delivery.error = None;
            delivery.skip_reason = Some(reason);
            DeliveryEffect::Skipped
        }
    }
}

pub struct Bridge<R: Repository> {
    bridge_id: String,
    repo: R,
    next_id: u64,
}

impl<R: Repository> Bridge<R> {
    pub fn new(bridge_id: impl Into<String>, repo: R) -> Self {
        Self {
            bridge_id: bridge_id.into(),
            repo,
            next_id: 0,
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
            self.next_id += 1;
            let candidate = MessageId::new(format!("{}-msg-{}", self.bridge_id, self.next_id));
            if self.repo.get_message(&candidate).is_none() {
                return candidate;
            }
        }
    }

    pub fn register_room(&mut self, room: Room) {
        self.repo.upsert_room(room);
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
        let reply_to = envelope
            .reply_to_native_id
            .as_deref()
            .and_then(|native| self.repo.message_by_native(&room.id, native));
        let message = Message {
            id: message_id,
            origin_room_id: room.id.clone(),
            speaker: envelope.sender_id.to_string(),
            content: envelope.content,
            reply_to,
            origin_bridge_id: envelope.origin_bridge_id.clone(),
            native_message_id: Some(envelope.native_message_id),
        };
        self.repo
            .insert_message(message.clone())
            .map_err(|e| CoreError::new(ErrorCode::Conflict, e.to_string()))?;

        let origin_memberships = self.repo.memberships_for_room(&room.id);
        let plan = plan_broadcast(&room.id, &origin_memberships, |merged| {
            self.repo.rooms_in_merged_room(merged)
        });

        for merged_room_id in &plan.projection_merged_rooms {
            self.repo
                .append_projection(merged_room_id.clone(), message.id.clone());
        }

        for target_room_id in &plan.target_rooms {
            let target_room = self.repo.get_room(target_room_id).ok_or_else(|| {
                CoreError::new(
                    ErrorCode::TargetNotFound,
                    format!("membership points to missing room {target_room_id}"),
                )
            })?;
            let delivery = Delivery {
                message_id: message.id.clone(),
                target_room_id: target_room.id,
                status: DeliveryStatus::Pending,
                native_id: None,
                error: None,
                skip_reason: None,
            };
            self.repo.insert_delivery(delivery);
        }

        Ok(IngestOutcome::Accepted {
            message_id: message.id,
        })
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
        let message = Message {
            id: message_id,
            origin_room_id: room.id.clone(),
            speaker: speaker.into(),
            content,
            reply_to,
            origin_bridge_id: Some(self.bridge_id.clone()),
            native_message_id: None,
        };
        self.repo
            .insert_message(message.clone())
            .map_err(|e| CoreError::new(ErrorCode::Conflict, e.to_string()))?;

        let origin_memberships = self.repo.memberships_for_room(&room.id);
        let plan = plan_reply_broadcast(&room.id, &origin_memberships, |merged| {
            self.repo.rooms_in_merged_room(merged)
        });

        for merged_room_id in &plan.projection_merged_rooms {
            self.repo
                .append_projection(merged_room_id.clone(), message.id.clone());
        }

        for target_room_id in &plan.target_rooms {
            let target_room = self.repo.get_room(target_room_id).ok_or_else(|| {
                CoreError::new(
                    ErrorCode::TargetNotFound,
                    format!("membership points to missing room {target_room_id}"),
                )
            })?;
            let delivery = Delivery {
                message_id: message.id.clone(),
                target_room_id: target_room.id,
                status: DeliveryStatus::Pending,
                native_id: None,
                error: None,
                skip_reason: None,
            };
            self.repo.insert_delivery(delivery);
        }

        Ok(message.id)
    }

    fn create_generated_message(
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
        let message = Message {
            id: message_id,
            origin_room_id: origin_room_id.clone(),
            speaker,
            content,
            reply_to: None,
            origin_bridge_id: Some(self.bridge_id.clone()),
            native_message_id: None,
        };
        self.repo
            .insert_message(message.clone())
            .map_err(|e| CoreError::new(ErrorCode::Conflict, e.to_string()))?;
        Ok(message)
    }

    fn enqueue_deliveries(
        &mut self,
        message: &Message,
        target_rooms: impl IntoIterator<Item = RoomId>,
    ) -> Result<(), CoreError> {
        for target_room_id in target_rooms {
            let target_room = self.repo.get_room(&target_room_id).ok_or_else(|| {
                CoreError::new(
                    ErrorCode::TargetNotFound,
                    format!("unknown room {target_room_id}"),
                )
            })?;
            let delivery = Delivery {
                message_id: message.id.clone(),
                target_room_id: target_room.id,
                status: DeliveryStatus::Pending,
                native_id: None,
                error: None,
                skip_reason: None,
            };
            self.repo.insert_delivery(delivery);
        }
        Ok(())
    }

    /// `ccb:send target=room`：只投目标房间，不进集合历史（不写投影）。
    pub fn send_to_room(
        &mut self,
        source_room_id: &RoomId,
        target_room_id: &RoomId,
        speaker: impl Into<String>,
        content: Value,
    ) -> Result<MessageId, CoreError> {
        let message = self.create_generated_message(source_room_id, speaker.into(), content)?;
        let target_room = self.repo.get_room(target_room_id).ok_or_else(|| {
            CoreError::new(
                ErrorCode::TargetNotFound,
                format!("unknown room {target_room_id}"),
            )
        })?;
        self.enqueue_deliveries(&message, std::iter::once(target_room.id))?;
        Ok(message.id)
    }

    /// `ccb:send target=merged_room`：进该集合历史（投影），并投集合内除源房间外的房间。
    pub fn send_to_merged_room(
        &mut self,
        source_room_id: &RoomId,
        merged_room_id: &MergedRoomId,
        speaker: impl Into<String>,
        content: Value,
    ) -> Result<MessageId, CoreError> {
        if !self.repo.merged_room_exists(merged_room_id) {
            return Err(CoreError::new(
                ErrorCode::TargetNotFound,
                format!("unknown merged room {merged_room_id}"),
            ));
        }
        let mut targets = self.repo.rooms_in_merged_room(merged_room_id);
        if targets.is_empty() {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                format!("merged room {merged_room_id} has no rooms"),
            ));
        }
        targets.remove(source_room_id);
        let message = self.create_generated_message(source_room_id, speaker.into(), content)?;
        self.repo
            .append_projection(merged_room_id.clone(), message.id.clone());
        self.enqueue_deliveries(&message, targets)?;
        Ok(message.id)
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
            let request = DeliverRequest {
                message_id: delivery.message_id.clone(),
                target_room_id: delivery.target_room_id.clone(),
                origin_room_id: message.origin_room_id,
                speaker: message.speaker,
                content: message.content,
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
                    delivery.native_id = None;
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
        delivery.native_id = None;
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
