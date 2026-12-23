//! 外部插件进程协议：stdio 行分隔 JSON。
//!
//! 插件启动后第一条有效消息必须是 `manifest`；之后宿主按能力发送判定、
//! 审批策略、批准人校验、工具调用与指令拦截请求，插件逐条返回结果。

use crate::action::Action;
use crate::error::ErrorCode;
use crate::message::Message;
use crate::permission::{Approval, PermissionRequest, Verdict};
use crate::plugin::{ApprovalPolicy, PluginManifest};
use crate::room::SenderRef;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PLUGIN_WIRE_VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum PluginResult<T> {
    Ok { value: T },
    Err { error: String },
}

/// 转发给声明了该指令的插件；`approvals` 是当前宿主审批快照，
/// 批准人资格由插件实时判断，状态机校验仍回到宿主。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandInvocation {
    pub handler: String,
    pub command: String,
    pub raw_args: String,
    pub message: Message,
    pub sender: SenderRef,
    pub approvals: Vec<Approval>,
    #[serde(default)]
    pub source_merged_room_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CommandAction {
    Reply { speaker: String, content: Value },
    Approve { handle: String },
    Reject { handle: String, reason: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum PluginCommandResult {
    Handled { action: CommandAction },
    NotHandled,
    Error { code: ErrorCode, message: String },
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
    InvokeCommandResult {
        request_id: u64,
        result: PluginCommandResult,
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
    InvokeCommand {
        request_id: u64,
        invocation: CommandInvocation,
    },
    Shutdown,
}
