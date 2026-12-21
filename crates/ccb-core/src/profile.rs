//! 展示资料规范化与头像解码。

use base64::Engine;
use ccb_proto::profile::{AvatarBlob, AvatarData};
use sha2::{Digest, Sha256};

/// 单张头像最大字节数，防止异常适配器把大文件塞进快照库。
pub const MAX_AVATAR_BYTES: usize = 4 * 1024 * 1024;

/// 公网头像 URL 最大长度。
pub const MAX_AVATAR_URL_BYTES: usize = 8192;

/// 去除首尾空白；空字符串视为缺失。
pub fn normalize_name(name: Option<String>) -> Option<String> {
    name.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 去除 URL 首尾空白并校验为非空 http/https 地址，返回规范化字符串。
pub fn normalize_public_url(url: &str) -> Result<String, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("avatar public_url must not be empty".into());
    }
    if url.len() > MAX_AVATAR_URL_BYTES {
        return Err(format!(
            "avatar public_url exceeds {MAX_AVATAR_URL_BYTES} bytes"
        ));
    }
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err("avatar public_url must be an http or https URL".into());
    }
    if url.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err("avatar public_url must not contain whitespace or control characters".into());
    }
    Ok(url.to_string())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 校验并解码适配器上报的头像，按内容计算 SHA-256 引用。
pub fn decode_avatar(data: &AvatarData) -> Result<AvatarBlob, String> {
    let media_type = data.media_type.trim();
    if media_type.is_empty() {
        return Err("avatar media_type must not be empty".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.data_base64.trim())
        .map_err(|error| format!("invalid avatar base64: {error}"))?;
    if bytes.is_empty() {
        return Err("avatar data must not be empty".into());
    }
    if bytes.len() > MAX_AVATAR_BYTES {
        return Err(format!("avatar data exceeds {MAX_AVATAR_BYTES} bytes"));
    }
    Ok(AvatarBlob {
        hash: sha256_hex(&bytes),
        media_type: media_type.to_string(),
        data: bytes,
    })
}
