//! 外部适配器进程协议：stdio 行分隔 JSON。
//!
//! 适配器作为独立子进程运行，不链接进 `ccb`。启动后第一条有效消息必须是
//! `register`；之后双方可双向发送 `ingest` / `deliver` / 结果 / 日志。

use crate::ids::AdapterId;
use crate::port::{DeliverOutcome, DeliverRequest, InboundEnvelope, IngestOutcome, PortError};
use crate::room::Room;
use serde::{Deserialize, Serialize};

pub const ADAPTER_WIRE_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AdapterToHost {
    Register {
        version: u32,
        adapter_id: AdapterId,
        #[serde(default)]
        rooms: Vec<Room>,
    },
    Ingest {
        request_id: u64,
        envelope: InboundEnvelope,
    },
    DeliverResult {
        request_id: u64,
        result: WireResult<DeliverOutcome>,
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
    IngestResult {
        request_id: u64,
        result: WireResult<IngestOutcome>,
    },
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum WireResult<T> {
    Ok { value: T },
    Err { error: PortError },
}
