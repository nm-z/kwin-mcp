#![allow(clippy::expect_used)]

//! network_start and network_stop record every request of a real Chrome (#1026).
//! A local server logs each request it gets and each body it sends, and the
//! capture is checked against that log. All data is made up here: the profile is
//! new and nothing leaves 127.0.0.1. Two more cases compare the capture with the
//! export of DevTools itself, which watches the same page load: one on the local
//! server, one on a public site, for which the machine needs the internet.
//!
//! The server binary is `KWIN_MCP_E2E_SERVER` when set, else the one cargo built.
//! `KWIN_MCP_E2E_EVIDENCE` names a directory that receives the capture.

use async_tungstenite::tungstenite;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const BIG: usize = 20 * 1024 * 1024;
const BIG_COUNT: usize = 8;
const EVENTS: &str = "id: 1\ndata: one\n\nevent: named\nid: 2\ndata: two\n\ndata: three\n\n";

/// Everything the page does while it is recorded, one step after another. The
/// title names the step, so a step that hangs is seen in the window list.
const PAGE: &str = r"<!doctype html><title>working</title>
<link rel=stylesheet href=/style.css><link rel=preload as=fetch crossorigin href=/preloaded>
<img src=/pixel.png><img src=http://blocked.invalid/x.png>
<script>
const other = `http://localhost:${location.port}`;
const bytes = async (url, init) => new Uint8Array(await (await fetch(url, init)).arrayBuffer());
const message = target => new Promise(done => target.addEventListener('message', done, {once: true}));
const steps = {
	big: async () => { for (let n = 0; n < 8; n++) await bytes(`/big?${n}`); },
	redirect: () => bytes('/redirect/1'),
	post: () => bytes('/post', {method: 'POST', body: Uint8Array.from({length: 70000}, (_, n) => n % 256)}),
	form: () => bytes('/form', {method: 'POST', body: new URLSearchParams({name: 'a b', word: 'x'})}),
	file: () => { const data = new FormData(); data.append('f', new File(['file body'], 'f.txt')); return bytes('/file', {method: 'POST', body: data}); },
	auth: () => bytes('/auth', {headers: {Authorization: 'Bearer made-up'}}),
	etag: async () => { await bytes('/etag'); await bytes('/etag', {cache: 'no-cache'}); },
	memory: () => new Promise(done => { const frame = document.createElement('iframe'); frame.onload = done; frame.src = '/cached'; document.body.append(frame); }),
	latin: () => bytes('/latin1'),
	empty: () => bytes('/empty'),
	data: () => bytes('data:text/plain,from-data'),
	blob: () => bytes(URL.createObjectURL(new Blob(['from-blob']))),
	preflight: () => bytes(`${other}/cors`, {headers: {'X-Fixture': '1'}}),
	refused: () => bytes('http://127.0.0.1:CLOSED_PORT/refused').catch(() => {}),
	broken: () => bytes('/broken').catch(() => {}),
	aborted: async () => { const stop = new AbortController(); const got = bytes('/slow', {signal: stop.signal}).catch(() => {}); setTimeout(() => stop.abort(), 500); await got; },
	frame: () => { const heard = message(window); const frame = document.createElement('iframe'); frame.src = `${other}/frame`; document.body.append(frame); return heard; },
	worker: () => message(new Worker('/worker.js')),
	shared: () => { const {port} = new SharedWorker('/shared.js'); port.start(); return message(port); },
	service: async () => {
		await navigator.serviceWorker.register('/sw.js');
		if (!navigator.serviceWorker.controller) await new Promise(done => navigator.serviceWorker.addEventListener('controllerchange', done, {once: true}));
		await bytes('/made-by-worker'); await bytes('/through-worker');
	},
	socket: () => new Promise(done => {
		const socket = new WebSocket(`ws://${location.host}/socket`);
		socket.binaryType = 'arraybuffer'; let heard = 0;
		socket.onopen = () => { socket.send('hello'); socket.send(Uint8Array.of(0, 255, 7)); };
		socket.onmessage = () => { if (++heard == 2) socket.close(); };
		socket.onclose = done;
	}),
	events: () => new Promise(done => {
		const source = new EventSource('/events'); let heard = 0;
		const next = () => { if (++heard == 3) { source.close(); done(); } };
		source.onmessage = next; source.addEventListener('named', next);
	}),
	popup: () => { const heard = message(window); window.open('/popup', '', 'width=400,height=300'); return heard; },
};
addEventListener('load', async () => {
	for (const [name, step] of Object.entries(steps)) {
		document.title = `step ${name}`;
		try { await step(); } catch (error) { document.title = `failed ${name}: ${error}`; return; }
	}
	location.href = '/second';
});
</script>";
const SECOND: &str = "<!doctype html><title>second</title><script>
fetch('/pending'); fetch('/after').then(answer => answer.text()).then(() => document.title = 'finished');
</script>";

/// One request as the fixture server saw it.
#[derive(Clone, Default)]
struct Seen {
    method: String,
    path: String,
    headers: String,
    body: Vec<u8>,
    status: u16,
    answer: Vec<u8>,
}

#[derive(Default)]
struct Log {
    seen: Mutex<Vec<Seen>>,
    /// WebSocket messages as DevTools writes them: type, opcode and data.
    frames: Mutex<Vec<(&'static str, u8, String)>>,
    /// Until then the page is an idle one.
    armed: AtomicBool,
}

fn big(size: usize) -> Vec<u8> {
    let mut state = 7_u32;
    let mut bytes = Vec::with_capacity(size);
    while bytes.len() < size {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes
}

/// Serves the page on a free port, with `size` bytes for each large response.
fn serve(size: usize) -> (u16, Arc<Log>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("fixture listener");
    let port = listener.local_addr().expect("fixture address").port();
    // Nobody listens on this one once it is dropped.
    let closed = TcpListener::bind("127.0.0.1:0").expect("closed port");
    let closed = closed.local_addr().expect("closed address").port();
    let page = Arc::new(PAGE.replace("CLOSED_PORT", &closed.to_string()));
    let log = Arc::new(Log::default());
    let shared = log.clone();
    let blob = Arc::new(big(size));
    thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let (log, blob, page) = (shared.clone(), blob.clone(), page.clone());
            thread::spawn(move || answer(stream, &log, &blob, &page));
        }
    });
    (port, log)
}

fn echo(stream: TcpStream, log: &Log) {
    let Ok(mut socket) = tungstenite::accept(stream) else {
        return;
    };
    while let Ok(message) = socket.read() {
        let frame = match &message {
            tungstenite::Message::Text(text) => (1, text.to_string()),
            tungstenite::Message::Binary(bytes) => (2, STANDARD.encode(bytes)),
            tungstenite::Message::Ping(_)
            | tungstenite::Message::Pong(_)
            | tungstenite::Message::Close(_)
            | tungstenite::Message::Frame(_) => continue,
        };
        let mut frames = log.frames.lock().expect("frames");
        frames.push(("send", frame.0, frame.1.clone()));
        frames.push(("receive", frame.0, frame.1));
        drop(frames);
        let _ = socket.send(message);
    }
}

fn answer(mut stream: TcpStream, log: &Log, blob: &[u8], page: &str) {
    let mut peeked = [0; 11];
    if stream.peek(&mut peeked).is_ok() && &peeked == b"GET /socket" {
        return echo(stream, log);
    }
    let mut reader = BufReader::new(stream.try_clone().expect("fixture stream"));
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if reader.read_line(&mut head).unwrap_or(0) == 0 {
            return;
        }
    }
    let header = |name: &str| {
        head.lines()
            .filter_map(|line| line.split_once(": "))
            .find(|(known, _)| known.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.to_owned())
    };
    let length = header("content-length").and_then(|text| text.parse().ok());
    let mut body = vec![0; length.unwrap_or(0)];
    reader.read_exact(&mut body).expect("request body");
    let mut words = head.split(' ');
    let method = words.next().unwrap_or_default().to_owned();
    let path = words.next().unwrap_or_default().to_owned();

    let html = "Content-Type: text/html; charset=utf-8";
    let script = "Content-Type: text/javascript";
    let plain = "Content-Type: text/plain; charset=utf-8";
    let text = |kind: &str, text: &str| (200, kind.to_owned(), text.as_bytes().to_vec());
    let route = path.split('?').next().unwrap_or_default();
    let (status, headers, answer) = match route {
        "/page" if !log.armed.load(Ordering::SeqCst) => text(html, "<title>idle</title>"),
        "/page" => text(
            &format!(
                "{html}\r\nSet-Cookie: kept=made-up; Path=/; HttpOnly; Max-Age=3600\r\nSet-Cookie: refused=x; Secure; Domain=elsewhere.example\r\nContent-Security-Policy: img-src 'self'"
            ),
            page,
        ),
        "/second" => text(html, SECOND),
        // In the process of the page, which has this style in its memory.
        "/cached" => text(html, "<link rel=stylesheet href=/style.css>"),
        "/popup" => text(html, "<title>popup</title><script>fetch('/from-popup').then(() => opener.postMessage(1))</script>"),
        "/frame" => text(html, "<script>fetch('/from-frame').then(() => parent.postMessage(1, '*'))</script>"),
        "/style.css" => text(
            "Content-Type: text/css\r\nCache-Control: max-age=3600",
            "body { color: black }",
        ),
        "/pixel.png" => (
            200,
            "Content-Type: image/png\r\nCache-Control: max-age=3600".to_owned(),
            STANDARD
                .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
                .expect("pixel"),
        ),
        "/big" => (200, "Content-Type: application/octet-stream\r\nCache-Control: no-store".to_owned(), blob.to_vec()),
        "/redirect/1" => (302, "Location: /redirect/2".to_owned(), b"moved".to_vec()),
        "/redirect/2" => (302, "Location: /redirected".to_owned(), Vec::new()),
        "/etag" if header("if-none-match").is_some() => (304, "ETag: \"1\"".to_owned(), Vec::new()),
        "/etag" => text(&format!("{plain}\r\nETag: \"1\"\r\nCache-Control: max-age=0"), "has a tag"),
        "/latin1" => (200, "Content-Type: text/plain; charset=iso-8859-1".to_owned(), vec![b'c', b'a', b'f', 0xe9]),
        "/empty" => (204, "X-Empty: 1".to_owned(), Vec::new()),
        "/cors" => text(
            &format!("{plain}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: X-Fixture"),
            if method == "OPTIONS" { "" } else { "across origins" },
        ),
        "/worker.js" => text(script, "fetch('/from-worker').then(() => postMessage(1))"),
        "/shared.js" => text(script, "onconnect = event => fetch('/from-shared').then(() => event.ports[0].postMessage(1))"),
        "/sw.js" => text(
            script,
            "oninstall = event => event.waitUntil(fetch('/from-service').then(() => skipWaiting()));
             onactivate = event => event.waitUntil(clients.claim());
             onfetch = event => { const path = new URL(event.request.url).pathname;
               if (path == '/made-by-worker') event.respondWith(new Response('made by the worker'));
               if (path == '/through-worker') event.respondWith(fetch(event.request)); };",
        ),
        "/broken" | "/pending" | "/slow" => (0, String::new(), Vec::new()),
        "/events" => text("Content-Type: text/event-stream", EVENTS),
        path => text(plain, &format!("answer of {path} \u{e9}\u{4e2d}")),
    };
    log.seen.lock().expect("log").push(Seen {
        method: method.clone(),
        path: path.clone(),
        headers: head,
        body,
        status,
        answer: answer.clone(),
    });
    if route == "/broken" {
        return;
    }
    let mut out = if status == 0 {
        // The head and half a body, and then nothing more.
        format!("HTTP/1.1 200 OK\r\n{plain}\r\nContent-Length: 100\r\n\r\nhalf").into_bytes()
    } else {
        let reason = if status == 200 { "OK" } else { "Other" };
        let length = if route == "/events" || matches!(status, 204 | 304) {
            String::new()
        } else {
            format!("Content-Length: {}\r\n", answer.len())
        };
        let mut out =
            format!("HTTP/1.1 {status} {reason}\r\n{headers}\r\n{length}Connection: close\r\n\r\n")
                .into_bytes();
        out.extend(&answer);
        out
    };
    if route == "/pending" {
        out.clear();
    }
    let _ = stream.write_all(&out);
    if status == 0 || route == "/events" {
        // Held open until Chrome goes.
        let _ = reader.read_line(&mut String::new());
    }
}

struct Wire {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    home: PathBuf,
    session: String,
    next_id: u64,
}

impl Drop for Wire {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

impl Wire {
    fn start() -> Self {
        let home = std::env::temp_dir().join(format!("kwin-mcp-network-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".cache")).expect("private HOME");
        let binary = std::env::var("KWIN_MCP_E2E_SERVER")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_kwin-mcp").to_owned());
        let mut child = Command::new(binary)
            .args(["--autoclean", "--no-viewer"])
            .env_remove("CHROME_CONFIG_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(home.join("server.log")).expect("server log"))
            .spawn()
            .expect("spawn kwin-mcp");
        let mut wire = Self {
            stdin: child.stdin.take().expect("server stdin"),
            stdout: BufReader::new(child.stdout.take().expect("server stdout")),
            child,
            home,
            session: String::new(),
            next_id: 0,
        };
        wire.call(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "network-e2e", "version": "1"}}),
        );
        writeln!(
            wire.stdin,
            "{}",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
        )
        .expect("initialized");
        wire
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let request =
            json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        writeln!(self.stdin, "{request}").expect("send request");
        loop {
            let mut line = String::new();
            assert_ne!(
                self.stdout.read_line(&mut line).expect("reply"),
                0,
                "the server ended"
            );
            let reply: Value = serde_json::from_str(&line).expect("JSON reply");
            if reply["id"] == self.next_id {
                return reply;
            }
        }
    }

    fn tool(&mut self, name: &str, mut arguments: Value) -> Value {
        if !self.session.is_empty() {
            arguments["session_id"] = json!(self.session);
        }
        let reply = self.call("tools/call", json!({"name": name, "arguments": arguments}));
        eprintln!(
            "{name}: {}",
            reply.to_string().chars().take(3000).collect::<String>()
        );
        reply
    }

    fn done(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self.tool(name, arguments);
        let result = &reply["result"];
        assert!(
            reply["error"].is_null() && result["isError"] != true,
            "{name}: {reply}"
        );
        result["structuredContent"].clone()
    }

    /// A session with Chrome on `url`, and the answer of launch_app.
    fn browse(flags: &str, url: &str) -> (Self, Value) {
        let mut wire = Self::start();
        let started = wire.done("session_start", json!({"width": 1280, "height": 720}));
        let text = |name: &str| started[name].as_str().unwrap_or_default().to_owned();
        wire.session = text("session_id");
        let profile = format!("{}/profile", text("host_shared_dir"));
        let command = format!(
            "google-chrome-stable --user-data-dir={profile} --disable-popup-blocking {flags} {url}"
        );
        let launched = wire.done(
            "launch_app",
            json!({"window_timeout_seconds": 60, "command": command}),
        );
        (wire, launched)
    }

    /// Where one case leaves its capture.
    fn output(&self, case: &str) -> PathBuf {
        std::env::var_os("KWIN_MCP_E2E_EVIDENCE")
            .map_or_else(|| self.home.join("out"), PathBuf::from)
            .join(case)
    }

    fn wait_for_title(&mut self, wanted: &str) {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let windows = self.done("window_list", json!({}));
            let titles = windows["windows"].to_string();
            if titles.contains(&format!("\"{wanted} - ")) {
                return;
            }
            assert!(
                !titles.contains("\"failed ") && Instant::now() < deadline,
                "no {wanted}: {titles}"
            );
            thread::sleep(Duration::from_millis(300));
        }
    }

    /// A line of the server's memory in /proc, in KiB.
    fn memory(&self, name: &str) -> u64 {
        std::fs::read_to_string(format!("/proc/{}/status", self.child.id()))
            .expect("server status")
            .lines()
            .find_map(|line| {
                line.strip_prefix(name)?
                    .strip_prefix(':')?
                    .trim()
                    .strip_suffix(" kB")?
                    .parse()
                    .ok()
            })
            .expect("memory line")
    }
}

fn header(message: &Value, name: &str) -> Vec<String> {
    message["headers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|header| {
            header["name"]
                .as_str()
                .is_some_and(|known| known.eq_ignore_ascii_case(name))
        })
        .map(|header| header["value"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn response_body(entry: &Value) -> Option<Vec<u8>> {
    let content = &entry["response"]["content"];
    let text = content["text"].as_str()?;
    Some(if content["encoding"] == "base64" {
        STANDARD.decode(text).expect("base64 body")
    } else {
        text.as_bytes().to_vec()
    })
}

fn request_body(entry: &Value) -> Vec<u8> {
    let post = &entry["request"]["postData"];
    match post["_base64"].as_str() {
        Some(exact) => STANDARD.decode(exact).expect("base64 request body"),
        None => post["text"]
            .as_str()
            .unwrap_or_default()
            .as_bytes()
            .to_vec(),
    }
}

/// Each request of the server's log against its entry; the differences, apart
/// from those that the result names as missing.
fn compare(seen: &[Seen], entries: &[Value], missing: &Value, port: u16) -> Vec<String> {
    let named = |index: usize, part: &str| {
        missing.as_array().into_iter().flatten().any(|gap| {
            let of = gap["of"].as_array().into_iter().flatten();
            gap["part"] == part && of.into_iter().any(|request| request["entry"] == index)
        })
    };
    let mut wrong = Vec::new();
    let mut used = vec![false; entries.len()];
    for request in seen {
        let name = format!("{} {}", request.method, request.path);
        let found = entries.iter().enumerate().position(|(index, entry)| {
            let url = entry["request"]["url"].as_str().unwrap_or_default();
            let status = &entry["response"]["status"];
            !used[index]
                && ["127.0.0.1", "localhost"]
                    .iter()
                    .any(|host| url == format!("http://{host}:{port}{}", request.path))
                && entry["request"]["method"] == request.method.as_str()
                && (request.status == 0
                    || *status == request.status
                    || named(index, "response status and headers"))
                // The page's side of a request that the service worker answered.
                && entry["response"]["_fetchedViaServiceWorker"] != true
        });
        let Some(index) = found else {
            wrong.push(format!("{name}: no entry"));
            continue;
        };
        used[index] = true;
        let entry = &entries[index];
        if request_body(entry) != request.body {
            wrong.push(format!(
                "{name}: another request body, {}",
                entry["request"]["postData"]
            ));
        }
        for line in request
            .headers
            .lines()
            .skip(1)
            .filter(|line| !line.is_empty())
        {
            let (known, value) = line.split_once(": ").unwrap_or((line, ""));
            if !named(index, "raw headers and sent cookies")
                && !named(index, "response status and headers")
                && !header(&entry["request"], known)
                    .iter()
                    .any(|got| got == value)
            {
                wrong.push(format!("{name}: no request header {line}"));
            }
        }
        // A redirect's body is named as missing, and a 304 has the cached one.
        if matches!(request.status, 0 | 302 | 304) || request.method == "OPTIONS" {
            continue;
        }
        match response_body(entry) {
            _ if named(index, "response body") => {}
            None => wrong.push(format!("{name}: no response body")),
            Some(body) if body != request.answer => {
                wrong.push(format!(
                    "{name}: {} bytes for {}",
                    body.len(),
                    request.answer.len()
                ));
            }
            Some(_) => {}
        }
    }
    wrong
}

fn read_har(path: &Path) -> Vec<Value> {
    let file = BufReader::new(std::fs::File::open(path).expect("capture.har"));
    let mut har: Value = serde_json::from_reader(file).expect("HAR JSON");
    assert_eq!(har["log"]["version"], "1.2");
    let Value::Array(entries) = har["log"]["entries"].take() else {
        panic!("capture.har has no entries");
    };
    entries
}

/// The DevTools window that Chrome opened with the tab, over a connection to the
/// browser of its own.
struct DevTools {
    socket: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
    session: Option<String>,
    next_id: u64,
}

impl DevTools {
    fn open(port: u64) -> Self {
        let mut stream =
            TcpStream::connect(format!("127.0.0.1:{port}")).expect("the browser's CDP port");
        let request = "GET /json/version HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
        stream.write_all(request.as_bytes()).expect("CDP request");
        let mut answer = BufReader::new(stream);
        let mut body = String::new();
        while !body.ends_with('}') {
            assert_ne!(
                answer.read_line(&mut body).expect("CDP answer"),
                0,
                "{body}"
            );
            body.truncate(body.trim_end().len());
        }
        let body = body.get(body.find('{').expect("JSON answer")..);
        let version: Value = serde_json::from_str(body.expect("JSON answer")).expect("version");
        let path = version["webSocketDebuggerUrl"].as_str().expect("address");
        let path = path.splitn(4, '/').nth(3).expect("path").to_owned();
        let (socket, _) =
            tungstenite::connect(format!("ws://127.0.0.1:{port}/{path}")).expect("CDP connection");
        if let tungstenite::stream::MaybeTlsStream::Plain(stream) = socket.get_ref() {
            let limit = Some(Duration::from_secs(60));
            stream
                .set_read_timeout(limit)
                .expect("a limit for an answer");
        }
        let mut tools = Self {
            socket,
            session: None,
            next_id: 0,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        let target = loop {
            let known = tools.call("Target.getTargets", json!({"filter": [{}]}));
            let window = known["targetInfos"].as_array().and_then(|targets| {
                targets.iter().find(|target| {
                    target["url"]
                        .as_str()
                        .is_some_and(|url| url.starts_with("devtools://"))
                })
            });
            if let Some(window) = window {
                break window["targetId"].clone();
            }
            assert!(Instant::now() < deadline, "no DevTools window: {known}");
            thread::sleep(Duration::from_millis(300));
        };
        let attached = tools.call(
            "Target.attachToTarget",
            json!({"targetId": target, "flatten": true}),
        );
        tools.session = attached["sessionId"].as_str().map(str::to_owned);
        tools
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let mut command = json!({"id": self.next_id, "method": method, "params": params});
        if let Some(session) = &self.session {
            command["sessionId"] = json!(session);
        }
        let command = tungstenite::Message::text(command.to_string());
        self.socket.send(command).expect("CDP command");
        loop {
            let message = self.socket.read().expect("CDP message");
            let Ok(text) = message.to_text() else {
                continue;
            };
            let mut reply: Value = serde_json::from_str(text).unwrap_or_default();
            if reply["id"] == self.next_id {
                assert!(reply["error"].is_null(), "{method}: {reply}");
                return reply["result"].take();
            }
        }
    }

    /// What an async function with this body returns in the DevTools window.
    fn run(&mut self, body: &str) -> Value {
        let mut result = self.call(
            "Runtime.evaluate",
            json!({"expression": format!("(async () => {{ {body} }})()"),
                "awaitPromise": true, "returnByValue": true}),
        );
        assert!(result["exceptionDetails"].is_null(), "{result}");
        result["result"]["value"].take()
    }

    /// "Export HAR (with sensitive data)", without the dialog that names the file.
    fn export(&mut self) -> Vec<Value> {
        let text = self.run(
            "const har = await import('./models/har/har.js');
            const logs = await import('./models/logs/logs.js');
            const parts = [];
            const stream = {write: async part => { parts.push(part); }, close: async () => {}};
            // As NetworkLogView does it; the content of an unfinished one never comes.
            const requests = logs.NetworkLog.NetworkLog.instance().requests().filter(request =>
                ['http', 'https', 'ws', 'wss'].includes(request.scheme) &&
                (request.finished || (request.resourceType().name() === 'websocket' && request.responseReceivedTime)));
            await har.Writer.Writer.write(stream, requests, {sanitize: false}, {canceled: false});
            return parts.join('');",
        );
        let mut har: Value =
            serde_json::from_str(text.as_str().expect("DevTools' HAR")).expect("HAR JSON");
        let Value::Array(entries) = har["log"]["entries"].take() else {
            panic!("DevTools exported no entries");
        };
        entries
    }
}

/// Each value of DevTools' entry that ours has not, by its place: how often, and
/// the first one with ours.
fn differ(place: &str, theirs: &Value, ours: &Value, found: &mut BTreeMap<String, (u32, String)>) {
    // Milliseconds, and each connection to Chrome has its own reading of the clock.
    let tolerance = if place == ".time" || place.starts_with(".timings") {
        1.0
    } else {
        0.001
    };
    let equal = match (theirs.as_f64(), ours.as_f64()) {
        (Some(one), Some(other)) => (one - other).abs() < tolerance,
        (None, None) => theirs == ours,
        (Some(_), None) | (None, Some(_)) => false,
    };
    if equal {
        return;
    }
    if let (Some(theirs), Some(_)) = (theirs.as_object(), ours.as_object()) {
        for (name, value) in theirs {
            differ(&format!("{place}.{name}"), value, &ours[name], found);
        }
        return;
    }
    if let (Some(one), Some(other)) = (theirs.as_array(), ours.as_array())
        && one.len() == other.len()
    {
        for (one, other) in one.iter().zip(other) {
            differ(&format!("{place}[]"), one, other, found);
        }
        return;
    }
    // Chrome gives DevTools the text of a page's icon with each byte as one character,
    // whatever character set its answer names.
    if place == ".response.content.text"
        && let (Some(theirs), Some(ours)) = (theirs.as_str(), ours.as_str())
        && theirs.chars().eq(ours.bytes().map(char::from))
    {
        return;
    }
    let short = |value: &Value| value.to_string().chars().take(160).collect::<String>();
    let example = format!("{} for {}", short(ours), short(theirs));
    found.entry(place.to_owned()).or_insert((0, example)).0 += 1;
}

/// The seconds of an entry's day at which it started.
fn started(entry: &Value) -> f64 {
    let date = entry["startedDateTime"].as_str().unwrap_or_default();
    let clock = date.get(11..23).unwrap_or_default().split(':');
    clock.fold(0.0, |sum, part| {
        sum * 60.0 + part.parse::<f64>().unwrap_or(f64::NAN)
    })
}

/// Loads `url` once under both recorders, `loaded` says when to stop, and
/// compares each entry of DevTools with ours.
fn compare_with_devtools(case: &str, url: &str, armed: &AtomicBool, loaded: impl Fn(&mut Wire)) {
    let (mut wire, launched) = Wire::browse("--auto-open-devtools-for-tabs", url);
    let mut tools = DevTools::open(launched["cdp_port"].as_u64().expect("cdp_port"));
    // The page navigates while it is recorded, and DevTools forgets without this.
    tools.run(
        "const common = await import('./core/common/common.js');
        const settings = async () => {
            // There are none until DevTools has started.
            for (let tries = 0; tries < 100; tries++) {
                try { return common.Settings.Settings.instance(); }
                catch { await new Promise(done => setTimeout(done, 200)); }
            }
            return common.Settings.Settings.instance();
        };
        (await settings()).moduleSetting('network-log.preserve-log').set(true);
        const logs = await import('./models/logs/logs.js');
        const sdk = await import('./core/sdk/sdk.js');
        const page = () => sdk.TargetManager.TargetManager.instance().primaryPageTarget();
        while (!page()?.model(sdk.NetworkManager.NetworkManager)) {
            await new Promise(done => setTimeout(done, 100));
        }
        // Answered after all it has asked before, so that it hears the network now.
        await page().runtimeAgent().invoke_evaluate({expression: '1'});
        logs.NetworkLog.NetworkLog.instance().reset(true);",
    );
    armed.store(true, Ordering::SeqCst);
    wire.done("network_start", json!({"reload": true}));
    loaded(&mut wire);
    let mut theirs = tools.export();
    let output = wire.output(case);
    let result = wire.done("network_stop", json!({"destination": output}));
    let shot = wire.done("screenshot", json!({}));
    let shot = shot["path"].as_str().expect("screenshot path");
    std::fs::copy(shot, output.join("devtools.png")).expect("keep the screenshot");
    std::fs::write(
        output.join("devtools.har"),
        json!({"log": {"entries": theirs}}).to_string(),
    )
    .expect("keep DevTools' HAR");

    let ours = read_har(&output.join("capture.har"));
    // DevTools heard the load before the reload too, if that one had not ended.
    let page = ours.iter().find(|entry| entry["request"]["url"] == url);
    let reloaded = started(page.expect("the page that was reloaded"));
    theirs.retain(|entry| started(entry) > reloaded - 0.0015);
    let mut used = vec![false; ours.len()];
    let mut found = BTreeMap::new();
    let (mut absent, mut poorer) = (Vec::new(), Vec::new());
    for entry in &theirs {
        // The same event gives both their start, so it names the request.
        let worker = "_fetchedViaServiceWorker";
        // Of a new service worker's script Chrome tells each listener by itself,
        // with the time of that moment as its start.
        let script = entry["request"]["headers"]
            .as_array()
            .is_some_and(|headers| {
                headers
                    .iter()
                    .any(|header| header["name"] == "Service-Worker")
            });
        let apart = if script { 0.1 } else { 0.0015 };
        let same = |other: &Value| {
            (started(other) - started(entry)).abs() < apart
                && other["request"]["url"] == entry["request"]["url"]
                && other["request"]["method"] == entry["request"]["method"]
                && other["response"][worker] == entry["response"][worker]
        };
        match (0..ours.len()).find(|index| !used[*index] && same(&ours[*index])) {
            Some(index) => {
                used[index] = true;
                // Of a dedicated worker DevTools has no raw headers, and of its main
                // script no response.
                let full = |entry: &Value| {
                    entry["response"]["headersSize"] != -1
                        && entry["response"]["content"]["mimeType"] != "x-unknown"
                };
                if full(entry) || !full(&ours[index]) {
                    let mut entry = entry.clone();
                    if script {
                        for clock in ["startedDateTime", "time", "timings"] {
                            entry[clock] = ours[index][clock].clone();
                        }
                    }
                    // The capture names this body as missing, and says nothing of it.
                    if ours[index]["_missing"]
                        .to_string()
                        .contains("\"response body\"")
                    {
                        entry["response"]["content"] = ours[index]["response"]["content"].clone();
                    }
                    differ("", &entry, &ours[index], &mut found);
                } else {
                    poorer.push(entry["request"]["url"].to_string());
                }
            }
            None => absent.push(format!(
                "{} {}",
                entry["startedDateTime"], entry["request"]["url"]
            )),
        }
    }
    // The stack of an asynchronous call: DevTools looks up its parents.
    // A page's number counts the pages of every tab here, and those of one there.
    found.retain(|place, (_, example)| {
        !place.starts_with("._initiator.stack")
            && place != ".pageref"
            // DevTools gets no binary body, and says 0.
            && !(place == ".request.bodySize" && example.ends_with(" for 0"))
    });
    eprintln!(
        "{case}: {} entries of DevTools, {} of ours, poorer there: {poorer:?}, {result}",
        theirs.len(),
        ours.len()
    );
    assert!(
        theirs.iter().any(|entry| entry["request"]["url"] == url),
        "DevTools did not record the page load from its start"
    );
    assert!(
        absent.is_empty(),
        "only DevTools has\n{}",
        absent.join("\n")
    );
    let list = found
        .iter()
        .map(|(place, (count, example))| format!("{place} ({count}): {example}"));
    assert!(found.is_empty(), "{}", list.collect::<Vec<_>>().join("\n"));
}

#[test]
#[ignore = "requires KDE, KWin and Chrome on the machine"]
fn the_capture_has_what_devtools_exports() {
    let (port, log) = serve(64 * 1024);
    let url = format!("http://127.0.0.1:{port}/page");
    compare_with_devtools("devtools", &url, &log.armed, |wire| {
        wire.wait_for_title("finished")
    });
}

#[test]
#[ignore = "requires KDE, KWin, Chrome and the internet"]
fn the_capture_has_what_devtools_exports_of_a_public_site() {
    let armed = AtomicBool::new(true);
    compare_with_devtools("site", "https://www.wikipedia.org/", &armed, |_| {
        // A public page has no title that says it is done.
        thread::sleep(Duration::from_secs(15));
    });
}

#[test]
#[ignore = "requires KDE, KWin and Chrome on the machine"]
fn every_request_of_the_browser_is_in_the_capture() {
    let (port, log) = serve(BIG);
    let (mut wire, _) = Wire::browse("", &format!("http://127.0.0.1:{port}/page"));
    wire.wait_for_title("idle");
    log.seen.lock().expect("log").clear();
    log.armed.store(true, Ordering::SeqCst);
    let before = wire.memory("VmRSS");
    // 5 resets the peak that VmHWM reports.
    std::fs::write(format!("/proc/{}/clear_refs", wire.child.id()), "5").expect("reset the peak");

    wire.done("network_start", json!({"reload": true}));
    let again = wire.tool("network_start", json!({}));
    assert!(
        again["error"]["message"]
            .to_string()
            .contains("a recording is active"),
        "{again}"
    );
    wire.wait_for_title("finished");

    let output = wire.output("fixture");
    let taken = output.join("taken");
    std::fs::create_dir_all(&taken).expect("taken directory");
    std::fs::write(taken.join("capture.har"), "mine").expect("file in the way");
    let refused = wire.tool("network_stop", json!({"destination": taken}));
    assert!(
        !refused["error"].is_null(),
        "an existing file was overwritten: {refused}"
    );
    assert_eq!(
        std::fs::read_to_string(taken.join("capture.har")).expect("kept file"),
        "mine"
    );
    let result = wire.done("network_stop", json!({"destination": output}));
    let growth = wire.memory("VmHWM").saturating_sub(before);

    let har_path = output.join("capture.har");
    let events_path = output.join("events.ndjson");
    for (path, bytes) in [(&har_path, "har_bytes"), (&events_path, "events_bytes")] {
        let data = path.metadata().expect("capture file");
        assert_eq!(
            data.permissions().mode() & 0o777,
            0o600,
            "{}",
            path.display()
        );
        assert_eq!(result[bytes], data.len());
    }
    let entries = read_har(&har_path);
    let mut seen = log.seen.lock().expect("log").clone();
    // Chrome looks for a new version of a service worker by itself, and no event of
    // the protocol says so.
    let mut scripts = 0;
    seen.retain(|request| {
        scripts += usize::from(request.path == "/sw.js");
        request.path != "/sw.js" || scripts == 1
    });
    let mut wrong = compare(&seen, &entries, &result["missing"], port);
    let mut check = |holds: bool, what: &str| {
        if !holds {
            wrong.push(what.to_owned());
        }
    };
    let named = |path: &str| -> Vec<&Value> {
        entries
            .iter()
            .filter(|entry| {
                let url = entry["request"]["url"].as_str().unwrap_or_default();
                url.split('?').next().is_some_and(|url| url.ends_with(path))
            })
            .collect()
    };
    let one = |path: &str| {
        named(path)
            .first()
            .map_or(Value::Null, |entry| (*entry).clone())
    };

    check(
        result["entry_count"] == entries.len(),
        "entry_count is another number",
    );
    let first = entries[0]["request"]["url"].as_str().unwrap_or_default();
    check(
        first.ends_with("/page"),
        "the document is not the first entry",
    );
    check(
        entries[0]["pageref"].is_string(),
        "the document has no page",
    );
    check(
        named("/big").len() == BIG_COUNT,
        "a large response is missing",
    );
    check(
        entries.iter().any(|entry| entry["_fromCache"] == "memory"),
        "no memory cache hit",
    );
    check(
        header(&one("/page")["response"], "set-cookie").len() == 2,
        "the document's Set-Cookie headers are missing",
    );
    check(
        !one("/page")["_blockedResponseCookies"][0]["blockedReasons"].is_null(),
        "the blocked cookie has no reason",
    );
    check(
        one("/post")["request"]["cookies"][0]["value"] == "made-up",
        "the cookie that was sent is missing",
    );
    check(
        header(&one("/auth")["request"], "authorization") == ["Bearer made-up"],
        "the Authorization header is missing",
    );
    check(
        response_body(&one("/made-by-worker")).as_deref() == Some(b"made by the worker".as_slice()),
        "the service worker's own response is missing",
    );
    check(
        one("/made-by-worker")["response"]["_fetchedViaServiceWorker"] == true,
        "the service worker is not named as the source",
    );
    let schemes = |scheme: &str| {
        entries
            .iter()
            .find(|entry| {
                entry["request"]["url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with(scheme))
            })
            .and_then(response_body)
    };
    check(
        schemes("data:").as_deref() == Some(b"from-data".as_slice()),
        "the data: URL is missing",
    );
    check(
        schemes("blob:").as_deref() == Some(b"from-blob".as_slice()),
        "the blob: URL is missing",
    );
    check(
        one("/x.png")["_blockedReason"] == "csp",
        "the request CSP blocked is missing",
    );
    check(
        one("/refused")["response"]["_error"] == "net::ERR_CONNECTION_REFUSED",
        "the refused request is missing",
    );
    check(
        one("/slow")["_canceled"] == true,
        "the cancelled request is missing",
    );
    check(
        response_body(&one("/slow")).as_deref() == Some(b"half".as_slice()),
        "what arrived of the cancelled response is missing",
    );
    let pending = result["pending"].to_string();
    check(
        result["pending_count"] == 1 && pending.contains("/pending"),
        "the pending request is not the one counted",
    );
    let missing = result["missing"].to_string();
    check(
        missing.contains("redirect") && missing.contains("/redirect/1"),
        "the redirect's body is not named as missing",
    );
    check(!missing.contains("?"), "a query is in the result");
    check(
        one("/redirect/1")["response"]["content"]["comment"].is_string(),
        "the redirect's entry does not say why it has no body",
    );

    let frames: Vec<(String, u64, String)> = one("/socket")["_webSocketMessages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|frame| {
            let field = |name: &str| frame[name].as_str().unwrap_or_default().to_owned();
            (
                field("type"),
                frame["opcode"].as_u64().unwrap_or_default(),
                field("data"),
            )
        })
        .collect();
    for (kind, opcode, data) in log.frames.lock().expect("frames").iter() {
        let frame = ((*kind).to_owned(), u64::from(*opcode), data.clone());
        check(
            frames.contains(&frame),
            &format!("no WebSocket frame {frame:?} in {frames:?}"),
        );
    }
    check(
        one("/socket")["response"]["status"] == 101,
        "the WebSocket handshake is missing",
    );
    let events = one("/events")["_eventSourceMessages"].clone();
    check(
        events[0]["data"] == "one"
            && events[1]["eventName"] == "named"
            && events[2]["data"] == "three",
        "an EventSource message is missing",
    );

    let mut lines = 0;
    let recorded = BufReader::new(std::fs::File::open(&events_path).expect("events.ndjson"));
    for line in recorded.lines() {
        let event: Value = serde_json::from_str(&line.expect("event line")).expect("event JSON");
        assert!(
            event["method"].is_string() && event.get("targetId").is_some(),
            "{event}"
        );
        lines += 1;
    }
    eprintln!(
        "{} requests, {} entries, {lines} events, memory +{growth} KiB",
        seen.len(),
        entries.len()
    );
    let captured = u64::try_from(BIG * BIG_COUNT / 1024).expect("size");
    check(
        growth < captured / 2,
        &format!("the server's memory grew by {growth} KiB"),
    );
    let left: Vec<_> = std::fs::read_dir(wire.home.join(".cache/kwin-mcp"))
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|twin| {
            std::fs::read_dir(twin.path())
                .into_iter()
                .flatten()
                .flatten()
        })
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("network-"))
        .collect();
    check(left.is_empty(), "the private copy was left behind");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
