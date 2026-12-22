#![allow(clippy::expect_used)]

//! Production-stdio regression for #852. A bwrap that is refused its UID map
//! ends the startup sandbox. Both retained and autocleaned workdirs must
//! report that stderr and the namespace guidance to the caller. NoNewPrivs no
//! longer causes the refusal (see `no_new_privs_e2e.rs`), so a stand-in `bwrap`
//! first on PATH prints what the real one prints where nested user namespaces
//! are forbidden; the server still starts its real pasta and systemd scope.
//!
//! #1102 and #1108 use a stand-in that waits while the test removes what other
//! programs may remove while a desktop starts, folders and a masked socket, and
//! then runs the real program. The desktop must start without them. The step
//! that makes this work is tested alone in `host_folders_e2e.rs`.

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
        if std::fs::remove_dir_all(&self.0).is_err() {
            let _ = std::fs::remove_file(&self.0);
        }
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

/// A server with a private HOME and runtime root, whose sessions find a program
/// of the test's own first on PATH. The server goes before its files do.
struct Run {
    server: Server,
    home: PathBuf,
    runtime: PathBuf,
    bin: PathBuf,
    _fixture: Fixture,
}

impl Run {
    /// Makes `script` the `program` of the next session.
    fn stand_in(&self, program: &str, script: &str) {
        let program = self.bin.join(program);
        std::fs::write(&program, script).expect("write the stand-in");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("make the stand-in executable");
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
    run.stand_in(
        "bwrap",
        &format!("#!/bin/sh\necho '{UID_MAP_REFUSAL}' >&2\nexit 1\n"),
    );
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

fn installed(program: &str) -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH is set");
    std::env::split_paths(&path)
        .map(|directory| directory.join(program))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| panic!("{program} is installed"))
}

/// What the host removes while a desktop starts.
#[derive(Clone, Copy, PartialEq)]
enum Goes {
    /// A folder of sockets, one of them the desktop's.
    SocketFolder,
    /// The folder of a live database.
    DatabaseFolder,
    /// The desktop's socket in a folder that stays.
    MaskedSocket,
}

/// Starts a desktop while the host removes `goes`, at the moment when the start
/// has come to `program`: at pasta after the server's look at the host, at bwrap
/// after the folders were taken hold of for it.
fn starts_while_the_host_removes(goes: Goes, program: &str) {
    let mut run = start_server(program, true, |_| {});
    let host_runtime =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").expect("user runtime directory"));
    let own = |name: &str| host_runtime.join(format!("k1102-{}-{name}", std::process::id()));
    let folder = |name: &str| {
        let folder = own(name);
        std::fs::create_dir(&folder).expect("create the other program's folder");
        Fixture(folder)
    };
    let (first, second) = (folder("first"), folder("second"));
    // A socket that no process of the desktop holds makes the server show its
    // folder, and one that such a process holds gets a mask there. The runtime
    // directory is shown for a socket of its own, so each of the desktop's
    // sockets gets a second mask below that.
    let direct = Fixture(own("direct"));
    let _holders = [
        HostSocket::listen(&direct.0, false),
        HostSocket::listen(&first.0.join("plain.k1102"), false),
        HostSocket::listen(&first.0.join("desktop.k1102"), true),
        HostSocket::listen(&second.0.join("plain.k1102"), false),
        HostSocket::listen(&second.0.join("desktop.k1102"), true),
        HostSocket::listen(&second.0.join("other-desktop.k1102"), true),
    ];
    // An open database in WAL mode makes the server show its folder.
    let database = run.home.join("program");
    std::fs::create_dir(&database).expect("create the other program's folder");
    let connection = rusqlite::Connection::open(database.join("state.sqlite")).expect("database");
    connection
        .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE state (value TEXT);")
        .expect("write to the database");

    // This process removes it and not the stand-in: in the sandbox's own mount
    // namespace, what a mask is mounted on is busy.
    let (reached, removed) = (run.bin.join("reached"), run.bin.join("removed"));
    run.stand_in(
        program,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{reached}.part'\nmv '{reached}.part' '{reached}'\n\
             n=0\nwhile [ ! -e '{removed}' ] && [ $n -lt 200 ]; do sleep 0.05; n=$((n+1)); done\n\
             exec '{real}' \"$@\"\n",
            reached = reached.display(),
            removed = removed.display(),
            real = installed(program).display(),
        ),
    );
    run.server.send(json!({
        "jsonrpc":"2.0", "id":2, "method":"tools/call",
        "params":{"name":"session_start", "arguments":
            {"host":"local", "width":800, "height":600, "startup_timeout_seconds":40}}
    }));
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    while !reached.exists() {
        assert!(Instant::now() < deadline, "the start never ran {program}");
        std::thread::sleep(Duration::from_millis(20));
    }
    match goes {
        Goes::SocketFolder => std::fs::remove_dir_all(&first.0),
        Goes::DatabaseFolder => std::fs::remove_dir_all(&database),
        Goes::MaskedSocket => std::fs::remove_file(second.0.join("other-desktop.k1102")),
    }
    .expect("remove what goes");
    std::fs::write(&removed, "").expect("let the start go on");
    let started = run.server.reply(2);
    eprintln!("at {program}: {started}");
    if program == "pasta" {
        // Its arguments hold the ones that name the host's folders and masks.
        let arguments = std::fs::read_to_string(&reached).expect("the stand-in's arguments");
        let arguments: Vec<&str> = arguments.lines().collect();
        for folder in [&host_runtime, &first.0, &second.0, &database] {
            assert!(
                arguments.contains(&folder.display().to_string().as_str()),
                "the server did not plan {}: {arguments:?}",
                folder.display()
            );
        }
        for mask in ["other-desktop.k1102", "desktop.k1102"] {
            assert!(arguments.contains(&mask), "{mask}: {arguments:?}");
        }
    }
    let content = &started["result"]["structuredContent"];
    let session = content["session_id"]
        .as_str()
        .expect("the desktop must start without what is gone");

    let workdir = PathBuf::from(content["workdir"].as_str().expect("workdir"));
    let launched = run.server.call(
        3,
        "launch_app",
        json!({
            "session_id": session,
            "expect_window": false,
            "command": "cd /run/kwin-mcp-host-sockets && \
                stat -c '%F, %n' */*.k1102 */k1102-*/*.k1102 \
                > \"$XDG_RUNTIME_DIR/looked.part\" 2>&1; \
                mv \"$XDG_RUNTIME_DIR/looked.part\" \"$XDG_RUNTIME_DIR/looked\"",
        }),
    );
    let looked = workdir.join("looked");
    let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
    while !looked.exists() {
        assert!(Instant::now() < deadline, "no look: {launched}");
        std::thread::sleep(Duration::from_millis(20));
    }
    let looked = std::fs::read_to_string(&looked).expect("what the session sees");
    let mut seen: Vec<(&str, &str)> = looked
        .lines()
        .map(|line| {
            let (kind, path) = line.split_once(", ").expect("a line of stat");
            (path.rsplit('/').next().unwrap_or_default(), kind)
        })
        .collect();
    seen.sort_unstable();
    let (socket, mask) = ("socket", "character special file");
    let mut expected = vec![("plain.k1102", socket), ("desktop.k1102", mask)];
    if goes != Goes::SocketFolder {
        expected.extend([("plain.k1102", socket), ("desktop.k1102", mask)]);
    }
    if goes != Goes::MaskedSocket {
        expected.push(("other-desktop.k1102", mask));
    }
    // Each folder is seen by itself and in the runtime directory.
    let mut expected = expected.repeat(2);
    expected.sort_unstable();
    assert_eq!(seen, expected, "{looked}");

    let stopped = run
        .server
        .call(4, "session_stop", json!({"session_id":session}));
    assert_eq!(stopped["result"]["isError"], false, "{stopped}");
    run.server.close();
}

#[test]
#[ignore = "requires KWin, pasta, uinput and systemd user D-Bus"]
fn a_socket_folder_that_vanishes_before_bwrap_runs_is_left_out() {
    starts_while_the_host_removes(Goes::SocketFolder, "pasta");
    starts_while_the_host_removes(Goes::SocketFolder, "bwrap");
}

#[test]
#[ignore = "requires KWin, pasta, uinput and systemd user D-Bus"]
fn a_database_folder_that_vanishes_before_bwrap_runs_is_left_out() {
    starts_while_the_host_removes(Goes::DatabaseFolder, "pasta");
    starts_while_the_host_removes(Goes::DatabaseFolder, "bwrap");
}

#[test]
#[ignore = "requires KWin, pasta, uinput and systemd user D-Bus"]
fn a_masked_socket_that_vanishes_before_bwrap_runs_needs_no_mask() {
    starts_while_the_host_removes(Goes::MaskedSocket, "pasta");
    starts_while_the_host_removes(Goes::MaskedSocket, "bwrap");
}
