//! 展示资料规范化与头像解码。

use base64::Engine;
use ccb_proto::profile::AvatarBlob;
use ccb_proto::profile::AvatarData;
use sha2::{Digest, Sha256};

/// 单张头像最大字节数，防止异常适配器把大文件塞进快照库。
pub const MAX_AVATAR_BYTES: usize = 4 * 1024 * 1024;

/// 去除首尾空白；空字符串视为缺失。
pub fn normalize_name(name: Option<String>) -> Option<String> {
    name.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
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
    let digest = Sha256::digest(&bytes);
    let hash: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(AvatarBlob {
        hash,
        media_type: media_type.to_string(),
        data: bytes,
    })
}
