use ccb_adapter_onebot::client::{OneBotClient, parse_deliver_response};
use ccb_adapter_onebot::event::{
    attribution_text, content_from_onebot, content_to_onebot, content_to_onebot_with_card_mode,
    parse_event, parse_removal_event, send_action_for_room, upload_action_for_room,
};
use ccb_adapter_onebot::relay::{FileRelay, spawn_server};
use ccb_adapter_onebot::ws::{base64_encode, sha1};
use ccb_proto::ids::{MessageId, RoomId};
use ccb_proto::port::{DeliverOutcome, DeliverRequest};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

fn read_http_request(stream: &mut TcpStream) -> String {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        let n = stream.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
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
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    String::from_utf8(payload).unwrap()
}

fn server_read_text_opt(stream: &mut TcpStream) -> Option<String> {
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
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    String::from_utf8(payload).ok()
}

fn server_send_text_opt(stream: &mut TcpStream, text: &str) -> std::io::Result<()> {
    let payload = text.as_bytes();
    let mut frame = vec![0x81];
    if payload.len() < 126 {
        frame.push(payload.len() as u8);
    } else {
        frame.push(126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    stream.write_all(&frame)
}

/// 起一个假 OneBot WS 服务端；返回 URL 与收到的请求头/动作参数通道。
/// 持续处理多条动作（归属消息、正文、文件上传），直到客户端断开。
struct FakeServer {
    url: String,
    headers: mpsc::Receiver<String>,
    actions: mpsc::Receiver<Value>,
}

fn fake_server(respond: impl Fn(&Value) -> Value + Send + 'static) -> FakeServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (header_tx, header_rx) = mpsc::channel();
    let (action_tx, action_rx) = mpsc::channel();
    std::thread::spawn(move || {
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
        header_tx.send(request).unwrap();
        // 主动推一条事件，验证客户端能在动作调用之外读到它。
        server_send_text(
            &mut stream,
            &json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": 123,
                "user_id": 456,
                "self_id": 999,
                "message_id": 77,
                "message": [{"type": "text", "data": {"text": "hello"}}]
            })
            .to_string(),
        );
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        while let Some(text) = server_read_text_opt(&mut stream) {
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                break;
            };
            action_tx.send(value.clone()).unwrap();
            let mut reply = respond(&value);
            if let Some(echo) = value.get("echo") {
                reply["echo"] = echo.clone();
            }
            if server_send_text_opt(&mut stream, &reply.to_string()).is_err() {
                break;
            }
        }
    });
    FakeServer {
        url: format!("ws://127.0.0.1:{port}/"),
        headers: header_rx,
        actions: action_rx,
    }
}

#[test]
fn parse_group_and_private_recall_notices() {
    let group = json!({
        "post_type": "notice",
        "notice_type": "group_recall",
        "group_id": 12345,
        "user_id": 42,
        "operator_id": 42,
        "message_id": 1001
    });
    let parsed = parse_removal_event(&group, "qq").unwrap().unwrap();
    assert_eq!(parsed.room_id.as_str(), "qq:group/12345");
    assert_eq!(parsed.native_message_id, "1001");
    assert_eq!(
        parsed.kind,
        ccb_proto::message::MessageRemovalKind::Recalled
    );

    let private = json!({
        "post_type": "notice",
        "notice_type": "friend_recall",
        "user_id": 42,
        "message_id": "1002"
    });
    let parsed = parse_removal_event(&private, "qq").unwrap().unwrap();
    assert_eq!(parsed.room_id.as_str(), "qq:private/42");
    assert_eq!(parsed.native_message_id, "1002");

    let heartbeat = json!({"post_type": "meta_event", "meta_event_type": "heartbeat"});
    assert!(parse_removal_event(&heartbeat, "qq").unwrap().is_none());
}

#[test]
fn parse_group_and_private_events() {
    let group = json!({
        "post_type": "message",
        "message_type": "group",
        "group_id": 12345,
        "user_id": 42,
        "self_id": 999,
        "message_id": 1001,
        "sender": {"nickname": "Alice", "card": "Alice Card"},
        "message": [
            {"type": "reply", "data": {"id": "999"}},
            {"type": "at", "data": {"qq": "999"}},
            {"type": "text", "data": {"text": " /status hi"}}
        ]
    });
    let parsed = parse_event(&group, "qq").unwrap().unwrap();
    assert_eq!(parsed.envelope.room_id.as_str(), "qq:group/12345");
    assert_eq!(parsed.envelope.sender_id.as_str(), "42");
    assert_eq!(parsed.envelope.native_message_id, "1001");
    assert_eq!(parsed.envelope.reply_to_native_ids, vec!["999".to_string()]);
    assert_eq!(parsed.envelope.content["text"], " /status hi");
    assert_eq!(parsed.envelope.content["segments"][0]["type"], "at");
    assert_eq!(parsed.envelope.content["segments"][1]["type"], "text");
    assert_eq!(
        parsed
            .envelope
            .sender_profile
            .as_ref()
            .and_then(|p| p.display_name()),
        Some("Alice Card")
    );

    let private = json!({
        "post_type": "message",
        "message_type": "private",
        "user_id": 42,
        "self_id": 999,
        "message_id": 1002,
        "sender": {"nickname": "Bob", "card": "Ignored Card"},
        "message": "hello [CQ:at,qq=999]world"
    });
    let parsed = parse_event(&private, "qq2").unwrap().unwrap();
    assert_eq!(parsed.envelope.room_id.as_str(), "qq2:private/42");
    assert_eq!(parsed.envelope.content["text"], "hello world");
    let profile = parsed.envelope.sender_profile.expect("private profile");
    assert_eq!(profile.nickname.as_deref(), Some("Bob"));
    assert_eq!(profile.card, None);

    let blank_card = json!({
        "post_type": "message",
        "message_type": "group",
        "group_id": 12345,
        "user_id": 42,
        "self_id": 999,
        "message_id": 1003,
        "sender": {"nickname": "Alice", "card": "  "},
        "message": "hello"
    });
    let parsed = parse_event(&blank_card, "qq2").unwrap().unwrap();
    let profile = parsed.envelope.sender_profile.expect("group profile");
    assert_eq!(profile.nickname.as_deref(), Some("Alice"));
    assert_eq!(profile.card, None);
    assert_eq!(profile.display_name(), Some("Alice"));

    // 心跳、自己发的消息都不算房间消息
    assert!(
        parse_event(
            &json!({"post_type": "meta_event", "meta_event_type": "heartbeat"}),
            "qq"
        )
        .unwrap()
        .is_none()
    );
    assert!(
        parse_event(
            &json!({"post_type": "message", "message_type": "group", "group_id": 1, "user_id": 999, "self_id": 999, "message_id": 1, "message": "x"}),
            "qq"
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn parse_event_collects_multiple_reply_targets_in_order() {
    let event = json!({
        "post_type": "message",
        "message_type": "group",
        "group_id": 12345,
        "user_id": 42,
        "self_id": 999,
        "message_id": 1004,
        "sender": {"nickname": "Alice"},
        "message": [
            {"type": "reply", "data": {"id": "101"}},
            {"type": "text", "data": {"text": "回复两条"}},
            {"type": "reply", "data": {"id": "102"}},
            {"type": "reply", "data": {"id": "101"}},
            {"type": "reply", "data": {"id": " "}}
        ]
    });
    let parsed = parse_event(&event, "qq").unwrap().unwrap();
    assert_eq!(
        parsed.envelope.reply_to_native_ids,
        vec!["101".to_string(), "102".to_string()]
    );
    assert_eq!(parsed.envelope.content["text"], "回复两条");
    assert_eq!(
        parsed.envelope.content["segments"],
        json!([{"type": "text", "text": "回复两条"}])
    );
}

#[test]
fn content_conversion_roundtrip() {
    let (content, reply) = content_from_onebot(&json!([
        {"type": "text", "data": {"text": "a"}},
        {"type": "image", "data": {"url": "http://x/y.png"}}
    ]));
    assert!(reply.is_empty());
    let converted = content_to_onebot(&content).unwrap();
    assert_eq!(
        converted.segments[0],
        json!({"type": "text", "data": {"text": "a"}})
    );
    assert_eq!(
        converted.segments[1],
        json!({"type": "image", "data": {"file": "http://x/y.png"}})
    );
    assert!(converted.files.is_empty());
    let text_only = content_to_onebot(&ccb_proto::content::text_content("hi")).unwrap();
    assert_eq!(
        text_only.segments,
        vec![json!({"type": "text", "data": {"text": "hi"}})]
    );
    assert!(content_to_onebot(&json!({})).is_err());

    // 规范 file 段拆出来交给上传接口，不混在正文段中。
    let with_file = content_to_onebot(&json!({
        "text": "看文件",
        "segments": [
        {"type": "text", "text": "看文件"},
        {"type": "file", "path": "/tmp/ccb_test.txt", "name": "ccb_test.txt"}
    ]}))
    .unwrap();
    assert_eq!(
        with_file.segments,
        vec![json!({"type": "text", "data": {"text": "看文件"}})]
    );
    assert_eq!(with_file.files.len(), 1);
    assert_eq!(
        with_file.files[0].path.as_deref(),
        Some("/tmp/ccb_test.txt")
    );

    let (inbound, _) = content_from_onebot(&json!([
        {"type": "file", "data": {"url": "https://cdn.example/a.txt", "name": "a.txt", "file_size": "12"}},
        {"type": "file", "data": {"file": "/local/path"}}
    ]));
    assert_eq!(
        inbound["segments"][0],
        json!({"type": "file", "url": "https://cdn.example/a.txt", "name": "a.txt", "size": 12})
    );
    assert_eq!(inbound["segments"][1]["type"], "opaque");
}

#[test]
fn non_http_image_and_foreign_segments_degrade_instead_of_failing() {
    let (content, _) = content_from_onebot(&json!([
        {"type": "image", "data": {"file": "base64://abc"}}
    ]));
    assert_eq!(content["segments"][0]["type"], "opaque");
    assert_eq!(content["segments"][0]["platform"], "qq");
    assert_eq!(
        content_to_onebot(&content).unwrap().segments,
        vec![json!({"type": "image", "data": {"file": "base64://abc"}})]
    );

    let degraded = content_to_onebot(&json!({
        "text": "",
        "segments": [
        {"type": "video", "url": "https://x/v.mp4"},
        {"type": "opaque", "platform": "discord", "payload": {"type": "sticker", "data": {}}}
    ]}))
    .unwrap();
    assert_eq!(
        degraded.segments,
        vec![
            json!({"type": "text", "data": {"text": "[未知消息段: video]"}}),
            json!({"type": "text", "data": {"text": "[discord 消息段: sticker]"}}),
        ]
    );
}

#[test]
fn large_foreign_at_target_degrades_to_text() {
    let converted = content_to_onebot(&json!({
        "text": " ",
        "segments": [
            {"type": "at", "target": "821057795200647229"},
            {"type": "text", "text": " 你好"},
            {"type": "at", "target": "7047694"},
            {"type": "at", "all": true}
        ]
    }))
    .unwrap();
    assert_eq!(
        converted.segments,
        vec![
            json!({"type": "text", "data": {"text": "@821057795200647229"}}),
            json!({"type": "text", "data": {"text": " 你好"}}),
            json!({"type": "at", "data": {"qq": "7047694"}}),
            json!({"type": "at", "data": {"qq": "all"}}),
        ]
    );
}

#[test]
fn send_action_maps_room_ids() {
    let (action, params) = send_action_for_room(&RoomId::new("qq:group/123")).unwrap();
    assert_eq!(action, "send_group_msg");
    assert_eq!(params["group_id"], "123");
    let (action, params) = send_action_for_room(&RoomId::new("qq:private/42")).unwrap();
    assert_eq!(action, "send_private_msg");
    assert_eq!(params["user_id"], "42");
    let (action, params) = upload_action_for_room(&RoomId::new("qq:group/123")).unwrap();
    assert_eq!(action, "upload_group_file");
    assert_eq!(params["group_id"], "123");
    let (action, params) = upload_action_for_room(&RoomId::new("qq:private/42")).unwrap();
    assert_eq!(action, "upload_private_file");
    assert_eq!(params["user_id"], "42");
    assert!(send_action_for_room(&RoomId::new("bad")).is_err());
    assert!(send_action_for_room(&RoomId::new("qq:channel/1")).is_err());
    assert!(upload_action_for_room(&RoomId::new("qq:channel/1")).is_err());
}

#[test]
fn deliver_sends_attribution_and_body_as_separate_actions() {
    let counter = std::sync::atomic::AtomicI64::new(9000);
    let server = fake_server(move |action| {
        assert_eq!(action["action"], "send_group_msg");
        assert_eq!(action["params"]["group_id"], "123");
        let id = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        json!({"status": "ok", "retcode": 0, "data": {"message_id": id}})
    });
    let mut client = OneBotClient::connect(&server.url, Some("secret-token")).unwrap();
    let headers = server.headers.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("authorization: bearer secret-token")
    );

    let outcome = client
        .deliver(
            DeliverRequest {
                message_id: MessageId::new("m1"),
                target_room_id: RoomId::new("qq:group/123"),
                origin_room_id: RoomId::new("qq:group/1"),
                speaker: "u1".into(),
                content: ccb_proto::content::text_content("hello group"),
                content_sources: Vec::new(),
                origin_room_name: None,
                origin_room_avatar: None,
                sender_name: None,
                sender_avatar: None,
                merged_room_ids: Vec::new(),
                reply_targets: Vec::new(),
            },
            Duration::from_secs(2),
            None,
            None,
            ccb_card_render::CardRenderMode::Text,
        )
        .unwrap();
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            parts: vec![
                ccb_proto::message::DeliveryPart::new(
                    "9001",
                    ccb_proto::content::MessagePartRef::Body { segments: vec![0] }
                ),
                ccb_proto::message::DeliveryPart::new(
                    "9000",
                    ccb_proto::content::MessagePartRef::Attribution
                ),
            ]
        }
    );
    let attribution = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        attribution["params"]["message"],
        json!([{"type": "text", "data": {"text": "[(qq:group/1)/(u1)]"}}])
    );
    let body = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        body["params"]["message"],
        json!([{"type": "text", "data": {"text": "hello group"}}])
    );
}

#[test]
fn deliver_sticky_attribution_skips_same_source_and_emits_transition_on_change() {
    let counter = std::sync::atomic::AtomicI64::new(9200);
    let server = fake_server(move |action| {
        assert_eq!(action["action"], "send_group_msg");
        let id = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        json!({"status": "ok", "retcode": 0, "data": {"message_id": id}})
    });
    let mut client = OneBotClient::connect(&server.url, None).unwrap();
    let make =
        |id: &str, room: &str, speaker: &str, sender: Option<&str>, text: &str| DeliverRequest {
            message_id: MessageId::new(id),
            target_room_id: RoomId::new("qq:group/123"),
            origin_room_id: RoomId::new(room),
            speaker: speaker.into(),
            content: ccb_proto::content::text_content(text),
            content_sources: Vec::new(),
            origin_room_name: None,
            origin_room_avatar: None,
            sender_name: sender.map(str::to_string),
            sender_avatar: None,
            merged_room_ids: Vec::new(),
            reply_targets: Vec::new(),
        };
    let deliver = |client: &mut OneBotClient, request: DeliverRequest| {
        client
            .deliver(
                request,
                Duration::from_secs(2),
                None,
                None,
                ccb_card_render::CardRenderMode::Text,
            )
            .unwrap()
    };

    assert!(matches!(
        deliver(&mut client, make("m1", "qq:group/1", "u1", None, "one")),
        DeliverOutcome::Sent { .. }
    ));
    let attr = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        attr["params"]["message"],
        json!([{"type": "text", "data": {"text": "[(qq:group/1)/(u1)]"}}])
    );
    let body = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        body["params"]["message"],
        json!([{"type": "text", "data": {"text": "one"}}])
    );

    assert!(matches!(
        deliver(&mut client, make("m2", "qq:group/1", "u1", None, "two")),
        DeliverOutcome::Sent { .. }
    ));
    let body = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        body["params"]["message"],
        json!([{"type": "text", "data": {"text": "two"}}])
    );
    assert!(
        server
            .actions
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );

    assert!(matches!(
        deliver(
            &mut client,
            make("m3", "qq:group/2", "u2", Some("张三"), "three")
        ),
        DeliverOutcome::Sent { .. }
    ));
    let attr = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        attr["params"]["message"],
        json!([{"type": "text", "data": {"text": "来源变更：原 [(qq:group/1)/(u1)]；现 [(qq:group/2)/张三(u2)]"}}])
    );
    let body = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        body["params"]["message"],
        json!([{"type": "text", "data": {"text": "three"}}])
    );

    assert!(matches!(
        deliver(
            &mut client,
            make("m4", "qq:group/2", "u2", Some("张三"), "four")
        ),
        DeliverOutcome::Sent { .. }
    ));
    let body = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        body["params"]["message"],
        json!([{"type": "text", "data": {"text": "four"}}])
    );
    assert!(
        server
            .actions
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );
}

#[test]
fn deliver_quote_sends_attribution_then_quoted_body_message() {
    let counter = std::sync::atomic::AtomicI64::new(9100);
    let server = fake_server(move |action| {
        assert_eq!(action["action"], "send_group_msg");
        let id = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        json!({"status": "ok", "retcode": 0, "data": {"message_id": id}})
    });
    let mut client = OneBotClient::connect(&server.url, None).unwrap();
    let outcome = client
        .deliver(
            DeliverRequest {
                message_id: MessageId::new("m-quote"),
                target_room_id: RoomId::new("qq:group/123"),
                origin_room_id: RoomId::new("discord:channel/9"),
                speaker: "u1".into(),
                content: json!({
                    "text": "回答",
                    "segments": [
                        {
                            "type": "quote",
                            "message_id": "778899",
                            "sender": "Alice",
                            "text": "原消息"
                        },
                        {"type": "text", "text": "回答"}
                    ]
                }),
                origin_room_name: Some("Discord".into()),
                content_sources: vec![Some(3), Some(4)],
                origin_room_avatar: None,
                sender_name: Some("Alice".into()),
                sender_avatar: None,
                merged_room_ids: Vec::new(),
                reply_targets: Vec::new(),
            },
            Duration::from_secs(2),
            None,
            None,
            ccb_card_render::CardRenderMode::Text,
        )
        .unwrap();
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            parts: vec![
                ccb_proto::message::DeliveryPart::new(
                    "9101",
                    ccb_proto::content::MessagePartRef::Body {
                        segments: vec![3, 4],
                    },
                ),
                ccb_proto::message::DeliveryPart::new(
                    "9100",
                    ccb_proto::content::MessagePartRef::Attribution
                ),
            ]
        }
    );
    let attribution = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        attribution["params"]["message"],
        json!([{"type": "text", "data": {"text": "[Discord(discord:channel/9)/Alice(u1)]"}}])
    );
    let body = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        body["params"]["message"],
        json!([
            {"type": "reply", "data": {"id": "778899"}},
            {"type": "text", "data": {"text": "回答"}}
        ])
    );
}

#[test]
fn deliver_sends_text_body_and_file_upload_as_separate_actions() {
    let path = std::env::temp_dir().join(format!("ccb-onebot-test-{}.txt", std::process::id()));
    std::fs::write(&path, b"CCB file send test").unwrap();
    let counter = std::sync::atomic::AtomicI64::new(100);
    let server = fake_server(move |action| match action["action"].as_str() {
        Some("send_group_msg") => {
            let id = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            json!({"status": "ok", "retcode": 0, "data": {"message_id": id}})
        }
        Some("upload_group_file") => {
            assert_eq!(action["params"]["group_id"], "123");
            json!({"status": "ok", "retcode": 0, "data": {"message_id": 102}})
        }
        other => panic!("unexpected onebot action: {other:?}"),
    });
    let mut client = OneBotClient::connect(&server.url, None).unwrap();
    let outcome = client
        .deliver(
            DeliverRequest {
                message_id: MessageId::new("m-file"),
                target_room_id: RoomId::new("qq:group/123"),
                origin_room_id: RoomId::new("qq:group/1"),
                speaker: "u1".into(),
                content: json!({
                    "text": "看文件 ",
                    "segments": [
                    {"type": "text", "text": "看文件 "},
                    {"type": "file", "path": path.to_string_lossy(), "name": "ccb_test.txt"}
                ]}),
                origin_room_name: Some("来源群".into()),
                content_sources: Vec::new(),
                origin_room_avatar: None,
                sender_name: Some("小明".into()),
                sender_avatar: None,
                merged_room_ids: Vec::new(),
                reply_targets: Vec::new(),
            },
            Duration::from_secs(2),
            None,
            None,
            ccb_card_render::CardRenderMode::Text,
        )
        .unwrap();
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            parts: vec![
                ccb_proto::message::DeliveryPart::new(
                    "101",
                    ccb_proto::content::MessagePartRef::Body { segments: vec![0] }
                ),
                ccb_proto::message::DeliveryPart::new(
                    "100",
                    ccb_proto::content::MessagePartRef::Attribution
                ),
                ccb_proto::message::DeliveryPart::new(
                    "102",
                    ccb_proto::content::MessagePartRef::File { segment: 1 }
                ),
            ]
        }
    );
    let attribution = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        attribution["params"]["message"],
        json!([{"type": "text", "data": {"text": "[来源群(qq:group/1)/小明(u1)]"}}])
    );
    let body = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        body["params"]["message"],
        json!([{"type": "text", "data": {"text": "看文件 "}}])
    );
    let upload = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(upload["action"], "upload_group_file");
    assert_eq!(upload["params"]["group_id"], "123");
    assert_eq!(upload["params"]["file"], path.to_string_lossy().as_ref());
    assert_eq!(upload["params"]["name"], "ccb_test.txt");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn deliver_file_path_with_relay_uploads_accessible_http_url() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temp_dir = std::env::temp_dir().join(format!(
        "ccb-onebot-relay-it-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let path = temp_dir.join("ccb_relay_测试.txt");
    std::fs::write(&path, b"relay over http works").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay_addr = listener.local_addr().unwrap();
    let relay = Arc::new(FileRelay::new(
        temp_dir.join("store"),
        format!("http://{relay_addr}"),
        1024 * 1024,
    ));
    spawn_server(listener, Arc::clone(&relay)).unwrap();

    let server = fake_server(move |action| match action["action"].as_str() {
        Some("send_group_msg") => json!({"status": "ok", "retcode": 0, "data": {"message_id": 21}}),
        Some("upload_group_file") => json!({"status": "ok", "retcode": 0, "data": null}),
        other => panic!("unexpected onebot action: {other:?}"),
    });
    let mut client = OneBotClient::connect(&server.url, None).unwrap();
    let outcome = client
        .deliver(
            DeliverRequest {
                message_id: MessageId::new("m-relay"),
                target_room_id: RoomId::new("qq:group/123"),
                origin_room_id: RoomId::new("qq:group/1"),
                speaker: "u1".into(),
                content: json!({
                    "text": "文件来了",
                    "segments": [
                    {"type": "text", "text": "文件来了"},
                    {"type": "file", "path": path.to_string_lossy(), "name": "ccb_relay_测试.txt"}
                ]}),
                origin_room_name: None,
                content_sources: Vec::new(),
                origin_room_avatar: None,
                sender_name: None,
                sender_avatar: None,
                merged_room_ids: Vec::new(),
                reply_targets: Vec::new(),
            },
            Duration::from_secs(2),
            Some(relay.as_ref()),
            None,
            ccb_card_render::CardRenderMode::Text,
        )
        .unwrap();
    assert!(matches!(outcome, DeliverOutcome::Sent { .. }));

    let _attribution = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    let _body = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    let upload = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(upload["action"], "upload_group_file");
    let url = upload["params"]["file"].as_str().expect("relay URL");
    assert!(url.starts_with(&format!("http://{relay_addr}/f/")), "{url}");
    assert!(!url.contains(&path.to_string_lossy().into_owned()), "{url}");
    assert_eq!(upload["params"]["name"], "ccb_relay_测试.txt");

    let response = ureq::get(url)
        .call()
        .expect("container can GET relayed file");
    let fetched = response.into_body().read_to_string().unwrap();
    assert_eq!(fetched, "relay over http works");

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn deliver_file_only_sends_attribution_and_upload() {
    let path = std::env::temp_dir().join(format!(
        "ccb-onebot-test-file-only-{}.txt",
        std::process::id()
    ));
    std::fs::write(&path, b"only file").unwrap();
    let server = fake_server(move |action| match action["action"].as_str() {
        Some("send_private_msg") => {
            json!({"status": "ok", "retcode": 0, "data": {"message_id": 7}})
        }
        Some("upload_private_file") => {
            assert_eq!(action["params"]["user_id"], "42");
            json!({"status": "ok", "retcode": 0, "data": null})
        }
        other => panic!("unexpected onebot action: {other:?}"),
    });
    let mut client = OneBotClient::connect(&server.url, None).unwrap();
    let outcome = client
        .deliver(
            DeliverRequest {
                message_id: MessageId::new("m-file-only"),
                target_room_id: RoomId::new("qq:private/42"),
                origin_room_id: RoomId::new("qq:group/1"),
                speaker: "u1".into(),
                content: json!({
                    "text": "",
                    "segments": [
                    {"type": "file", "path": path.to_string_lossy(), "name": "only.txt"}
                ]}),
                origin_room_name: None,
                content_sources: Vec::new(),
                origin_room_avatar: None,
                sender_name: None,
                sender_avatar: None,
                merged_room_ids: Vec::new(),
                reply_targets: Vec::new(),
            },
            Duration::from_secs(2),
            None,
            None,
            ccb_card_render::CardRenderMode::Text,
        )
        .unwrap();
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            parts: vec![ccb_proto::message::DeliveryPart::new(
                "7",
                ccb_proto::content::MessagePartRef::Attribution,
            )]
        }
    );
    let attribution = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        attribution["action"],
        "send_group_msg".replace("group", "private")
    );
    let upload = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(upload["action"], "upload_private_file");
    assert_eq!(upload["params"]["user_id"], "42");
    assert_eq!(upload["params"]["name"], "only.txt");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn deliver_private_downgrades_at_to_text() {
    let next_id = Arc::new(std::sync::atomic::AtomicUsize::new(100));
    let next_id_server = Arc::clone(&next_id);
    let server = fake_server(move |action| {
        assert_eq!(action["action"], "send_private_msg");
        let id = next_id_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        json!({"status": "ok", "retcode": 0, "data": {"message_id": id}})
    });
    let mut client = OneBotClient::connect(&server.url, None).unwrap();
    let outcome = client
        .deliver(
            DeliverRequest {
                message_id: MessageId::new("m-private-at"),
                target_room_id: RoomId::new("qq:private/42"),
                origin_room_id: RoomId::new("qq:group/1"),
                speaker: "323622442".into(),
                content: json!({
                    "text": " 豆包",
                    "segments": [
                        {"type": "at", "target": "999", "all": false},
                        {"type": "text", "text": " 豆包"}
                    ]
                }),
                origin_room_name: Some("来源群".into()),
                content_sources: vec![Some(0), Some(1)],
                origin_room_avatar: None,
                sender_name: Some("测试".into()),
                sender_avatar: None,
                merged_room_ids: Vec::new(),
                reply_targets: Vec::new(),
            },
            Duration::from_secs(2),
            None,
            None,
            ccb_card_render::CardRenderMode::Text,
        )
        .unwrap();
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            parts: vec![
                ccb_proto::message::DeliveryPart::new(
                    "101",
                    ccb_proto::content::MessagePartRef::Body {
                        segments: vec![0, 1],
                    },
                ),
                ccb_proto::message::DeliveryPart::new(
                    "100",
                    ccb_proto::content::MessagePartRef::Attribution,
                ),
            ]
        }
    );
    let attribution = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(attribution["params"]["user_id"], "42");
    assert_eq!(attribution["params"]["message"][0]["type"], "text");
    let body = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(body["params"]["user_id"], "42");
    assert_eq!(
        body["params"]["message"],
        json!([
            {"type": "text", "data": {"text": "@999"}},
            {"type": "text", "data": {"text": " 豆包"}}
        ])
    );
}

#[test]
fn deliver_forward_falls_back_to_text_when_native_forward_fails() {
    let counter = std::sync::atomic::AtomicI64::new(100);
    let server = fake_server(move |action| match action["action"].as_str() {
        Some("send_group_msg") => {
            let id = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            json!({"status": "ok", "retcode": 0, "data": {"message_id": id}})
        }
        Some("send_group_forward_msg") => {
            json!({"status": "failed", "retcode": 100, "data": null, "wording": "unsupported"})
        }
        other => panic!("unexpected onebot action: {other:?}"),
    });
    let mut client = OneBotClient::connect(&server.url, None).unwrap();
    let outcome = client
        .deliver(
            DeliverRequest {
                message_id: MessageId::new("m-forward-fallback"),
                target_room_id: RoomId::new("qq:group/123"),
                origin_room_id: RoomId::new("qq:group/1"),
                speaker: "u1".into(),
                content: json!({
                    "text": "",
                    "segments": [{
                        "type": "forward",
                        "messages": [{
                            "sender_name": "豆包",
                            "content": {
                                "text": "正文",
                                "segments": [{"type": "text", "text": "正文"}]
                            }
                        }]
                    }]
                }),
                origin_room_name: Some("来源群".into()),
                content_sources: vec![Some(0)],
                origin_room_avatar: None,
                sender_name: Some("测试".into()),
                sender_avatar: None,
                merged_room_ids: Vec::new(),
                reply_targets: Vec::new(),
            },
            Duration::from_secs(2),
            None,
            None,
            ccb_card_render::CardRenderMode::Text,
        )
        .unwrap();
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            parts: vec![
                ccb_proto::message::DeliveryPart::new(
                    "101",
                    ccb_proto::content::MessagePartRef::Body { segments: vec![0] }
                ),
                ccb_proto::message::DeliveryPart::new(
                    "100",
                    ccb_proto::content::MessagePartRef::Attribution
                ),
            ]
        }
    );
    let _attribution = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    let forward = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(forward["action"], "send_group_forward_msg");
    let fallback = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(fallback["action"], "send_group_msg");
    let text = fallback["params"]["message"][0]["data"]["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("[合并转发]"));
    assert!(text.contains("豆包: 正文"));
}

#[test]
fn deliver_pure_forward_uses_native_group_forward() {
    let server = fake_server(|action| match action["action"].as_str() {
        Some("send_group_msg") => {
            json!({"status": "ok", "retcode": 0, "data": {"message_id": 100}})
        }
        Some("send_group_forward_msg") => {
            json!({"status": "ok", "retcode": 0, "data": {"message_id": 200}})
        }
        other => panic!("unexpected onebot action: {other:?}"),
    });
    let mut client = OneBotClient::connect(&server.url, None).unwrap();
    let outcome = client
        .deliver(
            DeliverRequest {
                message_id: MessageId::new("m-forward"),
                target_room_id: RoomId::new("qq:group/123"),
                origin_room_id: RoomId::new("qq:group/1"),
                speaker: "323622442".into(),
                content: json!({
                    "text": "",
                    "segments": [{
                        "type": "forward",
                        "messages": [
                            {
                                "sender_name": "豆包",
                                "sender_id": "1094950020",
                                "content": {
                                    "text": "图片",
                                    "segments": [
                                        {"type": "text", "text": "图片"},
                                        {"type": "image", "url": "https://example.com/a.png"}
                                    ]
                                }
                            },
                            {
                                "sender_name": "用户",
                                "sender_id": "323622442",
                                "content": {
                                    "text": "文件",
                                    "segments": [
                                        {"type": "text", "text": "文件"},
                                        {"type": "file", "url": "https://example.com/a.mp4", "name": "a.mp4"}
                                    ]
                                }
                            }
                        ]
                    }]
                }),
                origin_room_name: Some("来源群".into()),
                content_sources: vec![Some(4)],
                origin_room_avatar: None,
                sender_name: Some("测试".into()),
                sender_avatar: None,
                merged_room_ids: Vec::new(),
                reply_targets: Vec::new(),
            },
            Duration::from_secs(2),
            None,
            None,
            ccb_card_render::CardRenderMode::Text,
        )
        .unwrap();
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            parts: vec![
                ccb_proto::message::DeliveryPart::new(
                    "200",
                    ccb_proto::content::MessagePartRef::Body { segments: vec![4] }
                ),
                ccb_proto::message::DeliveryPart::new(
                    "100",
                    ccb_proto::content::MessagePartRef::Attribution
                ),
            ]
        }
    );
    let attribution = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(attribution["action"], "send_group_msg");
    assert_eq!(attribution["params"]["group_id"], "123");
    let forward = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(forward["action"], "send_group_forward_msg");
    assert_eq!(forward["params"]["group_id"], "123");
    let messages = forward["params"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["data"]["name"], "豆包");
    assert_eq!(messages[0]["data"]["uin"], "1094950020");
    assert_eq!(
        messages[0]["data"]["content"][1],
        json!({"type": "image", "data": {"file": "https://example.com/a.png"}})
    );
    assert_eq!(
        messages[1]["data"]["content"][1],
        json!({"type": "file", "data": {"file": "https://example.com/a.mp4", "name": "a.mp4"}})
    );
}

#[test]
fn deliver_missing_file_fails_and_posts_failure_notice() {
    let server = fake_server(|_| json!({"status": "ok", "retcode": 0, "data": {"message_id": 1}}));
    let mut client = OneBotClient::connect(&server.url, None).unwrap();
    let outcome = client
        .deliver(
            DeliverRequest {
                message_id: MessageId::new("m-missing"),
                target_room_id: RoomId::new("qq:group/123"),
                origin_room_id: RoomId::new("qq:group/1"),
                speaker: "u1".into(),
                content: json!({
                    "text": "hi",
                    "segments": [
                    {"type": "text", "text": "hi"},
                    {"type": "file", "path": "/tmp/ccb-definitely-missing-file-xyz"}
                ]}),
                origin_room_name: None,
                content_sources: Vec::new(),
                origin_room_avatar: None,
                sender_name: None,
                sender_avatar: None,
                merged_room_ids: Vec::new(),
                reply_targets: Vec::new(),
            },
            Duration::from_secs(2),
            None,
            None,
            ccb_card_render::CardRenderMode::Text,
        )
        .unwrap();
    assert!(matches!(
        outcome,
        DeliverOutcome::Failed {
            retryable: false,
            ..
        }
    ));
    let notice = server
        .actions
        .recv_timeout(Duration::from_secs(1))
        .expect("failure notice action");
    assert_eq!(notice["action"], "send_group_msg");
    let text = notice["params"]["message"][0]["data"]["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("消息投递失败"));
    assert!(text.contains("m-missing"));
    assert!(text.contains("ccb-definitely-missing-file-xyz"));
    assert!(
        server
            .actions
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );
}

#[test]
fn pushed_event_is_queued_and_readable() {
    let server = fake_server(|_| json!({"status": "ok", "retcode": 0, "data": {"message_id": 1}}));
    let mut client = OneBotClient::connect(&server.url, None).unwrap();
    // 先做一次动作调用；服务端在回包前推事件，客户端必须把它保留下来。
    let outcome = client
        .deliver(
            DeliverRequest {
                message_id: MessageId::new("m1"),
                target_room_id: RoomId::new("qq:private/42"),
                origin_room_id: RoomId::new("qq:group/1"),
                speaker: "u1".into(),
                content: ccb_proto::content::text_content("x"),
                content_sources: Vec::new(),
                origin_room_name: None,
                origin_room_avatar: None,
                sender_name: None,
                sender_avatar: None,
                merged_room_ids: Vec::new(),
                reply_targets: Vec::new(),
            },
            Duration::from_secs(2),
            None,
            None,
            ccb_card_render::CardRenderMode::Text,
        )
        .unwrap();
    assert!(matches!(outcome, DeliverOutcome::Sent { .. }));
    let events = client.poll_events(Duration::from_millis(50));
    let parsed: Vec<_> = events
        .iter()
        .filter_map(|e| parse_event(e, "qq").unwrap())
        .collect();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].envelope.room_id.as_str(), "qq:group/123");
    assert_eq!(parsed[0].envelope.content["text"], "hello");
}

#[test]
fn attribution_text_formats_source_with_optional_names_and_merged_rooms() {
    let request = DeliverRequest {
        message_id: MessageId::new("m1"),
        target_room_id: RoomId::new("qq:group/2"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: ccb_proto::content::text_content("hi"),
        content_sources: Vec::new(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    };
    assert_eq!(attribution_text(&request), "[(qq:group/1)/(u1)]");

    let named = DeliverRequest {
        origin_room_name: Some("来源群".into()),
        content_sources: Vec::new(),
        sender_name: Some("小明".into()),
        ..request.clone()
    };
    assert_eq!(attribution_text(&named), "[来源群(qq:group/1)/小明(u1)]");

    let room_only = DeliverRequest {
        origin_room_name: Some("来源群".into()),
        content_sources: Vec::new(),
        ..request.clone()
    };
    assert_eq!(attribution_text(&room_only), "[来源群(qq:group/1)/(u1)]");
    let sender_only = DeliverRequest {
        sender_name: Some("小明".into()),
        ..request.clone()
    };
    assert_eq!(attribution_text(&sender_only), "[(qq:group/1)/小明(u1)]");

    let merged = DeliverRequest {
        merged_room_ids: vec![
            ccb_proto::ids::MergedRoomId::new("M1"),
            ccb_proto::ids::MergedRoomId::new("M2"),
        ],
        ..named.clone()
    };
    assert_eq!(
        attribution_text(&merged),
        "[来源群(qq:group/1)/小明(u1)]@M1,M2"
    );
    let single_merged = DeliverRequest {
        merged_room_ids: vec![ccb_proto::ids::MergedRoomId::new("M1")],
        ..named
    };
    assert_eq!(
        attribution_text(&single_merged),
        "[来源群(qq:group/1)/小明(u1)]"
    );

    // 来源归属不再拼进正文段。
    let image_only = content_to_onebot(&json!({
        "text": "",
        "segments": [{"type": "image", "url": "http://x/y.png"}]
    }))
    .unwrap();
    assert_eq!(
        image_only.segments,
        vec![json!({"type": "image", "data": {"file": "http://x/y.png"}})]
    );
}

#[test]
fn platform_rejection_is_non_retryable_failed() {
    let outcome = parse_deliver_response(&json!({
        "status": "failed",
        "retcode": 1200,
        "wording": "bot muted"
    }));
    assert_eq!(
        outcome,
        DeliverOutcome::Failed {
            error: "bot muted (retcode 1200)".into(),
            retryable: false
        }
    );
}

#[test]
fn card_segment_renders_text_or_image_and_falls_back_to_text() {
    let content = json!({
        "text": "权限管理帮助\n\n[当前上下文]\n当前房间：qq:group/1",
        "segments": [{
            "type": "card",
            "card": {
                "title": "权限管理帮助",
                "sections": [{
                    "kind": "fields",
                    "title": "当前上下文",
                    "fields": [{"label": "当前房间", "value": "qq:group/1"}]
                }]
            }
        }]
    });

    let text = content_to_onebot_with_card_mode(
        &content,
        ccb_card_render::CardRenderMode::Text,
        &ccb_card_render::CardRenderOptions::default(),
    )
    .unwrap();
    assert_eq!(text.segments.len(), 1);
    assert_eq!(text.segments[0]["type"], "text");
    assert!(
        text.segments[0]["data"]["text"]
            .as_str()
            .unwrap()
            .contains("当前房间：qq:group/1")
    );

    let image = content_to_onebot_with_card_mode(
        &content,
        ccb_card_render::CardRenderMode::Image,
        &ccb_card_render::CardRenderOptions::default(),
    )
    .unwrap();
    assert_eq!(image.segments.len(), 1);
    assert_eq!(image.segments[0]["type"], "image");
    assert!(
        image.segments[0]["data"]["file"]
            .as_str()
            .unwrap()
            .starts_with("base64://iVBOR")
    );

    let mut broken = ccb_card_render::CardRenderOptions::default();
    broken.magick_bin = Some("/definitely/missing/magick".into());
    let fallback =
        content_to_onebot_with_card_mode(&content, ccb_card_render::CardRenderMode::Image, &broken)
            .unwrap();
    assert_eq!(fallback.segments.len(), 1);
    assert_eq!(fallback.segments[0]["type"], "text");
    assert!(
        fallback.segments[0]["data"]["text"]
            .as_str()
            .unwrap()
            .contains("权限管理帮助")
    );
}

#[test]
fn deliver_url_media_uses_shared_cache_and_relays_once() {
    use ccb_media::{MediaCache, MediaConfig};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let counter = Arc::new(AtomicUsize::new(0));
    let media_counter = Arc::clone(&counter);
    let media_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let media_addr = media_listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in media_listener.incoming().take(8) {
            let Ok(mut stream) = stream else { break };
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            media_counter.fetch_add(1, Ordering::SeqCst);
            let body = b"\x89PNG\r\n\x1a\nimage-bytes";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    let media_url = format!("http://{media_addr}/card.png?sig=1");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temp = std::env::temp_dir().join(format!(
        "ccb-onebot-media-it-{}-{nanos}",
        std::process::id()
    ));
    let cache = MediaCache::new(MediaConfig::new(
        temp.join("cache"),
        Duration::from_secs(3600),
        1024 * 1024,
    ));
    let relay = FileRelay::new(temp.join("relay"), "http://relay.test", 1024 * 1024);

    let id = std::sync::atomic::AtomicI64::new(9300);
    let server = fake_server(move |action| {
        assert_eq!(action["action"], "send_group_msg");
        json!({"status": "ok", "retcode": 0, "data": {"message_id": id.fetch_add(1, Ordering::Relaxed)}})
    });
    let mut client = OneBotClient::connect(&server.url, None).unwrap();
    for n in 0..2 {
        let outcome = client
            .deliver(
                DeliverRequest {
                    message_id: MessageId::new(format!("m-media-{n}")),
                    target_room_id: RoomId::new("qq:group/123"),
                    origin_room_id: RoomId::new("qq:group/1"),
                    speaker: "u1".into(),
                    content: json!({
                        "text": "",
                        "segments": [{"type": "image", "url": media_url, "name": "card.png"}]
                    }),
                    origin_room_name: None,
                    content_sources: Vec::new(),
                    origin_room_avatar: None,
                    sender_name: None,
                    sender_avatar: None,
                    merged_room_ids: Vec::new(),
                    reply_targets: Vec::new(),
                },
                Duration::from_secs(2),
                Some(&relay),
                Some(&cache),
                ccb_card_render::CardRenderMode::Text,
            )
            .unwrap();
        assert!(matches!(outcome, DeliverOutcome::Sent { .. }));
        if n == 0 {
            let _attribution = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        let body = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
        let file = body["params"]["message"][0]["data"]["file"]
            .as_str()
            .unwrap();
        assert!(file.starts_with("http://relay.test/f/"), "{file}");
        assert!(!file.contains(&media_url), "{file}");
    }
    assert!(
        server
            .actions
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );
    assert_eq!(counter.load(Ordering::SeqCst), 1);
    let _ = std::fs::remove_dir_all(temp);
}
