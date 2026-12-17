//! CCB 底座（P1）：房间合并、规范消息、按房间渲染与投递。
//!
//! 底座不依赖权限插件和真实平台；命令拦截器在 P2 挂上来。

pub mod bridge;
pub mod broadcast;
pub mod error;
pub mod memory;
pub mod render;
pub mod repository;
