use serde::{Deserialize, Serialize};
use std::fmt;

macro_rules! define_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn into_inner(self) -> String {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }
    };
}

define_id!(
    /// Room 标识；平台房间和 Agent 房间同形，差异只在 `adapter_id`。
    RoomId
);
define_id!(
    /// MergedRoom 标识。
    MergedRoomId
);
define_id!(
    /// canonical Message 标识。
    MessageId
);
define_id!(
    /// Room 展示资料快照标识。
    RoomSnapshotId
);
define_id!(
    /// Sender 展示资料快照标识。
    SenderSnapshotId
);
define_id!(
    /// Action 标识。
    ActionId
);
define_id!(
    /// PermissionRequest 标识。
    RequestId
);
define_id!(
    /// Approval 标识。
    ApprovalId
);
define_id!(
    /// 审计条目标识。
    AuditEntryId
);
define_id!(
    /// 一次 `ccb:dispatch` 批次标识。
    DispatchId
);
define_id!(
    /// 适配器实例/类型标识。
    AdapterId
);
define_id!(
    /// 房间内 sender 标识；和 `room_id` 组成 `SenderRef`。
    SenderId
);
define_id!(
    /// 插件标识。
    PluginId
);
define_id!(
    /// 审批票据标识；一次性票据的载体。
    TicketId
);
