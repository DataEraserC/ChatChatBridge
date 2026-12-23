use ccb_proto::adapter_wire::{
    ADAPTER_WIRE_VERSION, AdapterToHost, HostToAdapter, SenderBinding, WireResult,
};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{AdapterId, MessageId, RoomId, SenderId};
use ccb_proto::port::{DeliverOutcome, DeliverRequest, InboundEnvelope, IngestOutcome, PortError};
use ccb_proto::profile::{
    AvatarData, AvatarInput, AvatarRepresentation, AvatarSet, RoomProfile, SenderProfile,
};
use ccb_proto::room::Room;
use serde_json::json;

fn roundtrip<T>(message: &T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    serde_json::from_value(serde_json::to_value(message).unwrap()).unwrap()
}

#[test]
fn adapter_wire_messages_round_trip() {
    let register = AdapterToHost::Register {
        version: ADAPTER_WIRE_VERSION,
        adapter_id: AdapterId::new("fixture"),
        rooms: vec![Room::new(
            RoomId::new("fixture:room/1"),
            AdapterId::new("fixture"),
        )],
        senders: vec![SenderBinding {
            room_id: RoomId::new("fixture:room/1"),
            sender_id: SenderId::new("fixture-agent"),
            profile: Some(SenderProfile {
                nickname: Some("Agent".into()),
                card: None,
                avatar: None,
            }),
        }],
        room_profiles: vec![RoomProfile {
            room_id: RoomId::new("fixture:room/1"),
            name: Some("Fixture Room".into()),
            avatar: Some(AvatarSet::new(vec![
                AvatarInput::Blob {
                    media_type: "image/png".into(),
                    data_base64: "aGVsbG8=".into(),
                },
                AvatarInput::PublicUrl {
                    url: "https://cdn.example/avatar.png".into(),
                },
            ])),
        }],
        features: Vec::new(),
    };
    assert_eq!(roundtrip(&register), register);

    let update_room = AdapterToHost::UpdateRoom {
        room_id: RoomId::new("fixture:room/1"),
        name: Some("Renamed".into()),
        avatar: None,
    };
    assert_eq!(roundtrip(&update_room), update_room);

    let ingest = AdapterToHost::Ingest {
        request_id: 1,
        envelope: InboundEnvelope {
            room_id: RoomId::new("fixture:room/1"),
            sender_id: SenderId::new("alice"),
            native_message_id: "native-1".into(),
            content: ccb_proto::content::text_content("hi"),
            reply_to_native_ids: Vec::new(),
            origin_bridge_id: None,
            sender_profile: None,
        },
    };
    assert_eq!(roundtrip(&ingest), ingest);

    let host_ingest_result = HostToAdapter::IngestResult {
        request_id: 1,
        result: WireResult::Ok {
            value: IngestOutcome::Accepted {
                message_id: MessageId::new("msg-1"),
            },
        },
    };
    assert_eq!(roundtrip(&host_ingest_result), host_ingest_result);

    let deliver = HostToAdapter::Deliver {
        request_id: 2,
        request: DeliverRequest {
            message_id: MessageId::new("msg-1"),
            target_room_id: RoomId::new("fixture:room/2"),
            origin_room_id: RoomId::new("fixture:room/1"),
            speaker: "u1".into(),
            content: ccb_proto::content::text_content("hi"),
            content_sources: Vec::new(),
            origin_room_name: Some("Room".into()),
            origin_room_avatar: Some(AvatarSet::new(vec![
                AvatarRepresentation::PublicUrl {
                    url: "https://cdn.example/avatar.png".into(),
                },
                AvatarRepresentation::Blob {
                    hash: "h1".into(),
                    media_type: "image/png".into(),
                },
            ])),
            sender_name: Some("Alice".into()),
            sender_avatar: None,
            merged_room_ids: Vec::new(),
            reply_targets: Vec::new(),
        },
    };
    assert_eq!(roundtrip(&deliver), deliver);

    let deliver_result = AdapterToHost::DeliverResult {
        request_id: 2,
        result: WireResult::Ok {
            value: DeliverOutcome::Sent {
                parts: ccb_proto::message::whole_parts(vec!["out-1".into()]),
            },
        },
    };
    assert_eq!(roundtrip(&deliver_result), deliver_result);

    let delivery_update = AdapterToHost::DeliveryUpdate {
        message_id: MessageId::new("msg-1"),
        target_room_id: RoomId::new("fixture:room/2"),
        outcome: DeliverOutcome::Failed {
            error: "background session/load failed".into(),
            retryable: false,
        },
    };
    assert_eq!(roundtrip(&delivery_update), delivery_update);

    let skipped_update = AdapterToHost::DeliveryUpdate {
        message_id: MessageId::new("msg-1"),
        target_room_id: RoomId::new("fixture:room/2"),
        outcome: DeliverOutcome::Skipped {
            reason: "room policy mention_all_only".into(),
        },
    };
    assert_eq!(roundtrip(&skipped_update), skipped_update);

    let fetch_avatar = AdapterToHost::FetchAvatar {
        request_id: 4,
        hash: "abc123".into(),
    };
    assert_eq!(roundtrip(&fetch_avatar), fetch_avatar);

    let avatar_blob = HostToAdapter::AvatarBlob {
        request_id: 4,
        result: WireResult::Ok {
            value: AvatarData {
                media_type: "image/png".into(),
                data_base64: "aGVsbG8=".into(),
            },
        },
    };
    assert_eq!(roundtrip(&avatar_blob), avatar_blob);

    let error = HostToAdapter::IngestResult {
        request_id: 3,
        result: WireResult::Err {
            error: PortError {
                code: ErrorCode::TargetNotFound,
                message: "unknown room".into(),
                retryable: false,
            },
        },
    };
    assert_eq!(roundtrip(&error), error);
    assert_eq!(roundtrip(&HostToAdapter::Shutdown), HostToAdapter::Shutdown);
}

#[test]
fn adapter_wire_is_tagged_and_versioned() {
    let value = serde_json::to_value(AdapterToHost::Log {
        message: "ready".into(),
    })
    .unwrap();
    assert_eq!(value, json!({"type": "log", "message": "ready"}));

    let update = serde_json::to_value(AdapterToHost::DeliveryUpdate {
        message_id: MessageId::new("msg-1"),
        target_room_id: RoomId::new("fixture:room/2"),
        outcome: DeliverOutcome::Unknown {
            error: Some("ack lost".into()),
        },
    })
    .unwrap();
    assert_eq!(update["type"], "delivery_update");
    assert_eq!(update["outcome"]["status"], "unknown");

    let value = serde_json::to_value(HostToAdapter::Shutdown).unwrap();
    assert_eq!(value, json!({"type": "shutdown"}));

    let register = serde_json::to_value(AdapterToHost::Register {
        version: ADAPTER_WIRE_VERSION,
        adapter_id: AdapterId::new("fixture"),
        rooms: Vec::new(),
        senders: Vec::new(),
        room_profiles: Vec::new(),
        features: Vec::new(),
    })
    .unwrap();
    assert_eq!(register["type"], "register");
    assert_eq!(register["version"], ADAPTER_WIRE_VERSION);
    let legacy = serde_json::from_value::<AdapterToHost>(json!({
        "type": "register",
        "version": ADAPTER_WIRE_VERSION,
        "adapter_id": "fixture"
    }))
    .unwrap();
    assert_eq!(
        legacy,
        AdapterToHost::Register {
            version: ADAPTER_WIRE_VERSION,
            adapter_id: AdapterId::new("fixture"),
            rooms: Vec::new(),
            senders: Vec::new(),
            room_profiles: Vec::new(),
            features: Vec::new(),
        }
    );

    assert!(
        serde_json::from_value::<AdapterToHost>(json!({
            "type": "bogus"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<HostToAdapter>(json!({
            "type": "deliver",
            "request_id": 1,
            "request": {
                "message_id": "m1",
                "target_room_id": "r1",
                "origin_room_id": "r0",
                "speaker": "u1",
                "content": {"text": "hi"},
                "extra": true
            }
        }))
        .is_err()
    );
}
