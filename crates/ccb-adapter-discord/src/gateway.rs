//! Discord Bot Gateway 入站：wss 连接、心跳与重连，只上报 `MESSAGE_CREATE` 原始事件。

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::mpsc::Sender;
use std::time::Duration;
use tokio::sync::watch;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;

const GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
// GUILDS | GUILD_MESSAGES | DIRECT_MESSAGES | MESSAGE_CONTENT
const INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 12) | (1 << 15);
const RECONNECT_MIN: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

pub enum GatewayEvent {
    Message(Value),
    MessageDelete(Value),
    MessageDeleteBulk(Value),
    Log(String),
}

pub fn spawn(
    bot_token: String,
    tx: Sender<GatewayEvent>,
) -> (std::thread::JoinHandle<()>, watch::Sender<bool>) {
    let (stop_tx, stop_rx) = watch::channel(false);
    let handle = std::thread::Builder::new()
        .name("ccb-discord-gateway".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = tx.send(GatewayEvent::Log(format!(
                        "create discord gateway runtime: {error}"
                    )));
                    return;
                }
            };
            runtime.block_on(run_loop(bot_token, tx, stop_rx));
        })
        .expect("spawn discord gateway thread");
    (handle, stop_tx)
}

async fn run_loop(bot_token: String, tx: Sender<GatewayEvent>, mut stop: watch::Receiver<bool>) {
    let mut backoff = RECONNECT_MIN;
    loop {
        if *stop.borrow() {
            return;
        }
        let result = run_connection(GATEWAY_URL, &bot_token, &tx, &mut stop).await;
        match result {
            Ok(()) => {
                backoff = RECONNECT_MIN;
            }
            Err(error) => {
                let _ = tx.send(GatewayEvent::Log(format!("discord gateway: {error}")));
                tokio::select! {
                    _ = stop.changed() => return,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(RECONNECT_MAX);
            }
        }
    }
}

async fn run_connection(
    url: &str,
    bot_token: &str,
    tx: &Sender<GatewayEvent>,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    if *stop.borrow() {
        return Ok(());
    }
    let (mut ws, _) = tokio::time::timeout(CONNECT_TIMEOUT, connect_async(url))
        .await
        .map_err(|_| "connect: timeout".to_string())?
        .map_err(|error| format!("connect: {error}"))?;
    let mut heartbeat: Option<Duration> = None;
    let mut next_heartbeat: Option<tokio::time::Instant> = None;
    let mut awaiting_ack = false;
    let mut seq: Option<i64> = None;
    let mut identified = false;

    loop {
        let next = if let Some(deadline) = next_heartbeat {
            tokio::select! {
                _ = stop.changed() => return Ok(()),
                message = ws.next() => Some(message),
                _ = tokio::time::sleep_until(deadline) => None,
            }
        } else {
            tokio::select! {
                _ = stop.changed() => return Ok(()),
                message = ws.next() => Some(message),
            }
        };
        let Some(next) = next else {
            if awaiting_ack {
                return Err("heartbeat ACK not received".into());
            }
            send_heartbeat(&mut ws, seq).await?;
            awaiting_ack = true;
            if let Some(interval) = heartbeat {
                next_heartbeat = Some(tokio::time::Instant::now() + interval);
            }
            continue;
        };
        let Some(message) = next else {
            return Err("connection closed".into());
        };
        let message = message.map_err(|error| format!("read: {error}"))?;
        let text = match message {
            WsMessage::Text(text) => text.to_string(),
            WsMessage::Ping(payload) => {
                ws.send(WsMessage::Pong(payload))
                    .await
                    .map_err(|error| format!("pong: {error}"))?;
                continue;
            }
            WsMessage::Close(_) => return Err("closed by server".into()),
            WsMessage::Binary(_) | WsMessage::Pong(_) | WsMessage::Frame(_) => continue,
        };
        let payload: Value =
            serde_json::from_str(&text).map_err(|error| format!("decode: {error}"))?;
        if let Some(value) = payload.get("s").and_then(Value::as_i64) {
            seq = Some(value);
        }
        match payload.get("op").and_then(Value::as_u64) {
            Some(10) => {
                let interval_ms = payload
                    .pointer("/d/heartbeat_interval")
                    .and_then(Value::as_u64)
                    .unwrap_or(41_250);
                let interval = Duration::from_millis(interval_ms.max(1_000));
                heartbeat = Some(interval);
                next_heartbeat = Some(tokio::time::Instant::now() + interval);
                if !identified {
                    let identify = json!({
                        "op": 2,
                        "d": {
                            "token": bot_token,
                            "intents": INTENTS,
                            "properties": {"os": "linux", "browser": "ccb", "device": "ccb"}
                        }
                    });
                    ws.send(WsMessage::Text(identify.to_string().into()))
                        .await
                        .map_err(|error| format!("identify: {error}"))?;
                    identified = true;
                }
            }
            Some(1) => {
                send_heartbeat(&mut ws, seq).await?;
                awaiting_ack = true;
                if let Some(interval) = heartbeat {
                    next_heartbeat = Some(tokio::time::Instant::now() + interval);
                }
            }
            Some(11) => awaiting_ack = false,
            Some(7) => return Err("server requested reconnect".into()),
            Some(9) => return Err("invalid session".into()),
            Some(0) => {
                let event = payload.get("t").and_then(Value::as_str).unwrap_or_default();
                if event == "READY" {
                    let user = payload
                        .pointer("/d/user/username")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let _ = tx.send(GatewayEvent::Log(format!("gateway ready as {user}")));
                }
                if event == "MESSAGE_CREATE"
                    && let Some(data) = payload.get("d")
                    && tx.send(GatewayEvent::Message(data.clone())).is_err()
                {
                    return Ok(());
                }
                if event == "MESSAGE_DELETE"
                    && let Some(data) = payload.get("d")
                    && tx.send(GatewayEvent::MessageDelete(data.clone())).is_err()
                {
                    return Ok(());
                }
                if event == "MESSAGE_DELETE_BULK"
                    && let Some(data) = payload.get("d")
                    && tx
                        .send(GatewayEvent::MessageDeleteBulk(data.clone()))
                        .is_err()
                {
                    return Ok(());
                }
            }
            _ => {}
        }
    }
}

async fn send_heartbeat(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    seq: Option<i64>,
) -> Result<(), String> {
    let heartbeat = json!({"op": 1, "d": seq});
    ws.send(WsMessage::Text(heartbeat.to_string().into()))
        .await
        .map_err(|error| format!("heartbeat: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn identifies_with_message_content_and_forwards_message_create() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let hello = json!({"op": 10, "d": {"heartbeat_interval": 60_000}});
            ws.send(WsMessage::Text(hello.to_string().into()))
                .await
                .unwrap();
            let identify = ws.next().await.unwrap().unwrap();
            let text = match identify {
                WsMessage::Text(text) => text.to_string(),
                other => panic!("expected text identify, got {other:?}"),
            };
            let identify: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(identify["op"], 2);
            let intents = identify["d"]["intents"].as_u64().unwrap();
            assert_eq!(intents & (1 << 15), 1 << 15);
            let ready = json!({"op": 0, "s": 1, "t": "READY", "d": {"user": {"username": "ccb"}}});
            ws.send(WsMessage::Text(ready.to_string().into()))
                .await
                .unwrap();
            let message = json!({
                "op": 0,
                "s": 2,
                "t": "MESSAGE_CREATE",
                "d": {"id": "m1", "channel_id": "1", "content": "hi"}
            });
            ws.send(WsMessage::Text(message.to_string().into()))
                .await
                .unwrap();
            ws.close(None).await.unwrap();
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let client = tokio::spawn(async move {
            run_connection(&format!("ws://{addr}"), "placeholder", &tx, &mut stop_rx).await
        });
        let result = tokio::time::timeout(Duration::from_secs(5), client)
            .await
            .unwrap()
            .unwrap();
        assert!(result.is_err(), "connection should end with server close");
        server.await.unwrap();
        drop(stop_tx);
        let events = rx.try_iter().collect::<Vec<_>>();
        assert!(events.iter().any(|event| matches!(
            event,
            GatewayEvent::Log(message) if message == "gateway ready as ccb"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            GatewayEvent::Message(data) if data["id"] == "m1" && data["content"] == "hi"
        )));
    }

    #[tokio::test]
    async fn reconnects_when_heartbeat_ack_is_missing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let hello = json!({"op": 10, "d": {"heartbeat_interval": 1_000}});
            ws.send(WsMessage::Text(hello.to_string().into()))
                .await
                .unwrap();
            let identify = ws.next().await.unwrap().unwrap();
            assert!(identify.is_text());
            let ready = json!({"op": 0, "s": 1, "t": "READY", "d": {"user": {"username": "ccb"}}});
            ws.send(WsMessage::Text(ready.to_string().into()))
                .await
                .unwrap();
            // 读取心跳但不回复 op 11；客户端应在下一心跳周期主动断开重连。
            let heartbeat = tokio::time::timeout(Duration::from_secs(3), ws.next())
                .await
                .expect("client should send a heartbeat")
                .unwrap()
                .unwrap();
            let text = match heartbeat {
                WsMessage::Text(text) => text.to_string(),
                other => panic!("expected text heartbeat, got {other:?}"),
            };
            let heartbeat: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(heartbeat["op"], 1);
            let _ = tokio::time::timeout(Duration::from_secs(3), ws.next()).await;
        });
        let (tx, _rx) = std::sync::mpsc::channel();
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let client = tokio::spawn(async move {
            run_connection(&format!("ws://{addr}"), "placeholder", &tx, &mut stop_rx).await
        });
        let result = tokio::time::timeout(Duration::from_secs(8), client)
            .await
            .expect("client should detect missing heartbeat ACK")
            .unwrap();
        assert_eq!(result.unwrap_err(), "heartbeat ACK not received");
        server.await.unwrap();
        drop(stop_tx);
    }
}
