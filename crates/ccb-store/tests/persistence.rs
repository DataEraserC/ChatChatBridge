use ccb_core::repository::{ApprovalAuditStore, Repository};
use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::ids::{
    ActionId, AdapterId, ApprovalId, AuditEntryId, MergedRoomId, MessageId, RequestId, RoomId,
    RoomSnapshotId, SenderId, SenderSnapshotId, TicketId,
};
use ccb_proto::message::{Delivery, DeliveryStatus, Message};
use ccb_proto::permission::{
    Approval, ApprovalSnapshot, ApprovalStatus, AuditEntry, PermissionChars, PermissionRequest,
    PersistedApprovalRecord, PersistedApprovalState, PersistedJournalRecord,
    PersistedPendingRequest, ToolClass, Verdict,
};
use ccb_proto::profile::{
    AvatarBlob, AvatarRef, AvatarSet, AvatarUrl, RoomSnapshot, SenderSnapshot,
};
use ccb_proto::room::{MergedRoom, MergedRoomMembership, Room, SenderRef};
use ccb_store::{ConfigKey, SqliteStore, resolve_config_string};
use serde_json::json;
use std::collections::BTreeSet;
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
fn commit_new_message_persists_reply_relation_projection_and_deliveries_atomically() {
    let path = temp_db_path("message-bundle");
    let room_id = RoomId::new("qq:group/1");
    let target_room_id = RoomId::new("agent:demo/room-1");
    let merged_id = MergedRoomId::new("M");
    let reply_target_id = MessageId::new("m0");
    let second_reply_target_id = MessageId::new("m2");
    let message_id = MessageId::new("m1");
    {
        let mut store = SqliteStore::open(&path).unwrap();
        store.upsert_room(Room::new(room_id.clone(), AdapterId::new("qq")));
        store.upsert_room(Room::new(target_room_id.clone(), AdapterId::new("demo")));
        store.put_merged_room(MergedRoom {
            id: merged_id.clone(),
        });
        let mut message = Message::new(
            message_id.clone(),
            room_id.clone(),
            "alice".into(),
            json!({"text": "reply"}),
        );
        message.reply_to = Some(reply_target_id.clone());
        message.reply_to_message_ids =
            vec![reply_target_id.clone(), second_reply_target_id.clone()];
        let delivery = Delivery {
            message_id: message_id.clone(),
            target_room_id: target_room_id.clone(),
            status: DeliveryStatus::Pending,
            native_ids: Vec::new(),
            error: None,
            skip_reason: None,
        };
        let mut merged_rooms = BTreeSet::new();
        merged_rooms.insert(merged_id.clone());
        store
            .commit_new_message(message.clone(), &merged_rooms, vec![delivery.clone()])
            .unwrap();

        let stored = store.get_message(&message_id).unwrap();
        assert_eq!(stored.reply_to, Some(reply_target_id.clone()));
        assert_eq!(
            stored.reply_to_message_ids,
            vec![reply_target_id.clone(), second_reply_target_id.clone()]
        );
        assert_eq!(store.projections_for_message(&message_id).len(), 1);
        assert_eq!(store.get_delivery(&delivery.key()), Some(delivery));

        // 重复提交必须在事务内失败，不能追加 projection 或投递记录。
        let other_delivery = Delivery {
            message_id: message_id.clone(),
            target_room_id: RoomId::new("discord:channel/1"),
            status: DeliveryStatus::Pending,
            native_ids: Vec::new(),
            error: None,
            skip_reason: None,
        };
        assert!(
            store
                .commit_new_message(message, &merged_rooms, vec![other_delivery.clone()])
                .is_err()
        );
        assert_eq!(store.projections_for_message(&message_id).len(), 1);
        assert!(store.get_delivery(&other_delivery.key()).is_none());
    }

    let reopened = SqliteStore::open(&path).unwrap();
    let restored = reopened
        .get_message(&message_id)
        .expect("message persisted");
    assert_eq!(restored.reply_to, Some(reply_target_id.clone()));
    assert_eq!(
        restored.reply_to_message_ids,
        vec![reply_target_id, second_reply_target_id]
    );
    assert_eq!(reopened.projections_for_message(&message_id).len(), 1);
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
            native_ids: Vec::new(),
            error: None,
            skip_reason: None,
        };
        assert!(store.insert_delivery(delivery.clone()));
        let mut sent = delivery;
        sent.status = DeliveryStatus::Sent;
        sent.native_ids = vec!["out-1".into()];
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
    assert_eq!(deliveries[0].native_ids, vec!["out-1"]);
    let key = store
        .delivery_by_native_id(&RoomId::new("agent:doubao/room-1"), "out-1")
        .expect("native delivery lookup");
    assert_eq!(key.message_id, message_id);
    assert_eq!(store.get_delivery(&key).unwrap().native_ids, vec!["out-1"]);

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
        native_ids: Vec::new(),
        error: None,
        skip_reason: None,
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
fn delivery_indexes_every_native_message_id() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let room_id = RoomId::new("qq:group/1");
    let message_id = MessageId::new("m1");
    let delivery = Delivery {
        message_id: message_id.clone(),
        target_room_id: room_id.clone(),
        status: DeliveryStatus::Sent,
        native_ids: vec!["part-text".into(), "part-file".into()],
        error: None,
        skip_reason: None,
    };
    let key = delivery.key();
    assert!(store.insert_delivery(delivery));
    for native_id in ["part-text", "part-file"] {
        let key = store
            .delivery_by_native_id(&room_id, native_id)
            .expect("indexed native id");
        assert_eq!(key.message_id, message_id);
        assert_eq!(key.target_room_id, room_id);
    }

    let updated = Delivery {
        message_id: message_id.clone(),
        target_room_id: room_id.clone(),
        status: DeliveryStatus::Sent,
        native_ids: vec!["part-file".into(), "part-file-2".into()],
        error: None,
        skip_reason: None,
    };
    store.put_delivery(updated);
    assert!(store.delivery_by_native_id(&room_id, "part-text").is_none());
    assert!(store.delivery_by_native_id(&room_id, "part-file").is_some());
    assert!(
        store
            .delivery_by_native_id(&room_id, "part-file-2")
            .is_some()
    );
    assert_eq!(
        store.get_delivery(&key).unwrap().native_ids,
        vec!["part-file", "part-file-2"]
    );
}

#[test]
fn legacy_room_and_message_rows_without_profile_fields_still_load() {
    let path = temp_db_path("legacy-profile-fields");
    drop(SqliteStore::open(&path).unwrap());

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO rooms(id, data) VALUES (?1, ?2)",
        rusqlite::params![
            "qq:group/1",
            r#"{"id":"qq:group/1","adapter_id":"qq","capabilities":{}}"#
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages(id, origin_room_id, native_message_id, data) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![
            "m1",
            "qq:group/1",
            "native-1",
            r#"{"id":"m1","origin_room_id":"qq:group/1","speaker":"u1","content":{"text":"old"},"reply_to":null,"origin_bridge_id":null,"native_message_id":"native-1"}"#
        ],
    )
    .unwrap();
    drop(conn);

    let store = SqliteStore::open(&path).unwrap();
    let room = store.get_room(&RoomId::new("qq:group/1")).unwrap();
    assert_eq!(room.name, None);
    assert_eq!(room.avatar, None);
    let message = store.get_message(&MessageId::new("m1")).unwrap();
    assert_eq!(message.origin_room_snapshot_id, None);
    assert_eq!(message.sender_snapshot_id, None);
    assert_eq!(store.latest_room_snapshot(&RoomId::new("qq:group/1")), None);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn skipped_delivery_status_and_reason_survive_reopen() {
    let path = temp_db_path("skipped-delivery");
    {
        let mut store = SqliteStore::open(&path).unwrap();
        let delivery = Delivery {
            message_id: MessageId::new("m1"),
            target_room_id: RoomId::new("qq:group/2"),
            status: DeliveryStatus::Skipped,
            native_ids: Vec::new(),
            error: None,
            skip_reason: Some("room policy mention_all_only".into()),
        };
        assert!(store.insert_delivery(delivery));
    }
    let store = SqliteStore::open(&path).unwrap();
    let deliveries = store.all_deliveries();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, DeliveryStatus::Skipped);
    assert_eq!(
        deliveries[0].skip_reason.as_deref(),
        Some("room policy mention_all_only")
    );
    assert!(deliveries[0].native_ids.is_empty());
    assert_eq!(deliveries[0].error, None);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn approval_and_journal_state_roundtrip_survives_reopen() {
    let path = temp_db_path("approval-audit");
    let sender = SenderRef::new(RoomId::new("P1"), SenderId::new("u1"));
    let requester = SenderRef::new(RoomId::new("P2"), SenderId::new("admin"));
    let request = PermissionRequest {
        id: RequestId::new("req-1"),
        action_id: ActionId::new("act-1"),
        requester: sender.clone(),
        effective_sender: sender.clone(),
        source_room_id: RoomId::new("P1"),
        tool: "qq:ban".into(),
        args: json!({"target": "x"}),
        class_a_f: ToolClass::A,
        permission_chars: PermissionChars::default(),
        actor_merged_room_id: None,
        targets: Vec::new(),
        bootstrap_admin: false,
    };
    let action = Action {
        id: ActionId::new("act-1"),
        action_type: "qq:ban".into(),
        source_room_id: RoomId::new("P1"),
        sender: sender.clone(),
        effective_sender: sender,
        target_kind: TargetKind::Room,
        target_id: "P2".into(),
        args: json!({"target": "x"}),
        permission_chars: PermissionChars::default(),
        status: ActionStatus::Pending,
    };
    let approval = Approval {
        id: ApprovalId::new("approval-1"),
        request_id: request.id.clone(),
        status: ApprovalStatus::Pending,
        requester: request.requester.clone(),
        effective_sender: request.effective_sender.clone(),
        approver: requester,
        ttl: 300,
        ticket_id: TicketId::new("approval-ticket-1"),
        snapshot: ApprovalSnapshot::from_request(&request),
    };
    let state = PersistedApprovalState {
        denied: vec![PersistedPendingRequest {
            request: request.clone(),
            action: action.clone(),
        }],
        approvals: vec![PersistedApprovalRecord {
            approval,
            action,
            issued_at_unix_ms: 1_700_000_000_000,
            consumed: false,
        }],
        next_approval: 1,
        next_ticket: 1,
    };
    let journal = PersistedJournalRecord {
        request: request.clone(),
        audit: AuditEntry {
            id: AuditEntryId::new("audit-1"),
            request_id: request.id.clone(),
            verdict: Verdict::Deny,
            reason: "policy deny".into(),
        },
    };
    {
        let store = SqliteStore::open(&path).unwrap();
        store.save_approval_state(&state).unwrap();
        store.append_journal_record(&journal).unwrap();
    }

    let store = SqliteStore::open(&path).unwrap();
    assert_eq!(store.load_approval_state().unwrap(), state);
    assert_eq!(store.load_journal_records().unwrap(), vec![journal.clone()]);
    assert!(store.append_journal_record(&journal).is_err());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn profile_snapshots_and_avatar_blobs_survive_reopen() {
    let path = temp_db_path("profile-snapshots");
    let room_id = RoomId::new("qq:group/1");
    let sender_id = SenderId::new("u1");
    let avatar_ref = AvatarSet::new(vec![AvatarRef::Blob {
        hash: "h1".into(),
        media_type: "image/png".into(),
    }]);
    let room_snapshot = RoomSnapshot {
        id: RoomSnapshotId::new("rs-1"),
        room_id: room_id.clone(),
        name: Some("Group One".into()),
        avatar: Some(avatar_ref.clone()),
    };
    let room_snapshot_latest = RoomSnapshot {
        id: RoomSnapshotId::new("rs-2"),
        room_id: room_id.clone(),
        name: Some("Group Two".into()),
        avatar: Some(avatar_ref.clone()),
    };
    let sender_snapshot = SenderSnapshot {
        id: SenderSnapshotId::new("ss-1"),
        room_id: room_id.clone(),
        sender_id: sender_id.clone(),
        nickname: Some("Alice".into()),
        card: Some("Card".into()),
        avatar: Some(avatar_ref.clone()),
    };
    {
        let mut store = SqliteStore::open(&path).unwrap();
        assert!(store.put_avatar_blob(AvatarBlob {
            hash: "h1".into(),
            media_type: "image/png".into(),
            data: b"avatar".to_vec(),
        }));
        assert!(!store.put_avatar_blob(AvatarBlob {
            hash: "h1".into(),
            media_type: "image/png".into(),
            data: b"changed".to_vec(),
        }));
        assert!(store.put_avatar_url(AvatarUrl {
            hash: "uh1".into(),
            url: "https://cdn.example/avatar.png".into(),
        }));
        assert!(!store.put_avatar_url(AvatarUrl {
            hash: "uh1".into(),
            url: "https://cdn.example/other.png".into(),
        }));
        assert!(!store.put_avatar_url(AvatarUrl {
            hash: "uh2".into(),
            url: "https://cdn.example/avatar.png".into(),
        }));
        store.put_room_snapshot(room_snapshot.clone());
        store.put_room_snapshot(room_snapshot_latest.clone());
        store.put_sender_snapshot(sender_snapshot.clone());
    }

    let store = SqliteStore::open(&path).unwrap();
    assert_eq!(store.get_avatar_blob("h1").unwrap().data, b"avatar");
    assert_eq!(
        store.get_avatar_url("uh1").unwrap().url,
        "https://cdn.example/avatar.png"
    );
    assert_eq!(
        store.get_room_snapshot(&RoomSnapshotId::new("rs-1")),
        Some(room_snapshot)
    );
    assert_eq!(
        store.latest_room_snapshot(&room_id),
        Some(room_snapshot_latest)
    );
    assert_eq!(
        store.get_sender_snapshot(&SenderSnapshotId::new("ss-1")),
        Some(sender_snapshot.clone())
    );
    assert_eq!(
        store.latest_sender_snapshot(&room_id, &sender_id),
        Some(sender_snapshot)
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn adapter_config_roundtrips_and_filters_by_adapter() {
    let path = temp_db_path("adapter-config");
    let connections = vec![
        ccb_proto::room::AdapterConnectionConfig {
            id: "qq-main".into(),
            adapter_id: "qq".into(),
            settings: json!({"account": "qq", "url": "ws://127.0.0.1:3001"}),
        },
        ccb_proto::room::AdapterConnectionConfig {
            id: "discord-main".into(),
            adapter_id: "discord".into(),
            settings: json!({"bot_token": "placeholder"}),
        },
    ];
    let rooms = vec![
        ccb_proto::room::AdapterRoomConfig {
            room_id: "qq:group/1".into(),
            adapter_id: "qq".into(),
            connection_id: "qq-main".into(),
            settings: json!({}),
        },
        ccb_proto::room::AdapterRoomConfig {
            room_id: "discord:channel/1".into(),
            adapter_id: "discord".into(),
            connection_id: "discord-main".into(),
            settings: json!({"webhook_url": "https://example.test/hook"}),
        },
    ];
    {
        let mut store = SqliteStore::open(&path).unwrap();
        store.replace_adapter_config(&connections, &rooms).unwrap();
    }
    let store = SqliteStore::open(&path).unwrap();
    let mut sorted_connections = connections.clone();
    sorted_connections.sort_by(|a, b| a.id.cmp(&b.id));
    let mut sorted_rooms = rooms.clone();
    sorted_rooms.sort_by(|a, b| a.room_id.cmp(&b.room_id));
    assert_eq!(
        store.list_adapter_connections().unwrap(),
        sorted_connections
    );
    assert_eq!(store.list_adapter_rooms().unwrap(), sorted_rooms);
    let (loaded_connections, loaded_rooms) =
        ccb_store::load_adapter_config(&path, "discord").unwrap();
    assert_eq!(loaded_connections, vec![connections[1].clone()]);
    assert_eq!(loaded_rooms, vec![rooms[1].clone()]);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn config_var_interpolation_supports_text_and_escaping() {
    let mut vars = std::collections::BTreeMap::new();
    vars.insert("host".to_string(), "127.0.0.1".to_string());
    vars.insert("port".to_string(), "53001".to_string());
    vars.insert("nested".to_string(), "${var:port}".to_string());

    assert_eq!(
        resolve_config_string("ws://${var:host}:${var:port}/", &vars).unwrap(),
        "ws://127.0.0.1:53001/"
    );
    assert_eq!(
        resolve_config_string("前缀-${var:host}-后缀", &vars).unwrap(),
        "前缀-127.0.0.1-后缀"
    );
    assert_eq!(
        resolve_config_string("$${var:host}", &vars).unwrap(),
        "${var:host}"
    );
    assert_eq!(
        resolve_config_string("${var:nested}", &vars).unwrap(),
        "${var:port}"
    );
    assert_eq!(
        resolve_config_string("${not-a-var} ${var:} ${var:bad name}", &vars).unwrap(),
        "${not-a-var} ${var:} ${var:bad name}"
    );
    assert!(
        resolve_config_string("${var:missing}", &vars)
            .unwrap_err()
            .0
            .contains("missing")
    );
}

#[test]
fn config_vars_persist_encrypt_and_are_not_replaced_by_adapter_config() {
    let path = temp_db_path("config-vars");
    let key = ConfigKey::from_bytes(&[7u8; 32]).unwrap();
    let wrong_key = ConfigKey::from_bytes(&[8u8; 32]).unwrap();
    {
        let mut store = SqliteStore::open(&path).unwrap();
        store
            .set_config_var("qq_group", "200000000001", false, false, None)
            .unwrap();
        store
            .set_config_var(
                "discord_token",
                "secret-token-value",
                true,
                true,
                Some(&key),
            )
            .unwrap();
        let metadata = store.list_config_vars().unwrap();
        assert_eq!(metadata.len(), 2);
        assert_eq!(metadata[0].name, "discord_token");
        assert!(metadata[0].encrypted);
        assert!(metadata[0].sensitive);
        assert_eq!(metadata[1].name, "qq_group");
        assert!(!metadata[1].encrypted);
        assert!(!metadata[1].sensitive);
        let before = store.config_vars_digest().unwrap();
        store
            .set_config_var("qq_group", "200000000002", false, false, None)
            .unwrap();
        assert_ne!(before, store.config_vars_digest().unwrap());
        store
            .replace_adapter_config(
                &[ccb_proto::room::AdapterConnectionConfig {
                    id: "qq-main".into(),
                    adapter_id: "qq".into(),
                    settings: json!({"token": "${var:discord_token}"}),
                }],
                &[ccb_proto::room::AdapterRoomConfig {
                    room_id: "qq:group/${var:qq_group}".into(),
                    adapter_id: "qq".into(),
                    connection_id: "qq-main".into(),
                    settings: json!({"webhook_url": "${var:discord_token}"}),
                }],
            )
            .unwrap();
        store.clear_topology().unwrap();
    }

    let raw = rusqlite::Connection::open(&path).unwrap();
    let stored: Vec<u8> = raw
        .query_row(
            "SELECT value FROM config_vars WHERE name = 'discord_token'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !stored
            .windows("secret-token-value".len())
            .any(|window| window == b"secret-token-value")
    );
    drop(raw);

    let store = SqliteStore::open(&path).unwrap();
    let vars = store.load_config_vars_with_key(Some(&key)).unwrap();
    assert_eq!(
        vars.get("qq_group").map(String::as_str),
        Some("200000000002")
    );
    assert_eq!(
        vars.get("discord_token").map(String::as_str),
        Some("secret-token-value")
    );
    assert!(store.load_config_vars_with_key(Some(&wrong_key)).is_err());
    let raw_connections = store.list_adapter_connections().unwrap();
    assert_eq!(
        raw_connections[0].settings,
        json!({"token": "${var:discord_token}"})
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn adapter_config_load_resolves_plain_config_vars() {
    let path = temp_db_path("adapter-config-vars");
    {
        let mut store = SqliteStore::open(&path).unwrap();
        store
            .set_config_var("ws_port", "53001", false, false, None)
            .unwrap();
        store
            .set_config_var("group_id", "200000000001", false, false, None)
            .unwrap();
        store
            .set_config_var(
                "webhook_url",
                "https://example.test/hook",
                false,
                false,
                None,
            )
            .unwrap();
        store
            .replace_adapter_config(
                &[
                    ccb_proto::room::AdapterConnectionConfig {
                        id: "qq-main".into(),
                        adapter_id: "qq".into(),
                        settings: json!({
                            "account": "qq",
                            "url": "ws://127.0.0.1:${var:ws_port}/",
                            "token": "literal-token"
                        }),
                    },
                    ccb_proto::room::AdapterConnectionConfig {
                        id: "discord-main".into(),
                        adapter_id: "discord".into(),
                        settings: json!({"bot_token": "literal"}),
                    },
                ],
                &[
                    ccb_proto::room::AdapterRoomConfig {
                        room_id: "qq:group/${var:group_id}".into(),
                        adapter_id: "qq".into(),
                        connection_id: "qq-main".into(),
                        settings: json!({}),
                    },
                    ccb_proto::room::AdapterRoomConfig {
                        room_id: "discord:channel/1".into(),
                        adapter_id: "discord".into(),
                        connection_id: "discord-main".into(),
                        settings: json!({"webhook_url": "${var:webhook_url}"}),
                    },
                ],
            )
            .unwrap();
    }
    let (connections, rooms) = ccb_store::load_adapter_config(&path, "qq").unwrap();
    assert_eq!(connections[0].settings["url"], "ws://127.0.0.1:53001/");
    assert_eq!(connections[0].settings["token"], "literal-token");
    assert_eq!(rooms[0].room_id, "qq:group/200000000001");
    let (discord_connections, discord_rooms) =
        ccb_store::load_adapter_config(&path, "discord").unwrap();
    assert_eq!(
        discord_rooms[0].settings["webhook_url"],
        "https://example.test/hook"
    );
    assert_eq!(discord_connections[0].settings["bot_token"], "literal");
    let store = SqliteStore::open(&path).unwrap();
    let raw_rooms = store.list_adapter_rooms().unwrap();
    assert!(
        raw_rooms
            .iter()
            .any(|room| room.room_id == "qq:group/${var:group_id}")
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn backfill_reply_relations_repairs_legacy_generated_and_single_reply_rows() {
    use ccb_proto::message::Message;

    let path = temp_db_path("reply-backfill");
    let room_id = RoomId::new("qq:group/1");
    let target_id = MessageId::new("target-1");
    let mut store = SqliteStore::open(&path).unwrap();
    let target = Message::new(
        target_id.clone(),
        room_id.clone(),
        "alice".into(),
        json!({"text": "original"}),
    );
    store.insert_message(target).unwrap();

    let mut legacy_generated = Message::new(
        MessageId::new("generated-legacy"),
        room_id.clone(),
        "assistant".into(),
        json!({
            "text": "reply",
            "segments": [
                {"type": "quote", "message_id": "target-1"},
                {"type": "quote", "message_id": "missing-target"}
            ]
        }),
    );
    legacy_generated.reply_to = None;
    legacy_generated.reply_to_message_ids.clear();

    let mut legacy_single = Message::new(
        MessageId::new("single-legacy"),
        room_id.clone(),
        "alice".into(),
        json!({"text": "single"}),
    );
    legacy_single.reply_to = Some(target_id.clone());
    legacy_single.reply_to_message_ids.clear();

    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        for message in [&legacy_generated, &legacy_single] {
            conn.execute(
                "INSERT INTO messages(id, origin_room_id, native_message_id, data)
                 VALUES (?1, ?2, NULL, ?3)",
                rusqlite::params![
                    message.id.as_str(),
                    message.origin_room_id.as_str(),
                    serde_json::to_string(message).unwrap()
                ],
            )
            .unwrap();
        }
    }

    assert_eq!(store.backfill_reply_relations().unwrap(), 2);
    assert_eq!(store.backfill_reply_relations().unwrap(), 0);

    let repaired_generated = store
        .get_message(&MessageId::new("generated-legacy"))
        .unwrap();
    assert_eq!(repaired_generated.reply_to, Some(target_id.clone()));
    assert_eq!(
        repaired_generated.reply_to_message_ids,
        vec![target_id.clone()]
    );

    let repaired_single = store.get_message(&MessageId::new("single-legacy")).unwrap();
    assert_eq!(repaired_single.reply_to, Some(target_id.clone()));
    assert_eq!(repaired_single.reply_to_message_ids, vec![target_id]);
    drop(store);
    let _ = std::fs::remove_file(&path);
}
