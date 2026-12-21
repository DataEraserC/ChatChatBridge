use crate::bus::ActionResult;
use crate::registry::ToolRegistry;
use ccb_core::bridge::Bridge;
use ccb_core::repository::Repository;
use ccb_proto::action::Action;
use ccb_proto::error::{ContractViolation, ErrorCode};
use ccb_proto::ids::{MessageId, PluginId, RoomId};
use ccb_proto::message::DeliveryKey;
use ccb_proto::permission::{PermissionChars, ToolClass};
use ccb_proto::tool::{ToolDescriptor, ToolLayer};
use serde::Deserialize;
use serde_json::json;

pub const CCB_SEND: &str = "ccb:send";
pub const CCB_DISPATCH: &str = "ccb:dispatch";
pub const CCB_DISPATCH_RETRY: &str = "ccb:dispatch_retry";
pub const CCB_RETRY_DELIVERY: &str = "ccb:retry_delivery";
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
            name: CCB_RETRY_DELIVERY.into(),
            plugin_id: PluginId::new("core"),
            layer: ToolLayer::Neutral,
            class_a_f: ToolClass::B,
            permission_chars: PermissionChars::from_iter(["s".to_string()]),
            input_schema: json!({
                "type": "object",
                "required": ["message_id", "target_room_id"],
                "properties": {
                    "message_id": {"type": "string"},
                    "target_room_id": {"type": "string"}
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
        crate::query::query_descriptor(),
    ]
}

pub fn register_builtin_descriptors(registry: &mut ToolRegistry) -> Result<(), ContractViolation> {
    for descriptor in builtin_descriptors() {
        registry.register_descriptor(descriptor)?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    content: serde_json::Value,
}

pub fn execute_send<R: Repository>(bridge: &mut Bridge<R>, action: &Action) -> ActionResult {
    let args: SendArgs = match serde_json::from_value(action.args.clone()) {
        Ok(args) => args,
        Err(error) => {
            return failed(
                ErrorCode::InvalidArgument,
                format!("invalid ccb:send args: {error}"),
            );
        }
    };
    // 提前按规范内容模型校验，错误形状（例如误用顶层 files 字段）在调用时就明确失败。
    if let Err(message) = ccb_proto::content::parse_content(&args.content) {
        return failed(
            ErrorCode::InvalidArgument,
            format!("invalid ccb:send content: {message}"),
        );
    }
    let speaker = action.effective_sender.sender_id.as_str().to_string();
    let result = bridge.send_from_room(&action.source_room_id, speaker, args.content);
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetryDeliveryArgs {
    message_id: MessageId,
    target_room_id: RoomId,
}

pub fn execute_retry_delivery<R: Repository>(
    bridge: &mut Bridge<R>,
    action: &Action,
) -> ActionResult {
    let args: RetryDeliveryArgs = match serde_json::from_value(action.args.clone()) {
        Ok(args) => args,
        Err(error) => {
            return failed(
                ErrorCode::InvalidArgument,
                format!("invalid ccb:retry_delivery args: {error}"),
            );
        }
    };
    match bridge.retry_delivery(DeliveryKey {
        message_id: args.message_id,
        target_room_id: args.target_room_id,
    }) {
        Ok(delivery) => ActionResult::Succeeded {
            value: json!({"delivery": delivery}),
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
