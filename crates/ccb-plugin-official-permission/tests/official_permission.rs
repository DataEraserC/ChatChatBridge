use ccb_extension::plugin_host::{PluginCommandError, PluginProcessConfig, start_plugin};
use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::ids::{
    ActionId, ApprovalId, MergedRoomId, PluginId, RequestId, RoomId, SenderId, TicketId,
};
use ccb_proto::permission::{
    Approval, ApprovalSnapshot, ApprovalStatus, PermissionChars, PermissionRequest, TargetRef,
    ToolClass, Verdict,
};
use ccb_proto::plugin::ApprovalPolicy;
use ccb_proto::plugin_wire::{CommandAction, CommandInvocation, PluginCommandResult};
use ccb_proto::room::SenderRef;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_ccb-plugin-official-permission")
}

fn temp_state(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ccb-official-permission-{name}-{}-{nanos}.sqlite",
        std::process::id()
    ))
}

fn sender(room: &str, id: &str) -> SenderRef {
    SenderRef::new(RoomId::new(room), SenderId::new(id))
}

fn run_cli(state: &Path, args: &[&str]) -> std::process::Output {
    Command::new(bin())
        .arg("--state")
        .arg(state)
        .args(args)
        .output()
        .expect("run official permission CLI")
}

fn cli_ok(state: &Path, args: &[&str]) -> String {
    let output = run_cli(state, args);
    assert!(
        output.status.success(),
        "CLI {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn cli_fail(state: &Path, args: &[&str]) -> String {
    let output = run_cli(state, args);
    assert!(
        !output.status.success(),
        "CLI {:?} unexpectedly succeeded: {}",
        args,
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn start(state: &Path, extra: &[&str]) -> ccb_extension::plugin_host::StartedPlugin {
    let mut args = vec!["--state".to_string(), state.display().to_string()];
    args.extend(extra.iter().map(|value| value.to_string()));
    start_plugin(&PluginProcessConfig {
        plugin_id: "official.permission".into(),
        command: bin().into(),
        args,
        env: Default::default(),
        cwd: None,
        startup_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(5),
    })
    .expect("start official permission plugin")
}

fn permission_request(
    tool: &str,
    requester: SenderRef,
    effective_sender: SenderRef,
    chars: &[&str],
    args: serde_json::Value,
) -> PermissionRequest {
    permission_request_in(
        "M1",
        vec![TargetRef::merged_room("M1")],
        tool,
        requester,
        effective_sender,
        chars,
        args,
    )
}

#[allow(clippy::too_many_arguments)]
fn permission_request_in(
    merged_room: &str,
    targets: Vec<TargetRef>,
    tool: &str,
    requester: SenderRef,
    effective_sender: SenderRef,
    chars: &[&str],
    args: serde_json::Value,
) -> PermissionRequest {
    PermissionRequest {
        id: RequestId::new("req-1"),
        action_id: ActionId::new("act-1"),
        requester,
        effective_sender,
        source_room_id: RoomId::new("P1"),
        tool: tool.into(),
        args,
        class_a_f: ToolClass::A,
        permission_chars: PermissionChars::from_iter(chars.iter().map(|s| s.to_string())),
        actor_merged_room_id: Some(MergedRoomId::new(merged_room)),
        targets,
        bootstrap_admin: false,
    }
}

fn approval_for(request: &PermissionRequest, approver: SenderRef) -> Approval {
    Approval {
        id: ApprovalId::new("approval-1"),
        request_id: request.id.clone(),
        status: ApprovalStatus::Pending,
        requester: request.requester.clone(),
        effective_sender: request.effective_sender.clone(),
        approver,
        ttl: 300,
        ticket_id: TicketId::new("approval-ticket-1"),
        snapshot: ApprovalSnapshot::from_request(request),
    }
}

fn invocation(
    handler: &str,
    raw_args: &str,
    sender: SenderRef,
    approvals: Vec<Approval>,
) -> CommandInvocation {
    let mut message = ccb_proto::message::Message::new(
        ccb_proto::ids::MessageId::new("msg-1"),
        sender.room_id.clone(),
        sender.sender_id.to_string(),
        ccb_proto::content::text_content(format!("/{handler} {raw_args}")),
    );
    message.native_message_id = Some("native-1".into());
    CommandInvocation {
        handler: handler.into(),
        command: handler.into(),
        raw_args: raw_args.into(),
        message,
        sender,
        approvals,
        source_merged_room_ids: vec!["M1".into()],
    }
}

#[test]
fn manifest_and_rbac_evaluation_with_live_state_reload() {
    let state = temp_state("rbac");
    cli_ok(&state, &["member", "set", "M1", "P1", "admin", "s"]);
    cli_ok(
        &state,
        &[
            "assign",
            "M1",
            "P1",
            "admin",
            "system_admin",
            "global",
            "global",
        ],
    );
    cli_ok(
        &state,
        &["role", "set", "reader", "r", "--target-kind", "merged_room"],
    );
    cli_ok(&state, &["member", "set", "M1", "P1", "alice", "s"]);
    cli_ok(
        &state,
        &["assign", "M1", "P1", "alice", "reader", "merged_room", "M1"],
    );
    let plugin = start(&state, &[]);
    let handle = plugin.handle.clone();
    assert_eq!(handle.manifest().id, PluginId::new("official.permission"));
    assert!(
        handle
            .manifest()
            .commands
            .iter()
            .any(|c| c.pattern == "approve")
    );

    let alice = sender("P1", "alice");
    let request = |tool: &str, who: SenderRef, chars: &[&str]| {
        permission_request(tool, who.clone(), who, chars, json!({}))
    };
    assert_eq!(
        handle
            .evaluate_permission(&request("ccb:send", alice.clone(), &["s"]))
            .unwrap(),
        Verdict::Allow
    );
    // 角色 reader 仅绑定在 M1 上，因此 M1 的 r 通过、M2 的 r 拒绝。
    assert_eq!(
        handle
            .evaluate_permission(&request("ccb:query_messages", alice.clone(), &["r"]))
            .unwrap(),
        Verdict::Allow
    );
    assert_eq!(
        handle
            .evaluate_permission(&permission_request_in(
                "M1",
                vec![TargetRef::merged_room("M2")],
                "ccb:query_messages",
                alice.clone(),
                alice.clone(),
                &["r"],
                json!({}),
            ))
            .unwrap(),
        Verdict::Deny
    );
    assert_eq!(
        handle
            .evaluate_permission(&request("ccb:send", sender("P1", "unknown"), &["s"]))
            .unwrap(),
        Verdict::Deny
    );
    // system_admin 是全局通配角色，且不依赖 bootstrap_admin 字段。
    assert_eq!(
        handle
            .evaluate_permission(&request("ccb:dispatch", sender("P1", "admin"), &["d"]))
            .unwrap(),
        Verdict::Allow
    );
    // bootstrap_admin 只是宿主事实，官方插件不因此放行。
    let mut bootstrap = request("ccb:send", sender("P1", "unknown"), &["s"]);
    bootstrap.bootstrap_admin = true;
    assert_eq!(
        handle.evaluate_permission(&bootstrap).unwrap(),
        Verdict::Deny
    );
    // 判定只看 effective_sender：admin 作为 requester 不能替无权限目标放行。
    let target = sender("P1", "bob");
    assert_eq!(
        handle
            .evaluate_permission(&permission_request(
                "ccb:send",
                sender("P1", "admin"),
                target.clone(),
                &["s"],
                json!({}),
            ))
            .unwrap(),
        Verdict::Deny
    );
    // 同一 SenderRef 在不同 mergedroom 是独立成员。
    assert_eq!(
        handle
            .evaluate_permission(&permission_request_in(
                "M2",
                vec![TargetRef::merged_room("M2")],
                "ccb:send",
                alice.clone(),
                alice.clone(),
                &["s"],
                json!({}),
            ))
            .unwrap(),
        Verdict::Deny
    );
    // 缺少目标或逻辑房间上下文时失败关闭。
    assert_eq!(
        handle
            .evaluate_permission(&permission_request_in(
                "M1",
                Vec::new(),
                "ccb:send",
                alice.clone(),
                alice.clone(),
                &["s"],
                json!({}),
            ))
            .unwrap(),
        Verdict::Deny
    );

    cli_ok(&state, &["member", "set", "M1", "P1", "alice", "s,d"]);
    assert_eq!(
        handle
            .evaluate_permission(&request("ccb:dispatch", alice.clone(), &["d"]))
            .unwrap(),
        Verdict::Allow
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&state).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    handle.shutdown();
    let _ = fs::remove_file(&state);
}

#[test]
fn approval_policy_and_approver_validation() {
    let state = temp_state("approval");
    for (member, chars) in [("admin", "s"), ("admin2", "s"), ("user", "s")] {
        cli_ok(&state, &["member", "set", "M1", "P1", member, chars]);
    }
    for admin in ["admin", "admin2"] {
        cli_ok(
            &state,
            &[
                "assign",
                "M1",
                "P1",
                admin,
                "system_admin",
                "global",
                "global",
            ],
        );
    }
    cli_ok(&state, &["member", "set", "M1", "P2", "UserA", "s"]);
    let plugin = start(&state, &[]);
    let handle = plugin.handle.clone();

    let admin = sender("P1", "admin");
    let admin2 = sender("P1", "admin2");
    let target = sender("P2", "UserA");

    let denied = permission_request(
        "qq:ban",
        admin.clone(),
        admin.clone(),
        &["b"],
        json!({"target": "x"}),
    );
    assert_eq!(
        handle.request_approval(&denied).unwrap(),
        ApprovalPolicy::Pending {
            approver: admin.clone()
        }
    );
    let approval = approval_for(&denied, admin.clone());
    assert!(handle.validate_approver(&approval, &admin).unwrap());
    assert!(!handle.validate_approver(&approval, &admin2).unwrap());
    let no_member = sender("P1", "nobody");
    let approval_for_nobody = approval_for(&denied, no_member.clone());
    assert!(
        !handle
            .validate_approver(&approval_for_nobody, &no_member)
            .unwrap()
    );

    let su = permission_request(
        "ccb:su",
        admin.clone(),
        admin.clone(),
        &["u"],
        json!({"target": {"room_id": "P2", "sender_id": "UserA"}, "action": {}}),
    );
    assert_eq!(
        handle.request_approval(&su).unwrap(),
        ApprovalPolicy::Pending {
            approver: target.clone()
        }
    );
    let su_approval = approval_for(&su, target.clone());
    assert!(handle.validate_approver(&su_approval, &target).unwrap());
    assert!(!handle.validate_approver(&su_approval, &admin).unwrap());

    let su_unknown = permission_request(
        "ccb:su",
        admin.clone(),
        admin.clone(),
        &["u"],
        json!({"target": {"room_id": "P2", "sender_id": "Ghost"}, "action": {}}),
    );
    assert_eq!(
        handle.request_approval(&su_unknown).unwrap(),
        ApprovalPolicy::Reject
    );

    let bad_state = temp_state("bad-approver");
    cli_ok(&bad_state, &["member", "set", "M1", "P1", "admin", "s"]);
    cli_ok(
        &bad_state,
        &[
            "assign",
            "M1",
            "P1",
            "admin",
            "system_admin",
            "global",
            "global",
        ],
    );
    cli_ok(&bad_state, &["member", "set", "M1", "P1", "user", "s"]);
    let bad = start(&bad_state, &["--approver", "P1", "user"]);
    let denied2 = permission_request("qq:ban", admin.clone(), admin.clone(), &["b"], json!({}));
    assert_eq!(
        bad.handle.request_approval(&denied2).unwrap(),
        ApprovalPolicy::Reject
    );
    bad.handle.shutdown();
    handle.shutdown();
    let _ = fs::remove_file(&state);
    let _ = fs::remove_file(&bad_state);
}

#[test]
fn approve_reject_commands_check_eligibility() {
    let state = temp_state("commands");
    cli_ok(&state, &["member", "set", "M1", "P1", "admin", "s"]);
    cli_ok(
        &state,
        &[
            "assign",
            "M1",
            "P1",
            "admin",
            "system_admin",
            "global",
            "global",
        ],
    );
    cli_ok(&state, &["member", "set", "M1", "P1", "user", "s"]);
    let plugin = start(&state, &[]);
    let handle = plugin.handle.clone();

    let admin = sender("P1", "admin");
    let user = sender("P1", "user");
    let request = permission_request("qq:ban", user.clone(), user.clone(), &["b"], json!({}));
    let approval = approval_for(&request, admin.clone());

    let denied = handle
        .invoke_command(&invocation(
            "approve",
            "approval-ticket-1",
            user.clone(),
            vec![approval.clone()],
        ))
        .unwrap_err();
    assert!(
        matches!(
            denied,
            PluginCommandError::Plugin {
                code: ccb_proto::error::ErrorCode::PermissionDenied,
                ..
            }
        ),
        "unexpected error: {denied:?}"
    );
    assert_eq!(
        handle
            .invoke_command(&invocation(
                "approve",
                "approval-ticket-1",
                admin.clone(),
                vec![approval.clone()],
            ))
            .unwrap(),
        PluginCommandResult::Handled {
            action: CommandAction::Approve {
                handle: "approval-ticket-1".into()
            }
        }
    );
    assert_eq!(
        handle
            .invoke_command(&invocation(
                "reject",
                "approval-ticket-1",
                admin.clone(),
                vec![approval.clone()],
            ))
            .unwrap(),
        PluginCommandResult::Handled {
            action: CommandAction::Reject {
                handle: "approval-ticket-1".into(),
                reason: "rejected by admin".into()
            }
        }
    );
    let empty_help = reply_text(
        handle
            .invoke_command(&invocation("approve", "", admin.clone(), vec![]))
            .unwrap(),
    );
    assert!(empty_help.contains("批准审批帮助"), "{empty_help}");
    let reject_help = reply_text(
        handle
            .invoke_command(&invocation("reject", "help", admin.clone(), vec![]))
            .unwrap(),
    );
    assert!(reject_help.contains("拒绝审批帮助"), "{reject_help}");

    handle.shutdown();
    let _ = fs::remove_file(&state);
}

#[test]
fn corrupt_state_fails_closed_instead_of_falling_back() {
    let state = temp_state("corrupt");
    fs::write(&state, b"{ not a sqlite database").unwrap();
    let plugin = start(&state, &[]);
    let handle = plugin.handle.clone();
    let who = sender("P1", "alice");
    let request = permission_request("ccb:send", who.clone(), who.clone(), &["s"], json!({}));
    assert_eq!(handle.evaluate_permission(&request).unwrap(), Verdict::Deny);
    assert!(handle.request_approval(&request).is_err());
    let approval = approval_for(&request, who.clone());
    assert!(handle.validate_approver(&approval, &who).is_err());
    handle.shutdown();
    let _ = fs::remove_file(&state);
}

#[test]
fn cli_prevents_last_admin_lockout_and_manages_roles() {
    let state = temp_state("lockout");
    cli_ok(&state, &["member", "set", "M1", "P1", "admin", "s"]);
    cli_ok(
        &state,
        &[
            "assign",
            "M1",
            "P1",
            "admin",
            "system_admin",
            "global",
            "global",
        ],
    );
    let failed = cli_fail(
        &state,
        &[
            "revoke",
            "M1",
            "P1",
            "admin",
            "system_admin",
            "global",
            "global",
        ],
    );
    assert!(failed.contains("last system admin"), "{failed}");
    let failed_remove = cli_fail(&state, &["member", "remove", "M1", "P1", "admin"]);
    assert!(
        failed_remove.contains("last system admin"),
        "{failed_remove}"
    );
    let listed = cli_ok(&state, &["member", "list"]);
    assert!(listed.contains("\"merged_room_id\": \"M1\""));
    assert!(listed.contains("\"sender_id\": \"admin\""));
    assert!(!listed.contains("is_system_admin"));

    cli_ok(&state, &["role", "set", "ops", "d"]);
    let roles = cli_ok(&state, &["role", "list"]);
    assert!(roles.contains("\"ops\""));
    assert!(roles.contains("\"d\""));
    assert!(roles.contains("\"system_admin\""));
    let failed_builtin = cli_fail(&state, &["role", "remove", "system_admin"]);
    assert!(failed_builtin.contains("builtin"), "{failed_builtin}");
    cli_ok(
        &state,
        &["assign", "M1", "P1", "admin", "ops", "merged_room", "M1"],
    );
    let bindings = cli_ok(&state, &["bindings", "M1", "P1", "admin"]);
    assert!(bindings.contains("\"role\": \"ops\""));
    let failed_bound = cli_fail(&state, &["role", "remove", "ops"]);
    assert!(failed_bound.contains("assigned"), "{failed_bound}");
    cli_ok(
        &state,
        &["revoke", "M1", "P1", "admin", "ops", "merged_room", "M1"],
    );
    cli_ok(&state, &["role", "remove", "ops"]);
    let _ = fs::remove_file(&state);
}

#[test]
fn management_command_and_tool_paths_authorize_and_mutate() {
    let state = temp_state("manage");
    cli_ok(&state, &["member", "set", "M1", "P1", "admin", "s"]);
    cli_ok(
        &state,
        &[
            "assign",
            "M1",
            "P1",
            "admin",
            "system_admin",
            "global",
            "global",
        ],
    );
    cli_ok(&state, &["member", "set", "M1", "P1", "bob", "s"]);
    cli_ok(&state, &["member", "set", "M1", "P1", "manager", "s,m,d"]);
    let plugin = start(&state, &[]);
    let handle = plugin.handle.clone();
    assert!(
        handle
            .manifest()
            .tools
            .iter()
            .any(|tool| tool.name == "permission:manage")
    );
    assert!(
        handle
            .manifest()
            .commands
            .iter()
            .any(|command| command.pattern == "perm")
    );
    let admin = sender("P1", "admin");
    let manager = sender("P1", "manager");
    let bob = sender("P1", "bob");

    let replied = handle
        .invoke_command(&invocation(
            "manage",
            "member set M1 P1 alice s,r",
            admin.clone(),
            vec![],
        ))
        .unwrap();
    assert!(matches!(
        replied,
        PluginCommandResult::Handled {
            action: CommandAction::Reply { .. }
        }
    ));
    assert!(cli_ok(&state, &["member", "get", "M1", "P1", "alice"]).contains("\"r\""));

    let help = reply_text(
        handle
            .invoke_command(&invocation("manage", "", admin.clone(), vec![]))
            .unwrap(),
    );
    assert!(
        help.contains("用法") && help.contains("/perm help"),
        "{help}"
    );
    assert!(help.contains("当前 merged room：M1"), "{help}");
    assert!(help.contains("省略时使用当前 merged room"), "{help}");
    assert!(help.contains("显示本帮助"), "{help}");
    assert!(help.contains("s：发送消息/文件"), "{help}");
    let shorthand = reply_text(
        handle
            .invoke_command(&invocation("manage", "member list", admin.clone(), vec![]))
            .unwrap(),
    );
    assert!(shorthand.contains("alice"), "{shorthand}");
    let bad = reply_text(
        handle
            .invoke_command(&invocation("manage", "bogus", admin.clone(), vec![]))
            .unwrap(),
    );
    assert!(bad.contains("用法"), "{bad}");
    let denied = reply_text(
        handle
            .invoke_command(&invocation("manage", "member list M1", bob.clone(), vec![]))
            .unwrap(),
    );
    assert!(denied.contains("权限不足"), "{denied}");

    let denied_grant = reply_text(
        handle
            .invoke_command(&invocation(
                "manage",
                "member set M1 P1 bob s,u",
                manager.clone(),
                vec![],
            ))
            .unwrap(),
    );
    assert!(denied_grant.contains("权限不足"), "{denied_grant}");
    let denied_role = reply_text(
        handle
            .invoke_command(&invocation(
                "manage",
                "role set M1 ops d --target-kind merged_room",
                manager.clone(),
                vec![],
            ))
            .unwrap(),
    );
    assert!(denied_role.contains("权限不足"), "{denied_role}");
    let missing_role = reply_text(
        handle
            .invoke_command(&invocation(
                "manage",
                "assign M1 P1 bob ops merged_room M1",
                admin.clone(),
                vec![],
            ))
            .unwrap(),
    );
    assert!(missing_role.contains("角色不存在"), "{missing_role}");
    let missing_role = reply_text(
        handle
            .invoke_command(&invocation(
                "manage",
                "assign M1 P1 bob ops merged_room M1",
                admin.clone(),
                vec![],
            ))
            .unwrap(),
    );
    assert!(missing_role.contains("角色不存在"), "{missing_role}");
    handle
        .invoke_command(&invocation(
            "manage",
            "role set M1 ops d --target-kind merged_room --delegable",
            admin.clone(),
            vec![],
        ))
        .unwrap();
    handle
        .invoke_command(&invocation(
            "manage",
            "assign M1 P1 bob ops merged_room M1",
            manager.clone(),
            vec![],
        ))
        .unwrap();

    let action = |who: SenderRef, args: serde_json::Value| Action {
        id: ActionId::new("act-manage"),
        action_type: "permission:manage".into(),
        source_room_id: RoomId::new("P1"),
        sender: who.clone(),
        effective_sender: who,
        target_kind: TargetKind::MergedRoom,
        target_id: "M1".into(),
        args,
        permission_chars: PermissionChars::from_iter(["m".to_string()]),
        status: ActionStatus::Pending,
    };
    let listed = handle
        .call_tool(&action(
            admin.clone(),
            json!({"op": "member_list", "merged_room_id": "M1"}),
        ))
        .unwrap();
    assert!(listed.to_string().contains("alice"));
    let denied_tool = handle
        .call_tool(&action(
            bob.clone(),
            json!({"op": "member_list", "merged_room_id": "M1"}),
        ))
        .unwrap_err();
    assert!(denied_tool.contains("permission denied"), "{denied_tool}");

    handle.shutdown();
    let _ = fs::remove_file(&state);
}

fn reply_text(result: PluginCommandResult) -> String {
    match result {
        PluginCommandResult::Handled {
            action: CommandAction::Reply { content, .. },
        } => content
            .get("text")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string(),
        other => panic!("expected command reply, got {other:?}"),
    }
}
