use crate::bus::ActionResult;
use crate::registry::ToolRegistry;
use ccb_core::bridge::Bridge;
use ccb_core::repository::Repository;
use ccb_proto::action::{Action, TargetKind};
use ccb_proto::error::{ContractViolation, ErrorCode};
use ccb_proto::ids::{MergedRoomId, PluginId, RoomId};
use ccb_proto::permission::{PermissionChars, ToolClass};
use ccb_proto::tool::{ToolDescriptor, ToolLayer};
use serde_json::json;

pub const CCB_SEND: &str = "ccb:send";
pub const CCB_DISPATCH: &str = "ccb:dispatch";
pub const CCB_DISPATCH_RETRY: &str = "ccb:dispatch_retry";
pub const CCB_REQUEST_APPROVAL: &str = "ccb:request_approval";
pub const CCB_SU: &str = "ccb:su";

/// 内置中立工具的基线描述符。`ccb:dispatch*` 的 args schema 见 `dispatch.rs`。
pub fn builtin_descriptors() -> Vec<ToolDescriptor> {
    vec![
        ToolDescriptor {
            name: CCB_SEND.into(),
            plugin_id: PluginId::new("core"),
            layer: ToolLayer::Neutral,
            class_a_f: ToolClass::B,
            permission_chars: PermissionChars::from_iter(["s".to_string()]),
            input_schema: json!({
                "type": "object",
                "required": ["content"],
                "properties": {"content": {}}
            }),
            execution: json!({"kind": "builtin"}),
        },
        ToolDescriptor {
            name: CCB_DISPATCH.into(),
            plugin_id: PluginId::new("core"),
            layer: ToolLayer::Neutral,
            class_a_f: ToolClass::B,
            permission_chars: PermissionChars::from_iter(["d".to_string()]),
            input_schema: json!({
                "type": "object",
                "required": ["merged_room_id", "ops"],
                "properties": {
                    "merged_room_id": {"type": "string"},
                    "ops": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["room_id", "op_type", "args"],
                            "properties": {
                                "room_id": {"type": "string"},
                                "op_type": {"type": "string", "enum": ["message", "tool"]},
                                "args": {"type": "object"}
                            }
                        }
                    }
                }
            }),
            execution: json!({"kind": "builtin"}),
        },
        ToolDescriptor {
            name: CCB_DISPATCH_RETRY.into(),
            plugin_id: PluginId::new("core"),
            layer: ToolLayer::Neutral,
            class_a_f: ToolClass::B,
            permission_chars: PermissionChars::from_iter(["d".to_string()]),
            input_schema: json!({
                "type": "object",
                "required": ["dispatch_id", "ticket_id"],
                "properties": {
                    "dispatch_id": {"type": "string"},
                    "ticket_id": {"type": "string"}
                }
            }),
            execution: json!({"kind": "builtin"}),
        },
        ToolDescriptor {
            name: CCB_REQUEST_APPROVAL.into(),
            plugin_id: PluginId::new("core"),
            layer: ToolLayer::Neutral,
            class_a_f: ToolClass::B,
            permission_chars: PermissionChars::from_iter(["a".to_string()]),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "request_id": {"type": "string"},
                    "tool": {"type": "string"},
                    "args": {}
                }
            }),
            execution: json!({"kind": "builtin"}),
        },
        ToolDescriptor {
            name: CCB_SU.into(),
            plugin_id: PluginId::new("core"),
            layer: ToolLayer::NeutralHighRisk,
            class_a_f: ToolClass::F,
            permission_chars: PermissionChars::from_iter(["u".to_string()]),
            input_schema: json!({
                "type": "object",
                "required": ["target", "action"],
                "properties": {
                    "target": {
                        "type": "object",
                        "required": ["room_id", "sender_id"],
                        "properties": {
                            "room_id": {"type": "string"},
                            "sender_id": {"type": "string"}
                        }
                    },
                    "action": {
                        "type": "object",
                        "required": ["action_type", "target_kind", "target_id"],
                        "properties": {
                            "action_type": {"type": "string"},
                            "target_kind": {"type": "string", "enum": ["room", "merged_room"]},
                            "target_id": {"type": "string"},
                            "args": {}
                        }
                    }
                }
            }),
            execution: json!({"kind": "builtin"}),
        },
    ]
}

pub fn register_builtin_descriptors(registry: &mut ToolRegistry) -> Result<(), ContractViolation> {
    for descriptor in builtin_descriptors() {
        registry.register_descriptor(descriptor)?;
    }
    Ok(())
}

pub fn execute_send<R: Repository>(bridge: &mut Bridge<R>, action: &Action) -> ActionResult {
    let Some(content) = action.args.get("content").cloned() else {
        return ActionResult::Failed {
            code: ErrorCode::InvalidArgument,
            message: "ccb:send requires args.content".into(),
        };
    };
    let speaker = action.effective_sender.sender_id.as_str().to_string();
    let result = match action.target_kind {
        TargetKind::MergedRoom => bridge.send_to_merged_room(
            &action.source_room_id,
            &MergedRoomId::new(action.target_id.clone()),
            speaker,
            content,
        ),
        TargetKind::Room => bridge.send_to_room(
            &action.source_room_id,
            &RoomId::new(action.target_id.clone()),
            speaker,
            content,
        ),
    };
    match result {
        Ok(message_id) => ActionResult::Succeeded {
            value: json!({"message_id": message_id}),
        },
        Err(error) => ActionResult::Failed {
            code: error.code,
            message: error.message,
        },
    }
}

pub fn failed(code: ErrorCode, message: impl Into<String>) -> ActionResult {
    ActionResult::Failed {
        code,
        message: message.into(),
    }
}
