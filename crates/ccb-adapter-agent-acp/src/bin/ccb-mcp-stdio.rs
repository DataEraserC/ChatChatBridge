//! 由 ACP agent 通过 `mcpServers` 拉起的 MCP stdio 服务：
//! 把 MCP 请求经本地 TCP 转发回桥进程的运行时工具面。

use ccb_adapter_agent_acp::{McpServer, RemoteMcpBackend};
use std::io::{self, BufReader, BufWriter};

fn main() {
    let backend = match RemoteMcpBackend::from_env() {
        Ok(backend) => backend,
        Err(message) => {
            eprintln!("ccb-mcp-stdio: {message}");
            std::process::exit(2);
        }
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    let reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());
    let mut server = McpServer::new(backend);
    if let Err(error) = server.serve_stdio(reader, &mut writer) {
        eprintln!("ccb-mcp-stdio: {error}");
        std::process::exit(1);
    }
}
