use ccb_core::bridge::Bridge;
use ccb_core::error::CoreError;
use ccb_core::memory::MemoryRepository;
use ccb_extension::approval::{
    ApprovalError, ApprovalPolicy, DEFAULT_APPROVAL_TTL_SECS, approval_command_handler,
};
use ccb_extension::bootstrap::{FallbackMode, PermissionConfig, PermissionMode, StrictConfig};
use ccb_extension::bus::{ActionBus, ActionResult};
use ccb_extension::commands::{CommandEngine, CommandOutcome};
use ccb_extension::members::MemberDirectory;
use ccb_extension::permission::{PermissionPlugin, PermissionService};
use ccb_extension::registry::{ToolFn, ToolRegistry};
use ccb_extension::runtime::Runtime;
use ccb_extension::send::{CCB_REQUEST_APPROVAL, CCB_SU, register_builtin_descriptors};
use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::content::text_content;
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::*;
use ccb_proto::permission::{
    Approval, ApprovalStatus, PermissionChars, PermissionRequest, ToolClass, Verdict,
};
use ccb_proto::port::InboundEnvelope;
use ccb_proto::room::{Room, RoomMember, SenderRef};
use ccb_proto::tool::{ToolDescriptor, ToolLayer};
use serde_json::{Value, json};
use std::collections::BTreeSet;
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

fn sender(room: &str, sender: &str) -> SenderRef {
    SenderRef::new(RoomId::new(room), SenderId::new(sender))
}

fn plugin_config() -> PermissionConfig {
    PermissionConfig {
        authority: Some(PluginId::new("test.permission")),
        mode: PermissionMode::Plugin,
        fallback: FallbackMode::Strict,
        strict: StrictConfig::default(),
        admins: vec![],
    }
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

fn build_runtime(
    plugin: Box<dyn PermissionPlugin>,
    rooms: Vec<Room>,
    setup_tools: impl FnOnce(&mut ToolRegistry),
) -> Runtime<MemoryRepository> {
    let mut bridge = Bridge::new("bridge-1", MemoryRepository::new());
    for room in rooms {
        bridge.register_room(room);
    }
    let mut registry = ToolRegistry::new();
    register_builtin_descriptors(&mut registry).unwrap();
    setup_tools(&mut registry);
    let bus = ActionBus::new(
        registry,
        PermissionService::with_plugin(plugin_config(), plugin),
    );
    Runtime::new(bridge, bus)
}

struct ScriptedPlugin {
    deny_tools: BTreeSet<String>,
    policy: ApprovalPolicy,
    crash: SharedCell<bool>,
}

impl ScriptedPlugin {
    fn new(
        deny: &[&str],
        policy: ApprovalPolicy,
        crash: SharedCell<bool>,
    ) -> Box<dyn PermissionPlugin> {
        Box::new(Self {
            deny_tools: deny.iter().map(|s| s.to_string()).collect(),
            policy,
            crash,
        })
    }
}

impl PermissionPlugin for ScriptedPlugin {
    fn evaluate(&self, request: &PermissionRequest) -> Result<Verdict, String> {
        if self.crash.get() {
            return Err("plugin crashed".into());
        }
        if self.deny_tools.contains(&request.tool) {
            Ok(Verdict::Deny)
        } else {
            Ok(Verdict::Allow)
        }
    }

    fn request_approval(&self, _request: &PermissionRequest) -> Result<ApprovalPolicy, String> {
        if self.crash.get() {
            return Err("plugin crashed".into());
        }
        Ok(self.policy.clone())
    }

    fn validate_approver(&self, approval: &Approval, approver: &SenderRef) -> Result<bool, String> {
        if self.crash.get() {
            return Err("plugin crashed".into());
        }
        Ok(approver == &approval.approver)
    }
}

struct BanSetup {
    runtime: Runtime<MemoryRepository>,
    calls: SharedCell<usize>,
}

fn ban_runtime(policy: ApprovalPolicy, crash: SharedCell<bool>) -> BanSetup {
    let calls = SharedCell::new(0);
    let calls_for_tool = calls.clone();
    let runtime = build_runtime(
        ScriptedPlugin::new(&["qq:ban"], policy, crash.clone()),
        vec![room("P1", "a1"), room("P2", "a2")],
        move |registry| {
            registry
                .register(
                    descriptor("qq:ban", ToolLayer::Curated, &["p"]),
                    Box::new(ToolFn(move |_action: &Action| {
                        calls_for_tool.set(calls_for_tool.get() + 1);
                        Ok(json!({"banned": true}))
                    })),
                )
                .unwrap();
        },
    );
    BanSetup { runtime, calls }
}

fn succeeded_value(result: ActionResult) -> Value {
    match result {
        ActionResult::Succeeded { value } => value,
        other => panic!("expected succeeded, got {other:?}"),
    }
}

fn denied_request_id(result: ActionResult) -> RequestId {
    match result {
        ActionResult::Denied { request_id } => request_id,
        other => panic!("expected denied, got {other:?}"),
    }
}

#[test]
fn approval_pending_binds_snapshot_and_approves_once_without_reasking() {
    let crash = SharedCell::new(false);
    let approver = sender("P2", "admin");
    let mut setup = ban_runtime(
        ApprovalPolicy::Pending {
            approver: approver.clone(),
        },
        crash.clone(),
    );

    let ban = action(
        "act-ban",
        "qq:ban",
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"target": "x"}),
    );
    let request_id = denied_request_id(setup.runtime.call_tool(ban));
    assert_eq!(setup.calls.get(), 0);
    assert_eq!(setup.runtime.bus().permissions().journal().len(), 1);

    let request = action(
        "act-req",
        CCB_REQUEST_APPROVAL,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"request_id": request_id.as_str()}),
    );
    let value = succeeded_value(setup.runtime.call_tool(request));
    assert_eq!(value["status"], "pending");
    assert_eq!(value["ttl"], json!(DEFAULT_APPROVAL_TTL_SECS));
    // 绑定原参数快照
    assert_eq!(value["snapshot"]["tool"], "qq:ban");
    assert_eq!(value["snapshot"]["args"], json!({"target": "x"}));
    assert_eq!(value["snapshot"]["requester"]["sender_id"], "u1");
    assert_eq!(value["snapshot"]["effective_sender"]["sender_id"], "u1");
    assert_eq!(value["snapshot"]["source_room_id"], "P1");
    let ticket_id = TicketId::new(value["ticket_id"].as_str().unwrap());
    let approval_id = ApprovalId::new(value["approval_id"].as_str().unwrap());
    assert_eq!(
        setup
            .runtime
            .approvals()
            .lock()
            .unwrap()
            .approval(&approval_id)
            .unwrap()
            .status,
        ApprovalStatus::Pending
    );

    let approvals = setup.runtime.approvals();
    let mut engine = CommandEngine::new();
    engine
        .register(
            "approve",
            approval_command_handler(approvals.clone(), |approval: &Approval, who| {
                Ok(who == &approval.approver)
            }),
        )
        .unwrap();

    // 非批准人实时校验失败，票据仍 pending，不执行
    let wrong = setup
        .runtime
        .ingest_with_commands(&engine, envelope("P1", "u1", "n0", "/approve ticket"))
        .unwrap();
    assert!(wrong.approved.is_empty());
    let wrong_cmd_path = format!("/approve {}", ticket_id.as_str());
    let wrong = setup
        .runtime
        .ingest_with_commands(&engine, envelope("P1", "u1", "n0b", &wrong_cmd_path))
        .unwrap();
    assert!(wrong.approved.is_empty());
    assert!(matches!(
        wrong.command.command,
        Some(CommandOutcome::Failed { ref error, .. })
            if error.code == ErrorCode::PermissionDenied
    ));
    assert_eq!(setup.calls.get(), 0);
    assert_eq!(
        approvals
            .lock()
            .unwrap()
            .approval(&approval_id)
            .unwrap()
            .status,
        ApprovalStatus::Pending
    );

    // 合格批准人批准：按原快照执行，不重问权限（journal 不增加）
    let approved = setup
        .runtime
        .ingest_with_commands(&engine, envelope("P2", "admin", "n1", &wrong_cmd_path))
        .unwrap();
    assert_eq!(approved.approved.len(), 1);
    assert_eq!(approved.approved[0].ticket_id, ticket_id);
    assert!(matches!(
        approved.approved[0].result,
        ActionResult::Succeeded { .. }
    ));
    assert!(matches!(
        approved.command.command,
        Some(CommandOutcome::Replied { ref command, .. }) if command == "approve"
    ));
    assert_eq!(setup.calls.get(), 1);
    assert_eq!(setup.runtime.bus().permissions().journal().len(), 2);
    let store = approvals.lock().unwrap();
    let record = store.record(&approval_id).unwrap();
    assert_eq!(record.approval.status, ApprovalStatus::Approved);
    assert!(record.consumed);
    assert_eq!(store.pending_count(), 0);
    drop(store);

    // 一次性：再次批准同一票据失败且不执行第二次
    let replay = setup
        .runtime
        .ingest_with_commands(&engine, envelope("P2", "admin", "n2", &wrong_cmd_path))
        .unwrap();
    assert!(replay.approved.is_empty());
    assert!(matches!(
        replay.command.command,
        Some(CommandOutcome::Failed { ref error, .. })
            if error.code == ErrorCode::TicketInvalid
    ));
    assert_eq!(setup.calls.get(), 1);
    assert_eq!(setup.runtime.bus().permissions().journal().len(), 2);
}

#[test]
fn approval_auto_approve_executes_immediately_via_tool_and_args_lookup() {
    let crash = SharedCell::new(false);
    let mut setup = ban_runtime(ApprovalPolicy::AutoApprove, crash);
    let ban = action(
        "act-ban",
        "qq:ban",
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"target": "x"}),
    );
    denied_request_id(setup.runtime.call_tool(ban));
    assert_eq!(setup.calls.get(), 0);

    // 用 tool+args 而不是 request_id 申请审批
    let request = action(
        "act-req",
        CCB_REQUEST_APPROVAL,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"tool": "qq:ban", "args": {"target": "x"}}),
    );
    let value = succeeded_value(setup.runtime.call_tool(request));
    assert_eq!(value["status"], "auto_approved");
    assert_eq!(value["result"]["status"], "succeeded");
    assert_eq!(setup.calls.get(), 1);
    assert_eq!(setup.runtime.bus().permissions().journal().len(), 2);
    let store = setup.runtime.approvals();
    let store = store.lock().unwrap();
    let approval = store
        .approval_by_ticket(&TicketId::new(value["ticket_id"].as_str().unwrap()))
        .unwrap();
    assert_eq!(approval.status, ApprovalStatus::Approved);
    assert_eq!(store.pending_count(), 0);
}

#[test]
fn approval_reject_policy_denies_request() {
    let crash = SharedCell::new(false);
    let mut setup = ban_runtime(ApprovalPolicy::Reject, crash);
    let ban = action(
        "act-ban",
        "qq:ban",
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"target": "x"}),
    );
    let request_id = denied_request_id(setup.runtime.call_tool(ban));
    let request = action(
        "act-req",
        CCB_REQUEST_APPROVAL,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"request_id": request_id.as_str()}),
    );
    let result = setup.runtime.call_tool(request);
    assert!(matches!(
        result,
        ActionResult::Failed {
            code: ErrorCode::ApprovalRejected,
            ..
        }
    ));
    assert_eq!(setup.calls.get(), 0);
    assert_eq!(setup.runtime.approvals().lock().unwrap().pending_count(), 0);
}

#[test]
fn approval_expires_and_cannot_be_approved_after_ttl() {
    let crash = SharedCell::new(false);
    let approver = sender("P2", "admin");
    let mut setup = ban_runtime(
        ApprovalPolicy::Pending {
            approver: approver.clone(),
        },
        crash,
    );
    let ban = action(
        "act-ban",
        "qq:ban",
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"target": "x"}),
    );
    let request_id = denied_request_id(setup.runtime.call_tool(ban));
    let request = action(
        "act-req",
        CCB_REQUEST_APPROVAL,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"request_id": request_id.as_str()}),
    );
    let t0 = Instant::now();
    let value = succeeded_value(setup.runtime.call_tool_at(request, t0));
    let ticket_id = TicketId::new(value["ticket_id"].as_str().unwrap());
    let approval_id = ApprovalId::new(value["approval_id"].as_str().unwrap());

    let expired = setup
        .runtime
        .approvals()
        .lock()
        .unwrap()
        .approve_at_by_handle(
            ticket_id.as_str(),
            &approver,
            t0 + Duration::from_secs(DEFAULT_APPROVAL_TTL_SECS + 1),
        );
    assert_eq!(expired, Err(ApprovalError::Expired));
    assert_eq!(
        setup
            .runtime
            .approvals()
            .lock()
            .unwrap()
            .approval(&approval_id)
            .unwrap()
            .status,
        ApprovalStatus::Expired
    );
    assert_eq!(setup.calls.get(), 0);

    let approvals = setup.runtime.approvals();
    let mut engine = CommandEngine::new();
    engine
        .register(
            "approve",
            approval_command_handler(approvals, |approval: &Approval, who| {
                Ok(who == &approval.approver)
            }),
        )
        .unwrap();
    let path = format!("/approve {}", ticket_id.as_str());
    let outcome = setup
        .runtime
        .ingest_with_commands(&engine, envelope("P2", "admin", "n1", &path))
        .unwrap();
    assert!(outcome.approved.is_empty());
    assert!(matches!(
        outcome.command.command,
        Some(CommandOutcome::Failed { ref error, .. })
            if error.code == ErrorCode::ApprovalExpired
    ));
    assert_eq!(setup.calls.get(), 0);
}

#[test]
fn plugin_crash_invalidates_pending_approval() {
    let crash = SharedCell::new(false);
    let approver = sender("P2", "admin");
    let mut setup = ban_runtime(
        ApprovalPolicy::Pending {
            approver: approver.clone(),
        },
        crash.clone(),
    );
    let ban = action(
        "act-ban",
        "qq:ban",
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"target": "x"}),
    );
    let request_id = denied_request_id(setup.runtime.call_tool(ban));
    let request = action(
        "act-req",
        CCB_REQUEST_APPROVAL,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"request_id": request_id.as_str()}),
    );
    let value = succeeded_value(setup.runtime.call_tool(request));
    let ticket_id = TicketId::new(value["ticket_id"].as_str().unwrap());
    let approval_id = ApprovalId::new(value["approval_id"].as_str().unwrap());
    assert_eq!(setup.runtime.approvals().lock().unwrap().pending_count(), 1);

    crash.set(true);
    // 插件崩溃后的任意判定都会让 pending 失效
    let probe = action(
        "act-probe",
        "qq:ban",
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"target": "y"}),
    );
    let probe_result = setup.runtime.call_tool(probe);
    assert!(matches!(probe_result, ActionResult::Denied { .. }));
    assert_eq!(
        setup
            .runtime
            .approvals()
            .lock()
            .unwrap()
            .approval(&approval_id)
            .unwrap()
            .status,
        ApprovalStatus::Invalidated
    );
    let approve_result = setup
        .runtime
        .approvals()
        .lock()
        .unwrap()
        .approve_at_by_handle(ticket_id.as_str(), &approver, Instant::now());
    assert_eq!(approve_result, Err(ApprovalError::Invalidated));
    assert_eq!(setup.calls.get(), 0);
}

#[test]
fn approver_validation_crash_invalidates_pending_approval() {
    let crash = SharedCell::new(false);
    let approver = sender("P2", "admin");
    let mut setup = ban_runtime(
        ApprovalPolicy::Pending {
            approver: approver.clone(),
        },
        crash,
    );
    let ban = action(
        "act-ban",
        "qq:ban",
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"target": "x"}),
    );
    let request_id = denied_request_id(setup.runtime.call_tool(ban));
    let request = action(
        "act-req",
        CCB_REQUEST_APPROVAL,
        "P1",
        "u1",
        TargetKind::Room,
        "P2",
        json!({"request_id": request_id.as_str()}),
    );
    let value = succeeded_value(setup.runtime.call_tool(request));
    let ticket_id = TicketId::new(value["ticket_id"].as_str().unwrap());
    let approval_id = ApprovalId::new(value["approval_id"].as_str().unwrap());

    let approvals = setup.runtime.approvals();
    let mut engine = CommandEngine::new();
    engine
        .register(
            "approve",
            approval_command_handler(approvals, |_approval: &Approval, _who| {
                Err("validator crashed".into())
            }),
        )
        .unwrap();
    let path = format!("/approve {}", ticket_id.as_str());
    let outcome = setup
        .runtime
        .ingest_with_commands(&engine, envelope("P2", "admin", "n1", &path))
        .unwrap();
    assert!(outcome.approved.is_empty());
    assert!(matches!(
        outcome.command.command,
        Some(CommandOutcome::Failed { ref error, .. })
            if error.code == ErrorCode::ApprovalRejected
    ));
    assert_eq!(
        setup
            .runtime
            .approvals()
            .lock()
            .unwrap()
            .approval(&approval_id)
            .unwrap()
            .status,
        ApprovalStatus::Invalidated
    );
    assert_eq!(setup.calls.get(), 0);
}

struct SuPlugin {
    allowed_target: SenderRef,
    deny_su: bool,
}

impl PermissionPlugin for SuPlugin {
    fn evaluate(&self, request: &PermissionRequest) -> Result<Verdict, String> {
        match request.tool.as_str() {
            "ccb:su" => Ok(if self.deny_su {
                Verdict::Deny
            } else {
                Verdict::Allow
            }),
            "qq:post" => Ok(if request.effective_sender == self.allowed_target {
                Verdict::Allow
            } else {
                Verdict::Deny
            }),
            _ => Ok(Verdict::Allow),
        }
    }

    fn request_approval(&self, request: &PermissionRequest) -> Result<ApprovalPolicy, String> {
        if request.tool == "ccb:su" {
            let target: SenderRef = serde_json::from_value(request.args["target"].clone())
                .map_err(|e| format!("bad target: {e}"))?;
            Ok(ApprovalPolicy::Pending { approver: target })
        } else {
            Ok(ApprovalPolicy::Reject)
        }
    }
}

fn su_runtime(
    allowed_target: SenderRef,
    deny_su: bool,
) -> (Runtime<MemoryRepository>, Arc<Mutex<Vec<Action>>>) {
    let executed = Arc::new(Mutex::new(Vec::new()));
    let executed_for_tool = executed.clone();
    let runtime = build_runtime(
        Box::new(SuPlugin {
            allowed_target,
            deny_su,
        }),
        vec![room("P1", "a1"), room("P2", "a2")],
        move |registry| {
            registry
                .register(
                    descriptor("qq:post", ToolLayer::Curated, &["p"]),
                    Box::new(ToolFn(move |action: &Action| {
                        executed_for_tool.lock().unwrap().push(action.clone());
                        Ok(json!({"posted": true}))
                    })),
                )
                .unwrap();
        },
    );
    (runtime, executed)
}

fn su_action(target: &SenderRef, inner: Value) -> Action {
    action(
        "act-su",
        CCB_SU,
        "P1",
        "agent",
        TargetKind::Room,
        "P2",
        json!({
            "target": {"room_id": target.room_id.as_str(), "sender_id": target.sender_id.as_str()},
            "action": inner
        }),
    )
}

#[test]
fn su_judges_outer_by_requester_and_inner_by_effective_sender() {
    let target = sender("P2", "UserA");
    let (mut runtime, executed) = su_runtime(target.clone(), false);
    let approvals = runtime.approvals();
    let mut engine = CommandEngine::new();
    engine
        .register(
            "approve",
            approval_command_handler(approvals, |approval: &Approval, who| {
                Ok(who == &approval.approver)
            }),
        )
        .unwrap();
    let wrapper = su_action(
        &target,
        json!({
            "action_type": "qq:post",
            "target_kind": "room",
            "target_id": "P1",
            "args": {"text": "hello"}
        }),
    );
    let value = succeeded_value(runtime.call_tool(wrapper.clone()));
    assert_eq!(value["status"], "pending");
    assert_eq!(value["approver"]["sender_id"], "UserA");
    assert_eq!(executed.lock().unwrap().len(), 0);
    assert_eq!(runtime.bus().permissions().journal().len(), 1);
    assert_eq!(
        runtime.bus().permissions().journal().records()[0]
            .request
            .tool,
        "ccb:su"
    );
    assert_eq!(
        runtime.bus().permissions().journal().records()[0]
            .request
            .effective_sender,
        sender("P1", "agent")
    );
    assert_eq!(
        runtime.bus().permissions().journal().records()[0]
            .audit
            .verdict,
        Verdict::Allow
    );

    let ticket_id = TicketId::new(value["ticket_id"].as_str().unwrap());
    let path = format!("/approve {}", ticket_id.as_str());
    let outcome = runtime
        .ingest_with_commands(&engine, envelope("P2", "UserA", "n1", &path))
        .unwrap();
    assert_eq!(outcome.approved.len(), 1);
    let ActionResult::Succeeded {
        value: approved_value,
    } = &outcome.approved[0].result
    else {
        panic!("approved su should succeed");
    };
    assert_eq!(approved_value["su"]["requester"]["sender_id"], "agent");
    assert_eq!(
        approved_value["su"]["effective_sender"]["sender_id"],
        "UserA"
    );
    assert_eq!(approved_value["su"]["inner_action"], "qq:post");
    assert_eq!(approved_value["result"], json!({"posted": true}));

    let calls = executed.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].sender, sender("P1", "agent"));
    assert_eq!(calls[0].effective_sender, target);
    drop(calls);

    let journal = runtime.bus().permissions().journal();
    assert_eq!(journal.len(), 2);
    assert_eq!(journal.records()[1].request.tool, "qq:post");
    assert_eq!(
        journal.records()[1].request.requester,
        sender("P1", "agent")
    );
    assert_eq!(journal.records()[1].request.effective_sender, target);
    assert_eq!(journal.records()[1].audit.verdict, Verdict::Allow);
    drop(journal);

    // 内层按 effective_sender 判定：无权限 target 即使本人同意也会被拒绝
    let other = sender("P2", "OtherUser");
    let wrapper_other = su_action(
        &other,
        json!({
            "action_type": "qq:post",
            "target_kind": "room",
            "target_id": "P1",
            "args": {"text": "hello"}
        }),
    );
    let other_pending = succeeded_value(runtime.call_tool(wrapper_other));
    assert_eq!(other_pending["status"], "pending");
    let other_ticket = TicketId::new(other_pending["ticket_id"].as_str().unwrap());
    let outcome = runtime
        .ingest_with_commands(
            &engine,
            envelope(
                "P2",
                "OtherUser",
                "n2",
                &format!("/approve {}", other_ticket.as_str()),
            ),
        )
        .unwrap();
    assert!(matches!(
        outcome.approved[0].result,
        ActionResult::Denied { .. }
    ));
    assert_eq!(executed.lock().unwrap().len(), 1);
    let journal = runtime.bus().permissions().journal();
    let last = journal.records().last().unwrap();
    assert_eq!(last.request.tool, "qq:post");
    assert_eq!(last.request.effective_sender, other);
    assert_eq!(last.audit.verdict, Verdict::Deny);
    drop(journal);

    // 禁止递归 su
    let nested = su_action(
        &target,
        json!({
            "action_type": "ccb:su",
            "target_kind": "room",
            "target_id": "P1",
            "args": {}
        }),
    );
    let result = runtime.call_tool(nested);
    assert!(matches!(
        result,
        ActionResult::Failed {
            code: ErrorCode::InvalidArgument,
            ..
        }
    ));
    assert_eq!(executed.lock().unwrap().len(), 1);

    // 自然语言不是授权：普通消息不触发任何判定或执行
    let journal_len_before = { runtime.bus().permissions().journal().len() };
    runtime
        .ingest_with_commands(
            &engine,
            envelope("P1", "agent", "n-nl", "ccb:su P2/UserA qq:post hello"),
        )
        .unwrap();
    assert_eq!(executed.lock().unwrap().len(), 1);
    assert_eq!(
        { runtime.bus().permissions().journal().len() },
        journal_len_before
    );

    // 工具调用但没有显式 target/action 也不行
    let malformed = action(
        "act-malformed",
        CCB_SU,
        "P1",
        "agent",
        TargetKind::Room,
        "P2",
        ccb_proto::content::text_content("su UserA"),
    );
    let result = runtime.call_tool(malformed);
    assert!(matches!(
        result,
        ActionResult::Failed {
            code: ErrorCode::InvalidArgument,
            ..
        }
    ));
    assert_eq!(executed.lock().unwrap().len(), 1);
}

#[test]
fn su_target_approval_policy_requires_target_approver() {
    let target = sender("P2", "UserA");
    let (mut runtime, executed) = su_runtime(target.clone(), true);
    let approvals = runtime.approvals();
    let mut engine = CommandEngine::new();
    engine
        .register(
            "approve",
            approval_command_handler(approvals, |approval: &Approval, who| {
                Ok(who == &approval.approver)
            }),
        )
        .unwrap();

    let wrapper = su_action(
        &target,
        json!({
            "action_type": "qq:post",
            "target_kind": "room",
            "target_id": "P1",
            "args": {"text": "hello"}
        }),
    );
    let request_id = denied_request_id(runtime.call_tool(wrapper));
    assert_eq!(executed.lock().unwrap().len(), 0);

    let req = action(
        "act-req",
        CCB_REQUEST_APPROVAL,
        "P1",
        "agent",
        TargetKind::Room,
        "P2",
        json!({"request_id": request_id.as_str()}),
    );
    let value = succeeded_value(runtime.call_tool(req));
    assert_eq!(value["status"], "pending");
    assert_eq!(value["approver"]["sender_id"], "UserA");
    let ticket_id = TicketId::new(value["ticket_id"].as_str().unwrap());
    let path = format!("/approve {}", ticket_id.as_str());

    // 目标 UserA 批准后，执行原 su 快照；外层不重问，内层仍按 target 判定
    let outcome = runtime
        .ingest_with_commands(&engine, envelope("P2", "UserA", "n1", &path))
        .unwrap();
    assert_eq!(outcome.approved.len(), 1);
    assert!(matches!(
        outcome.approved[0].result,
        ActionResult::Succeeded { ref value } if value["result"]["posted"] == json!(true)
    ));
    let calls = executed.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].effective_sender, target);
    drop(calls);

    let journal = runtime.bus().permissions().journal();
    assert_eq!(journal.len(), 3);
    assert_eq!(journal.records()[0].request.tool, "ccb:su");
    assert_eq!(journal.records()[0].audit.verdict, Verdict::Deny);
    assert_eq!(journal.records()[1].request.tool, "ccb:request_approval");
    assert_eq!(journal.records()[1].audit.verdict, Verdict::Allow);
    assert_eq!(journal.records()[2].request.tool, "qq:post");
    assert_eq!(journal.records()[2].request.effective_sender, target);
    assert_eq!(journal.records()[2].audit.verdict, Verdict::Allow);
}

#[test]
fn strict_fallback_does_not_allow_su_and_member_directory_works() {
    let mut bridge = Bridge::new("bridge-1", MemoryRepository::new());
    bridge.register_room(room("P1", "a1"));
    bridge.register_room(room("P2", "a2"));
    let mut registry = ToolRegistry::new();
    register_builtin_descriptors(&mut registry).unwrap();
    let config = PermissionConfig {
        authority: None,
        mode: PermissionMode::Strict,
        fallback: FallbackMode::Strict,
        strict: StrictConfig {
            allowlist: PermissionChars::from_iter([
                "s".to_string(),
                "d".to_string(),
                "a".to_string(),
            ]),
        },
        admins: vec![],
    };
    let mut runtime = Runtime::new(
        bridge,
        ActionBus::new(registry, PermissionService::new(config)),
    );
    let target = sender("P2", "UserA");
    let wrapper = su_action(
        &target,
        json!({
            "action_type": "ccb:send",
            "target_kind": "room",
            "target_id": "P2",
            "args": {"content": {"text": "hi"}}
        }),
    );
    assert!(matches!(
        runtime.call_tool(wrapper),
        ActionResult::Denied { .. }
    ));
    assert_eq!(runtime.bus().permissions().journal().len(), 1);

    let mut directory = MemberDirectory::new();
    let human = sender("P1", "human");
    let member = RoomMember {
        sender: human.clone(),
        roles: BTreeSet::from(["admin".to_string()]),
        permission_chars: PermissionChars::from_iter(["s".to_string()]),
    };
    directory.upsert(member.clone());
    assert_eq!(directory.get(&human), Some(&member));
    assert_eq!(directory.len(), 1);
    assert_eq!(directory.remove(&human), Some(member));
    assert!(directory.is_empty());
}

#[test]
fn wide_mode_su_requires_target_approval_and_executes_after_approve() {
    let executed = Arc::new(Mutex::new(Vec::new()));
    let executed_for_tool = executed.clone();
    let mut bridge = Bridge::new("bridge-1", MemoryRepository::new());
    bridge.register_room(room("P1", "a1"));
    bridge.register_room(room("P2", "a2"));
    let mut registry = ToolRegistry::new();
    register_builtin_descriptors(&mut registry).unwrap();
    registry
        .register(
            descriptor("qq:post", ToolLayer::Curated, &["p"]),
            Box::new(ToolFn(move |action: &Action| {
                executed_for_tool.lock().unwrap().push(action.clone());
                Ok(json!({"posted": true}))
            })),
        )
        .unwrap();
    let config = PermissionConfig {
        authority: None,
        mode: PermissionMode::Wide,
        fallback: FallbackMode::Strict,
        strict: StrictConfig::default(),
        admins: vec![],
    };
    let mut runtime = Runtime::new(
        bridge,
        ActionBus::new(registry, PermissionService::new(config)),
    );
    let approvals = runtime.approvals();
    let mut engine = CommandEngine::new();
    engine
        .register(
            "approve",
            approval_command_handler(approvals, |approval: &Approval, who| {
                Ok(approval.snapshot.tool == "ccb:su" && who == &approval.approver)
            }),
        )
        .unwrap();
    let target = sender("P2", "UserA");
    let wrapper = su_action(
        &target,
        json!({
            "action_type": "qq:post",
            "target_kind": "room",
            "target_id": "P1",
            "args": {"text": "hello"}
        }),
    );
    let value = succeeded_value(runtime.call_tool(wrapper));
    assert_eq!(value["status"], "pending");
    assert_eq!(value["approver"]["sender_id"], "UserA");
    assert_eq!(executed.lock().unwrap().len(), 0);
    let ticket = TicketId::new(value["ticket_id"].as_str().unwrap());
    let outcome = runtime
        .ingest_with_commands(
            &engine,
            envelope(
                "P2",
                "UserA",
                "n1",
                &format!("/approve {}", ticket.as_str()),
            ),
        )
        .unwrap();
    assert_eq!(outcome.approved.len(), 1);
    assert!(matches!(
        outcome.approved[0].result,
        ActionResult::Succeeded { .. }
    ));
    assert_eq!(executed.lock().unwrap().len(), 1);
}

#[test]
fn approved_execution_is_queued_and_does_not_block_gateway() {
    use std::sync::mpsc;

    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let mut bridge = Bridge::new("bridge-1", MemoryRepository::new());
    bridge.register_room(room("P1", "a1"));
    bridge.register_room(room("P2", "a2"));
    let mut registry = ToolRegistry::new();
    register_builtin_descriptors(&mut registry).unwrap();
    registry
        .register(
            descriptor("qq:post", ToolLayer::Curated, &["p"]),
            Box::new(ToolFn(move |_action: &Action| {
                let _ = started_tx.send(());
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .map_err(|error| {
                        CoreError::new(ErrorCode::Internal, format!("release timeout: {error}"))
                    })?;
                Ok(json!({"posted": true}))
            })),
        )
        .unwrap();
    let config = PermissionConfig {
        authority: None,
        mode: PermissionMode::Wide,
        fallback: FallbackMode::Strict,
        strict: StrictConfig::default(),
        admins: vec![],
    };
    let mut runtime = Runtime::new(
        bridge,
        ActionBus::new(registry, PermissionService::new(config)),
    );
    let approvals = runtime.approvals();
    let mut engine = CommandEngine::new();
    engine
        .register(
            "approve",
            approval_command_handler(approvals, |approval: &Approval, who| {
                Ok(approval.snapshot.tool == "ccb:su" && who == &approval.approver)
            }),
        )
        .unwrap();
    let (approved_tx, approved_rx) = mpsc::channel();
    runtime.set_approved_sink(approved_tx);
    let mut worker = runtime.fork_worker();
    let (result_tx, result_rx) = mpsc::channel();
    let worker_handle = std::thread::spawn(move || {
        while let Ok(item) = approved_rx.recv() {
            let result = worker.execute_approved_action(&item.action);
            let _ = result_tx.send(result);
        }
    });

    let target = sender("P2", "UserA");
    let wrapper = su_action(
        &target,
        json!({
            "action_type": "qq:post",
            "target_kind": "room",
            "target_id": "P1",
            "args": {"text": "hello"}
        }),
    );
    let value = succeeded_value(runtime.call_tool(wrapper));
    let ticket = TicketId::new(value["ticket_id"].as_str().unwrap());
    let started = Instant::now();
    let outcome = runtime
        .ingest_with_commands(
            &engine,
            envelope(
                "P2",
                "UserA",
                "n1",
                &format!("/approve {}", ticket.as_str()),
            ),
        )
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "approve took {elapsed:?}"
    );
    assert_eq!(outcome.approved.len(), 1);
    let queued = succeeded_value_value(&outcome.approved[0].result);
    assert_eq!(queued["status"], "queued");

    started_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("worker should reach tool");
    release_tx.send(()).unwrap();
    let result = result_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("worker should finish");
    assert!(matches!(result, ActionResult::Succeeded { .. }));
    drop(runtime);
    worker_handle.join().unwrap();
}

fn succeeded_value_value(result: &ActionResult) -> Value {
    match result {
        ActionResult::Succeeded { value } => value.clone(),
        other => panic!("expected success, got {other:?}"),
    }
}
