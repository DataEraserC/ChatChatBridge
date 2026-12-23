use ccb_extension::approval::ApprovalStore;
use ccb_extension::commands::{CommandEngine, CommandExecution};
use ccb_extension::permission::PermissionPlugin;
use ccb_extension::plugin_host::{
    PluginProcessConfig, RemoteCommandHandler, RemotePermissionPlugin, start_plugin,
};
use ccb_extension::registry::ToolExecutor;
use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{ActionId, ApprovalId, MessageId, RequestId, RoomId, SenderId, TicketId};
use ccb_proto::message::Message;
use ccb_proto::permission::{
    Approval, ApprovalSnapshot, ApprovalStatus, PermissionChars, PermissionRequest, ToolClass,
    Verdict,
};
use ccb_proto::plugin::{ApprovalPolicy, PluginCapability};
use ccb_proto::room::SenderRef;
use serde_json::json;
use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
        args: ccb_proto::content::text_content("hi"),
        class_a_f: ToolClass::B,
        permission_chars: PermissionChars::default(),
        actor_merged_room_id: None,
        targets: Vec::new(),
        bootstrap_admin: false,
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

fn action_for(request: &PermissionRequest) -> Action {
    Action {
        id: request.action_id.clone(),
        action_type: request.tool.clone(),
        source_room_id: request.source_room_id.clone(),
        sender: request.requester.clone(),
        effective_sender: request.effective_sender.clone(),
        target_kind: TargetKind::Room,
        target_id: "P2".into(),
        args: request.args.clone(),
        permission_chars: request.permission_chars.clone(),
        status: ActionStatus::Pending,
    }
}

fn pending_store(approver: &SenderRef) -> (ccb_extension::approval::ApprovalHandle, Approval) {
    let request = request("ccb:send");
    let action = action_for(&request);
    let mut store = ApprovalStore::new();
    store.record_denied(&request, &action).unwrap();
    let approval = store
        .create_approval(
            &request,
            &action,
            ApprovalStatus::Pending,
            approver.clone(),
            300,
            Instant::now(),
        )
        .unwrap();
    (std::sync::Arc::new(std::sync::Mutex::new(store)), approval)
}

fn command_engine(
    handle: ccb_extension::plugin_host::PluginHandle,
    approvals: ccb_extension::approval::ApprovalHandle,
    commands: &[(&str, &str)],
) -> CommandEngine {
    let mut engine = CommandEngine::new();
    for (pattern, handler) in commands {
        engine
            .register(
                *pattern,
                Box::new(RemoteCommandHandler::new(
                    handle.clone(),
                    *handler,
                    approvals.clone(),
                )),
            )
            .unwrap();
    }
    engine
}

fn command_message(room: &str, sender_id: &str, text: &str) -> Message {
    Message::new(
        MessageId::new("m1"),
        RoomId::new(room),
        sender_id.into(),
        ccb_proto::content::text_content(text),
    )
}

#[test]
fn external_plugin_manifest_declares_commands_and_echo_replies() {
    let started = start_plugin(&config("official.permission", vec![])).unwrap();
    assert!(
        started
            .manifest
            .capabilities
            .contains(&PluginCapability::Command)
    );
    let patterns: Vec<_> = started
        .manifest
        .commands
        .iter()
        .map(|command| command.pattern.as_str())
        .collect();
    assert_eq!(patterns, vec!["approve", "reject", "fixture-echo"]);

    let (approvals, _) = pending_store(&sender("P2", "admin"));
    let engine = command_engine(
        started.handle.clone(),
        approvals,
        &[("fixture-echo", "echo")],
    );
    let execution = engine
        .execute(&command_message("P1", "u1", "/fixture-echo hello world"))
        .expect("command matched");
    match execution {
        CommandExecution::Replied { command, reply } => {
            assert_eq!(command, "fixture-echo");
            assert_eq!(reply.speaker, "tool:fixture");
            assert_eq!(
                reply.content,
                ccb_proto::content::text_content("echo:hello world")
            );
        }
        other => panic!("expected reply, got {other:?}"),
    }
    started.handle.shutdown();
}

#[test]
fn remote_approve_command_validates_approver_and_consumes_ticket_once() {
    let started = start_plugin(&config(
        "official.permission",
        vec!["--approver-room", "P2", "--approver-sender", "admin"],
    ))
    .unwrap();
    let approver = sender("P2", "admin");
    let (approvals, approval) = pending_store(&approver);
    let engine = command_engine(
        started.handle.clone(),
        approvals.clone(),
        &[("approve", "approve")],
    );

    let wrong_sender = engine
        .execute(&command_message(
            "P2",
            "other",
            &format!("/approve {}", approval.ticket_id),
        ))
        .unwrap();
    match wrong_sender {
        CommandExecution::Failed { error, .. } => {
            assert_eq!(error.code, ErrorCode::PermissionDenied);
        }
        other => panic!("expected failed, got {other:?}"),
    }
    assert_eq!(
        approvals
            .lock()
            .unwrap()
            .approval(&approval.id)
            .unwrap()
            .status,
        ApprovalStatus::Pending
    );

    let missing_arg = engine
        .execute(&command_message("P2", "admin", "/approve"))
        .unwrap();
    match missing_arg {
        CommandExecution::Failed { error, .. } => {
            assert_eq!(error.code, ErrorCode::InvalidArgument);
        }
        other => panic!("expected failed, got {other:?}"),
    }
    let unknown = engine
        .execute(&command_message("P2", "admin", "/approve no-such-ticket"))
        .unwrap();
    match unknown {
        CommandExecution::Failed { error, .. } => {
            assert_eq!(error.code, ErrorCode::NotFound);
        }
        other => panic!("expected failed, got {other:?}"),
    }

    let approved = engine
        .execute(&command_message(
            "P2",
            "admin",
            &format!("/approve {}", approval.ticket_id),
        ))
        .unwrap();
    match approved {
        CommandExecution::Replied { command, reply } => {
            assert_eq!(command, "approve");
            assert_eq!(reply.speaker, "tool:approval");
            assert_eq!(
                reply.content["text"],
                format!(
                    "已批准审批 {}，批准的动作已交给后台执行。",
                    approval.ticket_id
                )
            );
            assert!(reply.content.get("ticket_id").is_none());
        }
        other => panic!("expected reply, got {other:?}"),
    }
    assert_eq!(
        approvals
            .lock()
            .unwrap()
            .approval(&approval.id)
            .unwrap()
            .status,
        ApprovalStatus::Approved
    );
    assert_eq!(approvals.lock().unwrap().take_ready().len(), 1);

    let replay = engine
        .execute(&command_message(
            "P2",
            "admin",
            &format!("/approve {}", approval.ticket_id),
        ))
        .unwrap();
    match replay {
        CommandExecution::Failed { error, .. } => {
            assert_eq!(error.code, ErrorCode::TicketInvalid);
        }
        other => panic!("expected failed, got {other:?}"),
    }
    assert!(approvals.lock().unwrap().take_ready().is_empty());
    started.handle.shutdown();
}

#[test]
fn remote_reject_command_marks_ticket_rejected_without_ready_action() {
    let started = start_plugin(&config("official.permission", vec![])).unwrap();
    let approver = sender("P2", "admin");
    let (approvals, approval) = pending_store(&approver);
    let engine = command_engine(
        started.handle.clone(),
        approvals.clone(),
        &[("reject", "reject")],
    );

    let wrong = engine
        .execute(&command_message(
            "P2",
            "other",
            &format!("/reject {}", approval.ticket_id),
        ))
        .unwrap();
    match wrong {
        CommandExecution::Failed { error, .. } => {
            assert_eq!(error.code, ErrorCode::PermissionDenied);
        }
        other => panic!("expected failed, got {other:?}"),
    }

    let rejected = engine
        .execute(&command_message(
            "P2",
            "admin",
            &format!("/reject {}", approval.ticket_id),
        ))
        .unwrap();
    match rejected {
        CommandExecution::Replied { command, reply } => {
            assert_eq!(command, "reject");
            assert_eq!(
                reply.content["text"],
                format!(
                    "已拒绝审批 {}，原因：rejected by admin。",
                    approval.ticket_id
                )
            );
            assert!(reply.content.get("reason").is_none());
        }
        other => panic!("expected reply, got {other:?}"),
    }
    assert_eq!(
        approvals
            .lock()
            .unwrap()
            .approval(&approval.id)
            .unwrap()
            .status,
        ApprovalStatus::Rejected
    );
    assert!(approvals.lock().unwrap().take_ready().is_empty());

    started.handle.shutdown();
}

#[test]
fn remote_command_preserves_plugin_error_code_and_invalidates_on_transport_failure() {
    let failing = start_plugin(&config("official.permission", vec!["--fail-evaluate"])).unwrap();
    let approver = sender("P2", "admin");
    let (approvals, approval) = pending_store(&approver);
    let engine = command_engine(
        failing.handle.clone(),
        approvals.clone(),
        &[("approve", "approve")],
    );
    let execution = engine
        .execute(&command_message(
            "P2",
            "admin",
            &format!("/approve {}", approval.ticket_id),
        ))
        .unwrap();
    match execution {
        CommandExecution::Failed { error, .. } => {
            assert_eq!(error.code, ErrorCode::Internal);
            assert_eq!(error.message, "scripted command failure");
        }
        other => panic!("expected failed, got {other:?}"),
    }
    assert_eq!(
        approvals
            .lock()
            .unwrap()
            .approval(&approval.id)
            .unwrap()
            .status,
        ApprovalStatus::Pending
    );
    failing.handle.shutdown();

    let started = start_plugin(&config("official.permission", vec![])).unwrap();
    let (approvals, approval) = pending_store(&approver);
    let engine = command_engine(
        started.handle.clone(),
        approvals.clone(),
        &[("approve", "approve")],
    );
    started.handle.shutdown();
    let execution = engine
        .execute(&command_message(
            "P2",
            "admin",
            &format!("/approve {}", approval.ticket_id),
        ))
        .unwrap();
    match execution {
        CommandExecution::Failed { error, .. } => {
            assert_eq!(error.code, ErrorCode::ApprovalRejected);
        }
        other => panic!("expected failed, got {other:?}"),
    }
    assert_eq!(
        approvals
            .lock()
            .unwrap()
            .approval(&approval.id)
            .unwrap()
            .status,
        ApprovalStatus::Invalidated
    );
    assert!(approvals.lock().unwrap().take_ready().is_empty());
}

#[test]
fn plugin_exit_is_detected_and_restart_restores_handle() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let marker = std::env::temp_dir().join(format!(
        "ccb-plugin-exit-{}-{nonce}.marker",
        std::process::id()
    ));
    let marker_arg = marker.to_string_lossy().into_owned();
    let cfg = config(
        "official.permission",
        vec![
            "--exit-once-after-ms",
            "50",
            "--exit-once-marker",
            &marker_arg,
        ],
    );
    let started = start_plugin(&cfg).unwrap();
    let manifest = started.manifest.clone();
    let handle = started.handle.clone();
    let plugin = RemotePermissionPlugin::new(handle.clone());
    assert!(handle.is_running());
    let deadline = Instant::now() + Duration::from_secs(3);
    while handle.is_running() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for plugin exit"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let error = plugin.evaluate(&request("ccb:send")).unwrap_err();
    assert!(error.contains("is not running"), "{error}");

    handle.restart(&cfg, &manifest).unwrap();
    assert!(handle.is_running());
    assert_eq!(
        plugin.evaluate(&request("ccb:send")).unwrap(),
        Verdict::Allow
    );
    handle.shutdown();
    let _ = std::fs::remove_file(&marker);
}

#[test]
fn plugin_restart_rejects_manifest_change_and_stays_unavailable() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let exit_marker = std::env::temp_dir().join(format!(
        "ccb-plugin-exit-{}-{nonce}.marker",
        std::process::id()
    ));
    let change_marker = std::env::temp_dir().join(format!(
        "ccb-plugin-change-{}-{nonce}.marker",
        std::process::id()
    ));
    let exit_marker_arg = exit_marker.to_string_lossy().into_owned();
    let change_marker_arg = change_marker.to_string_lossy().into_owned();
    let cfg = config(
        "official.permission",
        vec![
            "--exit-once-after-ms",
            "50",
            "--exit-once-marker",
            &exit_marker_arg,
            "--change-manifest-on-restart",
            &change_marker_arg,
        ],
    );
    let started = start_plugin(&cfg).unwrap();
    let manifest = started.manifest.clone();
    let handle = started.handle.clone();
    let plugin = RemotePermissionPlugin::new(handle.clone());
    let deadline = Instant::now() + Duration::from_secs(3);
    while handle.is_running() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for plugin exit"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let error = handle.restart(&cfg, &manifest).unwrap_err();
    assert!(error.contains("manifest changed"), "{error}");
    assert!(!handle.is_running());
    let error = plugin.evaluate(&request("ccb:send")).unwrap_err();
    assert!(error.contains("is not running"), "{error}");
    handle.shutdown();
    let _ = std::fs::remove_file(&exit_marker);
    let _ = std::fs::remove_file(&change_marker);
}
