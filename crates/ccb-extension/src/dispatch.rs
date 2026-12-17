use crate::bus::{ActionBus, ActionResult};
use crate::send::{CCB_SEND, failed};
use ccb_core::bridge::Bridge;
use ccb_core::repository::Repository;
use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::dispatch::{Dispatch, DispatchOp, DispatchOpStatus, DispatchOpType, DispatchStatus};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{ActionId, DispatchId, MergedRoomId, RoomId, SenderId, TicketId};
use ccb_proto::permission::PermissionChars;
use ccb_proto::room::SenderRef;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// 重试票据默认 TTL（秒）。4.2 未定项先按此基线，后续可配置。
pub const DEFAULT_RETRY_TTL_SECS: u64 = 300;

#[derive(Debug, Clone)]
pub struct OpSpec {
    pub room_id: RoomId,
    pub op_type: DispatchOpType,
    pub content: Option<Value>,
    pub tool: Option<String>,
    pub tool_args: Value,
}

#[derive(Debug, Clone)]
pub struct RetryTicket {
    pub ticket_id: TicketId,
    pub dispatch_id: DispatchId,
    pub failed_ops: Vec<u32>,
    pub requester: SenderRef,
    pub effective_sender: SenderRef,
    pub issued_at: Instant,
    pub ttl_secs: u64,
}

impl RetryTicket {
    pub fn is_expired_at(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.issued_at) > Duration::from_secs(self.ttl_secs)
    }
}

#[derive(Default)]
pub struct DispatchBook {
    dispatches: BTreeMap<DispatchId, Dispatch>,
    ops: BTreeMap<DispatchId, Vec<DispatchOp>>,
    specs: BTreeMap<DispatchId, Vec<OpSpec>>,
    tickets: BTreeMap<TicketId, RetryTicket>,
    next_dispatch: u64,
    next_ticket: u64,
}

impl DispatchBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn dispatch(&self, id: &DispatchId) -> Option<&Dispatch> {
        self.dispatches.get(id)
    }

    pub fn ops(&self, id: &DispatchId) -> Option<&[DispatchOp]> {
        self.ops.get(id).map(Vec::as_slice)
    }

    pub fn ticket(&self, id: &TicketId) -> Option<&RetryTicket> {
        self.tickets.get(id)
    }

    fn allocate_dispatch_id(&mut self) -> DispatchId {
        self.next_dispatch += 1;
        DispatchId::new(format!("dispatch-{}", self.next_dispatch))
    }

    fn allocate_ticket_id(&mut self) -> TicketId {
        self.next_ticket += 1;
        TicketId::new(format!("ticket-{}", self.next_ticket))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DispatchArgs {
    merged_room_id: MergedRoomId,
    ops: Vec<DispatchOpArg>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DispatchOpArg {
    room_id: RoomId,
    op_type: DispatchOpType,
    #[serde(default)]
    args: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetryArgs {
    dispatch_id: DispatchId,
    ticket_id: TicketId,
}

struct PreparedOp {
    spec: OpSpec,
    action: Action,
}

fn synthesize_action(
    action_id: String,
    action_type: &str,
    source_room_id: &RoomId,
    sender: &SenderRef,
    effective_sender: &SenderRef,
    room_id: &RoomId,
    args: Value,
) -> Action {
    Action {
        id: ActionId::new(action_id),
        action_type: action_type.to_string(),
        source_room_id: source_room_id.clone(),
        sender: sender.clone(),
        effective_sender: effective_sender.clone(),
        target_kind: TargetKind::Room,
        target_id: room_id.as_str().to_string(),
        args,
        permission_chars: PermissionChars::default(),
        status: ActionStatus::Pending,
    }
}

fn summarize(ops: &[DispatchOp]) -> DispatchStatus {
    let succeeded = ops
        .iter()
        .filter(|o| o.status == DispatchOpStatus::Succeeded)
        .count();
    let failed = ops
        .iter()
        .filter(|o| o.status == DispatchOpStatus::Failed)
        .count();
    if !ops.is_empty() && failed == 0 && succeeded == ops.len() {
        DispatchStatus::Succeeded
    } else if failed > 0 && succeeded == 0 {
        DispatchStatus::Failed
    } else if failed > 0 {
        DispatchStatus::PartiallyFailed
    } else {
        DispatchStatus::Validated
    }
}

fn execute_op<R: Repository>(
    bridge: &mut Bridge<R>,
    bus: &ActionBus,
    source_room_id: &RoomId,
    sender_id: &SenderId,
    spec: &OpSpec,
    op_action: &Action,
) -> Result<Value, String> {
    match spec.op_type {
        DispatchOpType::Message => {
            let Some(content) = spec.content.clone() else {
                return Err("message op requires args.content".into());
            };
            bridge
                .send_to_room(
                    source_room_id,
                    &spec.room_id,
                    sender_id.as_str().to_string(),
                    content,
                )
                .map(|message_id| json!({"message_id": message_id}))
                .map_err(|error| error.message)
        }
        DispatchOpType::Tool => match bus.execute_authorized(op_action) {
            ActionResult::Succeeded { value } => Ok(value),
            ActionResult::Failed { message, .. } => Err(message),
            ActionResult::Denied { request_id } => Err(format!("denied: {request_id}")),
        },
    }
}

fn ticket_json(ticket: &RetryTicket) -> Value {
    json!({
        "ticket_id": ticket.ticket_id.clone(),
        "dispatch_id": ticket.dispatch_id.clone(),
        "failed_ops": ticket.failed_ops.clone(),
        "ttl_secs": ticket.ttl_secs,
    })
}

/// `ccb:dispatch`：对指定 MergedRoom 的所有目标房间强制覆盖；预校验全过才发送。
/// 部分失败时签发 `ccb:dispatch_retry` 票据，只允许重试失败 op。
pub fn execute_dispatch<R: Repository>(
    bridge: &mut Bridge<R>,
    bus: &mut ActionBus,
    book: &mut DispatchBook,
    action: &Action,
    now: Instant,
) -> ActionResult {
    let parsed: DispatchArgs = match serde_json::from_value(action.args.clone()) {
        Ok(value) => value,
        Err(error) => {
            return failed(
                ErrorCode::InvalidArgument,
                format!("invalid dispatch args: {error}"),
            );
        }
    };

    if !bridge
        .repository()
        .merged_room_exists(&parsed.merged_room_id)
    {
        return failed(
            ErrorCode::TargetNotFound,
            format!("unknown merged room {}", parsed.merged_room_id),
        );
    }

    let mut target_rooms: BTreeSet<RoomId> = bridge
        .repository()
        .rooms_in_merged_room(&parsed.merged_room_id);
    target_rooms.remove(&action.source_room_id);
    if target_rooms.is_empty() {
        return failed(
            ErrorCode::InvalidArgument,
            format!("merged room {} has no target rooms", parsed.merged_room_id),
        );
    }
    if parsed.ops.is_empty() {
        return failed(ErrorCode::InvalidArgument, "dispatch ops must not be empty");
    }

    let mut covered = BTreeSet::new();
    for op in &parsed.ops {
        if !target_rooms.contains(&op.room_id) {
            return failed(
                ErrorCode::InvalidArgument,
                format!("op targets room {} outside dispatch target set", op.room_id),
            );
        }
        covered.insert(op.room_id.clone());
    }
    let missing: Vec<String> = target_rooms
        .difference(&covered)
        .map(|room_id| room_id.as_str().to_string())
        .collect();
    if !missing.is_empty() {
        return failed(
            ErrorCode::InvalidArgument,
            format!("dispatch ops missing target rooms: {}", missing.join(", ")),
        );
    }

    let mut prepared: Vec<PreparedOp> = Vec::with_capacity(parsed.ops.len());
    for (index, op) in parsed.ops.into_iter().enumerate() {
        let Some(room) = bridge.repository().get_room(&op.room_id) else {
            return failed(
                ErrorCode::TargetNotFound,
                format!("unknown room {}", op.room_id),
            );
        };
        match op.op_type {
            DispatchOpType::Message => {
                let Some(content) = op.args.get("content").cloned() else {
                    return failed(
                        ErrorCode::InvalidArgument,
                        format!("op #{index} message op requires args.content"),
                    );
                };
                if room.capabilities.get("message") == Some(&Value::Bool(false)) {
                    return failed(
                        ErrorCode::CapabilityUnsupported,
                        format!("room {} does not support message", op.room_id),
                    );
                }
                let op_action = synthesize_action(
                    format!("dispatch-op-{index}"),
                    CCB_SEND,
                    &action.source_room_id,
                    &action.sender,
                    &action.effective_sender,
                    &op.room_id,
                    json!({"content": content.clone()}),
                );
                prepared.push(PreparedOp {
                    spec: OpSpec {
                        room_id: op.room_id,
                        op_type: DispatchOpType::Message,
                        content: Some(content),
                        tool: None,
                        tool_args: Value::Null,
                    },
                    action: op_action,
                });
            }
            DispatchOpType::Tool => {
                let Some(tool) = op.args.get("tool").and_then(Value::as_str) else {
                    return failed(
                        ErrorCode::InvalidArgument,
                        format!("op #{index} tool op requires args.tool"),
                    );
                };
                let tool_args = op.args.get("args").cloned().unwrap_or_else(|| json!({}));
                if bus.registry().get(tool).is_none() {
                    return failed(
                        ErrorCode::CapabilityUnsupported,
                        format!("op #{index} unknown tool {tool}"),
                    );
                }
                let supported = room
                    .capabilities
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(|tools| tools.iter().any(|value| value.as_str() == Some(tool)));
                if !supported {
                    return failed(
                        ErrorCode::CapabilityUnsupported,
                        format!("room {} does not advertise tool {tool}", op.room_id),
                    );
                }
                let op_action = synthesize_action(
                    format!("dispatch-op-{index}"),
                    tool,
                    &action.source_room_id,
                    &action.sender,
                    &action.effective_sender,
                    &op.room_id,
                    tool_args.clone(),
                );
                prepared.push(PreparedOp {
                    spec: OpSpec {
                        room_id: op.room_id,
                        op_type: DispatchOpType::Tool,
                        content: None,
                        tool: Some(tool.to_string()),
                        tool_args,
                    },
                    action: op_action,
                });
            }
        }
    }

    for op in &prepared {
        if let Err(result) = bus.authorize(&op.action) {
            return result;
        }
    }

    let dispatch_id = book.allocate_dispatch_id();
    let specs: Vec<OpSpec> = prepared.iter().map(|op| op.spec.clone()).collect();
    let mut ops: Vec<DispatchOp> = prepared
        .iter()
        .enumerate()
        .map(|(index, op)| DispatchOp {
            dispatch_id: dispatch_id.clone(),
            room_id: op.spec.room_id.clone(),
            op_index: index as u32,
            op_type: op.spec.op_type,
            status: DispatchOpStatus::Pending,
        })
        .collect();
    let mut dispatch = Dispatch {
        id: dispatch_id.clone(),
        merged_room_id: parsed.merged_room_id.clone(),
        source_room_id: action.source_room_id.clone(),
        status: DispatchStatus::Pending,
    };
    book.dispatches
        .insert(dispatch_id.clone(), dispatch.clone());
    book.ops.insert(dispatch_id.clone(), ops.clone());
    book.specs.insert(dispatch_id.clone(), specs);

    let mut results: Vec<Value> = Vec::with_capacity(ops.len());
    for (index, prepared_op) in prepared.iter().enumerate() {
        let result = execute_op(
            bridge,
            bus,
            &action.source_room_id,
            &action.sender.sender_id,
            &prepared_op.spec,
            &prepared_op.action,
        );
        match &result {
            Ok(value) => {
                ops[index].status = DispatchOpStatus::Succeeded;
                results.push(json!({
                    "op_index": index,
                    "status": "succeeded",
                    "value": value,
                }));
            }
            Err(error) => {
                ops[index].status = DispatchOpStatus::Failed;
                results.push(json!({
                    "op_index": index,
                    "status": "failed",
                    "error": error,
                }));
            }
        }
    }

    dispatch.status = summarize(&ops);
    book.dispatches
        .insert(dispatch_id.clone(), dispatch.clone());
    book.ops.insert(dispatch_id.clone(), ops.clone());

    let failed_ops: Vec<u32> = ops
        .iter()
        .filter(|op| op.status == DispatchOpStatus::Failed)
        .map(|op| op.op_index)
        .collect();
    let ticket = if failed_ops.is_empty() {
        None
    } else {
        let ticket = RetryTicket {
            ticket_id: book.allocate_ticket_id(),
            dispatch_id: dispatch_id.clone(),
            failed_ops,
            requester: action.sender.clone(),
            effective_sender: action.effective_sender.clone(),
            issued_at: now,
            ttl_secs: DEFAULT_RETRY_TTL_SECS,
        };
        let value = ticket_json(&ticket);
        book.tickets.insert(ticket.ticket_id.clone(), ticket);
        Some(value)
    };

    ActionResult::Succeeded {
        value: json!({
            "dispatch": dispatch,
            "ops": ops,
            "results": results,
            "retry_ticket": ticket,
        }),
    }
}

/// `ccb:dispatch_retry`：票据绑定原 dispatch / 发送人 / TTL，只重跑仍为 Failed 的 op。
pub fn execute_dispatch_retry<R: Repository>(
    bridge: &mut Bridge<R>,
    bus: &ActionBus,
    book: &mut DispatchBook,
    action: &Action,
    now: Instant,
) -> ActionResult {
    let parsed: RetryArgs = match serde_json::from_value(action.args.clone()) {
        Ok(value) => value,
        Err(error) => {
            return failed(
                ErrorCode::InvalidArgument,
                format!("invalid dispatch_retry args: {error}"),
            );
        }
    };

    let Some(ticket) = book.tickets.get(&parsed.ticket_id).cloned() else {
        return failed(
            ErrorCode::TicketInvalid,
            format!("unknown retry ticket {}", parsed.ticket_id),
        );
    };
    if ticket.dispatch_id != parsed.dispatch_id {
        return failed(
            ErrorCode::TicketInvalid,
            "retry ticket does not belong to this dispatch",
        );
    }
    if ticket.is_expired_at(now) {
        return failed(ErrorCode::TicketInvalid, "retry ticket expired");
    }
    if ticket.requester != action.sender || ticket.effective_sender != action.effective_sender {
        return failed(
            ErrorCode::TicketInvalid,
            "retry ticket belongs to another sender",
        );
    }

    let Some(mut dispatch) = book.dispatches.get(&parsed.dispatch_id).cloned() else {
        return failed(
            ErrorCode::TicketInvalid,
            format!("dispatch {} missing", parsed.dispatch_id),
        );
    };
    let Some(mut ops) = book.ops.get(&parsed.dispatch_id).cloned() else {
        return failed(
            ErrorCode::TicketInvalid,
            format!("dispatch {} ops missing", parsed.dispatch_id),
        );
    };
    let Some(specs) = book.specs.get(&parsed.dispatch_id).cloned() else {
        return failed(
            ErrorCode::TicketInvalid,
            format!("dispatch {} specs missing", parsed.dispatch_id),
        );
    };

    let mut results: Vec<Value> = Vec::new();
    for op_index in &ticket.failed_ops {
        let index = *op_index as usize;
        let Some(op) = ops.get_mut(index) else {
            return failed(
                ErrorCode::TicketInvalid,
                format!("retry ticket references invalid op #{op_index}"),
            );
        };
        if op.status != DispatchOpStatus::Failed {
            continue;
        }
        let Some(spec) = specs.get(index) else {
            return failed(
                ErrorCode::TicketInvalid,
                format!("dispatch op #{op_index} spec missing"),
            );
        };
        let op_action = match spec.op_type {
            DispatchOpType::Message => synthesize_action(
                format!("dispatch-retry-op-{index}"),
                CCB_SEND,
                &dispatch.source_room_id,
                &ticket.requester,
                &ticket.effective_sender,
                &spec.room_id,
                json!({"content": spec.content.clone().unwrap_or(Value::Null)}),
            ),
            DispatchOpType::Tool => synthesize_action(
                format!("dispatch-retry-op-{index}"),
                spec.tool.as_deref().unwrap_or_default(),
                &dispatch.source_room_id,
                &ticket.requester,
                &ticket.effective_sender,
                &spec.room_id,
                spec.tool_args.clone(),
            ),
        };
        let result = execute_op(
            bridge,
            bus,
            &dispatch.source_room_id,
            &ticket.requester.sender_id,
            spec,
            &op_action,
        );
        match &result {
            Ok(value) => {
                op.status = DispatchOpStatus::Succeeded;
                results.push(json!({
                    "op_index": index,
                    "status": "succeeded",
                    "value": value,
                }));
            }
            Err(error) => {
                results.push(json!({
                    "op_index": index,
                    "status": "failed",
                    "error": error,
                }));
            }
        }
    }

    dispatch.status = summarize(&ops);
    let remaining_failed: Vec<u32> = ops
        .iter()
        .filter(|op| op.status == DispatchOpStatus::Failed)
        .map(|op| op.op_index)
        .collect();
    let ticket_value = if remaining_failed.is_empty() {
        book.tickets.remove(&parsed.ticket_id);
        None
    } else {
        let Some(stored) = book.tickets.get_mut(&parsed.ticket_id) else {
            return failed(ErrorCode::TicketInvalid, "retry ticket vanished");
        };
        stored.failed_ops = remaining_failed;
        Some(ticket_json(stored))
    };

    book.dispatches
        .insert(parsed.dispatch_id.clone(), dispatch.clone());
    book.ops.insert(parsed.dispatch_id, ops.clone());

    ActionResult::Succeeded {
        value: json!({
            "dispatch": dispatch,
            "ops": ops,
            "results": results,
            "retry_ticket": ticket_value,
        }),
    }
}
