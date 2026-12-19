use ccb_adapter_agent_acp::process::{ProcessConfig, run, run_control_client};
use std::process::ExitCode;

fn main() -> ExitCode {
    match parse_mode() {
        Ok(Mode::Run(path)) => match ProcessConfig::load(path).and_then(run) {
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
    Run(String),
    Control { socket: String, request: String },
}

fn parse_mode() -> Result<Mode, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return Err("missing --config <path> or --control <socket> <request-json>".into());
    }
    match args[0].as_str() {
        "--control" => {
            if args.len() != 3 {
                return Err("--control requires <socket> and one request JSON argument".into());
            }
            Ok(Mode::Control {
                socket: args[1].clone(),
                request: args[2].clone(),
            })
        }
        _ => {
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
            let path = path.ok_or_else(|| "missing --config <path>".to_string())?;
            Ok(Mode::Run(path))
        }
    }
}
