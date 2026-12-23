use ccb_core::bridge::Bridge;
use ccb_core::error::CoreError;
use ccb_core::memory::MemoryRepository;
use ccb_core::repository::Repository;
use ccb_extension::bootstrap::{FallbackMode, PermissionConfig, PermissionMode, StrictConfig};
use ccb_extension::bus::{ActionBus, ActionResult};
use ccb_extension::commands::{CommandContext, CommandEngine, CommandFn, CommandReply};
use ccb_extension::dispatch::DEFAULT_RETRY_TTL_SECS;
use ccb_extension::permission::{PermissionPlugin, PermissionService};
use ccb_extension::registry::{ToolFn, ToolRegistry};
use ccb_extension::runtime::Runtime;
use ccb_extension::send::{
    CCB_DISPATCH, CCB_DISPATCH_RETRY, CCB_RETRY_DELIVERY, CCB_SEND, register_builtin_descriptors,
};
use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::content::quote_message_ids;
use ccb_proto::dispatch::DispatchStatus;
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::*;
use ccb_proto::message::DeliveryStatus;
use ccb_proto::permission::{PermissionChars, PermissionRequest, ToolClass, Verdict};
use ccb_proto::port::DeliverOutcome;
use ccb_proto::room::{MergedRoom, Room, SenderRef};
use ccb_proto::tool::{ToolDescriptor, ToolLayer};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
struct SharedCell<T>(Arc<Mutex<T>>);
impl<T: Copy> SharedCell<T> {
    fn new(value: T) -> Self {
        Self(Arc::new(Mutex::new(value)))
    }
    fn get(&self) -> T {
        *self.0.lock().unwrap()
    }
    fn set(&self, value: T) {
        *self.0.lock().unwrap() = value;
    }
}
use std::time::{Duration, Instant};

fn room(id: &str, adapter: &str) -> Room {
    Room::new(RoomId::new(id), AdapterId::new(adapter))
}

fn room_with_tools(id: &str, tools: &[&str]) -> Room {
    let mut room = room(id, "fake");
    room.capabilities.insert("tools".into(), json!(tools));
    room
}

fn wide_config() -> PermissionConfig {
    PermissionConfig {
        authority: None,
        mode: PermissionMode::Wide,
        fallback: FallbackMode::Strict,
        strict: StrictConfig::default(),
        admins: vec![],
    }
}

fn sender(room: &str, sender: &str) -> SenderRef {
    SenderRef::new(RoomId::new(room), SenderId::new(sender))
}

fn descriptor(name: &str, layer: ToolLayer, chars: &[&str]) -> ToolDescriptor {
    ToolDescriptor {
        name: name.into(),
        plugin_id: PluginId::new("core"),
        layer,
        class_a_f: ToolClass::A,
        permission_chars: PermissionChars::from_iter(chars.iter().map(|s| s.to_string())),
        input_schema: json!({"type": "object"}),
        execution: json!({"kind": "builtin"}),
    }
}

fn action(
    id: &str,
    tool: &str,
    source: &str,
    who: &str,
    target_kind: TargetKind,
    target_id: &str,
    args: Value,
) -> Action {
    Action {
        id: ActionId::new(id),
        action_type: tool.into(),
        source_room_id: RoomId::new(source),
        sender: sender(source, who),
        effective_sender: sender(source, who),
        target_kind,
        target_id: target_id.into(),
        args,
        permission_chars: PermissionChars::default(),
        status: ActionStatus::Pending,
    }
}

fn register_rooms(bridge: &mut Bridge<MemoryRepository>, rooms: Vec<Room>) {
    for room in rooms {
        bridge.register_room(room);
    }
}

fn link(bridge: &mut Bridge<MemoryRepository>, merged_id: &str, rooms: &[&str]) {
    bridge.register_merged_room(MergedRoom {
        id: MergedRoomId::new(merged_id),
    });
    for r in rooms.iter().copied() {
        bridge
            .link_room(MergedRoomId::new(merged_id), RoomId::new(r))
            .unwrap();
    }
}

fn bridge_with(rooms: Vec<Room>) -> Bridge<MemoryRepository> {
    let mut bridge = Bridge::new("bridge-1", MemoryRepository::new());
    register_rooms(&mut bridge, rooms);
    bridge
}

fn bus_with(permissions: PermissionService) -> ActionBus {
    let mut registry = ToolRegistry::new();
    register_builtin_descriptors(&mut registry).unwrap();
    ActionBus::new(registry, permissions)
}

fn runtime_wide(rooms: Vec<Room>, links: &[&str]) -> Runtime<MemoryRepository> {
    let mut bridge = bridge_with(rooms);
    link(&mut bridge, "M", links);
    Runtime::new(bridge, bus_with(PermissionService::new(wide_config())))
}

struct DenyTool {
    tool: String,
}

impl PermissionPlugin for DenyTool {
    fn evaluate(&self, request: &PermissionRequest) -> Result<Verdict, String> {
        if request.tool == self.tool {
            Ok(Verdict::Deny)
        } else {
            Ok(Verdict::Allow)
        }
    }
}

fn succeeded_value(result: ActionResult) -> Value {
    match result {
        ActionResult::Succeeded { value } => value,
        other => panic!("expected succeeded, got {other:?}"),
    }
}

#[test]
fn ccb_send_broadcasts_from_source_room_and_enters_history() {
    let mut runtime = runtime_wide(
        vec![room("P1", "a1"), room("P2", "a2"), room("P3", "a3")],
        &["P1", "P2", "P3"],
    );
    let result = runtime.call_tool(action(
        "act-1",
        CCB_SEND,
        "P1",
        "u1",
        TargetKind::Room,
        "P3",
        json!({"content": ccb_proto::content::text_content("hello")}),
    ));
    let value = succeeded_value(result);
    let message_id = MessageId::new(value["message_id"].as_str().unwrap());

    let message = runtime
        .bridge()
        .repository()
        .get_message(&message_id)
        .unwrap();
    assert_eq!(message.origin_room_id, RoomId::new("P1"));
    assert_eq!(message.speaker, "u1");
    assert_eq!(message.content, ccb_proto::content::text_content("hello"));

    let projections = runtime
        .bridge()
        .repository()
        .projections_for_message(&message_id);
    assert_eq!(projections.len(), 1);
    assert_eq!(projections[0].merged_room_id, MergedRoomId::new("M"));
    assert_eq!(projections[0].seq, 1);

    let mut targets: Vec<_> = runtime
        .bridge()
        .repository()
        .all_deliveries()
        .into_iter()
        .filter(|d| d.message_id == message_id)
        .map(|d| d.target_room_id)
        .collect();
    targets.sort();
    assert_eq!(targets, vec![RoomId::new("P2"), RoomId::new("P3")]);
    assert_eq!(runtime.bus().permissions().journal().len(), 1);
}

#[test]
fn ccb_send_projects_to_all_source_memberships_and_never_delivers_to_source() {
    let mut runtime = runtime_wide(
        vec![
            room("P1", "a1"),
            room("P2", "a2"),
            room("P3", "a3"),
            room("P4", "a4"),
            room("A", "a5"),
        ],
        &["P1", "P2", "P3"],
    );
    link(runtime.bridge_mut(), "M2", &["P1", "P3", "P4"]);

    let result = runtime.call_tool(action(
        "act-1",
        CCB_SEND,
        "P1",
        "u1",
        TargetKind::MergedRoom,
        "M2",
        json!({"content": ccb_proto::content::text_content("overlap")}),
    ));
    let message_id = MessageId::new(succeeded_value(result)["message_id"].as_str().unwrap());

    let projections = runtime
        .bridge()
        .repository()
        .projections_for_message(&message_id);
    let mut projected: Vec<_> = projections
        .iter()
        .map(|p| (p.merged_room_id.as_str(), p.seq))
        .collect();
    projected.sort();
    assert_eq!(projected, vec![("M", 1), ("M2", 1)]);

    let mut targets: Vec<_> = runtime
        .bridge()
        .repository()
        .all_deliveries()
        .into_iter()
        .filter(|d| d.message_id == message_id)
        .map(|d| d.target_room_id)
        .collect();
    targets.sort();
    assert_eq!(
        targets,
        vec![RoomId::new("P2"), RoomId::new("P3"), RoomId::new("P4")]
    );

    // 源房间不在任何 MergedRoom：保留 canonical 消息，但不投影、不投递。
    let result = runtime.call_tool(action(
        "act-2",
        CCB_SEND,
        "A",
        "agent-a",
        TargetKind::MergedRoom,
        "M",
        json!({"content": ccb_proto::content::text_content("outside")}),
    ));
    let message_id = MessageId::new(succeeded_value(result)["message_id"].as_str().unwrap());
    assert!(
        runtime
            .bridge()
            .repository()
            .projections_for_message(&message_id)
            .is_empty()
    );
    assert!(
        runtime
            .bridge()
            .repository()
            .all_deliveries()
            .into_iter()
            .all(|d| d.message_id != message_id)
    );
    assert!(
        runtime
            .bridge()
            .repository()
            .get_message(&message_id)
            .is_some()
    );
}

#[test]
fn ccb_send_rejects_legacy_target_args() {
    let mut runtime = runtime_wide(vec![room("P1", "a1"), room("P2", "a2")], &["P1", "P2"]);
    let result = runtime.call_tool(action(
        "act-1",
        CCB_SEND,
        "P1",
        "u1",
        TargetKind::MergedRoom,
        "M",
        json!({
            "target_kind": "merged_room",
            "target_id": "M",
            "content": ccb_proto::content::text_content("nope")
        }),
    ));
    assert!(matches!(
        result,
        ActionResult::Failed {
            code: ErrorCode::InvalidArgument,
            ..
        }
    ));
    assert!(runtime.bridge().repository().all_deliveries().is_empty());
}

#[test]
fn ccb_send_permission_denied_writes_nothing() {
    let mut bridge = bridge_with(vec![room("P1", "a1"), room("P2", "a2")]);
    link(&mut bridge, "M", &["P1", "P2"]);
    let config = PermissionConfig {
        authority: None,
        mode: PermissionMode::Strict,
        fallback: FallbackMode::Strict,
        strict: StrictConfig::default(),
        admins: vec![],
    };
    let mut runtime = Runtime::new(bridge, bus_with(PermissionService::new(config)));
    let result = runtime.call_tool(action(
        "act-1",
        CCB_SEND,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"content": ccb_proto::content::text_content("nope")}),
    ));
    assert!(matches!(result, ActionResult::Denied { .. }));
    assert!(runtime.bridge().repository().all_deliveries().is_empty());
    assert_eq!(runtime.bus().permissions().journal().len(), 1);
}

fn dispatch_runtime() -> Runtime<MemoryRepository> {
    runtime_wide(
        vec![
            room("P1", "a1"),
            room("P2", "a2"),
            room_with_tools("P3", &["qq:poke"]),
        ],
        &["P1", "P2", "P3"],
    )
}

fn dispatch_action(ops: Value) -> Action {
    action(
        "act-dispatch",
        CCB_DISPATCH,
        "P1",
        "u1",
        TargetKind::MergedRoom,
        "M",
        json!({"merged_room_id": "M", "ops": ops}),
    )
}

#[test]
fn dispatch_prevalidation_rejects_whole_batch_with_zero_sends() {
    let calls = SharedCell::new(0);
    let calls_for_tool = calls.clone();
    let mut runtime = dispatch_runtime();
    runtime
        .bus_mut()
        .registry_mut()
        .register(
            descriptor("qq:poke", ToolLayer::Curated, &["p"]),
            Box::new(ToolFn(move |_action: &Action| {
                calls_for_tool.set(calls_for_tool.get() + 1);
                Ok(json!({"poked": true}))
            })),
        )
        .unwrap();

    // 覆盖缺失：只写 P2，缺 P3
    let result = runtime.call_tool(dispatch_action(json!([
        {"room_id": "P2", "op_type": "message", "args": {"content": ccb_proto::content::text_content("only p2")}}
    ])));
    assert!(matches!(
        result,
        ActionResult::Failed {
            code: ErrorCode::InvalidArgument,
            ..
        }
    ));
    assert!(runtime.bridge().repository().all_deliveries().is_empty());
    assert_eq!(calls.get(), 0);
    assert!(
        runtime
            .dispatches()
            .dispatch(&DispatchId::new("dispatch-1"))
            .is_none()
    );

    // schema：message op 缺 content
    let result = runtime.call_tool(dispatch_action(json!([
        {"room_id": "P2", "op_type": "message", "args": {}},
        {"room_id": "P3", "op_type": "message", "args": {"content": ccb_proto::content::text_content("ok")}}
    ])));
    assert!(matches!(
        result,
        ActionResult::Failed {
            code: ErrorCode::InvalidArgument,
            ..
        }
    ));
    assert!(runtime.bridge().repository().all_deliveries().is_empty());

    // 覆盖外的房间
    let result = runtime.call_tool(dispatch_action(json!([
        {"room_id": "P2", "op_type": "message", "args": {"content": ccb_proto::content::text_content("a")}},
        {"room_id": "P3", "op_type": "message", "args": {"content": ccb_proto::content::text_content("b")}},
        {"room_id": "P9", "op_type": "message", "args": {"content": ccb_proto::content::text_content("c")}}
    ])));
    assert!(matches!(
        result,
        ActionResult::Failed {
            code: ErrorCode::InvalidArgument,
            ..
        }
    ));
    assert!(runtime.bridge().repository().all_deliveries().is_empty());

    // capability：房间未声明该工具
    runtime
        .bridge_mut()
        .register_room(room_with_tools("P3", &[]));
    let result = runtime.call_tool(dispatch_action(json!([
        {"room_id": "P2", "op_type": "message", "args": {"content": ccb_proto::content::text_content("a")}},
        {"room_id": "P3", "op_type": "tool", "args": {"tool": "qq:poke", "args": {}}}
    ])));
    assert!(matches!(
        result,
        ActionResult::Failed {
            code: ErrorCode::CapabilityUnsupported,
            ..
        }
    ));
    assert!(runtime.bridge().repository().all_deliveries().is_empty());
    assert_eq!(calls.get(), 0);

    // 权限预校验：外层 ccb:dispatch 放行，但 op 的 qq:poke 被拒 -> 整批拒绝零发送
    let mut bridge = bridge_with(vec![
        room("P1", "a1"),
        room("P2", "a2"),
        room_with_tools("P3", &["qq:poke"]),
    ]);
    link(&mut bridge, "M", &["P1", "P2", "P3"]);
    let mut registry = ToolRegistry::new();
    register_builtin_descriptors(&mut registry).unwrap();
    let calls_for_permission = calls.clone();
    registry
        .register(
            descriptor("qq:poke", ToolLayer::Curated, &["p"]),
            Box::new(ToolFn(move |_action: &Action| {
                calls_for_permission.set(calls_for_permission.get() + 1);
                Ok(json!({"poked": true}))
            })),
        )
        .unwrap();
    let config = PermissionConfig {
        authority: Some(PluginId::new("test.permission")),
        mode: PermissionMode::Plugin,
        fallback: FallbackMode::Strict,
        strict: StrictConfig::default(),
        admins: vec![],
    };
    let mut runtime = Runtime::new(
        bridge,
        ActionBus::new(
            registry,
            PermissionService::with_plugin(
                config,
                Box::new(DenyTool {
                    tool: "qq:poke".into(),
                }),
            ),
        ),
    );
    let result = runtime.call_tool(dispatch_action(json!([
        {"room_id": "P2", "op_type": "message", "args": {"content": ccb_proto::content::text_content("a")}},
        {"room_id": "P3", "op_type": "tool", "args": {"tool": "qq:poke", "args": {}}}
    ])));
    assert!(matches!(result, ActionResult::Denied { .. }));
    assert!(runtime.bridge().repository().all_deliveries().is_empty());
    assert_eq!(calls.get(), 0);
    assert!(
        runtime
            .dispatches()
            .dispatch(&DispatchId::new("dispatch-1"))
            .is_none()
    );
}

#[test]
fn dispatch_partial_failure_and_retry_only_failed_ops() {
    let calls = SharedCell::new(0);
    let calls_for_tool = calls.clone();
    let mut runtime = dispatch_runtime();
    runtime
        .bus_mut()
        .registry_mut()
        .register(
            descriptor("qq:poke", ToolLayer::Curated, &["p"]),
            Box::new(ToolFn(move |_action: &Action| {
                let n = calls_for_tool.get() + 1;
                calls_for_tool.set(n);
                if n == 1 {
                    Err(CoreError::new(ErrorCode::Internal, "temporary failure"))
                } else {
                    Ok(json!({"poked": true}))
                }
            })),
        )
        .unwrap();

    let t0 = Instant::now();
    let result = runtime.call_tool_at(
        dispatch_action(json!([
            {"room_id": "P2", "op_type": "message", "args": {"content": ccb_proto::content::text_content("hi p2")}},
            {"room_id": "P3", "op_type": "tool", "args": {"tool": "qq:poke", "args": {"target": "x"}}}
        ])),
        t0,
    );
    let value = succeeded_value(result);
    assert_eq!(value["dispatch"]["status"], "partially_failed");
    assert_eq!(value["ops"][0]["status"], "succeeded");
    assert_eq!(value["ops"][1]["status"], "failed");
    assert_eq!(
        value["retry_ticket"]["ttl_secs"],
        json!(DEFAULT_RETRY_TTL_SECS)
    );
    assert_eq!(value["retry_ticket"]["failed_ops"], json!([1]));
    let dispatch_id = DispatchId::new(value["dispatch"]["id"].as_str().unwrap());
    let ticket_id = TicketId::new(value["retry_ticket"]["ticket_id"].as_str().unwrap());

    // 成功的 P2 message op 已投递；目标房间 op 不进集合历史
    let deliveries = runtime.bridge().repository().all_deliveries();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].target_room_id, RoomId::new("P2"));
    let message_id = deliveries[0].message_id.clone();
    assert_eq!(
        runtime
            .bridge()
            .repository()
            .get_message(&message_id)
            .unwrap()
            .content,
        ccb_proto::content::text_content("hi p2")
    );
    assert!(
        runtime
            .bridge()
            .repository()
            .projections_for_message(&message_id)
            .is_empty()
    );
    assert_eq!(calls.get(), 1);
    // outer ccb:dispatch + message op(cbb:send) + tool op(qq:poke)
    assert_eq!(runtime.bus().permissions().journal().len(), 3);

    let retry = action(
        "act-retry",
        CCB_DISPATCH_RETRY,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"dispatch_id": dispatch_id.as_str(), "ticket_id": ticket_id.as_str()}),
    );
    let result = runtime.call_tool_at(retry, t0 + Duration::from_secs(1));
    let value = succeeded_value(result);
    assert_eq!(value["dispatch"]["status"], "succeeded");
    assert_eq!(value["results"].as_array().unwrap().len(), 1);
    assert_eq!(value["results"][0]["op_index"], 1);
    assert!(value["retry_ticket"].is_null());

    // 只补失败 op：tool 第二次执行；P2 不重发
    assert_eq!(calls.get(), 2);
    assert_eq!(runtime.bridge().repository().all_deliveries().len(), 1);
    assert_eq!(
        runtime.dispatches().dispatch(&dispatch_id).unwrap().status,
        DispatchStatus::Succeeded
    );
    assert!(runtime.dispatches().ticket(&ticket_id).is_none());
}

#[test]
fn dispatch_retry_ticket_checks_sender_expiry_and_is_consumed() {
    let calls = SharedCell::new(0);
    let calls_for_tool = calls.clone();
    let mut runtime = dispatch_runtime();
    runtime
        .bus_mut()
        .registry_mut()
        .register(
            descriptor("qq:poke", ToolLayer::Curated, &["p"]),
            Box::new(ToolFn(move |_action: &Action| {
                let n = calls_for_tool.get() + 1;
                calls_for_tool.set(n);
                if n == 1 {
                    Err(CoreError::new(ErrorCode::Internal, "temporary failure"))
                } else {
                    Ok(json!({"poked": true}))
                }
            })),
        )
        .unwrap();

    let t0 = Instant::now();
    let value = succeeded_value(runtime.call_tool_at(
        dispatch_action(json!([
            {"room_id": "P2", "op_type": "message", "args": {"content": ccb_proto::content::text_content("hi p2")}},
            {"room_id": "P3", "op_type": "tool", "args": {"tool": "qq:poke", "args": {}}}
        ])),
        t0,
    ));
    let dispatch_id = DispatchId::new(value["dispatch"]["id"].as_str().unwrap());
    let ticket_id = TicketId::new(value["retry_ticket"]["ticket_id"].as_str().unwrap());
    let retry_args = json!({"dispatch_id": dispatch_id.as_str(), "ticket_id": ticket_id.as_str()});

    // 别的发送人不能使用该票据
    let wrong_sender = action(
        "act-retry-wrong",
        CCB_DISPATCH_RETRY,
        "P1",
        "u2",
        TargetKind::Room,
        "P2",
        retry_args.clone(),
    );
    let result = runtime.call_tool_at(wrong_sender, t0 + Duration::from_secs(1));
    assert!(matches!(
        result,
        ActionResult::Failed {
            code: ErrorCode::TicketInvalid,
            ..
        }
    ));
    assert_eq!(calls.get(), 1);

    // 过期
    let expired = action(
        "act-retry-expired",
        CCB_DISPATCH_RETRY,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        retry_args.clone(),
    );
    let result = runtime.call_tool_at(
        expired,
        t0 + Duration::from_secs(DEFAULT_RETRY_TTL_SECS + 1),
    );
    assert!(matches!(
        result,
        ActionResult::Failed {
            code: ErrorCode::TicketInvalid,
            ..
        }
    ));
    assert_eq!(calls.get(), 1);

    // 正确重试一次成功后票据被消费
    let retry = action(
        "act-retry",
        CCB_DISPATCH_RETRY,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        retry_args.clone(),
    );
    let result = runtime.call_tool_at(retry, t0 + Duration::from_secs(1));
    assert!(matches!(result, ActionResult::Succeeded { .. }));
    assert_eq!(calls.get(), 2);
    assert!(runtime.dispatches().ticket(&ticket_id).is_none());

    // 已消费的票据不能再用
    let replay = action(
        "act-retry-replay",
        CCB_DISPATCH_RETRY,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        retry_args,
    );
    let result = runtime.call_tool_at(replay, t0 + Duration::from_secs(2));
    assert!(matches!(
        result,
        ActionResult::Failed {
            code: ErrorCode::TicketInvalid,
            ..
        }
    ));
    assert_eq!(calls.get(), 2);
    assert_eq!(runtime.bridge().repository().all_deliveries().len(), 1);
}

#[test]
fn ccb_retry_delivery_requeues_only_unknown_delivery() {
    let mut runtime = runtime_wide(vec![room("P1", "a1"), room("P2", "a2")], &["P1", "P2"]);
    let sent = succeeded_value(runtime.call_tool(action(
        "act-send",
        CCB_SEND,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"content": ccb_proto::content::text_content("hello")}),
    )));
    let message_id = sent["message_id"].as_str().unwrap().to_string();

    let report = runtime
        .bridge_mut()
        .flush_outbox(|_, _| {
            Ok(DeliverOutcome::Unknown {
                error: Some("ack lost".into()),
            })
        })
        .unwrap();
    assert_eq!(report.unknown, 1);
    let delivery = runtime
        .bridge()
        .repository()
        .all_deliveries()
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(delivery.status, DeliveryStatus::Unknown);

    let retry_args = json!({"message_id": message_id, "target_room_id": "P2"});
    let value = succeeded_value(runtime.call_tool(action(
        "act-retry",
        CCB_RETRY_DELIVERY,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        retry_args.clone(),
    )));
    assert_eq!(value["delivery"]["status"], "pending");
    assert_eq!(value["delivery"]["error"], serde_json::Value::Null);
    assert_eq!(runtime.bus().permissions().journal().len(), 2);

    let conflict = runtime.call_tool(action(
        "act-retry-again",
        CCB_RETRY_DELIVERY,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        retry_args.clone(),
    ));
    assert!(matches!(
        conflict,
        ActionResult::Failed {
            code: ErrorCode::Conflict,
            ..
        }
    ));

    let report = runtime
        .bridge_mut()
        .flush_outbox(|_, _| {
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec!["native-retry".into()]),
            })
        })
        .unwrap();
    assert_eq!(report.attempted, 1);
    assert_eq!(report.sent, 1);
    let delivery = runtime
        .bridge()
        .repository()
        .all_deliveries()
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(delivery.status, DeliveryStatus::Sent);
    assert_eq!(delivery.native_ids(), vec!["native-retry"]);

    let bad_args = runtime.call_tool(action(
        "act-retry-bad",
        CCB_RETRY_DELIVERY,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"message_id": message_id}),
    ));
    assert!(matches!(
        bad_args,
        ActionResult::Failed {
            code: ErrorCode::InvalidArgument,
            ..
        }
    ));
}

#[test]
fn ccb_send_command_message_executes_once_and_replies_to_broadcast_domain() {
    let mut runtime = runtime_wide(
        vec![room("agent:doubao/new-1", "acp"), room("P1", "a1")],
        &["agent:doubao/new-1", "P1"],
    );
    let calls = SharedCell::new(0usize);
    let mut engine = CommandEngine::new();
    let counter = calls.clone();
    engine
        .register(
            "status",
            Box::new(CommandFn(move |ctx: &CommandContext<'_>| {
                counter.set(counter.get() + 1);
                Ok(CommandReply {
                    speaker: "tool:status".into(),
                    content: ccb_proto::content::text_content(format!(
                        "all good {}",
                        ctx.command.raw_args
                    )),
                })
            })),
        )
        .unwrap();
    runtime.set_command_engine(engine);

    let result = runtime.call_tool(action(
        "act-send-command",
        CCB_SEND,
        "agent:doubao/new-1",
        "doubao",
        TargetKind::MergedRoom,
        "M",
        json!({"content": ccb_proto::content::text_content("/status now")}),
    ));
    let value = succeeded_value(result);
    assert_eq!(calls.get(), 1);
    assert_eq!(value["command"]["status"], "replied");
    assert_eq!(value["command"]["command"], "status");
    let instruction_id = MessageId::new(value["message_id"].as_str().unwrap());
    let reply_id = MessageId::new(value["command"]["reply_message_id"].as_str().unwrap());

    let instruction = runtime
        .bridge()
        .repository()
        .get_message(&instruction_id)
        .unwrap();
    assert_eq!(
        instruction.origin_room_id,
        RoomId::new("agent:doubao/new-1")
    );
    assert_eq!(
        instruction.content,
        ccb_proto::content::text_content("/status now")
    );
    assert_eq!(
        runtime
            .bridge()
            .repository()
            .projections_for_message(&instruction_id)
            .len(),
        1
    );
    let instruction_targets: Vec<_> = runtime
        .bridge()
        .repository()
        .all_deliveries()
        .into_iter()
        .filter(|d| d.message_id == instruction_id)
        .map(|d| d.target_room_id)
        .collect();
    assert_eq!(instruction_targets, vec![RoomId::new("P1")]);

    let reply = runtime
        .bridge()
        .repository()
        .get_message(&reply_id)
        .unwrap();
    assert_eq!(reply.speaker, "tool:status");
    assert_eq!(
        quote_message_ids(&reply.content),
        vec![instruction_id.as_str().to_string()]
    );
    assert_eq!(
        runtime
            .bridge()
            .repository()
            .projections_for_message(&reply_id)
            .len(),
        1
    );
    let mut reply_targets: Vec<_> = runtime
        .bridge()
        .repository()
        .all_deliveries()
        .into_iter()
        .filter(|d| d.message_id == reply_id)
        .map(|d| d.target_room_id)
        .collect();
    reply_targets.sort();
    assert_eq!(
        reply_targets,
        vec![RoomId::new("P1"), RoomId::new("agent:doubao/new-1")]
    );
    assert_eq!(calls.get(), 1);
}
