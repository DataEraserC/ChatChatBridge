//! 展示资料与快照：房间名/头像、发送者昵称/群名片/头像。
//!
//! 适配器上报带标签的头像表示（`blob` 字节或 `public_url` 公网 URL）；
//! core 按内容哈希分别去重到 `avatar_blobs` / `avatar_urls`，快照只保存
//! `AvatarRef`。投递时展开为 `AvatarRepresentation`，目标适配器按自身偏好选择。
//! 名称与头像都通过不可变快照关联到消息，投递时使用消息对应的历史快照，
//! 而不是按时间反查。

use crate::ids::{RoomId, RoomSnapshotId, SenderId, SenderSnapshotId};
use serde::{Deserialize, Deserializer, Serialize};

/// 适配器上报或 `FetchAvatar` 返回的头像原始字节（base64 编码）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AvatarData {
    pub media_type: String,
    pub data_base64: String,
}

/// 适配器上报的单个头像表示，带类型标签。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AvatarInput {
    Blob {
        media_type: String,
        data_base64: String,
    },
    PublicUrl {
        url: String,
    },
}

impl AvatarInput {
    pub fn blob(data: AvatarData) -> Self {
        Self::Blob {
            media_type: data.media_type,
            data_base64: data.data_base64,
        }
    }

    pub fn public_url(url: impl Into<String>) -> Self {
        Self::PublicUrl { url: url.into() }
    }
}

/// 同一头像的表示集合；空集合等价于没有头像。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct AvatarSet<T> {
    pub representations: Vec<T>,
}

impl<T> Default for AvatarSet<T> {
    fn default() -> Self {
        Self {
            representations: Vec::new(),
        }
    }
}

impl<T> AvatarSet<T> {
    pub fn new(representations: Vec<T>) -> Self {
        Self { representations }
    }

    pub fn is_empty(&self) -> bool {
        self.representations.is_empty()
    }

    pub fn into_vec(self) -> Vec<T> {
        self.representations
    }
}

impl<T> From<Vec<T>> for AvatarSet<T> {
    fn from(representations: Vec<T>) -> Self {
        Self { representations }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for AvatarSet<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum OneOrMany<T> {
            Many(Vec<T>),
            One(T),
        }

        Ok(match OneOrMany::<T>::deserialize(deserializer)? {
            OneOrMany::Many(representations) => Self { representations },
            OneOrMany::One(representation) => Self {
                representations: vec![representation],
            },
        })
    }
}

/// 快照与房间资料中的头像引用；URL 只保存内容哈希，不重复存 URL 字面量。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AvatarRef {
    Blob { hash: String, media_type: String },
    PublicUrl { hash: String },
}

impl<'de> Deserialize<'de> for AvatarRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
        enum Tagged {
            Blob { hash: String, media_type: String },
            PublicUrl { hash: String },
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct LegacyBlob {
            hash: String,
            media_type: String,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Compat {
            Tagged(Tagged),
            Legacy(LegacyBlob),
        }

        Ok(match Compat::deserialize(deserializer)? {
            Compat::Tagged(Tagged::Blob { hash, media_type })
            | Compat::Legacy(LegacyBlob { hash, media_type }) => Self::Blob { hash, media_type },
            Compat::Tagged(Tagged::PublicUrl { hash }) => Self::PublicUrl { hash },
        })
    }
}

/// 投递请求中的头像表示；`public_url` 已从 URL 表展开为完整 URL。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AvatarRepresentation {
    Blob { hash: String, media_type: String },
    PublicUrl { url: String },
}

/// core 持久化的头像二进制；按 `hash` 去重。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AvatarBlob {
    pub hash: String,
    pub media_type: String,
    pub data: Vec<u8>,
}

/// core 持久化的公网头像 URL；按 URL 的 SHA-256 去重。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AvatarUrl {
    pub hash: String,
    pub url: String,
}

/// 适配器上报的发送者展示资料。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SenderProfile {
    #[serde(default)]
    pub nickname: Option<String>,
    #[serde(default)]
    pub card: Option<String>,
    #[serde(default)]
    pub avatar: Option<AvatarSet<AvatarInput>>,
}

impl SenderProfile {
    /// 群聊优先群名片，空则全局昵称；都没有返回 `None`。
    pub fn display_name(&self) -> Option<&str> {
        non_empty(self.card.as_deref()).or_else(|| non_empty(self.nickname.as_deref()))
    }
}

/// 适配器在注册或 `update_room` 中上报的完整房间展示资料。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomProfile {
    pub room_id: RoomId,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub avatar: Option<AvatarSet<AvatarInput>>,
}

/// 房间展示资料快照；`name` 为空时展示层回退房间 ID。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomSnapshot {
    pub id: RoomSnapshotId,
    pub room_id: RoomId,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub avatar: Option<AvatarSet<AvatarRef>>,
}

/// 发送者展示资料快照；`card`/`nickname` 为空时展示层回退 sender ID。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SenderSnapshot {
    pub id: SenderSnapshotId,
    pub room_id: RoomId,
    pub sender_id: SenderId,
    #[serde(default)]
    pub nickname: Option<String>,
    #[serde(default)]
    pub card: Option<String>,
    #[serde(default)]
    pub avatar: Option<AvatarSet<AvatarRef>>,
}

impl SenderSnapshot {
    pub fn display_name(&self) -> Option<&str> {
        non_empty(self.card.as_deref()).or_else(|| non_empty(self.nickname.as_deref()))
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}
