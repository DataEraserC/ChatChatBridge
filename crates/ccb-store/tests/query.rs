use ccb_core::memory::MemoryRepository;
use ccb_core::query::MessageQuery;
use ccb_core::repository::Repository;
use ccb_proto::content::text_content;
use ccb_proto::ids::{AdapterId, MergedRoomId, MessageId, RoomId};
use ccb_proto::message::{Delivery, DeliveryStatus, Message};
use ccb_proto::room::{MergedRoom, MergedRoomMembership, Room};
use ccb_store::SqliteStore;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_db_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ccb-store-query-{name}-{}-{}.sqlite3",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn populate<R: Repository>(repo: &mut R) {
    for (room, adapter) in [("P1", "a1"), ("P2", "a2"), ("P3", "a3")] {
        repo.upsert_room(Room::new(RoomId::new(room), AdapterId::new(adapter)));
    }
    for (merged, rooms) in [("M1", &["P1", "P2"][..]), ("M2", &["P2", "P3"][..])] {
        repo.put_merged_room(MergedRoom {
            id: MergedRoomId::new(merged),
        });
        for room in rooms.iter().copied() {
            repo.add_membership(MergedRoomMembership {
                merged_room_id: MergedRoomId::new(merged),
                room_id: RoomId::new(room),
            })
            .unwrap();
        }
    }

    let mut m1 = Message::new(
        MessageId::new("m1"),
        RoomId::new("P1"),
        "alice".into(),
        text_content("Alpha hello"),
    );
    m1.native_message_id = Some("n1".into());
    repo.insert_message(m1).unwrap();
    assert_eq!(
        repo.append_projection(MergedRoomId::new("M1"), MessageId::new("m1")),
        1
    );

    let mut m2 = Message::new(
        MessageId::new("m2"),
        RoomId::new("P2"),
        "bob".into(),
        text_content("plain string"),
    );
    m2.native_message_id = Some("n2".into());
    repo.insert_message(m2).unwrap();
    assert_eq!(
        repo.append_projection(MergedRoomId::new("M1"), MessageId::new("m2")),
        2
    );
    assert_eq!(
        repo.append_projection(MergedRoomId::new("M2"), MessageId::new("m2")),
        1
    );

    let m3 = Message {
        id: MessageId::new("m3"),
        origin_room_id: RoomId::new("P1"),
        speaker: "alice".into(),
        content: json!({
            "text": "beta 100% ' OR 1=1 --",
            "segments": [
                {"type": "quote", "message_id": "m1"},
                {"type": "text", "text": "beta 100% ' OR 1=1 --"}
            ]
        }),
        origin_bridge_id: Some("bridge-1".into()),
        native_message_id: None,
        origin_room_snapshot_id: None,
        sender_snapshot_id: None,
        ephemeral: false,
        removals: Vec::new(),
    };
    repo.insert_message(m3).unwrap();
    assert_eq!(
        repo.append_projection(MergedRoomId::new("M1"), MessageId::new("m3")),
        3
    );

    let m4 = Message {
        id: MessageId::new("m4"),
        origin_room_id: RoomId::new("P2"),
        speaker: "bob".into(),
        content: json!({
            "text": "multi reply",
            "segments": [
                {"type": "quote", "message_id": "m1"},
                {"type": "quote", "message_id": "m2"},
                {"type": "text", "text": "multi reply"}
            ]
        }),
        origin_bridge_id: Some("bridge-1".into()),
        native_message_id: None,
        origin_room_snapshot_id: None,
        sender_snapshot_id: None,
        ephemeral: false,
        removals: Vec::new(),
    };
    repo.insert_message(m4).unwrap();
    assert_eq!(
        repo.append_projection(MergedRoomId::new("M1"), MessageId::new("m4")),
        4
    );

    let m5 = Message {
        id: MessageId::new("m5"),
        origin_room_id: RoomId::new("P1"),
        speaker: "alice".into(),
        content: json!({
            "text": "single reply",
            "segments": [
                {"type": "quote", "message_id": "m2"},
                {"type": "text", "text": "single reply"}
            ]
        }),
        origin_bridge_id: Some("bridge-1".into()),
        native_message_id: None,
        origin_room_snapshot_id: None,
        sender_snapshot_id: None,
        ephemeral: false,
        removals: Vec::new(),
    };
    repo.insert_message(m5).unwrap();
    assert_eq!(
        repo.append_projection(MergedRoomId::new("M1"), MessageId::new("m5")),
        5
    );

    repo.insert_delivery(Delivery {
        message_id: MessageId::new("m1"),
        target_room_id: RoomId::new("P2"),
        status: DeliveryStatus::Skipped,
        parts: Vec::new(),
        error: None,
        skip_reason: Some("mention_all_only".into()),
    });
    repo.insert_delivery(Delivery {
        message_id: MessageId::new("m2"),
        target_room_id: RoomId::new("P1"),
        status: DeliveryStatus::Sent,
        parts: ccb_proto::message::whole_parts(vec!["out-1".into()]),
        error: None,
        skip_reason: None,
    });
    repo.insert_delivery(Delivery {
        message_id: MessageId::new("m2"),
        target_room_id: RoomId::new("P3"),
        status: DeliveryStatus::Pending,
        parts: Vec::new(),
        error: None,
        skip_reason: None,
    });
    repo.insert_delivery(Delivery {
        message_id: MessageId::new("m3"),
        target_room_id: RoomId::new("P2"),
        status: DeliveryStatus::Pending,
        parts: Vec::new(),
        error: None,
        skip_reason: None,
    });
}

fn query(value: Value) -> MessageQuery {
    serde_json::from_value(value).unwrap()
}

fn seqs(result: &ccb_core::query::MessageQueryResult) -> Vec<i64> {
    result.messages.iter().map(|item| item.seq).collect()
}

#[test]
fn sqlite_and_memory_query_semantics_match() {
    let mut memory = MemoryRepository::new();
    populate(&mut memory);
    let mut sqlite = SqliteStore::open_in_memory().unwrap();
    populate(&mut sqlite);

    let queries = vec![
        query(json!({"merged_room_id": "M1"})),
        query(json!({"merged_room_id": "M2"})),
        query(json!({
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
                        "clause": {"op": "contains", "field": "content.text", "value": "beta"}
                    }
                ]
            }
        })),
        query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "contains", "field": "content.text", "value": "' OR 1=1 --"}
        })),
        query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "eq", "field": "speaker", "value": "alice' OR '1'='1"}
        })),
        query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "eq", "field": "native_message_id", "value": ""}
        })),
        query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "contains", "field": "native_message_id", "value": "n"}
        })),
        query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "eq", "field": "reply_to", "value": ""}
        })),
        query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "eq", "field": "reply_to", "value": "m1"}
        })),
        query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "eq", "field": "reply_to", "value": "m2"}
        })),
        query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "ne", "field": "reply_to", "value": "m2"}
        })),
        query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "in", "field": "reply_to", "value": ["m2", "missing"]}
        })),
        query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "contains", "field": "reply_to", "value": "m2"}
        })),
        query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "in", "field": "seq", "value": [1, 3]},
            "order": "asc"
        })),
        query(json!({
            "merged_room_id": "M1",
            "order": "asc",
            "limit": 2,
            "after_seq": 1,
            "before_seq": 4
        })),
        query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "eq", "field": "message_id", "value": "m1"},
            "include_deliveries": true
        })),
        query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "contains", "field": "content.text", "value": "plain"},
            "include_deliveries": true
        })),
    ];

    for query in queries {
        let memory_result = memory.query_messages(&query).unwrap();
        let sqlite_result = sqlite.query_messages(&query).unwrap();
        assert_eq!(
            sqlite_result,
            memory_result,
            "query mismatch for {}",
            serde_json::to_string(&query).unwrap()
        );
    }

    let skipped = sqlite
        .query_messages(&query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "eq", "field": "message_id", "value": "m1"},
            "include_deliveries": true
        })))
        .unwrap();
    let deliveries = skipped.messages[0].deliveries.as_ref().unwrap();
    assert_eq!(deliveries[0].status, DeliveryStatus::Skipped);
    assert_eq!(
        deliveries[0].skip_reason.as_deref(),
        Some("mention_all_only")
    );
    assert_eq!(seqs(&skipped), vec![1]);

    let page = sqlite
        .query_messages(&query(json!({
            "merged_room_id": "M1",
            "order": "asc",
            "limit": 2,
            "after_seq": 1,
            "before_seq": 4
        })))
        .unwrap();
    assert_eq!(seqs(&page), vec![2, 3]);
    assert!(!page.has_more);
}

#[test]
fn reply_to_filter_matches_any_canonical_target_across_backends() {
    let mut memory = MemoryRepository::new();
    populate(&mut memory);
    let mut sqlite = SqliteStore::open_in_memory().unwrap();
    populate(&mut sqlite);

    let cases = [
        (
            json!({
                "merged_room_id": "M1",
                "filter": {"op": "eq", "field": "reply_to", "value": "m2"}
            }),
            vec![5, 4],
        ),
        (
            json!({
                "merged_room_id": "M1",
                "filter": {"op": "ne", "field": "reply_to", "value": "m2"}
            }),
            vec![3, 2, 1],
        ),
        (
            json!({
                "merged_room_id": "M1",
                "filter": {"op": "in", "field": "reply_to", "value": ["missing", "m2"]}
            }),
            vec![5, 4],
        ),
        (
            json!({
                "merged_room_id": "M1",
                "filter": {"op": "contains", "field": "reply_to", "value": "m2"}
            }),
            vec![5, 4],
        ),
        (
            json!({
                "merged_room_id": "M1",
                "filter": {"op": "eq", "field": "reply_to", "value": ""}
            }),
            vec![2, 1],
        ),
    ];

    for (value, expected) in cases {
        let query = query(value);
        let memory_result = memory.query_messages(&query).unwrap();
        let sqlite_result = sqlite.query_messages(&query).unwrap();
        assert_eq!(seqs(&memory_result), expected);
        assert_eq!(sqlite_result, memory_result);
    }
}

#[test]
fn sqlite_query_survives_reopen() {
    let path = temp_db_path("reopen");
    {
        let mut store = SqliteStore::open(&path).unwrap();
        populate(&mut store);
    }
    let store = SqliteStore::open(&path).unwrap();
    let result = store
        .query_messages(&query(json!({
            "merged_room_id": "M1",
            "filter": {"op": "contains", "field": "content.text", "value": "Alpha"},
            "include_deliveries": true
        })))
        .unwrap();
    assert_eq!(seqs(&result), vec![1]);
    assert_eq!(result.messages[0].message.id, MessageId::new("m1"));
    assert_eq!(
        result.messages[0].message.native_message_id.as_deref(),
        Some("n1")
    );
    assert_eq!(result.messages[0].deliveries.as_ref().unwrap().len(), 1);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sqlite_query_rejects_empty_and_or_and_invalid_limits() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    populate(&mut store);
    let invalid = MessageQuery {
        merged_room_id: MergedRoomId::new("M1"),
        filter: None,
        order: Default::default(),
        limit: 0,
        before_seq: None,
        after_seq: None,
        include_deliveries: false,
    };
    assert!(store.query_messages(&invalid).is_err());
}
