#![allow(clippy::expect_used)]

//! Production-stdio regression for #852. A bwrap that is refused its UID map
//! ends the startup sandbox. Both retained and autocleaned workdirs must
//! report that stderr and the namespace guidance to the caller. NoNewPrivs no
//! longer causes the refusal (see `no_new_privs_e2e.rs`), so a stand-in `bwrap`
//! first on PATH prints what the real one prints where nested user namespaces
//! are forbidden; the server still starts its real pasta and systemd scope.
//!
//! #1102 uses a stand-in too: it removes a folder with host sockets or a live
//! database, as another program may between the server's look at the host and
//! bwrap's, and then runs the real bwrap. The desktop must start without it.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
const UID_MAP_REFUSAL: &str = "bwrap: setting up uid map: Operation not permitted";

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

    fn close(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().expect("check server exit") {
                assert!(
                    status.success(),
                    "server failed after stdin closed: {status}"
                );
                return;
            }
            assert!(
                Instant::now() < deadline,
                "server did not exit on stdin EOF"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A server with a private HOME and runtime root, whose sessions find a bwrap of
/// the test's own first on PATH. The server goes before its files do.
struct Run {
    server: Server,
    home: PathBuf,
    runtime: PathBuf,
    bin: PathBuf,
    _fixture: Fixture,
}

impl Run {
    /// Makes `script` the bwrap of the next session.
    fn stand_in(&self, script: &str) {
        let bwrap = self.bin.join("bwrap");
        std::fs::write(&bwrap, script).expect("write stand-in bwrap");
        std::fs::set_permissions(&bwrap, std::fs::Permissions::from_mode(0o755))
            .expect("make stand-in executable");
    }
}

fn start_server(case: &str, autoclean: bool, environment: impl FnOnce(&mut Command)) -> Run {
    // A session has a /tmp of its own, so a HOME there would not be seen in it.
    let root = std::env::var_os("KWIN_MCP_TEST_TMPDIR")
        .or_else(|| std::env::var_os("TMPDIR"))
        .map_or_else(|| PathBuf::from("/var/tmp"), PathBuf::from);
    let fixture = Fixture(root.join(format!("k852-{}-{case}", std::process::id())));
    let home = fixture.0.join("home");
    let runtime = fixture.0.join("run");
    let bin = fixture.0.join("bin");
    for directory in [".cache", ".config", ".local/share"] {
        std::fs::create_dir_all(home.join(directory)).expect("create private HOME");
    }
    std::fs::create_dir_all(&runtime).expect("create private runtime root");
    std::fs::create_dir_all(&bin).expect("create stand-in directory");
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").expect("PATH is set")
    );
    let server = std::env::var_os("KWIN_MCP_E2E_SERVER")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_kwin-mcp").into());
    let mut command = Command::new(server);
    command.arg("--no-viewer");
    if autoclean {
        command.arg("--autoclean");
    }
    command
        .env("PATH", path)
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_STATE_HOME", home.join(".state"))
        .env("TMPDIR", &runtime)
        .env("KWIN_MCP_REPO", home.join("no-repository"))
        .env("CARGO", "/usr/bin/false")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(
            std::fs::File::create(fixture.0.join("server.stderr")).expect("create stderr log"),
        ));
    environment(&mut command);
    let mut child = command.spawn().expect("spawn kwin-mcp");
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
    };
    server.send(json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize",
        "params":{
            "protocolVersion":"2025-03-26", "capabilities":{},
            "clientInfo":{"name":"startup-uid-map-e2e","version":"1"}
        }
    }));
    assert!(server.reply(1)["result"].is_object());
    server.send(json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
    Run {
        server,
        home,
        runtime,
        bin,
        _fixture: fixture,
    }
}

fn refused_uid_map_is_reported(autoclean: bool) {
    let mode = if autoclean { "autoclean" } else { "retained" };
    let mut run = start_server(mode, autoclean, |command| {
        // Match the raw invocation in #852 and exercise validated host fallback.
        command
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("DBUS_SESSION_BUS_ADDRESS");
    });
    run.stand_in(&format!(
        "#!/bin/sh\necho '{UID_MAP_REFUSAL}' >&2\nexit 1\n"
    ));
    let (server, home, runtime) = (&mut run.server, &run.home, &run.runtime);
    let response = server.call(
        2,
        "session_start",
        json!({"browser_profiles":"fresh", "startup_timeout_seconds":30}),
    );
    eprintln!("{mode}: {response}");
    let message = response["error"]["message"]
        .as_str()
        .expect("session_start must fail");
    let data = &response["error"]["data"];
    let session = data["session_id"].as_str().expect("failed session handle");
    let workdir = runtime.join(format!("kwin-mcp-{}-1", server.child.id()));
    let log = home
        .join(".cache/kwin-mcp")
        .join(workdir.file_name().expect("workdir basename"))
        .join("sandbox.log");
    // Check the real log independently of the tool result. The autoclean mode
    // must remove the disk twin before replying. Both keep the log elsewhere, for
    // this user only (#1116).
    let kept = home.join(format!(".state/kwin-mcp/failed-starts/{session}.log"));
    let stderr = std::fs::read_to_string(&kept).expect("read the kept sandbox log");
    let mode = std::fs::metadata(&kept)
        .expect("kept log")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    if autoclean {
        assert!(!workdir.exists(), "autoclean retained the workdir");
        assert!(!log.exists(), "autoclean retained sandbox stderr");
    } else {
        assert!(workdir.is_dir(), "default mode removed the workdir");
        let written = std::fs::read_to_string(&log).expect("read retained sandbox log");
        assert_eq!(stderr, written);
    }
    assert!(stderr.contains(UID_MAP_REFUSAL), "{stderr}");
    assert_eq!(data["sandbox_stderr_tail"], stderr.trim_end(), "{response}");
    assert!(
        message.contains(&format!("sandbox log: {}", kept.display())),
        "{message}"
    );
    assert!(message.contains("before dbus-ready marker"), "{message}");
    assert!(message.contains(UID_MAP_REFUSAL), "{message}");
    assert!(
        message.contains("could not create the session's user namespace"),
        "no guidance in: {message}"
    );
    assert_eq!(data["sandbox_stderr_path"], json!(kept), "{response}");
    assert_eq!(data["sandbox_stderr_truncated"], false, "{response}");
    assert!(
        data["sandbox_stderr_tail"]
            .as_str()
            .is_some_and(|tail| tail.contains(UID_MAP_REFUSAL)),
        "{response}"
    );
    let guidance = data["guidance"].as_str().expect("structured guidance");
    for fact in ["uid_map:", "NoNewPrivs:", "systemd-run --user"] {
        assert!(guidance.contains(fact), "missing {fact:?}: {guidance}");
    }
    assert!(data["input_log"].is_string(), "{response}");

    // A later call for the handle says why there is no desktop.
    let later = server.call(5, "window_list", json!({"session_id":session}));
    let message = later["error"]["message"].as_str().expect("a later error");
    assert!(message.contains(UID_MAP_REFUSAL), "{message}");
    assert!(!message.contains("RAM limit"), "{message}");
    assert_eq!(later["error"]["data"]["sandbox_stderr_path"], json!(kept));

    let stopped = server.call(3, "session_stop", json!({"session_id":session}));
    assert!(stopped["error"].is_null(), "{stopped}");
    assert_eq!(stopped["result"]["isError"], false, "{stopped}");
    let listed = server.call(4, "session_list", json!({}));
    assert_eq!(
        listed["result"]["structuredContent"]["sessions"],
        json!([]),
        "{listed}"
    );
    server.close();
    assert_eq!(workdir.exists(), !autoclean);
    assert_eq!(log.exists(), !autoclean);
    assert!(kept.exists(), "the kept log went with the server");
}

#[test]
#[ignore = "requires pasta, uinput and systemd user D-Bus"]
fn a_refused_uid_map_is_reported_without_autoclean() {
    refused_uid_map_is_reported(false);
}

#[test]
#[ignore = "requires pasta, uinput and systemd user D-Bus"]
fn a_refused_uid_map_is_reported_with_autoclean() {
    refused_uid_map_is_reported(true);
}

/// A host socket that a process of its own listens on, as a part of the desktop
/// or not. The server tells the two apart by that process's environment.
struct HostSocket(Child);

impl HostSocket {
    fn listen(path: &Path, desktop: bool) -> Self {
        let listener = UnixListener::bind(path).expect("bind host socket");
        let mut holder = Command::new("sleep");
        holder
            .arg("300")
            .stdin(Stdio::from(OwnedFd::from(listener)))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for name in ["DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"] {
            holder.env_remove(name);
        }
        if desktop {
            holder.env("WAYLAND_DISPLAY", "wayland-of-the-host");
        }
        Self(holder.spawn().expect("hold host socket"))
    }
}

impl Drop for HostSocket {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn installed_bwrap() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH is set");
    std::env::split_paths(&path)
        .map(|directory| directory.join("bwrap"))
        .find(|candidate| candidate.is_file())
        .expect("bwrap is installed")
}

/// Starts a desktop while `folder` disappears: after the server handed it to
/// bwrap at `alias` in the session, and before bwrap looks for it. A process of
/// the desktop holds a socket in it, which the server masks.
fn starts_without(run: &mut Run, folder: &Fixture, alias: &str) {
    let desktop = folder.0.join("desktop.sock");
    let _holder = HostSocket::listen(&desktop, true);
    let seen = run.bin.join("arguments");
    run.stand_in(&format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nrm -r '{}'\nexec '{}' \"$@\"\n",
        seen.display(),
        folder.0.display(),
        installed_bwrap().display()
    ));
    let response = run.server.call(
        2,
        "session_start",
        json!({"width":800, "height":600, "startup_timeout_seconds":30}),
    );
    eprintln!("{alias}: {response}");
    let arguments = std::fs::read_to_string(&seen).expect("the stand-in ran");
    assert!(!folder.0.exists(), "the stand-in did not remove the folder");
    let arguments: Vec<&str> = arguments.lines().collect();
    let source = folder.0.display().to_string();
    assert!(
        arguments
            .windows(2)
            .any(|pair| pair[0] == source && pair[1].starts_with(alias)),
        "the server did not hand the folder to bwrap: {arguments:?}"
    );
    assert!(
        arguments
            .iter()
            .any(|argument| { argument.starts_with(alias) && argument.ends_with("/desktop.sock") }),
        "the desktop's socket in the folder was not masked: {arguments:?}"
    );
    let session = response["result"]["structuredContent"]["session_id"]
        .as_str()
        .expect("the desktop must start without the folder");
    let stopped = run
        .server
        .call(3, "session_stop", json!({"session_id":session}));
    assert_eq!(stopped["result"]["isError"], false, "{stopped}");
    run.server.close();
}

#[test]
#[ignore = "requires KWin, pasta, uinput and systemd user D-Bus"]
fn a_socket_folder_that_vanishes_before_bwrap_runs_is_left_out() {
    let mut run = start_server("sockets", true, |_| {});
    let host_runtime = std::env::var_os("XDG_RUNTIME_DIR").expect("user runtime directory");
    let folder = Fixture(PathBuf::from(host_runtime).join(format!("k1102-{}", std::process::id())));
    std::fs::create_dir(&folder.0).expect("create the other program's folder");
    // A socket that no process of the desktop holds makes the server bind it.
    let _holder = HostSocket::listen(&folder.0.join("plain.sock"), false);
    starts_without(&mut run, &folder, "/run/kwin-mcp-host-sockets/");
}

#[test]
#[ignore = "requires KWin, pasta, uinput and systemd user D-Bus"]
fn a_database_folder_that_vanishes_before_bwrap_runs_is_left_out() {
    let mut run = start_server("database", true, |_| {});
    let folder = Fixture(run.home.join("program"));
    std::fs::create_dir(&folder.0).expect("create the other program's folder");
    // An open database in WAL mode makes the server bind it.
    let database = rusqlite::Connection::open(folder.0.join("state.sqlite")).expect("database");
    database
        .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE state (value TEXT);")
        .expect("write to the database");
    starts_without(&mut run, &folder, "/run/kwin-mcp-host-sqlite/");
}
