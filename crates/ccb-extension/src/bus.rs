use crate::permission::PermissionService;
use crate::registry::ToolRegistry;
use ccb_proto::action::Action;
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::RequestId;
use ccb_proto::permission::{PermissionRequest, Verdict};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum ActionResult {
    Succeeded { value: Value },
    Denied { request_id: RequestId },
    Failed { code: ErrorCode, message: String },
}

/// Action Bus：解析工具、生成 PermissionRequest、判定、执行并留 journal。
/// 返回值只回调用现场；是否公开成消息由调用方决定，不在这里自动广播。
pub struct ActionBus {
    registry: ToolRegistry,
    permissions: PermissionService,
    next_seq: u64,
}

impl ActionBus {
    pub fn new(registry: ToolRegistry, permissions: PermissionService) -> Self {
        Self {
            registry,
            permissions,
            next_seq: 0,
        }
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    pub fn permissions(&self) -> &PermissionService {
        &self.permissions
    }

    pub fn permissions_mut(&mut self) -> &mut PermissionService {
        &mut self.permissions
    }

    pub fn execute(&mut self, action: Action) -> ActionResult {
        let Some(descriptor) = self.registry.get(&action.action_type).cloned() else {
            return ActionResult::Failed {
                code: ErrorCode::NotFound,
                message: format!("unknown tool {}", action.action_type),
            };
        };

        self.next_seq += 1;
        let request = PermissionRequest {
            id: RequestId::new(format!("req-{}", self.next_seq)),
            action_id: action.id.clone(),
            requester: action.sender.clone(),
            effective_sender: action.effective_sender.clone(),
            source_room_id: action.source_room_id.clone(),
            tool: action.action_type.clone(),
            args: action.args.clone(),
            class_a_f: descriptor.class_a_f,
            permission_chars: descriptor.permission_chars.clone(),
        };

        let decision = self.permissions.evaluate(request.clone());
        match decision.verdict {
            Verdict::Deny => ActionResult::Denied {
                request_id: request.id,
            },
            Verdict::Allow => match self.registry.execute(&action) {
                Ok(value) => ActionResult::Succeeded { value },
                Err(error) => ActionResult::Failed {
                    code: error.code,
                    message: error.message,
                },
            },
        }
    }
}
