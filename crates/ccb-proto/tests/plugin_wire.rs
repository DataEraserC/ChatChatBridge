use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::ids::{ActionId, PluginId, RequestId, RoomId, SenderId};
use ccb_proto::permission::{
    Approval, ApprovalSnapshot, ApprovalStatus, PermissionChars, PermissionRequest, ToolClass,
    Verdict,
};
use ccb_proto::plugin::{ApprovalPolicy, PluginCapability, PluginManifest, PluginTransport};
use ccb_proto::plugin_wire::{HostToPlugin, PLUGIN_WIRE_VERSION, PluginResult, PluginToHost};
use ccb_proto::room::SenderRef;
use serde_json::json;
use std::collections::BTreeSet;

fn roundtrip<T>(message: &T) -> T
where
    T: serde::Serialize + for<'de> serde::Deserialize<'de>,
{
    let text = serde_json::to_string(message).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn sender(room: &str, sender: &str) -> SenderRef {
    SenderRef::new(RoomId::new(room), SenderId::new(sender))
}

#[test]
fn plugin_wire_messages_round_trip() {
    let manifest = PluginManifest {
        id: PluginId::new("official.permission"),
        name: "Permission".into(),
        version: "0.1.0".into(),
        capabilities: BTreeSet::from([PluginCapability::Permission]),
        transport: PluginTransport::StdioJson,
        tools: Vec::new(),
        config_schema: None,
    };
    let to_host = PluginToHost::Manifest {
        version: PLUGIN_WIRE_VERSION,
        manifest: manifest.clone(),
    };
    assert_eq!(roundtrip(&to_host), to_host);

    let request = PermissionRequest {
        id: RequestId::new("req-1"),
        action_id: ActionId::new("act-1"),
        requester: sender("P1", "u1"),
        effective_sender: sender("P1", "u1"),
        source_room_id: RoomId::new("P1"),
        tool: "ccb:send".into(),
        args: json!({"text": "hi"}),
        class_a_f: ToolClass::B,
        permission_chars: PermissionChars::from_iter(["s".to_string()]),
    };
    let evaluate = HostToPlugin::EvaluatePermission {
        request_id: 7,
        request: request.clone(),
    };
    assert_eq!(roundtrip(&evaluate), evaluate);

    let approval = Approval {
        id: ccb_proto::ids::ApprovalId::new("approval-1"),
        request_id: request.id.clone(),
        status: ApprovalStatus::Pending,
        requester: request.requester.clone(),
        effective_sender: request.effective_sender.clone(),
        approver: sender("P2", "admin"),
        ttl: 300,
        ticket_id: ccb_proto::ids::TicketId::new("ticket-1"),
        snapshot: ApprovalSnapshot::from_request(&request),
    };
    let validate = HostToPlugin::ValidateApprover {
        request_id: 8,
        approval: approval.clone(),
        approver: sender("P2", "admin"),
    };
    assert_eq!(roundtrip(&validate), validate);

    let action = Action {
        id: ActionId::new("act-2"),
        action_type: "fixture:echo".into(),
        source_room_id: RoomId::new("P1"),
        sender: sender("P1", "u1"),
        effective_sender: sender("P1", "u1"),
        target_kind: TargetKind::Room,
        target_id: "P1".into(),
        args: json!({"x": 1}),
        permission_chars: PermissionChars::default(),
        status: ActionStatus::Pending,
    };
    let call = HostToPlugin::CallTool {
        request_id: 9,
        action,
    };
    assert_eq!(roundtrip(&call), call);

    let result = PluginToHost::EvaluatePermissionResult {
        request_id: 7,
        result: PluginResult::Ok {
            value: Verdict::Allow,
        },
    };
    assert_eq!(roundtrip(&result), result);
    let approval_result = PluginToHost::RequestApprovalResult {
        request_id: 8,
        result: PluginResult::Ok {
            value: ApprovalPolicy::Pending {
                approver: sender("P2", "admin"),
            },
        },
    };
    assert_eq!(roundtrip(&approval_result), approval_result);
}

#[test]
fn plugin_wire_is_tagged_and_strict() {
    let value = serde_json::to_value(PluginToHost::Manifest {
        version: PLUGIN_WIRE_VERSION,
        manifest: PluginManifest {
            id: PluginId::new("p"),
            name: "P".into(),
            version: "1".into(),
            capabilities: BTreeSet::from([PluginCapability::Permission]),
            transport: PluginTransport::StdioJson,
            tools: Vec::new(),
            config_schema: None,
        },
    })
    .unwrap();
    assert_eq!(value["type"], "manifest");
    assert_eq!(value["version"], PLUGIN_WIRE_VERSION);

    let result = serde_json::to_value(PluginResult::<Verdict>::Err {
        error: "boom".into(),
    })
    .unwrap();
    assert_eq!(result["status"], "err");

    assert!(
        serde_json::from_value::<HostToPlugin>(json!({
            "type": "unknown_op"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<HostToPlugin>(json!({
            "type": "call_tool",
            "request_id": 1,
            "extra": true
        }))
        .is_err()
    );
}
