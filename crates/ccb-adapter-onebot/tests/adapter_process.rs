use ccb_proto::adapter_wire::{ADAPTER_WIRE_VERSION, AdapterToHost, HostToAdapter, WireResult};
use ccb_proto::ids::{MessageId, RoomId};
use ccb_proto::port::{DeliverOutcome, DeliverRequest};
use ccb_proto::profile::SenderProfile;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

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

fn reply_action(action: &Value, message_id: &str) -> Value {
    let data = match action["action"].as_str() {
        Some("get_group_info") => json!({"group_name": "Test Group"}),
        Some("get_group_member_info") => json!({"nickname": "Alice", "card": "Alice Card"}),
        Some("get_stranger_info") => json!({"nickname": "Alice"}),
        _ => json!({"message_id": message_id}),
    };
    let mut reply = json!({"status": "ok", "retcode": 0, "data": data});
    if let Some(echo) = action.get("echo") {
        reply["echo"] = echo.clone();
    }
    reply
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
}

struct ChildIo {
    child: Child,
    stdin: ChildStdin,
    messages: mpsc::Receiver<AdapterToHost>,
}

impl ChildIo {
    fn spawn(url: &str) -> Self {
        Self::spawn_with_state_db(url, None)
    }

    fn spawn_with_state_db(url: &str, state_db: Option<&Path>) -> Self {
        let mut args = vec![
            "--adapter-id".to_string(),
            "qq-test".to_string(),
            "--account".to_string(),
            "qq".to_string(),
            "--url".to_string(),
            url.to_string(),
            "--rooms".to_string(),
            "qq:group/123,qq:private/42".to_string(),
            "--no-avatars".to_string(),
        ];
        if let Some(path) = state_db {
            args.push("--state-db".to_string());
            args.push(path.to_string_lossy().into_owned());
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-onebot"))
            .args(args)
            .env("CCB_ONEBOT_TOKEN", "secret-token")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        Self::from_child(child)
    }

    fn spawn_with_config_db(db: &Path) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-onebot"))
            .arg("--no-avatars")
            .env("CCB_ADAPTER_CONFIG_DB", db)
            .env("CCB_ADAPTER_ID", "qq-test")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        Self::from_child(child)
    }

    fn from_child(mut child: Child) -> Self {
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<AdapterToHost>(trimmed) {
                            Ok(message) => {
                                if tx.send(message).is_err() {
                                    break;
                                }
                            }
                            Err(error) => panic!("invalid adapter message {trimmed}: {error}"),
                        }
                    }
                }
            }
        });
        Self {
            child,
            stdin,
            messages: rx,
        }
    }

    fn send(&mut self, message: &HostToAdapter) {
        writeln!(self.stdin, "{}", serde_json::to_string(message).unwrap()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn recv(&self) -> AdapterToHost {
        self.messages
            .recv_timeout(Duration::from_secs(5))
            .expect("timed out waiting for adapter message")
    }
}

impl Drop for ChildIo {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn standalone_onebot_process_registers_ingests_and_delivers() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (server_tx, server_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_http_request(&mut stream);
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer secret-token"),
            "{request}"
        );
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
        let extra_tx = server_tx.clone();
        std::thread::spawn(move || {
            while let Ok((mut extra, _)) = listener.accept() {
                let tx = extra_tx.clone();
                std::thread::spawn(move || {
                    accept_ws_connection(&mut extra);
                    while let Some(text) = try_server_read_text(&mut extra) {
                        let action: Value = serde_json::from_str(&text).unwrap();
                        let reply = reply_action(&action, "9001");
                        server_send_text(&mut extra, &reply.to_string());
                        if action["action"]
                            .as_str()
                            .is_some_and(|name| name.starts_with("send_"))
                        {
                            let _ = tx.send(action);
                        }
                    }
                });
            }
        });
        server_send_text(
            &mut stream,
            &json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": 123,
                "user_id": 456,
                "self_id": 999,
                "message_id": 77,
                "message": [{"type": "text", "data": {"text": "hello process"}}]
            })
            .to_string(),
        );
        while let Some(text) = try_server_read_text(&mut stream) {
            let action: Value = serde_json::from_str(&text).unwrap();
            let reply = reply_action(&action, "9001");
            server_send_text(&mut stream, &reply.to_string());
            if action["action"]
                .as_str()
                .is_some_and(|name| name.starts_with("send_"))
            {
                let _ = server_tx.send(action);
            }
        }
    });

    let mut io = ChildIo::spawn(&format!("ws://127.0.0.1:{port}/"));

    let register = io.recv();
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
            assert_eq!(adapter_id.as_str(), "qq-test");
            let room_ids: Vec<_> = rooms.iter().map(|room| room.id.as_str()).collect();
            assert_eq!(room_ids, ["qq:group/123", "qq:private/42"]);
            assert!(senders.is_empty());
        }
        other => panic!("expected register, got {other:?}"),
    }

    match io.recv() {
        AdapterToHost::UpdateRoom {
            room_id,
            name,
            avatar,
        } => {
            assert_eq!(room_id.as_str(), "qq:group/123");
            assert_eq!(name.as_deref(), Some("Test Group"));
            assert!(avatar.is_none());
        }
        other => panic!("expected room update, got {other:?}"),
    }
    match io.recv() {
        AdapterToHost::Ingest { envelope, .. } => {
            assert_eq!(envelope.room_id.as_str(), "qq:group/123");
            assert_eq!(envelope.sender_id.as_str(), "456");
            assert_eq!(envelope.content["text"], "hello process");
            assert_eq!(
                envelope.sender_profile,
                Some(SenderProfile {
                    nickname: Some("Alice".into()),
                    card: Some("Alice Card".into()),
                    avatar: None,
                })
            );
        }
        other => panic!("expected ingest, got {other:?}"),
    }

    io.send(&HostToAdapter::Deliver {
        request_id: 10,
        request: DeliverRequest {
            message_id: MessageId::new("m1"),
            target_room_id: RoomId::new("qq:group/123"),
            origin_room_id: RoomId::new("qq:group/1"),
            speaker: "u1".into(),
            content: ccb_proto::content::text_content("hello group"),
            content_sources: Vec::new(),
            origin_room_name: Some("来源群".into()),
            origin_room_avatar: None,
            sender_name: Some("小明".into()),
            sender_avatar: None,
            merged_room_ids: Vec::new(),
            reply_targets: Vec::new(),
        },
    });
    let result = io.recv();
    match result {
        AdapterToHost::DeliverResult { request_id, result } => {
            assert_eq!(request_id, 10);
            assert_eq!(
                result,
                WireResult::Ok {
                    value: DeliverOutcome::Sent {
                        parts: vec![ccb_proto::message::DeliveryPart::new(
                            "9001",
                            ccb_proto::content::MessagePartRef::Body { segments: vec![0] },
                        )]
                    }
                }
            );
        }
        other => panic!("expected deliver result, got {other:?}"),
    }

    let attribution = server_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(attribution["action"], "send_group_msg");
    assert_eq!(attribution["params"]["group_id"], "123");
    assert_eq!(
        attribution["params"]["message"],
        json!([{"type": "text", "data": {"text": "[来源群(qq:group/1)/小明(u1)]"}}])
    );
    let action = server_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(action["action"], "send_group_msg");
    assert_eq!(action["params"]["group_id"], "123");
    assert_eq!(
        action["params"]["message"],
        json!([{"type": "text", "data": {"text": "hello group"}}])
    );

    io.send(&HostToAdapter::Shutdown);
    let status = io.child.wait().unwrap();
    assert!(status.success());
    server.join().unwrap();
}

fn temp_state_db(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ccb-onebot-policy-{label}-{}-{}.sqlite3",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn run_policy_cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_ccb-adapter-onebot"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn policy_cli_persists_room_policy() {
    let state_db = temp_state_db("cli");
    let db_arg = state_db.to_string_lossy().into_owned();

    let set = run_policy_cli(&[
        "--state-db",
        &db_arg,
        "--set-policy",
        "qq:group/123=mention_all_only",
    ]);
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&set.stdout).trim(),
        "qq:group/123=mention_all_only"
    );

    let get = run_policy_cli(&["--state-db", &db_arg, "--get-policy", "qq:group/123"]);
    assert!(
        get.status.success(),
        "{}",
        String::from_utf8_lossy(&get.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&get.stdout).trim(),
        "mention_all_only"
    );

    let default = run_policy_cli(&["--state-db", &db_arg, "--get-policy", "qq:private/42"]);
    assert!(default.status.success());
    assert_eq!(String::from_utf8_lossy(&default.stdout).trim(), "all");

    let bad = run_policy_cli(&[
        "--state-db",
        &db_arg,
        "--set-policy",
        "qq:group/123=everyone",
    ]);
    assert!(!bad.status.success());
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("unsupported delivery policy \"everyone\""),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );

    let _ = std::fs::remove_file(&state_db);
}

#[test]
fn mention_all_policy_skips_without_send_and_allows_at_all() {
    let state_db = temp_state_db("process");
    let db_arg = state_db.to_string_lossy().into_owned();
    let set = run_policy_cli(&[
        "--state-db",
        &db_arg,
        "--set-policy",
        "qq:group/123=mention_all_only",
    ]);
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (action_tx, action_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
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
        let extra_tx = action_tx.clone();
        std::thread::spawn(move || {
            while let Ok((mut extra, _)) = listener.accept() {
                let tx = extra_tx.clone();
                std::thread::spawn(move || {
                    accept_ws_connection(&mut extra);
                    while let Some(text) = try_server_read_text(&mut extra) {
                        let action: Value = serde_json::from_str(&text).unwrap();
                        let reply = reply_action(&action, "9002");
                        server_send_text(&mut extra, &reply.to_string());
                        if action["action"]
                            .as_str()
                            .is_some_and(|name| name.starts_with("send_"))
                        {
                            let _ = tx.send(action);
                        }
                    }
                });
            }
        });
        server_send_text(
            &mut stream,
            &json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": 123,
                "user_id": 456,
                "self_id": 999,
                "message_id": 77,
                "message": [
                    {"type": "at", "data": {"qq": "all"}},
                    {"type": "text", "data": {"text": " notice"}}
                ]
            })
            .to_string(),
        );
        while let Some(text) = try_server_read_text(&mut stream) {
            let action: Value = serde_json::from_str(&text).unwrap();
            let reply = reply_action(&action, "9002");
            server_send_text(&mut stream, &reply.to_string());
            if action["action"]
                .as_str()
                .is_some_and(|name| name.starts_with("send_"))
            {
                let _ = action_tx.send(action);
            }
        }
    });

    let mut io = ChildIo::spawn_with_state_db(&format!("ws://127.0.0.1:{port}/"), Some(&state_db));
    match io.recv() {
        AdapterToHost::Register { .. } => {}
        other => panic!("expected register, got {other:?}"),
    }
    let mut updated_rooms = Vec::new();
    loop {
        match io.recv() {
            AdapterToHost::UpdateRoom { room_id, name, .. } => {
                assert_eq!(name.as_deref(), Some("Test Group"));
                updated_rooms.push(room_id.as_str().to_string());
            }
            AdapterToHost::Ingest { envelope, .. } => {
                assert_eq!(envelope.content["text"], " notice");
                assert_eq!(
                    envelope.content["segments"],
                    json!([
                        {"type": "at", "target": "", "all": true},
                        {"type": "text", "text": " notice"}
                    ])
                );
                break;
            }
            other => panic!("expected room update or ingest, got {other:?}"),
        }
    }
    assert_eq!(updated_rooms, ["qq:group/123"]);

    io.send(&HostToAdapter::Deliver {
        request_id: 10,
        request: DeliverRequest {
            message_id: MessageId::new("m1"),
            target_room_id: RoomId::new("qq:group/123"),
            origin_room_id: RoomId::new("qq:group/1"),
            speaker: "u1".into(),
            content: json!({
                "text": "ordinary",
                "segments": [{"type": "text", "text": "ordinary"}]
            }),
            origin_room_name: None,
            content_sources: Vec::new(),
            origin_room_avatar: None,
            sender_name: None,
            sender_avatar: None,
            merged_room_ids: Vec::new(),
            reply_targets: Vec::new(),
        },
    });
    match io.recv() {
        AdapterToHost::DeliverResult { request_id, result } => {
            assert_eq!(request_id, 10);
            assert_eq!(
                result,
                WireResult::Ok {
                    value: DeliverOutcome::Skipped {
                        reason: "room policy mention_all_only: message does not mention @all"
                            .into()
                    }
                }
            );
        }
        other => panic!("expected deliver result, got {other:?}"),
    }

    io.send(&HostToAdapter::Deliver {
        request_id: 11,
        request: DeliverRequest {
            message_id: MessageId::new("m2"),
            target_room_id: RoomId::new("qq:group/123"),
            origin_room_id: RoomId::new("qq:group/1"),
            speaker: "u1".into(),
            content: json!({
                "text": " notice",
                "segments": [
                    {"type": "at", "target": "", "all": true},
                    {"type": "text", "text": " notice"}
                ]
            }),
            origin_room_name: None,
            content_sources: Vec::new(),
            origin_room_avatar: None,
            sender_name: None,
            sender_avatar: None,
            merged_room_ids: Vec::new(),
            reply_targets: Vec::new(),
        },
    });
    match io.recv() {
        AdapterToHost::DeliverResult { request_id, result } => {
            assert_eq!(request_id, 11);
            assert_eq!(
                result,
                WireResult::Ok {
                    value: DeliverOutcome::Sent {
                        parts: vec![ccb_proto::message::DeliveryPart::new(
                            "9002",
                            ccb_proto::content::MessagePartRef::Body {
                                segments: vec![0, 1]
                            },
                        )]
                    }
                }
            );
        }
        other => panic!("expected deliver result, got {other:?}"),
    }

    let attribution = action_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(attribution["action"], "send_group_msg");
    assert_eq!(attribution["params"]["group_id"], "123");
    assert_eq!(
        attribution["params"]["message"],
        json!([{"type": "text", "data": {"text": "[(qq:group/1)/(u1)]"}}])
    );
    let action = action_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(action["action"], "send_group_msg");
    assert_eq!(action["params"]["group_id"], "123");
    assert_eq!(
        action["params"]["message"],
        json!([
            {"type": "at", "data": {"qq": "all"}},
            {"type": "text", "data": {"text": " notice"}}
        ])
    );

    io.send(&HostToAdapter::Shutdown);
    let status = io.child.wait().unwrap();
    assert!(status.success());
    server.join().unwrap();
    let _ = std::fs::remove_file(&state_db);
}

#[test]
fn database_config_runs_multiple_connections_and_routes_deliveries() {
    use ccb_proto::room::{AdapterConnectionConfig, AdapterRoomConfig};
    use std::collections::BTreeSet;

    fn spawn_server(
        token: &'static str,
        group_id: u64,
        text: &'static str,
    ) -> (String, mpsc::Receiver<Value>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://127.0.0.1:{}/", listener.local_addr().unwrap().port());
        let (action_tx, action_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_http_request(&mut stream);
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains(&format!("authorization: bearer {token}")),
                "{request}"
            );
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
            let extra_tx = action_tx.clone();
            std::thread::spawn(move || {
                while let Ok((mut extra, _)) = listener.accept() {
                    let tx = extra_tx.clone();
                    std::thread::spawn(move || {
                        accept_ws_connection(&mut extra);
                        while let Some(text) = try_server_read_text(&mut extra) {
                            let action: Value = serde_json::from_str(&text).unwrap();
                            let reply = reply_action(&action, &format!("{group_id}001"));
                            server_send_text(&mut extra, &reply.to_string());
                            if action["action"]
                                .as_str()
                                .is_some_and(|name| name.starts_with("send_"))
                            {
                                let _ = tx.send(action);
                            }
                        }
                    });
                }
            });
            server_send_text(
                &mut stream,
                &json!({
                    "post_type": "message",
                    "message_type": "group",
                    "group_id": group_id,
                    "user_id": 456,
                    "self_id": 999,
                    "message_id": group_id * 10,
                    "message": [{"type": "text", "data": {"text": text}}]
                })
                .to_string(),
            );
            while let Some(text) = try_server_read_text(&mut stream) {
                let action: Value = serde_json::from_str(&text).unwrap();
                let reply = reply_action(&action, &format!("{group_id}001"));
                server_send_text(&mut stream, &reply.to_string());
                if action["action"]
                    .as_str()
                    .is_some_and(|name| name.starts_with("send_"))
                {
                    let _ = action_tx.send(action);
                }
            }
        });
        (url, action_rx, handle)
    }

    let db_path = temp_state_db("multi-connection");
    let (url_one, action_rx_one, server_one) = spawn_server("token-one", 1, "from one");
    let (url_two, action_rx_two, server_two) = spawn_server("token-two", 2, "from two");
    let connections = vec![
        AdapterConnectionConfig {
            id: "a-one".into(),
            adapter_id: "qq-test".into(),
            settings: json!({"account": "qq", "url": url_one, "token": "token-one"}),
        },
        AdapterConnectionConfig {
            id: "b-two".into(),
            adapter_id: "qq-test".into(),
            settings: json!({"account": "qq2", "url": url_two, "token": "token-two"}),
        },
    ];
    let rooms = vec![
        AdapterRoomConfig {
            room_id: "qq:group/1".into(),
            adapter_id: "qq-test".into(),
            connection_id: "a-one".into(),
            settings: json!({}),
        },
        AdapterRoomConfig {
            room_id: "qq2:group/2".into(),
            adapter_id: "qq-test".into(),
            connection_id: "b-two".into(),
            settings: json!({}),
        },
    ];
    {
        let mut store = ccb_store::SqliteStore::open(&db_path).unwrap();
        store.replace_adapter_config(&connections, &rooms).unwrap();
    }

    let mut io = ChildIo::spawn_with_config_db(&db_path);
    match io.recv() {
        AdapterToHost::Register { rooms, .. } => {
            let ids = rooms
                .iter()
                .map(|room| room.id.as_str())
                .collect::<Vec<_>>();
            assert_eq!(ids, ["qq:group/1", "qq2:group/2"]);
        }
        other => panic!("expected register, got {other:?}"),
    }
    let mut ingested = BTreeSet::new();
    while ingested.len() < 2 {
        match io.recv() {
            AdapterToHost::Ingest { envelope, .. } => {
                ingested.insert(envelope.room_id.as_str().to_string());
            }
            AdapterToHost::UpdateRoom { .. } | AdapterToHost::Log { .. } => {}
            other => panic!("expected room update or ingest, got {other:?}"),
        }
    }
    assert_eq!(
        ingested,
        BTreeSet::from(["qq:group/1".into(), "qq2:group/2".into()])
    );

    for (request_id, room_id) in [(20, "qq:group/1"), (21, "qq2:group/2")] {
        io.send(&HostToAdapter::Deliver {
            request_id,
            request: DeliverRequest {
                message_id: MessageId::new(format!("m{request_id}")),
                target_room_id: RoomId::new(room_id),
                origin_room_id: RoomId::new("qq:group/9"),
                speaker: "u1".into(),
                content: ccb_proto::content::text_content(format!("hello {room_id}")),
                content_sources: Vec::new(),
                origin_room_name: None,
                origin_room_avatar: None,
                sender_name: None,
                sender_avatar: None,
                merged_room_ids: Vec::new(),
                reply_targets: Vec::new(),
            },
        });
    }
    let mut delivered = BTreeSet::new();
    while delivered.len() < 2 {
        match io.recv() {
            AdapterToHost::DeliverResult { request_id, result } => {
                assert!(matches!(result, WireResult::Ok { .. }), "{result:?}");
                delivered.insert(request_id);
            }
            AdapterToHost::Log { .. } => {}
            other => panic!("expected deliver result, got {other:?}"),
        }
    }
    assert_eq!(delivered, BTreeSet::from([20, 21]));

    let action_one = action_rx_one.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(action_one["action"], "send_group_msg");
    assert_eq!(action_one["params"]["group_id"], "1");
    let body_one = action_rx_one.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(body_one["action"], "send_group_msg");
    assert_eq!(body_one["params"]["group_id"], "1");
    let action_two = action_rx_two.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(action_two["action"], "send_group_msg");
    assert_eq!(action_two["params"]["group_id"], "2");
    let body_two = action_rx_two.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(body_two["action"], "send_group_msg");
    assert_eq!(body_two["params"]["group_id"], "2");

    let reloaded_rooms = vec![
        AdapterRoomConfig {
            room_id: "qq:group/1".into(),
            adapter_id: "qq-test".into(),
            connection_id: "a-one".into(),
            settings: json!({}),
        },
        AdapterRoomConfig {
            room_id: "qq2:group/3".into(),
            adapter_id: "qq-test".into(),
            connection_id: "b-two".into(),
            settings: json!({}),
        },
    ];
    {
        let mut store = ccb_store::SqliteStore::open(&db_path).unwrap();
        store
            .replace_adapter_config(&connections, &reloaded_rooms)
            .unwrap();
    }
    io.send(&HostToAdapter::ReloadConfig { request_id: 99 });
    let registration = loop {
        match io.recv() {
            AdapterToHost::Reloaded { request_id, result } => {
                assert_eq!(request_id, 99);
                match result {
                    WireResult::Ok { value } => break value.registration,
                    WireResult::Err { error } => panic!("reload failed: {error:?}"),
                }
            }
            AdapterToHost::UpdateRoom { .. } | AdapterToHost::Log { .. } => {}
            other => panic!("expected reload result, got {other:?}"),
        }
    };
    assert_eq!(
        registration
            .rooms
            .iter()
            .map(|room| room.id.as_str())
            .collect::<Vec<_>>(),
        ["qq:group/1", "qq2:group/3"]
    );
    io.send(&HostToAdapter::Deliver {
        request_id: 22,
        request: DeliverRequest {
            message_id: MessageId::new("m22"),
            target_room_id: RoomId::new("qq2:group/3"),
            origin_room_id: RoomId::new("qq:group/9"),
            speaker: "u1".into(),
            content: ccb_proto::content::text_content("hello reload"),
            content_sources: Vec::new(),
            origin_room_name: None,
            origin_room_avatar: None,
            sender_name: None,
            sender_avatar: None,
            merged_room_ids: Vec::new(),
            reply_targets: Vec::new(),
        },
    });
    loop {
        match io.recv() {
            AdapterToHost::DeliverResult { request_id, result } => {
                assert_eq!(request_id, 22);
                assert!(matches!(result, WireResult::Ok { .. }), "{result:?}");
                break;
            }
            AdapterToHost::Log { .. } | AdapterToHost::UpdateRoom { .. } => {}
            other => panic!("expected reload delivery result, got {other:?}"),
        }
    }
    let action_reloaded = action_rx_two.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(action_reloaded["action"], "send_group_msg");
    assert_eq!(action_reloaded["params"]["group_id"], "3");
    let body_reloaded = action_rx_two.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(body_reloaded["action"], "send_group_msg");
    assert_eq!(body_reloaded["params"]["group_id"], "3");

    io.send(&HostToAdapter::Shutdown);
    let status = io.child.wait().unwrap();
    assert!(status.success());
    drop(io);
    server_one.join().unwrap();
    server_two.join().unwrap();
    let _ = std::fs::remove_file(&db_path);
}
