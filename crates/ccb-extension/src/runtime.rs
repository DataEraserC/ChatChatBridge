use crate::approval::{ApprovalHandle, ApprovalPolicy, ApprovedAction, DEFAULT_APPROVAL_TTL_SECS};
use crate::bus::{ActionBus, ActionResult, PermissionContext};
use crate::commands::{self, CommandEngine, CommandIngest, CommandOutcome};
use crate::dispatch::{self, DispatchBook};
use crate::query::{self, CCB_QUERY_MESSAGES};
use crate::send::{
    self, CCB_DISPATCH, CCB_DISPATCH_RETRY, CCB_REQUEST_APPROVAL, CCB_RETRY_DELIVERY, CCB_SEND,
    CCB_SU,
};
use ccb_core::bridge::Bridge;
use ccb_core::error::CoreError;
use ccb_core::repository::Repository;
use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{ActionId, ApprovalId, MergedRoomId, MessageId, RequestId, RoomId, TicketId};
use ccb_proto::permission::{ApprovalStatus, PermissionChars, PermissionRequest, TargetRef};
use ccb_proto::port::InboundEnvelope;
use ccb_proto::room::SenderRef;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

pub struct ApprovedExecution {
    pub approval_id: ApprovalId,
    pub ticket_id: TicketId,
    pub result: ActionResult,
}

pub struct RuntimeCommandOutcome {
    pub command: CommandIngest,
    pub approved: Vec<ApprovedExecution>,
}

/// 把底座 Bridge、ActionBus 与 dispatch 状态接到一起的执行入口。
pub struct Runtime<R: Repository> {
    bridge: Bridge<R>,
    bus: ActionBus,
    dispatches: Arc<Mutex<DispatchBook>>,
    command_engine: Option<Arc<CommandEngine>>,
    approved_sink: Option<Sender<ApprovedAction>>,
}

impl<R: Repository> Runtime<R> {
    pub fn new(bridge: Bridge<R>, bus: ActionBus) -> Self {
        Self {
            bridge,
            bus,
            dispatches: Arc::new(Mutex::new(DispatchBook::new())),
            command_engine: None,
            approved_sink: None,
        }
    }

    /// 注入网关构建的指令引擎；注入后 `ccb:send` 生成的指令消息也会像入站消息一样匹配一次。
    pub fn set_command_engine(&mut self, engine: CommandEngine) {
        self.command_engine = Some(Arc::from(engine));
    }

    pub fn bridge(&self) -> &Bridge<R> {
        &self.bridge
    }

    pub fn bridge_mut(&mut self) -> &mut Bridge<R> {
        &mut self.bridge
    }

    pub fn bus(&self) -> &ActionBus {
        &self.bus
    }

    pub fn bus_mut(&mut self) -> &mut ActionBus {
        &mut self.bus
    }

    pub fn dispatches(&self) -> MutexGuard<'_, DispatchBook> {
        self.dispatches.lock().unwrap()
    }

    pub fn set_approved_sink(&mut self, sink: Sender<ApprovedAction>) {
        self.approved_sink = Some(sink);
    }

    /// Fork a worker runtime sharing storage, permissions, plugins, approvals and dispatch state.
    pub fn fork_worker(&self) -> Self
    where
        R: Clone,
    {
        Self {
            bridge: self.bridge.fork_with_repo(self.bridge.repository().clone()),
            bus: self.bus.fork_for_worker(),
            dispatches: self.dispatches.clone(),
            command_engine: self.command_engine.clone(),
            approved_sink: None,
        }
    }

    pub fn execute_approved_action(&mut self, action: &Action) -> ActionResult {
        self.execute_authorized_tool(action, Instant::now(), true)
    }

    pub fn approvals(&self) -> ApprovalHandle {
        self.bus.approvals()
    }

    pub fn call_tool(&mut self, action: Action) -> ActionResult {
        self.call_tool_at(action, Instant::now())
    }

    /// `now` 显式传入，便于确定性测试票据 TTL。
    pub fn call_tool_at(&mut self, action: Action, now: Instant) -> ActionResult {
        let request = match self.authorize_action(&action) {
            Ok(request) => request,
            Err(result) => return result,
        };
        if action.action_type == CCB_SU {
            return self.begin_su_approval(&action, &request, now);
        }
        self.execute_authorized_tool(&action, now, false)
    }

    fn authorize_action(&mut self, action: &Action) -> Result<PermissionRequest, ActionResult> {
        let context = permission_context(self.bridge.repository(), action);
        self.bus.authorize_with_context(action, context)
    }

    /// 执行已通过权限判定（或审批票据）的动作，不再重复判定外层工具。
    /// `approved_execution` 表示该动作来自批准票据的待执行队列；`ccb:su` 用它区分
    /// “普通刚通过外层校验的调用”与“target 已经同意的恢复执行”。
    fn execute_authorized_tool(
        &mut self,
        action: &Action,
        now: Instant,
        approved_execution: bool,
    ) -> ActionResult {
        match action.action_type.as_str() {
            CCB_SEND => {
                let result = send::execute_send(&mut self.bridge, action);
                self.apply_command_to_sent_message(result)
            }
            CCB_DISPATCH => {
                let handle = self.dispatches.clone();
                let mut dispatches = handle.lock().unwrap();
                dispatch::execute_dispatch(
                    &mut self.bridge,
                    &mut self.bus,
                    &mut dispatches,
                    action,
                    now,
                )
            }
            CCB_DISPATCH_RETRY => {
                let handle = self.dispatches.clone();
                let mut dispatches = handle.lock().unwrap();
                dispatch::execute_dispatch_retry(
                    &mut self.bridge,
                    &self.bus,
                    &mut dispatches,
                    action,
                    now,
                )
            }
            CCB_RETRY_DELIVERY => send::execute_retry_delivery(&mut self.bridge, action),
            CCB_REQUEST_APPROVAL => self.execute_request_approval(action, now),
            CCB_QUERY_MESSAGES => query::execute_query_messages(&self.bridge, action),
            CCB_SU => self.execute_su(action, now, approved_execution),
            _ => self.bus.execute_authorized(action),
        }
    }

    fn execute_request_approval(&mut self, action: &Action, now: Instant) -> ActionResult {
        let approvals = self.bus.approvals();
        let pending = {
            let store = approvals.lock().unwrap();
            let request_id =
                if let Some(request_id) = action.args.get("request_id").and_then(Value::as_str) {
                    Some(RequestId::new(request_id))
                } else if let Some(tool) = action.args.get("tool").and_then(Value::as_str) {
                    let tool_args = action.args.get("args").cloned().unwrap_or(Value::Null);
                    store.find_denied_by_tool_args(tool, &tool_args)
                } else {
                    return approval_failed(
                        ErrorCode::InvalidArgument,
                        "ccb:request_approval requires args.request_id or args.tool + args.args",
                    );
                };
            request_id.and_then(|id| store.denied(&id).cloned())
        };
        let Some(pending) = pending else {
            return approval_failed(ErrorCode::NotFound, "no matching denied request");
        };

        let policy = match self
            .bus
            .permissions_mut()
            .request_approval_policy(&pending.request)
        {
            Ok(policy) => policy,
            Err(error) => {
                return approval_failed(
                    ErrorCode::ApprovalRejected,
                    format!("approval unavailable: {error}"),
                );
            }
        };

        match policy {
            ApprovalPolicy::Reject => {
                approval_failed(ErrorCode::ApprovalRejected, "approval rejected by policy")
            }
            ApprovalPolicy::Pending { approver } => {
                let approval = match approvals.lock().unwrap().create_approval(
                    &pending.request,
                    &pending.action,
                    ApprovalStatus::Pending,
                    approver,
                    DEFAULT_APPROVAL_TTL_SECS,
                    now,
                ) {
                    Ok(approval) => approval,
                    Err(error) => return approval_failed(error.code(), error.message()),
                };
                ActionResult::Succeeded {
                    value: json!({
                        "status": "pending",
                        "approval_id": approval.id,
                        "ticket_id": approval.ticket_id,
                        "approver": approval.approver,
                        "ttl": approval.ttl,
                        "snapshot": approval.snapshot,
                    }),
                }
            }
            ApprovalPolicy::AutoApprove => {
                let approval = match approvals.lock().unwrap().create_approval(
                    &pending.request,
                    &pending.action,
                    ApprovalStatus::Approved,
                    pending.request.requester.clone(),
                    DEFAULT_APPROVAL_TTL_SECS,
                    now,
                ) {
                    Ok(approval) => approval,
                    Err(error) => return approval_failed(error.code(), error.message()),
                };
                let inner = self.execute_authorized_tool(&pending.action, now, true);
                ActionResult::Succeeded {
                    value: json!({
                        "status": "auto_approved",
                        "approval_id": approval.id,
                        "ticket_id": approval.ticket_id,
                        "result": action_result_json(&inner),
                    }),
                }
            }
        }
    }

    fn parse_su(outer: &Action) -> Result<(SenderRef, SuInnerAction), ActionResult> {
        let Some(target_value) = outer.args.get("target") else {
            return Err(approval_failed(
                ErrorCode::InvalidArgument,
                "ccb:su requires explicit target {room_id, sender_id}",
            ));
        };
        let target: SenderRef = match serde_json::from_value(target_value.clone()) {
            Ok(target) => target,
            Err(error) => {
                return Err(approval_failed(
                    ErrorCode::InvalidArgument,
                    format!("invalid ccb:su target: {error}"),
                ));
            }
        };
        if outer.sender == target {
            return Err(approval_failed(
                ErrorCode::InvalidArgument,
                "ccb:su target must differ from requester",
            ));
        }
        let Some(inner_value) = outer.args.get("action") else {
            return Err(approval_failed(
                ErrorCode::InvalidArgument,
                "ccb:su requires explicit inner action",
            ));
        };
        let inner: SuInnerAction = match serde_json::from_value(inner_value.clone()) {
            Ok(inner) => inner,
            Err(error) => {
                return Err(approval_failed(
                    ErrorCode::InvalidArgument,
                    format!("invalid ccb:su action: {error}"),
                ));
            }
        };
        if inner.action_type.is_empty() {
            return Err(approval_failed(
                ErrorCode::InvalidArgument,
                "ccb:su inner action_type must not be empty",
            ));
        }
        if inner.action_type == CCB_SU {
            return Err(approval_failed(
                ErrorCode::InvalidArgument,
                "recursive ccb:su is forbidden",
            ));
        }
        Ok((target, inner))
    }

    /// 外层 `ccb:su` 判定通过后，不直接执行内层动作；先建立 target 同意审批。
    /// 这里只创建票据并立即返回 pending，不等待 target 回复。
    fn begin_su_approval(
        &mut self,
        outer: &Action,
        request: &PermissionRequest,
        now: Instant,
    ) -> ActionResult {
        let (target, _) = match Self::parse_su(outer) {
            Ok(parsed) => parsed,
            Err(result) => return result,
        };
        if let Some(merged) = request.actor_merged_room_id.as_ref()
            && !self
                .bridge
                .repository()
                .memberships_for_room(&target.room_id)
                .contains(merged)
        {
            return approval_failed(
                ErrorCode::ApprovalRejected,
                "ccb:su target is not in the same mergedroom",
            );
        }
        let policy = match self
            .bus
            .permissions_mut()
            .su_approval_policy(request, &target)
        {
            Ok(policy) => policy,
            Err(error) => {
                return approval_failed(
                    ErrorCode::ApprovalRejected,
                    format!("approval unavailable: {error}"),
                );
            }
        };
        match policy {
            ApprovalPolicy::Reject => {
                approval_failed(ErrorCode::ApprovalRejected, "approval rejected by policy")
            }
            ApprovalPolicy::Pending { approver } => {
                let approval = match self.bus.approvals().lock().unwrap().create_approval(
                    request,
                    outer,
                    ApprovalStatus::Pending,
                    approver,
                    DEFAULT_APPROVAL_TTL_SECS,
                    now,
                ) {
                    Ok(approval) => approval,
                    Err(error) => return approval_failed(error.code(), error.message()),
                };
                ActionResult::Succeeded {
                    value: json!({
                        "status": "pending",
                        "approval_id": approval.id,
                        "ticket_id": approval.ticket_id,
                        "approver": approval.approver,
                        "ttl": approval.ttl,
                        "snapshot": approval.snapshot,
                    }),
                }
            }
            ApprovalPolicy::AutoApprove => {
                let approval = match self.bus.approvals().lock().unwrap().create_approval(
                    request,
                    outer,
                    ApprovalStatus::Approved,
                    request.requester.clone(),
                    DEFAULT_APPROVAL_TTL_SECS,
                    now,
                ) {
                    Ok(approval) => approval,
                    Err(error) => return approval_failed(error.code(), error.message()),
                };
                let inner = self.execute_authorized_tool(outer, now, true);
                ActionResult::Succeeded {
                    value: json!({
                        "status": "auto_approved",
                        "approval_id": approval.id,
                        "ticket_id": approval.ticket_id,
                        "result": action_result_json(&inner),
                    }),
                }
            }
        }
    }

    fn execute_su(
        &mut self,
        outer: &Action,
        now: Instant,
        approved_execution: bool,
    ) -> ActionResult {
        if !approved_execution {
            return approval_failed(
                ErrorCode::ApprovalRejected,
                "ccb:su requires target approval before execution",
            );
        }
        let (target, inner) = match Self::parse_su(outer) {
            Ok(parsed) => parsed,
            Err(result) => return result,
        };
        let inner_action = Action {
            id: ActionId::new(format!("{}-su", outer.id.as_str())),
            action_type: inner.action_type,
            source_room_id: outer.source_room_id.clone(),
            sender: outer.sender.clone(),
            effective_sender: target.clone(),
            target_kind: inner.target_kind,
            target_id: inner.target_id,
            args: inner.args,
            permission_chars: PermissionChars::default(),
            status: ActionStatus::Pending,
        };
        if let Err(result) = self.authorize_action(&inner_action) {
            return result;
        }
        match self.execute_authorized_tool(&inner_action, now, false) {
            ActionResult::Succeeded { value } => ActionResult::Succeeded {
                value: json!({
                    "su": {
                        "requester": outer.sender.clone(),
                        "effective_sender": target,
                        "inner_action": inner_action.action_type,
                        "inner_action_id": inner_action.id,
                    },
                    "result": value,
                }),
            },
            other => other,
        }
    }

    fn take_ready_executions(&mut self) -> Vec<ApprovedExecution> {
        let ready = self.bus.approvals().lock().unwrap().take_ready();
        let now = Instant::now();
        let mut approved = Vec::with_capacity(ready.len());
        for item in ready {
            let result = if let Some(sink) = &self.approved_sink {
                match sink.send(item.clone()) {
                    Ok(()) => ActionResult::Succeeded {
                        value: json!({
                            "status": "queued",
                            "approval_id": item.approval_id,
                            "ticket_id": item.ticket_id,
                        }),
                    },
                    Err(error) => {
                        eprintln!("ccb-approved-worker: enqueue failed: {error}; executing inline");
                        self.execute_authorized_tool(&item.action, now, true)
                    }
                }
            } else {
                self.execute_authorized_tool(&item.action, now, true)
            };
            approved.push(ApprovedExecution {
                approval_id: item.approval_id,
                ticket_id: item.ticket_id,
                result,
            });
        }
        approved
    }

    fn apply_command_to_sent_message(&mut self, result: ActionResult) -> ActionResult {
        let ActionResult::Succeeded { mut value } = result else {
            return result;
        };
        let Some(message_id) = value
            .get("message_id")
            .and_then(Value::as_str)
            .map(MessageId::new)
        else {
            return ActionResult::Succeeded { value };
        };
        let Some(engine) = self.command_engine.clone() else {
            return ActionResult::Succeeded { value };
        };
        let execution = match self.bridge.repository().get_message(&message_id) {
            Some(message) => {
                commands::execute_command_for_message(&mut self.bridge, &engine, &message)
            }
            None => Ok(None),
        };
        match execution {
            Ok(Some(outcome)) => {
                value["command"] = command_outcome_value(&outcome);
            }
            Ok(None) => {}
            Err(error) => {
                value["command"] = json!({
                    "status": "error",
                    "code": format!("{:?}", error.code),
                    "message": error.message
                });
            }
        }
        let approved = self.take_ready_executions();
        if !approved.is_empty() {
            value["approved_tickets"] = Value::Array(
                approved
                    .iter()
                    .map(|item| Value::String(item.ticket_id.as_str().to_string()))
                    .collect(),
            );
        }
        ActionResult::Succeeded { value }
    }

    /// Execute a remote plugin command previously deferred by `ingest_inbound`.
    /// Publishes the reply into the original broadcast domain on success.
    pub fn execute_deferred_command(
        &mut self,
        message_id: &ccb_proto::ids::MessageId,
    ) -> Result<Option<CommandOutcome>, CoreError> {
        let engine = self.command_engine.clone().ok_or_else(|| {
            CoreError::new(ErrorCode::Internal, "command engine is not configured")
        })?;
        let Some(message) = self.bridge.repository().get_message(message_id) else {
            return Ok(None);
        };
        let source_merged_room_ids: Vec<MergedRoomId> = self
            .bridge
            .repository()
            .memberships_for_room(&message.origin_room_id)
            .into_iter()
            .collect();
        let Some(execution) =
            engine.execute_deferred_with_merged(&message, &source_merged_room_ids)
        else {
            return Ok(None);
        };
        let outcome = match execution {
            commands::CommandExecution::Replied { command, reply } => {
                ccb_proto::content::parse_content(&reply.content).map_err(|message| {
                    CoreError::new(
                        ErrorCode::InvalidArgument,
                        format!("invalid command reply content: {message}"),
                    )
                })?;
                let reply_id = self.bridge.publish_reply(
                    &message.origin_room_id,
                    reply.speaker,
                    reply.content,
                    Some(message.id.clone()),
                )?;
                CommandOutcome::Replied {
                    command,
                    message_id: reply_id,
                }
            }
            commands::CommandExecution::Failed { command, error } => {
                CommandOutcome::Failed { command, error }
            }
            commands::CommandExecution::Deferred { command } => CommandOutcome::Deferred {
                command,
                message_id: message.id.clone(),
            },
        };
        Ok(Some(outcome))
    }

    /// 入站消息走内部指令引擎；与 `ingest_with_commands` 语义一致，供网关直接调用。
    pub fn ingest_inbound(
        &mut self,
        envelope: InboundEnvelope,
    ) -> Result<RuntimeCommandOutcome, CoreError> {
        let engine = self.command_engine.clone().ok_or_else(|| {
            CoreError::new(ErrorCode::Internal, "command engine is not configured")
        })?;
        let result = commands::ingest_with_commands(&mut self.bridge, &engine, envelope);
        let command = result?;
        let approved = self.take_ready_executions();
        Ok(RuntimeCommandOutcome { command, approved })
    }

    /// 命令入站后，把审批拦截器放行的票据对应的原快照动作执行掉（不重问权限）。
    pub fn ingest_with_commands(
        &mut self,
        engine: &CommandEngine,
        envelope: InboundEnvelope,
    ) -> Result<RuntimeCommandOutcome, CoreError> {
        let command = commands::ingest_with_commands(&mut self.bridge, engine, envelope)?;
        let approved = self.take_ready_executions();
        Ok(RuntimeCommandOutcome { command, approved })
    }
}

fn explicit_merged_room_for_action(action: &Action) -> Option<MergedRoomId> {
    match action.action_type.as_str() {
        CCB_QUERY_MESSAGES | CCB_DISPATCH => action
            .args
            .get("merged_room_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(MergedRoomId::new),
        "permission:manage" => action
            .args
            .get("merged_room_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(MergedRoomId::new),
        CCB_SU => {
            let inner = action.args.get("action")?;
            if let Some(id) = inner
                .get("args")
                .and_then(|args| args.get("merged_room_id"))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                return Some(MergedRoomId::new(id));
            }
            (inner.get("target_kind").and_then(Value::as_str) == Some("merged_room"))
                .then(|| {
                    inner
                        .get("target_id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(MergedRoomId::new)
                })
                .flatten()
        }
        _ => None,
    }
}

fn collect_action_targets<R: Repository>(
    repo: &R,
    action: &Action,
    targets: &mut BTreeSet<TargetRef>,
) {
    if action.action_type == CCB_SU {
        if let Some(inner) = action.args.get("action") {
            let kind = inner
                .get("target_kind")
                .cloned()
                .and_then(|value| serde_json::from_value::<TargetKind>(value).ok());
            if let Some(kind) = kind {
                match kind {
                    TargetKind::MergedRoom => {
                        if let Some(id) = inner
                            .get("target_id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                        {
                            targets.insert(TargetRef::merged_room(id));
                        }
                    }
                    TargetKind::Room => {
                        if let Some(room_id) = inner
                            .get("target_id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                        {
                            for merged in repo.memberships_for_room(&RoomId::new(room_id)) {
                                targets.insert(TargetRef::merged_room(merged.as_str()));
                            }
                        }
                    }
                }
            }
        }
        if targets.is_empty() {
            for merged in repo.memberships_for_room(&action.source_room_id) {
                targets.insert(TargetRef::merged_room(merged.as_str()));
            }
        }
        return;
    }

    if action.action_type == CCB_RETRY_DELIVERY
        && let Some(room_id) = action.args.get("target_room_id").and_then(Value::as_str)
    {
        for merged in repo.memberships_for_room(&RoomId::new(room_id)) {
            targets.insert(TargetRef::merged_room(merged.as_str()));
        }
        return;
    }

    if let Some(merged) = explicit_merged_room_for_action(action) {
        targets.insert(TargetRef::merged_room(merged.as_str()));
        return;
    }

    match action.target_kind {
        TargetKind::MergedRoom => {
            if !action.target_id.is_empty() {
                targets.insert(TargetRef::merged_room(action.target_id.clone()));
            }
        }
        TargetKind::Room => {
            for merged in repo.memberships_for_room(&RoomId::new(action.target_id.clone())) {
                targets.insert(TargetRef::merged_room(merged.as_str()));
            }
        }
    }
}

fn permission_context<R: Repository>(repo: &R, action: &Action) -> PermissionContext {
    let explicit = explicit_merged_room_for_action(action);
    let actor_memberships = repo.memberships_for_room(&action.effective_sender.room_id);
    let actor_merged_room_id = match &explicit {
        Some(merged) if actor_memberships.contains(merged) => Some(merged.clone()),
        _ if actor_memberships.len() == 1 => actor_memberships.iter().next().cloned(),
        _ => None,
    };
    let mut targets = BTreeSet::new();
    collect_action_targets(repo, action, &mut targets);
    PermissionContext {
        actor_merged_room_id,
        targets: targets.into_iter().collect(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SuInnerAction {
    action_type: String,
    target_kind: TargetKind,
    target_id: String,
    #[serde(default)]
    args: Value,
}

fn command_outcome_value(outcome: &CommandOutcome) -> Value {
    match outcome {
        CommandOutcome::Replied {
            command,
            message_id,
        } => json!({
            "status": "replied",
            "command": command,
            "reply_message_id": message_id
        }),
        CommandOutcome::Failed { command, error } => json!({
            "status": "failed",
            "command": command,
            "message": error.message
        }),
        CommandOutcome::Deferred {
            command,
            message_id,
        } => json!({
            "status": "deferred",
            "command": command,
            "source_message_id": message_id
        }),
    }
}

fn approval_failed(code: ErrorCode, message: impl Into<String>) -> ActionResult {
    ActionResult::Failed {
        code,
        message: message.into(),
    }
}

fn action_result_json(result: &ActionResult) -> Value {
    match result {
        ActionResult::Succeeded { value } => json!({"status": "succeeded", "value": value}),
        ActionResult::Denied { request_id } => {
            json!({"status": "denied", "request_id": request_id})
        }
        ActionResult::Failed { code, message } => {
            json!({"status": "failed", "code": code, "message": message})
        }
    }
}
