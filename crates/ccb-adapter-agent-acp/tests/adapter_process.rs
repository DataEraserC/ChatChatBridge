use ccb_adapter_agent_acp::{AgentSessionStore, SessionConfigValue, SqliteAgentSessionStore};
use ccb_proto::adapter_wire::{ADAPTER_WIRE_VERSION, AdapterToHost, HostToAdapter};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn temp_config(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir();
    let db = dir.join(format!(
        "ccb-acp-process-{name}-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let config = dir.join(format!(
        "ccb-acp-process-{name}-{}-{nonce}.toml",
        std::process::id()
    ));
    std::fs::write(
        &config,
        format!(
            r#"
adapter_id = "agent"
room_id = "agent:room/1"
sender_id = "agent-sender"
argv = ["/bin/true"]
session_db_path = "{}"
"#,
            db.display()
        ),
    )
    .unwrap();
    (config, db)
}

#[test]
fn process_registers_room_and_sender_then_shuts_down() {
    let (config, db) = temp_config("register");
    let mut child = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-agent-acp"))
        .args(["--config", config.to_str().unwrap()])
        .env("CCB_GATEWAY_MCP_ENDPOINT", "127.0.0.1:9")
        .env("CCB_GATEWAY_MCP_TOKEN", "token")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let register: AdapterToHost = serde_json::from_str(line.trim()).unwrap();
    match register {
        AdapterToHost::Register {
            version,
            adapter_id,
            rooms,
            senders,
            room_profiles: _,
            features: _,
        } => {
            assert_eq!(version, ADAPTER_WIRE_VERSION);
            assert_eq!(adapter_id.as_str(), "agent");
            assert_eq!(rooms.len(), 1);
            assert_eq!(rooms[0].id.as_str(), "agent:room/1");
            assert_eq!(senders.len(), 1);
            assert_eq!(senders[0].room_id.as_str(), "agent:room/1");
            assert_eq!(senders[0].sender_id.as_str(), "agent-sender");
        }
        other => panic!("expected register, got {other:?}"),
    }
    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&HostToAdapter::Shutdown).unwrap()
    )
    .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    assert!(child.wait().unwrap().success());
    let _ = std::fs::remove_file(config);
    let _ = std::fs::remove_file(db);
}

#[test]
fn process_control_socket_sets_live_config_and_persists_desired() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir();
    let db = dir.join(format!(
        "ccb-acp-control-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let socket = dir.join(format!(
        "ccb-acp-control-{}-{nonce}.sock",
        std::process::id()
    ));
    let config = dir.join(format!(
        "ccb-acp-control-{}-{nonce}.toml",
        std::process::id()
    ));
    let fake = env!("CARGO_BIN_EXE_ccb-fake-acp");
    std::fs::write(
        &config,
        format!(
            r#"
adapter_id = "agent"
room_id = "agent:room/1"
sender_id = "agent-sender"
argv = ["{fake}"]
session_db_path = "{}"
control_socket = "{}"
initialize_timeout_secs = 5
session_timeout_secs = 5
prompt_timeout_secs = 10
"#,
            db.display(),
            socket.display()
        ),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-agent-acp"))
        .args(["--config", config.to_str().unwrap()])
        .env("CCB_GATEWAY_MCP_ENDPOINT", "127.0.0.1:9")
        .env("CCB_GATEWAY_MCP_TOKEN", "token")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let register: AdapterToHost = serde_json::from_str(line.trim()).unwrap();
    assert!(matches!(register, AdapterToHost::Register { .. }));

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        match UnixStream::connect(&socket) {
            Ok(stream) => break stream,
            Err(error) if Instant::now() < deadline => {
                let _ = error;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("connect control socket {}: {error}", socket.display()),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    writeln!(
        stream,
        "{}",
        r#"{"command":"set_config","id":"model","value":"smart"}"#
    )
    .unwrap();
    stream.flush().unwrap();
    let mut response_line = String::new();
    BufReader::new(stream)
        .read_line(&mut response_line)
        .unwrap();
    let response: serde_json::Value = serde_json::from_str(response_line.trim()).unwrap();
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["state"]["room_id"], "agent:room/1");
    assert_eq!(response["state"]["connected"], true);
    assert_eq!(response["state"]["session_id"], "fake-session-1");
    assert_eq!(response["state"]["config_options"]["model"], "smart");
    let model = response["state"]["current_config_options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["id"] == "model")
        .unwrap();
    assert_eq!(model["current_value"], "smart");

    let cli = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-agent-acp"))
        .args([
            "--control",
            socket.to_str().unwrap(),
            r#"{"command":"get"}"#,
        ])
        .output()
        .unwrap();
    assert!(
        cli.status.success(),
        "control CLI failed: {}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let cli_response: serde_json::Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert_eq!(cli_response["ok"], true, "{cli_response}");
    assert_eq!(cli_response["state"]["config_options"]["model"], "smart");

    let store = SqliteAgentSessionStore::open(&db).unwrap();
    let record = store
        .load("agent:room/1")
        .unwrap()
        .expect("session record should be persisted");
    assert_eq!(record.session_id.as_deref(), Some("fake-session-1"));
    assert_eq!(
        record.config_options.get("model"),
        Some(&SessionConfigValue::Select("smart".into()))
    );

    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&HostToAdapter::Shutdown).unwrap()
    )
    .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    assert!(child.wait().unwrap().success());
    assert!(
        !socket.exists(),
        "control socket should be removed on shutdown"
    );
    let _ = std::fs::remove_file(config);
    let _ = std::fs::remove_file(db);
}

#[test]
fn process_fails_when_gateway_mcp_env_is_missing() {
    let (config, db) = temp_config("missing-env");
    let output = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-agent-acp"))
        .args(["--config", config.to_str().unwrap()])
        .env_remove("CCB_GATEWAY_MCP_ENDPOINT")
        .env_remove("CCB_GATEWAY_MCP_TOKEN")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("CCB_GATEWAY_MCP_ENDPOINT is not set"),
        "{stderr}"
    );
    let _ = std::fs::remove_file(config);
    let _ = std::fs::remove_file(db);
}
