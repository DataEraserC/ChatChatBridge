//! 外部适配器进程协议：stdio 行分隔 JSON。
//!
//! 适配器作为独立子进程运行，不链接进 `ccb`。启动后第一条有效消息必须是
//! `register`；之后双方可双向发送 `ingest` / `deliver` / 结果 / 日志。

use crate::ids::{AdapterId, MessageId, RoomId, SenderId};
use crate::port::{DeliverOutcome, DeliverRequest, InboundEnvelope, IngestOutcome, PortError};
use crate::profile::{AvatarData, AvatarInput, AvatarSet, RoomProfile, SenderProfile};
use crate::room::Room;
use serde::{Deserialize, Serialize};

pub const ADAPTER_WIRE_VERSION: u32 = 6;

/// 适配器替某个房间声明的 MCP 工具调用身份；宿主要求工具调用与之一致。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SenderBinding {
    pub room_id: RoomId,
    pub sender_id: SenderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<SenderProfile>,
}

/// 适配器当前注册的房间、MCP sender 绑定与初始资料；用于启动注册和配置热重载。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterRegistration {
    #[serde(default)]
    pub rooms: Vec<Room>,
    #[serde(default)]
    pub senders: Vec<SenderBinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub room_profiles: Vec<RoomProfile>,
}

/// 适配器响应配置重载的结果；`restart_required` 表示新配置只能由重启后的进程生效。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterReloadOutcome {
    pub registration: AdapterRegistration,
    #[serde(default, skip_serializing_if = "is_false")]
    pub restart_required: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AdapterToHost {
    Register {
        version: u32,
        adapter_id: AdapterId,
        #[serde(default)]
        rooms: Vec<Room>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
        #[serde(default)]
        senders: Vec<SenderBinding>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        room_profiles: Vec<RoomProfile>,
    },
    UpdateRoom {
        room_id: RoomId,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        avatar: Option<AvatarSet<AvatarInput>>,
    },
    Ingest {
        request_id: u64,
        envelope: InboundEnvelope,
    },
    DeliverResult {
        request_id: u64,
        result: WireResult<DeliverOutcome>,
    },
    EphemeralReplyResult {
        request_id: u64,
        result: WireResult<DeliverOutcome>,
    },
    RecallMessageResult {
        request_id: u64,
        result: WireResult<RecallOutcome>,
    },
    DeliveryUpdate {
        message_id: MessageId,
        target_room_id: RoomId,
        outcome: DeliverOutcome,
    },
    /// 平台侧消息删除/撤回事件；由适配器按房间原生消息 ID 上报。
    MessageRemoved {
        room_id: RoomId,
        native_message_id: String,
        kind: crate::message::MessageRemovalKind,
    },
    Reloaded {
        request_id: u64,
        result: WireResult<AdapterReloadOutcome>,
    },
    FetchAvatar {
        request_id: u64,
        hash: String,
    },
    Log {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostToAdapter {
    Deliver {
        request_id: u64,
        request: DeliverRequest,
    },
    /// 发送一条不落库的临时回复（如“正在处理”），由宿主决定何时撤回。
    EphemeralReply {
        request_id: u64,
        request: DeliverRequest,
    },
    /// 尝试撤回此前由适配器发送的临时消息。
    RecallMessage {
        request_id: u64,
        room_id: RoomId,
        native_message_id: String,
    },
    IngestResult {
        request_id: u64,
        result: WireResult<IngestOutcome>,
    },
    ReloadConfig {
        request_id: u64,
    },
    AvatarBlob {
        request_id: u64,
        result: WireResult<AvatarData>,
    },
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum RecallOutcome {
    Recalled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum WireResult<T> {
    Ok { value: T },
    Err { error: PortError },
}
