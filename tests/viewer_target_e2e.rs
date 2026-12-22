#![allow(clippy::expect_used)]

//! The viewer and the session it shows (#911: #894, #895, #897), and the
//! calls after which it opens (#1063), and what the agent hears when it ends
//! (#1081) or needs long to start (#1112).
//!
//! `viewer_close` for a session whose owning server is gone needs no desktop.
//! The other cases start real isolated desktops and are ignored by default:
//!
//! ```bash
//! KWIN_MCP_E2E=1 cargo test --release --test viewer_target_e2e -- --ignored --test-threads=1
//! ```
//!
//! Every viewer window opens inside an isolated desktop that the test starts,
//! never on the tester's own.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

mod viewer;

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        // Short, and outside /tmp, which an isolated desktop hides.
        let root = PathBuf::from(format!("/var/tmp/kvt-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for directory in [".config", ".local/share", ".cache", ".local/state", ".kde"] {
            std::fs::create_dir_all(root.join("home").join(directory)).expect("private HOME");
        }
        Self(root)
    }
    fn home(&self) -> PathBuf {
        self.0.join("home")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<std::process::ChildStdout>,
    next: u64,
    /// What the server sent without being asked.
    notices: Vec<Value>,
    /// The word in the last screenshot's result, by session, as an agent that
    /// has read the result knows it (#1106).
    shots: std::collections::HashMap<String, String>,
}

impl Drop for Server {
    fn drop(&mut self) {
        // Closing stdin is how a client leaves; the server then stops its
        // sessions. Kill only what does not leave by itself.
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(40);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn server_binary() -> String {
    std::env::var("KWIN_MCP_E2E_SERVER")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_kwin-mcp").to_owned())
}

fn viewer_binary() -> PathBuf {
    let server = PathBuf::from(server_binary());
    let beside = server.with_file_name("kwin-viewer");
    if beside.exists() {
        beside
    } else {
        PathBuf::from(env!("CARGO_BIN_EXE_kwin-viewer"))
    }
}

impl Server {
    /// `wrapper` runs the server under another program (for instance in a new
    /// user namespace); `environment` is added to a private HOME.
    fn start(
        home: &Path,
        wrapper: &[&str],
        arguments: &[&str],
        environment: &[(&str, &str)],
    ) -> Self {
        let binary = server_binary();
        let mut command = match wrapper.split_first() {
            Some((program, rest)) => {
                let mut command = Command::new(program);
                command.args(rest).arg(&binary);
                command
            }
            None => Command::new(&binary),
        };
        command
            .args(arguments)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("KDEHOME", home.join(".kde"))
            .envs(environment.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().expect("spawn kwin-mcp");
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("server stdout"));
        let mut server = Self {
            child,
            stdin,
            stdout,
            next: 1,
            notices: Vec::new(),
            shots: std::collections::HashMap::new(),
        };
        let reply = server.request(
            "initialize",
            json!({
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"viewer-target-e2e","version":"1"}
            }),
        );
        assert!(reply["result"].is_object(), "initialize failed: {reply}");
        server.send(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
        server
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("server stdin");
        writeln!(stdin, "{message}").expect("send request");
        stdin.flush().expect("flush request");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}));
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).expect("read reply");
            assert!(read > 0, "server closed stdout before reply {id}");
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if message["id"] == id {
                return message;
            }
            self.notices.push(message);
        }
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        viewer::shown(name, || self.tool_once(name, arguments.clone()))
    }

    /// One call, after which a viewer may still be starting. It is made as an
    /// agent does that has read every result before: viewer_open gets the word
    /// of the session's last screenshot.
    fn tool_once(&mut self, name: &str, mut arguments: Value) -> Value {
        let session = arguments["session_id"].as_str().map(str::to_owned);
        if name == "viewer_open"
            && let Some(shot) = session.as_ref().and_then(|id| self.shots.get(id))
        {
            arguments["shot"] = json!(shot);
        }
        let reply = self.request("tools/call", json!({"name":name, "arguments":arguments}));
        self.read_shot(session.as_deref(), &reply);
        reply
    }

    fn read_shot(&mut self, session: Option<&str>, reply: &Value) {
        if let Some(session) = session
            && let Some(shot) = reply["result"]["structuredContent"]["shot"].as_str()
        {
            self.shots.insert(session.to_owned(), shot.to_owned());
        }
    }

    /// viewer_open as an agent wrote it before it had the screenshot's result.
    fn blind_open(&mut self, session: &str) -> Value {
        self.request(
            "tools/call",
            json!({"name":"viewer_open", "arguments":{"session_id":session}}),
        )
    }

    /// Writes two calls back to back, as a client sends the calls of one
    /// response, and returns their replies in that order.
    fn pair(&mut self, first: (&str, Value), second: (&str, Value)) -> [Value; 2] {
        let session = first.1["session_id"].as_str().map(str::to_owned);
        let ids = [self.next, self.next + 1];
        self.next += 2;
        for (id, (name, arguments)) in ids.into_iter().zip([first, second]) {
            self.send(&json!({"jsonrpc":"2.0", "id":id, "method":"tools/call",
                "params":{"name":name, "arguments":arguments}}));
        }
        let mut replies = [Value::Null, Value::Null];
        while replies.iter().any(Value::is_null) {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).expect("read reply");
            assert!(read > 0, "server closed stdout before replies {ids:?}");
            if let Ok(message) = serde_json::from_str::<Value>(&line)
                && let Some(index) = ids.iter().position(|id| message["id"] == *id)
            {
                self.read_shot(session.as_deref(), &message);
                replies[index] = message;
            }
        }
        replies
    }

    /// Takes a screenshot of the whole screen, since a session without a window
    /// has no other.
    fn look(&mut self, session: &str) {
        let shot = self.tool("screenshot", json!({"session_id":session, "full":true}));
        assert!(shot["error"].is_null(), "{shot}");
    }

    /// Starts a session and returns its ID and workdir.
    fn session(&mut self, width: u32, height: u32) -> (String, PathBuf) {
        let started = self.tool("session_start", json!({"width":width, "height":height}));
        let content = &started["result"]["structuredContent"];
        let id = content["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("session_start: {started}"));
        let workdir = content["workdir"].as_str().expect("session workdir");
        (id.to_owned(), PathBuf::from(workdir))
    }

    /// Leaves as a client does and waits for the server's own cleanup.
    fn shut_down(mut self) {
        drop(self.stdin.take());
        let status = self.child.wait().expect("server exit");
        assert!(status.success(), "server exit: {status}");
    }
}

/// Checks that `reply` opened no viewer and says why.
fn refused(reply: &Value, workdir: &Path, why: &str) {
    let content = &reply["result"]["structuredContent"];
    assert_eq!(content["status"], "not_opened", "{reply}");
    assert_eq!(content["retry_safe"], true, "{reply}");
    assert!(
        content["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains(why)),
        "the reason does not name {why:?}: {reply}"
    );
    assert!(!workdir.join("viewer.log").exists(), "a viewer started");
}

fn opened(reply: &Value) {
    let content = &reply["result"]["structuredContent"];
    let log = content["viewer"]["log"]
        .as_str()
        .and_then(|log| std::fs::read_to_string(log).ok())
        .unwrap_or_default();
    assert_eq!(content["status"], "opened", "{reply}\n{log}");
    assert_eq!(content["viewer"]["state"], "ready", "{reply}\n{log}");
}

/// Runs the command a viewer_open names for hearing of the viewer's end, and
/// checks that it is still waiting.
fn on_end(reply: &Value) -> Child {
    let command = reply["result"]["structuredContent"]["on_end"]["run_in_background_now"]
        .as_str()
        .unwrap_or_else(|| panic!("no on_end command: {reply}"));
    let mut words = command.split(' ');
    let mut waiting = Command::new(words.next().expect("program"))
        .args(words)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("run the on_end command");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        matches!(waiting.try_wait(), Ok(None)),
        "{command} did not wait"
    );
    waiting
}

/// The line the command printed, which it must do soon after the end.
fn heard(waiting: Child) -> String {
    heard_within(waiting, Duration::from_secs(8))
}

fn heard_within(mut waiting: Child, time: Duration) -> String {
    let deadline = Instant::now() + time;
    while matches!(waiting.try_wait(), Ok(None)) {
        assert!(
            Instant::now() < deadline,
            "nobody told that the viewer ended"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = waiting.wait_with_output().expect("on_end output");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).expect("text")
}

/// Closes the viewer window of `session` on `desk` as its user does.
fn close_window(desk: &mut Server, session: &str) {
    let windows = desk.tool("window_list", json!({}));
    let title = format!("kwin-viewer {session}");
    let window = windows["result"]["structuredContent"]["windows"]
        .as_array()
        .and_then(|windows| {
            windows.iter().find(|window| {
                window["title"]
                    .as_str()
                    .is_some_and(|shown| shown.starts_with(&title))
            })
        })
        .unwrap_or_else(|| panic!("no viewer window: {windows}"));
    assert_eq!(window["resourceClass"], "kwin-viewer", "{window}");
    desk.tool("window_activate", json!({"window_id":window["id"]}));
    let pressed = desk.tool("keyboard_key", json!({"key":"alt+F4"}));
    assert!(pressed["error"].is_null(), "{pressed}");
}

/// A process that gets no CPU time until this is dropped.
struct Held(nix::unistd::Pid);

impl Held {
    fn new(pid: nix::unistd::Pid) -> Self {
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGSTOP).expect("hold a process");
        Self(pid)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = nix::sys::signal::kill(self.0, nix::sys::signal::Signal::SIGCONT);
    }
}

/// Holds the viewer `server` starts for `workdir` as soon as it runs.
fn hold_next_viewer(server: &Server, workdir: &Path) -> std::thread::JoinHandle<Held> {
    let tasks = format!("/proc/{}/task", server.child.id());
    let workdir = workdir.to_str().expect("workdir").to_owned();
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            for task in std::fs::read_dir(&tasks).expect("server threads").flatten() {
                let children =
                    std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
                for child in children.split_whitespace() {
                    let command =
                        std::fs::read(format!("/proc/{child}/cmdline")).unwrap_or_default();
                    let command = String::from_utf8_lossy(&command);
                    let mut words = command.split('\0');
                    if words
                        .next()
                        .is_some_and(|name| name.ends_with("kwin-viewer"))
                        && words.next() == Some(workdir.as_str())
                    {
                        let pid = child.parse().expect("child pid");
                        return Held::new(nix::unistd::Pid::from_raw(pid));
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("no viewer was started");
    })
}

/// Checks a viewer_open whose viewer has no picture yet.
fn starting(reply: &Value) {
    let content = &reply["result"]["structuredContent"];
    assert_eq!(content["status"], "starting", "{reply}");
    assert_eq!(content["viewer"]["state"], "starting", "{reply}");
}

fn viewer_pid(reply: &Value) -> nix::unistd::Pid {
    let pid = reply["result"]["structuredContent"]["viewer"]["pid"]
        .as_i64()
        .unwrap_or_else(|| panic!("no viewer: {reply}"));
    nix::unistd::Pid::from_raw(i32::try_from(pid).expect("pid"))
}

fn first_text(reply: &Value) -> &str {
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text: {reply}"))
}

/// A desk whose screen the viewer windows open on, a server on that desk, and
/// a session of it that shows a dialog this test drew.
fn dialog_session(home: &Path) -> (Server, Server, String, PathBuf) {
    let mut desk = Server::start(home, &[], &["--autoclean"], &[]);
    let (_desk_id, desk_dir) = desk.session(1280, 800);
    let display = desk_dir.join("wayland-0");
    let display = display.to_str().expect("desk display");
    let mut server = Server::start(home, &[], &["--autoclean"], &[("WAYLAND_DISPLAY", display)]);
    let (session, workdir) = server.session(800, 600);
    let launched = server.tool(
        "launch_app",
        json!({"session_id":session,"command":"kdialog --title drawn-here --inputbox 'Drawn by the test'"}),
    );
    assert!(launched["error"].is_null(), "{launched}");
    (desk, server, session, workdir)
}

fn require_e2e() {
    assert_eq!(
        std::env::var("KWIN_MCP_E2E").as_deref(),
        Ok("1"),
        "set KWIN_MCP_E2E=1 to run"
    );
}

/// A pid with no process, so no live `kwin-mcp` can be it.
fn dead_pid() -> u32 {
    (2..=4_194_000_u32)
        .rev()
        .find(|pid| !Path::new(&format!("/proc/{pid}")).exists())
        .expect("a free pid")
}

// #894. Needs no desktop: the owner named by the session ID does not exist.
#[test]
fn viewer_close_succeeds_for_a_session_whose_owner_is_gone() {
    let fixture = Fixture::new("gone");
    let runtime = fixture.0.join("run");
    std::fs::create_dir_all(&runtime).expect("runtime directory");
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
        .expect("restrict runtime");
    let runtime_text = runtime.to_str().expect("runtime path");
    let mut server = Server::start(
        &fixture.home(),
        &[],
        &["--no-viewer"],
        &[("XDG_RUNTIME_DIR", runtime_text)],
    );
    let dead = dead_pid();
    let session = format!("s{dead}-1");
    let closed = server.tool("viewer_close", json!({"session_id":session}));
    assert!(
        closed["error"].is_null(),
        "viewer_close must not fail for an ended session: {closed}"
    );
    let content = &closed["result"]["structuredContent"];
    assert_eq!(content["status"], "already_closed", "{closed}");
    assert_eq!(content["session_status"], "owner_exited", "{closed}");
    assert_eq!(content["session_server_pid"], dead, "{closed}");
    assert_eq!(content["session_server_running"], false, "{closed}");
    assert_eq!(content["viewer"]["state"], "closed", "{closed}");
    // Other tools still say that the session is gone.
    let shot = server.tool("screenshot", json!({"session_id":session}));
    assert_eq!(
        shot["error"]["data"]["reason"], "different_server_process",
        "{shot}"
    );
}

// #894 as reported: the owner opened a viewer, shut down and recorded its
// cleanup; another server is then asked to close that viewer.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, input devices and a viewer GPU"]
fn viewer_close_after_the_owner_shut_down_reports_the_stopped_session() {
    require_e2e();
    let fixture = Fixture::new("owner");
    let home = fixture.home();
    let mut desk = Server::start(&home, &[], &["--autoclean"], &[]);
    let (_desk_id, desk_dir) = desk.session(1280, 800);
    let display = desk_dir.join("wayland-0");
    let display = display.to_str().expect("desk display");

    let mut owner = Server::start(
        &home,
        &[],
        &["--autoclean"],
        &[("WAYLAND_DISPLAY", display)],
    );
    let (session, workdir) = owner.session(800, 600);
    let launched = owner.tool(
        "launch_app",
        json!({"session_id":session,"command":"kdialog --inputbox Check"}),
    );
    assert!(launched["error"].is_null(), "{launched}");
    // A click and handoff in the same stdio batch must not race.
    owner.send(&json!({"jsonrpc":"2.0","id":1001,"method":"tools/call",
        "params":{"name":"mouse_click","arguments":{"session_id":session,"x":100,"y":100}}}));
    let denied = owner.tool("viewer_open", json!({"session_id":session}));
    assert_eq!(
        denied["result"]["structuredContent"]["status"], "not_opened",
        "{denied}"
    );
    assert_eq!(denied["result"]["structuredContent"]["retry_safe"], true);
    assert!(!workdir.join("viewer.log").exists());
    owner.look(&session);
    let opened = owner.tool("viewer_open", json!({"session_id":session}));
    assert_eq!(
        opened["result"]["structuredContent"]["viewer"]["state"], "ready",
        "{opened}"
    );
    let viewer = opened["result"]["structuredContent"]["viewer"]["pid"]
        .as_u64()
        .expect("viewer pid");
    owner.tool("keyboard_key", json!({"session_id":session,"key":"a"}));
    let again = owner.tool("viewer_open", json!({"session_id":session}));
    assert_eq!(
        again["result"]["structuredContent"]["status"], "already_open",
        "{again}"
    );
    owner.shut_down();
    assert!(
        !Path::new(&format!("/proc/{viewer}")).exists(),
        "the viewer outlived its server"
    );
    assert!(
        !workdir.join("wayland-0").exists(),
        "the session outlived its server"
    );

    let closed = desk.tool("viewer_close", json!({"session_id":session}));
    assert!(closed["error"].is_null(), "{closed}");
    let content = &closed["result"]["structuredContent"];
    assert_eq!(content["status"], "already_closed", "{closed}");
    assert_eq!(content["session_status"], "stopped", "{closed}");
    assert_eq!(content["session_end_reason"], "server_shutdown", "{closed}");
    assert_eq!(content["session_server_running"], false, "{closed}");
}

// #1063, #1106: an agent that sends the screenshot and viewer_open in one
// response wrote viewer_open before it had the image. A client may send both at
// once, or hold viewer_open until the calls before it have returned.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, input devices and a viewer GPU"]
fn a_viewer_open_sent_with_the_screenshot_opens_nothing() {
    require_e2e();
    let fixture = Fixture::new("pair");
    let (_desk, mut server, session, workdir) = dialog_session(&fixture.home());
    let shot = || ("screenshot", json!({"session_id":session}));
    let open = || ("viewer_open", json!({"session_id":session}));

    // Held until the screenshot returned, and sent at once then.
    let taken = server.tool(shot().0, shot().1);
    assert!(taken["error"].is_null(), "{taken}");
    let held = server.blind_open(&session);
    refused(&held, &workdir, "without shot");
    // Held behind a slow call to something else as well.
    std::thread::sleep(Duration::from_secs(2));
    let slow = server.blind_open(&session);
    refused(&slow, &workdir, "without shot");
    let guessed = server.request(
        "tools/call",
        json!({"name":"viewer_open", "arguments":{"session_id":session, "shot":"guess"}}),
    );
    refused(&guessed, &workdir, "not the word");

    // Both at once, in both orders.
    let [taken, together] = server.pair(shot(), open());
    assert!(taken["error"].is_null(), "{taken}");
    refused(&together, &workdir, "without shot");
    server.tool("mouse_move", json!({"session_id":session, "x":10, "y":10}));
    let [before, taken] = server.pair(open(), shot());
    refused(&before, &workdir, "mouse_move");
    assert!(taken["error"].is_null(), "{taken}");

    // The agent has the result now, and a refused call was not its last one.
    let shown = server.tool(open().0, open().1);
    opened(&shown);

    // An open viewer stays open, whatever the order.
    let [_, again] = server.pair(shot(), open());
    assert_eq!(
        again["result"]["structuredContent"]["status"], "already_open",
        "{again}"
    );
}

// #1063: any other last call, a screenshot that failed, or one taken while
// another call still ran.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, input devices and a viewer GPU"]
fn a_viewer_opens_only_when_the_last_call_was_a_screenshot() {
    require_e2e();
    let fixture = Fixture::new("last");
    let (_desk, mut server, session, workdir) = dialog_session(&fixture.home());
    let on = |mut arguments: Value| {
        arguments["session_id"] = json!(session);
        arguments
    };
    let open = |server: &mut Server| server.tool("viewer_open", json!({"session_id":session}));

    refused(&open(&mut server), &workdir, "launch_app");
    // Nobody has looked at a session that has just started.
    let (new, new_workdir) = server.session(800, 600);
    let unseen = server.tool("viewer_open", json!({"session_id":new}));
    refused(&unseen, &new_workdir, "No screenshot of this session");
    // browser_read fails here, where no browser runs, and is the last call.
    for (name, arguments) in [
        ("mouse_click", on(json!({"x":100, "y":100}))),
        ("accessibility_tree", on(json!({}))),
        ("browser_read", on(json!({}))),
    ] {
        server.look(&session);
        server.tool(name, arguments);
        refused(&open(&mut server), &workdir, name);
    }
    let failed = server.tool("screenshot", on(json!({"region":"none"})));
    assert!(!failed["error"].is_null(), "{failed}");
    refused(&open(&mut server), &workdir, "failed");

    // Typing takes about a second, the screenshot less. Which of the two began
    // first decides the reason.
    let [typed, taken] = server.pair(
        ("keyboard_type", on(json!({"text":"still typing"}))),
        ("screenshot", on(json!({}))),
    );
    assert!(typed["error"].is_null(), "{typed}");
    assert!(taken["error"].is_null(), "{taken}");
    assert!(
        taken["result"]["structuredContent"]["shot"].is_null(),
        "{taken}"
    );
    refused(&open(&mut server), &workdir, " call ");

    // Another session's calls do not count.
    server.look(&session);
    server.tool("mouse_move", json!({"session_id":new, "x":10, "y":10}));
    let shown = open(&mut server);
    opened(&shown);

    // Once it was open, the user may have changed the page.
    let closed = server.tool("viewer_close", json!({"session_id":session}));
    assert_eq!(
        closed["result"]["structuredContent"]["status"], "closed",
        "{closed}"
    );
    let reopened = open(&mut server);
    assert_eq!(
        reopened["result"]["structuredContent"]["status"], "not_opened",
        "{reopened}"
    );
}

// #1081: the user closes the window. A command that waits returns at once, the
// client gets a notification, and the next result of any kind starts with it.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, input devices and a viewer GPU"]
fn the_agent_hears_that_the_user_closed_the_viewer() {
    require_e2e();
    let fixture = Fixture::new("close");
    let (mut desk, mut server, session, workdir) = dialog_session(&fixture.home());
    let on = |mut arguments: Value| {
        arguments["session_id"] = json!(session);
        arguments
    };
    let paste = on(json!({"target":"host", "text":"prepared"}));
    let early = server.tool("clipboard_write", paste.clone());
    assert_eq!(
        early["result"]["structuredContent"]["_viewer"]["state"], "none",
        "{early}"
    );

    // One call fills the clipboard and then opens the window.
    server.look(&session);
    let shown = server.tool("viewer_open", on(json!({"clipboard":"246813"})));
    opened(&shown);
    let filled = desk.tool("clipboard_read", json!({}));
    assert!(filled.to_string().contains("246813"), "{filled}");
    let waiting = on_end(&shown);
    let while_open = server.tool("window_list", on(json!({})));
    assert!(
        first_text(&while_open).starts_with("viewer: open since "),
        "{while_open}"
    );

    close_window(&mut desk, &session);
    let line = heard(waiting);
    assert!(line.starts_with("viewer: closed by the user at "), "{line}");
    assert!(line.contains("M, ") && line.contains(" s ago"), "{line}");
    assert!(line.contains("on the screen: \"drawn-here"), "{line}");
    let picture = line
        .trim()
        .rsplit_once("; picture: ")
        .map(|(_, path)| PathBuf::from(path))
        .unwrap_or_else(|| panic!("no picture: {line}"));
    assert!(picture.starts_with(&workdir) && picture.exists(), "{line}");

    let after = server.tool("screenshot", on(json!({})));
    assert!(
        first_text(&after).starts_with("viewer: closed by the user at "),
        "{after}"
    );
    let told = &after["result"]["structuredContent"]["_viewer"];
    assert_eq!(told["reason"], "closed_by_user", "{after}");
    assert!(told["seconds_ago"].is_u64(), "{after}");
    let failed = server.tool("screenshot", on(json!({"region":"none"})));
    assert!(
        failed["error"]["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("viewer: closed by the user at ")),
        "{failed}"
    );
    let notices = &server.notices;
    assert!(
        notices.iter().any(|notice| {
            notice["method"] == "notifications/message"
                && notice["params"]["data"]["viewer"]["reason"] == "closed_by_user"
        }),
        "no notification: {notices:?}"
    );
    let log = std::fs::read_to_string(workdir.join("viewer.log")).expect("viewer log");
    assert!(
        log.lines()
            .last()
            .is_some_and(|last| last.starts_with("kwin-mcp: viewer closed by the user at ")),
        "{log}"
    );
    let closed = server.tool("clipboard_write", paste);
    assert_eq!(
        closed["result"]["structuredContent"]["_viewer"]["reason"], "closed_by_user",
        "{closed}"
    );

    // What the user does in the viewer changes the screen: a screenshot from
    // before that does not count, nor does the server's own picture. Alt+F4
    // reaches the viewer as keys.
    server.look(&session);
    let shown = server.tool("viewer_open", on(json!({})));
    opened(&shown);
    let waiting = on_end(&shown);
    server.look(&session);
    close_window(&mut desk, &session);
    heard(waiting);
    let changed = server.tool("viewer_open", on(json!({})));
    let content = &changed["result"]["structuredContent"];
    assert_eq!(content["status"], "not_opened", "{changed}");
    assert!(
        content["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("used the viewer")),
        "{changed}"
    );

    // viewer_close says that the step is done.
    server.tool("viewer_close", on(json!({})));
    let done = server.tool("window_list", on(json!({})));
    assert!(
        done["result"]["structuredContent"]["_viewer"].is_null(),
        "{done}"
    );
}

/// The compositor of `session`.
fn compositor(session: &str) -> nix::unistd::Pid {
    let scope = format!("kwin-mcp-{}.scope", session.trim_start_matches('s'));
    let pid = std::fs::read_dir("/proc")
        .expect("list processes")
        .flatten()
        .find(|process| {
            let text =
                |file: &str| std::fs::read_to_string(process.path().join(file)).unwrap_or_default();
            text("comm").trim() == "kwin_wayland" && text("cgroup").contains(&scope)
        })
        .unwrap_or_else(|| panic!("no kwin_wayland in {scope}"))
        .file_name()
        .into_string()
        .expect("process name");
    nix::unistd::Pid::from_raw(pid.parse().expect("pid"))
}

// The review of #1101: the desktop does not answer while the clipboard is to be
// filled. The viewer opens all the same, the result says that the clipboard was
// not filled, and the server knows the viewer it opened.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, input devices and a viewer GPU"]
fn a_viewer_opens_although_the_clipboard_cannot_be_filled() {
    use nix::sys::signal::{Signal, kill};
    require_e2e();
    let fixture = Fixture::new("clip");
    let home = fixture.home();
    let mut desk = Server::start(&home, &[], &["--autoclean"], &[]);
    let (desk_id, desk_dir) = desk.session(1280, 800);
    let display = desk_dir.join("wayland-0");
    let name = display.to_str().expect("desktop name");
    let mut server = Server::start(&home, &[], &["--autoclean"], &[("WAYLAND_DISPLAY", name)]);
    let (session, workdir) = server.session(800, 600);

    server.look(&session);
    // The server gives the clipboard up before it starts the viewer, whose log
    // is the first thing of it.
    let compositor = compositor(&desk_id);
    let log = workdir.join("viewer.log");
    assert!(!log.exists(), "a viewer started before");
    kill(compositor, Signal::SIGSTOP).expect("stop the desktop's compositor");
    let resumed = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !log.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        kill(compositor, Signal::SIGCONT)
    });
    let shown = server.tool(
        "viewer_open",
        json!({"session_id":session, "clipboard":"246813"}),
    );
    resumed
        .join()
        .expect("wait for the viewer")
        .expect("resume the desktop's compositor");
    opened(&shown);
    assert!(
        shown["result"]["structuredContent"]["clipboard_error"].is_string(),
        "{shown}"
    );
    let waiting = on_end(&shown);
    let closed = server.tool("viewer_close", json!({"session_id":session}));
    assert_eq!(
        closed["result"]["structuredContent"]["status"], "closed",
        "{closed}"
    );
    let line = heard(waiting);
    assert!(
        line.starts_with("viewer: closed by the agent at "),
        "{line}"
    );
}

// #1127: the desktop started again under the same name, so the server's clipboard
// connection to it had ended. The first write afterwards reaches the new desktop.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap and input devices"]
fn a_clipboard_write_reaches_a_desktop_that_was_started_again() {
    require_e2e();
    let fixture = Fixture::new("again");
    let home = fixture.home();
    let display = fixture.0.join("display");
    let mut desk = Server::start(&home, &[], &["--autoclean"], &[]);
    let (first, first_dir) = desk.session(1280, 800);
    std::os::unix::fs::symlink(first_dir.join("wayland-0"), &display).expect("name the desktop");
    let name = display.to_str().expect("desktop name");
    let mut server = Server::start(&home, &[], &["--autoclean"], &[("WAYLAND_DISPLAY", name)]);
    let (session, _workdir) = server.session(800, 600);
    let filled = server.tool(
        "clipboard_write",
        json!({"session_id":session, "target":"host", "text":"before"}),
    );
    assert!(filled["error"].is_null(), "{filled}");

    let stopped = desk.tool("session_stop", json!({"session_id":first}));
    assert!(stopped["error"].is_null(), "{stopped}");
    let (second, second_dir) = desk.session(1280, 800);
    std::fs::remove_file(&display).expect("unname the desktop");
    std::os::unix::fs::symlink(second_dir.join("wayland-0"), &display).expect("name it again");

    let filled = server.tool(
        "clipboard_write",
        json!({"session_id":session, "target":"host", "text":"after"}),
    );
    assert!(filled["error"].is_null(), "{filled}");
    let read = desk.tool("clipboard_read", json!({"session_id":second}));
    assert_eq!(
        read["result"]["structuredContent"]["text"], "after",
        "{read}"
    );
}

// #1081: every other end of a viewer, each with its own word.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, input devices and a viewer GPU"]
fn every_end_of_a_viewer_has_its_own_word() {
    use nix::sys::signal::{Signal, kill};
    require_e2e();
    let fixture = Fixture::new("ends");
    let (_desk, mut server, session, _workdir) = dialog_session(&fixture.home());
    let show = |server: &mut Server| {
        server.look(&session);
        let shown = server.tool("viewer_open", json!({"session_id":session}));
        opened(&shown);
        shown
    };
    for (signal, detail) in [
        (Signal::SIGKILL, "(signal SIGKILL)"),
        (
            Signal::SIGTERM,
            "(stopped by a signal from another program)",
        ),
    ] {
        let shown = show(&mut server);
        let waiting = on_end(&shown);
        kill(viewer_pid(&shown), signal).expect("signal the viewer");
        let line = heard(waiting);
        assert!(line.starts_with("viewer: crashed at "), "{line}");
        assert!(line.contains(detail), "{line}");
        let next = server.tool("window_list", json!({"session_id":session}));
        assert_eq!(
            next["result"]["structuredContent"]["_viewer"]["reason"], "crashed",
            "{next}"
        );
    }

    let waiting = on_end(&show(&mut server));
    server.tool("viewer_close", json!({"session_id":session}));
    let line = heard(waiting);
    assert!(
        line.starts_with("viewer: closed by the agent at "),
        "{line}"
    );

    // The session dies under its viewer.
    let waiting = on_end(&show(&mut server));
    let listed = server.tool("session_list", json!({}));
    let sandbox = listed["result"]["structuredContent"]["sessions"][0]["sandbox_pid"]
        .as_i64()
        .and_then(|pid| i32::try_from(pid).ok())
        .unwrap_or_else(|| panic!("no sandbox: {listed}"));
    kill(nix::unistd::Pid::from_raw(sandbox), Signal::SIGKILL).expect("end the session");
    let line = heard(waiting);
    assert!(
        line.starts_with("viewer: ended with its session at "),
        "{line}"
    );
    let dead = server.tool("window_list", json!({"session_id":session}));
    assert_eq!(
        dead["error"]["data"]["_viewer"]["reason"], "session_ended",
        "{dead}"
    );
    server.tool("session_stop", json!({"session_id":session}));

    // The agent ends the session, and then the server ends.
    let (session, _) = server.session(800, 600);
    server.look(&session);
    let shown = server.tool("viewer_open", json!({"session_id":session}));
    let waiting = on_end(&shown);
    server.tool("session_stop", json!({"session_id":session}));
    let line = heard(waiting);
    assert!(
        line.starts_with("viewer: ended with its session at "),
        "{line}"
    );
    let (session, _) = server.session(800, 600);
    server.look(&session);
    let shown = server.tool("viewer_open", json!({"session_id":session}));
    let waiting = on_end(&shown);
    server.shut_down();
    let line = heard(waiting);
    assert!(
        line.starts_with("viewer: ended with its session at "),
        "{line}"
    );
}

// #1112: a viewer without CPU time is not a broken one. viewer_open says that
// it starts, the agent goes on, and the same viewer shows the session once it
// gets its time, also after more seconds than one step of its start may take.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, input devices and a viewer GPU"]
fn a_viewer_that_starts_slowly_is_left_to_start() {
    require_e2e();
    let fixture = Fixture::new("slow");
    let (mut desk, mut server, session, workdir) = dialog_session(&fixture.home());
    let on = |mut arguments: Value| {
        arguments["session_id"] = json!(session);
        arguments
    };
    server.look(&session);
    let holding = hold_next_viewer(&server, &workdir);
    let shown = server.tool_once("viewer_open", on(json!({})));
    let held = holding.join().expect("the viewer's process");
    starting(&shown);
    let viewer = viewer_pid(&shown);
    assert_eq!(viewer, held.0, "{shown}");
    let waiting = on_end(&shown);

    // Nobody types into a window that is not there, so the agent may.
    let moved = server.tool("mouse_move", on(json!({"x":10, "y":10})));
    assert!(moved["error"].is_null(), "{moved}");
    let early = server.tool("window_list", on(json!({})));
    assert!(
        first_text(&early).starts_with("viewer: starting since "),
        "{early}"
    );
    assert_eq!(
        early["result"]["structuredContent"]["_viewer"]["state"], "starting",
        "{early}"
    );

    // Held again once its limit counts, for longer than that limit.
    drop(held);
    let log = workdir.join("viewer.log");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(&log).is_ok_and(|log| log.contains("waiting for")) {
        assert!(Instant::now() < deadline, "the viewer did not go on");
        std::thread::sleep(Duration::from_millis(1));
    }
    let held = Held::new(viewer);
    std::thread::sleep(Duration::from_secs(22));
    drop(held);
    let mut again = Value::Null;
    for _ in 0..5 {
        again = server.tool_once("viewer_open", on(json!({})));
        if again["result"]["structuredContent"]["status"] != "starting" {
            break;
        }
    }
    let content = &again["result"]["structuredContent"];
    assert_eq!(content["status"], "already_open", "{again}");
    assert_eq!(content["viewer"]["state"], "ready", "{again}");
    assert_eq!(viewer_pid(&again), viewer, "another viewer took its place");

    std::thread::sleep(Duration::from_millis(500));
    let open = server.tool("window_list", on(json!({})));
    assert!(
        first_text(&open).starts_with("viewer: open since "),
        "{open}"
    );
    let told = server
        .notices
        .iter()
        .filter(|notice| notice["params"]["data"]["viewer"]["state"] == "open")
        .count();
    assert_eq!(told, 1, "the first picture: {:?}", server.notices);

    close_window(&mut desk, &session);
    let line = heard(waiting);
    assert!(line.starts_with("viewer: closed by the user at "), "{line}");
}

// #1112: a viewer that cannot show a picture ends itself, and the agent hears
// which step of its start never came. Here the desktop does not answer.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, input devices and a viewer GPU"]
fn a_viewer_whose_desktop_does_not_answer_ends_with_that_reason() {
    require_e2e();
    let fixture = Fixture::new("silent");
    let (mut desk, mut server, session, workdir) = dialog_session(&fixture.home());
    let listed = desk.tool("session_list", json!({}));
    let desk_id = listed["result"]["structuredContent"]["sessions"][0]["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no desk: {listed}"))
        .to_owned();
    let (_, scope) = session_scope(&mut desk, &desk_id);
    let compositor = std::fs::read_to_string(scope.join("cgroup.procs"))
        .expect("the desk's processes")
        .lines()
        .find(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .is_ok_and(|name| name.trim() == "kwin_wayland")
        })
        .and_then(|pid| pid.parse().ok())
        .expect("the desk's compositor");
    server.look(&session);
    let held = Held::new(nix::unistd::Pid::from_raw(compositor));
    let began = Instant::now();
    let shown = server.tool_once("viewer_open", json!({"session_id":session}));
    starting(&shown);
    assert!(
        shown["result"]["structuredContent"]["viewer"]["phase"]
            .as_str()
            .is_some_and(|phase| phase.contains("an answer from the desktop")),
        "{shown}"
    );
    let line = heard_within(on_end(&shown), Duration::from_secs(40));
    let took = began.elapsed();
    drop(held);
    assert!(line.starts_with("viewer: crashed at "), "{line}");
    assert!(
        line.contains("no first picture: 20 seconds passed without an answer from the desktop"),
        "{line}"
    );
    assert!(took >= Duration::from_secs(20), "ended after {took:?}");
    let log = std::fs::read_to_string(workdir.join("viewer.log")).expect("viewer log");
    assert!(log.contains("no first picture"), "{log}");

    // Nothing of it is in the way of the next one.
    server.look(&session);
    let shown = server.tool("viewer_open", json!({"session_id":session}));
    opened(&shown);
}

// #1063: the server that owns the session answers for the calls of others,
// and the server the agent calls for the order of the agent's own.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, input devices and a viewer GPU"]
fn a_viewer_opened_through_another_server_follows_the_same_rule() {
    require_e2e();
    let fixture = Fixture::new("via");
    let home = fixture.home();
    let (mut desk, mut owner, session, workdir) = dialog_session(&home);
    let mut caller = Server::start(&home, &[], &["--autoclean"], &[]);
    let open = || ("viewer_open", json!({"session_id":session}));

    let [taken, together] = caller.pair(("screenshot", json!({"session_id":session})), open());
    assert!(taken["error"].is_null(), "{taken}");
    // Each call reaches the owner on a connection of its own, in either order:
    // viewer_open comes without the word, or before the screenshot has ended.
    let why = if together.to_string().contains("without shot") {
        "without shot"
    } else {
        "launch_app, not a screenshot"
    };
    refused(&together, &workdir, why);

    caller.look(&session);
    let clicked = owner.tool(
        "mouse_click",
        json!({"session_id":session, "x":100, "y":100}),
    );
    assert!(clicked["error"].is_null(), "{clicked}");
    let changed = caller.tool(open().0, open().1);
    refused(&changed, &workdir, "mouse_click");

    caller.look(&session);
    let shown = caller.tool(open().0, open().1);
    opened(&shown);

    // The agent that opened it hears of its end, not only the owner's (#1081).
    let waiting = on_end(&shown);
    close_window(&mut desk, &session);
    let line = heard(waiting);
    assert!(line.starts_with("viewer: closed by the user at "), "{line}");
    let next = caller.tool("window_list", json!({"session_id":session}));
    assert_eq!(
        next["result"]["structuredContent"]["_viewer"]["reason"], "closed_by_user",
        "{next}"
    );
}

/// Entries of `directory` that are links into the sandbox's view of the
/// host's runtime directory, by name.
fn host_socket_links(directory: &Path) -> Vec<String> {
    let mut links = Vec::new();
    let Ok(entries) = std::fs::read_dir(directory) else {
        return links;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if std::fs::read_link(&path)
            .is_ok_and(|target| target.starts_with("/run/kwin-mcp-host-sockets"))
        {
            links.push(entry.file_name().to_string_lossy().into_owned());
        } else if path.is_dir() && !path.is_symlink() {
            for nested in host_socket_links(&path) {
                links.push(format!("{}/{nested}", entry.file_name().to_string_lossy()));
            }
        }
    }
    links.sort();
    links
}

// #897, #895: a server that cannot read other processes' descriptors (its
// launcher confined it: a user namespace here, a Landlock domain elsewhere)
// could not tell the desktop's sockets from helpers and linked all of them
// into the session: the host's wayland-N, pulse/native and pipewire-0. The
// session compositor connects to `pipewire-0` as it starts, so its screencast
// node could land in the host's PipeWire daemon, where the viewer cannot
// reach it.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, input devices, a viewer GPU and unprivileged user namespaces"]
fn a_confined_server_links_no_host_socket_and_its_viewer_opens() {
    require_e2e();
    let fixture = Fixture::new("blind");
    let home = fixture.home();
    let mut desk = Server::start(&home, &[], &["--autoclean"], &[]);
    let (_desk_id, desk_dir) = desk.session(1280, 800);
    let display = desk_dir.join("wayland-0");
    let display = display.to_str().expect("desk display");

    let mut confined = Server::start(
        &home,
        &["unshare", "--user", "--map-current-user"],
        &["--autoclean"],
        &[("WAYLAND_DISPLAY", display)],
    );
    let (session, workdir) = confined.session(800, 600);
    let links = host_socket_links(&workdir);
    assert!(
        links.is_empty(),
        "host sockets were linked into the session: {links:?}"
    );
    // No window is on this screen yet, and it can be looked at all the same.
    let window = confined.tool("screenshot", json!({"session_id":session}));
    assert!(
        window["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("full=true")),
        "{window}"
    );
    confined.look(&session);
    let opened = confined.tool("viewer_open", json!({"session_id":session}));
    assert_eq!(
        opened["result"]["structuredContent"]["viewer"]["state"], "ready",
        "{opened}"
    );
    let closed = confined.tool("viewer_close", json!({"session_id":session}));
    assert_eq!(
        closed["result"]["structuredContent"]["status"], "closed",
        "{closed}"
    );
}

/// A child that leads its own process group, ended with the whole group:
/// `dbus-run-session` leaves its bus and the compositor behind when it alone
/// is killed.
struct Kill(Child);

impl Kill {
    fn spawn(command: &mut Command, what: &str) -> Self {
        use std::os::unix::process::CommandExt;
        Self(
            command
                .process_group(0)
                .spawn()
                .unwrap_or_else(|error| panic!("spawn {what}: {error}")),
        )
    }

    fn signal(&self, signal: nix::sys::signal::Signal) {
        if let Ok(group) = i32::try_from(self.0.id()) {
            let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(group), signal);
        }
    }
}

impl Drop for Kill {
    fn drop(&mut self) {
        self.signal(nix::sys::signal::Signal::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && matches!(self.0.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(20));
        }
        // What the leader left behind has had its moment to write and leave.
        std::thread::sleep(Duration::from_millis(300));
        self.signal(nix::sys::signal::Signal::SIGKILL);
        let _ = self.0.wait();
    }
}

fn wait_for(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn daemon(program: &str, arguments: &[&str], home: &Path, runtime: &Path) -> Kill {
    let mut command = Command::new(program);
    command
        .args(arguments)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_RUNTIME_DIR", runtime)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("PIPEWIRE_REMOTE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Kill::spawn(&mut command, program)
}

// #897, #895, the viewer's half: a compositor whose screencast node is in
// another PipeWire daemon than the one beside its Wayland socket. The session
// manager of the daemon the viewer reads answers "no target node available",
// and the viewer used to wait four seconds for a frame and report only that.
// Two private daemons stand in for the host's and the session's.
#[test]
#[ignore = "requires KDE, KWin, PipeWire, WirePlumber, bubblewrap, input devices and a viewer GPU"]
fn the_viewer_names_a_screencast_node_that_is_in_another_pipewire_daemon() {
    require_e2e();
    let fixture = Fixture::new("node");
    let home = fixture.home();
    let mut desk = Server::start(&home, &[], &["--autoclean"], &[]);
    let (_desk_id, desk_dir) = desk.session(1280, 800);
    let host_runtime = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");

    // `other` is the daemon the compositor finds under its own runtime
    // directory's name when it starts; `own` is started there afterwards.
    let other = fixture.0.join("other");
    let own = fixture.0.join("own");
    for directory in [&other, &own] {
        std::fs::create_dir_all(directory).expect("runtime directory");
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
            .expect("restrict runtime");
    }
    // The private session managers leave the tester's sound cards, cameras
    // and Bluetooth alone.
    let manager_config = home.join(".config/wireplumber/wireplumber.conf.d");
    std::fs::create_dir_all(&manager_config).expect("session manager configuration directory");
    std::fs::write(
        manager_config.join("50-no-hardware.conf"),
        "wireplumber.profiles = {\n  main = {\n    hardware.audio = disabled\n    hardware.bluetooth = disabled\n    hardware.video-capture = disabled\n  }\n}\n",
    )
    .expect("session manager configuration");
    let _other_pipewire = daemon("pipewire", &[], &home, &other);
    wait_for("the other PipeWire daemon", || {
        other.join("pipewire-0").exists()
    });
    let _other_manager = daemon("wireplumber", &[], &home, &other);
    std::os::unix::fs::symlink(other.join("pipewire-0"), own.join("pipewire-0"))
        .expect("link the other daemon");
    let _compositor = {
        let mut command = Command::new("dbus-run-session");
        command
            .args([
                "--",
                "kwin_wayland",
                "--virtual",
                "--no-lockscreen",
                "--width",
                "800",
                "--height",
                "600",
                "--socket",
                "wayland-0",
            ])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_RUNTIME_DIR", &own)
            .env("KWIN_WAYLAND_NO_PERMISSION_CHECKS", "1")
            .env("KWIN_SCREENSHOT_NO_PERMISSION_CHECKS", "1")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Kill::spawn(&mut command, "kwin_wayland")
    };
    wait_for("the compositor's Wayland socket", || {
        own.join("wayland-0").exists()
    });
    // The compositor connects to PipeWire as it starts, which can take longer
    // than its socket: it belongs to the other daemon once that one lists it.
    wait_for("the compositor in the other PipeWire daemon", || {
        Command::new("pw-dump")
            .env("XDG_RUNTIME_DIR", &other)
            .env_remove("PIPEWIRE_RUNTIME_DIR")
            .env_remove("PIPEWIRE_REMOTE")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|dump| String::from_utf8_lossy(&dump.stdout).contains("\"kwin_wayland\""))
    });
    let _own_pipewire = daemon("pipewire", &[], &home, &own);
    wait_for("the session's own PipeWire daemon", || {
        std::fs::symlink_metadata(own.join("pipewire-0"))
            .is_ok_and(|metadata| !metadata.is_symlink())
    });
    let _own_manager = daemon("wireplumber", &[], &home, &own);
    std::thread::sleep(Duration::from_secs(2));

    let started = Instant::now();
    let mut viewer = Command::new(viewer_binary())
        .arg(&own)
        .args(["800", "600"])
        .env("XDG_RUNTIME_DIR", &host_runtime)
        .env("WAYLAND_DISPLAY", desk_dir.join("wayland-0"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run kwin-viewer");
    // A viewer that shows a picture after all does not end by itself.
    while matches!(viewer.try_wait(), Ok(None)) && started.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let took = started.elapsed();
    let _ = viewer.kill();
    let output = viewer.wait_with_output().expect("viewer output");
    let log = String::from_utf8_lossy(&output.stderr);
    let status: Value = serde_json::from_str(
        &std::fs::read_to_string(own.join("viewer-status.json")).expect("viewer status"),
    )
    .expect("viewer status JSON");
    assert_eq!(status["state"], "failed", "{status}\n{log}");
    let detail = status["detail"].as_str().expect("failure detail");
    assert!(
        detail.contains("is not in the session's PipeWire daemon")
            && detail.contains("connected to another PipeWire daemon"),
        "the viewer did not name the cause: {detail}\n{log}"
    );
    assert!(
        !output.status.success(),
        "the viewer exited successfully\n{log}"
    );
    assert!(
        took < Duration::from_secs(3),
        "the viewer waited {took:?} for a frame that cannot come\n{log}"
    );
}

/// A running session's scope unit and the directory of its cgroup.
fn session_scope(server: &mut Server, session: &str) -> (String, PathBuf) {
    let listed = server.tool("session_list", json!({}));
    let record = listed["result"]["structuredContent"]["sessions"]
        .as_array()
        .and_then(|sessions| sessions.iter().find(|entry| entry["session_id"] == session))
        .unwrap_or_else(|| panic!("session is not listed: {listed}"))
        .clone();
    let unit = record["scope_unit"]
        .as_str()
        .expect("scope unit")
        .to_owned();
    let sandbox = record["sandbox_pid"].as_u64().expect("sandbox pid");
    let group = std::fs::read_to_string(format!("/proc/{sandbox}/cgroup")).expect("sandbox cgroup");
    let group = group
        .lines()
        .filter_map(|line| line.strip_prefix("0::"))
        .next()
        .expect("cgroup v2 path");
    let (parent, _) = group
        .rsplit_once(unit.as_str())
        .expect("scope in cgroup path");
    let directory = PathBuf::from(format!("/sys/fs/cgroup{parent}{unit}"));
    assert!(
        directory.join("cgroup.procs").exists(),
        "scope cgroup: {}",
        directory.display()
    );
    (unit, directory)
}

// #922: session_stop returns after the session's scope is empty, or says
// which processes are still leaving it. A process that ignores SIGTERM makes
// the scope outlive the three seconds its stop is given, so it is killed; the
// scope must not still hold processes when session_stop has answered without
// naming them.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap and input devices"]
fn session_stop_answers_after_the_scope_is_empty_or_names_what_is_left() {
    require_e2e();
    let fixture = Fixture::new("scope");
    let mut server = Server::start(&fixture.home(), &[], &["--autoclean", "--no-viewer"], &[]);
    let (session, _workdir) = server.session(800, 600);
    let (unit, directory) = session_scope(&mut server, &session);

    let launched = server.tool(
        "launch_app",
        json!({"session_id":session, "command":"bash -c 'trap \"\" TERM; while :; do sleep 1; done'", "expect_window":false}),
    );
    assert!(launched["error"].is_null(), "{launched}");
    let stopped = server.tool("session_stop", json!({"session_id":session}));
    let members = std::fs::read_to_string(directory.join("cgroup.procs")).unwrap_or_default();
    let content = &stopped["result"]["structuredContent"];
    assert_eq!(content["status"], "stopped", "{stopped}");
    let named = content["processes_exiting"]["processes"]
        .as_array()
        .map_or(0, Vec::len);
    assert!(
        members.trim().is_empty() || named > 0,
        "session_stop answered stopped with processes still in {unit} and named none: {members:?}\n{stopped}"
    );
}
