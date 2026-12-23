use ccb_core::bridge::Bridge;
use ccb_core::memory::MemoryRepository;
use ccb_core::repository::Repository;
use ccb_proto::content::{quote_message_ids, text_content};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::*;
use ccb_proto::message::{DeliveryKey, DeliveryStatus, MessageRemovalKind};
use ccb_proto::port::{DeliverOutcome, DeliverRequest, InboundEnvelope, IngestOutcome, PortError};
use ccb_proto::profile::{
    AvatarData, AvatarInput, AvatarRef, AvatarRepresentation, AvatarSet, SenderProfile,
};
use ccb_proto::room::{MergedRoom, Room};
use serde_json::json;
use std::cell::{Cell, RefCell};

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
        content: text_content(text),
        reply_to_native_ids: Vec::new(),
        origin_bridge_id: None,
        sender_profile: None,
    }
}

fn bridge_with(rooms: &[&str]) -> Bridge<MemoryRepository> {
    let mut bridge = Bridge::new("bridge-1", MemoryRepository::new());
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
fn flush_requests_list_shared_merged_rooms_per_delivery() {
    // M1 {P1, P2}, M2 {P1, P2, P3}：P2 这次投递同属 M1、M2；P3 只属 M2。
    let mut bridge = bridge_with(&["P1", "P2", "P3"]);
    for (m, rooms) in [("M1", &["P1", "P2"][..]), ("M2", &["P1", "P2", "P3"][..])] {
        bridge.register_merged_room(merged(m));
        for r in rooms.iter().copied() {
            bridge
                .link_room(MergedRoomId::new(m), RoomId::new(r))
                .unwrap();
        }
    }
    accepted_id(bridge.ingest(envelope("P1", "n1", "hi")).unwrap());

    let seen: RefCell<Vec<DeliverRequest>> = RefCell::new(Vec::new());
    bridge
        .flush_outbox(|_, request| {
            seen.borrow_mut().push(request);
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec!["native-1".into()]),
            })
        })
        .unwrap();
    let mut shared: Vec<(String, Vec<String>)> = seen
        .borrow()
        .iter()
        .map(|request| {
            (
                request.target_room_id.as_str().to_string(),
                request
                    .merged_room_ids
                    .iter()
                    .map(|id| id.as_str().to_string())
                    .collect(),
            )
        })
        .collect();
    shared.sort();
    assert_eq!(
        shared,
        vec![
            ("P2".to_string(), vec!["M1".to_string(), "M2".to_string()]),
            ("P3".to_string(), vec!["M2".to_string()]),
        ]
    );
}

#[test]
fn send_from_room_broadcasts_from_source_memberships_and_excludes_source() {
    // M1 {P1, P2}, M2 {P1, P3}; L 不属于任何 MergedRoom。
    let mut bridge = bridge_with(&["P1", "P2", "P3", "L"]);
    for (m, rooms) in [("M1", &["P1", "P2"][..]), ("M2", &["P1", "P3"][..])] {
        bridge.register_merged_room(merged(m));
        for r in rooms.iter().copied() {
            bridge
                .link_room(MergedRoomId::new(m), RoomId::new(r))
                .unwrap();
        }
    }

    let msg = bridge
        .send_from_room(&RoomId::new("P1"), "agent", text_content("hi"))
        .unwrap();
    let message = bridge.repository().get_message(&msg).unwrap();
    assert_eq!(message.origin_room_id, RoomId::new("P1"));
    assert_eq!(message.speaker, "agent");

    let mut projections = bridge.repository().projections_for_message(&msg);
    projections.sort_by(|a, b| a.merged_room_id.as_str().cmp(b.merged_room_id.as_str()));
    assert_eq!(
        projections
            .iter()
            .map(|p| (p.merged_room_id.as_str(), p.seq))
            .collect::<Vec<_>>(),
        vec![("M1", 1), ("M2", 1)]
    );

    let mut targets: Vec<_> = bridge
        .repository()
        .all_deliveries()
        .into_iter()
        .filter(|d| d.message_id == msg)
        .map(|d| d.target_room_id)
        .collect();
    targets.sort();
    assert_eq!(targets, vec![RoomId::new("P2"), RoomId::new("P3")]);

    let solo = bridge
        .send_from_room(&RoomId::new("L"), "solo", text_content("solo"))
        .unwrap();
    assert!(
        bridge
            .repository()
            .projections_for_message(&solo)
            .is_empty()
    );
    assert!(
        bridge
            .repository()
            .all_deliveries()
            .into_iter()
            .all(|d| d.message_id != solo)
    );
    assert!(bridge.repository().get_message(&solo).is_some());
}

#[test]
fn room_outside_any_merged_room_is_stored_without_projections_or_deliveries() {
    let mut bridge = bridge_with(&["L1"]);
    let msg = accepted_id(bridge.ingest(envelope("L1", "n1", "solo")).unwrap());
    assert!(bridge.repository().projections_for_message(&msg).is_empty());
    assert!(bridge.repository().all_deliveries().is_empty());
    assert!(bridge.repository().get_message(&msg).is_some());
}

#[test]
fn flush_requests_carry_canonical_content_and_source_per_target() {
    let mut bridge = bridge_with(&["P1", "P2", "P3"]);
    bridge.register_merged_room(merged("M"));
    for r in ["P1", "P2", "P3"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(r))
            .unwrap();
    }

    let msg_id = accepted_id(bridge.ingest(envelope("P1", "n1", "hello")).unwrap());
    let deliveries = bridge.repository().all_deliveries();
    assert_eq!(deliveries.len(), 2);
    for delivery in &deliveries {
        assert_eq!(delivery.message_id, msg_id);
        let delivery_json = serde_json::to_value(delivery).unwrap();
        assert!(delivery_json.get("rendered_content").is_none());
    }

    let seen: RefCell<Vec<DeliverRequest>> = RefCell::new(Vec::new());
    let report = bridge
        .flush_outbox(|_, request| {
            seen.borrow_mut().push(request);
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec!["native-1".into()]),
            })
        })
        .unwrap();
    assert_eq!(report.sent, 2);
    let seen = seen.borrow();
    assert_eq!(seen.len(), 2);
    let mut targets: Vec<_> = seen
        .iter()
        .map(|request| request.target_room_id.as_str().to_string())
        .collect();
    targets.sort();
    assert_eq!(targets, vec!["P2", "P3"]);
    for request in seen.iter() {
        assert_eq!(request.message_id, msg_id);
        assert_eq!(request.origin_room_id, RoomId::new("P1"));
        assert_eq!(request.speaker, "u1");
        assert_eq!(request.content, text_content("hello"));
    }
    assert_eq!(
        bridge.repository().get_message(&msg_id).unwrap().content,
        text_content("hello")
    );
}

#[test]
fn restart_reuses_repository_without_colliding_message_ids() {
    let mut bridge = bridge_with(&["P1"]);
    let first = accepted_id(bridge.ingest(envelope("P1", "n1", "first")).unwrap());
    assert_eq!(first, MessageId::new("bridge-1-msg-1"));

    let mut reopened = Bridge::new("bridge-1", bridge.repository().clone());
    let second = accepted_id(reopened.ingest(envelope("P1", "n2", "second")).unwrap());
    assert_eq!(second, MessageId::new("bridge-1-msg-2"));
    assert!(reopened.repository().get_message(&first).is_some());
    assert!(reopened.repository().get_message(&second).is_some());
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
                parts: ccb_proto::message::whole_parts(vec!["native-42".into()]),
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
fn outbox_flush_classifies_outcomes_and_retry_reuses_canonical_request() {
    let mut bridge = Bridge::new("bridge-1", MemoryRepository::new());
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
                    parts: ccb_proto::message::whole_parts(vec!["native-4".into()]),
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
            skipped: 0,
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
    assert_eq!(by_room("P4").native_ids(), vec!["native-4"]);
    for d in &deliveries {
        assert_eq!(d.message_id, msg);
    }
    for request in seen.borrow().iter() {
        assert_eq!(request.message_id, msg);
        assert_eq!(request.origin_room_id, RoomId::new("P0"));
        assert_eq!(request.speaker, "u1");
        assert_eq!(request.content, text_content("/status"));
    }

    // 第二次 flush：只重试 P2；P3(Unknown)/P4(Sent) 不重试；重试仍发 canonical 内容与来源。
    seen.borrow_mut().clear();
    let report2 = bridge
        .flush_outbox(|_, req| {
            seen.borrow_mut().push(req.clone());
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![format!(
                    "native-{}",
                    req.target_room_id
                )]),
            })
        })
        .unwrap();
    assert_eq!(report2.attempted, 1);
    assert_eq!(report2.sent, 1);
    let retried = seen.borrow();
    assert_eq!(retried.len(), 1);
    assert_eq!(retried[0].target_room_id, RoomId::new("P2"));
    assert_eq!(retried[0].origin_room_id, RoomId::new("P0"));
    assert_eq!(retried[0].speaker, "u1");
    assert_eq!(retried[0].content, text_content("/status"));
    assert_eq!(bridge.repository().all_deliveries().len(), 3);

    // 投递不会变成新消息，也不会触发二次广播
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
            skipped: 0,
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
fn sent_outcome_rejects_empty_or_blank_native_id() {
    let mut bridge = bridge_with(&["P0", "P2"]);
    bridge.register_merged_room(merged("M"));
    for r in ["P0", "P2"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(r))
            .unwrap();
    }
    accepted_id(bridge.ingest(envelope("P0", "n1", "one")).unwrap());
    accepted_id(bridge.ingest(envelope("P0", "n2", "two")).unwrap());

    let report = bridge
        .flush_outbox(|_, req| {
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![if req.message_id
                    == MessageId::new("bridge-1-msg-1")
                {
                    "".into()
                } else {
                    "   ".into()
                }]),
            })
        })
        .unwrap();
    assert_eq!(
        report,
        ccb_core::bridge::FlushReport {
            attempted: 2,
            sent: 0,
            failed: 2,
            unknown: 0,
            skipped: 0,
            pending_retry: 0,
        }
    );
    for delivery in bridge.repository().all_deliveries() {
        assert_eq!(delivery.status, DeliveryStatus::Failed);
        assert!(delivery.native_ids().is_empty());
        assert!(
            delivery
                .error
                .as_deref()
                .is_some_and(|error| error.contains("empty native_id"))
        );
    }
    let report = bridge
        .flush_outbox(|_, _| panic!("failed delivery must not retry"))
        .unwrap();
    assert_eq!(report.attempted, 0);
}

#[test]
fn sent_tracks_all_native_ids() {
    let mut bridge = bridge_with(&["P0", "P2"]);
    bridge.register_merged_room(merged("M"));
    for r in ["P0", "P2"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(r))
            .unwrap();
    }
    let message_id = accepted_id(bridge.ingest(envelope("P0", "n1", "one")).unwrap());
    let report = bridge
        .flush_outbox(|_, _| {
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![
                    "body-1".into(),
                    "attr-1".into(),
                    "file-1".into(),
                ]),
            })
        })
        .unwrap();
    assert_eq!(report.sent, 1);
    let delivery = bridge
        .repository()
        .get_delivery(&DeliveryKey {
            message_id: message_id.clone(),
            target_room_id: RoomId::new("P2"),
        })
        .unwrap();
    assert_eq!(delivery.native_ids(), vec!["body-1", "attr-1", "file-1"]);
    let room = RoomId::new("P2");
    for native_id in ["body-1", "attr-1", "file-1"] {
        assert_eq!(
            bridge.repository().delivery_by_native_id(&room, native_id),
            Some(delivery.key()),
            "native id {native_id} should resolve to delivery"
        );
    }
    // 任一附属原生消息被平台撤回，都能定位回同一条 canonical 消息。
    assert_eq!(
        bridge
            .mark_message_removed(&room, "attr-1", MessageRemovalKind::Deleted)
            .unwrap(),
        Some(message_id)
    );
}

#[test]
fn sent_outcome_rejects_duplicate_native_id_within_target_room() {
    let mut bridge = bridge_with(&["P0", "P2"]);
    bridge.register_merged_room(merged("M"));
    for r in ["P0", "P2"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(r))
            .unwrap();
    }
    accepted_id(bridge.ingest(envelope("P0", "n1", "one")).unwrap());
    accepted_id(bridge.ingest(envelope("P0", "n2", "two")).unwrap());

    let report = bridge
        .flush_outbox(|_, _| {
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec!["native-dup".into()]),
            })
        })
        .unwrap();
    assert_eq!(
        report,
        ccb_core::bridge::FlushReport {
            attempted: 2,
            sent: 1,
            failed: 1,
            unknown: 0,
            skipped: 0,
            pending_retry: 0,
        }
    );
    let deliveries = bridge.repository().all_deliveries();
    let sent: Vec<_> = deliveries
        .iter()
        .filter(|delivery| delivery.status == DeliveryStatus::Sent)
        .collect();
    let failed: Vec<_> = deliveries
        .iter()
        .filter(|delivery| delivery.status == DeliveryStatus::Failed)
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(failed.len(), 1);
    assert_eq!(sent[0].native_ids(), vec!["native-dup"]);
    assert!(failed[0].native_ids().is_empty());
    assert!(
        failed[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("duplicate native_id")
                && error.contains(&sent[0].message_id.to_string()))
    );
    assert_eq!(
        bridge
            .repository()
            .delivery_by_native_id(&RoomId::new("P2"), "native-dup"),
        Some(sent[0].key())
    );
    assert_eq!(
        bridge.ingest(envelope("P2", "native-dup", "echo")).unwrap(),
        IngestOutcome::IgnoredEcho
    );

    let report = bridge
        .flush_outbox(|_, _| panic!("failed delivery must not retry"))
        .unwrap();
    assert_eq!(report.attempted, 0);
}

#[test]
fn delivery_update_reconciles_background_failure_and_stays_terminal() {
    let mut bridge = bridge_with(&["P0", "P2"]);
    bridge.register_merged_room(merged("M"));
    for r in ["P0", "P2"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(r))
            .unwrap();
    }
    let msg = accepted_id(bridge.ingest(envelope("P0", "n1", "one")).unwrap());
    let report = bridge
        .flush_outbox(|_, _| {
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec!["native-1".into()]),
            })
        })
        .unwrap();
    assert_eq!(report.sent, 1);
    let key = ccb_proto::message::DeliveryKey {
        message_id: msg,
        target_room_id: RoomId::new("P2"),
    };

    let updated = bridge
        .apply_delivery_update(
            key.clone(),
            DeliverOutcome::Failed {
                error: "session/load failed".into(),
                retryable: false,
            },
        )
        .unwrap();
    assert_eq!(updated.status, DeliveryStatus::Failed);
    assert!(updated.native_ids().is_empty());
    assert_eq!(updated.error.as_deref(), Some("session/load failed"));
    assert_eq!(
        bridge
            .repository()
            .delivery_by_native_id(&RoomId::new("P2"), "native-1"),
        None
    );

    let ignored = bridge
        .apply_delivery_update(
            key,
            DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec!["late-native".into()]),
            },
        )
        .unwrap();
    assert_eq!(ignored.status, DeliveryStatus::Failed);
    assert!(ignored.native_ids().is_empty());
    let report = bridge
        .flush_outbox(|_, _| panic!("failed delivery must not retry"))
        .unwrap();
    assert_eq!(report.attempted, 0);

    let unknown = bridge
        .apply_delivery_update(
            ccb_proto::message::DeliveryKey {
                message_id: MessageId::new("missing"),
                target_room_id: RoomId::new("P2"),
            },
            DeliverOutcome::Unknown { error: None },
        )
        .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::TargetNotFound);
}

#[test]
fn delivery_update_reconciles_unknown_to_sent() {
    let mut bridge = bridge_with(&["P0", "P2"]);
    bridge.register_merged_room(merged("M"));
    for r in ["P0", "P2"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(r))
            .unwrap();
    }
    let msg = accepted_id(bridge.ingest(envelope("P0", "n1", "one")).unwrap());
    let report = bridge
        .flush_outbox(|_, _| {
            Ok(DeliverOutcome::Unknown {
                error: Some("ack lost".into()),
            })
        })
        .unwrap();
    assert_eq!(report.unknown, 1);
    let key = ccb_proto::message::DeliveryKey {
        message_id: msg,
        target_room_id: RoomId::new("P2"),
    };
    let updated = bridge
        .apply_delivery_update(
            key,
            DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec!["native-late".into()]),
            },
        )
        .unwrap();
    assert_eq!(updated.status, DeliveryStatus::Sent);
    assert_eq!(updated.native_ids(), vec!["native-late"]);
    assert_eq!(updated.error, None);
    assert_eq!(
        bridge
            .flush_outbox(|_, _| panic!("reconciled delivery must not retry"))
            .unwrap()
            .attempted,
        0
    );
}

#[test]
fn retry_delivery_requeues_only_unknown_delivery() {
    let mut bridge = bridge_with(&["P0", "P2"]);
    bridge.register_merged_room(merged("M"));
    for r in ["P0", "P2"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(r))
            .unwrap();
    }
    let msg = accepted_id(bridge.ingest(envelope("P0", "n1", "one")).unwrap());
    bridge
        .flush_outbox(|_, _| {
            Ok(DeliverOutcome::Unknown {
                error: Some("ack lost".into()),
            })
        })
        .unwrap();
    let key = ccb_proto::message::DeliveryKey {
        message_id: msg.clone(),
        target_room_id: RoomId::new("P2"),
    };

    let requeued = bridge.retry_delivery(key.clone()).unwrap();
    assert_eq!(requeued.status, DeliveryStatus::Pending);
    assert!(requeued.native_ids().is_empty());
    assert_eq!(requeued.error, None);
    let conflict = bridge.retry_delivery(key.clone()).unwrap_err();
    assert_eq!(conflict.code, ErrorCode::Conflict);

    let seen: RefCell<Vec<DeliverRequest>> = RefCell::new(Vec::new());
    let report = bridge
        .flush_outbox(|_, req| {
            seen.borrow_mut().push(req.clone());
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec!["native-retry".into()]),
            })
        })
        .unwrap();
    assert_eq!(report.attempted, 1);
    assert_eq!(report.sent, 1);
    let seen = seen.borrow();
    assert_eq!(seen[0].message_id, msg);
    assert_eq!(seen[0].target_room_id, RoomId::new("P2"));
    assert_eq!(seen[0].origin_room_id, RoomId::new("P0"));
    assert_eq!(seen[0].speaker, "u1");
    assert_eq!(seen[0].content, text_content("one"));

    let conflict = bridge.retry_delivery(key).unwrap_err();
    assert_eq!(conflict.code, ErrorCode::Conflict);
    let missing = bridge
        .retry_delivery(ccb_proto::message::DeliveryKey {
            message_id: MessageId::new("missing"),
            target_room_id: RoomId::new("P2"),
        })
        .unwrap_err();
    assert_eq!(missing.code, ErrorCode::TargetNotFound);
}

#[test]
fn skipped_outcome_preserves_history_and_never_retries() {
    let mut bridge = bridge_with(&["P0", "P2"]);
    bridge.register_merged_room(merged("M"));
    for r in ["P0", "P2"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(r))
            .unwrap();
    }
    let msg = accepted_id(bridge.ingest(envelope("P0", "n1", "announce")).unwrap());

    let report = bridge
        .flush_outbox(|_, _| {
            Ok(DeliverOutcome::Skipped {
                reason: "room policy mention_all_only".into(),
            })
        })
        .unwrap();
    assert_eq!(
        report,
        ccb_core::bridge::FlushReport {
            attempted: 1,
            sent: 0,
            failed: 0,
            unknown: 0,
            skipped: 1,
            pending_retry: 0,
        }
    );

    assert_eq!(
        bridge.repository().get_message(&msg).unwrap().content,
        text_content("announce")
    );
    assert_eq!(
        bridge
            .repository()
            .projections_for_message(&msg)
            .iter()
            .map(|projection| projection.seq)
            .collect::<Vec<_>>(),
        vec![1]
    );
    let deliveries = bridge.repository().all_deliveries();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, DeliveryStatus::Skipped);
    assert_eq!(
        deliveries[0].skip_reason.as_deref(),
        Some("room policy mention_all_only")
    );
    assert!(deliveries[0].native_ids().is_empty());
    assert_eq!(deliveries[0].error, None);

    assert_eq!(
        bridge
            .flush_outbox(|_, _| panic!("skipped delivery must not retry"))
            .unwrap()
            .attempted,
        0
    );
    let conflict = bridge.retry_delivery(deliveries[0].key()).unwrap_err();
    assert_eq!(conflict.code, ErrorCode::Conflict);
}

#[test]
fn delivery_update_can_mark_queued_sent_as_skipped_and_is_terminal() {
    let mut bridge = bridge_with(&["P0", "P2"]);
    bridge.register_merged_room(merged("M"));
    for r in ["P0", "P2"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(r))
            .unwrap();
    }
    let msg = accepted_id(bridge.ingest(envelope("P0", "n1", "one")).unwrap());
    bridge
        .flush_outbox(|_, _| {
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec!["queued-native".into()]),
            })
        })
        .unwrap();
    let key = ccb_proto::message::DeliveryKey {
        message_id: msg,
        target_room_id: RoomId::new("P2"),
    };

    let updated = bridge
        .apply_delivery_update(
            key.clone(),
            DeliverOutcome::Skipped {
                reason: "only @all is broadcast".into(),
            },
        )
        .unwrap();
    assert_eq!(updated.status, DeliveryStatus::Skipped);
    assert!(updated.native_ids().is_empty());
    assert_eq!(updated.error, None);
    assert_eq!(
        updated.skip_reason.as_deref(),
        Some("only @all is broadcast")
    );
    assert_eq!(
        bridge
            .repository()
            .delivery_by_native_id(&RoomId::new("P2"), "queued-native"),
        None
    );

    let ignored = bridge
        .apply_delivery_update(
            key.clone(),
            DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec!["late-native".into()]),
            },
        )
        .unwrap();
    assert_eq!(ignored.status, DeliveryStatus::Skipped);
    assert_eq!(
        ignored.skip_reason.as_deref(),
        Some("only @all is broadcast")
    );
    assert!(ignored.native_ids().is_empty());
    assert_eq!(
        bridge.retry_delivery(key).unwrap_err().code,
        ErrorCode::Conflict
    );
    assert_eq!(
        bridge
            .flush_outbox(|_, _| panic!("skipped delivery must not retry"))
            .unwrap()
            .attempted,
        0
    );
}

#[test]
fn delivery_dedup_key_holds_at_store_level() {
    let mut repo = MemoryRepository::new();
    let mut delivery = ccb_proto::message::Delivery {
        message_id: MessageId::new("m1"),
        target_room_id: RoomId::new("P2"),
        status: DeliveryStatus::Pending,
        parts: Vec::new(),
        error: None,
        skip_reason: None,
    };
    assert!(repo.insert_delivery(delivery.clone()));
    delivery.parts = ccb_proto::message::whole_parts(vec!["native-2".into()]);
    delivery.error = Some("different".into());
    assert!(!repo.insert_delivery(delivery.clone()));
    delivery.target_room_id = RoomId::new("P3");
    assert!(repo.insert_delivery(delivery));
    assert_eq!(repo.all_deliveries().len(), 2);
}

#[test]
fn deliveries_use_per_message_profile_snapshots_and_deduplicate_avatars() {
    let mut bridge = bridge_with(&["P1", "P2"]);
    bridge.register_merged_room(merged("M"));
    bridge
        .link_room(MergedRoomId::new("M"), RoomId::new("P1"))
        .unwrap();
    bridge
        .link_room(MergedRoomId::new("M"), RoomId::new("P2"))
        .unwrap();

    let avatar_a = AvatarSet::new(vec![AvatarInput::blob(AvatarData {
        media_type: "image/png".into(),
        data_base64: "aGVsbG8=".into(),
    })]);
    let room_snapshot = bridge
        .apply_room_profile(
            &RoomId::new("P1"),
            Some("Room A".into()),
            Some(avatar_a.clone()),
        )
        .unwrap();
    let avatar_ref = room_snapshot.avatar.clone().unwrap();
    let AvatarRef::Blob { hash, media_type } = &avatar_ref.representations[0] else {
        panic!("expected blob avatar ref");
    };
    assert_eq!(media_type, "image/png");
    assert_eq!(
        bridge.repository().get_avatar_blob(hash).unwrap().data,
        b"hello"
    );
    let resolved_a = AvatarSet::new(vec![AvatarRepresentation::Blob {
        hash: hash.clone(),
        media_type: media_type.clone(),
    }]);

    let mut first = envelope("P1", "n1", "first");
    first.sender_profile = Some(SenderProfile {
        nickname: Some("Alice".into()),
        card: Some("Card A".into()),
        avatar: Some(avatar_a.clone()),
    });
    let msg1 = accepted_id(bridge.ingest(first.clone()).unwrap());
    let sender_snapshot = bridge
        .repository()
        .latest_sender_snapshot(&RoomId::new("P1"), &SenderId::new("u1"))
        .unwrap();
    assert_eq!(sender_snapshot.display_name(), Some("Card A"));
    assert_eq!(sender_snapshot.avatar.as_ref(), Some(&avatar_ref));

    let mut repeated = first;
    repeated.native_message_id = "n1b".into();
    let msg1b = accepted_id(bridge.ingest(repeated).unwrap());
    assert_eq!(
        bridge
            .repository()
            .get_message(&msg1)
            .unwrap()
            .sender_snapshot_id,
        bridge
            .repository()
            .get_message(&msg1b)
            .unwrap()
            .sender_snapshot_id
    );

    let avatar_b = AvatarSet::new(vec![AvatarInput::blob(AvatarData {
        media_type: "image/png".into(),
        data_base64: "d29ybGQ=".into(),
    })]);
    let room_snapshot_repeated = bridge
        .apply_room_profile(
            &RoomId::new("P1"),
            Some(" Room A ".into()),
            Some(avatar_a.clone()),
        )
        .unwrap();
    assert_eq!(room_snapshot_repeated.id, room_snapshot.id);
    let room_snapshot_b = bridge
        .apply_room_profile(
            &RoomId::new("P1"),
            Some("Room B".into()),
            Some(avatar_b.clone()),
        )
        .unwrap();
    assert_ne!(room_snapshot.id, room_snapshot_b.id);
    let avatar_ref_b = room_snapshot_b.avatar.clone().unwrap();
    let AvatarRef::Blob {
        hash: hash_b,
        media_type: media_type_b,
    } = &avatar_ref_b.representations[0]
    else {
        panic!("expected blob avatar ref");
    };
    assert_ne!(hash, hash_b);
    let resolved_b = AvatarSet::new(vec![AvatarRepresentation::Blob {
        hash: hash_b.clone(),
        media_type: media_type_b.clone(),
    }]);

    let mut second = envelope("P1", "n2", "second");
    second.sender_profile = Some(SenderProfile {
        nickname: Some("Alice".into()),
        card: Some("Card B".into()),
        avatar: Some(avatar_b),
    });
    let msg2 = accepted_id(bridge.ingest(second).unwrap());
    let msg3 = accepted_id(bridge.ingest(envelope("P1", "n3", "third")).unwrap());

    let seen = RefCell::new(Vec::new());
    let counter = Cell::new(0);
    bridge
        .flush_outbox(|_, request| {
            seen.borrow_mut().push(request);
            counter.set(counter.get() + 1);
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![format!("native-{}", counter.get())]),
            })
        })
        .unwrap();
    let seen = seen.borrow();
    let request_for = |id: &MessageId| {
        seen.iter()
            .find(|request| &request.message_id == id)
            .expect("delivery request for message")
    };

    let first_request = request_for(&msg1);
    assert_eq!(first_request.origin_room_name.as_deref(), Some("Room A"));
    assert_eq!(first_request.sender_name.as_deref(), Some("Card A"));
    assert_eq!(first_request.origin_room_avatar, Some(resolved_a.clone()));
    assert_eq!(first_request.sender_avatar, Some(resolved_a));
    assert_eq!(request_for(&msg1b).sender_name.as_deref(), Some("Card A"));

    let second_request = request_for(&msg2);
    assert_eq!(second_request.origin_room_name.as_deref(), Some("Room B"));
    assert_eq!(second_request.sender_name.as_deref(), Some("Card B"));
    assert_eq!(second_request.origin_room_avatar, Some(resolved_b.clone()));
    assert_eq!(second_request.sender_avatar, Some(resolved_b.clone()));

    let third_request = request_for(&msg3);
    assert_eq!(third_request.origin_room_name.as_deref(), Some("Room B"));
    assert_eq!(third_request.sender_name.as_deref(), Some("Card B"));
    assert_eq!(third_request.sender_avatar, Some(resolved_b));
}

#[test]
fn public_avatar_urls_are_deduplicated_and_expanded_for_delivery() {
    let mut bridge = bridge_with(&["P1", "P2"]);
    bridge.register_merged_room(merged("M"));
    bridge
        .link_room(MergedRoomId::new("M"), RoomId::new("P1"))
        .unwrap();
    bridge
        .link_room(MergedRoomId::new("M"), RoomId::new("P2"))
        .unwrap();

    let url_a = "https://q1.qlogo.cn/g?b=qq&nk=42&s=640";
    let url_b = "https://q1.qlogo.cn/g?b=qq&nk=42&s=100";
    let hash_a = ccb_core::profile::sha256_hex(url_a.as_bytes());
    let hash_b = ccb_core::profile::sha256_hex(url_b.as_bytes());
    let input_a = AvatarSet::new(vec![AvatarInput::public_url(format!("  {url_a} "))]);
    let room_snapshot = bridge
        .apply_room_profile(
            &RoomId::new("P1"),
            Some("Room A".into()),
            Some(input_a.clone()),
        )
        .unwrap();
    let expected_ref_a = AvatarSet::new(vec![AvatarRef::PublicUrl {
        hash: hash_a.clone(),
    }]);
    assert_eq!(room_snapshot.avatar, Some(expected_ref_a.clone()));
    assert_eq!(
        bridge.repository().get_avatar_url(&hash_a).unwrap().url,
        url_a
    );
    assert!(bridge.repository().get_avatar_blob(&hash_a).is_none());

    let repeated = bridge
        .apply_room_profile(
            &RoomId::new("P1"),
            Some("Room A".into()),
            Some(AvatarSet::new(vec![AvatarInput::PublicUrl {
                url: url_a.into(),
            }])),
        )
        .unwrap();
    assert_eq!(repeated.id, room_snapshot.id);

    let mut first = envelope("P1", "n1", "first");
    first.sender_profile = Some(SenderProfile {
        nickname: Some("Alice".into()),
        card: None,
        avatar: Some(input_a),
    });
    let msg1 = accepted_id(bridge.ingest(first).unwrap());
    let sender_snapshot = bridge
        .repository()
        .latest_sender_snapshot(&RoomId::new("P1"), &SenderId::new("u1"))
        .unwrap();
    assert_eq!(sender_snapshot.avatar, Some(expected_ref_a.clone()));

    let seen = RefCell::new(Vec::new());
    let counter = Cell::new(0);
    bridge
        .flush_outbox(|_, request| {
            seen.borrow_mut().push(request);
            counter.set(counter.get() + 1);
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![format!("native-{}", counter.get())]),
            })
        })
        .unwrap();
    let seen_borrowed = seen.borrow();
    let first_request = seen_borrowed
        .iter()
        .find(|request| request.message_id == msg1)
        .unwrap();
    let expanded_a = AvatarSet::new(vec![AvatarRepresentation::PublicUrl { url: url_a.into() }]);
    assert_eq!(first_request.origin_room_avatar, Some(expanded_a.clone()));
    assert_eq!(first_request.sender_avatar, Some(expanded_a));
    drop(seen_borrowed);

    let room_snapshot_b = bridge
        .apply_room_profile(
            &RoomId::new("P1"),
            Some("Room A".into()),
            Some(AvatarSet::new(vec![AvatarInput::public_url(url_b)])),
        )
        .unwrap();
    assert_ne!(room_snapshot_b.id, room_snapshot.id);
    assert_eq!(
        room_snapshot_b.avatar,
        Some(AvatarSet::new(vec![AvatarRef::PublicUrl {
            hash: hash_b.clone(),
        }]))
    );
    let msg2 = accepted_id(bridge.ingest(envelope("P1", "n2", "second")).unwrap());
    seen.borrow_mut().clear();
    bridge
        .flush_outbox(|_, request| {
            seen.borrow_mut().push(request);
            counter.set(counter.get() + 1);
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![format!("native-{}", counter.get())]),
            })
        })
        .unwrap();
    let second_request = seen
        .borrow()
        .iter()
        .find(|request| request.message_id == msg2)
        .cloned()
        .unwrap();
    assert_eq!(
        second_request.origin_room_avatar,
        Some(AvatarSet::new(vec![AvatarRepresentation::PublicUrl {
            url: url_b.into(),
        }]))
    );

    let error = bridge
        .apply_room_profile(
            &RoomId::new("P1"),
            Some("Room A".into()),
            Some(AvatarSet::new(vec![AvatarInput::public_url(
                "ftp://cdn.example/x",
            )])),
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgument);
}

fn merged_three_rooms() -> Bridge<MemoryRepository> {
    let mut bridge = bridge_with(&["P1", "P2", "P3"]);
    bridge.register_merged_room(merged("M"));
    for room_id in ["P1", "P2", "P3"] {
        bridge
            .link_room(MergedRoomId::new("M"), RoomId::new(room_id))
            .unwrap();
    }
    bridge
}

fn quote_segment(content: &serde_json::Value) -> Option<&serde_json::Value> {
    content
        .get("segments")
        .and_then(serde_json::Value::as_array)
        .and_then(|segments| {
            segments
                .iter()
                .find(|segment| segment.get("type").and_then(|kind| kind.as_str()) == Some("quote"))
        })
}

#[test]
fn discord_reply_to_bridged_qq_message_quotes_original_qq_message() {
    let mut bridge = merged_three_rooms();
    let qq_message = accepted_id(bridge.ingest(envelope("P1", "qq-1", "from qq")).unwrap());
    bridge
        .flush_outbox(|_, request| {
            let native_id = match request.target_room_id.as_str() {
                "P2" => "discord-1",
                "P3" => "agent-1",
                other => panic!("unexpected target {other}"),
            };
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![native_id.into()]),
            })
        })
        .unwrap();

    let mut reply = envelope("P2", "discord-reply-1", "answer from discord");
    reply.reply_to_native_ids = vec!["discord-1".into()];
    let reply_id = accepted_id(bridge.ingest(reply).unwrap());
    assert_eq!(
        quote_message_ids(&bridge.repository().get_message(&reply_id).unwrap().content),
        vec![qq_message.as_str().to_string()]
    );

    let seen: RefCell<Vec<DeliverRequest>> = RefCell::new(Vec::new());
    bridge
        .flush_outbox(|_, request| {
            seen.borrow_mut().push(request);
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![format!(
                    "sent-{}",
                    seen.borrow().len()
                )]),
            })
        })
        .unwrap();
    let seen = seen.borrow();
    let to_qq = seen
        .iter()
        .find(|request| request.target_room_id == RoomId::new("P1"))
        .unwrap();
    let quote = quote_segment(&to_qq.content).expect("qq delivery carries quote");
    assert_eq!(quote["message_id"], "qq-1");
    assert_eq!(quote["sender"], "u1");
    assert_eq!(quote["text"], "from qq");
    assert_eq!(to_qq.content["text"], "answer from discord");

    let to_agent = seen
        .iter()
        .find(|request| request.target_room_id == RoomId::new("P3"))
        .unwrap();
    let quote = quote_segment(&to_agent.content).expect("agent delivery carries quote");
    assert_eq!(quote["message_id"], "agent-1");
}

#[test]
fn qq_reply_to_bridged_discord_message_quotes_original_discord_message() {
    let mut bridge = merged_three_rooms();
    let discord_message = accepted_id(
        bridge
            .ingest(envelope("P2", "discord-orig", "from discord"))
            .unwrap(),
    );
    bridge
        .flush_outbox(|_, request| {
            let native_id = match request.target_room_id.as_str() {
                "P1" => "qq-bridge-1",
                "P3" => "agent-bridge-1",
                other => panic!("unexpected target {other}"),
            };
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![native_id.into()]),
            })
        })
        .unwrap();

    let mut reply = envelope("P1", "qq-reply-1", "answer from qq");
    reply.reply_to_native_ids = vec!["qq-bridge-1".into()];
    let reply_id = accepted_id(bridge.ingest(reply).unwrap());
    assert_eq!(
        quote_message_ids(&bridge.repository().get_message(&reply_id).unwrap().content),
        vec![discord_message.as_str().to_string()]
    );

    let seen: RefCell<Vec<DeliverRequest>> = RefCell::new(Vec::new());
    bridge
        .flush_outbox(|_, request| {
            seen.borrow_mut().push(request);
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![format!(
                    "sent-{}",
                    seen.borrow().len()
                )]),
            })
        })
        .unwrap();
    let seen = seen.borrow();
    let to_discord = seen
        .iter()
        .find(|request| request.target_room_id == RoomId::new("P2"))
        .unwrap();
    let quote = quote_segment(&to_discord.content).expect("discord delivery carries quote");
    assert_eq!(quote["message_id"], "discord-orig");
    assert_eq!(quote["sender"], "u1");
    assert_eq!(quote["text"], "from discord");
}

#[test]
fn generated_quote_uses_canonical_message_id_and_resolves_for_each_target() {
    let mut bridge = merged_three_rooms();
    let qq_message = accepted_id(bridge.ingest(envelope("P1", "qq-7", "original")).unwrap());
    bridge
        .flush_outbox(|_, request| {
            let native_id = match request.target_room_id.as_str() {
                "P2" => "discord-7",
                "P3" => "agent-7",
                other => panic!("unexpected target {other}"),
            };
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![native_id.into()]),
            })
        })
        .unwrap();

    let generated = bridge
        .send_from_room(
            &RoomId::new("P3"),
            "agent",
            json!({
                "text": "ok",
                "segments": [
                    {"type": "quote", "message_id": qq_message.as_str()},
                    {"type": "text", "text": "ok"}
                ]
            }),
        )
        .unwrap();
    let stored_generated = bridge.repository().get_message(&generated).unwrap();
    assert_eq!(
        quote_message_ids(&stored_generated.content),
        vec![qq_message.as_str().to_string()]
    );
    let seen: RefCell<Vec<DeliverRequest>> = RefCell::new(Vec::new());
    bridge
        .flush_outbox(|_, request| {
            seen.borrow_mut().push(request);
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![format!(
                    "generated-{}",
                    seen.borrow().len()
                )]),
            })
        })
        .unwrap();
    let requests = seen.borrow();
    assert!(
        requests
            .iter()
            .all(|request| request.message_id == generated)
    );
    let to_p1 = requests
        .iter()
        .find(|request| request.target_room_id == RoomId::new("P1"))
        .unwrap();
    assert_eq!(quote_segment(&to_p1.content).unwrap()["message_id"], "qq-7");
    assert_eq!(to_p1.reply_targets.len(), 1);
    assert_eq!(to_p1.reply_targets[0].message_id, qq_message);
    assert_eq!(to_p1.reply_targets[0].speaker, "u1");
    assert_eq!(to_p1.reply_targets[0].text.as_deref(), Some("original"));
    let to_p2 = requests
        .iter()
        .find(|request| request.target_room_id == RoomId::new("P2"))
        .unwrap();
    assert_eq!(
        quote_segment(&to_p2.content).unwrap()["message_id"],
        "discord-7"
    );
    drop(requests);

    seen.borrow_mut().clear();
    bridge
        .send_from_room(
            &RoomId::new("P3"),
            "agent",
            json!({
                "text": "unknown quote",
                "segments": [
                    {"type": "quote", "message_id": "not-a-canonical-id"},
                    {"type": "text", "text": "unknown quote"}
                ]
            }),
        )
        .unwrap();
    bridge
        .flush_outbox(|_, request| {
            seen.borrow_mut().push(request);
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![format!(
                    "generated-unknown-{}",
                    seen.borrow().len()
                )]),
            })
        })
        .unwrap();
    for request in seen.borrow().iter() {
        assert!(quote_segment(&request.content).is_none());
        assert_eq!(request.content["text"], "unknown quote");
    }
}

#[test]
fn multiple_reply_targets_resolve_to_ordered_canonical_messages_and_quotes() {
    let mut bridge = merged_three_rooms();
    let first = accepted_id(bridge.ingest(envelope("P1", "qq-10", "first")).unwrap());
    let second = accepted_id(bridge.ingest(envelope("P1", "qq-11", "second")).unwrap());
    bridge
        .flush_outbox(|_, request| {
            let index = match request.target_room_id.as_str() {
                "P2" => {
                    if request.message_id == first {
                        "10"
                    } else {
                        "11"
                    }
                }
                "P3" => {
                    if request.message_id == first {
                        "10"
                    } else {
                        "11"
                    }
                }
                other => panic!("unexpected target {other}"),
            };
            let prefix = if request.target_room_id.as_str() == "P2" {
                "discord"
            } else {
                "agent"
            };
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![format!("{prefix}-{index}")]),
            })
        })
        .unwrap();

    let mut reply = envelope("P3", "agent-reply-1", "reply to both");
    reply.reply_to_native_ids = vec![
        "agent-10".into(),
        "agent-11".into(),
        "agent-10".into(),
        "missing".into(),
    ];
    let reply_id = accepted_id(bridge.ingest(reply).unwrap());
    let stored = bridge.repository().get_message(&reply_id).unwrap();
    assert_eq!(
        quote_message_ids(&stored.content),
        vec![first.as_str().to_string(), second.as_str().to_string()]
    );

    let seen: RefCell<Vec<DeliverRequest>> = RefCell::new(Vec::new());
    bridge
        .flush_outbox(|_, request| {
            seen.borrow_mut().push(request);
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![format!(
                    "multi-{}",
                    seen.borrow().len()
                )]),
            })
        })
        .unwrap();
    let seen = seen.borrow();
    let quote_ids = |room: &str| -> Vec<String> {
        let request = seen
            .iter()
            .find(|request| request.target_room_id == RoomId::new(room))
            .unwrap();
        request.content["segments"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|segment| segment["type"] == "quote")
            .map(|segment| segment["message_id"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(quote_ids("P1"), vec!["qq-10", "qq-11"]);
    assert_eq!(quote_ids("P2"), vec!["discord-10", "discord-11"]);
}

#[test]
fn reply_to_agent_generated_message_carries_reply_target_metadata() {
    let mut bridge = merged_three_rooms();
    let agent_message = bridge
        .send_from_room(&RoomId::new("P3"), "agent", text_content("agent original"))
        .unwrap();
    bridge
        .flush_outbox(|_, request| {
            let native_id = match request.target_room_id.as_str() {
                "P1" => "qq-agent-1",
                "P2" => "discord-agent-1",
                other => panic!("unexpected target {other}"),
            };
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![native_id.into()]),
            })
        })
        .unwrap();

    let mut reply = envelope("P1", "qq-reply-1", "普通回复，不含关键词");
    reply.reply_to_native_ids = vec!["qq-agent-1".into()];
    let reply_id = accepted_id(bridge.ingest(reply).unwrap());
    let stored = bridge.repository().get_message(&reply_id).unwrap();
    assert_eq!(
        quote_message_ids(&stored.content),
        vec![agent_message.as_str().to_string()]
    );

    let seen: RefCell<Vec<DeliverRequest>> = RefCell::new(Vec::new());
    bridge
        .flush_outbox(|_, request| {
            seen.borrow_mut().push(request);
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![format!(
                    "reply-sent-{}",
                    seen.borrow().len()
                )]),
            })
        })
        .unwrap();
    let seen = seen.borrow();
    let to_agent = seen
        .iter()
        .find(|request| request.target_room_id == RoomId::new("P3"))
        .unwrap();
    assert_eq!(to_agent.reply_targets.len(), 1);
    assert_eq!(to_agent.reply_targets[0].message_id, agent_message);
    assert_eq!(to_agent.reply_targets[0].speaker, "agent");
    assert_eq!(
        to_agent.reply_targets[0].text.as_deref(),
        Some("agent original")
    );
    // 生成消息在自己的源房间没有平台原生消息 ID，因此对 Agent 房间不产生 quote 段，
    // 但 reply_targets 仍然完整携带原发送者身份。
    assert!(quote_segment(&to_agent.content).is_none());

    let to_discord = seen
        .iter()
        .find(|request| request.target_room_id == RoomId::new("P2"))
        .unwrap();
    assert_eq!(to_discord.reply_targets[0].speaker, "agent");
    assert_eq!(
        quote_segment(&to_discord.content).unwrap()["message_id"],
        "discord-agent-1"
    );
}

#[test]
fn unresolved_or_foreign_quote_segment_is_dropped_before_delivery() {
    let mut bridge = merged_three_rooms();
    let mut inbound = envelope("P1", "qq-2", "reply without known target");
    inbound.reply_to_native_ids = vec!["missing-native".into()];
    inbound.content = json!({
        "text": "reply without known target",
        "segments": [
            {"type": "quote", "message_id": "foreign-native-id"},
            {"type": "text", "text": "reply without known target"}
        ]
    });
    accepted_id(bridge.ingest(inbound).unwrap());
    let seen: RefCell<Vec<DeliverRequest>> = RefCell::new(Vec::new());
    bridge
        .flush_outbox(|_, request| {
            seen.borrow_mut().push(request);
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![format!(
                    "sent-{}",
                    seen.borrow().len()
                )]),
            })
        })
        .unwrap();
    let seen = seen.borrow();
    assert_eq!(seen.len(), 2);
    for request in seen.iter() {
        assert!(quote_segment(&request.content).is_none());
        assert_eq!(request.content["text"], "reply without known target");
    }
}

#[test]
fn truncated_reply_context_includes_original_message_id_hint() {
    let mut bridge = merged_three_rooms();
    let long_text = "长".repeat(ccb_proto::content::QUOTE_PREVIEW_LIMIT + 20);
    let original = accepted_id(bridge.ingest(envelope("P1", "long-1", &long_text)).unwrap());
    bridge
        .flush_outbox(|_, request| {
            let native_id = match request.target_room_id.as_str() {
                "P2" => "discord-long-1",
                "P3" => "agent-long-1",
                other => panic!("unexpected target {other}"),
            };
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![native_id.into()]),
            })
        })
        .unwrap();

    let mut reply = envelope("P2", "discord-reply-long", "简短回复");
    reply.reply_to_native_ids = vec!["discord-long-1".into()];
    accepted_id(bridge.ingest(reply).unwrap());
    let seen: RefCell<Vec<DeliverRequest>> = RefCell::new(Vec::new());
    bridge
        .flush_outbox(|_, request| {
            seen.borrow_mut().push(request);
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![format!(
                    "sent-{}",
                    seen.borrow().len()
                )]),
            })
        })
        .unwrap();
    let seen = seen.borrow();
    let to_agent = seen
        .iter()
        .find(|request| request.target_room_id == RoomId::new("P3"))
        .unwrap();
    assert_eq!(to_agent.reply_targets.len(), 1);
    assert_eq!(to_agent.reply_targets[0].message_id, original);
    let text = to_agent.reply_targets[0].text.as_deref().unwrap();
    assert!(text.contains("内容过长已截断"), "{text}");
    assert!(text.contains(original.as_str()), "{text}");
    assert!(text.contains("ccb:query_messages"), "{text}");
    assert!(text.ends_with("查询完整原文）"), "{text}");
}

#[test]
fn ephemeral_broadcast_uses_reply_broadcast_domain_and_rewrites_quotes() {
    let mut bridge = bridge_with(&["P1", "P2", "P3", "L"]);
    for (m, rooms) in [("M1", &["P1", "P2"][..]), ("M2", &["P1", "P3"][..])] {
        bridge.register_merged_room(merged(m));
        for r in rooms.iter().copied() {
            bridge
                .link_room(MergedRoomId::new(m), RoomId::new(r))
                .unwrap();
        }
    }
    let msg = accepted_id(bridge.ingest(envelope("P1", "native-p1", "hi")).unwrap());
    bridge
        .flush_outbox(|_, request| {
            let native_id = match request.target_room_id.as_str() {
                "P2" => "native-p2",
                "P3" => "native-p3",
                other => panic!("unexpected target {other}"),
            };
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![native_id.into()]),
            })
        })
        .unwrap();
    let deliveries_before = bridge.repository().all_deliveries().len();

    let (indicator_id, prepared) = bridge.publish_ephemeral_broadcast(&msg, "content").unwrap();
    assert_eq!(prepared.len(), 3);
    let indicator = bridge.repository().get_message(&indicator_id).unwrap();
    assert!(indicator.ephemeral);
    assert_eq!(
        quote_message_ids(&indicator.content),
        vec![msg.as_str().to_string()]
    );
    assert_eq!(
        indicator.content["text"],
        json!("正在处理 /content，请稍候…")
    );
    let mut targets: Vec<(String, String, Vec<String>)> = prepared
        .iter()
        .map(|(adapter, _, request)| {
            (
                request.target_room_id.as_str().to_string(),
                adapter.as_str().to_string(),
                request
                    .merged_room_ids
                    .iter()
                    .map(|id| id.as_str().to_string())
                    .collect(),
            )
        })
        .collect();
    targets.sort();
    assert_eq!(
        targets,
        vec![
            (
                "P1".to_string(),
                "adapter-0".to_string(),
                vec!["M1".to_string(), "M2".to_string()]
            ),
            (
                "P2".to_string(),
                "adapter-1".to_string(),
                vec!["M1".to_string()]
            ),
            (
                "P3".to_string(),
                "adapter-2".to_string(),
                vec!["M2".to_string()]
            ),
        ]
    );
    for (_, _, request) in &prepared {
        assert_eq!(request.content["text"], json!("正在处理 /content，请稍候…"));
        let quote = request.content["segments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|segment| segment["type"] == "quote")
            .unwrap();
        let expected_native = match request.target_room_id.as_str() {
            "P1" => "native-p1",
            "P2" => "native-p2",
            "P3" => "native-p3",
            other => panic!("unexpected target {other}"),
        };
        assert_eq!(quote["message_id"], json!(expected_native));
    }
    assert_eq!(
        bridge.repository().all_deliveries().len(),
        deliveries_before + 3
    );

    let solo = accepted_id(bridge.ingest(envelope("L", "native-l", "solo")).unwrap());
    let (solo_indicator_id, prepared_solo) = bridge
        .publish_ephemeral_broadcast(&solo, "content")
        .unwrap();
    assert!(
        bridge
            .repository()
            .get_message(&solo_indicator_id)
            .unwrap()
            .ephemeral
    );
    assert_eq!(prepared_solo.len(), 1);
    let (adapter, _, request) = &prepared_solo[0];
    assert_eq!(adapter.as_str(), "adapter-3");
    assert_eq!(request.target_room_id, RoomId::new("L"));
    assert!(request.merged_room_ids.is_empty());
    let quote = request.content["segments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|segment| segment["type"] == "quote")
        .unwrap();
    assert_eq!(quote["message_id"], json!("native-l"));
}

#[test]
fn mark_message_removed_records_room_removal_and_delivery() {
    let mut bridge = bridge_with(&["P1", "P2"]);
    bridge.register_merged_room(merged("M1"));
    bridge
        .link_room(MergedRoomId::new("M1"), RoomId::new("P1"))
        .unwrap();
    bridge
        .link_room(MergedRoomId::new("M1"), RoomId::new("P2"))
        .unwrap();
    let msg = accepted_id(bridge.ingest(envelope("P1", "native-p1", "hi")).unwrap());
    bridge
        .flush_outbox(|_, request| {
            let native_id = match request.target_room_id.as_str() {
                "P2" => "native-p2",
                other => panic!("unexpected target {other}"),
            };
            Ok(DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec![native_id.into()]),
            })
        })
        .unwrap();

    let marked = bridge
        .mark_message_removed(&RoomId::new("P2"), "native-p2", MessageRemovalKind::Deleted)
        .unwrap();
    assert_eq!(marked, Some(msg.clone()));
    let message = bridge.repository().get_message(&msg).unwrap();
    assert_eq!(message.removals.len(), 1);
    assert_eq!(message.removals[0].room_id, RoomId::new("P2"));
    assert_eq!(message.removals[0].kind, MessageRemovalKind::Deleted);

    bridge
        .mark_message_removed(&RoomId::new("P2"), "native-p2", MessageRemovalKind::Deleted)
        .unwrap();
    bridge
        .mark_message_removed(
            &RoomId::new("P1"),
            "native-p1",
            MessageRemovalKind::Recalled,
        )
        .unwrap();
    let message = bridge.repository().get_message(&msg).unwrap();
    assert_eq!(message.removals.len(), 2);
    assert_eq!(message.removals[1].room_id, RoomId::new("P1"));
    assert_eq!(message.removals[1].kind, MessageRemovalKind::Recalled);
}

#[test]
fn cross_room_quote_preserves_delivery_part_semantics() {
    use ccb_proto::content::MessagePartRef;
    use ccb_proto::message::DeliveryPart;

    let mut bridge = bridge_with(&["Q1", "Q2", "Q3", "D"]);
    bridge.register_merged_room(merged("M1"));
    for room_id in ["Q1", "Q2", "Q3", "D"] {
        bridge
            .link_room(MergedRoomId::new("M1"), RoomId::new(room_id))
            .unwrap();
    }
    let content = ccb_proto::content::segments_content(vec![
        json!({"type": "text", "text": "第一段"}),
        json!({"type": "text", "text": "第二段"}),
        json!({"type": "text", "text": "第三段"}),
        json!({"type": "file", "url": "https://cdn.example/demo.txt", "name": "demo.txt"}),
    ]);
    let mut original = envelope("Q1", "native-q1", "ignored");
    original.content = content;
    let original_id = accepted_id(bridge.ingest(original).unwrap());

    let targets = RefCell::new(Vec::new());
    bridge
        .flush_outbox(|_, request| {
            assert_eq!(
                request.content_sources,
                vec![Some(0), Some(1), Some(2), Some(3)]
            );
            targets.borrow_mut().push(request.target_room_id.clone());
            let parts = match request.target_room_id.as_str() {
                "Q2" => vec![
                    DeliveryPart::new("q2-body-0", MessagePartRef::Body { segments: vec![0] }),
                    DeliveryPart::new("q2-body-1", MessagePartRef::Body { segments: vec![1] }),
                    DeliveryPart::new("q2-body-2", MessagePartRef::Body { segments: vec![2] }),
                    DeliveryPart::new("q2-file", MessagePartRef::File { segment: 3 }),
                    DeliveryPart::new("q2-attr", MessagePartRef::Attribution),
                ],
                "Q3" => vec![
                    DeliveryPart::new("q3-body-0", MessagePartRef::Body { segments: vec![0] }),
                    DeliveryPart::new("q3-body-1", MessagePartRef::Body { segments: vec![1] }),
                    DeliveryPart::new("q3-body-2", MessagePartRef::Body { segments: vec![2] }),
                    DeliveryPart::new("q3-file", MessagePartRef::File { segment: 3 }),
                    DeliveryPart::new("q3-attr", MessagePartRef::Attribution),
                ],
                "D" => vec![DeliveryPart::whole("discord-msg")],
                other => panic!("unexpected target {other}"),
            };
            Ok(DeliverOutcome::Sent { parts })
        })
        .unwrap();
    assert_eq!(targets.borrow().len(), 3);

    let mut reply = envelope("Q2", "q2-reply", "收到");
    reply.reply_to_native_ids = vec!["q2-body-2".into()];
    let reply_id = accepted_id(bridge.ingest(reply).unwrap());
    let stored = bridge.repository().get_message(&reply_id).unwrap();
    let stored_quote = &stored.content["segments"][0];
    assert_eq!(stored_quote["type"], "quote");
    assert_eq!(stored_quote["message_id"], original_id.as_str());
    assert_eq!(
        stored_quote["part"],
        json!({"kind": "body", "segments": [2]})
    );

    fn quote_for(
        bridge: &Bridge<MemoryRepository>,
        room_id: &str,
        message_id: &MessageId,
    ) -> serde_json::Value {
        let (_, request) = bridge
            .prepare_delivery_request(&DeliveryKey {
                message_id: message_id.clone(),
                target_room_id: RoomId::new(room_id),
            })
            .unwrap();
        request.content["segments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|segment| segment["type"] == "quote")
            .cloned()
            .unwrap()
    }
    let q3_quote = quote_for(&bridge, "Q3", &reply_id);
    assert_eq!(q3_quote["message_id"], json!("q3-body-2"));
    assert_eq!(q3_quote["text"], json!("第三段"));
    let d_quote = quote_for(&bridge, "D", &reply_id);
    assert_eq!(d_quote["message_id"], json!("discord-msg"));
    assert_eq!(d_quote["text"], json!("第三段"));
    let q1_quote = quote_for(&bridge, "Q1", &reply_id);
    assert_eq!(q1_quote["message_id"], json!("native-q1"));
    assert_eq!(q1_quote["text"], json!("第三段"));

    let mut file_reply = envelope("Q2", "q2-reply-file", "收到文件");
    file_reply.reply_to_native_ids = vec!["q2-file".into()];
    let file_reply_id = accepted_id(bridge.ingest(file_reply).unwrap());
    let file_stored = bridge.repository().get_message(&file_reply_id).unwrap();
    assert_eq!(
        file_stored.content["segments"][0]["part"],
        json!({"kind": "file", "segment": 3})
    );
    let file_q3_quote = quote_for(&bridge, "Q3", &file_reply_id);
    assert_eq!(file_q3_quote["message_id"], json!("q3-file"));
    assert!(file_q3_quote["text"].as_str().unwrap().contains("demo.txt"));

    let mut attr_reply = envelope("Q2", "q2-reply-attr", "收到归属");
    attr_reply.reply_to_native_ids = vec!["q2-attr".into()];
    let attr_reply_id = accepted_id(bridge.ingest(attr_reply).unwrap());
    let attr_stored = bridge.repository().get_message(&attr_reply_id).unwrap();
    assert_eq!(
        attr_stored.content["segments"][0]["part"],
        json!({"kind": "attribution"})
    );
    let attr_q3_quote = quote_for(&bridge, "Q3", &attr_reply_id);
    assert_eq!(attr_q3_quote["message_id"], json!("q3-attr"));
    assert_eq!(attr_q3_quote["text"], json!("来源归属"));
}
