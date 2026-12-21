//! Cloudflare R2（S3 API）头像上传：SigV4 签名、对象路径与内存缓存。

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

const R2_REGION: &str = "auto";
const R2_SERVICE: &str = "s3";

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct R2Config {
    pub(crate) endpoint: String,
    pub(crate) bucket: String,
    pub(crate) public_base_url: String,
    pub(crate) access_key_id: String,
    pub(crate) secret_access_key: String,
}

impl std::fmt::Debug for R2Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("R2Config")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("public_base_url", &self.public_base_url)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .finish()
    }
}

impl R2Config {
    pub(crate) fn public_url(&self, hash: &str) -> String {
        format!(
            "{}/avatars/{hash}",
            self.public_base_url.trim_end_matches('/')
        )
    }
}

fn clean(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub(crate) fn resolve_r2(
    endpoint: Option<String>,
    bucket: Option<String>,
    public_base_url: Option<String>,
    access_key_id: Option<String>,
    secret_access_key: Option<String>,
) -> Result<Option<R2Config>, String> {
    let endpoint = clean(endpoint);
    let bucket = clean(bucket);
    let public_base_url = clean(public_base_url);
    let access_key_id = clean(access_key_id);
    let secret_access_key = clean(secret_access_key);
    if endpoint.is_none()
        && bucket.is_none()
        && public_base_url.is_none()
        && access_key_id.is_none()
        && secret_access_key.is_none()
    {
        return Ok(None);
    }
    let endpoint = endpoint.ok_or_else(|| "R2 requires endpoint".to_string())?;
    let bucket = bucket.ok_or_else(|| "R2 requires bucket".to_string())?;
    let public_base_url =
        public_base_url.ok_or_else(|| "R2 requires public_base_url".to_string())?;
    let access_key_id = access_key_id.ok_or_else(|| "R2 requires access_key_id".to_string())?;
    let secret_access_key =
        secret_access_key.ok_or_else(|| "R2 requires secret_access_key".to_string())?;
    for (field, value) in [
        ("endpoint", endpoint.as_str()),
        ("public_base_url", public_base_url.as_str()),
    ] {
        if !value.starts_with("https://") && !value.starts_with("http://") {
            return Err(format!("R2 {field} must be an http or https URL"));
        }
    }
    Ok(Some(R2Config {
        endpoint,
        bucket,
        public_base_url,
        access_key_id,
        secret_access_key,
    }))
}

pub(crate) fn settings_text(settings: &Value, key: &str) -> Option<String> {
    settings
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

#[derive(Default)]
pub(crate) struct AvatarUploader {
    cache: HashMap<String, String>,
}

impl AvatarUploader {
    pub(crate) fn clear(&mut self) {
        self.cache.clear();
    }

    pub(crate) fn cached(&self, hash: &str) -> Option<&str> {
        self.cache.get(hash).map(String::as_str)
    }

    pub(crate) fn publish(
        &mut self,
        agent: &ureq::Agent,
        config: &R2Config,
        hash: &str,
        media_type: &str,
        bytes: &[u8],
    ) -> Result<String, String> {
        if let Some(url) = self.cache.get(hash) {
            return Ok(url.clone());
        }
        let amz_date = amz_date_now();
        let (url, authorization, payload_hash) =
            signed_put_request(config, hash, bytes, &amz_date)?;
        let response = agent
            .put(&url)
            .header("Content-Type", media_type)
            .header("x-amz-content-sha256", &payload_hash)
            .header("x-amz-date", &amz_date)
            .header("Authorization", &authorization)
            .send(bytes)
            .map_err(|error| format!("R2 PUT avatars/{hash}: {error}"))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(format!("R2 PUT avatars/{hash} HTTP {status}"));
        }
        let public_url = config.public_url(hash);
        self.cache.insert(hash.to_string(), public_url.clone());
        Ok(public_url)
    }
}

fn signed_put_request(
    config: &R2Config,
    hash: &str,
    bytes: &[u8],
    amz_date: &str,
) -> Result<(String, String, String), String> {
    let (host, base_path) = split_endpoint(&config.endpoint)?;
    let path = if base_path.is_empty() {
        format!("/{}/avatars/{hash}", config.bucket)
    } else {
        format!("/{base_path}/{}/avatars/{hash}", config.bucket)
    };
    let url = format!(
        "{}/{}/avatars/{hash}",
        config.endpoint.trim_end_matches('/'),
        config.bucket
    );
    let payload_hash = hex(&Sha256::digest(bytes));
    let date = &amz_date[..8];
    let canonical_headers =
        format!("host:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n");
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let canonical_request =
        format!("PUT\n{path}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
    let scope = format!("{date}/{R2_REGION}/{R2_SERVICE}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex(&Sha256::digest(canonical_request.as_bytes()))
    );
    let date_key = hmac_sha256(
        format!("AWS4{}", config.secret_access_key).as_bytes(),
        date.as_bytes(),
    );
    let region_key = hmac_sha256(&date_key, R2_REGION.as_bytes());
    let service_key = hmac_sha256(&region_key, R2_SERVICE.as_bytes());
    let signing_key = hmac_sha256(&service_key, b"aws4_request");
    let signature = hex(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        config.access_key_id
    );
    Ok((url, authorization, payload_hash))
}

fn split_endpoint(endpoint: &str) -> Result<(&str, &str), String> {
    let rest = endpoint
        .strip_prefix("https://")
        .or_else(|| endpoint.strip_prefix("http://"))
        .ok_or_else(|| "R2 endpoint must start with http:// or https://".to_string())?;
    if rest.contains('?') || rest.contains('#') {
        return Err("R2 endpoint must not contain a query or fragment".into());
    }
    let (host, base_path) = match rest.split_once('/') {
        Some((host, path)) => (host, path.trim_end_matches('/')),
        None => (rest, ""),
    };
    if host.is_empty() {
        return Err("R2 endpoint requires a host".into());
    }
    Ok((host, base_path))
}

fn amz_date_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    format_amz_date(secs)
}

fn format_amz_date(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    for byte in block.iter().map(|byte| byte ^ 0x36) {
        inner.update([byte]);
    }
    inner.update(data);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    for byte in block.iter().map(|byte| byte ^ 0x5c) {
        outer.update([byte]);
    }
    outer.update(inner_hash);
    outer.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> R2Config {
        R2Config {
            endpoint: "https://account.r2.cloudflarestorage.com".into(),
            bucket: "avatars".into(),
            public_base_url: "https://cdn.example.test/".into(),
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "SECRETEXAMPLE".into(),
        }
    }

    #[test]
    fn signs_put_request_with_sigv4() {
        let (url, authorization, payload_hash) =
            signed_put_request(&config(), "abc123", b"hello", "20261221T010203Z").unwrap();
        assert_eq!(
            url,
            "https://account.r2.cloudflarestorage.com/avatars/avatars/abc123"
        );
        assert_eq!(
            payload_hash,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(
            authorization,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20261221/auto/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=63b44d2346a1a1998abd322f78242ad8cbf8a0b8e141c08abc5d43dedf88ec0f"
        );
    }

    #[test]
    fn signs_endpoint_with_base_path() {
        let mut config = config();
        config.endpoint = "https://account.r2.cloudflarestorage.com/prefix/".into();
        let (url, authorization, _) =
            signed_put_request(&config, "abc123", b"hello", "20261221T010203Z").unwrap();
        assert_eq!(
            url,
            "https://account.r2.cloudflarestorage.com/prefix/avatars/avatars/abc123"
        );
        assert!(authorization.ends_with(
            "Signature=c364f5371156ca2969bf233ad65a64b8c55ad24aa2d25927fce36f1d7364c94c"
        ));
        assert_eq!(
            split_endpoint(&config.endpoint).unwrap(),
            ("account.r2.cloudflarestorage.com", "prefix")
        );
    }

    #[test]
    fn formats_amz_dates() {
        assert_eq!(format_amz_date(0), "19700101T000000Z");
        assert_eq!(format_amz_date(784_111_777), "19941106T084937Z");
    }

    #[test]
    fn resolves_partial_r2_settings_to_error_or_none() {
        assert!(resolve_r2(None, None, None, None, None).unwrap().is_none());
        assert!(resolve_r2(Some("https://x".into()), None, None, None, None).is_err());
        let config = resolve_r2(
            Some(" https://x ".into()),
            Some(" bucket ".into()),
            Some("https://cdn ".into()),
            Some(" key ".into()),
            Some(" secret ".into()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(config.public_url("h"), "https://cdn/avatars/h");
    }
}
