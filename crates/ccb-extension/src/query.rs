use crate::bus::ActionResult;
use crate::send::failed;
use ccb_core::bridge::Bridge;
use ccb_core::query::{
    DEFAULT_QUERY_LIMIT, MAX_CONTAINS_CHARS, MAX_FILTER_DEPTH, MAX_FILTER_NODES, MAX_IN_VALUES,
    MAX_QUERY_LIMIT, MessageQuery,
};
use ccb_core::repository::Repository;
use ccb_proto::action::Action;
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::PluginId;
use ccb_proto::permission::{PermissionChars, ToolClass};
use ccb_proto::tool::{ToolDescriptor, ToolLayer};
use serde_json::json;

pub const CCB_QUERY_MESSAGES: &str = "ccb:query_messages";

pub fn query_descriptor() -> ToolDescriptor {
    ToolDescriptor {
        name: CCB_QUERY_MESSAGES.into(),
        plugin_id: PluginId::new("core"),
        layer: ToolLayer::Neutral,
        class_a_f: ToolClass::A,
        permission_chars: PermissionChars::from_iter(["r".to_string()]),
        input_schema: json!({
            "type": "object",
            "required": ["merged_room_id"],
            "properties": {
                "merged_room_id": {"type": "string"},
                "filter": {
                    "type": "object",
                    "description": format!(
                        "Recursive filter AST. Combinators: {{op:'and'|'or', clauses:[...]}}, {{op:'not', clause:{{...}}}}. Predicates: {{op:'eq'|'ne'|'in'|'contains', field:'message_id'|'origin_room_id'|'speaker'|'native_message_id'|'reply_to'|'content.text', value:...}} or {{op:'eq'|'ne'|'gt'|'gte'|'lt'|'lte'|'in', field:'seq', value:int}} and {{op:'contains', field:..., value:string}}. Limits: depth {MAX_FILTER_DEPTH}, nodes {MAX_FILTER_NODES}, in values {MAX_IN_VALUES}, contains chars {MAX_CONTAINS_CHARS}."
                    )
                },
                "order": {"type": "string", "enum": ["asc", "desc"], "default": "desc"},
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_QUERY_LIMIT,
                    "default": DEFAULT_QUERY_LIMIT
                },
                "before_seq": {"type": "integer"},
                "after_seq": {"type": "integer"},
                "include_deliveries": {"type": "boolean", "default": false}
            }
        }),
        execution: json!({"kind": "builtin"}),
    }
}

pub fn execute_query_messages<R: Repository>(bridge: &Bridge<R>, action: &Action) -> ActionResult {
    let query: MessageQuery = match serde_json::from_value(action.args.clone()) {
        Ok(query) => query,
        Err(error) => {
            return failed(
                ErrorCode::InvalidArgument,
                format!("invalid {CCB_QUERY_MESSAGES} args: {error}"),
            );
        }
    };
    match bridge.query_messages(&action.source_room_id, query) {
        Ok(result) => match serde_json::to_value(result) {
            Ok(value) => ActionResult::Succeeded { value },
            Err(error) => failed(
                ErrorCode::Internal,
                format!("serialize {CCB_QUERY_MESSAGES} result: {error}"),
            ),
        },
        Err(error) => ActionResult::Failed {
            code: error.code,
            message: error.message,
        },
    }
}
