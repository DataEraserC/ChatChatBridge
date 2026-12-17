use ccb_core::bridge::Bridge;
use ccb_core::memory::MemoryRepository;
use ccb_core::render::{CanonicalRenderer, Renderer};
use ccb_core::repository::Repository;
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::*;
use ccb_proto::message::{DeliveryStatus, Message};
use ccb_proto::port::{DeliverOutcome, DeliverRequest, InboundEnvelope, IngestOutcome, PortError};
use ccb_proto::room::{MergedRoom, Room};
use serde_json::{Value, json};
use std::cell::RefCell;

fn room(id: &str, adapter: &str) -> Room {
    Room::new(RoomId::new(id), AdapterId::new(adapter))
}

fn merged(id: &str) -> MergedRoom {
    MergedRoom {
        id: MergedRoomId::new(id),
    }
}

fn envelope(room_id: &str, native_id: &str, text: &str) -> InboundEnvelope {
    InboundEnvelope {
        room_id: RoomId::new(room_id),
        sender_id: SenderId::new("u1"),
        native_message_id: native_id.into(),
        content: json!({"text": text}),
        reply_to_native_id: None,
        origin_bridge_id: None,
    }
}

fn bridge_with(rooms: &[&str]) -> Bridge<MemoryRepository> {
    let mut bridge = Bridge::new(
        "bridge-1",
        MemoryRepository::new(),
        Box::new(CanonicalRenderer),
    );
    for (i, r) in rooms.iter().enumerate() {
        bridge.register_room(room(r, &format!("adapter-{i}")));
    }
    bridge
}

fn accepted_id(outcome: IngestOutcome) -> MessageId {
    match outcome {
        IngestOutcome::Accepted { message_id } => message_id,
        other => panic!("expected Accepted, got {other:?}"),
    }
}

#[test]
fn broadcast_many_to_many_without_transitive_relay() {
    // M1 {P1, P2}, M2 {P1, P3, P4}
    let mut bridge = bridge_with(&["P1", "P2", "P3", "P4"]);
    bridge.register_merged_room(merged("M1"));
    bridge.register_merged_room(merged("M2"));
    bridge
        .link_room(MergedRoomId::new("M1"), RoomId::new("P1"))
        .unwrap();
    bridge
        .link_room(MergedRoomId::new("M1"), RoomId::new("P2"))
        .unwrap();
    bridge
        .link_room(MergedRoomId::new("M2"), RoomId::new("P1"))
        .unwrap();
    bridge
        .link_room(MergedRoomId::new("M2"), RoomId::new("P3"))
        .unwrap();
    bridge
        .link_room(MergedRoomId::new("M2"), RoomId::new("P4"))
        .unwrap();

    // P2 只在 M1：只投 P1，不会经 P1 传递到 M2 的 P3/P4。
    let msg_p2 = accepted_id(bridge.ingest(envelope("P2", "n1", "from p2")).unwrap());
    let deliveries = bridge.repository().all_deliveries();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].target_room_id, RoomId::new("P1"));
    assert_eq!(deliveries[0].message_id, msg_p2);
    let projections = bridge.repository().projections_for_message(&msg_p2);
    assert_eq!(projections.len(), 1);
    assert_eq!(projections[0].merged_room_id, MergedRoomId::new("M1"));

    // P1 同时在 M1 和 M2：投 P2、P3、P4，各一次。
    let msg_p1 = accepted_id(bridge.ingest(envelope("P1", "n2", "from p1")).unwrap());
    let mut targets: Vec<_> = bridge
        .repository()
        .all_deliveries()
        .into_iter()
        .filter(|d| d.message_id == msg_p1)
        .map(|d| d.target_room_id)
        .collect();
    targets.sort();
    assert_eq!(
        targets,
        vec![RoomId::new("P2"), RoomId::new("P3"), RoomId::new("P4")]
    );
    let mut merged_ids: Vec<_> = bridge
        .repository()
        .projections_for_message(&msg_p1)
        .into_iter()
        .map(|p| p.merged_room_id)
        .collect();
    merged_ids.sort();
    assert_eq!(
        merged_ids,
        vec![MergedRoomId::new("M1"), MergedRoomId::new("M2")]
    );
}

#[test]
fn overlapping_merged_rooms_deliver_once_per_target_room() {
    // M1 {P1, P2}, M2 {P1, P2, P3}
    let mut bridge = bridge_with(&["P1", "P2", "P3"]);
    for (m, rooms) in [("M1", &["P1", "P2"][..]), ("M2", &["P1", "P2", "P3"][..])] {
        bridge.register_merged_room(merged(m));
        for r in rooms.iter().copied() {
            bridge
                .link_room(MergedRoomId::new(m), RoomId::new(r))
                .unwrap();
        }
    }

    let msg = accepted_id(bridge.ingest(envelope("P1", "n1", "hi")).unwrap());
    let targets: Vec<_> = bridge
        .repository()
        .all_deliveries()
        .into_iter()
        .filter(|d| d.message_id == msg)
        .map(|d| d.target_room_id)
        .collect();
    assert_eq!(targets, vec![RoomId::new("P2"), RoomId::new("P3")]);
    let projections = bridge.repository().projections_for_message(&msg);
    assert_eq!(projections.len(), 2);
    let seqs: Vec<_> = projections.iter().map(|p| p.seq).collect();
    assert_eq!(seqs, vec![1, 1]);
}

#[test]
fn room_outside_any_merged_room_is_stored_without_projections_or_deliveries() {
    let mut bridge = bridge_with(&["L1"]);
    let msg = accepted_id(bridge.ingest(envelope("L1", "n1", "solo")).unwrap());
    assert!(bridge.repository().projections_for_message(&msg).is_empty());
    assert!(bridge.repository().all_deliveries().is_empty());
    assert!(bridge.repository().get_message(&msg).is_some());
}

struct PrefixRenderer;

impl Renderer for PrefixRenderer {
    fn render(&self, message: &Message, target_room: &Room) -> Value {
        let text = message
            .content
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let prefix = format!("{}:{}: ", message.origin_room_id, message.speaker);
        let plain = target_room
            .capabilities
            .get("plain_text_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if plain {
            json!({"text": format!("{prefix}{text}")})
        } else {
            json!({"text": format!("**{prefix}{text}**")})
        }
    }
}

#[test]
fn render_differs_per_target_room_and_canonical_stays_unchanged() {
    let mut bridge = Bridge::new(
        "bridge-1",
        MemoryRepository::new(),
        Box::new(PrefixRenderer),
    );
    bridge.register_room(room("P1", "onebot"));
    bridge.register_room(room("P2", "discord"));
    let mut p3 = room("P3", "qq2");
    p3.capabilities
        .insert("plain_text_only".into(), json!(true));
    bridge.register_room(p3);
    bridge.register_merged_room(merged("M"));
    for r in ["P1", "P2", "P3"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(r))
            .unwrap();
    }

    let msg_id = accepted_id(bridge.ingest(envelope("P1", "n1", "hello")).unwrap());
    let msg = bridge.repository().get_message(&msg_id).unwrap();
    assert_eq!(msg.content, json!({"text": "hello"}));

    let deliveries = bridge.repository().all_deliveries();
    assert_eq!(deliveries.len(), 2);
    assert_eq!(deliveries[0].target_room_id, RoomId::new("P2"));
    assert_eq!(deliveries[1].target_room_id, RoomId::new("P3"));
    let p2 = deliveries
        .iter()
        .find(|d| d.target_room_id == RoomId::new("P2"))
        .unwrap();
    let p3 = deliveries
        .iter()
        .find(|d| d.target_room_id == RoomId::new("P3"))
        .unwrap();
    assert_eq!(
        p2.rendered_content.as_ref().unwrap(),
        &json!({"text": "**P1:u1: hello**"})
    );
    assert_eq!(
        p3.rendered_content.as_ref().unwrap(),
        &json!({"text": "P1:u1: hello"})
    );
    assert_ne!(p2.rendered_content, p3.rendered_content);
    for d in &deliveries {
        assert_eq!(d.message_id, msg_id);
    }
    // canonical 不被渲染写回
    assert_eq!(
        bridge.repository().get_message(&msg_id).unwrap().content,
        json!({"text": "hello"})
    );
}

struct RecordingRenderer;

impl Renderer for RecordingRenderer {
    fn render(&self, message: &Message, target_room: &Room) -> Value {
        let text = message
            .content
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        json!({"text": format!("{}: {}", target_room.id, text)})
    }
}

#[test]
fn duplicate_ingest_is_deduped_and_not_rebroadcast() {
    let mut bridge = bridge_with(&["P1", "P2"]);
    bridge.register_merged_room(merged("M"));
    for r in ["P1", "P2"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(r))
            .unwrap();
    }

    let first = accepted_id(bridge.ingest(envelope("P1", "n1", "hi")).unwrap());
    let duplicate = bridge.ingest(envelope("P1", "n1", "hi")).unwrap();
    assert_eq!(
        duplicate,
        IngestOutcome::Duplicate {
            message_id: first.clone()
        }
    );
    let deliveries = bridge.repository().all_deliveries();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].message_id, first);
    assert_eq!(
        bridge
            .repository()
            .projections_for_message(&first)
            .iter()
            .map(|p| p.seq)
            .collect::<Vec<_>>(),
        vec![1]
    );
}

#[test]
fn echo_of_own_delivery_is_ignored() {
    let mut bridge = bridge_with(&["P1", "P2"]);
    bridge.register_merged_room(merged("M"));
    for r in ["P1", "P2"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(r))
            .unwrap();
    }

    accepted_id(bridge.ingest(envelope("P1", "n1", "hi")).unwrap());
    // 第一次 flush：适配器回报 native id
    bridge
        .flush_outbox(|_, _| {
            Ok(DeliverOutcome::Sent {
                native_id: "native-42".into(),
            })
        })
        .unwrap();

    // 平台把这条投递回显为入站消息（native id 命中自己发出的投递）
    let echo = envelope("P2", "native-42", "hi");
    assert_eq!(bridge.ingest(echo).unwrap(), IngestOutcome::IgnoredEcho);

    // 明确标了本桥 id 的回显也是 echo
    let mut tagged = envelope("P1", "n99", "relayed");
    tagged.origin_bridge_id = Some("bridge-1".into());
    assert_eq!(bridge.ingest(tagged).unwrap(), IngestOutcome::IgnoredEcho);

    // 未产生新消息或新投递
    assert_eq!(bridge.repository().all_deliveries().len(), 1);
}

#[test]
fn outbox_flush_classifies_outcomes_and_retry_reuses_rendered_snapshot() {
    let mut bridge = Bridge::new(
        "bridge-1",
        MemoryRepository::new(),
        Box::new(RecordingRenderer),
    );
    for r in ["P0", "P2", "P3", "P4"] {
        bridge.register_room(room(r, "adapter"));
    }
    bridge.register_merged_room(merged("M"));
    for r in ["P0", "P2", "P3", "P4"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(r))
            .unwrap();
    }

    let msg = accepted_id(bridge.ingest(envelope("P0", "n1", "/status")).unwrap());
    let seen: RefCell<Vec<DeliverRequest>> = RefCell::new(Vec::new());

    let report = bridge
        .flush_outbox(|_, req| {
            seen.borrow_mut().push(req.clone());
            match req.target_room_id.as_str() {
                "P2" => Ok(DeliverOutcome::Failed {
                    error: "temporary".into(),
                    retryable: true,
                }),
                "P3" => Ok(DeliverOutcome::Unknown {
                    error: Some("ack lost".into()),
                }),
                "P4" => Ok(DeliverOutcome::Sent {
                    native_id: "native-4".into(),
                }),
                other => panic!("unexpected target {other}"),
            }
        })
        .unwrap();
    assert_eq!(
        report,
        ccb_core::bridge::FlushReport {
            attempted: 3,
            sent: 1,
            failed: 0,
            unknown: 1,
            pending_retry: 1,
        }
    );

    let deliveries = bridge.repository().all_deliveries();
    assert_eq!(deliveries.len(), 3);
    let by_room = |room_id: &str| {
        deliveries
            .iter()
            .find(|d| d.target_room_id == RoomId::new(room_id))
            .unwrap()
            .clone()
    };
    assert_eq!(by_room("P2").status, DeliveryStatus::Pending);
    assert_eq!(by_room("P2").error.as_deref(), Some("temporary"));
    assert_eq!(by_room("P3").status, DeliveryStatus::Unknown);
    assert_eq!(by_room("P4").status, DeliveryStatus::Sent);
    assert_eq!(by_room("P4").native_id.as_deref(), Some("native-4"));
    for d in &deliveries {
        assert_eq!(d.message_id, msg);
        assert_eq!(
            d.rendered_content.as_ref().unwrap(),
            &json!({"text": format!("{}: /status", d.target_room_id)})
        );
    }

    // 第二次 flush：只重试 P2；P3(Unknown)/P4(Sent) 不重试；渲染快照不变。
    seen.borrow_mut().clear();
    let report2 = bridge
        .flush_outbox(|_, req| {
            seen.borrow_mut().push(req.clone());
            Ok(DeliverOutcome::Sent {
                native_id: format!("native-{}", req.target_room_id),
            })
        })
        .unwrap();
    assert_eq!(report2.attempted, 1);
    assert_eq!(report2.sent, 1);
    let retried = seen.borrow();
    assert_eq!(retried.len(), 1);
    assert_eq!(retried[0].target_room_id, RoomId::new("P2"));
    assert_eq!(retried[0].rendered_content, json!({"text": "P2: /status"}));
    assert_eq!(bridge.repository().all_deliveries().len(), 3);

    // 投递/渲染结果不会变成新消息，也不会触发二次广播
    assert_eq!(
        bridge.repository().all_deliveries().len(),
        3,
        "flush must not create new deliveries"
    );
}

#[test]
fn port_error_retryable_stays_pending_non_retryable_fails() {
    let mut bridge = bridge_with(&["P1", "P2", "P3"]);
    bridge.register_merged_room(merged("M"));
    for r in ["P1", "P2", "P3"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(r))
            .unwrap();
    }
    accepted_id(bridge.ingest(envelope("P1", "n1", "hi")).unwrap());

    let report = bridge
        .flush_outbox(|_, req| {
            if req.target_room_id == RoomId::new("P2") {
                Err(PortError {
                    code: ErrorCode::Internal,
                    message: "try later".into(),
                    retryable: true,
                })
            } else {
                Err(PortError {
                    code: ErrorCode::CapabilityUnsupported,
                    message: "no such feature".into(),
                    retryable: false,
                })
            }
        })
        .unwrap();
    assert_eq!(
        report,
        ccb_core::bridge::FlushReport {
            attempted: 2,
            sent: 0,
            failed: 1,
            unknown: 0,
            pending_retry: 1,
        }
    );
    for d in bridge.repository().all_deliveries() {
        if d.target_room_id == RoomId::new("P2") {
            assert_eq!(d.status, DeliveryStatus::Pending);
        } else {
            assert_eq!(d.status, DeliveryStatus::Failed);
        }
    }
}

#[test]
fn delivery_dedup_key_holds_at_store_level() {
    let mut repo = MemoryRepository::new();
    let mut delivery = ccb_proto::message::Delivery {
        message_id: MessageId::new("m1"),
        target_room_id: RoomId::new("P2"),
        status: DeliveryStatus::Pending,
        native_id: None,
        error: None,
        rendered_content: Some(json!({"text": "a"})),
    };
    assert!(repo.insert_delivery(delivery.clone()));
    delivery.rendered_content = Some(json!({"text": "b"}));
    assert!(!repo.insert_delivery(delivery.clone()));
    delivery.target_room_id = RoomId::new("P3");
    assert!(repo.insert_delivery(delivery));
    assert_eq!(repo.all_deliveries().len(), 2);
}
