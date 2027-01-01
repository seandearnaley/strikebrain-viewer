use std::ffi::OsString;
use std::io::{self, BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde_json::{Value, json};

use super::http::{InstanceInfo, default_instance_path, read_instance_file};
use super::processor::{
    DescribeCommandArgs, QueryLibraryArgs, ReadPreviewArgs, SearchCommandsArgs, catalog_resource,
    handle_describe_command, handle_read_file_preview, handle_search_commands,
    load_offline_context, offline_state_snapshot, run_library_query,
};
use super::protocol::{
    JsonRpcRequest, JsonRpcResponse, initialize_result, resource_templates_list_result,
    resources_list_result, tool_error, tool_success, tools_list_result,
};
use crate::commands::dispatch::{metadata_to_json, validate_workspace_path};
use crate::commands::registry::{CommandRegistry, SafetyTier};
use crate::metadata;
use crate::persist::{Saved, StateStore};

pub const MCP_SUBCOMMAND: &str = "mcp";

const BUSY_RETRIES: u32 = 5;
const BUSY_RETRY_WAIT: Duration = Duration::from_millis(200);

const MCP_USAGE: &str = "\
Usage: strikebrain-viewer mcp [OPTIONS]

Runs the Strikebrain Viewer Model Context Protocol (MCP) server over stdio.
When the GUI app is running with MCP enabled, requests are proxied over
127.0.0.1 with bearer-token authentication to control the live application.
When the GUI is closed or MCP is disabled, it degrades honestly to offline
read-only index mode over already-indexed folders.

  --offline             Force offline read-only index mode (never proxy to GUI)
  --instance <PATH>     Override the mcp-instance.json discovery file path
  -h, --help            Print this and exit";

#[expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "MCP stdio transport communicates exclusively over stdout JSON-RPC lines and stderr diagnostics"
)]
pub fn run_cli_mcp(args: &[OsString]) -> ExitCode {
    let mut offline_only = false;
    let mut instance_override: Option<PathBuf> = None;

    let mut ix = 0;
    while ix < args.len() {
        let arg = &args[ix];
        if arg == "-h" || arg == "--help" {
            println!("{MCP_USAGE}");
            return ExitCode::SUCCESS;
        } else if arg == "--offline" {
            offline_only = true;
        } else if arg == "--instance" {
            let Some(next) = args.get(ix + 1) else {
                eprintln!("--instance requires a file path");
                return ExitCode::FAILURE;
            };
            instance_override = Some(PathBuf::from(next));
            ix += 1;
        } else {
            eprintln!("Unknown mcp option: {}", arg.to_string_lossy());
            return ExitCode::FAILURE;
        }
        ix += 1;
    }

    let instance_path =
        instance_override.or_else(|| default_instance_path(StateStore::in_config_dir().as_ref()));
    let client = ureq::Agent::config_builder()
        .proxy(None)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .new_agent();

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = io::BufReader::new(stdin.lock());
    let mut writer = io::BufWriter::new(stdout.lock());
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => {
                eprintln!("stdin read error: {err}");
                return ExitCode::FAILURE;
            }
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let mut busy = false;
        if !offline_only && let Some(ref path) = instance_path {
            match try_proxy_to_live_gui(&client, path, trimmed) {
                LiveProxy::Replied(body) => {
                    let compact = body.trim();
                    if !compact.is_empty()
                        && (writeln!(writer, "{compact}").is_err() || writer.flush().is_err())
                    {
                        break;
                    }
                    continue;
                }
                LiveProxy::Accepted => continue,
                LiveProxy::Busy => busy = true,
                LiveProxy::Fallback => {}
            }
        }

        let response = match serde_json::from_str::<JsonRpcRequest>(trimmed) {
            Ok(req) if busy => req.id.map(|id| {
                let message = "Strikebrain Viewer is busy; retry shortly";
                JsonRpcResponse::err(id, -32000, message, None)
            }),
            Ok(req) => handle_offline_rpc(req),
            Err(err) => Some(JsonRpcResponse::err(
                Value::Null,
                -32700,
                format!("Parse error: {err}"),
                None,
            )),
        };

        if let Some(resp) = response {
            let encoded = serde_json::to_string(&resp).unwrap_or_default();
            if writeln!(writer, "{encoded}").is_err() || writer.flush().is_err() {
                break;
            }
        }
    }

    ExitCode::SUCCESS
}

enum LiveProxy {
    Replied(String),
    Accepted,
    Busy,
    Fallback,
}

fn try_proxy_to_live_gui(client: &ureq::Agent, instance_path: &Path, raw_json: &str) -> LiveProxy {
    let mut refused = false;
    let mut waits = 0;
    loop {
        let Some(info) = read_instance_file(instance_path) else {
            return LiveProxy::Fallback;
        };
        match post_live(client, &info, raw_json) {
            ProxyResult::Response(body) => return LiveProxy::Replied(body),
            ProxyResult::Accepted => return LiveProxy::Accepted,
            ProxyResult::Unauthorized if !refused => refused = true,
            ProxyResult::Busy if waits < BUSY_RETRIES => {
                waits += 1;
                std::thread::park_timeout(BUSY_RETRY_WAIT);
            }
            ProxyResult::Busy => return LiveProxy::Busy,
            ProxyResult::Unauthorized | ProxyResult::Unavailable => return LiveProxy::Fallback,
        }
    }
}

enum ProxyResult {
    Response(String),
    Accepted,
    Unauthorized,
    Busy,
    Unavailable,
}

fn post_live(client: &ureq::Agent, info: &InstanceInfo, raw_json: &str) -> ProxyResult {
    let url = format!("http://127.0.0.1:{}/mcp", info.port);
    let Ok(mut resp) = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", info.token))
        .send(raw_json)
    else {
        return ProxyResult::Unavailable;
    };
    match resp.status().as_u16() {
        200 => resp
            .body_mut()
            .read_to_string()
            .map_or(ProxyResult::Unavailable, ProxyResult::Response),
        202 => ProxyResult::Accepted,
        401 | 403 => ProxyResult::Unauthorized,
        503 => ProxyResult::Busy,
        _ => ProxyResult::Unavailable,
    }
}

pub(crate) fn handle_offline_rpc(req: JsonRpcRequest) -> Option<JsonRpcResponse> {
    if req.jsonrpc != "2.0" {
        return req.id.map(|id| {
            JsonRpcResponse::err(
                id,
                -32600,
                "Invalid jsonrpc version (expected \"2.0\")",
                None,
            )
        });
    }
    if req.method.starts_with("notifications/") || req.id.is_none() {
        return None;
    }
    let id = req.id.unwrap_or(Value::Null);

    let (saved, search_dir, roots) = load_offline_context();
    let result = match req.method.as_str() {
        "initialize" => {
            let requested = req.params.get("protocolVersion").and_then(Value::as_str);
            Ok(initialize_result(requested, "offline_read_only"))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools_list_result()),
        "resources/list" => Ok(resources_list_result()),
        "resources/templates/list" => Ok(resource_templates_list_result()),
        "resources/read" => {
            handle_offline_resource(&req.params, saved.as_ref(), search_dir.as_deref(), &roots)
        }
        "tools/call" => {
            handle_offline_tool_call(&req.params, saved.as_ref(), search_dir.as_deref(), &roots)
        }
        other => Err((-32601, format!("Method not found: {other}"))),
    };

    match result {
        Ok(val) => Some(JsonRpcResponse::ok(id, val)),
        Err((code, msg)) => Some(JsonRpcResponse::err(id, code, msg, None)),
    }
}

fn handle_offline_resource(
    params: &Value,
    saved: Option<&Saved>,
    store_dir: Option<&Path>,
    roots: &[PathBuf],
) -> Result<Value, (i32, String)> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "resources/read requires `uri`".to_owned()))?;

    let payload = match uri {
        "strikebrain://state" => offline_state_snapshot(saved, store_dir, roots),
        "strikebrain://commands/catalog" => catalog_resource(false, SafetyTier::ReadOnly),
        "strikebrain://indexes" => {
            let args = QueryLibraryArgs {
                operation: "index_status".to_owned(),
                query: None,
                folders: Vec::new(),
                kind: None,
                mode: None,
                sensitivity: None,
                limit: Some(50),
                path: None,
                folder_a: None,
                folder_b: None,
            };
            let cancel = AtomicBool::new(false);
            run_library_query(&args, roots, store_dir, saved, "offline_read_only", &cancel)
                .map_err(|e| (-32000, e))?
        }
        "strikebrain://smart-views" => {
            let views = saved.map_or(&[][..], |s| s.smart_views.as_slice());
            json!({
                "server_mode": "offline_read_only",
                "smart_views": views.iter().map(|sv| json!({
                    "id": sv.id,
                    "name": sv.name,
                    "query": sv.query,
                })).collect::<Vec<_>>(),
            })
        }
        "strikebrain://concepts" => {
            let concepts = saved.map_or(&[][..], |s| s.concepts.as_slice());
            json!({
                "server_mode": "offline_read_only",
                "concepts": concepts.iter().map(|c| json!({
                    "id": c.id,
                    "name": c.name,
                    "positives": c.positives.len(),
                    "negatives": c.negatives.len(),
                })).collect::<Vec<_>>(),
            })
        }
        "strikebrain://selection" => json!({
            "server_mode": "offline_read_only",
            "count": 0,
            "paths": [],
        }),
        "strikebrain://keymap" => json!({
            "server_mode": "offline_read_only",
            "note": "Start Strikebrain Viewer with MCP enabled to inspect live keymap overrides.",
            "shortcuts": [],
        }),
        other => {
            if let Some(cmd_id) = other.strip_prefix("strikebrain://commands/") {
                if CommandRegistry::global().get(cmd_id).is_none() {
                    return Err((-32002, format!("Unknown command resource: {other}")));
                }
                handle_describe_command(&[cmd_id.to_owned()], false, SafetyTier::ReadOnly)
            } else {
                return Err((-32002, format!("Unknown resource URI: {other}")));
            }
        }
    };

    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned());
    Ok(json!({
        "contents": [{
            "uri": uri,
            "mimeType": "application/json",
            "text": text,
        }]
    }))
}

fn handle_offline_tool_call(
    params: &Value,
    saved: Option<&Saved>,
    store_dir: Option<&Path>,
    roots: &[PathBuf],
) -> Result<Value, (i32, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "tools/call requires `name`".to_owned()))?;
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let response = match name {
        "search_commands" => match serde_json::from_value::<SearchCommandsArgs>(arguments) {
            Ok(args) => tool_success(&handle_search_commands(&args, false, SafetyTier::ReadOnly)),
            Err(err) => tool_error("invalid_params", err.to_string()),
        },
        "describe_command" => match serde_json::from_value::<DescribeCommandArgs>(arguments) {
            Ok(args) => tool_success(&handle_describe_command(
                &args.ids,
                false,
                SafetyTier::ReadOnly,
            )),
            Err(err) => tool_error("invalid_params", err.to_string()),
        },
        "get_app_state" => tool_success(&offline_state_snapshot(saved, store_dir, roots)),
        "query_library" => match serde_json::from_value::<QueryLibraryArgs>(arguments) {
            Ok(args) => {
                let cancel = AtomicBool::new(false);
                match run_library_query(
                    &args,
                    roots,
                    store_dir,
                    saved,
                    "offline_read_only",
                    &cancel,
                ) {
                    Ok(val) => tool_success(&val),
                    Err(err) => tool_error("query_failed", err),
                }
            }
            Err(err) => tool_error("invalid_params", err.to_string()),
        },
        "read_file_preview" => match serde_json::from_value::<ReadPreviewArgs>(arguments) {
            Ok(args) => {
                let cancel = AtomicBool::new(false);
                match handle_read_file_preview(&args, roots, &cancel) {
                    Ok(val) => tool_success(&val),
                    Err(err) => tool_error("preview_failed", err),
                }
            }
            Err(err) => tool_error("invalid_params", err.to_string()),
        },
        "execute_command" => {
            let Some(cmd_id) = arguments.get("id").and_then(Value::as_str) else {
                return Ok(tool_error(
                    "invalid_params",
                    "execute_command requires `id`",
                ));
            };
            let cmd_params = arguments
                .get("params")
                .cloned()
                .unwrap_or_else(|| json!({}));
            execute_offline_command(cmd_id, &cmd_params, saved, store_dir, roots)
        }
        "batch_commands" => tool_error(
            "gui_not_running",
            "batch_commands requires a running Strikebrain Viewer window with MCP enabled.",
        ),
        other => return Err((-32602, format!("Unknown tool: {other}"))),
    };

    Ok(response)
}

#[expect(
    clippy::too_many_lines,
    reason = "routes read-only offline-capable commands to index and metadata helpers"
)]
fn execute_offline_command(
    id: &str,
    params: &Value,
    saved: Option<&Saved>,
    store_dir: Option<&Path>,
    roots: &[PathBuf],
) -> Value {
    let Some(spec) = CommandRegistry::global().get(id) else {
        return tool_error("not_found", format!("Unknown command: {id}"));
    };
    if !spec.mcp_exposed || spec.safety_tier == SafetyTier::InteractiveOnly {
        return tool_error(
            "permission_denied",
            format!("Command '{id}' is interactive-only and cannot be invoked via MCP"),
        );
    }
    if !spec.offline_capable {
        return tool_error(
            "gui_not_running",
            format!(
                "Command '{id}' requires a running Strikebrain Viewer window with MCP enabled (View -> MCP Server… or STRIKEBRAIN_VIEWER_MCP=ui_control)."
            ),
        );
    }
    let cancel = AtomicBool::new(false);
    match id {
        "workspace.get_snapshot" => tool_success(&offline_state_snapshot(saved, store_dir, roots)),
        "workspace.list_folders" => tool_success(&json!({
            "server_mode": "offline_read_only",
            "folders": roots,
        })),
        "index.get_status" => {
            let args = QueryLibraryArgs {
                operation: "index_status".to_owned(),
                query: None,
                folders: Vec::new(),
                kind: None,
                mode: None,
                sensitivity: None,
                limit: Some(50),
                path: None,
                folder_a: None,
                folder_b: None,
            };
            match run_library_query(&args, roots, store_dir, saved, "offline_read_only", &cancel) {
                Ok(v) => tool_success(&v),
                Err(e) => tool_error("execution_failed", e),
            }
        }
        "index.list_issues" => {
            let path = params
                .get("path")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            let args = QueryLibraryArgs {
                operation: "index_issues".to_owned(),
                query: None,
                folders: Vec::new(),
                kind: None,
                mode: None,
                sensitivity: None,
                limit: Some(100),
                path,
                folder_a: None,
                folder_b: None,
            };
            match run_library_query(&args, roots, store_dir, saved, "offline_read_only", &cancel) {
                Ok(v) => tool_success(&v),
                Err(e) => tool_error("execution_failed", e),
            }
        }
        "search.list_smart_views" => {
            let args = QueryLibraryArgs {
                operation: "smart_views".to_owned(),
                query: None,
                folders: Vec::new(),
                kind: None,
                mode: None,
                sensitivity: None,
                limit: None,
                path: None,
                folder_a: None,
                folder_b: None,
            };
            match run_library_query(&args, roots, store_dir, saved, "offline_read_only", &cancel) {
                Ok(v) => tool_success(&v),
                Err(e) => tool_error("execution_failed", e),
            }
        }
        "search.list_concepts" => {
            let args = QueryLibraryArgs {
                operation: "concepts".to_owned(),
                query: None,
                folders: Vec::new(),
                kind: None,
                mode: None,
                sensitivity: None,
                limit: None,
                path: None,
                folder_a: None,
                folder_b: None,
            };
            match run_library_query(&args, roots, store_dir, saved, "offline_read_only", &cancel) {
                Ok(v) => tool_success(&v),
                Err(e) => tool_error("execution_failed", e),
            }
        }
        "inspector.get_metadata" => {
            let Some(raw_path) = params.get("path").and_then(Value::as_str) else {
                return tool_error(
                    "invalid_params",
                    "inspector.get_metadata requires `path` in offline mode",
                );
            };
            let target = match validate_workspace_path(Path::new(raw_path), roots, false) {
                Ok(p) => p,
                Err(e) => return tool_error(e.code(), e.to_string()),
            };
            match metadata::inspect_file(&target, &cancel) {
                Some(meta) => tool_success(&metadata_to_json(&meta)),
                None => tool_error("unavailable", "Could not read file metadata"),
            }
        }
        "search.query" => {
            let Some(query) = params
                .get("query")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                return tool_error("invalid_params", "search.query requires `query`");
            };
            let args = QueryLibraryArgs {
                operation: "hybrid_search".to_owned(),
                query: Some(query),
                folders: params
                    .get("folders")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default(),
                kind: params
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                mode: params
                    .get("mode")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                sensitivity: params
                    .get("sensitivity")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                limit: params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok()),
                path: None,
                folder_a: None,
                folder_b: None,
            };
            match run_library_query(&args, roots, store_dir, saved, "offline_read_only", &cancel) {
                Ok(v) => tool_success(&v),
                Err(e) => tool_error("execution_failed", e),
            }
        }
        "search.get_related" => {
            let Some(raw_path) = params.get("path").and_then(Value::as_str) else {
                return tool_error(
                    "invalid_params",
                    "search.get_related requires `path` in offline mode",
                );
            };
            let args = QueryLibraryArgs {
                operation: "related".to_owned(),
                query: None,
                folders: Vec::new(),
                kind: None,
                mode: None,
                sensitivity: None,
                limit: params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok()),
                path: Some(PathBuf::from(raw_path)),
                folder_a: None,
                folder_b: None,
            };
            match run_library_query(&args, roots, store_dir, saved, "offline_read_only", &cancel) {
                Ok(v) => tool_success(&v),
                Err(e) => tool_error("execution_failed", e),
            }
        }
        "storage.analyze_folder" => {
            let path = params
                .get("path")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            let args = QueryLibraryArgs {
                operation: "storage_summary".to_owned(),
                query: None,
                folders: Vec::new(),
                kind: None,
                mode: None,
                sensitivity: None,
                limit: Some(15),
                path,
                folder_a: None,
                folder_b: None,
            };
            match run_library_query(&args, roots, store_dir, saved, "offline_read_only", &cancel) {
                Ok(v) => tool_success(&v),
                Err(e) => tool_error("execution_failed", e),
            }
        }
        "storage.compare_folders" => {
            let folder_a = params
                .get("folder_a")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            let folder_b = params
                .get("folder_b")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            let args = QueryLibraryArgs {
                operation: "compare_folders".to_owned(),
                query: None,
                folders: Vec::new(),
                kind: None,
                mode: None,
                sensitivity: None,
                limit: Some(10),
                path: None,
                folder_a,
                folder_b,
            };
            match run_library_query(&args, roots, store_dir, saved, "offline_read_only", &cancel) {
                Ok(v) => tool_success(&v),
                Err(e) => tool_error("execution_failed", e),
            }
        }
        _ => tool_error(
            "gui_not_running",
            format!("Command '{id}' requires the running GUI window."),
        ),
    }
}
