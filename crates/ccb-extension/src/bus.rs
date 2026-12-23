use crate::approval::{ApprovalHandle, new_approval_handle};
use crate::permission::PermissionService;
use crate::registry::ToolRegistry;
use ccb_proto::action::Action;
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{MergedRoomId, RequestId};
use ccb_proto::permission::{PermissionRequest, TargetRef, Verdict};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, PartialEq)]
pub enum ActionResult {
    Succeeded { value: Value },
    Denied { request_id: RequestId },
    Failed { code: ErrorCode, message: String },
}

/// 宿主机根据拓扑计算出的权限上下文；插件不解析任意 args 猜房间或资源目标。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PermissionContext {
    pub actor_merged_room_id: Option<MergedRoomId>,
    pub targets: Vec<TargetRef>,
}

/// Action Bus：解析工具、生成 PermissionRequest、判定、执行并留 journal。
/// 返回值只回调用现场；是否公开成消息由调用方决定，不在这里自动广播。
pub struct ActionBus {
    registry: ToolRegistry,
    permissions: PermissionService,
    approvals: ApprovalHandle,
    next_seq: Arc<AtomicU64>,
}

impl ActionBus {
    pub fn new(registry: ToolRegistry, permissions: PermissionService) -> Self {
        Self::with_approvals(registry, permissions, new_approval_handle())
    }

    pub fn with_approvals(
        registry: ToolRegistry,
        mut permissions: PermissionService,
        approvals: ApprovalHandle,
    ) -> Self {
        permissions.set_approval_handle(approvals.clone());
        let next_seq = approvals
            .lock()
            .unwrap()
            .max_request_seq()
            .max(permissions.journal().max_request_seq());
        Self {
            registry,
            permissions,
            approvals,
            next_seq: Arc::new(AtomicU64::new(next_seq)),
        }
    }

    pub fn approvals(&self) -> ApprovalHandle {
        self.approvals.clone()
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    pub fn fork_for_worker(&self) -> Self {
        Self {
            registry: self.registry.clone(),
            permissions: self.permissions.fork(),
            approvals: self.approvals.clone(),
            next_seq: self.next_seq.clone(),
        }
    }

    pub fn registry_mut(&mut self) -> &mut ToolRegistry {
        &mut self.registry
    }

    pub fn permissions(&self) -> &PermissionService {
        &self.permissions
    }

    pub fn permissions_mut(&mut self) -> &mut PermissionService {
        &mut self.permissions
    }

    /// 解析工具、生成 PermissionRequest、判定并留 journal；不执行。
    pub fn authorize(&mut self, action: &Action) -> Result<(), ActionResult> {
        self.authorize_with_context(action, PermissionContext::default())
            .map(|_| ())
    }

    /// 同 `authorize`，但带上宿主计算的 mergedroom / targets 上下文，并返回生成的请求。
    pub fn authorize_with_context(
        &mut self,
        action: &Action,
        context: PermissionContext,
    ) -> Result<PermissionRequest, ActionResult> {
        let Some(descriptor) = self.registry.get(&action.action_type).cloned() else {
            return Err(ActionResult::Failed {
                code: ErrorCode::NotFound,
                message: format!("unknown tool {}", action.action_type),
            });
        };

        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let request = PermissionRequest {
            id: RequestId::new(format!("req-{}", seq)),
            action_id: action.id.clone(),
            requester: action.sender.clone(),
            effective_sender: action.effective_sender.clone(),
            source_room_id: action.source_room_id.clone(),
            tool: action.action_type.clone(),
            args: action.args.clone(),
            class_a_f: descriptor.class_a_f,
            permission_chars: descriptor.permission_chars.clone(),
            actor_merged_room_id: context.actor_merged_room_id,
            targets: context.targets,
            bootstrap_admin: self
                .permissions
                .config()
                .admins
                .iter()
                .any(|admin| admin == &action.effective_sender),
        };

        let decision = match self.permissions.evaluate(request.clone()) {
            Ok(decision) => decision,
            Err(error) => {
                return Err(ActionResult::Failed {
                    code: ErrorCode::Internal,
                    message: error,
                });
            }
        };
        match decision.verdict {
            Verdict::Deny => {
                let request_id = request.id.clone();
                if let Err(error) = self
                    .approvals
                    .lock()
                    .unwrap()
                    .record_denied(&request, action)
                {
                    return Err(ActionResult::Failed {
                        code: ErrorCode::Internal,
                        message: error.message(),
                    });
                }
                Err(ActionResult::Denied { request_id })
            }
            Verdict::Allow => Ok(request),
        }
    }

    /// 无宿主拓扑上下文时的简化入口；保留给只关心工具/权限字符的调用方。
    pub fn authorize_request(
        &mut self,
        action: &Action,
    ) -> Result<PermissionRequest, ActionResult> {
        self.authorize_with_context(action, PermissionContext::default())
    }

    /// 执行已通过 `authorize` 的动作，不再重复判定。
    pub fn execute_authorized(&self, action: &Action) -> ActionResult {
        match self.registry.execute(action) {
            Ok(value) => ActionResult::Succeeded { value },
            Err(error) => ActionResult::Failed {
                code: error.code,
                message: error.message,
            },
        }
    }

    pub fn execute(&mut self, action: Action) -> ActionResult {
        if let Err(result) = self.authorize(&action) {
            return result;
        }
        self.execute_authorized(&action)
    }
}
