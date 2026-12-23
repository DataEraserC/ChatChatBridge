use ccb_adapter_agent_acp::{
    AcpAgentAdapter, AcpConnection, AgentAdapterConfig, AgentSessionRecord, AgentSessionStatus,
    AgentSessionStore, ControlRequest, McpServerSpec, MemoryAgentSessionStore, PermissionPolicy,
    SessionConfigOptionKind, SessionConfigValue, SharedAgentSessionStore, WakeCondition,
};
use ccb_proto::ids::{MessageId, RoomId};
use ccb_proto::port::{DeliverOutcome, DeliverRequest, ReplyTarget};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

struct FakeEndpoint {
    address: String,
    calls: mpsc::Receiver<Value>,
    stop: Arc<AtomicBool>,
    join: JoinHandle<()>,
}

impl FakeEndpoint {
    fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        self.join.join().unwrap();
    }
}

fn fake_endpoint() -> FakeEndpoint {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let (tx, rx) = mpsc::channel();
    let join = std::thread::spawn(move || {
        while !stop_thread.load(Ordering::SeqCst) {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => break,
            };
            let request = {
                let mut line = String::new();
                let mut reader = BufReader::new(&mut stream);
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    continue;
                }
                serde_json::from_str::<Value>(line.trim()).unwrap_or(Value::Null)
            };
            let id = request.get("id").cloned().unwrap_or(json!(1));
            let response = match request.get("method").and_then(Value::as_str) {
                Some("tools/list") => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": [{
                        "name": "ccb:send",
                        "description": "send message",
                        "inputSchema": {"type": "object"}
                    }]
                }),
                Some("tools/call") => {
                    let params = request.get("params").cloned().unwrap_or(Value::Null);
                    let _ = tx.send(params);
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"ok": true, "value": {"message_id": "m-out"}}
                    })
                }
                other => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": "unknown_method", "message": format!("{other:?}")}
                }),
            };
            let _ = stream.write_all(format!("{response}\n").as_bytes());
            let _ = stream.flush();
        }
    });
    FakeEndpoint {
        address,
        calls: rx,
        stop,
        join,
    }
}

fn memory_session_store() -> SharedAgentSessionStore {
    Arc::new(MemoryAgentSessionStore::new())
}

fn session_store_with(
    session_mode: Option<&str>,
    config_options: BTreeMap<String, SessionConfigValue>,
) -> SharedAgentSessionStore {
    let store = MemoryAgentSessionStore::new();
    store
        .save(
            "agent:doubao/room-1",
            &AgentSessionRecord {
                session_id: None,
                status: AgentSessionStatus::Active,
                session_mode: session_mode.map(str::to_string),
                config_options,
            },
        )
        .unwrap();
    Arc::new(store)
}

fn session_store_with_id(session_id: &str) -> SharedAgentSessionStore {
    let store = MemoryAgentSessionStore::new();
    store
        .save(
            "agent:doubao/room-1",
            &AgentSessionRecord {
                session_id: Some(session_id.to_string()),
                status: AgentSessionStatus::Active,
                session_mode: None,
                config_options: BTreeMap::new(),
            },
        )
        .unwrap();
    Arc::new(store)
}

#[test]
fn agent_adapter_pushes_delivery_and_agent_calls_mcp_tool() {
    let endpoint = fake_endpoint();
    let mcp_binary = env!("CARGO_BIN_EXE_ccb-mcp-stdio");
    let mut config = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![env!("CARGO_BIN_EXE_ccb-fake-acp").to_string()],
    );
    config.initialize_timeout = Duration::from_secs(5);
    config.session_timeout = Duration::from_secs(5);
    config.prompt_timeout = Duration::from_secs(10);
    config.mcp_server = Some(McpServerSpec {
        name: "ccb".into(),
        command: mcp_binary.into(),
        args: Vec::new(),
        env: vec![
            ("CCB_MCP_ENDPOINT".into(), endpoint.address.clone()),
            ("CCB_AGENT_ROOM_ID".into(), "agent:doubao/room-1".into()),
            ("CCB_AGENT_SENDER_ID".into(), "doubao".into()),
        ],
    });

    let adapter = AcpAgentAdapter::start(config, memory_session_store());
    let outcome = adapter.push(DeliverRequest {
        message_id: MessageId::new("m1"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("hello agent"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            parts: ccb_proto::message::whole_parts(vec!["m1".into()])
        }
    );

    let params = endpoint
        .calls
        .recv_timeout(Duration::from_secs(10))
        .expect("fake agent should call ccb:send through MCP");
    assert_eq!(params["room_id"], "agent:doubao/room-1");
    assert_eq!(params["sender_id"], "doubao");
    assert_eq!(params["name"], "ccb:send");
    assert!(params["args"].get("target_kind").is_none());
    assert!(params["args"].get("target_id").is_none());
    assert_eq!(params["args"]["content"]["text"], "hello agent");

    adapter.shutdown();
    endpoint.stop();
}

#[test]
fn wake_condition_skips_without_creating_session() {
    let endpoint = fake_endpoint();
    let mcp_binary = env!("CARGO_BIN_EXE_ccb-mcp-stdio");
    let mut config = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![env!("CARGO_BIN_EXE_ccb-fake-acp").to_string()],
    );
    config.initialize_timeout = Duration::from_secs(5);
    config.session_timeout = Duration::from_secs(5);
    config.prompt_timeout = Duration::from_secs(10);
    config.wake_condition = Some(WakeCondition {
        contains_any: vec!["doubao".into(), "豆包".into()],
        wake_on_reply: true,
    });
    config.mcp_server = Some(McpServerSpec {
        name: "ccb".into(),
        command: mcp_binary.into(),
        args: Vec::new(),
        env: vec![
            ("CCB_MCP_ENDPOINT".into(), endpoint.address.clone()),
            ("CCB_AGENT_ROOM_ID".into(), "agent:doubao/room-1".into()),
            ("CCB_AGENT_SENDER_ID".into(), "doubao".into()),
        ],
    });
    let store = Arc::new(MemoryAgentSessionStore::new());
    let adapter = AcpAgentAdapter::start(config, store.clone());
    let skipped = adapter.push(DeliverRequest {
        message_id: MessageId::new("m-skip"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("普通消息"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    match skipped {
        DeliverOutcome::Skipped { reason } => assert!(reason.contains("wake condition")),
        other => panic!("expected skipped, got {other:?}"),
    }
    assert!(store.load("agent:doubao/room-1").unwrap().is_none());
    assert!(
        endpoint
            .calls
            .recv_timeout(Duration::from_millis(300))
            .is_err()
    );

    let sent = adapter.push(DeliverRequest {
        message_id: MessageId::new("m-wake"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("@豆包 你好"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    assert_eq!(
        sent,
        DeliverOutcome::Sent {
            parts: ccb_proto::message::whole_parts(vec!["m-wake".into()])
        }
    );
    let params = endpoint
        .calls
        .recv_timeout(Duration::from_secs(10))
        .expect("matching delivery should reach agent");
    assert_eq!(params["name"], "ccb:send");

    // 回复本 Agent 的消息时，即使正文不含唤醒关键词也应唤醒。
    let reply_sent = adapter.push(DeliverRequest {
        message_id: MessageId::new("m-reply"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("这条只是普通回复"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: vec![ReplyTarget {
            message_id: MessageId::new("m-original"),
            speaker: "doubao".into(),
            sender_name: Some("豆包".into()),
            text: Some("之前发出的消息".into()),
        }],
    });
    assert_eq!(
        reply_sent,
        DeliverOutcome::Sent {
            parts: ccb_proto::message::whole_parts(vec!["m-reply".into()])
        }
    );
    let params = endpoint
        .calls
        .recv_timeout(Duration::from_secs(10))
        .expect("reply-to-agent delivery should reach agent");
    assert_eq!(params["name"], "ccb:send");
    adapter.shutdown();
    endpoint.stop();
}

#[test]
fn wake_on_reply_false_skips_reply_without_keywords() {
    let endpoint = fake_endpoint();
    let mut config = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![env!("CARGO_BIN_EXE_ccb-fake-acp").to_string()],
    );
    config.initialize_timeout = Duration::from_secs(5);
    config.session_timeout = Duration::from_secs(5);
    config.prompt_timeout = Duration::from_secs(10);
    config.wake_condition = Some(WakeCondition {
        contains_any: vec!["doubao".into(), "豆包".into()],
        wake_on_reply: false,
    });
    config.mcp_server = Some(McpServerSpec {
        name: "ccb".into(),
        command: env!("CARGO_BIN_EXE_ccb-mcp-stdio").into(),
        args: Vec::new(),
        env: vec![
            ("CCB_MCP_ENDPOINT".into(), endpoint.address.clone()),
            ("CCB_AGENT_ROOM_ID".into(), "agent:doubao/room-1".into()),
            ("CCB_AGENT_SENDER_ID".into(), "doubao".into()),
        ],
    });
    let store = Arc::new(MemoryAgentSessionStore::new());
    let adapter = AcpAgentAdapter::start(config, store.clone());
    let skipped = adapter.push(DeliverRequest {
        message_id: MessageId::new("m-reply-disabled"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("这条只是普通回复"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: vec![ReplyTarget {
            message_id: MessageId::new("m-original"),
            speaker: "doubao".into(),
            sender_name: Some("豆包".into()),
            text: Some("之前发出的消息".into()),
        }],
    });
    match skipped {
        DeliverOutcome::Skipped { reason } => {
            assert!(reason.contains("reply wake: false"), "{reason}");
        }
        other => panic!("expected skipped, got {other:?}"),
    }
    assert!(store.load("agent:doubao/room-1").unwrap().is_none());
    assert!(
        endpoint
            .calls
            .recv_timeout(Duration::from_millis(300))
            .is_err()
    );
    adapter.shutdown();
    endpoint.stop();
}

#[test]
fn permission_policy_is_applied_to_agent_requests() {
    let argv = vec![env!("CARGO_BIN_EXE_ccb-fake-acp").to_string()];
    for (policy, expected) in [
        (PermissionPolicy::Allow, "chosen:allow-once"),
        (PermissionPolicy::Reject, "chosen:reject-once"),
    ] {
        let mut connection =
            AcpConnection::spawn(&argv, None, &[], policy).expect("spawn fake acp");
        connection
            .initialize(Duration::from_secs(5))
            .expect("initialize");
        let session_id = connection
            .session_new("/tmp", &[], Duration::from_secs(5))
            .expect("session/new")
            .session_id;
        let stop_reason = connection
            .prompt(&session_id, "PERMISSION: check", Duration::from_secs(5))
            .expect("session/prompt");
        assert_eq!(stop_reason, expected);
        connection.stop();
    }
}

#[test]
fn unsupported_protocol_version_is_rejected() {
    // 用 shell 代替 agent：回一个不支持的版本就被拒，证明版本协商不是走过场。
    let argv = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "read line; printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":99}}'".to_string(),
    ];
    let mut connection = AcpConnection::spawn(&argv, None, &[], PermissionPolicy::Allow).unwrap();
    match connection.initialize(Duration::from_secs(5)) {
        Err(ccb_adapter_agent_acp::AcpError::UnsupportedVersion(version)) => {
            assert_eq!(version, "99")
        }
        other => panic!("expected UnsupportedVersion, got {other:?}"),
    }
}

#[test]
fn session_modes_are_reported_and_can_be_set() {
    let argv = vec![env!("CARGO_BIN_EXE_ccb-fake-acp").to_string()];
    let mut connection =
        AcpConnection::spawn(&argv, None, &[], PermissionPolicy::Allow).expect("spawn fake acp");
    connection
        .initialize(Duration::from_secs(5))
        .expect("initialize");
    let session = connection
        .session_new("/tmp", &[], Duration::from_secs(5))
        .expect("session/new");
    let modes = session.modes.expect("fake acp should advertise modes");
    assert_eq!(modes.current_mode_id.as_deref(), Some("default"));
    assert_eq!(modes.available_modes, vec!["default", "plan"]);

    connection
        .set_mode(&session.session_id, "plan", Duration::from_secs(5))
        .expect("set plan mode");
    let stop_reason = connection
        .prompt(&session.session_id, "MODE:", Duration::from_secs(5))
        .expect("prompt");
    assert_eq!(stop_reason, "mode:plan");

    match connection.set_mode(&session.session_id, "unknown", Duration::from_secs(5)) {
        Err(ccb_adapter_agent_acp::AcpError::Rpc { code, .. }) => assert_eq!(code, -32602),
        other => panic!("expected Rpc error for unknown mode, got {other:?}"),
    }
    connection.stop();
}

#[test]
fn session_config_options_are_reported_and_can_be_set() {
    let argv = vec![env!("CARGO_BIN_EXE_ccb-fake-acp").to_string()];
    let mut connection =
        AcpConnection::spawn(&argv, None, &[], PermissionPolicy::Allow).expect("spawn fake acp");
    connection
        .initialize(Duration::from_secs(5))
        .expect("initialize");
    let session = connection
        .session_new("/tmp", &[], Duration::from_secs(5))
        .expect("session/new");
    let options = &session.config_options;
    assert_eq!(options.len(), 3);
    let model = options.iter().find(|option| option.id == "model").unwrap();
    assert_eq!(model.category.as_deref(), Some("model"));
    assert_eq!(
        model.kind,
        SessionConfigOptionKind::Select {
            current: "fast".into(),
            values: vec!["fast".into(), "smart".into()],
        }
    );
    let permissions = options
        .iter()
        .find(|option| option.id == "_permissions")
        .unwrap();
    assert_eq!(
        permissions.kind,
        SessionConfigOptionKind::Select {
            current: "ask_always".into(),
            values: vec![
                "ask_always".into(),
                "ask_risky".into(),
                "always_allow".into()
            ],
        }
    );
    let trace = options.iter().find(|option| option.id == "trace").unwrap();
    assert_eq!(
        trace.kind,
        SessionConfigOptionKind::Boolean { current: false }
    );

    let updated = connection
        .set_config_option(
            &session.session_id,
            "model",
            &SessionConfigValue::Select("smart".into()),
            Duration::from_secs(5),
        )
        .expect("set model");
    let model = updated.iter().find(|option| option.id == "model").unwrap();
    assert_eq!(
        model.kind,
        SessionConfigOptionKind::Select {
            current: "smart".into(),
            values: vec!["fast".into(), "smart".into()],
        }
    );
    connection
        .set_config_option(
            &session.session_id,
            "_permissions",
            &SessionConfigValue::Select("ask_risky".into()),
            Duration::from_secs(5),
        )
        .expect("set permissions");
    connection
        .set_config_option(
            &session.session_id,
            "trace",
            &SessionConfigValue::Boolean(true),
            Duration::from_secs(5),
        )
        .expect("set trace");
    let stop_reason = connection
        .prompt(&session.session_id, "CONFIG:", Duration::from_secs(5))
        .expect("prompt");
    assert_eq!(stop_reason, "config:smart:ask_risky:true");

    match connection.set_config_option(
        &session.session_id,
        "model",
        &SessionConfigValue::Select("turbo".into()),
        Duration::from_secs(5),
    ) {
        Err(ccb_adapter_agent_acp::AcpError::Rpc { code, .. }) => assert_eq!(code, -32602),
        other => panic!("expected Rpc error for unknown value, got {other:?}"),
    }
    connection.stop();
}

fn collect_adapter_logs(
    mut config: AgentAdapterConfig,
    store: SharedAgentSessionStore,
    prompt: &str,
    until: impl Fn(&str) -> bool,
) -> Vec<String> {
    config.initialize_timeout = Duration::from_secs(5);
    config.session_timeout = Duration::from_secs(5);
    config.prompt_timeout = Duration::from_secs(10);
    let (tx, rx) = mpsc::channel();
    let log_tx = tx.clone();
    let adapter = AcpAgentAdapter::start_with_log(
        config,
        store,
        Arc::new(move |line: &str| {
            let _ = log_tx.send(line.to_string());
        }),
    );
    adapter.push(DeliverRequest {
        message_id: MessageId::new("m-config"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content(prompt),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut lines = Vec::new();
    while Instant::now() < deadline {
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(100)) {
            let done = until(&line);
            lines.push(line);
            if done {
                break;
            }
        }
    }
    adapter.shutdown();
    lines
}

fn collect_until(
    rx: &mpsc::Receiver<String>,
    timeout: Duration,
    until: impl Fn(&str) -> bool,
) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    let mut lines = Vec::new();
    while Instant::now() < deadline {
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(100)) {
            let done = until(&line);
            lines.push(line);
            if done {
                break;
            }
        }
    }
    lines
}

#[test]
fn agent_adapter_online_control_sets_mode_and_config_without_restart() {
    let fake = env!("CARGO_BIN_EXE_ccb-fake-acp").to_string();
    let store = memory_session_store();
    let mut config =
        AgentAdapterConfig::with_default_timeouts("agent:doubao/room-1", "doubao", vec![fake]);
    config.initialize_timeout = Duration::from_secs(5);
    config.session_timeout = Duration::from_secs(5);
    config.prompt_timeout = Duration::from_secs(10);
    let (tx, rx) = mpsc::channel();
    let log_tx = tx.clone();
    let adapter = AcpAgentAdapter::start_with_log(
        config,
        store.clone(),
        Arc::new(move |line: &str| {
            let _ = log_tx.send(line.to_string());
        }),
    );
    adapter.push(DeliverRequest {
        message_id: MessageId::new("m-init"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("CONFIG:"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    let lines = collect_until(&rx, Duration::from_secs(10), |line| {
        line.contains("stopReason config:fast:ask_always:false")
    });
    assert!(
        lines
            .iter()
            .any(|line| line.contains("stopReason config:fast:ask_always:false")),
        "initial config prompt should complete: {lines:?}"
    );

    let state = adapter.control(ControlRequest::Get).unwrap();
    assert!(state.connected, "{state:?}");
    assert_eq!(state.session_id.as_deref(), Some("fake-session-1"));
    assert_eq!(state.session_mode, None);
    assert_eq!(
        state.modes.as_ref().unwrap().current_mode_id.as_deref(),
        Some("default")
    );

    let state = adapter
        .control(ControlRequest::SetConfig {
            id: "model".into(),
            value: SessionConfigValue::Select("smart".into()),
        })
        .unwrap();
    assert_eq!(
        state.config_options.get("model"),
        Some(&SessionConfigValue::Select("smart".into()))
    );
    let model = state
        .current_config_options
        .iter()
        .find(|option| option.id == "model")
        .unwrap();
    assert_eq!(
        model.current_value,
        SessionConfigValue::Select("smart".into())
    );

    adapter
        .control(ControlRequest::SetConfig {
            id: "trace".into(),
            value: SessionConfigValue::Boolean(true),
        })
        .unwrap();
    let state = adapter
        .control(ControlRequest::SetMode {
            mode: "plan".into(),
        })
        .unwrap();
    assert_eq!(state.session_mode.as_deref(), Some("plan"));
    assert_eq!(
        state.modes.as_ref().unwrap().current_mode_id.as_deref(),
        Some("plan")
    );
    let record = store.load("agent:doubao/room-1").unwrap().unwrap();
    assert_eq!(record.session_id.as_deref(), Some("fake-session-1"));
    assert_eq!(record.session_mode.as_deref(), Some("plan"));
    assert_eq!(
        record.config_options.get("model"),
        Some(&SessionConfigValue::Select("smart".into()))
    );
    assert_eq!(
        record.config_options.get("trace"),
        Some(&SessionConfigValue::Boolean(true))
    );

    let mode_err = adapter
        .control(ControlRequest::SetMode {
            mode: "missing".into(),
        })
        .unwrap_err();
    assert!(mode_err.contains("not advertised"), "{mode_err}");
    let config_err = adapter
        .control(ControlRequest::SetConfig {
            id: "model".into(),
            value: SessionConfigValue::Select("turbo".into()),
        })
        .unwrap_err();
    assert!(config_err.contains("not offered"), "{config_err}");
    let record = store.load("agent:doubao/room-1").unwrap().unwrap();
    assert_eq!(record.session_mode.as_deref(), Some("plan"));
    assert_eq!(
        record.config_options.get("model"),
        Some(&SessionConfigValue::Select("smart".into()))
    );

    adapter.push(DeliverRequest {
        message_id: MessageId::new("m-mode"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("MODE:"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    let lines = collect_until(&rx, Duration::from_secs(10), |line| {
        line.contains("stopReason mode:plan")
    });
    assert!(
        lines
            .iter()
            .any(|line| line.contains("stopReason mode:plan")),
        "online mode change should reach the live session: {lines:?}"
    );
    adapter.push(DeliverRequest {
        message_id: MessageId::new("m-config"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("CONFIG:"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    let lines = collect_until(&rx, Duration::from_secs(10), |line| {
        line.contains("stopReason config:smart:ask_always:true")
    });
    assert!(
        lines
            .iter()
            .any(|line| line.contains("stopReason config:smart:ask_always:true")),
        "online config changes should reach the live session: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .all(|line| !line.contains("acp session created")),
        "online control must not recreate the session: {lines:?}"
    );
    adapter.shutdown();
}

#[test]
fn agent_adapter_online_control_handles_mode_config_option_and_rejects_conflict() {
    let fake = env!("CARGO_BIN_EXE_ccb-fake-acp").to_string();
    let store = memory_session_store();
    let mut config = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![fake, "--config-mode-only".into()],
    );
    config.initialize_timeout = Duration::from_secs(5);
    config.session_timeout = Duration::from_secs(5);
    config.prompt_timeout = Duration::from_secs(10);
    let (tx, rx) = mpsc::channel();
    let log_tx = tx.clone();
    let adapter = AcpAgentAdapter::start_with_log(
        config,
        store.clone(),
        Arc::new(move |line: &str| {
            let _ = log_tx.send(line.to_string());
        }),
    );
    adapter.push(DeliverRequest {
        message_id: MessageId::new("m-init"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("MODE:"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    let lines = collect_until(&rx, Duration::from_secs(10), |line| {
        line.contains("stopReason mode:default")
    });
    assert!(
        lines
            .iter()
            .any(|line| line.contains("stopReason mode:default")),
        "{lines:?}"
    );
    let state = adapter
        .control(ControlRequest::SetMode {
            mode: "plan".into(),
        })
        .unwrap();
    assert!(state.modes.is_none());
    assert_eq!(state.session_mode.as_deref(), Some("plan"));
    let mode_option = state
        .current_config_options
        .iter()
        .find(|option| option.id == "mode")
        .unwrap();
    assert_eq!(
        mode_option.current_value,
        SessionConfigValue::Select("plan".into())
    );
    let err = adapter
        .control(ControlRequest::SetConfig {
            id: "mode".into(),
            value: SessionConfigValue::Select("default".into()),
        })
        .unwrap_err();
    assert!(err.contains("conflicts with session_mode"), "{err}");
    adapter
        .control(ControlRequest::SetConfig {
            id: "model".into(),
            value: SessionConfigValue::Select("smart".into()),
        })
        .unwrap();
    adapter.push(DeliverRequest {
        message_id: MessageId::new("m-check"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("MODE:"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    let lines = collect_until(&rx, Duration::from_secs(10), |line| {
        line.contains("stopReason mode:plan")
    });
    assert!(
        lines
            .iter()
            .any(|line| line.contains("stopReason mode:plan")),
        "{lines:?}"
    );
    adapter.push(DeliverRequest {
        message_id: MessageId::new("m-check-config"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("CONFIG:"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    let lines = collect_until(&rx, Duration::from_secs(10), |line| {
        line.contains("stopReason config:smart:ask_always:false")
    });
    assert!(
        lines
            .iter()
            .any(|line| line.contains("stopReason config:smart:ask_always:false")),
        "{lines:?}"
    );
    adapter.shutdown();
}

#[test]
fn agent_adapter_tracks_agent_updates_and_reapplies_desired_config() {
    let fake = env!("CARGO_BIN_EXE_ccb-fake-acp").to_string();
    let store = session_store_with(
        Some("plan"),
        BTreeMap::from([
            (
                "model".to_string(),
                SessionConfigValue::Select("smart".into()),
            ),
            ("trace".to_string(), SessionConfigValue::Boolean(true)),
        ]),
    );
    let mut config =
        AgentAdapterConfig::with_default_timeouts("agent:doubao/room-1", "doubao", vec![fake]);
    config.initialize_timeout = Duration::from_secs(5);
    config.session_timeout = Duration::from_secs(5);
    config.prompt_timeout = Duration::from_secs(10);
    let (tx, rx) = mpsc::channel();
    let log_tx = tx.clone();
    let adapter = AcpAgentAdapter::start_with_log(
        config,
        store.clone(),
        Arc::new(move |line: &str| {
            let _ = log_tx.send(line.to_string());
        }),
    );
    adapter.push(DeliverRequest {
        message_id: MessageId::new("m-auto-mode"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("AUTO_MODE:default"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    let lines = collect_until(&rx, Duration::from_secs(10), |line| {
        line.contains("stopReason auto-mode:default")
    });
    assert!(
        lines
            .iter()
            .any(|line| line.contains("acp session current_mode_update default")),
        "agent mode update should be observed: {lines:?}"
    );
    let mode_sets = lines
        .iter()
        .filter(|line| line.contains("acp session mode set to plan"))
        .count();
    assert!(
        mode_sets >= 2,
        "desired mode should be applied at startup and after drift: {lines:?}"
    );
    let mut all_lines = lines;
    let state = adapter.control(ControlRequest::Get).unwrap();
    assert_eq!(
        state.modes.as_ref().unwrap().current_mode_id.as_deref(),
        Some("plan")
    );

    adapter.push(DeliverRequest {
        message_id: MessageId::new("m-auto-config"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("AUTO_CONFIG:model:fast"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    let lines = collect_until(&rx, Duration::from_secs(10), |line| {
        line.contains("stopReason auto-config:model")
    });
    assert!(
        lines
            .iter()
            .any(|line| line.contains("acp session config_option_update")),
        "agent config update should be observed: {lines:?}"
    );
    all_lines.extend(lines);
    let config_reapplies = all_lines
        .iter()
        .filter(|line| line.contains("acp session config model=smart"))
        .count();
    assert!(
        config_reapplies >= 2,
        "desired config should be applied at startup and after drift: {all_lines:?}"
    );
    let state = adapter.control(ControlRequest::Get).unwrap();
    let model = state
        .current_config_options
        .iter()
        .find(|option| option.id == "model")
        .unwrap();
    assert_eq!(
        model.current_value,
        SessionConfigValue::Select("smart".into())
    );

    adapter.push(DeliverRequest {
        message_id: MessageId::new("m-check-mode"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("MODE:"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    let lines = collect_until(&rx, Duration::from_secs(10), |line| {
        line.contains("stopReason mode:plan")
    });
    assert!(
        lines
            .iter()
            .any(|line| line.contains("stopReason mode:plan")),
        "{lines:?}"
    );
    adapter.push(DeliverRequest {
        message_id: MessageId::new("m-check-config"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("CONFIG:"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    let lines = collect_until(&rx, Duration::from_secs(10), |line| {
        line.contains("stopReason config:smart:ask_always:true")
    });
    assert!(
        lines
            .iter()
            .any(|line| line.contains("stopReason config:smart:ask_always:true")),
        "{lines:?}"
    );
    adapter.shutdown();
}

#[test]
fn agent_adapter_applies_configured_config_options_model_first_and_fail_closed() {
    let fake = env!("CARGO_BIN_EXE_ccb-fake-acp").to_string();
    let config = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![fake.clone()],
    );
    let store = session_store_with(
        None,
        BTreeMap::from([
            (
                "model".to_string(),
                SessionConfigValue::Select("smart".into()),
            ),
            (
                "_permissions".to_string(),
                SessionConfigValue::Select("ask_risky".into()),
            ),
            ("trace".to_string(), SessionConfigValue::Boolean(true)),
        ]),
    );
    let logs = collect_adapter_logs(config, store, "CONFIG:", |line| {
        line.contains("stopReason config:smart:ask_risky:true")
    });
    assert!(
        logs.iter()
            .any(|line| line.contains("stopReason config:smart:ask_risky:true")),
        "configured options should reach the agent: {logs:?}"
    );
    assert!(
        logs.iter().any(|line| line.contains("acp session options:")
            && line.contains("model=fast [fast|smart]")),
        "advertised options should be logged: {logs:?}"
    );
    let model_at = logs
        .iter()
        .position(|line| line.contains("acp session config model=smart"))
        .expect("model config log");
    let permissions_at = logs
        .iter()
        .position(|line| line.contains("acp session config _permissions=ask_risky"))
        .expect("permissions config log");
    assert!(
        model_at < permissions_at,
        "model must be applied first: {logs:?}"
    );

    for (key, value, expected) in [
        (
            "missing",
            SessionConfigValue::Select("x".into()),
            "not advertised",
        ),
        (
            "model",
            SessionConfigValue::Select("turbo".into()),
            "not offered",
        ),
        (
            "trace",
            SessionConfigValue::Select("true".into()),
            "is boolean",
        ),
    ] {
        let bad = AgentAdapterConfig::with_default_timeouts(
            "agent:doubao/room-1",
            "doubao",
            vec![fake.clone()],
        );
        let store = session_store_with(None, BTreeMap::from([(key.to_string(), value)]));
        let logs = collect_adapter_logs(bad, store, "CONFIG:", |line| line.contains(expected));
        assert!(
            logs.iter().any(|line| line.contains(expected)),
            "expected {expected:?} for {key}: {logs:?}"
        );
    }
}

#[test]
fn agent_adapter_applies_session_mode_through_config_option_when_modes_are_absent() {
    let fake = env!("CARGO_BIN_EXE_ccb-fake-acp").to_string();
    let config = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![fake.clone(), "--config-mode-only".into()],
    );
    let logs = collect_adapter_logs(
        config,
        session_store_with(Some("plan"), BTreeMap::new()),
        "MODE:",
        |line| line.contains("stopReason mode:plan"),
    );
    assert!(
        logs.iter()
            .any(|line| line.contains("stopReason mode:plan")),
        "session_mode should fall back to set_config_option: {logs:?}"
    );
    assert!(
        logs.iter()
            .any(|line| line.contains("acp session config mode=plan")),
        "mode config application should be logged: {logs:?}"
    );

    let conflict = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![fake, "--config-mode-only".into()],
    );
    let logs = collect_adapter_logs(
        conflict,
        session_store_with(
            Some("plan"),
            BTreeMap::from([(
                "mode".to_string(),
                SessionConfigValue::Select("default".into()),
            )]),
        ),
        "MODE:",
        |line| line.contains("conflicts with"),
    );
    assert!(
        logs.iter().any(|line| line.contains("conflicts with")),
        "conflicting mode settings must fail: {logs:?}"
    );
}

#[test]
fn agent_adapter_applies_configured_session_mode_and_rejects_unadvertised_mode() {
    let fake = env!("CARGO_BIN_EXE_ccb-fake-acp").to_string();
    let (tx, rx) = mpsc::channel();
    let mut config = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![fake.clone()],
    );
    config.initialize_timeout = Duration::from_secs(5);
    config.session_timeout = Duration::from_secs(5);
    config.prompt_timeout = Duration::from_secs(10);
    let log_tx = tx.clone();
    let adapter = AcpAgentAdapter::start_with_log(
        config,
        session_store_with(Some("plan"), BTreeMap::new()),
        Arc::new(move |line: &str| {
            let _ = log_tx.send(line.to_string());
        }),
    );
    adapter.push(DeliverRequest {
        message_id: MessageId::new("m-mode"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("MODE:"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_plan = false;
    while Instant::now() < deadline {
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(100)) {
            if line.contains("stopReason mode:plan") {
                saw_plan = true;
                break;
            }
        }
    }
    assert!(
        saw_plan,
        "adapter should set session mode to plan before prompt"
    );
    adapter.shutdown();

    let mut bad =
        AgentAdapterConfig::with_default_timeouts("agent:doubao/room-1", "doubao", vec![fake]);
    bad.initialize_timeout = Duration::from_secs(5);
    bad.session_timeout = Duration::from_secs(5);
    bad.prompt_timeout = Duration::from_secs(10);
    let (bad_tx, bad_rx) = mpsc::channel();
    let bad_log = bad_tx.clone();
    let bad_adapter = AcpAgentAdapter::start_with_log(
        bad,
        session_store_with(Some("missing"), BTreeMap::new()),
        Arc::new(move |line: &str| {
            let _ = bad_log.send(line.to_string());
        }),
    );
    bad_adapter.push(DeliverRequest {
        message_id: MessageId::new("m-bad-mode"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("MODE:"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_reject = false;
    while Instant::now() < deadline {
        if let Ok(line) = bad_rx.recv_timeout(Duration::from_millis(100)) {
            if line.contains("not advertised") {
                saw_reject = true;
                break;
            }
        }
    }
    assert!(
        saw_reject,
        "unadvertised mode must fail instead of falling back"
    );
    bad_adapter.shutdown();
}

#[test]
fn agent_adapter_persists_session_and_resumes_with_session_load() {
    let fake = env!("CARGO_BIN_EXE_ccb-fake-acp").to_string();
    let store = memory_session_store();
    let config = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![fake.clone()],
    );
    let first_logs = collect_adapter_logs(config.clone(), store.clone(), "SESSION:", |line| {
        line.contains("stopReason session:fake-session-1")
    });
    assert!(
        first_logs
            .iter()
            .any(|line| line.contains("acp session created fake-session-1")),
        "first delivery should create a session: {first_logs:?}"
    );
    let record = store
        .load("agent:doubao/room-1")
        .unwrap()
        .expect("session record should be persisted");
    assert_eq!(record.session_id.as_deref(), Some("fake-session-1"));
    assert_eq!(record.status, AgentSessionStatus::Active);

    let second_logs = collect_adapter_logs(config, store.clone(), "SESSION:", |line| {
        line.contains("stopReason session:fake-session-1")
    });
    assert!(
        second_logs
            .iter()
            .any(|line| line.contains("acp session loaded fake-session-1")),
        "second delivery should resume through session/load: {second_logs:?}"
    );
    assert!(
        second_logs
            .iter()
            .all(|line| !line.contains("acp session created fake-session-1")),
        "resumed delivery must not create a new session: {second_logs:?}"
    );
    let record = store.load("agent:doubao/room-1").unwrap().unwrap();
    assert_eq!(record.session_id.as_deref(), Some("fake-session-1"));
}

#[test]
fn agent_adapter_applies_persisted_config_after_resume() {
    let fake = env!("CARGO_BIN_EXE_ccb-fake-acp").to_string();
    let store = MemoryAgentSessionStore::new();
    store
        .save(
            "agent:doubao/room-1",
            &AgentSessionRecord {
                session_id: Some("persisted-session".into()),
                status: AgentSessionStatus::Active,
                session_mode: Some("plan".into()),
                config_options: BTreeMap::from([
                    (
                        "model".to_string(),
                        SessionConfigValue::Select("smart".into()),
                    ),
                    (
                        "_permissions".to_string(),
                        SessionConfigValue::Select("ask_risky".into()),
                    ),
                    ("trace".to_string(), SessionConfigValue::Boolean(true)),
                ]),
            },
        )
        .unwrap();
    let store: SharedAgentSessionStore = Arc::new(store);
    let config =
        AgentAdapterConfig::with_default_timeouts("agent:doubao/room-1", "doubao", vec![fake]);
    let logs = collect_adapter_logs(config, store.clone(), "CONFIG:", |line| {
        line.contains("stopReason config:smart:ask_risky:true")
    });
    assert!(
        logs.iter()
            .any(|line| line.contains("acp session loaded persisted-session")),
        "stored session should be resumed: {logs:?}"
    );
    assert!(
        logs.iter()
            .any(|line| line.contains("acp session mode set to plan")),
        "stored session_mode should be applied after load: {logs:?}"
    );
    assert!(
        logs.iter()
            .any(|line| line.contains("acp session config model=smart")),
        "stored config_options should be applied after load: {logs:?}"
    );
    let record = store.load("agent:doubao/room-1").unwrap().unwrap();
    assert_eq!(record.session_id.as_deref(), Some("persisted-session"));
}

#[test]
fn background_session_load_failure_reports_delivery_update() {
    let fake = env!("CARGO_BIN_EXE_ccb-fake-acp").to_string();
    let store = session_store_with_id("missing-session");
    let mut config = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![fake, "--load-fails".into()],
    );
    config.initialize_timeout = Duration::from_secs(5);
    config.session_timeout = Duration::from_secs(5);
    config.prompt_timeout = Duration::from_secs(10);
    let (tx, rx) = mpsc::channel();
    let adapter = AcpAgentAdapter::start_with_events(
        config,
        store,
        Arc::new(|_| {}),
        Arc::new(move |request, outcome| {
            let _ = tx.send((
                request.message_id.clone(),
                request.target_room_id.clone(),
                outcome,
            ));
        }),
    );
    let outcome = adapter.push(DeliverRequest {
        message_id: MessageId::new("m-update"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("SESSION:"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    });
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            parts: ccb_proto::message::whole_parts(vec!["m-update".into()])
        }
    );
    let (message_id, target_room_id, update) = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("background failure should emit a delivery update");
    assert_eq!(message_id, MessageId::new("m-update"));
    assert_eq!(target_room_id, RoomId::new("agent:doubao/room-1"));
    match update {
        DeliverOutcome::Failed { error, retryable } => {
            assert!(!retryable);
            assert!(error.contains("session/load"), "{error}");
        }
        other => panic!("expected Failed update, got {other:?}"),
    }
    adapter.shutdown();
}

#[test]
fn unrecoverable_session_load_failure_marks_broken_without_new_session() {
    let fake = env!("CARGO_BIN_EXE_ccb-fake-acp").to_string();
    let store = session_store_with_id("missing-session");
    let config = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![fake.clone(), "--load-fails".into()],
    );
    let logs = collect_adapter_logs(config, store.clone(), "SESSION:", |line| {
        line.contains("marked broken")
    });
    assert!(
        logs.iter()
            .any(|line| line.contains("session/load missing-session rejected")),
        "load rejection should be reported explicitly: {logs:?}"
    );
    assert!(
        logs.iter()
            .all(|line| !line.contains("acp session created")),
        "unrecoverable load failure must not create a new session: {logs:?}"
    );
    let record = store.load("agent:doubao/room-1").unwrap().unwrap();
    assert_eq!(record.session_id.as_deref(), Some("missing-session"));
    match record.status {
        AgentSessionStatus::Broken { error } => {
            assert!(error.contains("session/load"), "{error}");
        }
        other => panic!("expected broken session, got {other:?}"),
    }

    let next_config =
        AgentAdapterConfig::with_default_timeouts("agent:doubao/room-1", "doubao", vec![fake]);
    let next_logs = collect_adapter_logs(next_config, store.clone(), "SESSION:", |line| {
        line.contains("is broken")
    });
    assert!(
        next_logs.iter().any(|line| line.contains("is broken")),
        "broken session must stay failed until explicitly reset: {next_logs:?}"
    );
    assert!(
        next_logs
            .iter()
            .all(|line| !line.contains("acp session created")),
        "broken session must not spawn or create a new session: {next_logs:?}"
    );
}

#[test]
fn missing_load_session_capability_marks_session_broken() {
    let fake = env!("CARGO_BIN_EXE_ccb-fake-acp").to_string();
    let store = session_store_with_id("legacy-session");
    let config = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![fake, "--no-load-session".into()],
    );
    let logs = collect_adapter_logs(config, store.clone(), "SESSION:", |line| {
        line.contains("does not advertise session/load")
    });
    assert!(
        logs.iter()
            .any(|line| line.contains("does not advertise session/load")),
        "missing loadSession capability should fail explicitly: {logs:?}"
    );
    assert!(
        logs.iter()
            .all(|line| !line.contains("acp session created")),
        "missing loadSession capability must not create a new session: {logs:?}"
    );
    let record = store.load("agent:doubao/room-1").unwrap().unwrap();
    match record.status {
        AgentSessionStatus::Broken { error } => {
            assert!(error.contains("loadSession=false"), "{error}");
        }
        other => panic!("expected broken session, got {other:?}"),
    }
}
