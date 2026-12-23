//! CCB 契约类型（P0）。
//!
//! 所有 JSON 使用 snake_case 字段名；枚举使用 snake_case 取值，
//! 例外：`ToolClass` 用 `"A"`..`"F"`。
//! 契约不变量由 `tests/contract.rs` 看守：
//! - core 只有一种 `Room`，没有 `kind` 分支；
//! - `Action.target_kind` 只允许 `merged_room` / `room`；
//! - `Message` 是 canonical，投递只带规范内容与逻辑来源，展示归适配器；
//! - 去重键是 `(message_id, target_room_id)`；
//! - 权限身份只有 `SenderRef(room_id, sender_id)`，verdict 只有 `allow | deny`。

pub mod action;
pub mod adapter_wire;
pub mod card;
pub mod content;
pub mod dispatch;
pub mod error;
pub mod ids;
pub mod message;
pub mod permission;
pub mod plugin;
pub mod plugin_wire;
pub mod port;
pub mod profile;
pub mod room;
pub mod tool;
