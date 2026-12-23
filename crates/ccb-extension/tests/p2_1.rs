use ccb_core::error::CoreError;
use ccb_extension::bootstrap::{
    BootstrapConfig, FallbackMode, PermissionConfig, PermissionMode, StrictConfig,
};
use ccb_extension::bus::{ActionBus, ActionResult};
use ccb_extension::permission::{PermissionPlugin, PermissionService};
use ccb_extension::registry::{ToolFn, ToolRegistry};
use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::*;
use ccb_proto::permission::{PermissionChars, PermissionRequest, ToolClass, Verdict};
use ccb_proto::room::SenderRef;
use ccb_proto::tool::{ToolDescriptor, ToolLayer};
use serde_json::{Value, json};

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

fn registry_with(descriptor: ToolDescriptor) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry
        .register(
            descriptor,
            Box::new(ToolFn(|action: &Action| Ok(json!({"echo": action.args})))),
        )
        .unwrap();
    registry
}

fn action(tool: &str, who: &str) -> Action {
    Action {
        id: ActionId::new("act-1"),
        action_type: tool.into(),
        source_room_id: RoomId::new("qq:1"),
        sender: sender("qq:1", who),
        effective_sender: sender("qq:1", who),
        target_kind: TargetKind::Room,
        target_id: "qq:2".into(),
        args: json!({"text": "hi"}),
        permission_chars: PermissionChars::default(),
        status: ActionStatus::Pending,
    }
}

fn config(mode: PermissionMode) -> PermissionConfig {
    PermissionConfig {
        authority: Some(PluginId::new("official.permission")),
        mode,
        fallback: FallbackMode::Strict,
        strict: StrictConfig::default(),
        admins: vec![],
    }
}

struct StubPlugin {
    result: Result<Verdict, String>,
}

impl PermissionPlugin for StubPlugin {
    fn evaluate(&self, _request: &PermissionRequest) -> Result<Verdict, String> {
        self.result.clone()
    }
}

#[test]
fn bootstrap_parses_trust_root_and_validates() {
    let toml = r#"
[permission]
authority = "official.permission"
mode = "plugin"
fallback = "strict"

[permission.strict]
allowlist = ["m", "r"]

[[permission.admins]]
room_id = "qq:1"
sender_id = "owner"
"#;
    let config = BootstrapConfig::from_toml_str(toml).unwrap();
    assert_eq!(config.permission.mode, PermissionMode::Plugin);
    assert_eq!(config.permission.fallback, FallbackMode::Strict);
    assert_eq!(
        config.permission.authority.as_ref().unwrap().as_str(),
        "official.permission"
    );
    assert!(config.permission.strict.allowlist.contains("r"));
    assert_eq!(config.permission.admins, vec![sender("qq:1", "owner")]);

    let missing_authority = r#"
[permission]
mode = "plugin"
"#;
    assert!(BootstrapConfig::from_toml_str(missing_authority).is_err());

    let unknown_field = r#"
[permission]
mode = "wide"
unknown_key = true
"#;
    assert!(BootstrapConfig::from_toml_str(unknown_field).is_err());

    let defaults = r#"
[permission]
"#;
    let parsed = BootstrapConfig::from_toml_str(defaults).unwrap();
    assert_eq!(parsed.permission.mode, PermissionMode::Wide);
    assert_eq!(parsed.permission.fallback, FallbackMode::Strict);
}

#[test]
fn ordinary_tool_call_is_allowed_and_journalled_in_wide_mode() {
    let mut bus = ActionBus::new(
        registry_with(descriptor("ccb:send", ToolLayer::Neutral, &["s"])),
        PermissionService::new(config(PermissionMode::Wide)),
    );

    let result = bus.execute(action("ccb:send", "u1"));
    assert_eq!(
        result,
        ActionResult::Succeeded {
            value: json!({"echo": {"text": "hi"}})
        }
    );

    let journal = bus.permissions().journal();
    assert_eq!(journal.len(), 1);
    let record = &journal.records()[0];
    assert_eq!(record.request.tool, "ccb:send");
    assert_eq!(record.audit.verdict, Verdict::Allow);
    assert!(record.audit.reason.contains("wide"));
    assert_eq!(record.request.id, record.audit.request_id);
    assert!(matches!(
        journal.for_request(&record.request.id),
        Some(found) if found == record
    ));
}

#[test]
fn strict_uses_allowlist_then_admin_rescue_then_denies() {
    let mut strict = StrictConfig::default();
    strict.allowlist.insert("r");
    let cfg = PermissionConfig {
        authority: Some(PluginId::new("official.permission")),
        mode: PermissionMode::Strict,
        fallback: FallbackMode::Strict,
        strict,
        admins: vec![sender("qq:1", "owner")],
    };

    // 只读字符在 allowlist -> allow
    let mut read_bus = ActionBus::new(
        registry_with(descriptor("ccb:read", ToolLayer::Neutral, &["r"])),
        PermissionService::new(cfg.clone()),
    );
    assert!(matches!(
        read_bus.execute(action("ccb:read", "u1")),
        ActionResult::Succeeded { .. }
    ));

    // 写字符不在 allowlist，普通 sender -> deny，但仍留 journal
    let mut write_bus = ActionBus::new(
        registry_with(descriptor("ccb:send", ToolLayer::Neutral, &["w"])),
        PermissionService::new(cfg.clone()),
    );
    let denied = write_bus.execute(action("ccb:send", "u1"));
    assert!(matches!(denied, ActionResult::Denied { .. }));
    assert_eq!(write_bus.permissions().journal().len(), 1);
    assert_eq!(
        write_bus.permissions().journal().records()[0].audit.verdict,
        Verdict::Deny
    );

    // 同一请求换配置管理员 -> 救生通道 allow，reason 可见
    let mut admin_bus = ActionBus::new(
        registry_with(descriptor("ccb:send", ToolLayer::Neutral, &["w"])),
        PermissionService::new(cfg),
    );
    assert!(matches!(
        admin_bus.execute(action("ccb:send", "owner")),
        ActionResult::Succeeded { .. }
    ));
    let journal = admin_bus.permissions().journal();
    let record = &journal.records()[0];
    assert!(record.audit.reason.contains("admin rescue"));
}

#[test]
fn plugin_mode_denies_and_falls_back_to_strict_on_plugin_failure() {
    // 插件明确 deny
    let mut deny_bus = ActionBus::new(
        registry_with(descriptor("ccb:send", ToolLayer::Neutral, &["w"])),
        PermissionService::with_plugin(
            config(PermissionMode::Plugin),
            Box::new(StubPlugin {
                result: Ok(Verdict::Deny),
            }),
        ),
    );
    assert!(matches!(
        deny_bus.execute(action("ccb:send", "u1")),
        ActionResult::Denied { .. }
    ));

    // 插件不可用 -> strict fallback；空 allowlist + 非管理员 -> deny
    let mut fallback_bus = ActionBus::new(
        registry_with(descriptor("ccb:send", ToolLayer::Neutral, &["w"])),
        PermissionService::with_plugin(
            config(PermissionMode::Plugin),
            Box::new(StubPlugin {
                result: Err("plugin crashed".into()),
            }),
        ),
    );
    assert!(matches!(
        fallback_bus.execute(action("ccb:send", "u1")),
        ActionResult::Denied { .. }
    ));
    let journal = fallback_bus.permissions().journal();
    let record = &journal.records()[0];
    assert!(record.audit.reason.contains("fallback strict"));
    assert!(record.audit.reason.contains("plugin crashed"));

    // 插件不可用但请求字符在白名单 -> fallback strict allow
    let mut strict = StrictConfig::default();
    strict.allowlist.insert("w");
    let cfg = PermissionConfig {
        strict,
        ..config(PermissionMode::Plugin)
    };
    let mut allowed_bus = ActionBus::new(
        registry_with(descriptor("ccb:send", ToolLayer::Neutral, &["w"])),
        PermissionService::with_plugin(
            cfg,
            Box::new(StubPlugin {
                result: Err("plugin crashed".into()),
            }),
        ),
    );
    assert!(matches!(
        allowed_bus.execute(action("ccb:send", "u1")),
        ActionResult::Succeeded { .. }
    ));
}

#[test]
fn action_bus_fails_unknown_tool_and_registry_validates_descriptors() {
    let mut bus = ActionBus::new(
        registry_with(descriptor("ccb:send", ToolLayer::Neutral, &["s"])),
        PermissionService::new(config(PermissionMode::Wide)),
    );
    assert_eq!(
        bus.execute(action("qq:poke", "u1")),
        ActionResult::Failed {
            code: ErrorCode::NotFound,
            message: "unknown tool qq:poke".into()
        }
    );
    assert!(bus.permissions().journal().is_empty());

    let mut registry = ToolRegistry::new();
    let exec = || -> Box<ToolFn<fn(&Action) -> Result<Value, CoreError>>> {
        Box::new(ToolFn(|_action: &Action| Ok(json!({}))))
    };
    registry
        .register(descriptor("ccb:send", ToolLayer::Neutral, &["s"]), exec())
        .unwrap();
    let duplicate = registry.register(descriptor("ccb:send", ToolLayer::Neutral, &["s"]), exec());
    assert!(duplicate.is_err());
    let bad_layer = registry.register(descriptor("ccb:send", ToolLayer::Curated, &["s"]), exec());
    assert!(bad_layer.is_err());
    assert_eq!(registry.descriptors().count(), 1);
}

#[test]
fn strict_admin_rescue_uses_effective_sender_not_requester() {
    let cfg = PermissionConfig {
        authority: Some(PluginId::new("official.permission")),
        mode: PermissionMode::Strict,
        fallback: FallbackMode::Strict,
        strict: StrictConfig::default(),
        admins: vec![sender("qq:1", "owner")],
    };
    let mut bus = ActionBus::new(
        registry_with(descriptor("ccb:send", ToolLayer::Neutral, &["s"])),
        PermissionService::new(cfg),
    );
    // admin 作为 requester 委托给无权限的 effective_sender 时，不能触发 admin rescue
    let mut delegated = action("ccb:send", "owner");
    delegated.effective_sender = sender("qq:1", "u1");
    assert!(matches!(
        bus.execute(delegated),
        ActionResult::Denied { .. }
    ));
    // 反过来 effective_sender 才是 admin，才允许救生通道
    let mut direct = action("ccb:send", "u1");
    direct.effective_sender = sender("qq:1", "owner");
    assert!(matches!(
        bus.execute(direct),
        ActionResult::Succeeded { .. }
    ));
}
