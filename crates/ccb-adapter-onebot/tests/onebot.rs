use ccb_adapter_onebot::client::{OneBotClient, parse_deliver_response};
use ccb_adapter_onebot::event::{
    content_from_onebot, content_to_onebot, parse_event, render_delivery, send_action_for_room,
};
use ccb_adapter_onebot::ws::{base64_encode, sha1};
use ccb_proto::ids::{MessageId, RoomId};
use ccb_proto::port::{DeliverOutcome, DeliverRequest};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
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

/// 起一个假 OneBot WS 服务端；返回 URL 与收到的请求头/动作参数通道。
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
        let text = server_read_text(&mut stream);
        let value: Value = serde_json::from_str(&text).unwrap();
        action_tx.send(value.clone()).unwrap();
        let mut reply = respond(&value);
        if let Some(echo) = value.get("echo") {
            reply["echo"] = echo.clone();
        }
        server_send_text(&mut stream, &reply.to_string());
        std::thread::sleep(Duration::from_millis(200));
    });
    FakeServer {
        url: format!("ws://127.0.0.1:{port}/"),
        headers: header_rx,
        actions: action_rx,
    }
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
    assert_eq!(parsed.envelope.reply_to_native_id.as_deref(), Some("999"));
    assert_eq!(parsed.envelope.content["text"], " /status hi");
    assert_eq!(parsed.envelope.content["segments"][1]["type"], "at");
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
fn content_conversion_roundtrip() {
    let (content, reply) = content_from_onebot(&json!([
        {"type": "text", "data": {"text": "a"}},
        {"type": "image", "data": {"url": "http://x/y.png"}}
    ]));
    assert_eq!(reply, None);
    let segments = content_to_onebot(&content).unwrap();
    assert_eq!(segments[0], json!({"type": "text", "data": {"text": "a"}}));
    assert_eq!(
        segments[1],
        json!({"type": "image", "data": {"file": "http://x/y.png"}})
    );
    assert_eq!(
        content_to_onebot(&json!({"text": "hi"})).unwrap(),
        vec![json!({"type": "text", "data": {"text": "hi"}})]
    );
    assert!(content_to_onebot(&json!({})).is_err());
}

#[test]
fn non_http_image_and_foreign_segments_degrade_instead_of_failing() {
    let (content, _) = content_from_onebot(&json!([
        {"type": "image", "data": {"file": "base64://abc"}}
    ]));
    assert_eq!(content["segments"][0]["type"], "opaque");
    assert_eq!(content["segments"][0]["platform"], "qq");
    assert_eq!(
        content_to_onebot(&content).unwrap(),
        vec![json!({"type": "image", "data": {"file": "base64://abc"}})]
    );

    let degraded = content_to_onebot(&json!({"segments": [
        {"type": "video", "url": "https://x/v.mp4"},
        {"type": "opaque", "platform": "discord", "payload": {"type": "sticker", "data": {}}}
    ]}))
    .unwrap();
    assert_eq!(
        degraded,
        vec![
            json!({"type": "text", "data": {"text": "[未知消息段: video]"}}),
            json!({"type": "text", "data": {"text": "[discord 消息段: sticker]"}}),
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
    assert!(send_action_for_room(&RoomId::new("bad")).is_err());
    assert!(send_action_for_room(&RoomId::new("qq:channel/1")).is_err());
}

#[test]
fn deliver_sends_onebot_action_and_returns_native_id() {
    let server = fake_server(|action| {
        assert_eq!(action["action"], "send_group_msg");
        assert_eq!(action["params"]["group_id"], "123");
        json!({"status": "ok", "retcode": 0, "data": {"message_id": 9001}})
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
                content: json!({"text": "hello group"}),
                origin_room_name: None,
                origin_room_avatar: None,
                sender_name: None,
                sender_avatar: None,
                merged_room_ids: Vec::new(),
            },
            Duration::from_secs(2),
        )
        .unwrap();
    assert_eq!(
        outcome,
        DeliverOutcome::Sent {
            native_id: "9001".into()
        }
    );
    let action = server.actions.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        action["params"]["message"],
        json!([{"type": "text", "data": {"text": "[(qq:group/1)/(u1)] hello group"}}])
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
                content: json!({"text": "x"}),
                origin_room_name: None,
                origin_room_avatar: None,
                sender_name: None,
                sender_avatar: None,
                merged_room_ids: Vec::new(),
            },
            Duration::from_secs(2),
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
fn render_delivery_attributes_source_without_losing_segments() {
    let request = DeliverRequest {
        message_id: MessageId::new("m1"),
        target_room_id: RoomId::new("qq:group/2"),
        origin_room_id: RoomId::new("qq:group/1"),
        speaker: "u1".into(),
        content: json!({
            "text": "hi",
            "segments": [
                {"type": "quote", "message_id": "9"},
                {"type": "text", "text": "hi"}
            ]
        }),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
    };
    assert_eq!(
        render_delivery(&request).unwrap(),
        vec![
            json!({"type": "reply", "data": {"id": "9"}}),
            json!({"type": "text", "data": {"text": "[(qq:group/1)/(u1)] hi"}}),
        ]
    );

    let named = DeliverRequest {
        origin_room_name: Some("来源群".into()),
        sender_name: Some("小明".into()),
        ..request.clone()
    };
    assert_eq!(
        render_delivery(&named).unwrap(),
        vec![
            json!({"type": "reply", "data": {"id": "9"}}),
            json!({"type": "text", "data": {"text": "[来源群(qq:group/1)/小明(u1)] hi"}}),
        ]
    );

    let room_only = DeliverRequest {
        origin_room_name: Some("来源群".into()),
        ..request.clone()
    };
    assert_eq!(
        render_delivery(&room_only).unwrap(),
        vec![
            json!({"type": "reply", "data": {"id": "9"}}),
            json!({"type": "text", "data": {"text": "[来源群(qq:group/1)/(u1)] hi"}}),
        ]
    );
    let sender_only = DeliverRequest {
        sender_name: Some("小明".into()),
        ..request.clone()
    };
    assert_eq!(
        render_delivery(&sender_only).unwrap(),
        vec![
            json!({"type": "reply", "data": {"id": "9"}}),
            json!({"type": "text", "data": {"text": "[(qq:group/1)/小明(u1)] hi"}}),
        ]
    );

    let merged = DeliverRequest {
        merged_room_ids: vec![
            ccb_proto::ids::MergedRoomId::new("M1"),
            ccb_proto::ids::MergedRoomId::new("M2"),
        ],
        ..named.clone()
    };
    assert_eq!(
        render_delivery(&merged).unwrap(),
        vec![
            json!({"type": "reply", "data": {"id": "9"}}),
            json!({"type": "text", "data": {"text": "[来源群(qq:group/1)/小明(u1)]@M1,M2 hi"}}),
        ]
    );
    let single_merged = DeliverRequest {
        merged_room_ids: vec![ccb_proto::ids::MergedRoomId::new("M1")],
        ..named
    };
    assert_eq!(
        render_delivery(&single_merged).unwrap(),
        vec![
            json!({"type": "reply", "data": {"id": "9"}}),
            json!({"type": "text", "data": {"text": "[来源群(qq:group/1)/小明(u1)] hi"}}),
        ]
    );

    let image_only = DeliverRequest {
        content: json!({"segments": [{"type": "image", "url": "http://x/y.png"}]}),
        ..request
    };
    assert_eq!(
        render_delivery(&image_only).unwrap(),
        vec![
            json!({"type": "text", "data": {"text": "[(qq:group/1)/(u1)] "}}),
            json!({"type": "image", "data": {"file": "http://x/y.png"}}),
        ]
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
