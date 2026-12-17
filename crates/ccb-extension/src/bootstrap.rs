use ccb_proto::ids::PluginId;
use ccb_proto::permission::PermissionChars;
use ccb_proto::room::SenderRef;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    #[default]
    Wide,
    Strict,
    Plugin,
}

/// 插件不可用时只允许回落到 strict。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackMode {
    #[default]
    Strict,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrictConfig {
    /// 白名单点名的权限字符；请求的 permission_chars 必须是其子集。
    #[serde(default)]
    pub allowlist: PermissionChars,
}

/// `bootstrap.toml` 里的信任根：`permission.authority / mode / fallback / admins`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionConfig {
    #[serde(default)]
    pub authority: Option<PluginId>,
    #[serde(default)]
    pub mode: PermissionMode,
    #[serde(default)]
    pub fallback: FallbackMode,
    #[serde(default)]
    pub strict: StrictConfig,
    /// 救生管理员（配置事实，通常是人类）。
    #[serde(default)]
    pub admins: Vec<SenderRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapConfig {
    pub permission: PermissionConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapError(pub String);

impl fmt::Display for BootstrapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BootstrapError {}

impl BootstrapConfig {
    pub fn from_toml_str(input: &str) -> Result<Self, BootstrapError> {
        let config: BootstrapConfig = toml::from_str(input)
            .map_err(|e| BootstrapError(format!("invalid bootstrap.toml: {e}")))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), BootstrapError> {
        if self.permission.mode == PermissionMode::Plugin && self.permission.authority.is_none() {
            return Err(BootstrapError(
                "permission.mode=plugin requires permission.authority".into(),
            ));
        }
        Ok(())
    }
}
