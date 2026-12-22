#![allow(clippy::expect_used)]
//! Production-stdio checks for state a caller cannot see without the tool
//! reporting it:
//!   disk_floor    (#606) disk_min_free_mib lowers or raises the HOME overlay free-space floor
//!   stop_reports  (#607) session_start says whether session_stop deletes host_shared_dir
//!   show_desktop  (#608, #609) super+d hides windows unminimized; window_list, screenshot
//!                 and keyboard_type report it, and keyboard_type names the window it typed into
//!   hidden_import (#610) path_not_visible points at import_file, and an imported copy runs
//!   home_overlay  (#611) launch_app reports overlay arguments and a host file the session
//!                 sees a different copy of, and agrees with what the command ran
//!   launch_attribution (#615) a window that is only reactivated while the command still
//!                 runs is not the launch's window
//!   launch_completion (#645, #674) a short expect_window=false command reports its exit status
//!   late_launch_window (#654, #674) a helper-created window mapped after the deadline is reported
//!   held_modifier (#622) keyboard_type refuses while keyboard_press holds a modifier
//!   unstarted_launch (#631) a launch refused for an invisible path says the command did not start
//!   chooser_typing (#624) typing the location in Chrome's file chooser is not refused
//!   ui_name_whitespace (#633) an accessible name with a non-breaking space matches a normal-space query
//!   at_spi_launcher (#644) session_start finds the AT-SPI launcher outside PATH
//!   viewer_copy (#840) text copied with Ctrl+C in a viewer reaches the viewer host's clipboard
//!   reaped_viewer_reload (#842) input works after a reload that follows the viewer's exit
//!   result_once (#808) a result is not sent again as a log notification
//!   extension_popup (#836) a Chrome extension popup's button has clickable bounds
//!   slow_start    (#874, #876) a command still working at the deadline is a slow start, its
//!                 late window names it in window_list, and no other launch is given that window
//!   launch_without_session (#857) launch_app with no session starts one and returns its ID
//!   launch_with_viewer (#857) a launch, a screenshot and viewer_open show it
//!   unchanged_browser_handoff (#876) a running browser that takes a command without changing
//!                 any window still gets its window reported
//!
//! Run the ignored case with `systemd-run --user --wait --pipe --collect env KWIN_MCP_E2E=1
//! KWIN_MCP_E2E_SERVER=<binary> <test exe> --ignored --test-threads=1 NAME`.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CALL_TIMEOUT: Duration = Duration::from_secs(120);

fn require_e2e() {
    assert_eq!(
        std::env::var("KWIN_MCP_E2E").as_deref(),
        Ok("1"),
        "set KWIN_MCP_E2E=1 to run"
    );
}

fn nonce() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos()
}

/// One production-stdio server with a private HOME, removed on drop.
struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    responses: Receiver<Value>,
    home: PathBuf,
    next_id: u64,
    session: Option<String>,
    /// `notifications/message` log notifications the server sent.
    log_notices: usize,
}

impl Server {
    fn start(flags: &[&str]) -> Self {
        Self::start_with_path(flags, None)
    }

    fn start_with_path(flags: &[&str], path: Option<&str>) -> Self {
        Self::start_with_env(flags, path.map(|path| ("PATH", path)).as_slice())
    }

    fn start_with_env(flags: &[&str], env: &[(&str, &str)]) -> Self {
        Self::start_from(&server_program(), flags, env)
    }

    fn start_from(program: &Path, flags: &[&str], env: &[(&str, &str)]) -> Self {
        let root = std::env::var_os("KWIN_MCP_TEST_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/var/tmp"));
        let home = root.join(format!("ksr-{}-{:x}", std::process::id(), nonce()));
        for directory in [".config", ".cache", ".local/share", ".local/state", ".kde"] {
            std::fs::create_dir_all(home.join(directory)).expect("create private HOME");
        }
        let runtime = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
        let mut command = Command::new(program);
        command
            .args(flags)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("KDEHOME", home.join(".kde"))
            .env("KWIN_MCP_REPO", home.join("no-source"))
            .env("CARGO", "/usr/bin/false")
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                std::env::var("DBUS_SESSION_BUS_ADDRESS")
                    .unwrap_or_else(|_| format!("unix:path={runtime}/bus")),
            )
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env_remove("XAUTHORITY");
        for (name, value) in env {
            command.env(name, value);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn kwin-mcp");
        let stdout = child.stdout.take().expect("server stdout");
        let (sender, responses) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(value) = serde_json::from_str::<Value>(&line)
                    && sender.send(value).is_err()
                {
                    break;
                }
            }
        });
        let stdin = child.stdin.take();
        let mut server = Self {
            child,
            stdin,
            responses,
            home,
            next_id: 0,
            session: None,
            log_notices: 0,
        };
        let initialized = server.rpc(
            "initialize",
            json!({"protocolVersion":"2025-06-18", "capabilities":{},
                   "clientInfo":{"name":"session-reports-e2e","version":"1"}}),
        );
        assert!(
            initialized["result"].is_object(),
            "initialize: {initialized}"
        );
        server.write(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
        server
    }

    fn write(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("open server stdin");
        writeln!(stdin, "{message}").expect("write request");
        stdin.flush().expect("flush request");
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}));
        let deadline = Instant::now() + CALL_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let response = self
                .responses
                .recv_timeout(remaining)
                .unwrap_or_else(|error| panic!("{method} #{id}: {error}"));
            if response["method"] == json!("notifications/message") {
                self.log_notices += 1;
            }
            if response["id"] == json!(id) {
                return response;
            }
        }
    }

    /// The raw response, for calls whose failure is the expected outcome.
    fn call(&mut self, name: &str, mut arguments: Value) -> Value {
        if let Some(session) = &self.session {
            arguments["session_id"] = json!(session);
        }
        self.rpc("tools/call", json!({"name":name, "arguments":arguments}))
    }

    fn data(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.call(name, arguments);
        assert!(
            response["error"].is_null() && response["result"]["isError"] != json!(true),
            "{name} failed: {response}"
        );
        response["result"]["structuredContent"].clone()
    }

    fn start_session(&mut self, extra: Value) -> Value {
        let mut arguments = json!({"width":1280, "height":800,
                                   "startup_timeout_seconds":60});
        if let (Some(arguments), Some(extra)) = (arguments.as_object_mut(), extra.as_object()) {
            arguments.extend(extra.clone());
        }
        let started = self.data("session_start", arguments);
        self.session = Some(
            started["session_id"]
                .as_str()
                .expect("session_id")
                .to_owned(),
        );
        started
    }

    fn stop_session(&mut self) -> Value {
        let stopped = self.data("session_stop", json!({}));
        self.session = None;
        stopped
    }

    /// viewer_open as an agent calls it that has looked at a screenshot (#1063).
    fn open_viewer(&mut self) -> Value {
        self.data("screenshot", json!({}));
        std::thread::sleep(Duration::from_millis(1200));
        self.data("viewer_open", json!({}))
    }

    fn windows(&mut self) -> Value {
        self.data("window_list", json!({}))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.session.is_some() {
            let _ = self.call("session_stop", json!({}));
        }
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// Error text from a JSON-RPC error or an isError tool result.
fn failure_text(response: &Value) -> String {
    let mut text = response["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    for item in response["result"]["content"]
        .as_array()
        .into_iter()
        .flatten()
    {
        text.push(' ');
        text.push_str(item["text"].as_str().unwrap_or_default());
    }
    text
}

fn wait_until<T>(seconds: u64, what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {seconds}s waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn file_holds(path: &Path, expected: &str) -> Option<()> {
    (std::fs::read_to_string(path).ok()? == expected).then_some(())
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn disk_floor() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    let refused = server.call(
        "session_start",
        json!({"width":1280, "height":800,
               "startup_timeout_seconds":60, "disk_min_free_mib":100_000_000_u64}),
    );
    assert!(
        !refused["error"].is_null() || refused["result"]["isError"] == json!(true),
        "an impossible floor started a session: {refused}"
    );
    let text = failure_text(&refused);
    assert!(
        text.contains("disk_min_free_mib") && text.contains("free"),
        "the refusal does not name disk_min_free_mib: {text}"
    );
    server.start_session(json!({"disk_min_free_mib":64}));
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn stop_reports() {
    require_e2e();
    for (flags, removed, ttl) in [
        (&["--autoclean"][..], true, Value::Null),
        (&[][..], false, Value::Null),
        (&["--ttl", "7"][..], true, json!(7)),
    ] {
        let mut server = Server::start(flags);
        let started = server.start_session(json!({}));
        assert_eq!(
            started["workdir_removed_on_stop"],
            json!(removed),
            "{flags:?}: {started}"
        );
        assert_eq!(started["ttl_minutes"], ttl, "{flags:?}: {started}");
        let shared = PathBuf::from(
            started["host_shared_dir"]
                .as_str()
                .expect("host_shared_dir"),
        );
        let output = shared.join("shots/kept.png");
        std::fs::create_dir_all(shared.join("shots")).expect("create output directory");
        std::fs::write(&output, "png bytes").expect("write host output");
        let stopped = server.stop_session();
        let survived = output.exists();
        assert_eq!(
            survived, !removed,
            "{flags:?}: reported removal {removed}: {stopped}"
        );
        if survived {
            std::fs::remove_dir_all(&shared).expect("remove retained workdir");
        }
    }
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Konsole, and input devices"]
fn show_desktop() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    let started = server.start_session(json!({}));
    let shared = PathBuf::from(
        started["host_shared_dir"]
            .as_str()
            .expect("host_shared_dir"),
    );
    let launched = server.data(
        "launch_app",
        json!({"command":"konsole", "window_timeout_seconds":30}),
    );
    let konsole = launched["window"]
        .as_str()
        .expect("Konsole window")
        .to_owned();
    let before = server.windows();
    assert_ne!(before["showing_desktop"], json!(true), "{before}");
    assert!(
        before["windows"]
            .as_array()
            .expect("windows")
            .iter()
            .all(|window| window.get("hidden").is_none()),
        "{before}"
    );
    server.data("keyboard_key", json!({"key":"super+d"}));
    let hidden = wait_until(5, "show desktop", || {
        let list = server.windows();
        (list["showing_desktop"] == json!(true)).then_some(list)
    });
    assert!(
        hidden["windows"]
            .as_array()
            .expect("windows")
            .iter()
            .all(|window| window["hidden"] == json!(true) && window.get("minimized").is_none()),
        "windows not all hidden and unminimized: {hidden}"
    );
    assert!(
        hidden["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("show desktop")),
        "{hidden}"
    );
    let shot = server.data("screenshot", json!({}));
    assert_eq!(shot["showing_desktop"], json!(true), "{shot}");
    assert!(
        shot["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("show desktop"))
    );
    let marker = shared.join("typed-marker");
    let typed = server.data(
        "keyboard_type",
        json!({"text": format!("printf typed > {}\n", marker.display())}),
    );
    assert_eq!(typed["window"]["id"], json!(konsole), "{typed}");
    assert_eq!(
        typed["window"]["resourceClass"],
        json!("org.kde.konsole"),
        "{typed}"
    );
    assert_eq!(typed["window"]["hidden"], json!(true), "{typed}");
    assert!(
        typed["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("show desktop"))
    );
    wait_until(10, "the command typed into the hidden Konsole", || {
        file_holds(&marker, "typed")
    });
    server.data("window_activate", json!({"window_id":konsole}));
    let shown = wait_until(5, "show desktop to end", || {
        let list = server.windows();
        (list["showing_desktop"] != json!(true)).then_some(list)
    });
    assert!(
        shown["windows"]
            .as_array()
            .expect("windows")
            .iter()
            .all(|window| window.get("hidden").is_none()),
        "windows still hidden after window_activate: {shown}"
    );
    let after = server.data("screenshot", json!({}));
    assert!(
        after.get("warning").is_none(),
        "screenshot still warns: {after}"
    );
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn hidden_import() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    let started = server.start_session(json!({}));
    let shared = PathBuf::from(
        started["host_shared_dir"]
            .as_str()
            .expect("host_shared_dir"),
    );
    let host_dir = PathBuf::from(format!("/tmp/kwin-610-{:x}", nonce()));
    std::fs::create_dir(&host_dir).expect("create host /tmp directory");
    let script = host_dir.join("hello.sh");
    std::fs::write(&script, "#!/bin/sh\nprintf ran > \"$1\"\n").expect("write host script");
    let refused = server.call(
        "launch_app",
        json!({"command": format!("sh {} {}/hidden-marker", script.display(), shared.display()),
               "expect_window": false}),
    );
    let error = &refused["error"];
    assert_eq!(
        error["data"]["reason"],
        json!("path_not_visible"),
        "{refused}"
    );
    assert_eq!(
        error["data"]["import_tool"],
        json!("import_file"),
        "{refused}"
    );
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("import_file")),
        "{refused}"
    );
    let inside = "/tmp/kwin-610-hello.sh";
    server.data(
        "import_file",
        json!({"host_path": script, "session_path": inside}),
    );
    let marker = shared.join("import-marker");
    server.data(
        "launch_app",
        json!({"command": format!("sh {inside} {}", marker.display()), "expect_window": false}),
    );
    wait_until(10, "the imported script marker", || {
        file_holds(&marker, "ran")
    });
    std::fs::remove_dir_all(&host_dir).expect("remove host /tmp directory");
}

/// The result text blocks of a tool result, joined.
fn result_text(result: &Value) -> String {
    result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

fn reported_copies(result: &Value) -> Vec<String> {
    result["structuredContent"]["home_overlay"]["different_copies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|copy| copy["path"].as_str().map(str::to_owned))
        .collect()
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn home_overlay() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    let work = server.home.join("work");
    std::fs::create_dir_all(&work).expect("create HOME work directory");
    let script = work.join("run611.sh");
    std::fs::write(&script, "printf old-wording > \"$1\"\n").expect("write host script");
    let started = server.start_session(json!({}));
    let shared = PathBuf::from(
        started["host_shared_dir"]
            .as_str()
            .expect("host_shared_dir"),
    );
    let run = |server: &mut Server, marker: &str| -> (Value, String) {
        let marker = shared.join(marker);
        let response = server.call(
            "launch_app",
            json!({"command": format!("sh {} {}", script.display(), marker.display()),
                   "expect_window": false}),
        );
        assert!(response["error"].is_null(), "{response}");
        let ran = wait_until(10, "the script's marker", || {
            std::fs::read_to_string(&marker)
                .ok()
                .filter(|text| !text.is_empty())
        });
        (response["result"].clone(), ran)
    };
    let script_text = script.display().to_string();

    let (first, ran) = run(&mut server, "first");
    assert_eq!(ran, "old-wording");
    assert_eq!(
        first["structuredContent"]["home_overlay"]["overlay_paths"],
        json!([script_text]),
        "{first}"
    );
    assert!(reported_copies(&first).is_empty(), "{first}");

    // An editor's save: a new file renamed over the old one.
    let saved = work.join(".run611.sh.swp");
    std::fs::write(&saved, "printf new-wording-611 > \"$1\"\n").expect("write edited script");
    std::fs::rename(&saved, &script).expect("replace host script");
    let (second, ran) = run(&mut server, "second");
    let reported = reported_copies(&second) == vec![script_text.clone()];
    assert_eq!(
        ran == "old-wording",
        reported,
        "the report must match the copy that ran ({ran:?}): {second}"
    );
    if reported {
        assert!(result_text(&second).contains("import_file"), "{second}");
    }
    eprintln!("home_overlay: after the host edit the session ran {ran:?}");

    server.data(
        "import_file",
        json!({"host_path": script, "overwrite": true}),
    );
    let (third, ran) = run(&mut server, "third");
    assert_eq!(ran, "new-wording-611");
    assert!(reported_copies(&third).is_empty(), "{third}");

    let output = work.join("out-611");
    let made = server.data(
        "launch_app",
        json!({"command": format!("mkdir -p {}", output.display()), "expect_window": false}),
    );
    assert_eq!(
        made["home_overlay"]["overlay_paths"],
        json!([output.display().to_string()]),
        "{made}"
    );
    std::thread::sleep(Duration::from_secs(1));
    assert!(!output.exists(), "a session write reached the host HOME");
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Konsole, and input devices"]
fn launch_attribution() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    server.start_session(json!({"window_mode":"native"}));
    let window = |launched: &Value| launched["window"].as_str().expect("window id").to_owned();
    let first = window(&server.data(
        "launch_app",
        json!({"command":"konsole -e sleep 600", "window_timeout_seconds":30}),
    ));
    // This window closes by itself while the third launch is still waiting for
    // its own window; KWin then reactivates the first window.
    let closing = window(&server.data(
        "launch_app",
        json!({"command":"konsole -e sleep 4", "window_timeout_seconds":30}),
    ));
    let third = server.data(
        "launch_app",
        json!({"command":"sleep 9; exec konsole -e sleep 600", "window_timeout_seconds":40}),
    );
    let attributed = window(&third);
    assert_eq!(
        third["window_outcome"],
        json!("new"),
        "a command that is still running was given an older window: {third}"
    );
    assert!(
        attributed != first && attributed != closing,
        "the launch named an existing window: {third}"
    );
}

#[test]
#[ignore = "needs a real KDE session, bubblewrap and a Konsole"]
fn held_modifier() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    server.start_session(json!({}));
    server.data(
        "launch_app",
        json!({"command":"konsole", "window_timeout_seconds":30}),
    );
    // keyboard_press leaves Ctrl down; typing "h" now would be Ctrl+H.
    let pressed = server.data("keyboard_press", json!({"key":"CTRL+L"}));
    assert_eq!(pressed["held"], json!(true), "{pressed}");
    let refused = server.call("keyboard_type", json!({"text":"h"}));
    let text = failure_text(&refused);
    assert!(
        text.contains("still held") && text.contains("keyboard_release"),
        "typing with Ctrl held was not refused: {refused}"
    );
    server.data("keyboard_release", json!({"key":"CTRL+L"}));
    let typed = server.call("keyboard_type", json!({"text":"h"}));
    assert!(
        !failure_text(&typed).contains("still held"),
        "typing was refused after release: {typed}"
    );
}

#[test]
#[ignore = "needs a real KDE session and bubblewrap"]
fn launch_without_window_reports_fast_exit_status() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    let started = server.start_session(json!({"window_mode":"native"}));
    let shared = PathBuf::from(
        started["host_shared_dir"]
            .as_str()
            .expect("host_shared_dir"),
    );
    let marker = shared.join(format!("launch-exit-{}", nonce()));
    let begun = Instant::now();
    let launched = server.data(
        "launch_app",
        json!({"command":format!("sleep 0.35; printf completed > {}", marker.display()),
               "expect_window":false}),
    );
    assert_eq!(launched["exit_status"], json!(0), "{launched}");
    assert_eq!(
        std::fs::read_to_string(&marker).expect("command output marker"),
        "completed"
    );
    assert!(
        begun.elapsed() < Duration::from_secs(5),
        "fast no-window command took {:?}: {launched}",
        begun.elapsed()
    );
}

#[test]
#[ignore = "needs a real KDE session, bubblewrap, KDialog, and input devices"]
fn late_helper_window_is_reported_after_launch_timeout() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    let started = server.start_session(json!({"window_mode":"native"}));
    let shared = PathBuf::from(
        started["host_shared_dir"]
            .as_str()
            .expect("host_shared_dir"),
    );
    let trigger = shared.join("launch-674-service-trigger");
    let title = format!("kwin645-helper-{:x}", nonce());

    // This long-lived service starts a different process to map the window.
    // The launch being observed only signals it and has no GUI child itself.
    let service = server.data(
        "launch_app",
        json!({"command":format!(
            "while [ ! -e {} ]; do sleep 0.05; done; sleep 1.2; exec kdialog --title {} --msgbox service",
            trigger.display(), title
        ), "expect_window":false}),
    );
    assert_eq!(
        service["window_outcome"],
        json!("not_expected"),
        "{service}"
    );

    let launched = server.data(
        "launch_app",
        json!({"command":format!("printf submitted > {}; sleep 30", trigger.display()),
               "window_timeout_seconds":1}),
    );
    assert_eq!(launched["window_outcome"], json!("new"), "{launched}");
    assert_eq!(
        launched["window_observed_after_timeout"],
        json!(true),
        "{launched}"
    );

    let visible = wait_until(5, "the helper-created window in window_list", || {
        let windows = server.windows();
        windows["windows"]
            .as_array()?
            .iter()
            .any(|window| {
                window["id"] == launched["window"] && window["title"] == json!(title.as_str())
            })
            .then_some(windows)
    });
    assert!(
        visible["windows"]
            .as_array()
            .expect("windows")
            .iter()
            .any(|window| window["id"] == launched["window"] && window["title"] == json!(title)),
        "window_list did not independently verify the launch result: {visible}"
    );

    let timed_out = server.call(
        "launch_app",
        json!({"command":"sleep 30", "window_timeout_seconds":1}),
    );
    assert_eq!(timed_out["result"]["isError"], json!(true), "{timed_out}");
    let report = &timed_out["result"]["structuredContent"];
    assert_eq!(
        report["reason"],
        json!("window_not_observed"),
        "{timed_out}"
    );
    assert!(
        report["window_snapshot"]
            .as_array()
            .is_some_and(|windows| windows
                .iter()
                .any(|window| window["id"] == launched["window"])),
        "timeout did not carry the fresh helper-window inventory: {timed_out}"
    );
}

#[test]
#[ignore = "needs a real KDE session, bubblewrap and Chrome"]
fn chooser_typing() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    server.start_session(json!({}));
    server.data(
        "launch_app",
        json!({"command":"google-chrome-stable --user-data-dir=$HOME/chrome-chooser about:blank",
               "window_timeout_seconds":40}),
    );
    // Chrome's file chooser is a transient GTK window that exposes nothing to
    // AT-SPI, so typing its location is unverified, not refused.
    server.data("keyboard_key", json!({"key":"ctrl+o"}));
    wait_until(20, "Chrome's file chooser", || {
        server.windows()["windows"]
            .as_array()?
            .iter()
            .any(|window| window["transient"] == json!(true) && window["active"] == json!(true))
            .then_some(())
    });
    server.data("keyboard_key", json!({"key":"ctrl+l"}));
    let typed = server.call("keyboard_type", json!({"text":"/tmp"}));
    assert!(
        typed["error"].is_null() && typed["result"]["isError"] != json!(true),
        "typing the chooser's location was refused: {typed}"
    );
}

#[test]
#[ignore = "needs a real KDE session, bubblewrap and Chrome"]
fn ui_name_whitespace() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    server.start_session(json!({"width":1920, "height":1080}));
    let fixture = server.home.join("issue633.html");
    let accessible_name = "Sign\u{00a0}in";
    std::fs::write(
        &fixture,
        format!("<!doctype html><button aria-label=\"{accessible_name}\"></button>"),
    )
    .expect("write accessible-name fixture");
    server.data(
        "launch_app",
        json!({"command":"google-chrome-stable --user-data-dir=$HOME/chrome-issue633 file://$HOME/issue633.html",
               "window_timeout_seconds":40}),
    );
    let tree = wait_until(30, "the accessible Sign in button", || {
        let response = server.call(
            "accessibility_tree",
            json!({"show_elements":true, "max_depth":8, "timeout_seconds":10}),
        );
        let text = response["result"]["content"]
            .as_array()?
            .iter()
            .filter_map(|item| item["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        text.contains(&format!("button\t{accessible_name}"))
            .then_some(text)
    });
    assert!(
        tree.contains(&format!("button\t{accessible_name}")),
        "accessibility_tree did not expose the fixture button: {tree}"
    );
    let found = server.data(
        "find_ui_elements",
        json!({"query":"Sign in", "role":"button", "visible_only":true}),
    );
    let named: Vec<&Value> = found["elements"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|element| {
            element["role"] == json!("button") && element["name"] == json!(accessible_name)
        })
        .collect();
    assert_eq!(
        named.len(),
        1,
        "find_ui_elements lists the button returned by accessibility_tree once: {found}"
    );
    // The page's own search found it by that name too: only it knows the address.
    let surface = named
        .first()
        .and_then(|element| element["surface"].as_u64())
        .and_then(|index| usize::try_from(index).ok())
        .map(|index| &found["surfaces"][index]);
    assert!(
        surface
            .and_then(|surface| surface["url"].as_str())
            .is_some_and(|url| url.ends_with("/issue633.html")),
        "the page's own search missed the button: {found}"
    );
    server.stop_session();
}

#[test]
#[ignore = "needs a real KDE session and bubblewrap"]
fn unstarted_launch() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    let started = server.start_session(json!({}));
    let shared = PathBuf::from(
        started["host_shared_dir"]
            .as_str()
            .expect("host_shared_dir"),
    );
    let marker = shared.join("ran");
    // The command names /run/user, which the session does not see, so the
    // session shell stops before running it.
    let refused = server.call(
        "launch_app",
        json!({"command":format!("sh -c 'printf x > {}' /run/user", marker.display()),
               "expect_window":false}),
    );
    let data = &refused["error"]["data"];
    assert_eq!(data["reason"], json!("path_not_visible"), "{refused}");
    assert_eq!(data["command_started"], json!(false), "{refused}");
    assert_eq!(data["retry_safe"], json!(true), "{refused}");
    assert!(!marker.exists(), "the refused command ran");
    // The recovery the message names: the same work from a script file.
    let script = shared.join("probe.sh");
    std::fs::write(&script, format!("printf ok > {}\n", marker.display())).expect("write script");
    server.data(
        "launch_app",
        json!({"command":format!("sh {}", script.display()), "expect_window":false}),
    );
    wait_until(10, "the script's output", || file_holds(&marker, "ok"));
}

#[test]
#[ignore = "needs a real KDE session, bubblewrap, and input devices"]
fn at_spi_launcher_outside_path() {
    require_e2e();
    let mut server = Server::start_with_path(&["--autoclean"], Some("/usr/bin:/bin"));
    let started = server.data(
        "session_start",
        json!({"width":1280, "height":720, "window_mode":"native",
               "startup_timeout_seconds":30}),
    );
    server.session = Some(
        started["session_id"]
            .as_str()
            .expect("session_id")
            .to_owned(),
    );
    let session_cache = std::fs::read_dir(server.home.join(".cache/kwin-mcp"))
        .expect("session disk cache")
        .next()
        .expect("session cache directory")
        .expect("read session cache entry")
        .path();
    let sandbox_log =
        std::fs::read_to_string(session_cache.join("sandbox.log")).expect("sandbox stderr log");
    assert!(
        !sandbox_log.contains("at-spi-bus-launcher: command not found"),
        "AT-SPI bus launcher was not found: {sandbox_log}"
    );
    let _ = server.stop_session();
}

#[test]
#[ignore = "needs a real KDE session, bubblewrap and Chrome"]
fn viewer_copy() {
    require_e2e();
    // The outer session is the viewer's host desktop, so its clipboard is the
    // one a viewer copy must reach.
    let mut outer = Server::start(&["--autoclean"]);
    let outer_started = outer.start_session(json!({"width":1600, "height":1000}));
    let outer_wayland = format!(
        "{}/wayland-0",
        outer_started["host_shared_dir"]
            .as_str()
            .expect("outer host_shared_dir")
    );
    let mut inner =
        Server::start_with_env(&["--autoclean"], &[("WAYLAND_DISPLAY", &outer_wayland)]);
    let inner_started = inner.start_session(json!({"width":1280, "height":720}));
    let marker = format!("viewer-copy-{}", nonce());
    inner.data(
        "launch_app",
        json!({"command":format!("google-chrome-stable --user-data-dir=$HOME/chrome-{marker} 'data:text/html,<p style=font-size:40px>{marker}</p>'"),
               "window_timeout_seconds":40}),
    );
    let opened = inner.open_viewer();
    assert!(
        matches!(
            opened["viewer"]["state"].as_str(),
            Some("ready" | "starting")
        ),
        "viewer_open: {opened}"
    );
    let viewer_log = PathBuf::from(
        inner_started["host_shared_dir"]
            .as_str()
            .expect("inner host_shared_dir"),
    )
    .join("viewer.log");
    let mut windows = Value::Null;
    let viewer = (0..60)
        .find_map(|_| {
            std::thread::sleep(Duration::from_millis(500));
            windows = outer.windows();
            windows["windows"]
                .as_array()?
                .iter()
                .find(|window| {
                    ["resourceClass", "title"].iter().any(|field| {
                        window[*field]
                            .as_str()
                            .is_some_and(|text| text.contains("kwin-viewer"))
                    })
                })
                .and_then(|window| window["id"].as_str().map(str::to_owned))
        })
        .unwrap_or_else(|| {
            panic!(
                "no viewer window in the outer session: {windows}\nviewer log:\n{}",
                std::fs::read_to_string(&viewer_log).unwrap_or_default()
            )
        });
    outer.data("window_activate", json!({"window_id":viewer}));
    // The user's sequence: select the page text in the viewer, then Ctrl+C.
    outer.data("mouse_click", json!({"x":400, "y":300}));
    outer.data("keyboard_key", json!({"key":"ctrl+a"}));
    // A loaded browser answers Ctrl+C late (#840): hold Chrome for two seconds
    // so its copy lands well after the key reached it.
    let chrome = |signal: &str| {
        let status = Command::new("pkill")
            .args([signal, "-f", &format!("chrome-{marker}")])
            .status()
            .expect("run pkill");
        assert!(status.success(), "pkill {signal} found no Chrome process");
    };
    std::thread::sleep(Duration::from_secs(1));
    chrome("-STOP");
    outer.data("keyboard_key", json!({"key":"ctrl+c"}));
    std::thread::sleep(Duration::from_secs(2));
    chrome("-CONT");
    let copied = (0..20).find_map(|_| {
        std::thread::sleep(Duration::from_millis(500));
        let read = outer.call("clipboard_read", json!({}));
        let text = read["result"]["structuredContent"]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        text.contains(&marker).then_some(text)
    });
    let log = std::fs::read_to_string(&viewer_log).unwrap_or_default();
    assert!(
        copied.is_some(),
        "text copied in the viewer did not reach the viewer host's clipboard; viewer log:\n{log}"
    );
}

fn server_program() -> PathBuf {
    std::env::var_os("KWIN_MCP_E2E_SERVER")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_kwin-mcp")))
}

#[test]
#[ignore = "needs a real KDE session and bubblewrap"]
fn reaped_viewer_reload() {
    require_e2e();
    // The outer session hosts the viewer window, so no viewer opens on the
    // desktop running the test.
    let mut outer = Server::start(&["--autoclean"]);
    let outer_started = outer.start_session(json!({"width":1600, "height":1000}));
    let outer_wayland = format!(
        "{}/wayland-0",
        outer_started["host_shared_dir"]
            .as_str()
            .expect("outer host_shared_dir")
    );
    // A private copy of the server, so touching it reloads only this server.
    let source = server_program();
    let bin = std::env::temp_dir().join(format!("ksr-reload-{}", nonce()));
    std::fs::create_dir_all(&bin).expect("create private bin");
    let program = bin.join("kwin-mcp");
    std::fs::copy(&source, &program).expect("copy kwin-mcp");
    std::fs::copy(
        source.with_file_name("kwin-viewer"),
        bin.join("kwin-viewer"),
    )
    .expect("copy kwin-viewer");
    let program_text = program.display().to_string();
    let mut inner = Server::start_from(
        &program,
        &["--autoclean"],
        &[
            ("WAYLAND_DISPLAY", &outer_wayland),
            ("KWIN_MCP_BINARY", &program_text),
        ],
    );
    let inner_started = inner.start_session(json!({"width":1280, "height":720}));
    let workdir = inner_started["host_shared_dir"]
        .as_str()
        .expect("inner host_shared_dir")
        .to_owned();
    // A window for the click to land in.
    inner.data(
        "launch_app",
        json!({"command":"konsole", "window_timeout_seconds":30}),
    );
    let opened = inner.open_viewer();
    let viewer = wait_until(20, "the viewer process", || {
        let found = Command::new("pgrep")
            .args(["-f", &format!("kwin-viewer {workdir} ")])
            .output()
            .ok()?;
        String::from_utf8_lossy(&found.stdout)
            .lines()
            .next()?
            .trim()
            .parse::<u32>()
            .ok()
    });
    // The viewer exits on its own (window closed); the server's reaper
    // collects it while still holding its handle.
    let killed = Command::new("kill")
        .arg(viewer.to_string())
        .status()
        .expect("run kill");
    assert!(killed.success(), "kill viewer {viewer}: {opened}");
    wait_until(20, "the server to reap the viewer", || {
        (!Path::new(&format!("/proc/{viewer}")).exists()).then_some(())
    });
    // A new binary at the watched path re-executes the server in place.
    // A running executable cannot be opened for writing; its owner can still
    // set its times through a read-only handle.
    std::fs::File::open(&program)
        .and_then(|file| file.set_modified(SystemTime::now()))
        .expect("touch the server binary");
    let server = inner.child.id();
    wait_until(60, "the server to re-execute", || {
        std::fs::read(format!("/proc/{server}/environ"))
            .ok()?
            .split(|byte| *byte == 0)
            .any(|entry| entry.starts_with(b"KWIN_MCP_RESUME_FD="))
            .then_some(())
    });
    inner.windows();
    let clicked = inner.call("mouse_click", json!({"x":10, "y":10}));
    let _ = std::fs::remove_dir_all(&bin);
    assert!(
        clicked["error"].is_null() && clicked["result"]["isError"] != json!(true),
        "input after a reload that followed the viewer's exit failed: {}",
        failure_text(&clicked)
    );
}

#[test]
#[ignore = "needs a real KDE session, bubblewrap and Chrome"]
fn extension_popup() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    let started = server.start_session(json!({"width":1280, "height":800}));
    let shared = PathBuf::from(
        started["host_shared_dir"]
            .as_str()
            .expect("host_shared_dir"),
    );
    let extension = shared.join("ext836");
    std::fs::create_dir_all(&extension).expect("create extension");
    std::fs::write(
        extension.join("manifest.json"),
        r#"{"manifest_version":3,"name":"Popup836","version":"1","action":{"default_popup":"popup.html"}}"#,
    )
    .expect("write manifest");
    std::fs::write(
        extension.join("popup.html"),
        r#"<!doctype html><body style="width:260px;height:180px;margin:0"><button style="width:240px;height:60px;margin:10px">Mark clicked</button></body>"#,
    )
    .expect("write popup");
    server.data(
        "launch_app",
        json!({"command":format!("google-chrome-stable --user-data-dir=$HOME/chrome-ext-{} about:blank", nonce()),
               "window_timeout_seconds":40}),
    );
    server.data("browser_navigate", json!({"url":"chrome://extensions"}));
    server.data(
        "mouse_click_element",
        json!({"query":"Developer mode", "role":"toggle button"}),
    );
    server.data(
        "mouse_click_element",
        json!({"query":"Load unpacked", "role":"button"}),
    );
    wait_until(20, "Chrome's folder chooser", || {
        server.windows()["windows"]
            .as_array()?
            .iter()
            .any(|window| window["title"] == json!("Select the extension directory."))
            .then_some(())
    });
    server.data("keyboard_key", json!({"key":"ctrl+l"}));
    server.data(
        "keyboard_type",
        json!({"text":format!("{}/", extension.display()), "speed":3}),
    );
    // The chooser's top-right Open accepts the folder (README, Chrome Load unpacked).
    server.data("mouse_click", json!({"x":1240, "y":26}));
    std::thread::sleep(Duration::from_secs(2));
    // Toolbar Extensions button, then the Popup836 row of its menu. The
    // menu is a popup surface too; the window sits at (0, 0), so its screen
    // bounds are also window pixels for opening it.
    server.data(
        "mouse_click_element",
        json!({"query":"Extensions", "role":"button", "exact":true}),
    );
    let row = wait_until(10, "the Popup836 menu row", || {
        let found = server.data(
            "find_ui_elements",
            json!({"query":"Popup836", "role":"button", "exact":true}),
        );
        found["elements"].as_array()?.first().cloned()
    });
    let center = |bounds: &Value, axis: &str, size: &str| {
        let start = bounds[axis].as_f64().expect("bound");
        let length = bounds[size].as_f64().expect("bound");
        format!("{:.0}", start + length / 2.0)
            .parse::<i64>()
            .expect("integer pixel")
    };
    server.data(
        "mouse_click",
        json!({"x":center(&row["bounds"], "x", "w"), "y":center(&row["bounds"], "y", "h")}),
    );
    std::thread::sleep(Duration::from_secs(2));
    let windows = server.windows();
    let found = server.data("find_ui_elements", json!({"query":"Mark clicked"}));
    let button = found["elements"]
        .as_array()
        .and_then(|elements| elements.first())
        .cloned()
        .unwrap_or_default();
    assert!(
        button["mouse_coordinates_usable"] == json!(true),
        "the popup's button has no clickable bounds: {found}\nwindows: {windows}"
    );
    let clicked = server.call(
        "mouse_click_element",
        json!({"query":"Mark clicked", "role":"button"}),
    );
    assert!(
        clicked["error"].is_null() && clicked["result"]["isError"] != json!(true),
        "mouse_click_element could not click the popup's button: {}",
        failure_text(&clicked)
    );
}

#[test]
#[ignore = "needs a real KDE session and bubblewrap"]
fn result_once() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    server.start_session(json!({}));
    server.windows();
    server.stop_session();
    assert_eq!(
        server.log_notices, 0,
        "results were sent again as notifications/message log notifications"
    );
}

/// The listed window with exactly this title.
fn window_titled(windows: &Value, title: &str) -> Option<Value> {
    let listed = windows["windows"].as_array()?;
    listed
        .iter()
        .position(|window| window["title"] == json!(title))
        .map(|index| listed[index].clone())
}

/// Copies the session's screenshot into `KWIN_MCP_TEST_ARTIFACT_DIR`, when set.
fn keep_screenshot(server: &mut Server, name: &str) {
    let Some(directory) = std::env::var_os("KWIN_MCP_TEST_ARTIFACT_DIR") else {
        return;
    };
    let shot = server.data("screenshot", json!({}));
    let path = shot["path"].as_str().expect("screenshot path");
    std::fs::copy(path, PathBuf::from(directory).join(name)).expect("keep screenshot");
}

#[test]
#[ignore = "needs a real KDE session, bubblewrap, KDialog, and input devices"]
fn slow_start() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    server.start_session(json!({"window_mode":"native"}));
    let title = format!("kwin909-slow-{:x}", nonce());
    // Eight seconds of work before the window: a start that is slow, not absent.
    let command = format!(
        "end=$((SECONDS+8)); while [ $SECONDS -lt $end ]; do :; done; exec kdialog --title {title} --msgbox slow"
    );
    let slow = server.call(
        "launch_app",
        json!({"command":command, "window_timeout_seconds":1}),
    );
    let report = &slow["result"]["structuredContent"];
    assert_eq!(slow["result"]["isError"], json!(true), "{slow}");
    assert_eq!(report["reason"], json!("slow_start"), "{slow}");
    assert_eq!(report["launch_processes"]["state"], json!("busy"), "{slow}");
    assert_eq!(report["late_window_tracked"], json!(true), "{slow}");
    assert_eq!(report["retry_safe"], json!(false), "{slow}");
    let waiting = server.windows();
    assert_eq!(
        waiting["pending_launches"][0]["command"],
        json!(command),
        "window_list does not name the launch that is still starting: {waiting}"
    );

    // A second command that never maps a window waits past the moment the
    // first one's window appears. That window is not its window.
    let idle = server.call(
        "launch_app",
        json!({"command":"sleep 40", "window_timeout_seconds":12}),
    );
    let report = &idle["result"]["structuredContent"];
    assert_eq!(
        report["window_outcome"],
        json!("timeout"),
        "a launch was given the window of an earlier, slower launch: {idle}"
    );
    assert_eq!(report["reason"], json!("window_not_observed"), "{idle}");
    assert_eq!(report["launch_processes"]["state"], json!("idle"), "{idle}");

    let (window, windows) = wait_until(10, "the slow launch's window", || {
        let windows = server.windows();
        window_titled(&windows, &title).map(|window| (window, windows))
    });
    assert_eq!(
        window["launch"]["command"],
        json!(command),
        "the late window does not name its launch: {windows}"
    );
    assert_eq!(
        window["launch"]["attributed_by"],
        json!("process"),
        "{windows}"
    );
    assert_eq!(
        window["launch"]["launch_gave_up_after_seconds"],
        json!(1),
        "{windows}"
    );
    let still_waiting: Vec<&Value> = windows["pending_launches"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|launch| &launch["command"])
        .collect();
    assert_eq!(still_waiting, [&json!("sleep 40")], "{windows}");
    keep_screenshot(&mut server, "slow-start-late-window.png");
}

#[test]
#[ignore = "needs a real KDE session, bubblewrap, KDialog, and input devices"]
fn launch_without_session() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    let title = format!("kwin857-{:x}", nonce());
    let launched = server.data(
        "launch_app",
        json!({"command":format!("kdialog --title {title} --msgbox one-call")}),
    );
    assert_eq!(launched["session_started"], json!(true), "{launched}");
    assert_eq!(launched["window_outcome"], json!("new"), "{launched}");
    let session = launched["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no session_id in the launch result: {launched}"))
        .to_owned();
    assert!(
        launched["session"]["host_shared_dir"].is_string(),
        "{launched}"
    );

    // The next call without session_id runs in that session and starts none.
    let again = server.data(
        "launch_app",
        json!({"command":format!("kdialog --title {title}-2 --msgbox same-session")}),
    );
    assert!(again["session_started"].is_null(), "{again}");
    let sessions = server.data("session_list", json!({}));
    let listed: Vec<&Value> = sessions["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|record| &record["session_id"])
        .collect();
    assert_eq!(listed, [&json!(session)], "{sessions}");

    server.session = Some(session);
    let windows = server.windows();
    for expected in [title.clone(), format!("{title}-2")] {
        assert!(
            window_titled(&windows, &expected).is_some(),
            "{expected} is not in the session launch_app started: {windows}"
        );
    }
    keep_screenshot(&mut server, "launch-without-session.png");
}

#[test]
#[ignore = "needs a real KDE session, bubblewrap, KDialog, and input devices"]
fn launch_with_viewer() {
    require_e2e();
    // The outer session is the desktop the viewer window opens on.
    let mut outer = Server::start(&["--autoclean"]);
    let outer_started = outer.start_session(json!({"width":1600, "height":1000}));
    let outer_wayland = format!(
        "{}/wayland-0",
        outer_started["host_shared_dir"]
            .as_str()
            .expect("outer host_shared_dir")
    );
    // The session launch_app starts takes the server's default size.
    let mut inner = Server::start_with_env(
        &["--autoclean", "--width", "1280", "--height", "720"],
        &[("WAYLAND_DISPLAY", &outer_wayland)],
    );
    let launched = inner.data(
        "launch_app",
        json!({"command":"kdialog --title kwin857-viewer --msgbox shown"}),
    );
    assert_eq!(launched["session"]["width"], json!(1280), "{launched}");
    inner.session = launched["session_id"].as_str().map(str::to_owned);
    assert_eq!(launched["session_started"], json!(true), "{launched}");
    let opened = inner.open_viewer();
    assert_eq!(opened["viewer"]["state"], json!("ready"), "{opened}");
    wait_until(30, "the viewer window on the outer desktop", || {
        let windows = outer.windows();
        windows["windows"]
            .as_array()?
            .iter()
            .any(|window| {
                ["resourceClass", "title"].iter().any(|field| {
                    window[*field]
                        .as_str()
                        .is_some_and(|text| text.contains("kwin-viewer"))
                })
            })
            .then_some(())
    });
    std::thread::sleep(Duration::from_secs(2));
    keep_screenshot(&mut outer, "launch-with-viewer.png");
}

#[test]
#[ignore = "needs a real KDE session, bubblewrap and Chrome"]
fn unchanged_browser_handoff() {
    require_e2e();
    let mut server = Server::start(&["--autoclean"]);
    server.start_session(json!({}));
    let title = format!("kwin909-same-{:x}", nonce());
    let command = format!(
        "google-chrome-stable --user-data-dir=$HOME/chrome-909 'data:text/html,<title>{title}</title>same'"
    );
    let first = server.data(
        "launch_app",
        json!({"command":command, "window_timeout_seconds":40}),
    );
    assert_eq!(first["window_outcome"], json!("new"), "{first}");
    wait_until(20, "the page title", || {
        let windows = server.windows();
        windows["windows"]
            .as_array()?
            .iter()
            .any(|window| {
                window["id"] == first["window"]
                    && window["title"]
                        .as_str()
                        .is_some_and(|text| text.contains(&title))
            })
            .then_some(())
    });
    // The running browser opens the same page in another tab: no new window,
    // and the window that takes it keeps its title and its focus.
    let begun = Instant::now();
    let again = server.data(
        "launch_app",
        json!({"command":command, "window_timeout_seconds":20}),
    );
    assert_eq!(
        again["window_outcome"],
        json!("reused_existing"),
        "the browser window that took the request was not reported: {again}"
    );
    assert_eq!(again["window"], first["window"], "{again}");
    assert!(
        begun.elapsed() < Duration::from_secs(15),
        "the hand-off was reported after {:?}: {again}",
        begun.elapsed()
    );
}
