use crate::approval::{ApprovalHandle, ApprovalPolicy, DEFAULT_APPROVAL_TTL_SECS};
use crate::bus::{ActionBus, ActionResult};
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
use ccb_proto::ids::{ActionId, ApprovalId, MessageId, RequestId, TicketId};
use ccb_proto::permission::{ApprovalStatus, PermissionChars};
use ccb_proto::port::InboundEnvelope;
use ccb_proto::room::SenderRef;
use serde::Deserialize;
use serde_json::{Value, json};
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
    dispatches: DispatchBook,
    command_engine: Option<CommandEngine>,
}

impl<R: Repository> Runtime<R> {
    pub fn new(bridge: Bridge<R>, bus: ActionBus) -> Self {
        Self {
            bridge,
            bus,
            dispatches: DispatchBook::new(),
            command_engine: None,
        }
    }

    /// 注入网关构建的指令引擎；注入后 `ccb:send` 生成的指令消息也会像入站消息一样匹配一次。
    pub fn set_command_engine(&mut self, engine: CommandEngine) {
        self.command_engine = Some(engine);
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

    pub fn dispatches(&self) -> &DispatchBook {
        &self.dispatches
    }

    pub fn approvals(&self) -> ApprovalHandle {
        self.bus.approvals()
    }

    pub fn call_tool(&mut self, action: Action) -> ActionResult {
        self.call_tool_at(action, Instant::now())
    }

    /// `now` 显式传入，便于确定性测试票据 TTL。
    pub fn call_tool_at(&mut self, action: Action, now: Instant) -> ActionResult {
        if let Err(result) = self.bus.authorize(&action) {
            return result;
        }
        self.execute_authorized_tool(&action, now)
    }

    /// 执行已通过权限判定（或审批票据）的动作，不再重复判定外层工具。
    fn execute_authorized_tool(&mut self, action: &Action, now: Instant) -> ActionResult {
        match action.action_type.as_str() {
            CCB_SEND => {
                let result = send::execute_send(&mut self.bridge, action);
                self.apply_command_to_sent_message(result)
            }
            CCB_DISPATCH => dispatch::execute_dispatch(
                &mut self.bridge,
                &mut self.bus,
                &mut self.dispatches,
                action,
                now,
            ),
            CCB_DISPATCH_RETRY => dispatch::execute_dispatch_retry(
                &mut self.bridge,
                &self.bus,
                &mut self.dispatches,
                action,
                now,
            ),
            CCB_RETRY_DELIVERY => send::execute_retry_delivery(&mut self.bridge, action),
            CCB_REQUEST_APPROVAL => self.execute_request_approval(action, now),
            CCB_QUERY_MESSAGES => query::execute_query_messages(&self.bridge, action),
            CCB_SU => self.execute_su(action, now),
            _ => self.bus.execute_authorized(action),
        }
    }

    fn execute_request_approval(&mut self, action: &Action, now: Instant) -> ActionResult {
        let approvals = self.bus.approvals();
        let pending = {
            let store = approvals.borrow();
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
                let approval = match approvals.borrow_mut().create_approval(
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
                let approval = match approvals.borrow_mut().create_approval(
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
                let inner = self.execute_authorized_tool(&pending.action, now);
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

    fn execute_su(&mut self, outer: &Action, now: Instant) -> ActionResult {
        let Some(target_value) = outer.args.get("target") else {
            return approval_failed(
                ErrorCode::InvalidArgument,
                "ccb:su requires explicit target {room_id, sender_id}",
            );
        };
        let target: SenderRef = match serde_json::from_value(target_value.clone()) {
            Ok(target) => target,
            Err(error) => {
                return approval_failed(
                    ErrorCode::InvalidArgument,
                    format!("invalid ccb:su target: {error}"),
                );
            }
        };
        let Some(inner_value) = outer.args.get("action") else {
            return approval_failed(
                ErrorCode::InvalidArgument,
                "ccb:su requires explicit inner action",
            );
        };
        let inner: SuInnerAction = match serde_json::from_value(inner_value.clone()) {
            Ok(inner) => inner,
            Err(error) => {
                return approval_failed(
                    ErrorCode::InvalidArgument,
                    format!("invalid ccb:su action: {error}"),
                );
            }
        };
        if inner.action_type.is_empty() {
            return approval_failed(
                ErrorCode::InvalidArgument,
                "ccb:su inner action_type must not be empty",
            );
        }
        if inner.action_type == CCB_SU {
            return approval_failed(ErrorCode::InvalidArgument, "recursive ccb:su is forbidden");
        }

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
        if let Err(result) = self.bus.authorize(&inner_action) {
            return result;
        }
        match self.execute_authorized_tool(&inner_action, now) {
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
        let ready = self.bus.approvals().borrow_mut().take_ready();
        let now = Instant::now();
        let mut approved = Vec::with_capacity(ready.len());
        for item in ready {
            let result = self.execute_authorized_tool(&item.action, now);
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
        let Some(engine) = self.command_engine.take() else {
            return ActionResult::Succeeded { value };
        };
        let execution = match self.bridge.repository().get_message(&message_id) {
            Some(message) => {
                commands::execute_command_for_message(&mut self.bridge, &engine, &message)
            }
            None => Ok(None),
        };
        self.command_engine = Some(engine);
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

    /// 入站消息走内部指令引擎；与 `ingest_with_commands` 语义一致，供网关直接调用。
    pub fn ingest_inbound(
        &mut self,
        envelope: InboundEnvelope,
    ) -> Result<RuntimeCommandOutcome, CoreError> {
        let engine = self.command_engine.take().ok_or_else(|| {
            CoreError::new(ErrorCode::Internal, "command engine is not configured")
        })?;
        let result = commands::ingest_with_commands(&mut self.bridge, &engine, envelope);
        self.command_engine = Some(engine);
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
