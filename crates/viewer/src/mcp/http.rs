use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::protocol::{JsonRpcRequest, JsonRpcResponse};
use crate::persist::{StateStore, temporary_beside};
use crate::secret;

pub const MCP_INSTANCE_VAR: &str = "STRIKEBRAIN_VIEWER_MCP_INSTANCE";

const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_CONCURRENT_CONNECTIONS: usize = 16;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(30);
const HEADER_READ_DEADLINE: Duration = Duration::from_secs(5);
const REJECT_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
const ACCEPT_POLL_MS: Duration = Duration::from_millis(80);
const ACCEPT_GIVE_UP: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct InstanceInfo {
    pub(crate) pid: u32,
    pub(crate) port: u16,
    pub(crate) token: String,
    pub(crate) version: String,
    pub(crate) mode: String,
}

#[must_use]
pub(crate) fn default_instance_path(state: Option<&StateStore>) -> Option<PathBuf> {
    if let Some(env_path) = std::env::var_os(MCP_INSTANCE_VAR)
        && !env_path.is_empty()
    {
        return Some(PathBuf::from(env_path));
    }
    Some(state?.mcp_instance.clone())
}

pub(crate) fn read_instance_file(path: &Path) -> Option<InstanceInfo> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = fs::symlink_metadata(path).ok()?;
        if !meta.file_type().is_file() || (meta.mode() & 0o077) != 0 {
            return None;
        }
    }
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(crate) type RpcHandler = Arc<dyn Fn(JsonRpcRequest) -> Option<JsonRpcResponse> + Send + Sync>;

pub(crate) struct LoopbackMcpServer {
    port: u16,
    token: String,
    instance_path: Option<PathBuf>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for LoopbackMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoopbackMcpServer")
            .field("port", &self.port)
            .field("instance_path", &self.instance_path)
            .finish_non_exhaustive()
    }
}

impl LoopbackMcpServer {
    pub(crate) fn start(
        instance_path: Option<PathBuf>,
        mode_label: String,
        handler: RpcHandler,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let token = secret::generate()?;

        if let Some(ref path) = instance_path {
            write_instance_file(
                path,
                &InstanceInfo {
                    pid: std::process::id(),
                    port,
                    token: token.clone(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    mode: mode_label,
                },
            )?;
        }

        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread_token = token.clone();
        let thread = thread::Builder::new()
            .name("strikebrain-mcp-http".to_owned())
            .spawn(move || {
                let accept = || listener.accept().map(|(stream, _peer)| stream);
                accept_loop(
                    accept,
                    ACCEPT_GIVE_UP,
                    port,
                    &thread_token,
                    &thread_stop,
                    &handler,
                );
            })?;

        Ok(Self {
            port,
            token,
            instance_path,
            stop,
            thread: Some(thread),
        })
    }

    #[must_use]
    pub(crate) const fn port(&self) -> u16 {
        self.port
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    #[cfg(test)]
    pub(crate) fn end_for_test(&self) {
        self.stop.store(true, Ordering::SeqCst);
        while self.thread.as_ref().is_some_and(|it| !it.is_finished()) {
            thread::park_timeout(Duration::from_millis(5));
        }
    }

    #[must_use]
    pub(crate) fn endpoint_url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }

    pub(crate) fn update_mode_file(&self, mode_label: &str) {
        if let Some(ref path) = self.instance_path {
            let _written = write_instance_file(
                path,
                &InstanceInfo {
                    pid: std::process::id(),
                    port: self.port,
                    token: self.token.clone(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    mode: mode_label.to_owned(),
                },
            );
        }
    }

    pub(crate) fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _wake = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)),
            Duration::from_millis(50),
        );
        if let Some(handle) = self.thread.take() {
            let _joined = handle.join();
        }
        if let Some(path) = self.instance_path.take()
            && read_instance_file(&path).is_some_and(|info| info.token == self.token)
        {
            let _removed = fs::remove_file(path);
        }
    }
}

impl Drop for LoopbackMcpServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ConnSlotGuard(Arc<AtomicUsize>);

impl Drop for ConnSlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn try_acquire_conn_slot(counter: &Arc<AtomicUsize>) -> Option<ConnSlotGuard> {
    counter
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < MAX_CONCURRENT_CONNECTIONS).then_some(n + 1)
        })
        .ok()
        .map(|_| ConnSlotGuard(Arc::clone(counter)))
}

fn accept_loop(
    mut accept: impl FnMut() -> io::Result<TcpStream>,
    give_up: Duration,
    port: u16,
    expected_token: &str,
    stop: &AtomicBool,
    handler: &RpcHandler,
) {
    let waiter = std::sync::Mutex::new(());
    let cond = std::sync::Condvar::new();
    let active_conns = Arc::new(AtomicUsize::new(0));
    let mut failing_since = None;
    while !stop.load(Ordering::Relaxed) {
        match accept() {
            Ok(mut stream) => {
                failing_since = None;
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let Some(slot) = try_acquire_conn_slot(&active_conns) else {
                    let _nb = stream.set_nonblocking(false);
                    let _wt = stream.set_write_timeout(Some(REJECT_WRITE_TIMEOUT));
                    write_http(
                        &mut stream,
                        503,
                        "Service Unavailable",
                        r#"{"error":"too many concurrent connections"}"#,
                    );
                    continue;
                };
                let token = expected_token.to_owned();
                let handler = Arc::clone(handler);
                let _spawned = thread::Builder::new()
                    .name("strikebrain-mcp-conn".to_owned())
                    .spawn(move || {
                        let _slot = slot;
                        handle_connection(stream, port, &token, &handler);
                    });
            }
            Err(err) => {
                if err.kind() == io::ErrorKind::WouldBlock {
                    failing_since = None;
                } else if failing_since.get_or_insert_with(Instant::now).elapsed() >= give_up {
                    break;
                }
                if let Ok(guard) = waiter.lock() {
                    let _res = cond.wait_timeout(guard, ACCEPT_POLL_MS);
                }
            }
        }
    }
}

enum LineReadError {
    TooLarge,
    Timeout,
    Io,
}

fn read_bounded_line(
    reader: &mut BufReader<TcpStream>,
    remaining: &mut usize,
    deadline: Instant,
) -> Result<Option<String>, LineReadError> {
    let mut raw = Vec::new();
    while !raw.ends_with(b"\n") {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(LineReadError::Timeout);
        }
        let _rt = reader.get_ref().set_read_timeout(Some(left));
        let buffered = match reader.fill_buf() {
            Ok([]) => break,
            Ok(buffered) => buffered,
            Err(err) => match err.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                    return Err(LineReadError::Timeout);
                }
                _ => return Err(LineReadError::Io),
            },
        };
        let used = buffered
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(buffered.len(), |newline| newline + 1);
        if used > *remaining {
            return Err(LineReadError::TooLarge);
        }
        raw.extend_from_slice(&buffered[..used]);
        reader.consume(used);
        *remaining -= used;
    }
    if raw.is_empty() {
        return Ok(None);
    }
    String::from_utf8(raw)
        .map(Some)
        .map_err(|_| LineReadError::Io)
}

#[expect(
    clippy::too_many_lines,
    reason = "handles HTTP framing, loopback Host/Origin/Bearer security checks, and JSON-RPC dispatch"
)]
fn handle_connection(mut stream: TcpStream, port: u16, expected_token: &str, handler: &RpcHandler) {
    let _nb = stream.set_nonblocking(false);
    let _rt = stream.set_read_timeout(Some(HEADER_READ_DEADLINE));
    let _wt = stream.set_write_timeout(Some(SOCKET_TIMEOUT));

    let Ok(cloned) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(cloned);
    let header_deadline = Instant::now() + HEADER_READ_DEADLINE;
    let mut remaining_header_bytes = MAX_HEADER_BYTES;
    let req_line =
        match read_bounded_line(&mut reader, &mut remaining_header_bytes, header_deadline) {
            Ok(Some(line)) => line,
            Ok(None) | Err(LineReadError::Io) => return,
            Err(LineReadError::Timeout) => {
                write_http(
                    &mut stream,
                    408,
                    "Request Timeout",
                    r#"{"error":"header read timed out"}"#,
                );
                return;
            }
            Err(LineReadError::TooLarge) => {
                write_http(
                    &mut stream,
                    431,
                    "Request Header Fields Too Large",
                    r#"{"error":"headers too large"}"#,
                );
                return;
            }
        };
    let mut parts = req_line.split_whitespace();
    let Some(method) = parts.next() else {
        write_http(
            &mut stream,
            400,
            "Bad Request",
            r#"{"error":"bad request"}"#,
        );
        return;
    };
    let Some(path) = parts.next() else {
        write_http(
            &mut stream,
            400,
            "Bad Request",
            r#"{"error":"bad request"}"#,
        );
        return;
    };

    let mut headers: HashMap<String, String> = HashMap::new();
    loop {
        let line =
            match read_bounded_line(&mut reader, &mut remaining_header_bytes, header_deadline) {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(LineReadError::Timeout) => {
                    write_http(
                        &mut stream,
                        408,
                        "Request Timeout",
                        r#"{"error":"header read timed out"}"#,
                    );
                    return;
                }
                Err(LineReadError::TooLarge) => {
                    write_http(
                        &mut stream,
                        431,
                        "Request Header Fields Too Large",
                        r#"{"error":"headers too large"}"#,
                    );
                    return;
                }
                Err(LineReadError::Io) => return,
            };
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let _rt = reader.get_ref().set_read_timeout(Some(SOCKET_TIMEOUT));

    if headers.contains_key("origin") {
        write_http(
            &mut stream,
            403,
            "Forbidden",
            r#"{"error":"browser Origin header rejected"}"#,
        );
        return;
    }

    if !is_valid_loopback_host(headers.get("host").map(String::as_str), port) {
        write_http(
            &mut stream,
            403,
            "Forbidden",
            r#"{"error":"invalid Host header"}"#,
        );
        return;
    }

    let provided_token = headers
        .get("authorization")
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .unwrap_or("");
    if !constant_time_eq(provided_token.as_bytes(), expected_token.as_bytes()) {
        write_http(
            &mut stream,
            401,
            "Unauthorized",
            r#"{"error":"missing or invalid bearer token"}"#,
        );
        return;
    }

    if path == "/health" && method == "GET" {
        write_http(&mut stream, 200, "OK", r#"{"ok":true}"#);
        return;
    }

    if path != "/mcp" {
        write_http(&mut stream, 404, "Not Found", r#"{"error":"not found"}"#);
        return;
    }

    if method == "DELETE" {
        write_http(&mut stream, 200, "OK", r#"{"ok":true}"#);
        return;
    }

    if method != "POST" {
        write_http(
            &mut stream,
            405,
            "Method Not Allowed",
            r#"{"error":"use POST /mcp with JSON-RPC 2.0"}"#,
        );
        return;
    }

    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_len == 0 {
        write_http(&mut stream, 400, "Bad Request", r#"{"error":"empty body"}"#);
        return;
    }
    if content_len > MAX_BODY_BYTES {
        write_http(
            &mut stream,
            413,
            "Payload Too Large",
            r#"{"error":"body exceeds 1 MiB limit"}"#,
        );
        return;
    }

    let mut body = vec![0_u8; content_len];
    if reader.read_exact(&mut body).is_err() {
        write_http(
            &mut stream,
            400,
            "Bad Request",
            r#"{"error":"truncated body"}"#,
        );
        return;
    }

    let rpc: JsonRpcRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(err) => {
            let resp = JsonRpcResponse::err(
                serde_json::Value::Null,
                -32700,
                format!("Parse error: {err}"),
                None,
            );
            let encoded = serde_json::to_string(&resp).unwrap_or_default();
            write_http(&mut stream, 200, "OK", &encoded);
            return;
        }
    };

    if let Some(resp) = handler(rpc) {
        let encoded = serde_json::to_string(&resp).unwrap_or_default();
        write_http(&mut stream, 200, "OK", &encoded);
    } else {
        write_http(&mut stream, 202, "Accepted", "");
    }
}

fn write_http(stream: &mut TcpStream, status: u16, reason: &str, body: &str) {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _w1 = stream.write_all(header.as_bytes());
    let _w2 = stream.write_all(body.as_bytes());
    let _fl = stream.flush();
}

fn is_valid_loopback_host(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else {
        return false;
    };
    let expected_ip = format!("127.0.0.1:{port}");
    let expected_localhost = format!("localhost:{port}");
    host == expected_ip || host == expected_localhost
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn write_instance_file(path: &Path, info: &InstanceInfo) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(info).map_err(io::Error::other)?;
    let tmp = temporary_beside(path);
    let _rm = fs::remove_file(&tmp);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use std::io::{self, BufReader, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::{
        LineReadError, LoopbackMcpServer, RpcHandler, accept_loop, read_bounded_line,
        read_instance_file,
    };
    use crate::mcp::protocol::JsonRpcResponse;

    fn local_client() -> ureq::Agent {
        ureq::Agent::config_builder()
            .proxy(None)
            .http_status_as_error(false)
            .build()
            .new_agent()
    }

    #[test]
    fn loopback_server_enforces_origin_host_and_bearer_token() {
        let dir = tempfile::tempdir().unwrap();
        let inst_path = dir.path().join("mcp-instance.json");
        let server = LoopbackMcpServer::start(
            Some(inst_path.clone()),
            "read_only".to_owned(),
            Arc::new(|req| {
                Some(JsonRpcResponse::ok(
                    req.id.unwrap_or(json!(1)),
                    json!({"pong": true}),
                ))
            }),
        )
        .unwrap();

        let info = read_instance_file(&inst_path).expect("instance file written with 0o600");
        assert_eq!(info.port, server.port());
        assert_eq!(info.token, server.token());

        let agent = local_client();
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

        let unauth = agent
            .post(&server.endpoint_url())
            .header("Content-Type", "application/json")
            .send(body)
            .unwrap();
        assert_eq!(unauth.status().as_u16(), 401);

        let cross_origin = agent
            .post(&server.endpoint_url())
            .header("Content-Type", "application/json")
            .header("Origin", "https://evil.example")
            .header("Authorization", &format!("Bearer {}", server.token()))
            .send(body)
            .unwrap();
        assert_eq!(cross_origin.status().as_u16(), 403);

        let mut ok_resp = agent
            .post(&server.endpoint_url())
            .header("Content-Type", "application/json")
            .header("Authorization", &format!("Bearer {}", server.token()))
            .send(body)
            .unwrap();
        assert_eq!(ok_resp.status().as_u16(), 200);
        let text = ok_resp.body_mut().read_to_string().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["result"]["pong"], true);

        drop(server);
        assert!(!inst_path.exists());
    }

    #[test]
    fn a_server_takes_its_own_token_and_refuses_any_other() {
        let start =
            || LoopbackMcpServer::start(None, "read_only".to_owned(), Arc::new(|_| None)).unwrap();
        let (server, other) = (start(), start());
        let status = |authorization: &str| {
            let health = format!("http://127.0.0.1:{}/health", server.port());
            let request = local_client().get(health);
            let reply = request.header("Authorization", authorization).call();
            reply.unwrap().status().as_u16()
        };
        assert_eq!(status(&format!("Bearer {}", server.token())), 200);
        assert_eq!(status(&format!("Bearer {}", other.token())), 401);
        assert_eq!(status("Bearer "), 401);
    }

    #[test]
    fn a_closing_server_leaves_a_newer_servers_instance_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-instance.json");
        let start = || {
            LoopbackMcpServer::start(
                Some(path.clone()),
                "read_only".to_owned(),
                Arc::new(|_| None),
            )
            .unwrap()
        };
        let older = start();
        let newer = start();
        drop(older);
        assert_eq!(read_instance_file(&path).unwrap().token, newer.token());
        drop(newer);
        assert!(!path.exists());
    }

    #[test]
    fn a_failing_accept_is_tried_again_until_it_will_not_clear() {
        let handler: RpcHandler = Arc::new(|_| None);
        let stop = AtomicBool::new(false);
        let give_up = Duration::from_millis(200);
        let mut tries = 0;
        let clears = || {
            tries += 1;
            stop.store(tries == 3, Ordering::Relaxed);
            Err(io::ErrorKind::ConnectionAborted.into())
        };
        accept_loop(clears, Duration::MAX, 0, "", &stop, &handler);
        assert_eq!(tries, 3);

        stop.store(false, Ordering::Relaxed);
        tries = 0;
        let fails = || {
            tries += 1;
            Err(io::ErrorKind::Other.into())
        };
        accept_loop(fails, give_up, 0, "", &stop, &handler);
        assert!((2..=4).contains(&tries), "{tries} tries");
    }

    #[test]
    fn a_header_sent_byte_by_byte_still_meets_the_deadline() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let (done, finished) = mpsc::channel::<()>();
        let drip = std::thread::spawn(move || {
            for _ in 0..40 {
                let _sent = client.write_all(b"A");
                let pause = finished.recv_timeout(Duration::from_millis(25));
                if pause != Err(mpsc::RecvTimeoutError::Timeout) {
                    return;
                }
            }
            let _sent = client.write_all(b"\n");
        });
        let mut remaining = super::MAX_HEADER_BYTES;
        let deadline = Instant::now() + Duration::from_millis(200);
        let line = read_bounded_line(&mut BufReader::new(server), &mut remaining, deadline);
        drop(done);
        drip.join().unwrap();
        assert!(matches!(line, Err(LineReadError::Timeout)));
    }

    #[test]
    fn oversized_request_line_and_header_without_newline_rejected_with_431() {
        use std::io::Read as _;

        let dir = tempfile::tempdir().unwrap();
        let inst_path = dir.path().join("mcp-instance.json");
        let server =
            LoopbackMcpServer::start(Some(inst_path), "read_only".to_owned(), Arc::new(|_| None))
                .unwrap();

        let mut s1 = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        let giant_req_line = "A".repeat(super::MAX_HEADER_BYTES + 128);
        let _written = s1.write_all(giant_req_line.as_bytes());
        let mut resp1 = String::new();
        let _read = s1.read_to_string(&mut resp1);
        assert!(
            resp1.starts_with("HTTP/1.1 431"),
            "expected 431 for oversized request line, got: {resp1}"
        );

        let mut s2 = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        let prefix = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Pad: ",
            server.port()
        );
        let giant_header = format!("{prefix}{}", "B".repeat(super::MAX_HEADER_BYTES + 128));
        let _written = s2.write_all(giant_header.as_bytes());
        let mut resp2 = String::new();
        let _read = s2.read_to_string(&mut resp2);
        assert!(
            resp2.starts_with("HTTP/1.1 431"),
            "expected 431 for oversized header without newline, got: {resp2}"
        );
    }

    #[test]
    fn excess_concurrent_connections_rejected_with_503() {
        use std::io::Read as _;

        let dir = tempfile::tempdir().unwrap();
        let inst_path = dir.path().join("mcp-instance.json");
        let server =
            LoopbackMcpServer::start(Some(inst_path), "read_only".to_owned(), Arc::new(|_| None))
                .unwrap();

        let mut held = Vec::with_capacity(super::MAX_CONCURRENT_CONNECTIONS);
        for _ in 0..super::MAX_CONCURRENT_CONNECTIONS {
            let mut s = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
            let _w = s.write_all(b"POST /mcp ");
            held.push(s);
        }

        let mut overflow = None;
        for _ in 0..40 {
            let mut probe = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
            let _rt = probe.set_read_timeout(Some(Duration::from_millis(500)));
            let mut resp = String::new();
            let _r = probe.read_to_string(&mut resp);
            if resp.starts_with("HTTP/1.1 503") {
                overflow = Some(resp);
                break;
            }
            drop(probe);
        }
        drop(held);
        assert!(
            overflow
                .as_deref()
                .is_some_and(|r| r.starts_with("HTTP/1.1 503")),
            "expected 503 once connection cap is reached, got: {overflow:?}"
        );
    }
}
