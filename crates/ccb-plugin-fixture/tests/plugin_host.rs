use ccb_extension::permission::PermissionPlugin;
use ccb_extension::plugin_host::{PluginProcessConfig, RemotePermissionPlugin, start_plugin};
use ccb_extension::registry::ToolExecutor;
use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::ids::{ActionId, ApprovalId, RequestId, RoomId, SenderId, TicketId};
use ccb_proto::permission::{
    Approval, ApprovalSnapshot, ApprovalStatus, PermissionChars, PermissionRequest, ToolClass,
    Verdict,
};
use ccb_proto::plugin::{ApprovalPolicy, PluginCapability};
use ccb_proto::room::SenderRef;
use serde_json::json;
use std::collections::BTreeMap;
use std::time::Duration;

fn config(plugin_id: &str, args: Vec<&str>) -> PluginProcessConfig {
    PluginProcessConfig {
        plugin_id: plugin_id.into(),
        command: env!("CARGO_BIN_EXE_ccb-plugin-fixture").into(),
        args: args.into_iter().map(str::to_string).collect(),
        env: BTreeMap::new(),
        cwd: None,
        startup_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(5),
    }
}

fn sender(room: &str, sender: &str) -> SenderRef {
    SenderRef::new(RoomId::new(room), SenderId::new(sender))
}

fn request(tool: &str) -> PermissionRequest {
    PermissionRequest {
        id: RequestId::new("req-1"),
        action_id: ActionId::new("act-1"),
        requester: sender("P1", "u1"),
        effective_sender: sender("P1", "u1"),
        source_room_id: RoomId::new("P1"),
        tool: tool.into(),
        args: json!({"text": "hi"}),
        class_a_f: ToolClass::B,
        permission_chars: PermissionChars::default(),
    }
}

#[test]
fn external_plugin_manifest_permission_and_tool_roundtrip() {
    let started = start_plugin(&config(
        "official.permission",
        vec![
            "--deny-tools",
            "ccb:send",
            "--approval-policy",
            "pending",
            "--approver-room",
            "P2",
            "--approver-sender",
            "admin",
        ],
    ))
    .unwrap();
    assert_eq!(started.manifest.id.as_str(), "official.permission");
    assert!(
        started
            .manifest
            .capabilities
            .contains(&PluginCapability::Permission)
    );
    assert!(
        started
            .manifest
            .capabilities
            .contains(&PluginCapability::Tool)
    );
    assert_eq!(started.manifest.tools.len(), 1);
    assert_eq!(started.manifest.tools[0].name, "fixture:echo");
    let handle = started.handle.clone();

    let plugin = RemotePermissionPlugin::new(handle.clone());
    assert_eq!(
        plugin.evaluate(&request("ccb:send")).unwrap(),
        Verdict::Deny
    );
    assert_eq!(
        plugin.evaluate(&request("ccb:read")).unwrap(),
        Verdict::Allow
    );
    let denied = request("ccb:send");
    let policy = plugin.request_approval(&denied).unwrap();
    let approver = sender("P2", "admin");
    assert_eq!(
        policy,
        ApprovalPolicy::Pending {
            approver: approver.clone()
        }
    );
    let approval = Approval {
        id: ApprovalId::new("approval-1"),
        request_id: denied.id.clone(),
        status: ApprovalStatus::Pending,
        requester: denied.requester.clone(),
        effective_sender: denied.effective_sender.clone(),
        approver: approver.clone(),
        ttl: 300,
        ticket_id: TicketId::new("ticket-1"),
        snapshot: ApprovalSnapshot::from_request(&denied),
    };
    assert!(plugin.validate_approver(&approval, &approver).unwrap());
    assert!(
        !plugin
            .validate_approver(&approval, &sender("P2", "other"))
            .unwrap()
    );

    let action = Action {
        id: ActionId::new("act-echo"),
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
    let executor = ccb_extension::plugin_host::PluginToolExecutor::new(handle.clone());
    assert_eq!(executor.execute(&action).unwrap(), json!({"x": 1}));

    handle.shutdown();
}

#[test]
fn external_plugin_error_is_reported_to_host() {
    let started = start_plugin(&config("official.permission", vec!["--fail-evaluate"])).unwrap();
    let plugin = RemotePermissionPlugin::new(started.handle.clone());
    let error = plugin.evaluate(&request("ccb:send")).unwrap_err();
    assert!(error.contains("scripted evaluate failure"), "{error}");
    let action = Action {
        id: ActionId::new("act-unknown"),
        action_type: "fixture:other".into(),
        source_room_id: RoomId::new("P1"),
        sender: sender("P1", "u1"),
        effective_sender: sender("P1", "u1"),
        target_kind: TargetKind::Room,
        target_id: "P1".into(),
        args: json!({}),
        permission_chars: PermissionChars::default(),
        status: ActionStatus::Pending,
    };
    let executor = ccb_extension::plugin_host::PluginToolExecutor::new(started.handle.clone());
    let err = executor.execute(&action).unwrap_err();
    assert!(
        err.message.contains("unknown tool fixture:other"),
        "{}",
        err.message
    );
    started.handle.shutdown();
}

#[test]
fn external_plugin_rejects_protocol_and_manifest_id_mismatch() {
    let wrong_version = match start_plugin(&config(
        "official.permission",
        vec!["--wire-version", "999"],
    )) {
        Err(error) => error,
        Ok(started) => {
            started.handle.shutdown();
            panic!("expected protocol version mismatch");
        }
    };
    assert!(
        wrong_version.contains("protocol version 999"),
        "{wrong_version}"
    );

    let wrong_id = match start_plugin(&config("wanted.plugin", vec![])) {
        Err(error) => error,
        Ok(started) => {
            started.handle.shutdown();
            panic!("expected manifest id mismatch");
        }
    };
    assert!(
        wrong_id.contains("does not match configured plugin_id"),
        "{wrong_id}"
    );
}
