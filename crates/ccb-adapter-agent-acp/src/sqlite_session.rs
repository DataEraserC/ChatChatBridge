//! ACP 适配器自有 SQLite 会话存储。
//!
//! 与 core 的 `ccb.sqlite3` 分开存放，只保存 `room_id -> session_id` 映射与
//! 会话期望配置，表结构由 agent 适配器自己负责。

use crate::acp::SessionConfigValue;
use crate::session::{AgentSessionRecord, AgentSessionStatus, AgentSessionStore};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone)]
pub struct SqliteAgentSessionStore {
    conn: Arc<Mutex<Connection>>,
}

impl SqliteAgentSessionStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|error| {
                format!(
                    "create agent session database directory {}: {error}",
                    parent.display()
                )
            })?;
        }
        let conn = Connection::open(path)
            .map_err(|error| format!("open agent session database {}: {error}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory()
            .map_err(|error| format!("open agent session database: {error}"))?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, String> {
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS acp_agent_sessions (
                 room_id TEXT PRIMARY KEY,
                 session_id TEXT,
                 status TEXT NOT NULL,
                 error TEXT,
                 session_mode TEXT,
                 config_options TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS acp_agent_wake_state (
                 room_id TEXT PRIMARY KEY,
                 last_wake_message_id TEXT NOT NULL
             );",
        )
        .map_err(|error| format!("init agent session database schema: {error}"))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>, String> {
        self.conn
            .lock()
            .map_err(|_| "agent session store poisoned".to_string())
    }
}

impl AgentSessionStore for SqliteAgentSessionStore {
    fn load(&self, room_id: &str) -> Result<Option<AgentSessionRecord>, String> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                "SELECT session_id, status, error, session_mode, config_options
                 FROM acp_agent_sessions WHERE room_id = ?1",
                [room_id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| format!("load agent session {room_id}: {error}"))?;
        let Some((session_id, status, error, session_mode, config_options)) = row else {
            return Ok(None);
        };
        let status = match status.as_str() {
            "active" => AgentSessionStatus::Active,
            "broken" => AgentSessionStatus::Broken {
                error: error.unwrap_or_default(),
            },
            other => {
                return Err(format!(
                    "unknown agent session status {other:?} for room {room_id}"
                ));
            }
        };
        let config_options: BTreeMap<String, SessionConfigValue> =
            serde_json::from_str(&config_options)
                .map_err(|error| format!("decode config_options for room {room_id}: {error}"))?;
        Ok(Some(AgentSessionRecord {
            session_id,
            status,
            session_mode,
            config_options,
        }))
    }

    fn save(&self, room_id: &str, record: &AgentSessionRecord) -> Result<(), String> {
        let (status, error) = match &record.status {
            AgentSessionStatus::Active => ("active", None),
            AgentSessionStatus::Broken { error } => ("broken", Some(error.as_str())),
        };
        let config_options = serde_json::to_string(&record.config_options)
            .map_err(|error| format!("encode config_options for room {room_id}: {error}"))?;
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO acp_agent_sessions(
                 room_id, session_id, status, error, session_mode, config_options
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(room_id) DO UPDATE SET
                 session_id = excluded.session_id,
                 status = excluded.status,
                 error = excluded.error,
                 session_mode = excluded.session_mode,
                 config_options = excluded.config_options",
            params![
                room_id,
                record.session_id.as_deref(),
                status,
                error,
                record.session_mode.as_deref(),
                config_options
            ],
        )
        .map_err(|error| format!("save agent session {room_id}: {error}"))?;
        Ok(())
    }

    fn delete(&self, room_id: &str) -> Result<(), String> {
        let conn = self.lock()?;
        conn.execute(
            "DELETE FROM acp_agent_sessions WHERE room_id = ?1",
            [room_id],
        )
        .map_err(|error| format!("delete agent session {room_id}: {error}"))?;
        Ok(())
    }

    fn load_last_wake_message_id(&self, room_id: &str) -> Result<Option<String>, String> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT last_wake_message_id FROM acp_agent_wake_state WHERE room_id = ?1",
            [room_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("load last wake message id for room {room_id}: {error}"))
    }

    fn save_last_wake_message_id(&self, room_id: &str, message_id: &str) -> Result<(), String> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO acp_agent_wake_state(room_id, last_wake_message_id)
             VALUES (?1, ?2)
             ON CONFLICT(room_id) DO UPDATE SET
                 last_wake_message_id = excluded.last_wake_message_id",
            params![room_id, message_id],
        )
        .map_err(|error| format!("save last wake message id for room {room_id}: {error}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_store_persists_last_wake_message_id_per_room() {
        let store = SqliteAgentSessionStore::open_in_memory().unwrap();
        assert_eq!(store.load_last_wake_message_id("room-a").unwrap(), None);
        store.save_last_wake_message_id("room-a", "msg-1").unwrap();
        store.save_last_wake_message_id("room-b", "msg-2").unwrap();
        store.save_last_wake_message_id("room-a", "msg-3").unwrap();
        assert_eq!(
            store
                .load_last_wake_message_id("room-a")
                .unwrap()
                .as_deref(),
            Some("msg-3")
        );
        assert_eq!(
            store
                .load_last_wake_message_id("room-b")
                .unwrap()
                .as_deref(),
            Some("msg-2")
        );
    }
}
