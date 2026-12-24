use ccb_proto::adapter_wire::{ADAPTER_WIRE_VERSION, AdapterToHost, HostToAdapter, WireResult};
use ccb_proto::ids::{MessageId, RoomId};
use ccb_proto::port::{DeliverOutcome, DeliverRequest};
use ccb_proto::profile::{AvatarData, AvatarRepresentation, AvatarSet};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn read_raw_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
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
    (
        header_text,
        raw[header_end..header_end + content_length].to_vec(),
    )
}

fn read_request(stream: &mut TcpStream) -> (String, Value) {
    let (headers, body) = read_raw_request(stream);
    (headers, serde_json::from_slice(&body).unwrap())
}

fn serve_requests(
    listener: TcpListener,
    expected: usize,
    responses: Vec<(&'static str, &'static str)>,
) -> std::thread::JoinHandle<Vec<(String, Vec<u8>)>> {
    std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut captured = Vec::new();
        while captured.len() < expected && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let (headers, body) = read_raw_request(&mut stream);
                    let (status, response_body) = responses
                        .get(captured.len())
                        .copied()
                        .unwrap_or(("200 OK", "{}"));
                    write_response(&mut stream, status, response_body);
                    captured.push((headers, body));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept test request: {error}"),
            }
        }
        captured
    })
}

fn deliver_with_avatar(
    stdin: &mut impl Write,
    stdout: &mut impl BufRead,
    request_id: u64,
    request: DeliverRequest,
    avatar_base64: Option<&str>,
) -> (usize, DeliverOutcome) {
    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&HostToAdapter::Deliver {
            request_id,
            request,
        })
        .unwrap()
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut fetches = 0;
    loop {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let message: AdapterToHost = serde_json::from_str(line.trim()).unwrap();
        match message {
            AdapterToHost::FetchAvatar {
                request_id: fetch_id,
                hash: _,
            } => {
                fetches += 1;
                let data_base64 = avatar_base64.expect("unexpected FetchAvatar request");
                let response = HostToAdapter::AvatarBlob {
                    request_id: fetch_id,
                    result: WireResult::Ok {
                        value: AvatarData {
                            media_type: "image/png".into(),
                            data_base64: data_base64.into(),
                        },
                    },
                };
                writeln!(stdin, "{}", serde_json::to_string(&response).unwrap()).unwrap();
                stdin.flush().unwrap();
            }
            AdapterToHost::Log { .. } => {}
            AdapterToHost::DeliverResult {
                request_id: id,
                result,
            } => {
                assert_eq!(id, request_id);
                match result {
                    WireResult::Ok { value } => return (fetches, value),
                    WireResult::Err { error } => panic!("deliver failed: {error:?}"),
                }
            }
            other => panic!("unexpected adapter message: {other:?}"),
        }
    }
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
        content: ccb_proto::content::text_content("hello"),
        content_sources: Vec::new(),
        origin_room_name: Some("Room".into()),
        origin_room_avatar: None,
        sender_name: Some(sender.to_string()),
        sender_avatar: Some(AvatarSet::new(vec![AvatarRepresentation::Blob {
            hash: avatar_hash.to_string(),
            media_type: "image/png".into(),
        }])),
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    }
}

#[test]
fn discord_process_posts_per_message_presentation() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (requests_tx, requests_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        for index in 0..7 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (headers, body) = read_request(&mut stream);
            requests_tx.send((headers, body)).unwrap();
            let (status, response) = match index {
                0 => ("200 OK", json!({"id": "d-attr-1"})),
                1 => ("200 OK", json!({"id": "d-msg-1"})),
                2 => ("200 OK", json!({"id": "d-attr-2"})),
                3 => ("200 OK", json!({"id": "d-msg-2"})),
                4 => ("200 OK", json!({"id": "d-attr-3"})),
                5 => ("429 Too Many Requests", json!({"message": "rate limited"})),
                _ => ("200 OK", json!({"id": "d-err-3"})),
            };
            write_response(&mut stream, status, &response.to_string());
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
                                parts: vec![
                                    ccb_proto::message::DeliveryPart::whole("d-msg-1"),
                                    ccb_proto::message::DeliveryPart::new(
                                        "d-attr-1",
                                        ccb_proto::content::MessagePartRef::Attribution
                                    ),
                                ]
                            }
                        );
                    }
                    (1, WireResult::Ok { value }) => {
                        assert_eq!(
                            value,
                            DeliverOutcome::Sent {
                                parts: vec![
                                    ccb_proto::message::DeliveryPart::whole("d-msg-2"),
                                    ccb_proto::message::DeliveryPart::new(
                                        "d-attr-2",
                                        ccb_proto::content::MessagePartRef::Attribution
                                    ),
                                ]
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

    let captured: Vec<(String, Value)> = (0..7).map(|_| requests_rx.recv().unwrap()).collect();
    for (headers, _) in &captured {
        let request_line = headers.lines().next().unwrap();
        assert!(
            request_line.starts_with("POST /api/webhooks/1/dummy-token?wait=true HTTP/1.1"),
            "unexpected request line: {request_line}"
        );
    }
    let bodies: Vec<&Value> = captured.iter().map(|(_, body)| body).collect();
    assert_eq!(bodies[0]["username"], "Alice");
    assert_eq!(bodies[0]["content"], "||[Room(qq:group/9)/Alice(1001)]||");
    assert_eq!(bodies[1]["username"], "Alice");
    assert_eq!(bodies[1]["content"], "hello");
    assert_eq!(bodies[2]["username"], "Bob");
    assert_eq!(
        bodies[2]["content"],
        "||来源变更：原 [Room(qq:group/9)/Alice(1001)]；现 [Room(qq:group/9)/Bob(1002)]||"
    );
    assert_eq!(bodies[3]["username"], "Bob");
    assert_eq!(bodies[3]["content"], "hello");
    assert_eq!(bodies[4]["username"], "Carol");
    assert_eq!(
        bodies[4]["content"],
        "||来源变更：原 [Room(qq:group/9)/Bob(1002)]；现 [Room(qq:group/9)/Carol(1003)]||"
    );
    assert_eq!(bodies[5]["username"], "Carol");
    assert_eq!(bodies[5]["content"], "hello");
    assert_eq!(bodies[6]["username"], "CCB");
    let notice = bodies[6]["content"].as_str().unwrap();
    assert!(notice.contains("消息投递失败"));
    assert!(notice.contains("Carol"));
    assert!(notice.contains("HTTP 429"));
    for (index, hash) in ["hash-a", "hash-b", "hash-c"].into_iter().enumerate() {
        assert_eq!(
            bodies[index * 2]["avatar_url"],
            format!("https://cdn.example/{hash}")
        );
        assert_eq!(
            bodies[index * 2 + 1]["avatar_url"],
            format!("https://cdn.example/{hash}")
        );
    }
    assert!(bodies[6].get("avatar_url").is_none());
    server.join().unwrap();
}

#[test]
fn discord_process_uses_public_avatar_url_without_fetching_blob() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let mut captured = Vec::new();
        for response_id in ["d-attr-pub", "d-pub"] {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (headers, body) = read_request(&mut stream);
            write_response(
                &mut stream,
                "200 OK",
                &json!({"id": response_id}).to_string(),
            );
            captured.push((headers, body));
        }
        captured
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-discord"))
        .args([
            "--adapter-id",
            "discord",
            "--rooms",
            "discord:channel/1",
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
    assert!(matches!(register, AdapterToHost::Register { .. }));

    let mut req = request("m-pub", "Alice", "1001", "hash-a");
    req.sender_avatar = Some(AvatarSet::new(vec![
        AvatarRepresentation::Blob {
            hash: "hash-a".into(),
            media_type: "image/png".into(),
        },
        AvatarRepresentation::PublicUrl {
            url: "https://q1.qlogo.cn/g?b=qq&nk=1001&s=640".into(),
        },
    ]));
    let (fetches, outcome) = deliver_with_avatar(&mut stdin, &mut stdout, 1, req, None);
    assert_eq!(fetches, 0);
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            parts: vec![
                ccb_proto::message::DeliveryPart::whole("d-pub"),
                ccb_proto::message::DeliveryPart::new(
                    "d-attr-pub",
                    ccb_proto::content::MessagePartRef::Attribution
                ),
            ]
        }
    );

    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&HostToAdapter::Shutdown).unwrap()
    )
    .unwrap();
    assert!(child.wait().unwrap().success());
    let captured = server.join().unwrap();
    assert_eq!(captured.len(), 2);
    for (_headers, body) in &captured {
        assert_eq!(
            body["avatar_url"],
            "https://q1.qlogo.cn/g?b=qq&nk=1001&s=640"
        );
    }
    assert_eq!(
        captured[0].1["content"],
        "||[Room(qq:group/9)/Alice(1001)]||"
    );
    assert_eq!(captured[1].1["content"], "hello");
}

#[test]
fn discord_process_reloads_rooms_and_webhooks_from_database() {
    use ccb_proto::room::{AdapterConnectionConfig, AdapterRoomConfig};

    let listener_one = TcpListener::bind("127.0.0.1:0").unwrap();
    let port_one = listener_one.local_addr().unwrap().port();
    drop(listener_one);
    let listener_two = TcpListener::bind("127.0.0.1:0").unwrap();
    let port_two = listener_two.local_addr().unwrap().port();
    drop(listener_two);
    // Bind before spawning so the ports stay reserved for the test servers.
    let server_one = std::thread::spawn({
        move || {
            let listener = TcpListener::bind(("127.0.0.1", port_one)).unwrap();
            let mut captured = Vec::new();
            for response_id in ["d-attr-1", "d-1"] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let (headers, body) = read_request(&mut stream);
                write_response(
                    &mut stream,
                    "200 OK",
                    &json!({"id": response_id}).to_string(),
                );
                captured.push((headers, body));
            }
            captured
        }
    });
    let server_two = std::thread::spawn(move || {
        let listener = TcpListener::bind(("127.0.0.1", port_two)).unwrap();
        let mut captured = Vec::new();
        for response_id in ["d-attr-2", "d-2"] {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (headers, body) = read_request(&mut stream);
            write_response(
                &mut stream,
                "200 OK",
                &json!({"id": response_id}).to_string(),
            );
            captured.push((headers, body));
        }
        captured
    });

    let db_path = std::env::temp_dir().join(format!(
        "ccb-discord-reload-{}-{}.sqlite3",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let connections = vec![AdapterConnectionConfig {
        id: "discord-main".into(),
        adapter_id: "discord".into(),
        settings: json!({"timeout_ms": 5000}),
    }];
    let initial_rooms = vec![AdapterRoomConfig {
        room_id: "discord:channel/1".into(),
        adapter_id: "discord".into(),
        connection_id: "discord-main".into(),
        settings: json!({"webhook_url": format!("http://127.0.0.1:{port_one}/api/webhooks/1/token")}),
    }];
    {
        let mut store = ccb_store::SqliteStore::open(&db_path).unwrap();
        store
            .replace_adapter_config(&connections, &initial_rooms)
            .unwrap();
    }

    let mut child = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-discord"))
        .env("CCB_ADAPTER_CONFIG_DB", &db_path)
        .env("CCB_ADAPTER_ID", "discord")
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
        AdapterToHost::Register { rooms, .. } => {
            assert_eq!(rooms.len(), 1);
            assert_eq!(rooms[0].id.as_str(), "discord:channel/1");
        }
        other => panic!("expected register, got {other:?}"),
    }

    let mut first = request("m-1", "Alice", "1001", "hash-a");
    first.target_room_id = RoomId::new("discord:channel/1");
    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&HostToAdapter::Deliver {
            request_id: 1,
            request: first,
        })
        .unwrap()
    )
    .unwrap();
    stdin.flush().unwrap();
    line.clear();
    stdout.read_line(&mut line).unwrap();
    let result: AdapterToHost = serde_json::from_str(line.trim()).unwrap();
    match result {
        AdapterToHost::DeliverResult {
            request_id: 1,
            result: WireResult::Ok { value },
        } => assert_eq!(
            value,
            DeliverOutcome::Sent {
                parts: vec![
                    ccb_proto::message::DeliveryPart::whole("d-1"),
                    ccb_proto::message::DeliveryPart::new(
                        "d-attr-1",
                        ccb_proto::content::MessagePartRef::Attribution
                    ),
                ]
            }
        ),
        other => panic!("expected deliver result, got {other:?}"),
    }

    let updated_rooms = vec![AdapterRoomConfig {
        room_id: "discord:channel/2".into(),
        adapter_id: "discord".into(),
        connection_id: "discord-main".into(),
        settings: json!({"webhook_url": format!("http://127.0.0.1:{port_two}/api/webhooks/2/token")}),
    }];
    {
        let mut store = ccb_store::SqliteStore::open(&db_path).unwrap();
        store
            .replace_adapter_config(&connections, &updated_rooms)
            .unwrap();
    }
    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&HostToAdapter::ReloadConfig { request_id: 7 }).unwrap()
    )
    .unwrap();
    stdin.flush().unwrap();
    loop {
        line.clear();
        stdout.read_line(&mut line).unwrap();
        let message: AdapterToHost = serde_json::from_str(line.trim()).unwrap();
        match message {
            AdapterToHost::Reloaded { request_id, result } => {
                assert_eq!(request_id, 7);
                match result {
                    WireResult::Ok { value } => {
                        assert_eq!(
                            value
                                .registration
                                .rooms
                                .iter()
                                .map(|room| room.id.as_str())
                                .collect::<Vec<_>>(),
                            ["discord:channel/2"]
                        );
                        break;
                    }
                    WireResult::Err { error } => panic!("reload failed: {error:?}"),
                }
            }
            AdapterToHost::Log { .. } => {}
            other => panic!("expected reload result, got {other:?}"),
        }
    }

    let mut second = request("m-2", "Bob", "1002", "hash-b");
    second.target_room_id = RoomId::new("discord:channel/2");
    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&HostToAdapter::Deliver {
            request_id: 2,
            request: second,
        })
        .unwrap()
    )
    .unwrap();
    stdin.flush().unwrap();
    line.clear();
    stdout.read_line(&mut line).unwrap();
    let result: AdapterToHost = serde_json::from_str(line.trim()).unwrap();
    match result {
        AdapterToHost::DeliverResult {
            request_id: 2,
            result: WireResult::Ok { value },
        } => assert_eq!(
            value,
            DeliverOutcome::Sent {
                parts: vec![
                    ccb_proto::message::DeliveryPart::whole("d-2"),
                    ccb_proto::message::DeliveryPart::new(
                        "d-attr-2",
                        ccb_proto::content::MessagePartRef::Attribution
                    ),
                ]
            }
        ),
        other => panic!("expected deliver result, got {other:?}"),
    }

    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&HostToAdapter::Shutdown).unwrap()
    )
    .unwrap();
    assert!(child.wait().unwrap().success());

    let captured_one = server_one.join().unwrap();
    assert_eq!(captured_one.len(), 2);
    for (headers_one, _) in &captured_one {
        assert!(
            headers_one
                .lines()
                .next()
                .unwrap()
                .starts_with("POST /api/webhooks/1/token?wait=true HTTP/1.1")
        );
    }
    assert_eq!(captured_one[1].1["username"], "Alice");
    assert_eq!(captured_one[1].1["content"], "hello");
    let captured_two = server_two.join().unwrap();
    assert_eq!(captured_two.len(), 2);
    for (headers_two, _) in &captured_two {
        assert!(
            headers_two
                .lines()
                .next()
                .unwrap()
                .starts_with("POST /api/webhooks/2/token?wait=true HTTP/1.1")
        );
    }
    assert_eq!(captured_two[1].1["username"], "Bob");
    assert_eq!(captured_two[1].1["content"], "hello");
    let _ = std::fs::remove_file(&db_path);
}

fn header_value<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

#[test]
fn discord_process_uploads_avatars_to_r2_and_degrades_on_failure() {
    let webhook_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let webhook_port = webhook_listener.local_addr().unwrap().port();
    let r2_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let r2_port = r2_listener.local_addr().unwrap().port();
    let webhook_server = serve_requests(
        webhook_listener,
        7,
        vec![
            ("200 OK", r#"{"id":"a-1"}"#),
            ("200 OK", r#"{"id":"d-1"}"#),
            ("200 OK", r#"{"id":"a-2"}"#),
            ("200 OK", r#"{"id":"d-2"}"#),
            ("200 OK", r#"{"id":"d-3"}"#),
            ("200 OK", r#"{"id":"a-4"}"#),
            ("200 OK", r#"{"id":"d-4"}"#),
        ],
    );
    let r2_server = serve_requests(
        r2_listener,
        3,
        vec![
            ("200 OK", ""),
            ("500 Internal Server Error", "<Error/>"),
            ("200 OK", ""),
        ],
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-discord"))
        .args([
            "--adapter-id",
            "discord",
            "--rooms",
            "discord:channel/1",
            "--timeout-ms",
            "5000",
        ])
        .env(
            "CCB_DISCORD_WEBHOOK_URL",
            format!("http://127.0.0.1:{webhook_port}/api/webhooks/1/token"),
        )
        .env(
            "CCB_DISCORD_R2_ENDPOINT",
            format!("http://127.0.0.1:{r2_port}"),
        )
        .env("CCB_DISCORD_R2_BUCKET", "media")
        .env(
            "CCB_DISCORD_R2_PUBLIC_BASE_URL",
            "https://cdn.example.test/media/",
        )
        .env("CCB_DISCORD_R2_ACCESS_KEY_ID", "test-access")
        .env("CCB_DISCORD_R2_SECRET_ACCESS_KEY", "test-secret")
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
    assert!(matches!(register, AdapterToHost::Register { .. }));

    let deliveries = [
        (
            1,
            request("m-1", "Alice", "1001", "hash-a"),
            Some("aGVsbG8tYQ=="),
            1,
            "d-1",
        ),
        (
            2,
            request("m-2", "Bob", "1002", "hash-b"),
            Some("aGVsbG8tYg=="),
            1,
            "d-2",
        ),
        (
            3,
            request("m-3", "Bob", "1002", "hash-b"),
            Some("aGVsbG8tYg=="),
            1,
            "d-3",
        ),
        (4, request("m-4", "Alice", "1001", "hash-a"), None, 0, "d-4"),
    ];
    for (request_id, request, avatar, expected_fetches, native_id) in deliveries {
        let (fetches, outcome) =
            deliver_with_avatar(&mut stdin, &mut stdout, request_id, request, avatar);
        assert_eq!(fetches, expected_fetches);
        let expected_parts = if request_id == 3 {
            vec![ccb_proto::message::DeliveryPart::whole(native_id)]
        } else {
            vec![
                ccb_proto::message::DeliveryPart::whole(native_id),
                ccb_proto::message::DeliveryPart::new(
                    format!("a-{request_id}"),
                    ccb_proto::content::MessagePartRef::Attribution,
                ),
            ]
        };
        assert_eq!(
            outcome,
            DeliverOutcome::Sent {
                parts: expected_parts
            }
        );
    }

    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&HostToAdapter::Shutdown).unwrap()
    )
    .unwrap();
    assert!(child.wait().unwrap().success());

    let webhooks = webhook_server.join().unwrap();
    assert_eq!(webhooks.len(), 7);
    let bodies: Vec<Value> = webhooks
        .iter()
        .map(|(_, body)| serde_json::from_slice(body).unwrap())
        .collect();
    assert!(bodies[0]["content"].as_str().unwrap().starts_with("||"));
    assert_eq!(bodies[1]["content"], "hello");
    assert!(bodies[2]["content"].as_str().unwrap().starts_with("||"));
    assert!(
        bodies[2]["content"]
            .as_str()
            .unwrap()
            .contains("来源变更：原 ")
    );
    assert_eq!(bodies[3]["content"], "hello");
    assert_eq!(bodies[4]["content"], "hello");
    assert!(bodies[5]["content"].as_str().unwrap().starts_with("||"));
    assert!(
        bodies[5]["content"]
            .as_str()
            .unwrap()
            .contains("来源变更：原 ")
    );
    assert_eq!(bodies[6]["content"], "hello");
    assert_eq!(
        bodies[0]["avatar_url"],
        "https://cdn.example.test/media/avatars/hash-a"
    );
    assert_eq!(
        bodies[1]["avatar_url"],
        "https://cdn.example.test/media/avatars/hash-a"
    );
    assert!(bodies[2].get("avatar_url").is_none());
    assert!(bodies[3].get("avatar_url").is_none());
    assert_eq!(
        bodies[4]["avatar_url"],
        "https://cdn.example.test/media/avatars/hash-b"
    );
    assert_eq!(
        bodies[5]["avatar_url"],
        "https://cdn.example.test/media/avatars/hash-a"
    );
    assert_eq!(
        bodies[6]["avatar_url"],
        "https://cdn.example.test/media/avatars/hash-a"
    );

    let uploads = r2_server.join().unwrap();
    assert_eq!(uploads.len(), 3);
    for (index, (headers, body)) in uploads.iter().enumerate() {
        let (hash, expected_body) = if index == 1 || index == 2 {
            ("hash-b", b"hello-b".as_slice())
        } else {
            ("hash-a", b"hello-a".as_slice())
        };
        assert!(
            headers
                .lines()
                .next()
                .unwrap()
                .starts_with(&format!("PUT /media/avatars/{hash} HTTP/1.1"))
        );
        assert_eq!(header_value(headers, "content-type"), Some("image/png"));
        assert_eq!(body.as_slice(), expected_body);
        let amz_date = header_value(headers, "x-amz-date").unwrap();
        assert_eq!(amz_date.len(), 16);
        assert!(amz_date.ends_with('Z'));
        let authorization = header_value(headers, "authorization").unwrap();
        assert!(authorization.starts_with("AWS4-HMAC-SHA256 Credential=test-access/"));
        assert!(authorization.contains("/auto/s3/aws4_request, "));
        assert!(
            authorization
                .contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=")
        );
        let payload_hash = header_value(headers, "x-amz-content-sha256").unwrap();
        assert_eq!(payload_hash.len(), 64);
    }
}

#[test]
fn discord_process_downloads_images_and_uploads_multipart_attachments() {
    let png: &[u8] = b"\x89PNG\r\n\x1a\nccb-fake-png-payload";
    let image_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let image_port = image_listener.local_addr().unwrap().port();
    let webhook_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let webhook_port = webhook_listener.local_addr().unwrap().port();

    let image_server = std::thread::spawn(move || {
        let (mut stream, _) = image_listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (headers, _) = read_raw_request(&mut stream);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            png.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
        stream.write_all(png).unwrap();
        headers
    });
    let webhook_server = std::thread::spawn(move || {
        let mut captured = Vec::new();
        for response_id in ["d-attr-img", "d-img-1"] {
            let (mut stream, _) = webhook_listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (headers, body) = read_raw_request(&mut stream);
            write_response(
                &mut stream,
                "200 OK",
                &json!({"id": response_id}).to_string(),
            );
            captured.push((headers, body));
        }
        captured
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-discord"))
        .args([
            "--adapter-id",
            "discord",
            "--rooms",
            "discord:channel/1",
            "--timeout-ms",
            "5000",
        ])
        .env(
            "CCB_DISCORD_WEBHOOK_URL",
            format!("http://127.0.0.1:{webhook_port}/api/webhooks/1/dummy-token"),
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
    assert!(matches!(register, AdapterToHost::Register { .. }));

    let mut req = request("m-img", "Alice", "1001", "hash-a");
    req.sender_avatar = None;
    req.content = json!({
        "text": "看图",
        "segments": [
            {"type": "text", "text": "看图 "},
            {
                "type": "image",
                "url": format!("http://127.0.0.1:{image_port}/cat.png"),
                "name": "cat.png",
                "mime": "image/png"
            }
        ]
    });
    let (fetches, outcome) = deliver_with_avatar(&mut stdin, &mut stdout, 1, req, None);
    assert_eq!(fetches, 0);
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            parts: vec![
                ccb_proto::message::DeliveryPart::whole("d-img-1"),
                ccb_proto::message::DeliveryPart::new(
                    "d-attr-img",
                    ccb_proto::content::MessagePartRef::Attribution
                ),
            ]
        }
    );
    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&HostToAdapter::Shutdown).unwrap()
    )
    .unwrap();
    assert!(child.wait().unwrap().success());

    let image_headers = image_server.join().unwrap();
    assert!(
        image_headers.starts_with("GET /cat.png HTTP/1.1"),
        "unexpected image request: {image_headers}"
    );
    let captured = webhook_server.join().unwrap();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        header_value(&captured[0].0, "content-type"),
        Some("application/json")
    );
    let attr: Value = serde_json::from_slice(&captured[0].1).unwrap();
    assert_eq!(attr["content"], "||[Room(qq:group/9)/Alice(1001)]||");
    let (headers, body) = &captured[1];
    let content_type = header_value(headers, "content-type").unwrap_or_default();
    assert!(
        content_type.starts_with("multipart/form-data; boundary="),
        "unexpected content-type: {content_type}"
    );
    let text = String::from_utf8_lossy(body);
    assert!(text.contains("Content-Disposition: form-data; name=\"payload_json\""));
    assert!(text.contains("\"attachments\":[{\"filename\":\"cat.png\",\"id\":0}]"));
    assert!(!text.contains("\"embeds\""));
    assert!(
        text.contains("Content-Disposition: form-data; name=\"files[0]\"; filename=\"cat.png\"")
    );
    assert!(text.contains("Content-Type: image/png"));
    assert!(text.contains("\"content\":\"看图\""));
    assert!(!text.contains("||[Room"));
    assert!(body.windows(png.len()).any(|window| window == png));
}

#[test]
fn discord_process_uploads_local_file_with_text_in_one_message() {
    let payload: &[u8] = b"ccb file delivery test\n";
    let file_path = std::env::temp_dir().join(format!(
        "ccb-discord-process-file-{}.txt",
        std::process::id()
    ));
    std::fs::write(&file_path, payload).unwrap();
    let webhook_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let webhook_port = webhook_listener.local_addr().unwrap().port();
    let webhook_server = std::thread::spawn(move || {
        let mut captured = Vec::new();
        for response_id in ["d-attr-file", "d-file-1"] {
            let (mut stream, _) = webhook_listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (headers, body) = read_raw_request(&mut stream);
            write_response(
                &mut stream,
                "200 OK",
                &json!({"id": response_id}).to_string(),
            );
            captured.push((headers, body));
        }
        captured
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-discord"))
        .args([
            "--adapter-id",
            "discord",
            "--rooms",
            "discord:channel/1",
            "--timeout-ms",
            "5000",
        ])
        .env(
            "CCB_DISCORD_WEBHOOK_URL",
            format!("http://127.0.0.1:{webhook_port}/api/webhooks/1/dummy-token"),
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
    assert!(matches!(register, AdapterToHost::Register { .. }));

    let mut req = request("m-file", "Alice", "1001", "hash-a");
    req.sender_avatar = None;
    req.content = json!({
        "text": "文件来了",
        "segments": [
            {"type": "text", "text": "文件来了"},
            {
                "type": "file",
                "path": file_path.to_str().unwrap(),
                "name": "ccb_test.txt",
                "mime": "text/plain"
            }
        ]
    });
    let (fetches, outcome) = deliver_with_avatar(&mut stdin, &mut stdout, 1, req, None);
    assert_eq!(fetches, 0);
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            parts: vec![
                ccb_proto::message::DeliveryPart::whole("d-file-1"),
                ccb_proto::message::DeliveryPart::new(
                    "d-attr-file",
                    ccb_proto::content::MessagePartRef::Attribution
                ),
            ]
        }
    );
    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&HostToAdapter::Shutdown).unwrap()
    )
    .unwrap();
    assert!(child.wait().unwrap().success());
    let _ = std::fs::remove_file(&file_path);

    let captured = webhook_server.join().unwrap();
    assert_eq!(captured.len(), 2);
    let attr: Value = serde_json::from_slice(&captured[0].1).unwrap();
    assert_eq!(attr["content"], "||[Room(qq:group/9)/Alice(1001)]||");
    let (headers, body) = &captured[1];
    let content_type = header_value(headers, "content-type").unwrap_or_default();
    assert!(
        content_type.starts_with("multipart/form-data; boundary="),
        "unexpected content-type: {content_type}"
    );
    let text = String::from_utf8_lossy(body);
    assert!(text.contains("Content-Disposition: form-data; name=\"payload_json\""));
    assert!(text.contains("\"attachments\":[{\"filename\":\"ccb_test.txt\",\"id\":0}]"));
    assert!(
        text.contains(
            "Content-Disposition: form-data; name=\"files[0]\"; filename=\"ccb_test.txt\""
        )
    );
    assert!(text.contains("Content-Type: text/plain"));
    assert!(text.contains("\"content\":\"文件来了\""));
    assert!(body.windows(payload.len()).any(|window| window == payload));
}

#[test]
fn discord_process_falls_back_to_embed_when_image_download_fails() {
    let image_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let image_port = image_listener.local_addr().unwrap().port();
    let webhook_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let webhook_port = webhook_listener.local_addr().unwrap().port();

    let image_server = std::thread::spawn(move || {
        let (mut stream, _) = image_listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let _ = read_raw_request(&mut stream);
        let body = "not found";
        let response = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
    });
    let webhook_server = std::thread::spawn(move || {
        let mut captured = Vec::new();
        for response_id in ["d-attr-fallback", "d-img-2"] {
            let (mut stream, _) = webhook_listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (headers, body) = read_request(&mut stream);
            write_response(
                &mut stream,
                "200 OK",
                &json!({"id": response_id}).to_string(),
            );
            captured.push((headers, body));
        }
        captured
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-discord"))
        .args([
            "--adapter-id",
            "discord",
            "--rooms",
            "discord:channel/1",
            "--timeout-ms",
            "5000",
        ])
        .env(
            "CCB_DISCORD_WEBHOOK_URL",
            format!("http://127.0.0.1:{webhook_port}/api/webhooks/1/dummy-token"),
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
    assert!(matches!(register, AdapterToHost::Register { .. }));

    let image_url = format!("http://127.0.0.1:{image_port}/missing.png");
    let mut req = request("m-img-fallback", "Alice", "1001", "hash-a");
    req.sender_avatar = None;
    req.content = json!({
        "text": "",
        "segments": [{"type": "image", "url": image_url}]
    });
    let (fetches, outcome) = deliver_with_avatar(&mut stdin, &mut stdout, 1, req, None);
    assert_eq!(fetches, 0);
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            parts: vec![
                ccb_proto::message::DeliveryPart::whole("d-img-2"),
                ccb_proto::message::DeliveryPart::new(
                    "d-attr-fallback",
                    ccb_proto::content::MessagePartRef::Attribution
                ),
            ]
        }
    );
    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&HostToAdapter::Shutdown).unwrap()
    )
    .unwrap();
    assert!(child.wait().unwrap().success());

    image_server.join().unwrap();
    let captured = webhook_server.join().unwrap();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured[0].1["content"],
        "||[Room(qq:group/9)/Alice(1001)]||"
    );
    let (headers, body) = &captured[1];
    assert_eq!(
        header_value(headers, "content-type"),
        Some("application/json")
    );
    assert_eq!(body["embeds"], json!([{"image": {"url": image_url}}]));
    assert!(body.get("attachments").is_none());
    assert!(body.get("content").is_none());
}
