use ccb_core::bridge::Bridge;
use ccb_core::error::CoreError;
use ccb_core::memory::MemoryRepository;
use ccb_core::query::{
    MAX_CONTAINS_CHARS, MAX_FILTER_DEPTH, MAX_FILTER_NODES, MAX_IN_VALUES, MAX_QUERY_LIMIT,
    MessageQuery,
};
use ccb_core::repository::Repository;
use ccb_proto::content::{quote_message_ids, text_content};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{AdapterId, MergedRoomId, MessageId, RoomId, SenderId};
use ccb_proto::message::DeliveryStatus;
use ccb_proto::port::{DeliverOutcome, InboundEnvelope, IngestOutcome};
use ccb_proto::room::{MergedRoom, Room};
use serde_json::{Value, json};

fn envelope(
    room_id: &str,
    sender_id: &str,
    native_message_id: &str,
    content: Value,
    reply_to_native_id: Option<&str>,
) -> InboundEnvelope {
    InboundEnvelope {
        room_id: RoomId::new(room_id),
        sender_id: SenderId::new(sender_id),
        native_message_id: native_message_id.into(),
        content,
        reply_to_native_ids: reply_to_native_id.into_iter().map(str::to_string).collect(),
        origin_bridge_id: None,
        sender_profile: None,
    }
}

fn accepted(outcome: IngestOutcome) -> MessageId {
    match outcome {
        IngestOutcome::Accepted { message_id } => message_id,
        other => panic!("expected Accepted, got {other:?}"),
    }
}

fn fixture() -> (Bridge<MemoryRepository>, Vec<MessageId>) {
    let mut bridge = Bridge::new("bridge-1", MemoryRepository::new());
    for (room, adapter) in [("P1", "a1"), ("P2", "a2"), ("P3", "a3")] {
        bridge.register_room(Room::new(RoomId::new(room), AdapterId::new(adapter)));
    }
    for (merged, rooms) in [
        ("M1", &["P1", "P2"][..]),
        ("M2", &["P2", "P3"][..]),
        ("SOLO", &["P3"][..]),
    ] {
        bridge.register_merged_room(MergedRoom {
            id: MergedRoomId::new(merged),
        });
        for room in rooms.iter().copied() {
            bridge
                .link_room(MergedRoomId::new(merged), RoomId::new(room))
                .unwrap();
        }
    }
    let m1 = accepted(
        bridge
            .ingest(envelope(
                "P1",
                "alice",
                "n1",
                text_content("Alpha hello"),
                None,
            ))
            .unwrap(),
    );
    let m2 = accepted(
        bridge
            .ingest(envelope(
                "P2",
                "bob",
                "n2",
                text_content("plain string"),
                None,
            ))
            .unwrap(),
    );
    let m3 = accepted(
        bridge
            .ingest(envelope(
                "P1",
                "alice",
                "n3",
                text_content("beta world"),
                Some("n1"),
            ))
            .unwrap(),
    );
    (bridge, vec![m1, m2, m3])
}

fn parse_query(value: Value) -> MessageQuery {
    serde_json::from_value(value).unwrap()
}

fn seqs(result: &ccb_core::query::MessageQueryResult) -> Vec<i64> {
    result.messages.iter().map(|item| item.seq).collect()
}

#[test]
fn query_is_scoped_to_callers_merged_room() {
    let (bridge, _) = fixture();
    let query = parse_query(json!({"merged_room_id": "M1"}));
    let result = bridge
        .query_messages(&RoomId::new("P1"), query.clone())
        .unwrap();
    assert_eq!(seqs(&result), vec![3, 2, 1]);

    let denied = bridge
        .query_messages(&RoomId::new("P3"), query)
        .unwrap_err();
    assert_eq!(denied.code, ErrorCode::RoomNotInMergedRoom);

    let m2_result = bridge
        .query_messages(
            &RoomId::new("P3"),
            parse_query(json!({"merged_room_id": "M2"})),
        )
        .unwrap();
    assert_eq!(seqs(&m2_result), vec![1]);
    assert_eq!(
        m2_result.messages[0].message.origin_room_id,
        RoomId::new("P2")
    );

    let unknown_room = bridge
        .query_messages(
            &RoomId::new("missing"),
            parse_query(json!({"merged_room_id": "M1"})),
        )
        .unwrap_err();
    assert_eq!(unknown_room.code, ErrorCode::RoomNotInMergedRoom);
}

#[test]
fn query_supports_nested_and_or_not_and_fields() {
    let (bridge, ids) = fixture();
    let caller = RoomId::new("P1");

    let nested = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {
            "op": "and",
            "clauses": [
                {
                    "op": "or",
                    "clauses": [
                        {"op": "eq", "field": "speaker", "value": "alice"},
                        {"op": "eq", "field": "speaker", "value": "bob"}
                    ]
                },
                {
                    "op": "not",
                    "clause": {
                        "op": "or",
                        "clauses": [
                            {"op": "contains", "field": "content.text", "value": "beta"},
                            {"op": "eq", "field": "native_message_id", "value": "missing"}
                        ]
                    }
                }
            ]
        }
    }));
    let result = bridge.query_messages(&caller, nested).unwrap();
    assert_eq!(seqs(&result), vec![2, 1]);

    let or_over_and = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {
            "op": "or",
            "clauses": [
                {
                    "op": "and",
                    "clauses": [
                        {"op": "eq", "field": "origin_room_id", "value": "P1"},
                        {"op": "contains", "field": "content.text", "value": "Alpha"}
                    ]
                },
                {
                    "op": "and",
                    "clauses": [
                        {"op": "eq", "field": "speaker", "value": "bob"},
                        {"op": "not", "clause": {"op": "contains", "field": "content.text", "value": "nope"}}
                    ]
                }
            ]
        }
    }));
    let result = bridge.query_messages(&caller, or_over_and).unwrap();
    assert_eq!(seqs(&result), vec![2, 1]);

    let by_id = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {"op": "eq", "field": "message_id", "value": ids[2].as_str()}
    }));
    let result = bridge.query_messages(&caller, by_id).unwrap();
    assert_eq!(seqs(&result), vec![3]);

    let by_reply = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {"op": "eq", "field": "reply_to", "value": ids[0].as_str()}
    }));
    let result = bridge.query_messages(&caller, by_reply).unwrap();
    assert_eq!(seqs(&result), vec![3]);
    assert_eq!(
        quote_message_ids(&result.messages[0].message.content),
        vec![ids[0].as_str().to_string()]
    );

    let by_native = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {"op": "eq", "field": "native_message_id", "value": "n2"}
    }));
    assert_eq!(
        seqs(&bridge.query_messages(&caller, by_native).unwrap()),
        vec![2]
    );

    let plain_string_content = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {"op": "contains", "field": "content.text", "value": "plain"}
    }));
    assert_eq!(
        seqs(
            &bridge
                .query_messages(&caller, plain_string_content)
                .unwrap()
        ),
        vec![2]
    );

    let not_alice = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {"op": "ne", "field": "speaker", "value": "alice"}
    }));
    assert_eq!(
        seqs(&bridge.query_messages(&caller, not_alice).unwrap()),
        vec![2]
    );

    let speakers = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {"op": "in", "field": "speaker", "value": ["bob", "carol"]}
    }));
    assert_eq!(
        seqs(&bridge.query_messages(&caller, speakers).unwrap()),
        vec![2]
    );

    let seq_range = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {
            "op": "and",
            "clauses": [
                {"op": "gte", "field": "seq", "value": 2},
                {"op": "lt", "field": "seq", "value": 3}
            ]
        }
    }));
    assert_eq!(
        seqs(&bridge.query_messages(&caller, seq_range).unwrap()),
        vec![2]
    );

    let seq_in = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {"op": "in", "field": "seq", "value": [1, 3]}
    }));
    assert_eq!(
        seqs(&bridge.query_messages(&caller, seq_in).unwrap()),
        vec![3, 1]
    );
}

#[test]
fn reply_to_filter_matches_any_canonical_target() {
    let (mut bridge, ids) = fixture();
    let reply_id = bridge
        .publish_reply(
            &RoomId::new("P1"),
            "alice",
            json!({
                "text": "reply to both",
                "segments": [
                    {"type": "quote", "message_id": ids[0].as_str()},
                    {"type": "quote", "message_id": ids[1].as_str()},
                    {"type": "text", "text": "reply to both"}
                ]
            }),
            Some(ids[0].clone()),
        )
        .unwrap();
    let stored = bridge.repository().get_message(&reply_id).unwrap();
    assert_eq!(
        quote_message_ids(&stored.content),
        vec![ids[0].as_str().to_string(), ids[1].as_str().to_string()]
    );

    let caller = RoomId::new("P1");
    let by_secondary = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {"op": "eq", "field": "reply_to", "value": ids[1].as_str()}
    }));
    assert_eq!(
        seqs(&bridge.query_messages(&caller, by_secondary).unwrap()),
        vec![4]
    );

    let by_primary = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {"op": "eq", "field": "reply_to", "value": ids[0].as_str()}
    }));
    assert_eq!(
        seqs(&bridge.query_messages(&caller, by_primary).unwrap()),
        vec![4, 3]
    );

    let by_in = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {"op": "in", "field": "reply_to", "value": [ids[1].as_str()]}
    }));
    assert_eq!(
        seqs(&bridge.query_messages(&caller, by_in).unwrap()),
        vec![4]
    );

    let by_contains = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {"op": "contains", "field": "reply_to", "value": ids[1].as_str()}
    }));
    assert_eq!(
        seqs(&bridge.query_messages(&caller, by_contains).unwrap()),
        vec![4]
    );

    let not_secondary = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {"op": "ne", "field": "reply_to", "value": ids[1].as_str()}
    }));
    assert_eq!(
        seqs(&bridge.query_messages(&caller, not_secondary).unwrap()),
        vec![3, 2, 1]
    );

    let no_reply = parse_query(json!({
        "merged_room_id": "M1",
        "filter": {"op": "eq", "field": "reply_to", "value": ""}
    }));
    assert_eq!(
        seqs(&bridge.query_messages(&caller, no_reply).unwrap()),
        vec![2, 1]
    );
}

#[test]
fn query_paginates_with_seq_cursors() {
    let (bridge, _) = fixture();
    let caller = RoomId::new("P1");

    let page1 = bridge
        .query_messages(
            &caller,
            parse_query(json!({"merged_room_id": "M1", "limit": 2})),
        )
        .unwrap();
    assert_eq!(seqs(&page1), vec![3, 2]);
    assert!(page1.has_more);
    assert_eq!(page1.next_before_seq, Some(2));
    assert_eq!(page1.next_after_seq, None);

    let page2 = bridge
        .query_messages(
            &caller,
            parse_query(json!({
                "merged_room_id": "M1",
                "limit": 2,
                "before_seq": page1.next_before_seq.unwrap()
            })),
        )
        .unwrap();
    assert_eq!(seqs(&page2), vec![1]);
    assert!(!page2.has_more);
    assert_eq!(page2.next_before_seq, None);
    assert_eq!(page2.next_after_seq, None);

    let asc1 = bridge
        .query_messages(
            &caller,
            parse_query(json!({
                "merged_room_id": "M1",
                "order": "asc",
                "limit": 2
            })),
        )
        .unwrap();
    assert_eq!(seqs(&asc1), vec![1, 2]);
    assert!(asc1.has_more);
    assert_eq!(asc1.next_before_seq, None);
    assert_eq!(asc1.next_after_seq, Some(2));

    let asc2 = bridge
        .query_messages(
            &caller,
            parse_query(json!({
                "merged_room_id": "M1",
                "order": "asc",
                "limit": 2,
                "after_seq": asc1.next_after_seq.unwrap()
            })),
        )
        .unwrap();
    assert_eq!(seqs(&asc2), vec![3]);
    assert!(!asc2.has_more);

    let windowed = bridge
        .query_messages(
            &caller,
            parse_query(json!({
                "merged_room_id": "M1",
                "order": "asc",
                "after_seq": 1,
                "before_seq": 3
            })),
        )
        .unwrap();
    assert_eq!(seqs(&windowed), vec![2]);
}

#[test]
fn query_validation_rejects_bad_filters_and_caps() {
    fn validate(value: Value) -> Result<(), String> {
        let query: MessageQuery = serde_json::from_value(value).map_err(|e| e.to_string())?;
        query.validate()
    }

    assert!(validate(json!({"merged_room_id": " "})).is_err());
    assert!(validate(json!({"merged_room_id": "M1", "limit": 0})).is_err());
    assert!(validate(json!({"merged_room_id": "M1", "limit": MAX_QUERY_LIMIT + 1})).is_err());
    assert!(validate(json!({"merged_room_id": "M1", "after_seq": 2, "before_seq": 2})).is_err());
    assert!(
        validate(json!({
            "merged_room_id": "M1",
            "filter": {"op": "and", "clauses": []}
        }))
        .is_err()
    );
    assert!(
        validate(json!({
            "merged_room_id": "M1",
            "filter": {"op": "or", "clauses": []}
        }))
        .is_err()
    );
    assert!(
        validate(json!({
            "merged_room_id": "M1",
            "filter": {"op": "gt", "field": "speaker", "value": "a"}
        }))
        .is_err()
    );
    assert!(
        validate(json!({
            "merged_room_id": "M1",
            "filter": {"op": "eq", "field": "seq", "value": "1"}
        }))
        .is_err()
    );
    assert!(
        validate(json!({
            "merged_room_id": "M1",
            "filter": {"op": "eq", "field": "speaker", "value": 1}
        }))
        .is_err()
    );
    assert!(
        validate(json!({
            "merged_room_id": "M1",
            "filter": {"op": "contains", "field": "seq", "value": "1"}
        }))
        .is_err()
    );
    assert!(
        validate(json!({
            "merged_room_id": "M1",
            "filter": {"op": "in", "field": "speaker", "value": []}
        }))
        .is_err()
    );
    let too_many_in: Vec<String> = (0..=MAX_IN_VALUES).map(|i| format!("u{i}")).collect();
    assert!(
        validate(json!({
            "merged_room_id": "M1",
            "filter": {"op": "in", "field": "speaker", "value": too_many_in}
        }))
        .is_err()
    );
    assert!(
        validate(json!({
            "merged_room_id": "M1",
            "filter": {"op": "contains", "field": "content.text", "value": ""}
        }))
        .is_err()
    );
    let too_long = "x".repeat(MAX_CONTAINS_CHARS + 1);
    assert!(
        validate(json!({
            "merged_room_id": "M1",
            "filter": {"op": "contains", "field": "content.text", "value": too_long}
        }))
        .is_err()
    );

    let mut boundary = json!({"op": "eq", "field": "speaker", "value": "alice"});
    for _ in 0..(MAX_FILTER_DEPTH - 1) {
        boundary = json!({"op": "not", "clause": boundary});
    }
    assert!(
        validate(json!({
            "merged_room_id": "M1",
            "filter": boundary
        }))
        .is_ok()
    );
    let too_deep = json!({"op": "not", "clause": boundary});
    assert!(
        validate(json!({
            "merged_room_id": "M1",
            "filter": too_deep
        }))
        .is_err()
    );

    let nodes_at_cap: Vec<Value> = (0..(MAX_FILTER_NODES - 1))
        .map(|i| json!({"op": "eq", "field": "speaker", "value": format!("u{i}")}))
        .collect();
    assert!(
        validate(json!({
            "merged_room_id": "M1",
            "filter": {"op": "or", "clauses": nodes_at_cap}
        }))
        .is_ok()
    );
    let nodes_over_cap: Vec<Value> = (0..MAX_FILTER_NODES)
        .map(|i| json!({"op": "eq", "field": "speaker", "value": format!("u{i}")}))
        .collect();
    assert!(
        validate(json!({
            "merged_room_id": "M1",
            "filter": {"op": "or", "clauses": nodes_over_cap}
        }))
        .is_err()
    );

    assert!(
        serde_json::from_value::<MessageQuery>(json!({
            "merged_room_id": "M1",
            "filter": {"op": "eq", "field": "speaker", "value": "alice", "extra": 1}
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<MessageQuery>(json!({
            "merged_room_id": "M1",
            "filter": {"op": "like", "field": "speaker", "value": "alice"}
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<MessageQuery>(json!({
            "merged_room_id": "M1",
            "filter": {"op": "eq", "field": "unknown", "value": "alice"}
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<MessageQuery>(json!({
            "merged_room_id": "M1",
            "filter": {"op": "eq", "field": "seq", "value": 1.5}
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<MessageQuery>(json!({
            "merged_room_id": "M1",
            "unknown": true
        }))
        .is_err()
    );
}

#[test]
fn query_returns_deliveries_and_keeps_skipped_messages() {
    let (mut bridge, ids) = fixture();
    let report = bridge
        .flush_outbox(|_, request| {
            if request.target_room_id == RoomId::new("P2") {
                Ok(DeliverOutcome::Skipped {
                    reason: "mention_all_only".into(),
                })
            } else {
                Ok(DeliverOutcome::Sent {
                    parts: ccb_proto::message::whole_parts(vec![format!(
                        "native-{}",
                        request.message_id.as_str()
                    )]),
                })
            }
        })
        .unwrap();
    assert_eq!(report.skipped, 2);
    assert_eq!(report.sent, 2);

    let result = bridge
        .query_messages(
            &RoomId::new("P1"),
            parse_query(json!({
                "merged_room_id": "M1",
                "filter": {"op": "eq", "field": "message_id", "value": ids[0].as_str()},
                "include_deliveries": true
            })),
        )
        .unwrap();
    assert_eq!(result.messages.len(), 1);
    let item = &result.messages[0];
    assert_eq!(item.message.id, ids[0]);
    let deliveries = item.deliveries.as_ref().unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].target_room_id, RoomId::new("P2"));
    assert_eq!(deliveries[0].status, DeliveryStatus::Skipped);
    assert_eq!(
        deliveries[0].skip_reason.as_deref(),
        Some("mention_all_only")
    );
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(
        value["messages"][0]["deliveries"][0]["status"],
        json!("skipped")
    );

    let without = bridge
        .query_messages(
            &RoomId::new("P1"),
            parse_query(json!({
                "merged_room_id": "M1",
                "filter": {"op": "contains", "field": "content.text", "value": "Alpha"}
            })),
        )
        .unwrap();
    assert_eq!(without.messages.len(), 1);
    assert!(without.messages[0].deliveries.is_none());
    let value = serde_json::to_value(&without).unwrap();
    assert!(value["messages"][0].get("deliveries").is_none());
}

#[test]
fn query_repository_rejects_invalid_query_directly() {
    let (bridge, _) = fixture();
    let invalid = MessageQuery {
        merged_room_id: MergedRoomId::new("M1"),
        filter: None,
        order: Default::default(),
        limit: 0,
        before_seq: None,
        after_seq: None,
        include_deliveries: false,
    };
    let error: CoreError = bridge
        .query_messages(&RoomId::new("P1"), invalid)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgument);
}
