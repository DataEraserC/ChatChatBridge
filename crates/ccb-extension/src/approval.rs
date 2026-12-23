use crate::commands::{CommandContext, CommandFn, CommandHandler, CommandReply};
use ccb_core::error::CoreError;
use ccb_core::repository::{ApprovalAuditStore, StoreError};
use ccb_proto::action::Action;
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{ApprovalId, RequestId, SenderId, TicketId};
use ccb_proto::permission::{
    Approval, ApprovalSnapshot, ApprovalStatus, PermissionRequest, PersistedApprovalRecord,
    PersistedApprovalState, PersistedPendingRequest,
};
use ccb_proto::room::SenderRef;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 审批票据默认 TTL（秒）。4.2 未定项先按此基线。
pub const DEFAULT_APPROVAL_TTL_SECS: u64 = 300;

pub type ApprovalHandle = Arc<Mutex<ApprovalStore>>;

pub fn new_approval_handle() -> ApprovalHandle {
    Arc::new(Mutex::new(ApprovalStore::new()))
}

pub fn new_approval_handle_with_store(
    store: Arc<dyn ApprovalAuditStore>,
) -> Result<ApprovalHandle, StoreError> {
    Ok(Arc::new(Mutex::new(ApprovalStore::with_store(store)?)))
}

pub(crate) fn parse_sequence_suffix(value: &str, prefix: &str) -> Option<u64> {
    value.strip_prefix(prefix)?.parse().ok()
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub use ccb_proto::plugin::ApprovalPolicy;

#[derive(Debug, Clone, PartialEq)]
pub struct PendingRequest {
    pub request: PermissionRequest,
    pub action: Action,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRecord {
    pub approval: Approval,
    pub action: Action,
    pub issued_at: Instant,
    pub issued_at_unix_ms: u64,
    pub consumed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApprovedAction {
    pub approval_id: ApprovalId,
    pub ticket_id: TicketId,
    pub action: Action,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalError {
    NotFound,
    AlreadyUsed,
    Expired,
    Rejected,
    Invalidated,
    SnapshotMismatch,
    Storage(String),
}

impl ApprovalError {
    pub fn code(&self) -> ErrorCode {
        match self {
            ApprovalError::NotFound => ErrorCode::NotFound,
            ApprovalError::AlreadyUsed => ErrorCode::TicketInvalid,
            ApprovalError::Expired => ErrorCode::ApprovalExpired,
            ApprovalError::Rejected => ErrorCode::ApprovalRejected,
            ApprovalError::Invalidated => ErrorCode::TicketInvalid,
            ApprovalError::SnapshotMismatch => ErrorCode::TicketInvalid,
            ApprovalError::Storage(_) => ErrorCode::Internal,
        }
    }

    pub fn message(&self) -> String {
        match self {
            ApprovalError::NotFound => "unknown approval ticket".into(),
            ApprovalError::AlreadyUsed => "approval ticket already used".into(),
            ApprovalError::Expired => "approval ticket expired".into(),
            ApprovalError::Rejected => "approval rejected".into(),
            ApprovalError::Invalidated => "approval invalidated".into(),
            ApprovalError::SnapshotMismatch => "approval snapshot mismatch".into(),
            ApprovalError::Storage(error) => format!("approval storage error: {error}"),
        }
    }
}

fn action_matches_snapshot(action: &Action, snapshot: &ApprovalSnapshot) -> bool {
    action.action_type == snapshot.tool
        && action.args == snapshot.args
        && action.sender == snapshot.requester
        && action.effective_sender == snapshot.effective_sender
        && action.source_room_id == snapshot.source_room_id
}

/// 审批状态机：denied 请求、pending/approved 票据、一次性消费与 TTL。
/// 批准人资格不在这里判（由插件指令拦截器实时校验）。
#[derive(Default)]
pub struct ApprovalStore {
    denied: BTreeMap<RequestId, PendingRequest>,
    denied_order: Vec<RequestId>,
    approvals: BTreeMap<ApprovalId, ApprovalRecord>,
    tickets: BTreeMap<TicketId, ApprovalId>,
    ready: Vec<ApprovedAction>,
    next_approval: u64,
    next_ticket: u64,
    store: Option<Arc<dyn ApprovalAuditStore>>,
}

impl ApprovalStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_store(store: Arc<dyn ApprovalAuditStore>) -> Result<Self, StoreError> {
        let state = store.load_approval_state()?;
        let now_unix_ms = unix_ms_now();
        let now = Instant::now();
        let mut denied = BTreeMap::new();
        let mut denied_order = Vec::new();
        for pending in state.denied {
            denied_order.push(pending.request.id.clone());
            denied.insert(
                pending.request.id.clone(),
                PendingRequest {
                    request: pending.request,
                    action: pending.action,
                },
            );
        }
        let mut approvals = BTreeMap::new();
        let mut tickets = BTreeMap::new();
        let mut max_approval = 0;
        let mut max_ticket = 0;
        let mut expired_any = false;
        for persisted in state.approvals {
            let mut approval = persisted.approval;
            let elapsed_ms = now_unix_ms.saturating_sub(persisted.issued_at_unix_ms);
            if approval.status == ApprovalStatus::Pending
                && elapsed_ms > approval.ttl.saturating_mul(1000)
            {
                approval.status = ApprovalStatus::Expired;
                expired_any = true;
            }
            if let Some(seq) = parse_sequence_suffix(approval.id.as_str(), "approval-") {
                max_approval = max_approval.max(seq);
            }
            if let Some(seq) =
                parse_sequence_suffix(approval.ticket_id.as_str(), "approval-ticket-")
            {
                max_ticket = max_ticket.max(seq);
            }
            let issued_at = if approval.status == ApprovalStatus::Expired {
                now
            } else {
                now.checked_sub(Duration::from_millis(elapsed_ms))
                    .unwrap_or(now)
            };
            tickets.insert(approval.ticket_id.clone(), approval.id.clone());
            approvals.insert(
                approval.id.clone(),
                ApprovalRecord {
                    approval,
                    action: persisted.action,
                    issued_at,
                    issued_at_unix_ms: persisted.issued_at_unix_ms,
                    consumed: persisted.consumed,
                },
            );
        }
        let restored = Self {
            denied,
            denied_order,
            approvals,
            tickets,
            ready: Vec::new(),
            next_approval: state.next_approval.max(max_approval),
            next_ticket: state.next_ticket.max(max_ticket),
            store: Some(store),
        };
        if expired_any {
            restored.persist_store()?;
        }
        Ok(restored)
    }

    fn persisted_state(&self) -> PersistedApprovalState {
        PersistedApprovalState {
            denied: self
                .denied_order
                .iter()
                .filter_map(|request_id| self.denied.get(request_id))
                .map(|pending| PersistedPendingRequest {
                    request: pending.request.clone(),
                    action: pending.action.clone(),
                })
                .collect(),
            approvals: self
                .approvals
                .values()
                .map(|record| PersistedApprovalRecord {
                    approval: record.approval.clone(),
                    action: record.action.clone(),
                    issued_at_unix_ms: record.issued_at_unix_ms,
                    consumed: record.consumed,
                })
                .collect(),
            next_approval: self.next_approval,
            next_ticket: self.next_ticket,
        }
    }

    fn persist_store(&self) -> Result<(), StoreError> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        store.save_approval_state(&self.persisted_state())
    }

    fn persist(&self) -> Result<(), ApprovalError> {
        self.persist_store()
            .map_err(|error| ApprovalError::Storage(error.to_string()))
    }

    pub fn max_request_seq(&self) -> u64 {
        self.denied
            .keys()
            .chain(
                self.approvals
                    .values()
                    .map(|record| &record.approval.request_id),
            )
            .filter_map(|id| parse_sequence_suffix(id.as_str(), "req-"))
            .max()
            .unwrap_or(0)
    }

    pub fn record_denied(
        &mut self,
        request: &PermissionRequest,
        action: &Action,
    ) -> Result<(), ApprovalError> {
        let previous = self.denied.get(&request.id).cloned();
        let was_new = previous.is_none();
        if was_new {
            self.denied_order.push(request.id.clone());
        }
        self.denied.insert(
            request.id.clone(),
            PendingRequest {
                request: request.clone(),
                action: action.clone(),
            },
        );
        if let Err(error) = self.persist() {
            if let Some(previous) = previous {
                self.denied.insert(request.id.clone(), previous);
            } else {
                self.denied.remove(&request.id);
                if was_new {
                    self.denied_order.pop();
                }
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn denied(&self, request_id: &RequestId) -> Option<&PendingRequest> {
        self.denied.get(request_id)
    }

    pub fn find_denied_by_tool_args(
        &self,
        tool: &str,
        args: &serde_json::Value,
    ) -> Option<RequestId> {
        self.denied_order.iter().rev().find_map(|request_id| {
            self.denied.get(request_id).and_then(|pending| {
                (pending.request.tool == tool && &pending.request.args == args)
                    .then(|| request_id.clone())
            })
        })
    }

    pub fn create_approval(
        &mut self,
        request: &PermissionRequest,
        action: &Action,
        status: ApprovalStatus,
        approver: SenderRef,
        ttl: u64,
        now: Instant,
    ) -> Result<Approval, ApprovalError> {
        let previous_next_approval = self.next_approval;
        let previous_next_ticket = self.next_ticket;
        self.next_approval += 1;
        self.next_ticket += 1;
        let id = ApprovalId::new(format!("approval-{}", self.next_approval));
        let ticket_id = TicketId::new(format!("approval-ticket-{}", self.next_ticket));
        let approval = Approval {
            id: id.clone(),
            request_id: request.id.clone(),
            status,
            requester: request.requester.clone(),
            effective_sender: request.effective_sender.clone(),
            approver,
            ttl,
            ticket_id: ticket_id.clone(),
            snapshot: ApprovalSnapshot::from_request(request),
        };
        let consumed = status == ApprovalStatus::Approved;
        self.approvals.insert(
            id.clone(),
            ApprovalRecord {
                approval: approval.clone(),
                action: action.clone(),
                issued_at: now,
                issued_at_unix_ms: unix_ms_now(),
                consumed,
            },
        );
        self.tickets.insert(ticket_id.clone(), approval.id.clone());
        if let Err(error) = self.persist() {
            self.approvals.remove(&id);
            self.tickets.remove(&ticket_id);
            self.next_approval = previous_next_approval;
            self.next_ticket = previous_next_ticket;
            return Err(error);
        }
        Ok(approval)
    }

    fn resolve_id(&self, handle: &str) -> Option<ApprovalId> {
        if let Some(id) = self.tickets.get(&TicketId::new(handle)) {
            return Some(id.clone());
        }
        let approval_id = ApprovalId::new(handle);
        if self.approvals.contains_key(&approval_id) {
            return Some(approval_id);
        }
        self.approvals
            .values()
            .find(|record| record.approval.request_id.as_str() == handle)
            .map(|record| record.approval.id.clone())
    }

    pub fn find_by_handle(&self, handle: &str) -> Option<&Approval> {
        self.resolve_id(handle)
            .and_then(|id| self.approvals.get(&id))
            .map(|record| &record.approval)
    }

    pub fn approval(&self, id: &ApprovalId) -> Option<&Approval> {
        self.approvals.get(id).map(|record| &record.approval)
    }

    pub fn approval_by_ticket(&self, ticket: &TicketId) -> Option<&Approval> {
        self.tickets
            .get(ticket)
            .and_then(|id| self.approvals.get(id))
            .map(|record| &record.approval)
    }

    pub fn approvals(&self) -> Vec<Approval> {
        self.approvals
            .values()
            .map(|record| record.approval.clone())
            .collect()
    }

    pub fn record(&self, id: &ApprovalId) -> Option<&ApprovalRecord> {
        self.approvals.get(id)
    }

    pub fn pending_count(&self) -> usize {
        self.approvals
            .values()
            .filter(|record| record.approval.status == ApprovalStatus::Pending)
            .count()
    }

    /// 一次性消费票据：核对 pending / TTL / 原快照后标记 Approved 并入队待执行。
    pub fn approve_at_by_handle(
        &mut self,
        handle: &str,
        _approver: &SenderRef,
        now: Instant,
    ) -> Result<ApprovedAction, ApprovalError> {
        let Some(id) = self.resolve_id(handle) else {
            return Err(ApprovalError::NotFound);
        };
        enum Check {
            Expired,
            SnapshotMismatch,
            Ready { action: Action, ticket_id: TicketId },
        }
        let check = {
            let Some(record) = self.approvals.get(&id) else {
                return Err(ApprovalError::NotFound);
            };
            match record.approval.status {
                ApprovalStatus::Pending => {}
                ApprovalStatus::Approved => return Err(ApprovalError::AlreadyUsed),
                ApprovalStatus::Rejected => return Err(ApprovalError::Rejected),
                ApprovalStatus::Expired => return Err(ApprovalError::Expired),
                ApprovalStatus::Invalidated => return Err(ApprovalError::Invalidated),
            }
            if record.consumed {
                return Err(ApprovalError::AlreadyUsed);
            }
            if now.saturating_duration_since(record.issued_at)
                > Duration::from_secs(record.approval.ttl)
            {
                Check::Expired
            } else {
                let request_ok = match self.denied.get(&record.approval.request_id) {
                    Some(pending) => record.approval.snapshot.matches(&pending.request),
                    // ccb:su 的强制 target 同意不来自 denied 请求，快照本身已绑定完整动作。
                    None => true,
                };
                let snapshot_ok = request_ok
                    && action_matches_snapshot(&record.action, &record.approval.snapshot);
                if snapshot_ok {
                    Check::Ready {
                        action: record.action.clone(),
                        ticket_id: record.approval.ticket_id.clone(),
                    }
                } else {
                    Check::SnapshotMismatch
                }
            }
        };
        match check {
            Check::Expired => {
                if let Some(record) = self.approvals.get_mut(&id) {
                    record.approval.status = ApprovalStatus::Expired;
                }
                if let Err(error) = self.persist() {
                    if let Some(record) = self.approvals.get_mut(&id) {
                        record.approval.status = ApprovalStatus::Pending;
                    }
                    return Err(error);
                }
                Err(ApprovalError::Expired)
            }
            Check::SnapshotMismatch => {
                if let Some(record) = self.approvals.get_mut(&id) {
                    record.approval.status = ApprovalStatus::Invalidated;
                }
                if let Err(error) = self.persist() {
                    if let Some(record) = self.approvals.get_mut(&id) {
                        record.approval.status = ApprovalStatus::Pending;
                    }
                    return Err(error);
                }
                Err(ApprovalError::SnapshotMismatch)
            }
            Check::Ready { action, ticket_id } => {
                let previous_consumed = self
                    .approvals
                    .get(&id)
                    .map(|record| record.consumed)
                    .unwrap_or(false);
                if let Some(record) = self.approvals.get_mut(&id) {
                    record.approval.status = ApprovalStatus::Approved;
                    record.consumed = true;
                }
                if let Err(error) = self.persist() {
                    if let Some(record) = self.approvals.get_mut(&id) {
                        record.approval.status = ApprovalStatus::Pending;
                        record.consumed = previous_consumed;
                    }
                    return Err(error);
                }
                let approved = ApprovedAction {
                    approval_id: id.clone(),
                    ticket_id,
                    action,
                };
                self.ready.push(approved.clone());
                Ok(approved)
            }
        }
    }

    pub fn approve_at(
        &mut self,
        id: &ApprovalId,
        approver: &SenderRef,
        now: Instant,
    ) -> Result<ApprovedAction, ApprovalError> {
        self.approve_at_by_handle(id.as_str(), approver, now)
    }

    /// 拒绝只结束 pending 票据，不进入待执行队列；同样核对 TTL 与快照。
    pub fn reject_at_by_handle(
        &mut self,
        handle: &str,
        now: Instant,
    ) -> Result<Approval, ApprovalError> {
        let Some(id) = self.resolve_id(handle) else {
            return Err(ApprovalError::NotFound);
        };
        enum Check {
            Expired,
            SnapshotMismatch,
            Ready,
        }
        let check = {
            let Some(record) = self.approvals.get(&id) else {
                return Err(ApprovalError::NotFound);
            };
            match record.approval.status {
                ApprovalStatus::Pending => {}
                ApprovalStatus::Approved => return Err(ApprovalError::AlreadyUsed),
                ApprovalStatus::Rejected => return Err(ApprovalError::Rejected),
                ApprovalStatus::Expired => return Err(ApprovalError::Expired),
                ApprovalStatus::Invalidated => return Err(ApprovalError::Invalidated),
            }
            if now.saturating_duration_since(record.issued_at)
                > Duration::from_secs(record.approval.ttl)
            {
                Check::Expired
            } else {
                let request_ok = match self.denied.get(&record.approval.request_id) {
                    Some(pending) => record.approval.snapshot.matches(&pending.request),
                    // ccb:su 的强制 target 同意不来自 denied 请求，快照本身已绑定完整动作。
                    None => true,
                };
                let snapshot_ok = request_ok
                    && action_matches_snapshot(&record.action, &record.approval.snapshot);
                if snapshot_ok {
                    Check::Ready
                } else {
                    Check::SnapshotMismatch
                }
            }
        };
        match check {
            Check::Expired => {
                if let Some(record) = self.approvals.get_mut(&id) {
                    record.approval.status = ApprovalStatus::Expired;
                }
                if let Err(error) = self.persist() {
                    if let Some(record) = self.approvals.get_mut(&id) {
                        record.approval.status = ApprovalStatus::Pending;
                    }
                    return Err(error);
                }
                Err(ApprovalError::Expired)
            }
            Check::SnapshotMismatch => {
                if let Some(record) = self.approvals.get_mut(&id) {
                    record.approval.status = ApprovalStatus::Invalidated;
                }
                if let Err(error) = self.persist() {
                    if let Some(record) = self.approvals.get_mut(&id) {
                        record.approval.status = ApprovalStatus::Pending;
                    }
                    return Err(error);
                }
                Err(ApprovalError::SnapshotMismatch)
            }
            Check::Ready => {
                if let Some(record) = self.approvals.get_mut(&id) {
                    record.approval.status = ApprovalStatus::Rejected;
                }
                if let Err(error) = self.persist() {
                    if let Some(record) = self.approvals.get_mut(&id) {
                        record.approval.status = ApprovalStatus::Pending;
                    }
                    return Err(error);
                }
                Ok(self
                    .approvals
                    .get(&id)
                    .expect("rejected approval remains")
                    .approval
                    .clone())
            }
        }
    }

    pub fn take_ready(&mut self) -> Vec<ApprovedAction> {
        std::mem::take(&mut self.ready)
    }

    pub fn invalidate_all_pending(&mut self) -> Result<(), ApprovalError> {
        let mut changed = Vec::new();
        for (id, record) in self.approvals.iter_mut() {
            if record.approval.status == ApprovalStatus::Pending {
                record.approval.status = ApprovalStatus::Invalidated;
                changed.push(id.clone());
            }
        }
        if changed.is_empty() {
            return Ok(());
        }
        if let Err(error) = self.persist() {
            for id in changed {
                if let Some(record) = self.approvals.get_mut(&id) {
                    record.approval.status = ApprovalStatus::Pending;
                }
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn invalidate_approval(&mut self, id: &ApprovalId) -> Result<(), ApprovalError> {
        let Some(record) = self.approvals.get_mut(id) else {
            return Ok(());
        };
        if record.approval.status != ApprovalStatus::Pending {
            return Ok(());
        }
        record.approval.status = ApprovalStatus::Invalidated;
        if let Err(error) = self.persist() {
            if let Some(record) = self.approvals.get_mut(id) {
                record.approval.status = ApprovalStatus::Pending;
            }
            return Err(error);
        }
        Ok(())
    }
}

/// 插件注册的批准指令拦截器（如 `/approve <ticket_id>`）。
/// 批准人资格由 `validate`（插件）实时校验；core 只核对 pending / 快照 / 一次性。
pub fn approval_command_handler<F>(
    approvals: ApprovalHandle,
    validate: F,
) -> Box<dyn CommandHandler>
where
    F: Fn(&Approval, &SenderRef) -> Result<bool, String> + Send + Sync + 'static,
{
    Box::new(CommandFn(move |ctx: &CommandContext<'_>| {
        let handle = ctx.command.raw_args.trim();
        if handle.is_empty() {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "approval command requires a ticket id",
            ));
        }
        let approval = {
            let store = approvals.lock().unwrap();
            store.find_by_handle(handle).cloned()
        }
        .ok_or_else(|| CoreError::new(ErrorCode::NotFound, format!("unknown approval {handle}")))?;
        let approver = SenderRef::new(
            ctx.message.origin_room_id.clone(),
            SenderId::new(ctx.message.speaker.clone()),
        );
        match validate(&approval, &approver) {
            Ok(true) => {}
            Ok(false) => {
                return Err(CoreError::new(
                    ErrorCode::PermissionDenied,
                    "sender is not an eligible approver",
                ));
            }
            Err(error) => {
                if let Err(storage) = approvals.lock().unwrap().invalidate_approval(&approval.id) {
                    return Err(CoreError::new(ErrorCode::Internal, storage.message()));
                }
                return Err(CoreError::new(
                    ErrorCode::ApprovalRejected,
                    format!("approver validation unavailable: {error}"),
                ));
            }
        }
        let approved = approvals
            .lock().unwrap()
            .approve_at_by_handle(handle, &approver, Instant::now())
            .map_err(|error| CoreError::new(error.code(), error.message()))?;
        Ok(CommandReply {
            speaker: "tool:approval".into(),
            content: json!({
                "text": format!("approved {}", approved.ticket_id),
                "approval_id": approved.approval_id.clone(),
                "ticket_id": approved.ticket_id.clone(),
            }),
        })
    }))
}

/// 内置批准指令拦截器：用于非 plugin 权限模式下的 `ccb:su` target 同意。
pub fn approval_reject_command_handler<F>(
    approvals: ApprovalHandle,
    validate: F,
) -> Box<dyn CommandHandler>
where
    F: Fn(&Approval, &SenderRef) -> Result<bool, String> + Send + Sync + 'static,
{
    Box::new(CommandFn(move |ctx: &CommandContext<'_>| {
        let handle = ctx.command.raw_args.trim();
        if handle.is_empty() {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "approval command requires a ticket id",
            ));
        }
        let approval = {
            let store = approvals.lock().unwrap();
            store.find_by_handle(handle).cloned()
        }
        .ok_or_else(|| CoreError::new(ErrorCode::NotFound, format!("unknown approval {handle}")))?;
        let approver = SenderRef::new(
            ctx.message.origin_room_id.clone(),
            SenderId::new(ctx.message.speaker.clone()),
        );
        match validate(&approval, &approver) {
            Ok(true) => {}
            Ok(false) => {
                return Err(CoreError::new(
                    ErrorCode::PermissionDenied,
                    "sender is not an eligible approver",
                ));
            }
            Err(error) => {
                if let Err(storage) = approvals.lock().unwrap().invalidate_approval(&approval.id) {
                    return Err(CoreError::new(ErrorCode::Internal, storage.message()));
                }
                return Err(CoreError::new(
                    ErrorCode::ApprovalRejected,
                    format!("approver validation unavailable: {error}"),
                ));
            }
        }
        let rejected = approvals
            .lock().unwrap()
            .reject_at_by_handle(handle, Instant::now())
            .map_err(|error| CoreError::new(error.code(), error.message()))?;
        Ok(CommandReply {
            speaker: "tool:approval".into(),
            content: json!({
                "text": format!("rejected {}", rejected.ticket_id),
                "approval_id": rejected.id.clone(),
                "ticket_id": rejected.ticket_id.clone(),
                "reason": format!("rejected by {}", approver.sender_id),
            }),
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ccb_proto::action::{Action, ActionStatus, TargetKind};
    use ccb_proto::ids::{ActionId, RoomId, SenderId};
    use ccb_proto::permission::{PermissionChars, ToolClass};

    fn request_and_action() -> (PermissionRequest, Action) {
        let sender = SenderRef::new(RoomId::new("P1"), SenderId::new("u1"));
        let request = PermissionRequest {
            id: RequestId::new("req-1"),
            action_id: ActionId::new("act-1"),
            requester: sender.clone(),
            effective_sender: sender.clone(),
            source_room_id: RoomId::new("P1"),
            tool: "qq:ban".into(),
            args: json!({"target": "x"}),
            class_a_f: ToolClass::A,
            permission_chars: PermissionChars::default(),
            actor_merged_room_id: None,
            targets: Vec::new(),
            bootstrap_admin: false,
        };
        let action = Action {
            id: ActionId::new("act-1"),
            action_type: "qq:ban".into(),
            source_room_id: RoomId::new("P1"),
            sender: sender.clone(),
            effective_sender: sender,
            target_kind: TargetKind::Room,
            target_id: "P2".into(),
            args: json!({"target": "x"}),
            permission_chars: PermissionChars::default(),
            status: ActionStatus::Pending,
        };
        (request, action)
    }

    #[test]
    fn approve_rejects_snapshot_mismatch() {
        let (request, action) = request_and_action();
        let approver = SenderRef::new(RoomId::new("P2"), SenderId::new("admin"));
        let now = Instant::now();
        let mut store = ApprovalStore::new();
        store.record_denied(&request, &action).unwrap();
        let approval = store
            .create_approval(
                &request,
                &action,
                ApprovalStatus::Pending,
                approver.clone(),
                DEFAULT_APPROVAL_TTL_SECS,
                now,
            )
            .unwrap();
        // 原动作参数被篡改后，与批准快照不一致，不得执行
        store.approvals.get_mut(&approval.id).unwrap().action.args = json!({"target": "tampered"});
        let result = store.approve_at_by_handle(&approval.ticket_id.as_str(), &approver, now);
        assert_eq!(result, Err(ApprovalError::SnapshotMismatch));
        assert_eq!(
            store.approval(&approval.id).unwrap().status,
            ApprovalStatus::Invalidated
        );
        assert!(store.take_ready().is_empty());
    }
}
