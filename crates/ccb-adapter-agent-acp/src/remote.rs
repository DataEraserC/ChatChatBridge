//! MCP 子进程回连桥进程的本地 IPC 客户端（每请求一条 TCP 连接，一行 JSON）。

use crate::mcp::McpBackend;
use crate::media::AgentMediaStager;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RPC_TIMEOUT: Duration = Duration::from_secs(120);
const ATTACHMENT_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
static ATTACHMENT_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn call_endpoint(
    endpoint: &str,
    token: Option<&str>,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let mut stream = TcpStream::connect(endpoint)
        .map_err(|e| format!("connect ccb endpoint {endpoint}: {e}"))?;
    stream
        .set_read_timeout(Some(RPC_TIMEOUT))
        .and_then(|()| stream.set_write_timeout(Some(RPC_TIMEOUT)))
        .map_err(|e| format!("configure ccb endpoint: {e}"))?;
    let mut request = json!({"id": 1, "method": method, "params": params});
    if let Some(token) = token {
        request["token"] = json!(token);
    }
    let mut line =
        serde_json::to_string(&request).map_err(|e| format!("serialize request: {e}"))?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write ccb endpoint: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut response_line = String::new();
    let n = reader
        .read_line(&mut response_line)
        .map_err(|e| format!("read ccb endpoint: {e}"))?;
    if n == 0 {
        return Err("ccb endpoint closed without response".into());
    }
    let response: Value = serde_json::from_str(response_line.trim())
        .map_err(|e| format!("bad response from ccb endpoint: {e}"))?;
    if let Some(error) = response.get("error") {
        let code = error.get("code").and_then(Value::as_str).unwrap_or("error");
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("endpoint error");
        return Err(format!("{code}: {message}"));
    }
    Ok(response.get("result").cloned().unwrap_or(Value::Null))
}

pub struct RemoteMcpBackend {
    pub endpoint: String,
    pub token: Option<String>,
    pub room_id: String,
    pub sender_id: String,
    pub attachment_staging_dir: Option<PathBuf>,
    media_stager: Option<AgentMediaStager>,
}

impl RemoteMcpBackend {
    pub fn from_env() -> Result<Self, String> {
        let endpoint = std::env::var("CCB_MCP_ENDPOINT")
            .map_err(|_| "CCB_MCP_ENDPOINT is not set".to_string())?;
        let token = std::env::var("CCB_MCP_TOKEN")
            .ok()
            .filter(|token| !token.is_empty());
        let room_id = std::env::var("CCB_AGENT_ROOM_ID")
            .map_err(|_| "CCB_AGENT_ROOM_ID is not set".to_string())?;
        let sender_id = std::env::var("CCB_AGENT_SENDER_ID")
            .map_err(|_| "CCB_AGENT_SENDER_ID is not set".to_string())?;
        let attachment_staging_dir = std::env::var("CCB_ATTACHMENT_STAGING_DIR")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("STATE_DIRECTORY")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
                    .map(|value| PathBuf::from(value).join("attachments"))
            });
        let media_stager = std::env::var("CCB_AGENT_MEDIA_DIR")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(|value| AgentMediaStager::new(Some(PathBuf::from(value))));
        Ok(Self {
            endpoint,
            token,
            room_id,
            sender_id,
            attachment_staging_dir,
            media_stager,
        })
    }
}

impl McpBackend for RemoteMcpBackend {
    fn list_tools(&mut self) -> Result<Vec<Value>, String> {
        let result = call_endpoint(
            &self.endpoint,
            self.token.as_deref(),
            "tools/list",
            json!({}),
        )?;
        result
            .as_array()
            .cloned()
            .ok_or_else(|| "ccb endpoint tools/list did not return an array".into())
    }

    fn call_tool(&mut self, name: &str, mut arguments: Value) -> Result<Value, String> {
        if name == "ccb:send"
            && let Some(staging_dir) = &self.attachment_staging_dir
        {
            stage_send_attachments(&mut arguments, staging_dir)?;
        }
        let result = call_endpoint(
            &self.endpoint,
            self.token.as_deref(),
            "tools/call",
            json!({
                "room_id": self.room_id,
                "sender_id": self.sender_id,
                "name": name,
                "args": arguments
            }),
        )?;
        match result.get("ok").and_then(Value::as_bool) {
            Some(true) => {
                let mut value = result.get("value").cloned().unwrap_or(Value::Null);
                if name == "ccb:query_messages"
                    && let Some(stager) = self.media_stager.as_mut()
                {
                    stager.localize_query_result(&mut value);
                }
                Ok(value)
            }
            Some(false) => {
                let code = result
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                let message = result
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("tool call failed");
                Err(format!("{code}: {message}"))
            }
            None => Err(format!("bad tools/call response: {result}")),
        }
    }
}

/// ACP agent 可能运行在私有挂载命名空间里，它看到的本机路径与网关/平台适配器
/// 看到的路径不一定相同。发送前把本地文件复制到共享状态目录，并把消息里的路径
/// 改写为双方都可访问的 staging 路径；复制失败要立刻返回错误，不能等投递时才失败。
fn stage_send_attachments(arguments: &mut Value, staging_dir: &Path) -> Result<(), String> {
    let Some(segments) = arguments
        .pointer_mut("/content/segments")
        .and_then(Value::as_array_mut)
    else {
        return Ok(());
    };
    if !segments.iter().any(|segment| {
        segment.get("type").and_then(Value::as_str) == Some("file")
            && segment.get("path").and_then(Value::as_str).is_some()
    }) {
        return Ok(());
    }

    fs::create_dir_all(staging_dir).map_err(|error| {
        format!(
            "create attachment staging dir {}: {error}",
            staging_dir.display()
        )
    })?;
    cleanup_old_attachments(staging_dir);
    let staging_canonical = fs::canonicalize(staging_dir).map_err(|error| {
        format!(
            "resolve attachment staging dir {}: {error}",
            staging_dir.display()
        )
    })?;

    for segment in segments {
        if segment.get("type").and_then(Value::as_str) != Some("file") {
            continue;
        }
        let Some(path) = segment.get("path").and_then(Value::as_str) else {
            continue;
        };
        let source = Path::new(path);
        if !source.is_absolute() {
            return Err(format!("file path must be absolute: {path}"));
        }
        let display_name = segment
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .or_else(|| source.file_name().and_then(|name| name.to_str()))
            .unwrap_or("file");
        let metadata = fs::metadata(source)
            .map_err(|error| format!("file {display_name} unavailable: {error}"))?;
        if !metadata.is_file() {
            return Err(format!("file {display_name} is not a regular file"));
        }
        let canonical = fs::canonicalize(source)
            .map_err(|error| format!("file {display_name} unavailable: {error}"))?;
        if canonical.starts_with(&staging_canonical) {
            continue;
        }

        let filename = sanitize_attachment_name(display_name);
        let unique = format!(
            "{}-{}-{}-{}",
            attachment_timestamp(),
            std::process::id(),
            ATTACHMENT_COUNTER.fetch_add(1, Ordering::Relaxed),
            filename
        );
        let destination = staging_dir.join(unique);
        fs::copy(&canonical, &destination).map_err(|error| {
            let _ = fs::remove_file(&destination);
            format!("stage file {display_name}: {error}")
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o600)).map_err(
                |error| {
                    let _ = fs::remove_file(&destination);
                    format!("set staged file {display_name} permissions: {error}")
                },
            )?;
        }
        let staged_path = destination.to_string_lossy().into_owned();
        segment["path"] = Value::String(staged_path);
    }
    Ok(())
}

fn sanitize_attachment_name(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '/' | '\\' | '"'))
        .take(120)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "file".into()
    } else {
        cleaned.to_string()
    }
}

fn attachment_timestamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

fn cleanup_old_attachments(staging_dir: &Path) {
    let Ok(entries) = fs::read_dir(staging_dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if now
            .duration_since(modified)
            .is_ok_and(|age| age > ATTACHMENT_RETENTION)
        {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "ccb-remote-{label}-{}-{}",
            std::process::id(),
            attachment_timestamp()
        ))
    }

    #[test]
    fn stages_local_file_into_shared_directory() {
        let base = temp_dir("stage");
        let source_dir = base.join("sandbox");
        let staging = base.join("shared");
        fs::create_dir_all(&source_dir).unwrap();
        let source = source_dir.join("简历.docx");
        fs::write(&source, b"docx-bytes").unwrap();
        let mut arguments = json!({
            "content": {
                "segments": [
                    {"type": "text", "text": "文件"},
                    {"type": "file", "name": "简历.docx", "path": source.to_string_lossy()}
                ]
            }
        });

        stage_send_attachments(&mut arguments, &staging).unwrap();
        let staged = arguments["content"]["segments"][1]["path"]
            .as_str()
            .unwrap();
        assert_ne!(staged, source.to_string_lossy());
        assert!(Path::new(staged).starts_with(fs::canonicalize(&staging).unwrap()));
        assert_eq!(fs::read(staged).unwrap(), b"docx-bytes");
        assert_eq!(
            arguments["content"]["segments"][1]["name"].as_str(),
            Some("简历.docx")
        );

        // 已经位于 staging 目录内的文件不重复复制。
        let mut already_staged = arguments.clone();
        stage_send_attachments(&mut already_staged, &staging).unwrap();
        assert_eq!(
            already_staged["content"]["segments"][1]["path"].as_str(),
            Some(staged)
        );
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn rejects_missing_relative_or_directory_paths() {
        let base = temp_dir("reject");
        let staging = base.join("shared");
        fs::create_dir_all(&base).unwrap();

        let mut missing = json!({
            "content": {"segments": [{"type": "file", "path": base.join("missing.txt").to_string_lossy()}]}
        });
        let error = stage_send_attachments(&mut missing, &staging).unwrap_err();
        assert!(error.contains("unavailable"), "{error}");

        let mut relative = json!({
            "content": {"segments": [{"type": "file", "path": "relative.txt"}]}
        });
        let error = stage_send_attachments(&mut relative, &staging).unwrap_err();
        assert!(error.contains("absolute"), "{error}");

        let mut directory = json!({
            "content": {"segments": [{"type": "file", "path": base.to_string_lossy()}]}
        });
        let error = stage_send_attachments(&mut directory, &staging).unwrap_err();
        assert!(error.contains("regular file"), "{error}");
        let _ = fs::remove_dir_all(base);
    }
}
