use ccb_proto::action::{Action, ActionStatus, ResolvedTarget, TargetKind};
use ccb_proto::dispatch::{Dispatch, DispatchOp, DispatchOpStatus, DispatchOpType, DispatchStatus};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::*;
use ccb_proto::message::{Delivery, DeliveryKey, DeliveryStatus, Message, MessageProjection};
use ccb_proto::permission::{
    Approval, ApprovalSnapshot, ApprovalStatus, AuditEntry, PermissionChars, PermissionRequest,
    ToolClass, Verdict,
};
use ccb_proto::port::DeliverRequest;
use ccb_proto::profile::{AvatarRef, AvatarSet};
use ccb_proto::room::{MergedRoom, MergedRoomMembership, Room, RoomMember, SenderRef};
use ccb_proto::tool::{ToolDescriptor, ToolLayer};
use serde_json::{Value, json};

fn sender(room: &str, sender: &str) -> SenderRef {
    SenderRef::new(RoomId::new(room), SenderId::new(sender))
}

#[test]
fn room_has_one_shape_and_no_kind_field() {
    let platform = Room::new(RoomId::new("qq:1"), AdapterId::new("onebot-snowluma"));
    let agent = Room::new(RoomId::new("opencode:1"), AdapterId::new("opencode"));
    let pv = serde_json::to_value(&platform).unwrap();
    let av = serde_json::to_value(&agent).unwrap();

    let mut pkeys: Vec<_> = pv.as_object().unwrap().keys().cloned().collect();
    let mut akeys: Vec<_> = av.as_object().unwrap().keys().cloned().collect();
    pkeys.sort();
    akeys.sort();
    assert_eq!(pkeys, ["adapter_id", "capabilities", "id"]);
    assert_eq!(pkeys, akeys);
    assert!(pv.get("kind").is_none());

    let with_kind = json!({
        "id": "qq:1",
        "adapter_id": "onebot-snowluma",
        "capabilities": {},
        "kind": "platform"
    });
    assert!(serde_json::from_value::<Room>(with_kind).is_err());
}

#[test]
fn action_target_kind_only_allows_merged_room_or_room() {
    let base = json!({
        "id": "act-1",
        "action_type": "ccb:send",
        "source_room_id": "qq:1",
        "sender": {"room_id": "qq:1", "sender_id": "u1"},
        "effective_sender": {"room_id": "qq:1", "sender_id": "u1"},
        "target_kind": "merged_room",
        "target_id": "merged-1",
        "args": {"text": "hi"},
        "permission_chars": [],
        "status": "pending"
    });
    let merged: Action = serde_json::from_value(base.clone()).unwrap();
    assert_eq!(merged.target_kind, TargetKind::MergedRoom);
    assert_eq!(
        merged.resolved_target(),
        ResolvedTarget::MergedRoom(MergedRoomId::new("merged-1"))
    );

    let mut room_json = base.clone();
    room_json["target_kind"] = json!("room");
    room_json["target_id"] = json!("qq:1");
    let room: Action = serde_json::from_value(room_json).unwrap();
    assert_eq!(room.target_kind, TargetKind::Room);
    assert_eq!(
        room.resolved_target(),
        ResolvedTarget::Room(RoomId::new("qq:1"))
    );

    for invalid in ["platform", "agent", "system", "sender"] {
        let mut bad = base.clone();
        bad["target_kind"] = json!(invalid);
        assert!(
            serde_json::from_value::<Action>(bad).is_err(),
            "target_kind {invalid} must be rejected"
        );
    }
}

#[test]
fn deliver_request_carries_canonical_content_and_logical_source_only() {
    let msg = Message::new(
        MessageId::new("m1"),
        RoomId::new("qq:1"),
        "u1".into(),
        json!({"text": "/status"}),
    );
    let delivery = Delivery {
        message_id: msg.id.clone(),
        target_room_id: RoomId::new("qq:2"),
        status: DeliveryStatus::Pending,
        native_ids: Vec::new(),
        error: None,
        skip_reason: None,
    };
    let delivery_json = serde_json::to_value(&delivery).unwrap();
    assert!(delivery_json.get("rendered_content").is_none());

    let request = DeliverRequest {
        message_id: msg.id,
        target_room_id: delivery.target_room_id,
        origin_room_id: msg.origin_room_id,
        speaker: msg.speaker,
        content: msg.content.clone(),
        origin_room_name: None,
        origin_room_avatar: None,
        sender_name: None,
        sender_avatar: None,
        merged_room_ids: Vec::new(),
        reply_targets: Vec::new(),
    };
    let request_json = serde_json::to_value(&request).unwrap();
    assert_eq!(request_json["content"], json!({"text": "/status"}));
    assert_eq!(request_json["origin_room_id"], "qq:1");
    assert_eq!(request_json["speaker"], "u1");
    assert!(request_json.get("rendered_content").is_none());
    assert!(request_json.get("merged_room_ids").is_none());
    assert!(request_json.get("reply_targets").is_none());

    let shared = DeliverRequest {
        merged_room_ids: vec![
            ccb_proto::ids::MergedRoomId::new("M1"),
            ccb_proto::ids::MergedRoomId::new("M2"),
        ],
        ..request
    };
    let shared_json = serde_json::to_value(&shared).unwrap();
    assert_eq!(shared_json["merged_room_ids"], json!(["M1", "M2"]));
    assert_eq!(
        serde_json::from_value::<DeliverRequest>(shared_json).unwrap(),
        shared
    );

    let with_reply = DeliverRequest {
        reply_targets: vec![ccb_proto::port::ReplyTarget {
            message_id: MessageId::new("m0"),
            speaker: "agent".into(),
            sender_name: Some("Agent".into()),
            text: Some("original".into()),
        }],
        ..shared
    };
    let with_reply_json = serde_json::to_value(&with_reply).unwrap();
    assert_eq!(with_reply_json["reply_targets"][0]["message_id"], "m0");
    assert_eq!(with_reply_json["reply_targets"][0]["speaker"], "agent");
    assert_eq!(
        serde_json::from_value::<DeliverRequest>(with_reply_json).unwrap(),
        with_reply
    );
}

#[test]
fn delivery_dedup_key_is_message_id_and_target_room_only() {
    let base = Delivery {
        message_id: MessageId::new("m1"),
        target_room_id: RoomId::new("qq:2"),
        status: DeliveryStatus::Pending,
        native_ids: Vec::new(),
        error: None,
        skip_reason: None,
    };
    let mut retried = base.clone();
    retried.status = DeliveryStatus::Sent;
    retried.native_ids = vec!["native-9".into()];
    retried.error = Some("transient".into());
    assert_eq!(base.key(), retried.key());
    assert_eq!(
        base.key(),
        DeliveryKey {
            message_id: MessageId::new("m1"),
            target_room_id: RoomId::new("qq:2"),
        }
    );

    let mut other_room = base.clone();
    other_room.target_room_id = RoomId::new("qq:3");
    assert_ne!(base.key(), other_room.key());

    let mut other_msg = base.clone();
    other_msg.message_id = MessageId::new("m2");
    assert_ne!(base.key(), other_msg.key());
}

#[test]
fn delivery_roundtrips_native_ids_and_rejects_legacy_fields() {
    let delivery = Delivery {
        message_id: MessageId::new("m1"),
        target_room_id: RoomId::new("qq:2"),
        status: DeliveryStatus::Sent,
        native_ids: vec!["part-1".into(), "part-2".into()],
        error: None,
        skip_reason: None,
    };
    let value = serde_json::to_value(&delivery).unwrap();
    assert_eq!(value["status"], "sent");
    assert_eq!(value["native_ids"], json!(["part-1", "part-2"]));
    assert_eq!(serde_json::from_value::<Delivery>(value).unwrap(), delivery);

    let skipped = Delivery {
        message_id: MessageId::new("m1"),
        target_room_id: RoomId::new("qq:2"),
        status: DeliveryStatus::Skipped,
        native_ids: Vec::new(),
        error: None,
        skip_reason: Some("only @all is broadcast".into()),
    };
    let value = serde_json::to_value(&skipped).unwrap();
    assert_eq!(value["status"], "skipped");
    assert_eq!(value["skip_reason"], "only @all is broadcast");
    assert_eq!(serde_json::from_value::<Delivery>(value).unwrap(), skipped);

    for legacy in [
        json!({
            "message_id": "m1",
            "target_room_id": "qq:2",
            "status": "pending",
            "native_id": null,
            "error": null
        }),
        json!({
            "message_id": "m1",
            "target_room_id": "qq:2",
            "status": "sent",
            "native_id": "old-1",
            "additional_native_ids": ["old-2"],
            "error": null
        }),
    ] {
        assert!(serde_json::from_value::<Delivery>(legacy).is_err());
    }
}

#[test]
fn sender_identity_is_room_and_sender_id_only() {
    let s = sender("qq:1", "u1");
    let v = serde_json::to_value(&s).unwrap();
    let obj = v.as_object().unwrap();
    assert_eq!(obj.len(), 2);
    assert_eq!(obj["room_id"], "qq:1");
    assert_eq!(obj["sender_id"], "u1");

    for forbidden in ["kind", "type", "subject"] {
        let bad = json!({"room_id": "qq:1", "sender_id": "u1", forbidden: "human"});
        assert!(serde_json::from_value::<SenderRef>(bad).is_err());
    }
}

#[test]
fn permission_request_has_sender_refs_and_no_subject_type() {
    let req = PermissionRequest {
        id: RequestId::new("req-1"),
        action_id: ActionId::new("act-1"),
        requester: sender("opencode:1", "agent"),
        effective_sender: sender("opencode:1", "agent"),
        source_room_id: RoomId::new("opencode:1"),
        tool: "ccb:send".into(),
        args: json!({"text": "hi"}),
        class_a_f: ToolClass::A,
        permission_chars: PermissionChars::default(),
        actor_merged_room_id: None,
        targets: Vec::new(),
        bootstrap_admin: false,
    };
    let v = serde_json::to_value(&req).unwrap();
    let obj = v.as_object().unwrap();
    for required in [
        "requester",
        "effective_sender",
        "source_room_id",
        "class_a_f",
    ] {
        assert!(obj.contains_key(required), "missing {required}");
    }
    for forbidden in ["subject", "sender_type", "principal_kind"] {
        assert!(obj.get(forbidden).is_none(), "unexpected {forbidden}");
    }
    assert_eq!(obj["class_a_f"], "A");
}

#[test]
fn room_member_proto_view_has_no_admin_or_freeform_scopes() {
    let member: RoomMember = serde_json::from_value(json!({
        "sender": {"room_id": "qq:1", "sender_id": "u1"}
    }))
    .unwrap();
    assert!(member.roles.is_empty());
    assert!(member.permission_chars.is_empty());

    let admin: RoomMember = serde_json::from_value(json!({
        "sender": {"room_id": "qq:1", "sender_id": "owner"},
        "roles": ["admin"],
        "permission_chars": ["m", "r"]
    }))
    .unwrap();
    assert!(admin.permission_chars.contains("r"));
    let v = serde_json::to_value(&admin).unwrap();
    assert!(v.get("is_system_admin").is_none());
    assert!(v.get("scopes").is_none());
    let rejected = serde_json::from_value::<RoomMember>(json!({
        "sender": {"room_id": "qq:1", "sender_id": "owner"},
        "is_system_admin": true
    }));
    assert!(rejected.is_err());
    for forbidden in ["kind", "type", "subject"] {
        assert!(v.get(forbidden).is_none());
    }
}

#[test]
fn verdict_is_only_allow_or_deny() {
    assert_eq!(
        serde_json::from_value::<Verdict>(json!("allow")).unwrap(),
        Verdict::Allow
    );
    assert_eq!(
        serde_json::from_value::<Verdict>(json!("deny")).unwrap(),
        Verdict::Deny
    );
    for invalid in ["abstain", "reject", "pending", "auto_approve"] {
        assert!(
            serde_json::from_value::<Verdict>(json!(invalid)).is_err(),
            "verdict {invalid} must be rejected"
        );
    }
}

#[test]
fn approval_binds_original_snapshot_and_ticket() {
    let req = PermissionRequest {
        id: RequestId::new("req-1"),
        action_id: ActionId::new("act-1"),
        requester: sender("qq:1", "u1"),
        effective_sender: sender("qq:1", "u1"),
        source_room_id: RoomId::new("qq:1"),
        tool: "ccb:su".into(),
        args: json!({"target": "userA", "action": "ccb:send", "args": {"text": "hi"}}),
        class_a_f: ToolClass::C,
        permission_chars: PermissionChars::from_iter(["w".to_string()]),
        actor_merged_room_id: None,
        targets: Vec::new(),
        bootstrap_admin: false,
    };
    let snapshot = ApprovalSnapshot::from_request(&req);
    assert!(snapshot.matches(&req));

    let approval = Approval {
        id: ApprovalId::new("apr-1"),
        request_id: req.id.clone(),
        status: ApprovalStatus::Pending,
        requester: req.requester.clone(),
        effective_sender: req.effective_sender.clone(),
        approver: sender("qq:1", "userA"),
        ttl: 300,
        ticket_id: TicketId::new("ticket-1"),
        snapshot: snapshot.clone(),
    };

    let mut changed = req.clone();
    changed.args = json!({"target": "userA", "action": "ccb:send", "args": {"text": "evil"}});
    assert!(!snapshot.matches(&changed));
    assert!(!approval.snapshot.matches(&changed));

    let v = serde_json::to_value(&approval).unwrap();
    for required in ["request_id", "ttl", "ticket_id", "snapshot", "approver"] {
        assert!(v.get(required).is_some(), "missing {required}");
    }
    assert!(approval.snapshot.matches(&req));
    let roundtrip: Approval = serde_json::from_value(v).unwrap();
    assert_eq!(roundtrip, approval);
}

#[test]
fn tool_descriptor_layer_and_name_must_match() {
    let mk = |name: &str, layer: ToolLayer| ToolDescriptor {
        name: name.into(),
        plugin_id: PluginId::new("core"),
        layer,
        class_a_f: ToolClass::A,
        permission_chars: PermissionChars::default(),
        input_schema: json!({"type": "object"}),
        execution: json!({"kind": "builtin"}),
    };

    assert!(mk("ccb:send", ToolLayer::Neutral).validate().is_ok());
    assert!(mk("ccb:dispatch", ToolLayer::Neutral).validate().is_ok());
    assert!(mk("ccb:su", ToolLayer::NeutralHighRisk).validate().is_ok());
    assert!(mk("qq:poke", ToolLayer::Curated).validate().is_ok());
    assert!(mk("qq:raw", ToolLayer::Raw).validate().is_ok());

    assert!(mk("qq:poke", ToolLayer::Neutral).validate().is_err());
    assert!(mk("ccb:send", ToolLayer::Curated).validate().is_err());
    assert!(mk("ccb:su", ToolLayer::Neutral).validate().is_err());
    assert!(mk("qq:send", ToolLayer::Raw).validate().is_err());
    assert!(mk("no-colon", ToolLayer::Neutral).validate().is_err());
    assert!(mk("ccb:", ToolLayer::Neutral).validate().is_err());
    assert!(mk("ccb:a:b", ToolLayer::Neutral).validate().is_err());
}

#[test]
fn tool_class_serializes_a_through_f() {
    for (class, s) in [
        (ToolClass::A, "A"),
        (ToolClass::B, "B"),
        (ToolClass::C, "C"),
        (ToolClass::D, "D"),
        (ToolClass::E, "E"),
        (ToolClass::F, "F"),
    ] {
        assert_eq!(serde_json::to_value(class).unwrap(), json!(s));
        assert_eq!(
            serde_json::from_value::<ToolClass>(json!(s)).unwrap(),
            class
        );
    }
    assert!(serde_json::from_value::<ToolClass>(json!("G")).is_err());
}

#[test]
fn all_contract_types_round_trip() {
    let room = Room::new(RoomId::new("qq:1"), AdapterId::new("onebot-snowluma"));
    let merged = MergedRoom {
        id: MergedRoomId::new("m1"),
    };
    let membership = MergedRoomMembership {
        merged_room_id: merged.id.clone(),
        room_id: room.id.clone(),
    };
    let message = Message::new(
        MessageId::new("msg-1"),
        room.id.clone(),
        "u1".into(),
        json!({"text": "hello"}),
    );
    let projection = MessageProjection {
        merged_room_id: merged.id.clone(),
        message_id: message.id.clone(),
        seq: 1,
    };
    let delivery = Delivery {
        message_id: message.id.clone(),
        target_room_id: RoomId::new("discord:1"),
        status: DeliveryStatus::Unknown,
        native_ids: Vec::new(),
        error: Some("ack lost".into()),
        skip_reason: None,
    };
    let action = Action {
        id: ActionId::new("act-1"),
        action_type: "ccb:send".into(),
        source_room_id: room.id.clone(),
        sender: sender("qq:1", "u1"),
        effective_sender: sender("qq:1", "u1"),
        target_kind: TargetKind::Room,
        target_id: "discord:1".into(),
        args: json!({"text": "hello"}),
        permission_chars: PermissionChars::from_iter(["s".to_string()]),
        status: ActionStatus::Succeeded,
    };
    let dispatch = Dispatch {
        id: DispatchId::new("d-1"),
        merged_room_id: merged.id.clone(),
        source_room_id: room.id.clone(),
        status: DispatchStatus::PartiallyFailed,
    };
    let op = DispatchOp {
        dispatch_id: dispatch.id.clone(),
        room_id: room.id.clone(),
        op_index: 0,
        op_type: DispatchOpType::Message,
        status: DispatchOpStatus::Failed,
    };
    let request = PermissionRequest {
        id: RequestId::new("req-1"),
        action_id: action.id.clone(),
        requester: action.sender.clone(),
        effective_sender: action.effective_sender.clone(),
        source_room_id: room.id.clone(),
        tool: action.action_type.clone(),
        args: action.args.clone(),
        class_a_f: ToolClass::A,
        permission_chars: action.permission_chars.clone(),
        actor_merged_room_id: None,
        targets: Vec::new(),
        bootstrap_admin: false,
    };
    let approval = Approval {
        id: ApprovalId::new("apr-1"),
        request_id: request.id.clone(),
        status: ApprovalStatus::Invalidated,
        requester: request.requester.clone(),
        effective_sender: request.effective_sender.clone(),
        approver: sender("qq:1", "admin"),
        ttl: 60,
        ticket_id: TicketId::new("t-1"),
        snapshot: ApprovalSnapshot::from_request(&request),
    };
    let audit = AuditEntry {
        id: AuditEntryId::new("aud-1"),
        request_id: request.id.clone(),
        verdict: Verdict::Allow,
        reason: "wide mode".into(),
    };
    let tool = ToolDescriptor {
        name: "ccb:send".into(),
        plugin_id: PluginId::new("core"),
        layer: ToolLayer::Neutral,
        class_a_f: ToolClass::A,
        permission_chars: PermissionChars::default(),
        input_schema: json!({"type": "object"}),
        execution: json!({"kind": "builtin"}),
    };
    let error = ccb_proto::error::ErrorBody {
        code: ErrorCode::ApprovalRequired,
        message: "needs approval".into(),
    };

    let round = |v: Value| v;
    assert_eq!(
        serde_json::to_value(&room).unwrap(),
        round(serde_json::to_value(&room).unwrap())
    );
    assert_eq!(
        serde_json::from_value::<Room>(serde_json::to_value(&room).unwrap()).unwrap(),
        room
    );
    assert_eq!(
        serde_json::from_value::<MergedRoom>(serde_json::to_value(&merged).unwrap()).unwrap(),
        merged
    );
    assert_eq!(
        serde_json::from_value::<MergedRoomMembership>(serde_json::to_value(&membership).unwrap())
            .unwrap(),
        membership
    );
    assert_eq!(
        serde_json::from_value::<Message>(serde_json::to_value(&message).unwrap()).unwrap(),
        message
    );
    assert_eq!(
        serde_json::from_value::<MessageProjection>(serde_json::to_value(&projection).unwrap())
            .unwrap(),
        projection
    );
    assert_eq!(
        serde_json::from_value::<Delivery>(serde_json::to_value(&delivery).unwrap()).unwrap(),
        delivery
    );
    assert_eq!(
        serde_json::from_value::<Action>(serde_json::to_value(&action).unwrap()).unwrap(),
        action
    );
    assert_eq!(
        serde_json::from_value::<Dispatch>(serde_json::to_value(&dispatch).unwrap()).unwrap(),
        dispatch
    );
    assert_eq!(
        serde_json::from_value::<DispatchOp>(serde_json::to_value(&op).unwrap()).unwrap(),
        op
    );
    assert_eq!(
        serde_json::from_value::<PermissionRequest>(serde_json::to_value(&request).unwrap())
            .unwrap(),
        request
    );
    assert_eq!(
        serde_json::from_value::<Approval>(serde_json::to_value(&approval).unwrap()).unwrap(),
        approval
    );
    assert_eq!(
        serde_json::from_value::<AuditEntry>(serde_json::to_value(&audit).unwrap()).unwrap(),
        audit
    );
    assert_eq!(
        serde_json::from_value::<ToolDescriptor>(serde_json::to_value(&tool).unwrap()).unwrap(),
        tool
    );
    assert_eq!(
        serde_json::from_value::<ccb_proto::error::ErrorBody>(
            serde_json::to_value(&error).unwrap()
        )
        .unwrap(),
        error
    );
}

#[test]
fn room_and_message_accept_legacy_json_without_profile_fields() {
    let room: Room = serde_json::from_value(json!({
        "id": "qq:1",
        "adapter_id": "qq",
        "capabilities": {}
    }))
    .unwrap();
    assert_eq!(room.name, None);
    assert_eq!(room.avatar, None);

    let message: Message = serde_json::from_value(json!({
        "id": "m1",
        "origin_room_id": "qq:1",
        "speaker": "u1",
        "content": {"text": "hi"},
        "reply_to": null,
        "origin_bridge_id": null,
        "native_message_id": null
    }))
    .unwrap();
    assert_eq!(message.origin_room_snapshot_id, None);
    assert_eq!(message.sender_snapshot_id, None);
    assert!(message.reply_targets().is_empty());
    let legacy_reply: Message = serde_json::from_value(json!({
        "id": "m2",
        "origin_room_id": "qq:1",
        "speaker": "u1",
        "content": {"text": "hi"},
        "reply_to": "m0",
        "origin_bridge_id": null,
        "native_message_id": null
    }))
    .unwrap();
    assert_eq!(
        legacy_reply.reply_targets(),
        vec![&MessageId::new("m0")],
        "legacy single reply_to should populate reply_targets"
    );
    let multi_reply: Message = serde_json::from_value(json!({
        "id": "m3",
        "origin_room_id": "qq:1",
        "speaker": "u1",
        "content": {"text": "hi"},
        "reply_to": "m0",
        "reply_to_message_ids": ["m0", "m1"],
        "origin_bridge_id": null,
        "native_message_id": null
    }))
    .unwrap();
    assert_eq!(
        multi_reply.reply_targets(),
        vec![&MessageId::new("m0"), &MessageId::new("m1")]
    );
    let serialized = serde_json::to_value(&multi_reply).unwrap();
    assert_eq!(serialized["reply_to"], "m0");
    assert_eq!(serialized["reply_to_message_ids"], json!(["m0", "m1"]));

    let with_profile = Room {
        name: Some("Room One".into()),
        avatar: Some(AvatarSet::new(vec![AvatarRef::Blob {
            hash: "h1".into(),
            media_type: "image/png".into(),
        }])),
        ..room
    };
    let value = serde_json::to_value(&with_profile).unwrap();
    assert_eq!(value["name"], "Room One");
    assert_eq!(value["avatar"][0]["kind"], "blob");
    assert_eq!(value["avatar"][0]["hash"], "h1");

    let legacy_avatar_room: Room = serde_json::from_value(json!({
        "id": "qq:1",
        "adapter_id": "qq",
        "avatar": {"hash": "h1", "media_type": "image/png"},
        "capabilities": {}
    }))
    .unwrap();
    assert_eq!(
        legacy_avatar_room.avatar,
        Some(AvatarSet::new(vec![AvatarRef::Blob {
            hash: "h1".into(),
            media_type: "image/png".into(),
        }]))
    );

    let legacy_avatar_snapshot: ccb_proto::profile::SenderSnapshot =
        serde_json::from_value(json!({
            "id": "ss-1",
            "room_id": "qq:1",
            "sender_id": "u1",
            "avatar": {"hash": "h1", "media_type": "image/png"}
        }))
        .unwrap();
    assert_eq!(
        legacy_avatar_snapshot.avatar,
        Some(AvatarSet::new(vec![AvatarRef::Blob {
            hash: "h1".into(),
            media_type: "image/png".into(),
        }]))
    );

    let envelope: ccb_proto::port::InboundEnvelope = serde_json::from_value(json!({
        "room_id": "qq:1",
        "sender_id": "u1",
        "native_message_id": "n1",
        "content": {"text": "hi"},
        "reply_to_native_id": "n0"
    }))
    .unwrap();
    assert_eq!(envelope.sender_profile, None);
    assert_eq!(envelope.reply_to_native_ids(), vec!["n0"]);
    assert!(envelope.additional_reply_to_native_ids.is_empty());
    let serialized = serde_json::to_value(&envelope).unwrap();
    assert!(serialized.get("additional_reply_to_native_ids").is_none());
    let multi: ccb_proto::port::InboundEnvelope = serde_json::from_value(json!({
        "room_id": "qq:1",
        "sender_id": "u1",
        "native_message_id": "n1",
        "content": {"text": "hi"},
        "reply_to_native_id": "n0",
        "additional_reply_to_native_ids": ["n1", "n0", " "]
    }))
    .unwrap();
    assert_eq!(multi.reply_to_native_ids(), vec!["n0", "n1"]);
    let request: DeliverRequest = serde_json::from_value(json!({
        "message_id": "m1",
        "target_room_id": "qq:2",
        "origin_room_id": "qq:1",
        "speaker": "u1",
        "content": {"text": "hi"}
    }))
    .unwrap();
    assert_eq!(request.origin_room_name, None);
    assert_eq!(request.sender_name, None);
}
