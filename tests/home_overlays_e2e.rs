#![allow(clippy::expect_used)]

//! A session gets one overlay over HOME, also with a mount below HOME, when root
//! has mounted a view of HOME without the mounts below it (#1094). Without that
//! view the kernel refuses the one overlay, and each folder gets its own.
//!   a_view_of_home_makes_one_overlay_of_500_folders
//!   without_the_view_each_folder_gets_an_overlay
//!   a_view_that_was_unmounted_is_not_used
//!
//! HOME is a made-up one with 500 folders and a tmpfs in one of them. A user
//! namespace around the server stands in for root: its mounts are locked for the
//! session's own namespace as root's are. Run a case with
//! `systemd-run --user --quiet --wait --pipe --collect --same-dir
//! --setenv=KWIN_MCP_E2E_SERVER=<debug binary> <test exe> --ignored --test-threads=1 NAME`;
//! without KWIN_MCP_E2E_SERVER the binary built with the test is used.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

const FOLDERS: usize = 500;
/// The folder of HOME that has a mount below it.
const MOUNTED: &str = "folder-250/below";
/// Overlays a session has beside those of HOME's folders: over HOME, and one for
/// each browser directory it hides.
const A_FEW: usize = 20;

/// Mounts a tmpfs below HOME and, as `view` says, the view of HOME, then runs the
/// server as the user. Arguments: HOME, the view, `view`, the user, the group.
const AS_ROOT: &str = "set -e
home=$1 path=$2 view=$3 uid=$4 gid=$5; shift 5
mount -t tmpfs none \"$home/folder-250/below\"
echo from-the-mount > \"$home/folder-250/below/file\"
case $view in
mounted) mount -o bind,ro,private \"$home\" \"$path\" ;;
esac
exec unshare --user --map-user=\"$uid\" --map-group=\"$gid\" \"$@\"";

/// The server under test on a private HOME, inside a namespace with the mounts.
struct Desk {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    home: PathBuf,
    view: PathBuf,
    session: String,
    workdir: PathBuf,
    steps: u32,
}

impl Desk {
    fn start(label: &str, view: &str) -> Self {
        // Not under /tmp, which a session has one of its own of.
        let root = std::env::var_os("KWIN_MCP_TEST_TMPDIR")
            .map_or_else(|| PathBuf::from("/var/tmp"), PathBuf::from);
        let home = root.join(format!("kwin-mcp-1094-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".cache")).expect("create private HOME");
        for folder in 1..=FOLDERS {
            let folder = home.join(format!("folder-{folder:03}/below"));
            std::fs::create_dir_all(&folder).expect("create a folder");
            std::fs::write(folder.with_file_name("file"), "host").expect("write a file");
        }
        std::fs::write(home.join("file"), "host").expect("write a file");
        let owner = std::fs::metadata(&home).expect("private HOME");
        // Below /run, as the real view is: a session must not see it there.
        let path = PathBuf::from(format!(
            "/run/user/{}/kwin-mcp-1094-{label}-{}",
            owner.uid(),
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create the mount point");
        let program = std::env::var_os("KWIN_MCP_E2E_SERVER").map_or_else(
            || PathBuf::from(env!("CARGO_BIN_EXE_kwin-mcp")),
            PathBuf::from,
        );
        let mut child = Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount", "sh", "-c", AS_ROOT])
            .arg("sh")
            .args([&home, &path])
            .arg(view)
            .args([owner.uid().to_string(), owner.gid().to_string()])
            .arg(program)
            .args(["--autoclean", "--no-viewer"])
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("KWIN_MCP_TEST_HOME_VIEW", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kwin-mcp in a namespace");
        let mut desk = Self {
            stdin: child.stdin.take().expect("server stdin"),
            stdout: BufReader::new(child.stdout.take().expect("server stdout")),
            child,
            next_id: 0,
            home,
            view: path,
            session: String::new(),
            workdir: PathBuf::new(),
            steps: 0,
        };
        desk.request(
            "initialize",
            json!({"protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"home-overlays-e2e", "version":"1"}}),
        );
        desk.send(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
        desk
    }

    /// Starts a session and returns what its result says about HOME.
    fn session(&mut self) -> String {
        let started = self.request(
            "tools/call",
            json!({"name":"session_start", "arguments":{"width":1100, "height":700}}),
        );
        let result = &started["result"]["structuredContent"];
        self.session = result["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("no session: {started}"))
            .to_owned();
        self.workdir = PathBuf::from(result["host_shared_dir"].as_str().expect("workdir"));
        result["home_overlays"]
            .as_str()
            .unwrap_or_else(|| panic!("no home_overlays: {started}"))
            .to_owned()
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").expect("send message");
        self.stdin.flush().expect("flush message");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}));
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

    /// Runs a shell script in the session and returns what it printed. It goes
    /// there as a file: launch_app refuses a command that names a path the
    /// session does not have.
    fn run(&mut self, script: &str) -> String {
        self.steps += 1;
        let step = |kind: &str| self.workdir.join(format!("step-{}.{kind}", self.steps));
        let (file, part, done) = (step("sh"), step("part"), step("out"));
        std::fs::write(&file, script).expect("write a script");
        let command = format!(
            "sh '{}' > '{}' 2>&1; mv '{}' '{}'",
            file.display(),
            part.display(),
            part.display(),
            done.display()
        );
        let launched = self.tool(
            "launch_app",
            json!({"command":command, "expect_window":false}),
        );
        assert!(launched["error"].is_null(), "{launched}");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(output) = std::fs::read_to_string(&done) {
                return output.trim_end().to_owned();
            }
            assert!(
                Instant::now() < deadline,
                "the session never finished: {script}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// How many overlays the session has at HOME or below it.
    fn overlays(&mut self) -> usize {
        let mounts = self.run("cat /proc/self/mountinfo");
        let home = self.home.display().to_string();
        mounts
            .lines()
            .filter(|line| line.contains(" - overlay "))
            .filter_map(|line| line.split(' ').nth(4))
            .filter(|point| point.starts_with(&home))
            .count()
    }

    /// The session reads the host's files and the mount, and keeps its changes.
    fn uses_home(&mut self) {
        assert_eq!(self.run("cat ~/file ~/folder-001/file"), "hosthost");
        assert_eq!(
            self.run(&format!("cat ~/{MOUNTED}/file")),
            "from-the-mount",
            "the mount below HOME is not the host's"
        );
        assert_eq!(
            self.run(&format!(
                "touch ~/{MOUNTED}/new 2>/dev/null || echo refused"
            )),
            "refused",
            "the mount below HOME is writable"
        );
        assert_eq!(
            self.run("for f in ~/file ~/folder-001/file ~/folder-250/file ~/new; do printf session > $f; done; cat ~/file ~/folder-001/file ~/folder-250/file ~/new"),
            "session".repeat(4)
        );
        for file in ["file", "folder-001/file", "folder-250/file"] {
            assert_eq!(
                std::fs::read_to_string(self.home.join(file)).expect("read a host file"),
                "host",
                "the session changed {file} on the host"
            );
        }
        assert!(
            !self.home.join("new").exists(),
            "a new file reached the host"
        );
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        let _ = self.tool("session_stop", json!({}));
        let _ = self.child.kill();
        let _ = self.child.wait();
        // The mounts ended with the namespace.
        let _ = std::fs::remove_dir(&self.view);
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, user namespaces, and input devices"]
fn a_view_of_home_makes_one_overlay_of_500_folders() {
    let mut desk = Desk::start("view", "mounted");
    let layout = desk.session();
    assert!(
        layout.starts_with("one overlay, over the view "),
        "{layout}"
    );
    let overlays = desk.overlays();
    assert!((1..=A_FEW).contains(&overlays), "{overlays} overlays");
    desk.uses_home();
    // The host has the view below /run, where it leads to these folders.
    assert_eq!(
        desk.run("find /run -name folder-250 2>/dev/null; echo searched"),
        "searched",
        "the session reaches the host's files on a second path"
    );
    let view = desk.view.display().to_string();
    assert_eq!(
        desk.run(&format!("ls -d {view} 2>/dev/null || echo none")),
        "none"
    );
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, user namespaces, and input devices"]
fn without_the_view_each_folder_gets_an_overlay() {
    let mut desk = Desk::start("split", "absent");
    let layout = desk.session();
    assert!(
        layout.contains(" overlays, since mounts lie below HOME"),
        "{layout}"
    );
    let overlays = desk.overlays();
    assert!(overlays >= FOLDERS - 1, "{overlays} overlays");
    desk.uses_home();
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, user namespaces, and input devices"]
fn a_view_that_was_unmounted_is_not_used() {
    let mut desk = Desk::start("gone", "absent");
    // Its empty mount point stays behind.
    assert!(desk.view.is_dir());
    let layout = desk.session();
    assert!(
        layout.contains(" overlays, since mounts lie below HOME"),
        "{layout}"
    );
    assert_eq!(desk.run("cat ~/file"), "host");
}
