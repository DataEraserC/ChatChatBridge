use crate::event::{render_delivery, send_action_for_room};
use crate::ws::{WsClient, WsError};
use ccb_proto::error::ErrorCode;
use ccb_proto::port::{DeliverOutcome, DeliverRequest, PortError};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const SEND_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    Ws(WsError),
    Timeout,
    BadJson(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Ws(e) => write!(f, "{e}"),
            ClientError::Timeout => f.write_str("onebot action timed out"),
            ClientError::BadJson(m) => write!(f, "bad json frame: {m}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// OneBot 11 正向 WS 客户端：同步动作调用 + 推送事件排队。
/// 单线程使用：`call` 等待回包期间读到的其它帧会留在 `events` 里。
pub struct OneBotClient {
    ws: WsClient,
    action_seq: u64,
    events: VecDeque<Value>,
}

impl OneBotClient {
    pub fn connect(url: &str, token: Option<&str>) -> Result<Self, ClientError> {
        Ok(Self {
            ws: WsClient::connect(url, token).map_err(ClientError::Ws)?,
            action_seq: 0,
            events: VecDeque::new(),
        })
    }

    fn call_raw(
        &mut self,
        action: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ClientError> {
        self.action_seq += 1;
        let echo = format!("ccb-{}", self.action_seq);
        let frame = json!({"action": action, "params": params, "echo": echo});
        self.ws
            .send_text(&frame.to_string())
            .map_err(ClientError::Ws)?;
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(ClientError::Timeout);
            }
            let text = match self.ws.read_text(deadline - now).map_err(ClientError::Ws)? {
                Some(text) => text,
                None => return Err(ClientError::Timeout),
            };
            let value: Value =
                serde_json::from_str(&text).map_err(|e| ClientError::BadJson(e.to_string()))?;
            if value.get("echo").and_then(Value::as_str) == Some(echo.as_str()) {
                return Ok(value);
            }
            self.events.push_back(value);
        }
    }

    /// 调用 OneBot 动作并等待同 `echo` 的响应。
    pub fn call_action(
        &mut self,
        action: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ClientError> {
        self.call_raw(action, params, timeout)
    }

    /// 取走已排队事件并再等待最多 `timeout` 读一条新事件。返回原始事件 JSON。
    pub fn poll_events(&mut self, timeout: Duration) -> Vec<Value> {
        let mut out: Vec<Value> = self.events.drain(..).collect();
        match self.ws.read_text(timeout) {
            Ok(Some(text)) => {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    if value.get("echo").is_some() {
                        self.events.push_back(value);
                    } else {
                        out.push(value);
                    }
                }
            }
            Ok(None) => {}
            Err(WsError::Closed) => {}
            Err(_) => {}
        }
        out
    }

    pub fn is_closed(&self) -> bool {
        self.ws.is_closed()
    }

    pub fn deliver(
        &mut self,
        request: DeliverRequest,
        timeout: Duration,
    ) -> Result<DeliverOutcome, PortError> {
        let (action, mut params) =
            send_action_for_room(&request.target_room_id).map_err(|m| PortError {
                code: ErrorCode::InvalidArgument,
                message: m,
                retryable: false,
            })?;
        let message = render_delivery(&request).map_err(|m| PortError {
            code: ErrorCode::InvalidArgument,
            message: m,
            retryable: false,
        })?;
        if let Some(object) = params.as_object_mut() {
            object.insert("message".into(), Value::Array(message));
        }
        match self.call_raw(action, params, timeout) {
            Ok(response) => Ok(parse_deliver_response(&response)),
            Err(ClientError::Timeout) => Ok(DeliverOutcome::Unknown {
                error: Some("onebot send timed out; delivery may still have happened".into()),
            }),
            Err(error) => Err(PortError {
                code: ErrorCode::Internal,
                message: error.to_string(),
                retryable: true,
            }),
        }
    }
}

pub fn parse_deliver_response(response: &Value) -> DeliverOutcome {
    let retcode = response
        .get("retcode")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    if retcode != 0 && retcode != 1 {
        let detail = response
            .get("wording")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| response.get("message").and_then(Value::as_str))
            .unwrap_or("platform rejected");
        return DeliverOutcome::Failed {
            error: format!("{detail} (retcode {retcode})"),
            retryable: false,
        };
    }
    let native_id = response
        .get("data")
        .and_then(|data| data.get("message_id").or_else(|| data.get("id")))
        .and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_default();
    DeliverOutcome::Sent { native_id }
}
