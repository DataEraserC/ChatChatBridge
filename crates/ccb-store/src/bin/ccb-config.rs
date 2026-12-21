//! 管理 CCB 配置变量表的小型 CLI：值从 stdin 读取，避免出现在进程参数里。

use ccb_store::{ConfigKey, SqliteStore};
use std::io::{self, Read};
use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ccb-config: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut db: Option<String> = None;
    let mut key_file: Option<String> = None;
    let mut command: Vec<String> = Vec::new();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--db" => {
                db = Some(
                    iter.next()
                        .ok_or_else(|| "--db requires a path".to_string())?,
                );
            }
            "--key-file" => {
                key_file = Some(
                    iter.next()
                        .ok_or_else(|| "--key-file requires a path".to_string())?,
                );
            }
            other => {
                command.push(other.to_string());
                command.extend(iter);
                break;
            }
        }
    }
    let db = db.ok_or_else(|| {
        "usage: ccb-config --db <path> [--key-file <path>] list|get <name>|set <name> [--encrypted] [--sensitive]|delete <name>"
            .to_string()
    })?;
    let key = if let Some(path) = key_file {
        Some(ConfigKey::from_file(path).map_err(|error| error.0)?)
    } else {
        ConfigKey::from_env().map_err(|error| error.0)?
    };
    let mut store = SqliteStore::open(&db).map_err(|error| error.0)?;
    let Some(command_name) = command.first() else {
        return Err("missing command".into());
    };
    match command_name.as_str() {
        "list" => {
            if command.len() != 1 {
                return Err("list takes no arguments".into());
            }
            let vars = store.list_config_vars().map_err(|error| error.0)?;
            for var in vars {
                println!(
                    "{}\tencrypted={}\tsensitive={}\tupdated_at={}",
                    var.name, var.encrypted, var.sensitive, var.updated_at
                );
            }
        }
        "get" => {
            if command.len() != 2 {
                return Err("get requires <name>".into());
            }
            let vars = store
                .load_config_vars_with_key(key.as_ref())
                .map_err(|error| error.0)?;
            let value = vars
                .get(&command[1])
                .ok_or_else(|| format!("config variable {:?} is not defined", command[1]))?;
            println!("{value}");
        }
        "set" => {
            if command.len() < 2 {
                return Err("set requires <name> [--encrypted] [--sensitive]".into());
            }
            let name = command[1].clone();
            let mut encrypted = false;
            let mut sensitive = false;
            for flag in &command[2..] {
                match flag.as_str() {
                    "--encrypted" => encrypted = true,
                    "--sensitive" => sensitive = true,
                    other => return Err(format!("unknown set flag {other}")),
                }
            }
            let mut value = String::new();
            io::stdin()
                .read_to_string(&mut value)
                .map_err(|error| format!("read value from stdin: {error}"))?;
            let value = value.trim_end_matches(['\r', '\n']);
            if value.is_empty() {
                return Err("refusing to store an empty value".into());
            }
            store
                .set_config_var(&name, value, encrypted, sensitive, key.as_ref())
                .map_err(|error| error.0)?;
            println!("stored config variable {name}");
        }
        "delete" => {
            if command.len() != 2 {
                return Err("delete requires <name>".into());
            }
            let deleted = store
                .delete_config_var(&command[1])
                .map_err(|error| error.0)?;
            if deleted {
                println!("deleted config variable {}", command[1]);
            } else {
                return Err(format!("config variable {:?} is not defined", command[1]));
            }
        }
        other => return Err(format!("unknown command {other}")),
    }
    Ok(())
}
