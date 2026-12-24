//! 投递给 ACP Agent 的附件本地化。
//!
//! 平台消息里的图片/文件通常是会过期且很长的签名 URL。直接塞进 prompt 既浪费 token，
//! 也会让 Agent 反复 curl。这里在投递前把附件下载/复制到 Agent 工作区内的约定目录，
//! prompt 只展示本地路径；下载失败时保留简短占位，避免把超长 URL 带入上下文。

use ccb_media::MediaCache;
use ccb_proto::content::{ContentSegment, FileSegment, Forward, ImageSegment, parse_content};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_FILE_BYTES: usize = 128 * 1024 * 1024;

pub struct AgentMediaStager {
    root: Option<PathBuf>,
    shared: MediaCache,
    cache: HashMap<String, Option<PathBuf>>,
    cleaned: bool,
}

impl AgentMediaStager {
    pub fn new(root: Option<PathBuf>) -> Self {
        Self {
            root,
            shared: MediaCache::from_env(),
            cache: HashMap::new(),
            cleaned: false,
        }
    }

    /// 把规范内容渲染为给 Agent 的文本，附件改为本地路径。
    pub fn render_content(&mut self, content: &Value) -> String {
        match parse_content(content) {
            Ok(parsed) => self.render_segments(&parsed.segments),
            Err(_) => content.to_string(),
        }
    }

    fn render_segments(&mut self, segments: &[ContentSegment]) -> String {
        let mut out = String::new();
        for segment in segments {
            match segment {
                ContentSegment::Text { text } => out.push_str(text),
                ContentSegment::Image(image) => out.push_str(&self.render_image(image)),
                ContentSegment::File(file) => out.push_str(&self.render_file(file)),
                ContentSegment::Forward(forward) => out.push_str(&self.render_forward(forward)),
                ContentSegment::Card(card) => out.push_str(&card.plain_text()),
                other => out.push_str(&other.placeholder_text()),
            }
        }
        out
    }

    fn render_forward(&mut self, forward: &Forward) -> String {
        let mut out = String::from("[合并转发]");
        for (index, message) in forward.messages.iter().enumerate() {
            out.push('\n');
            out.push_str(&format!("{}. ", index + 1));
            if let Some(name) = message
                .sender_name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                out.push_str(name);
                out.push_str(": ");
            }
            out.push_str(&self.render_segments(&message.content.segments));
        }
        out
    }

    /// Agent 主动拉取历史消息时，把查询结果里的图片/文件 URL 替换为本地副本路径。
    pub fn localize_query_result(&mut self, result: &mut Value) {
        let Some(messages) = result.get_mut("messages").and_then(Value::as_array_mut) else {
            return;
        };
        for item in messages {
            if let Some(content) = item
                .get_mut("message")
                .and_then(|message| message.get_mut("content"))
            {
                self.localize_content(content);
            }
        }
    }

    fn localize_content(&mut self, content: &mut Value) {
        let Some(segments) = content.get_mut("segments").and_then(Value::as_array_mut) else {
            return;
        };
        for segment in segments {
            self.localize_segment(segment);
        }
    }

    fn localize_segment(&mut self, segment: &mut Value) {
        let Some(object) = segment.as_object_mut() else {
            return;
        };
        let kind = object
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string);
        match kind.as_deref() {
            Some("image") => {
                let Some(url) = object
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                else {
                    return;
                };
                let name = object
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| filename_from_url(&url, "image"));
                match self.stage_url(&url, &name, MAX_IMAGE_BYTES) {
                    Some(path) => {
                        object.remove("url");
                        object.insert(
                            "path".into(),
                            Value::String(path.to_string_lossy().into_owned()),
                        );
                        object
                            .entry("name".to_string())
                            .or_insert_with(|| Value::String(name));
                    }
                    None => {
                        object.remove("url");
                        object.insert("unavailable".into(), Value::Bool(true));
                    }
                }
            }
            Some("file") => {
                let url = object
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let local_path = object
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if url.is_none()
                    && local_path
                        .as_ref()
                        .is_none_or(|path| self.is_local_media(path))
                {
                    return;
                }
                let name = object
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
                    .or_else(|| url.as_deref().map(|url| filename_from_url(url, "file")))
                    .or_else(|| {
                        local_path
                            .as_deref()
                            .and_then(|path| Path::new(path).file_name())
                            .and_then(|name| name.to_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| "file".into());
                let staged = if let Some(url) = &url {
                    self.stage_url(url, &name, MAX_FILE_BYTES)
                } else if let Some(path) = &local_path {
                    self.stage_local_path(path, &name)
                } else {
                    None
                };
                match staged {
                    Some(path) => {
                        object.remove("url");
                        object.insert(
                            "path".into(),
                            Value::String(path.to_string_lossy().into_owned()),
                        );
                    }
                    None => {
                        object.remove("url");
                        object.remove("path");
                        object.insert("unavailable".into(), Value::Bool(true));
                    }
                }
            }
            Some("forward") => {
                if let Some(messages) = object.get_mut("messages").and_then(Value::as_array_mut) {
                    for message in messages {
                        if let Some(content) = message.get_mut("content") {
                            self.localize_content(content);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn is_local_media(&self, path: &str) -> bool {
        let Some(root) = &self.root else {
            return false;
        };
        let Ok(root) = fs::canonicalize(root) else {
            return false;
        };
        fs::canonicalize(path).is_ok_and(|path| path.starts_with(root))
    }

    fn render_image(&mut self, image: &ImageSegment) -> String {
        let name = image
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| filename_from_url(&image.url, "image"));
        let Some(path) = self.stage_url(&image.url, &name, MAX_IMAGE_BYTES) else {
            if self.root.is_some() {
                return format!("[图片: {name}（无法下载到本地）]");
            }
            return format!("[图片: {}]", image.url);
        };
        format!("[图片: {}]", path.display())
    }

    fn render_file(&mut self, file: &FileSegment) -> String {
        let name = file.display_name();
        let source = file.source();
        if source.is_empty() {
            return format!("[文件: {name}（不可用）]");
        }
        let staged = if let Some(path) = &file.path {
            self.stage_local_path(path, &name)
        } else if let Some(url) = &file.url {
            self.stage_url(url, &name, MAX_FILE_BYTES)
        } else {
            None
        };
        match staged {
            Some(path) => format!("[文件: {name} {}]", path.display()),
            None if self.root.is_some() => format!("[文件: {name}（无法获取本地副本）]"),
            None => format!("[文件: {name} {source}]"),
        }
    }

    fn stage_url(&mut self, url: &str, name: &str, limit: usize) -> Option<PathBuf> {
        let key = format!("url:{url}");
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        let root = self.root.as_ref()?.clone();
        self.prepare_root(&root);
        let object_key = MediaCache::key_for_url(url);
        let destination = workspace_destination(&root, &object_key, name);
        let cached = if is_non_empty_file(&destination) {
            Some(destination)
        } else {
            match self.shared.materialize(url, limit as u64) {
                Ok(media) => match link_or_copy(&media.path, &destination) {
                    Ok(()) => Some(destination),
                    Err(error) => {
                        eprintln!(
                            "ccb-adapter-agent-acp: expose cached attachment {name} failed: {error}"
                        );
                        None
                    }
                },
                Err(error) => {
                    eprintln!("ccb-adapter-agent-acp: stage attachment failed for {name}: {error}");
                    None
                }
            }
        };
        self.cache.insert(key, cached.clone());
        cached
    }

    fn stage_local_path(&mut self, path: &str, name: &str) -> Option<PathBuf> {
        let key = format!("path:{path}");
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        let root = self.root.as_ref()?.clone();
        let source = Path::new(path);
        let metadata = fs::metadata(source).ok()?;
        if !metadata.is_file() {
            return None;
        }
        let canonical = fs::canonicalize(source).ok()?;
        let root_canonical = fs::canonicalize(&root).ok();
        if root_canonical
            .as_ref()
            .is_some_and(|root| canonical.starts_with(root))
        {
            self.cache.insert(key, Some(canonical.clone()));
            return Some(canonical);
        }
        self.prepare_root(&root);
        let object_key = MediaCache::key_for_path(path);
        let destination = workspace_destination(&root, &object_key, name);
        let cached = if is_non_empty_file(&destination) {
            Some(destination)
        } else {
            match link_or_copy(&canonical, &destination) {
                Ok(()) => Some(destination),
                Err(error) => {
                    eprintln!("ccb-adapter-agent-acp: copy attachment {name} failed: {error}");
                    None
                }
            }
        };
        self.cache.insert(key, cached.clone());
        cached
    }

    fn prepare_root(&mut self, root: &Path) {
        if let Err(error) = fs::create_dir_all(root) {
            eprintln!(
                "ccb-adapter-agent-acp: create attachment dir {}: {error}",
                root.display()
            );
            return;
        }
        if !self.cleaned {
            self.cleaned = true;
            cleanup_old_files(root, self.shared.retention());
        }
    }
}

fn filename_from_url(url: &str, fallback: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    without_query
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn sanitize_name(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '/' | '\\' | '"'))
        .take(120)
        .collect();
    let cleaned = cleaned.trim_matches('.');
    if cleaned.is_empty() {
        "attachment".into()
    } else {
        cleaned.to_string()
    }
}

fn workspace_destination(root: &Path, key: &str, name: &str) -> PathBuf {
    root.join(format!("{key}-{}", sanitize_name(name)))
}

fn is_non_empty_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}

fn link_or_copy(source: &Path, destination: &Path) -> std::io::Result<()> {
    if is_non_empty_file(destination) {
        return Ok(());
    }
    match fs::hard_link(source, destination) {
        Ok(()) => {
            set_private_file_permissions(destination);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(_) => {
            let temp = destination.with_extension(format!(
                "part-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_nanos())
                    .unwrap_or_default()
            ));
            let result = fs::copy(source, &temp).and_then(|_| {
                set_private_file_permissions(&temp);
                match fs::rename(&temp, destination) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
                    Err(error) => Err(error),
                }
            });
            if result.is_err() {
                let _ = fs::remove_file(&temp);
            }
            result
        }
    }
}

fn set_private_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

fn cleanup_old_files(root: &Path, retention: std::time::Duration) {
    let Ok(entries) = fs::read_dir(root) else {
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
            .is_ok_and(|age| age > retention)
        {
            let _ = fs::remove_file(path);
        }
    }
}
#[cfg(test)]
fn timestamp() -> u128 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "ccb-agent-media-{label}-{}-{}",
            std::process::id(),
            timestamp()
        ))
    }

    fn serve_once(body: &'static [u8], content_type: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn renders_images_and_forward_files_as_local_paths() {
        let base = temp_dir("render");
        let root = base.join("attachments");
        let server = serve_once(b"\x89PNG\r\n\x1a\nfake-png", "image/png");
        let mut stager = AgentMediaStager::new(Some(root.clone()));
        let content = json!({
            "text": "",
            "segments": [
                {"type": "image", "url": format!("{server}/card-0.png")},
                {
                    "type": "forward",
                    "messages": [{
                        "sender_name": "豆包",
                        "content": {
                            "text": "",
                            "segments": [{
                                "type": "file",
                                "url": format!("{server}/demo.txt"),
                                "name": "demo.txt"
                            }]
                        }
                    }]
                }
            ]
        });
        let rendered = stager.render_content(&content);
        assert!(rendered.contains("[图片: "), "{rendered}");
        assert!(rendered.contains("demo.txt"), "{rendered}");
        assert!(!rendered.contains(&server), "{rendered}");
        let image_path = rendered
            .split("[图片: ")
            .nth(1)
            .unwrap()
            .split(']')
            .next()
            .unwrap();
        let image_path = Path::new(image_path);
        assert!(image_path.starts_with(fs::canonicalize(&root).unwrap()));
        assert_eq!(fs::read(image_path).unwrap(), b"\x89PNG\r\n\x1a\nfake-png");
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn localizes_query_result_media_to_local_paths() {
        let base = temp_dir("query");
        let root = base.join("attachments");
        let server = serve_once(b"local-media-bytes", "application/octet-stream");
        let mut stager = AgentMediaStager::new(Some(root.clone()));
        let mut result = json!({
            "messages": [{
                "seq": 1,
                "message": {
                    "id": "m1",
                    "content": {
                        "text": "",
                        "segments": [
                            {"type": "image", "url": format!("{server}/card.png"), "name": "card.png"},
                            {"type": "file", "url": format!("{server}/video.mp4"), "name": "video.mp4"},
                            {
                                "type": "forward",
                                "messages": [{
                                    "sender_name": "豆包",
                                    "content": {
                                        "text": "",
                                        "segments": [{
                                            "type": "file",
                                            "url": format!("{server}/meta.json"),
                                            "name": "meta.json"
                                        }]
                                    }
                                }]
                            }
                        ]
                    }
                }
            }],
            "has_more": false
        });
        stager.localize_query_result(&mut result);
        let segments = result["messages"][0]["message"]["content"]["segments"]
            .as_array()
            .unwrap();
        assert!(segments[0].get("url").is_none());
        assert!(segments[0]["path"].as_str().unwrap().contains("card.png"));
        assert_eq!(
            fs::read(segments[0]["path"].as_str().unwrap()).unwrap(),
            b"local-media-bytes"
        );
        assert!(segments[1].get("url").is_none());
        assert!(segments[1]["path"].as_str().unwrap().contains("video.mp4"));
        let nested = &segments[2]["messages"][0]["content"]["segments"][0];
        assert!(nested.get("url").is_none());
        assert!(nested["path"].as_str().unwrap().contains("meta.json"));
        assert!(!result.to_string().contains(&server));
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn download_failure_uses_short_placeholder_without_url() {
        let base = temp_dir("fail");
        let root = base.join("attachments");
        let mut stager = AgentMediaStager::new(Some(root));
        let url = "http://127.0.0.1:1/very-long-signed-name.png?token=secret";
        let rendered = stager.render_content(&json!({
            "text": "",
            "segments": [{"type": "image", "url": url, "name": "very-long-signed-name.png"}]
        }));
        assert_eq!(
            rendered,
            "[图片: very-long-signed-name.png（无法下载到本地）]"
        );
        assert!(!rendered.contains("http"));
        let _ = fs::remove_dir_all(base);
    }
}
