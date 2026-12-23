//! 外部适配器进程宿主：拉起子进程、完成注册握手、转发投递与入站结果。

use crate::AdapterProcessConfig;
use ccb_proto::adapter_wire::{
    ADAPTER_WIRE_VERSION, AdapterReloadOutcome, AdapterToHost, HostToAdapter, SenderBinding,
    WireResult,
};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::AdapterId;
use ccb_proto::port::{DeliverOutcome, DeliverRequest, IngestOutcome, PortError};
use ccb_proto::profile::{AvatarData, RoomProfile};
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
    pub senders: Vec<SenderBinding>,
    pub room_profiles: Vec<RoomProfile>,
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
    features: BTreeSet<String>,
}

impl ExternalAdapter {
    pub fn start(
        config: &AdapterProcessConfig,
        host_env: &[(String, String)],
        startup_timeout: Duration,
        deliver_timeout: Duration,
    ) -> Result<StartedExternalAdapter, String> {
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .envs(&config.env)
            .envs(
                host_env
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
            features: BTreeSet::new(),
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
                    senders,
                    room_profiles,
                    features,
                })) => {
                    if let Err(error) = validate_registration(
                        &config.adapter_id,
                        version,
                        &adapter_id,
                        &rooms,
                        &senders,
                        &room_profiles,
                    ) {
                        adapter.terminate();
                        return Err(error);
                    }
                    adapter.features = features.into_iter().collect();
                    return Ok(StartedExternalAdapter {
                        adapter,
                        rooms,
                        senders,
                        room_profiles,
                    });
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

    pub fn is_running(&self) -> bool {
        self.alive
    }

    /// Start a delivery without waiting for its result. The response arrives as
    /// `AdapterToHost::DeliverResult` during a later `poll()`.
    pub fn supports(&self, feature: &str) -> bool {
        self.features.contains(feature)
    }

    pub fn start_ephemeral_reply(&mut self, request: DeliverRequest) -> Result<u64, PortError> {
        if !self.alive {
            return Err(self.not_running_error());
        }
        self.next_request_id += 1;
        let request_id = self.next_request_id;
        let message = HostToAdapter::EphemeralReply {
            request_id,
            request,
        };
        if let Err(error) = self.write_message(&message) {
            self.alive = false;
            return Err(PortError {
                code: ErrorCode::Internal,
                message: format!(
                    "adapter {} ephemeral reply write failed: {}",
                    self.adapter_id, error.message
                ),
                retryable: true,
            });
        }
        Ok(request_id)
    }

    pub fn start_recall(
        &mut self,
        room_id: ccb_proto::ids::RoomId,
        native_message_id: String,
    ) -> Result<u64, PortError> {
        if !self.alive {
            return Err(self.not_running_error());
        }
        self.next_request_id += 1;
        let request_id = self.next_request_id;
        let message = HostToAdapter::RecallMessage {
            request_id,
            room_id,
            native_message_id,
        };
        if let Err(error) = self.write_message(&message) {
            self.alive = false;
            return Err(PortError {
                code: ErrorCode::Internal,
                message: format!(
                    "adapter {} recall write failed: {}",
                    self.adapter_id, error.message
                ),
                retryable: true,
            });
        }
        Ok(request_id)
    }

    pub fn start_deliver(&mut self, request: DeliverRequest) -> Result<u64, PortError> {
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
            return Err(PortError {
                code: ErrorCode::Internal,
                message: format!(
                    "adapter {} deliver write failed: {}",
                    self.adapter_id, error.message
                ),
                retryable: true,
            });
        }
        Ok(request_id)
    }

    pub fn deliver(
        &mut self,
        request: DeliverRequest,
        fetch_avatar: &mut dyn FnMut(&str) -> WireResult<AvatarData>,
    ) -> Result<DeliverOutcome, PortError> {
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
            return Ok(DeliverOutcome::Unknown {
                error: Some(format!(
                    "adapter {} deliver write failed: {}",
                    self.adapter_id, error.message
                )),
            });
        }
        let deadline = Instant::now() + self.deliver_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(DeliverOutcome::Unknown {
                    error: Some(format!("adapter {} deliver timed out", self.adapter_id)),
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
                Ok(AdapterEvent::Message(AdapterToHost::FetchAvatar {
                    request_id: fetch_id,
                    hash,
                })) => {
                    let result = fetch_avatar(&hash);
                    let response = HostToAdapter::AvatarBlob {
                        request_id: fetch_id,
                        result,
                    };
                    if let Err(error) = self.write_message(&response) {
                        self.alive = false;
                        return Ok(DeliverOutcome::Unknown {
                            error: Some(format!(
                                "adapter {} avatar response write failed: {}",
                                self.adapter_id, error.message
                            )),
                        });
                    }
                }
                Ok(AdapterEvent::Exited) => {
                    self.alive = false;
                    return Ok(DeliverOutcome::Unknown {
                        error: Some(format!(
                            "adapter {} exited before delivery result",
                            self.adapter_id
                        )),
                    });
                }
                Ok(event) => self.queued.push_back(event),
                Err(RecvTimeoutError::Timeout) => {
                    return Ok(DeliverOutcome::Unknown {
                        error: Some(format!("adapter {} deliver timed out", self.adapter_id)),
                    });
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.alive = false;
                    return Ok(DeliverOutcome::Unknown {
                        error: Some(format!(
                            "adapter {} disconnected before delivery result",
                            self.adapter_id
                        )),
                    });
                }
            }
        }
    }

    pub fn reload_config(&mut self, timeout: Duration) -> Result<AdapterReloadOutcome, PortError> {
        if !self.alive {
            return Err(self.not_running_error());
        }
        self.next_request_id += 1;
        let request_id = self.next_request_id;
        let message = HostToAdapter::ReloadConfig { request_id };
        if let Err(error) = self.write_message(&message) {
            self.alive = false;
            return Err(error);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(PortError {
                    code: ErrorCode::Internal,
                    message: format!("adapter {} config reload timed out", self.adapter_id),
                    retryable: true,
                });
            }
            let received = self.events.recv_timeout(remaining);
            match received {
                Ok(AdapterEvent::Message(AdapterToHost::Reloaded {
                    request_id: response_id,
                    result,
                })) if response_id == request_id => {
                    return match result {
                        WireResult::Ok { value } => Ok(value),
                        WireResult::Err { error } => Err(error),
                    };
                }
                Ok(AdapterEvent::Message(AdapterToHost::Reloaded { .. })) => {
                    eprintln!(
                        "ccb-gateway: adapter {} sent an unexpected reload result",
                        self.adapter_id
                    );
                }
                Ok(AdapterEvent::Exited) => {
                    self.alive = false;
                    return Err(PortError {
                        code: ErrorCode::Internal,
                        message: format!(
                            "adapter {} exited before config reload result",
                            self.adapter_id
                        ),
                        retryable: true,
                    });
                }
                Ok(event) => self.queued.push_back(event),
                Err(RecvTimeoutError::Timeout) => {
                    return Err(PortError {
                        code: ErrorCode::Internal,
                        message: format!("adapter {} config reload timed out", self.adapter_id),
                        retryable: true,
                    });
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.alive = false;
                    return Err(PortError {
                        code: ErrorCode::Internal,
                        message: format!(
                            "adapter {} disconnected before config reload result",
                            self.adapter_id
                        ),
                        retryable: true,
                    });
                }
            }
        }
    }

    pub fn send_avatar_blob(
        &mut self,
        request_id: u64,
        result: WireResult<AvatarData>,
    ) -> Result<(), PortError> {
        let message = HostToAdapter::AvatarBlob { request_id, result };
        let outcome = self.write_message(&message);
        if outcome.is_err() {
            self.alive = false;
        }
        outcome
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

pub(crate) fn validate_registration(
    expected_id: &str,
    version: u32,
    adapter_id: &AdapterId,
    rooms: &[Room],
    senders: &[SenderBinding],
    room_profiles: &[RoomProfile],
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
    let mut profile_rooms = BTreeSet::new();
    for profile in room_profiles {
        if !room_ids.contains(profile.room_id.as_str()) {
            return Err(format!(
                "adapter {adapter_id} sent profile for unregistered room {}",
                profile.room_id
            ));
        }
        if !profile_rooms.insert(profile.room_id.as_str().to_string()) {
            return Err(format!(
                "adapter {adapter_id} sent duplicate profile for room {}",
                profile.room_id
            ));
        }
    }
    let mut sender_rooms = BTreeSet::new();
    for binding in senders {
        if binding.sender_id.as_str().trim().is_empty() {
            return Err(format!(
                "adapter {adapter_id} registered an empty sender for room {}",
                binding.room_id
            ));
        }
        if !room_ids.contains(binding.room_id.as_str()) {
            return Err(format!(
                "adapter {adapter_id} bound sender {} to unregistered room {}",
                binding.sender_id, binding.room_id
            ));
        }
        if !sender_rooms.insert(binding.room_id.as_str().to_string()) {
            return Err(format!(
                "adapter {adapter_id} registered duplicate sender for room {}",
                binding.room_id
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ccb_proto::ids::{RoomId, SenderId};
    use ccb_proto::profile::RoomProfile;

    fn room(adapter: &str, room: &str) -> Room {
        Room::new(RoomId::new(room), AdapterId::new(adapter))
    }

    fn binding(room: &str, sender: &str) -> SenderBinding {
        SenderBinding {
            room_id: RoomId::new(room),
            sender_id: SenderId::new(sender),
            profile: None,
        }
    }

    #[test]
    fn registration_validates_sender_bindings() {
        let adapter = AdapterId::new("agent");
        let rooms = vec![room("agent", "agent:room/1")];
        validate_registration(
            "agent",
            ADAPTER_WIRE_VERSION,
            &adapter,
            &rooms,
            &[binding("agent:room/1", "sender")],
            &[],
        )
        .unwrap();
        let error = validate_registration(
            "agent",
            ADAPTER_WIRE_VERSION,
            &adapter,
            &rooms,
            &[binding("agent:room/missing", "sender")],
            &[],
        )
        .unwrap_err();
        assert!(error.contains("unregistered room"), "{error}");
        let error = validate_registration(
            "agent",
            ADAPTER_WIRE_VERSION,
            &adapter,
            &rooms,
            &[binding("agent:room/1", "  ")],
            &[],
        )
        .unwrap_err();
        assert!(error.contains("empty sender"), "{error}");
        let error = validate_registration(
            "agent",
            ADAPTER_WIRE_VERSION,
            &adapter,
            &rooms,
            &[
                binding("agent:room/1", "one"),
                binding("agent:room/1", "two"),
            ],
            &[],
        )
        .unwrap_err();
        assert!(error.contains("duplicate sender"), "{error}");
    }

    #[test]
    fn registration_validates_room_profiles() {
        let adapter = AdapterId::new("agent");
        let rooms = vec![room("agent", "agent:room/1")];
        let profile = |room_id: &str| RoomProfile {
            room_id: RoomId::new(room_id),
            name: Some("Room".into()),
            avatar: None,
        };
        validate_registration(
            "agent",
            ADAPTER_WIRE_VERSION,
            &adapter,
            &rooms,
            &[],
            &[profile("agent:room/1")],
        )
        .unwrap();
        let error = validate_registration(
            "agent",
            ADAPTER_WIRE_VERSION,
            &adapter,
            &rooms,
            &[],
            &[profile("agent:room/missing")],
        )
        .unwrap_err();
        assert!(error.contains("unregistered room"), "{error}");
        let error = validate_registration(
            "agent",
            ADAPTER_WIRE_VERSION,
            &adapter,
            &rooms,
            &[],
            &[profile("agent:room/1"), profile("agent:room/1")],
        )
        .unwrap_err();
        assert!(error.contains("duplicate profile"), "{error}");
    }
}
