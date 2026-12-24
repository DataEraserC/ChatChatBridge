//! Agent 适配器：把 CCB→agent 的 Delivery 推入一个后台 worker，
//! worker 持有 ACP 连接并按顺序把内容作为 `session/prompt` 投给 agent。
//! assistant 文本不回传平台；agent 的动作一律走 MCP 工具面 → Action。
//!
//! 虚拟房间 `room_id` 是稳定标识，映射到 ACP 服务端的 `sessionId` 由本适配器
//! 持久化：没有记录时 `session/new`，有记录时 `session/load` 续接；不可恢复的
//! 恢复失败会显式报错并标记 broken，不静默新建会话。
//!
//! 会话期望配置保存在适配器自己的 SQLite 记录里；运行中的控制请求与 Agent
//! 推送的 `current_mode_update` / `config_option_update` 都由同一个 worker
//! 串行处理，已配置的期望值被改动时会重新应用。

use crate::acp::{
    AcpConnection, AcpError, McpServerSpec, PermissionPolicy, SessionConfigOption,
    SessionConfigOptionKind, SessionConfigValue, SessionModes, SessionUpdate,
};
use crate::media::AgentMediaStager;
use crate::session::{AgentSessionRecord, AgentSessionStatus, SharedAgentSessionStore};
use ccb_proto::ids::MergedRoomId;
use ccb_proto::port::{DeliverOutcome, DeliverRequest};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::Duration;

fn default_wake_on_reply() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakeCondition {
    #[serde(default)]
    pub contains_any: Vec<String>,
    #[serde(default = "default_wake_on_reply")]
    pub wake_on_reply: bool,
}

impl Default for WakeCondition {
    fn default() -> Self {
        Self {
            contains_any: Vec::new(),
            wake_on_reply: default_wake_on_reply(),
        }
    }
}

impl WakeCondition {
    pub fn validate(&self) -> Result<(), String> {
        if self.contains_any.is_empty() {
            return Err("wake_condition.contains_any must not be empty".into());
        }
        if self
            .contains_any
            .iter()
            .any(|keyword| keyword.trim().is_empty())
        {
            return Err("wake_condition.contains_any must not contain empty keywords".into());
        }
        Ok(())
    }

    /// `wake_on_reply` 启用时，回复本 Agent 发出的消息直接唤醒；否则按消息文本关键词匹配。
    pub fn matches(&self, request: &DeliverRequest, sender_id: &str) -> bool {
        let sender_id = sender_id.trim();
        if self.wake_on_reply
            && !sender_id.is_empty()
            && request
                .reply_targets
                .iter()
                .any(|target| target.speaker.trim() == sender_id)
        {
            return true;
        }
        let text = render_delivery(&request.content).to_lowercase();
        self.contains_any
            .iter()
            .map(|keyword| keyword.trim().to_lowercase())
            .filter(|keyword| !keyword.is_empty())
            .any(|keyword| text.contains(&keyword))
    }

    pub fn describe(&self) -> String {
        self.contains_any
            .iter()
            .map(|keyword| format!("`{}`", keyword.trim()))
            .collect::<Vec<_>>()
            .join("、")
    }

    pub fn describe_wake(&self, sender_id: &str) -> String {
        let keywords = format!(
            "消息内容包含任意关键词之一才会主动唤醒你：{}",
            self.describe()
        );
        if self.wake_on_reply {
            format!(
                "{keywords}；回复本 Agent（`{}`）发出的消息也会直接唤醒你；未唤醒的消息仍可通过 `ccb:query_messages` 主动拉取",
                sender_id.trim()
            )
        } else {
            format!(
                "{keywords}；回复本 Agent（`{}`）发出的消息不会单独触发唤醒（`wake_on_reply = false`）；未唤醒的消息仍可通过 `ccb:query_messages` 主动拉取",
                sender_id.trim()
            )
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgentAdapterConfig {
    pub room_id: String,
    pub sender_id: String,
    pub room_name: Option<String>,
    pub sender_name: Option<String>,
    pub instructions: Vec<PathBuf>,
    pub prompt_file: Option<PathBuf>,
    pub wake_condition: Option<WakeCondition>,
    /// 是否在 prompt 中展示上次成功唤醒的消息 ID。
    pub include_last_wake: bool,
    /// 按名称配置的提示词块，每个块由一个或多个文件按顺序拼接。
    pub prompt_blocks: BTreeMap<String, Vec<PathBuf>>,
    /// 一次 ACP prompt 最多合并多少条已入队的投递；1 表示不合并。
    pub batch_max_messages: usize,
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub envs: Vec<(String, String)>,
    pub mcp_server: Option<McpServerSpec>,
    pub initialize_timeout: Duration,
    pub session_timeout: Duration,
    pub prompt_timeout: Duration,
    pub permission: PermissionPolicy,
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
            room_name: None,
            sender_name: None,
            instructions: Vec::new(),
            prompt_file: None,
            wake_condition: None,
            include_last_wake: true,
            prompt_blocks: BTreeMap::new(),
            batch_max_messages: 20,
            argv,
            cwd: None,
            envs: Vec::new(),
            mcp_server: None,
            initialize_timeout: Duration::from_secs(30),
            session_timeout: Duration::from_secs(120),
            prompt_timeout: Duration::from_secs(300),
            permission: PermissionPolicy::Allow,
        }
    }
}

/// CCB 规范内容 → 投给 agent 的纯文本（由 ACP 适配器自行呈现）。
pub fn render_delivery(content: &Value) -> String {
    ccb_proto::content::render_text(content)
}

fn display_side(name: Option<&str>, id: &str) -> String {
    match name.map(str::trim).filter(|value| !value.is_empty()) {
        Some(name) => format!("{name}({id})"),
        None => id.to_string(),
    }
}

/// 被回复消息的展示摘要，供 ACP prompt 告诉 Agent 这条消息在回复谁。
fn reply_context(request: &DeliverRequest) -> Option<String> {
    if request.reply_targets.is_empty() {
        return None;
    }
    let targets = request
        .reply_targets
        .iter()
        .map(|target| {
            let sender = display_side(target.sender_name.as_deref(), &target.speaker);
            match target
                .text
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                Some(text) => format!("{sender}: {text}"),
                None => sender,
            }
        })
        .collect::<Vec<_>>()
        .join("；");
    Some(targets)
}

/// 投给 agent 的文本带上逻辑来源归属，保留完整原始 ID。
pub fn render_delivery_request(request: &DeliverRequest) -> String {
    let content = render_delivery(&request.content);
    if content.is_empty() {
        return content;
    }
    let room = display_side(
        request.origin_room_name.as_deref(),
        request.origin_room_id.as_str(),
    );
    let sender = display_side(request.sender_name.as_deref(), &request.speaker);
    let reply = reply_context(request)
        .map(|context| format!("（回复上下文：{context}）"))
        .unwrap_or_default();
    format!("[{room}/{sender}] {content}{reply}")
}

/// 构造投给 ACP Agent 的完整 prompt：从 `prompt_file` 读取模板并在每次投递时渲染。
/// 未配置 `prompt_file` 时保持旧行为，只发送带来源归属的消息文本。
pub fn render_agent_prompt(
    request: &DeliverRequest,
    config: &AgentAdapterConfig,
) -> Result<String, String> {
    render_agent_prompt_with_last_wake(request, config, None)
}

/// 与 [`render_agent_prompt`] 相同，但把该房间上次成功唤醒的消息 ID 渲染进模板。
pub fn render_agent_prompt_with_last_wake(
    request: &DeliverRequest,
    config: &AgentAdapterConfig,
    last_wake_message_id: Option<&str>,
) -> Result<String, String> {
    render_agent_prompt_batch_with_last_wake(
        std::slice::from_ref(request),
        config,
        last_wake_message_id,
    )
}

/// 把一批已合并的投递渲染为一次 ACP prompt。
pub fn render_agent_prompt_batch_with_last_wake(
    requests: &[DeliverRequest],
    config: &AgentAdapterConfig,
    last_wake_message_id: Option<&str>,
) -> Result<String, String> {
    let media_root = config.cwd.as_ref().map(|cwd| cwd.join(".ccb-attachments"));
    let mut media = AgentMediaStager::new(media_root);
    let rendered: Vec<(&DeliverRequest, String)> = requests
        .iter()
        .filter_map(|request| {
            let content = media.render_content(&request.content);
            if content.is_empty() {
                None
            } else {
                Some((request, content))
            }
        })
        .collect();
    if rendered.is_empty() {
        return Ok(String::new());
    }
    let Some(prompt_file) = &config.prompt_file else {
        return Ok(render_batch_lines(&rendered));
    };
    let template = std::fs::read_to_string(prompt_file)
        .map_err(|error| format!("read agent prompt file {}: {error}", prompt_file.display()))?;
    let delivery = if rendered.len() == 1 {
        let (request, content) = &rendered[0];
        render_delivery_line(request, content)
    } else {
        let lines = rendered
            .iter()
            .enumerate()
            .map(|(index, (request, content))| {
                format!("{}. {}", index + 1, render_delivery_line(request, content))
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "（本次合并投递 {} 条消息，按顺序处理）\n{lines}",
            rendered.len()
        )
    };
    render_agent_prompt_template(&template, config, requests, last_wake_message_id, &delivery)
}

fn render_batch_lines(rendered: &[(&DeliverRequest, String)]) -> String {
    let lines: Vec<String> = rendered
        .iter()
        .map(|(request, content)| render_delivery_line(request, content))
        .collect();
    match lines.len() {
        0 => String::new(),
        1 => lines.into_iter().next().unwrap_or_default(),
        count => format!(
            "（本次合并投递 {count} 条消息，按顺序处理）\n{}",
            lines
                .iter()
                .enumerate()
                .map(|(index, line)| format!("{}. {line}", index + 1))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    }
}

fn render_delivery_line(request: &DeliverRequest, content: &str) -> String {
    let room = display_side(
        request.origin_room_name.as_deref(),
        request.origin_room_id.as_str(),
    );
    let sender = display_side(request.sender_name.as_deref(), &request.speaker);
    match reply_context(request) {
        Some(reply) => format!("[{room}/{sender}] {content}（回复上下文：{reply}）"),
        None => format!("[{room}/{sender}] {content}"),
    }
}

fn merged_rooms_placeholder(requests: &[DeliverRequest]) -> String {
    let mut merged_rooms: Vec<&MergedRoomId> = Vec::new();
    for request in requests {
        for merged_room_id in &request.merged_room_ids {
            if !merged_rooms.contains(&merged_room_id) {
                merged_rooms.push(merged_room_id);
            }
        }
    }
    if merged_rooms.is_empty() {
        "无（当前投递不属于任何 MergedRoom，ccb:send 不会广播）".to_string()
    } else {
        merged_rooms
            .iter()
            .map(|id| format!("`{}`", id.as_str()))
            .collect::<Vec<_>>()
            .join("、")
    }
}

fn read_prompt_files(label: &str, paths: &[PathBuf]) -> Result<String, String> {
    let mut contents = Vec::with_capacity(paths.len());
    for path in paths {
        let content = std::fs::read_to_string(path)
            .map_err(|error| format!("read {label} file {}: {error}", path.display()))?;
        contents.push(
            content
                .trim_end_matches(|character| character == '\r' || character == '\n')
                .to_string(),
        );
    }
    Ok(contents.join("\n\n"))
}

fn render_prompt_blocks(
    template: &str,
    blocks: &BTreeMap<String, Vec<PathBuf>>,
) -> Result<String, String> {
    const PREFIX: &str = "{{block:";
    let mut output = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find(PREFIX) {
        output.push_str(&rest[..start]);
        let after = &rest[start + PREFIX.len()..];
        let Some(end) = after.find("}}") else {
            output.push_str(&rest[start..]);
            return Ok(output);
        };
        let name = after[..end].trim();
        if let Some(paths) = blocks.get(name) {
            output.push_str(&read_prompt_files(&format!("prompt block {name}"), paths)?);
        }
        rest = &after[end + 2..];
    }
    output.push_str(rest);
    Ok(output)
}

pub fn render_agent_prompt_template(
    template: &str,
    config: &AgentAdapterConfig,
    requests: &[DeliverRequest],
    last_wake_message_id: Option<&str>,
    delivery: &str,
) -> Result<String, String> {
    let merged_rooms = merged_rooms_placeholder(requests);
    let wake = match &config.wake_condition {
        Some(condition) => condition.describe_wake(&config.sender_id),
        None => "未配置唤醒条件，所有投递都会唤醒你".to_string(),
    };
    let last_wake = if !config.include_last_wake {
        String::new()
    } else {
        match last_wake_message_id.map(str::trim).filter(|id| !id.is_empty()) {
            Some(message_id) => format!(
                "- 唤醒上下文：上次成功唤醒的消息 ID：`{message_id}`。本次不会自动附上历史消息；如需部分上下文，可按需调用 `ccb:query_messages` 查看当前 MergedRoom 的历史消息。"
            ),
            None => "- 唤醒上下文：这是该房间的首次唤醒，暂无上次唤醒消息 ID；如需部分上下文，可按需调用 `ccb:query_messages` 查看当前 MergedRoom 的历史消息。".to_string(),
        }
    };
    let instructions_text = read_prompt_files("instructions", &config.instructions)?;
    let instructions_block = if instructions_text.trim().is_empty() {
        String::new()
    } else {
        format!("\n补充说明：\n{instructions_text}\n")
    };
    let agent_name = config
        .sender_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&config.sender_id);
    let room_display = config
        .room_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| format!("（{name}）"))
        .unwrap_or_default();
    let rendered = template
        .replace("{{agent_name}}", agent_name)
        .replace("{{room_id}}", &config.room_id)
        .replace("{{sender_id}}", &config.sender_id)
        .replace("{{room_display}}", &room_display)
        .replace("{{merged_rooms}}", &merged_rooms)
        .replace("{{wake}}", &wake)
        .replace("{{last_wake}}", &last_wake)
        .replace("{{instructions_block}}", &instructions_block)
        .replace("{{delivery}}", delivery);
    render_prompt_blocks(&rendered, &config.prompt_blocks)
}

pub type DeliveryUpdateSink = Arc<dyn Fn(&DeliverRequest, DeliverOutcome) + Send + Sync>;

/// 在线控制请求：Unix socket 上的一行 JSON，也供库调用直接使用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum ControlRequest {
    Get,
    SetMode {
        mode: String,
    },
    SetConfig {
        id: String,
        value: SessionConfigValue,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionModesView {
    pub current_mode_id: Option<String>,
    pub available_modes: Vec<String>,
}

impl From<&SessionModes> for SessionModesView {
    fn from(modes: &SessionModes) -> Self {
        Self {
            current_mode_id: modes.current_mode_id.clone(),
            available_modes: modes.available_modes.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionConfigOptionView {
    pub id: String,
    pub name: String,
    pub category: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    pub current_value: SessionConfigValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
}

impl From<&SessionConfigOption> for SessionConfigOptionView {
    fn from(option: &SessionConfigOption) -> Self {
        let (kind, current_value, values) = match &option.kind {
            SessionConfigOptionKind::Select { current, values } => (
                "select".to_string(),
                SessionConfigValue::Select(current.clone()),
                Some(values.clone()),
            ),
            SessionConfigOptionKind::Boolean { current } => (
                "boolean".to_string(),
                SessionConfigValue::Boolean(*current),
                None,
            ),
        };
        Self {
            id: option.id.clone(),
            name: option.name.clone(),
            category: option.category.clone(),
            kind,
            current_value,
            values,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStateView {
    pub room_id: String,
    pub session_id: Option<String>,
    pub status: AgentSessionStatus,
    pub connected: bool,
    pub session_mode: Option<String>,
    pub config_options: BTreeMap<String, SessionConfigValue>,
    pub modes: Option<SessionModesView>,
    pub current_config_options: Vec<SessionConfigOptionView>,
}

enum WorkerCommand {
    Deliver(DeliverRequest),
    Control {
        request: ControlRequest,
        reply: Sender<Result<SessionStateView, String>>,
    },
    Shutdown,
    Notify,
}

struct WorkerState {
    config: AgentAdapterConfig,
    store: SharedAgentSessionStore,
    connection: Option<AcpConnection>,
    session_id: Option<String>,
    modes: Option<SessionModes>,
    config_options: Vec<SessionConfigOption>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
    update: DeliveryUpdateSink,
    notify: Sender<WorkerCommand>,
}

impl WorkerState {
    fn load_record(&self) -> Result<AgentSessionRecord, AcpError> {
        self.store
            .load(&self.config.room_id)
            .map_err(|error| {
                AcpError::Protocol(format!(
                    "load agent session record for {}: {error}",
                    self.config.room_id
                ))
            })
            .map(Option::unwrap_or_default)
    }

    fn ensure_session(&mut self) -> Result<(), AcpError> {
        if self.connection.is_some() && self.session_id.is_some() {
            return Ok(());
        }
        let mut record = self.load_record()?;
        if let AgentSessionStatus::Broken { error } = &record.status {
            return Err(AcpError::Protocol(format!(
                "agent session {} is broken: {error}; reset the stored session record to create a new session",
                self.config.room_id
            )));
        }

        let notify = self.notify.clone();
        let mut connection = AcpConnection::spawn_with_update_hook(
            &self.config.argv,
            self.config.cwd.as_deref(),
            &self.config.envs,
            self.config.permission,
            Some(Arc::new(move || {
                let _ = notify.send(WorkerCommand::Notify);
            })),
        )?;
        let init = match connection.initialize(self.config.initialize_timeout) {
            Ok(init) => init,
            Err(error) => {
                connection.stop();
                return Err(error);
            }
        };
        let servers: Vec<McpServerSpec> = self.config.mcp_server.clone().into_iter().collect();
        let cwd = match &self.config.cwd {
            Some(cwd) => cwd.to_string_lossy().into_owned(),
            None => std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .to_string_lossy()
                .into_owned(),
        };
        let session = if let Some(session_id) = record.session_id.clone() {
            if !init.load_session {
                connection.stop();
                return Err(self.fail_broken(
                    record,
                    format!(
                        "agent does not advertise session/load (loadSession=false) for session {session_id}"
                    ),
                ));
            }
            match connection.session_load(&session_id, &cwd, &servers, self.config.session_timeout)
            {
                Ok(session) => {
                    (self.log)(&format!("acp session loaded {session_id}"));
                    session
                }
                Err(error) => {
                    connection.stop();
                    return match error {
                        AcpError::Rpc { .. } => Err(self.fail_broken(
                            record,
                            format!("session/load {session_id} rejected: {error}"),
                        )),
                        other => Err(other),
                    };
                }
            }
        } else {
            let session = match connection.session_new(&cwd, &servers, self.config.session_timeout)
            {
                Ok(session) => session,
                Err(error) => {
                    connection.stop();
                    return Err(error);
                }
            };
            let mut new_record = record.clone();
            new_record.session_id = Some(session.session_id.clone());
            if let Err(error) = self.store.save(&self.config.room_id, &new_record) {
                connection.stop();
                return Err(AcpError::Protocol(format!(
                    "persist agent session {}: {error}",
                    session.session_id
                )));
            }
            record = new_record;
            (self.log)(&format!("acp session created {}", session.session_id));
            session
        };
        let mut modes = session.modes.clone();
        let mut config_options = session.config_options.clone();
        if let Err(error) = apply_session_options(
            &mut connection,
            &session.session_id,
            &mut modes,
            &mut config_options,
            record.session_mode.as_deref(),
            &record.config_options,
            self.config.session_timeout,
            &self.log,
        ) {
            connection.stop();
            return Err(error);
        }
        self.connection = Some(connection);
        self.session_id = Some(session.session_id);
        self.modes = modes;
        self.config_options = config_options;
        Ok(())
    }

    fn fail_broken(&self, mut record: AgentSessionRecord, message: String) -> AcpError {
        (self.log)(&format!(
            "acp session {} marked broken: {message}",
            self.config.room_id
        ));
        record.status = AgentSessionStatus::Broken {
            error: message.clone(),
        };
        match self.store.save(&self.config.room_id, &record) {
            Ok(()) => AcpError::Protocol(message),
            Err(error) => AcpError::Protocol(format!(
                "{message}; failed to persist broken state: {error}"
            )),
        }
    }

    fn prompt_once(&mut self, text: &str) -> Result<String, AcpError> {
        let session_id = self.session_id.clone().unwrap_or_default();
        match self.connection.as_mut() {
            Some(connection) => connection.prompt(&session_id, text, self.config.prompt_timeout),
            None => Err(AcpError::Closed),
        }
    }

    fn remember_successful_wake(&self, message_id: &str) {
        if let Err(error) = self
            .store
            .save_last_wake_message_id(&self.config.room_id, message_id)
        {
            (self.log)(&format!(
                "failed to persist last wake message id for {}: {error}",
                self.config.room_id
            ));
        }
    }

    fn run_delivery_batch(&mut self, requests: &[DeliverRequest]) -> Result<String, AcpError> {
        self.ensure_session()?;
        self.reconcile_or_drop()?;
        let last_wake_message_id = if self.config.include_last_wake {
            match self.store.load_last_wake_message_id(&self.config.room_id) {
                Ok(message_id) => message_id,
                Err(error) => {
                    (self.log)(&format!(
                        "failed to load last wake message id for {}: {error}",
                        self.config.room_id
                    ));
                    None
                }
            }
        } else {
            None
        };
        let text = render_agent_prompt_batch_with_last_wake(
            requests,
            &self.config,
            last_wake_message_id.as_deref(),
        )
        .map_err(AcpError::Protocol)?;
        if text.is_empty() {
            return Ok("empty".into());
        }
        // 空闲期间 agent 可能已退出并关闭连接：先主动探测一次，必要时立即重连并恢复会话。
        if self
            .connection
            .as_ref()
            .is_some_and(AcpConnection::is_closed)
        {
            (self.log)(&format!(
                "acp connection closed before prompt for {}; reconnecting",
                self.config.room_id
            ));
            self.drop_connection();
            self.ensure_session()?;
            self.reconcile_or_drop()?;
        }
        match self.prompt_once(&text) {
            Ok(stop_reason) => {
                self.reconcile_or_drop()?;
                if let Some(last) = requests.last() {
                    self.remember_successful_wake(last.message_id.as_str());
                }
                Ok(stop_reason)
            }
            Err(AcpError::Closed) => {
                // 空闲期间 ACP agent 进程/连接可能已关闭：丢弃旧连接，重新拉起连接并用
                // session/load 恢复同一会话后重试一次，避免把这次投递直接判失败。
                (self.log)(&format!(
                    "acp connection closed before prompt for {}; reconnecting and retrying",
                    self.config.room_id
                ));
                self.drop_connection();
                self.ensure_session()?;
                self.reconcile_or_drop()?;
                match self.prompt_once(&text) {
                    Ok(stop_reason) => {
                        self.reconcile_or_drop()?;
                        if let Some(last) = requests.last() {
                            self.remember_successful_wake(last.message_id.as_str());
                        }
                        Ok(stop_reason)
                    }
                    Err(error) => {
                        self.drop_connection();
                        Err(error)
                    }
                }
            }
            Err(error) => {
                self.drop_connection();
                Err(error)
            }
        }
    }

    fn drop_connection(&mut self) {
        if let Some(mut connection) = self.connection.take() {
            connection.stop();
        }
        self.session_id = None;
        self.modes = None;
        self.config_options.clear();
    }

    fn drain_and_reconcile(&mut self) -> Result<(), AcpError> {
        let updates = self
            .connection
            .as_mut()
            .map(AcpConnection::drain_updates)
            .unwrap_or_default();
        if updates.is_empty() {
            return Ok(());
        }
        let current_session = self.session_id.clone();
        for update in updates {
            match update {
                SessionUpdate::CurrentMode {
                    session_id,
                    mode_id,
                } if current_session.as_deref() == Some(session_id.as_str()) => {
                    (self.log)(&format!("acp session current_mode_update {mode_id}"));
                    if let Some(modes) = self.modes.as_mut() {
                        modes.current_mode_id = Some(mode_id);
                    }
                }
                SessionUpdate::ConfigOptions {
                    session_id,
                    config_options,
                } if current_session.as_deref() == Some(session_id.as_str()) => {
                    (self.log)(&format!(
                        "acp session config_option_update [{}]",
                        describe_config_options(&config_options)
                    ));
                    self.config_options = config_options;
                }
                _ => {}
            }
        }
        self.reconcile_desired()
    }

    fn reconcile_or_drop(&mut self) -> Result<(), AcpError> {
        match self.drain_and_reconcile() {
            Ok(()) => Ok(()),
            Err(error) => {
                self.drop_connection();
                Err(error)
            }
        }
    }

    fn reconcile_desired(&mut self) -> Result<(), AcpError> {
        let record = self.load_record()?;
        if self.connection.is_none() {
            return Ok(());
        }
        let Some(session_id) = self.session_id.clone() else {
            return Ok(());
        };
        let timeout = self.config.session_timeout;
        let connection = self
            .connection
            .as_mut()
            .expect("checked connection presence");
        let modes = &mut self.modes;
        let options = &mut self.config_options;
        let log = &self.log;
        let mut configured = record.config_options.clone();

        if let Some(mode) = record.session_mode.as_deref() {
            if let Some(option_id) = options
                .iter()
                .find(|option| is_mode_option(option))
                .map(|option| option.id.clone())
                && let Some(existing) = configured.get(&option_id)
            {
                match existing {
                    SessionConfigValue::Select(value) if value.as_str() == mode => {
                        configured.remove(&option_id);
                    }
                    _ => {
                        return Err(AcpError::Protocol(format!(
                            "session_mode {mode:?} conflicts with config_options[{}]={:?}",
                            option_id,
                            existing.describe()
                        )));
                    }
                }
            }
            apply_mode_live(connection, &session_id, modes, options, mode, timeout, log)?;
        }

        let mut entries = sorted_config_entries(options, configured);
        for (_, id, value) in entries.drain(..) {
            apply_config_option_live(connection, &session_id, options, &id, &value, timeout, log)?;
        }
        Ok(())
    }

    fn state_view(&self) -> Result<SessionStateView, AcpError> {
        let record = self.load_record()?;
        let AgentSessionRecord {
            session_id,
            status,
            session_mode,
            config_options,
        } = record;
        Ok(SessionStateView {
            room_id: self.config.room_id.clone(),
            session_id: session_id.or_else(|| self.session_id.clone()),
            status,
            connected: self.connection.is_some(),
            session_mode,
            config_options,
            modes: self.modes.as_ref().map(SessionModesView::from),
            current_config_options: self
                .config_options
                .iter()
                .map(SessionConfigOptionView::from)
                .collect(),
        })
    }

    fn handle_control(&mut self, request: ControlRequest) -> Result<SessionStateView, AcpError> {
        match request {
            ControlRequest::Get => {
                if self.connection.is_some() {
                    self.reconcile_or_drop()?;
                }
                self.state_view()
            }
            ControlRequest::SetMode { mode } => self.set_mode_online(&mode),
            ControlRequest::SetConfig { id, value } => self.set_config_online(&id, &value),
        }
    }

    fn set_mode_online(&mut self, mode: &str) -> Result<SessionStateView, AcpError> {
        self.ensure_session()?;
        self.reconcile_or_drop()?;
        let mut record = self.load_record()?;
        let mode_option_id = self
            .config_options
            .iter()
            .find(|option| is_mode_option(option))
            .map(|option| option.id.clone());
        let session_id = self.session_id.clone().unwrap_or_default();
        let timeout = self.config.session_timeout;
        let connection = self
            .connection
            .as_mut()
            .expect("ensure_session opened connection");
        apply_mode_live(
            connection,
            &session_id,
            &mut self.modes,
            &mut self.config_options,
            mode,
            timeout,
            &self.log,
        )?;
        record.session_mode = Some(mode.to_string());
        if let Some(option_id) = mode_option_id {
            record
                .config_options
                .insert(option_id, SessionConfigValue::Select(mode.to_string()));
        }
        if let Err(error) = self.store.save(&self.config.room_id, &record) {
            self.drop_connection();
            return Err(AcpError::Protocol(format!(
                "persist agent session mode: {error}"
            )));
        }
        self.state_view()
    }

    fn set_config_online(
        &mut self,
        id: &str,
        value: &SessionConfigValue,
    ) -> Result<SessionStateView, AcpError> {
        self.ensure_session()?;
        self.reconcile_or_drop()?;
        let mut record = self.load_record()?;
        let mode_option_id = self
            .config_options
            .iter()
            .find(|option| is_mode_option(option))
            .map(|option| option.id.clone());
        if let (Some(mode), Some(mode_option_id)) =
            (record.session_mode.as_deref(), mode_option_id.as_deref())
            && id == mode_option_id
        {
            match value {
                SessionConfigValue::Select(selected) if selected == mode => {}
                _ => {
                    return Err(AcpError::Protocol(format!(
                        "session config option {id:?} conflicts with session_mode {mode:?}; use set_mode instead"
                    )));
                }
            }
        }
        let session_id = self.session_id.clone().unwrap_or_default();
        let timeout = self.config.session_timeout;
        let connection = self
            .connection
            .as_mut()
            .expect("ensure_session opened connection");
        apply_config_option_live(
            connection,
            &session_id,
            &mut self.config_options,
            id,
            value,
            timeout,
            &self.log,
        )?;
        record.config_options.insert(id.to_string(), value.clone());
        if let Err(error) = self.store.save(&self.config.room_id, &record) {
            self.drop_connection();
            return Err(AcpError::Protocol(format!(
                "persist agent session config option {id}: {error}"
            )));
        }
        self.state_view()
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

fn apply_config_option_live(
    connection: &mut AcpConnection,
    session_id: &str,
    options: &mut Vec<SessionConfigOption>,
    id: &str,
    value: &SessionConfigValue,
    timeout: Duration,
    log: &Arc<dyn Fn(&str) + Send + Sync>,
) -> Result<bool, AcpError> {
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
    validate_config_value(option, value)?;
    if option_holds(option, value) {
        return Ok(false);
    }
    let updated = connection.set_config_option(session_id, id, value, timeout)?;
    *options = updated;
    (log)(&format!("acp session config {id}={}", value.describe()));
    Ok(true)
}

fn apply_mode_live(
    connection: &mut AcpConnection,
    session_id: &str,
    modes: &mut Option<SessionModes>,
    options: &mut Vec<SessionConfigOption>,
    mode: &str,
    timeout: Duration,
    log: &Arc<dyn Fn(&str) + Send + Sync>,
) -> Result<bool, AcpError> {
    let legacy_modes = modes
        .as_ref()
        .filter(|modes| !modes.available_modes.is_empty());
    if let Some(legacy) = legacy_modes {
        if !legacy
            .available_modes
            .iter()
            .any(|available| available.as_str() == mode)
        {
            return Err(AcpError::Protocol(format!(
                "session mode {mode:?} not advertised; available: {}",
                legacy.available_modes.join(", ")
            )));
        }
        if legacy.current_mode_id.as_deref() == Some(mode) {
            return Ok(false);
        }
        connection.set_mode(session_id, mode, timeout)?;
        if let Some(modes) = modes.as_mut() {
            modes.current_mode_id = Some(mode.to_string());
        }
        (log)(&format!("acp session mode set to {mode}"));
        return Ok(true);
    }
    let Some(option) = options.iter().find(|option| is_mode_option(option)) else {
        return Err(AcpError::Protocol(format!(
            "session mode {mode:?} not advertised; agent reports neither modes nor a mode config option"
        )));
    };
    let option_id = option.id.clone();
    let value = SessionConfigValue::Select(mode.to_string());
    let changed = apply_config_option_live(
        connection, session_id, options, &option_id, &value, timeout, log,
    )?;
    if changed {
        (log)(&format!("acp session mode set to {mode}"));
    }
    Ok(changed)
}

fn sorted_config_entries(
    options: &[SessionConfigOption],
    configured: BTreeMap<String, SessionConfigValue>,
) -> Vec<(bool, String, SessionConfigValue)> {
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
    entries
}

fn apply_session_options(
    connection: &mut AcpConnection,
    session_id: &str,
    modes: &mut Option<SessionModes>,
    options: &mut Vec<SessionConfigOption>,
    session_mode: Option<&str>,
    configured_options: &BTreeMap<String, SessionConfigValue>,
    timeout: Duration,
    log: &Arc<dyn Fn(&str) + Send + Sync>,
) -> Result<(), AcpError> {
    let modes_summary = modes
        .as_ref()
        .map(|modes| {
            format!(
                "current={} available=[{}]",
                modes.current_mode_id.as_deref().unwrap_or("none"),
                modes.available_modes.join("|")
            )
        })
        .unwrap_or_else(|| "none".into());
    let options_summary = describe_config_options(options);
    (log)(&format!(
        "acp session options: modes {modes_summary}; config [{options_summary}]"
    ));

    let mut configured = configured_options.clone();

    if let Some(mode) = session_mode {
        let mode_option = options.iter().find(|option| is_mode_option(option));
        if let Some(option) = mode_option
            && let Some(existing) = configured.get(&option.id)
        {
            match existing {
                SessionConfigValue::Select(value) if value.as_str() == mode => {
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
        apply_mode_live(connection, session_id, modes, options, mode, timeout, log)?;
    }

    for (_, id, value) in sorted_config_entries(options, configured) {
        apply_config_option_live(connection, session_id, options, &id, &value, timeout, log)?;
    }
    Ok(())
}

/// CCB→agent 推送端。`push` 只负责入队；后台 worker 顺序消费。
pub struct AcpAgentAdapter {
    tx: Option<Sender<WorkerCommand>>,
    join: Option<JoinHandle<()>>,
    control_timeout: Duration,
    sender_id: String,
    wake_condition: Option<WakeCondition>,
}

/// 可在进程内共享的控制句柄；与 `AcpAgentAdapter` 共用同一个 worker 队列。
#[derive(Clone)]
pub struct AcpControlHandle {
    tx: Option<Sender<WorkerCommand>>,
    control_timeout: Duration,
}

impl AcpControlHandle {
    pub fn control(&self, request: ControlRequest) -> Result<SessionStateView, String> {
        send_control(self.tx.as_ref(), request, self.control_timeout)
    }
}

impl AcpAgentAdapter {
    pub fn start(config: AgentAdapterConfig, store: SharedAgentSessionStore) -> Self {
        Self::start_with_events(config, store, Arc::new(|_| {}), Arc::new(|_, _| {}))
    }

    pub fn start_with_log(
        config: AgentAdapterConfig,
        store: SharedAgentSessionStore,
        log: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Self {
        Self::start_with_events(config, store, log, Arc::new(|_, _| {}))
    }

    pub fn start_with_events(
        config: AgentAdapterConfig,
        store: SharedAgentSessionStore,
        log: Arc<dyn Fn(&str) + Send + Sync>,
        update: DeliveryUpdateSink,
    ) -> Self {
        let control_timeout = config.initialize_timeout
            + config.session_timeout
            + config.prompt_timeout
            + Duration::from_secs(1);
        let wake_condition = config.wake_condition.clone();
        let sender_id = config.sender_id.clone();
        let (tx, rx) = mpsc::channel();
        let worker_tx = tx.clone();
        let join = std::thread::spawn(move || worker(config, store, rx, worker_tx, log, update));
        Self {
            tx: Some(tx),
            join: Some(join),
            control_timeout,
            sender_id,
            wake_condition,
        }
    }

    /// 把一条 Delivery 推给 agent；入队成功即视为已交给适配器。
    /// 不满足唤醒条件时直接返回 `Skipped`，不创建会话也不调用 ACP。
    pub fn push(&self, request: DeliverRequest) -> DeliverOutcome {
        if let Some(condition) = &self.wake_condition
            && !condition.matches(&request, &self.sender_id)
        {
            return DeliverOutcome::Skipped {
                reason: format!(
                    "wake condition not matched (reply wake: {}, contains_any: {})",
                    condition.wake_on_reply,
                    condition.describe()
                ),
            };
        }
        let native_id = request.message_id.to_string();
        let Some(tx) = &self.tx else {
            return DeliverOutcome::Failed {
                error: "agent adapter is shut down".into(),
                retryable: false,
            };
        };
        match tx.send(WorkerCommand::Deliver(request)) {
            Ok(()) => DeliverOutcome::Sent {
                parts: vec![ccb_proto::message::DeliveryPart::whole(native_id)],
            },
            Err(_) => DeliverOutcome::Failed {
                error: "agent adapter worker stopped".into(),
                retryable: true,
            },
        }
    }

    pub fn control(&self, request: ControlRequest) -> Result<SessionStateView, String> {
        send_control(self.tx.as_ref(), request, self.control_timeout)
    }

    pub fn control_handle(&self) -> AcpControlHandle {
        AcpControlHandle {
            tx: self.tx.clone(),
            control_timeout: self.control_timeout,
        }
    }

    pub fn shutdown(mut self) {
        self.close();
    }

    fn close(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WorkerCommand::Shutdown);
        }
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

fn send_control(
    tx: Option<&Sender<WorkerCommand>>,
    request: ControlRequest,
    timeout: Duration,
) -> Result<SessionStateView, String> {
    let Some(tx) = tx else {
        return Err("agent adapter is shut down".into());
    };
    let (reply_tx, reply_rx) = mpsc::channel();
    tx.send(WorkerCommand::Control {
        request,
        reply: reply_tx,
    })
    .map_err(|_| "agent adapter worker stopped".to_string())?;
    match reply_rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            Err("control request timed out waiting for agent turn".into())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err("agent adapter worker stopped".into()),
    }
}

fn collect_delivery_batch(
    first: DeliverRequest,
    rx: &Receiver<WorkerCommand>,
    pending: &mut VecDeque<WorkerCommand>,
    max_batch: usize,
) -> Vec<DeliverRequest> {
    let mut batch = vec![first];
    let max_batch = max_batch.max(1);
    while batch.len() < max_batch {
        match rx.try_recv() {
            Ok(WorkerCommand::Deliver(request)) => batch.push(request),
            Ok(other) => {
                pending.push_back(other);
                break;
            }
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
        }
    }
    batch
}

fn worker(
    config: AgentAdapterConfig,
    store: SharedAgentSessionStore,
    rx: Receiver<WorkerCommand>,
    notify: Sender<WorkerCommand>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
    update: DeliveryUpdateSink,
) {
    let max_batch = config.batch_max_messages;
    let mut state = WorkerState {
        config,
        store,
        connection: None,
        session_id: None,
        modes: None,
        config_options: Vec::new(),
        log,
        update,
        notify,
    };
    let mut pending = VecDeque::new();
    loop {
        let Some(command) = pending.pop_front().or_else(|| rx.recv().ok()) else {
            break;
        };
        match command {
            WorkerCommand::Deliver(first) => {
                let batch = collect_delivery_batch(first, &rx, &mut pending, max_batch);
                let message_ids = batch
                    .iter()
                    .map(|request| request.message_id.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                match state.run_delivery_batch(&batch) {
                    Ok(stop_reason) => {
                        if stop_reason != "end_turn" && stop_reason != "empty" {
                            (state.log)(&format!(
                                "acp prompt for [{message_ids}] ({} messages) ended with stopReason {stop_reason}",
                                batch.len()
                            ));
                        }
                    }
                    Err(error) => {
                        let message = format!("acp prompt for [{message_ids}] failed: {error}");
                        (state.log)(&message);
                        for request in &batch {
                            (state.update)(
                                request,
                                DeliverOutcome::Failed {
                                    error: message.clone(),
                                    retryable: false,
                                },
                            );
                        }
                    }
                }
            }
            WorkerCommand::Control { request, reply } => {
                let result = state
                    .handle_control(request)
                    .map_err(|error| error.to_string());
                let _ = reply.send(result);
            }
            WorkerCommand::Notify => {
                if state.connection.is_some()
                    && let Err(error) = state.reconcile_or_drop()
                {
                    (state.log)(&format!("acp session update reconcile failed: {error}"));
                }
            }
            WorkerCommand::Shutdown => break,
        }
    }
    state.drop_connection();
}

#[cfg(test)]
mod tests {
    use super::*;
    use ccb_proto::ids::{MergedRoomId, MessageId, RoomId};
    use ccb_proto::port::ReplyTarget;
    use serde_json::json;

    fn request(text: &str) -> DeliverRequest {
        DeliverRequest {
            message_id: MessageId::new("m1"),
            target_room_id: RoomId::new("agent:doubao/prod-1"),
            origin_room_id: RoomId::new("qq:group/200000000003"),
            speaker: "100000000001".into(),
            content: ccb_proto::content::text_content(text),
            content_sources: Vec::new(),
            origin_room_name: Some("测试群".into()),
            origin_room_avatar: None,
            sender_name: Some("用户".into()),
            sender_avatar: None,
            merged_room_ids: vec![MergedRoomId::new("prod-verify")],
            reply_targets: Vec::new(),
        }
    }

    #[test]
    fn wake_condition_matches_case_insensitive_and_chinese() {
        let condition = WakeCondition {
            contains_any: vec!["doubao".into(), "豆包".into()],
            wake_on_reply: true,
        };
        condition.validate().unwrap();
        assert!(condition.matches(&request("hey DOUBAO"), "doubao"));
        assert!(condition.matches(&request("@豆包，说话"), "doubao"));
        assert!(!condition.matches(&request("普通消息"), "doubao"));
        assert!(!condition.matches(
            &DeliverRequest {
                content: json!({"text": "", "segments": [
                    {"type": "image", "url": "https://cdn.example/cat.png"},
                    {"type": "opaque", "platform": "qq", "payload": {"type": "face", "data": {}}}
                ]}),
                content_sources: Vec::new(),
                ..request("")
            },
            "doubao"
        ));
        let reply_to_me = DeliverRequest {
            content: ccb_proto::content::text_content("普通回复"),
            content_sources: Vec::new(),
            reply_targets: vec![ReplyTarget {
                message_id: MessageId::new("m0"),
                speaker: "doubao".into(),
                sender_name: Some("豆包".into()),
                text: Some("原始消息".into()),
            }],
            ..request("")
        };
        assert!(condition.matches(&reply_to_me, "doubao"));
        assert!(!condition.matches(&reply_to_me, "other-agent"));
        let reply_off = WakeCondition {
            contains_any: vec!["doubao".into(), "豆包".into()],
            wake_on_reply: false,
        };
        assert!(!reply_off.matches(&reply_to_me, "doubao"));
        assert!(reply_off.matches(&request("hey DOUBAO"), "doubao"));
        assert!(
            WakeCondition {
                contains_any: vec![" ".into()],
                wake_on_reply: true,
            }
            .validate()
            .is_err()
        );
        assert!(WakeCondition::default().validate().is_err());
        let legacy: WakeCondition =
            serde_json::from_value(json!({"contains_any": ["doubao", "豆包"]})).unwrap();
        assert!(legacy.wake_on_reply);
        let disabled: WakeCondition =
            serde_json::from_value(json!({"contains_any": ["doubao"], "wake_on_reply": false}))
                .unwrap();
        assert!(!disabled.wake_on_reply);
    }

    #[test]
    fn render_delivery_renders_canonical_segments() {
        assert_eq!(
            render_delivery(&ccb_proto::content::text_content("hi")),
            "hi"
        );
        assert_eq!(
            render_delivery(&json!({
                "text": "",
                "segments": [
                    {"type": "image", "url": "https://cdn.example/cat.png"},
                    {"type": "text", "text": " 看"},
                    {"type": "opaque", "platform": "qq", "payload": {"type": "face", "data": {}}},
                    {"type": "video", "url": "https://x"}
                ]
            })),
            "[图片: https://cdn.example/cat.png] 看[qq 消息段: face][未知消息段: video]"
        );
    }

    #[test]
    fn render_agent_prompt_stages_file_into_workspace() {
        let base = std::env::temp_dir().join(format!(
            "ccb-agent-prompt-media-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let workspace = base.join("workspace");
        let source_dir = base.join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = source_dir.join("demo.txt");
        std::fs::write(&source, b"hello").unwrap();
        let mut config = AgentAdapterConfig::with_default_timeouts(
            "agent:doubao/dev",
            "doubao",
            vec!["agent".into()],
        );
        config.cwd = Some(workspace.clone());
        let req = DeliverRequest {
            message_id: MessageId::new("m-media"),
            content: json!({
                "text": "",
                "segments": [
                    {"type": "text", "text": "看附件 "},
                    {"type": "file", "path": source.to_string_lossy(), "name": "demo.txt"}
                ]
            }),
            content_sources: Vec::new(),
            ..request("")
        };
        let prompt = render_agent_prompt(&req, &config).unwrap();
        assert!(prompt.contains("看附件"), "{prompt}");
        assert!(
            !prompt.contains(&source.to_string_lossy().into_owned()),
            "{prompt}"
        );
        let staged = prompt
            .split("[文件: demo.txt ")
            .nth(1)
            .unwrap()
            .split(']')
            .next()
            .unwrap();
        let staged_path = std::path::Path::new(staged);
        assert!(staged_path.starts_with(&workspace), "{prompt}");
        assert_eq!(std::fs::read(staged_path).unwrap(), b"hello");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn render_agent_prompt_includes_identity_tools_and_context() {
        let mut config = AgentAdapterConfig::with_default_timeouts(
            "agent:doubao/prod-1",
            "doubao",
            vec!["agent".into()],
        );
        config.room_name = Some("豆包生产房间".into());
        config.sender_name = Some("豆包".into());
        let instructions_path = std::env::temp_dir().join(format!(
            "ccb-agent-acp-instructions-{}.md",
            std::process::id()
        ));
        std::fs::write(&instructions_path, "你是聊天与自然语言任务处理 Agent。").unwrap();
        config.instructions = vec![instructions_path.clone()];
        config.prompt_file = Some(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/agent-prompt.md"),
        );
        config.wake_condition = Some(WakeCondition {
            contains_any: vec!["doubao".into(), "豆包".into()],
            wake_on_reply: true,
        });
        let prompt = render_agent_prompt(&request("@doubao 帮我总结"), &config).unwrap();
        for expected in [
            "聊天和自然语言任务处理",
            "豆包生产房间",
            "ccb:send",
            "ccb:query_messages",
            "prod-verify",
            "doubao",
            "豆包",
            "skipped",
            "首次唤醒",
            "ccb:query_messages",
            "你是聊天与自然语言任务处理 Agent。",
            "[测试群(qq:group/200000000003)/用户(100000000001)] @doubao 帮我总结",
        ] {
            assert!(
                prompt.contains(expected),
                "missing {expected:?} in {prompt}"
            );
        }
        let previous = render_agent_prompt_with_last_wake(
            &request("@doubao 继续"),
            &config,
            Some("msg-previous"),
        )
        .unwrap();
        assert!(previous.contains("上次成功唤醒的消息 ID：`msg-previous`"));
        assert!(previous.contains("ccb:query_messages"));
        assert!(!previous.contains("{{last_wake}}"));
        assert!(prompt.contains("这是该房间的首次唤醒"));
        assert!(prompt.contains("- 唤醒上下文："));
        let mut no_last_wake = config.clone();
        no_last_wake.include_last_wake = false;
        let hidden = render_agent_prompt_with_last_wake(
            &request("@doubao 继续"),
            &no_last_wake,
            Some("msg-previous"),
        )
        .unwrap();
        assert!(!hidden.contains("msg-previous"));
        assert!(!hidden.contains("唤醒上下文"));
        let batch = render_agent_prompt_batch_with_last_wake(
            &[
                request("@doubao 第一条"),
                DeliverRequest {
                    message_id: MessageId::new("m2"),
                    content: ccb_proto::content::text_content("@doubao 第二条"),
                    content_sources: Vec::new(),
                    speaker: "100000000002".into(),
                    sender_name: Some("另一个用户".into()),
                    ..request("")
                },
            ],
            &config,
            Some("msg-previous"),
        )
        .unwrap();
        assert!(batch.contains("本次合并投递 2 条消息"));
        assert!(
            batch.contains("1. [测试群(qq:group/200000000003)/用户(100000000001)] @doubao 第一条")
        );
        assert!(batch.contains(
            "2. [测试群(qq:group/200000000003)/另一个用户(100000000002)] @doubao 第二条"
        ));
        assert!(batch.contains("`msg-previous`"));
        assert_eq!(batch.matches("`prod-verify`").count(), 1);
        let reply_prompt = render_agent_prompt(
            &DeliverRequest {
                content: ccb_proto::content::text_content("这条是回复"),
                content_sources: Vec::new(),
                reply_targets: vec![ReplyTarget {
                    message_id: MessageId::new("m0"),
                    speaker: "doubao".into(),
                    sender_name: Some("豆包".into()),
                    text: Some("原始消息".into()),
                }],
                ..request("")
            },
            &config,
        )
        .unwrap();
        assert!(
            reply_prompt.contains("回复上下文：豆包(doubao): 原始消息"),
            "missing reply context in {reply_prompt}"
        );
        let _ = std::fs::remove_file(&instructions_path);
    }

    #[test]
    fn render_agent_prompt_injects_prompt_blocks_from_multiple_files() {
        let mut config = AgentAdapterConfig::with_default_timeouts(
            "agent:doubao/prod-1",
            "doubao",
            vec!["agent".into()],
        );
        config.prompt_file = Some(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/agent-prompt.md"),
        );
        let dir = std::env::temp_dir().join(format!(
            "ccb-agent-acp-prompt-blocks-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("first.md");
        let second = dir.join("second.md");
        std::fs::write(&first, "第一条规则\n").unwrap();
        std::fs::write(&second, "第二条规则\n").unwrap();
        config.prompt_blocks.insert(
            "host_file_policy".into(),
            vec![first.clone(), second.clone()],
        );

        let prompt = render_agent_prompt(&request("@doubao 测试"), &config).unwrap();
        assert!(prompt.contains("第一条规则\n\n第二条规则"), "{prompt}");
        assert!(!prompt.contains("{{block:host_file_policy}}"));

        config.prompt_blocks.remove("host_file_policy");
        let prompt = render_agent_prompt(&request("@doubao 测试"), &config).unwrap();
        assert!(!prompt.contains("{{block:host_file_policy}}"));
        assert!(!prompt.contains("host_file_policy"));

        config
            .prompt_blocks
            .insert("host_file_policy".into(), vec![dir.join("missing.md")]);
        let error = render_agent_prompt(&request("@doubao 测试"), &config).unwrap_err();
        assert!(
            error.contains("read prompt block host_file_policy"),
            "{error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collects_consecutive_deliveries_without_consuming_control() {
        let (tx, rx) = mpsc::channel();
        tx.send(WorkerCommand::Deliver(DeliverRequest {
            message_id: MessageId::new("m2"),
            ..request("第二条")
        }))
        .unwrap();
        tx.send(WorkerCommand::Deliver(DeliverRequest {
            message_id: MessageId::new("m3"),
            ..request("第三条")
        }))
        .unwrap();
        let (reply_tx, _reply_rx) = mpsc::channel();
        tx.send(WorkerCommand::Control {
            request: ControlRequest::Get,
            reply: reply_tx,
        })
        .unwrap();
        tx.send(WorkerCommand::Deliver(DeliverRequest {
            message_id: MessageId::new("m4"),
            ..request("第四条")
        }))
        .unwrap();
        let mut pending = VecDeque::new();
        let batch = collect_delivery_batch(
            DeliverRequest {
                message_id: MessageId::new("m1"),
                ..request("第一条")
            },
            &rx,
            &mut pending,
            20,
        );
        assert_eq!(
            batch
                .iter()
                .map(|request| request.message_id.to_string())
                .collect::<Vec<_>>(),
            ["m1", "m2", "m3"]
        );
        assert!(matches!(
            pending.front(),
            Some(WorkerCommand::Control { .. })
        ));
        match rx.recv().unwrap() {
            WorkerCommand::Deliver(request) => {
                assert_eq!(request.message_id.as_str(), "m4");
            }
            _ => panic!("expected deferred delivery m4"),
        }

        let (tx, rx) = mpsc::channel();
        tx.send(WorkerCommand::Deliver(DeliverRequest {
            message_id: MessageId::new("m2"),
            ..request("第二条")
        }))
        .unwrap();
        let capped = collect_delivery_batch(
            DeliverRequest {
                message_id: MessageId::new("m1"),
                ..request("第一条")
            },
            &rx,
            &mut VecDeque::new(),
            1,
        );
        assert_eq!(capped.len(), 1);
        match rx.try_recv().unwrap() {
            WorkerCommand::Deliver(request) => assert_eq!(request.message_id.as_str(), "m2"),
            _ => panic!("expected queued delivery m2 to remain"),
        }
    }
}
