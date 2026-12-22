#![allow(clippy::expect_used)]

//! `session_start` with `host` runs the desktop under another kwin-mcp started
//! with `--listen`, reached over WebSocket with a shared secret. Calls with the
//! returned ID are routed there, and the listener stops the session when it is
//! stopped or when the server that started it goes away.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A private HOME holding the shared secret, under `KWIN_MCP_TEST_TMPDIR` or
/// `/var/tmp`: the session's disk overlay lives in it, and `/tmp` has a quota.
fn home_with_secret(label: &str, secret: Option<&str>) -> PathBuf {
    let root = std::env::var_os("KWIN_MCP_TEST_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/tmp"));
    let home = root.join(format!("kwin-mcp-remote-{label}-{}", std::process::id()));
    let config = home.join(".config/kwin-mcp");
    std::fs::create_dir_all(&config).expect("create config directory");
    std::fs::create_dir_all(home.join(".cache")).expect("create cache directory");
    if let Some(secret) = secret {
        let path = config.join("remote-secret");
        std::fs::write(&path, format!("{secret}\n")).expect("write secret");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("restrict secret");
    }
    home
}

/// The server under test: `KWIN_MCP_E2E_SERVER`, or the one cargo built.
fn binary() -> PathBuf {
    std::env::var_os("KWIN_MCP_E2E_SERVER")
        .map_or_else(|| env!("CARGO_BIN_EXE_kwin-mcp").into(), PathBuf::from)
}

/// Where a process of the test at `home` logs to. The file stays after the test
/// when `KWIN_MCP_E2E_EVIDENCE` names a directory for it.
fn log_path(home: &Path, name: &str) -> PathBuf {
    let label = home.file_name().unwrap_or_default().to_string_lossy();
    std::env::var_os("KWIN_MCP_E2E_EVIDENCE")
        .map_or_else(|| home.to_owned(), PathBuf::from)
        .join(format!("{label}-{name}.log"))
}

fn log_file(path: &Path) -> Stdio {
    Stdio::from(
        std::fs::File::options()
            .create(true)
            .append(true)
            .open(path)
            .expect("open a log"),
    )
}

fn kwin_mcp(home: &Path) -> Command {
    let mut command = Command::new(binary());
    command
        .env("HOME", home)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env_remove("XDG_CONFIG_HOME");
    command
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|socket| socket.local_addr())
        .expect("reserve a port")
        .port()
}

/// What this test sends a server with `initialize`.
fn initialize_params() -> Value {
    json!({
        "protocolVersion":"2025-06-18", "capabilities":{},
        "clientInfo":{"name":"remote-session-e2e","version":"1"}
    })
}

/// How long the listeners of these tests keep the sessions of a lost caller.
const KEEP_SECONDS: &str = "15";

struct Listener {
    child: Child,
    address: String,
    log: PathBuf,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Listener {
    fn start(home: &Path) -> Self {
        Self::start_with(home, &["--autoclean"])
    }

    /// A listener on a free port, started with these options.
    fn start_with(home: &Path, options: &[&str]) -> Self {
        Self::spawn(home, format!("127.0.0.1:{}", free_port()), options, &[])
    }

    /// A listener on a free port with these variables in its environment.
    fn start_in(home: &Path, options: &[&str], environment: &[(&str, &str)]) -> Self {
        let address = format!("127.0.0.1:{}", free_port());
        Self::spawn(home, address, options, environment)
    }

    fn start_at(home: &Path, address: String) -> Self {
        Self::spawn(home, address, &["--autoclean"], &[])
    }

    fn spawn(home: &Path, address: String, options: &[&str], environment: &[(&str, &str)]) -> Self {
        let log = log_path(home, "listener");
        let mut child = kwin_mcp(home)
            .args(["--listen", &address])
            .args(options)
            // A killed caller's sessions wait this long, not ten minutes.
            .env("KWIN_MCP_TEST_REMOTE_KEEP_SECONDS", KEEP_SECONDS)
            .envs(environment.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log_file(&log))
            .spawn()
            .expect("spawn listener");
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::net::TcpStream::connect(&address).is_err() {
            assert!(
                child.try_wait().expect("poll listener").is_none(),
                "the listener exited before accepting connections"
            );
            assert!(Instant::now() < deadline, "the listener never accepted");
            std::thread::sleep(Duration::from_millis(100));
        }
        Self {
            child,
            address,
            log,
        }
    }

    fn logs(&self, text: &str, times: usize, within: Duration) {
        wait_for_log(&self.log, text, times, within);
    }

    /// The disk folders of the desktops this listener has, which a stop removes.
    fn desktops(&self, home: &Path) -> Vec<PathBuf> {
        let own = format!("kwin-mcp-{}-", self.child.id());
        std::fs::read_dir(home.join(".cache/kwin-mcp"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&own))
            .map(|entry| entry.path())
            .collect()
    }
}

/// Waits until `log` has `text` so many times.
fn wait_for_log(log: &Path, text: &str, times: usize, within: Duration) {
    wait_for(text, within, || {
        let log = std::fs::read_to_string(log).unwrap_or_default();
        log.matches(text).count() >= times
    });
}

/// Puts `image` in the place of the binary `program`, as an install does.
fn install(program: &Path, image: &[u8], mode: u32) {
    let new = program.with_extension("new");
    std::fs::write(&new, image).expect("write the new binary");
    std::fs::set_permissions(&new, std::fs::Permissions::from_mode(mode))
        .expect("set the mode of the new binary");
    std::fs::rename(&new, program).expect("install the new binary");
}

/// The binary under test with these texts spoiled. To a running server it is a
/// build from before them.
fn build_without(marks: &[&str]) -> Vec<u8> {
    let mut image = std::fs::read(binary()).expect("read the binary");
    for mark in marks {
        let at = image
            .windows(mark.len())
            .position(|window| window == mark.as_bytes())
            .unwrap_or_else(|| panic!("the binary has no text '{mark}'"));
        image[at] ^= 0x20;
    }
    image
}

/// Has the server that runs `program` re-execute itself.
fn touch(program: &Path) {
    std::fs::File::open(program)
        .and_then(|file| file.set_modified(std::time::SystemTime::now()))
        .expect("touch the server binary");
}

/// Waits until `done`.
fn wait_for(what: &str, within: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    next_id: u64,
    /// The instructions the server gave at `initialize`.
    instructions: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start(home: &Path) -> Self {
        Self::start_in(home, &[])
    }

    /// A server with these variables in its environment.
    fn start_in(home: &Path, environment: &[(&str, &str)]) -> Self {
        let mut command = kwin_mcp(home);
        command
            .envs(environment.iter().copied())
            .stderr(log_file(&log_path(home, "server")));
        Self::start_command(command)
    }

    /// A server that runs a private copy of the binary, which it re-executes
    /// when the copy changes, and logs to `server.log` in `home`. Returns the
    /// copy's path too.
    fn start_copy(home: &Path) -> (Self, PathBuf) {
        Self::start_copy_in(home, &[])
    }

    fn start_copy_in(home: &Path, environment: &[(&str, &str)]) -> (Self, PathBuf) {
        let program = home.join("bin/kwin-mcp");
        std::fs::create_dir_all(home.join("bin")).expect("create the private bin directory");
        std::fs::copy(binary(), &program).expect("copy kwin-mcp");
        let mut command = Command::new(&program);
        command
            .env("HOME", home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env_remove("XDG_CONFIG_HOME")
            .env("KWIN_MCP_BINARY", &program)
            .envs(environment.iter().copied())
            .stderr(std::fs::File::create(home.join("server.log")).expect("server log"));
        (Self::start_command(command), program)
    }

    fn start_command(mut command: Command) -> Self {
        let mut child = command
            .arg("--autoclean")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn kwin-mcp");
        let stdin = child.stdin.take().expect("server stdin");
        let stdout = BufReader::new(child.stdout.take().expect("server stdout"));
        let mut server = Self {
            child,
            stdin,
            stdout,
            next_id: 0,
            instructions: String::new(),
        };
        let reply = server.request("initialize", initialize_params());
        assert!(reply["result"].is_object(), "{reply}");
        server.instructions = reply["result"]["instructions"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        writeln!(
            server.stdin,
            "{}",
            json!({"jsonrpc":"2.0", "method":"notifications/initialized"})
        )
        .expect("send initialized");
        server
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.reply(id)
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        writeln!(
            self.stdin,
            "{}",
            json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
        )
        .expect("send request");
        self.stdin.flush().expect("flush request");
        id
    }

    fn reply(&mut self, id: u64) -> Value {
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).expect("read reply");
            assert!(read > 0, "server closed stdout before reply {id}");
            if let Ok(message) = serde_json::from_str::<Value>(&line)
                && message["id"] == id
            {
                return message;
            }
        }
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name":name, "arguments":arguments}))
    }

    /// Starts a session on `host` and returns its ID and sandbox PID.
    fn start_remote(&mut self, host: &str) -> (String, u64) {
        let (started, sandbox) = self.start_remote_with(host, json!({"width":1280, "height":720}));
        let session = started["session_id"].as_str().expect("session id");
        (session.to_owned(), sandbox)
    }

    /// Starts a session on `host` with these other session_start arguments,
    /// and returns what the start answered and the session's sandbox PID.
    fn start_remote_with(&mut self, host: &str, mut arguments: Value) -> (Value, u64) {
        arguments["host"] = json!(host);
        let started = self.tool("session_start", arguments);
        let session = started["result"]["structuredContent"]["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("no session id: {started}"))
            .to_owned();
        let listed = self.tool("session_list", json!({}));
        let mut record = Value::Null;
        for listed in listed["result"]["structuredContent"]["sessions"]
            .as_array()
            .expect("session records")
        {
            if listed["session_id"] == session.as_str() {
                record = listed.clone();
            }
        }
        // A session on this machine has its name there.
        assert!(
            host == "local" || record["host"] == host,
            "remote session not listed: {listed}"
        );
        assert_eq!(record["status"], "running", "{record}");
        let sandbox = record["sandbox_pid"].as_u64().expect("sandbox pid");
        (started["result"]["structuredContent"].clone(), sandbox)
    }
}

fn signal(child: &Child, name: &str) {
    let sent = Command::new("kill")
        .args([&format!("-{name}"), &child.id().to_string()])
        .status()
        .expect("run kill");
    assert!(sent.success(), "kill -{name}");
}

/// Waits until process `pid` is gone.
fn exited(pid: u64, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Path::new(&format!("/proc/{pid}")).exists() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    true
}

#[test]
fn the_listener_needs_the_secret_and_refuses_a_peer_without_it() {
    // No secret file: nothing listens.
    let bare = home_with_secret("bare", None);
    let refused = kwin_mcp(&bare)
        .args(["--listen", &format!("127.0.0.1:{}", free_port())])
        .stdin(Stdio::null())
        .output()
        .expect("run listener");
    assert!(!refused.status.success(), "listened without a secret file");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("remote-secret"),
        "{refused:?}"
    );

    // A peer holding another secret is turned away before any session starts.
    let listener_home = home_with_secret("listener", Some("listener-secret-0123456789"));
    let listener = Listener::start(&listener_home);
    let stranger_home = home_with_secret("stranger", Some("another-secret-0123456789"));
    let mut stranger = Server::start(&stranger_home);
    let started = stranger.tool("session_start", json!({"host":listener.address}));
    assert_eq!(
        started["error"]["data"]["reason"], "remote_host_unreachable",
        "{started}"
    );
    assert!(
        !started.to_string().contains("secret-0123456789"),
        "a secret leaked into the reply: {started}"
    );
    drop(stranger);
    drop(listener);
    for home in [bare, listener_home, stranger_home] {
        let _ = std::fs::remove_dir_all(home);
    }
}

/// The body of `GET path` on this machine's loopback `port`, by hand.
fn http_get(port: u16, path: &str) -> String {
    use std::io::Read;
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .expect("send request");
    // Chrome's DevTools server keeps the connection: read by Content-Length.
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).expect("read reply head");
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let length = head
        .lines()
        .filter_map(|line| line.strip_prefix("content-length:"))
        .filter_map(|value| value.trim().parse::<usize>().ok())
        .next()
        .unwrap_or_else(|| panic!("no Content-Length: {head}"));
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).expect("read reply body");
    String::from_utf8_lossy(&body).into_owned()
}

/// One CDP call over a WebSocket of its own to `url`.
fn cdp_call(url: &str, request: &Value) -> Value {
    let rest = url.strip_prefix("ws://").expect("ws URL");
    let (authority, path) = rest.split_once('/').expect("ws path");
    websocket_call(authority, &format!("/{path}"), "", request)
}

/// The `initialize` answer of the listener at `address`, on a control socket
/// of its own that presents `secret`.
fn listener_initialize(address: &str, secret: &str) -> Value {
    let request =
        json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":initialize_params()});
    websocket_call(
        address,
        "/",
        &format!("Authorization: Bearer {secret}\r\n"),
        &request,
    )
}

/// One message and its answer over a WebSocket of its own to `path` at `authority`.
fn websocket_call(authority: &str, path: &str, headers: &str, request: &Value) -> Value {
    let mut stream = websocket(authority, path, headers);
    websocket_send(&mut stream, request);
    websocket_read(&mut stream)
}

/// A WebSocket to `path` at `authority` by hand (RFC 6455). `headers` are more
/// handshake lines, each ending in CRLF.
fn websocket(authority: &str, path: &str, headers: &str) -> TcpStream {
    use std::io::Read;
    let mut stream = std::net::TcpStream::connect(authority).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: a2l3aW4tbWNwLTk2MS1rZXk=\r\nSec-WebSocket-Version: 13\r\n{headers}\r\n"
    )
    .expect("send upgrade");
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).expect("read upgrade");
        head.push(byte[0]);
    }
    assert!(
        head.starts_with(b"HTTP/1.1 101"),
        "{}",
        String::from_utf8_lossy(&head)
    );
    stream
}

/// Sends `message` as one masked text frame.
fn websocket_send(stream: &mut TcpStream, message: &Value) {
    let payload = message.to_string().into_bytes();
    let mask = [7u8, 3, 1, 9];
    let mut frame = vec![0x81];
    match u8::try_from(payload.len()) {
        Ok(length) if length < 126 => frame.push(0x80 | length),
        Ok(_) | Err(_) => {
            let length = u16::try_from(payload.len()).expect("a request under 64 KiB");
            frame.push(0x80 | 126);
            frame.extend_from_slice(&length.to_be_bytes());
        }
    }
    frame.extend_from_slice(&mask);
    frame.extend(
        payload
            .iter()
            .zip(mask.iter().cycle())
            .map(|(byte, key)| byte ^ key),
    );
    stream.write_all(&frame).expect("send frame");
}

/// The next message, in one unmasked frame.
fn websocket_read(stream: &mut TcpStream) -> Value {
    use std::io::Read;
    let mut header = [0u8; 2];
    stream.read_exact(&mut header).expect("frame header");
    let length = match header[1] & 0x7f {
        126 => {
            let mut extended = [0u8; 2];
            stream.read_exact(&mut extended).expect("frame length");
            usize::from(u16::from_be_bytes(extended))
        }
        127 => panic!("an unexpectedly long answer"),
        short => usize::from(short),
    };
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).expect("frame body");
    serde_json::from_slice(&body).expect("a JSON answer")
}

/// Asks the listener at `address` for a CDP socket to loopback `port`, sends
/// an HTTP request through it, and says whether the listener closed the
/// socket instead of carrying the request (#961).
fn tunnel_closes(address: &str, secret: &str, port: u16) -> bool {
    use std::io::Read;
    let mut stream = std::net::TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    write!(
        stream,
        "GET /cdp HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: a2l3aW4tbWNwLTk2MS1rZXk=\r\nSec-WebSocket-Version: 13\r\n\
         Authorization: Bearer {secret}\r\nx-kwin-mcp-cdp-port: {port}\r\n\r\n"
    )
    .expect("send upgrade");
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).expect("read upgrade");
        head.push(byte[0]);
    }
    assert!(
        head.starts_with(b"HTTP/1.1 101"),
        "{}",
        String::from_utf8_lossy(&head)
    );
    let payload = b"GET /json/version HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
    let mask = [5u8, 6, 7, 8];
    let mut frame = vec![0x82, 0x80 | u8::try_from(payload.len()).expect("short")];
    frame.extend_from_slice(&mask);
    frame.extend(
        payload
            .iter()
            .zip(mask.iter().cycle())
            .map(|(byte, key)| byte ^ key),
    );
    // A closed socket may refuse the frame already.
    let _ = stream.write_all(&frame);
    let mut first = [0u8; 1];
    // End of stream, a reset, or a close frame: nothing was carried.
    match stream.read(&mut first) {
        Ok(0) | Err(_) => true,
        Ok(_) => first[0] == 0x88,
    }
}

/// The listener's own answer to a session_start it refuses at once.
fn refused_start(server: &mut Server, host: &str) -> Value {
    server.tool(
        "session_start",
        json!({"host":host, "startup_timeout_seconds":0}),
    )
}

#[test]
fn a_restarted_listener_is_dialed_again_under_the_same_name() {
    let home = home_with_secret("redial", Some("redial-secret-0123456789"));
    let listener = Listener::start(&home);
    let host = listener.address.clone();
    let mut server = Server::start(&home);
    let answered = refused_start(&mut server, &host);
    assert!(
        answered["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("startup_timeout_seconds")),
        "the listener did not answer: {answered}"
    );
    // The listener stops and starts again on the same address (#960).
    drop(listener);
    let listener = Listener::start_at(&home, host.clone());
    for attempt in ["at once", "after the old connection ended"] {
        let answered = refused_start(&mut server, &host);
        assert!(
            answered["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("startup_timeout_seconds")),
            "{attempt}: the restarted listener was not dialed again: {answered}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    drop(server);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Konsole, and input devices"]
fn a_session_of_an_ended_connection_reports_it_and_a_new_one_starts() {
    let home = home_with_secret("lost", Some("lost-secret-0123456789"));
    let listener = Listener::start(&home);
    let host = listener.address.clone();
    let mut server = Server::start(&home);
    let (old, sandbox) = server.start_remote(&host);
    drop(listener);
    assert!(
        exited(sandbox, Duration::from_secs(30)),
        "the stopped listener left its session running"
    );
    let listener = Listener::start_at(&home, host.clone());
    let (new, _) = server.start_remote(&host);
    assert_ne!(old, new);
    let routed = server.tool("window_list", json!({"session_id":old}));
    assert_eq!(
        routed["error"]["data"]["reason"], "remote_connection_lost",
        "a session of the ended connection went to the new one: {routed}"
    );
    let listed = server.tool("session_list", json!({}));
    let sessions = listed["result"]["structuredContent"]["sessions"]
        .as_array()
        .expect("session records");
    let status = |id: &str| {
        sessions
            .iter()
            .filter(|record| record["session_id"] == id)
            .map(|record| record["status"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(status(&old), [json!("connection_lost")], "{listed}");
    assert_eq!(status(&new), [json!("running")], "{listed}");
    let cleared = server.tool("session_stop", json!({"session_id":old}));
    assert_eq!(
        cleared["result"]["structuredContent"]["session_status"], "connection_lost",
        "{cleared}"
    );
    let stopped = server.tool("session_stop", json!({"session_id":new}));
    assert!(stopped["error"].is_null(), "{stopped}");
    drop(server);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn a_remote_browsers_cdp_port_is_reachable_on_the_callers_loopback() {
    // #961: cdp_port named a port of the session machine's loopback, which a
    // CDP client on the caller's machine could not reach.
    let home = home_with_secret("cdp", Some("cdp-secret-0123456789"));
    let listener = Listener::start(&home);
    let host = listener.address.clone();
    let (mut server, program) = Server::start_copy(&home);
    let (session, _) = server.start_remote(&host);
    let launched = server.tool(
        "launch_app",
        json!({"session_id":session, "window_timeout_seconds":40,
            "command":"google-chrome-stable --user-data-dir=/tmp/profile-961 about:blank"}),
    );
    let content = &launched["result"]["structuredContent"];
    assert_eq!(content["cdp"], true, "{launched}");
    let port = content["cdp_port"]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
        .expect("cdp_port");
    let forwarded = &content["cdp_forwarded_from"];
    assert_eq!(forwarded["host"], host, "{launched}");
    // Here the listener's machine is this one, whose loopback has the
    // session's port already: the forward takes another.
    assert_ne!(forwarded["port"], port, "{launched}");

    // Plain HTTP and a CDP WebSocket both cross the forward.
    let version: Value =
        serde_json::from_str(&http_get(port, "/json/version")).expect("version JSON");
    assert!(
        version["Browser"]
            .as_str()
            .is_some_and(|name| name.contains("Chrome")),
        "{version}"
    );
    let url = version["webSocketDebuggerUrl"]
        .as_str()
        .expect("browser URL");
    assert!(url.contains(&format!("127.0.0.1:{port}/")), "{url}");
    let answer = cdp_call(url, &json!({"id":1, "method":"Browser.getVersion"}));
    assert_eq!(answer["id"], 1, "{answer}");
    assert!(answer["result"]["product"].is_string(), "{answer}");

    // A re-execution, which every install causes, keeps the forward on its port.
    touch(&program);
    let log = home.join("server.log");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !std::fs::read_to_string(&log)
        .unwrap_or_default()
        .contains("reload: kept the connection")
    {
        assert!(Instant::now() < deadline, "the server did not re-execute");
        std::thread::sleep(Duration::from_millis(250));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            Instant::now() < deadline,
            "the forward did not come back on {port}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let again: Value =
        serde_json::from_str(&http_get(port, "/json/version")).expect("version JSON");
    assert_eq!(
        again["webSocketDebuggerUrl"],
        version["webSocketDebuggerUrl"]
    );

    // The listener joins a peer only to a session's CDP port, never to
    // another service on its loopback: here an HTTP server that would answer.
    let service = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a service");
    let other = service.local_addr().expect("service address").port();
    std::thread::spawn(move || {
        for stream in service.incoming().map_while(Result::ok) {
            // Up to the blank line: a socket closed with a request unread resets
            // the connection, and the client may still be writing (#1118).
            let mut request = BufReader::new(&stream);
            let mut line = String::new();
            while request.read_line(&mut line).is_ok_and(|read| read > 2) {
                line.clear();
            }
            let _ = (&stream).write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        }
    });
    assert_eq!(http_get(other, "/"), "ok", "the service does not answer");
    let secret = "cdp-secret-0123456789";
    assert!(
        tunnel_closes(&listener.address, secret, other),
        "the listener joined a peer to a port that is no session's"
    );
    assert!(
        !tunnel_closes(
            &listener.address,
            secret,
            forwarded["port"]
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
                .expect("remote port")
        ),
        "the listener refused the session's own CDP port"
    );
    let stopped = server.tool("session_stop", json!({"session_id":session}));
    assert!(stopped["error"].is_null(), "{stopped}");
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", port)).is_err(),
        "the forward outlived its session"
    );
    drop(server);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Konsole, and input devices"]
fn a_session_runs_on_the_listener_and_ends_with_its_owner() {
    let home = home_with_secret("session", Some("shared-secret-0123456789"));
    let mut listener = Listener::start(&home);
    let listener_pid = listener.child.id();
    let host = listener.address.clone();
    let mut server = Server::start(&home);

    let (session, sandbox) = server.start_remote(&host);
    assert!(
        session.starts_with(&format!("s{listener_pid}-")),
        "the session does not belong to the listener: {session}"
    );

    let launched = server.tool(
        "launch_app",
        json!({"session_id":session, "command":"konsole", "window_timeout_seconds":40}),
    );
    assert!(launched["error"].is_null(), "not routed: {launched}");
    let windows = server.tool("window_list", json!({"session_id":session}));
    assert!(windows["error"].is_null(), "not routed: {windows}");
    let listed = windows["result"]["structuredContent"]["windows"]
        .as_array()
        .expect("windows");
    assert!(!listed.is_empty(), "the remote session lists no window");
    let shot = server.tool("screenshot", json!({"session_id":session, "inline":true}));
    assert!(shot["error"].is_null(), "not routed: {shot}");
    let image = shot["result"]["content"]
        .as_array()
        .is_some_and(|content| content.iter().any(|part| part["type"] == "image"));
    assert!(image, "the remote screenshot carries no image: {shot}");
    // save_as names a path of this machine, where the caller reads it (#971).
    let kept = home.join("kept-971.png");
    let saved = server.tool("screenshot", json!({"session_id":session, "save_as":kept}));
    let content = &saved["result"]["structuredContent"];
    assert_eq!(content["saved_as"], json!(kept), "{saved}");
    let png = std::fs::read(&kept).expect("the screenshot saved on this machine");
    assert!(png.starts_with(b"\x89PNG"), "not a PNG");
    let images = saved["result"]["content"].as_array().map_or(0, |content| {
        content
            .iter()
            .filter(|part| part["type"] == "image")
            .count()
    });
    assert_eq!(images, 0, "an image the caller did not ask for: {saved}");
    let again = server.tool("screenshot", json!({"session_id":session, "save_as":kept}));
    assert_eq!(
        again["error"]["data"]["reason"], "save_as_exists",
        "{again}"
    );

    // The viewer of a remote session is covered by remote_viewer_e2e.rs.
    let stopped = server.tool("session_stop", json!({"session_id":session}));
    assert!(stopped["error"].is_null(), "{stopped}");
    assert!(
        exited(sandbox, Duration::from_secs(20)),
        "session_stop left the remote sandbox running"
    );

    // The owning server ends as it should: its second session ends with it.
    let (_, owned) = server.start_remote(&host);
    signal(&server.child, "TERM");
    server.child.wait().expect("reap the owning server");
    assert!(
        exited(owned, Duration::from_secs(12)),
        "the listener kept a session whose owner said goodbye"
    );

    // Another one dies. The listener cannot tell that from a broken network:
    // the session waits for its owner and ends after a while (#1082).
    let mut server = Server::start(&home);
    let (_, orphan) = server.start_remote(&host);
    server.child.kill().expect("kill the owning server");
    server.child.wait().expect("reap the owning server");
    assert!(
        !exited(orphan, Duration::from_secs(5)),
        "the session did not wait for its owner"
    );
    assert!(
        exited(orphan, Duration::from_secs(45)),
        "the listener kept a session whose owner is gone"
    );
    assert!(
        listener.child.try_wait().expect("poll listener").is_none(),
        "the listener exited with its peer"
    );
    drop(server);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

/// Changes this machine's address in a network namespace of its own, and says
/// where the listener is after each change.
const ADDRESSES: &str = r#"
server=$1
ip link set lo up
"$server" --listen 10.78.0.0/24:4700 --autoclean 2> "$HOME/listen.log" &
at() {
	for _ in $(seq 100); do
		ss -ltnH | grep -q " $1:4700 " && { echo "listens on $1"; return; }
		sleep 0.1
	done
	echo "nothing on $1"
}
sleep 1
echo "before: $(ss -ltnH | grep -c :4700) listening, $(jobs -r | wc -l) running"
ip address add 10.78.0.5/24 dev lo
at 10.78.0.5
ip address del 10.78.0.5/24 dev lo
ip address add 10.78.0.9/24 dev lo
at 10.78.0.9
ip address add 10.99.0.1/24 dev lo
echo "after: $(ss -ltnH | grep -c :4700) listening, $(jobs -r | wc -l) running"
kill %1
"#;

#[test]
#[ignore = "requires unprivileged user namespaces, unshare, ip, and ss"]
fn a_listener_on_a_network_follows_the_address_of_its_machine() {
    let home = home_with_secret("lease", Some("lease-secret-0123456789"));
    let output = Command::new("unshare")
        .args(["--map-root-user", "--net", "bash", "-c", ADDRESSES, "bash"])
        .arg(binary())
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("run unshare");
    let printed = String::from_utf8_lossy(&output.stdout).into_owned();
    let log = std::fs::read_to_string(home.join("listen.log")).unwrap_or_default();
    assert_eq!(
        printed.lines().collect::<Vec<_>>(),
        [
            "before: 0 listening, 1 running",
            "listens on 10.78.0.5",
            "listens on 10.78.0.9",
            "after: 1 listening, 1 running",
        ],
        "{log}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = std::fs::remove_dir_all(home);
}

// ── The machine with the most room (#1075) ──────────────────────────────

/// A machine: its name, whether it has room, and its available MiB.
type Row = (&'static str, bool, u64);

/// Stands in for the daemon that knows the room of the machines: it answers the
/// messages that src/placement.rs sends. `rows` has the machines, best first, and
/// `said` every message it got.
struct Placement {
    socket: PathBuf,
    rows: Arc<Mutex<Vec<Row>>>,
    said: Arc<Mutex<Vec<Value>>>,
}

impl Placement {
    /// The daemon of the machine `here`.
    fn start(home: &Path, here: &'static str) -> Self {
        let socket = home.join("placement.sock");
        let listener =
            std::os::unix::net::UnixListener::bind(&socket).expect("placement daemon's socket");
        let placement = Self {
            socket,
            rows: Arc::default(),
            said: Arc::default(),
        };
        let (rows, said) = (placement.rows.clone(), placement.said.clone());
        std::thread::spawn(move || {
            for mut caller in listener.incoming().flatten() {
                let mut line = String::new();
                BufReader::new(&caller)
                    .read_line(&mut line)
                    .expect("a message");
                let message: Value = serde_json::from_str(&line).expect("a message in JSON");
                let answer = Self::answer(here, &rows.lock().expect("rows"), &message);
                said.lock().expect("messages").push(message);
                // A caller that is gone already does not matter.
                let _ = writeln!(caller, "{answer}");
            }
        });
        placement
    }

    fn answer(here: &str, rows: &[Row], message: &Value) -> Value {
        if message["op"] != "place" {
            return json!({"v":1, "id":message["id"], "ok":true});
        }
        let counts = |name: &str| match message["target"].as_str() {
            Some("local") => name == here,
            Some(target) => name == target,
            None => !message["not"]
                .as_array()
                .is_some_and(|not| not.iter().any(|gone| gone == name)),
        };
        let asked: Vec<_> = rows.iter().filter(|(name, ..)| counts(name)).collect();
        let targets: Vec<Value> = asked
            .iter()
            .map(|(name, room, mib)| {
                json!({
                    "name":name, "room":room, "available_mib":mib, "idle_cpu_percent":50,
                    "disk_waits_percent":0, "pending":0, "reason":format!("{mib} MiB available"),
                })
            })
            .collect();
        let Some((name, ..)) = asked.iter().find(|(_, room, _)| *room) else {
            return json!({
                "v":1, "id":message["id"], "ok":false, "error":"no_room", "text":"none", "targets":targets,
            });
        };
        json!({
            "v":1, "id":message["id"], "ok":true, "target":name, "here":*name == here,
            "lease":format!("{name}-lease"), "targets":targets,
        })
    }

    fn order(&self, rows: &[Row]) {
        *self.rows.lock().expect("rows") = rows.to_vec();
    }

    /// What was said since the last call, once a message `op` is among it.
    fn said_until(&self, op: &str) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut said = self.said.lock().expect("messages");
            if said.iter().any(|message| message["op"] == op) {
                return std::mem::take(&mut *said);
            }
            assert!(Instant::now() < deadline, "no {op} came: {said:?}");
            drop(said);
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The lease and the process of the only `bind` in `said`.
fn bound(said: &[Value]) -> (&str, u64) {
    let mut binds = said.iter().filter(|message| message["op"] == "bind");
    let bind = binds.next().expect("a bind");
    assert!(binds.next().is_none(), "two binds: {said:?}");
    (
        bind["lease"].as_str().expect("a lease"),
        bind["pid"].as_u64().expect("a process"),
    )
}

/// Starts a session, checks that `lease` was tied to a process of its desktop,
/// and stops it. Returns its ID, its `placement` and what the daemon was told.
fn placed_session(
    server: &mut Server,
    placement: &Placement,
    lease: &str,
    arguments: Value,
) -> (String, Value, Vec<Value>) {
    let started = server.tool("session_start", arguments);
    let content = started["result"]["structuredContent"].clone();
    let session = content["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no session id: {started}"))
        .to_owned();
    let said = placement.said_until("bind");
    let (bound_lease, pid) = bound(&said);
    assert_eq!(bound_lease, lease, "{said:?}");
    // The process is one of this desktop, so its end frees the room.
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).expect("a live process");
    let scope = format!("kwin-mcp-{}.scope", session.trim_start_matches('s'));
    assert!(cgroup.contains(&scope), "{session}: {pid} is in {cgroup}");
    let stopped = server.tool("session_stop", json!({"session_id":session}));
    assert!(stopped["error"].is_null(), "{stopped}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Path::new(&format!("/proc/{pid}")).exists() {
        assert!(Instant::now() < deadline, "{pid} outlived {session}");
        std::thread::sleep(Duration::from_millis(50));
    }
    (session, content["placement"].clone(), said)
}

/// A session_start result's `placement`, after its session was stopped.
fn placement_of(server: &mut Server, arguments: Value) -> (String, Value) {
    let started = server.tool("session_start", arguments);
    let content = started["result"]["structuredContent"].clone();
    let session = content["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no session id: {started}"))
        .to_owned();
    let stopped = server.tool("session_stop", json!({"session_id":session}));
    assert!(stopped["error"].is_null(), "{stopped}");
    (session, content["placement"].clone())
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn a_session_without_a_host_goes_to_the_machine_with_the_most_room() {
    let home = home_with_secret("place", Some("place-secret-0123456789"));
    std::fs::create_dir_all(home.join("project")).expect("project directory");
    let placement = Placement::start(&home, "desk");
    let list = home.join(".config/kwin-mcp/session-hosts.json");
    let listener = Listener::start(&home);
    let elsewhere = format!("s{}-", listener.child.id());
    // `desk` needs no entry: the daemon says that it is this machine.
    std::fs::write(
        &list,
        json!({"daemon": placement.socket, "hosts": {
            "rack": listener.address, "gone": format!("127.0.0.1:{}", free_port()),
        }})
        .to_string(),
    )
    .expect("write the list of machines");
    let mut server = Server::start(&home);
    let here = format!("s{}-", server.child.id());
    let small = json!({"width":1024, "height":768});

    // The listener of the best machine does not answer and the list does not have
    // the second, so the third is taken, and the other two get their room back.
    placement.order(&[
        ("gone", true, 9000),
        ("new", true, 8000),
        ("rack", true, 5000),
        ("desk", true, 100),
    ]);
    let (session, chosen, said) =
        placed_session(&mut server, &placement, "rack-lease", small.clone());
    assert!(session.starts_with(&elsewhere), "{session}: {chosen}");
    assert_eq!(chosen["host"], "rack", "{chosen}");
    assert_eq!(chosen["available_mib"], 5000.0, "{chosen}");
    assert_eq!(chosen["passed_over"][0]["host"], "gone", "{chosen}");
    assert_eq!(chosen["passed_over"][1]["host"], "new", "{chosen}");
    let ended: Vec<_> = said
        .iter()
        .filter(|message| message["op"] == "end")
        .map(|message| (message["target"].as_str(), message["lease"].as_str()))
        .collect();
    assert_eq!(
        ended,
        [
            (Some("gone"), Some("gone-lease")),
            (Some("new"), Some("new-lease"))
        ]
    );
    let asked: Vec<_> = said
        .iter()
        .filter(|message| message["op"] == "place")
        .collect();
    assert_eq!(asked.len(), 3, "{said:?}");
    assert_eq!(asked[0]["for"], "kwin-mcp desktop", "{said:?}");
    assert_eq!(asked[0]["needs"]["memory_mib"], 1152, "{said:?}");

    // A session that needs a directory of this machine stays here.
    let mut tied = small.clone();
    tied["writable_paths"] = json!([home.join("project")]);
    let (session, chosen, said) =
        placed_session(&mut server, &placement, "desk-lease", tied.clone());
    assert!(session.starts_with(&here), "{session}: {chosen}");
    assert_eq!(chosen["host"], "desk", "{chosen}");
    assert_eq!(
        chosen["why"], "writable_paths needs this machine",
        "{chosen}"
    );
    assert_eq!(said[0]["target"], "local", "{said:?}");

    // Room for a session that does not start is given back.
    let mut broken = small.clone();
    broken["writable_paths"] = json!(["/not/below/home"]);
    let failed = server.tool("session_start", broken);
    assert!(failed["error"].is_object(), "{failed}");
    let said = placement.said_until("end");
    assert!(
        said.iter()
            .any(|message| message["op"] == "end" && message["lease"] == "desk-lease"),
        "{said:?}"
    );
    assert!(
        !said.iter().any(|message| message["op"] == "bind"),
        "{said:?}"
    );

    // Nothing starts where there is no room, and the refusal has the numbers.
    placement.order(&[
        ("rack", false, 700),
        ("desk", false, 300),
        ("gone", false, 0),
    ]);
    for arguments in [small.clone(), tied] {
        let refused = server.tool("session_start", arguments);
        assert_eq!(
            refused["error"]["data"]["reason"], "no_machine_has_room",
            "{refused}"
        );
        assert!(
            refused["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("desk: 300 MiB available")),
            "{refused}"
        );
    }
    placement.said_until("place");

    // The caller's own word wins over a full machine; no room was taken there.
    let mut local = small.clone();
    local["host"] = json!("local");
    let (session, chosen) = placement_of(&mut server, local);
    assert!(session.starts_with(&here), "{session}: {chosen}");
    assert_eq!(chosen["host"], "desk", "{chosen}");
    let mut named = small.clone();
    named["host"] = json!(listener.address);
    let (session, chosen) = placement_of(&mut server, named);
    assert!(session.starts_with(&elsewhere), "{session}: {chosen}");
    assert_eq!(chosen["host"], "rack", "{chosen}");
    let said = placement.said_until("place");
    assert!(
        said.iter().all(|message| message["op"] == "place"),
        "{said:?}"
    );

    // A daemon that is gone keeps no session from starting here, and the result
    // says why.
    let moved = home.join("moved.sock");
    std::fs::rename(&placement.socket, &moved).expect("take the socket away");
    let (session, chosen) = placement_of(&mut server, small.clone());
    assert!(session.starts_with(&here), "{session}: {chosen}");
    assert!(
        chosen["why"]
            .as_str()
            .is_some_and(|why| why.contains("cannot be asked")),
        "{chosen}"
    );
    std::fs::rename(&moved, &placement.socket).expect("bring the socket back");

    // Without a list a session runs here, as before, and nobody is asked.
    std::fs::remove_file(&list).expect("remove the list");
    let (session, chosen) = placement_of(&mut server, small);
    assert!(session.starts_with(&here), "{session}");
    assert!(chosen.is_null(), "{chosen}");
    assert!(
        placement.said.lock().expect("messages").is_empty(),
        "the daemon was asked without a list"
    );
    drop(server);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

// ── A lost connection (#1082) ───────────────────────────────────────────

/// The network between a server and a listener: it passes connections on, and the
/// end of each, until it is cut.
struct Network {
    address: String,
    state: Arc<Mutex<NetworkState>>,
}

#[derive(Default)]
struct NetworkState {
    cut: bool,
    /// The two ends of each connection by its number: the server's and the listener's.
    connections: std::collections::BTreeMap<usize, (TcpStream, TcpStream)>,
    /// The listener's ends it was not told the end of. They stay open.
    silent: Vec<TcpStream>,
}

impl Network {
    fn to(listener: &str) -> Self {
        let entrance = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the network");
        let address = entrance.local_addr().expect("network address").to_string();
        let state = Arc::new(Mutex::new(NetworkState::default()));
        let (shared, target) = (state.clone(), listener.to_owned());
        std::thread::spawn(move || {
            for (number, near) in entrance.incoming().flatten().enumerate() {
                let mut state = shared.lock().expect("network state");
                if state.cut {
                    continue;
                }
                let far = TcpStream::connect(&target).expect("reach the listener");
                for (from, to) in [(&near, &far), (&far, &near)] {
                    let (mut from, mut to) = (
                        from.try_clone().expect("clone a stream"),
                        to.try_clone().expect("clone a stream"),
                    );
                    let shared = shared.clone();
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        // One side has ended the connection, and the other one learns of
                        // it, unless it was cut: then only `reset` says who does.
                        let state = shared.lock().expect("network state");
                        if state.connections.contains_key(&number) {
                            let _ = to.shutdown(Shutdown::Write);
                        }
                    });
                }
                state.connections.insert(number, (near, far));
            }
        });
        Self { address, state }
    }

    /// Ends every connection for the server. The listener is told only with
    /// `told`: a real gap can last longer on one side than on the other.
    fn cut(&self, told: bool) {
        self.state.lock().expect("network state").cut = true;
        self.reset(told);
    }

    /// The same for the connections there are now; a new one passes at once.
    fn reset(&self, told: bool) {
        let mut state = self.state.lock().expect("network state");
        // Two of its fields at once, which the guard itself does not give.
        let state = &mut *state;
        for (near, far) in std::mem::take(&mut state.connections).into_values() {
            let _ = near.shutdown(Shutdown::Both);
            if told {
                let _ = far.shutdown(Shutdown::Both);
            } else {
                state.silent.push(far);
            }
        }
    }

    fn mend(&self) {
        self.state.lock().expect("network state").cut = false;
    }
}

/// The record of `session` in session_list, waited for until `status` is there.
fn record_with_status(server: &mut Server, session: &str, status: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let listed = server.tool("session_list", json!({}));
        let record = listed["result"]["structuredContent"]["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|record| record["session_id"] == session)
            .cloned()
            .unwrap_or_default();
        if record["status"] == status {
            return record;
        }
        assert!(Instant::now() < deadline, "not {status}: {listed}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The windows of `session`.
fn windows(server: &mut Server, session: &str) -> Vec<Value> {
    let listed = server.tool("window_list", json!({"session_id":session}));
    assert!(listed["error"].is_null(), "{listed}");
    listed["result"]["structuredContent"]["windows"]
        .as_array()
        .expect("windows")
        .iter()
        .map(|window| window["id"].clone())
        .collect()
}

/// Opens Konsole in `session` and returns the windows there are then.
fn open_konsole(server: &mut Server, session: &str) -> Vec<Value> {
    let launched = server.tool(
        "launch_app",
        json!({"session_id":session, "command":"konsole", "window_timeout_seconds":40}),
    );
    assert!(launched["error"].is_null(), "{launched}");
    let open = windows(server, session);
    assert!(!open.is_empty(), "Konsole has no window");
    open
}

/// A network namespace whose only way to this machine is a pasta of its own.
/// While that stands still, packets vanish and no connection ends.
struct Way {
    namespace: Child,
    pasta: Child,
}

impl Drop for Way {
    fn drop(&mut self) {
        for child in [&mut self.pasta, &mut self.namespace] {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Way {
    /// This machine's loopback, seen from the namespace.
    const HERE: &str = "10.78.0.1";

    fn open() -> Self {
        let mut namespace = Command::new("unshare")
            .args(["--map-current-user", "--net", "cat"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("run unshare");
        // cat answers once unshare has become it, in the namespace.
        let mut answer = String::new();
        let mut input = namespace.stdin.as_ref().expect("stdin of cat");
        writeln!(input, "ready").expect("write to cat");
        BufReader::new(namespace.stdout.as_mut().expect("stdout of cat"))
            .read_line(&mut answer)
            .expect("read from cat");
        assert_eq!(answer, "ready\n");
        let pasta = Command::new("pasta")
            .args(["--config-net", "--ipv4-only", "--quiet", "--foreground"])
            .args(["--address", "10.78.0.5", "--netmask", "24"])
            .args(["--gateway", Self::HERE])
            .args(["-t", "none", "-u", "none", "-T", "none", "-U", "none"])
            .arg(namespace.id().to_string())
            .spawn()
            .expect("run pasta");
        let way = Self { namespace, pasta };
        wait_for(
            "pasta to configure the namespace",
            Duration::from_secs(10),
            || {
                let addresses = way
                    .enter()
                    .args(["ip", "-brief", "address"])
                    .output()
                    .expect("run ip");
                String::from_utf8_lossy(&addresses.stdout).contains("10.78.0.5")
            },
        );
        way
    }

    /// A command that runs its arguments in the namespace.
    fn enter(&self) -> Command {
        let mut command = Command::new("nsenter");
        command
            .args(["--preserve-credentials", "--user", "--net", "--target"])
            .arg(self.namespace.id().to_string());
        command
    }
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Konsole, and user namespaces; takes two minutes"]
fn a_gap_that_ends_no_connection_is_noticed_and_outlived() {
    let home = home_with_secret("silent", Some("silent-secret-0123456789"));
    let listener = Listener::start_in(
        &home,
        &["--autoclean"],
        &[("KWIN_MCP_TEST_REMOTE_KEEP_SECONDS", "300")],
    );
    let port = listener.address.rsplit(':').next().expect("port");
    let host = format!("{}:{port}", Way::HERE);
    let way = Way::open();
    let mut command = way.enter();
    command
        .arg(binary())
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env_remove("XDG_CONFIG_HOME")
        .stderr(log_file(&log_path(&home, "server")));
    let mut server = Server::start_command(command);
    let (session, sandbox) = server.start_remote(&host);
    let before = open_konsole(&mut server, &session);
    let reason = |answer: &Value| answer["error"]["data"]["reason"].clone();

    signal(&way.pasta, "STOP");
    // This one goes into the gap, and nothing says so before the keepalive does.
    let sent = server.tool("window_list", json!({"session_id":session}));
    assert_eq!(reason(&sent), "remote_connection_failed", "{sent}");
    let record = record_with_status(&mut server, &session, "reconnecting");
    assert_eq!(record["host"], host, "{record}");
    let unsent = server.tool("window_list", json!({"session_id":session}));
    assert_eq!(
        reason(&unsent),
        "remote_connection_reconnecting",
        "{unsent}"
    );
    assert_eq!(unsent["error"]["data"]["retry_safe"], true, "{unsent}");

    signal(&way.pasta, "CONT");
    let record = record_with_status(&mut server, &session, "running");
    assert_eq!(record["sandbox_pid"], sandbox, "{record}");
    assert_eq!(windows(&mut server, &session), before);
    let stopped = server.tool("session_stop", json!({"session_id":session}));
    assert!(stopped["error"].is_null(), "{stopped}");
    assert!(exited(sandbox, Duration::from_secs(20)));

    drop(server);
    drop(way);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Konsole, and input devices"]
fn a_session_and_its_application_outlive_a_lost_connection() {
    let home = home_with_secret("gap", Some("gap-secret-0123456789"));
    let listener = Listener::start(&home);
    let network = Network::to(&listener.address);
    let mut server = Server::start(&home);
    let host = network.address.clone();
    let (session, sandbox) = server.start_remote(&host);
    let before = open_konsole(&mut server, &session);

    // Once the listener learns of the loss, and once it does not and still
    // holds the old connection when the server is back.
    for told in [true, false] {
        network.cut(told);
        let record = record_with_status(&mut server, &session, "reconnecting");
        assert_eq!(record["host"], host, "{record}");
        network.mend();
        let record = record_with_status(&mut server, &session, "running");
        assert_eq!(record["sandbox_pid"], sandbox, "{record}");
        assert_eq!(
            windows(&mut server, &session),
            before,
            "listener told: {told}"
        );
    }

    // A server with the same shared secret does not get them.
    let mut other = Server::start(&home);
    let (own, _) = other.start_remote(&listener.address);
    let listed = other.tool("session_list", json!({}));
    let seen: Vec<_> = listed["result"]["structuredContent"]["sessions"]
        .as_array()
        .expect("session records")
        .iter()
        .map(|record| record["session_id"].clone())
        .collect();
    assert_eq!(seen, [json!(own)], "{listed}");
    let stopped = other.tool("session_stop", json!({"session_id":own}));
    assert!(stopped["error"].is_null(), "{stopped}");

    let stopped = server.tool("session_stop", json!({"session_id":session}));
    assert!(stopped["error"].is_null(), "{stopped}");
    assert!(exited(sandbox, Duration::from_secs(20)));
    drop(other);
    drop(server);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, and pasta"]
fn a_start_whose_connection_is_lost_leaves_no_desktop() {
    let home = home_with_secret("unanswered", Some("unanswered-secret-0123456789"));
    // Each start stands still for a while, in which its connection is lost. A
    // desktop that only waits for its caller would outlast the test.
    let listener = Listener::start_in(
        &home,
        &["--autoclean"],
        &[
            ("KWIN_MCP_TEST_STARTUP_DELAY_STAGE", "after-bwrap"),
            ("KWIN_MCP_TEST_STARTUP_DELAY_MS", "4000"),
            ("KWIN_MCP_TEST_REMOTE_KEEP_SECONDS", "300"),
        ],
    );
    let network = Network::to(&listener.address);
    let (mut server, program) = Server::start_copy(&home);
    let under_way = "session_start: test delay at after-bwrap";
    let started = "session_start: EIS ready";
    let gone = Duration::from_secs(30);
    let mut lose_a_start = |number: usize, told: bool| {
        let start = server.send(
            "tools/call",
            json!({"name":"session_start", "arguments":{"host":network.address}}),
        );
        listener.logs(under_way, number, Duration::from_secs(30));
        assert_eq!(listener.desktops(&home).len(), 1);
        network.cut(told);
        let answer = server.reply(start);
        assert_eq!(
            answer["error"]["data"]["reason"], "remote_host_unreachable",
            "{answer}"
        );
    };

    // The listener learns of the loss during the start, and the caller stays away.
    lose_a_start(1, true);
    wait_for("the listener to stop its desktop", gone, || {
        listener.desktops(&home).is_empty()
    });
    network.mend();

    // Only the caller knows, and it is back before the start has ended.
    lose_a_start(2, false);
    network.mend();
    wait_for("the desktop to go after the caller's return", gone, || {
        listener.desktops(&home).is_empty()
    });

    // Only the caller knows, and the listener gave its answer to nobody.
    lose_a_start(3, false);
    listener.logs(started, 3, Duration::from_secs(30));
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(listener.desktops(&home).len(), 1);
    network.mend();
    wait_for("the caller to have the desktop stopped", gone, || {
        listener.desktops(&home).is_empty()
    });

    // The same, and the caller is replaced before it is back.
    lose_a_start(4, false);
    listener.logs(started, 4, Duration::from_secs(30));
    std::thread::sleep(Duration::from_secs(2));
    touch(&program);
    let log = home.join("server.log");
    wait_for_log(&log, "reload: reattached", 1, Duration::from_secs(60));
    assert_eq!(listener.desktops(&home).len(), 1);
    network.mend();
    wait_for("the next image to have it stopped", gone, || {
        listener.desktops(&home).is_empty()
    });

    drop(server);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

/// What the lifecycle log at `home` says about the end of `session`.
fn recorded_ends(home: &Path, session: &str) -> Vec<[Value; 2]> {
    std::fs::read_to_string(home.join(".local/state/kwin-mcp/session-lifecycle-v2.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| record["session_id"] == session)
        .map(|record| [record["state"].clone(), record["workdir_cleanup"].clone()])
        .collect()
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, and pasta; takes over a minute"]
fn a_stop_under_way_is_finished_when_its_caller_comes_back_or_leaves() {
    let home = home_with_secret("expiry", Some("expiry-secret-0123456789"));
    let ttl = ["--ttl", "1"];
    let listener = Listener::start_in(&home, &ttl, &[("KWIN_MCP_TEST_REMOTE_KEEP_SECONDS", "300")]);
    let network = Network::to(&listener.address);
    let mut command = kwin_mcp(&home);
    command
        .args(ttl)
        .stderr(log_file(&log_path(&home, "local")));
    let mut local = Server::start_command(command);
    let mut server = Server::start(&home);
    // Three desktops that expire after a minute, one after the other. A stopped
    // compositor does not answer the request to close its windows, so each stop
    // stands still for 3 seconds before it ends the desktop's processes.
    let host = network.address.clone();
    let start = |server: &mut Server, host: &str| {
        let (session, sandbox) = server.start_remote(host);
        let stopped = Command::new("kill")
            .args(["-STOP", &compositor(sandbox)])
            .status()
            .expect("run kill");
        assert!(stopped.success(), "stop the compositor of {session}");
        (session, sandbox)
    };
    let here = start(&mut local, "local");
    let first = start(&mut server, &host);
    let second = start(&mut server, &host);
    let expiring = |server: &mut Server, session: &str| {
        record_with_status(server, session, "expired");
        let ends = recorded_ends(&home, session);
        assert!(ends.is_empty(), "the stop was over already: {ends:?}");
    };

    // The client of a server ends in the middle of the stop, a caller comes back
    // to its listener, and it leaves.
    expiring(&mut local, &here.0);
    signal(&local.child, "TERM");
    expiring(&mut server, &first.0);
    network.reset(true);
    expiring(&mut server, &second.0);
    signal(&server.child, "TERM");

    let whole = [[json!("session_expired"), json!("removed")]];
    for (session, sandbox) in [&here, &first, &second] {
        assert!(
            exited(*sandbox, Duration::from_secs(30)),
            "the desktop of {session} was left half stopped"
        );
        wait_for("the end to be recorded", Duration::from_secs(30), || {
            !recorded_ends(&home, session).is_empty()
        });
        assert_eq!(recorded_ends(&home, session), whole, "{session}");
    }
    // The end of a server hides a stop that was cut: the processes end with it, and
    // the record is written. What is missing then are the stages of the stop, the
    // one that saves the cookies among them.
    let last_stage = "teardown: deleting the session's overlay and runtime files";
    let whole_stops = |log: &Path| {
        let log = std::fs::read_to_string(log).unwrap_or_default();
        log.matches(last_stage).count()
    };
    assert_eq!(whole_stops(&log_path(&home, "local")), 1);
    assert_eq!(whole_stops(&listener.log), 2);

    drop(local);
    drop(server);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

/// A listener that keeps the sessions of a lost caller for longer than a test runs.
fn patient_listener(home: &Path) -> Listener {
    let keep = [("KWIN_MCP_TEST_REMOTE_KEEP_SECONDS", "300")];
    Listener::start_in(home, &["--autoclean"], &keep)
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, and pasta"]
fn a_reload_that_fails_keeps_the_sessions() {
    let home = home_with_secret("failed-reload", Some("failed-reload-secret-0123456789"));
    let listener = patient_listener(&home);
    let network = Network::to(&listener.address);
    let (mut server, program) = Server::start_copy(&home);
    let (session, sandbox) = server.start_remote(&network.address);

    // It has none of the marks, so the listener hears that this server ends with
    // its connection, and then the exec fails.
    install(&program, b"\x7fELF, and no more", 0o644);
    let log = home.join("server.log");
    wait_for_log(
        &log,
        "reload: re-execution failed",
        1,
        Duration::from_secs(60),
    );
    let record = record_with_status(&mut server, &session, "running");
    assert_eq!(record["sandbox_pid"], sandbox, "{record}");

    // It heard since that this server goes on: a lost connection is one again.
    network.cut(true);
    record_with_status(&mut server, &session, "reconnecting");
    network.mend();
    let record = record_with_status(&mut server, &session, "running");
    assert_eq!(record["sandbox_pid"], sandbox, "{record}");

    // A file that nothing is written to yet. A shell would execute it and end.
    install(&program, b"", 0o755);
    wait_for_log(
        &log,
        "reload: re-execution failed",
        2,
        Duration::from_secs(60),
    );
    let record = record_with_status(&mut server, &session, "running");
    assert_eq!(record["sandbox_pid"], sandbox, "{record}");

    // The goodbye of the next image is newer than all that this one said.
    let whole = std::fs::read(binary()).expect("read the binary");
    install(&program, &whole, 0o755);
    wait_for_log(
        &log,
        "reload: kept the connection",
        1,
        Duration::from_secs(60),
    );
    // It answers, so it has its handlers for signals by now.
    let record = record_with_status(&mut server, &session, "running");
    assert_eq!(record["sandbox_pid"], sandbox, "{record}");
    signal(&server.child, "TERM");
    assert!(
        exited(sandbox, Duration::from_secs(30)),
        "the listener did not take the last goodbye"
    );

    drop(server);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

/// A control connection to a listener by hand, as the caller with `token`.
struct Caller(TcpStream);

impl Caller {
    fn connect(listener: &Listener, secret: &str, token: &str) -> Self {
        let headers = format!("Authorization: Bearer {secret}\r\nx-kwin-mcp-caller: {token}\r\n");
        let stream = websocket(&listener.address, "/", &headers);
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .expect("read timeout");
        let mut caller = Self(stream);
        caller.answer(1, "initialize", initialize_params());
        let initialized = json!({"jsonrpc":"2.0", "method":"notifications/initialized"});
        websocket_send(&mut caller.0, &initialized);
        caller
    }

    fn answer(&mut self, id: u64, method: &str, params: Value) -> Value {
        let request = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        websocket_send(&mut self.0, &request);
        loop {
            let message = websocket_read(&mut self.0);
            if message["id"] == id {
                return message;
            }
        }
    }

    /// Says goodbye, or takes it back, and gives the listener time to handle it.
    fn goodbye(&mut self, number: u64, ends: bool) {
        let note = json!({"jsonrpc":"2.0", "method":kwin_mcp::remote::GOODBYE,
            "params":{"number":number, "ends":ends}});
        websocket_send(&mut self.0, &note);
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, and pasta"]
fn a_goodbye_that_was_taken_back_stays_so_in_any_order() {
    let secret = "order-secret-0123456789";
    let home = home_with_secret("order", Some(secret));
    let listener = patient_listener(&home);
    let token = "0123456789abcdef0123456789abcdef";
    let mut caller = Caller::connect(&listener, secret, token);
    let started = caller.answer(
        2,
        "tools/call",
        json!({"name":"session_start", "arguments":{"width":1280, "height":720}}),
    );
    assert!(started["error"].is_null(), "{started}");
    let listed = caller.answer(
        3,
        "tools/call",
        json!({"name":"session_list", "arguments":{}}),
    );
    let sandbox = listed["result"]["structuredContent"]["sessions"][0]["sandbox_pid"]
        .as_u64()
        .unwrap_or_else(|| panic!("no sandbox: {listed}"));

    // The listener handles the second note before the first one.
    caller.goodbye(2, false);
    caller.goodbye(1, true);
    drop(caller);
    assert!(
        !exited(sandbox, Duration::from_secs(8)),
        "the listener took the older of the two notes"
    );

    // The caller is back, and ends.
    let mut caller = Caller::connect(&listener, secret, token);
    caller.goodbye(3, true);
    drop(caller);
    assert!(
        exited(sandbox, Duration::from_secs(20)),
        "the listener did not take the goodbye"
    );

    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, and pasta"]
fn an_older_build_takes_no_session_that_it_could_not_come_back_for() {
    use kwin_mcp::remote::{ADOPTS_CONTROL_MARK, COMES_BACK_MARK};
    let home = home_with_secret("older", Some("older-secret-0123456789"));
    let listener = patient_listener(&home);
    let network = Network::to(&listener.address);
    let at_once = Duration::from_secs(60);

    // The network is back, and the server has not dialed again when it is replaced.
    let seldom = [("KWIN_MCP_TEST_REMOTE_RECONNECT_SECONDS", "120")];
    let (mut server, program) = Server::start_copy_in(&home, &seldom);
    let (session, sandbox) = server.start_remote(&network.address);
    network.cut(true);
    record_with_status(&mut server, &session, "reconnecting");
    network.mend();
    install(
        &program,
        &build_without(&[ADOPTS_CONTROL_MARK, COMES_BACK_MARK]),
        0o755,
    );
    assert!(
        exited(sandbox, at_once),
        "the listener was not told, although it could be reached"
    );
    drop(server);

    // A build that goes on with the connection, but does not know the token: its
    // sessions run on, and end with it however it ends.
    let (mut server, program) = Server::start_copy(&home);
    let (session, sandbox) = server.start_remote(&network.address);
    install(&program, &build_without(&[COMES_BACK_MARK]), 0o755);
    let log = home.join("server.log");
    wait_for_log(
        &log,
        "reload: kept the connection",
        1,
        Duration::from_secs(60),
    );
    let record = record_with_status(&mut server, &session, "running");
    assert_eq!(record["sandbox_pid"], sandbox, "{record}");
    signal(&server.child, "KILL");
    assert!(
        exited(sandbox, at_once),
        "the sessions of a build without the token wait for it"
    );

    drop(server);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, and pasta"]
fn a_client_that_leaves_during_a_reload_takes_its_sessions_along() {
    let home = home_with_secret("left", Some("left-secret-0123456789"));
    let listener = patient_listener(&home);
    let (mut server, program) = Server::start_copy(&home);
    let (_, sandbox) = server.start_remote(&listener.address);

    // The first thing the next image says is for a client that does not read it.
    let mut nobody = Command::new("true")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("run true");
    let stdout = nobody.stdout.take().expect("stdout of true");
    let stdin = nobody.stdin.take().expect("stdin of true");
    drop(std::mem::replace(
        &mut server.stdout,
        BufReader::new(stdout),
    ));
    touch(&program);
    let log = home.join("server.log");
    wait_for_log(&log, "reload: re-executing PID", 1, Duration::from_secs(60));
    drop(std::mem::replace(&mut server.stdin, stdin));
    nobody.wait().expect("reap true");
    assert!(
        exited(sandbox, Duration::from_secs(30)),
        "the server ended without a goodbye"
    );

    drop(server);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
#[ignore = "requires KDE, KWin, and bubblewrap"]
fn a_signal_during_a_reload_ends_the_server_and_its_desktops() {
    let home = home_with_secret("signal", Some("signal-secret-0123456789"));
    let listener = patient_listener(&home);
    let log = home.join("server.log");
    // Between the locks and the exec; on the main thread right before the exec, where
    // nothing but the signal's handler sees it; and in the next image while it waits for
    // a desktop. The first and the last would stand still for longer than this waits.
    let images = [
        ("waiting", "reload: given up before the exec"),
        ("exec", "came before the exec, so this server ends"),
        ("reattach", "reload: the new image ends the desktops"),
    ];
    for (place, ended_by) in images {
        let pause = [("KWIN_MCP_TEST_RELOAD_PAUSE", place)];
        let (mut server, program) = Server::start_copy_in(&home, &pause);
        let (_, there) = server.start_remote(&listener.address);
        let (_, here) = server.start_remote("local");
        touch(&program);
        let paused = format!("reload: test pause: {place}");
        wait_for_log(&log, &paused, 1, Duration::from_secs(60));
        signal(&server.child, "TERM");
        wait_for("the server to end", Duration::from_secs(60), || {
            server
                .child
                .try_wait()
                .expect("look at the server")
                .is_some()
        });
        assert!(
            exited(here, Duration::from_secs(5)),
            "{place}: the desktop here"
        );
        assert!(
            exited(there, Duration::from_secs(30)),
            "{place}: the desktop on the listener"
        );
        let said = std::fs::read_to_string(&log).expect("read the server log");
        assert!(said.contains("shutdown: SIGTERM from PID"), "{said}");
        assert!(said.contains(ended_by), "{place}: {said}");
        assert!(!said.contains("reload: reattached"), "{place}: {said}");
    }

    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, and pasta"]
fn a_session_that_was_given_up_is_stopped_at_its_listener() {
    let home = home_with_secret("given-up", Some("given-up-secret-0123456789"));
    let listener = patient_listener(&home);
    let network = Network::to(&listener.address);
    let mut server = Server::start_in(&home, &[("KWIN_MCP_TEST_REMOTE_KEEP_SECONDS", "4")]);
    let (session, sandbox) = server.start_remote(&network.address);
    network.cut(true);
    record_with_status(&mut server, &session, "connection_lost");
    network.mend();
    assert!(
        !exited(sandbox, Duration::from_secs(1)),
        "the listener does not have the session any more"
    );
    let stopped = server.tool("session_stop", json!({"session_id":session}));
    let answer = &stopped["result"]["structuredContent"];
    assert_eq!(answer["session_status"], "connection_lost", "{stopped}");
    assert_eq!(answer["listener_told"], true, "{stopped}");
    assert!(
        exited(sandbox, Duration::from_secs(20)),
        "session_stop did not reach the listener"
    );

    drop(server);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, and pasta"]
fn a_second_loss_has_a_time_of_its_own() {
    let home = home_with_secret("twice", Some("twice-secret-0123456789"));
    let listener = patient_listener(&home);
    let network = Network::to(&listener.address);
    // The server dials at 0, 10 and 20 seconds, and gives a loss up after 12.
    let mut server = Server::start_in(
        &home,
        &[
            ("KWIN_MCP_TEST_REMOTE_KEEP_SECONDS", "12"),
            ("KWIN_MCP_TEST_REMOTE_RECONNECT_SECONDS", "10"),
        ],
    );
    let host = network.address.clone();
    let (session, sandbox) = server.start_remote(&host);
    let began = Instant::now();
    let until = |seconds: u64| {
        std::thread::sleep(Duration::from_secs(seconds).saturating_sub(began.elapsed()));
    };
    network.cut(true);
    record_with_status(&mut server, &session, "reconnecting");
    // Between two of these dials another request opens the connection.
    until(12);
    network.mend();
    refused_start(&mut server, &host);
    record_with_status(&mut server, &session, "running");
    network.cut(true);
    record_with_status(&mut server, &session, "reconnecting");
    // The dial at 20 seconds fails, 20 seconds after the first loss and 8 after
    // the second one.
    until(22);
    let listed = server.tool("session_list", json!({}));
    let record = &listed["result"]["structuredContent"]["sessions"][0];
    assert_eq!(record["status"], "reconnecting", "{listed}");
    network.mend();
    let record = record_with_status(&mut server, &session, "running");
    assert_eq!(record["sandbox_pid"], sandbox, "{record}");

    drop(server);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);
}

// ── The size of a listener's desktops (#984) ────────────────────────────

/// The options of the listener that systemd/kwin-mcp-listen.service starts,
/// which name no size.
const SERVICE_OPTIONS: [&str; 4] = ["--no-viewer", "--autoclean", "--ttl", "120"];

/// What a server's instructions say about the size of the desktops it starts:
/// the words after "The virtual display" to the end of their clause.
fn size_sentence(instructions: &str) -> &str {
    instructions
        .split_once("The virtual display ")
        .and_then(|(_, rest)| rest.split_inclusive(['.', ';']).next())
        .unwrap_or(instructions)
}

/// The PID of the kwin_wayland process in the scope of the session whose
/// sandbox is `sandbox`.
fn compositor(sandbox: u64) -> String {
    let cgroup =
        std::fs::read_to_string(format!("/proc/{sandbox}/cgroup")).expect("sandbox cgroup");
    let scope = cgroup
        .lines()
        .filter_map(|line| line.strip_prefix("0::"))
        .next()
        .expect("cgroup v2 path");
    let members = std::fs::read_to_string(format!("/sys/fs/cgroup{scope}/cgroup.procs"))
        .expect("scope members");
    let compositors: Vec<&str> = members
        .lines()
        .filter(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .is_ok_and(|comm| comm.trim() == "kwin_wayland")
        })
        .collect();
    let [compositor] = compositors.as_slice() else {
        panic!("kwin_wayland in {scope}: {compositors:?}");
    };
    (*compositor).to_owned()
}

/// The size that compositor was started at: its `--width` and `--height`.
fn compositor_size(sandbox: u64) -> (u32, u32) {
    let compositor = compositor(sandbox);
    let argv = std::fs::read(format!("/proc/{compositor}/cmdline")).expect("compositor argv");
    let argv: Vec<String> = argv
        .split(|byte| *byte == 0)
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    let value = |flag: &str| -> u32 {
        argv.iter()
            .position(|arg| arg == flag)
            .and_then(|at| argv.get(at + 1))
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("no {flag} in {argv:?}"))
    };
    (value("--width"), value("--height"))
}

#[test]
fn a_listener_without_a_size_offers_the_stdio_default_of_1920x1080() {
    // The listener of the service gave every desktop 3840x2160.
    let secret = "size-secret-0123456789";
    let home = home_with_secret("size", Some(secret));
    for (options, size) in [
        (&SERVICE_OPTIONS[..], "defaults to 1920x1080;"),
        (
            &["--autoclean", "--width", "1280", "--height", "720"][..],
            "defaults to 1280x720;",
        ),
        (
            &[
                "--autoclean",
                "--width",
                "1280",
                "--height",
                "720",
                "--no-override",
            ][..],
            "is fixed at 1280x720 ",
        ),
    ] {
        let listener = Listener::start_with(&home, options);
        let answer = listener_initialize(&listener.address, secret);
        let instructions = answer["result"]["instructions"]
            .as_str()
            .unwrap_or_else(|| panic!("no instructions: {answer}"));
        let said = size_sentence(instructions);
        assert!(
            said.contains(size),
            "a listener with {options:?} said: {said}"
        );
    }
    // A stdio server that names no size has the same default.
    let server = Server::start(&home);
    let said = size_sentence(&server.instructions);
    assert!(
        said.contains("defaults to 1920x1080;"),
        "a stdio server said: {said}"
    );
    drop(server);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Konsole, and input devices"]
fn a_listener_without_a_size_starts_1920x1080_desktops() {
    // The listener of the service gave every desktop 3840x2160. Everything is
    // read before the checks, so a failed check leaves no session behind.
    let home = home_with_secret("display", Some("display-secret-0123456789"));
    let listener = Listener::start_with(&home, &SERVICE_OPTIONS);
    let host = listener.address.clone();
    let mut server = Server::start(&home);
    let (started, sandbox) = server.start_remote_with(&host, json!({}));
    let session = started["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let reported = (started["width"].as_u64(), started["height"].as_u64());
    let compositor = compositor_size(sandbox);
    // A window maximized on the display covers all of it.
    let launched = server.tool(
        "launch_app",
        json!({"session_id":session, "command":"konsole", "window_timeout_seconds":40}),
    );
    let window = launched["result"]["structuredContent"]["window"].clone();
    let windows = server.tool("window_list", json!({"session_id":session}));
    let geometry: Vec<_> = windows["result"]["structuredContent"]["windows"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter(|entry| entry["id"] == window)
        .map(|entry| ["x", "y", "w", "h"].map(|key| entry[key].as_f64()))
        .collect();
    // KWIN_MCP_E2E_EVIDENCE names a directory that keeps a screenshot of it,
    // taken once the window's opening animation is over.
    if let Some(directory) = std::env::var_os("KWIN_MCP_E2E_EVIDENCE") {
        std::thread::sleep(Duration::from_secs(2));
        let kept = PathBuf::from(directory).join("listener-default-size.png");
        let shot = server.tool("screenshot", json!({"session_id":session, "save_as":kept}));
        assert!(shot["error"].is_null(), "{shot}");
    }
    // A size the start names still wins: start_remote names 1280x720.
    let (named, named_sandbox) = server.start_remote(&host);
    let named_size = compositor_size(named_sandbox);
    // A listener's own size is its desktops' default, and with --no-override
    // their only size: the 1280x720 that start_remote names is not taken.
    let pinned = Listener::start_with(
        &home,
        &[
            "--autoclean",
            "--width",
            "1600",
            "--height",
            "900",
            "--no-override",
        ],
    );
    let (fixed, fixed_sandbox) = server.start_remote(&pinned.address);
    let fixed_size = compositor_size(fixed_sandbox);
    for id in [&session, &named, &fixed] {
        let stopped = server.tool("session_stop", json!({"session_id":id}));
        assert!(stopped["error"].is_null(), "{stopped}");
    }
    drop(server);
    drop(pinned);
    drop(listener);
    let _ = std::fs::remove_dir_all(home);

    assert_eq!(
        reported,
        (Some(1920), Some(1080)),
        "the size session_start reported"
    );
    assert_eq!(compositor, (1920, 1080), "the compositor's virtual output");
    let full = [0.0, 0.0, 1920.0, 1080.0].map(Some);
    assert_eq!(
        geometry,
        [full],
        "the maximized window's x, y, w, h: {windows}; {launched}"
    );
    assert_eq!(named_size, (1280, 720), "a session that named its size");
    assert_eq!(
        fixed_size,
        (1600, 900),
        "a session of a --no-override listener"
    );
}
