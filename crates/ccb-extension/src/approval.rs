use crate::commands::{CommandContext, CommandFn, CommandHandler, CommandReply};
use ccb_core::error::CoreError;
use ccb_proto::action::Action;
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{ApprovalId, RequestId, SenderId, TicketId};
use ccb_proto::permission::{Approval, ApprovalSnapshot, ApprovalStatus, PermissionRequest};
use ccb_proto::room::SenderRef;
use serde_json::json;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// 审批票据默认 TTL（秒）。4.2 未定项先按此基线。
pub const DEFAULT_APPROVAL_TTL_SECS: u64 = 300;

pub type ApprovalHandle = Rc<RefCell<ApprovalStore>>;

pub fn new_approval_handle() -> ApprovalHandle {
    Rc::new(RefCell::new(ApprovalStore::new()))
}

/// 插件在 `ccb:request_approval` 时返回的审批策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalPolicy {
    Reject,
    Pending { approver: SenderRef },
    AutoApprove,
}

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
        }
    }

    pub fn message(&self) -> &'static str {
        match self {
            ApprovalError::NotFound => "unknown approval ticket",
            ApprovalError::AlreadyUsed => "approval ticket already used",
            ApprovalError::Expired => "approval ticket expired",
            ApprovalError::Rejected => "approval rejected",
            ApprovalError::Invalidated => "approval invalidated",
            ApprovalError::SnapshotMismatch => "approval snapshot mismatch",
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
}

impl ApprovalStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_denied(&mut self, request: &PermissionRequest, action: &Action) {
        if !self.denied.contains_key(&request.id) {
            self.denied_order.push(request.id.clone());
        }
        self.denied.insert(
            request.id.clone(),
            PendingRequest {
                request: request.clone(),
                action: action.clone(),
            },
        );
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
    ) -> Approval {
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
            id,
            ApprovalRecord {
                approval: approval.clone(),
                action: action.clone(),
                issued_at: now,
                consumed,
            },
        );
        self.tickets.insert(ticket_id, approval.id.clone());
        approval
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
        let (action, ticket_id) = {
            let Some(record) = self.approvals.get_mut(&id) else {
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
                record.approval.status = ApprovalStatus::Expired;
                return Err(ApprovalError::Expired);
            }
            let snapshot_ok = self
                .denied
                .get(&record.approval.request_id)
                .is_some_and(|pending| record.approval.snapshot.matches(&pending.request))
                && action_matches_snapshot(&record.action, &record.approval.snapshot);
            if !snapshot_ok {
                record.approval.status = ApprovalStatus::Invalidated;
                return Err(ApprovalError::SnapshotMismatch);
            }
            record.approval.status = ApprovalStatus::Approved;
            record.consumed = true;
            (record.action.clone(), record.approval.ticket_id.clone())
        };
        let approved = ApprovedAction {
            approval_id: id.clone(),
            ticket_id,
            action,
        };
        self.ready.push(approved.clone());
        Ok(approved)
    }

    pub fn approve_at(
        &mut self,
        id: &ApprovalId,
        approver: &SenderRef,
        now: Instant,
    ) -> Result<ApprovedAction, ApprovalError> {
        self.approve_at_by_handle(id.as_str(), approver, now)
    }

    pub fn take_ready(&mut self) -> Vec<ApprovedAction> {
        std::mem::take(&mut self.ready)
    }

    pub fn invalidate_all_pending(&mut self) {
        for record in self.approvals.values_mut() {
            if record.approval.status == ApprovalStatus::Pending {
                record.approval.status = ApprovalStatus::Invalidated;
            }
        }
    }

    pub fn invalidate_approval(&mut self, id: &ApprovalId) {
        if let Some(record) = self.approvals.get_mut(id)
            && record.approval.status == ApprovalStatus::Pending
        {
            record.approval.status = ApprovalStatus::Invalidated;
        }
    }
}

/// 插件注册的批准指令拦截器（如 `/approve <ticket_id>`）。
/// 批准人资格由 `validate`（插件）实时校验；core 只核对 pending / 快照 / 一次性。
pub fn approval_command_handler<F>(
    approvals: ApprovalHandle,
    validate: F,
) -> Box<dyn CommandHandler>
where
    F: Fn(&Approval, &SenderRef) -> Result<bool, String> + 'static,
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
            let store = approvals.borrow();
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
                approvals.borrow_mut().invalidate_approval(&approval.id);
                return Err(CoreError::new(
                    ErrorCode::ApprovalRejected,
                    format!("approver validation unavailable: {error}"),
                ));
            }
        }
        let approved = approvals
            .borrow_mut()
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
        store.record_denied(&request, &action);
        let approval = store.create_approval(
            &request,
            &action,
            ApprovalStatus::Pending,
            approver.clone(),
            DEFAULT_APPROVAL_TTL_SECS,
            now,
        );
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
