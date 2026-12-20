//! OneBot 适配器自有的投递策略存储与判定。
//!
//! 策略库与 CCB core 的数据库物理分离；房间策略按目标房间保存在适配器自己的
//! SQLite 中，投递时实时读取，因此外部管理命令修改后无需重启适配器进程。

use ccb_proto::ids::RoomId;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryPolicy {
    /// 投递所有进入该目标房间的消息（默认）。
    All,
    /// 只投递明确包含 `@全体` 的消息；其余消息回报 `Skipped`。
    MentionAllOnly,
}

impl DeliveryPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::MentionAllOnly => "mention_all_only",
        }
    }

    /// 返回跳过原因；`None` 表示允许投递。
    pub fn skip_reason(self, content: &Value) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::MentionAllOnly if content_mentions_all(content) => None,
            Self::MentionAllOnly => {
                Some("room policy mention_all_only: message does not mention @all")
            }
        }
    }
}

impl fmt::Display for DeliveryPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DeliveryPolicy {
    type Err = String;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input.trim() {
            "all" => Ok(Self::All),
            "mention_all_only" => Ok(Self::MentionAllOnly),
            other => Err(format!(
                "unsupported delivery policy {other:?}; expected all or mention_all_only"
            )),
        }
    }
}

/// 规范内容里的 `@全体` 表示为 `{"type":"at","all":true}` 的段。
pub fn content_mentions_all(content: &Value) -> bool {
    content
        .get("segments")
        .and_then(Value::as_array)
        .is_some_and(|segments| {
            segments.iter().any(|segment| {
                segment.get("type").and_then(Value::as_str) == Some("at")
                    && (segment.get("all").and_then(Value::as_bool) == Some(true)
                        || segment.get("target").and_then(Value::as_str) == Some("all"))
            })
        })
}

#[derive(Clone)]
pub struct DeliveryPolicyStore {
    conn: Arc<Mutex<Connection>>,
}

impl DeliveryPolicyStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|error| {
                format!(
                    "create onebot state database directory {}: {error}",
                    parent.display()
                )
            })?;
        }
        let conn = Connection::open(path)
            .map_err(|error| format!("open onebot state database {}: {error}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory()
            .map_err(|error| format!("open onebot state database: {error}"))?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, String> {
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS onebot_delivery_policies (
                 room_id TEXT PRIMARY KEY,
                 delivery_policy TEXT NOT NULL
                     CHECK (delivery_policy IN ('all', 'mention_all_only'))
             );",
        )
        .map_err(|error| format!("init onebot state database schema: {error}"))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>, String> {
        self.conn
            .lock()
            .map_err(|_| "onebot policy store poisoned".to_string())
    }

    pub fn policy_for(&self, room_id: &RoomId) -> Result<DeliveryPolicy, String> {
        let conn = self.lock()?;
        let value: Option<String> = conn
            .query_row(
                "SELECT delivery_policy FROM onebot_delivery_policies WHERE room_id = ?1",
                [room_id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("load delivery policy for room {room_id}: {error}"))?;
        match value {
            Some(value) => value.parse(),
            None => Ok(DeliveryPolicy::All),
        }
    }

    pub fn set_policy(&self, room_id: &RoomId, policy: DeliveryPolicy) -> Result<(), String> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO onebot_delivery_policies(room_id, delivery_policy)
             VALUES (?1, ?2)
             ON CONFLICT(room_id) DO UPDATE SET delivery_policy = excluded.delivery_policy",
            params![room_id.as_str(), policy.as_str()],
        )
        .map_err(|error| format!("save delivery policy for room {room_id}: {error}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_delivery_policies() {
        assert_eq!(
            "all".parse::<DeliveryPolicy>().unwrap(),
            DeliveryPolicy::All
        );
        assert_eq!(
            "mention_all_only".parse::<DeliveryPolicy>().unwrap(),
            DeliveryPolicy::MentionAllOnly
        );
        assert!("everyone".parse::<DeliveryPolicy>().is_err());
    }

    #[test]
    fn mention_all_only_checks_canonical_at_segments() {
        let ordinary = json!({
            "text": "hello",
            "segments": [{"type": "text", "text": "hello"}]
        });
        let mention_user = json!({
            "text": "hi",
            "segments": [
                {"type": "at", "target": "42", "all": false},
                {"type": "text", "text": " hi"}
            ]
        });
        let mention_all = json!({
            "text": "notice",
            "segments": [
                {"type": "at", "target": "", "all": true},
                {"type": "text", "text": " notice"}
            ]
        });

        assert_eq!(DeliveryPolicy::All.skip_reason(&ordinary), None);
        assert_eq!(DeliveryPolicy::All.skip_reason(&mention_all), None);
        assert!(
            DeliveryPolicy::MentionAllOnly
                .skip_reason(&ordinary)
                .is_some()
        );
        assert!(
            DeliveryPolicy::MentionAllOnly
                .skip_reason(&mention_user)
                .is_some()
        );
        assert_eq!(
            DeliveryPolicy::MentionAllOnly.skip_reason(&mention_all),
            None
        );
    }

    #[test]
    fn policy_store_defaults_to_all_and_persists_updates() {
        let store = DeliveryPolicyStore::open_in_memory().unwrap();
        let room = RoomId::new("qq:group/123");
        assert_eq!(store.policy_for(&room).unwrap(), DeliveryPolicy::All);
        store
            .set_policy(&room, DeliveryPolicy::MentionAllOnly)
            .unwrap();
        assert_eq!(
            store.policy_for(&room).unwrap(),
            DeliveryPolicy::MentionAllOnly
        );
        store.set_policy(&room, DeliveryPolicy::All).unwrap();
        assert_eq!(store.policy_for(&room).unwrap(), DeliveryPolicy::All);
    }
}
