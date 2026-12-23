use crate::action::Action;
use crate::ids::{ActionId, ApprovalId, AuditEntryId, MergedRoomId, RequestId, RoomId, TicketId};
use crate::room::SenderRef;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::iter::FromIterator;

/// 一组权限字符；没有字符串排序以外的语义（权限插件解释）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PermissionChars(pub BTreeSet<String>);

impl PermissionChars {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, ch: impl Into<String>) {
        self.0.insert(ch.into());
    }

    pub fn contains(&self, ch: &str) -> bool {
        self.0.contains(ch)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromIterator<String> for PermissionChars {
    fn from_iter<T: IntoIterator<Item = String>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

/// 权限目标的资源类型。初始只定义核心类型，后续按需要扩展。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetRefKind {
    Global,
    MergedRoom,
    Account,
}

/// 结构化权限目标；角色绑定与 PermissionRequest.targets 共用。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetRef {
    pub kind: TargetRefKind,
    pub id: String,
}

impl TargetRef {
    pub fn global() -> Self {
        Self {
            kind: TargetRefKind::Global,
            id: "global".into(),
        }
    }

    pub fn merged_room(id: impl Into<String>) -> Self {
        Self {
            kind: TargetRefKind::MergedRoom,
            id: id.into(),
        }
    }

    pub fn account(id: impl Into<String>) -> Self {
        Self {
            kind: TargetRefKind::Account,
            id: id.into(),
        }
    }
}

/// 判定插件 verdict 只有两个值；不存在 abstain / reject。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Allow,
    Deny,
}

/// 工具副作用分类 A–F。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolClass {
    A,
    B,
    C,
    D,
    E,
    F,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionRequest {
    pub id: RequestId,
    pub action_id: ActionId,
    pub requester: SenderRef,
    pub effective_sender: SenderRef,
    pub source_room_id: RoomId,
    pub tool: String,
    pub args: Value,
    pub class_a_f: ToolClass,
    pub permission_chars: PermissionChars,
    #[serde(default)]
    pub actor_merged_room_id: Option<MergedRoomId>,
    #[serde(default)]
    pub targets: Vec<TargetRef>,
    #[serde(default)]
    pub bootstrap_admin: bool,
}

/// 批准时绑定的原请求快照；执行时按它校验，不重问。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalSnapshot {
    pub request_id: RequestId,
    pub action_id: ActionId,
    pub requester: SenderRef,
    pub effective_sender: SenderRef,
    pub source_room_id: RoomId,
    pub tool: String,
    pub args: Value,
    pub class_a_f: ToolClass,
    pub permission_chars: PermissionChars,
    #[serde(default)]
    pub actor_merged_room_id: Option<MergedRoomId>,
    #[serde(default)]
    pub targets: Vec<TargetRef>,
    #[serde(default)]
    pub bootstrap_admin: bool,
}

impl ApprovalSnapshot {
    pub fn from_request(request: &PermissionRequest) -> Self {
        Self {
            request_id: request.id.clone(),
            action_id: request.action_id.clone(),
            requester: request.requester.clone(),
            effective_sender: request.effective_sender.clone(),
            source_room_id: request.source_room_id.clone(),
            tool: request.tool.clone(),
            args: request.args.clone(),
            class_a_f: request.class_a_f,
            permission_chars: request.permission_chars.clone(),
            actor_merged_room_id: request.actor_merged_room_id.clone(),
            targets: request.targets.clone(),
            bootstrap_admin: request.bootstrap_admin,
        }
    }

    pub fn matches(&self, request: &PermissionRequest) -> bool {
        self == &Self::from_request(request)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Rejected,
    Expired,
    /// 判定插件崩溃/消失导致 pending 失效。
    Invalidated,
}

/// 批准票据：绑定原请求快照、一次性、带 TTL。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub id: ApprovalId,
    pub request_id: RequestId,
    pub status: ApprovalStatus,
    pub requester: SenderRef,
    pub effective_sender: SenderRef,
    pub approver: SenderRef,
    /// 有效期（秒）。
    pub ttl: u64,
    pub ticket_id: TicketId,
    pub snapshot: ApprovalSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditEntry {
    pub id: AuditEntryId,
    pub request_id: RequestId,
    pub verdict: Verdict,
    pub reason: String,
}

/// 预持久化的审批状态快照；`issued_at_unix_ms` 让票据跨重启仍按原签发时间计算 TTL。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedPendingRequest {
    pub request: PermissionRequest,
    pub action: Action,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedApprovalRecord {
    pub approval: Approval,
    pub action: Action,
    pub issued_at_unix_ms: u64,
    pub consumed: bool,
}

/// 审批状态全量快照。`ready`（已批准待执行队列）不持久化，重启后不会自动补执行。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedApprovalState {
    #[serde(default)]
    pub denied: Vec<PersistedPendingRequest>,
    #[serde(default)]
    pub approvals: Vec<PersistedApprovalRecord>,
    #[serde(default)]
    pub next_approval: u64,
    #[serde(default)]
    pub next_ticket: u64,
}

/// 一条审计记录：原请求 + 判定结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedJournalRecord {
    pub request: PermissionRequest,
    pub audit: AuditEntry,
}
