#![allow(clippy::expect_used)]

//! `keyboard_type` and `keyboard_paste` reach fields that are focused and
//! editable even when accessibility describes the window badly.
//!
//! Chrome sometimes names a window's accessibility frame after its in-page
//! search bar once that bar was used and DevTools opened ("<bar title> <page
//! title>" instead of the window caption), and keeps that name until the page
//! title changes. `keyboard_type` matched frames by caption only, so from then
//! on it refused every field of the window: a number input, the DevTools
//! console prompt, the search bar itself (#896, #883, #871). Chrome does not
//! do it on every run, so a unit test of `input_bridge` covers that binding
//! and this case covers the fields: each takes typing, also after DevTools was
//! open, and under memory pressure, when Chrome publishes focus late. A
//! read-only input must still be refused by name, and a field too long to read
//! back is typed into and reported unverified.
//!
//! `keyboard_paste` sent its shortcut even while no window was active, as
//! right after `launch_app`, so the text reached nothing; and it did not say
//! when Konsole answered with its control-character dialog (#878).
//!
//! Run with `KWIN_MCP_E2E_SERVER=<binary>` to test another build, and
//! `KWIN_MCP_E2E_EVIDENCE=<directory>` to keep the screenshots.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

struct Desktop {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    home: PathBuf,
    session: String,
    workdir: String,
}

impl Drop for Desktop {
    fn drop(&mut self) {
        let session = self.session.clone();
        let _ = self.tool("session_stop", json!({"session_id":session}));
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

impl Desktop {
    fn start(name: &str) -> Self {
        let home = std::env::temp_dir().join(format!("kwin-mcp-{name}-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".cache")).expect("create private HOME");
        let server = std::env::var_os("KWIN_MCP_E2E_SERVER")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_kwin-mcp").into());
        let mut child = Command::new(server)
            .args(["--autoclean", "--no-viewer"])
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kwin-mcp");
        let mut desktop = Self {
            stdin: child.stdin.take().expect("server stdin"),
            stdout: BufReader::new(child.stdout.take().expect("server stdout")),
            child,
            next_id: 0,
            home,
            session: String::new(),
            workdir: String::new(),
        };
        let reply = desktop.request(
            "initialize",
            json!({
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":name,"version":"1"}
            }),
        );
        assert!(reply["result"].is_object(), "{reply}");
        writeln!(
            desktop.stdin,
            "{}",
            json!({"jsonrpc":"2.0", "method":"notifications/initialized"})
        )
        .expect("send initialized");
        let started = desktop.request(
            "tools/call",
            json!({"name":"session_start", "arguments":{"width":1280, "height":800}}),
        );
        let content = &started["result"]["structuredContent"];
        desktop.session = content["session_id"]
            .as_str()
            .expect("session id")
            .to_owned();
        desktop.workdir = content["host_shared_dir"]
            .as_str()
            .expect("workdir")
            .to_owned();
        desktop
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

    fn tool(&mut self, name: &str, mut arguments: Value) -> Value {
        arguments["session_id"] = json!(self.session);
        self.request("tools/call", json!({"name":name, "arguments":arguments}))
    }

    fn key(&mut self, key: &str) {
        let reply = self.tool("keyboard_key", json!({"key":key}));
        assert!(reply["error"].is_null(), "{key}: {reply}");
    }

    fn click(&mut self, x: i64, y: i64) {
        let reply = self.tool("mouse_click", json!({"x":x, "y":y}));
        assert!(reply["error"].is_null(), "click {x},{y}: {reply}");
        std::thread::sleep(Duration::from_millis(600));
    }

    fn type_text(&mut self, text: &str) -> Value {
        self.tool("keyboard_type", json!({"text":text}))
    }

    /// Saves the screen under `KWIN_MCP_E2E_EVIDENCE` when that is set.
    fn evidence(&mut self, name: &str) {
        let Some(directory) = std::env::var_os("KWIN_MCP_E2E_EVIDENCE") else {
            return;
        };
        let path = PathBuf::from(directory).join(format!("{name}.png"));
        let _ = std::fs::remove_file(&path);
        let shot = self.tool("screenshot", json!({"save_as":path}));
        assert!(shot["error"].is_null(), "{name}: {shot}");
    }
}

/// The delivery status of a typing or paste reply; empty when it was refused.
fn status(reply: &Value) -> &str {
    reply["result"]["structuredContent"]["delivery"]["status"]
        .as_str()
        .unwrap_or_default()
}

fn refusal(reply: &Value) -> &str {
    reply["error"]["message"].as_str().unwrap_or_default()
}

/// Page fields at fixed places: a 1280x800 Chrome window shows the page from
/// y = 95, so a field at page (20, top) with size 400x60 has its centre at
/// window (220, top + 125).
const PAGE: &str = "<!doctype html><html><head><title>typing targets</title><style>\
    input,textarea{position:absolute;left:20px;width:400px;height:60px;font-size:28px;box-sizing:border-box}\
    </style></head><body>\
    <input type=\"number\" aria-label=\"answer\" style=\"top:20px\">\
    <input aria-label=\"locked\" value=\"graded\" readonly style=\"top:100px\">\
    <textarea aria-label=\"long\" style=\"top:180px\"></textarea>\
    <p style=\"position:absolute;top:260px;left:20px;font-size:22px\">Enter the quotient</p>\
    <script>const long=document.querySelector('textarea');long.value='lorem '.repeat(60000);\
    long.addEventListener('input',event=>{document.title='long field got '+event.data})</script>\
    </body></html>";
const NUMBER: (i64, i64) = (220, 145);
const LOCKED: (i64, i64) = (220, 225);
const LONG: (i64, i64) = (220, 305);

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn chrome_fields_that_are_focused_and_editable_take_typing() {
    let mut desktop = Desktop::start("typing-targets-e2e");
    let workdir = desktop.workdir.clone();
    std::fs::write(format!("{workdir}/targets.html"), PAGE).expect("write page");
    let launched = desktop.tool(
        "launch_app",
        json!({"command":format!(
            "google-chrome-stable --disable-extensions --user-data-dir={workdir}/profile file://{workdir}/targets.html"
        ), "window_timeout_seconds":60}),
    );
    assert!(launched["error"].is_null(), "{launched}");
    std::thread::sleep(Duration::from_secs(4));

    // A number input is a spin button to accessibility.
    desktop.click(NUMBER.0, NUMBER.1);
    let number = desktop.type_text("-10");
    desktop.evidence("1-number-input");

    // The in-page search bar, opened with ctrl+f, is browser UI in its own frame.
    desktop.key("ctrl+f");
    std::thread::sleep(Duration::from_secs(1));
    let search = desktop.type_text("quotient");
    desktop.evidence("2-search-bar");
    desktop.key("Escape");
    std::thread::sleep(Duration::from_millis(500));

    // Opening DevTools after that can leave the window's frame named after the
    // search bar. The console prompt has focus.
    desktop.key("ctrl+shift+j");
    std::thread::sleep(Duration::from_secs(5));
    let console = desktop.type_text("2+3");
    desktop.evidence("3-devtools-console");
    desktop.key("F12");
    std::thread::sleep(Duration::from_secs(2));

    // A renamed frame keeps its name with DevTools closed.
    desktop.click(NUMBER.0, NUMBER.1);
    let number_again = desktop.type_text("5");
    desktop.evidence("4-number-input-after-devtools");
    desktop.key("ctrl+f");
    std::thread::sleep(Duration::from_secs(1));
    let search_again = desktop.type_text("Enter");
    desktop.evidence("5-search-bar-after-devtools");
    desktop.key("Escape");
    std::thread::sleep(Duration::from_millis(500));

    // A read-only input has focus but takes no text: refused, by name.
    desktop.click(LOCKED.0, LOCKED.1);
    let locked = desktop.type_text("x");
    // 360,000 characters are more than a snapshot reads: typed, not verified.
    desktop.click(LONG.0, LONG.1);
    let long = desktop.type_text("z");
    // The page puts what the field received into its title.
    let mut long_received = false;
    for _ in 0..50 {
        let windows = desktop.tool("window_list", json!({})).to_string();
        long_received = windows.contains("long field got z");
        if long_received {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    desktop.evidence("6-unreadable-field");
    drop(desktop);
    for (step, reply) in [
        ("number input", &number),
        ("search bar", &search),
        ("DevTools console", &console),
        ("number input after DevTools", &number_again),
        ("search bar after DevTools", &search_again),
        ("read-only input", &locked),
        ("unreadable field", &long),
    ] {
        eprintln!("{step}: {} {}", status(reply), refusal(reply));
    }

    assert_eq!(status(&number), "verified", "number input: {number}");
    assert_eq!(status(&search), "verified", "search bar: {search}");
    assert!(
        matches!(status(&console), "verified" | "unverified"),
        "the DevTools console prompt was refused: {console}"
    );
    assert_eq!(
        status(&number_again),
        "verified",
        "number input after DevTools: {number_again}"
    );
    assert_eq!(
        number_again["result"]["structuredContent"]["value_after"], "-105",
        "{number_again}"
    );
    assert_eq!(
        status(&search_again),
        "verified",
        "search bar after DevTools: {search_again}"
    );
    assert!(
        refusal(&locked).contains("\"locked\"")
            && refusal(&locked).contains("read-only or disabled"),
        "the read-only input was not refused by name: {locked}"
    );
    assert_eq!(status(&long), "unverified", "unreadable field: {long}");
    assert!(
        long_received,
        "the unreadable field did not receive the key: {long}"
    );
    let warning = long["result"]["structuredContent"]["delivery"]["warning"]
        .as_str()
        .unwrap_or_default();
    assert!(
        warning.contains("\"long\"") && warning.contains("could not read"),
        "the unverified result does not name the field: {long}"
    );
}

/// A page that puts each key it gets outside its input into its title.
const KEYS_PAGE: &str = "<!doctype html><title>keys:</title>\
    <input aria-label=\"name\" style=\"position:absolute;left:20px;top:20px;width:400px;height:60px\">\
    <script>document.addEventListener('keydown',event=>{\
    if(event.target===document.body)document.title+=event.key})</script>";
/// The input of `KEYS_PAGE`, and a place beside it, in a window without a toolbar.
const KEYS_INPUT: (i64, i64) = (220, 50);
const KEYS_BESIDE: (i64, i64) = (600, 400);

impl Desktop {
    /// Launches `command`, a program that takes the CDP port and shows
    /// `KEYS_PAGE`, and returns the class of its window.
    fn show_keys_page(&mut self, command: &str) -> String {
        let launched = self.tool(
            "launch_app",
            json!({"command":command, "window_timeout_seconds":60}),
        );
        assert_eq!(
            launched["result"]["structuredContent"]["cdp"],
            json!(true),
            "{launched}"
        );
        let window = self.titled("keys:");
        eprintln!("window: {window}");
        window["resourceClass"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// The window with exactly this title, once it is there.
    fn titled(&mut self, title: &str) -> Value {
        let mut listed = Value::Null;
        for _ in 0..50 {
            listed = self.tool("window_list", json!({}));
            let window = listed["result"]["structuredContent"]["windows"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|window| window["title"] == title);
            if let Some(window) = window {
                return window.clone();
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        panic!("no window is titled {title:?}: {listed}");
    }
}

/// An `--app` window's class is made from its address, so `keyboard_type` took
/// it for any application and typed without a field in focus (#1088).
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn an_app_window_takes_typing_like_a_browser_window() {
    let mut desktop = Desktop::start("typing-app-window-e2e");
    let workdir = desktop.workdir.clone();
    std::fs::write(format!("{workdir}/keys.html"), KEYS_PAGE).expect("write page");
    let class = desktop.show_keys_page(&format!(
        "google-chrome-stable --user-data-dir=/tmp/profile --app=file://{workdir}/keys.html"
    ));
    assert!(class.starts_with("chrome-"), "{class}");

    desktop.click(KEYS_BESIDE.0, KEYS_BESIDE.1);
    let nowhere = desktop.type_text("abc");
    desktop.titled("keys:");
    desktop.click(KEYS_INPUT.0, KEYS_INPUT.1);
    let field = desktop.type_text("abc");
    desktop.evidence("app-window-input");

    assert_eq!(
        nowhere["error"]["data"]["reason"], "text_target_unavailable",
        "{nowhere}"
    );
    assert_eq!(status(&field), "verified", "{field}");
}

/// `launch_app` gives an Electron program the port as well. Its page is the
/// program itself: the page tools leave it alone, also when it reports the user
/// agent of Chrome, and it takes keys like any application (#1089).
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Electron, and input devices"]
fn an_electron_app_with_the_port_is_no_browser() {
    let on_path = std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|directory| directory.join("electron").is_file())
    });
    if !on_path {
        eprintln!("skipped: no electron on PATH");
        return;
    }
    let mut desktop = Desktop::start("electron-port-e2e");
    let workdir = desktop.workdir.clone();
    let app = PathBuf::from(&workdir).join("app");
    std::fs::create_dir_all(&app).expect("create the app");
    for (name, content) in [
        (
            "package.json",
            r#"{"name":"keys-fixture","main":"main.js"}"#,
        ),
        (
            "main.js",
            "const {app, BrowserWindow} = require('electron');\n\
             app.userAgentFallback = 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/152.0.0.0 Safari/537.36';\n\
             app.whenReady().then(() => new BrowserWindow({width: 900, height: 600}).loadFile('index.html'));\n",
        ),
        ("index.html", KEYS_PAGE),
    ] {
        std::fs::write(app.join(name), content).expect("write the app");
    }
    std::fs::write(format!("{workdir}/other.html"), "<title>other</title>").expect("write page");
    desktop.show_keys_page(&format!(
        "electron --user-data-dir=/tmp/profile {}",
        app.display()
    ));

    for (tool, arguments) in [
        ("browser_eval", json!({"expression":"document.title"})),
        ("browser_read", json!({})),
        (
            "browser_navigate",
            json!({"url":format!("file://{workdir}/other.html")}),
        ),
    ] {
        let refused = desktop.tool(tool, arguments);
        assert_eq!(
            refused["error"]["data"]["reason"], "not_a_browser",
            "{tool}: {refused}"
        );
    }

    // In a browser window this is refused, as no field has the focus, and the
    // first key ends it, as the title changes.
    desktop.click(KEYS_BESIDE.0, KEYS_BESIDE.1);
    let typed = desktop.type_text("abc");
    desktop.evidence("electron-app");
    assert!(typed["error"].is_null(), "{typed}");
    desktop.titled("keys:abc");
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Konsole, and input devices"]
fn konsole_paste_waits_for_the_window_and_names_its_confirmation_dialog() {
    let mut desktop = Desktop::start("konsole-paste-e2e");
    let proof = format!("{}/paste-proof.txt", desktop.workdir);
    // With no window the shortcut reaches nothing, so nothing may be sent.
    let nowhere = desktop.tool("keyboard_paste", json!({"text":"echo nowhere"}));
    let launched = desktop.tool(
        "launch_app",
        json!({"command":"konsole", "window_timeout_seconds":60}),
    );
    assert!(launched["error"].is_null(), "{launched}");
    // No pause: the window is mapped but may not be active yet.
    let pasted = desktop.tool(
        "keyboard_paste",
        json!({"text":format!("echo arrived > {proof}; printf 'status=%s\\n' \"$?\"")}),
    );
    std::thread::sleep(Duration::from_secs(1));
    desktop.evidence("7-konsole-pasted-command");
    desktop.key("Return");
    let mut arrived = String::new();
    for _ in 0..50 {
        arrived = std::fs::read_to_string(&proof).unwrap_or_default();
        if !arrived.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    desktop.evidence("8-konsole-command-ran");

    // Konsole asks before it pastes a control character.
    let guarded = desktop.tool("keyboard_paste", json!({"text":"echo ctl\u{1}char"}));
    desktop.evidence("9-konsole-paste-dialog");
    desktop.key("Escape");
    drop(desktop);

    assert_eq!(
        nowhere["error"]["data"]["reason"], "no_active_window",
        "{nowhere}"
    );
    assert_eq!(
        nowhere["error"]["data"]["shortcut_submitted"], false,
        "{nowhere}"
    );
    assert_eq!(nowhere["error"]["data"]["retry_safe"], true, "{nowhere}");
    assert!(pasted["error"].is_null(), "{pasted}");
    assert_eq!(
        pasted["result"]["structuredContent"]["delivery"]["method"], "terminal",
        "{pasted}"
    );
    assert_eq!(
        arrived.trim(),
        "arrived",
        "the pasted command did not run: {pasted}"
    );
    let content = &guarded["result"]["structuredContent"];
    assert_eq!(content["delivery"]["method"], "paste_dialog", "{guarded}");
    assert!(
        content["dialog"]["title"]
            .as_str()
            .unwrap_or_default()
            .contains("Confirm Paste"),
        "{guarded}"
    );
}

/// The process called `name` in the desktop of `session`.
fn process_of(session: &str, name: &str) -> String {
    let scope = format!("kwin-mcp-{}.scope", session.trim_start_matches('s'));
    std::fs::read_dir("/proc")
        .expect("list processes")
        .flatten()
        .find(|process| {
            let text =
                |file: &str| std::fs::read_to_string(process.path().join(file)).unwrap_or_default();
            text("comm").trim() == name && text("cgroup").contains(&scope)
        })
        .unwrap_or_else(|| panic!("no {name} in {scope}"))
        .file_name()
        .to_string_lossy()
        .into_owned()
}

fn signal(pid: &str, name: &str) {
    let sent = Command::new("kill")
        .args([&format!("-{name}"), pid])
        .status()
        .expect("run kill");
    assert!(sent.success(), "kill -{name} {pid}");
}

/// Stops process `pid` for `hold` once its Wayland log shows the next Shift, so
/// that it handles the rest of a paste shortcut late, alone in its desktop.
fn hold_at_shift(pid: &str, log: &str, hold: Duration) -> std::thread::JoinHandle<bool> {
    let (pid, log) = (pid.to_owned(), log.to_owned());
    let shifts = |log: &str| {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains(".key(") && line.ends_with(", 42, 1)"))
            .count()
    };
    let before = shifts(&log);
    std::thread::spawn(move || {
        for _ in 0..2000 {
            if shifts(&log) > before {
                signal(&pid, "STOP");
                std::thread::sleep(hold);
                signal(&pid, "CONT");
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    })
}

/// #1111: Konsole can be slow to open its question, also in a desktop that is not.
/// The result says what Konsole did, however late.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Konsole, and input devices"]
fn a_paste_into_konsole_reports_what_it_did_however_late() {
    let mut desktop = Desktop::start("konsole-late-e2e");
    let log = format!("{}/konsole-wayland.log", desktop.workdir);
    let launched = desktop.tool(
        "launch_app",
        json!({"command":format!("WAYLAND_DEBUG=client konsole 2>{log}"), "window_timeout_seconds":60}),
    );
    assert!(launched["error"].is_null(), "{launched}");
    std::thread::sleep(Duration::from_secs(1));
    let konsole = process_of(&desktop.session, "konsole");
    let long = "word ".repeat(1800);
    let mut wrong = Vec::new();
    for (text, expected) in [
        ("echo plain", "terminal"),
        ("echo ctl\u{1}char", "paste_dialog"),
        // Konsole also asks before it pastes more than 8,000 characters.
        (long.as_str(), "paste_dialog"),
    ] {
        for held in [false, true] {
            let hold = held.then(|| hold_at_shift(&konsole, &log, Duration::from_millis(1500)));
            let pasted = desktop.tool("keyboard_paste", json!({"text":text}));
            if let Some(hold) = hold {
                assert!(hold.join().expect("hold Konsole"), "Konsole was not held");
            }
            let content = &pasted["result"]["structuredContent"];
            println!(
                "{} characters, held {held}: {} after {} ms",
                text.chars().count(),
                content["delivery"]["method"],
                content["elapsed_ms"]
            );
            let named = content["dialog"]["title"]
                .as_str()
                .is_some_and(|title| title.contains("Confirm Paste"));
            if content["delivery"]["method"] != expected || named != (expected == "paste_dialog") {
                wrong.push(format!("held {held}, expected {expected}: {pasted}"));
            }
            desktop.key(if named { "Escape" } else { "ctrl+c" });
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    drop(desktop);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// xterm is an X11 window without accessibility: it gets the text, and the result
/// does not claim more than was seen.
#[test]
#[ignore = "requires KDE, KWin, Xwayland, bubblewrap, pasta, xterm, and input devices"]
fn a_paste_into_xterm_arrives_and_stays_unverified() {
    let mut desktop = Desktop::start("xterm-paste-e2e");
    let proof = format!("{}/xterm-proof.txt", desktop.workdir);
    let launched = desktop.tool(
        "launch_app",
        json!({"command":"xterm", "window_timeout_seconds":60}),
    );
    assert!(launched["error"].is_null(), "{launched}");
    std::thread::sleep(Duration::from_secs(1));
    let pasted = desktop.tool(
        "keyboard_paste",
        json!({"text":format!("echo arrived > {proof}")}),
    );
    desktop.key("Return");
    let mut arrived = String::new();
    for _ in 0..50 {
        arrived = std::fs::read_to_string(&proof).unwrap_or_default();
        if !arrived.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    desktop.evidence("xterm-pasted-command");
    drop(desktop);
    assert_eq!(arrived.trim(), "arrived", "{pasted}");
    let delivery = &pasted["result"]["structuredContent"]["delivery"];
    assert_eq!(delivery["status"], "unverified", "{pasted}");
    assert_ne!(delivery["method"], "paste_not_taken", "{pasted}");
}
