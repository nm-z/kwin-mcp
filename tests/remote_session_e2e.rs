#![allow(clippy::expect_used)]

//! `session_start` with `host` runs the desktop under another kwin-mcp started
//! with `--listen`, reached over WebSocket with a shared secret. Calls with the
//! returned ID are routed there, and the listener stops the session when it is
//! stopped or when the server that started it goes away.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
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

fn kwin_mcp(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kwin-mcp"));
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

struct Listener {
    child: Child,
    address: String,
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
        Self::spawn(home, format!("127.0.0.1:{}", free_port()), options)
    }

    fn start_at(home: &Path, address: String) -> Self {
        Self::spawn(home, address, &["--autoclean"])
    }

    fn spawn(home: &Path, address: String, options: &[&str]) -> Self {
        let mut child = kwin_mcp(home)
            .args(["--listen", &address])
            .args(options)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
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
        Self { child, address }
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
        let mut command = kwin_mcp(home);
        command.stderr(Stdio::null());
        Self::start_command(command)
    }

    /// A server that runs a private copy of the binary, which it re-executes
    /// when the copy changes, and logs to `server.log` in `home`. Returns the
    /// copy's path too.
    fn start_copy(home: &Path) -> (Self, PathBuf) {
        let program = home.join("bin/kwin-mcp");
        std::fs::create_dir_all(home.join("bin")).expect("create the private bin directory");
        std::fs::copy(env!("CARGO_BIN_EXE_kwin-mcp"), &program).expect("copy kwin-mcp");
        let mut command = Command::new(&program);
        command
            .env("HOME", home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env_remove("XDG_CONFIG_HOME")
            .env("KWIN_MCP_BINARY", &program)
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
        self.next_id += 1;
        let id = self.next_id;
        writeln!(
            self.stdin,
            "{}",
            json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
        )
        .expect("send request");
        self.stdin.flush().expect("flush request");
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
        assert_eq!(record["host"], host, "remote session not listed: {listed}");
        assert_eq!(record["status"], "running", "{record}");
        let sandbox = record["sandbox_pid"].as_u64().expect("sandbox pid");
        (started["result"]["structuredContent"].clone(), sandbox)
    }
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

/// One message and its answer over a WebSocket of its own to `path` at
/// `authority`, by hand (RFC 6455: a masked text frame out, one unmasked frame
/// back). `headers` are more handshake lines, each ending in CRLF.
fn websocket_call(authority: &str, path: &str, headers: &str, request: &Value) -> Value {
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
    let payload = request.to_string().into_bytes();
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
    std::fs::File::open(&program)
        .and_then(|file| file.set_modified(std::time::SystemTime::now()))
        .expect("touch the server binary");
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
        for mut stream in service.incoming().map_while(Result::ok) {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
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

    // The owning server dies without stopping its second session.
    let (_, orphan) = server.start_remote(&host);
    server.child.kill().expect("kill the owning server");
    server.child.wait().expect("reap the owning server");
    assert!(
        exited(orphan, Duration::from_secs(30)),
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
        .arg(env!("CARGO_BIN_EXE_kwin-mcp"))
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

/// The size the compositor of the session whose sandbox is `sandbox` was
/// started at: the `--width` and `--height` of the kwin_wayland process in
/// the session's scope.
fn compositor_size(sandbox: u64) -> (u32, u32) {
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
