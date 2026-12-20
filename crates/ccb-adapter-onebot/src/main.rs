//! 独立 OneBot 11 适配器进程入口。

use ccb_adapter_onebot::process::CliCommand;
use std::process::ExitCode;

fn main() -> ExitCode {
    match CliCommand::parse(std::env::args().skip(1)).and_then(CliCommand::execute) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ccb-adapter-onebot: {error}");
            ExitCode::FAILURE
        }
    }
}
