//! Agent 适配器：把 CCB→agent 的 Delivery 推入一个后台 worker，
//! worker 持有 ACP 连接并按顺序把内容作为 `session/prompt` 投给 agent。
//! assistant 文本不回传平台；agent 的动作一律走 MCP 工具面 → Action。

use crate::acp::{
    AcpConnection, AcpError, McpServerSpec, PermissionPolicy, SessionConfigOption,
    SessionConfigOptionKind, SessionConfigValue, SessionInfo,
};
use ccb_proto::port::{DeliverOutcome, DeliverRequest};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct AgentAdapterConfig {
    pub room_id: String,
    pub sender_id: String,
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub envs: Vec<(String, String)>,
    pub mcp_server: Option<McpServerSpec>,
    pub initialize_timeout: Duration,
    pub session_timeout: Duration,
    pub prompt_timeout: Duration,
    pub permission: PermissionPolicy,
    pub session_mode: Option<String>,
    pub config_options: BTreeMap<String, SessionConfigValue>,
}

impl AgentAdapterConfig {
    pub fn with_default_timeouts(
        room_id: impl Into<String>,
        sender_id: impl Into<String>,
        argv: Vec<String>,
    ) -> Self {
        Self {
            room_id: room_id.into(),
            sender_id: sender_id.into(),
            argv,
            cwd: None,
            envs: Vec::new(),
            mcp_server: None,
            initialize_timeout: Duration::from_secs(30),
            session_timeout: Duration::from_secs(120),
            prompt_timeout: Duration::from_secs(300),
            permission: PermissionPolicy::Allow,
            session_mode: None,
            config_options: BTreeMap::new(),
        }
    }
}

/// CCB 渲染内容 → 投给 agent 的纯文本。
pub fn render_delivery(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        if !text.is_empty() {
            return text.to_string();
        }
    }
    content.to_string()
}

struct WorkerState {
    config: AgentAdapterConfig,
    connection: Option<AcpConnection>,
    session_id: Option<String>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
}

impl WorkerState {
    fn ensure_session(&mut self) -> Result<(), AcpError> {
        if self.connection.is_some() && self.session_id.is_some() {
            return Ok(());
        }
        let mut connection = AcpConnection::spawn(
            &self.config.argv,
            self.config.cwd.as_deref(),
            &self.config.envs,
            self.config.permission,
        )?;
        if let Err(error) = connection.initialize(self.config.initialize_timeout) {
            connection.stop();
            return Err(error);
        }
        let servers: Vec<McpServerSpec> = self.config.mcp_server.clone().into_iter().collect();
        let cwd = match &self.config.cwd {
            Some(cwd) => cwd.to_string_lossy().into_owned(),
            None => std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .to_string_lossy()
                .into_owned(),
        };
        let session = match connection.session_new(&cwd, &servers, self.config.session_timeout) {
            Ok(session) => session,
            Err(error) => {
                connection.stop();
                return Err(error);
            }
        };
        if let Err(error) =
            apply_session_options(&mut connection, &session, &self.config, &self.log)
        {
            connection.stop();
            return Err(error);
        }
        self.connection = Some(connection);
        self.session_id = Some(session.session_id);
        Ok(())
    }

    fn run_delivery(&mut self, request: &DeliverRequest) -> Result<String, AcpError> {
        self.ensure_session()?;
        let text = render_delivery(&request.rendered_content);
        if text.is_empty() {
            return Ok("empty".into());
        }
        let session_id = self.session_id.clone().unwrap_or_default();
        let connection = self
            .connection
            .as_mut()
            .expect("session implies connection");
        let result = connection.prompt(&session_id, &text, self.config.prompt_timeout);
        if result.is_err() {
            self.drop_connection();
        }
        result
    }

    fn drop_connection(&mut self) {
        if let Some(mut connection) = self.connection.take() {
            connection.stop();
        }
        self.session_id = None;
    }
}

fn is_mode_option(option: &SessionConfigOption) -> bool {
    matches!(option.kind, SessionConfigOptionKind::Select { .. })
        && (option.id == "mode" || option.category.as_deref() == Some("mode"))
}

fn is_model_option(option: &SessionConfigOption) -> bool {
    option.id == "model" || option.category.as_deref() == Some("model")
}

fn describe_config_options(options: &[SessionConfigOption]) -> String {
    options
        .iter()
        .map(|option| match &option.kind {
            SessionConfigOptionKind::Select { current, values } => {
                format!("{}={current} [{}]", option.id, values.join("|"))
            }
            SessionConfigOptionKind::Boolean { current } => format!("{}={current}", option.id),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn option_holds(option: &SessionConfigOption, value: &SessionConfigValue) -> bool {
    match (&option.kind, value) {
        (SessionConfigOptionKind::Select { current, .. }, SessionConfigValue::Select(value)) => {
            current == value
        }
        (SessionConfigOptionKind::Boolean { current }, SessionConfigValue::Boolean(value)) => {
            current == value
        }
        _ => false,
    }
}

fn validate_config_value(
    option: &SessionConfigOption,
    value: &SessionConfigValue,
) -> Result<(), AcpError> {
    match (&option.kind, value) {
        (SessionConfigOptionKind::Select { values, .. }, SessionConfigValue::Select(value)) => {
            if values.iter().any(|offered| offered == value) {
                Ok(())
            } else {
                Err(AcpError::Protocol(format!(
                    "session config value {value:?} not offered for {:?}; offered: [{}]",
                    option.id,
                    values.join(", ")
                )))
            }
        }
        (SessionConfigOptionKind::Boolean { .. }, SessionConfigValue::Boolean(_)) => Ok(()),
        (SessionConfigOptionKind::Select { values, .. }, SessionConfigValue::Boolean(_)) => {
            Err(AcpError::Protocol(format!(
                "session config option {:?} is a select, expected one of [{}]",
                option.id,
                values.join(", ")
            )))
        }
        (SessionConfigOptionKind::Boolean { .. }, SessionConfigValue::Select(value)) => {
            Err(AcpError::Protocol(format!(
                "session config option {:?} is boolean, got string {value:?}",
                option.id
            )))
        }
    }
}

fn apply_session_options(
    connection: &mut AcpConnection,
    session: &SessionInfo,
    config: &AgentAdapterConfig,
    log: &Arc<dyn Fn(&str) + Send + Sync>,
) -> Result<(), AcpError> {
    let modes_summary = session
        .modes
        .as_ref()
        .map(|modes| {
            format!(
                "current={} available=[{}]",
                modes.current_mode_id.as_deref().unwrap_or("none"),
                modes.available_modes.join("|")
            )
        })
        .unwrap_or_else(|| "none".into());
    let options_summary = describe_config_options(&session.config_options);
    (log)(&format!(
        "acp session options: modes {modes_summary}; config [{options_summary}]"
    ));

    let mut options = session.config_options.clone();
    let mut configured = config.config_options.clone();

    if let Some(mode) = &config.session_mode {
        let mode_option = options.iter().find(|option| is_mode_option(option));
        if let Some(option) = mode_option
            && let Some(existing) = configured.get(&option.id)
        {
            match existing {
                SessionConfigValue::Select(value) if value == mode => {
                    configured.remove(&option.id);
                }
                _ => {
                    return Err(AcpError::Protocol(format!(
                        "session_mode {mode:?} conflicts with config_options[{}]={:?}",
                        option.id,
                        existing.describe()
                    )));
                }
            }
        }
        let legacy_modes = session
            .modes
            .as_ref()
            .filter(|modes| !modes.available_modes.is_empty());
        if let Some(modes) = legacy_modes {
            if !modes
                .available_modes
                .iter()
                .any(|available| available == mode)
            {
                return Err(AcpError::Protocol(format!(
                    "session mode {mode:?} not advertised; available: {}",
                    modes.available_modes.join(", ")
                )));
            }
            connection.set_mode(&session.session_id, mode, config.session_timeout)?;
            (log)(&format!("acp session mode set to {mode}"));
        } else if let Some(option) = mode_option {
            configured.insert(option.id.clone(), SessionConfigValue::Select(mode.clone()));
        } else {
            return Err(AcpError::Protocol(format!(
                "session mode {mode:?} not advertised; agent reports neither modes nor a mode config option"
            )));
        }
    }

    let mut entries: Vec<(bool, String, SessionConfigValue)> = configured
        .into_iter()
        .map(|(id, value)| {
            let is_model = options
                .iter()
                .find(|option| option.id == id)
                .is_some_and(is_model_option)
                || id == "model";
            (is_model, id, value)
        })
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    for (_, id, value) in entries {
        let Some(option) = options.iter().find(|option| option.id == id) else {
            let available = options
                .iter()
                .map(|option| option.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(AcpError::Protocol(format!(
                "session config option {id:?} not advertised; available: [{available}]"
            )));
        };
        if option_holds(option, &value) {
            continue;
        }
        validate_config_value(option, &value)?;
        options = connection.set_config_option(
            &session.session_id,
            &id,
            &value,
            config.session_timeout,
        )?;
        (log)(&format!("acp session config {id}={}", value.describe()));
    }
    Ok(())
}

/// CCB→agent 推送端。`push` 只负责入队；后台 worker 顺序消费。
pub struct AcpAgentAdapter {
    tx: Option<Sender<DeliverRequest>>,
    join: Option<JoinHandle<()>>,
}

impl AcpAgentAdapter {
    pub fn start(config: AgentAdapterConfig) -> Self {
        Self::start_with_log(config, Arc::new(|_| {}))
    }

    pub fn start_with_log(
        config: AgentAdapterConfig,
        log: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let join = std::thread::spawn(move || worker(config, rx, log));
        Self {
            tx: Some(tx),
            join: Some(join),
        }
    }

    /// 把一条 Delivery 推给 agent；入队成功即视为已交给适配器。
    pub fn push(&self, request: DeliverRequest) -> DeliverOutcome {
        let native_id = request.message_id.to_string();
        let Some(tx) = &self.tx else {
            return DeliverOutcome::Failed {
                error: "agent adapter is shut down".into(),
                retryable: false,
            };
        };
        match tx.send(request) {
            Ok(()) => DeliverOutcome::Sent { native_id },
            Err(_) => DeliverOutcome::Failed {
                error: "agent adapter worker stopped".into(),
                retryable: true,
            },
        }
    }

    pub fn shutdown(mut self) {
        self.close();
    }

    fn close(&mut self) {
        self.tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for AcpAgentAdapter {
    fn drop(&mut self) {
        self.close();
    }
}

fn worker(
    config: AgentAdapterConfig,
    rx: Receiver<DeliverRequest>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) {
    let mut state = WorkerState {
        config,
        connection: None,
        session_id: None,
        log,
    };
    while let Ok(request) = rx.recv() {
        match state.run_delivery(&request) {
            Ok(stop_reason) => {
                if stop_reason != "end_turn" && stop_reason != "empty" {
                    (state.log)(&format!(
                        "acp prompt for {} ended with stopReason {stop_reason}",
                        request.message_id
                    ));
                }
            }
            Err(error) => {
                (state.log)(&format!(
                    "acp prompt for {} failed: {error}",
                    request.message_id
                ));
            }
        }
    }
    state.drop_connection();
}
