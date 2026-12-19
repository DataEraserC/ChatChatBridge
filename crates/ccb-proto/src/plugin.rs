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
    Command,
    Alert,
    ConfigPage,
}

/// 插件 manifest 声明的指令拦截器：`/pattern` 命中后把 `handler` 与命令上下文
/// 转发给插件进程。`pattern` 是精确的指令名（不含 `/` 与空白）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandDescriptor {
    pub pattern: String,
    pub handler: String,
    #[serde(default)]
    pub description: Option<String>,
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
    pub commands: Vec<CommandDescriptor>,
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
        let declares_commands = self.capabilities.contains(&PluginCapability::Command);
        if !self.commands.is_empty() && !declares_commands {
            return Err(ContractViolation(format!(
                "plugin {:?} lists commands without the command capability",
                self.id
            )));
        }
        if declares_commands && self.commands.is_empty() {
            return Err(ContractViolation(format!(
                "plugin {:?} has the command capability but lists no commands",
                self.id
            )));
        }
        let mut patterns = BTreeSet::new();
        for command in &self.commands {
            if command.pattern.is_empty()
                || command.pattern.contains('/')
                || command.pattern.chars().any(char::is_whitespace)
            {
                return Err(ContractViolation(format!(
                    "plugin {:?} has invalid command pattern {:?}: must be a single non-empty token without '/'",
                    self.id, command.pattern
                )));
            }
            if command.handler.trim().is_empty() {
                return Err(ContractViolation(format!(
                    "plugin {:?} command {:?} has an empty handler",
                    self.id, command.pattern
                )));
            }
            if !patterns.insert(command.pattern.as_str()) {
                return Err(ContractViolation(format!(
                    "plugin {:?} declares duplicate command pattern {:?}",
                    self.id, command.pattern
                )));
            }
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
