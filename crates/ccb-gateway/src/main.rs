//! 网关进程入口：`ccb-gateway --config <gateway.toml> --bootstrap <bootstrap.toml>`。

use ccb_extension::bootstrap::BootstrapConfig;
use ccb_gateway::{Gateway, GatewayConfig};
use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ccb-gateway: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut config_path: Option<String> = None;
    let mut bootstrap_path: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                config_path = Some(
                    args.next()
                        .ok_or_else(|| "--config requires a path".to_string())?,
                );
            }
            "--bootstrap" => {
                bootstrap_path = Some(
                    args.next()
                        .ok_or_else(|| "--bootstrap requires a path".to_string())?,
                );
            }
            "-h" | "--help" => {
                println!("usage: ccb-gateway --config <gateway.toml> --bootstrap <bootstrap.toml>");
                return Ok(());
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let config_path = config_path.ok_or_else(|| "missing --config <gateway.toml>".to_string())?;
    let bootstrap_path =
        bootstrap_path.ok_or_else(|| "missing --bootstrap <bootstrap.toml>".to_string())?;
    let config_text = std::fs::read_to_string(&config_path)
        .map_err(|e| format!("read config {config_path}: {e}"))?;
    let bootstrap_text = std::fs::read_to_string(&bootstrap_path)
        .map_err(|e| format!("read bootstrap {bootstrap_path}: {e}"))?;
    let config = GatewayConfig::from_toml_str(&config_text)?;
    let bootstrap = BootstrapConfig::from_toml_str(&bootstrap_text)
        .map_err(|e| format!("invalid bootstrap: {e}"))?;
    let mut gateway = Gateway::new(config, &bootstrap)?;
    eprintln!(
        "ccb-gateway: started; mcp endpoint {}",
        gateway.mcp_endpoint()
    );
    gateway.run()
}
