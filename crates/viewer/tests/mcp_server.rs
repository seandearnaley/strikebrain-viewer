use std::fs;
use std::io::Write as _;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn offline_requests(inside_file: &std::path::Path, outside_file: &std::path::Path) -> Vec<Value> {
    vec![
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-06-18" }
        }),
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "search_commands",
                "arguments": { "query": "atlas compass", "limit": 5 }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "get_app_state",
                "arguments": {}
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "read_file_preview",
                "arguments": { "path": inside_file, "include_text": true }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "read_file_preview",
                "arguments": { "path": outside_file, "include_text": true }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "execute_command",
                "arguments": { "id": "view.toggle_sidebar" }
            }
        }),
    ]
}

#[test]
fn cli_mcp_help_and_offline_stdio_protocol_contract() {
    let bin = env!("CARGO_BIN_EXE_strikebrain-viewer");

    let help = Command::new(bin)
        .args(["mcp", "--help"])
        .output()
        .expect("run mcp --help");
    assert!(help.status.success());
    let help_stdout = String::from_utf8(help.stdout).unwrap();
    assert!(help_stdout.contains("Usage: strikebrain-viewer mcp"));

    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let outside = tmp.path().join("outside");
    let store = tmp.path().join("store");
    let state_path = tmp.path().join("state.json");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let canon_ws = explorer::canonical(&workspace).unwrap();
    let inside_file = canon_ws.join("readme.txt");
    let outside_file = explorer::canonical(&outside).unwrap().join("secret.txt");
    fs::write(&inside_file, "first line\nsecond line\n").unwrap();
    fs::write(&outside_file, "classified").unwrap();

    let state_json = json!({
        "version": 3,
        "folders": [{ "root": canon_ws, "expanded": [], "selected": { "folders": [], "files": [] } }]
    });
    fs::write(&state_path, serde_json::to_vec(&state_json).unwrap()).unwrap();

    let mut child = Command::new(bin)
        .args(["mcp", "--offline"])
        .env("STRIKEBRAIN_VIEWER_STATE", &state_path)
        .env("STRIKEBRAIN_VIEWER_SEARCH_DIR", &store)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn strikebrain-viewer mcp --offline");

    {
        let mut stdin = child.stdin.take().unwrap();
        for req in offline_requests(&inside_file, &outside_file) {
            writeln!(stdin, "{}", serde_json::to_string(&req).unwrap()).unwrap();
        }
        stdin.flush().unwrap();
    }

    let output = child.wait_with_output().expect("wait for mcp process");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("each stdout line must be JSON-RPC"))
        .collect();
    assert_eq!(lines.len(), 7, "notification must produce no response");

    assert_eq!(lines[0]["id"], 1);
    assert_eq!(lines[0]["result"]["protocolVersion"], "2025-06-18");
    assert!(
        lines[0]["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("offline_read_only")
    );

    assert_eq!(lines[1]["id"], 2);
    assert_eq!(lines[1]["result"]["tools"].as_array().unwrap().len(), 7);

    assert_eq!(lines[2]["id"], 3);
    assert_eq!(
        lines[2]["result"]["structuredContent"]["matches"][0]["id"],
        "atlas.set_compass_axes"
    );
    assert_eq!(
        lines[2]["result"]["structuredContent"]["matches"][0]["available_now"],
        false
    );

    assert_eq!(lines[3]["id"], 4);
    assert_eq!(
        lines[3]["result"]["structuredContent"]["capabilities"]["mode"],
        "offline_read_only"
    );
    assert_eq!(
        lines[3]["result"]["structuredContent"]["capabilities"]["gui_attached"],
        false
    );

    assert_eq!(lines[4]["id"], 5);
    assert_eq!(lines[4]["result"]["isError"], false);
    assert_eq!(
        lines[4]["result"]["structuredContent"]["text"]["content"],
        "first line\nsecond line"
    );

    assert_eq!(lines[5]["id"], 6);
    assert_eq!(lines[5]["result"]["isError"], true);

    assert_eq!(lines[6]["id"], 7);
    assert_eq!(lines[6]["result"]["isError"], true);
    assert_eq!(
        lines[6]["result"]["structuredContent"]["error"]["code"],
        "gui_not_running"
    );
}
