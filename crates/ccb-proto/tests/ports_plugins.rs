use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::ids::*;
use ccb_proto::permission::{PermissionChars, ToolClass};
use ccb_proto::plugin::{PluginCapability, PluginManifest, PluginTransport};
use ccb_proto::port::{
    ActionAck, ActionSubmitPort, AgentPushPort, DeliverOutcome, DeliverRequest, InboundEnvelope,
    InboundPort, IngestOutcome, OutboundPort, PortError,
};
use ccb_proto::room::SenderRef;
use ccb_proto::tool::{ToolDescriptor, ToolLayer};
use serde_json::json;

struct FakeAdapter {
    sent: std::cell::RefCell<Vec<DeliverRequest>>,
}

impl OutboundPort for FakeAdapter {
    fn deliver(&self, request: DeliverRequest) -> Result<DeliverOutcome, PortError> {
        self.sent.borrow_mut().push(request);
        Ok(DeliverOutcome::Sent {
            parts: ccb_proto::message::whole_parts(vec!["native-1".into()]),
        })
    }
}

impl AgentPushPort for FakeAdapter {
    fn push(&self, request: DeliverRequest) -> Result<DeliverOutcome, PortError> {
        self.deliver(request)
    }
}

struct FakeCore;

impl InboundPort for FakeCore {
    fn ingest(&self, envelope: InboundEnvelope) -> Result<IngestOutcome, PortError> {
        if envelope.origin_bridge_id.as_deref() == Some("self") {
            return Ok(IngestOutcome::IgnoredEcho);
        }
        Ok(IngestOutcome::Accepted {
            message_id: MessageId::new(format!("msg:{}", envelope.native_message_id)),
        })
    }
}

impl ActionSubmitPort for FakeCore {
    fn submit(&self, action: Action) -> Result<ActionAck, PortError> {
        Ok(ActionAck::Accepted {
            action_id: action.id,
        })
    }
}

#[test]
fn inbound_envelope_and_outcomes_round_trip() {
    let envelope = InboundEnvelope {
        room_id: RoomId::new("qq:1"),
        sender_id: SenderId::new("u1"),
        native_message_id: "n-1".into(),
        content: ccb_proto::content::text_content("hi"),
        reply_to_native_ids: vec!["n-0".into()],
        origin_bridge_id: None,
        sender_profile: None,
    };
    assert_eq!(
        serde_json::from_value::<InboundEnvelope>(serde_json::to_value(&envelope).unwrap())
            .unwrap(),
        envelope
    );

    for outcome in [
        IngestOutcome::Accepted {
            message_id: MessageId::new("m1"),
        },
        IngestOutcome::Duplicate {
            message_id: MessageId::new("m1"),
        },
        IngestOutcome::IgnoredEcho,
    ] {
        assert_eq!(
            serde_json::from_value::<IngestOutcome>(serde_json::to_value(&outcome).unwrap())
                .unwrap(),
            outcome
        );
    }
    assert_eq!(
        serde_json::to_value(IngestOutcome::IgnoredEcho).unwrap(),
        json!({"outcome": "ignored_echo"})
    );
}

#[test]
fn deliver_outcome_distinguishes_sent_failed_unknown() {
    assert_eq!(
        serde_json::from_value::<DeliverOutcome>(
            serde_json::to_value(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec!["n1".into()])
            })
            .unwrap()
        )
        .unwrap(),
        DeliverOutcome::Sent {
            parts: ccb_proto::message::whole_parts(vec!["n1".into()])
        }
    );
    assert_eq!(
        serde_json::from_value::<DeliverOutcome>(
            serde_json::to_value(DeliverOutcome::Failed {
                error: "timeout".into(),
                retryable: true
            })
            .unwrap()
        )
        .unwrap(),
        DeliverOutcome::Failed {
            error: "timeout".into(),
            retryable: true
        }
    );
    assert_eq!(
        serde_json::from_value::<DeliverOutcome>(
            serde_json::to_value(DeliverOutcome::Unknown { error: None }).unwrap()
        )
        .unwrap(),
        DeliverOutcome::Unknown { error: None }
    );
    assert_eq!(
        serde_json::from_value::<DeliverOutcome>(
            serde_json::to_value(DeliverOutcome::Skipped {
                reason: "slow mode".into()
            })
            .unwrap()
        )
        .unwrap(),
        DeliverOutcome::Skipped {
            reason: "slow mode".into()
        }
    );
    assert_eq!(
        serde_json::to_value(DeliverOutcome::Skipped {
            reason: "slow mode".into()
        })
        .unwrap(),
        json!({"status": "skipped", "reason": "slow mode"})
    );
}

#[test]
fn ports_are_usable_by_fake_implementations() {
    let core = FakeCore;
    let adapter = FakeAdapter {
        sent: std::cell::RefCell::new(Vec::new()),
    };

    let accepted = core
        .ingest(InboundEnvelope {
            room_id: RoomId::new("qq:1"),
            sender_id: SenderId::new("u1"),
            native_message_id: "n-1".into(),
            content: ccb_proto::content::text_content("hi"),
            reply_to_native_ids: Vec::new(),
            origin_bridge_id: None,
            sender_profile: None,
        })
        .unwrap();
    assert!(matches!(accepted, IngestOutcome::Accepted { .. }));

    let echo = core
        .ingest(InboundEnvelope {
            room_id: RoomId::new("qq:1"),
            sender_id: SenderId::new("bot"),
            native_message_id: "n-2".into(),
            content: ccb_proto::content::text_content("relayed"),
            reply_to_native_ids: Vec::new(),
            origin_bridge_id: Some("self".into()),
            sender_profile: None,
        })
        .unwrap();
    assert_eq!(echo, IngestOutcome::IgnoredEcho);

    let req = DeliverRequest {
        message_id: MessageId::new("m1"),
        target_room_id: RoomId::new("qq:2"),
        origin_room_id: RoomId::new("qq:1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("hello"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    };
    assert_eq!(
        adapter.push(req.clone()).unwrap(),
        DeliverOutcome::Sent {
            parts: ccb_proto::message::whole_parts(vec!["native-1".into()])
        }
    );
    assert_eq!(adapter.sent.borrow().as_slice(), &[req]);

    let action = Action {
        id: ActionId::new("act-1"),
        action_type: "ccb:send".into(),
        source_room_id: RoomId::new("opencode:1"),
        sender: SenderRef::new(RoomId::new("opencode:1"), SenderId::new("agent")),
        effective_sender: SenderRef::new(RoomId::new("opencode:1"), SenderId::new("agent")),
        target_kind: TargetKind::Room,
        target_id: "qq:1".into(),
        args: ccb_proto::content::text_content("hi"),
        permission_chars: PermissionChars::default(),
        status: ActionStatus::Pending,
    };
    assert_eq!(
        core.submit(action.clone()).unwrap(),
        ActionAck::Accepted {
            action_id: ActionId::new("act-1")
        }
    );
}

fn tool(name: &str, layer: ToolLayer, plugin: &str) -> ToolDescriptor {
    ToolDescriptor {
        name: name.into(),
        plugin_id: PluginId::new(plugin),
        layer,
        class_a_f: ToolClass::A,
        permission_chars: PermissionChars::default(),
        input_schema: json!({"type": "object"}),
        execution: json!({"kind": "builtin"}),
    }
}

#[test]
fn plugin_manifest_defaults_to_stdio_and_round_trips() {
    let manifest: PluginManifest = serde_json::from_value(json!({
        "id": "permission.official",
        "name": "Official Permission Plugin",
        "version": "0.1.0",
        "capabilities": ["permission"],
        "config_schema": {"type": "object"}
    }))
    .unwrap();
    assert_eq!(manifest.transport, PluginTransport::StdioJson);
    assert!(manifest.tools.is_empty());
    manifest.validate().unwrap();

    let v = serde_json::to_value(&manifest).unwrap();
    let round: PluginManifest = serde_json::from_value(v).unwrap();
    assert_eq!(round, manifest);
}

#[test]
fn plugin_manifest_validation() {
    let valid_tool_plugin = PluginManifest {
        id: PluginId::new("plugin.qq"),
        name: "QQ Tools".into(),
        version: "0.1.0".into(),
        capabilities: [PluginCapability::Tool].into_iter().collect(),
        transport: PluginTransport::StdioJson,
        tools: vec![tool("qq:poke", ToolLayer::Curated, "plugin.qq")],
        commands: Vec::new(),
        config_schema: None,
    };
    valid_tool_plugin.validate().unwrap();

    let mut wrong_owner = valid_tool_plugin.clone();
    wrong_owner.tools[0].plugin_id = PluginId::new("other");
    assert!(wrong_owner.validate().is_err());

    let mut missing_cap = valid_tool_plugin.clone();
    missing_cap.capabilities = [PluginCapability::Permission].into_iter().collect();
    assert!(missing_cap.validate().is_err());

    let no_tools = PluginManifest {
        id: PluginId::new("plugin.tool"),
        name: "Tools".into(),
        version: "0.1.0".into(),
        capabilities: [PluginCapability::Tool].into_iter().collect(),
        transport: PluginTransport::StdioJson,
        tools: vec![],
        commands: Vec::new(),
        config_schema: None,
    };
    assert!(no_tools.validate().is_err());

    let no_caps = PluginManifest {
        id: PluginId::new("plugin.empty"),
        name: "Empty".into(),
        version: "0.1.0".into(),
        capabilities: Default::default(),
        transport: PluginTransport::StdioJson,
        tools: vec![],
        commands: Vec::new(),
        config_schema: None,
    };
    assert!(no_caps.validate().is_err());

    let bad_layer = PluginManifest {
        id: PluginId::new("plugin.bad"),
        name: "Bad".into(),
        version: "0.1.0".into(),
        capabilities: [PluginCapability::Tool].into_iter().collect(),
        transport: PluginTransport::StdioJson,
        tools: vec![tool("ccb:send", ToolLayer::Curated, "plugin.bad")],
        commands: Vec::new(),
        config_schema: None,
    };
    assert!(bad_layer.validate().is_err());
}

#[test]
fn plugin_manifest_validates_declared_commands() {
    use ccb_proto::plugin::CommandDescriptor;

    let valid = PluginManifest {
        id: PluginId::new("plugin.commands"),
        name: "Commands".into(),
        version: "0.1.0".into(),
        capabilities: [PluginCapability::Command].into_iter().collect(),
        transport: PluginTransport::StdioJson,
        tools: Vec::new(),
        commands: vec![
            CommandDescriptor {
                pattern: "approve".into(),
                handler: "approve".into(),
                description: None,
            },
            CommandDescriptor {
                pattern: "reject".into(),
                handler: "reject".into(),
                description: Some("reject a pending ticket".into()),
            },
        ],
        config_schema: None,
    };
    valid.validate().unwrap();

    let mut without_capability = valid.clone();
    without_capability.capabilities = [PluginCapability::Permission].into_iter().collect();
    assert!(without_capability.validate().is_err());

    let mut no_commands = valid.clone();
    no_commands.commands.clear();
    assert!(no_commands.validate().is_err());

    for bad_pattern in ["", "/approve", "two words", "tab\tname"] {
        let mut bad = valid.clone();
        bad.commands[0].pattern = bad_pattern.into();
        assert!(
            bad.validate().is_err(),
            "pattern {bad_pattern:?} must be rejected"
        );
    }

    let mut empty_handler = valid.clone();
    empty_handler.commands[0].handler = "  ".into();
    assert!(empty_handler.validate().is_err());

    let mut duplicate = valid;
    duplicate.commands[1].pattern = "approve".into();
    assert!(duplicate.validate().is_err());
}

#[test]
fn plugin_manifest_cannot_declare_permission_authority() {
    for forbidden in ["permission_authority", "authority", "admins"] {
        let mut v = json!({
            "id": "p",
            "name": "P",
            "version": "0.1.0",
            "capabilities": ["permission"]
        });
        v[forbidden] = json!("p");
        assert!(
            serde_json::from_value::<PluginManifest>(v).is_err(),
            "manifest field {forbidden} must be rejected (trust root lives in bootstrap.toml)"
        );
    }
}
