use ccb_core::repository::Repository;
use ccb_proto::ids::{AdapterId, MergedRoomId, MessageId, RoomId};
use ccb_proto::message::{Delivery, DeliveryStatus, Message};
use ccb_proto::room::{MergedRoom, MergedRoomMembership, Room};
use ccb_store::SqliteStore;
use serde_json::json;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_db_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ccb-store-{name}-{}-{}.sqlite3",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

#[test]
fn repository_roundtrip_survives_reopen() {
    let path = temp_db_path("repository");
    let room_id = RoomId::new("qq:group/1");
    let merged_id = MergedRoomId::new("M");
    let message_id = MessageId::new("m1");
    {
        let mut store = SqliteStore::open(&path).unwrap();
        let mut room = Room::new(room_id.clone(), AdapterId::new("qq"));
        room.capabilities.insert("native".into(), json!(true));
        store.upsert_room(room.clone());
        store.put_merged_room(MergedRoom {
            id: merged_id.clone(),
        });
        store
            .add_membership(MergedRoomMembership {
                merged_room_id: merged_id.clone(),
                room_id: room_id.clone(),
            })
            .unwrap();
        let mut message = Message::new(
            message_id.clone(),
            room_id.clone(),
            "alice".into(),
            json!({"text": "hello"}),
        );
        message.native_message_id = Some("native-1".into());
        store.insert_message(message.clone()).unwrap();
        assert_eq!(
            store.append_projection(merged_id.clone(), message_id.clone()),
            1
        );
        assert_eq!(
            store.append_projection(merged_id.clone(), message_id.clone()),
            2
        );
        let delivery = Delivery {
            message_id: message_id.clone(),
            target_room_id: RoomId::new("agent:doubao/room-1"),
            status: DeliveryStatus::Pending,
            native_id: None,
            error: None,
        };
        assert!(store.insert_delivery(delivery.clone()));
        let mut sent = delivery;
        sent.status = DeliveryStatus::Sent;
        sent.native_id = Some("out-1".into());
        store.put_delivery(sent);
    }

    let store = SqliteStore::open(&path).unwrap();
    let room = store.get_room(&room_id).expect("room persisted");
    assert_eq!(room.adapter_id, AdapterId::new("qq"));
    assert_eq!(room.capabilities.get("native"), Some(&json!(true)));
    assert!(store.merged_room_exists(&merged_id));
    assert_eq!(
        store.memberships_for_room(&room_id),
        [merged_id.clone()].into_iter().collect()
    );
    assert_eq!(
        store.rooms_in_merged_room(&merged_id),
        [room_id.clone()].into_iter().collect()
    );
    assert_eq!(
        store.message_by_native(&room_id, "native-1"),
        Some(message_id.clone())
    );
    let message = store.get_message(&message_id).expect("message persisted");
    assert_eq!(message.native_message_id.as_deref(), Some("native-1"));
    let projections = store.projections_for_message(&message_id);
    assert_eq!(
        projections.iter().map(|p| p.seq).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(projections.iter().all(|p| p.merged_room_id == merged_id));

    let deliveries = store.all_deliveries();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, DeliveryStatus::Sent);
    assert_eq!(deliveries[0].native_id.as_deref(), Some("out-1"));
    let key = store
        .delivery_by_native_id(&RoomId::new("agent:doubao/room-1"), "out-1")
        .expect("native delivery lookup");
    assert_eq!(key.message_id, message_id);
    assert_eq!(
        store.get_delivery(&key).unwrap().native_id.as_deref(),
        Some("out-1")
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn repository_rejects_unknown_memberships_and_duplicates() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let room_id = RoomId::new("qq:group/1");
    let merged_id = MergedRoomId::new("M");
    let unknown_room = store.add_membership(MergedRoomMembership {
        merged_room_id: merged_id.clone(),
        room_id: room_id.clone(),
    });
    assert!(unknown_room.is_err());
    store.upsert_room(Room::new(room_id.clone(), AdapterId::new("qq")));
    let unknown_merged = store.add_membership(MergedRoomMembership {
        merged_room_id: merged_id.clone(),
        room_id: room_id.clone(),
    });
    assert!(unknown_merged.is_err());
    store.put_merged_room(MergedRoom {
        id: merged_id.clone(),
    });
    store
        .add_membership(MergedRoomMembership {
            merged_room_id: merged_id,
            room_id: room_id.clone(),
        })
        .unwrap();

    let mut message = Message::new(
        MessageId::new("m1"),
        room_id.clone(),
        "alice".into(),
        json!({"text": "hello"}),
    );
    message.native_message_id = Some("native-1".into());
    store.insert_message(message.clone()).unwrap();
    assert!(store.insert_message(message).is_err());
    let mut duplicate_native = Message::new(
        MessageId::new("m2"),
        room_id,
        "alice".into(),
        json!({"text": "again"}),
    );
    duplicate_native.native_message_id = Some("native-1".into());
    assert!(store.insert_message(duplicate_native).is_err());

    let delivery = Delivery {
        message_id: MessageId::new("m1"),
        target_room_id: RoomId::new("qq:group/1"),
        status: DeliveryStatus::Pending,
        native_id: None,
        error: None,
    };
    let key = delivery.key();
    assert!(store.insert_delivery(delivery.clone()));
    let mut duplicate = delivery;
    duplicate.status = DeliveryStatus::Sent;
    assert!(!store.insert_delivery(duplicate));
    assert_eq!(
        store.get_delivery(&key).unwrap().status,
        DeliveryStatus::Pending
    );
}

#[test]
fn legacy_delivery_rows_with_rendered_content_still_load() {
    let path = temp_db_path("legacy-delivery");
    drop(SqliteStore::open(&path).unwrap());

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO deliveries(message_id, target_room_id, native_id, data) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![
            "m1",
            "qq:group/1",
            "out-1",
            r#"{"message_id":"m1","target_room_id":"qq:group/1","status":"sent","native_id":"out-1","error":null,"rendered_content":{"text":"old snapshot"}}"#
        ],
    )
    .unwrap();
    drop(conn);

    let store = SqliteStore::open(&path).unwrap();
    let deliveries = store.all_deliveries();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, DeliveryStatus::Sent);
    assert_eq!(deliveries[0].native_id.as_deref(), Some("out-1"));
    let _ = std::fs::remove_file(&path);
}
