#![allow(clippy::expect_used)]

//! A session gets a socket of the host only when `session_start` names it in
//! `host_sockets`. Each case starts real sessions, and a program in them tries to
//! connect to every socket it can find: all that the host has a path for, and all
//! that it finds itself. SO_PEERCRED tells who listens there: a program outside of
//! the session's PID namespace has the PID 0 in it.
//!
//! The made-up programs of the host are processes without a display, so that the
//! server does not take them for a part of the desktop.
//!
//! Run with `KWIN_MCP_E2E=1 cargo test --test host_sockets_e2e -- --ignored`. With a
//! server from before `host_sockets` in `KWIN_MCP_E2E_SERVER` the default case fails
//! and lists what answered.

use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

const AVAHI: &str = "/run/avahi-daemon/socket";
const LIMIT: Duration = Duration::from_secs(60);
/// The folder that a named socket or folder is bound in.
const NAMED: &str = "/run/kwin-mcp-host-sockets";

/// A program of the host that listens at a path.
struct Program {
    path: PathBuf,
    process: Child,
}

impl Program {
    fn listen(path: PathBuf, desktop: bool) -> Self {
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("make a folder");
        let listener = UnixListener::bind(&path).expect("listen at a path");
        let mut command = Command::new("sleep");
        command
            .arg("600")
            .stdin(Stdio::from(OwnedFd::from(listener)))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for name in ["DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"] {
            command.env_remove(name);
        }
        if desktop {
            command.env("WAYLAND_DISPLAY", "wayland-of-the-host");
        }
        Self {
            path,
            process: command.spawn().expect("hold the socket"),
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Folders that go when the case ends.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn runtime() -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").expect("the user's runtime directory");
    std::fs::canonicalize(runtime).expect("resolve the runtime directory")
}

/// The server under test and one session of it.
struct Desk {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    session: String,
    workdir: PathBuf,
    looks: u32,
}

impl Desk {
    fn start(home: &Path) -> Self {
        for folder in [".cache", ".config", ".local/share", ".local/state"] {
            std::fs::create_dir_all(home.join(folder)).expect("make HOME");
        }
        let program = std::env::var_os("KWIN_MCP_E2E_SERVER")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_kwin-mcp").into());
        let mut child = Command::new(program)
            .args(["--autoclean", "--no-viewer"])
            .env("HOME", home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kwin-mcp");
        let mut desk = Self {
            stdin: child.stdin.take().expect("server stdin"),
            stdout: BufReader::new(child.stdout.take().expect("server stdout")),
            child,
            next_id: 0,
            session: String::new(),
            workdir: PathBuf::new(),
            looks: 0,
        };
        desk.request(
            "initialize",
            json!({"protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"host-sockets-e2e", "version":"1"}}),
        );
        writeln!(
            desk.stdin,
            "{}",
            json!({"jsonrpc":"2.0", "method":"notifications/initialized"})
        )
        .expect("send a notification");
        desk
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        writeln!(self.stdin, "{message}").expect("send a request");
        self.stdin.flush().expect("flush a request");
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).expect("read a reply");
            assert!(read > 0, "the server closed stdout before reply {id}");
            if let Ok(reply) = serde_json::from_str::<Value>(&line)
                && reply["id"] == id
            {
                return reply;
            }
        }
    }

    fn try_session(&mut self, mut arguments: Value) -> Value {
        arguments["width"] = json!(800);
        arguments["height"] = json!(600);
        arguments["host"] = json!("local");
        self.request(
            "tools/call",
            json!({"name":"session_start", "arguments":arguments}),
        )
    }

    /// Starts a session and returns its structured result.
    fn session(&mut self, arguments: Value) -> Value {
        let started = self.try_session(arguments);
        let result = started["result"]["structuredContent"].clone();
        self.session = result["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("no session: {started}"))
            .to_owned();
        self.workdir = PathBuf::from(result["workdir"].as_str().expect("workdir"));
        std::fs::copy(
            std::env::current_exe().expect("this program"),
            self.workdir.join("probe"),
        )
        .expect("put the probe into the session");
        result
    }

    /// Runs `probe` of this file in the session, with `input` as a file, and returns
    /// the lines that it writes.
    fn probe(&mut self, probe: &str, input: &str) -> Vec<String> {
        self.looks += 1;
        let file = |kind: &str| self.workdir.join(format!("look-{}.{kind}", self.looks));
        let (asked, answer, log) = (file("in"), file("out"), file("log"));
        std::fs::write(&asked, input).expect("write what to look for");
        let command = format!(
            "KWIN_SOCKET_PROBE_IN='{}' KWIN_SOCKET_PROBE_OUT='{}' '{}' --ignored --exact {probe} > '{}' 2>&1",
            asked.display(),
            answer.display(),
            self.workdir.join("probe").display(),
            log.display()
        );
        let launched = self.request(
            "tools/call",
            json!({"name":"launch_app", "arguments":
                {"session_id":self.session, "command":command, "expect_window":false}}),
        );
        assert!(launched["error"].is_null(), "{launched}");
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Ok(text) = std::fs::read_to_string(&answer) {
                return text.lines().map(str::to_owned).collect();
            }
            assert!(
                Instant::now() < deadline,
                "{probe} never answered: {}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Where a program of the host answers a program in the session: every path that
    /// it can find, with links resolved. The proxies of the session's own buses are
    /// such programs, and they are left out.
    fn answers(&mut self) -> BTreeSet<String> {
        let host = std::fs::read_to_string("/proc/net/unix").expect("the host's sockets");
        let mut paths: Vec<String> = host
            .lines()
            .skip(1)
            .filter_map(|line| line.split_whitespace().nth(7))
            .filter(|path| path.starts_with('/'))
            .map(str::to_owned)
            .collect();
        // The session has the host's runtime directory as its own one.
        let runtime = runtime();
        let own: Vec<String> = paths
            .iter()
            .filter_map(|path| Path::new(path).strip_prefix(&runtime).ok())
            .map(|relative| self.workdir.join(relative).display().to_string())
            .collect();
        paths.extend(own);
        paths.sort();
        paths.dedup();
        let workdir = self.workdir.display().to_string();
        self.probe(
            "a_program_in_the_session_tries_every_socket",
            &paths.join("\n"),
        )
        .into_iter()
        .filter(|path| !path.starts_with(&workdir) && path != "/run/dbus/system_bus_socket")
        .collect()
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        if !self.session.is_empty() {
            let _ = self.request(
                "tools/call",
                json!({"name":"session_stop", "arguments":{"session_id":self.session}}),
            );
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "runs inside a session"]
fn a_program_in_the_session_tries_every_socket() {
    fn sockets(folder: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => sockets(&path, found),
                Ok(kind) if kind.is_file() => {}
                _ => found.push(path),
            }
        }
    }
    let (Some(asked), Some(answer)) = (
        std::env::var_os("KWIN_SOCKET_PROBE_IN"),
        std::env::var_os("KWIN_SOCKET_PROBE_OUT"),
    ) else {
        return;
    };
    let asked = std::fs::read_to_string(asked).expect("what to look for");
    let mut paths: Vec<PathBuf> = asked.lines().map(PathBuf::from).collect();
    for folder in ["/run", "/tmp", "/var", "/etc", "/opt", "/srv", "/mnt"] {
        sockets(Path::new(folder), &mut paths);
    }
    for name in ["HOME", "XDG_RUNTIME_DIR"] {
        let folder = std::env::var_os(name).expect("a session's directory");
        sockets(Path::new(&folder), &mut paths);
    }
    let mut answered = BTreeSet::new();
    for path in paths {
        let Ok(real) = std::fs::canonicalize(&path) else {
            continue;
        };
        let of_the_host = match UnixStream::connect(&path) {
            Ok(stream) => {
                nix::sys::socket::getsockopt(&stream, nix::sys::socket::sockopt::PeerCredentials)
                    .expect("who listens")
                    .pid()
                    == 0
            }
            // A program is there and takes datagrams or packets. Nothing tells whose
            // it is, so it counts.
            Err(error) => error.raw_os_error() == Some(nix::libc::EPROTOTYPE),
        };
        if of_the_host {
            answered.insert(real.display().to_string());
        }
    }
    let lines: Vec<String> = answered.into_iter().collect();
    let answer = PathBuf::from(answer);
    let part = answer.with_extension("part");
    std::fs::write(&part, lines.join("\n")).expect("write the answer");
    std::fs::rename(&part, &answer).expect("hand the answer over");
}

#[test]
#[ignore = "runs inside a session"]
fn a_program_in_the_session_listens_under_the_same_name() {
    let (Some(asked), Some(answer)) = (
        std::env::var_os("KWIN_SOCKET_PROBE_IN"),
        std::env::var_os("KWIN_SOCKET_PROBE_OUT"),
    ) else {
        return;
    };
    let mut said = Vec::new();
    for path in std::fs::read_to_string(asked)
        .expect("where to listen")
        .lines()
    {
        let before = match std::fs::symlink_metadata(path) {
            Ok(file) if file.file_type().is_socket() => "a socket is there",
            Ok(_) => "something is there",
            Err(_) => "nothing is there",
        };
        let own = UnixListener::bind(path).and_then(|_listener| UnixStream::connect(path));
        said.push(format!(
            "{before}, {}",
            own.map_or_else(|error| error.to_string(), |_| "listens itself".to_owned())
        ));
    }
    let answer = PathBuf::from(answer);
    let part = answer.with_extension("part");
    std::fs::write(&part, said.join("\n")).expect("write the answer");
    std::fs::rename(&part, &answer).expect("hand the answer over");
}

/// The host's programs of one case, at every kind of place that a session shows.
struct Host {
    home: PathBuf,
    /// A folder of its own in the runtime directory.
    tool: PathBuf,
    /// A socket directly in the runtime directory.
    direct: PathBuf,
    programs: Vec<Program>,
    _database: rusqlite::Connection,
    _folders: [Folder; 2],
}

impl Host {
    fn new(case: &str) -> Self {
        let root = std::env::var_os("KWIN_MCP_TEST_TMPDIR")
            .or_else(|| std::env::var_os("TMPDIR"))
            .map_or_else(|| PathBuf::from("/var/tmp"), PathBuf::from);
        let root = std::fs::canonicalize(root).expect("resolve the test folder");
        let name = format!("kso-{}-{case}", std::process::id());
        let (folder, tool) = (root.join(&name), runtime().join(&name));
        let home = folder.join("home");
        let direct = runtime().join(format!("{name}.sock"));
        let programs = [
            (home.join("top.sock"), false),
            (home.join("tool/a.sock"), false),
            (home.join("tool/b.sock"), false),
            (home.join("desktop.sock"), true),
            (home.join("shared/s.sock"), false),
            (home.join("program/d.sock"), false),
            (tool.join("one.sock"), false),
            (tool.join("deeper/two.sock"), false),
            (direct.clone(), false),
            // Neither below HOME nor in a directory that a session has for itself.
            (folder.join("outside/o.sock"), false),
        ]
        .map(|(path, desktop)| Program::listen(path, desktop));
        // An open database in WAL mode gives the session a bind of its folder.
        let database = rusqlite::Connection::open(home.join("program/live.sqlite"))
            .expect("a database of the host");
        database
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE entry (id);")
            .expect("write to the database");
        Self {
            home,
            tool: tool.clone(),
            direct,
            programs: programs.into(),
            _database: database,
            _folders: [Folder(folder), Folder(tool)],
        }
    }
}

/// What answers every session: Avahi, where the host has it, for `.local` names.
fn always() -> BTreeSet<String> {
    let avahi = Path::new(AVAHI).exists().then(|| AVAHI.to_owned());
    avahi.into_iter().collect()
}

#[test]
#[ignore = "requires KWin, pasta, uinput and systemd user D-Bus"]
fn no_program_of_the_host_answers_a_session_that_names_no_socket() {
    let host = Host::new("none");
    let mut desk = Desk::start(&host.home);
    let started = desk.session(json!({"host_write_paths":[host.home.join("shared")]}));
    assert!(started["host_sockets"].is_null(), "{started}");
    let answered = desk.answers();
    assert_eq!(answered, always(), "{answered:?}");

    // A program that looks for its own instance finds nothing and starts one (#869).
    let names = ["top.sock", "tool/a.sock", "desktop.sock"]
        .map(|name| host.home.join(name).display().to_string());
    assert_eq!(
        desk.probe(
            "a_program_in_the_session_listens_under_the_same_name",
            &names.join("\n")
        ),
        ["nothing is there, listens itself"; 3]
    );
    assert!(
        UnixStream::connect(host.home.join("top.sock")).is_ok(),
        "the host's own socket is gone"
    );

    // What a program of the host makes later has no name in the session either, in
    // HOME and in the runtime directory.
    let _later = [
        Program::listen(host.home.join("later.sock"), false),
        Program::listen(host.home.join("tool/later.sock"), false),
        Program::listen(host.tool.join("later.sock"), false),
    ];
    let answered = desk.answers();
    assert_eq!(answered, always(), "{answered:?}");
}

#[test]
#[ignore = "requires KWin, pasta, uinput and systemd user D-Bus"]
fn only_the_named_sockets_answer_a_session() {
    let mut host = Host::new("named");
    let mut desk = Desk::start(&host.home);
    let (top, shared) = (host.home.join("top.sock"), host.home.join("shared/s.sock"));
    let named = json!([top, host.tool, shared]);
    let started = desk.session(json!({
        "host_sockets": named,
        "host_write_paths": [host.home.join("shared")],
    }));
    assert_eq!(started["host_sockets"], named, "{started}");
    // The paths of the host lead to the binds: the first is a socket alone, the
    // second the folder. The third is where it is, in the shared folder.
    let mut expected = always();
    expected.extend([
        format!("{NAMED}/0"),
        format!("{NAMED}/1/one.sock"),
        format!("{NAMED}/1/deeper/two.sock"),
        shared.display().to_string(),
    ]);
    let answered = desk.answers();
    assert_eq!(answered, expected, "{answered:?}");
    let own = desk
        .workdir
        .join(host.tool.file_name().expect("a name"))
        .join("one.sock");
    for (path, leads_to) in [(&top, "0"), (&own, "1/one.sock")] {
        // HOME is an overlay, so its link is on the session's disk.
        let link = if path == &own {
            std::fs::read_link(path).expect("a link in the runtime directory")
        } else {
            let twin = host
                .home
                .join(".cache/kwin-mcp")
                .join(desk.workdir.file_name().expect("a name"))
                .join("overlay-upper/top.sock");
            std::fs::read_link(twin).expect("a link in the overlay")
        };
        assert_eq!(link, Path::new(NAMED).join(leads_to));
    }

    // In a named folder the session follows a program that starts again. A socket
    // that is named alone brings nothing that comes beside it.
    let one = host.tool.join("one.sock");
    host.programs.retain(|program| program.path != one);
    expected.remove(&format!("{NAMED}/1/one.sock"));
    let answered = desk.answers();
    assert_eq!(answered, expected, "{answered:?}");
    let _again = Program::listen(one, false);
    let _beside = Program::listen(host.home.join("beside.sock"), false);
    expected.insert(format!("{NAMED}/1/one.sock"));
    let answered = desk.answers();
    assert_eq!(answered, expected, "{answered:?}");
}

#[test]
#[ignore = "requires pasta, uinput and systemd user D-Bus"]
fn a_socket_that_no_session_gets_is_refused_with_the_reason() {
    let host = Host::new("refused");
    let mut desk = Desk::start(&host.home);
    std::fs::write(host.home.join("file"), "").expect("a plain file");
    let outside = host.home.with_file_name("outside").join("o.sock");
    for (path, reason) in [
        (runtime().join("bus"), "is for no session"),
        (runtime(), "is all of HOME or of the runtime directory"),
        (
            host.home.join("desktop.sock"),
            "held by a program of the host's desktop",
        ),
        (host.home.join("file"), "neither a socket nor a folder"),
        (host.home.join("absent"), "is not there"),
        (outside, "neither below HOME nor in"),
    ] {
        let refused = desk.try_session(json!({"host_sockets":[path]})).to_string();
        assert!(
            refused.contains(&format!("host_sockets: {}", path.display()))
                && refused.contains(reason),
            "{reason}: {refused}"
        );
    }
    // The socket itself is there and can be named.
    assert!(host.direct.exists());
}
