use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::{App, AppContext as _, AsyncWindowContext, Context, Task, WeakEntity, Window};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::http::LoopbackMcpServer;
use super::processor::{
    DescribeCommandArgs, QueryLibraryArgs, ReadPreviewArgs, SearchCommandsArgs, catalog_resource,
    handle_describe_command, handle_read_file_preview, handle_search_commands, run_library_query,
};
use super::protocol::{
    JsonRpcRequest, JsonRpcResponse, initialize_result, resource_templates_list_result,
    resources_list_result, tool_error, tool_success, tools_list_result,
};
use crate::app::AppView;
use crate::commands::dispatch::{
    CommandCaller, CommandError, PreparedBackgroundCommand, PreparedBackgroundOutcome, execute,
    finalize_background_command, is_background_command, run_prepared_background_command,
    snapshot_live_saved, state_snapshot, try_prepare_background_command,
};
use crate::commands::keymap::KeymapState;
use crate::commands::registry::{CommandRegistry, SafetyTier};
use crate::persist::Saved;

const MAX_AUDIT_ENTRIES: usize = 50;
const REQUEST_DEADLINE: Duration = Duration::from_secs(25);
const MAX_BATCH_STEPS: usize = 25;
const MAX_BG_JOBS: usize = 4;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpAccessMode {
    #[default]
    Off,
    ReadOnly,
    UiControl,
    Full,
}

impl McpAccessMode {
    #[must_use]
    pub(crate) const fn is_off(self) -> bool {
        matches!(self, Self::Off)
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::ReadOnly => "read_only",
            Self::UiControl => "ui_control",
            Self::Full => "full",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::ReadOnly => "Read-Only",
            Self::UiControl => "UI Control",
            Self::Full => "UI + Organize",
        }
    }

    #[must_use]
    pub(crate) const fn max_tier(self) -> Option<SafetyTier> {
        match self {
            Self::Off => None,
            Self::ReadOnly => Some(SafetyTier::ReadOnly),
            Self::UiControl => Some(SafetyTier::UiNavigation),
            Self::Full => Some(SafetyTier::ReversibleFilesystem),
        }
    }

    #[must_use]
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var("STRIKEBRAIN_VIEWER_MCP").ok()?;
        match raw.trim().to_ascii_lowercase().as_str() {
            "0" | "off" | "false" => Some(Self::Off),
            "read_only" | "readonly" | "ro" => Some(Self::ReadOnly),
            "1" | "true" | "ui" | "ui_control" | "standard" => Some(Self::UiControl),
            "full" | "organize" => Some(Self::Full),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct McpAuditEntry {
    pub(crate) timestamp_secs: u64,
    pub(crate) method: String,
    pub(crate) target: String,
    pub(crate) ok: bool,
    pub(crate) detail: String,
}

struct PendingMcpRequest {
    request: JsonRpcRequest,
    reply: std::sync::mpsc::SyncSender<Option<JsonRpcResponse>>,
    cancel: Arc<AtomicBool>,
}

struct ActiveBgJobGuard(Arc<AtomicUsize>);

impl Drop for ActiveBgJobGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn try_acquire_bg_slot(counter: &Arc<AtomicUsize>) -> Option<ActiveBgJobGuard> {
    counter
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < MAX_BG_JOBS).then_some(n + 1)
        })
        .ok()
        .map(|_| ActiveBgJobGuard(Arc::clone(counter)))
}

struct BatchAsyncRequest {
    id: Value,
    steps: Vec<Value>,
    stop_on_error: bool,
    dry_run: bool,
    allowed_tier: SafetyTier,
}

enum BackgroundRpcJob {
    QueryLibrary {
        args: Box<QueryLibraryArgs>,
        roots: Vec<PathBuf>,
        store_dir: Option<PathBuf>,
        saved: Box<Saved>,
    },
    ReadFilePreview {
        args: ReadPreviewArgs,
        roots: Vec<PathBuf>,
    },
    Command {
        command_id: String,
        dry_run: bool,
        prepared: Box<PreparedBackgroundCommand>,
    },
}

enum BackgroundRpcWork {
    QueryLibrary {
        operation: String,
        result: Result<Value, String>,
    },
    ReadFilePreview {
        target: String,
        result: Result<Value, String>,
    },
    Command {
        command_id: String,
        dry_run: bool,
        result: Result<PreparedBackgroundOutcome, CommandError>,
    },
}

enum LiveRpcDispatch {
    Immediate(Option<JsonRpcResponse>),
    Background {
        id: Value,
        job: Box<BackgroundRpcJob>,
    },
    BatchAsync(BatchAsyncRequest),
}

enum ToolCallOutcome {
    Immediate(Value),
    Background(Box<BackgroundRpcJob>),
    BatchAsync {
        steps: Vec<Value>,
        stop_on_error: bool,
        dry_run: bool,
        allowed_tier: SafetyTier,
    },
}

pub(crate) struct McpHost {
    mode: McpAccessMode,
    server: Option<LoopbackMcpServer>,
    pump_task: Option<Task<()>>,
    audit: VecDeque<McpAuditEntry>,
    instance_path: Option<PathBuf>,
    last_error: Option<String>,
    active_cancels: Arc<Mutex<Vec<Weak<AtomicBool>>>>,
    active_bg_jobs: Arc<AtomicUsize>,
}

impl std::fmt::Debug for McpHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpHost")
            .field("mode", &self.mode)
            .field("listening", &self.server.is_some())
            .field("audit_len", &self.audit.len())
            .finish_non_exhaustive()
    }
}

impl McpHost {
    #[must_use]
    pub(crate) fn new(instance_path: Option<PathBuf>) -> Self {
        Self {
            mode: McpAccessMode::Off,
            server: None,
            pump_task: None,
            audit: VecDeque::with_capacity(MAX_AUDIT_ENTRIES),
            instance_path,
            last_error: None,
            active_cancels: Arc::new(Mutex::new(Vec::new())),
            active_bg_jobs: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[must_use]
    pub(crate) const fn mode(&self) -> McpAccessMode {
        self.mode
    }

    #[must_use]
    pub(crate) fn port(&self) -> Option<u16> {
        self.server.as_ref().map(LoopbackMcpServer::port)
    }

    #[must_use]
    pub(crate) fn endpoint_url(&self) -> Option<String> {
        self.server.as_ref().map(LoopbackMcpServer::endpoint_url)
    }

    #[must_use]
    pub(crate) fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    #[must_use]
    pub(crate) fn audit_entries(&self) -> &VecDeque<McpAuditEntry> {
        &self.audit
    }

    pub(crate) fn record_audit(&mut self, method: &str, target: &str, ok: bool, detail: String) {
        if self.audit.len() >= MAX_AUDIT_ENTRIES {
            let _dropped = self.audit.pop_front();
        }
        let timestamp_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.audit.push_back(McpAuditEntry {
            timestamp_secs,
            method: method.to_owned(),
            target: target.to_owned(),
            ok,
            detail,
        });
    }

    #[expect(
        clippy::too_many_lines,
        reason = "wires bounded RPC channel, cancellation tracking, and off-thread pump task for the loopback server"
    )]
    pub(crate) fn set_mode(
        &mut self,
        mode: McpAccessMode,
        window: &mut Window,
        cx: &mut Context<AppView>,
    ) {
        self.mode = mode;
        self.last_error = None;
        if mode == McpAccessMode::Off {
            self.stop();
            return;
        }
        if let Some(ref server) = self.server {
            server.update_mode_file(mode.as_str());
            return;
        }

        let (tx, mut rx) = mpsc::channel::<PendingMcpRequest>(16);
        let shared_tx = Arc::new(Mutex::new(tx));
        let cancels_for_handler = Arc::clone(&self.active_cancels);
        let handler = Arc::new(move |request: JsonRpcRequest| -> Option<JsonRpcResponse> {
            let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
            let req_id = request.id.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            if let Ok(mut list) = cancels_for_handler.lock() {
                list.retain(|w| w.strong_count() > 0);
                list.push(Arc::downgrade(&cancel));
            }
            let sent = {
                let Ok(mut sender) = shared_tx.lock() else {
                    return req_id.map(|id| {
                        JsonRpcResponse::err(id, -32603, "MCP bridge lock poisoned", None)
                    });
                };
                sender.try_send(PendingMcpRequest {
                    request,
                    reply: reply_tx,
                    cancel: Arc::clone(&cancel),
                })
            };
            if sent.is_err() {
                return req_id.map(|id| {
                    JsonRpcResponse::err(
                        id,
                        -32000,
                        "MCP request queue is full; retry shortly",
                        None,
                    )
                });
            }
            if let Ok(resp) = reply_rx.recv_timeout(REQUEST_DEADLINE) {
                resp
            } else {
                cancel.store(true, Ordering::Relaxed);
                req_id.map(|id| {
                    JsonRpcResponse::err(
                        id,
                        -32001,
                        "Timed out waiting for application response",
                        None,
                    )
                })
            }
        });

        let bg_jobs_for_pump = Arc::clone(&self.active_bg_jobs);
        match LoopbackMcpServer::start(
            self.instance_path.clone(),
            mode.as_str().to_owned(),
            handler,
        ) {
            Ok(server) => {
                self.server = Some(server);
                self.pump_task = Some(cx.spawn_in(window, async move |this, cx| {
                    while let Some(pending) = rx.next().await {
                        if pending.cancel.load(Ordering::Relaxed) {
                            continue;
                        }
                        let dispatched = this.update_in(cx, |app, window, cx| {
                            dispatch_live_rpc(app, pending.request, window, cx)
                        });
                        match dispatched {
                            Ok(LiveRpcDispatch::Immediate(reply)) => {
                                let _sent = pending.reply.send(reply);
                            }
                            Ok(LiveRpcDispatch::Background { id, job }) => {
                                let Some(slot) = try_acquire_bg_slot(&bg_jobs_for_pump) else {
                                    let _sent = pending.reply.send(Some(JsonRpcResponse::err(
                                        id,
                                        -32000,
                                        "Too many concurrent background MCP queries; retry shortly",
                                        None,
                                    )));
                                    continue;
                                };
                                let this_bg = this.clone();
                                let cancel = pending.cancel;
                                let reply_tx = pending.reply;
                                cx.spawn(async move |cx| {
                                    let _slot = slot;
                                    let cancel_bg = Arc::clone(&cancel);
                                    let work = cx
                                        .background_spawn(async move {
                                            run_background_rpc_job(*job, &cancel_bg)
                                        })
                                        .await;
                                    if cancel.load(Ordering::Relaxed) {
                                        return;
                                    }
                                    let response = this_bg
                                        .update_in(cx, |app, _window, cx| {
                                            finish_background_rpc_job(app, id, work, cx)
                                        })
                                        .ok();
                                    let _sent = reply_tx.send(response);
                                })
                                .detach();
                            }
                            Ok(LiveRpcDispatch::BatchAsync(batch)) => {
                                let Some(slot) = try_acquire_bg_slot(&bg_jobs_for_pump) else {
                                    let _sent = pending.reply.send(Some(JsonRpcResponse::err(
                                        batch.id,
                                        -32000,
                                        "Too many concurrent background MCP queries; retry shortly",
                                        None,
                                    )));
                                    continue;
                                };
                                let this_bg = this.clone();
                                let cancel = pending.cancel;
                                let reply_tx = pending.reply;
                                cx.spawn(async move |cx| {
                                    let _slot = slot;
                                    if let Some(resp) =
                                        run_async_batch(this_bg, cx, batch, cancel).await
                                    {
                                        let _sent = reply_tx.send(Some(resp));
                                    }
                                })
                                .detach();
                            }
                            Err(_) => {
                                let _sent = pending.reply.send(None);
                                break;
                            }
                        }
                    }
                    let _told = this.update(cx, AppView::mcp_server_ended);
                }));
            }
            Err(err) => {
                self.mode = McpAccessMode::Off;
                self.last_error = Some(err.to_string());
            }
        }
    }

    pub(crate) fn server_ended(&mut self) {
        self.server = None;
        self.mode = McpAccessMode::Off;
        self.last_error = Some("The server stopped".to_owned());
    }

    pub(crate) fn stop(&mut self) {
        if let Ok(mut list) = self.active_cancels.lock() {
            for weak in list.drain(..) {
                if let Some(flag) = weak.upgrade() {
                    flag.store(true, Ordering::Relaxed);
                }
            }
        }
        self.pump_task = None;
        if let Some(mut server) = self.server.take() {
            server.shutdown();
        }
    }

    #[must_use]
    pub(crate) fn status_json(&self) -> Value {
        json!({
            "mode": self.mode.as_str(),
            "listening": self.server.is_some(),
            "port": self.port(),
            "endpoint": self.endpoint_url(),
            "last_error": self.last_error,
            "recent_audit": self.audit.iter().rev().take(20).cloned().collect::<Vec<_>>(),
        })
    }
}

impl Drop for McpHost {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_background_rpc_job(job: BackgroundRpcJob, cancel: &AtomicBool) -> BackgroundRpcWork {
    match job {
        BackgroundRpcJob::QueryLibrary {
            args,
            roots,
            store_dir,
            saved,
        } => {
            let operation = args.operation.clone();
            let result = run_library_query(
                &args,
                &roots,
                store_dir.as_deref(),
                Some(&saved),
                "live_gui",
                cancel,
            );
            BackgroundRpcWork::QueryLibrary { operation, result }
        }
        BackgroundRpcJob::ReadFilePreview { args, roots } => {
            let target = args.path.display().to_string();
            let result = handle_read_file_preview(&args, &roots, cancel);
            BackgroundRpcWork::ReadFilePreview { target, result }
        }
        BackgroundRpcJob::Command {
            command_id,
            dry_run,
            prepared,
        } => {
            let result = run_prepared_background_command(*prepared, cancel);
            BackgroundRpcWork::Command {
                command_id,
                dry_run,
                result,
            }
        }
    }
}

fn finish_background_rpc_job(
    app: &mut AppView,
    id: Value,
    work: BackgroundRpcWork,
    cx: &mut Context<AppView>,
) -> JsonRpcResponse {
    let payload = match work {
        BackgroundRpcWork::QueryLibrary { operation, result } => match result {
            Ok(val) => {
                app.record_mcp_audit("tools/call", "query_library", true, operation, cx);
                tool_success(&val)
            }
            Err(err) => {
                app.record_mcp_audit("tools/call", "query_library", false, err.clone(), cx);
                tool_error("query_failed", err)
            }
        },
        BackgroundRpcWork::ReadFilePreview { target, result } => match result {
            Ok(val) => {
                app.record_mcp_audit("tools/call", "read_file_preview", true, target, cx);
                tool_success(&val)
            }
            Err(err) => {
                app.record_mcp_audit("tools/call", "read_file_preview", false, err.clone(), cx);
                tool_error("preview_failed", err)
            }
        },
        BackgroundRpcWork::Command {
            command_id,
            dry_run,
            result,
        } => match result {
            Ok(out) => {
                let Some(current_tier) = app.mcp_mode().max_tier() else {
                    let msg = "MCP server is disabled".to_owned();
                    app.record_mcp_audit("execute_command", &command_id, false, msg.clone(), cx);
                    return JsonRpcResponse::ok(id, tool_error("permission_denied", msg));
                };
                if out.requires_ui_navigation() && current_tier < SafetyTier::UiNavigation {
                    let msg =
                        "Access tier downgraded below 'ui_navigation' before applying stage update"
                            .to_owned();
                    app.record_mcp_audit("execute_command", &command_id, false, msg.clone(), cx);
                    return JsonRpcResponse::ok(id, tool_error("permission_denied", msg));
                }
                let outcome = finalize_background_command(app, out, cx);
                app.record_mcp_audit(
                    "execute_command",
                    &command_id,
                    true,
                    if dry_run {
                        "dry_run".to_owned()
                    } else {
                        "ok".to_owned()
                    },
                    cx,
                );
                let val = serde_json::to_value(outcome).unwrap_or_else(|_| json!({"ok": true}));
                tool_success(&val)
            }
            Err(err) => {
                app.record_mcp_audit("execute_command", &command_id, false, err.to_string(), cx);
                tool_error(err.code(), err.to_string())
            }
        },
    };
    JsonRpcResponse::ok(id, payload)
}

enum BatchStepDispatch {
    Done(Value),
    Failed { code: &'static str, message: String },
    Background(Box<PreparedBackgroundCommand>),
}

#[expect(
    clippy::too_many_lines,
    reason = "sequentially orchestrates mixed UI and background batch steps with cancellation and stop-on-error semantics"
)]
async fn run_async_batch(
    this: WeakEntity<AppView>,
    cx: &mut AsyncWindowContext,
    batch: BatchAsyncRequest,
    cancel: Arc<AtomicBool>,
) -> Option<JsonRpcResponse> {
    let mut results = Vec::with_capacity(batch.steps.len());
    let mut all_ok = true;

    for (ix, step) in batch.steps.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let Some(cmd_id) = step.get("id").and_then(Value::as_str) else {
            all_ok = false;
            results.push(json!({ "step": ix, "ok": false, "error": "missing id" }));
            if batch.stop_on_error {
                break;
            }
            continue;
        };
        let cmd_params = step.get("params").cloned().unwrap_or_else(|| json!({}));
        let Ok(step_dispatch) = this.update_in(cx, |app, window, cx| {
            let Some(current_tier) = app.mcp_mode().max_tier() else {
                return BatchStepDispatch::Failed {
                    code: "permission_denied",
                    message: "MCP server is disabled".to_owned(),
                };
            };
            let caller = CommandCaller::Mcp {
                max_tier: current_tier.min(batch.allowed_tier),
                dry_run: batch.dry_run,
            };
            if is_background_command(cmd_id) {
                match try_prepare_background_command(app, cmd_id, cmd_params, caller, cx) {
                    Ok(Some(prepared)) => BatchStepDispatch::Background(Box::new(prepared)),
                    Ok(None) => BatchStepDispatch::Failed {
                        code: "execution_failed",
                        message: "Command did not prepare a background task".to_owned(),
                    },
                    Err(err) => BatchStepDispatch::Failed {
                        code: err.code(),
                        message: err.to_string(),
                    },
                }
            } else {
                match execute(app, cmd_id, cmd_params, caller, window, cx) {
                    Ok(outcome) => BatchStepDispatch::Done(outcome.result),
                    Err(err) => BatchStepDispatch::Failed {
                        code: err.code(),
                        message: err.to_string(),
                    },
                }
            }
        }) else {
            return None;
        };

        match step_dispatch {
            BatchStepDispatch::Done(res) => {
                results.push(json!({
                    "step": ix,
                    "id": cmd_id,
                    "ok": true,
                    "result": res,
                }));
            }
            BatchStepDispatch::Failed { code, message } => {
                all_ok = false;
                results.push(json!({
                    "step": ix,
                    "id": cmd_id,
                    "ok": false,
                    "error": { "code": code, "message": message },
                }));
                if batch.stop_on_error {
                    break;
                }
            }
            BatchStepDispatch::Background(prepared) => {
                let cancel_step = Arc::clone(&cancel);
                let bg_result = cx
                    .background_spawn(async move {
                        run_prepared_background_command(*prepared, &cancel_step)
                    })
                    .await;
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                match bg_result {
                    Ok(out) => {
                        let Ok(step_outcome) = this.update_in(cx, |app, _window, cx| {
                            let Some(current_tier) = app.mcp_mode().max_tier() else {
                                return Err((
                                    "permission_denied",
                                    "MCP server is disabled".to_owned(),
                                ));
                            };
                            if out.requires_ui_navigation()
                                && current_tier < SafetyTier::UiNavigation
                            {
                                return Err((
                                    "permission_denied",
                                    "Access tier downgraded below 'ui_navigation' before applying stage update"
                                        .to_owned(),
                                ));
                            }
                            Ok(finalize_background_command(app, out, cx))
                        }) else {
                            return None;
                        };
                        match step_outcome {
                            Ok(outcome) => {
                                results.push(json!({
                                    "step": ix,
                                    "id": cmd_id,
                                    "ok": true,
                                    "result": outcome.result,
                                }));
                            }
                            Err((code, message)) => {
                                all_ok = false;
                                results.push(json!({
                                    "step": ix,
                                    "id": cmd_id,
                                    "ok": false,
                                    "error": { "code": code, "message": message },
                                }));
                                if batch.stop_on_error {
                                    break;
                                }
                            }
                        }
                    }
                    Err(err) => {
                        all_ok = false;
                        results.push(json!({
                            "step": ix,
                            "id": cmd_id,
                            "ok": false,
                            "error": { "code": err.code(), "message": err.to_string() },
                        }));
                        if batch.stop_on_error {
                            break;
                        }
                    }
                }
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return None;
    }

    let step_count = batch.steps.len();
    this.update_in(cx, |app, _window, cx| {
        app.record_mcp_audit(
            "batch_commands",
            &format!("{step_count} steps"),
            all_ok,
            format!("completed {}", results.len()),
            cx,
        );
        let payload = tool_success(&json!({
            "ok": all_ok,
            "dry_run": batch.dry_run,
            "completed_steps": results.len(),
            "steps": results,
            "state_delta": state_snapshot(
                app,
                cx,
                Some(&["stage".to_owned(), "filter".to_owned(), "selection".to_owned()]),
            ),
        }));
        JsonRpcResponse::ok(batch.id, payload)
    })
    .ok()
}

fn dispatch_live_rpc(
    app: &mut AppView,
    req: JsonRpcRequest,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> LiveRpcDispatch {
    if req.jsonrpc != "2.0" {
        return LiveRpcDispatch::Immediate(req.id.map(|id| {
            JsonRpcResponse::err(
                id,
                -32600,
                "Invalid jsonrpc version (expected \"2.0\")",
                None,
            )
        }));
    }
    if req.method.starts_with("notifications/") || req.id.is_none() {
        return LiveRpcDispatch::Immediate(None);
    }
    let id = req.id.unwrap_or(Value::Null);
    let Some(allowed_tier) = app.mcp_mode().max_tier() else {
        return LiveRpcDispatch::Immediate(Some(JsonRpcResponse::err(
            id,
            -32002,
            "MCP server is disabled",
            None,
        )));
    };

    if req.method == "tools/call" {
        return match handle_live_tool_call(app, &req.params, allowed_tier, window, cx) {
            Ok(ToolCallOutcome::Immediate(val)) => {
                LiveRpcDispatch::Immediate(Some(JsonRpcResponse::ok(id, val)))
            }
            Ok(ToolCallOutcome::Background(job)) => LiveRpcDispatch::Background { id, job },
            Ok(ToolCallOutcome::BatchAsync {
                steps,
                stop_on_error,
                dry_run,
                allowed_tier,
            }) => LiveRpcDispatch::BatchAsync(BatchAsyncRequest {
                id,
                steps,
                stop_on_error,
                dry_run,
                allowed_tier,
            }),
            Err((code, msg)) => {
                LiveRpcDispatch::Immediate(Some(JsonRpcResponse::err(id, code, msg, None)))
            }
        };
    }

    let result = match req.method.as_str() {
        "initialize" => {
            let requested = req.params.get("protocolVersion").and_then(Value::as_str);
            Ok(initialize_result(requested, app.mcp_mode().as_str()))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools_list_result()),
        "resources/list" => Ok(resources_list_result()),
        "resources/templates/list" => Ok(resource_templates_list_result()),
        "resources/read" => handle_live_resource(app, &req.params, allowed_tier, cx),
        other => Err((-32601, format!("Method not found: {other}"))),
    };

    let resp = match result {
        Ok(val) => JsonRpcResponse::ok(id, val),
        Err((code, msg)) => JsonRpcResponse::err(id, code, msg, None),
    };
    LiveRpcDispatch::Immediate(Some(resp))
}

fn handle_live_resource(
    app: &AppView,
    params: &Value,
    allowed_tier: SafetyTier,
    cx: &App,
) -> Result<Value, (i32, String)> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "resources/read requires `uri`".to_owned()))?;

    let payload = match uri {
        "strikebrain://state" => state_snapshot(app, cx, None),
        "strikebrain://commands/catalog" => catalog_resource(true, allowed_tier),
        "strikebrain://indexes" => state_snapshot(app, cx, Some(&["indexes".to_owned()])),
        "strikebrain://smart-views" => {
            let views = app.state().read(cx).smart_views();
            json!({ "smart_views": views.iter().map(|sv| json!({"id": sv.id, "name": sv.name, "query": sv.query})).collect::<Vec<_>>() })
        }
        "strikebrain://concepts" => {
            let concepts = app.state().read(cx).concepts();
            json!({ "concepts": concepts.iter().map(|c| json!({"id": c.id, "name": c.name, "positives": c.positives.len(), "negatives": c.negatives.len()})).collect::<Vec<_>>() })
        }
        "strikebrain://selection" => state_snapshot(app, cx, Some(&["selection".to_owned()])),
        "strikebrain://keymap" => {
            let rows = if cx.has_global::<KeymapState>() {
                cx.global::<KeymapState>().effective_shortcuts()
            } else {
                Vec::new()
            };
            json!({ "shortcuts": rows })
        }
        other => {
            if let Some(cmd_id) = other.strip_prefix("strikebrain://commands/") {
                if CommandRegistry::global().get(cmd_id).is_none() {
                    return Err((-32002, format!("Unknown command resource: {other}")));
                }
                handle_describe_command(&[cmd_id.to_owned()], true, allowed_tier)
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

#[expect(
    clippy::too_many_lines,
    reason = "routes the seven MCP core tools with uniform audit logging and off-thread handoff for blocking I/O"
)]
fn handle_live_tool_call(
    app: &mut AppView,
    params: &Value,
    allowed_tier: SafetyTier,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> Result<ToolCallOutcome, (i32, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "tools/call requires `name`".to_owned()))?;
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let outcome = match name {
        "search_commands" => match serde_json::from_value::<SearchCommandsArgs>(arguments) {
            Ok(args) => {
                let res = handle_search_commands(&args, true, allowed_tier);
                app.record_mcp_audit("tools/call", "search_commands", true, args.query, cx);
                ToolCallOutcome::Immediate(tool_success(&res))
            }
            Err(err) => ToolCallOutcome::Immediate(tool_error("invalid_params", err.to_string())),
        },
        "describe_command" => match serde_json::from_value::<DescribeCommandArgs>(arguments) {
            Ok(args) => {
                let res = handle_describe_command(&args.ids, true, allowed_tier);
                app.record_mcp_audit(
                    "tools/call",
                    "describe_command",
                    true,
                    args.ids.join(", "),
                    cx,
                );
                ToolCallOutcome::Immediate(tool_success(&res))
            }
            Err(err) => ToolCallOutcome::Immediate(tool_error("invalid_params", err.to_string())),
        },
        "get_app_state" => {
            let sections: Option<Vec<String>> = arguments
                .get("sections")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            let snap = state_snapshot(app, cx, sections.as_deref());
            app.record_mcp_audit(
                "tools/call",
                "get_app_state",
                true,
                "snapshot".to_owned(),
                cx,
            );
            ToolCallOutcome::Immediate(tool_success(&snap))
        }
        "query_library" => match serde_json::from_value::<QueryLibraryArgs>(arguments) {
            Ok(args) => {
                let roots = app.state().read(cx).open_folder_roots();
                let store_dir = app.explorer_entity().read(cx).search_store();
                let saved = Box::new(snapshot_live_saved(app, cx));
                ToolCallOutcome::Background(Box::new(BackgroundRpcJob::QueryLibrary {
                    args: Box::new(args),
                    roots,
                    store_dir,
                    saved,
                }))
            }
            Err(err) => ToolCallOutcome::Immediate(tool_error("invalid_params", err.to_string())),
        },
        "read_file_preview" => match serde_json::from_value::<ReadPreviewArgs>(arguments) {
            Ok(args) => {
                let roots = app.state().read(cx).open_folder_roots();
                ToolCallOutcome::Background(Box::new(BackgroundRpcJob::ReadFilePreview {
                    args,
                    roots,
                }))
            }
            Err(err) => ToolCallOutcome::Immediate(tool_error("invalid_params", err.to_string())),
        },
        "execute_command" => {
            let Some(cmd_id) = arguments
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                return Ok(ToolCallOutcome::Immediate(tool_error(
                    "invalid_params",
                    "execute_command requires `id`",
                )));
            };
            let cmd_params = arguments
                .get("params")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let dry_run = arguments
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let caller = CommandCaller::Mcp {
                max_tier: allowed_tier,
                dry_run,
            };
            if is_background_command(&cmd_id) {
                match try_prepare_background_command(app, &cmd_id, cmd_params, caller, cx) {
                    Ok(Some(prepared)) => {
                        ToolCallOutcome::Background(Box::new(BackgroundRpcJob::Command {
                            command_id: cmd_id,
                            dry_run,
                            prepared: Box::new(prepared),
                        }))
                    }
                    Ok(None) => ToolCallOutcome::Immediate(tool_error(
                        "execution_failed",
                        "Command did not prepare a background task",
                    )),
                    Err(err) => {
                        app.record_mcp_audit(
                            "execute_command",
                            &cmd_id,
                            false,
                            err.to_string(),
                            cx,
                        );
                        ToolCallOutcome::Immediate(tool_error(err.code(), err.to_string()))
                    }
                }
            } else {
                match execute(app, &cmd_id, cmd_params, caller, window, cx) {
                    Ok(outcome) => {
                        app.record_mcp_audit(
                            "execute_command",
                            &cmd_id,
                            true,
                            if dry_run {
                                "dry_run".to_owned()
                            } else {
                                "ok".to_owned()
                            },
                            cx,
                        );
                        let val =
                            serde_json::to_value(outcome).unwrap_or_else(|_| json!({"ok": true}));
                        ToolCallOutcome::Immediate(tool_success(&val))
                    }
                    Err(err) => {
                        app.record_mcp_audit(
                            "execute_command",
                            &cmd_id,
                            false,
                            err.to_string(),
                            cx,
                        );
                        ToolCallOutcome::Immediate(tool_error(err.code(), err.to_string()))
                    }
                }
            }
        }
        "batch_commands" => {
            let stop_on_error = arguments
                .get("stop_on_error")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let dry_run = arguments
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let Some(steps) = arguments.get("steps").and_then(Value::as_array) else {
                return Ok(ToolCallOutcome::Immediate(tool_error(
                    "invalid_params",
                    "batch_commands requires `steps` array",
                )));
            };
            if steps.is_empty() || steps.len() > MAX_BATCH_STEPS {
                return Ok(ToolCallOutcome::Immediate(tool_error(
                    "invalid_params",
                    format!("batch_commands requires 1..={MAX_BATCH_STEPS} steps"),
                )));
            }
            let has_bg_step = steps.iter().any(|s| {
                s.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(is_background_command)
            });
            if has_bg_step {
                return Ok(ToolCallOutcome::BatchAsync {
                    steps: steps.clone(),
                    stop_on_error,
                    dry_run,
                    allowed_tier,
                });
            }
            let mut results = Vec::with_capacity(steps.len());
            let mut all_ok = true;
            for (ix, step) in steps.iter().enumerate() {
                let Some(cmd_id) = step.get("id").and_then(Value::as_str) else {
                    all_ok = false;
                    results.push(json!({ "step": ix, "ok": false, "error": "missing id" }));
                    if stop_on_error {
                        break;
                    }
                    continue;
                };
                let cmd_params = step.get("params").cloned().unwrap_or_else(|| json!({}));
                match execute(
                    app,
                    cmd_id,
                    cmd_params,
                    CommandCaller::Mcp {
                        max_tier: allowed_tier,
                        dry_run,
                    },
                    window,
                    cx,
                ) {
                    Ok(outcome) => {
                        results.push(json!({
                            "step": ix,
                            "id": cmd_id,
                            "ok": true,
                            "result": outcome.result,
                        }));
                    }
                    Err(err) => {
                        all_ok = false;
                        results.push(json!({
                            "step": ix,
                            "id": cmd_id,
                            "ok": false,
                            "error": { "code": err.code(), "message": err.to_string() },
                        }));
                        if stop_on_error {
                            break;
                        }
                    }
                }
            }
            app.record_mcp_audit(
                "batch_commands",
                &format!("{} steps", steps.len()),
                all_ok,
                format!("completed {}", results.len()),
                cx,
            );
            ToolCallOutcome::Immediate(tool_success(&json!({
                "ok": all_ok,
                "dry_run": dry_run,
                "completed_steps": results.len(),
                "steps": results,
                "state_delta": state_snapshot(app, cx, Some(&["stage".to_owned(), "filter".to_owned(), "selection".to_owned()])),
            })))
        }
        other => return Err((-32602, format!("Unknown tool: {other}"))),
    };

    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use gpui_kit::{AppContext as _, TestAppContext};
    use serde_json::json;

    use super::{BackgroundRpcWork, McpAccessMode, finish_background_rpc_job};
    use crate::commands::dispatch::{
        CommandCaller, run_prepared_background_command, try_prepare_background_command,
    };
    use crate::commands::registry::SafetyTier;
    use crate::testing::{Indexed, along};
    use crate::{FolderLayout, StageView};

    #[gpui_kit::test]
    fn background_command_finalization_respects_live_tier_downgrade(cx: &mut TestAppContext) {
        let indexed = Indexed::new(&[("note.txt", along(0, 1, 1.0))]);
        let (handle, view) = indexed.open(cx, FolderLayout::Gallery);

        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |app, cx| {
                app.set_mcp_mode(McpAccessMode::UiControl, window, cx);
            });
        })
        .unwrap();

        let prepared = cx
            .update_window(handle, |_, _, cx| {
                view.update(cx, |app, cx| {
                    try_prepare_background_command(
                        app,
                        "search.query",
                        json!({ "query": "note", "open_in_stage": true }),
                        CommandCaller::Mcp {
                            max_tier: SafetyTier::UiNavigation,
                            dry_run: false,
                        },
                        cx,
                    )
                })
            })
            .unwrap()
            .unwrap()
            .expect("search.query prepares background work");

        let stop = Arc::new(AtomicBool::new(false));
        let out = run_prepared_background_command(prepared, &stop).unwrap();
        assert!(out.requires_ui_navigation());

        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |app, cx| {
                app.set_mcp_mode(McpAccessMode::ReadOnly, window, cx);
            });
        })
        .unwrap();

        let resp = cx
            .update_window(handle, |_, _, cx| {
                view.update(cx, |app, cx| {
                    finish_background_rpc_job(
                        app,
                        json!(1),
                        BackgroundRpcWork::Command {
                            command_id: "search.query".to_owned(),
                            dry_run: false,
                            result: Ok(out),
                        },
                        cx,
                    )
                })
            })
            .unwrap();

        let payload = resp.result.expect("JSON-RPC tool error result");
        assert_eq!(payload["isError"], true);
        assert_eq!(
            payload["structuredContent"]["error"]["code"],
            "permission_denied"
        );
        let stage_view = cx.read_entity(&view, |app, cx| app.state().read(cx).stage_view());
        assert_ne!(stage_view, StageView::Search);

        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |app, cx| {
                app.set_mcp_mode(McpAccessMode::Off, window, cx);
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_server_that_ends_by_itself_turns_off_and_says_so(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let indexed = Indexed::new(&[("note.txt", along(0, 1, 1.0))]);
        let (handle, view) = indexed.open(cx, FolderLayout::Gallery);
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |app, cx| {
                app.set_mcp_mode(McpAccessMode::ReadOnly, window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.read_entity(&view, |app, _| {
            app.mcp_host().server.as_ref().unwrap().end_for_test();
        });
        cx.run_until_parked();
        cx.read_entity(&view, |app, _| {
            assert_eq!(app.mcp_mode(), McpAccessMode::Off);
            assert_eq!(app.mcp_port(), None);
            assert!(app.mcp_host().last_error().is_some());
        });
    }
}
