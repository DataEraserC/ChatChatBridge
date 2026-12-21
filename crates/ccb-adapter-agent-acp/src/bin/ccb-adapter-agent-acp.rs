use ccb_adapter_agent_acp::process::{ConfigSource, run_control_client, run_with_source};
use std::process::ExitCode;

fn main() -> ExitCode {
    match parse_mode() {
        Ok(Mode::Run(source)) => match run_with_source(source) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("ccb-adapter-agent-acp: {error}");
                ExitCode::FAILURE
            }
        },
        Ok(Mode::Control { socket, request }) => match run_control_client(&socket, &request) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("ccb-adapter-agent-acp: {error}");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("ccb-adapter-agent-acp: {error}");
            ExitCode::FAILURE
        }
    }
}

enum Mode {
    Run(ConfigSource),
    Control { socket: String, request: String },
}

fn parse_mode() -> Result<Mode, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.is_empty() && args[0] == "--control" {
        if args.len() != 3 {
            return Err("--control requires <socket> and one request JSON argument".into());
        }
        return Ok(Mode::Control {
            socket: args[1].clone(),
            request: args[2].clone(),
        });
    }
    let mut iter = args.into_iter();
    let mut path: Option<String> = None;
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--config" => {
                path = Some(
                    iter.next()
                        .ok_or_else(|| "--config requires a path".to_string())?,
                );
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let db_path = std::env::var("CCB_ADAPTER_CONFIG_DB")
        .ok()
        .filter(|value| !value.trim().is_empty());
    if let Some(db_path) = db_path {
        let adapter_id = std::env::var("CCB_ADAPTER_ID")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "CCB_ADAPTER_ID is required with CCB_ADAPTER_CONFIG_DB".to_string())?;
        return Ok(Mode::Run(ConfigSource::Database {
            db_path,
            adapter_id,
        }));
    }
    let path = path.ok_or_else(|| {
        "missing --config <path> or CCB_ADAPTER_CONFIG_DB/CCB_ADAPTER_ID".to_string()
    })?;
    Ok(Mode::Run(ConfigSource::Toml(path)))
}
