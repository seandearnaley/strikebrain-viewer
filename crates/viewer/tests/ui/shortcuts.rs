use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::sync::mpsc;
use std::thread;

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, TestAppContext};
use serde_json::{Value, json};
use viewer::keys::{OpenKeyboardShortcuts, OpenMcpControlCenter};
use viewer::{AppState, FolderLayout, Launch, McpAccessMode, Session, StateStore, TrashBackend};

use crate::{
    click, clipboard, dispatch, folder, open_app, open_app_with_session, press, read, until,
};

fn has_element(cx: &mut TestAppContext, handle: AnyWindowHandle, id: &'static str) -> bool {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.try_find(id).is_some()
    })
    .expect("check element")
}

async fn post_mcp(
    cx: &mut TestAppContext,
    port: u16,
    token: Option<&str>,
    origin: Option<&str>,
    body: String,
) -> (u16, String) {
    let token = token.map(str::to_owned);
    let origin = origin.map(str::to_owned);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .http_status_as_error(false)
            .build()
            .new_agent();
        let url = format!("http://127.0.0.1:{port}/mcp");
        let mut req = agent.post(&url).header("Content-Type", "application/json");
        if let Some(tok) = token {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        }
        if let Some(orig) = origin {
            req = req.header("Origin", &orig);
        }
        let mut resp = req.send(&body).expect("send local HTTP request");
        let status = resp.status().as_u16();
        let text = resp.body_mut().read_to_string().unwrap_or_default();
        let _sent = tx.send((status, text));
    });

    let mut result = None;
    until(cx, "MCP HTTP response", |_| {
        if let Ok(val) = rx.try_recv() {
            result = Some(val);
            true
        } else {
            false
        }
    })
    .await;
    result.expect("received HTTP response")
}

async fn rpc_call(
    cx: &mut TestAppContext,
    port: u16,
    token: &str,
    method: &str,
    params: Value,
) -> Value {
    let body = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    }))
    .expect("serialize JSON-RPC request");
    let (status, text) = post_mcp(cx, port, Some(token), None, body).await;
    assert_eq!(status, 200, "unexpected status {status}: {text}");
    serde_json::from_str(&text).expect("valid JSON-RPC response")
}

#[gpui_kit::test]
fn shortcuts_dialog_opens_switches_tabs_and_closes(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "a")]);
    let (handle, _) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));

    dispatch(cx, handle, OpenKeyboardShortcuts);
    assert!(has_element(cx, handle, "shortcuts-dialog"));

    click(cx, handle, "shortcuts-tab-bound");
    click(cx, handle, "shortcuts-tab-unbound");
    click(cx, handle, "shortcuts-tab-modified");
    click(cx, handle, "shortcuts-tab-all");
    click(cx, handle, "shortcuts-close");
    assert!(!has_element(cx, handle, "shortcuts-dialog"));
}

#[gpui_kit::test]
fn mcp_dialog_toggles_server_copies_config_and_keeps_default_bar_quiet(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "a")]);
    let inst_dir = tempfile::tempdir().unwrap();
    let session = Session {
        mcp_instance_path: Some(inst_dir.path().join("mcp-instance.json")),
        ..Session::default()
    };
    let (handle, view) =
        open_app_with_session(cx, Launch::Folders(vec![dir.path().to_owned()]), session);

    assert_eq!(cx.update(|cx| view.read(cx).mcp_mode()), McpAccessMode::Off);
    assert!(!has_element(cx, handle, "mcp-status-pill"));

    dispatch(cx, handle, OpenMcpControlCenter);
    assert!(has_element(cx, handle, "mcp-dialog"));

    click(cx, handle, "mcp-mode-ui");
    assert_eq!(
        cx.update(|cx| view.read(cx).mcp_mode()),
        McpAccessMode::UiControl
    );
    assert!(cx.update(|cx| view.read(cx).mcp_port().is_some()));
    assert!(has_element(cx, handle, "mcp-status-pill"));

    click(cx, handle, "mcp-copy-config");
    let copied = clipboard(cx).expect("clipboard holds client config JSON");
    let parsed: Value = serde_json::from_str(&copied).expect("valid JSON snippet");
    assert_eq!(
        parsed["mcpServers"]["strikebrain-viewer"]["args"],
        json!(["mcp"])
    );

    click(cx, handle, "mcp-mode-off");
    assert_eq!(cx.update(|cx| view.read(cx).mcp_mode()), McpAccessMode::Off);
    assert!(cx.update(|cx| view.read(cx).mcp_port().is_none()));
    assert!(!has_element(cx, handle, "mcp-status-pill"));

    click(cx, handle, "mcp-dialog-close");
    assert!(!has_element(cx, handle, "mcp-dialog"));
}

#[gpui_kit::test]
fn a_mode_for_one_run_is_not_saved(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "a")]);
    let state_dir = tempfile::tempdir().unwrap();
    let store = StateStore::at(state_dir.path().join("state.json"));
    let session = Session {
        mcp_mode: McpAccessMode::ReadOnly,
        mcp_mode_once: Some(McpAccessMode::UiControl),
        store: Some(store.clone()),
        ..Session::default()
    };
    let (_, view) =
        open_app_with_session(cx, Launch::Folders(vec![dir.path().to_owned()]), session);
    let mode = cx.update(|cx| view.read(cx).mcp_mode());
    assert_eq!(mode, McpAccessMode::UiControl);
    cx.quit();
    assert_eq!(store.load().unwrap().mcp_mode, McpAccessMode::ReadOnly);
}

#[gpui_kit::test]
fn an_mcp_server_that_cannot_start_leaves_the_saved_mode(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "a")]);
    let state_dir = tempfile::tempdir().unwrap();
    let store = StateStore::at(state_dir.path().join("state.json"));
    let blocked = state_dir.path().join("a file");
    std::fs::write(&blocked, "").unwrap();
    let session = Session {
        mcp_mode: McpAccessMode::UiControl,
        mcp_instance_path: Some(blocked.join("mcp-instance.json")),
        store: Some(store.clone()),
        ..Session::default()
    };
    let (_, view) =
        open_app_with_session(cx, Launch::Folders(vec![dir.path().to_owned()]), session);
    assert_eq!(cx.update(|cx| view.read(cx).mcp_mode()), McpAccessMode::Off);
    cx.quit();
    assert_eq!(store.load().unwrap().mcp_mode, McpAccessMode::UiControl);
}

#[gpui_kit::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end live MCP scenario verifies transport security, tool processor, and tier gating against one running window"
)]
async fn live_mcp_http_controls_app_enforces_security_and_tiers(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = folder(&[
        ("alpha.txt", "line one\nline two\nline three\n"),
        ("beta.txt", "beta content"),
    ]);
    let outside_dir = folder(&[("secret.txt", "do not read")]);
    let trash_dir = tempfile::tempdir().unwrap();
    let inst_dir = tempfile::tempdir().unwrap();
    let inst_path = inst_dir.path().join("mcp-instance.json");

    let session = Session {
        trash_backend: TrashBackend::Directory(trash_dir.path().to_path_buf()),
        mcp_mode: McpAccessMode::UiControl,
        mcp_instance_path: Some(inst_path.clone()),
        ..Session::default()
    };
    let (handle, view) =
        open_app_with_session(cx, Launch::Folders(vec![dir.path().to_owned()]), session);

    let inst_raw = std::fs::read_to_string(&inst_path).expect("mcp-instance.json created");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let mode = std::fs::metadata(&inst_path).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600, "instance file must be owner-only 0600");
    }
    let inst: Value = serde_json::from_str(&inst_raw).unwrap();
    let port = u16::try_from(inst["port"].as_u64().unwrap()).unwrap();
    let token = inst["token"].as_str().unwrap().to_owned();

    let ping_body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_owned();
    let (unauth_status, _) = post_mcp(cx, port, None, None, ping_body.clone()).await;
    assert_eq!(unauth_status, 401);

    let (origin_status, _) = post_mcp(
        cx,
        port,
        Some(&token),
        Some("https://evil.example"),
        ping_body.clone(),
    )
    .await;
    assert_eq!(origin_status, 403);

    let host_check = thread::spawn(move || {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: evil.example:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        let _read = s.read_to_string(&mut resp);
        resp
    });
    let host_resp = host_check.join().unwrap();
    assert!(
        host_resp.starts_with("HTTP/1.1 403"),
        "expected 403 for spoofed Host, got: {host_resp}"
    );
    let token = inst["token"].as_str().unwrap().to_owned();

    let init_resp = rpc_call(
        cx,
        port,
        &token,
        "initialize",
        json!({ "protocolVersion": "2025-06-18" }),
    )
    .await;
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-06-18");

    let tools = rpc_call(cx, port, &token, "tools/list", json!({})).await;
    let tool_names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        tool_names,
        [
            "search_commands",
            "describe_command",
            "execute_command",
            "batch_commands",
            "get_app_state",
            "query_library",
            "read_file_preview",
        ]
    );

    let search = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "search_commands",
            "arguments": { "query": "folder layout", "limit": 5 }
        }),
    )
    .await;
    assert_eq!(search["result"]["isError"], false);
    assert_eq!(
        search["result"]["structuredContent"]["matches"][0]["id"],
        "view.set_folder_layout"
    );

    let exec_layout = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "execute_command",
            "arguments": {
                "id": "view.set_folder_layout",
                "params": { "layout": "list" }
            }
        }),
    )
    .await;
    assert_eq!(exec_layout["result"]["isError"], false);
    assert_eq!(read(cx, &view, AppState::folder_layout), FolderLayout::List);

    let batch = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "batch_commands",
            "arguments": {
                "steps": [
                    { "id": "filter.set_query", "params": { "query": "alpha" } },
                    { "id": "view.set_folder_layout", "params": { "layout": "storage" } }
                ]
            }
        }),
    )
    .await;
    assert_eq!(batch["result"]["structuredContent"]["ok"], true);
    assert_eq!(read(cx, &view, |s| s.query().to_owned()), "alpha");
    assert_eq!(
        read(cx, &view, AppState::folder_layout),
        FolderLayout::Storage
    );

    let canon_root = explorer::canonical(dir.path()).unwrap();
    let alpha = canon_root.join("alpha.txt");
    let beta = canon_root.join("beta.txt");
    let outside = explorer::canonical(outside_dir.path())
        .unwrap()
        .join("secret.txt");

    let preview_ok = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "read_file_preview",
            "arguments": { "path": alpha, "include_text": true, "start_line": 2 }
        }),
    )
    .await;
    assert_eq!(preview_ok["result"]["isError"], false);
    assert_eq!(
        preview_ok["result"]["structuredContent"]["text"]["content"],
        "line two\nline three"
    );

    let preview_denied = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "read_file_preview",
            "arguments": { "path": outside, "include_text": true }
        }),
    )
    .await;
    assert_eq!(preview_denied["result"]["isError"], true);

    let interactive_denied = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "execute_command",
            "arguments": { "id": "workspace.add_folder" }
        }),
    )
    .await;
    assert_eq!(interactive_denied["result"]["isError"], true);
    assert_eq!(
        interactive_denied["result"]["structuredContent"]["error"]["code"],
        "permission_denied"
    );

    let trash_blocked_in_ui = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "execute_command",
            "arguments": { "id": "file.move_to_trash", "params": { "paths": [beta] } }
        }),
    )
    .await;
    assert_eq!(trash_blocked_in_ui["result"]["isError"], true);
    assert_eq!(
        trash_blocked_in_ui["result"]["structuredContent"]["error"]["code"],
        "permission_denied"
    );

    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |app, cx| {
            app.set_mcp_mode(McpAccessMode::Full, window, cx);
        });
    })
    .unwrap();
    cx.run_until_parked();

    let trash_root_denied = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "execute_command",
            "arguments": { "id": "file.move_to_trash", "params": { "paths": [canon_root] } }
        }),
    )
    .await;
    assert_eq!(trash_root_denied["result"]["isError"], true);
    assert_eq!(
        trash_root_denied["result"]["structuredContent"]["error"]["code"],
        "security_violation"
    );

    let trash_dry = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "execute_command",
            "arguments": {
                "id": "file.move_to_trash",
                "params": { "paths": [beta] },
                "dry_run": true
            }
        }),
    )
    .await;
    assert_eq!(trash_dry["result"]["isError"], false);
    assert!(beta.exists(), "dry_run must leave file on disk");

    let trash_real = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "execute_command",
            "arguments": {
                "id": "file.move_to_trash",
                "params": { "paths": [beta] }
            }
        }),
    )
    .await;
    assert_eq!(trash_real["result"]["isError"], false);
    until(cx, "file trashed", |_| !beta.exists()).await;

    let res_state = rpc_call(
        cx,
        port,
        &token,
        "resources/read",
        json!({ "uri": "strikebrain://state" }),
    )
    .await;
    assert!(
        res_state["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("live_gui")
    );

    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |app, cx| {
            app.set_mcp_mode(McpAccessMode::Off, window, cx);
        });
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!inst_path.exists());
}

#[gpui_kit::test]
async fn live_shortcut_rebind_fires_new_key_persists_and_resets(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = folder(&[("a.txt", "a")]);
    let km_dir = tempfile::tempdir().unwrap();
    let km_path = km_dir.path().join("keymap.json");
    let inst_dir = tempfile::tempdir().unwrap();
    let inst_path = inst_dir.path().join("mcp-instance.json");

    let session = Session {
        mcp_mode: McpAccessMode::UiControl,
        mcp_instance_path: Some(inst_path.clone()),
        ..Session::default()
    };
    let (handle, view) =
        open_app_with_session(cx, Launch::Folders(vec![dir.path().to_owned()]), session);
    cx.update(|cx| viewer::load_keymap_file(km_path.clone(), cx));

    let inst: Value = serde_json::from_str(&std::fs::read_to_string(&inst_path).unwrap()).unwrap();
    let port = u16::try_from(inst["port"].as_u64().unwrap()).unwrap();
    let token = inst["token"].as_str().unwrap().to_owned();

    let rebind = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "execute_command",
            "arguments": {
                "id": "shortcuts.rebind",
                "params": {
                    "command_id": "view.toggle_sidebar",
                    "keys": "f9"
                }
            }
        }),
    )
    .await;
    assert_eq!(rebind["result"]["isError"], false);
    assert!(km_path.exists(), "keymap.json must be written on rebind");
    let km_text = std::fs::read_to_string(&km_path).unwrap();
    assert!(km_text.contains("view.toggle_sidebar"));
    assert!(km_text.contains("f9"));

    assert!(!cx.update(|cx| view.read(cx).explorer_hidden()));
    press(cx, handle, "f9");
    assert!(cx.update(|cx| view.read(cx).explorer_hidden()));

    let reset = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "execute_command",
            "arguments": {
                "id": "shortcuts.reset",
                "params": {}
            }
        }),
    )
    .await;
    assert_eq!(reset["result"]["isError"], false);

    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |app, cx| {
            app.set_mcp_mode(McpAccessMode::Off, window, cx);
        });
    })
    .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies symlink leaf safety, folder creation undo, dry-run non-mutation, and off-thread MCP queries in one window"
)]
async fn live_mcp_preserves_symlink_targets_undoes_created_folders_honors_dry_run_and_runs_queries_off_thread(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let dir = folder(&[("important.txt", "keep this content")]);
    let trash_dir = tempfile::tempdir().unwrap();
    let inst_dir = tempfile::tempdir().unwrap();
    let inst_path = inst_dir.path().join("mcp-instance.json");

    let session = Session {
        trash_backend: TrashBackend::Directory(trash_dir.path().to_path_buf()),
        mcp_mode: McpAccessMode::Full,
        mcp_instance_path: Some(inst_path.clone()),
        ..Session::default()
    };
    let (handle, view) =
        open_app_with_session(cx, Launch::Folders(vec![dir.path().to_owned()]), session);

    let inst: Value = serde_json::from_str(&std::fs::read_to_string(&inst_path).unwrap()).unwrap();
    let port = u16::try_from(inst["port"].as_u64().unwrap()).unwrap();
    let token = inst["token"].as_str().unwrap().to_owned();
    let canon_root = explorer::canonical(dir.path()).unwrap();

    let initial_layout = read(cx, &view, AppState::folder_layout);
    let dry_layout = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "execute_command",
            "arguments": {
                "id": "view.set_folder_layout",
                "params": { "layout": "atlas" },
                "dry_run": true
            }
        }),
    )
    .await;
    assert_eq!(dry_layout["result"]["isError"], false);
    assert_eq!(read(cx, &view, AppState::folder_layout), initial_layout);

    let dry_remove = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "execute_command",
            "arguments": {
                "id": "workspace.remove_folder_path",
                "params": { "path": canon_root },
                "dry_run": true
            }
        }),
    )
    .await;
    assert_eq!(dry_remove["result"]["isError"], false);
    let folders_after_dry = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "execute_command",
            "arguments": { "id": "workspace.list_folders" }
        }),
    )
    .await;
    assert_eq!(
        folders_after_dry["result"]["structuredContent"]["result"]["folders"],
        json!([canon_root])
    );

    let dry_batch = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "batch_commands",
            "arguments": {
                "dry_run": true,
                "steps": [
                    { "id": "filter.set_query", "params": { "query": "never_applied" } },
                    { "id": "view.set_folder_layout", "params": { "layout": "storage" } }
                ]
            }
        }),
    )
    .await;
    assert_eq!(dry_batch["result"]["structuredContent"]["ok"], true);
    assert_eq!(read(cx, &view, |s| s.query().to_owned()), "");
    assert_eq!(read(cx, &view, AppState::folder_layout), initial_layout);

    let storage_query = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "query_library",
            "arguments": {
                "operation": "storage_summary",
                "path": canon_root
            }
        }),
    )
    .await;
    assert_eq!(storage_query["result"]["isError"], false);
    assert_eq!(
        storage_query["result"]["structuredContent"]["server_mode"],
        "live_gui"
    );
    assert!(
        storage_query["result"]["structuredContent"]["file_count"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    let bg_batch = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "batch_commands",
            "arguments": {
                "steps": [
                    { "id": "storage.analyze_folder", "params": { "path": canon_root } },
                    { "id": "filter.set_query", "params": { "query": "after_bg" } }
                ]
            }
        }),
    )
    .await;
    assert_eq!(bg_batch["result"]["structuredContent"]["ok"], true);
    assert_eq!(read(cx, &view, |s| s.query().to_owned()), "after_bg");

    let created_dir = canon_root.join("agent_created");
    let create_resp = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "execute_command",
            "arguments": {
                "id": "file.create_folder",
                "params": { "parent": canon_root, "name": "agent_created" }
            }
        }),
    )
    .await;
    assert_eq!(create_resp["result"]["isError"], false);
    until(cx, "folder created", |_| created_dir.is_dir()).await;

    let undo_resp = rpc_call(
        cx,
        port,
        &token,
        "tools/call",
        json!({
            "name": "execute_command",
            "arguments": { "id": "file.undo", "params": {} }
        }),
    )
    .await;
    assert_eq!(undo_resp["result"]["isError"], false);
    until(cx, "created folder undone", |_| !created_dir.exists()).await;

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let important = canon_root.join("important.txt");
        let alias = canon_root.join("alias.txt");
        symlink(&important, &alias).unwrap();

        let trash_link = rpc_call(
            cx,
            port,
            &token,
            "tools/call",
            json!({
                "name": "execute_command",
                "arguments": {
                    "id": "file.move_to_trash",
                    "params": { "paths": [alias] }
                }
            }),
        )
        .await;
        assert_eq!(trash_link["result"]["isError"], false);
        until(cx, "symlink trashed", |_| {
            std::fs::symlink_metadata(&alias).is_err()
        })
        .await;
        assert!(
            important.exists(),
            "trashing a symlink must leave its target intact"
        );
        assert_eq!(
            std::fs::read_to_string(&important).unwrap(),
            "keep this content"
        );
    }

    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |app, cx| {
            app.set_mcp_mode(McpAccessMode::Off, window, cx);
        });
    })
    .unwrap();
    cx.run_until_parked();
}

fn edit_shortcut(cx: &mut TestAppContext, handle: AnyWindowHandle, command: &str) {
    dispatch(cx, handle, OpenKeyboardShortcuts);
    cx.update_window(handle, |_, window, cx| window.input(command, cx))
        .expect("an open window");
    cx.run_until_parked();
    click(cx, handle, ("shortcut-edit", 0_usize));
    assert!(has_element(cx, handle, "shortcut-recorder"));
}

#[gpui_kit::test]
fn escape_while_recording_returns_to_the_list(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "a")]);
    let (handle, _) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    edit_shortcut(cx, handle, "view.toggle_sidebar");
    press(cx, handle, "escape");
    assert!(!has_element(cx, handle, "shortcut-recorder"));
    assert!(has_element(cx, handle, "shortcuts-dialog"));
    press(cx, handle, "escape");
    assert!(!has_element(cx, handle, "shortcuts-dialog"));
}

#[gpui_kit::test]
fn the_recorder_takes_keys_that_are_already_bound(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "a")]);
    let (handle, _) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let keymap = dir.path().join("keymap.json");
    let chord = r#"{"version":1,"overrides":[{"command":"nav.go_back","keys":"g s"}]}"#;
    std::fs::write(&keymap, chord).unwrap();
    cx.update(|cx| viewer::load_keymap_file(keymap, cx));

    edit_shortcut(cx, handle, "view.toggle_sidebar");
    press(cx, handle, "g");
    press(cx, handle, "s");
    assert!(has_element(cx, handle, "shortcut-conflict-warning"));
    click(cx, handle, "shortcut-record-cancel");

    click(cx, handle, ("shortcut-edit", 0_usize));
    press(cx, handle, "tab");
    assert!(has_element(cx, handle, "shortcut-conflict-warning"));
}

#[gpui_kit::test]
fn a_recorded_shortcut_is_saved_from_the_keyboard(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "a")]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    edit_shortcut(cx, handle, "view.toggle_sidebar");
    for key in ["f9", "tab", "tab", "enter"] {
        press(cx, handle, key);
    }
    assert!(!has_element(cx, handle, "shortcut-recorder"));
    click(cx, handle, "shortcuts-close");
    press(cx, handle, "f9");
    assert!(cx.update(|cx| view.read(cx).explorer_hidden()));
}

#[gpui_kit::test]
fn recording_ends_when_focus_leaves_or_the_dialog_closes(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "a")]);
    let (handle, _) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    cx.update_window(handle, |_, window, _| window.activate_window())
        .unwrap();
    edit_shortcut(cx, handle, "view.toggle_sidebar");
    click(cx, handle, "shortcuts-filter-input");
    assert!(!has_element(cx, handle, "shortcut-recorder"));

    click(cx, handle, ("shortcut-edit", 0_usize));
    assert!(has_element(cx, handle, "shortcut-recorder"));
    click(cx, handle, "shortcuts-close");
    press(cx, handle, "f1");
    assert!(has_element(cx, handle, "command-palette"));
}

#[gpui_kit::test]
fn a_shortcut_that_cannot_be_saved_says_so(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "a")]);
    let (handle, _) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let under_a_file = dir.path().join("a.txt").join("keymap.json");
    cx.update(|cx| viewer::load_keymap_file(under_a_file, cx));
    edit_shortcut(cx, handle, "view.toggle_sidebar");
    press(cx, handle, "f9");
    click(cx, handle, "shortcut-record-save");
    assert!(has_element(cx, handle, "shortcuts-error"));
    assert!(has_element(cx, handle, "shortcut-recorder"));
}
