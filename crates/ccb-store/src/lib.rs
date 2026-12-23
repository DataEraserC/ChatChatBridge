//! CCB 核心状态 SQLite 持久化底座：实现 core 的 `Repository` 与审批/审计存储。
//! ACP 会话映射与配置由 agent 适配器自己的数据库维护。

use ccb_core::query::{
    MessageQuery, MessageQueryItem, MessageQueryResult, QueryField, QueryFilter, QueryOrder,
    QueryScalar,
};
use ccb_core::repository::{ApprovalAuditStore, Repository, StoreError};
use ccb_proto::ids::{MergedRoomId, MessageId, RoomId, RoomSnapshotId, SenderId, SenderSnapshotId};
use ccb_proto::message::{Delivery, DeliveryKey, Message, MessageProjection};
use ccb_proto::permission::{PersistedApprovalState, PersistedJournalRecord};
use ccb_proto::profile::{AvatarBlob, AvatarUrl, RoomSnapshot, SenderSnapshot};
use ccb_proto::room::{
    AdapterConnectionConfig, AdapterRoomConfig, MergedRoom, MergedRoomMembership, Room,
};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

mod config_vars;
pub use config_vars::{
    ConfigKey, ConfigVarMeta, is_valid_config_var_name, resolve_config_json, resolve_config_string,
};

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
                 data TEXT NOT NULL,
                 PRIMARY KEY (message_id, target_room_id)
             );
             CREATE TABLE IF NOT EXISTS delivery_native_ids (
                 target_room_id TEXT NOT NULL,
                 native_id TEXT NOT NULL,
                 message_id TEXT NOT NULL,
                 PRIMARY KEY (target_room_id, native_id),
                 FOREIGN KEY (message_id, target_room_id)
                     REFERENCES deliveries(message_id, target_room_id)
                     ON DELETE CASCADE
             );
             CREATE INDEX IF NOT EXISTS delivery_native_ids_message_idx
                 ON delivery_native_ids(message_id, target_room_id);
             CREATE TABLE IF NOT EXISTS approval_state (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 data TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS journal_records (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 id TEXT NOT NULL UNIQUE,
                 data TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS runtime_config (
                 key TEXT PRIMARY KEY,
                 data TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS avatar_blobs (
                 hash TEXT PRIMARY KEY,
                 media_type TEXT NOT NULL,
                 data BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS avatar_urls (
                 hash TEXT PRIMARY KEY,
                 url TEXT NOT NULL UNIQUE
             );
             CREATE TABLE IF NOT EXISTS room_snapshots (
                 id TEXT PRIMARY KEY,
                 data TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS room_snapshot_latest (
                 room_id TEXT PRIMARY KEY,
                 snapshot_id TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS sender_snapshots (
                 id TEXT PRIMARY KEY,
                 data TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS sender_snapshot_latest (
                 room_id TEXT NOT NULL,
                 sender_id TEXT NOT NULL,
                 snapshot_id TEXT NOT NULL,
                 PRIMARY KEY (room_id, sender_id)
             );
             CREATE TABLE IF NOT EXISTS adapter_connections (
                 id TEXT PRIMARY KEY,
                 adapter_id TEXT NOT NULL,
                 settings TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS adapter_rooms (
                 room_id TEXT PRIMARY KEY,
                 adapter_id TEXT NOT NULL,
                 connection_id TEXT NOT NULL REFERENCES adapter_connections(id),
                 settings TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS config_vars (
                 name TEXT PRIMARY KEY,
                 value BLOB NOT NULL,
                 encrypted INTEGER NOT NULL DEFAULT 0,
                 sensitive INTEGER NOT NULL DEFAULT 0,
                 updated_at INTEGER NOT NULL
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

    pub fn get_runtime_config(&self, key: &str) -> Result<Option<String>, StoreError> {
        self.lock()
            .query_row(
                "SELECT data FROM runtime_config WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| db_error("get runtime config", error))
    }

    pub fn set_runtime_config(&self, key: &str, data: &str) -> Result<(), StoreError> {
        self.lock()
            .execute(
                "INSERT INTO runtime_config(key, data) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET data = excluded.data",
                params![key, data],
            )
            .map_err(|error| db_error("set runtime config", error))?;
        Ok(())
    }

    /// 全量替换适配器连接与房间配置（网关是唯一写者）。
    pub fn replace_adapter_config(
        &mut self,
        connections: &[AdapterConnectionConfig],
        rooms: &[AdapterRoomConfig],
    ) -> Result<(), StoreError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError("sqlite store poisoned".into()))?;
        let tx = conn
            .transaction()
            .map_err(|error| db_error("begin adapter config transaction", error))?;
        tx.execute("DELETE FROM adapter_rooms", [])
            .map_err(|error| db_error("clear adapter_rooms", error))?;
        tx.execute("DELETE FROM adapter_connections", [])
            .map_err(|error| db_error("clear adapter_connections", error))?;
        for connection in connections {
            let settings = to_json("adapter connection settings", &connection.settings)?;
            tx.execute(
                "INSERT INTO adapter_connections(id, adapter_id, settings) VALUES (?1, ?2, ?3)",
                params![connection.id, connection.adapter_id, settings],
            )
            .map_err(|error| db_error("insert adapter connection", error))?;
        }
        for room in rooms {
            let settings = to_json("adapter room settings", &room.settings)?;
            tx.execute(
                "INSERT INTO adapter_rooms(room_id, adapter_id, connection_id, settings)
                 VALUES (?1, ?2, ?3, ?4)",
                params![room.room_id, room.adapter_id, room.connection_id, settings],
            )
            .map_err(|error| db_error("insert adapter room", error))?;
        }
        tx.commit()
            .map_err(|error| db_error("commit adapter config transaction", error))
    }

    pub fn list_adapter_connections(&self) -> Result<Vec<AdapterConnectionConfig>, StoreError> {
        let conn = self.lock();
        let mut statement = conn
            .prepare("SELECT id, adapter_id, settings FROM adapter_connections ORDER BY id")
            .map_err(|error| db_error("prepare adapter connections", error))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|error| db_error("query adapter connections", error))?;
        let mut connections = Vec::new();
        for row in rows {
            let (id, adapter_id, settings) =
                row.map_err(|error| db_error("read adapter connection", error))?;
            let settings: serde_json::Value = serde_json::from_str(&settings).map_err(|error| {
                StoreError(format!("decode adapter connection settings: {error}"))
            })?;
            connections.push(AdapterConnectionConfig {
                id,
                adapter_id,
                settings,
            });
        }
        Ok(connections)
    }

    pub fn list_adapter_rooms(&self) -> Result<Vec<AdapterRoomConfig>, StoreError> {
        let conn = self.lock();
        let mut statement = conn
            .prepare(
                "SELECT room_id, adapter_id, connection_id, settings
                 FROM adapter_rooms ORDER BY room_id",
            )
            .map_err(|error| db_error("prepare adapter rooms", error))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(|error| db_error("query adapter rooms", error))?;
        let mut rooms = Vec::new();
        for row in rows {
            let (room_id, adapter_id, connection_id, settings) =
                row.map_err(|error| db_error("read adapter room", error))?;
            let settings: serde_json::Value = serde_json::from_str(&settings)
                .map_err(|error| StoreError(format!("decode adapter room settings: {error}")))?;
            rooms.push(AdapterRoomConfig {
                room_id,
                adapter_id,
                connection_id,
                settings,
            });
        }
        Ok(rooms)
    }

    /// 清空房间与合并房间拓扑（保留历史消息、投影与投递记录），供 managed 模式启动全量重同步。
    pub fn clear_topology(&mut self) -> Result<(), StoreError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError("sqlite store poisoned".into()))?;
        let tx = conn
            .transaction()
            .map_err(|error| db_error("begin clear topology transaction", error))?;
        tx.execute("DELETE FROM room_memberships", [])
            .map_err(|error| db_error("clear room_memberships", error))?;
        tx.execute("DELETE FROM merged_rooms", [])
            .map_err(|error| db_error("clear merged_rooms", error))?;
        tx.execute("DELETE FROM rooms", [])
            .map_err(|error| db_error("clear rooms", error))?;
        tx.commit()
            .map_err(|error| db_error("commit clear topology transaction", error))
    }
}

/// 适配器进程只读加载自己的连接与房间配置；不初始化 schema，不写库。
pub fn load_adapter_config(
    path: impl AsRef<Path>,
    adapter_id: &str,
) -> Result<(Vec<AdapterConnectionConfig>, Vec<AdapterRoomConfig>), StoreError> {
    let conn =
        Connection::open_with_flags(path.as_ref(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| {
                StoreError(format!(
                    "open adapter config database {}: {error}",
                    path.as_ref().display()
                ))
            })?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|error| db_error("set busy timeout", error))?;
    let vars = config_vars::load_config_vars_from_conn(&conn)?;
    let mut connection_statement = conn
        .prepare("SELECT id, adapter_id, settings FROM adapter_connections WHERE adapter_id = ?1 ORDER BY id")
        .map_err(|error| db_error("prepare adapter connections", error))?;
    let connections = connection_statement
        .query_map([adapter_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|error| db_error("query adapter connections", error))?
        .map(|row| {
            let (id, adapter_id, settings) =
                row.map_err(|error| db_error("read adapter connection", error))?;
            let mut settings: serde_json::Value =
                serde_json::from_str(&settings).map_err(|error| {
                    StoreError(format!("decode adapter connection settings: {error}"))
                })?;
            config_vars::resolve_config_json(&mut settings, &vars)?;
            Ok(AdapterConnectionConfig {
                id: config_vars::resolve_config_string(&id, &vars)?,
                adapter_id: config_vars::resolve_config_string(&adapter_id, &vars)?,
                settings,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    let mut room_statement = conn
        .prepare(
            "SELECT room_id, adapter_id, connection_id, settings
             FROM adapter_rooms WHERE adapter_id = ?1 ORDER BY room_id",
        )
        .map_err(|error| db_error("prepare adapter rooms", error))?;
    let rooms = room_statement
        .query_map([adapter_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|error| db_error("query adapter rooms", error))?
        .map(|row| {
            let (room_id, adapter_id, connection_id, settings) =
                row.map_err(|error| db_error("read adapter room", error))?;
            let mut settings: serde_json::Value = serde_json::from_str(&settings)
                .map_err(|error| StoreError(format!("decode adapter room settings: {error}")))?;
            config_vars::resolve_config_json(&mut settings, &vars)?;
            Ok(AdapterRoomConfig {
                room_id: config_vars::resolve_config_string(&room_id, &vars)?,
                adapter_id: config_vars::resolve_config_string(&adapter_id, &vars)?,
                connection_id: config_vars::resolve_config_string(&connection_id, &vars)?,
                settings,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    Ok((connections, rooms))
}

fn to_json<T: Serialize>(context: &str, value: &T) -> Result<String, StoreError> {
    serde_json::to_string(value)
        .map_err(|error| StoreError(format!("serialize {context}: {error}")))
}

fn db_error(context: &str, error: rusqlite::Error) -> StoreError {
    StoreError(format!("{context}: {error}"))
}

fn insert_message_tx(tx: &rusqlite::Transaction<'_>, message: &Message) -> Result<(), StoreError> {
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
    let data = to_json("message", message)?;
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
    Ok(())
}

fn append_projection_tx(
    tx: &rusqlite::Transaction<'_>,
    merged_room_id: &MergedRoomId,
    message_id: &MessageId,
) -> Result<i64, StoreError> {
    tx.execute(
        "INSERT OR IGNORE INTO projection_seq(merged_room_id, seq) VALUES (?1, 0)",
        [merged_room_id.as_str()],
    )
    .map_err(|error| db_error("insert projection seq", error))?;
    tx.execute(
        "UPDATE projection_seq SET seq = seq + 1 WHERE merged_room_id = ?1",
        [merged_room_id.as_str()],
    )
    .map_err(|error| db_error("increment projection seq", error))?;
    let seq: i64 = tx
        .query_row(
            "SELECT seq FROM projection_seq WHERE merged_room_id = ?1",
            [merged_room_id.as_str()],
            |row| row.get(0),
        )
        .map_err(|error| db_error("read projection seq", error))?;
    tx.execute(
        "INSERT INTO message_projections(merged_room_id, message_id, seq)
         VALUES (?1, ?2, ?3)",
        params![merged_room_id.as_str(), message_id.as_str(), seq],
    )
    .map_err(|error| db_error("insert projection", error))?;
    Ok(seq)
}

fn insert_delivery_native_ids_tx(
    tx: &rusqlite::Transaction<'_>,
    delivery: &Delivery,
) -> Result<(), StoreError> {
    for native_id in &delivery.native_ids {
        tx.execute(
            "INSERT INTO delivery_native_ids(target_room_id, native_id, message_id)
             VALUES (?1, ?2, ?3)",
            params![
                delivery.target_room_id.as_str(),
                native_id,
                delivery.message_id.as_str()
            ],
        )
        .map_err(|error| db_error("insert delivery native id", error))?;
    }
    Ok(())
}

fn insert_delivery_tx(
    tx: &rusqlite::Transaction<'_>,
    delivery: &Delivery,
) -> Result<bool, StoreError> {
    let data = to_json("delivery", delivery)?;
    let inserted = tx
        .execute(
            "INSERT OR IGNORE INTO deliveries(message_id, target_room_id, data)
             VALUES (?1, ?2, ?3)",
            params![
                delivery.message_id.as_str(),
                delivery.target_room_id.as_str(),
                data
            ],
        )
        .map_err(|error| db_error("insert delivery", error))?
        > 0;
    if inserted {
        insert_delivery_native_ids_tx(tx, delivery)?;
    }
    Ok(inserted)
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
        insert_message_tx(&tx, &message)?;
        tx.commit()
            .map_err(|error| db_error("commit message transaction", error))
    }

    fn commit_new_message(
        &mut self,
        message: Message,
        projection_merged_rooms: &BTreeSet<MergedRoomId>,
        deliveries: Vec<Delivery>,
    ) -> Result<(), StoreError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError("sqlite store poisoned".into()))?;
        let tx = conn
            .transaction()
            .map_err(|error| db_error("begin message bundle transaction", error))?;
        insert_message_tx(&tx, &message)?;
        for merged_room_id in projection_merged_rooms {
            append_projection_tx(&tx, merged_room_id, &message.id)?;
        }
        for delivery in &deliveries {
            insert_delivery_tx(&tx, delivery)?;
        }
        tx.commit()
            .map_err(|error| db_error("commit message bundle transaction", error))
    }

    fn backfill_reply_relations(&mut self) -> Result<usize, StoreError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError("sqlite store poisoned".into()))?;
        let tx = conn
            .transaction()
            .map_err(|error| db_error("begin reply backfill transaction", error))?;
        let rows: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, data FROM messages
                     WHERE (json_extract(data, '$.reply_to') IS NOT NULL
                              AND (json_type(data, '$.reply_to_message_ids') IS NOT 'array'
                                   OR json_array_length(data, '$.reply_to_message_ids') = 0))
                        OR (json_extract(data, '$.reply_to') IS NULL
                              AND json_type(data, '$.reply_to_message_ids') = 'array'
                              AND json_array_length(data, '$.reply_to_message_ids') > 0)
                        OR (json_extract(data, '$.reply_to') IS NULL
                              AND json_extract(data, '$.native_message_id') IS NULL
                              AND json_type(data, '$.content.segments') = 'array'
                              AND EXISTS (
                                  SELECT 1 FROM json_each(data, '$.content.segments') s
                                  WHERE json_extract(s.value, '$.type') = 'quote'
                                    AND json_extract(s.value, '$.message_id') IS NOT NULL
                              ))
                     ORDER BY id",
                )
                .map_err(|error| db_error("prepare reply backfill query", error))?;
            let mapped = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|error| db_error("query reply backfill rows", error))?;
            let mut rows = Vec::new();
            for row in mapped {
                rows.push(row.map_err(|error| db_error("read reply backfill row", error))?);
            }
            rows
        };
        let mut updated = 0usize;
        for (id, data) in rows {
            let mut value: serde_json::Value = serde_json::from_str(&data)
                .map_err(|error| StoreError(format!("decode message {id}: {error}")))?;
            let Some(object) = value.as_object() else {
                continue;
            };
            let mut targets: Vec<String> = Vec::new();
            if let Some(primary) = object.get("reply_to").and_then(serde_json::Value::as_str) {
                targets.push(primary.to_string());
            }
            if let Some(list) = object
                .get("reply_to_message_ids")
                .and_then(serde_json::Value::as_array)
            {
                for target in list.iter().filter_map(serde_json::Value::as_str) {
                    if !targets.iter().any(|existing| existing == target) {
                        targets.push(target.to_string());
                    }
                }
            }
            let is_generated = object
                .get("native_message_id")
                .is_none_or(serde_json::Value::is_null);
            if is_generated
                && let Some(segments) = object
                    .get("content")
                    .and_then(|content| content.get("segments"))
                    .and_then(serde_json::Value::as_array)
            {
                for segment in segments {
                    let Some(target) = segment
                        .get("message_id")
                        .and_then(serde_json::Value::as_str)
                        .filter(|_| {
                            segment.get("type").and_then(serde_json::Value::as_str) == Some("quote")
                        })
                    else {
                        continue;
                    };
                    if targets.iter().any(|existing| existing == target) {
                        continue;
                    }
                    let exists: i64 = tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM messages WHERE id = ?1)",
                            [target],
                            |row| row.get(0),
                        )
                        .map_err(|error| db_error("check quote target message", error))?;
                    if exists != 0 {
                        targets.push(target.to_string());
                    }
                }
            }
            let old_primary = object
                .get("reply_to")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            let old_list: Vec<String> = object
                .get("reply_to_message_ids")
                .and_then(serde_json::Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let new_primary = targets.first().cloned();
            if old_primary == new_primary && old_list == targets {
                continue;
            }
            let Some(object) = value.as_object_mut() else {
                continue;
            };
            object.insert(
                "reply_to".into(),
                new_primary
                    .map(serde_json::Value::String)
                    .unwrap_or(serde_json::Value::Null),
            );
            if targets.is_empty() {
                object.remove("reply_to_message_ids");
            } else {
                object.insert(
                    "reply_to_message_ids".into(),
                    serde_json::Value::Array(
                        targets.into_iter().map(serde_json::Value::String).collect(),
                    ),
                );
            }
            let serialized = serde_json::to_string(&value)
                .map_err(|error| StoreError(format!("encode message {id}: {error}")))?;
            tx.execute(
                "UPDATE messages SET data = ?1 WHERE id = ?2",
                params![serialized, id],
            )
            .map_err(|error| db_error("update backfilled reply relation", error))?;
            updated += 1;
        }
        tx.commit()
            .map_err(|error| db_error("commit reply backfill transaction", error))?;
        Ok(updated)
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

    fn update_message(&mut self, message: Message) -> Result<(), StoreError> {
        let data = serde_json::to_string(&message)
            .map_err(|error| StoreError(format!("encode message {}: {error}", message.id)))?;
        let updated = self
            .lock()
            .execute(
                "UPDATE messages SET data = ?1 WHERE id = ?2",
                params![data, message.id.as_str()],
            )
            .map_err(|error| db_error("update message", error))?;
        if updated == 0 {
            return Err(StoreError(format!("unknown message id {}", message.id)));
        }
        Ok(())
    }

    fn append_projection(&mut self, merged_room_id: MergedRoomId, message_id: MessageId) -> i64 {
        let mut conn = self.lock();
        let tx = conn.transaction().expect("begin projection transaction");
        let seq =
            append_projection_tx(&tx, &merged_room_id, &message_id).expect("insert projection");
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
        let mut conn = self.lock();
        let tx = conn.transaction().expect("begin delivery transaction");
        let inserted = insert_delivery_tx(&tx, &delivery).expect("insert delivery");
        tx.commit().expect("commit delivery transaction");
        inserted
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
        data.map(|text| serde_json::from_str::<Delivery>(&text).expect("decode delivery"))
    }

    fn put_delivery(&mut self, delivery: Delivery) {
        let data = serde_json::to_string(&delivery).expect("serialize delivery");
        let mut conn = self.lock();
        let tx = conn.transaction().expect("begin put delivery transaction");
        tx.execute(
            "INSERT INTO deliveries(message_id, target_room_id, data)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(message_id, target_room_id) DO UPDATE SET
                 data = excluded.data",
            params![
                delivery.message_id.as_str(),
                delivery.target_room_id.as_str(),
                data
            ],
        )
        .expect("put delivery");
        tx.execute(
            "DELETE FROM delivery_native_ids WHERE message_id = ?1 AND target_room_id = ?2",
            params![
                delivery.message_id.as_str(),
                delivery.target_room_id.as_str()
            ],
        )
        .expect("delete old delivery native ids");
        insert_delivery_native_ids_tx(&tx, &delivery).expect("insert delivery native ids");
        tx.commit().expect("commit put delivery transaction");
    }

    fn all_deliveries(&self) -> Vec<Delivery> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT data FROM deliveries ORDER BY rowid")
            .expect("prepare all_deliveries");
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query all_deliveries");
        rows.map(|row| {
            serde_json::from_str::<Delivery>(&row.expect("delivery row")).expect("decode delivery")
        })
        .collect()
    }

    fn delivery_by_native_id(&self, room_id: &RoomId, native_id: &str) -> Option<DeliveryKey> {
        self.lock()
            .query_row(
                "SELECT message_id FROM delivery_native_ids
                 WHERE target_room_id = ?1 AND native_id = ?2
                 LIMIT 1",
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

    fn put_avatar_blob(&mut self, blob: AvatarBlob) -> bool {
        self.lock()
            .execute(
                "INSERT OR IGNORE INTO avatar_blobs(hash, media_type, data) VALUES (?1, ?2, ?3)",
                params![blob.hash, blob.media_type, blob.data],
            )
            .expect("put avatar blob")
            > 0
    }

    fn get_avatar_blob(&self, hash: &str) -> Option<AvatarBlob> {
        self.lock()
            .query_row(
                "SELECT hash, media_type, data FROM avatar_blobs WHERE hash = ?1",
                [hash],
                |row| {
                    Ok(AvatarBlob {
                        hash: row.get(0)?,
                        media_type: row.get(1)?,
                        data: row.get(2)?,
                    })
                },
            )
            .optional()
            .expect("get avatar blob")
    }

    fn put_avatar_url(&mut self, avatar_url: AvatarUrl) -> bool {
        self.lock()
            .execute(
                "INSERT OR IGNORE INTO avatar_urls(hash, url) VALUES (?1, ?2)",
                params![avatar_url.hash, avatar_url.url],
            )
            .expect("put avatar url")
            > 0
    }

    fn get_avatar_url(&self, hash: &str) -> Option<AvatarUrl> {
        self.lock()
            .query_row(
                "SELECT hash, url FROM avatar_urls WHERE hash = ?1",
                [hash],
                |row| {
                    Ok(AvatarUrl {
                        hash: row.get(0)?,
                        url: row.get(1)?,
                    })
                },
            )
            .optional()
            .expect("get avatar url")
    }

    fn put_room_snapshot(&mut self, snapshot: RoomSnapshot) {
        let data = serde_json::to_string(&snapshot).expect("serialize room snapshot");
        let mut conn = self.lock();
        let tx = conn.transaction().expect("begin room snapshot transaction");
        tx.execute(
            "INSERT OR IGNORE INTO room_snapshots(id, data) VALUES (?1, ?2)",
            params![snapshot.id.as_str(), data],
        )
        .expect("insert room snapshot");
        tx.execute(
            "INSERT INTO room_snapshot_latest(room_id, snapshot_id) VALUES (?1, ?2)
             ON CONFLICT(room_id) DO UPDATE SET snapshot_id = excluded.snapshot_id",
            params![snapshot.room_id.as_str(), snapshot.id.as_str()],
        )
        .expect("update latest room snapshot");
        tx.commit().expect("commit room snapshot transaction");
    }

    fn get_room_snapshot(&self, id: &RoomSnapshotId) -> Option<RoomSnapshot> {
        let data: Option<String> = self
            .lock()
            .query_row(
                "SELECT data FROM room_snapshots WHERE id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .expect("get room snapshot");
        data.map(|text| serde_json::from_str(&text).expect("decode room snapshot"))
    }

    fn latest_room_snapshot(&self, room_id: &RoomId) -> Option<RoomSnapshot> {
        let data: Option<String> = self
            .lock()
            .query_row(
                "SELECT s.data FROM room_snapshot_latest l
                 JOIN room_snapshots s ON s.id = l.snapshot_id
                 WHERE l.room_id = ?1",
                [room_id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .expect("latest room snapshot");
        data.map(|text| serde_json::from_str(&text).expect("decode room snapshot"))
    }

    fn put_sender_snapshot(&mut self, snapshot: SenderSnapshot) {
        let data = serde_json::to_string(&snapshot).expect("serialize sender snapshot");
        let mut conn = self.lock();
        let tx = conn
            .transaction()
            .expect("begin sender snapshot transaction");
        tx.execute(
            "INSERT OR IGNORE INTO sender_snapshots(id, data) VALUES (?1, ?2)",
            params![snapshot.id.as_str(), data],
        )
        .expect("insert sender snapshot");
        tx.execute(
            "INSERT INTO sender_snapshot_latest(room_id, sender_id, snapshot_id)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(room_id, sender_id) DO UPDATE SET snapshot_id = excluded.snapshot_id",
            params![
                snapshot.room_id.as_str(),
                snapshot.sender_id.as_str(),
                snapshot.id.as_str()
            ],
        )
        .expect("update latest sender snapshot");
        tx.commit().expect("commit sender snapshot transaction");
    }

    fn get_sender_snapshot(&self, id: &SenderSnapshotId) -> Option<SenderSnapshot> {
        let data: Option<String> = self
            .lock()
            .query_row(
                "SELECT data FROM sender_snapshots WHERE id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .expect("get sender snapshot");
        data.map(|text| serde_json::from_str(&text).expect("decode sender snapshot"))
    }

    fn latest_sender_snapshot(
        &self,
        room_id: &RoomId,
        sender_id: &SenderId,
    ) -> Option<SenderSnapshot> {
        let data: Option<String> = self
            .lock()
            .query_row(
                "SELECT s.data FROM sender_snapshot_latest l
                 JOIN sender_snapshots s ON s.id = l.snapshot_id
                 WHERE l.room_id = ?1 AND l.sender_id = ?2",
                params![room_id.as_str(), sender_id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .expect("latest sender snapshot");
        data.map(|text| serde_json::from_str(&text).expect("decode sender snapshot"))
    }

    fn query_messages(&self, query: &MessageQuery) -> Result<MessageQueryResult, StoreError> {
        query
            .validate()
            .map_err(|error| StoreError(format!("invalid message query: {error}")))?;
        let mut sql = String::from(
            "SELECT p.seq, m.data FROM message_projections p
             JOIN messages m ON m.id = p.message_id
             WHERE p.merged_room_id = ?",
        );
        let mut query_params = vec![SqlValue::Text(query.merged_room_id.as_str().to_string())];
        if let Some(after_seq) = query.after_seq {
            sql.push_str(" AND p.seq > ?");
            query_params.push(SqlValue::Integer(after_seq));
        }
        if let Some(before_seq) = query.before_seq {
            sql.push_str(" AND p.seq < ?");
            query_params.push(SqlValue::Integer(before_seq));
        }
        if let Some(filter) = &query.filter {
            sql.push_str(" AND (");
            compile_filter(filter, &mut sql, &mut query_params)?;
            sql.push(')');
        }
        sql.push_str(match query.order {
            QueryOrder::Asc => " ORDER BY p.seq ASC",
            QueryOrder::Desc => " ORDER BY p.seq DESC",
        });
        sql.push_str(" LIMIT ?");
        query_params.push(SqlValue::Integer((query.limit + 1) as i64));

        let conn = self.lock();
        let raw = {
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|error| db_error("prepare query_messages", error))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(query_params.iter()), |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|error| db_error("query_messages", error))?;
            let mut raw = Vec::new();
            for row in rows {
                let (seq, data) =
                    row.map_err(|error| db_error("read query_messages row", error))?;
                let message: Message = serde_json::from_str(&data)
                    .map_err(|error| StoreError(format!("decode queried message: {error}")))?;
                raw.push((seq, message));
            }
            raw
        };
        let has_more = raw.len() > query.limit;
        let mut delivery_stmt = if query.include_deliveries {
            Some(
                conn.prepare(
                    "SELECT data FROM deliveries WHERE message_id = ?1 ORDER BY target_room_id",
                )
                .map_err(|error| db_error("prepare query_messages deliveries", error))?,
            )
        } else {
            None
        };
        let mut messages = Vec::new();
        for (seq, message) in raw.into_iter().take(query.limit) {
            let deliveries = match delivery_stmt.as_mut() {
                Some(stmt) => {
                    let rows = stmt
                        .query_map([message.id.as_str()], |row| row.get::<_, String>(0))
                        .map_err(|error| db_error("query_messages deliveries", error))?;
                    let mut deliveries = Vec::new();
                    for row in rows {
                        let data = row
                            .map_err(|error| db_error("read query_messages delivery row", error))?;
                        deliveries.push(
                            serde_json::from_str::<Delivery>(&data).expect("decode delivery"),
                        );
                    }
                    Some(deliveries)
                }
                None => None,
            };
            messages.push(MessageQueryItem {
                seq,
                message,
                deliveries,
            });
        }
        Ok(MessageQueryResult::finish(messages, has_more, query.order))
    }
}

fn field_expr(field: QueryField) -> &'static str {
    match field {
        QueryField::Seq => "p.seq",
        QueryField::MessageId => "m.id",
        QueryField::OriginRoomId => "m.origin_room_id",
        QueryField::Speaker => "COALESCE(json_extract(m.data, '$.speaker'), '')",
        QueryField::NativeMessageId => "COALESCE(m.native_message_id, '')",
        QueryField::ReplyTo => "COALESCE(json_extract(m.data, '$.reply_to'), '')",
        QueryField::ContentText => {
            "CASE WHEN json_type(m.data, '$.content') = 'text' THEN json_extract(m.data, '$.content') WHEN json_type(m.data, '$.content.text') = 'text' THEN json_extract(m.data, '$.content.text') ELSE '' END"
        }
    }
}

fn bind_scalar(scalar: &QueryScalar) -> SqlValue {
    match scalar {
        QueryScalar::String(text) => SqlValue::Text(text.clone()),
        QueryScalar::Integer(value) => SqlValue::Integer(*value),
    }
}

fn compile_group(
    clauses: &[QueryFilter],
    separator: &str,
    sql: &mut String,
    params: &mut Vec<SqlValue>,
) -> Result<(), StoreError> {
    if clauses.is_empty() {
        return Err(StoreError(
            "invalid message query: empty and/or filter".into(),
        ));
    }
    sql.push('(');
    for (index, clause) in clauses.iter().enumerate() {
        if index > 0 {
            sql.push_str(separator);
        }
        compile_filter(clause, sql, params)?;
    }
    sql.push(')');
    Ok(())
}

fn compile_compare(
    field: QueryField,
    operator: &str,
    value: &QueryScalar,
    sql: &mut String,
    params: &mut Vec<SqlValue>,
) {
    sql.push_str(field_expr(field));
    sql.push_str(operator);
    sql.push('?');
    params.push(bind_scalar(value));
}

const REPLY_TARGETS_SQL: &str = "CASE WHEN json_type(m.data, '$.reply_to_message_ids') = 'array' AND json_array_length(m.data, '$.reply_to_message_ids') > 0 THEN json_extract(m.data, '$.reply_to_message_ids') WHEN json_extract(m.data, '$.reply_to') IS NOT NULL THEN json_array(json_extract(m.data, '$.reply_to')) ELSE json_array('') END";

fn compile_reply_targets_match(
    value: &QueryScalar,
    negate: bool,
    sql: &mut String,
    params: &mut Vec<SqlValue>,
) {
    if negate {
        sql.push_str("NOT ");
    }
    sql.push_str("EXISTS (SELECT 1 FROM json_each(");
    sql.push_str(REPLY_TARGETS_SQL);
    sql.push_str(") WHERE CAST(value AS TEXT) = ?)");
    params.push(bind_scalar(value));
}

fn compile_filter(
    filter: &QueryFilter,
    sql: &mut String,
    params: &mut Vec<SqlValue>,
) -> Result<(), StoreError> {
    match filter {
        QueryFilter::And { clauses } => compile_group(clauses, " AND ", sql, params)?,
        QueryFilter::Or { clauses } => compile_group(clauses, " OR ", sql, params)?,
        QueryFilter::Not { clause } => {
            sql.push_str("NOT (");
            compile_filter(clause, sql, params)?;
            sql.push(')');
        }
        QueryFilter::Eq { field, value } => {
            if *field == QueryField::ReplyTo {
                compile_reply_targets_match(value, false, sql, params);
            } else {
                compile_compare(*field, " = ", value, sql, params);
            }
        }
        QueryFilter::Ne { field, value } => {
            if *field == QueryField::ReplyTo {
                compile_reply_targets_match(value, true, sql, params);
            } else {
                compile_compare(*field, " != ", value, sql, params);
            }
        }
        QueryFilter::Gt { field, value } => {
            compile_compare(*field, " > ", value, sql, params);
        }
        QueryFilter::Gte { field, value } => {
            compile_compare(*field, " >= ", value, sql, params);
        }
        QueryFilter::Lt { field, value } => {
            compile_compare(*field, " < ", value, sql, params);
        }
        QueryFilter::Lte { field, value } => {
            compile_compare(*field, " <= ", value, sql, params);
        }
        QueryFilter::In { field, value } => {
            if value.is_empty() {
                sql.push('0');
                return Ok(());
            }
            if *field == QueryField::ReplyTo {
                sql.push_str("EXISTS (SELECT 1 FROM json_each(");
                sql.push_str(REPLY_TARGETS_SQL);
                sql.push_str(") WHERE CAST(value AS TEXT) IN (");
                for (index, scalar) in value.iter().enumerate() {
                    if index > 0 {
                        sql.push_str(", ");
                    }
                    sql.push('?');
                    params.push(bind_scalar(scalar));
                }
                sql.push_str("))");
                return Ok(());
            }
            sql.push_str(field_expr(*field));
            sql.push_str(" IN (");
            for (index, scalar) in value.iter().enumerate() {
                if index > 0 {
                    sql.push_str(", ");
                }
                sql.push('?');
                params.push(bind_scalar(scalar));
            }
            sql.push(')');
        }
        QueryFilter::Contains { field, value } => {
            if *field == QueryField::ReplyTo {
                sql.push_str("EXISTS (SELECT 1 FROM json_each(");
                sql.push_str(REPLY_TARGETS_SQL);
                sql.push_str(") WHERE instr(CAST(value AS TEXT), ?) > 0)");
                params.push(SqlValue::Text(value.clone()));
                return Ok(());
            }
            sql.push_str("instr(");
            sql.push_str(field_expr(*field));
            sql.push_str(", ?) > 0");
            params.push(SqlValue::Text(value.clone()));
        }
    }
    Ok(())
}

impl ApprovalAuditStore for SqliteStore {
    fn load_approval_state(&self) -> Result<PersistedApprovalState, StoreError> {
        let data: Option<String> = self
            .lock()
            .query_row("SELECT data FROM approval_state WHERE id = 1", [], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|error| db_error("load approval state", error))?;
        match data {
            Some(text) => serde_json::from_str(&text)
                .map_err(|error| StoreError(format!("decode approval state: {error}"))),
            None => Ok(PersistedApprovalState::default()),
        }
    }

    fn save_approval_state(&self, state: &PersistedApprovalState) -> Result<(), StoreError> {
        let data = to_json("approval state", state)?;
        self.lock()
            .execute(
                "INSERT INTO approval_state(id, data) VALUES (1, ?1)
                 ON CONFLICT(id) DO UPDATE SET data = excluded.data",
                [data],
            )
            .map_err(|error| db_error("save approval state", error))?;
        Ok(())
    }

    fn load_journal_records(&self) -> Result<Vec<PersistedJournalRecord>, StoreError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT data FROM journal_records ORDER BY seq")
            .map_err(|error| db_error("prepare journal records", error))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| db_error("query journal records", error))?;
        let mut records = Vec::new();
        for row in rows {
            let text = row.map_err(|error| db_error("read journal record", error))?;
            let record: PersistedJournalRecord = serde_json::from_str(&text)
                .map_err(|error| StoreError(format!("decode journal record: {error}")))?;
            records.push(record);
        }
        Ok(records)
    }

    fn append_journal_record(&self, record: &PersistedJournalRecord) -> Result<(), StoreError> {
        let data = to_json("journal record", record)?;
        self.lock()
            .execute(
                "INSERT INTO journal_records(id, data) VALUES (?1, ?2)",
                params![record.audit.id.as_str(), data],
            )
            .map_err(|error| db_error("append journal record", error))?;
        Ok(())
    }
}
