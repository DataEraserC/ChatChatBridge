//! 测试用外部适配器进程：通过 adapter_wire 协议注册、入站、接收投递。

use ccb_proto::adapter_wire::{
    ADAPTER_WIRE_VERSION, AdapterRegistration, AdapterReloadOutcome, AdapterToHost, HostToAdapter,
    WireResult,
};
use ccb_proto::ids::{AdapterId, RoomId, SenderId};
use ccb_proto::port::{DeliverOutcome, InboundEnvelope};
use ccb_proto::profile::{AvatarInput, AvatarSet, RoomProfile, SenderProfile};
use ccb_proto::room::Room;
use serde_json::json;
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, BufWriter, Write};

struct Args {
    adapter_id: String,
    rooms: Vec<String>,
    inbound_room: Option<String>,
    sender_id: String,
    room_name: Option<String>,
    sender_name: Option<String>,
    sender_avatar: AvatarSet<AvatarInput>,
    room_avatar: AvatarSet<AvatarInput>,
    fetch_avatar: Option<String>,
    updates: Vec<(String, String)>,
    text: String,
    capture: Option<String>,
    start_capture: Option<String>,
    crash_after_deliver_once: Option<String>,
    ingest_count: u64,
    ingest_delay_ms: u64,
    register_version: u32,
    background_failure: bool,
    reload_rooms: Option<Vec<String>>,
    reload_capture: Option<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut adapter_id = "fixture".to_string();
    let mut rooms: Option<Vec<String>> = None;
    let mut inbound_room = None;
    let mut sender_id = "fixture-user".to_string();
    let mut room_name = None;
    let mut sender_name = None;
    let mut sender_avatar = Vec::new();
    let mut room_avatar = Vec::new();
    let mut fetch_avatar = None;
    let mut updates = Vec::new();
    let mut text = "hello".to_string();
    let mut capture = None;
    let mut start_capture = None;
    let mut crash_after_deliver_once = None;
    let mut ingest_count = 1;
    let mut ingest_delay_ms = 0;
    let mut register_version = ADAPTER_WIRE_VERSION;
    let mut background_failure = false;
    let mut reload_rooms: Option<Vec<String>> = None;
    let mut reload_capture = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut next = || args.next().ok_or_else(|| format!("{arg} requires a value"));
        match arg.as_str() {
            "--adapter-id" => adapter_id = next()?,
            "--rooms" => {
                rooms = Some(
                    next()?
                        .split(',')
                        .map(str::trim)
                        .filter(|room| !room.is_empty())
                        .map(str::to_string)
                        .collect(),
                );
            }
            "--inbound-room" => inbound_room = Some(next()?),
            "--sender-id" => sender_id = next()?,
            "--room-name" => room_name = Some(next()?),
            "--sender-name" => sender_name = Some(next()?),
            "--sender-avatar" => {
                sender_avatar.push(AvatarInput::Blob {
                    media_type: "image/png".into(),
                    data_base64: next()?,
                });
            }
            "--sender-avatar-url" => {
                sender_avatar.push(AvatarInput::public_url(next()?));
            }
            "--room-avatar-url" => {
                room_avatar.push(AvatarInput::public_url(next()?));
            }
            "--fetch-avatar" => fetch_avatar = Some(next()?),
            "--update-room" => {
                let value = next()?;
                let (room_id, name) = value.split_once('=').ok_or_else(|| {
                    format!("invalid --update-room {value:?}; expected <room_id>=<name>")
                })?;
                if room_id.trim().is_empty() || name.trim().is_empty() {
                    return Err("--update-room requires non-empty room_id and name".into());
                }
                updates.push((room_id.trim().to_string(), name.trim().to_string()));
            }
            "--text" => text = next()?,
            "--capture" => capture = Some(next()?),
            "--start-capture" => start_capture = Some(next()?),
            "--crash-after-deliver-once" => crash_after_deliver_once = Some(next()?),
            "--ingest-count" => {
                ingest_count = next()?
                    .parse::<u64>()
                    .map_err(|error| format!("invalid --ingest-count: {error}"))?;
            }
            "--ingest-delay-ms" => {
                ingest_delay_ms = next()?
                    .parse::<u64>()
                    .map_err(|error| format!("invalid --ingest-delay-ms: {error}"))?;
            }
            "--background-failure" => background_failure = true,
            "--reload-rooms" => {
                reload_rooms = Some(
                    next()?
                        .split(',')
                        .map(str::trim)
                        .filter(|room| !room.is_empty())
                        .map(str::to_string)
                        .collect(),
                );
            }
            "--reload-capture" => reload_capture = Some(next()?),
            "--register-version" => {
                register_version = next()?
                    .parse::<u32>()
                    .map_err(|error| format!("invalid --register-version: {error}"))?;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let rooms = rooms.unwrap_or_else(|| {
        vec![
            format!("{adapter_id}:room/1"),
            format!("{adapter_id}:room/2"),
        ]
    });
    Ok(Args {
        adapter_id,
        rooms,
        inbound_room,
        sender_id,
        room_name,
        sender_name,
        sender_avatar: AvatarSet::new(sender_avatar),
        room_avatar: AvatarSet::new(room_avatar),
        fetch_avatar,
        updates,
        text,
        capture,
        start_capture,
        crash_after_deliver_once,
        ingest_count,
        ingest_delay_ms,
        register_version,
        background_failure,
        reload_rooms,
        reload_capture,
    })
}

fn send(out: &mut impl Write, message: &AdapterToHost) -> io::Result<()> {
    let line = serde_json::to_string(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    writeln!(out, "{line}")?;
    out.flush()
}

fn main() {
    if let Err(error) = run() {
        eprintln!("ccb-adapter-fixture: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let adapter_id = AdapterId::new(args.adapter_id.clone());
    let rooms: Vec<Room> = args
        .rooms
        .iter()
        .map(|room| Room::new(RoomId::new(room.clone()), adapter_id.clone()))
        .collect();
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());
    if let Some(path) = &args.start_capture {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| format!("open start capture {path}: {error}"))?;
        writeln!(
            file,
            "{}",
            json!({"pid": std::process::id(), "adapter_id": args.adapter_id})
        )
        .map_err(|error| format!("write start capture {path}: {error}"))?;
        file.flush()
            .map_err(|error| format!("flush start capture {path}: {error}"))?;
    }
    let room_profiles = match (&args.room_name, &args.room_avatar, rooms.first()) {
        (Some(name), avatar, Some(room)) => vec![RoomProfile {
            room_id: room.id.clone(),
            name: Some(name.clone()),
            avatar: Some(avatar.clone()).filter(|avatar| !avatar.is_empty()),
        }],
        (None, avatar, Some(room)) if !avatar.is_empty() => vec![RoomProfile {
            room_id: room.id.clone(),
            name: None,
            avatar: Some(avatar.clone()),
        }],
        _ => Vec::new(),
    };
    let sender_profile =
        (args.sender_name.is_some() || !args.sender_avatar.is_empty()).then(|| SenderProfile {
            nickname: args.sender_name.clone(),
            card: None,
            avatar: Some(args.sender_avatar.clone()).filter(|avatar| !avatar.is_empty()),
        });
    send(
        &mut writer,
        &AdapterToHost::Register {
            version: args.register_version,
            adapter_id: adapter_id.clone(),
            rooms: rooms.clone(),
            senders: Vec::new(),
            room_profiles: room_profiles.clone(),
            features: Vec::new(),
        },
    )
    .map_err(|error| format!("send register: {error}"))?;
    for (room_id, name) in &args.updates {
        send(
            &mut writer,
            &AdapterToHost::UpdateRoom {
                room_id: RoomId::new(room_id.clone()),
                name: Some(name.clone()),
                avatar: None,
            },
        )
        .map_err(|error| format!("send room update: {error}"))?;
    }
    if let Some(room) = &args.inbound_room {
        if args.ingest_delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(args.ingest_delay_ms));
        }
        for index in 1..=args.ingest_count {
            send(
                &mut writer,
                &AdapterToHost::Ingest {
                    request_id: index,
                    envelope: InboundEnvelope {
                        room_id: RoomId::new(room.clone()),
                        sender_id: SenderId::new(args.sender_id.clone()),
                        native_message_id: format!("fixture-native-{index}").into(),
                        content: ccb_proto::content::text_content(args.text.clone()),
                        reply_to_native_ids: Vec::new(),
                        origin_bridge_id: None,
                        sender_profile: sender_profile.clone(),
                    },
                },
            )
            .map_err(|error| format!("send ingest: {error}"))?;
        }
    }

    let mut line = String::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| format!("read host message: {error}"))?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let message: HostToAdapter = serde_json::from_str(trimmed)
            .map_err(|error| format!("decode host message {trimmed}: {error}"))?;
        match message {
            HostToAdapter::Deliver {
                request_id,
                request,
            } => {
                let mut fetched_avatar = None;
                if let Some(hash) = &args.fetch_avatar {
                    send(
                        &mut writer,
                        &AdapterToHost::FetchAvatar {
                            request_id: 9001,
                            hash: hash.clone(),
                        },
                    )
                    .map_err(|error| format!("send fetch avatar: {error}"))?;
                    line.clear();
                    let read = reader
                        .read_line(&mut line)
                        .map_err(|error| format!("read avatar response: {error}"))?;
                    if read == 0 {
                        return Err("host closed before avatar response".into());
                    }
                    let response: HostToAdapter = serde_json::from_str(line.trim())
                        .map_err(|error| format!("decode avatar response: {error}"))?;
                    match response {
                        HostToAdapter::AvatarBlob {
                            request_id: 9001,
                            result: WireResult::Ok { value },
                        } => fetched_avatar = Some(value),
                        other => {
                            return Err(format!("unexpected avatar response: {other:?}"));
                        }
                    }
                }
                if let Some(path) = &args.capture {
                    let mut file = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                        .map_err(|error| format!("open capture {path}: {error}"))?;
                    let mut record = json!({
                        "request_id": request_id,
                        "request": request,
                    });
                    if let Some(avatar) = &fetched_avatar {
                        record["avatar"] = json!(avatar);
                    }
                    writeln!(file, "{record}")
                        .map_err(|error| format!("write capture {path}: {error}"))?;
                    file.flush()
                        .map_err(|error| format!("flush capture {path}: {error}"))?;
                }
                if let Some(path) = &args.crash_after_deliver_once
                    && !std::path::Path::new(path).exists()
                {
                    std::fs::write(path, b"crashed")
                        .map_err(|error| format!("write crash marker {path}: {error}"))?;
                    return Err("scripted crash after deliver request".into());
                }
                send(
                    &mut writer,
                    &AdapterToHost::DeliverResult {
                        request_id,
                        result: WireResult::Ok {
                            value: DeliverOutcome::Sent {
                                parts: vec![ccb_proto::message::DeliveryPart::whole(format!(
                                    "fixture-{}",
                                    request.message_id
                                ))],
                            },
                        },
                    },
                )
                .map_err(|error| format!("send deliver result: {error}"))?;
                if args.background_failure {
                    send(
                        &mut writer,
                        &AdapterToHost::DeliveryUpdate {
                            message_id: request.message_id,
                            target_room_id: request.target_room_id,
                            outcome: DeliverOutcome::Failed {
                                error: "fixture background failure".into(),
                                retryable: false,
                            },
                        },
                    )
                    .map_err(|error| format!("send delivery update: {error}"))?;
                }
            }
            HostToAdapter::IngestResult { .. } | HostToAdapter::AvatarBlob { .. } => {}
            HostToAdapter::ReloadConfig { request_id } => {
                if let Some(path) = &args.reload_capture {
                    let mut file = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                        .map_err(|error| format!("open reload capture {path}: {error}"))?;
                    writeln!(file, "{}", json!({"request_id": request_id}))
                        .map_err(|error| format!("write reload capture {path}: {error}"))?;
                    file.flush()
                        .map_err(|error| format!("flush reload capture {path}: {error}"))?;
                }
                let (reloaded_rooms, reloaded_profiles) = match &args.reload_rooms {
                    Some(list) => (
                        list.iter()
                            .map(|room| Room::new(RoomId::new(room.clone()), adapter_id.clone()))
                            .collect(),
                        Vec::new(),
                    ),
                    None => (rooms.clone(), room_profiles.clone()),
                };
                send(
                    &mut writer,
                    &AdapterToHost::Reloaded {
                        request_id,
                        result: WireResult::Ok {
                            value: AdapterReloadOutcome {
                                registration: AdapterRegistration {
                                    rooms: reloaded_rooms,
                                    senders: Vec::new(),
                                    room_profiles: reloaded_profiles,
                                },
                                restart_required: false,
                            },
                        },
                    },
                )
                .map_err(|error| format!("send reload result: {error}"))?;
            }
            HostToAdapter::EphemeralReply { .. } | HostToAdapter::RecallMessage { .. } => {}
            HostToAdapter::Shutdown => break,
        }
    }
    Ok(())
}
