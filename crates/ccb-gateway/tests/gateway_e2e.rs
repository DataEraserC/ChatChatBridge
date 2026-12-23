use ccb_core::repository::{ApprovalAuditStore, Repository};
use ccb_extension::bootstrap::BootstrapConfig;
use ccb_gateway::{Gateway, GatewayConfig};
use ccb_proto::ids::RoomId;
use ccb_proto::message::DeliveryStatus;
use ccb_store::SqliteStore;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

fn next_outbound_message_id(counter: &AtomicU64) -> String {
    format!("outbound-{}", counter.fetch_add(1, Ordering::Relaxed))
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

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

fn try_server_read_text(stream: &mut TcpStream) -> Option<String> {
    let mut header = [0u8; 2];
    stream.read_exact(&mut header).ok()?;
    let masked = header[1] & 0x80 != 0;
    let len = match header[1] & 0x7f {
        126 => {
            let mut b = [0u8; 2];
            stream.read_exact(&mut b).ok()?;
            u16::from_be_bytes(b) as usize
        }
        127 => {
            let mut b = [0u8; 8];
            stream.read_exact(&mut b).ok()?;
            u64::from_be_bytes(b) as usize
        }
        n => n as usize,
    };
    let mask = if masked {
        let mut m = [0u8; 4];
        stream.read_exact(&mut m).ok()?;
        Some(m)
    } else {
        None
    };
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).ok()?;
    if let Some(mask) = mask {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
    }
    String::from_utf8(payload).ok()
}

fn accept_ws_connection(stream: &mut TcpStream) {
    let request = read_http_request(stream);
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
}

fn serve_extra_onebot_connection(
    mut stream: TcpStream,
    tx: mpsc::Sender<Value>,
    outbound_counter: Arc<AtomicU64>,
) {
    accept_ws_connection(&mut stream);
    while let Some(text) = try_server_read_text(&mut stream) {
        let action: Value = serde_json::from_str(&text).unwrap();
        let data = match action["action"].as_str() {
            Some("get_group_info") => {
                let group_id = action["params"]["group_id"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| {
                        action["params"]["group_id"]
                            .as_u64()
                            .map(|id| id.to_string())
                    })
                    .unwrap_or_default();
                json!({"group_name": format!("Group {group_id}")})
            }
            Some("get_group_member_info") => json!({"nickname": "Alice", "card": "Alice Card"}),
            Some("get_stranger_info") => json!({"nickname": "Alice"}),
            _ => json!({"message_id": next_outbound_message_id(&outbound_counter)}),
        };
        let mut reply = json!({"status": "ok", "retcode": 0, "data": data});
        if let Some(echo) = action.get("echo") {
            reply["echo"] = echo.clone();
        }
        server_send_text(&mut stream, &reply.to_string());
        if action["action"]
            .as_str()
            .is_some_and(|name| name.starts_with("send_"))
        {
            let _ = tx.send(action);
        }
    }
}

struct FakeOneBot {
    url: String,
    actions: mpsc::Receiver<Value>,
    join: JoinHandle<()>,
}

fn fake_onebot(event: Value) -> FakeOneBot {
    fake_onebot_events(vec![event])
}

fn fake_onebot_events(events: Vec<Value>) -> FakeOneBot {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    let outbound_counter = Arc::new(AtomicU64::new(1));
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
        let extra_tx = tx.clone();
        let extra_counter = Arc::clone(&outbound_counter);
        std::thread::spawn(move || {
            while let Ok((extra, _)) = listener.accept() {
                let tx = extra_tx.clone();
                let counter = Arc::clone(&extra_counter);
                std::thread::spawn(move || serve_extra_onebot_connection(extra, tx, counter));
            }
        });
        for event in &events {
            server_send_text(&mut stream, &event.to_string());
        }
        while let Some(text) = try_server_read_text(&mut stream) {
            let action: Value = serde_json::from_str(&text).unwrap();
            let data = match action["action"].as_str() {
                Some("get_group_info") => {
                    let group_id = action["params"]["group_id"]
                        .as_str()
                        .map(str::to_string)
                        .or_else(|| {
                            action["params"]["group_id"]
                                .as_u64()
                                .map(|id| id.to_string())
                        })
                        .unwrap_or_default();
                    json!({"group_name": format!("Group {group_id}")})
                }
                Some("get_group_member_info") => {
                    json!({"nickname": "Alice", "card": "Alice Card"})
                }
                Some("get_stranger_info") => json!({"nickname": "Alice"}),
                _ => json!({"message_id": next_outbound_message_id(&outbound_counter)}),
            };
            let mut reply = json!({"status": "ok", "retcode": 0, "data": data});
            if let Some(echo) = action.get("echo") {
                reply["echo"] = echo.clone();
            }
            server_send_text(&mut stream, &reply.to_string());
            if action["action"]
                .as_str()
                .is_some_and(|name| name.starts_with("send_"))
            {
                let _ = tx.send(action);
            }
        }
    });
    FakeOneBot {
        url: format!("ws://127.0.0.1:{port}/"),
        actions: rx,
        join,
    }
}

#[test]
fn onebot_to_agent_mcp_tool_and_back_to_onebot() {
    let onebot_bin = debug_binary("ccb-adapter-onebot");
    let acp_adapter_bin = debug_binary("ccb-adapter-agent-acp");
    let plugin_bin = debug_binary("ccb-plugin-fixture");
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
    let agent_config_path = std::env::temp_dir().join(format!(
        "ccb-gateway-e2e-agent-{}-{nonce}.toml",
        std::process::id()
    ));
    let plugin_capture = std::env::temp_dir().join(format!(
        "ccb-gateway-e2e-plugin-{}-{nonce}.jsonl",
        std::process::id()
    ));
    let agent_config = format!(
        r#"
adapter_id = "doubao"
room_id = "agent:doubao/room-1"
sender_id = "doubao"
room_name = "Agent Room"
sender_name = "Doubao"
argv = ["{fake_acp}"]
permission = "allow"
mcp_command = "{mcp_binary}"
session_db_path = "{agent_sessions_path}"
initialize_timeout_secs = 10
session_timeout_secs = 10
prompt_timeout_secs = 20
"#,
        agent_sessions_path = agent_sessions_path.display()
    );
    std::fs::write(&agent_config_path, agent_config).unwrap();
    let config_text = format!(
        r#"
bridge_id = "bridge-e2e"
poll_interval_ms = 10
flush_interval_ms = 1000
database_path = "{db_path}"

[[rooms]]
id = "qq:group/9001"
adapter_id = "qq"

[[merged_rooms]]
id = "fake-target"
rooms = ["qq:group/9001", "agent:doubao/room-1"]

[[adapters]]
adapter_id = "qq"
command = "{onebot_bin}"
args = ["--adapter-id", "qq", "--account", "qq", "--url", "{url}", "--rooms", "qq:group/9001", "--no-avatars"]
startup_timeout_secs = 5
deliver_timeout_secs = 5

[[adapters]]
adapter_id = "doubao"
command = "{acp_adapter_bin}"
args = ["--config", "{agent_config_path}"]
startup_timeout_secs = 5
deliver_timeout_secs = 5

[[plugins]]
plugin_id = "official.permission"
command = "{plugin_bin}"
args = ["--plugin-id", "official.permission", "--capture", "{plugin_capture}"]
startup_timeout_secs = 5
request_timeout_secs = 5
"#,
        url = server.url,
        onebot_bin = onebot_bin,
        acp_adapter_bin = acp_adapter_bin,
        agent_config_path = agent_config_path.display(),
        plugin_bin = plugin_bin,
        plugin_capture = plugin_capture.display(),
        db_path = db_path.display(),
    );
    let config = GatewayConfig::from_toml_str(&config_text).unwrap();
    let bootstrap = BootstrapConfig::from_toml_str(
        r#"
[permission]
mode = "plugin"
authority = "official.permission"
"#,
    )
    .unwrap();

    let mut gateway = Gateway::new(config, &bootstrap).unwrap();
    assert!(
        gateway
            .runtime()
            .bus()
            .registry()
            .get("fixture:echo")
            .is_some()
    );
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
        json!([{
            "type": "text",
            "data": {"text": "[Agent Room(agent:doubao/room-1)/Doubao(doubao)]"}
        }])
    );
    let body_action = loop {
        gateway.tick(Duration::from_millis(20)).unwrap();
        match server.actions.try_recv() {
            Ok(action) => break action,
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                panic!("fake onebot closed without body action")
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for onebot body action"
        );
    };
    assert_eq!(body_action["action"], "send_group_msg");
    assert_eq!(body_action["params"]["group_id"], "9001");
    assert_eq!(
        body_action["params"]["message"],
        json!([{
            "type": "text",
            "data": {"text": "hello agent"}
        }])
    );
    let capture = std::fs::read_to_string(&plugin_capture).unwrap();
    let entries: Vec<Value> = capture
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        entries
            .iter()
            .any(|entry| entry["op"] == "evaluate" && entry["tool"] == "ccb:send"),
        "{capture}"
    );

    gateway.shutdown();
    server.join.join().unwrap();
    let persisted = SqliteStore::open(&db_path).unwrap();
    let journal = persisted.load_journal_records().unwrap();
    assert!(
        journal.iter().any(
            |record| record.request.tool == "ccb:send" && record.audit.id.as_str() == "audit-1"
        ),
        "{journal:?}"
    );
    drop(persisted);
    let restart_text = format!(
        r#"
bridge_id = "bridge-e2e"
database_path = "{db_path}"
"#,
        db_path = db_path.display()
    );
    let restarted = Gateway::new(
        GatewayConfig::from_toml_str(&restart_text).unwrap(),
        &BootstrapConfig::from_toml_str("[permission]\nmode = \"wide\"").unwrap(),
    )
    .unwrap();
    assert_eq!(restarted.runtime().bus().permissions().journal().len(), 1);
    restarted.shutdown();
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&agent_sessions_path);
    let _ = std::fs::remove_file(&agent_config_path);
    let _ = std::fs::remove_file(&plugin_capture);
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
    assert_eq!(record["request"]["origin_room_id"], "fixture:room/1");
    assert_eq!(record["request"]["speaker"], "alice");
    assert_eq!(
        record["request"]["content"],
        ccb_proto::content::text_content("hello process")
    );
    assert!(record["request"].get("rendered_content").is_none());
    gateway.shutdown();
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&capture_path);
}

#[test]
fn external_adapter_background_failure_updates_delivery_status() {
    let fixture = debug_binary("ccb-adapter-fixture");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!(
        "ccb-gateway-fixture-update-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let config_text = format!(
        r#"
bridge_id = "bridge-fixture-update"
poll_interval_ms = 5
flush_interval_ms = 10
database_path = "{db_path}"
mcp_listen = "127.0.0.1:0"

[[adapters]]
adapter_id = "fixture"
command = "{fixture}"
args = [
    "--adapter-id", "fixture",
    "--rooms", "fixture:room/1,fixture:room/2",
    "--inbound-room", "fixture:room/1",
    "--sender-id", "alice",
    "--text", "hello update",
    "--background-failure"
]
startup_timeout_secs = 5
deliver_timeout_secs = 5

[[merged_rooms]]
id = "M"
rooms = ["fixture:room/1", "fixture:room/2"]
"#,
        db_path = db_path.display(),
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
    let mut gateway = Gateway::new(config, &bootstrap).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let delivery = loop {
        gateway.tick(Duration::from_millis(10)).unwrap();
        if let Some(delivery) = gateway
            .runtime()
            .bridge()
            .repository()
            .all_deliveries()
            .into_iter()
            .find(|delivery| delivery.status == DeliveryStatus::Failed)
        {
            break delivery;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for background delivery failure update"
        );
    };
    assert_eq!(delivery.target_room_id.as_str(), "fixture:room/2");
    assert!(delivery.native_ids().is_empty());
    assert!(
        delivery
            .error
            .as_deref()
            .is_some_and(|error| error.contains("fixture background failure")),
        "{delivery:?}"
    );
    assert!(
        gateway
            .runtime()
            .bridge()
            .repository()
            .all_deliveries()
            .iter()
            .all(|delivery| delivery.status != DeliveryStatus::Pending),
        "failed background delivery must not be retried"
    );
    gateway.shutdown();
    let _ = std::fs::remove_file(&db_path);
}

#[test]
fn external_adapter_restarts_after_crash_without_retrying_unknown_delivery() {
    let fixture = debug_binary("ccb-adapter-fixture");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!(
        "ccb-gateway-restart-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let capture_path = std::env::temp_dir().join(format!(
        "ccb-gateway-restart-capture-{}-{nonce}.jsonl",
        std::process::id()
    ));
    let start_capture_path = std::env::temp_dir().join(format!(
        "ccb-gateway-restart-starts-{}-{nonce}.jsonl",
        std::process::id()
    ));
    let crash_marker_path = std::env::temp_dir().join(format!(
        "ccb-gateway-restart-crash-{}-{nonce}.marker",
        std::process::id()
    ));
    let config_text = format!(
        r#"
bridge_id = "bridge-fixture-restart"
poll_interval_ms = 5
flush_interval_ms = 10
database_path = "{db_path}"
mcp_listen = "127.0.0.1:0"

[[adapters]]
adapter_id = "fixture"
command = "{fixture}"
args = [
    "--adapter-id", "fixture",
    "--rooms", "fixture:room/1,fixture:room/2",
    "--inbound-room", "fixture:room/1",
    "--sender-id", "alice",
    "--text", "hello restart",
    "--ingest-count", "2",
    "--capture", "{capture_path}",
    "--start-capture", "{start_capture_path}",
    "--crash-after-deliver-once", "{crash_marker_path}"
]
startup_timeout_secs = 5
deliver_timeout_secs = 5

[[merged_rooms]]
id = "M"
rooms = ["fixture:room/1", "fixture:room/2"]
"#,
        db_path = db_path.display(),
        fixture = fixture,
        capture_path = capture_path.display(),
        start_capture_path = start_capture_path.display(),
        crash_marker_path = crash_marker_path.display(),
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
    let deadline = Instant::now() + Duration::from_secs(8);
    let delivery = loop {
        gateway.tick(Duration::from_millis(10)).unwrap();
        if let Some(delivery) = gateway
            .runtime()
            .bridge()
            .repository()
            .all_deliveries()
            .into_iter()
            .find(|delivery| delivery.status == DeliveryStatus::Unknown)
        {
            break delivery;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for unknown delivery after adapter crash"
        );
    };
    assert_eq!(delivery.target_room_id.as_str(), "fixture:room/2");
    assert!(delivery.native_ids().is_empty());
    assert!(
        delivery
            .error
            .as_deref()
            .is_some_and(|error| error.contains("exited before delivery result")),
        "{delivery:?}"
    );
    let capture_count = || {
        std::fs::read_to_string(&capture_path)
            .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
            .unwrap_or(0)
    };
    assert_eq!(capture_count(), 1);
    let deliveries = gateway.runtime().bridge().repository().all_deliveries();
    assert_eq!(
        deliveries
            .iter()
            .filter(|candidate| candidate.status == DeliveryStatus::Unknown)
            .count(),
        1,
        "{deliveries:?}"
    );
    let pending_delivery = deliveries
        .iter()
        .find(|candidate| candidate.status == DeliveryStatus::Pending)
        .unwrap_or_else(|| panic!("expected pending delivery during crash flush: {deliveries:?}"));
    assert_eq!(pending_delivery.target_room_id.as_str(), "fixture:room/2");
    assert_ne!(pending_delivery.message_id, delivery.message_id);
    let pending_message_id = pending_delivery.message_id.clone();

    let restart_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        gateway.tick(Duration::from_millis(10)).unwrap();
        let starts = std::fs::read_to_string(&start_capture_path).unwrap_or_default();
        if starts
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count()
            >= 2
        {
            break;
        }
        assert!(
            Instant::now() < restart_deadline,
            "timed out waiting for adapter restart"
        );
    }
    for _ in 0..20 {
        gateway.tick(Duration::from_millis(10)).unwrap();
    }
    assert_eq!(capture_count(), 2);
    let deliveries = gateway.runtime().bridge().repository().all_deliveries();
    assert_eq!(deliveries.len(), 2, "{deliveries:?}");
    let unknown = deliveries
        .iter()
        .find(|candidate| candidate.message_id == delivery.message_id)
        .unwrap();
    assert_eq!(unknown.status, DeliveryStatus::Unknown);
    assert!(unknown.native_ids().is_empty());
    assert!(
        unknown
            .error
            .as_deref()
            .is_some_and(|error| error.contains("exited before delivery result")),
        "{unknown:?}"
    );
    let recovered = deliveries
        .iter()
        .find(|candidate| candidate.message_id == pending_message_id)
        .unwrap();
    assert_eq!(recovered.status, DeliveryStatus::Sent, "{recovered:?}");
    assert_eq!(
        recovered.native_ids(),
        vec![format!("fixture-{pending_message_id}")]
    );
    assert_eq!(recovered.error, None);
    gateway.shutdown();
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&capture_path);
    let _ = std::fs::remove_file(&start_capture_path);
    let _ = std::fs::remove_file(&crash_marker_path);
}

#[test]
fn external_plugin_command_intercepts_and_delivers_reply() {
    let fixture = debug_binary("ccb-adapter-fixture");
    let plugin_bin = debug_binary("ccb-plugin-fixture");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!(
        "ccb-gateway-command-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let adapter_capture = std::env::temp_dir().join(format!(
        "ccb-gateway-command-adapter-{}-{nonce}.jsonl",
        std::process::id()
    ));
    let plugin_capture = std::env::temp_dir().join(format!(
        "ccb-gateway-command-plugin-{}-{nonce}.jsonl",
        std::process::id()
    ));
    let config_text = format!(
        r#"
bridge_id = "bridge-command"
poll_interval_ms = 5
flush_interval_ms = 10
database_path = "{db_path}"
mcp_listen = "127.0.0.1:0"

[[adapters]]
adapter_id = "fixture"
command = "{fixture}"
args = [
    "--adapter-id", "fixture",
    "--rooms", "fixture:room/1,fixture:room/2",
    "--inbound-room", "fixture:room/1",
    "--sender-id", "alice",
    "--text", "/fixture-echo hi there",
    "--capture", "{adapter_capture}"
]
startup_timeout_secs = 5
deliver_timeout_secs = 5

[[plugins]]
plugin_id = "official.permission"
command = "{plugin_bin}"
args = ["--plugin-id", "official.permission", "--capture", "{plugin_capture}"]
startup_timeout_secs = 5
request_timeout_secs = 5

[[merged_rooms]]
id = "M"
rooms = ["fixture:room/1", "fixture:room/2"]
"#,
        db_path = db_path.display(),
        fixture = fixture,
        adapter_capture = adapter_capture.display(),
        plugin_bin = plugin_bin,
        plugin_capture = plugin_capture.display(),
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
    let records: Vec<Value> = loop {
        gateway.tick(Duration::from_millis(10)).unwrap();
        if let Ok(text) = std::fs::read_to_string(&adapter_capture) {
            let records: Vec<Value> = text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            if records.len() >= 3 {
                break records;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for plugin command reply deliveries"
        );
    };
    let plugin_log = std::fs::read_to_string(&plugin_capture).unwrap();
    let plugin_entries: Vec<Value> = plugin_log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        plugin_entries.iter().any(|entry| {
            entry["op"] == "invoke_command"
                && entry["command"] == "fixture-echo"
                && entry["handler"] == "echo"
        }),
        "{plugin_log}"
    );
    let mut reply_targets: Vec<_> = records
        .iter()
        .filter(|record| record["request"]["speaker"] == "tool:fixture")
        .map(|record| {
            assert_eq!(record["request"]["origin_room_id"], "fixture:room/1");
            let content = &record["request"]["content"];
            assert_eq!(content["text"], "echo:hi there");
            assert!(
                content["segments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|segment| segment["type"] == "quote"
                        && segment["message_id"]
                            .as_str()
                            .is_some_and(|id| id.starts_with("fixture-"))),
                "command reply should quote the source command message: {content:?}"
            );
            record["request"]["target_room_id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    reply_targets.sort();
    assert_eq!(reply_targets, vec!["fixture:room/1", "fixture:room/2"]);
    assert!(records.iter().any(|record| {
        record["request"]["speaker"] == "alice"
            && record["request"]["target_room_id"] == "fixture:room/2"
            && record["request"]["content"]
                == ccb_proto::content::text_content("/fixture-echo hi there")
    }));

    gateway.shutdown();
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&adapter_capture);
    let _ = std::fs::remove_file(&plugin_capture);
}

#[test]
fn external_plugin_exit_is_supervised_and_restarted() {
    let fixture = debug_binary("ccb-adapter-fixture");
    let plugin_bin = debug_binary("ccb-plugin-fixture");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!(
        "ccb-gateway-plugin-restart-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let adapter_capture = std::env::temp_dir().join(format!(
        "ccb-gateway-plugin-restart-adapter-{}-{nonce}.jsonl",
        std::process::id()
    ));
    let plugin_capture = std::env::temp_dir().join(format!(
        "ccb-gateway-plugin-restart-plugin-{}-{nonce}.jsonl",
        std::process::id()
    ));
    let plugin_start_capture = std::env::temp_dir().join(format!(
        "ccb-gateway-plugin-restart-starts-{}-{nonce}.jsonl",
        std::process::id()
    ));
    let plugin_exit_marker = std::env::temp_dir().join(format!(
        "ccb-gateway-plugin-restart-exit-{}-{nonce}.marker",
        std::process::id()
    ));
    let config_text = format!(
        r#"
bridge_id = "bridge-plugin-restart"
poll_interval_ms = 5
flush_interval_ms = 10
database_path = "{db_path}"
mcp_listen = "127.0.0.1:0"

[[adapters]]
adapter_id = "fixture"
command = "{fixture}"
args = [
    "--adapter-id", "fixture",
    "--rooms", "fixture:room/1,fixture:room/2",
    "--inbound-room", "fixture:room/1",
    "--sender-id", "alice",
    "--text", "/fixture-echo after restart",
    "--ingest-delay-ms", "1200",
    "--capture", "{adapter_capture}"
]
startup_timeout_secs = 5
deliver_timeout_secs = 5

[[plugins]]
plugin_id = "official.permission"
command = "{plugin_bin}"
args = [
    "--plugin-id", "official.permission",
    "--capture", "{plugin_capture}",
    "--start-capture", "{plugin_start_capture}",
    "--exit-once-after-ms", "50",
    "--exit-once-marker", "{plugin_exit_marker}"
]
startup_timeout_secs = 5
request_timeout_secs = 5

[[merged_rooms]]
id = "M"
rooms = ["fixture:room/1", "fixture:room/2"]
"#,
        db_path = db_path.display(),
        fixture = fixture,
        adapter_capture = adapter_capture.display(),
        plugin_bin = plugin_bin,
        plugin_capture = plugin_capture.display(),
        plugin_start_capture = plugin_start_capture.display(),
        plugin_exit_marker = plugin_exit_marker.display(),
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
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        gateway.tick(Duration::from_millis(10)).unwrap();
        let starts = std::fs::read_to_string(&plugin_start_capture).unwrap_or_default();
        let starts = starts
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count();
        let adapter_text = std::fs::read_to_string(&adapter_capture).unwrap_or_default();
        let replied = adapter_text
            .lines()
            .filter_map(|line| {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    serde_json::from_str::<Value>(trimmed).ok()
                }
            })
            .any(|record| {
                record["request"]["speaker"] == "tool:fixture"
                    && record["request"]["content"]["text"] == "echo:after restart"
            });
        if starts >= 2 && replied {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for plugin restart and command reply"
        );
    }
    let plugin_log = std::fs::read_to_string(&plugin_capture).unwrap();
    assert!(
        plugin_log
            .lines()
            .any(|line| line.contains("\"handler\":\"echo\"")),
        "{plugin_log}"
    );
    gateway.shutdown();
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&adapter_capture);
    let _ = std::fs::remove_file(&plugin_capture);
    let _ = std::fs::remove_file(&plugin_start_capture);
    let _ = std::fs::remove_file(&plugin_exit_marker);
}

#[test]
fn external_plugin_duplicate_command_fails_gateway_startup() {
    let plugin_bin = debug_binary("ccb-plugin-fixture");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!(
        "ccb-gateway-dup-command-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let config_text = format!(
        r#"
bridge_id = "bridge-dup"
database_path = "{db_path}"
mcp_listen = "127.0.0.1:0"

[[plugins]]
plugin_id = "first.plugin"
command = "{plugin_bin}"
args = ["--plugin-id", "first.plugin", "--omit-tools"]

[[plugins]]
plugin_id = "second.plugin"
command = "{plugin_bin}"
args = ["--plugin-id", "second.plugin", "--omit-tools"]
"#,
        db_path = db_path.display(),
        plugin_bin = plugin_bin,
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
        Ok(_) => panic!("duplicate plugin commands must fail startup"),
        Err(error) => error,
    };
    assert!(error.contains("duplicate command interceptor"), "{error}");
    let _ = std::fs::remove_file(&db_path);
}

#[test]
fn external_adapter_room_update_is_limited_to_owned_rooms() {
    let fixture = debug_binary("ccb-adapter-fixture");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!(
        "ccb-gateway-room-update-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let config_text = format!(
        r#"
bridge_id = "bridge-room-update"
database_path = "{db_path}"
mcp_listen = "127.0.0.1:0"

[[adapters]]
adapter_id = "owner"
command = "{fixture}"
args = [
    "--adapter-id", "owner",
    "--rooms", "owner:room/1",
    "--update-room", "owner:room/1=Owned Room"
]
startup_timeout_secs = 5
deliver_timeout_secs = 5

[[adapters]]
adapter_id = "intruder"
command = "{fixture}"
args = [
    "--adapter-id", "intruder",
    "--rooms", "intruder:room/1",
    "--update-room", "owner:room/1=Hijacked",
    "--update-room", "intruder:room/1=Intruder Room"
]
startup_timeout_secs = 5
deliver_timeout_secs = 5
"#,
        db_path = db_path.display(),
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
    let mut gateway = Gateway::new(config, &bootstrap).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        gateway.tick(Duration::from_millis(10)).unwrap();
        let repo = gateway.runtime().bridge().repository();
        let owner_name = repo
            .get_room(&RoomId::new("owner:room/1"))
            .and_then(|room| room.name);
        let intruder_name = repo
            .get_room(&RoomId::new("intruder:room/1"))
            .and_then(|room| room.name);
        if owner_name.as_deref() == Some("Owned Room")
            && intruder_name.as_deref() == Some("Intruder Room")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for room profile updates"
        );
    }
    let repo = gateway.runtime().bridge().repository();
    assert_eq!(
        repo.get_room(&RoomId::new("owner:room/1"))
            .unwrap()
            .name
            .as_deref(),
        Some("Owned Room")
    );
    assert_eq!(
        repo.get_room(&RoomId::new("intruder:room/1"))
            .unwrap()
            .name
            .as_deref(),
        Some("Intruder Room")
    );
    gateway.shutdown();
    let _ = std::fs::remove_file(&db_path);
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
    let config_text = format!(
        r#"
bridge_id = "bridge-bad-version"
database_path = "{db_path}"
mcp_listen = "127.0.0.1:0"

[[adapters]]
adapter_id = "bad"
command = "{fixture}"
args = ["--adapter-id", "bad", "--register-version", "999"]
"#,
        db_path = db_path.display(),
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
}

#[test]
fn onebot_mention_all_policy_skips_ordinary_and_delivers_at_all() {
    let onebot_bin = debug_binary("ccb-adapter-onebot");
    let server = fake_onebot_events(vec![
        json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 100,
            "user_id": 456,
            "self_id": 999,
            "message_id": 101,
            "message": [{"type": "text", "data": {"text": "ordinary"}}]
        }),
        json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 100,
            "user_id": 456,
            "self_id": 999,
            "message_id": 102,
            "message": [
                {"type": "at", "data": {"qq": "all"}},
                {"type": "text", "data": {"text": " notice"}}
            ]
        }),
    ]);

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!(
        "ccb-gateway-policy-core-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let state_db_path = std::env::temp_dir().join(format!(
        "ccb-gateway-policy-state-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let policy = std::process::Command::new(&onebot_bin)
        .args([
            "--state-db",
            &state_db_path.to_string_lossy(),
            "--set-policy",
            "qq:group/200=mention_all_only",
        ])
        .output()
        .unwrap();
    assert!(
        policy.status.success(),
        "{}",
        String::from_utf8_lossy(&policy.stderr)
    );

    let config_text = format!(
        r#"
bridge_id = "bridge-policy"
poll_interval_ms = 5
flush_interval_ms = 10
database_path = "{db_path}"
mcp_listen = "127.0.0.1:0"

[[rooms]]
id = "qq:group/100"
adapter_id = "qq"

[[rooms]]
id = "qq:group/200"
adapter_id = "qq"

[[merged_rooms]]
id = "M"
rooms = ["qq:group/100", "qq:group/200"]

[[adapters]]
adapter_id = "qq"
command = "{onebot_bin}"
args = [
    "--adapter-id", "qq",
    "--account", "qq",
    "--url", "{url}",
    "--rooms", "qq:group/100,qq:group/200",
    "--state-db", "{state_db}",
    "--no-avatars"
]
startup_timeout_secs = 5
deliver_timeout_secs = 5
"#,
        db_path = db_path.display(),
        onebot_bin = onebot_bin,
        url = server.url,
        state_db = state_db_path.display(),
    );
    let config = GatewayConfig::from_toml_str(&config_text).unwrap();
    let bootstrap = BootstrapConfig::from_toml_str("[permission]\nmode = \"wide\"").unwrap();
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
            "timed out waiting for @all delivery action; deliveries={:?}",
            gateway.runtime().bridge().repository().all_deliveries()
        );
    };
    assert_eq!(action["action"], "send_group_msg");
    assert_eq!(action["params"]["group_id"], "200");
    assert_eq!(
        action["params"]["message"],
        json!([{
            "type": "text",
            "data": {"text": "[Group 100(qq:group/100)/Alice Card(456)]"}
        }])
    );
    let body_action = loop {
        gateway.tick(Duration::from_millis(20)).unwrap();
        match server.actions.try_recv() {
            Ok(action) => break action,
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                panic!("fake onebot closed without body action")
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for @all body delivery action"
        );
    };
    assert_eq!(body_action["action"], "send_group_msg");
    assert_eq!(body_action["params"]["group_id"], "200");
    assert_eq!(
        body_action["params"]["message"],
        json!([
            {"type": "at", "data": {"qq": "all"}},
            {"type": "text", "data": {"text": " notice"}}
        ])
    );

    let deliveries = loop {
        gateway.tick(Duration::from_millis(20)).unwrap();
        let deliveries = gateway.runtime().bridge().repository().all_deliveries();
        if deliveries.len() == 2
            && deliveries
                .iter()
                .all(|delivery| delivery.status != DeliveryStatus::Pending)
        {
            break deliveries;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for settled deliveries: {deliveries:?}"
        );
    };
    let ordinary = deliveries
        .iter()
        .find(|delivery| delivery.skip_reason.is_some())
        .unwrap_or_else(|| panic!("missing skipped delivery: {deliveries:?}"));
    assert_eq!(ordinary.target_room_id.as_str(), "qq:group/200");
    assert_eq!(ordinary.status, DeliveryStatus::Skipped);
    assert_eq!(
        ordinary.skip_reason.as_deref(),
        Some("room policy mention_all_only: message does not mention @all")
    );
    assert!(ordinary.native_ids().is_empty());
    let mentioned = deliveries
        .iter()
        .find(|delivery| delivery.status == DeliveryStatus::Sent)
        .unwrap_or_else(|| panic!("missing sent delivery: {deliveries:?}"));
    assert_eq!(mentioned.target_room_id.as_str(), "qq:group/200");
    assert_eq!(mentioned.native_ids(), vec!["outbound-2", "outbound-1"]);
    assert_eq!(mentioned.skip_reason, None);

    let repo = gateway.runtime().bridge().repository();
    let origin = RoomId::new("qq:group/100");
    let ordinary_id = repo
        .message_by_native(&origin, "101")
        .expect("ordinary inbound message persisted");
    let ordinary_message = repo.get_message(&ordinary_id).unwrap();
    assert_eq!(ordinary_message.content["text"], "ordinary");
    assert_eq!(repo.projections_for_message(&ordinary_id).len(), 1);
    let mentioned_id = repo
        .message_by_native(&origin, "102")
        .expect("at-all inbound message persisted");
    let mentioned_message = repo.get_message(&mentioned_id).unwrap();
    assert_eq!(mentioned_message.content["text"], " notice");
    assert_eq!(
        mentioned_message.content["segments"],
        json!([
            {"type": "at", "target": "", "all": true},
            {"type": "text", "text": " notice"}
        ])
    );
    assert_eq!(repo.projections_for_message(&mentioned_id).len(), 1);

    gateway.shutdown();
    server.join.join().unwrap();
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&state_db_path);
}

#[test]
fn runtime_config_hot_reload_updates_topology_permission_and_adapters() {
    use ccb_proto::room::{AdapterConnectionConfig, AdapterRoomConfig};
    let fixture = debug_binary("ccb-adapter-fixture");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!(
        "ccb-gateway-reload-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let reload_capture = std::env::temp_dir().join(format!(
        "ccb-gateway-reload-capture-{}-{nonce}.jsonl",
        std::process::id()
    ));
    let config_text = format!(
        r#"
bridge_id = "bridge-reload"
config_mode = "managed"
poll_interval_ms = 5
flush_interval_ms = 10
database_path = "{db_path}"
mcp_listen = "127.0.0.1:0"

[[adapter_connections]]
id = "fixture-main"
adapter_id = "fixture"
settings = {{ version = 1 }}

[[adapter_rooms]]
room_id = "fixture:room/1"
adapter_id = "fixture"
connection_id = "fixture-main"
settings = {{}}

[[rooms]]
id = "fixture:room/1"
adapter_id = "fixture"

[[adapters]]
adapter_id = "fixture"
command = "{fixture}"
args = [
    "--adapter-id", "fixture",
    "--rooms", "fixture:room/1,fixture:room/2",
    "--reload-rooms", "fixture:room/3",
    "--reload-capture", "{reload_capture}"
]
startup_timeout_secs = 5
deliver_timeout_secs = 5

[[merged_rooms]]
id = "M1"
rooms = ["fixture:room/1", "fixture:room/2"]
"#,
        db_path = db_path.display(),
        fixture = fixture,
        reload_capture = reload_capture.display(),
    );
    let config = GatewayConfig::from_toml_str(&config_text).unwrap();
    let bootstrap = BootstrapConfig::from_toml_str(
        r#"
[permission]
mode = "strict"
strict = { allowlist = ["s"] }
"#,
    )
    .unwrap();
    let mut gateway = Gateway::new(config.clone(), &bootstrap).unwrap();

    let mut updated = config.clone();
    updated.adapter_connections = vec![AdapterConnectionConfig {
        id: "fixture-main".into(),
        adapter_id: "fixture".into(),
        settings: json!({"version": 2}),
    }];
    updated.adapter_rooms = Vec::<AdapterRoomConfig>::new();
    updated.rooms = vec![
        ccb_gateway::RoomConfig {
            id: "fixture:room/1".into(),
            adapter_id: "fixture".into(),
            capabilities: Default::default(),
        },
        ccb_gateway::RoomConfig {
            id: "config:room/9".into(),
            adapter_id: "fixture".into(),
            capabilities: Default::default(),
        },
    ];
    updated.merged_rooms = vec![ccb_gateway::MergedRoomConfig {
        id: "M2".into(),
        rooms: vec!["fixture:room/3".into(), "config:room/9".into()],
    }];
    let updated_bootstrap = BootstrapConfig::from_toml_str(
        r#"
[permission]
mode = "strict"
strict = { allowlist = ["r"] }
"#,
    )
    .unwrap();
    {
        let mut store = SqliteStore::open(&db_path).unwrap();
        store
            .set_runtime_config("gateway", &serde_json::to_string(&updated).unwrap())
            .unwrap();
        store
            .replace_adapter_config(&updated.adapter_connections, &updated.adapter_rooms)
            .unwrap();
        store
            .set_runtime_config(
                "permission",
                &serde_json::to_string(&updated_bootstrap.permission).unwrap(),
            )
            .unwrap();
    }

    assert!(gateway.reload_runtime_config().unwrap());
    let repo = gateway.runtime().bridge().repository();
    assert!(repo.get_room(&RoomId::new("fixture:room/1")).is_some());
    assert!(repo.get_room(&RoomId::new("fixture:room/3")).is_some());
    assert!(repo.get_room(&RoomId::new("config:room/9")).is_some());
    assert!(repo.get_room(&RoomId::new("fixture:room/2")).is_none());
    assert!(!repo.merged_room_exists(&ccb_proto::ids::MergedRoomId::new("M1")));
    assert!(repo.merged_room_exists(&ccb_proto::ids::MergedRoomId::new("M2")));
    let members = repo.rooms_in_merged_room(&ccb_proto::ids::MergedRoomId::new("M2"));
    assert!(members.contains(&RoomId::new("fixture:room/3")));
    assert!(members.contains(&RoomId::new("config:room/9")));
    let permission = gateway.runtime().bus().permissions().config();
    assert!(permission.strict.allowlist.contains("r"));
    assert!(!permission.strict.allowlist.contains("s"));
    let reload_log = std::fs::read_to_string(&reload_capture).unwrap_or_default();
    assert_eq!(
        reload_log
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count(),
        1,
        "{reload_log}"
    );
    assert!(!gateway.reload_runtime_config().unwrap());

    gateway.shutdown();
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&reload_capture);
}

#[test]
fn external_adapter_reports_public_avatar_urls_and_gateway_expands_refs() {
    let fixture = debug_binary("ccb-adapter-fixture");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!(
        "ccb-gateway-avatar-url-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let capture_path = std::env::temp_dir().join(format!(
        "ccb-gateway-avatar-url-capture-{}-{nonce}.jsonl",
        std::process::id()
    ));
    let room_avatar_url = "https://p.qlogo.cn/gh/100/100/640";
    let sender_avatar_url = "https://q1.qlogo.cn/g?b=qq&nk=42&s=640";
    let config_text = format!(
        r#"
bridge_id = "bridge-avatar-url"
poll_interval_ms = 5
flush_interval_ms = 10
database_path = "{db_path}"
mcp_listen = "127.0.0.1:0"

[[adapters]]
adapter_id = "fixture"
command = "{fixture}"
args = [
    "--adapter-id", "fixture",
    "--rooms", "fixture:room/1,fixture:room/2",
    "--room-name", "Room One",
    "--room-avatar-url", "{room_avatar_url}",
    "--inbound-room", "fixture:room/1",
    "--sender-id", "alice",
    "--sender-name", "Alice",
    "--sender-avatar-url", "{sender_avatar_url}",
    "--text", "hello avatar url",
    "--capture", "{capture}"
]
startup_timeout_secs = 5
deliver_timeout_secs = 5

[[merged_rooms]]
id = "M"
rooms = ["fixture:room/1", "fixture:room/2"]
"#,
        db_path = db_path.display(),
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
            "timed out waiting for avatar url delivery"
        );
    };
    assert_eq!(record["request"]["target_room_id"], "fixture:room/2");
    assert_eq!(
        record["request"]["origin_room_avatar"][0],
        json!({"kind": "public_url", "url": room_avatar_url})
    );
    assert_eq!(
        record["request"]["sender_avatar"][0],
        json!({"kind": "public_url", "url": sender_avatar_url})
    );
    gateway.shutdown();
    let store = SqliteStore::open(&db_path).unwrap();
    for url in [room_avatar_url, sender_avatar_url] {
        let hash = ccb_core::profile::sha256_hex(url.as_bytes());
        assert_eq!(store.get_avatar_url(&hash).unwrap().url, url);
    }
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&capture_path);
}

#[test]
fn external_adapter_fetches_avatar_blob_during_delivery() {
    let fixture = debug_binary("ccb-adapter-fixture");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!(
        "ccb-gateway-avatar-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let capture_path = std::env::temp_dir().join(format!(
        "ccb-gateway-avatar-capture-{}-{nonce}.jsonl",
        std::process::id()
    ));
    let avatar_base64 = "aGVsbG8tYQ==";
    let avatar_hash = "07173551b133c20f9a2f28b8c47fd713d131fd578644123e5d5e7b48eb6e847e";
    let config_text = format!(
        r#"
bridge_id = "bridge-avatar"
poll_interval_ms = 5
flush_interval_ms = 10
database_path = "{db_path}"
mcp_listen = "127.0.0.1:0"

[[adapters]]
adapter_id = "fixture"
command = "{fixture}"
args = [
    "--adapter-id", "fixture",
    "--rooms", "fixture:room/1,fixture:room/2",
    "--inbound-room", "fixture:room/1",
    "--sender-id", "alice",
    "--sender-name", "Alice",
    "--sender-avatar", "{avatar_base64}",
    "--fetch-avatar", "{avatar_hash}",
    "--text", "hello avatar",
    "--capture", "{capture}"
]
startup_timeout_secs = 5
deliver_timeout_secs = 5

[[merged_rooms]]
id = "M"
rooms = ["fixture:room/1", "fixture:room/2"]
"#,
        db_path = db_path.display(),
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
            "timed out waiting for avatar fetch delivery"
        );
    };
    assert_eq!(record["request"]["target_room_id"], "fixture:room/2");
    assert_eq!(record["request"]["sender_avatar"][0]["kind"], "blob");
    assert_eq!(record["request"]["sender_avatar"][0]["hash"], avatar_hash);
    assert_eq!(record["avatar"]["media_type"], "image/png");
    assert_eq!(record["avatar"]["data_base64"], avatar_base64);
    gateway.shutdown();
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&capture_path);
}

struct InteractiveOneBot {
    url: String,
    actions: mpsc::Receiver<Value>,
    events: mpsc::Sender<Value>,
    join: JoinHandle<()>,
}

fn fake_onebot_interactive() -> InteractiveOneBot {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (action_tx, action_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel::<Value>();
    let outbound_counter = Arc::new(AtomicU64::new(1));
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
        let extra_tx = action_tx.clone();
        let extra_counter = Arc::clone(&outbound_counter);
        std::thread::spawn(move || {
            while let Ok((extra, _)) = listener.accept() {
                let tx = extra_tx.clone();
                let counter = Arc::clone(&extra_counter);
                std::thread::spawn(move || serve_extra_onebot_connection(extra, tx, counter));
            }
        });
        stream
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        loop {
            while let Ok(event) = event_rx.try_recv() {
                server_send_text(&mut stream, &event.to_string());
            }
            match stream.peek(&mut [0u8; 1]) {
                Ok(0) => break,
                Ok(_) => {
                    let Some(text) = try_server_read_text(&mut stream) else {
                        continue;
                    };
                    let action: Value = serde_json::from_str(&text).unwrap();
                    let data = match action["action"].as_str() {
                        Some("get_group_info") => {
                            let group_id = action["params"]["group_id"]
                                .as_str()
                                .map(str::to_string)
                                .or_else(|| {
                                    action["params"]["group_id"]
                                        .as_u64()
                                        .map(|id| id.to_string())
                                })
                                .unwrap_or_default();
                            json!({"group_name": format!("Group {group_id}")})
                        }
                        Some("get_group_member_info") => {
                            json!({"nickname": "Alice", "card": "Alice Card"})
                        }
                        Some("get_stranger_info") => json!({"nickname": "Alice"}),
                        _ => json!({"message_id": next_outbound_message_id(&outbound_counter)}),
                    };
                    let mut reply = json!({"status": "ok", "retcode": 0, "data": data});
                    if let Some(echo) = action.get("echo") {
                        reply["echo"] = echo.clone();
                    }
                    server_send_text(&mut stream, &reply.to_string());
                    if action["action"]
                        .as_str()
                        .is_some_and(|name| name.starts_with("send_"))
                    {
                        let _ = action_tx.send(action);
                    }
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut => {}
                Err(_) => break,
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    InteractiveOneBot {
        url: format!("ws://127.0.0.1:{port}/"),
        actions: action_rx,
        events: event_tx,
        join,
    }
}

fn onebot_group_message(user_id: u64, message_id: u64, text: &str) -> Value {
    json!({
        "post_type": "message",
        "message_type": "group",
        "group_id": 9001,
        "user_id": user_id,
        "self_id": 999,
        "message_id": message_id,
        "message": [{"type": "text", "data": {"text": text}}]
    })
}

fn mcp_call(
    endpoint: &str,
    token: &str,
    room_id: &str,
    sender_id: &str,
    name: &str,
    args: Value,
) -> Value {
    let mut stream = TcpStream::connect(endpoint).unwrap();
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "token": token,
        "method": "tools/call",
        "params": {
            "room_id": room_id,
            "sender_id": sender_id,
            "name": name,
            "args": args,
        }
    });
    stream.write_all(format!("{request}\n").as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut line = String::new();
    use std::io::BufRead;
    std::io::BufReader::new(&mut stream)
        .read_line(&mut line)
        .unwrap();
    serde_json::from_str::<Value>(line.trim()).unwrap()
}

#[test]
fn official_permission_chat_and_su_approval_real_process_e2e() {
    let onebot_bin = debug_binary("ccb-adapter-onebot");
    let acp_adapter_bin = debug_binary("ccb-adapter-agent-acp");
    let fake_acp = debug_binary("ccb-fake-acp");
    let mcp_binary = debug_binary("ccb-mcp-stdio");
    let plugin_bin = debug_binary("ccb-plugin-official-permission");
    let server = fake_onebot_interactive();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir();
    let db_path = dir.join(format!(
        "ccb-official-gw-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let perm_state = dir.join(format!(
        "ccb-official-perm-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let agent_sessions_path = dir.join(format!(
        "ccb-official-acp-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let agent_config_path = dir.join(format!(
        "ccb-official-acp-{}-{nonce}.toml",
        std::process::id()
    ));

    for args in [
        vec![
            "--state",
            perm_state.to_str().unwrap(),
            "member",
            "set",
            "M",
            "agent:doubao/room-1",
            "doubao",
            "s,u",
        ],
        vec![
            "--state",
            perm_state.to_str().unwrap(),
            "member",
            "set",
            "M",
            "qq:group/9001",
            "222",
            "s",
        ],
    ] {
        let output = Command::new(&plugin_bin).args(&args).output().unwrap();
        assert!(
            output.status.success(),
            "seed permission failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let agent_config = format!(
        r#"
adapter_id = "doubao"
room_id = "agent:doubao/room-1"
sender_id = "doubao"
room_name = "Agent Room"
sender_name = "Doubao"
argv = ["{fake_acp}"]
permission = "allow"
mcp_command = "{mcp_binary}"
session_db_path = "{agent_sessions_path}"
initialize_timeout_secs = 10
session_timeout_secs = 10
prompt_timeout_secs = 20
"#,
        agent_sessions_path = agent_sessions_path.display()
    );
    std::fs::write(&agent_config_path, agent_config).unwrap();
    let config_text = format!(
        r#"
bridge_id = "bridge-official-e2e"
poll_interval_ms = 10
flush_interval_ms = 20
database_path = "{db_path}"

[[rooms]]
id = "qq:group/9001"
adapter_id = "qq"

[[rooms]]
id = "agent:doubao/room-1"
adapter_id = "doubao"

[[merged_rooms]]
id = "M"
rooms = ["qq:group/9001", "agent:doubao/room-1"]

[[adapters]]
adapter_id = "qq"
command = "{onebot_bin}"
args = ["--adapter-id", "qq", "--account", "qq", "--url", "{url}", "--rooms", "qq:group/9001", "--no-avatars"]
startup_timeout_secs = 5
deliver_timeout_secs = 5

[[adapters]]
adapter_id = "doubao"
command = "{acp_adapter_bin}"
args = ["--config", "{agent_config_path}"]
startup_timeout_secs = 5
deliver_timeout_secs = 5

[[plugins]]
plugin_id = "official.permission"
command = "{plugin_bin}"
args = ["--state", "{perm_state}"]
startup_timeout_secs = 5
request_timeout_secs = 5
"#,
        db_path = db_path.display(),
        onebot_bin = onebot_bin,
        url = server.url,
        acp_adapter_bin = acp_adapter_bin,
        agent_config_path = agent_config_path.display(),
        plugin_bin = plugin_bin,
        perm_state = perm_state.display(),
    );
    let config = GatewayConfig::from_toml_str(&config_text).unwrap();
    let bootstrap = BootstrapConfig::from_toml_str(
        r#"
[permission]
mode = "plugin"
authority = "official.permission"
"#,
    )
    .unwrap();
    let mut gateway = Gateway::new(config, &bootstrap).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);

    server
        .events
        .send(onebot_group_message(111, 7001, "/perm help"))
        .unwrap();
    let help_action = loop {
        gateway.tick(Duration::from_millis(10)).unwrap();
        match server.actions.try_recv() {
            Ok(action) => {
                if action.to_string().contains("用法") {
                    break action;
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => panic!("onebot closed"),
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for /perm help reply"
        );
    };
    assert_eq!(help_action["action"], "send_group_msg");
    assert!(help_action.to_string().contains("/perm member set"));

    let endpoint = gateway.mcp_endpoint().to_string();
    let token = gateway.mcp_token().to_string();
    let (mcp_tx, mcp_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let response = mcp_call(
            &endpoint,
            &token,
            "agent:doubao/room-1",
            "doubao",
            "ccb:su",
            json!({
                "target": {"room_id": "qq:group/9001", "sender_id": "222"},
                "action": {
                    "action_type": "ccb:send",
                    "target_kind": "room",
                    "target_id": "qq:group/9001",
                    "args": {"content": ccb_proto::content::text_content("su-approved-e2e")}
                }
            }),
        );
        let _ = mcp_tx.send(response);
    });
    let pending = loop {
        gateway.tick(Duration::from_millis(10)).unwrap();
        match mcp_rx.try_recv() {
            Ok(response) => break response,
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => panic!("mcp caller exited"),
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for ccb:su response"
        );
    };
    assert_eq!(pending["result"]["ok"], true, "{pending}");
    assert_eq!(pending["result"]["value"]["status"], "pending", "{pending}");
    let ticket = pending["result"]["value"]["ticket_id"]
        .as_str()
        .unwrap()
        .to_string();

    server
        .events
        .send(onebot_group_message(
            222,
            7002,
            &format!("/approve {ticket}"),
        ))
        .unwrap();
    let mut delivered = false;
    while Instant::now() < deadline && !delivered {
        gateway.tick(Duration::from_millis(10)).unwrap();
        while let Ok(action) = server.actions.try_recv() {
            if action.to_string().contains("su-approved-e2e") {
                delivered = true;
            }
        }
    }
    assert!(delivered, "approved inner ccb:send was not delivered");

    let journal = gateway.runtime().bus().permissions().journal();
    assert!(
        journal.records().iter().any(|record| {
            record.request.tool == "ccb:send"
                && record.request.effective_sender.room_id.as_str() == "qq:group/9001"
                && record.request.effective_sender.sender_id.as_str() == "222"
                && record.audit.verdict == ccb_proto::permission::Verdict::Allow
        }),
        "{:?}",
        journal.records()
    );
    drop(journal);

    gateway.shutdown();
    server.join.join().unwrap();
    for path in [db_path, perm_state, agent_sessions_path, agent_config_path] {
        let _ = std::fs::remove_file(path);
    }
}
