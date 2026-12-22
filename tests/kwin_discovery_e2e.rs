#![allow(clippy::expect_used, clippy::panic)]

//! `session_start` between KWin's ready Wayland socket and its input interface
//! (#1067). KWin creates the socket before it opens the GPU, so a compositor
//! that ends or blocks there leaves a ready socket and nothing to connect to.
//! Each case puts a `kwin_wayland` of its own first on PATH; the server, pasta,
//! bwrap, the session bus and the systemd scope are the real ones. The stand-in
//! is this test binary, started again as `stand_in_compositor`; two cases run
//! the installed KWin and stop or kill it once its socket is there.
//! `KWIN_MCP_E2E_SERVER` names another server binary.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(90);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);
const BEHAVIOR: &str = "KWIN_MCP_TEST_STAND_IN";
const EIS_PATH: &str = "/org/kde/KWin/EIS/RemoteDesktop";
/// Longer than the 500 ms after which each question used to be given up.
const SLOW_ANSWER: Duration = Duration::from_millis(900);
/// A budget that ends a search for a compositor that never answers early.
const SHORT_START: u64 = 15;

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    responses: Receiver<Value>,
    stderr: PathBuf,
}

impl Server {
    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("open server stdin");
        writeln!(stdin, "{message}").expect("send request");
        stdin.flush().expect("flush request");
    }

    fn reply(&self, id: u64) -> Value {
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        loop {
            let response = self
                .responses
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("server must answer within the deadline");
            if response["id"] == id {
                return response;
            }
        }
    }

    fn call(&mut self, id: u64, name: &str, arguments: Value) -> Value {
        self.send(json!({
            "jsonrpc":"2.0", "id":id, "method":"tools/call",
            "params":{"name":name, "arguments":arguments}
        }));
        self.reply(id)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn executable(path: &Path, text: &str) {
    std::fs::write(path, text).expect("write executable");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("make it executable");
}

fn installed_kwin() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH is set");
    std::env::split_paths(&path)
        .map(|directory| directory.join("kwin_wayland"))
        .find(|candidate| candidate.is_file())
        .expect("kwin_wayland is installed")
}

/// The stand-in as a `kwin_wayland` script. The binary behind it carries the
/// same name, which is how a process table shows KWin.
fn stand_in(bin: &Path, _socket: &str) -> String {
    let copy = bin.join("stand-in/kwin_wayland");
    std::fs::create_dir_all(copy.parent().expect("stand-in directory"))
        .expect("create stand-in directory");
    std::fs::copy(std::env::current_exe().expect("test binary"), &copy).expect("copy test binary");
    format!(
        "#!/bin/sh\nexec '{}' --exact stand_in_compositor --ignored --nocapture\n",
        copy.display()
    )
}

/// The installed KWin, which gets `signal` as soon as its socket exists.
fn signalled_kwin(signal: &str) -> impl Fn(&Path, &str) -> String {
    let kwin = installed_kwin();
    move |_, socket| {
        format!(
            "#!/bin/sh\npid=$$\n( while [ ! -S \"{socket}\" ]; do :; done; kill -{signal} $pid ) &\nexec '{}' \"$@\"\n",
            kwin.display()
        )
    }
}

struct Started {
    response: Value,
    elapsed: Duration,
    stderr: String,
}

impl Started {
    fn message(&self) -> &str {
        self.response["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("session_start must fail: {}", self.response))
    }
}

/// Starts a session whose `kwin_wayland` is the script `compositor` writes, and
/// checks that a failed start left nothing behind.
fn start_with(
    case: &str,
    compositor: impl Fn(&Path, &str) -> String,
    behavior: &str,
    timeout: Option<u64>,
) -> Started {
    let root = std::env::var_os("KWIN_MCP_TEST_TMPDIR")
        .map_or_else(|| PathBuf::from("/var/tmp"), PathBuf::from);
    let fixture = Fixture(root.join(format!("k1067-{}-{case}", std::process::id())));
    let home = fixture.0.join("home");
    let runtime = fixture.0.join("run");
    let bin = home.join("bin");
    for directory in [
        ".cache",
        ".config",
        ".kde",
        ".local/share",
        ".local/state",
        "bin",
    ] {
        std::fs::create_dir_all(home.join(directory)).expect("create private HOME");
    }
    std::fs::create_dir_all(&runtime).expect("create private runtime root");
    executable(
        &bin.join("kwin_wayland"),
        &compositor(&bin, "$XDG_RUNTIME_DIR/wayland-0"),
    );
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").expect("PATH is set")
    );
    let stderr = fixture.0.join("server.stderr");
    let server = std::env::var_os("KWIN_MCP_E2E_SERVER")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_kwin-mcp").into());
    let mut child = Command::new(server)
        .args(["--no-viewer", "--autoclean"])
        .env("PATH", path)
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("KDEHOME", home.join(".kde"))
        .env("TMPDIR", &runtime)
        .env("KWIN_MCP_REPO", home.join("no-repository"))
        .env("CARGO", "/usr/bin/false")
        .env(BEHAVIOR, behavior)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(
            std::fs::File::create(&stderr).expect("create stderr log"),
        ))
        .spawn()
        .expect("spawn kwin-mcp");
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("server stdout");
    let (sender, responses) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Ok(message) = serde_json::from_str::<Value>(&line)
                && sender.send(message).is_err()
            {
                break;
            }
        }
    });
    let mut server = Server {
        child,
        stdin,
        responses,
        stderr,
    };
    server.send(json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize",
        "params":{
            "protocolVersion":"2025-06-18", "capabilities":{},
            "clientInfo":{"name":"kwin-discovery-e2e","version":"1"}
        }
    }));
    assert!(server.reply(1)["result"].is_object());
    server.send(json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
    let mut arguments = json!({"width":800, "height":600, "browser_profiles":"fresh"});
    if let Some(seconds) = timeout {
        arguments["startup_timeout_seconds"] = json!(seconds);
    }
    let began = Instant::now();
    let response = server.call(2, "session_start", arguments);
    let elapsed = began.elapsed();
    eprintln!("{case} after {elapsed:.1?}: {response}");
    let stderr = std::fs::read_to_string(&server.stderr).expect("read server stderr");
    assert!(
        stderr.contains("wayland-0 ready"),
        "the start must reach a ready Wayland socket: {response}\n{stderr}"
    );
    if response["error"].is_object() {
        let listed = server.call(3, "session_list", json!({}));
        assert_eq!(
            listed["result"]["structuredContent"]["sessions"],
            json!([]),
            "{listed}"
        );
        let left: Vec<_> = std::fs::read_dir(&runtime)
            .expect("read runtime root")
            .flatten()
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().starts_with("kwin-mcp-"))
            .collect();
        assert!(left.is_empty(), "the failed start left {left:?}");
    }
    Started {
        response,
        elapsed,
        stderr,
    }
}

#[test]
#[ignore = "requires pasta, uinput and systemd user D-Bus"]
fn a_compositor_that_exits_after_its_socket_is_reported_at_once() {
    let started = start_with("exits", stand_in, "exit", None);
    let message = started.message();
    assert!(
        message.contains(
            "KWin has ended: kwin_wayland exited with status 7 after creating its Wayland socket"
        ),
        "{message}"
    );
    assert!(
        message.contains("stand-in: no usable GPU"),
        "the compositor's own words are missing: {message}"
    );
    assert!(
        started.elapsed < Duration::from_secs(15),
        "an exit was waited out for {:?}",
        started.elapsed
    );
}

#[test]
#[ignore = "requires pasta, uinput and systemd user D-Bus"]
fn a_compositor_that_answers_slowly_is_found() {
    let started = start_with("slow", stand_in, "slow", Some(SHORT_START));
    assert!(
        started
            .stderr
            .contains("session_start: KWin unique name = :"),
        "a compositor that takes {SLOW_ANSWER:?} to answer was not found: {}",
        started.response
    );
    // The stand-in has no input socket to give, which ends the start.
    let message = started.message();
    assert!(message.contains("connectToEIS: "), "{message}");
}

#[test]
#[ignore = "requires pasta, uinput and systemd user D-Bus"]
fn a_compositor_that_leaves_questions_open_is_reported_as_not_answering() {
    let started = start_with("silent", stand_in, "silent", Some(SHORT_START));
    let message = started.message();
    assert!(
        message.contains("KWin does not answer: kwin_wayland is alive (sleeping"),
        "{message}"
    );
    assert!(
        message.contains("connected to the session bus as :")
            && message.contains("has left a question open for"),
        "{message}"
    );
}

#[test]
#[ignore = "requires pasta, uinput and systemd user D-Bus"]
fn a_compositor_without_the_interface_is_reported_with_its_plugins() {
    let started = start_with("plugins", stand_in, "plugins", Some(SHORT_START));
    let message = started.message();
    assert!(
        message.contains("KWin has started without its input interface: ")
            && message.contains("its eis plugin, which provides the interface, is not loaded (loaded: nightlight, screenshot)"),
        "{message}"
    );
}

#[test]
#[ignore = "requires pasta, uinput and systemd user D-Bus"]
fn a_compositor_that_never_joins_the_bus_is_reported_as_still_starting() {
    let started = start_with("offbus", stand_in, "offbus", Some(SHORT_START));
    let message = started.message();
    assert!(
        message.contains("KWin has not finished starting: kwin_wayland is alive (sleeping")
            && message.contains("but has not connected to the session bus"),
        "{message}"
    );
}

#[test]
#[ignore = "requires pasta, uinput and systemd user D-Bus"]
fn a_compositor_without_its_plugins_yet_is_reported_as_still_starting() {
    let started = start_with("early", stand_in, "early", Some(SHORT_START));
    let message = started.message();
    assert!(
        message.contains("KWin has not finished starting: kwin_wayland is alive (sleeping")
            && message.contains("it does not list its plugins yet"),
        "{message}"
    );
}

#[test]
#[ignore = "requires KWin, pasta, uinput and systemd user D-Bus"]
fn an_installed_kwin_stopped_at_its_socket_is_reported_as_stopped() {
    let started = start_with("stopped", signalled_kwin("STOP"), "", Some(SHORT_START));
    let message = started.message();
    assert!(
        message.contains("kwin_wayland is alive (stopped"),
        "{message}"
    );
}

#[test]
#[ignore = "requires KWin, pasta, uinput and systemd user D-Bus"]
fn an_installed_kwin_killed_at_its_socket_is_reported_with_the_signal() {
    let started = start_with("killed", signalled_kwin("KILL"), "", None);
    let message = started.message();
    assert!(
        message.contains(
            "KWin has ended: kwin_wayland exited with status 137, killed by SIGKILL (signal 9)"
        ),
        "{message}"
    );
    assert!(
        started.elapsed < Duration::from_secs(15),
        "an exit was waited out for {:?}",
        started.elapsed
    );
}

/// The compositor of the cases above. Not a test: it returns at once unless
/// one of them started it.
#[test]
#[ignore = "the stand-in compositor the other cases start"]
fn stand_in_compositor() {
    let behavior = std::env::var(BEHAVIOR).unwrap_or_default();
    if behavior.is_empty() {
        return;
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").expect("runtime directory");
    let _socket = std::os::unix::net::UnixListener::bind(Path::new(&runtime).join("wayland-0"))
        .expect("create the Wayland socket");
    match behavior.as_str() {
        "exit" => {
            std::thread::sleep(Duration::from_millis(500));
            eprintln!("stand-in: no usable GPU");
            std::process::exit(7);
        }
        "offbus" => {}
        // A connection without an object server never answers a call.
        "silent" => {
            let bus = zbus::blocking::Connection::session().expect("session bus");
            std::thread::sleep(RESPONSE_TIMEOUT);
            drop(bus);
        }
        "slow" => answer_slowly(),
        // Answers, but has nothing where KWin puts its plugins and its input.
        "early" => serve("/KWin"),
        "plugins" => serve("/Plugins"),
        other => panic!("unknown behavior {other}"),
    }
    std::thread::sleep(RESPONSE_TIMEOUT);
}

/// Offers the input interface, but takes [`SLOW_ANSWER`] over every question,
/// one after the other, as a compositor whose main loop is held up does.
fn answer_slowly() {
    let bus = zbus::blocking::Connection::session().expect("session bus");
    let calls = zbus::blocking::MessageIterator::from(&bus);
    for call in calls.flatten() {
        if call.message_type() != zbus::message::Type::MethodCall {
            continue;
        }
        let header = call.header();
        let asked = |path: &str, member: &str| {
            header.path().is_some_and(|value| value.as_str() == path)
                && header
                    .member()
                    .is_some_and(|value| value.as_str() == member)
        };
        std::thread::sleep(SLOW_ANSWER);
        let sent = if asked(EIS_PATH, "Introspect") {
            bus.reply(
                &header,
                &"<node><interface name=\"org.kde.KWin.EIS.RemoteDesktop\"><method name=\"connectToEIS\"/></interface></node>",
            )
        } else {
            bus.reply_error(
                &header,
                "org.freedesktop.DBus.Error.NotSupported",
                &"the stand-in has no input socket",
            )
        };
        sent.expect("answer a question");
    }
}

fn serve(path: &str) {
    let bus = zbus::blocking::connection::Builder::session()
        .and_then(|builder| builder.serve_at(path, Plugins))
        .and_then(zbus::blocking::connection::Builder::build)
        .expect("serve on the session bus");
    std::thread::sleep(RESPONSE_TIMEOUT);
    drop(bus);
}

struct Plugins;

#[zbus::interface(name = "org.kde.KWin.Plugins")]
impl Plugins {
    #[zbus(property)]
    fn loaded_plugins(&self) -> Vec<String> {
        vec!["nightlight".to_owned(), "screenshot".to_owned()]
    }
}
