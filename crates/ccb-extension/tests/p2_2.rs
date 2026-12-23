use ccb_core::bridge::Bridge;
use ccb_core::error::CoreError;
use ccb_core::memory::MemoryRepository;
use ccb_core::repository::Repository;
use ccb_extension::bootstrap::{PermissionConfig, PermissionMode};
use ccb_extension::bus::{ActionBus, ActionResult};
use ccb_extension::commands::{
    CommandContext, CommandEngine, CommandFn, CommandOutcome, CommandReply, ingest_with_commands,
    parse_command,
};
use ccb_extension::permission::PermissionService;
use ccb_extension::registry::{ToolFn, ToolRegistry};
use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::content::{quote_message_ids, text_content};
use ccb_proto::ids::*;
use ccb_proto::message::{DeliveryStatus, Message};
use ccb_proto::permission::{PermissionChars, ToolClass};
use ccb_proto::port::{InboundEnvelope, IngestOutcome};
use ccb_proto::room::{MergedRoom, Room, SenderRef};
use ccb_proto::tool::{ToolDescriptor, ToolLayer};
use serde_json::json;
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

fn room(id: &str, adapter: &str) -> Room {
    Room::new(RoomId::new(id), AdapterId::new(adapter))
}

fn merged(id: &str) -> MergedRoom {
    MergedRoom {
        id: MergedRoomId::new(id),
    }
}

fn envelope(room_id: &str, sender_id: &str, native_id: &str, text: &str) -> InboundEnvelope {
    InboundEnvelope {
        room_id: RoomId::new(room_id),
        sender_id: SenderId::new(sender_id),
        native_message_id: native_id.into(),
        content: text_content(text),
        reply_to_native_ids: Vec::new(),
        origin_bridge_id: None,
        sender_profile: None,
    }
}

fn bridge_with(rooms: &[&str]) -> Bridge<MemoryRepository> {
    let mut bridge = Bridge::new("bridge-1", MemoryRepository::new());
    for (i, r) in rooms.iter().enumerate() {
        bridge.register_room(room(r, &format!("adapter-{i}")));
    }
    bridge
}

fn link(bridge: &mut Bridge<MemoryRepository>, merged_id: &str, rooms: &[&str]) {
    bridge.register_merged_room(merged(merged_id));
    for r in rooms.iter().copied() {
        bridge
            .link_room(MergedRoomId::new(merged_id), RoomId::new(r))
            .unwrap();
    }
}

fn status_engine(counter: SharedCell<usize>, reply_text: &'static str) -> CommandEngine {
    let mut engine = CommandEngine::new();
    engine
        .register(
            "status",
            Box::new(CommandFn(move |ctx: &CommandContext<'_>| {
                counter.set(counter.get() + 1);
                Ok(CommandReply {
                    speaker: "tool:status".into(),
                    content: ccb_proto::content::text_content(format!(
                        "{} {}",
                        reply_text, ctx.command.raw_args
                    )),
                })
            })),
        )
        .unwrap();
    engine
}

#[test]
fn parse_command_shapes() {
    assert_eq!(
        parse_command(&ccb_proto::content::text_content("/status")).unwrap(),
        ccb_extension::commands::ParsedCommand {
            name: "status".into(),
            raw_args: String::new()
        }
    );
    assert_eq!(
        parse_command(&ccb_proto::content::text_content("/echo  hello world ")).unwrap(),
        ccb_extension::commands::ParsedCommand {
            name: "echo".into(),
            raw_args: "hello world".into()
        }
    );
    for non_command in [
        ccb_proto::content::text_content("/"),
        ccb_proto::content::text_content("hello"),
        ccb_proto::content::text_content(" /status"),
        ccb_proto::content::text_content("/ status"),
        json!({"content": "/status"}),
        json!(42),
    ] {
        assert!(parse_command(&non_command).is_none(), "{non_command}");
    }
}

#[test]
fn human_command_message_is_broadcast_and_reply_echoes_to_whole_domain_including_origin() {
    let mut bridge = bridge_with(&["P1", "P2", "P3"]);
    link(&mut bridge, "M", &["P1", "P2", "P3"]);

    let calls = SharedCell::new(0);
    let engine = status_engine(calls.clone(), "all good");

    let result = ingest_with_commands(
        &mut bridge,
        &engine,
        envelope("P1", "u1", "n1", "/status now"),
    )
    .unwrap();

    let instruction_id = match &result.ingest {
        IngestOutcome::Accepted { message_id } => message_id.clone(),
        other => panic!("expected accepted, got {other:?}"),
    };
    let reply_id = match &result.command {
        Some(CommandOutcome::Replied {
            command,
            message_id,
        }) => {
            assert_eq!(command, "status");
            message_id.clone()
        }
        other => panic!("expected replied, got {other:?}"),
    };
    assert_eq!(calls.get(), 1);

    // 指令消息本身照常入库并广播到其他房间（不含源房间）
    let instruction = bridge.repository().get_message(&instruction_id).unwrap();
    assert_eq!(
        instruction.content,
        ccb_proto::content::text_content("/status now")
    );
    let mut instruction_targets: Vec<_> = bridge
        .repository()
        .all_deliveries()
        .into_iter()
        .filter(|d| d.message_id == instruction_id)
        .map(|d| d.target_room_id)
        .collect();
    instruction_targets.sort();
    assert_eq!(
        instruction_targets,
        vec![RoomId::new("P2"), RoomId::new("P3")]
    );

    // 回复作为新 Message：reply_to 指向指令，speaker 为工具
    let reply = bridge.repository().get_message(&reply_id).unwrap();
    assert_eq!(
        quote_message_ids(&reply.content),
        vec![instruction_id.as_str().to_string()]
    );
    assert_eq!(reply.speaker, "tool:status");
    assert_eq!(
        reply.content,
        json!({
            "text": "all good now",
            "segments": [
                {"type": "quote", "message_id": instruction_id.as_str()},
                {"type": "text", "text": "all good now"}
            ]
        })
    );

    // 回复投递到 BroadCast 域，包含源房间 P1
    let mut reply_targets: Vec<_> = bridge
        .repository()
        .all_deliveries()
        .into_iter()
        .filter(|d| d.message_id == reply_id)
        .map(|d| d.target_room_id)
        .collect();
    reply_targets.sort();
    assert_eq!(
        reply_targets,
        vec![RoomId::new("P1"), RoomId::new("P2"), RoomId::new("P3")]
    );
    assert_eq!(
        bridge.repository().projections_for_message(&reply_id).len(),
        1
    );
}

#[test]
fn unmatched_command_is_still_ingested_and_broadcast_without_reply() {
    let mut bridge = bridge_with(&["P1", "P2"]);
    link(&mut bridge, "M", &["P1", "P2"]);
    let calls = SharedCell::new(0);
    let engine = status_engine(calls.clone(), "all good");

    let result =
        ingest_with_commands(&mut bridge, &engine, envelope("P1", "u1", "n1", "/nope")).unwrap();
    assert!(matches!(result.ingest, IngestOutcome::Accepted { .. }));
    assert!(result.command.is_none());
    assert_eq!(calls.get(), 0);
    assert_eq!(bridge.repository().all_deliveries().len(), 1);
    assert!(
        bridge
            .repository()
            .projections_for_message(match &result.ingest {
                IngestOutcome::Accepted { message_id } => message_id,
                _ => unreachable!(),
            })
            .len()
            == 1
    );
}

#[test]
fn ai_command_uses_same_path_and_reply_includes_source_agent_room() {
    let mut bridge = Bridge::new("bridge-1", MemoryRepository::new());
    bridge.register_room(room("qq:1", "onebot"));
    bridge.register_room(room("opencode:1", "acp"));
    link(&mut bridge, "M", &["qq:1", "opencode:1"]);

    let calls = SharedCell::new(0);
    let engine = status_engine(calls.clone(), "ok");
    let result = ingest_with_commands(
        &mut bridge,
        &engine,
        envelope("opencode:1", "agent", "n-agent-1", "/status"),
    )
    .unwrap();
    let instruction_id = match &result.ingest {
        IngestOutcome::Accepted { message_id } => message_id.clone(),
        other => panic!("{other:?}"),
    };
    assert!(matches!(
        result.command,
        Some(CommandOutcome::Replied { .. })
    ));
    assert_eq!(calls.get(), 1);

    // AI 指令消息本身落库 canonical 不变；投递记录只保留目标房间与状态
    let instruction = bridge.repository().get_message(&instruction_id).unwrap();
    assert_eq!(instruction.origin_room_id, RoomId::new("opencode:1"));
    assert_eq!(instruction.speaker, "agent");
    assert_eq!(
        instruction.content,
        ccb_proto::content::text_content("/status")
    );
    let qq_delivery = bridge
        .repository()
        .all_deliveries()
        .into_iter()
        .find(|d| d.message_id == instruction_id && d.target_room_id == RoomId::new("qq:1"))
        .unwrap();
    assert_eq!(
        qq_delivery.target_room_id,
        RoomId::new("qq:1"),
        "AI 指令应投递到 qq:1，呈现由适配器决定"
    );

    // 回复覆盖 agent 源房间与 QQ 房间
    let reply_id = match &result.command {
        Some(CommandOutcome::Replied { message_id, .. }) => message_id.clone(),
        _ => unreachable!(),
    };
    let mut reply_targets: Vec<_> = bridge
        .repository()
        .all_deliveries()
        .into_iter()
        .filter(|d| d.message_id == reply_id)
        .map(|d| d.target_room_id)
        .collect();
    reply_targets.sort();
    assert_eq!(
        reply_targets,
        vec![RoomId::new("opencode:1"), RoomId::new("qq:1")]
    );
}

#[test]
fn command_in_room_without_merged_room_replies_only_to_source_room() {
    let mut bridge = bridge_with(&["L1"]);
    let calls = SharedCell::new(0);
    let engine = status_engine(calls.clone(), "ok");

    let result =
        ingest_with_commands(&mut bridge, &engine, envelope("L1", "u1", "n1", "/status")).unwrap();
    let reply_id = match &result.command {
        Some(CommandOutcome::Replied { message_id, .. }) => message_id.clone(),
        other => panic!("{other:?}"),
    };
    let deliveries = bridge.repository().all_deliveries();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].message_id, reply_id);
    assert_eq!(deliveries[0].target_room_id, RoomId::new("L1"));
    assert_eq!(deliveries[0].status, DeliveryStatus::Pending);
}

#[test]
fn matching_uses_canonical_only_and_replies_are_not_rematched() {
    // 只有 canonical 内容参与指令匹配；适配器展示不可能在 core 内触发指令
    let mut bridge = bridge_with(&["P1", "P2"]);
    link(&mut bridge, "M", &["P1", "P2"]);
    let calls = SharedCell::new(0);
    let engine = status_engine(calls.clone(), "/status");

    let result =
        ingest_with_commands(&mut bridge, &engine, envelope("P1", "u1", "n1", "hello")).unwrap();
    assert!(result.command.is_none());
    assert_eq!(calls.get(), 0);

    // canonical "/status" 触发一次；回复内容仍是 "/status" 也不能被二次匹配
    let result =
        ingest_with_commands(&mut bridge, &engine, envelope("P1", "u1", "n2", "/status")).unwrap();
    assert!(matches!(
        result.command,
        Some(CommandOutcome::Replied { .. })
    ));
    assert_eq!(calls.get(), 1);
    // hello 投 P2(1) + 指令投 P2(1) + 回复投 P1,P2(2) = 4 条投递；没有 msg-4
    let deliveries = bridge.repository().all_deliveries();
    assert_eq!(deliveries.len(), 4);
    assert!(
        !deliveries
            .iter()
            .any(|d| d.message_id.as_str().ends_with("-msg-4"))
    );
}

#[test]
fn duplicate_ingest_does_not_reexecute_command() {
    let mut bridge = bridge_with(&["P1", "P2"]);
    link(&mut bridge, "M", &["P1", "P2"]);
    let calls = SharedCell::new(0);
    let engine = status_engine(calls.clone(), "ok");

    let first =
        ingest_with_commands(&mut bridge, &engine, envelope("P1", "u1", "n1", "/status")).unwrap();
    assert!(matches!(
        first.command,
        Some(CommandOutcome::Replied { .. })
    ));
    let second =
        ingest_with_commands(&mut bridge, &engine, envelope("P1", "u1", "n1", "/status")).unwrap();
    assert!(matches!(second.ingest, IngestOutcome::Duplicate { .. }));
    assert!(second.command.is_none());
    assert_eq!(calls.get(), 1);
}

#[test]
fn command_engine_registration_and_failure() {
    let mut engine = CommandEngine::new();
    engine
        .register(
            "boom",
            Box::new(CommandFn(|_ctx: &CommandContext<'_>| {
                Err(CoreError::new(
                    ccb_proto::error::ErrorCode::Internal,
                    "handler failed",
                ))
            })),
        )
        .unwrap();
    assert!(engine.has("boom"));
    assert!(
        engine
            .register(
                "boom",
                Box::new(CommandFn(|_: &CommandContext<'_>| unreachable!()))
            )
            .is_err()
    );
    for bad in ["", "a b", "/status", "a/b"] {
        assert!(
            engine
                .register(
                    bad,
                    Box::new(CommandFn(|_: &CommandContext<'_>| unreachable!()))
                )
                .is_err()
        );
    }

    let message = Message {
        id: MessageId::new("m1"),
        origin_room_id: RoomId::new("P1"),
        speaker: "u1".into(),
        content: text_content("/boom"),
        origin_bridge_id: None,
        native_message_id: None,
        origin_room_snapshot_id: None,
        sender_snapshot_id: None,
        ephemeral: false,
        removals: Vec::new(),
    };
    match engine.execute(&message) {
        Some(ccb_extension::commands::CommandExecution::Failed { command, error }) => {
            assert_eq!(command, "boom");
            assert_eq!(error.message, "handler failed");
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn direct_tool_call_result_goes_back_to_caller_not_into_rooms() {
    let mut bridge = bridge_with(&["P1", "P2"]);
    link(&mut bridge, "M", &["P1", "P2"]);

    let descriptor = ToolDescriptor {
        name: "ccb:ping".into(),
        plugin_id: PluginId::new("core"),
        layer: ToolLayer::Neutral,
        class_a_f: ToolClass::A,
        permission_chars: PermissionChars::default(),
        input_schema: json!({"type": "object"}),
        execution: json!({"kind": "builtin"}),
    };
    let mut registry = ToolRegistry::new();
    registry
        .register(
            descriptor,
            Box::new(ToolFn(|_action: &Action| Ok(json!({"pong": true})))),
        )
        .unwrap();
    let cfg = PermissionConfig {
        authority: None,
        mode: PermissionMode::Wide,
        fallback: Default::default(),
        strict: Default::default(),
        admins: vec![],
    };
    let mut bus = ActionBus::new(registry, PermissionService::new(cfg));
    let action = Action {
        id: ActionId::new("act-1"),
        action_type: "ccb:ping".into(),
        source_room_id: RoomId::new("P1"),
        sender: SenderRef::new(RoomId::new("P1"), SenderId::new("u1")),
        effective_sender: SenderRef::new(RoomId::new("P1"), SenderId::new("u1")),
        target_kind: TargetKind::Room,
        target_id: "P2".into(),
        args: json!({}),
        permission_chars: PermissionChars::default(),
        status: ActionStatus::Pending,
    };

    let result = bus.execute(action);
    assert_eq!(
        result,
        ActionResult::Succeeded {
            value: json!({"pong": true})
        }
    );
    // 直连工具调用只回调用方，不自动产生任何房间消息或投递
    assert!(bridge.repository().all_deliveries().is_empty());
    assert!(
        bridge
            .repository()
            .get_message(&MessageId::new("bridge-1-msg-1"))
            .is_none()
    );
}
