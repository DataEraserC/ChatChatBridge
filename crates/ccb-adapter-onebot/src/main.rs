//! 独立 OneBot 11 适配器进程入口。

use ccb_adapter_onebot::process::{Config, run};
use std::process::ExitCode;

fn main() -> ExitCode {
    match Config::parse(std::env::args().skip(1)).and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ccb-adapter-onebot: {error}");
            ExitCode::FAILURE
        }
    }
}
