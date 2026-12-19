//! 测试用外部插件进程：声明 Permission + Tool + Command 能力，按协议响应宿主请求。

use ccb_proto::error::ErrorCode;
use ccb_proto::ids::PluginId;
use ccb_proto::permission::Verdict;
use ccb_proto::plugin::{
    ApprovalPolicy, CommandDescriptor, PluginCapability, PluginManifest, PluginTransport,
};
use ccb_proto::plugin_wire::{
    CommandAction, CommandInvocation, HostToPlugin, PLUGIN_WIRE_VERSION, PluginCommandResult,
    PluginResult, PluginToHost,
};
use ccb_proto::tool::{ToolDescriptor, ToolLayer};
use serde_json::json;
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, BufWriter, Write};

struct Args {
    plugin_id: String,
    deny_tools: BTreeSet<String>,
    approval_policy: ApprovalPolicy,
    fail_evaluate: bool,
    omit_tools: bool,
    wire_version: u32,
    capture: Option<String>,
    start_capture: Option<String>,
    exit_once_after_ms: Option<u64>,
    exit_once_marker: Option<String>,
    change_manifest_on_restart: Option<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut plugin_id = "official.permission".to_string();
    let mut deny_tools = BTreeSet::new();
    let mut approval_kind = "reject".to_string();
    let mut approver_room = "qq:group/9001".to_string();
    let mut approver_sender = "admin".to_string();
    let mut fail_evaluate = false;
    let mut omit_tools = false;
    let mut wire_version = PLUGIN_WIRE_VERSION;
    let mut capture = None;
    let mut start_capture = None;
    let mut exit_once_after_ms = None;
    let mut exit_once_marker = None;
    let mut change_manifest_on_restart = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut next = || args.next().ok_or_else(|| format!("{arg} requires a value"));
        match arg.as_str() {
            "--plugin-id" => plugin_id = next()?,
            "--deny-tools" => {
                deny_tools = next()?
                    .split(',')
                    .map(str::trim)
                    .filter(|tool| !tool.is_empty())
                    .map(str::to_string)
                    .collect();
            }
            "--approval-policy" => approval_kind = next()?,
            "--approver-room" => approver_room = next()?,
            "--approver-sender" => approver_sender = next()?,
            "--fail-evaluate" => fail_evaluate = true,
            "--omit-tools" => omit_tools = true,
            "--wire-version" => {
                wire_version = next()?
                    .parse::<u32>()
                    .map_err(|error| format!("invalid --wire-version: {error}"))?;
            }
            "--capture" => capture = Some(next()?),
            "--start-capture" => start_capture = Some(next()?),
            "--exit-once-after-ms" => {
                exit_once_after_ms = Some(
                    next()?
                        .parse::<u64>()
                        .map_err(|error| format!("invalid --exit-once-after-ms: {error}"))?,
                );
            }
            "--exit-once-marker" => exit_once_marker = Some(next()?),
            "--change-manifest-on-restart" => change_manifest_on_restart = Some(next()?),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let approval_policy = match approval_kind.as_str() {
        "reject" => ApprovalPolicy::Reject,
        "auto" => ApprovalPolicy::AutoApprove,
        "pending" => ApprovalPolicy::Pending {
            approver: ccb_proto::room::SenderRef::new(
                ccb_proto::ids::RoomId::new(approver_room),
                ccb_proto::ids::SenderId::new(approver_sender),
            ),
        },
        other => return Err(format!("unknown --approval-policy {other}")),
    };
    Ok(Args {
        plugin_id,
        deny_tools,
        approval_policy,
        fail_evaluate,
        omit_tools,
        wire_version,
        capture,
        start_capture,
        exit_once_after_ms,
        exit_once_marker,
        change_manifest_on_restart,
    })
}

fn send(out: &mut impl Write, message: &PluginToHost) -> io::Result<()> {
    let line = serde_json::to_string(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    writeln!(out, "{line}")?;
    out.flush()
}

fn append_capture(path: &Option<String>, value: serde_json::Value) -> Result<(), String> {
    let Some(path) = path else {
        return Ok(());
    };
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| format!("open capture {path}: {error}"))?;
    writeln!(file, "{value}").map_err(|error| format!("write capture {path}: {error}"))?;
    file.flush()
        .map_err(|error| format!("flush capture {path}: {error}"))
}

fn main() {
    if let Err(error) = run() {
        eprintln!("ccb-plugin-fixture: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let plugin_id = PluginId::new(args.plugin_id.clone());
    let mut manifest_name = "CCB fixture plugin".to_string();
    if let Some(marker) = &args.change_manifest_on_restart {
        if std::path::Path::new(marker).exists() {
            manifest_name = "CCB fixture plugin changed".into();
        } else {
            std::fs::write(marker, b"first")
                .map_err(|error| format!("write change manifest marker {marker}: {error}"))?;
        }
    }
    let mut capabilities: BTreeSet<PluginCapability> =
        [PluginCapability::Permission, PluginCapability::Command]
            .into_iter()
            .collect();
    let mut tools = Vec::new();
    if !args.omit_tools {
        capabilities.insert(PluginCapability::Tool);
        tools.push(ToolDescriptor {
            name: "fixture:echo".into(),
            plugin_id: plugin_id.clone(),
            layer: ToolLayer::Curated,
            class_a_f: ccb_proto::permission::ToolClass::A,
            permission_chars: Default::default(),
            input_schema: json!({"type": "object"}),
            execution: json!({"kind": "plugin"}),
        });
    }
    let manifest = PluginManifest {
        id: plugin_id.clone(),
        name: manifest_name,
        version: "0.1.0".into(),
        capabilities,
        transport: PluginTransport::StdioJson,
        tools,
        commands: vec![
            CommandDescriptor {
                pattern: "approve".into(),
                handler: "approve".into(),
                description: None,
            },
            CommandDescriptor {
                pattern: "reject".into(),
                handler: "reject".into(),
                description: None,
            },
            CommandDescriptor {
                pattern: "fixture-echo".into(),
                handler: "echo".into(),
                description: Some("echo raw args".into()),
            },
        ],
        config_schema: None,
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());
    append_capture(
        &args.start_capture,
        json!({"pid": std::process::id(), "plugin_id": args.plugin_id}),
    )?;
    send(
        &mut writer,
        &PluginToHost::Manifest {
            version: args.wire_version,
            manifest,
        },
    )
    .map_err(|error| format!("send manifest: {error}"))?;
    if let (Some(delay_ms), Some(marker)) = (args.exit_once_after_ms, &args.exit_once_marker)
        && !std::path::Path::new(marker).exists()
    {
        std::fs::write(marker, b"exit")
            .map_err(|error| format!("write exit marker {marker}: {error}"))?;
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            std::process::exit(2);
        });
    }

    let mut line = String::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| format!("read host message: {error}"))?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let message: HostToPlugin = serde_json::from_str(trimmed)
            .map_err(|error| format!("decode host message {trimmed}: {error}"))?;
        match message {
            HostToPlugin::EvaluatePermission {
                request_id,
                request,
            } => {
                let result = if args.fail_evaluate {
                    PluginResult::Err {
                        error: "scripted evaluate failure".into(),
                    }
                } else {
                    let verdict = if args.deny_tools.contains(&request.tool) {
                        Verdict::Deny
                    } else {
                        Verdict::Allow
                    };
                    append_capture(
                        &args.capture,
                        json!({
                            "op": "evaluate",
                            "tool": request.tool,
                            "verdict": verdict,
                        }),
                    )?;
                    PluginResult::Ok { value: verdict }
                };
                send(
                    &mut writer,
                    &PluginToHost::EvaluatePermissionResult { request_id, result },
                )
                .map_err(|error| format!("send evaluate result: {error}"))?;
            }
            HostToPlugin::RequestApproval {
                request_id,
                request,
            } => {
                let result = if args.fail_evaluate {
                    PluginResult::Err {
                        error: "scripted approval failure".into(),
                    }
                } else {
                    append_capture(
                        &args.capture,
                        json!({
                            "op": "request_approval",
                            "tool": request.tool,
                        }),
                    )?;
                    PluginResult::Ok {
                        value: args.approval_policy.clone(),
                    }
                };
                send(
                    &mut writer,
                    &PluginToHost::RequestApprovalResult { request_id, result },
                )
                .map_err(|error| format!("send approval result: {error}"))?;
            }
            HostToPlugin::ValidateApprover {
                request_id,
                approval,
                approver,
            } => {
                let result = if args.fail_evaluate {
                    PluginResult::Err {
                        error: "scripted approver failure".into(),
                    }
                } else {
                    append_capture(
                        &args.capture,
                        json!({
                            "op": "validate_approver",
                            "approval_id": approval.id,
                            "approver": approver,
                        }),
                    )?;
                    PluginResult::Ok {
                        value: approver == approval.approver,
                    }
                };
                send(
                    &mut writer,
                    &PluginToHost::ValidateApproverResult { request_id, result },
                )
                .map_err(|error| format!("send approver result: {error}"))?;
            }
            HostToPlugin::CallTool { request_id, action } => {
                let result = if action.action_type == "fixture:echo" {
                    append_capture(
                        &args.capture,
                        json!({
                            "op": "call_tool",
                            "tool": action.action_type,
                        }),
                    )?;
                    PluginResult::Ok { value: action.args }
                } else {
                    PluginResult::Err {
                        error: format!("unknown tool {}", action.action_type),
                    }
                };
                send(
                    &mut writer,
                    &PluginToHost::CallToolResult { request_id, result },
                )
                .map_err(|error| format!("send call_tool result: {error}"))?;
            }
            HostToPlugin::InvokeCommand {
                request_id,
                invocation,
            } => {
                let result = handle_command(&args, &invocation)?;
                send(
                    &mut writer,
                    &PluginToHost::InvokeCommandResult { request_id, result },
                )
                .map_err(|error| format!("send invoke_command result: {error}"))?;
            }
            HostToPlugin::Shutdown => break,
        }
    }
    Ok(())
}

fn find_approval<'a>(
    invocation: &'a CommandInvocation,
    handle: &str,
) -> Option<&'a ccb_proto::permission::Approval> {
    invocation.approvals.iter().find(|approval| {
        approval.ticket_id.as_str() == handle
            || approval.id.as_str() == handle
            || approval.request_id.as_str() == handle
    })
}

fn handle_command(
    args: &Args,
    invocation: &CommandInvocation,
) -> Result<PluginCommandResult, String> {
    append_capture(
        &args.capture,
        json!({
            "op": "invoke_command",
            "handler": invocation.handler,
            "command": invocation.command,
            "sender": invocation.sender,
        }),
    )?;
    if args.fail_evaluate {
        return Ok(PluginCommandResult::Error {
            code: ErrorCode::Internal,
            message: "scripted command failure".into(),
        });
    }
    match invocation.handler.as_str() {
        "approve" => {
            let handle = invocation.raw_args.trim();
            if handle.is_empty() {
                return Ok(PluginCommandResult::Error {
                    code: ErrorCode::InvalidArgument,
                    message: "approval command requires a ticket id".into(),
                });
            }
            let Some(approval) = find_approval(invocation, handle) else {
                return Ok(PluginCommandResult::Error {
                    code: ErrorCode::NotFound,
                    message: format!("unknown approval {handle}"),
                });
            };
            if invocation.sender != approval.approver {
                return Ok(PluginCommandResult::Error {
                    code: ErrorCode::PermissionDenied,
                    message: "sender is not an eligible approver".into(),
                });
            }
            Ok(PluginCommandResult::Handled {
                action: CommandAction::Approve {
                    handle: approval.ticket_id.to_string(),
                },
            })
        }
        "reject" => {
            let handle = invocation.raw_args.trim();
            if handle.is_empty() {
                return Ok(PluginCommandResult::Error {
                    code: ErrorCode::InvalidArgument,
                    message: "reject command requires a ticket id".into(),
                });
            }
            let Some(approval) = find_approval(invocation, handle) else {
                return Ok(PluginCommandResult::Error {
                    code: ErrorCode::NotFound,
                    message: format!("unknown approval {handle}"),
                });
            };
            if invocation.sender != approval.approver {
                return Ok(PluginCommandResult::Error {
                    code: ErrorCode::PermissionDenied,
                    message: "sender is not an eligible approver".into(),
                });
            }
            Ok(PluginCommandResult::Handled {
                action: CommandAction::Reject {
                    handle: approval.ticket_id.to_string(),
                    reason: format!("rejected by {}", invocation.sender.sender_id),
                },
            })
        }
        "echo" => Ok(PluginCommandResult::Handled {
            action: CommandAction::Reply {
                speaker: "tool:fixture".into(),
                content: json!({
                    "text": format!("echo:{}", invocation.raw_args),
                }),
            },
        }),
        other => Ok(PluginCommandResult::Error {
            code: ErrorCode::CapabilityUnsupported,
            message: format!("unknown command handler {other}"),
        }),
    }
}
