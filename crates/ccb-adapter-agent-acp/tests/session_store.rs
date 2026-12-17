use ccb_adapter_agent_acp::session::{AgentSessionRecord, AgentSessionStatus, AgentSessionStore};
use ccb_adapter_agent_acp::{SessionConfigValue, SqliteAgentSessionStore};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_db_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ccb-agent-session-{name}-{}-{}.sqlite3",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

#[test]
fn sqlite_agent_session_roundtrip_survives_reopen() {
    let path = temp_db_path("roundtrip");
    let record = AgentSessionRecord {
        session_id: Some("acp-session-1".into()),
        status: AgentSessionStatus::Active,
        session_mode: Some("plan".into()),
        config_options: BTreeMap::from([
            (
                "model".to_string(),
                SessionConfigValue::Select("smart".into()),
            ),
            ("trace".to_string(), SessionConfigValue::Boolean(true)),
        ]),
    };
    {
        let store = SqliteAgentSessionStore::open(&path).unwrap();
        assert!(store.load("agent:doubao/room-1").unwrap().is_none());
        store.save("agent:doubao/room-1", &record).unwrap();
    }
    {
        let store = SqliteAgentSessionStore::open(&path).unwrap();
        assert_eq!(
            store.load("agent:doubao/room-1").unwrap(),
            Some(record.clone())
        );
        let broken = AgentSessionRecord {
            status: AgentSessionStatus::Broken {
                error: "session/load -32002: not found".into(),
            },
            ..record.clone()
        };
        store.save("agent:doubao/room-1", &broken).unwrap();
    }
    {
        let store = SqliteAgentSessionStore::open(&path).unwrap();
        let loaded = store
            .load("agent:doubao/room-1")
            .unwrap()
            .expect("session persisted");
        assert_eq!(loaded.session_id.as_deref(), Some("acp-session-1"));
        assert_eq!(
            loaded.status,
            AgentSessionStatus::Broken {
                error: "session/load -32002: not found".into()
            }
        );
        assert_eq!(loaded.session_mode.as_deref(), Some("plan"));
        assert_eq!(
            loaded.config_options.get("model"),
            Some(&SessionConfigValue::Select("smart".into()))
        );
        assert_eq!(
            loaded.config_options.get("trace"),
            Some(&SessionConfigValue::Boolean(true))
        );
        store.delete("agent:doubao/room-1").unwrap();
        assert!(store.load("agent:doubao/room-1").unwrap().is_none());
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sqlite_agent_session_stores_are_independent_per_file() {
    let first = SqliteAgentSessionStore::open_in_memory().unwrap();
    let second = SqliteAgentSessionStore::open_in_memory().unwrap();
    let record = AgentSessionRecord {
        session_id: Some("s1".into()),
        ..AgentSessionRecord::default()
    };
    first.save("agent:doubao/room-1", &record).unwrap();
    assert_eq!(first.load("agent:doubao/room-1").unwrap(), Some(record));
    assert!(second.load("agent:doubao/room-1").unwrap().is_none());
}
