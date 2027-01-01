use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn offline_requests(inside_file: &Path, outside_file: &Path) -> Vec<Value> {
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

fn ask(home: &Path, args: &[&str], requests: &[Value]) -> Vec<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_strikebrain-viewer"))
        .arg("mcp")
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("STRIKEBRAIN_VIEWER_MCP_INSTANCE")
        .env("STRIKEBRAIN_VIEWER_STATE", home.join("state.json"))
        .env("STRIKEBRAIN_VIEWER_SEARCH_DIR", home.join("store"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("run strikebrain-viewer mcp");
    let mut stdin = child.stdin.take().expect("a piped stdin");
    for request in requests {
        writeln!(stdin, "{request}").expect("send a request");
    }
    drop(stdin);
    let output = child.wait_with_output().expect("wait for mcp process");
    String::from_utf8(output.stdout)
        .expect("stdout is UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("each stdout line must be JSON-RPC"))
        .collect()
}

fn running_app(home: &Path, replies: impl Iterator<Item = (&'static str, Value)> + Send + 'static) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("a free port");
    let info = json!({
        "pid": 1,
        "port": listener.local_addr().expect("a bound address").port(),
        "token": "token",
        "version": "0",
        "mode": "read_only",
    });
    let path = home.join("state.json.mcp-instance.json");
    fs::write(&path, info.to_string()).expect("write the instance file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("make it private");
    }
    std::thread::spawn(move || {
        for ((status, reply), stream) in replies.zip(listener.incoming()) {
            let mut stream = BufReader::new(stream.expect("a connection"));
            let mut length = 0;
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).expect("a header");
                if line.trim().is_empty() {
                    break;
                }
                let line = line.to_ascii_lowercase();
                if let Some(value) = line.strip_prefix("content-length:") {
                    length = value.trim().parse().expect("a length");
                }
            }
            stream.read_exact(&mut vec![0; length]).expect("the body");
            let body = reply.to_string();
            let length = body.len();
            let head = format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\n");
            write!(stream.get_mut(), "{head}Connection: close\r\n\r\n{body}")
                .expect("send the reply");
        }
    });
}

fn ping(id: u32) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "ping" })
}

#[test]
fn the_bridge_finds_the_app_beside_its_state_file_and_waits_while_it_is_busy() {
    let home = tempfile::tempdir().unwrap();
    let from_app = json!({ "jsonrpc": "2.0", "id": 1, "result": { "from": "app" } });
    let busy = ("503 Service Unavailable", json!({ "error": "busy" }));
    let replies = [busy.clone(), ("200 OK", from_app.clone())];
    running_app(
        home.path(),
        replies.into_iter().chain(std::iter::repeat(busy)),
    );

    let notification = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let answers = ask(home.path(), &[], &[ping(1), ping(2), notification]);
    assert_eq!(answers.len(), 2);
    assert_eq!(answers[0], from_app);
    assert_eq!(answers[1]["id"], 2);
    assert!(answers[1]["error"]["message"].is_string());
}

#[test]
fn every_command_the_offline_catalog_offers_runs_offline() {
    let home = tempfile::tempdir().unwrap();
    let catalog = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "resources/read",
        "params": { "uri": "strikebrain://commands/catalog" }
    });
    let answers = ask(home.path(), &["--offline"], &[catalog]);
    let text = answers[0]["result"]["contents"][0]["text"]
        .as_str()
        .unwrap();
    let catalog: Value = serde_json::from_str(text).unwrap();
    let offered: Vec<String> = catalog["categories"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|commands| commands.as_array().unwrap())
        .filter(|command| command["available_now"] == true)
        .map(|command| command["id"].as_str().unwrap().to_owned())
        .collect();
    assert!(offered.len() > 5);

    let runs: Vec<Value> = offered
        .iter()
        .map(|id| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": "execute_command", "arguments": { "id": id } }
            })
        })
        .collect();
    let refused: Vec<Value> = ask(home.path(), &["--offline"], &runs)
        .into_iter()
        .filter(|answer| {
            answer["result"]["structuredContent"]["error"]["code"] == "gui_not_running"
        })
        .map(|answer| answer["id"].clone())
        .collect();
    assert_eq!(refused, Vec::<Value>::new());
}
