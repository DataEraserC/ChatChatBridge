//! 外部适配器进程宿主：拉起子进程、完成注册握手、转发投递与入站结果。

use crate::AdapterProcessConfig;
use ccb_proto::adapter_wire::{ADAPTER_WIRE_VERSION, AdapterToHost, HostToAdapter, WireResult};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::AdapterId;
use ccb_proto::port::{DeliverOutcome, DeliverRequest, IngestOutcome, PortError};
use ccb_proto::room::Room;
use std::collections::{BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub enum AdapterEvent {
    Message(AdapterToHost),
    Error(String),
    Exited,
}

pub struct StartedExternalAdapter {
    pub adapter: ExternalAdapter,
    pub rooms: Vec<Room>,
}

pub struct ExternalAdapter {
    adapter_id: String,
    child: Child,
    stdin: Option<ChildStdin>,
    events: Receiver<AdapterEvent>,
    queued: VecDeque<AdapterEvent>,
    reader: Option<JoinHandle<()>>,
    next_request_id: u64,
    deliver_timeout: Duration,
    alive: bool,
}

impl ExternalAdapter {
    pub fn start(
        config: &AdapterProcessConfig,
        startup_timeout: Duration,
        deliver_timeout: Duration,
    ) -> Result<StartedExternalAdapter, String> {
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(cwd) = &config.cwd {
            command.current_dir(cwd);
        }
        let mut child = command.spawn().map_err(|error| {
            format!(
                "spawn adapter {} ({}): {error}",
                config.adapter_id, config.command
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("adapter {} stdin unavailable", config.adapter_id))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("adapter {} stdout unavailable", config.adapter_id))?;
        let (tx, rx) = mpsc::channel();
        let reader = std::thread::Builder::new()
            .name(format!("ccb-adapter-{}", config.adapter_id))
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => {
                            let _ = tx.send(AdapterEvent::Exited);
                            break;
                        }
                        Ok(_) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            match serde_json::from_str::<AdapterToHost>(trimmed) {
                                Ok(message) => {
                                    if tx.send(AdapterEvent::Message(message)).is_err() {
                                        break;
                                    }
                                }
                                Err(error) => {
                                    let _ = tx.send(AdapterEvent::Error(format!(
                                        "invalid adapter message: {error}: {trimmed}"
                                    )));
                                }
                            }
                        }
                        Err(error) => {
                            let _ = tx
                                .send(AdapterEvent::Error(format!("read adapter stdout: {error}")));
                            break;
                        }
                    }
                }
            })
            .map_err(|error| format!("spawn adapter {} reader: {error}", config.adapter_id))?;

        let mut adapter = Self {
            adapter_id: config.adapter_id.clone(),
            child,
            stdin: Some(stdin),
            events: rx,
            queued: VecDeque::new(),
            reader: Some(reader),
            next_request_id: 0,
            deliver_timeout,
            alive: true,
        };

        let deadline = Instant::now() + startup_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let message = format!(
                    "adapter {} did not register within {startup_timeout:?}",
                    config.adapter_id
                );
                adapter.terminate();
                return Err(message);
            }
            let received = adapter.events.recv_timeout(remaining);
            match received {
                Ok(AdapterEvent::Message(AdapterToHost::Register {
                    version,
                    adapter_id,
                    rooms,
                })) => {
                    if let Err(error) =
                        validate_registration(&config.adapter_id, version, &adapter_id, &rooms)
                    {
                        adapter.terminate();
                        return Err(error);
                    }
                    return Ok(StartedExternalAdapter { adapter, rooms });
                }
                Ok(AdapterEvent::Message(AdapterToHost::Log { message })) => {
                    eprintln!("ccb-gateway: adapter {}: {message}", config.adapter_id);
                }
                Ok(AdapterEvent::Message(_)) => {
                    let message = format!(
                        "adapter {} sent a message before register",
                        config.adapter_id
                    );
                    adapter.terminate();
                    return Err(message);
                }
                Ok(AdapterEvent::Error(error)) => {
                    let message = format!("adapter {}: {error}", config.adapter_id);
                    adapter.terminate();
                    return Err(message);
                }
                Ok(AdapterEvent::Exited) | Err(RecvTimeoutError::Disconnected) => {
                    let message =
                        format!("adapter {} exited before registering", config.adapter_id);
                    adapter.terminate();
                    return Err(message);
                }
                Err(RecvTimeoutError::Timeout) => {
                    let message = format!(
                        "adapter {} did not register within {startup_timeout:?}",
                        config.adapter_id
                    );
                    adapter.terminate();
                    return Err(message);
                }
            }
        }
    }

    pub fn poll(&mut self) -> Vec<AdapterEvent> {
        let mut events: Vec<AdapterEvent> = self.queued.drain(..).collect();
        loop {
            match self.events.try_recv() {
                Ok(event) => {
                    if matches!(event, AdapterEvent::Exited) {
                        self.alive = false;
                    }
                    events.push(event);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.alive {
                        self.alive = false;
                        events.push(AdapterEvent::Exited);
                    }
                    break;
                }
            }
        }
        events
    }

    pub fn deliver(&mut self, request: DeliverRequest) -> Result<DeliverOutcome, PortError> {
        if !self.alive {
            return Err(self.not_running_error());
        }
        self.next_request_id += 1;
        let request_id = self.next_request_id;
        let message = HostToAdapter::Deliver {
            request_id,
            request,
        };
        if let Err(error) = self.write_message(&message) {
            self.alive = false;
            return Err(error);
        }
        let deadline = Instant::now() + self.deliver_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(PortError {
                    code: ErrorCode::Internal,
                    message: format!("adapter {} deliver timed out", self.adapter_id),
                    retryable: true,
                });
            }
            let received = self.events.recv_timeout(remaining);
            match received {
                Ok(AdapterEvent::Message(AdapterToHost::DeliverResult {
                    request_id: response_id,
                    result,
                })) if response_id == request_id => {
                    return match result {
                        WireResult::Ok { value } => Ok(value),
                        WireResult::Err { error } => Err(error),
                    };
                }
                Ok(AdapterEvent::Message(AdapterToHost::DeliverResult { .. })) => {
                    eprintln!(
                        "ccb-gateway: adapter {} sent an unexpected deliver result",
                        self.adapter_id
                    );
                }
                Ok(AdapterEvent::Exited) => {
                    self.alive = false;
                    return Err(PortError {
                        code: ErrorCode::Internal,
                        message: format!(
                            "adapter {} exited before delivery result",
                            self.adapter_id
                        ),
                        retryable: true,
                    });
                }
                Ok(event) => self.queued.push_back(event),
                Err(RecvTimeoutError::Timeout) => {
                    return Err(PortError {
                        code: ErrorCode::Internal,
                        message: format!("adapter {} deliver timed out", self.adapter_id),
                        retryable: true,
                    });
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.alive = false;
                    return Err(self.not_running_error());
                }
            }
        }
    }

    pub fn send_ingest_result(
        &mut self,
        request_id: u64,
        result: WireResult<IngestOutcome>,
    ) -> Result<(), PortError> {
        let message = HostToAdapter::IngestResult { request_id, result };
        let outcome = self.write_message(&message);
        if outcome.is_err() {
            self.alive = false;
        }
        outcome
    }

    fn write_message(&mut self, message: &HostToAdapter) -> Result<(), PortError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(self.not_running_error());
        };
        let text = serde_json::to_string(message).map_err(|error| PortError {
            code: ErrorCode::Internal,
            message: format!("encode message for adapter {}: {error}", self.adapter_id),
            retryable: false,
        })?;
        writeln!(stdin, "{text}")
            .and_then(|_| stdin.flush())
            .map_err(|error| PortError {
                code: ErrorCode::Internal,
                message: format!("write adapter {} stdin: {error}", self.adapter_id),
                retryable: true,
            })
    }

    fn not_running_error(&self) -> PortError {
        PortError {
            code: ErrorCode::Internal,
            message: format!("adapter {} is not running", self.adapter_id),
            retryable: true,
        }
    }

    pub fn shutdown(&mut self) {
        if !self.alive {
            self.terminate();
            return;
        }
        self.alive = false;
        if let Some(mut stdin) = self.stdin.take() {
            let shutdown = HostToAdapter::Shutdown;
            if let Ok(text) = serde_json::to_string(&shutdown) {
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

impl Drop for ExternalAdapter {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn validate_registration(
    expected_id: &str,
    version: u32,
    adapter_id: &AdapterId,
    rooms: &[Room],
) -> Result<(), String> {
    if version != ADAPTER_WIRE_VERSION {
        return Err(format!(
            "adapter {expected_id} uses protocol version {version}, expected {ADAPTER_WIRE_VERSION}"
        ));
    }
    if adapter_id.as_str() != expected_id {
        return Err(format!(
            "adapter process registered as {adapter_id}, expected {expected_id}"
        ));
    }
    let mut room_ids = BTreeSet::new();
    for room in rooms {
        if room.adapter_id != *adapter_id {
            return Err(format!(
                "adapter {adapter_id} registered room {} claiming adapter {}",
                room.id, room.adapter_id
            ));
        }
        if !room_ids.insert(room.id.as_str().to_string()) {
            return Err(format!(
                "adapter {adapter_id} registered duplicate room {}",
                room.id
            ));
        }
    }
    Ok(())
}
