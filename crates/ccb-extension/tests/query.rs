use ccb_core::bridge::Bridge;
use ccb_core::memory::MemoryRepository;
use ccb_extension::bootstrap::{FallbackMode, PermissionConfig, PermissionMode, StrictConfig};
use ccb_extension::bus::{ActionBus, ActionResult};
use ccb_extension::permission::PermissionService;
use ccb_extension::query::CCB_QUERY_MESSAGES;
use ccb_extension::registry::ToolRegistry;
use ccb_extension::runtime::Runtime;
use ccb_extension::send::register_builtin_descriptors;
use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::*;
use ccb_proto::permission::{PermissionChars, ToolClass};
use ccb_proto::port::InboundEnvelope;
use ccb_proto::room::{MergedRoom, Room, SenderRef};
use ccb_proto::tool::ToolLayer;
use serde_json::{Value, json};

fn room(id: &str, adapter: &str) -> Room {
    Room::new(RoomId::new(id), AdapterId::new(adapter))
}

fn action(tool: &str, source: &str, who: &str, args: Value) -> Action {
    Action {
        id: ActionId::new("act-1"),
        action_type: tool.into(),
        source_room_id: RoomId::new(source),
        sender: SenderRef::new(RoomId::new(source), SenderId::new(who)),
        effective_sender: SenderRef::new(RoomId::new(source), SenderId::new(who)),
        target_kind: TargetKind::Room,
        target_id: source.into(),
        args,
        permission_chars: PermissionChars::default(),
        status: ActionStatus::Pending,
    }
}

fn bridge_with_messages(rooms: &[&str]) -> Bridge<MemoryRepository> {
    let mut bridge = Bridge::new("bridge-1", MemoryRepository::new());
    for (index, id) in rooms.iter().enumerate() {
        bridge.register_room(room(id, &format!("adapter-{index}")));
    }
    bridge.register_merged_room(MergedRoom {
        id: MergedRoomId::new("M1"),
    });
    for id in ["P1", "P2"] {
        bridge
            .link_room(MergedRoomId::new("M1"), RoomId::new(id))
            .unwrap();
    }
    bridge
        .ingest(InboundEnvelope {
            room_id: RoomId::new("P1"),
            sender_id: SenderId::new("alice"),
            native_message_id: "n1".into(),
            content: json!({"text": "hello history"}),
            reply_to_native_id: None,
            additional_reply_to_native_ids: Vec::new(),
            origin_bridge_id: None,
            sender_profile: None,
        })
        .unwrap();
    bridge
}

fn registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    register_builtin_descriptors(&mut registry).unwrap();
    registry
}

fn permission_config(mode: PermissionMode, allowlist: &[&str]) -> PermissionConfig {
    PermissionConfig {
        authority: None,
        mode,
        fallback: FallbackMode::Strict,
        strict: StrictConfig {
            allowlist: PermissionChars::from_iter(allowlist.iter().map(|s| s.to_string())),
        },
        admins: vec![],
    }
}

#[test]
fn query_tool_descriptor_exposes_read_permission_and_schema() {
    let registry = registry();
    let descriptor = registry.get(CCB_QUERY_MESSAGES).unwrap();
    assert_eq!(descriptor.layer, ToolLayer::Neutral);
    assert_eq!(descriptor.class_a_f, ToolClass::A);
    assert!(descriptor.permission_chars.contains("r"));
    assert_eq!(descriptor.permission_chars.0.len(), 1);
    assert_eq!(
        descriptor.input_schema["required"],
        json!(["merged_room_id"])
    );
    assert!(
        descriptor.input_schema["properties"]
            .get("filter")
            .is_some()
    );
}

#[test]
fn query_tool_returns_history_and_respects_scope() {
    let bridge = bridge_with_messages(&["P1", "P2", "P3"]);
    let bus = ActionBus::new(
        registry(),
        PermissionService::new(permission_config(PermissionMode::Wide, &[])),
    );
    let mut runtime = Runtime::new(bridge, bus);

    let result = runtime.call_tool(action(
        CCB_QUERY_MESSAGES,
        "P1",
        "alice",
        json!({"merged_room_id": "M1"}),
    ));
    let value = match result {
        ActionResult::Succeeded { value } => value,
        other => panic!("expected success, got {other:?}"),
    };
    assert_eq!(value["messages"].as_array().unwrap().len(), 1);
    assert_eq!(value["messages"][0]["seq"], json!(1));
    assert_eq!(
        value["messages"][0]["message"]["content"]["text"],
        json!("hello history")
    );
    assert_eq!(value["has_more"], json!(false));
    assert!(value["messages"][0].get("deliveries").is_none());
    assert_eq!(runtime.bus().permissions().journal().len(), 1);

    let denied_scope = runtime.call_tool(action(
        CCB_QUERY_MESSAGES,
        "P3",
        "outsider",
        json!({"merged_room_id": "M1"}),
    ));
    assert!(matches!(
        denied_scope,
        ActionResult::Failed {
            code: ErrorCode::RoomNotInMergedRoom,
            ..
        }
    ));

    let invalid = runtime.call_tool(action(
        CCB_QUERY_MESSAGES,
        "P1",
        "alice",
        json!({
            "merged_room_id": "M1",
            "filter": {"op": "eq", "field": "speaker", "value": "alice", "extra": true}
        }),
    ));
    assert!(matches!(
        invalid,
        ActionResult::Failed {
            code: ErrorCode::InvalidArgument,
            ..
        }
    ));

    let bad_limit = runtime.call_tool(action(
        CCB_QUERY_MESSAGES,
        "P1",
        "alice",
        json!({"merged_room_id": "M1", "limit": 0}),
    ));
    assert!(matches!(
        bad_limit,
        ActionResult::Failed {
            code: ErrorCode::InvalidArgument,
            ..
        }
    ));

    let nested = runtime.call_tool(action(
        CCB_QUERY_MESSAGES,
        "P1",
        "alice",
        json!({
            "merged_room_id": "M1",
            "filter": {
                "op": "and",
                "clauses": [
                    {"op": "or", "clauses": [
                        {"op": "eq", "field": "speaker", "value": "alice"},
                        {"op": "eq", "field": "speaker", "value": "bob"}
                    ]},
                    {"op": "not", "clause":
                        {"op": "contains", "field": "content.text", "value": "absent"}
                    }
                ]
            }
        }),
    ));
    let value = match nested {
        ActionResult::Succeeded { value } => value,
        other => panic!("expected success, got {other:?}"),
    };
    assert_eq!(value["messages"].as_array().unwrap().len(), 1);
}

#[test]
fn strict_mode_requires_read_permission_char() {
    let mut runtime = Runtime::new(
        bridge_with_messages(&["P1", "P2"]),
        ActionBus::new(
            registry(),
            PermissionService::new(permission_config(PermissionMode::Strict, &["s"])),
        ),
    );
    let denied = runtime.call_tool(action(
        CCB_QUERY_MESSAGES,
        "P1",
        "alice",
        json!({"merged_room_id": "M1"}),
    ));
    assert!(matches!(denied, ActionResult::Denied { .. }));

    let mut runtime = Runtime::new(
        bridge_with_messages(&["P1", "P2"]),
        ActionBus::new(
            registry(),
            PermissionService::new(permission_config(PermissionMode::Strict, &["r"])),
        ),
    );
    let allowed = runtime.call_tool(action(
        CCB_QUERY_MESSAGES,
        "P1",
        "alice",
        json!({"merged_room_id": "M1"}),
    ));
    match allowed {
        ActionResult::Succeeded { value } => {
            assert_eq!(value["messages"].as_array().unwrap().len(), 1);
        }
        other => panic!("expected success, got {other:?}"),
    }
}
