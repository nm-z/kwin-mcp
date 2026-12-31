#![allow(clippy::expect_used)]

//! `session_start` with the name of a machine borrows that machine (#1163): the
//! desktop runs there in the files of this one, over an ssh that this one opens.
//!
//! The other machine is an sshd of this one that runs each command in a mount
//! namespace where HOME is another directory. So a program that sees this machine's HOME over there got
//! it through the connection, and one that sees the other's did not.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

const MACHINE: &str = "other-machine";
const MARKER: &str = "kwin-mcp-home-view-marker";

fn run(program: &str, arguments: &[&str]) {
    let output = Command::new(program)
        .args(arguments)
        .output()
        .unwrap_or_else(|error| panic!("{program}: {error}"));
    assert!(
        output.status.success(),
        "{program} {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).expect("HOME")
}

/// The other machine, and what this one needs to reach it by name.
struct Machine {
    sshd: Child,
    directory: PathBuf,
    config: PathBuf,
    config_before: Option<Vec<u8>>,
}

impl Machine {
    fn start() -> Self {
        let directory = PathBuf::from(format!("/var/tmp/kwin-mcp-other-{}", std::process::id()));
        let other_home = directory.join("home");
        std::fs::create_dir_all(&other_home).expect("the other HOME");
        std::fs::write(other_home.join(MARKER), "other").expect("the other marker");
        let file = |name: &str| directory.join(name).display().to_string();
        for key in ["host", "user"] {
            run(
                "ssh-keygen",
                &["-q", "-t", "ed25519", "-N", "", "-f", &file(key)],
            );
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|socket| socket.local_addr())
            .expect("a free port")
            .port();
        let command = directory.join("command");
        std::fs::write(
            &command,
            format!(
                "#!/bin/sh\nexport COMMAND=\"$SSH_ORIGINAL_COMMAND\" ME=$(id -u) GROUP=$(id -g)\nexec unshare --user --map-root-user --mount sh -c 'mount --bind {} \"$HOME\" && exec unshare --user --map-user=$ME --map-group=$GROUP $COMMAND'\n",
                other_home.display()
            ),
        )
        .expect("the command of the other machine");
        std::fs::write(
            directory.join("sshd_config"),
            format!(
                "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\nStrictModes no\nUsePAM no\nPidFile none\nForceCommand sh {}\n",
                file("host"),
                file("user.pub"),
                command.display(),
            ),
        )
        .expect("sshd_config");
        let log = directory.join("sshd.log");
        let sshd = Command::new("/usr/bin/sshd")
            .args(["-D", "-e", "-f"])
            .arg(directory.join("sshd_config"))
            .stdin(Stdio::null())
            .stderr(std::fs::File::create(&log).expect("sshd log"))
            .spawn()
            .expect("start sshd");
        // ssh reads this file of the user's, whatever HOME says.
        let config = home().join(".ssh/config");
        std::fs::create_dir_all(home().join(".ssh")).expect(".ssh");
        let config_before = std::fs::read(&config).ok();
        std::fs::write(
            &config,
            format!(
                "Host {MACHINE}\n\tHostName 127.0.0.1\n\tPort {port}\n\tIdentityFile {}\n\tIdentitiesOnly yes\n\tStrictHostKeyChecking no\n\tUserKnownHostsFile /dev/null\n\tLogLevel ERROR\n",
                file("user"),
            ),
        )
        .expect("ssh config");
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                Instant::now() < deadline,
                "sshd never listened: {}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        Self {
            sshd,
            directory,
            config,
            config_before,
        }
    }

    /// Stops or continues every process of the ssh connections, as a gap in
    /// the network does with what they carry.
    fn signal_connections(&self, signal: &str) {
        let pattern = format!("ssh .*{MACHINE}");
        run("pkill", &["-x", signal, "-f", &pattern]);
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = Command::new("sh")
            .args([
                "-c",
                "systemctl --user stop 'kwin-mcp-borrow-other-machine-*.socket' 'kwin-mcp-borrow-other-machine-*.service'",
            ])
            .status();
        let _ = self.sshd.kill();
        let _ = self.sshd.wait();
        let _ = match &self.config_before {
            Some(before) => std::fs::write(&self.config, before),
            None => std::fs::remove_file(&self.config),
        };
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kwin-mcp"))
            .arg("--autoclean")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kwin-mcp");
        let stdin = child.stdin.take().expect("server stdin");
        let stdout = BufReader::new(child.stdout.take().expect("server stdout"));
        let mut server = Self {
            child,
            stdin,
            stdout,
            next_id: 0,
        };
        let reply = server.request(
            "initialize",
            json!({
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"home-view-e2e","version":"1"}
            }),
        );
        assert!(reply["result"].is_object(), "{reply}");
        writeln!(
            server.stdin,
            "{}",
            json!({"jsonrpc":"2.0", "method":"notifications/initialized"})
        )
        .expect("send initialized");
        server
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

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name":name, "arguments":arguments}))
    }

    /// Starts a session on the other machine and returns what it answered.
    fn borrow(&mut self) -> Value {
        let started = self.tool("session_start", json!({"host": MACHINE}));
        let content = started["result"]["structuredContent"].clone();
        assert_eq!(content["status"], "started", "{started}");
        content
    }

    /// What `command` prints in session `id`.
    fn output(&mut self, id: &str, command: &str) -> String {
        let done = self.tool(
            "launch_app",
            json!({"session_id": id, "command": command, "expect_window": false}),
        );
        let content = &done["result"]["structuredContent"];
        let path = content["stdout_path"]
            .as_str()
            .unwrap_or_else(|| panic!("no output of {command}: {done}"));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = std::fs::read_to_string(path)
                .unwrap_or_else(|error| panic!("{path} is not here: {error}"));
            if text.ends_with("end\n") {
                return text;
            }
            assert!(Instant::now() < deadline, "{command} printed only {text:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn id_of(started: &Value) -> String {
    started["session_id"]
        .as_str()
        .expect("session id")
        .to_owned()
}

/// A file of HOME for the time of a test.
struct Marker(PathBuf);

impl Marker {
    fn new(name: &str, text: &str) -> Self {
        let path = home().join(name);
        std::fs::write(&path, text).expect("write a file of HOME");
        Self(path)
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
#[ignore = "needs a graphics device, KWin and sshd"]
fn a_desktop_on_another_machine_has_this_machines_files() {
    let _marker = Marker::new(MARKER, "home");
    let machine = Machine::start();
    let mut server = Server::start();
    let started = server.borrow();
    let id = id_of(&started);

    let host_name = std::fs::read_to_string("/proc/sys/kernel/hostname").expect("host name");
    let seen = server.output(
        &id,
        &format!("sh -c 'cat ~/{MARKER}; echo; uname -n; echo changed > ~/{MARKER}; cat ~/{MARKER}; echo end'"),
    );
    assert_eq!(
        seen,
        format!("home\n{}\nchanged\nend\n", host_name.trim()),
        "the desktop has other files"
    );
    // The session wrote into its own layer.
    let kept = std::fs::read_to_string(home().join(MARKER)).expect("read the marker");
    assert_eq!(kept, "home", "the session changed a file of this machine");

    // Its work folder is here under the name that the result gives.
    let shared = PathBuf::from(
        started["host_shared_dir"]
            .as_str()
            .expect("host_shared_dir"),
    );
    std::fs::write(shared.join("from-here"), "here").expect("write into the work folder");
    let read = server.output(
        &id,
        "sh -c 'cat $XDG_RUNTIME_DIR/from-here; echo made > ~/exported; echo; echo end'",
    );
    assert_eq!(read, "here\nend\n");
    let exported = home().join("kwin-mcp-exported");
    let _ = std::fs::remove_file(&exported);
    let done = server.tool(
        "export_file",
        json!({"session_id": id, "session_path": home().join("exported"), "host_path": exported}),
    );
    let text = std::fs::read_to_string(&exported)
        .unwrap_or_else(|error| panic!("the exported file is not here ({error}): {done}"));
    std::fs::remove_file(&exported).expect("remove the exported file");
    assert_eq!(text, "made\n");
    assert!(
        !machine.directory.join("home/kwin-mcp-exported").exists(),
        "the exported file lies on the other machine"
    );

    let stopped = server.tool("session_stop", json!({"session_id": id}));
    assert_eq!(
        stopped["result"]["structuredContent"]["status"], "stopped",
        "{stopped}"
    );
    assert!(
        std::fs::symlink_metadata(&shared).is_err(),
        "{} is left",
        shared.display()
    );
}

#[test]
#[ignore = "needs a graphics device, KWin and sshd"]
fn a_gap_in_the_network_ends_no_desktop_and_a_dead_caller_ends_its_own() {
    let _marker = Marker::new(MARKER, "home");
    let machine = Machine::start();
    let mut server = Server::start();
    let id = id_of(&server.borrow());
    assert_eq!(
        server.output(&id, "sh -c 'echo before; echo end'"),
        "before\nend\n"
    );
    machine.signal_connections("-STOP");
    std::thread::sleep(Duration::from_secs(20));
    machine.signal_connections("-CONT");
    assert_eq!(
        server.output(&id, &format!("sh -c 'cat ~/{MARKER}; echo; echo end'")),
        "home\nend\n",
        "the desktop did not outlive the gap"
    );

    let listed = server.tool("session_list", json!({}));
    let sandbox = listed["result"]["structuredContent"]["sessions"][0]["sandbox_pid"]
        .as_u64()
        .unwrap_or_else(|| panic!("no sandbox: {listed}"));
    drop(server);
    let deadline = Instant::now() + Duration::from_secs(30);
    while Path::new(&format!("/proc/{sandbox}")).exists() {
        assert!(Instant::now() < deadline, "the desktop outlived its caller");
        std::thread::sleep(Duration::from_millis(100));
    }

    // The machine stays borrowed for the next one, which starts sooner.
    let mut next = Server::start();
    let id = id_of(&next.borrow());
    assert_eq!(
        next.output(&id, "sh -c 'echo again; echo end'"),
        "again\nend\n"
    );
}
