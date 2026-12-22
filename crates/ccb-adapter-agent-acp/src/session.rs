use crate::acp::SessionConfigValue;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// 一个 Agent 虚拟房间对应的 ACP 会话状态。
///
/// `session_id` 是 ACP 服务端分配的会话标识；`room_id` 是 CCB/MergedRoom
/// 看到的稳定虚拟房间号，映射由 agent 适配器维护。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionRecord {
    pub session_id: Option<String>,
    pub status: AgentSessionStatus,
    pub session_mode: Option<String>,
    pub config_options: BTreeMap<String, SessionConfigValue>,
}

impl Default for AgentSessionRecord {
    fn default() -> Self {
        Self {
            session_id: None,
            status: AgentSessionStatus::Active,
            session_mode: None,
            config_options: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentSessionStatus {
    Active,
    Broken { error: String },
}

/// ACP 会话映射与期望配置的存储接口。实现者必须线程安全，供适配器 worker 访问。
pub trait AgentSessionStore: Send + Sync {
    fn load(&self, room_id: &str) -> Result<Option<AgentSessionRecord>, String>;
    fn save(&self, room_id: &str, record: &AgentSessionRecord) -> Result<(), String>;
    fn delete(&self, room_id: &str) -> Result<(), String>;
    fn load_last_wake_message_id(&self, room_id: &str) -> Result<Option<String>, String>;
    fn save_last_wake_message_id(&self, room_id: &str, message_id: &str) -> Result<(), String>;
}

#[derive(Debug, Default)]
pub struct MemoryAgentSessionStore {
    records: Mutex<BTreeMap<String, AgentSessionRecord>>,
    last_wake_message_ids: Mutex<BTreeMap<String, String>>,
}

impl MemoryAgentSessionStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl AgentSessionStore for MemoryAgentSessionStore {
    fn load(&self, room_id: &str) -> Result<Option<AgentSessionRecord>, String> {
        self.records
            .lock()
            .map_err(|_| "memory agent session store poisoned".to_string())
            .map(|records| records.get(room_id).cloned())
    }

    fn save(&self, room_id: &str, record: &AgentSessionRecord) -> Result<(), String> {
        self.records
            .lock()
            .map_err(|_| "memory agent session store poisoned".to_string())
            .map(|mut records| {
                records.insert(room_id.to_string(), record.clone());
            })
    }

    fn delete(&self, room_id: &str) -> Result<(), String> {
        self.records
            .lock()
            .map_err(|_| "memory agent session store poisoned".to_string())
            .map(|mut records| {
                records.remove(room_id);
            })
    }

    fn load_last_wake_message_id(&self, room_id: &str) -> Result<Option<String>, String> {
        self.last_wake_message_ids
            .lock()
            .map_err(|_| "memory agent session store poisoned".to_string())
            .map(|ids| ids.get(room_id).cloned())
    }

    fn save_last_wake_message_id(&self, room_id: &str, message_id: &str) -> Result<(), String> {
        self.last_wake_message_ids
            .lock()
            .map_err(|_| "memory agent session store poisoned".to_string())
            .map(|mut ids| {
                ids.insert(room_id.to_string(), message_id.to_string());
            })
    }
}

pub type SharedAgentSessionStore = Arc<dyn AgentSessionStore>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_persists_last_wake_message_id_per_room() {
        let store = MemoryAgentSessionStore::new();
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
