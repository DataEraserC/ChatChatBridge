use crate::error::ContractViolation;
use crate::ids::PluginId;
use crate::room::SenderRef;
use crate::tool::ToolDescriptor;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

/// 权限插件在 `ccb:request_approval` 时返回的审批策略。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ApprovalPolicy {
    Reject,
    Pending { approver: SenderRef },
    AutoApprove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginCapability {
    Tool,
    Permission,
    Alert,
    ConfigPage,
}

/// 载体默认进程 + JSON over stdio；native 可信层单独存在，
/// `.so` / Lua / WASM 只留位。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginTransport {
    #[default]
    StdioJson,
    Native,
}

/// 插件 manifest。信任根（`permission.authority / mode / fallback / admins`）
/// 只在 `bootstrap.toml`，manifest 不能自报权限权威。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    pub id: PluginId,
    pub name: String,
    pub version: String,
    pub capabilities: BTreeSet<PluginCapability>,
    #[serde(default)]
    pub transport: PluginTransport,
    #[serde(default)]
    pub tools: Vec<ToolDescriptor>,
    #[serde(default)]
    pub config_schema: Option<Value>,
}

impl PluginManifest {
    pub fn validate(&self) -> Result<(), ContractViolation> {
        if self.id.as_str().is_empty() || self.name.is_empty() || self.version.is_empty() {
            return Err(ContractViolation(
                "plugin id/name/version must be non-empty".into(),
            ));
        }
        if self.capabilities.is_empty() {
            return Err(ContractViolation(format!(
                "plugin {:?} declares no capability",
                self.id
            )));
        }
        let declares_tools = self.capabilities.contains(&PluginCapability::Tool);
        if !self.tools.is_empty() && !declares_tools {
            return Err(ContractViolation(format!(
                "plugin {:?} lists tools without the tool capability",
                self.id
            )));
        }
        if declares_tools && self.tools.is_empty() {
            return Err(ContractViolation(format!(
                "plugin {:?} has the tool capability but lists no tools",
                self.id
            )));
        }
        for tool in &self.tools {
            if tool.plugin_id != self.id {
                return Err(ContractViolation(format!(
                    "tool {:?} belongs to {:?}, not manifest {:?}",
                    tool.name, tool.plugin_id, self.id
                )));
            }
            tool.validate()?;
        }
        Ok(())
    }
}
