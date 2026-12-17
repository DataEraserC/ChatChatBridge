//! 通用 ACP Agent 适配器：按声明的 argv 拉起任意 stdio ACP agent，
//! 通过 MCP stdio 工具面把工具调用回桥进程。

pub mod acp;
pub mod adapter;
pub mod mcp;
pub mod remote;

pub use acp::{
    AcpConnection, AcpError, McpServerSpec, PROTOCOL_VERSION, PermissionPolicy,
    SessionConfigOption, SessionConfigOptionKind, SessionConfigValue, SessionInfo, SessionModes,
};
pub use adapter::{AcpAgentAdapter, AgentAdapterConfig, render_delivery};
pub use mcp::{McpBackend, McpServer};
pub use remote::RemoteMcpBackend;
