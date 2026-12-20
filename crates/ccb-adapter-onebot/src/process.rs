//! 独立 OneBot 11 适配器进程：通过 `adapter_wire` 向 CCB 注册房间、
//! 上报入站消息并执行投递。

use crate::client::{OneBotClient, SEND_TIMEOUT};
use crate::event::{parse_event, send_action_for_room};
use crate::policy::{DeliveryPolicy, DeliveryPolicyStore};
use ccb_proto::adapter_wire::{ADAPTER_WIRE_VERSION, AdapterToHost, HostToAdapter, WireResult};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{AdapterId, RoomId};
use ccb_proto::port::{DeliverOutcome, DeliverRequest, PortError};
use ccb_proto::room::Room;
use serde_json::Value;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Config {
    pub adapter_id: String,
    pub account: String,
    pub url: String,
    pub token: Option<String>,
    pub rooms: Vec<String>,
    pub state_db: Option<String>,
    pub send_timeout: Duration,
}

impl Config {
    pub fn parse<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut adapter_id = "qq".to_string();
        let mut account = "qq".to_string();
        let mut url: Option<String> = None;
        let mut rooms = Vec::new();
        let mut state_db = None;
        let mut send_timeout_ms = SEND_TIMEOUT.as_millis() as u64;
        let mut args = args.into_iter().map(Into::into);
        while let Some(arg) = args.next() {
            let mut next = || args.next().ok_or_else(|| format!("{arg} requires a value"));
            match arg.as_str() {
                "--adapter-id" => adapter_id = next()?,
                "--account" => account = next()?,
                "--url" => url = Some(next()?),
                "--rooms" => {
                    rooms = next()?
                        .split(',')
                        .map(str::trim)
                        .filter(|room| !room.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                "--state-db" => state_db = Some(next()?),
                "--send-timeout-ms" => {
                    send_timeout_ms = next()?
                        .parse::<u64>()
                        .map_err(|error| format!("invalid --send-timeout-ms: {error}"))?;
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        if adapter_id.is_empty() {
            return Err("--adapter-id must not be empty".into());
        }
        if account.is_empty() {
            return Err("--account must not be empty".into());
        }
        if state_db
            .as_deref()
            .is_some_and(|path| path.trim().is_empty())
        {
            return Err("--state-db must not be empty".into());
        }
        let url = url.ok_or_else(|| "missing --url".to_string())?;
        let token = std::env::var("CCB_ONEBOT_TOKEN")
            .ok()
            .filter(|token| !token.trim().is_empty());
        Ok(Self {
            adapter_id,
            account,
            url,
            token,
            rooms,
            state_db,
            send_timeout: Duration::from_millis(send_timeout_ms.max(1)),
        })
    }
}

#[derive(Debug, Clone)]
pub enum CliCommand {
    Run(Config),
    SetPolicy {
        state_db: String,
        room_id: String,
        policy: DeliveryPolicy,
    },
    GetPolicy {
        state_db: String,
        room_id: String,
    },
}

impl CliCommand {
    pub fn parse<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let args: Vec<String> = args.into_iter().map(Into::into).collect();
        if args
            .iter()
            .any(|arg| arg == "--set-policy" || arg == "--get-policy")
        {
            return Self::parse_policy_command(args);
        }
        Config::parse(args).map(Self::Run)
    }

    fn parse_policy_command(args: Vec<String>) -> Result<Self, String> {
        let mut state_db: Option<String> = None;
        let mut set_policy: Option<String> = None;
        let mut get_policy: Option<String> = None;
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let mut next = || args.next().ok_or_else(|| format!("{arg} requires a value"));
            match arg.as_str() {
                "--state-db" => state_db = Some(next()?),
                "--set-policy" => {
                    if set_policy.is_some() || get_policy.is_some() {
                        return Err("use exactly one of --set-policy or --get-policy".into());
                    }
                    set_policy = Some(next()?);
                }
                "--get-policy" => {
                    if set_policy.is_some() || get_policy.is_some() {
                        return Err("use exactly one of --set-policy or --get-policy".into());
                    }
                    get_policy = Some(next()?);
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        let state_db = state_db
            .filter(|path| !path.trim().is_empty())
            .ok_or_else(|| "missing --state-db".to_string())?;
        if let Some(value) = set_policy {
            let (room_id, policy) = value.split_once('=').ok_or_else(|| {
                format!("invalid --set-policy {value:?}; expected <room_id>=<policy>")
            })?;
            let room_id = room_id.trim();
            validate_room_id(room_id)?;
            let policy = policy.trim().parse::<DeliveryPolicy>()?;
            return Ok(Self::SetPolicy {
                state_db,
                room_id: room_id.to_string(),
                policy,
            });
        }
        if let Some(room_id) = get_policy {
            let room_id = room_id.trim();
            validate_room_id(room_id)?;
            return Ok(Self::GetPolicy {
                state_db,
                room_id: room_id.to_string(),
            });
        }
        Err("missing --set-policy or --get-policy".into())
    }

    pub fn execute(self) -> Result<(), String> {
        match self {
            Self::Run(config) => run(config),
            Self::SetPolicy {
                state_db,
                room_id,
                policy,
            } => {
                validate_room_id(&room_id)?;
                let store = DeliveryPolicyStore::open(&state_db)?;
                store.set_policy(&RoomId::new(room_id.clone()), policy)?;
                println!("{room_id}={}", policy.as_str());
                Ok(())
            }
            Self::GetPolicy { state_db, room_id } => {
                validate_room_id(&room_id)?;
                let store = DeliveryPolicyStore::open(&state_db)?;
                let policy = store.policy_for(&RoomId::new(room_id))?;
                println!("{}", policy.as_str());
                Ok(())
            }
        }
    }
}

fn validate_room_id(room_id: &str) -> Result<(), String> {
    if room_id.is_empty() {
        return Err("room_id must not be empty".into());
    }
    send_action_for_room(&RoomId::new(room_id))
        .map(|_| ())
        .map_err(|error| format!("invalid room_id {room_id:?}: {error}"))
}

pub fn run(config: Config) -> Result<(), String> {
    let adapter_id = AdapterId::new(config.adapter_id.clone());
    let rooms: Vec<Room> = config
        .rooms
        .iter()
        .map(|room| {
            let room_id = room.trim();
            if !room_id.starts_with(&format!("{}:", config.account)) {
                return Err(format!(
                    "room {room_id} does not match account prefix {}:",
                    config.account
                ));
            }
            Ok(Room::new(RoomId::new(room_id), adapter_id.clone()))
        })
        .collect::<Result<_, String>>()?;

    let policy_store = match &config.state_db {
        Some(path) => Some(DeliveryPolicyStore::open(path)?),
        None => None,
    };

    let stdout = io::stdout();
    let mut writer = BufWriter::new(stdout.lock());
    send(
        &mut writer,
        &AdapterToHost::Register {
            version: ADAPTER_WIRE_VERSION,
            adapter_id: adapter_id.clone(),
            rooms,
            senders: Vec::new(),
        },
    )
    .map_err(|error| format!("send register: {error}"))?;

    let (host_tx, host_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("ccb-onebot-stdin".into())
        .spawn(move || {
            let stdin = io::stdin();
            let mut reader = BufReader::new(stdin.lock());
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let message = serde_json::from_str::<HostToAdapter>(trimmed)
                            .map_err(|error| format!("decode host message {trimmed}: {error}"));
                        if host_tx.send(message).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = host_tx.send(Err(format!("read host message: {error}")));
                        break;
                    }
                }
            }
            let _ = host_tx.send(Err("host closed stdin".into()));
        })
        .map_err(|error| format!("spawn stdin reader: {error}"))?;

    let mut link = Link {
        url: config.url,
        token: config.token,
        timeout: config.send_timeout,
        policy: policy_store,
        client: None,
        next_connect: Instant::now(),
        last_connect_log: Instant::now() - Duration::from_secs(10),
    };
    let mut ingest_seq = 0u64;
    loop {
        match host_rx.try_recv() {
            Ok(Ok(message)) => {
                match handle_host_message(message, &mut writer, &config.account, &mut link)? {
                    HostAction::Continue => {}
                    HostAction::Shutdown => break,
                }
            }
            Ok(Err(error)) => {
                if error == "host closed stdin" {
                    break;
                }
                return Err(error);
            }
            Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => {}
        }

        let events = link.poll(Duration::from_millis(10));
        if !events.is_empty() {
            for event in events {
                match parse_event(&event, &config.account) {
                    Ok(Some(parsed)) => {
                        ingest_seq += 1;
                        send(
                            &mut writer,
                            &AdapterToHost::Ingest {
                                request_id: ingest_seq,
                                envelope: parsed.envelope,
                            },
                        )
                        .map_err(|error| format!("send ingest: {error}"))?;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        send(
                            &mut writer,
                            &AdapterToHost::Log {
                                message: format!("bad onebot event: {error}"),
                            },
                        )
                        .map_err(|error| format!("send log: {error}"))?;
                    }
                }
            }
        }
    }
    Ok(())
}

enum HostAction {
    Continue,
    Shutdown,
}

fn handle_host_message(
    message: HostToAdapter,
    writer: &mut impl Write,
    account: &str,
    link: &mut Link,
) -> Result<HostAction, String> {
    match message {
        HostToAdapter::Deliver {
            request_id,
            request,
        } => {
            let result = link.deliver(request);
            let result = match result {
                Ok(outcome) => WireResult::Ok { value: outcome },
                Err(error) => WireResult::Err { error },
            };
            send(writer, &AdapterToHost::DeliverResult { request_id, result })
                .map_err(|error| format!("send deliver result: {error}"))?;
            Ok(HostAction::Continue)
        }
        HostToAdapter::IngestResult { request_id, result } => {
            if let WireResult::Err { error } = result {
                let _ = send(
                    writer,
                    &AdapterToHost::Log {
                        message: format!(
                            "ingest {request_id} failed for account {account}: {:?} {}",
                            error.code, error.message
                        ),
                    },
                );
            }
            Ok(HostAction::Continue)
        }
        HostToAdapter::Shutdown => Ok(HostAction::Shutdown),
    }
}

struct Link {
    url: String,
    token: Option<String>,
    timeout: Duration,
    policy: Option<DeliveryPolicyStore>,
    client: Option<OneBotClient>,
    next_connect: Instant,
    last_connect_log: Instant,
}

impl Link {
    fn ensure_client(&mut self) -> Result<&mut OneBotClient, PortError> {
        if self.client.is_none() {
            let now = Instant::now();
            if now < self.next_connect {
                return Err(PortError {
                    code: ErrorCode::Internal,
                    message: "onebot is not connected".into(),
                    retryable: true,
                });
            }
            match OneBotClient::connect(&self.url, self.token.as_deref()) {
                Ok(client) => {
                    self.client = Some(client);
                    eprintln!("ccb-adapter-onebot: connected to {}", self.url);
                }
                Err(error) => {
                    self.next_connect = now + Duration::from_secs(1);
                    if now.duration_since(self.last_connect_log) >= Duration::from_secs(10) {
                        self.last_connect_log = now;
                        eprintln!(
                            "ccb-adapter-onebot: connect to {} failed: {error}",
                            self.url
                        );
                    }
                    return Err(PortError {
                        code: ErrorCode::Internal,
                        message: format!("onebot connect failed: {error}"),
                        retryable: true,
                    });
                }
            }
        }
        self.client.as_mut().ok_or_else(|| PortError {
            code: ErrorCode::Internal,
            message: "onebot is not connected".into(),
            retryable: true,
        })
    }

    fn poll(&mut self, wait: Duration) -> Vec<Value> {
        let events = match self.ensure_client() {
            Ok(client) => client.poll_events(wait),
            Err(_) => {
                std::thread::sleep(wait);
                Vec::new()
            }
        };
        if self.client.as_ref().is_some_and(OneBotClient::is_closed) {
            eprintln!("ccb-adapter-onebot: connection closed");
            self.client = None;
            self.next_connect = Instant::now() + Duration::from_millis(500);
        }
        events
    }

    fn deliver(&mut self, request: DeliverRequest) -> Result<DeliverOutcome, PortError> {
        if let Some(store) = &self.policy {
            let policy = store
                .policy_for(&request.target_room_id)
                .map_err(|message| PortError {
                    code: ErrorCode::Internal,
                    message: format!("load delivery policy: {message}"),
                    retryable: false,
                })?;
            if let Some(reason) = policy.skip_reason(&request.content) {
                return Ok(DeliverOutcome::Skipped {
                    reason: reason.to_string(),
                });
            }
        }
        let timeout = self.timeout;
        let outcome = self.ensure_client()?.deliver(request, timeout);
        if self.client.as_ref().is_some_and(OneBotClient::is_closed) {
            self.client = None;
            self.next_connect = Instant::now() + Duration::from_millis(500);
        }
        outcome
    }
}

fn send(out: &mut impl Write, message: &AdapterToHost) -> io::Result<()> {
    let line = serde_json::to_string(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    writeln!(out, "{line}")?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_flags_and_reject_missing_url() {
        let config = Config::parse([
            "--adapter-id",
            "qq2",
            "--account",
            "qq2",
            "--url",
            "ws://127.0.0.1:53021/",
            "--rooms",
            "qq2:group/1, qq2:private/2",
            "--state-db",
            "state/onebot.sqlite3",
            "--send-timeout-ms",
            "2500",
        ])
        .unwrap();
        assert_eq!(config.adapter_id, "qq2");
        assert_eq!(config.account, "qq2");
        assert_eq!(config.url, "ws://127.0.0.1:53021/");
        assert_eq!(config.rooms, ["qq2:group/1", "qq2:private/2"]);
        assert_eq!(config.state_db.as_deref(), Some("state/onebot.sqlite3"));
        assert_eq!(config.send_timeout, Duration::from_millis(2500));
        assert!(Config::parse(["--adapter-id", "qq"]).is_err());
    }

    #[test]
    fn parse_policy_management_command() {
        match CliCommand::parse([
            "--state-db",
            "state/onebot.sqlite3",
            "--set-policy",
            "qq:group/123=mention_all_only",
        ])
        .unwrap()
        {
            CliCommand::SetPolicy {
                state_db,
                room_id,
                policy,
            } => {
                assert_eq!(state_db, "state/onebot.sqlite3");
                assert_eq!(room_id, "qq:group/123");
                assert_eq!(policy, DeliveryPolicy::MentionAllOnly);
            }
            other => panic!("expected set policy, got {other:?}"),
        }
        assert!(
            CliCommand::parse([
                "--state-db",
                "state/onebot.sqlite3",
                "--set-policy",
                "bad-room=mention_all_only",
            ])
            .is_err()
        );
        assert!(CliCommand::parse(["--set-policy", "qq:group/1=all"]).is_err());
    }
}
