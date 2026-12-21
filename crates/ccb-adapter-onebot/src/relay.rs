//! 文件中继：桥替 agent 把宿主机本地文件发布成 OneBot 进程取得到的 HTTP URL。
//!
//! OneBot 实现（SnowLuma）常跑在 podman 容器里，和宿主机不共享文件系统。agent
//! 给出 `/home/.../a.txt` 时，容器里的 `realpath` 只会得到 ENOENT。桥在宿主监听
//! 一个小型只读 HTTP 服务，把本地文件按一次性 token 收存后换成
//! `{public_base}/f/{token}/{文件名}` 交给 OneBot；容器通过
//! `host.containers.internal` 取回文件。
//!
//! 按连接 `settings.file_relay_base` 启用（独立单连接模式仍可用 CLI 参数）；未配置的
//! 连接不中继，本地路径原样透传，兼容 OneBot 与桥共享文件系统或本机裸跑的场景。

use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 单个收下文件的默认大小上限，对齐 SnowLuma 的 4 GiB 文件上传上限。
pub const DEFAULT_MAX_PUBLISH_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// 收下的文件保留多久。启动和后台清理线程会删除过期目录。
const KEEP_FOR: Duration = Duration::from_secs(24 * 3600);
const SWEEP_INTERVAL: Duration = Duration::from_secs(3600);

#[derive(Debug)]
pub enum RelayError {
    NotFound(PathBuf),
    NotAFile(PathBuf),
    TooBig {
        path: PathBuf,
        size: u64,
        limit: u64,
    },
    Io {
        path: PathBuf,
        error: io::Error,
    },
}

impl std::fmt::Display for RelayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RelayError::NotFound(path) => {
                write!(f, "file {} does not exist", path.display())
            }
            RelayError::NotAFile(path) => {
                write!(f, "path {} is not a regular file", path.display())
            }
            RelayError::TooBig { path, size, limit } => write!(
                f,
                "file {} is {} bytes, exceeds file relay limit {} bytes",
                path.display(),
                size,
                limit
            ),
            RelayError::Io { path, error } => {
                write!(f, "file relay I/O error for {}: {error}", path.display())
            }
        }
    }
}

impl std::error::Error for RelayError {}

/// 文件中继。所有共享同一目录的实例看到的是同一份文件。
#[derive(Clone)]
pub struct FileRelay {
    root: PathBuf,
    base: String,
    max_publish_bytes: u64,
}

impl FileRelay {
    pub fn new(
        dir: impl Into<PathBuf>,
        public_base: impl Into<String>,
        max_publish_bytes: u64,
    ) -> Self {
        Self {
            root: dir.into(),
            base: public_base.into().trim_end_matches('/').to_owned(),
            max_publish_bytes,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// 收下一个本机文件，返回 OneBot 进程能 GET 的 URL。
    ///
    /// 用 `fs::copy` 流式复制，不把整个文件读进内存；先写临时文件再 rename，
    /// HTTP 侧不会取到写了一半的文件。
    pub fn publish(&self, source: &Path) -> Result<String, RelayError> {
        let meta = match fs::metadata(source) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(RelayError::NotFound(source.to_owned()));
            }
            Err(error) => {
                return Err(RelayError::Io {
                    path: source.to_owned(),
                    error,
                });
            }
        };
        if !meta.is_file() {
            return Err(RelayError::NotAFile(source.to_owned()));
        }
        if meta.len() > self.max_publish_bytes {
            return Err(RelayError::TooBig {
                path: source.to_owned(),
                size: meta.len(),
                limit: self.max_publish_bytes,
            });
        }

        fs::create_dir_all(&self.root).map_err(|error| RelayError::Io {
            path: self.root.clone(),
            error,
        })?;
        let (token, entry) = loop {
            let token = new_token();
            let entry = self.root.join(&token);
            match fs::create_dir(&entry) {
                Ok(()) => break (token, entry),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(RelayError::Io { path: entry, error });
                }
            }
        };
        let name = safe_name_of(source);
        let dest = entry.join(&name);
        let temp = entry.join(format!(".{name}.part"));
        if let Err(error) = fs::copy(source, &temp) {
            let _ = fs::remove_file(&temp);
            return Err(RelayError::Io {
                path: source.to_owned(),
                error,
            });
        }
        if let Err(error) = fs::rename(&temp, &dest) {
            let _ = fs::remove_file(&temp);
            return Err(RelayError::Io { path: dest, error });
        }
        Ok(format!("{}/f/{token}/{name}", self.base))
    }

    /// 按 token + 文件名找收下的文件。token 必须是 32 位十六进制，文件名不允许
    /// 包含路径分隔符，杜绝目录穿越。
    pub fn lookup(&self, token: &str, name: &str) -> Option<(PathBuf, u64)> {
        let hex = token.as_bytes();
        if hex.len() != 32 || !hex.iter().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name == "."
            || name == ".."
        {
            return None;
        }
        let path = self.root.join(token).join(name);
        let meta = fs::metadata(&path).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some((path, meta.len()))
    }

    /// 删除超过保留期的收存目录，返回删除的目录数。
    pub fn sweep_expired(&self) -> usize {
        self.sweep_expired_older_than(KEEP_FOR)
    }

    fn sweep_expired_older_than(&self, keep: Duration) -> usize {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return 0,
            Err(error) => {
                eprintln!(
                    "ccb-adapter-onebot: sweep file relay {} failed: {error}",
                    self.root.display()
                );
                return 0;
            }
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        let mut removed = 0;
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_dir() {
                continue;
            }
            let age = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|since| now.saturating_sub(since.as_secs()))
                .unwrap_or(0);
            if age >= keep.as_secs() {
                match fs::remove_dir_all(entry.path()) {
                    Ok(()) => removed += 1,
                    Err(error) => eprintln!(
                        "ccb-adapter-onebot: remove expired relay dir {} failed: {error}",
                        entry.path().display()
                    ),
                }
            }
        }
        removed
    }

    /// 阻塞当前线程提供只读文件服务；每条连接一个短命线程。
    pub fn serve(listener: TcpListener, relay: Arc<Self>, shutdown: Arc<AtomicBool>) {
        listener.set_nonblocking(true).ok();
        while !shutdown.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let relay = Arc::clone(&relay);
                    std::thread::spawn(move || {
                        if let Err(error) = handle_connection(stream, &relay) {
                            eprintln!("ccb-adapter-onebot: file relay request failed: {error}");
                        }
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => {
                    eprintln!("ccb-adapter-onebot: file relay accept failed: {error}");
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
}

/// 在后台线程中运行文件服务，并在启动时清理一次过期文件。
pub fn spawn_server(
    listener: TcpListener,
    relay: Arc<FileRelay>,
) -> Result<std::net::SocketAddr, String> {
    let addr = listener
        .local_addr()
        .map_err(|error| format!("file relay local_addr failed: {error}"))?;
    let _ = relay.sweep_expired();
    let sweeper = Arc::clone(&relay);
    std::thread::Builder::new()
        .name("ccb-onebot-relay-sweep".into())
        .spawn(move || {
            loop {
                std::thread::sleep(SWEEP_INTERVAL);
                let _ = sweeper.sweep_expired();
            }
        })
        .map_err(|error| format!("spawn file relay sweeper: {error}"))?;
    let shutdown = Arc::new(AtomicBool::new(false));
    std::thread::Builder::new()
        .name("ccb-onebot-relay".into())
        .spawn(move || FileRelay::serve(listener, relay, shutdown))
        .map_err(|error| format!("spawn file relay server: {error}"))?;
    Ok(addr)
}

fn safe_name_of(source: &Path) -> String {
    let raw = source
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cleaned: String = raw
        .chars()
        .take(120)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "file.bin".to_owned()
    } else {
        cleaned
    }
}

fn new_token() -> String {
    let mut bytes = [0_u8; 16];
    let filled = fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !filled {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0) as u64;
        let mixed = nanos
            ^ (std::process::id() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ (&bytes as *const _ as u64);
        bytes.copy_from_slice(&mixed.to_le_bytes());
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn content_type_of(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("mp4") => "video/mp4",
        Some("mp3") => "audio/mpeg",
        Some("amr") => "audio/amr",
        Some("wav") => "audio/wav",
        Some("ogg") | Some("oga") => "audio/ogg",
        Some("pdf") => "application/pdf",
        Some("txt") => "text/plain; charset=utf-8",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

fn handle_connection(mut stream: TcpStream, relay: &FileRelay) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.len() > 8192 || buffer.windows(4).any(|part| part == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let request = String::from_utf8_lossy(&buffer);
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    let head_only = method == "HEAD";
    if method != "GET" && !head_only {
        return respond_error(&mut stream, 405, "method not allowed");
    }

    let path = target.split('?').next().unwrap_or("");
    let mut segments = path.strip_prefix("/f/").unwrap_or("").splitn(2, '/');
    let token = segments.next().unwrap_or("");
    let name = segments.next().unwrap_or("");

    match relay.lookup(token, name) {
        Some((file, size)) => {
            let content_type = content_type_of(&file);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(header.as_bytes())?;
            if !head_only {
                let mut file = fs::File::open(file)?;
                io::copy(&mut file, &mut stream)?;
            }
            Ok(())
        }
        None => respond_error(&mut stream, 404, "not found"),
    }
}

fn respond_error(stream: &mut TcpStream, status: u16, text: &str) -> io::Result<()> {
    let body = format!("{{\"error\":\"{text}\"}}");
    let header = format!(
        "HTTP/1.1 {status} {text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "ccb-relay-test-{}-{name}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn publishes_and_serves_file_over_http() {
        let temp = TempDir::new("http");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let relay = Arc::new(FileRelay::new(
            temp.0.join("store"),
            format!("http://{addr}"),
            DEFAULT_MAX_PUBLISH_BYTES,
        ));
        let shutdown = Arc::new(AtomicBool::new(false));
        let serve_relay = Arc::clone(&relay);
        let serve_shutdown = Arc::clone(&shutdown);
        let thread = std::thread::spawn(move || {
            FileRelay::serve(listener, serve_relay, serve_shutdown);
        });

        let source = temp.0.join("一张 图.txt");
        fs::write(&source, b"relay-bytes").expect("write");
        let url = relay.publish(&source).expect("publish");
        assert!(url.starts_with(&format!("http://{addr}/f/")), "{url}");
        assert!(url.ends_with("/____.txt"), "{url}");

        let response = ureq::get(&url).call().expect("GET relayed file");
        let body = response.into_body().read_to_string().expect("read body");
        assert_eq!(body, "relay-bytes");

        shutdown.store(true, Ordering::SeqCst);
        thread.join().expect("server thread");
    }

    #[test]
    fn rejects_missing_non_file_and_oversized_sources() {
        let temp = TempDir::new("limits");
        let relay = FileRelay::new(temp.0.join("store"), "http://x", 4);
        assert!(matches!(
            relay.publish(&temp.0.join("missing")),
            Err(RelayError::NotFound(_))
        ));
        let dir = temp.0.join("dir");
        fs::create_dir_all(&dir).expect("dir");
        assert!(matches!(relay.publish(&dir), Err(RelayError::NotAFile(_))));
        let big = temp.0.join("big.bin");
        fs::write(&big, b"12345").expect("write");
        assert!(matches!(
            relay.publish(&big),
            Err(RelayError::TooBig {
                size: 5,
                limit: 4,
                ..
            })
        ));
    }

    #[test]
    fn lookup_rejects_bad_tokens_and_traversal() {
        let temp = TempDir::new("traversal");
        let relay = FileRelay::new(temp.0.join("store"), "http://x", 1024);
        assert!(relay.lookup("not-hex", "a.txt").is_none());
        assert!(
            relay
                .lookup("0123456789abcdef0123456789abcdef", "../../etc/passwd")
                .is_none()
        );
        assert!(
            relay
                .lookup("0123456789abcdef0123456789abcdef", ".")
                .is_none()
        );
    }

    #[test]
    fn sweep_removes_expired_entries() {
        let temp = TempDir::new("sweep");
        let relay = FileRelay::new(temp.0.join("store"), "http://x", 1024);
        let source = temp.0.join("a.txt");
        fs::write(&source, b"bytes").expect("write");
        relay.publish(&source).expect("publish");
        assert_eq!(relay.sweep_expired_older_than(Duration::ZERO), 1);
        assert!(fs::read_dir(relay.root()).expect("root").next().is_none());
    }
}
