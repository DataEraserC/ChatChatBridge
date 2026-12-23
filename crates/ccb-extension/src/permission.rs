use crate::approval::{ApprovalHandle, ApprovalPolicy};
use crate::bootstrap::{BootstrapConfig, PermissionConfig, PermissionMode};
use crate::journal::AuditJournal;
use ccb_proto::permission::{Approval, PermissionRequest, Verdict};
use ccb_proto::room::SenderRef;
use std::sync::{Arc, Mutex, MutexGuard};

pub trait PermissionPlugin: Send + Sync {
    /// `Err` 表示插件不可用（例如崩溃），触发 strict fallback。
    fn evaluate(&self, request: &PermissionRequest) -> Result<Verdict, String>;

    /// deny 之后 `ccb:request_approval` 的审批策略。
    fn request_approval(&self, _request: &PermissionRequest) -> Result<ApprovalPolicy, String> {
        Ok(ApprovalPolicy::Reject)
    }

    /// 批准人资格实时校验；`Err` 表示插件不可用。
    fn validate_approver(
        &self,
        _approval: &Approval,
        _approver: &SenderRef,
    ) -> Result<bool, String> {
        Ok(false)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionDecision {
    pub verdict: Verdict,
    pub reason: String,
}

/// 判定服务骨架：wide / strict / plugin；每次 evaluate 都写 journal。
pub struct PermissionService {
    config: PermissionConfig,
    plugin: Option<Arc<dyn PermissionPlugin>>,
    journal: Arc<Mutex<AuditJournal>>,
    approvals: Option<ApprovalHandle>,
}

impl PermissionService {
    pub fn new(config: PermissionConfig) -> Self {
        Self {
            config,
            plugin: None,
            journal: Arc::new(Mutex::new(AuditJournal::new())),
            approvals: None,
        }
    }

    pub fn with_plugin(config: PermissionConfig, plugin: Box<dyn PermissionPlugin>) -> Self {
        Self {
            config,
            plugin: Some(Arc::from(plugin)),
            journal: Arc::new(Mutex::new(AuditJournal::new())),
            approvals: None,
        }
    }

    pub fn set_approval_handle(&mut self, handle: ApprovalHandle) {
        self.approvals = Some(handle);
    }

    pub fn set_journal(&mut self, journal: AuditJournal) {
        self.journal = Arc::new(Mutex::new(journal));
    }

    fn invalidate_pending_approvals(&self) -> Result<(), String> {
        if let Some(handle) = &self.approvals {
            handle
                .lock()
                .unwrap()
                .invalidate_all_pending()
                .map_err(|error| error.message())?;
        }
        Ok(())
    }

    pub fn from_bootstrap(config: &BootstrapConfig) -> Self {
        Self::new(config.permission.clone())
    }

    pub fn config(&self) -> &PermissionConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: PermissionConfig) {
        self.config = config;
    }

    pub fn set_plugin(&mut self, plugin: Option<Box<dyn PermissionPlugin>>) {
        self.plugin = plugin.map(Arc::from);
    }

    pub fn journal(&self) -> MutexGuard<'_, AuditJournal> {
        self.journal.lock().unwrap()
    }

    pub fn fork(&self) -> Self {
        Self {
            config: self.config.clone(),
            plugin: self.plugin.clone(),
            journal: self.journal.clone(),
            approvals: self.approvals.clone(),
        }
    }

    pub fn evaluate(&mut self, request: PermissionRequest) -> Result<PermissionDecision, String> {
        let (verdict, reason) = self.decide(&request)?;
        self.journal
            .lock()
            .unwrap()
            .record(request, verdict, reason.clone())
            .map_err(|error| format!("persist audit journal: {error}"))?;
        Ok(PermissionDecision { verdict, reason })
    }

    fn decide(&self, request: &PermissionRequest) -> Result<(Verdict, String), String> {
        Ok(match self.config.mode {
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
                    Err(error) => {
                        self.invalidate_pending_approvals()?;
                        self.strict_fallback(request, &error)
                    }
                },
                None => {
                    self.invalidate_pending_approvals()?;
                    self.strict_fallback(request, "plugin not loaded")
                }
            },
        })
    }

    pub fn mode(&self) -> PermissionMode {
        self.config.mode
    }

    pub fn su_approval_policy(
        &mut self,
        request: &PermissionRequest,
        approver: &SenderRef,
    ) -> Result<ApprovalPolicy, String> {
        match self.config.mode {
            PermissionMode::Plugin => self.request_approval_policy(request),
            _ => Ok(ApprovalPolicy::Pending {
                approver: approver.clone(),
            }),
        }
    }

    pub fn request_approval_policy(
        &mut self,
        request: &PermissionRequest,
    ) -> Result<ApprovalPolicy, String> {
        match self.config.mode {
            PermissionMode::Plugin => match &self.plugin {
                Some(plugin) => match plugin.request_approval(request) {
                    Ok(policy) => Ok(policy),
                    Err(error) => {
                        self.invalidate_pending_approvals()?;
                        Err(error)
                    }
                },
                None => {
                    self.invalidate_pending_approvals()?;
                    Err("plugin not loaded".into())
                }
            },
            _ => Ok(ApprovalPolicy::Reject),
        }
    }

    pub fn validate_approver(
        &mut self,
        approval: &Approval,
        approver: &SenderRef,
    ) -> Result<bool, String> {
        match self.config.mode {
            PermissionMode::Plugin => match &self.plugin {
                Some(plugin) => match plugin.validate_approver(approval, approver) {
                    Ok(ok) => Ok(ok),
                    Err(error) => {
                        self.invalidate_pending_approvals()?;
                        Err(error)
                    }
                },
                None => {
                    self.invalidate_pending_approvals()?;
                    Err("plugin not loaded".into())
                }
            },
            _ => Ok(false),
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
            .any(|admin| admin == &request.effective_sender)
        {
            return (Verdict::Allow, "strict admin rescue".into());
        }
        (
            Verdict::Deny,
            "strict: permission chars not in allowlist".into(),
        )
    }
}
