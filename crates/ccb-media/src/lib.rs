//! 共享媒体缓存：把会过期的平台附件 URL 物化为本地文件。
//!
//! 本 crate 不感知平台或 Agent；官方适配器共享同一个缓存目录时，同一 URL 的并发
//! 下载会通过磁盘文件和跨进程文件锁合并为一次，下载完成后所有消费者复用同一个文件。
//! 缓存条目按 URL 哈希确定性命名，并带有保留期和总容量清理。

use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const ENV_CACHE_DIR: &str = "CCB_MEDIA_CACHE_DIR";
pub const ENV_RETENTION_SECS: &str = "CCB_MEDIA_RETENTION_SECS";
pub const ENV_MAX_BYTES: &str = "CCB_MEDIA_MAX_BYTES";
pub const ENV_TIMEOUT_SECS: &str = "CCB_MEDIA_TIMEOUT_SECS";

pub const DEFAULT_RETENTION_SECS: u64 = 3 * 24 * 60 * 60;
pub const DEFAULT_MAX_BYTES: u64 = 3 * 1024 * 1024 * 1024;
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;
const CLEANUP_INTERVAL: Duration = Duration::from_secs(5 * 60);
const RECENT_QUOTA_GRACE: Duration = Duration::from_secs(60);
const USER_AGENT: &str = "CCB/1.0";
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaConfig {
    pub root: PathBuf,
    pub retention: Duration,
    pub max_total_bytes: u64,
    pub timeout: Duration,
}

impl MediaConfig {
    pub fn new(root: impl Into<PathBuf>, retention: Duration, max_total_bytes: u64) -> Self {
        Self {
            root: root.into(),
            retention,
            max_total_bytes: max_total_bytes.max(1),
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
        }
    }

    /// 从环境变量读取网关注入的统一缓存配置；缺失时使用默认值和临时目录。
    pub fn from_env() -> Self {
        let root = env_non_empty(ENV_CACHE_DIR)
            .map(PathBuf::from)
            .or_else(|| {
                env_non_empty("CCB_ATTACHMENT_STAGING_DIR").map(|dir| {
                    Path::new(&dir)
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join("media-cache")
                })
            })
            .unwrap_or_else(|| std::env::temp_dir().join("ccb-media-cache"));
        let retention_secs = env_u64(ENV_RETENTION_SECS).unwrap_or(DEFAULT_RETENTION_SECS);
        let max_total_bytes = env_u64(ENV_MAX_BYTES).unwrap_or(DEFAULT_MAX_BYTES);
        let timeout_secs = env_u64(ENV_TIMEOUT_SECS).unwrap_or(DEFAULT_TIMEOUT_SECS);
        Self {
            root,
            retention: Duration::from_secs(retention_secs.max(1)),
            max_total_bytes: max_total_bytes.max(1),
            timeout: Duration::from_secs(timeout_secs.max(1)),
        }
    }
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_u64(name: &str) -> Option<u64> {
    let raw = env_non_empty(name)?;
    match raw.parse::<u64>() {
        Ok(value) if value > 0 => Some(value),
        _ => {
            eprintln!("ccb-media: ignoring invalid {name}={raw:?}");
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct MaterializedMedia {
    pub key: String,
    pub path: PathBuf,
    pub size: u64,
    pub cache_hit: bool,
    pub content_type: Option<String>,
}

#[derive(Debug)]
pub enum MediaError {
    InvalidUrl(String),
    Http(String),
    TooLarge { limit: u64 },
    Empty,
    Io(String),
}

impl std::fmt::Display for MediaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl(message) => write!(f, "invalid media url: {message}"),
            Self::Http(message) => write!(f, "download failed: {message}"),
            Self::TooLarge { limit } => write!(f, "media exceeds limit {limit} bytes"),
            Self::Empty => f.write_str("downloaded media is empty"),
            Self::Io(message) => write!(f, "media cache I/O error: {message}"),
        }
    }
}

impl std::error::Error for MediaError {}

pub struct MediaCache {
    config: MediaConfig,
    agent: ureq::Agent,
    last_cleanup_check: std::sync::Mutex<Option<Instant>>,
}

impl MediaCache {
    pub fn new(config: MediaConfig) -> Self {
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .timeout_global(Some(config.timeout))
                .http_status_as_error(false)
                .build(),
        );
        Self {
            config,
            agent,
            last_cleanup_check: std::sync::Mutex::new(None),
        }
    }

    pub fn from_env() -> Self {
        Self::new(MediaConfig::from_env())
    }

    pub fn config(&self) -> &MediaConfig {
        &self.config
    }

    pub fn retention(&self) -> Duration {
        self.config.retention
    }

    pub fn key_for_url(url: &str) -> String {
        hash_key(&format!("url:{url}"))
    }

    pub fn key_for_path(path: &str) -> String {
        hash_key(&format!("path:{path}"))
    }

    /// 把 URL 物化为本地缓存文件。同一 URL 的并发请求只下载一次。
    pub fn materialize(&self, url: &str, max_bytes: u64) -> Result<MaterializedMedia, MediaError> {
        let url = url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(MediaError::InvalidUrl(url.to_string()));
        }
        if max_bytes == 0 {
            return Err(MediaError::TooLarge { limit: 0 });
        }
        let effective_limit = max_bytes.min(self.config.max_total_bytes);
        let key = Self::key_for_url(url);
        let object_dir = self.config.root.join("objects").join(&key[..2]);
        let object_path = object_dir.join(&key);
        let meta_path = object_dir.join(format!("{key}.mime"));
        let lock_path = self.config.root.join("locks").join(format!("{key}.lock"));
        fs::create_dir_all(&object_dir).map_err(io_error)?;
        fs::create_dir_all(self.config.root.join("locks")).map_err(io_error)?;
        fs::create_dir_all(self.config.root.join("tmp")).map_err(io_error)?;

        if let Some(hit) = self.lookup_existing(&object_path, &meta_path, &key, max_bytes)? {
            self.maybe_cleanup();
            return Ok(hit);
        }

        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(io_error)?;
        lock_file.lock().map_err(io_error)?;
        let result = (|| -> Result<MaterializedMedia, MediaError> {
            if let Some(hit) = self.lookup_existing(&object_path, &meta_path, &key, max_bytes)? {
                return Ok(hit);
            }
            // 损坏/空文件不留在缓存中。
            if object_path.exists() {
                let _ = fs::remove_file(&object_path);
                let _ = fs::remove_file(&meta_path);
            }
            let temp_path = self
                .config
                .root
                .join("tmp")
                .join(format!("{key}.{}.part", unique_suffix()));
            let (size, content_type) = match self.download_to(url, &temp_path, effective_limit) {
                Ok(downloaded) => downloaded,
                Err(error) => {
                    let _ = fs::remove_file(&temp_path);
                    return Err(error);
                }
            };
            if let Err(error) = fs::rename(&temp_path, &object_path) {
                let _ = fs::remove_file(&temp_path);
                return Err(MediaError::Io(format!("rename cached media: {error}")));
            }
            set_private_permissions(&object_path);
            if let Some(mime) = content_type.as_deref() {
                let _ = fs::write(&meta_path, mime.as_bytes());
                set_private_permissions(&meta_path);
            }
            Ok(MaterializedMedia {
                key: key.clone(),
                path: object_path.clone(),
                size,
                cache_hit: false,
                content_type,
            })
        })();
        drop(lock_file);
        if result.is_ok() {
            self.maybe_cleanup();
        }
        result
    }

    fn lookup_existing(
        &self,
        object_path: &Path,
        meta_path: &Path,
        key: &str,
        max_bytes: u64,
    ) -> Result<Option<MaterializedMedia>, MediaError> {
        let metadata = match fs::metadata(object_path) {
            Ok(metadata) if metadata.is_file() && metadata.len() > 0 => metadata,
            _ => return Ok(None),
        };
        let size = metadata.len();
        if size > max_bytes.min(self.config.max_total_bytes) {
            return Err(MediaError::TooLarge {
                limit: max_bytes.min(self.config.max_total_bytes),
            });
        }
        touch_file(object_path);
        let content_type = fs::read_to_string(meta_path)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        Ok(Some(MaterializedMedia {
            key: key.to_string(),
            path: object_path.to_path_buf(),
            size,
            cache_hit: true,
            content_type,
        }))
    }

    fn download_to(
        &self,
        url: &str,
        destination: &Path,
        limit: u64,
    ) -> Result<(u64, Option<String>), MediaError> {
        let mut response = self
            .agent
            .get(url)
            .header("User-Agent", USER_AGENT)
            .call()
            .map_err(|error| MediaError::Http(error.to_string()))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(MediaError::Http(format!("HTTP {status}")));
        }
        if let Some(length) = response.body().content_length()
            && length > limit
        {
            return Err(MediaError::TooLarge { limit });
        }
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let mut reader = response
            .body_mut()
            .with_config()
            .limit(limit.saturating_add(1))
            .reader();
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(destination)
            .map_err(io_error)?;
        let mut buffer = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let read = reader.read(&mut buffer).map_err(io_error)?;
            if read == 0 {
                break;
            }
            total = total.saturating_add(read as u64);
            if total > limit {
                return Err(MediaError::TooLarge { limit });
            }
            file.write_all(&buffer[..read]).map_err(io_error)?;
        }
        file.flush().map_err(io_error)?;
        if total == 0 {
            return Err(MediaError::Empty);
        }
        drop(file);
        set_private_permissions(destination);
        Ok((total, content_type))
    }

    fn maybe_cleanup(&self) {
        if let Ok(mut last) = self.last_cleanup_check.lock() {
            if last.is_some_and(|instant| instant.elapsed() < CLEANUP_INTERVAL) {
                return;
            }
            *last = Some(Instant::now());
        }
        self.cleanup_internal(RECENT_QUOTA_GRACE);
    }

    /// 立即执行一次过期与容量清理；用于维护和测试。
    pub fn cleanup_now(&self) -> CleanupReport {
        self.cleanup_internal(Duration::ZERO)
    }

    fn cleanup_internal(&self, quota_grace: Duration) -> CleanupReport {
        let mut report = CleanupReport::default();
        let locks_dir = self.config.root.join("locks");
        if fs::create_dir_all(&locks_dir).is_err() {
            return report;
        }
        let cleanup_lock_path = locks_dir.join("cleanup.lock");
        let Ok(cleanup_lock) = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&cleanup_lock_path)
        else {
            return report;
        };
        if cleanup_lock.try_lock().is_err() {
            return report;
        }
        let now = SystemTime::now();
        let mut files: VecDeque<(SystemTime, u64, PathBuf)> = VecDeque::new();
        let objects = self.config.root.join("objects");
        let Ok(shards) = fs::read_dir(&objects) else {
            return report;
        };
        for shard in shards.flatten() {
            let Ok(entries) = fs::read_dir(shard.path()) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) == Some("mime") {
                    continue;
                }
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if !metadata.is_file() {
                    continue;
                }
                let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
                files.push_back((modified, metadata.len(), path));
            }
        }
        let tmp_dir = self.config.root.join("tmp");
        if let Ok(entries) = fs::read_dir(&tmp_dir) {
            for entry in entries.flatten() {
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if !metadata.is_file() {
                    continue;
                }
                let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
                let age = now.duration_since(modified).unwrap_or_default();
                if age > self.config.retention {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        files
            .make_contiguous()
            .sort_by_key(|(modified, _, _)| *modified);
        let mut kept: VecDeque<(SystemTime, u64, PathBuf)> = VecDeque::new();
        let mut total = 0u64;
        for (modified, size, path) in files {
            let age = now.duration_since(modified).unwrap_or_default();
            if age > self.config.retention {
                remove_cached_object(&path);
                report.removed_expired += 1;
                continue;
            }
            total = total.saturating_add(size);
            kept.push_back((modified, size, path));
        }
        while total > self.config.max_total_bytes {
            let Some((modified, size, _)) = kept.front() else {
                break;
            };
            let age = now.duration_since(*modified).unwrap_or_default();
            if age < quota_grace {
                break;
            }
            let size = *size;
            let (_, _, path) = kept.pop_front().expect("front exists");
            remove_cached_object(&path);
            total = total.saturating_sub(size);
            report.removed_quota += 1;
        }
        report.total_bytes = total;
        let _ = cleanup_lock.unlock();
        report
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub removed_expired: usize,
    pub removed_quota: usize,
    pub total_bytes: u64,
}

fn remove_cached_object(path: &Path) {
    let _ = fs::remove_file(path);
    let meta = path.with_extension("mime");
    let _ = fs::remove_file(meta);
}

fn hash_key(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unique_suffix() -> String {
    let pid = std::process::id();
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!("{pid}-{counter}-{nanos}")
}

fn set_private_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

fn touch_file(path: &Path) {
    if let Ok(file) = OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

fn io_error(error: io::Error) -> MediaError {
    MediaError::Io(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    fn temp_root(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "ccb-media-test-{label}-{}-{}",
            std::process::id(),
            unique_suffix()
        ))
    }

    fn serve(body: &'static [u8], downloads: Arc<AtomicUsize>, delay: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            for stream in listener.incoming().take(8) {
                let Ok(mut stream) = stream else { break };
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request);
                downloads.fetch_add(1, Ordering::SeqCst);
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        format!("http://{addr}/card.png?token=secret")
    }

    #[test]
    fn concurrent_requests_download_once_and_share_file() {
        let root = temp_root("coalesce");
        let downloads = Arc::new(AtomicUsize::new(0));
        let url = serve(
            b"\x89PNG\r\n\x1a\nshared-media",
            Arc::clone(&downloads),
            Duration::from_millis(150),
        );
        let config = MediaConfig::new(&root, Duration::from_secs(3600), 1024 * 1024);
        let a = Arc::new(MediaCache::new(config.clone()));
        let b = Arc::new(MediaCache::new(config));
        let (url_a, url_b) = (url.clone(), url.clone());
        let ta = {
            let cache = Arc::clone(&a);
            thread::spawn(move || cache.materialize(&url_a, 1024 * 1024).unwrap())
        };
        let tb = {
            let cache = Arc::clone(&b);
            thread::spawn(move || cache.materialize(&url_b, 1024 * 1024).unwrap())
        };
        let ma = ta.join().unwrap();
        let mb = tb.join().unwrap();
        assert_eq!(ma.path, mb.path);
        assert_eq!(downloads.load(Ordering::SeqCst), 1);
        assert_ne!(ma.cache_hit, mb.cache_hit);
        assert_eq!(
            fs::read(&ma.path).unwrap(),
            b"\x89PNG\r\n\x1a\nshared-media"
        );

        let third = MediaCache::new(MediaConfig::new(
            &root,
            Duration::from_secs(3600),
            1024 * 1024,
        ))
        .materialize(&url, 1024 * 1024)
        .unwrap();
        assert!(third.cache_hit);
        assert_eq!(third.path, ma.path);
        assert_eq!(downloads.load(Ordering::SeqCst), 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn enforces_limit_and_rejects_empty_downloads() {
        let root = temp_root("limits");
        let downloads = Arc::new(AtomicUsize::new(0));
        let url = serve(b"0123456789", Arc::clone(&downloads), Duration::ZERO);
        let cache = MediaCache::new(MediaConfig::new(&root, Duration::from_secs(3600), 1024));
        let error = cache.materialize(&url, 5).unwrap_err();
        assert!(matches!(error, MediaError::TooLarge { .. }));
        assert!(cache.materialize("file:///etc/passwd", 10).is_err());
        let ok = cache.materialize(&url, 10).unwrap();
        assert_eq!(ok.size, 10);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn cleanup_removes_expired_and_enforces_total_capacity() {
        let root = temp_root("cleanup");
        let downloads = Arc::new(AtomicUsize::new(0));
        let url_a = serve(b"aaaaaaaa", Arc::clone(&downloads), Duration::ZERO);
        let url_b = serve(b"bbbbbbbb", Arc::clone(&downloads), Duration::ZERO);
        let config = MediaConfig::new(&root, Duration::from_secs(3600), 10);
        let cache = MediaCache::new(config);
        let a = cache.materialize(&url_a, 10).unwrap();
        let b = cache.materialize(&url_b, 10).unwrap();
        assert_ne!(a.path, b.path);
        let old = SystemTime::now() - Duration::from_secs(7200);
        OpenOptions::new()
            .write(true)
            .open(&a.path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let report = cache.cleanup_now();
        assert_eq!(report.removed_expired, 1);
        assert_eq!(report.total_bytes, 8);
        assert!(a.path.exists() == false);
        assert!(b.path.exists());

        let old_for_quota = SystemTime::now() - Duration::from_secs(7200);
        OpenOptions::new()
            .write(true)
            .open(&b.path)
            .unwrap()
            .set_modified(old_for_quota)
            .unwrap();
        // 降低容量只会淘汰旧文件；这里通过新的配置验证总容量约束。
        let tight = MediaCache::new(MediaConfig::new(&root, Duration::from_secs(36000), 4));
        let report = tight.cleanup_now();
        assert_eq!(report.removed_quota, 1);
        assert!(report.total_bytes <= 4);
        assert!(!b.path.exists());
        let _ = fs::remove_dir_all(root);
    }
}
