use ccb_adapter_onebot::ws::{base64_encode, sha1};
use ccb_extension::bootstrap::BootstrapConfig;
use ccb_gateway::{Gateway, GatewayConfig};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

fn debug_binary(name: &str) -> String {
    let exe = std::env::current_exe().unwrap();
    let debug_dir = exe
        .parent()
        .and_then(|deps| deps.parent())
        .expect("test exe is under target/<profile>/deps");
    let candidate = debug_dir.join(name);
    assert!(
        candidate.exists(),
        "missing {}; build workspace binaries first (cargo test --workspace)",
        candidate.display()
    );
    candidate.to_string_lossy().into_owned()
}

fn read_http_request(stream: &mut TcpStream) -> String {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        let n = stream.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        if raw.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&raw).into_owned()
}

fn server_send_text(stream: &mut TcpStream, text: &str) {
    let payload = text.as_bytes();
    let mut frame = vec![0x81];
    if payload.len() < 126 {
        frame.push(payload.len() as u8);
    } else {
        frame.push(126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    stream.write_all(&frame).unwrap();
    stream.flush().unwrap();
}

fn server_read_text(stream: &mut TcpStream) -> String {
    let mut header = [0u8; 2];
    stream.read_exact(&mut header).unwrap();
    let masked = header[1] & 0x80 != 0;
    let len = match header[1] & 0x7f {
        126 => {
            let mut b = [0u8; 2];
            stream.read_exact(&mut b).unwrap();
            u16::from_be_bytes(b) as usize
        }
        127 => {
            let mut b = [0u8; 8];
            stream.read_exact(&mut b).unwrap();
            u64::from_be_bytes(b) as usize
        }
        n => n as usize,
    };
    let mask = if masked {
        let mut m = [0u8; 4];
        stream.read_exact(&mut m).unwrap();
        Some(m)
    } else {
        None
    };
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).unwrap();
    if let Some(mask) = mask {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
    }
    String::from_utf8(payload).unwrap()
}

struct FakeOneBot {
    url: String,
    actions: mpsc::Receiver<Value>,
    join: JoinHandle<()>,
}

fn fake_onebot(event: Value) -> FakeOneBot {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    let join = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_http_request(&mut stream);
        let key = request
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| value.trim().to_string())
            })
            .unwrap();
        let accept = base64_encode(&sha1(format!("{key}{GUID}").as_bytes()));
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        stream.write_all(response.as_bytes()).unwrap();
        stream.flush().unwrap();
        server_send_text(&mut stream, &event.to_string());
        let text = server_read_text(&mut stream);
        let action: Value = serde_json::from_str(&text).unwrap();
        let mut reply = json!({"status": "ok", "retcode": 0, "data": {"message_id": "outbound-1"}});
        if let Some(echo) = action.get("echo") {
            reply["echo"] = echo.clone();
        }
        server_send_text(&mut stream, &reply.to_string());
        let _ = tx.send(action);
    });
    FakeOneBot {
        url: format!("ws://127.0.0.1:{port}/"),
        actions: rx,
        join,
    }
}

#[test]
fn onebot_to_agent_mcp_tool_and_back_to_onebot() {
    let fake_acp = debug_binary("ccb-fake-acp");
    let mcp_binary = debug_binary("ccb-mcp-stdio");
    let server = fake_onebot(json!({
        "post_type": "message",
        "message_type": "group",
        "group_id": 9001,
        "user_id": 456,
        "self_id": 999,
        "message_id": 555,
        "message": [{"type": "text", "data": {"text": "hello agent"}}]
    }));

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!(
        "ccb-gateway-e2e-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let agent_sessions_path = std::env::temp_dir().join(format!(
        "ccb-gateway-e2e-agent-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let config_text = format!(
        r#"
bridge_id = "bridge-e2e"
poll_interval_ms = 10
flush_interval_ms = 1000
database_path = "{db_path}"
agent_sessions_path = "{agent_sessions_path}"
mcp_command = "{mcp_binary}"

[[rooms]]
id = "qq:group/9001"
adapter_id = "qq"

[[merged_rooms]]
id = "fake-target"
rooms = ["qq:group/9001", "agent:doubao/room-1"]

[onebot]
url = "{url}"
account = "qq"

[[agents]]
adapter_id = "doubao"
room_id = "agent:doubao/room-1"
sender_id = "doubao"
argv = ["{fake_acp}"]
initialize_timeout_secs = 10
session_timeout_secs = 10
prompt_timeout_secs = 20
"#,
        url = server.url,
        db_path = db_path.display(),
        agent_sessions_path = agent_sessions_path.display()
    );
    let config = GatewayConfig::from_toml_str(&config_text).unwrap();
    let bootstrap = BootstrapConfig::from_toml_str(
        r#"
[permission]
mode = "wide"
"#,
    )
    .unwrap();

    let mut gateway = Gateway::new(config, &bootstrap).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let action = loop {
        gateway.tick(Duration::from_millis(20)).unwrap();
        match server.actions.try_recv() {
            Ok(action) => break action,
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => panic!("fake onebot closed without action"),
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for onebot outbound action"
        );
    };

    assert_eq!(action["action"], "send_group_msg");
    assert_eq!(action["params"]["group_id"], "9001");
    assert_eq!(
        action["params"]["message"],
        json!([{"type": "text", "data": {"text": "hello agent"}}])
    );

    gateway.shutdown();
    server.join.join().unwrap();
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&agent_sessions_path);
}

#[test]
fn external_adapter_process_registers_ingests_and_receives_delivery() {
    let fixture = debug_binary("ccb-adapter-fixture");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!(
        "ccb-gateway-fixture-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let agent_sessions_path = std::env::temp_dir().join(format!(
        "ccb-gateway-fixture-agent-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let capture_path = std::env::temp_dir().join(format!(
        "ccb-gateway-fixture-capture-{}-{nonce}.jsonl",
        std::process::id()
    ));
    let config_text = format!(
        r#"
bridge_id = "bridge-fixture"
poll_interval_ms = 5
flush_interval_ms = 10
database_path = "{db_path}"
agent_sessions_path = "{agent_sessions_path}"
mcp_listen = "127.0.0.1:0"

[[adapters]]
adapter_id = "fixture"
command = "{fixture}"
args = [
    "--adapter-id", "fixture",
    "--rooms", "fixture:room/1,fixture:room/2",
    "--inbound-room", "fixture:room/1",
    "--sender-id", "alice",
    "--text", "hello process",
    "--capture", "{capture}"
]
startup_timeout_secs = 5
deliver_timeout_secs = 5

[[merged_rooms]]
id = "M"
rooms = ["fixture:room/1", "fixture:room/2"]
"#,
        db_path = db_path.display(),
        agent_sessions_path = agent_sessions_path.display(),
        fixture = fixture,
        capture = capture_path.display(),
    );
    let config = GatewayConfig::from_toml_str(&config_text).unwrap();
    let bootstrap = BootstrapConfig::from_toml_str(
        r#"
[permission]
mode = "wide"
"#,
    )
    .unwrap();
    let mut gateway = Gateway::new(config, &bootstrap).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let record = loop {
        gateway.tick(Duration::from_millis(10)).unwrap();
        if let Ok(text) = std::fs::read_to_string(&capture_path)
            && let Some(line) = text.lines().find(|line| !line.trim().is_empty())
        {
            break serde_json::from_str::<Value>(line).unwrap();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for external adapter delivery"
        );
    };
    assert_eq!(record["request"]["target_room_id"], "fixture:room/2");
    assert_eq!(
        record["request"]["rendered_content"],
        json!({"text": "hello process"})
    );
    gateway.shutdown();
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&agent_sessions_path);
    let _ = std::fs::remove_file(&capture_path);
}

#[test]
fn external_adapter_rejects_protocol_version_mismatch() {
    let fixture = debug_binary("ccb-adapter-fixture");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!(
        "ccb-gateway-bad-version-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let agent_sessions_path = std::env::temp_dir().join(format!(
        "ccb-gateway-bad-version-agent-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let config_text = format!(
        r#"
bridge_id = "bridge-bad-version"
database_path = "{db_path}"
agent_sessions_path = "{agent_sessions_path}"
mcp_listen = "127.0.0.1:0"

[[adapters]]
adapter_id = "bad"
command = "{fixture}"
args = ["--adapter-id", "bad", "--register-version", "999"]
"#,
        db_path = db_path.display(),
        agent_sessions_path = agent_sessions_path.display(),
        fixture = fixture,
    );
    let config = GatewayConfig::from_toml_str(&config_text).unwrap();
    let bootstrap = BootstrapConfig::from_toml_str(
        r#"
[permission]
mode = "wide"
"#,
    )
    .unwrap();
    let error = match Gateway::new(config, &bootstrap) {
        Ok(_) => panic!("version mismatch must fail startup"),
        Err(error) => error,
    };
    assert!(error.contains("protocol version 999"), "{error}");
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&agent_sessions_path);
}
