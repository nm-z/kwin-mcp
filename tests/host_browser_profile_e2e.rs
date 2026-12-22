#![allow(clippy::expect_used)]

//! A session's browsers start on empty profiles, and on copies of the host's
//! only when `session_start` is asked for them (#1070):
//!   the_texts_a_client_reads_name_the_option   needs no desktop
//!   the_host_profile_stays_out_of_a_session_that_did_not_ask
//!   a_session_that_asks_gets_a_copy_of_the_host_profile
//!
//! The host profile is made up: a private HOME in which Chrome visited a local
//! page that sets one cookie and one Local Storage key, plus marker files where
//! other browsers keep theirs. Run the ignored cases with `systemd-run --user
//! --wait --pipe --collect env KWIN_MCP_E2E_SERVER=<binary> <test exe> --ignored
//! --test-threads=1`; without KWIN_MCP_E2E_SERVER the binary built with the test
//! is used. KWIN_MCP_E2E_EVIDENCE=<dir> keeps a screenshot of each visited page.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

/// Shows in its title what the browser already holds for this site.
const SHOWS: &str = "document.title = 'cookie=' + (document.cookie || 'none') + ' storage=' + (localStorage.getItem('probe') || 'none')";
/// Leaves the made-up sign-in `WHO` in the browser.
const SIGNS_IN: &str = "document.cookie = 'probe=WHO; max-age=86400; path=/'; localStorage.setItem('probe', 'WHO'); document.title = 'signed in as WHO'";
/// In every marker file, so a search of the session finds any that leaked.
const MARKER: &str = "kwin-mcp-1070-marker";
/// Files of other browsers' profiles and caches, and of what earlier sessions
/// saved from profile copies.
const MARKED: &[&str] = &[
    ".config/chromium/Default/Bookmarks",
    ".config/opera/Default/Bookmarks",
    ".mozilla/firefox/profiles.ini",
    ".mozilla/firefox/made-up.default/logins.json",
    ".config/mozilla/firefox/profiles.ini",
    ".cache/chromium/Default/Cache/entry",
    ".cache/mozilla/firefox/made-up.default/cache2/entry",
    ".local/state/kwin-mcp/page-storage/entry",
];
/// The directories of a HOME that a session must leave as they were.
const HOST_PROFILES: &[&str] = &[
    ".config/google-chrome",
    ".config/chromium",
    ".config/opera",
    ".mozilla",
    ".config/mozilla",
];

/// Where the server keeps what sessions on copies of the host profile change.
const SAVED: &[&str] = &[
    ".local/state/kwin-mcp/browser-cookies",
    ".local/state/kwin-mcp/page-storage",
];

/// Serves `/` (SHOWS) and `/sign-in/<name>` (SIGNS_IN) until the test ends.
fn site() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("site listener");
    let port = listener.local_addr().expect("site address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || answer(stream));
        }
    });
    port
}

fn answer(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(stream.try_clone().expect("site reader"));
    let mut request = String::new();
    if reader.read_line(&mut request).unwrap_or(0) == 0 {
        return;
    }
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
            break;
        }
    }
    let path = request.split_whitespace().nth(1).unwrap_or("/");
    let script = path
        .strip_prefix("/sign-in/")
        .map_or_else(|| SHOWS.to_owned(), |who| SIGNS_IN.replace("WHO", who));
    let body = format!(
        "<!doctype html><title>loading</title><h1></h1><script>{script}; document.querySelector('h1').textContent = document.title</script>"
    );
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// The server under test on a private HOME, with the made-up host profile.
struct Desk {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    home: PathBuf,
    session: String,
    workdir: PathBuf,
    steps: u32,
}

impl Desk {
    /// `prepare` fills the private HOME before the server starts.
    fn start(label: &str, prepare: impl FnOnce(&Path)) -> Self {
        // Not under /tmp, which a session has one of its own of.
        let root = std::env::var_os("KWIN_MCP_TEST_TMPDIR")
            .map_or_else(|| PathBuf::from("/var/tmp"), PathBuf::from);
        let home = root.join(format!("kwin-mcp-1070-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".cache")).expect("create private HOME");
        let home = home.canonicalize().expect("resolve private HOME");
        prepare(&home);
        let program = std::env::var_os("KWIN_MCP_E2E_SERVER").map_or_else(
            || PathBuf::from(env!("CARGO_BIN_EXE_kwin-mcp")),
            PathBuf::from,
        );
        let mut child = private(Command::new(program), &home)
            .args(["--autoclean", "--no-viewer"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kwin-mcp");
        Self {
            stdin: child.stdin.take().expect("server stdin"),
            stdout: BufReader::new(child.stdout.take().expect("server stdout")),
            child,
            next_id: 0,
            home,
            session: String::new(),
            workdir: PathBuf::new(),
            steps: 0,
        }
    }

    fn initialize(&mut self) -> Value {
        let reply = self.request(
            "initialize",
            json!({
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"host-browser-profile-e2e","version":"1"}
            }),
        );
        self.send(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
        reply
    }

    /// Starts a session with `arguments` and returns its structured result.
    fn session(&mut self, mut arguments: Value) -> Value {
        arguments["width"] = json!(1280);
        arguments["height"] = json!(720);
        let started = self.request(
            "tools/call",
            json!({"name":"session_start", "arguments":arguments}),
        );
        let result = started["result"]["structuredContent"].clone();
        self.session = result["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("no session: {started}"))
            .to_owned();
        self.workdir = PathBuf::from(result["host_shared_dir"].as_str().expect("workdir"));
        result
    }

    fn stop(&mut self) {
        let stopped = self.tool("session_stop", json!({}));
        assert!(stopped["error"].is_null(), "{stopped}");
        self.session.clear();
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").expect("send message");
        self.stdin.flush().expect("flush message");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}));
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

    fn tool(&mut self, name: &str, mut arguments: Value) -> Value {
        arguments["session_id"] = json!(self.session);
        self.request("tools/call", json!({"name":name, "arguments":arguments}))
    }

    /// Opens `url` in the session's Chrome and returns the launch result and
    /// the title of its window once the page has set it.
    fn visit(&mut self, url: &str, evidence: &str) -> (Value, String) {
        let launched = self.tool(
            "launch_app",
            json!({
                "command": format!("google-chrome-stable --password-store=basic {url}"),
                "window_timeout_seconds": 60
            }),
        );
        assert!(launched["error"].is_null(), "{launched}");
        assert_ne!(launched["result"]["isError"], json!(true), "{launched}");
        let deadline = Instant::now() + Duration::from_secs(40);
        let title = loop {
            let listed = self.tool("window_list", json!({}));
            let title = listed["result"]["structuredContent"]["windows"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|window| window["title"].as_str())
                .find(|title| title.contains("storage=") || title.contains("signed in as"))
                .map(str::to_owned);
            if let Some(title) = title {
                break title;
            }
            assert!(Instant::now() < deadline, "the page never loaded: {listed}");
            std::thread::sleep(Duration::from_millis(300));
        };
        if let Some(directory) = std::env::var_os("KWIN_MCP_E2E_EVIDENCE").map(PathBuf::from) {
            std::thread::sleep(Duration::from_millis(1500));
            let target = directory.join(format!("{evidence}.png"));
            let _ = std::fs::remove_file(&target);
            let shot = self.tool("screenshot", json!({"save_as":target}));
            assert!(shot["error"].is_null(), "{shot}");
        }
        (launched["result"]["structuredContent"].clone(), title)
    }

    /// Runs a shell script in the session and returns what it printed.
    fn run(&mut self, script: &str) -> String {
        self.steps += 1;
        let done = self.workdir.join(format!("step-{}.out", self.steps));
        let part = self.workdir.join(format!("step-{}.part", self.steps));
        let command = format!(
            "{{ {script}\n}} > '{}' 2>&1; mv '{}' '{}'",
            part.display(),
            part.display(),
            done.display()
        );
        let launched = self.tool(
            "launch_app",
            json!({"command":command, "expect_window":false}),
        );
        assert!(launched["error"].is_null(), "{launched}");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(output) = std::fs::read_to_string(&done) {
                return output;
            }
            assert!(
                Instant::now() < deadline,
                "the session never finished: {script}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Every file under `directories` of the private HOME, with its content.
    fn files(&self, directories: &[&str]) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut pending: Vec<PathBuf> = directories
            .iter()
            .map(|directory| self.home.join(directory))
            .collect();
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(&directory)
                .into_iter()
                .flatten()
                .flatten()
            {
                let path = entry.path();
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => pending.push(path),
                    Ok(kind) if kind.is_symlink() => {
                        let link = std::fs::read_link(&path).unwrap_or_default();
                        files.insert(path, link.into_os_string().into_encoded_bytes());
                    }
                    _ => {
                        files.insert(path.clone(), std::fs::read(&path).unwrap_or_default());
                    }
                }
            }
        }
        files
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        if !self.session.is_empty() {
            let _ = self.tool("session_stop", json!({}));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// `command` with `home` as its HOME and nothing that points elsewhere.
fn private(mut command: Command, home: &Path) -> Command {
    command
        .env("HOME", home)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env_remove("CHROME_CONFIG_HOME");
    command
}

/// The made-up host profile: Chrome's, signed in to the site as `host`, and the
/// marker files.
fn sign_the_host_in(home: &Path, port: u16) {
    let status = private(Command::new("timeout"), home)
        .args([
            "60",
            "google-chrome-stable",
            "--headless=new",
            "--no-first-run",
        ])
        .arg("--password-store=basic")
        .arg(format!(
            "--user-data-dir={}",
            home.join(".config/google-chrome").display()
        ))
        .arg("--dump-dom")
        .arg(format!("http://127.0.0.1:{port}/sign-in/host"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run Chrome on the host profile");
    assert!(status.success(), "Chrome on the host profile: {status}");
    for name in MARKED {
        let path = home.join(name);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("marker directory");
        std::fs::write(path, MARKER).expect("write a marker");
    }
}

/// A database another browser has open on the host, in WAL mode as they are.
fn open_database(home: &Path) -> rusqlite::Connection {
    let database = rusqlite::Connection::open(home.join(".config/chromium/Default/Web Data"))
        .expect("open a host database");
    database
        .execute_batch(&format!(
            "PRAGMA journal_mode=WAL; CREATE TABLE marker(value); INSERT INTO marker VALUES('{MARKER}');"
        ))
        .expect("fill the host database");
    database
}

/// The files the session finds the marker in, one per line.
const FIND_MARKERS: &str = "grep -rlsF kwin-mcp-1070-marker \"$HOME/.config\" \"$HOME/.mozilla\" \"$HOME/.cache/chromium\" \"$HOME/.cache/mozilla\" \"$HOME/.local/state\" /run/kwin-mcp-host-sqlite | sort";

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn the_host_profile_stays_out_of_a_session_that_did_not_ask() {
    let port = site();
    let mut desk = Desk::start("empty", |home| sign_the_host_in(home, port));
    let database = open_database(&desk.home);
    let host = desk.files(HOST_PROFILES);
    let state = desk.files(SAVED);
    desk.initialize();

    for round in ["first", "second"] {
        let started = desk.session(json!({}));
        assert_eq!(started["browser_profile"], json!("empty"), "{started}");
        assert_eq!(started["wallet"]["mode"], json!("empty"), "{started}");
        assert!(started["chrome_profiles"].is_null(), "{started}");
        assert_eq!(desk.run(FIND_MARKERS), "", "{round}: host files reached it");
        assert_eq!(
            desk.run("cd \"$HOME/.config/google-chrome\" && find . -type f"),
            "./Default/Preferences\n",
            "{round}: the profile is not empty"
        );

        // The second round also shows that nothing was kept from the first.
        let (launched, title) = desk.visit(
            &format!("http://127.0.0.1:{port}/"),
            &format!("empty-{round}"),
        );
        assert!(
            title.contains("cookie=none storage=none"),
            "{round}: {title}"
        );
        assert_eq!(launched["cdp"], json!(true), "{launched}");
        assert!(
            launched["warning"]
                .as_str()
                .is_some_and(|warning| warning.contains("host_browser_profile=true")),
            "the launch does not say how to get the sign-ins: {launched}"
        );
        let signed = desk.tool(
            "browser_navigate",
            json!({"url":format!("http://127.0.0.1:{port}/sign-in/session")}),
        );
        assert!(signed["error"].is_null(), "{signed}");
        desk.stop();
        assert_eq!(
            desk.files(SAVED),
            state,
            "{round}: the session's sign-in was saved"
        );
    }
    // Before the database closes: that writes its log into the file.
    assert_unchanged(&host, &desk.files(HOST_PROFILES));
    drop(database);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn a_session_that_asks_gets_a_copy_of_the_host_profile() {
    let port = site();
    let mut desk = Desk::start("copy", |home| sign_the_host_in(home, port));
    let host = desk.files(HOST_PROFILES);
    desk.initialize();

    let started = desk.session(json!({"host_browser_profile":true}));
    assert_eq!(
        started["browser_profile"],
        json!("copy of the host's"),
        "{started}"
    );
    assert_eq!(
        started["chrome_profiles"].as_array().map(Vec::len),
        Some(1),
        "{started}"
    );
    assert!(
        desk.run(FIND_MARKERS)
            .contains(".mozilla/firefox/profiles.ini"),
        "the other browsers' profiles are missing"
    );
    let (launched, title) = desk.visit(&format!("http://127.0.0.1:{port}/"), "copy-first");
    assert!(
        title.contains("cookie=probe=host storage=host"),
        "the session's Chrome is not signed in: {title}"
    );
    assert!(
        launched["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("rotate session tokens")),
        "{launched}"
    );
    desk.stop();
    assert_unchanged(&host, &desk.files(HOST_PROFILES));

    // The copy's sign-in and what it saved stay out of a session that does not ask.
    desk.session(json!({}));
    let (_, title) = desk.visit(&format!("http://127.0.0.1:{port}/"), "empty-after-copy");
    assert!(title.contains("cookie=none storage=none"), "{title}");
    desk.stop();
}

/// Names the files that differ; their contents are too long for a message.
fn assert_unchanged(before: &BTreeMap<PathBuf, Vec<u8>>, after: &BTreeMap<PathBuf, Vec<u8>>) {
    assert!(!before.is_empty(), "there was no host profile");
    let changed: Vec<&PathBuf> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(changed.is_empty(), "the host profile changed: {changed:?}");
}

/// A client that cuts texts at 2048 characters must still read what the default
/// is and which option gives the sign-ins, in each text it may read alone.
#[test]
fn the_texts_a_client_reads_name_the_option() {
    let mut desk = Desk::start("texts", |_| {});
    let instructions = desk.initialize()["result"]["instructions"].clone();
    let listed = desk.request("tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().expect("tools").clone();
    let tool = |name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == json!(name))
            .unwrap_or_else(|| panic!("no {name}"))
            .clone()
    };
    let start = tool("session_start");
    for (name, text) in [
        ("instructions", &instructions),
        ("session_start", &start["description"]),
        ("launch_app", &tool("launch_app")["description"]),
    ] {
        let read: String = text.as_str().expect("a text").chars().take(2048).collect();
        for part in ["empty profile", "host_browser_profile=true", "is intended"] {
            assert!(read.contains(part), "{name} does not say {part:?}: {read}");
        }
    }
    for name in ["instructions", "session_start"] {
        let text = if name == "instructions" {
            &instructions
        } else {
            &start["description"]
        };
        assert!(
            text.as_str()
                .is_some_and(|text| text.contains("login page")),
            "{name} does not say when to ask: {text}"
        );
    }
    let option = &start["inputSchema"]["properties"]["host_browser_profile"];
    assert_eq!(option["type"], json!("boolean"), "{option}");
    assert_eq!(option["default"], json!(false), "{option}");
}
