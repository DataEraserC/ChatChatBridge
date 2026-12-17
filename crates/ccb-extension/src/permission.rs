use crate::bootstrap::{BootstrapConfig, PermissionConfig, PermissionMode};
use crate::journal::AuditJournal;
use ccb_proto::permission::{PermissionRequest, Verdict};

pub trait PermissionPlugin {
    /// `Err` 表示插件不可用（例如崩溃），触发 strict fallback。
    fn evaluate(&self, request: &PermissionRequest) -> Result<Verdict, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionDecision {
    pub verdict: Verdict,
    pub reason: String,
}

/// 判定服务骨架：wide / strict / plugin；每次 evaluate 都写 journal。
pub struct PermissionService {
    config: PermissionConfig,
    plugin: Option<Box<dyn PermissionPlugin>>,
    journal: AuditJournal,
}

impl PermissionService {
    pub fn new(config: PermissionConfig) -> Self {
        Self {
            config,
            plugin: None,
            journal: AuditJournal::new(),
        }
    }

    pub fn with_plugin(config: PermissionConfig, plugin: Box<dyn PermissionPlugin>) -> Self {
        Self {
            config,
            plugin: Some(plugin),
            journal: AuditJournal::new(),
        }
    }

    pub fn from_bootstrap(config: &BootstrapConfig) -> Self {
        Self::new(config.permission.clone())
    }

    pub fn config(&self) -> &PermissionConfig {
        &self.config
    }

    pub fn journal(&self) -> &AuditJournal {
        &self.journal
    }

    pub fn evaluate(&mut self, request: PermissionRequest) -> PermissionDecision {
        let (verdict, reason) = self.decide(&request);
        self.journal.record(request, verdict, reason.clone());
        PermissionDecision { verdict, reason }
    }

    fn decide(&self, request: &PermissionRequest) -> (Verdict, String) {
        match self.config.mode {
            PermissionMode::Wide => (Verdict::Allow, "wide mode".into()),
            PermissionMode::Strict => self.strict_decide(request),
            PermissionMode::Plugin => match &self.plugin {
                Some(plugin) => match plugin.evaluate(request) {
                    Ok(verdict) => {
                        let authority = self
                            .config
                            .authority
                            .as_ref()
                            .map(|id| id.as_str())
                            .unwrap_or("unset");
                        (verdict, format!("plugin {authority} verdict"))
                    }
                    Err(error) => self.strict_fallback(request, &error),
                },
                None => self.strict_fallback(request, "plugin not loaded"),
            },
        }
    }

    fn strict_fallback(&self, request: &PermissionRequest, why: &str) -> (Verdict, String) {
        let (verdict, reason) = self.strict_decide(request);
        (verdict, format!("fallback strict ({why}): {reason}"))
    }

    fn strict_decide(&self, request: &PermissionRequest) -> (Verdict, String) {
        if request
            .permission_chars
            .0
            .is_subset(&self.config.strict.allowlist.0)
        {
            return (Verdict::Allow, "strict allowlist".into());
        }
        if self
            .config
            .admins
            .iter()
            .any(|admin| admin == &request.requester)
        {
            return (Verdict::Allow, "strict admin rescue".into());
        }
        (
            Verdict::Deny,
            "strict: permission chars not in allowlist".into(),
        )
    }
}
