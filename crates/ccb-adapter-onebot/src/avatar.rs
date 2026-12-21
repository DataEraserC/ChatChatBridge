//! QQ 头像获取与缓存：按 QQ 号从 qlogo CDN 拉取，无平台版本标识时按 TTL
//! 刷新并用 ETag/Last-Modified 做条件请求；失败保留旧值或降级为无头像。

use crate::ws::base64_encode;
use ccb_proto::profile::{AvatarData, AvatarInput, AvatarSet};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const MAX_AVATAR_BYTES: u64 = 4 * 1024 * 1024;
const ALLOWED_SIZES: [u32; 4] = [40, 100, 140, 640];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AvatarMode {
    #[default]
    Blob,
    PublicUrl,
    Both,
}

impl AvatarMode {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "blob" | "snapshot" => Ok(Self::Blob),
            "public-url" | "public_url" | "url" => Ok(Self::PublicUrl),
            "both" => Ok(Self::Both),
            other => Err(format!(
                "invalid avatar mode {other:?}; expected blob, public-url or both"
            )),
        }
    }

    fn includes_blob(self) -> bool {
        matches!(self, Self::Blob | Self::Both)
    }

    fn includes_public_url(self) -> bool {
        matches!(self, Self::PublicUrl | Self::Both)
    }
}

#[derive(Debug, Clone)]
pub struct AvatarConfig {
    pub enabled: bool,
    pub size: u32,
    pub ttl: Duration,
    pub timeout: Duration,
    pub mode: AvatarMode,
}

impl Default for AvatarConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            size: 640,
            ttl: Duration::from_secs(3600),
            timeout: Duration::from_secs(3),
            mode: AvatarMode::Blob,
        }
    }
}

impl AvatarConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !ALLOWED_SIZES.contains(&self.size) {
            return Err(format!(
                "avatar size {} is not one of 40/100/140/640",
                self.size
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AvatarTarget {
    Group(String),
    User(String),
}

impl AvatarTarget {
    pub fn url(&self, size: u32) -> String {
        match self {
            AvatarTarget::Group(group_id) => {
                format!("https://p.qlogo.cn/gh/{group_id}/{group_id}/{size}")
            }
            AvatarTarget::User(user_id) => {
                format!("https://q1.qlogo.cn/g?b=qq&nk={user_id}&s={size}")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchResult {
    NotModified,
    Updated {
        bytes: Vec<u8>,
        media_type: String,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    Failed,
}

pub trait AvatarFetcher {
    fn fetch(&mut self, url: &str, etag: Option<&str>, last_modified: Option<&str>) -> FetchResult;
}

pub struct HttpAvatarFetcher {
    agent: ureq::Agent,
}

impl HttpAvatarFetcher {
    pub fn new(timeout: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .build();
        Self {
            agent: ureq::Agent::new_with_config(config),
        }
    }
}

impl AvatarFetcher for HttpAvatarFetcher {
    fn fetch(&mut self, url: &str, etag: Option<&str>, last_modified: Option<&str>) -> FetchResult {
        let mut request = self.agent.get(url);
        if let Some(etag) = etag {
            request = request.header("If-None-Match", etag);
        }
        if let Some(last_modified) = last_modified {
            request = request.header("If-Modified-Since", last_modified);
        }
        let Ok(mut response) = request.call() else {
            return FetchResult::Failed;
        };
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let etag = header("etag");
        let last_modified = header("last-modified");
        if status == 304 {
            return FetchResult::NotModified;
        }
        if !(200..300).contains(&status) {
            return FetchResult::Failed;
        }
        let media_type = header("content-type")
            .and_then(|value| value.split(';').next().map(str::trim).map(str::to_string))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "image/jpeg".to_string());
        let Ok(bytes) = response
            .body_mut()
            .with_config()
            .limit(MAX_AVATAR_BYTES)
            .read_to_vec()
        else {
            return FetchResult::Failed;
        };
        if bytes.is_empty() {
            return FetchResult::Failed;
        }
        FetchResult::Updated {
            bytes,
            media_type,
            etag,
            last_modified,
        }
    }
}

#[derive(Debug, Clone)]
struct CachedAvatar {
    avatar: Option<AvatarData>,
    etag: Option<String>,
    last_modified: Option<String>,
    fetched_at: Instant,
}

pub struct AvatarCache {
    config: AvatarConfig,
    fetcher: Box<dyn AvatarFetcher>,
    entries: HashMap<AvatarTarget, CachedAvatar>,
}

impl AvatarCache {
    pub fn new(config: AvatarConfig) -> Self {
        let fetcher = Box::new(HttpAvatarFetcher::new(config.timeout));
        Self::with_fetcher(config, fetcher)
    }

    pub fn with_fetcher(config: AvatarConfig, fetcher: Box<dyn AvatarFetcher>) -> Self {
        Self {
            config,
            fetcher,
            entries: HashMap::new(),
        }
    }

    pub fn get(&mut self, target: &AvatarTarget) -> Option<AvatarSet<AvatarInput>> {
        if !self.config.enabled {
            return None;
        }
        let mut representations = Vec::new();
        if self.config.mode.includes_blob()
            && let Some(blob) = self.get_blob(target)
        {
            representations.push(AvatarInput::blob(blob));
        }
        if self.config.mode.includes_public_url() {
            representations.push(AvatarInput::public_url(target.url(self.config.size)));
        }
        if representations.is_empty() {
            None
        } else {
            Some(AvatarSet::new(representations))
        }
    }

    fn get_blob(&mut self, target: &AvatarTarget) -> Option<AvatarData> {
        if !self.config.enabled {
            return None;
        }
        let now = Instant::now();
        if let Some(entry) = self.entries.get(target)
            && now.duration_since(entry.fetched_at) < self.config.ttl
        {
            return entry.avatar.clone();
        }
        let previous = self.entries.get(target).cloned();
        let previous_etag = previous.as_ref().and_then(|entry| entry.etag.clone());
        let previous_last_modified = previous
            .as_ref()
            .and_then(|entry| entry.last_modified.clone());
        let url = target.url(self.config.size);
        let result = self.fetcher.fetch(
            &url,
            previous_etag.as_deref(),
            previous_last_modified.as_deref(),
        );
        match result {
            FetchResult::NotModified => {
                if let Some(entry) = self.entries.get_mut(target) {
                    entry.fetched_at = now;
                    return entry.avatar.clone();
                }
                self.entries.insert(
                    target.clone(),
                    CachedAvatar {
                        avatar: None,
                        etag: previous_etag,
                        last_modified: previous_last_modified,
                        fetched_at: now,
                    },
                );
                None
            }
            FetchResult::Updated {
                bytes,
                media_type,
                etag,
                last_modified,
            } => {
                let avatar = AvatarData {
                    media_type,
                    data_base64: base64_encode(&bytes),
                };
                self.entries.insert(
                    target.clone(),
                    CachedAvatar {
                        avatar: Some(avatar.clone()),
                        etag,
                        last_modified,
                        fetched_at: now,
                    },
                );
                Some(avatar)
            }
            FetchResult::Failed => {
                if let Some(entry) = self.entries.get_mut(target) {
                    entry.fetched_at = now;
                    return entry.avatar.clone();
                }
                self.entries.insert(
                    target.clone(),
                    CachedAvatar {
                        avatar: None,
                        etag: None,
                        last_modified: None,
                        fetched_at: now,
                    },
                );
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct FakeFetcher {
        results: Rc<RefCell<Vec<FetchResult>>>,
        calls: Rc<RefCell<Vec<(String, Option<String>, Option<String>)>>>,
    }

    impl AvatarFetcher for FakeFetcher {
        fn fetch(
            &mut self,
            url: &str,
            etag: Option<&str>,
            last_modified: Option<&str>,
        ) -> FetchResult {
            self.calls.borrow_mut().push((
                url.to_string(),
                etag.map(str::to_string),
                last_modified.map(str::to_string),
            ));
            let mut results = self.results.borrow_mut();
            if results.is_empty() {
                FetchResult::Failed
            } else {
                results.remove(0)
            }
        }
    }

    #[test]
    fn urls_use_qlogo_cdn_paths() {
        assert_eq!(
            AvatarTarget::Group("123".into()).url(640),
            "https://p.qlogo.cn/gh/123/123/640"
        );
        assert_eq!(
            AvatarTarget::User("456".into()).url(100),
            "https://q1.qlogo.cn/g?b=qq&nk=456&s=100"
        );
        assert!(
            AvatarConfig {
                size: 50,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        for size in [40, 100, 140, 640] {
            AvatarConfig {
                size,
                ..Default::default()
            }
            .validate()
            .unwrap();
        }
    }

    #[test]
    fn cache_refreshes_conditionally_and_keeps_old_value_on_failure() {
        let results = Rc::new(RefCell::new(vec![
            FetchResult::Updated {
                bytes: b"first".to_vec(),
                media_type: "image/png".into(),
                etag: Some("\"v1\"".into()),
                last_modified: Some("Wed, 21 Oct 2015 07:28:00 GMT".into()),
            },
            FetchResult::NotModified,
            FetchResult::Failed,
        ]));
        let calls = Rc::new(RefCell::new(Vec::new()));
        let fetcher = FakeFetcher {
            results: results.clone(),
            calls: calls.clone(),
        };
        let config = AvatarConfig {
            enabled: true,
            size: 100,
            ttl: Duration::from_secs(0),
            timeout: Duration::from_secs(1),
            mode: AvatarMode::Blob,
        };
        let mut cache = AvatarCache::with_fetcher(config, Box::new(fetcher));
        let target = AvatarTarget::User("42".into());

        let first = cache.get(&target).unwrap();
        let AvatarInput::Blob {
            media_type,
            data_base64,
        } = &first.representations[0]
        else {
            panic!("expected blob representation");
        };
        assert_eq!(media_type, "image/png");
        assert_eq!(data_base64, &base64_encode(b"first"));
        assert_eq!(
            calls.borrow()[0].0,
            "https://q1.qlogo.cn/g?b=qq&nk=42&s=100"
        );
        assert_eq!(calls.borrow()[0].1, None);
        assert_eq!(calls.borrow()[0].2, None);

        let second = cache.get(&target).unwrap();
        assert_eq!(second, first);
        assert_eq!(calls.borrow()[1].1.as_deref(), Some("\"v1\""));
        assert_eq!(
            calls.borrow()[1].2.as_deref(),
            Some("Wed, 21 Oct 2015 07:28:00 GMT")
        );

        let third = cache.get(&target).unwrap();
        assert_eq!(third, first, "failure must keep previous avatar");
        assert_eq!(calls.borrow()[2].1.as_deref(), Some("\"v1\""));
        assert_eq!(
            calls.borrow()[2].2.as_deref(),
            Some("Wed, 21 Oct 2015 07:28:00 GMT")
        );
    }

    #[test]
    fn cache_respects_ttl_and_degrades_to_none_when_first_fetch_fails() {
        let results = Rc::new(RefCell::new(vec![
            FetchResult::Failed,
            FetchResult::Updated {
                bytes: b"second".to_vec(),
                media_type: "image/jpeg".into(),
                etag: None,
                last_modified: None,
            },
        ]));
        let calls = Rc::new(RefCell::new(Vec::new()));
        let fetcher = FakeFetcher {
            results,
            calls: calls.clone(),
        };
        let config = AvatarConfig {
            enabled: true,
            size: 640,
            ttl: Duration::from_secs(0),
            timeout: Duration::from_secs(1),
            mode: AvatarMode::Blob,
        };
        let mut cache = AvatarCache::with_fetcher(config, Box::new(fetcher));
        let target = AvatarTarget::Group("123".into());
        assert!(
            cache.get(&target).is_none(),
            "first failure has no old value"
        );
        let fetched = cache.get(&target).expect("retry succeeds");
        match &fetched.representations[0] {
            AvatarInput::Blob { data_base64, .. } => {
                assert_eq!(data_base64, &base64_encode(b"second"))
            }
            other => panic!("expected blob representation, got {other:?}"),
        }
        assert_eq!(calls.borrow().len(), 2);
    }

    #[test]
    fn public_url_mode_skips_fetch_and_both_reports_both_tags() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let fetcher = FakeFetcher {
            results: Rc::new(RefCell::new(vec![FetchResult::Updated {
                bytes: b"bytes".to_vec(),
                media_type: "image/png".into(),
                etag: None,
                last_modified: None,
            }])),
            calls: calls.clone(),
        };
        let config = AvatarConfig {
            mode: AvatarMode::PublicUrl,
            ..Default::default()
        };
        let mut cache = AvatarCache::with_fetcher(config, Box::new(fetcher));
        let report = cache
            .get(&AvatarTarget::User("42".into()))
            .expect("public url report");
        assert_eq!(
            report,
            AvatarSet::new(vec![AvatarInput::PublicUrl {
                url: "https://q1.qlogo.cn/g?b=qq&nk=42&s=640".into(),
            }])
        );
        assert!(calls.borrow().is_empty());

        let calls = Rc::new(RefCell::new(Vec::new()));
        let fetcher = FakeFetcher {
            results: Rc::new(RefCell::new(vec![FetchResult::Updated {
                bytes: b"bytes".to_vec(),
                media_type: "image/png".into(),
                etag: None,
                last_modified: None,
            }])),
            calls: calls.clone(),
        };
        let config = AvatarConfig {
            mode: AvatarMode::Both,
            ..Default::default()
        };
        let mut cache = AvatarCache::with_fetcher(config, Box::new(fetcher));
        let report = cache
            .get(&AvatarTarget::Group("123".into()))
            .expect("both report");
        assert_eq!(
            report,
            AvatarSet::new(vec![
                AvatarInput::Blob {
                    media_type: "image/png".into(),
                    data_base64: base64_encode(b"bytes"),
                },
                AvatarInput::PublicUrl {
                    url: "https://p.qlogo.cn/gh/123/123/640".into(),
                },
            ])
        );
        assert_eq!(calls.borrow().len(), 1);
    }

    #[test]
    fn disabled_cache_does_not_fetch() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let fetcher = FakeFetcher {
            results: Rc::new(RefCell::new(vec![FetchResult::Updated {
                bytes: b"unused".to_vec(),
                media_type: "image/png".into(),
                etag: None,
                last_modified: None,
            }])),
            calls: calls.clone(),
        };
        let config = AvatarConfig {
            enabled: false,
            ..Default::default()
        };
        let mut cache = AvatarCache::with_fetcher(config, Box::new(fetcher));
        assert!(cache.get(&AvatarTarget::User("42".into())).is_none());
        assert!(calls.borrow().is_empty());
    }
}
