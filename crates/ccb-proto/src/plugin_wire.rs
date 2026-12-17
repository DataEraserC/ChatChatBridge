//! 外部插件进程协议：stdio 行分隔 JSON。
//!
//! 插件启动后第一条有效消息必须是 `manifest`；之后宿主按能力发送判定、
//! 审批策略、批准人校验与工具调用请求，插件逐条返回结果。

use crate::action::Action;
use crate::permission::{Approval, PermissionRequest, Verdict};
use crate::plugin::{ApprovalPolicy, PluginManifest};
use crate::room::SenderRef;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PLUGIN_WIRE_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum PluginResult<T> {
    Ok { value: T },
    Err { error: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum PluginToHost {
    Manifest {
        version: u32,
        manifest: PluginManifest,
    },
    EvaluatePermissionResult {
        request_id: u64,
        result: PluginResult<Verdict>,
    },
    RequestApprovalResult {
        request_id: u64,
        result: PluginResult<ApprovalPolicy>,
    },
    ValidateApproverResult {
        request_id: u64,
        result: PluginResult<bool>,
    },
    CallToolResult {
        request_id: u64,
        result: PluginResult<Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostToPlugin {
    EvaluatePermission {
        request_id: u64,
        request: PermissionRequest,
    },
    RequestApproval {
        request_id: u64,
        request: PermissionRequest,
    },
    ValidateApprover {
        request_id: u64,
        approval: Approval,
        approver: SenderRef,
    },
    CallTool {
        request_id: u64,
        action: Action,
    },
    Shutdown,
}
