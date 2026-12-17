use crate::error::ContractViolation;
use crate::ids::PluginId;
use crate::permission::{PermissionChars, ToolClass};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 工具目录只有一个：中立 `ccb:*`、中立高危 `ccb:su`、改良 `<adapter>:<verb>`、raw `<adapter>:raw`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolLayer {
    Neutral,
    NeutralHighRisk,
    Curated,
    Raw,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDescriptor {
    pub name: String,
    pub plugin_id: PluginId,
    pub layer: ToolLayer,
    pub class_a_f: ToolClass,
    pub permission_chars: PermissionChars,
    pub input_schema: Value,
    pub execution: Value,
}

impl ToolDescriptor {
    /// 名称与层必须匹配：`ccb:<verb>` 属于中立层，`<adapter>:<verb>` 属于改良层，
    /// `<adapter>:raw` 属于 raw 层。
    pub fn validate(&self) -> Result<(), ContractViolation> {
        let Some((prefix, verb)) = self.name.split_once(':') else {
            return Err(ContractViolation(format!(
                "tool name {:?} must be <prefix>:<verb>",
                self.name
            )));
        };
        if prefix.is_empty() || verb.is_empty() || verb.contains(':') {
            return Err(ContractViolation(format!(
                "tool name {:?} must be <prefix>:<verb>",
                self.name
            )));
        }
        let prefix_ok = match self.layer {
            ToolLayer::Neutral => prefix == "ccb" && self.name != "ccb:su",
            ToolLayer::NeutralHighRisk => self.name == "ccb:su",
            ToolLayer::Curated => prefix != "ccb",
            ToolLayer::Raw => prefix != "ccb" && verb == "raw",
        };
        if !prefix_ok {
            return Err(ContractViolation(format!(
                "tool name {:?} does not match layer {:?}",
                self.name, self.layer
            )));
        }
        Ok(())
    }
}
