//! 外部插件进程宿主：拉起插件、校验 manifest，并通过 stdio 协议转发请求。

use crate::approval::ApprovalPolicy;
use crate::permission::PermissionPlugin;
use crate::registry::ToolExecutor;
use ccb_core::error::CoreError;
use ccb_proto::action::Action;
use ccb_proto::error::ErrorCode;
use ccb_proto::permission::{Approval, PermissionRequest, Verdict};
use ccb_proto::plugin::PluginManifest;
use ccb_proto::plugin_wire::{HostToPlugin, PLUGIN_WIRE_VERSION, PluginResult, PluginToHost};
use ccb_proto::room::SenderRef;
use serde_json::Value;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub struct PluginProcessConfig {
    pub plugin_id: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub startup_timeout: Duration,
    pub request_timeout: Duration,
}

pub struct StartedPlugin {
    pub manifest: PluginManifest,
    pub handle: PluginHandle,
}

enum PluginEvent {
    Message(PluginToHost),
    Error(String),
    Exited,
}

struct PluginRuntime {
    plugin_id: String,
    manifest: PluginManifest,
    child: Child,
    stdin: Option<ChildStdin>,
    events: Receiver<PluginEvent>,
    reader: Option<JoinHandle<()>>,
    next_request_id: u64,
    request_timeout: Duration,
    alive: bool,
}

impl PluginRuntime {
    fn write_message(&mut self, message: &HostToPlugin) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(format!("plugin {} is not running", self.plugin_id));
        };
        let text = serde_json::to_string(message)
            .map_err(|error| format!("encode message for plugin {}: {error}", self.plugin_id))?;
        writeln!(stdin, "{text}")
            .and_then(|_| stdin.flush())
            .map_err(|error| format!("write plugin {} stdin: {error}", self.plugin_id))
    }

    fn rpc<T>(
        &mut self,
        label: &str,
        build: impl FnOnce(u64) -> HostToPlugin,
        extract: impl Fn(&PluginToHost, u64) -> Option<PluginResult<T>>,
    ) -> Result<T, String> {
        if !self.alive {
            return Err(format!("plugin {} is not running", self.plugin_id));
        }
        self.next_request_id += 1;
        let request_id = self.next_request_id;
        let message = build(request_id);
        if let Err(error) = self.write_message(&message) {
            self.terminate();
            return Err(error);
        }
        let deadline = Instant::now() + self.request_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let message = format!(
                    "plugin {} {label} timed out after {:?}",
                    self.plugin_id, self.request_timeout
                );
                self.terminate();
                return Err(message);
            }
            let event = match self.events.recv_timeout(remaining) {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) => {
                    let message = format!(
                        "plugin {} {label} timed out after {:?}",
                        self.plugin_id, self.request_timeout
                    );
                    self.terminate();
                    return Err(message);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.alive = false;
                    return Err(format!(
                        "plugin {} exited before {label} result",
                        self.plugin_id
                    ));
                }
            };
            match event {
                PluginEvent::Message(message) => {
                    if let Some(result) = extract(&message, request_id) {
                        return match result {
                            PluginResult::Ok { value } => Ok(value),
                            PluginResult::Err { error } => {
                                Err(format!("plugin {} {label} failed: {error}", self.plugin_id))
                            }
                        };
                    }
                    eprintln!(
                        "ccb-plugin {}: ignored unexpected message during {label}",
                        self.plugin_id
                    );
                }
                PluginEvent::Error(error) => {
                    let message = format!("plugin {}: {error}", self.plugin_id);
                    self.terminate();
                    return Err(message);
                }
                PluginEvent::Exited => {
                    self.alive = false;
                    return Err(format!(
                        "plugin {} exited before {label} result",
                        self.plugin_id
                    ));
                }
            }
        }
    }

    fn shutdown(&mut self) {
        if !self.alive {
            self.terminate();
            return;
        }
        self.alive = false;
        if let Some(mut stdin) = self.stdin.take() {
            if let Ok(text) = serde_json::to_string(&HostToPlugin::Shutdown) {
                let _ = writeln!(stdin, "{text}");
                let _ = stdin.flush();
            }
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
            }
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }

    fn terminate(&mut self) {
        self.alive = false;
        self.stdin.take();
        match self.child.try_wait() {
            Ok(Some(_)) => {}
            _ => {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for PluginRuntime {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[derive(Clone)]
pub struct PluginHandle {
    inner: Rc<RefCell<PluginRuntime>>,
}

impl PluginHandle {
    pub fn manifest(&self) -> PluginManifest {
        self.inner.borrow().manifest.clone()
    }

    fn rpc<T>(
        &self,
        label: &str,
        build: impl FnOnce(u64) -> HostToPlugin,
        extract: impl Fn(&PluginToHost, u64) -> Option<PluginResult<T>>,
    ) -> Result<T, String> {
        self.inner.borrow_mut().rpc(label, build, extract)
    }

    pub fn evaluate_permission(&self, request: &PermissionRequest) -> Result<Verdict, String> {
        self.rpc(
            "evaluate_permission",
            |request_id| HostToPlugin::EvaluatePermission {
                request_id,
                request: request.clone(),
            },
            |message, request_id| match message {
                PluginToHost::EvaluatePermissionResult {
                    request_id: id,
                    result,
                } if *id == request_id => Some(result.clone()),
                _ => None,
            },
        )
    }

    pub fn request_approval(&self, request: &PermissionRequest) -> Result<ApprovalPolicy, String> {
        self.rpc(
            "request_approval",
            |request_id| HostToPlugin::RequestApproval {
                request_id,
                request: request.clone(),
            },
            |message, request_id| match message {
                PluginToHost::RequestApprovalResult {
                    request_id: id,
                    result,
                } if *id == request_id => Some(result.clone()),
                _ => None,
            },
        )
    }

    pub fn validate_approver(
        &self,
        approval: &Approval,
        approver: &SenderRef,
    ) -> Result<bool, String> {
        self.rpc(
            "validate_approver",
            |request_id| HostToPlugin::ValidateApprover {
                request_id,
                approval: approval.clone(),
                approver: approver.clone(),
            },
            |message, request_id| match message {
                PluginToHost::ValidateApproverResult {
                    request_id: id,
                    result,
                } if *id == request_id => Some(result.clone()),
                _ => None,
            },
        )
    }

    pub fn call_tool(&self, action: &Action) -> Result<Value, String> {
        self.rpc(
            "call_tool",
            |request_id| HostToPlugin::CallTool {
                request_id,
                action: action.clone(),
            },
            |message, request_id| match message {
                PluginToHost::CallToolResult {
                    request_id: id,
                    result,
                } if *id == request_id => Some(result.clone()),
                _ => None,
            },
        )
    }

    pub fn shutdown(&self) {
        self.inner.borrow_mut().shutdown();
    }
}

pub fn start_plugin(config: &PluginProcessConfig) -> Result<StartedPlugin, String> {
    let mut command = Command::new(&config.command);
    command
        .args(&config.args)
        .envs(
            config
                .env
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if let Some(cwd) = &config.cwd {
        command.current_dir(cwd);
    }
    let mut child = command.spawn().map_err(|error| {
        format!(
            "spawn plugin {} ({}): {error}",
            config.plugin_id, config.command
        )
    })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| format!("plugin {} stdin unavailable", config.plugin_id))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("plugin {} stdout unavailable", config.plugin_id))?;
    let (tx, rx) = mpsc::channel();
    let plugin_id = config.plugin_id.clone();
    let reader = std::thread::Builder::new()
        .name(format!("ccb-plugin-{plugin_id}"))
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(PluginEvent::Exited);
                        break;
                    }
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<PluginToHost>(trimmed) {
                            Ok(message) => {
                                if tx.send(PluginEvent::Message(message)).is_err() {
                                    break;
                                }
                            }
                            Err(error) => {
                                let _ = tx.send(PluginEvent::Error(format!(
                                    "invalid plugin message: {error}: {trimmed}"
                                )));
                            }
                        }
                    }
                    Err(error) => {
                        let _ = tx.send(PluginEvent::Error(format!("read plugin stdout: {error}")));
                        break;
                    }
                }
            }
        })
        .map_err(|error| format!("spawn plugin {plugin_id} reader: {error}"))?;

    let placeholder = PluginManifest {
        id: ccb_proto::ids::PluginId::new(String::new()),
        name: String::new(),
        version: String::new(),
        capabilities: Default::default(),
        transport: Default::default(),
        tools: Vec::new(),
        config_schema: None,
    };
    let mut runtime = PluginRuntime {
        plugin_id: plugin_id.clone(),
        manifest: placeholder,
        child,
        stdin: Some(stdin),
        events: rx,
        reader: Some(reader),
        next_request_id: 0,
        request_timeout: config.request_timeout,
        alive: true,
    };

    let deadline = Instant::now() + config.startup_timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            runtime.terminate();
            return Err(format!(
                "plugin {plugin_id} did not send manifest within {:?}",
                config.startup_timeout
            ));
        }
        match runtime.events.recv_timeout(remaining) {
            Ok(PluginEvent::Message(PluginToHost::Manifest { version, manifest })) => {
                if version != PLUGIN_WIRE_VERSION {
                    runtime.terminate();
                    return Err(format!(
                        "plugin {plugin_id} uses protocol version {version}, expected {PLUGIN_WIRE_VERSION}"
                    ));
                }
                if manifest.id.as_str() != plugin_id {
                    runtime.terminate();
                    return Err(format!(
                        "plugin manifest id {} does not match configured plugin_id {plugin_id}",
                        manifest.id
                    ));
                }
                if let Err(error) = manifest.validate() {
                    runtime.terminate();
                    return Err(format!("plugin {plugin_id} manifest invalid: {error}"));
                }
                runtime.manifest = manifest.clone();
                return Ok(StartedPlugin {
                    manifest,
                    handle: PluginHandle {
                        inner: Rc::new(RefCell::new(runtime)),
                    },
                });
            }
            Ok(PluginEvent::Message(_)) => {
                runtime.terminate();
                return Err(format!("plugin {plugin_id} sent a message before manifest"));
            }
            Ok(PluginEvent::Error(error)) => {
                runtime.terminate();
                return Err(format!("plugin {plugin_id}: {error}"));
            }
            Ok(PluginEvent::Exited) | Err(RecvTimeoutError::Disconnected) => {
                runtime.terminate();
                return Err(format!("plugin {plugin_id} exited before manifest"));
            }
            Err(RecvTimeoutError::Timeout) => {
                runtime.terminate();
                return Err(format!(
                    "plugin {plugin_id} did not send manifest within {:?}",
                    config.startup_timeout
                ));
            }
        }
    }
}

#[derive(Clone)]
pub struct RemotePermissionPlugin {
    handle: PluginHandle,
}

impl RemotePermissionPlugin {
    pub fn new(handle: PluginHandle) -> Self {
        Self { handle }
    }
}

impl PermissionPlugin for RemotePermissionPlugin {
    fn evaluate(&self, request: &PermissionRequest) -> Result<Verdict, String> {
        self.handle.evaluate_permission(request)
    }

    fn request_approval(&self, request: &PermissionRequest) -> Result<ApprovalPolicy, String> {
        self.handle.request_approval(request)
    }

    fn validate_approver(&self, approval: &Approval, approver: &SenderRef) -> Result<bool, String> {
        self.handle.validate_approver(approval, approver)
    }
}

pub struct PluginToolExecutor {
    handle: PluginHandle,
}

impl PluginToolExecutor {
    pub fn new(handle: PluginHandle) -> Self {
        Self { handle }
    }
}

impl ToolExecutor for PluginToolExecutor {
    fn execute(&self, action: &Action) -> Result<Value, CoreError> {
        self.handle.call_tool(action).map_err(|error| {
            CoreError::new(
                ErrorCode::Internal,
                format!("plugin tool {} failed: {error}", action.action_type),
            )
        })
    }
}
