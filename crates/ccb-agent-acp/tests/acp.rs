use ccb_agent_acp::{
    AcpAgentAdapter, AcpConnection, AgentAdapterConfig, McpServerSpec, PermissionPolicy,
    SessionConfigOptionKind, SessionConfigValue,
};
use ccb_proto::ids::{MessageId, RoomId};
use ccb_proto::port::{DeliverOutcome, DeliverRequest};
use serde_json::{Value, json};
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

    let adapter = AcpAgentAdapter::start(config);
    let outcome = adapter.push(DeliverRequest {
        message_id: MessageId::new("m1"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        rendered_content: json!({"text": "hello agent"}),
    });
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            native_id: "m1".into()
        }
    );

    let params = endpoint
        .calls
        .recv_timeout(Duration::from_secs(10))
        .expect("fake agent should call ccb:send through MCP");
    assert_eq!(params["room_id"], "agent:doubao/room-1");
    assert_eq!(params["sender_id"], "doubao");
    assert_eq!(params["name"], "ccb:send");
    assert_eq!(params["args"]["target_kind"], "merged_room");
    assert_eq!(params["args"]["target_id"], "fake-target");
    assert_eq!(params["args"]["content"]["text"], "hello agent");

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
        Err(ccb_agent_acp::AcpError::UnsupportedVersion(version)) => assert_eq!(version, "99"),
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
        Err(ccb_agent_acp::AcpError::Rpc { code, .. }) => assert_eq!(code, -32602),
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
        Err(ccb_agent_acp::AcpError::Rpc { code, .. }) => assert_eq!(code, -32602),
        other => panic!("expected Rpc error for unknown value, got {other:?}"),
    }
    connection.stop();
}

fn collect_adapter_logs(
    mut config: AgentAdapterConfig,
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
        Arc::new(move |line: &str| {
            let _ = log_tx.send(line.to_string());
        }),
    );
    adapter.push(DeliverRequest {
        message_id: MessageId::new("m-config"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        rendered_content: json!(prompt),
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

#[test]
fn agent_adapter_applies_configured_config_options_model_first_and_fail_closed() {
    let fake = env!("CARGO_BIN_EXE_ccb-fake-acp").to_string();
    let mut config = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![fake.clone()],
    );
    config.config_options = [
        (
            "model".to_string(),
            SessionConfigValue::Select("smart".into()),
        ),
        (
            "_permissions".to_string(),
            SessionConfigValue::Select("ask_risky".into()),
        ),
        ("trace".to_string(), SessionConfigValue::Boolean(true)),
    ]
    .into_iter()
    .collect();
    let logs = collect_adapter_logs(config, "CONFIG:", |line| {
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
        let mut bad = AgentAdapterConfig::with_default_timeouts(
            "agent:doubao/room-1",
            "doubao",
            vec![fake.clone()],
        );
        bad.config_options.insert(key.to_string(), value);
        let logs = collect_adapter_logs(bad, "CONFIG:", |line| line.contains(expected));
        assert!(
            logs.iter().any(|line| line.contains(expected)),
            "expected {expected:?} for {key}: {logs:?}"
        );
    }
}

#[test]
fn agent_adapter_applies_session_mode_through_config_option_when_modes_are_absent() {
    let fake = env!("CARGO_BIN_EXE_ccb-fake-acp").to_string();
    let mut config = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![fake.clone(), "--config-mode-only".into()],
    );
    config.session_mode = Some("plan".into());
    let logs = collect_adapter_logs(config, "MODE:", |line| {
        line.contains("stopReason mode:plan")
    });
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

    let mut conflict = AgentAdapterConfig::with_default_timeouts(
        "agent:doubao/room-1",
        "doubao",
        vec![fake, "--config-mode-only".into()],
    );
    conflict.session_mode = Some("plan".into());
    conflict
        .config_options
        .insert("mode".into(), SessionConfigValue::Select("default".into()));
    let logs = collect_adapter_logs(conflict, "MODE:", |line| line.contains("conflicts with"));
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
    config.session_mode = Some("plan".into());
    let log_tx = tx.clone();
    let adapter = AcpAgentAdapter::start_with_log(
        config,
        Arc::new(move |line: &str| {
            let _ = log_tx.send(line.to_string());
        }),
    );
    adapter.push(DeliverRequest {
        message_id: MessageId::new("m-mode"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        rendered_content: json!("MODE:"),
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
    bad.session_mode = Some("missing".into());
    let (bad_tx, bad_rx) = mpsc::channel();
    let bad_log = bad_tx.clone();
    let bad_adapter = AcpAgentAdapter::start_with_log(
        bad,
        Arc::new(move |line: &str| {
            let _ = bad_log.send(line.to_string());
        }),
    );
    bad_adapter.push(DeliverRequest {
        message_id: MessageId::new("m-bad-mode"),
        target_room_id: RoomId::new("agent:doubao/room-1"),
        rendered_content: json!("MODE:"),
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
