//! SQLite 持久化底座：实现 core 的 `Repository` 与 agent 适配器的
//! `AgentSessionStore`，两者共享同一个数据库文件。

use ccb_agent_acp::acp::SessionConfigValue;
use ccb_agent_acp::session::{AgentSessionRecord, AgentSessionStatus, AgentSessionStore};
use ccb_core::repository::{Repository, StoreError};
use ccb_proto::ids::{MergedRoomId, MessageId, RoomId};
use ccb_proto::message::{Delivery, DeliveryKey, Message, MessageProjection};
use ccb_proto::room::{MergedRoom, MergedRoomMembership, Room};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
}

impl SqliteStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|error| {
                StoreError(format!(
                    "create database directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
        let conn = Connection::open(path)
            .map_err(|error| StoreError(format!("open database {}: {error}", path.display())))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()
            .map_err(|error| StoreError(format!("open database: {error}")))?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, StoreError> {
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS rooms (
                 id TEXT PRIMARY KEY,
                 data TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS merged_rooms (
                 id TEXT PRIMARY KEY
             );
             CREATE TABLE IF NOT EXISTS room_memberships (
                 room_id TEXT NOT NULL REFERENCES rooms(id),
                 merged_room_id TEXT NOT NULL REFERENCES merged_rooms(id),
                 PRIMARY KEY (room_id, merged_room_id)
             );
             CREATE TABLE IF NOT EXISTS messages (
                 id TEXT PRIMARY KEY,
                 origin_room_id TEXT NOT NULL,
                 native_message_id TEXT,
                 data TEXT NOT NULL
             );
             CREATE UNIQUE INDEX IF NOT EXISTS messages_native_idx
                 ON messages(origin_room_id, native_message_id)
                 WHERE native_message_id IS NOT NULL;
             CREATE TABLE IF NOT EXISTS projection_seq (
                 merged_room_id TEXT PRIMARY KEY,
                 seq INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS message_projections (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 merged_room_id TEXT NOT NULL,
                 message_id TEXT NOT NULL,
                 seq INTEGER NOT NULL,
                 UNIQUE (merged_room_id, seq)
             );
             CREATE INDEX IF NOT EXISTS message_projections_message_idx
                 ON message_projections(message_id, id);
             CREATE TABLE IF NOT EXISTS deliveries (
                 message_id TEXT NOT NULL,
                 target_room_id TEXT NOT NULL,
                 native_id TEXT,
                 data TEXT NOT NULL,
                 PRIMARY KEY (message_id, target_room_id)
             );
             CREATE INDEX IF NOT EXISTS deliveries_target_native_idx
                 ON deliveries(target_room_id, native_id);
             CREATE TABLE IF NOT EXISTS acp_agent_sessions (
                 room_id TEXT PRIMARY KEY,
                 session_id TEXT,
                 status TEXT NOT NULL,
                 error TEXT,
                 session_mode TEXT,
                 config_options TEXT NOT NULL
             );",
        )
        .map_err(|error| StoreError(format!("init database schema: {error}")))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().expect("sqlite store poisoned")
    }

    fn lock_result(&self) -> Result<MutexGuard<'_, Connection>, String> {
        self.conn
            .lock()
            .map_err(|_| "sqlite store poisoned".to_string())
    }
}

fn to_json<T: Serialize>(context: &str, value: &T) -> Result<String, StoreError> {
    serde_json::to_string(value)
        .map_err(|error| StoreError(format!("serialize {context}: {error}")))
}

fn db_error(context: &str, error: rusqlite::Error) -> StoreError {
    StoreError(format!("{context}: {error}"))
}

fn parse_delivery(text: &str) -> Delivery {
    serde_json::from_str(text).expect("decode delivery")
}

impl Repository for SqliteStore {
    fn upsert_room(&mut self, room: Room) {
        let data = serde_json::to_string(&room).expect("serialize room");
        self.lock()
            .execute(
                "INSERT INTO rooms(id, data) VALUES (?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET data = excluded.data",
                params![room.id.as_str(), data],
            )
            .expect("upsert room");
    }

    fn get_room(&self, id: &RoomId) -> Option<Room> {
        let data: Option<String> = self
            .lock()
            .query_row(
                "SELECT data FROM rooms WHERE id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .expect("get room");
        data.map(|text| serde_json::from_str(&text).expect("decode room"))
    }

    fn put_merged_room(&mut self, merged: MergedRoom) {
        self.lock()
            .execute(
                "INSERT OR IGNORE INTO merged_rooms(id) VALUES (?1)",
                [merged.id.as_str()],
            )
            .expect("put merged room");
    }

    fn merged_room_exists(&self, id: &MergedRoomId) -> bool {
        self.lock()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM merged_rooms WHERE id = ?1)",
                [id.as_str()],
                |row| row.get::<_, i64>(0),
            )
            .expect("merged room exists")
            != 0
    }

    fn add_membership(&mut self, membership: MergedRoomMembership) -> Result<(), StoreError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError("sqlite store poisoned".into()))?;
        let tx = conn
            .transaction()
            .map_err(|error| db_error("begin membership transaction", error))?;
        let room_exists: i64 = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM rooms WHERE id = ?1)",
                [membership.room_id.as_str()],
                |row| row.get(0),
            )
            .map_err(|error| db_error("check room", error))?;
        if room_exists == 0 {
            return Err(StoreError(format!("unknown room {}", membership.room_id)));
        }
        let merged_exists: i64 = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM merged_rooms WHERE id = ?1)",
                [membership.merged_room_id.as_str()],
                |row| row.get(0),
            )
            .map_err(|error| db_error("check merged room", error))?;
        if merged_exists == 0 {
            return Err(StoreError(format!(
                "unknown merged room {}",
                membership.merged_room_id
            )));
        }
        tx.execute(
            "INSERT OR IGNORE INTO room_memberships(room_id, merged_room_id) VALUES (?1, ?2)",
            params![
                membership.room_id.as_str(),
                membership.merged_room_id.as_str()
            ],
        )
        .map_err(|error| db_error("insert membership", error))?;
        tx.commit()
            .map_err(|error| db_error("commit membership transaction", error))
    }

    fn memberships_for_room(&self, room_id: &RoomId) -> BTreeSet<MergedRoomId> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT merged_room_id FROM room_memberships
                 WHERE room_id = ?1 ORDER BY merged_room_id",
            )
            .expect("prepare memberships_for_room");
        let rows = stmt
            .query_map([room_id.as_str()], |row| row.get::<_, String>(0))
            .expect("query memberships_for_room");
        rows.map(|row| MergedRoomId::new(row.expect("membership row")))
            .collect()
    }

    fn rooms_in_merged_room(&self, merged_room_id: &MergedRoomId) -> BTreeSet<RoomId> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT room_id FROM room_memberships
                 WHERE merged_room_id = ?1 ORDER BY room_id",
            )
            .expect("prepare rooms_in_merged_room");
        let rows = stmt
            .query_map([merged_room_id.as_str()], |row| row.get::<_, String>(0))
            .expect("query rooms_in_merged_room");
        rows.map(|row| RoomId::new(row.expect("membership row")))
            .collect()
    }

    fn message_by_native(&self, room_id: &RoomId, native_message_id: &str) -> Option<MessageId> {
        self.lock()
            .query_row(
                "SELECT id FROM messages WHERE origin_room_id = ?1 AND native_message_id = ?2",
                params![room_id.as_str(), native_message_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .expect("message_by_native")
            .map(MessageId::new)
    }

    fn insert_message(&mut self, message: Message) -> Result<(), StoreError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError("sqlite store poisoned".into()))?;
        let tx = conn
            .transaction()
            .map_err(|error| db_error("begin message transaction", error))?;
        let id_exists: i64 = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE id = ?1)",
                [message.id.as_str()],
                |row| row.get(0),
            )
            .map_err(|error| db_error("check message id", error))?;
        if id_exists != 0 {
            return Err(StoreError(format!("duplicate message id {}", message.id)));
        }
        if let Some(native_id) = &message.native_message_id {
            let native_exists: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM messages
                     WHERE origin_room_id = ?1 AND native_message_id = ?2)",
                    params![message.origin_room_id.as_str(), native_id],
                    |row| row.get(0),
                )
                .map_err(|error| db_error("check native message", error))?;
            if native_exists != 0 {
                return Err(StoreError(format!(
                    "duplicate native message {native_id} in {}",
                    message.origin_room_id
                )));
            }
        }
        let data = to_json("message", &message)?;
        tx.execute(
            "INSERT INTO messages(id, origin_room_id, native_message_id, data)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                message.id.as_str(),
                message.origin_room_id.as_str(),
                message.native_message_id.as_deref(),
                data
            ],
        )
        .map_err(|error| db_error("insert message", error))?;
        tx.commit()
            .map_err(|error| db_error("commit message transaction", error))
    }

    fn get_message(&self, id: &MessageId) -> Option<Message> {
        let data: Option<String> = self
            .lock()
            .query_row(
                "SELECT data FROM messages WHERE id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .expect("get message");
        data.map(|text| serde_json::from_str(&text).expect("decode message"))
    }

    fn append_projection(&mut self, merged_room_id: MergedRoomId, message_id: MessageId) -> i64 {
        let mut conn = self.lock();
        let tx = conn.transaction().expect("begin projection transaction");
        tx.execute(
            "INSERT OR IGNORE INTO projection_seq(merged_room_id, seq) VALUES (?1, 0)",
            [merged_room_id.as_str()],
        )
        .expect("insert projection seq");
        tx.execute(
            "UPDATE projection_seq SET seq = seq + 1 WHERE merged_room_id = ?1",
            [merged_room_id.as_str()],
        )
        .expect("increment projection seq");
        let seq: i64 = tx
            .query_row(
                "SELECT seq FROM projection_seq WHERE merged_room_id = ?1",
                [merged_room_id.as_str()],
                |row| row.get(0),
            )
            .expect("read projection seq");
        tx.execute(
            "INSERT INTO message_projections(merged_room_id, message_id, seq)
             VALUES (?1, ?2, ?3)",
            params![merged_room_id.as_str(), message_id.as_str(), seq],
        )
        .expect("insert projection");
        tx.commit().expect("commit projection transaction");
        seq
    }

    fn projections_for_message(&self, message_id: &MessageId) -> Vec<MessageProjection> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT merged_room_id, message_id, seq FROM message_projections
                 WHERE message_id = ?1 ORDER BY id",
            )
            .expect("prepare projections_for_message");
        let rows = stmt
            .query_map([message_id.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .expect("query projections_for_message");
        rows.map(|row| {
            let (merged_room_id, message_id, seq) = row.expect("projection row");
            MessageProjection {
                merged_room_id: MergedRoomId::new(merged_room_id),
                message_id: MessageId::new(message_id),
                seq,
            }
        })
        .collect()
    }

    fn insert_delivery(&mut self, delivery: Delivery) -> bool {
        let data = serde_json::to_string(&delivery).expect("serialize delivery");
        self.lock()
            .execute(
                "INSERT OR IGNORE INTO deliveries(message_id, target_room_id, native_id, data)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    delivery.message_id.as_str(),
                    delivery.target_room_id.as_str(),
                    delivery.native_id.as_deref(),
                    data
                ],
            )
            .expect("insert delivery")
            > 0
    }

    fn get_delivery(&self, key: &DeliveryKey) -> Option<Delivery> {
        let data: Option<String> = self
            .lock()
            .query_row(
                "SELECT data FROM deliveries WHERE message_id = ?1 AND target_room_id = ?2",
                params![key.message_id.as_str(), key.target_room_id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .expect("get delivery");
        data.map(|text| parse_delivery(&text))
    }

    fn put_delivery(&mut self, delivery: Delivery) {
        let data = serde_json::to_string(&delivery).expect("serialize delivery");
        self.lock()
            .execute(
                "INSERT INTO deliveries(message_id, target_room_id, native_id, data)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(message_id, target_room_id) DO UPDATE SET
                     native_id = excluded.native_id,
                     data = excluded.data",
                params![
                    delivery.message_id.as_str(),
                    delivery.target_room_id.as_str(),
                    delivery.native_id.as_deref(),
                    data
                ],
            )
            .expect("put delivery");
    }

    fn all_deliveries(&self) -> Vec<Delivery> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT data FROM deliveries ORDER BY message_id, target_room_id")
            .expect("prepare all_deliveries");
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query all_deliveries");
        rows.map(|row| parse_delivery(&row.expect("delivery row")))
            .collect()
    }

    fn delivery_by_native_id(&self, room_id: &RoomId, native_id: &str) -> Option<DeliveryKey> {
        self.lock()
            .query_row(
                "SELECT message_id FROM deliveries
                 WHERE target_room_id = ?1 AND native_id = ?2
                 ORDER BY message_id, target_room_id LIMIT 1",
                params![room_id.as_str(), native_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .expect("delivery_by_native_id")
            .map(|message_id| DeliveryKey {
                message_id: MessageId::new(message_id),
                target_room_id: room_id.clone(),
            })
    }
}

impl AgentSessionStore for SqliteStore {
    fn load(&self, room_id: &str) -> Result<Option<AgentSessionRecord>, String> {
        let conn = self.lock_result()?;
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
        let conn = self.lock_result()?;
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
        let conn = self.lock_result()?;
        conn.execute(
            "DELETE FROM acp_agent_sessions WHERE room_id = ?1",
            [room_id],
        )
        .map_err(|error| format!("delete agent session {room_id}: {error}"))?;
        Ok(())
    }
}
