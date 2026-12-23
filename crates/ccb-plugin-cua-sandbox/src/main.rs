//! CCB external tool plugin that proxies a curated set of `cua mcp` tools.
//!
//! The plugin owns one long-lived `cua mcp` child process. At startup it does
//! the MCP handshake, lists tools, filters them through a whitelist (default:
//! sandbox lifecycle + desktop + space helpers), and declares them as CCB
//! Curated tools named `cua:<mcp_tool_name>`. Every CCB tool call is forwarded
//! as `tools/call` to the MCP child.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use ccb_proto::ids::PluginId;
use ccb_proto::permission::{PermissionChars, ToolClass};
use ccb_proto::plugin::{PluginCapability, PluginManifest, PluginTransport};
use ccb_proto::plugin_wire::{HostToPlugin, PLUGIN_WIRE_VERSION, PluginResult, PluginToHost};
use ccb_proto::tool::{ToolDescriptor, ToolLayer};
use serde_json::{Value, json};

const DEFAULT_PLUGIN_ID: &str = "cua.sandbox";
const TOOL_PREFIX: &str = "cua";

/// Default curated surface: enough for sandbox lifecycle, space shell/file
/// workflows and desktop control, without exposing the 180-tool full MCP
/// surface (threads, cloud hosts, sharing, persistent agents, telemetry, ...).
const DEFAULT_TOOLS: &[&str] = &[
    "list_spaces",
    "create_space",
    "start_space",
    "stop_space",
    "delete_space",
    "space_bash",
    "space_job",
    "space_write",
    "upload",
    "download",
    "list_space_windows",
    "images_list",
    "sandbox_list",
    "sandbox_create",
    "sandbox_get",
    "sandbox_start",
    "sandbox_stop",
    "sandbox_restart",
    "sandbox_suspend",
    "sandbox_delete",
    "sandbox_view",
    "sandbox_vnc",
    "sandbox_open_browser",
    "computer_screenshot",
    "computer_click",
    "computer_double_click",
    "computer_move_cursor",
    "computer_type",
    "computer_key",
    "computer_hotkey",
    "computer_scroll",
    "computer_drag",
    "computer_clipboard_get",
    "computer_clipboard_set",
    "computer_file_read",
    "computer_file_write",
    "computer_file_list",
    "computer_shell",
    "computer_window_list",
    "computer_get_screen_size",
    "computer_get_cursor_position",
];

#[derive(Debug, Clone)]
enum ToolsSelection {
    Default,
    All,
    Explicit(Vec<String>),
}

struct Config {
    plugin_id: String,
    cua_bin: String,
    tools: ToolsSelection,
}

impl Config {
    fn parse() -> Result<Self, String> {
        let mut config = Self {
            plugin_id: DEFAULT_PLUGIN_ID.to_string(),
            cua_bin: std::env::var("CUA_BIN").unwrap_or_else(|_| "cua".to_string()),
            tools: ToolsSelection::Default,
        };
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--plugin-id" => {
                    config.plugin_id = args.next().ok_or("--plugin-id requires a value")?;
                }
                "--cua-bin" => {
                    config.cua_bin = args.next().ok_or("--cua-bin requires a path")?;
                }
                "--tools" => {
                    let value = args.next().ok_or("--tools requires a value")?;
                    config.tools = parse_tools_selection(&value);
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        Ok(config)
    }
}

fn parse_tools_selection(value: &str) -> ToolsSelection {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed == "default" {
        return ToolsSelection::Default;
    }
    if trimmed == "all" {
        return ToolsSelection::All;
    }
    let names = trimmed
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    if names.is_empty() {
        ToolsSelection::Default
    } else {
        ToolsSelection::Explicit(names)
    }
}

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    fn spawn(cua_bin: &str) -> Result<Self, String> {
        let mut child = Command::new(cua_bin)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("spawn {cua_bin} mcp: {error}"))?;
        let stdin = child.stdin.take().ok_or("cua mcp stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("cua mcp stdout unavailable")?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
        })
    }

    fn write_message(&mut self, message: &Value) -> Result<(), String> {
        let line = serde_json::to_string(message)
            .map_err(|error| format!("encode mcp message: {error}"))?;
        writeln!(self.stdin, "{line}").map_err(|error| format!("write mcp message: {error}"))?;
        self.stdin
            .flush()
            .map_err(|error| format!("flush mcp message: {error}"))
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.write_message(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_message(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        let mut line = String::new();
        loop {
            line.clear();
            let read = self
                .stdout
                .read_line(&mut line)
                .map_err(|error| format!("read cua mcp response: {error}"))?;
            if read == 0 {
                return Err(format!(
                    "cua mcp exited while waiting for {method} response"
                ));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                let text = error
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| error.to_string());
                return Err(format!("cua mcp {method} failed: {text}"));
            }
            return message
                .get("result")
                .cloned()
                .ok_or_else(|| format!("cua mcp {method} response has no result"));
        }
    }

    fn initialize(&mut self) -> Result<(), String> {
        let result = self.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "ccb-cua-sandbox", "version": env!("CARGO_PKG_VERSION")},
            }),
        )?;
        if result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .is_none()
        {
            return Err("cua mcp initialize response has no protocolVersion".into());
        }
        self.notify("notifications/initialized", json!({}))
    }

    fn list_tools(&mut self) -> Result<Vec<Value>, String> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = self.request("tools/list", params)?;
            let page = result
                .get("tools")
                .and_then(Value::as_array)
                .ok_or("cua mcp tools/list response has no tools array")?;
            tools.extend(page.iter().cloned());
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        let result = self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        )?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            let text = mcp_result_text(&result);
            return Err(if text.is_empty() {
                format!("cua mcp tool {name} returned isError=true")
            } else {
                text
            });
        }
        Ok(result)
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn mcp_result_text(result: &Value) -> String {
    result
        .get("content")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn select_tools<'a>(
    available: &'a [Value],
    selection: &ToolsSelection,
) -> Result<Vec<&'a Value>, String> {
    let available_names: BTreeSet<&str> = available
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect();
    match selection {
        ToolsSelection::All => Ok(available.iter().collect()),
        ToolsSelection::Default => {
            let allowed: BTreeSet<&str> = DEFAULT_TOOLS.iter().copied().collect();
            let selected: Vec<&Value> = available
                .iter()
                .filter(|tool| {
                    tool.get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| allowed.contains(name))
                })
                .collect();
            if selected.is_empty() {
                return Err("cua mcp exposed none of the default curated tools".into());
            }
            Ok(selected)
        }
        ToolsSelection::Explicit(names) => {
            let missing: Vec<&str> = names
                .iter()
                .map(String::as_str)
                .filter(|name| !available_names.contains(name))
                .collect();
            if !missing.is_empty() {
                return Err(format!(
                    "cua mcp does not expose requested tools: {}",
                    missing.join(", ")
                ));
            }
            let wanted: BTreeSet<&str> = names.iter().map(String::as_str).collect();
            Ok(available
                .iter()
                .filter(|tool| {
                    tool.get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| wanted.contains(name))
                })
                .collect())
        }
    }
}

fn tool_policy(mcp_name: &str) -> (ToolClass, &'static str) {
    const READ_ONLY: &[&str] = &[
        "list_spaces",
        "list_space_windows",
        "images_list",
        "sandbox_list",
        "sandbox_pool_list",
        "sandbox_get",
        "computer_screenshot",
        "computer_clipboard_get",
        "computer_file_read",
        "computer_file_list",
        "computer_window_list",
        "computer_get_screen_size",
        "computer_get_cursor_position",
        "list_tools",
    ];
    if READ_ONLY.contains(&mcp_name) {
        return (ToolClass::A, "r");
    }
    let high_risk = [
        "bash",
        "shell",
        "delete",
        "create",
        "start",
        "stop",
        "restart",
        "suspend",
        "upload",
        "download",
        "write",
        "call_tool",
    ];
    if high_risk.iter().any(|needle| mcp_name.contains(needle)) {
        return (ToolClass::C, "s");
    }
    (ToolClass::B, "s")
}

fn build_descriptors(
    plugin_id: &PluginId,
    selected: &[&Value],
) -> Result<Vec<ToolDescriptor>, String> {
    let mut descriptors = Vec::with_capacity(selected.len());
    let mut seen = BTreeSet::new();
    for tool in selected {
        let mcp_name = tool
            .get("name")
            .and_then(Value::as_str)
            .ok_or("cua mcp tool entry has no name")?;
        let ccb_name = format!("{TOOL_PREFIX}:{mcp_name}");
        if !seen.insert(ccb_name.clone()) {
            return Err(format!("duplicate cua tool {ccb_name}"));
        }
        let mut schema = tool
            .get("inputSchema")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({"type": "object"}));
        if let Some(description) = tool.get("description").and_then(Value::as_str) {
            if let Some(object) = schema.as_object_mut() {
                object
                    .entry("description".to_string())
                    .or_insert_with(|| Value::String(description.to_string()));
            }
        }
        let (class_a_f, permission_char) = tool_policy(mcp_name);
        let permission_chars = PermissionChars::from_iter([permission_char.to_string()]);
        let descriptor = ToolDescriptor {
            name: ccb_name,
            plugin_id: plugin_id.clone(),
            layer: ToolLayer::Curated,
            class_a_f,
            permission_chars,
            input_schema: schema,
            execution: json!({"kind": "plugin"}),
        };
        descriptor.validate().map_err(|error| error.to_string())?;
        descriptors.push(descriptor);
    }
    Ok(descriptors)
}

fn send(out: &mut impl Write, message: &PluginToHost) -> Result<(), String> {
    let line =
        serde_json::to_string(message).map_err(|error| format!("encode message: {error}"))?;
    writeln!(out, "{line}").map_err(|error| format!("write message: {error}"))?;
    out.flush()
        .map_err(|error| format!("flush message: {error}"))
}

fn main() {
    if let Err(error) = run() {
        eprintln!("ccb-plugin-cua-sandbox: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let config = Config::parse()?;
    let plugin_id = PluginId::new(config.plugin_id.clone());
    let mut client = McpClient::spawn(&config.cua_bin)?;
    client.initialize()?;
    let available = client.list_tools()?;
    let selected = select_tools(&available, &config.tools)?;
    let descriptors = build_descriptors(&plugin_id, &selected)?;
    let allowed: BTreeMap<String, String> = descriptors
        .iter()
        .filter_map(|descriptor| {
            descriptor
                .name
                .strip_prefix("cua:")
                .map(|mcp_name| (descriptor.name.clone(), mcp_name.to_string()))
        })
        .collect();

    let manifest = PluginManifest {
        id: plugin_id.clone(),
        name: "CUA Sandbox".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        capabilities: [PluginCapability::Tool].into_iter().collect(),
        transport: PluginTransport::StdioJson,
        tools: descriptors,
        commands: Vec::new(),
        config_schema: None,
    };
    manifest.validate().map_err(|error| error.to_string())?;

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());
    send(
        &mut writer,
        &PluginToHost::Manifest {
            version: PLUGIN_WIRE_VERSION,
            manifest,
        },
    )?;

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
            HostToPlugin::CallTool { request_id, action } => {
                let result = match allowed.get(&action.action_type) {
                    None => PluginResult::Err {
                        error: format!("unknown or disabled cua tool {}", action.action_type),
                    },
                    Some(mcp_name) => match normalize_arguments(action.args) {
                        Err(error) => PluginResult::Err { error },
                        Ok(arguments) => match client.call_tool(mcp_name, arguments) {
                            Ok(value) => PluginResult::Ok { value },
                            Err(error) => PluginResult::Err { error },
                        },
                    },
                };
                send(
                    &mut writer,
                    &PluginToHost::CallToolResult { request_id, result },
                )?;
            }
            HostToPlugin::Shutdown => break,
            other => {
                eprintln!("ccb-plugin-cua-sandbox: ignoring unsupported request {other:?}");
            }
        }
    }
    Ok(())
}

fn normalize_arguments(args: Value) -> Result<Value, String> {
    if args.is_null() {
        return Ok(json!({}));
    }
    if args.is_object() {
        return Ok(args);
    }
    Err("cua tool args must be a JSON object".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_selection_parses_default_all_and_list() {
        assert!(matches!(
            parse_tools_selection("default"),
            ToolsSelection::Default
        ));
        assert!(matches!(parse_tools_selection(""), ToolsSelection::Default));
        assert!(matches!(parse_tools_selection("all"), ToolsSelection::All));
        assert!(matches!(
            parse_tools_selection("sandbox_list, computer_screenshot"),
            ToolsSelection::Explicit(names) if names == vec!["sandbox_list", "computer_screenshot"]
        ));
    }

    #[test]
    fn explicit_selection_rejects_missing_tools() {
        let available = vec![
            json!({"name": "sandbox_list"}),
            json!({"name": "computer_screenshot"}),
        ];
        let error = select_tools(
            &available,
            &ToolsSelection::Explicit(vec!["sandbox_list".into(), "nope".into()]),
        )
        .expect_err("missing tool must fail");
        assert!(error.contains("nope"));
    }

    #[test]
    fn default_selection_only_exposes_curated_tools() {
        let available = vec![
            json!({"name": "sandbox_list"}),
            json!({"name": "cloud_hosts"}),
            json!({"name": "thread_post"}),
        ];
        let selected = select_tools(&available, &ToolsSelection::Default).unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0]["name"], "sandbox_list");
    }

    #[test]
    fn policy_marks_read_only_and_mutating_tools() {
        assert_eq!(tool_policy("sandbox_list"), (ToolClass::A, "r"));
        assert_eq!(tool_policy("computer_screenshot"), (ToolClass::A, "r"));
        assert_eq!(tool_policy("computer_shell"), (ToolClass::C, "s"));
        assert_eq!(tool_policy("sandbox_delete"), (ToolClass::C, "s"));
        assert_eq!(tool_policy("computer_type"), (ToolClass::B, "s"));
    }

    #[test]
    fn descriptors_use_ccb_prefix_and_preserve_description() {
        let plugin_id = PluginId::new("cua.sandbox");
        let tools = vec![json!({
            "name": "sandbox_list",
            "description": "List sandboxes",
            "inputSchema": {"type": "object", "properties": {"all": {"type": "boolean"}}}
        })];
        let selected = vec![&tools[0]];
        let descriptors = build_descriptors(&plugin_id, &selected).unwrap();
        assert_eq!(descriptors.len(), 1);
        assert_eq!(descriptors[0].name, "cua:sandbox_list");
        assert_eq!(
            descriptors[0].permission_chars,
            PermissionChars::from_iter(["r".to_string()])
        );
        assert_eq!(descriptors[0].input_schema["description"], "List sandboxes");
        assert_eq!(descriptors[0].input_schema["type"], "object");
    }
}
