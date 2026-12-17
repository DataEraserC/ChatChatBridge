use ccb_proto::adapter_wire::{ADAPTER_WIRE_VERSION, AdapterToHost, HostToAdapter};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_config(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir();
    let db = dir.join(format!(
        "ccb-acp-process-{name}-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let config = dir.join(format!(
        "ccb-acp-process-{name}-{}-{nonce}.toml",
        std::process::id()
    ));
    std::fs::write(
        &config,
        format!(
            r#"
adapter_id = "agent"
room_id = "agent:room/1"
sender_id = "agent-sender"
argv = ["/bin/true"]
session_db_path = "{}"
"#,
            db.display()
        ),
    )
    .unwrap();
    (config, db)
}

#[test]
fn process_registers_room_and_sender_then_shuts_down() {
    let (config, db) = temp_config("register");
    let mut child = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-agent-acp"))
        .args(["--config", config.to_str().unwrap()])
        .env("CCB_GATEWAY_MCP_ENDPOINT", "127.0.0.1:9")
        .env("CCB_GATEWAY_MCP_TOKEN", "token")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let register: AdapterToHost = serde_json::from_str(line.trim()).unwrap();
    match register {
        AdapterToHost::Register {
            version,
            adapter_id,
            rooms,
            senders,
        } => {
            assert_eq!(version, ADAPTER_WIRE_VERSION);
            assert_eq!(adapter_id.as_str(), "agent");
            assert_eq!(rooms.len(), 1);
            assert_eq!(rooms[0].id.as_str(), "agent:room/1");
            assert_eq!(senders.len(), 1);
            assert_eq!(senders[0].room_id.as_str(), "agent:room/1");
            assert_eq!(senders[0].sender_id.as_str(), "agent-sender");
        }
        other => panic!("expected register, got {other:?}"),
    }
    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&HostToAdapter::Shutdown).unwrap()
    )
    .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    assert!(child.wait().unwrap().success());
    let _ = std::fs::remove_file(config);
    let _ = std::fs::remove_file(db);
}

#[test]
fn process_fails_when_gateway_mcp_env_is_missing() {
    let (config, db) = temp_config("missing-env");
    let output = Command::new(env!("CARGO_BIN_EXE_ccb-adapter-agent-acp"))
        .args(["--config", config.to_str().unwrap()])
        .env_remove("CCB_GATEWAY_MCP_ENDPOINT")
        .env_remove("CCB_GATEWAY_MCP_TOKEN")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("CCB_GATEWAY_MCP_ENDPOINT is not set"),
        "{stderr}"
    );
    let _ = std::fs::remove_file(config);
    let _ = std::fs::remove_file(db);
}
