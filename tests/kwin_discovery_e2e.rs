#![allow(clippy::expect_used, clippy::panic)]

//! `session_start` between KWin's ready Wayland socket and its input interface
//! (#1067). KWin creates the socket before it opens the GPU, so a compositor
//! that ends or blocks there leaves a ready socket and nothing to connect to.
//! Each case puts a `kwin_wayland` of its own first on PATH; the server, pasta,
//! bwrap, the session bus and the systemd scope are the real ones. The stand-in
//! is this test binary, started again as `stand_in_compositor`; two cases run
//! the installed KWin and stop or kill it once its socket is there. In the cases
//! of a hung graphics card the stand-in waits in the kernel's graphics code for
//! work that is never submitted, which changes nothing on the card. The
//! installed KWin takes over once that card is hidden.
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
    runtime: PathBuf,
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
    format!("#!/bin/sh\nexec {}\n", stand_in_command(bin))
}

/// The stand-in while all the host's render nodes are shown, and the installed
/// KWin once one of them is hidden.
fn stand_in_on_every_card(bin: &Path, _socket: &str) -> String {
    format!(
        "#!/bin/sh\nshown=0\nfor node in /dev/dri/renderD*; do [ -e \"$node\" ] && shown=$((shown+1)); done\n[ $shown -ge {} ] && exec {}\nexec '{}' \"$@\"\n",
        render_nodes().len(),
        stand_in_command(bin),
        installed_kwin().display()
    )
}

/// The installed KWin told to use a renderer that its virtual desktop does not
/// have. It then runs as it does where it finds no usable render device.
fn kwin_without_a_renderer(_bin: &Path, _socket: &str) -> String {
    format!(
        "#!/bin/sh\nKWIN_COMPOSE=Q exec '{}' \"$@\"\n",
        installed_kwin().display()
    )
}

/// The host's render nodes, in the order of their numbers.
fn render_nodes() -> Vec<PathBuf> {
    let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
        .expect("graphics devices")
        .flatten()
        .map(|entry| entry.path())
        .filter(|node| node.to_string_lossy().contains("/renderD"))
        .collect();
    nodes.sort();
    nodes
}

fn stand_in_command(bin: &Path) -> String {
    let copy = bin.join("stand-in/kwin_wayland");
    std::fs::create_dir_all(copy.parent().expect("stand-in directory"))
        .expect("create stand-in directory");
    std::fs::copy(std::env::current_exe().expect("test binary"), &copy).expect("copy test binary");
    format!(
        "'{}' --exact stand_in_compositor --ignored --nocapture",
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

/// A server whose sessions run the script `compositor` writes as `kwin_wayland`.
fn server_with(
    case: &str,
    compositor: impl Fn(&Path, &str) -> String,
    behavior: &str,
) -> (Server, Fixture) {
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
        runtime,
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
    (server, fixture)
}

/// Starts a session on such a server, and checks that a failed start left
/// nothing behind.
fn start_with(
    case: &str,
    compositor: impl Fn(&Path, &str) -> String,
    behavior: &str,
    timeout: Option<u64>,
) -> Started {
    let (mut server, _fixture) = server_with(case, compositor, behavior);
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
        let left: Vec<_> = std::fs::read_dir(&server.runtime)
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

#[test]
#[ignore = "requires KWin, two render nodes, pasta, uinput and systemd user D-Bus"]
fn a_compositor_hung_on_a_graphics_card_is_started_again_without_it() {
    assert!(render_nodes().len() > 1, "this host has one render node");
    let (mut server, _fixture) = server_with("hang", stand_in_on_every_card, "hang-on-one");
    let size = json!({"width":800, "height":600, "browser_profiles":"fresh"});
    let first = server.call(2, "session_start", size.clone());
    eprintln!("hang: {first}");
    let started = &first["result"]["structuredContent"];
    let cause = started["graphics_retry"]["cause"]
        .as_str()
        .unwrap_or_else(|| panic!("no second attempt: {first}"));
    assert!(
        cause.starts_with("KWin hangs in the graphics driver: kwin_wayland is alive")
            && cause.contains("drm_syncobj")
            && cause.matches("/dev/dri/renderD").count() == 1,
        "{cause}"
    );
    let warning = started["graphics_warning"].as_str().unwrap_or_default();
    assert!(
        warning.contains("KWin could not use it at an earlier start"),
        "{first}"
    );
    // The desktop is a working one: a program opens its window, a picture of it
    // can be taken, and a key does not end it.
    let session = started["session_id"].as_str().expect("session handle");
    let launched = server.call(
        3,
        "launch_app",
        json!({"session_id":session, "command":"kdialog --title k1067-again --msgbox again"}),
    );
    for (id, tool, arguments) in [
        (4, "screenshot", json!({"session_id":session})),
        (
            5,
            "keyboard_key",
            json!({"session_id":session, "key":"tab"}),
        ),
    ] {
        let answer = server.call(id, tool, arguments);
        assert!(
            answer["result"].is_object() && answer["result"]["isError"] != true,
            "{tool}: {answer}\n{launched}"
        );
    }
    let windows = server.call(6, "window_list", json!({"session_id":session}));
    assert!(
        windows.to_string().contains("k1067-again"),
        "{launched}\n{windows}"
    );
    // The first attempt left no handle behind.
    let listed = server.call(7, "session_list", json!({}));
    assert_eq!(
        listed["result"]["structuredContent"]["sessions"]
            .as_array()
            .map(Vec::len),
        Some(1),
        "{listed}"
    );

    // The card is known now, so the next session does not wait for it.
    let began = Instant::now();
    let second = server.call(8, "session_start", size);
    let elapsed = began.elapsed();
    let started = &second["result"]["structuredContent"];
    assert!(
        started["graphics_warning"].is_string() && started["graphics_retry"].is_null(),
        "{second}"
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "the second session waited {elapsed:?}"
    );
    for (id, session) in [
        (9, session),
        (10, started["session_id"].as_str().expect("handle")),
    ] {
        let stopped = server.call(id, "session_stop", json!({"session_id":session}));
        assert!(stopped["error"].is_null(), "{stopped}");
    }
}

#[test]
#[ignore = "requires a render node, pasta, uinput and systemd user D-Bus"]
fn a_compositor_hung_on_every_graphics_card_names_what_is_missing() {
    let started = start_with("hang-all", stand_in, "hang", None);
    let message = started.message();
    assert!(
        message.contains("KWin hangs in the graphics driver: kwin_wayland is alive")
            && message.contains("No other render device is left")
            && message.contains("sudo modprobe vgem"),
        "{message}"
    );
    assert!(
        started.elapsed < Duration::from_secs(30),
        "a hang was waited out for {:?}",
        started.elapsed
    );
}

/// KWin before 6.8 draws in software here, and its start then succeeds.
#[test]
#[ignore = "requires KWin 6.8, pasta, uinput and systemd user D-Bus"]
fn an_installed_kwin_that_does_not_draw_is_not_reported_as_started() {
    let started = start_with("no-renderer", kwin_without_a_renderer, "", None);
    let message = started.message();
    assert!(
        message.contains("KWin runs but does not draw, so no window could open")
            && message.contains("sudo modprobe vgem"),
        "{message}"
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
        "hang" => wait_in_the_graphics_driver(&render_nodes()),
        "hang-on-one" => {
            for node in render_nodes().iter().rev() {
                wait_in_the_graphics_driver(std::slice::from_ref(node));
            }
        }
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

/// Opens these render nodes and waits in the driver of the first that can, for
/// work that nobody submits. The wait is on a synchronization object of this
/// process and involves no other work. Returns when no driver can do that.
fn wait_in_the_graphics_driver(nodes: &[PathBuf]) {
    use std::os::fd::AsRawFd;
    // DRM_IOCTL_SYNCOBJ_CREATE and _WAIT of <drm/drm.h>, with their arguments as
    // plain words: handle and flags; then the address of the handles, the end
    // of the wait, the count with the flags above it, and the first signaled.
    const CREATE: u64 = 0xc008_64bf;
    const WAIT: u64 = 0xc020_64c3;
    const ONE_WAIT_FOR_SUBMIT: u64 = 1 | (1 << 1) << 32;
    let cards: Vec<_> = nodes
        .iter()
        .filter_map(|node| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(node)
                .ok()
        })
        .collect();
    for card in &cards {
        let mut object = [0_u32; 2];
        if unsafe { nix::libc::ioctl(card.as_raw_fd(), CREATE, &raw mut object) } != 0 {
            continue;
        }
        let mut wait = [
            u64::try_from(object.as_ptr().addr()).expect("address"),
            i64::MAX.unsigned_abs(),
            ONE_WAIT_FOR_SUBMIT,
            0,
        ];
        let done = unsafe { nix::libc::ioctl(card.as_raw_fd(), WAIT, &raw mut wait) };
        eprintln!(
            "stand-in: the driver wait returned {done}: {}",
            std::io::Error::last_os_error()
        );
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
