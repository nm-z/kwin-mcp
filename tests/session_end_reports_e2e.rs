#![allow(clippy::expect_used)]

//! What a caller is told when a session ends without being stopped: its
//! sandbox is terminated from outside (#868), its server is signalled while a
//! call runs (#867), its server is killed (#893), or its owner re-executes
//! itself while another server forwards calls to it (#867). And what becomes of a
//! desktop whose compositor does not answer when its owner re-executes itself (#1150).
//!
//! Every case starts a real isolated desktop:
//! `systemd-run --user --quiet --wait --pipe --collect --same-dir -p RuntimeMaxSec=600
//! --setenv=KWIN_MCP_E2E=1 --setenv=KWIN_MCP_E2E_SERVER=<binary> <test exe>
//! --ignored --test-threads=1`.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

const REQUIREMENTS: &str = "requires KDE, KWin, bubblewrap, pasta, and input devices";

fn server_binary() -> PathBuf {
    std::env::var_os("KWIN_MCP_E2E_SERVER")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_kwin-mcp")))
}

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        assert_eq!(
            std::env::var("KWIN_MCP_E2E").as_deref(),
            Ok("1"),
            "set KWIN_MCP_E2E=1 to run ({REQUIREMENTS})"
        );
        let root =
            PathBuf::from("/var/tmp").join(format!("kwin-mcp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home/.cache")).expect("create private HOME");
        Self(root)
    }
    fn home(&self) -> PathBuf {
        self.0.join("home")
    }
    /// The newest lifecycle record of `session`.
    fn lifecycle_record(&self, session: &str) -> Value {
        let log = self
            .home()
            .join(".local/state/kwin-mcp/session-lifecycle-v2.jsonl");
        let text = std::fs::read_to_string(&log).expect("read the lifecycle log");
        let mut records: Vec<Value> = text
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|record| record["session_id"] == session)
            .collect();
        records
            .pop()
            .unwrap_or_else(|| panic!("no lifecycle record for {session} in {text}"))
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
    stderr: PathBuf,
    next_id: u64,
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(45);
        while Instant::now() < deadline {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start(fixture: &Fixture, name: &str, binary: &Path) -> Self {
        Self::start_with(fixture, name, binary, &[], &[])
    }

    fn start_with(
        fixture: &Fixture,
        name: &str,
        binary: &Path,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Self {
        let home = fixture.home();
        let stderr = fixture.0.join(format!("{name}.stderr"));
        let mut child = Command::new(binary)
            .args(["--autoclean", "--no-viewer"])
            .args(args)
            .envs(env.iter().copied())
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&stderr).expect("create the stderr file"))
            .spawn()
            .expect("spawn kwin-mcp");
        let stdin = child.stdin.take().expect("server stdin");
        let stdout = BufReader::new(child.stdout.take().expect("server stdout"));
        let mut server = Self {
            child,
            stdin: Some(stdin),
            stdout,
            stderr,
            next_id: 0,
        };
        let id = server.send(
            "initialize",
            json!({
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"session-end-reports-e2e","version":"1"}
            }),
        );
        let reply = server.reply(id).expect("initialize reply");
        assert!(reply["result"].is_object(), "{reply}");
        let stdin = server.stdin.as_mut().expect("open stdin");
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0", "method":"notifications/initialized"})
        )
        .expect("send initialized");
        server
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        let stdin = self.stdin.as_mut().expect("open stdin");
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
        )
        .expect("send request");
        stdin.flush().expect("flush request");
        id
    }

    fn send_tool(&mut self, name: &str, arguments: Value) -> u64 {
        self.send("tools/call", json!({"name":name, "arguments":arguments}))
    }

    /// The reply to request `id`, or None when the server closed its stdout.
    fn reply(&mut self, id: u64) -> Option<Value> {
        loop {
            let mut line = String::new();
            if self.stdout.read_line(&mut line).expect("read reply") == 0 {
                return None;
            }
            if let Ok(message) = serde_json::from_str::<Value>(&line)
                && message["id"] == id
            {
                return Some(message);
            }
        }
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let id = self.send_tool(name, arguments);
        self.reply(id)
            .unwrap_or_else(|| panic!("the server closed stdout before answering {name}"))
    }

    /// Starts a session and returns its ID and the PID of its sandbox.
    fn start_session(&mut self) -> (String, i32) {
        let started = self.tool("session_start", json!({"width":1280, "height":720}));
        let session = started["result"]["structuredContent"]["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("no session: {started}"))
            .to_owned();
        let entry = listed_session(self, &session);
        let sandbox = entry["sandbox_pid"]
            .as_i64()
            .and_then(|pid| i32::try_from(pid).ok())
            .unwrap_or_else(|| panic!("no sandbox pid: {entry}"));
        (session, sandbox)
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }
}

fn signal(pid: i32, signal: i32) {
    assert_eq!(
        unsafe { nix::libc::kill(pid, signal) },
        0,
        "signal {signal} to {pid}: {}",
        std::io::Error::last_os_error()
    );
}

fn process_gone(pid: i32) -> bool {
    // A zombie is gone for this purpose: nothing of the session runs in it.
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
    }
}

fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The server installs its signal handlers after the MCP handshake.
fn wait_for_sigterm_handler(pid: u32) {
    wait_until(
        "the server handles SIGTERM",
        Duration::from_secs(20),
        || {
            std::fs::read_to_string(format!("/proc/{pid}/status"))
                .ok()
                .and_then(|status| {
                    status
                        .lines()
                        .filter_map(|line| line.strip_prefix("SigCgt:"))
                        .filter_map(|mask| u64::from_str_radix(mask.trim(), 16).ok())
                        .next()
                })
                .is_some_and(|caught| caught & (1u64 << (nix::libc::SIGTERM - 1)) != 0)
        },
    );
}

/// A tool whose answer needs a live session; any would do.
const SESSION_TOOL: &str = concat!("fi", "nd_ui_elements");

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn a_sandbox_ended_from_outside_keeps_its_last_diagnostics() {
    let fixture = Fixture::new("end-sandbox");
    let binary = server_binary();
    let mut owner = Server::start(&fixture, "owner", &binary);
    let (session, sandbox) = owner.start_session();
    // The session's stderr is its sandbox log; these are its last lines.
    let said = owner.tool(
        "launch_app",
        json!({"session_id":session, "command":"sh -c 'echo last-words-of-the-session >&2'"}),
    );
    assert!(said["error"].is_null(), "{said}");
    std::thread::sleep(Duration::from_millis(500));

    // What #868 saw: something outside the server ends the session's top
    // process. pasta answers SIGTERM by exiting with status 0.
    signal(sandbox, nix::libc::SIGTERM);
    wait_until("the sandbox is gone", Duration::from_secs(15), || {
        process_gone(sandbox)
    });
    std::thread::sleep(Duration::from_secs(2));

    for call in ["window_list", "screenshot"] {
        let failed = owner.tool(call, json!({"session_id":session}));
        let error = &failed["error"];
        let data = &error["data"];
        assert_eq!(data["reason"], "sandbox_exited", "{failed}");
        assert!(data["exit_summary"].is_string(), "{failed}");
        assert!(
            data["sandbox_log_tail"]
                .as_str()
                .is_some_and(|tail| tail.contains("last-words-of-the-session")),
            "the sandbox log tail was lost: {failed}"
        );
        assert_eq!(data["kwin_exit_status"], Value::Null, "{failed}");
        assert_eq!(data["ended_first"], "sandbox_top_process", "{failed}");
        let message = error["message"].as_str().expect("error message");
        assert!(
            message.contains("while kwin_wayland was still running"),
            "{message}"
        );
        if data["sandbox_top_process"] == "pasta" {
            assert_eq!(data["exit_code"], 0, "{failed}");
            assert!(
                message.contains("SIGTERM or SIGQUIT")
                    && message.contains("from outside this server"),
                "{message}"
            );
        }
    }
    let listed = owner.tool("session_list", json!({}));
    let record = &listed["result"]["structuredContent"]["sessions"][0];
    assert_eq!(record["status"], "dead", "{listed}");
    assert!(record["diagnostic"]["exit_summary"].is_string(), "{listed}");

    let cleared = owner.tool("session_stop", json!({"session_id":session}));
    assert_eq!(
        cleared["result"]["structuredContent"]["status"], "cleaned",
        "{cleared}"
    );
    let recorded = fixture.lifecycle_record(&session);
    assert_eq!(recorded["state"], "session_dead", "{recorded}");
    let detail = recorded["detail"].as_str().expect("lifecycle detail");
    assert!(
        detail.contains("while kwin_wayland was still running")
            && detail.contains("Sandbox log ended:"),
        "{detail}"
    );
    drop(owner);

    // A later server answers for the session from that record.
    let mut later = Server::start(&fixture, "later", &binary);
    let unknown = later.tool(SESSION_TOOL, json!({"session_id":session}));
    let message = unknown["error"]["message"].as_str().expect("error message");
    assert!(
        message.contains("What ended it:")
            && message.contains("while kwin_wayland was still running")
            && message.contains("Sandbox log ended:"),
        "{message}"
    );
    assert_eq!(
        unknown["error"]["data"]["session_status"], "dead",
        "{unknown}"
    );
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn a_call_running_when_the_server_is_signalled_is_answered_with_the_cause() {
    let fixture = Fixture::new("end-signal");
    let binary = server_binary();
    let mut owner = Server::start(&fixture, "owner", &binary);
    let owner_pid = owner.pid();
    let (session, sandbox) = owner.start_session();
    wait_for_sigterm_handler(owner_pid);

    let never = fixture.0.join("never-exported");
    let waiting = owner.send_tool(
        "export_file",
        json!({"session_id":session, "session_path":"/tmp/never-written",
            "host_path":never, "timeout_seconds":120}),
    );
    std::thread::sleep(Duration::from_secs(1));
    let signalled = Instant::now();
    signal(
        i32::try_from(owner_pid).expect("pid fits"),
        nix::libc::SIGTERM,
    );

    // #867: the call is answered, with the reason, before the transport closes.
    let answer = owner
        .reply(waiting)
        .expect("the transport closed without an answer to the running call");
    let answered_after = signalled.elapsed();
    let data = &answer["error"]["data"];
    assert_eq!(data["reason"], "server_shutting_down", "{answer}");
    assert_eq!(data["session_id"], session.as_str(), "{answer}");
    assert_eq!(data["retry_safe"], false, "{answer}");
    let sender = format!("SIGTERM from PID {} (", std::process::id());
    assert!(
        data["shutdown_cause"]
            .as_str()
            .is_some_and(|cause| cause.starts_with(&sender)),
        "the cause does not name this test as the sender: {answer}"
    );
    assert!(
        answered_after < Duration::from_secs(3),
        "the answer took {answered_after:?}"
    );

    // The server then stops its session and exits.
    wait_until(
        "the signalled server exits",
        Duration::from_secs(60),
        || !matches!(owner.child.try_wait(), Ok(None)),
    );
    assert!(process_gone(sandbox), "the session outlived its server");
    assert!(
        owner.stderr().contains(&format!("shutdown: {sender}")),
        "{}",
        owner.stderr()
    );
    let recorded = fixture.lifecycle_record(&session);
    assert_eq!(recorded["state"], "shutdown_cleanup_finished", "{recorded}");
    assert!(
        recorded["detail"]
            .as_str()
            .is_some_and(|detail| detail.starts_with(&sender)),
        "{recorded}"
    );

    // #893: a later server names the exited owner, what ended it, and the way on.
    let mut later = Server::start(&fixture, "later", &binary);
    let unknown = later.tool(SESSION_TOOL, json!({"session_id":session}));
    let error = &unknown["error"];
    let message = error["message"].as_str().expect("error message");
    assert_eq!(
        error["data"]["reason"], "different_server_process",
        "{unknown}"
    );
    assert_eq!(error["data"]["session_server_running"], false, "{unknown}");
    assert_eq!(error["data"]["session_status"], "stopped", "{unknown}");
    assert!(
        message.contains(&format!("process {owner_pid}, which is no longer running"))
            && message.contains(&format!("What ended it: {sender}"))
            && message.contains("Call session_start without session_id"),
        "{message}"
    );
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn a_session_ends_with_its_killed_owner_and_a_later_call_names_the_owner() {
    let fixture = Fixture::new("end-killed");
    let binary = server_binary();
    let mut owner = Server::start(&fixture, "owner", &binary);
    let owner_pid = owner.pid();
    let (session, sandbox) = owner.start_session();

    // A killed server records nothing; its session must not outlive it.
    owner.child.kill().expect("kill the owner");
    owner.child.wait().expect("reap the owner");
    wait_until(
        "the session ends with its owner",
        Duration::from_secs(20),
        || process_gone(sandbox),
    );

    let mut later = Server::start(&fixture, "later", &binary);
    let unknown = later.tool(SESSION_TOOL, json!({"session_id":session}));
    let error = &unknown["error"];
    let data = &error["data"];
    assert_eq!(data["reason"], "different_server_process", "{unknown}");
    assert_eq!(data["session_server_pid"], owner_pid, "{unknown}");
    assert_eq!(data["session_server_running"], false, "{unknown}");
    assert_eq!(data["session_available_here"], false, "{unknown}");
    assert_eq!(
        data["previous_server_cleanup"], "not_confirmed_from_current_process",
        "{unknown}"
    );
    // #1012, #1013: the kill is named as such, not as an ordinary restart.
    assert_eq!(data["previous_server_end"], "no_record", "{unknown}");
    let message = error["message"].as_str().expect("error message");
    assert!(
        message.contains(&format!("process {owner_pid}, which is no longer running"))
            && message.contains("its sessions ended with it")
            && message.contains(&format!(
                "Process {owner_pid} left no record of how the session ended"
            ))
            && message.contains("killed with SIGKILL")
            && !message.contains("what a server restart looks like")
            && message
                .contains("Call session_start without session_id and relaunch your applications"),
        "{message}"
    );
    // The recovery works: the later server starts a desktop of its own.
    let (fresh, _) = later.start_session();
    assert_ne!(fresh, session);
    let stopped = later.tool("session_stop", json!({"session_id":fresh}));
    assert_eq!(
        stopped["result"]["structuredContent"]["status"], "stopped",
        "{stopped}"
    );
}

/// A copy of the server's binary to run the server from, so that a test can replace it,
/// which is how an installed update reaches a running server.
fn installed_copy(fixture: &Fixture, binary: &Path) -> PathBuf {
    let copy = fixture.0.join("bin/kwin-mcp");
    std::fs::create_dir_all(copy.parent().expect("bin directory")).expect("create bin");
    std::fs::copy(binary, &copy).expect("copy the server binary");
    copy
}

fn install(program: &Path, copy: &Path) {
    let update = copy.with_extension("new");
    std::fs::copy(program, &update).expect("write the updated binary");
    std::fs::rename(&update, copy).expect("install the updated binary");
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn forwarded_calls_survive_the_owner_re_executing() {
    let fixture = Fixture::new("end-reexec");
    let binary = server_binary();
    let copy = installed_copy(&fixture, &binary);
    let mut owner = Server::start(&fixture, "owner", &copy);
    let (session, _) = owner.start_session();
    let mut other = Server::start(&fixture, "other", &binary);

    // A forwarded call that is still running when the owner decides to
    // re-execute: the owner finishes it first.
    let never = fixture.0.join("never-exported");
    let waiting = other.send_tool(
        "export_file",
        json!({"session_id":session, "session_path":"/tmp/never-written",
            "host_path":never, "timeout_seconds":12}),
    );
    std::thread::sleep(Duration::from_secs(1));
    install(&binary, &copy);

    let finished = other.reply(waiting).expect("answer to the forwarded call");
    assert_ne!(
        finished["error"]["data"]["reason"], "session_owner_connection_failed",
        "the owner cut the forwarded call off: {finished}"
    );
    // The next call arrives while the owner's new image is starting.
    let windows = other.tool("window_list", json!({"session_id":session}));
    assert!(windows["error"].is_null(), "not retried: {windows}");
    wait_until("the owner re-executed", Duration::from_secs(30), || {
        owner.stderr().contains("reload: reattached 1 sessions")
    });
    let windows = other.tool("window_list", json!({"session_id":session}));
    assert!(windows["error"].is_null(), "{windows}");
    let listed = owner.tool("session_list", json!({}));
    assert_eq!(
        listed["result"]["structuredContent"]["sessions"][0]["status"], "running",
        "{listed}"
    );
    let stopped = owner.tool("session_stop", json!({"session_id":session}));
    assert_eq!(
        stopped["result"]["structuredContent"]["status"], "stopped",
        "{stopped}"
    );
}

/// #1127: a clipboard connection that ended with its desktop is nothing to carry
/// over, and an update still reaches the server.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn a_server_re_executes_after_the_desktop_of_its_clipboard_ended() {
    let fixture = Fixture::new("end-desktop");
    let binary = server_binary();
    let copy = fixture.0.join("bin/kwin-mcp");
    std::fs::create_dir_all(copy.parent().expect("bin directory")).expect("create bin");
    std::fs::copy(&binary, &copy).expect("copy the server binary");
    let mut desk = Server::start(&fixture, "desk", &binary);
    let started = desk.tool("session_start", json!({"width":1280, "height":720}));
    let desktop = &started["result"]["structuredContent"];
    let display = format!(
        "{}/wayland-0",
        desktop["workdir"].as_str().expect("the desktop's workdir")
    );
    let mut server = Server::start_with(
        &fixture,
        "server",
        &copy,
        &[],
        &[("WAYLAND_DISPLAY", display.as_str())],
    );
    let (session, _) = server.start_session();
    let filled = server.tool(
        "clipboard_write",
        json!({"session_id":session, "target":"host", "text":"before"}),
    );
    assert!(filled["error"].is_null(), "{filled}");
    let stopped = desk.tool(
        "session_stop",
        json!({"session_id":desktop["session_id"].clone()}),
    );
    assert!(stopped["error"].is_null(), "{stopped}");

    let update = fixture.0.join("bin/kwin-mcp.new");
    std::fs::copy(&binary, &update).expect("write the updated binary");
    std::fs::rename(&update, &copy).expect("install the updated binary");
    wait_until("the server re-executed", Duration::from_secs(30), || {
        let log = server.stderr();
        assert!(!log.contains("reload: re-execution failed"), "{log}");
        log.contains("reload: reattached 1 sessions")
    });
    let windows = server.tool("window_list", json!({"session_id":session}));
    assert!(windows["error"].is_null(), "{windows}");
}

/// The owner refuses forwarded calls while it waits for one under way, here for longer
/// than a server that hangs is given.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn a_call_forwarded_during_a_long_re_execution_arrives() {
    let fixture = Fixture::new("end-long-reexec");
    let binary = server_binary();
    let copy = installed_copy(&fixture, &binary);
    let mut owner = Server::start(&fixture, "owner", &copy);
    let (busy, _) = owner.start_session();
    let (session, _) = owner.start_session();
    let mut other = Server::start(&fixture, "other", &binary);
    let mut late = Server::start(&fixture, "late", &binary);

    let waiting = other.send_tool(
        "export_file",
        json!({"session_id":busy, "session_path":"/tmp/never-written",
            "host_path":fixture.0.join("never-exported"), "timeout_seconds":20}),
    );
    std::thread::sleep(Duration::from_secs(1));
    install(&binary, &copy);

    let mut longest = Duration::ZERO;
    wait_until("the owner re-executed", Duration::from_secs(60), || {
        let began = Instant::now();
        assert_serves(&mut late, &session);
        longest = longest.max(began.elapsed());
        owner.stderr().contains("reload: reattached 2 sessions")
    });
    assert!(
        longest > Duration::from_secs(8),
        "no call was refused for long: the longest took {longest:?}"
    );
    let finished = other.reply(waiting).expect("answer to the call under way");
    assert_ne!(
        finished["error"]["data"]["reason"], "session_owner_connection_failed",
        "{finished}"
    );
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn an_owner_that_hangs_is_reported_soon() {
    let fixture = Fixture::new("end-hangs");
    let binary = server_binary();
    let mut owner = Server::start(&fixture, "owner", &binary);
    let (session, _) = owner.start_session();
    let mut other = Server::start(&fixture, "other", &binary);
    assert_serves(&mut other, &session);

    let pid = i32::try_from(owner.pid()).expect("owner pid");
    signal(pid, nix::libc::SIGSTOP);
    let began = Instant::now();
    let refused = other.tool("window_list", json!({"session_id":session}));
    let took = began.elapsed();
    signal(pid, nix::libc::SIGCONT);
    assert_eq!(
        refused["error"]["data"]["reason"], "different_server_process",
        "{refused}"
    );
    assert!(took < Duration::from_secs(10), "it took {took:?}");
    assert_serves(&mut other, &session);
}

// ── A compositor that does not answer a re-executed server (#1150) ──────

fn wait_for_reattachment(server: &Server, times: usize, sessions: usize) {
    let line = format!("reload: reattached {sessions} sessions");
    wait_until(
        &format!("the server says {times} times: {line}"),
        Duration::from_secs(40),
        || server.stderr().matches(&line).count() == times,
    );
}

fn freeze(scope: &Path) {
    std::fs::write(scope.join("cgroup.freeze"), "1").expect("freeze the desktop");
    wait_until("the desktop is frozen", Duration::from_secs(10), || {
        std::fs::read_to_string(scope.join("cgroup.events"))
            .is_ok_and(|events| events.lines().any(|line| line == "frozen 1"))
    });
}

/// A server that neither freezes a desktop by itself nor resumes one that the test froze.
fn start_without_memory_saver(fixture: &Fixture, binary: &Path) -> Server {
    Server::start_with(fixture, "server", binary, &["--idle-reclaim", "0"], &[])
}

fn listed_session(server: &mut Server, session: &str) -> Value {
    let listed = server.tool("session_list", json!({}));
    listed["result"]["structuredContent"]["sessions"]
        .as_array()
        .and_then(|sessions| sessions.iter().find(|entry| entry["session_id"] == session))
        .unwrap_or_else(|| panic!("{session} is not listed: {listed}"))
        .clone()
}

fn assert_serves(server: &mut Server, session: &str) {
    let windows = server.tool("window_list", json!({"session_id":session}));
    assert!(windows["error"].is_null(), "{session}: {windows}");
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn a_frozen_desktop_is_resumed_before_its_server_re_executes() {
    let fixture = Fixture::new("reexec-frozen");
    let binary = server_binary();
    let copy = installed_copy(&fixture, &binary);
    let mut server = start_without_memory_saver(&fixture, &copy);
    let (session, sandbox) = server.start_session();
    freeze(&scope_directory(sandbox));

    install(&binary, &copy);
    wait_for_reattachment(&server, 1, 1);
    let log = server.stderr();
    let resumed = log.find(&format!("memory: resumed {session} for a re-execution"));
    let executed = log.find("reload: re-executing PID");
    assert!(resumed.is_some() && resumed < executed, "{log}");
    assert_serves(&mut server, &session);
}

/// The image before the new one can be one that leaves its idle desktops frozen.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn a_new_image_resumes_a_desktop_it_finds_frozen() {
    let fixture = Fixture::new("reexec-finds-frozen");
    let binary = server_binary();
    let copy = installed_copy(&fixture, &binary);
    let mut server = start_without_memory_saver(&fixture, &copy);
    let (session, sandbox) = server.start_session();

    // Runs after the last act of the old image and before the first of the new one.
    let between = fixture.0.join("freeze-then-start");
    std::fs::write(
        &between,
        format!(
            "#!/bin/sh\necho 1 > '{}/cgroup.freeze' && echo 'test: frozen' >&2\nexec '{}' \"$@\"\n",
            scope_directory(sandbox).display(),
            binary.display()
        ),
    )
    .expect("write the program that freezes the desktop");
    std::fs::set_permissions(
        &between,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .expect("make it executable");
    install(&between, &copy);

    wait_for_reattachment(&server, 1, 1);
    assert!(
        server.stderr().contains("test: frozen"),
        "{}",
        server.stderr()
    );
    assert_serves(&mut server, &session);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn a_compositor_that_does_not_answer_holds_up_no_other_desktop() {
    let fixture = Fixture::new("reexec-silent");
    let binary = server_binary();
    let copy = installed_copy(&fixture, &binary);
    let mut server = Server::start(&fixture, "server", &copy);
    let (silent, sandbox) = server.start_session();
    let (running, _) = server.start_session();
    let compositors = scope_processes(sandbox, "kwin_wayland");
    assert_eq!(compositors.len(), 1, "{compositors:?}");
    signal(compositors[0], nix::libc::SIGSTOP);
    let mut other = Server::start(&fixture, "other", &binary);

    // The second time, the image that hands the desktop on never reached it either.
    for times in 1..=2 {
        install(&binary, &copy);
        // Forwarded while the new image still waits for the silent compositor.
        wait_until("the server re-executes", Duration::from_secs(40), || {
            server.stderr().matches("reload: re-executing PID").count() == times
        });
        assert_serves(&mut other, &running);
        wait_for_reattachment(&server, times, 1);
        assert_serves(&mut server, &running);
        let entry = listed_session(&mut server, &silent);
        assert_eq!(entry["status"], "unreachable", "{entry}");
        let reason = entry["diagnostic"]["exit_summary"].as_str();
        assert!(
            reason.is_some_and(|reason| reason.contains("did not answer within")),
            "{entry}"
        );
        let refused = server.tool("window_list", json!({"session_id":silent}));
        let message = refused["error"]["message"].as_str();
        assert!(
            message.is_some_and(|message| message.contains("comes back by itself")),
            "{refused}"
        );
        assert!(!process_gone(sandbox) && !process_gone(compositors[0]));
        let workdir = entry["diagnostic"]["workdir"].as_str().expect("workdir");
        assert!(Path::new(workdir).join("bus").exists(), "{entry}");
    }

    signal(compositors[0], nix::libc::SIGCONT);
    wait_until("the desktop is back", Duration::from_secs(30), || {
        listed_session(&mut server, &silent)["status"] == "running"
    });
    assert_serves(&mut server, &silent);

    signal(compositors[0], nix::libc::SIGSTOP);
    install(&binary, &copy);
    wait_for_reattachment(&server, 3, 1);
    let stopped = server.tool("session_stop", json!({"session_id":silent}));
    assert_eq!(
        stopped["result"]["structuredContent"]["status"], "stopped",
        "{stopped}"
    );
    assert!(process_gone(sandbox) && process_gone(compositors[0]));
    assert_serves(&mut server, &running);
}

// ── session_stop answers within its limit (#899) ────────────────────────

fn scope_directory(sandbox: i32) -> PathBuf {
    let cgroup =
        std::fs::read_to_string(format!("/proc/{sandbox}/cgroup")).expect("sandbox cgroup");
    let path = cgroup
        .lines()
        .filter_map(|line| line.strip_prefix("0::"))
        .next()
        .expect("cgroup v2 path");
    PathBuf::from(format!("/sys/fs/cgroup{path}"))
}

/// The PIDs in the session's scope whose process name is `name`.
fn scope_processes(sandbox: i32, name: &str) -> Vec<i32> {
    let members = std::fs::read_to_string(scope_directory(sandbox).join("cgroup.procs"))
        .expect("scope members");
    members
        .lines()
        .filter_map(|line| line.trim().parse::<i32>().ok())
        .filter(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .is_ok_and(|comm| comm.trim() == name)
        })
        .collect()
}

fn stage_named<'a>(stopped: &'a Value, stage: &str) -> Option<&'a Value> {
    let stages = stopped["result"]["structuredContent"]["stages"].as_array()?;
    let index = stages.iter().position(|entry| entry["stage"] == stage)?;
    stages.get(index)
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn session_stop_does_not_wait_for_a_stopped_compositor() {
    let fixture = Fixture::new("stop-kwin");
    let mut server = Server::start(&fixture, "server", &server_binary());
    let (session, sandbox) = server.start_session();
    let compositors = scope_processes(sandbox, "kwin_wayland");
    assert_eq!(compositors.len(), 1, "{compositors:?}");
    signal(compositors[0], nix::libc::SIGSTOP);

    let began = Instant::now();
    let stopped = server.tool("session_stop", json!({"session_id":session}));
    let took = began.elapsed();
    let result = &stopped["result"]["structuredContent"];
    assert_eq!(result["status"], "stopped", "{stopped}");
    // KWin gets 3 s to close browser windows; it took 15 s before.
    assert!(
        took < Duration::from_secs(9),
        "session_stop took {took:?}: {stopped}"
    );
    let asked = stage_named(&stopped, "asking KWin to close browser windows")
        .unwrap_or_else(|| panic!("a slow stop lists its stages: {stopped}"));
    assert!(
        asked["note"]
            .as_str()
            .is_some_and(|note| note.contains("KWin did not answer within 3 s")),
        "{stopped}"
    );
    assert!(
        result["elapsed_ms"].as_u64().is_some_and(|ms| ms >= 3000),
        "{stopped}"
    );
    let text = stopped["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    assert!(
        text.contains("the slowest stage of the stop being asking KWin to close browser windows"),
        "{text}"
    );
    assert!(process_gone(sandbox), "the sandbox outlived session_stop");
    assert!(
        process_gone(compositors[0]),
        "the stopped compositor outlived session_stop"
    );
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, and input devices"]
fn session_stop_ends_processes_that_ignore_sigterm() {
    let fixture = Fixture::new("stop-term");
    let mut server = Server::start(&fixture, "server", &server_binary());
    let (session, sandbox) = server.start_session();
    let launched = server.tool(
        "launch_app",
        json!({
            "session_id":session,
            "command":"bash -c 'trap \"\" TERM HUP INT; exec sleep 600'",
        }),
    );
    assert!(launched["error"].is_null(), "{launched}");
    wait_until(
        "the TERM-proof process runs",
        Duration::from_secs(10),
        || !scope_processes(sandbox, "sleep").is_empty(),
    );
    let stubborn = scope_processes(sandbox, "sleep");

    let began = Instant::now();
    let stopped = server.tool("session_stop", json!({"session_id":session}));
    let took = began.elapsed();
    assert_eq!(
        stopped["result"]["structuredContent"]["status"], "stopped",
        "{stopped}"
    );
    assert!(
        took < Duration::from_secs(15),
        "session_stop took {took:?}: {stopped}"
    );
    // The answer is honest: nothing of the session is left running.
    for pid in stubborn {
        assert!(
            process_gone(pid),
            "process {pid} outlived a stop that said stopped"
        );
    }
    assert!(process_gone(sandbox));
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, input devices, and Google Chrome"]
fn session_stop_gives_up_on_a_browser_that_does_not_exit() {
    let fixture = Fixture::new("stop-chrome");
    let mut server = Server::start(&fixture, "server", &server_binary());
    let (session, sandbox) = server.start_session();
    let launched = server.tool(
        "launch_app",
        json!({
            "session_id":session,
            "command":"google-chrome-stable --user-data-dir=/tmp/profile about:blank",
            "window_timeout_seconds":40,
        }),
    );
    assert!(launched["error"].is_null(), "{launched}");
    let browsers = scope_processes(sandbox, "chrome");
    assert!(!browsers.is_empty(), "no browser process in the session");
    for pid in &browsers {
        signal(*pid, nix::libc::SIGSTOP);
    }

    let began = Instant::now();
    let stopped = server.tool("session_stop", json!({"session_id":session}));
    let took = began.elapsed();
    let result = &stopped["result"]["structuredContent"];
    assert_eq!(result["status"], "stopped", "{stopped}");
    assert!(
        took < Duration::from_secs(20),
        "session_stop took {took:?}: {stopped}"
    );
    assert!(
        result["cookie_errors"][0]
            .as_str()
            .is_some_and(|error| error.contains("did not finish cookie flush within 6s")),
        "{stopped}"
    );
    assert!(
        stage_named(&stopped, "waiting for browsers to exit and flush cookies").is_some(),
        "{stopped}"
    );
    for pid in browsers {
        assert!(process_gone(pid), "browser {pid} outlived session_stop");
    }
}

/// Needs a debug build of the server (`KWIN_MCP_E2E_SERVER=target/debug/kwin-mcp`):
/// `KWIN_MCP_TEST_STOP_STORAGE_DELAY_MS` stands in for a disk too busy to
/// delete the session's files in time, and a release build ignores it.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, input devices, and a debug server build"]
fn session_stop_reports_a_cleanup_that_outlasts_its_limit() {
    let fixture = Fixture::new("stop-limit");
    let mut server = Server::start_with(
        &fixture,
        "server",
        &server_binary(),
        &[],
        &[("KWIN_MCP_TEST_STOP_STORAGE_DELAY_MS", "40000")],
    );
    let (session, sandbox) = server.start_session();
    let workdir = PathBuf::from(format!(
        "/tmp/kwin-mcp-{}",
        session.strip_prefix('s').expect("session id")
    ));
    assert!(workdir.is_dir(), "{}", workdir.display());

    let began = Instant::now();
    let pending = server.tool("session_stop", json!({"session_id":session}));
    let took = began.elapsed();
    let result = &pending["result"]["structuredContent"];
    assert!(
        took >= Duration::from_secs(29) && took < Duration::from_secs(33),
        "session_stop answered after {took:?}: {pending}"
    );
    assert_eq!(result["status"], "cleanup_pending", "{pending}");
    assert_eq!(result["session_status"], "stopped", "{pending}");
    assert_eq!(result["limit_seconds"], 30, "{pending}");
    assert_eq!(
        result["unfinished"]["stage"], "deleting the session's overlay and runtime files",
        "{pending}"
    );
    let text = pending["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    assert!(
        text.contains("Every process of the session has ended")
            && text.contains("call session_stop again"),
        "{text}"
    );
    // That is true: the processes are gone, the files are not yet.
    assert!(process_gone(sandbox), "the sandbox was still running");
    assert!(workdir.is_dir(), "the workdir was reported as still there");
    // The handle is kept, and says the session is stopped.
    let listed = server.tool("session_list", json!({}));
    assert_eq!(
        listed["result"]["structuredContent"]["sessions"][0]["status"], "stopped",
        "{listed}"
    );

    // The next stop waits for the same cleanup and reports its end.
    let finished = server.tool("session_stop", json!({"session_id":session}));
    let result = &finished["result"]["structuredContent"];
    assert_eq!(result["status"], "stopped", "{finished}");
    assert_eq!(
        result["workdir_removed"],
        workdir.display().to_string(),
        "{finished}"
    );
    assert!(!workdir.exists(), "the workdir was reported removed");
    let recorded = fixture.lifecycle_record(&session);
    assert_eq!(recorded["state"], "session_stopped", "{recorded}");
    assert_eq!(recorded["workdir_cleanup"], "removed", "{recorded}");
    let listed = server.tool("session_list", json!({}));
    assert_eq!(
        listed["result"]["structuredContent"]["sessions"],
        json!([]),
        "{listed}"
    );
}
