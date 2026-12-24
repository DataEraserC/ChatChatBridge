//! 通用 ACP Agent 适配器：按声明的 argv 拉起任意 stdio ACP agent，
//! 通过 MCP stdio 工具面把工具调用回桥进程。

pub mod acp;
pub mod adapter;
pub mod mcp;
mod media;
pub mod process;
pub mod remote;
pub mod session;
pub mod sqlite_session;

pub use acp::{
    AcpConnection, AcpError, InitializeInfo, McpServerSpec, PROTOCOL_VERSION, PermissionPolicy,
    SessionConfigOption, SessionConfigOptionKind, SessionConfigValue, SessionInfo, SessionModes,
};
pub use adapter::{
    AcpAgentAdapter, AcpControlHandle, AgentAdapterConfig, ControlRequest, DeliveryUpdateSink,
    SessionConfigOptionView, SessionModesView, SessionStateView, WakeCondition,
    render_agent_prompt, render_agent_prompt_batch_with_last_wake,
    render_agent_prompt_with_last_wake, render_delivery, render_delivery_request,
};
pub use mcp::{McpBackend, McpServer};
pub use remote::RemoteMcpBackend;
pub use session::{
    AgentSessionRecord, AgentSessionStatus, AgentSessionStore, MemoryAgentSessionStore,
    SharedAgentSessionStore,
};
pub use sqlite_session::SqliteAgentSessionStore;
