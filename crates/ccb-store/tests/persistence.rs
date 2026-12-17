use ccb_agent_acp::SessionConfigValue;
use ccb_agent_acp::session::{AgentSessionRecord, AgentSessionStatus, AgentSessionStore};
use ccb_core::repository::Repository;
use ccb_proto::ids::{AdapterId, MergedRoomId, MessageId, RoomId};
use ccb_proto::message::{Delivery, DeliveryStatus, Message};
use ccb_proto::room::{MergedRoom, MergedRoomMembership, Room};
use ccb_store::SqliteStore;
use serde_json::json;
use std::collections::BTreeMap;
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
            rendered_content: Some(json!({"text": "rendered"})),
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
        rendered_content: None,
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
fn agent_session_roundtrip_survives_reopen() {
    let path = temp_db_path("agent-session");
    let record = AgentSessionRecord {
        session_id: Some("acp-session-1".into()),
        status: AgentSessionStatus::Active,
        session_mode: Some("plan".into()),
        config_options: BTreeMap::from([
            (
                "model".to_string(),
                SessionConfigValue::Select("smart".into()),
            ),
            ("trace".to_string(), SessionConfigValue::Boolean(true)),
        ]),
    };
    {
        let store = SqliteStore::open(&path).unwrap();
        assert!(store.load("agent:doubao/room-1").unwrap().is_none());
        store.save("agent:doubao/room-1", &record).unwrap();
    }
    {
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(
            store.load("agent:doubao/room-1").unwrap(),
            Some(record.clone())
        );
        let broken = AgentSessionRecord {
            status: AgentSessionStatus::Broken {
                error: "session/load -32002: not found".into(),
            },
            ..record.clone()
        };
        store.save("agent:doubao/room-1", &broken).unwrap();
    }
    {
        let store = SqliteStore::open(&path).unwrap();
        let loaded = store
            .load("agent:doubao/room-1")
            .unwrap()
            .expect("session persisted");
        assert_eq!(loaded.session_id.as_deref(), Some("acp-session-1"));
        assert_eq!(
            loaded.status,
            AgentSessionStatus::Broken {
                error: "session/load -32002: not found".into()
            }
        );
        assert_eq!(loaded.session_mode.as_deref(), Some("plan"));
        assert_eq!(
            loaded.config_options.get("model"),
            Some(&SessionConfigValue::Select("smart".into()))
        );
        assert_eq!(
            loaded.config_options.get("trace"),
            Some(&SessionConfigValue::Boolean(true))
        );
        store.delete("agent:doubao/room-1").unwrap();
        assert!(store.load("agent:doubao/room-1").unwrap().is_none());
    }
    let _ = std::fs::remove_file(&path);
}
