use ccb_proto::adapter_wire::{ADAPTER_WIRE_VERSION, AdapterToHost, HostToAdapter, WireResult};
use ccb_proto::ids::{MessageId, RoomId};
use ccb_proto::port::{DeliverOutcome, DeliverRequest};
use ccb_proto::profile::AvatarRef;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn read_request(stream: &mut TcpStream) -> (String, Value) {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 512];
    let header_end = loop {
        let n = stream.read(&mut chunk).unwrap();
        assert!(n > 0, "connection closed before request headers");
        raw.extend_from_slice(&chunk[..n]);
        if let Some(index) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let header_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let content_length = header_text
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while raw.len() < header_end + content_length {
        let n = stream.read(&mut chunk).unwrap();
        assert!(n > 0, "connection closed before request body");
        raw.extend_from_slice(&chunk[..n]);
    }
    let body = serde_json::from_slice(&raw[header_end..header_end + content_length]).unwrap();
    (header_text, body)
}

fn write_response(stream: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).unwrap();
}

fn request(message_id: &str, sender: &str, speaker: &str, avatar_hash: &str) -> DeliverRequest {
    DeliverRequest {
        message_id: MessageId::new(message_id),
        target_room_id: RoomId::new("discord:channel/1"),
        origin_room_id: RoomId::new("qq:group/9"),
        speaker: speaker.to_string(),
        content: json!({"text": "hello"}),
        origin_room_name: Some("Room".into()),
        origin_room_avatar: None,
        sender_name: Some(sender.to_string()),
        sender_avatar: Some(AvatarRef {
            hash: avatar_hash.to_string(),
            media_type: "image/png".into(),
        }),
        merged_room_ids: Vec::new(),
    }
}

#[test]
fn discord_process_posts_per_message_presentation() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (requests_tx, requests_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        for index in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (headers, body) = read_request(&mut stream);
            requests_tx.send((headers, body)).unwrap();
            match index {
                0 => write_response(&mut stream, "200 OK", &json!({"id": "d-msg-1"}).to_string()),
                1 => write_response(&mut stream, "200 OK", &json!({"id": "d-msg-2"}).to_string()),
                _ => write_response(
                    &mut stream,
                    "429 Too Many Requests",
                    &json!({"message": "rate limited"}).to_string(),
                ),
            }
        }
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-discord"))
        .args([
            "--adapter-id",
            "discord",
            "--rooms",
            "discord:channel/1",
            "--avatar-url-template",
            "https://cdn.example/{avatar_hash}",
            "--timeout-ms",
            "5000",
        ])
        .env(
            "CCB_DISCORD_WEBHOOK_URL",
            format!("http://127.0.0.1:{port}/api/webhooks/1/dummy-token"),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let register: AdapterToHost = serde_json::from_str(line.trim()).unwrap();
    match register {
        AdapterToHost::Register {
            version,
            adapter_id,
            rooms,
            ..
        } => {
            assert_eq!(version, ADAPTER_WIRE_VERSION);
            assert_eq!(adapter_id.as_str(), "discord");
            assert_eq!(rooms.len(), 1);
            assert_eq!(rooms[0].id.as_str(), "discord:channel/1");
        }
        other => panic!("expected register, got {other:?}"),
    }

    let requests = [
        request("m-1", "Alice", "1001", "hash-a"),
        request("m-2", "Bob", "1002", "hash-b"),
        request("m-3", "Carol", "1003", "hash-c"),
    ];
    for (index, request) in requests.into_iter().enumerate() {
        let deliver = HostToAdapter::Deliver {
            request_id: index as u64 + 1,
            request,
        };
        writeln!(stdin, "{}", serde_json::to_string(&deliver).unwrap()).unwrap();
        stdin.flush().unwrap();

        line.clear();
        stdout.read_line(&mut line).unwrap();
        let result: AdapterToHost = serde_json::from_str(line.trim()).unwrap();
        match result {
            AdapterToHost::DeliverResult { request_id, result } => {
                assert_eq!(request_id, index as u64 + 1);
                match (index, result) {
                    (0, WireResult::Ok { value }) => {
                        assert_eq!(
                            value,
                            DeliverOutcome::Sent {
                                native_id: "d-msg-1".into()
                            }
                        );
                    }
                    (1, WireResult::Ok { value }) => {
                        assert_eq!(
                            value,
                            DeliverOutcome::Sent {
                                native_id: "d-msg-2".into()
                            }
                        );
                    }
                    (
                        2,
                        WireResult::Ok {
                            value: DeliverOutcome::Failed { error, retryable },
                        },
                    ) => {
                        assert!(
                            error.starts_with("discord webhook HTTP 429"),
                            "unexpected error: {error}"
                        );
                        assert!(retryable);
                    }
                    (_, other) => panic!("unexpected deliver result: {other:?}"),
                }
            }
            other => panic!("expected deliver result, got {other:?}"),
        }
    }

    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&HostToAdapter::Shutdown).unwrap()
    )
    .unwrap();
    assert!(child.wait().unwrap().success());

    let captured: Vec<(String, Value)> = (0..3).map(|_| requests_rx.recv().unwrap()).collect();
    for (headers, _) in &captured {
        let request_line = headers.lines().next().unwrap();
        assert!(
            request_line.starts_with("POST /api/webhooks/1/dummy-token?wait=true HTTP/1.1"),
            "unexpected request line: {request_line}"
        );
    }
    let bodies: Vec<&Value> = captured.iter().map(|(_, body)| body).collect();
    assert_eq!(bodies[0]["username"], "Alice");
    assert_eq!(bodies[1]["username"], "Bob");
    assert_eq!(bodies[2]["username"], "Carol");
    assert_eq!(bodies[0]["avatar_url"], "https://cdn.example/hash-a");
    assert_eq!(bodies[1]["avatar_url"], "https://cdn.example/hash-b");
    assert_eq!(bodies[2]["avatar_url"], "https://cdn.example/hash-c");
    assert_eq!(
        bodies[0]["content"],
        "hello ||[Room(qq:group/9)/Alice(1001)]||"
    );
    assert_eq!(
        bodies[1]["content"],
        "hello ||[Room(qq:group/9)/Bob(1002)]||"
    );
    server.join().unwrap();
}
