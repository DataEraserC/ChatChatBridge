use ccb_adapter_agent_acp::process::{ProcessConfig, run};
use std::process::ExitCode;

fn main() -> ExitCode {
    match parse_config_path()
        .and_then(ProcessConfig::load)
        .and_then(run)
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ccb-adapter-agent-acp: {error}");
            ExitCode::FAILURE
        }
    }
}

fn parse_config_path() -> Result<String, String> {
    let mut args = std::env::args().skip(1);
    let mut path: Option<String> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                path = Some(
                    args.next()
                        .ok_or_else(|| "--config requires a path".to_string())?,
                );
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    path.ok_or_else(|| "missing --config <path>".to_string())
}
