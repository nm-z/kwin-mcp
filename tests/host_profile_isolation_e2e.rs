#![allow(clippy::expect_used)]

//! A session starts on empty browser profiles; the host's are copied only when
//! session_start asks (#1070):
//!   a_default_session_sees_no_browser_data
//!   a_default_session_sees_no_browser_data_kept_outside_home
//!   the_requested_copy_is_there_and_writes_nothing_back
//!   a_default_session_leaves_saved_state_unchanged_at_stop
//!   a_default_session_leaves_saved_state_unchanged_at_server_shutdown
//!   a_default_session_leaves_saved_state_unchanged_at_expiry
//!
//! Every case runs on invented files in a private HOME. Run them with
//! `cargo test --test host_profile_isolation_e2e -- --ignored --test-threads=1`
//! in a systemd user session with KWin, bubblewrap, pasta and input devices.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

/// Content of every invented file that must not reach a default session.
const MARK: &str = "invented-7f3a9c";

const BROWSER_DIRS: &[&str] = &[
    ".config/google-chrome",
    ".config/google-chrome-beta",
    ".config/google-chrome-unstable",
    ".config/chromium",
    ".config/BraveSoftware/Brave-Browser",
    ".config/microsoft-edge",
    ".mozilla/firefox",
    ".config/opera",
    ".cache/google-chrome",
    ".cache/chromium",
    ".var/app/com.google.Chrome",
    ".var/app/org.mozilla.firefox",
    "snap/chromium",
];

/// An invented machine: a private HOME, and where its cache and state live.
struct Host {
    root: PathBuf,
    home: PathBuf,
    cache: PathBuf,
    state: PathBuf,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn plant(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
    std::fs::write(path, content).expect("write invented file");
}

impl Host {
    /// `outside` keeps the cache and state directories out of HOME.
    fn new(label: &str, outside: bool) -> Self {
        // Not under /tmp: a session has its own /tmp.
        let base = std::env::var_os("KWIN_MCP_TEST_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/var/tmp"));
        let root = base.join(format!("kmp-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).expect("create private HOME");
        let root = root.canonicalize().expect("resolve private root");
        let home = root.join("home");
        let (cache, state) = if outside {
            (root.join("cache"), root.join("state"))
        } else {
            (home.join(".cache"), home.join(".local/state"))
        };
        for directory in [&cache, &state, &home.join(".config")] {
            std::fs::create_dir_all(directory).expect("create private directory");
        }
        let host = Self {
            root,
            home,
            cache,
            state,
        };
        for directory in BROWSER_DIRS {
            plant(&host.home.join(directory).join("Default/marker"), MARK);
        }
        // Data a symlink or a launcher's flags file names, not a listed directory.
        plant(&host.home.join("vivaldi-data/Default/marker"), MARK);
        std::os::unix::fs::symlink(
            host.home.join("vivaldi-data"),
            host.home.join(".config/vivaldi"),
        )
        .expect("link the Vivaldi directory");
        plant(&host.home.join("flagged-profile/Default/marker"), MARK);
        plant(
            &host.home.join(".config/chrome-flags.conf"),
            &format!(
                "--user-data-dir={}\n",
                host.home.join("flagged-profile").display()
            ),
        );
        // Cookies and site data saved from earlier sessions: the second way in.
        for saved in [
            "kwin-mcp/browser-cookies/.config/google-chrome/Default/marker",
            "kwin-mcp/page-storage/.config/google-chrome/Default/marker",
        ] {
            plant(&host.state.join(saved), MARK);
        }
        plant(
            &host.home.join(".config/google-chrome/Local State"),
            r#"{"profile":{"info_cache":{"Default":{"name":"Invented","active_time":1.0}}}}"#,
        );
        plant(&host.home.join(".config/other-app/note"), "visible-note");
        host
    }

    /// Every file that must be byte for byte the same after a default session.
    fn kept(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(directory: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
            let Ok(entries) = std::fs::read_dir(directory) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let kind = entry.file_type().expect("file type");
                if kind.is_dir() {
                    walk(&path, files);
                } else if kind.is_file() {
                    let content = std::fs::read(&path).expect("read kept file");
                    files.insert(path, content);
                }
            }
        }
        let mut files = BTreeMap::new();
        for directory in BROWSER_DIRS {
            walk(&self.home.join(directory), &mut files);
        }
        walk(&self.home.join("vivaldi-data"), &mut files);
        walk(&self.home.join("flagged-profile"), &mut files);
        walk(&self.state.join("kwin-mcp/browser-cookies"), &mut files);
        walk(&self.state.join("kwin-mcp/page-storage"), &mut files);
        files
    }
}

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    steps: u32,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shut_down();
    }
}

impl Server {
    fn start(host: &Host, arguments: &[&str]) -> Self {
        let program = std::env::var_os("KWIN_MCP_E2E_SERVER")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_kwin-mcp")));
        let mut child = Command::new(program)
            .args(["--autoclean", "--no-viewer"])
            .args(arguments)
            .env("HOME", &host.home)
            .env("XDG_CACHE_HOME", &host.cache)
            .env("XDG_STATE_HOME", &host.state)
            .env("XDG_CONFIG_HOME", host.home.join(".config"))
            .env("XDG_DATA_HOME", host.home.join(".local/share"))
            .env_remove("CHROME_CONFIG_HOME")
            .env_remove("CHROME_USER_DATA_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn kwin-mcp");
        let mut server = Self {
            stdin: child.stdin.take(),
            stdout: BufReader::new(child.stdout.take().expect("server stdout")),
            child,
            next_id: 0,
            steps: 0,
        };
        server.request(
            "initialize",
            json!({
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"host-profile-isolation-e2e","version":"1"}
            }),
        );
        server.send(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
        server
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("server stdin");
        writeln!(stdin, "{message}").expect("send message");
        stdin.flush().expect("flush message");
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

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self.request("tools/call", json!({"name":name, "arguments":arguments}));
        assert!(reply["error"].is_null(), "{name}: {reply}");
        assert_ne!(reply["result"]["isError"], json!(true), "{name}: {reply}");
        reply["result"]["structuredContent"].clone()
    }

    /// Runs a shell script in the session and returns what it printed.
    fn run(&mut self, session: &Value, script: &str) -> String {
        self.steps += 1;
        let workdir = PathBuf::from(session["host_shared_dir"].as_str().expect("workdir"));
        let done = workdir.join(format!("step-{}.out", self.steps));
        let part = workdir.join(format!("step-{}.part", self.steps));
        let command = format!(
            "{{ {script}\n}} > '{}' 2>&1; mv '{}' '{}'",
            part.display(),
            part.display(),
            done.display()
        );
        self.tool(
            "launch_app",
            json!({"session_id":session["session_id"], "command":command, "expect_window":false}),
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(output) = std::fs::read_to_string(&done) {
                return output;
            }
            assert!(
                Instant::now() < deadline,
                "the session never finished: {script}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn shut_down(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(60);
        while matches!(self.child.try_wait(), Ok(None)) {
            if Instant::now() >= deadline {
                let _ = self.child.kill();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Every file with the mark that a session can read under HOME or the
/// directories the server keeps its own data in.
fn marked_files(host: &Host, server: &mut Server, session: &Value) -> String {
    server.run(
        session,
        &format!(
            "grep -Rsl '{MARK}' '{}' '{}' '{}' | head -20; echo end",
            host.home.display(),
            host.cache.display(),
            host.state.display()
        ),
    )
}

fn default_session_sees_nothing(label: &str, outside: bool) {
    let host = Host::new(label, outside);
    let before = host.kept();
    let mut server = Server::start(&host, &[]);
    // A session holding the copy runs beside it: its files are no way in either.
    let shared = server.tool("session_start", json!({"host_browser_profile":true}));
    let session = server.tool("session_start", json!({}));
    assert_eq!(session["host_browser_profile"], json!(false), "{session}");
    assert!(session["browser_profiles"].is_null(), "{session}");
    assert_eq!(marked_files(&host, &mut server, &session), "end\n");
    let note = server.run(&session, "cat \"$HOME/.config/other-app/note\"");
    assert_eq!(note, "visible-note");
    for opened in [&session, &shared] {
        server.tool("session_stop", json!({"session_id":opened["session_id"]}));
    }
    server.shut_down();
    assert_eq!(host.kept(), before);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta and input devices"]
fn a_default_session_sees_no_browser_data() {
    default_session_sees_nothing("in-home", false);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta and input devices"]
fn a_default_session_sees_no_browser_data_kept_outside_home() {
    default_session_sees_nothing("outside", true);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta and input devices"]
fn the_requested_copy_is_there_and_writes_nothing_back() {
    let host = Host::new("copy", false);
    let before = host.kept();
    let mut server = Server::start(&host, &[]);
    let session = server.tool("session_start", json!({"host_browser_profile":true}));
    assert_eq!(session["host_browser_profile"], json!(true), "{session}");
    assert!(
        session["browser_profiles"]
            .to_string()
            .contains("Invented"),
        "{session}"
    );
    let profile = "$HOME/.config/google-chrome/Default";
    let read = server.run(&session, &format!("cat \"{profile}/marker\""));
    assert_eq!(read, MARK);
    server.run(
        &session,
        &format!("echo changed > \"{profile}/marker\"; echo new > \"{profile}/added\""),
    );
    server.tool("session_stop", json!({"session_id":session["session_id"]}));
    server.shut_down();
    let profile = host.home.join(".config/google-chrome/Default");
    assert_eq!(
        std::fs::read_to_string(profile.join("marker")).expect("host marker"),
        MARK
    );
    assert!(!profile.join("added").exists());
    assert_eq!(host.kept(), before);
}

#[derive(Clone, Copy)]
enum End {
    Stop,
    Shutdown,
    Expiry,
}

fn default_session_keeps_saved_state(label: &str, end: End) {
    let host = Host::new(label, false);
    let before = host.kept();
    let arguments: &[&str] = match end {
        End::Expiry => &["--ttl", "1"],
        End::Stop | End::Shutdown => &[],
    };
    let mut server = Server::start(&host, arguments);
    let session = server.tool("session_start", json!({}));
    // What a browser would write, where the host keeps its profile and where the
    // server keeps what sessions saved.
    let wrote = server.run(
        &session,
        &format!(
            "for d in \"$HOME/.config/google-chrome/Default\" '{0}/kwin-mcp/browser-cookies/.config/google-chrome/Default' '{0}/kwin-mcp/page-storage'; do mkdir -p \"$d\" && echo new > \"$d/Cookies\" && echo wrote; done",
            host.state.display()
        ),
    );
    assert_eq!(wrote, "wrote\nwrote\nwrote\n");
    match end {
        End::Stop => {
            server.tool("session_stop", json!({"session_id":session["session_id"]}));
        }
        End::Shutdown => server.shut_down(),
        End::Expiry => {
            let deadline = Instant::now() + Duration::from_secs(180);
            loop {
                std::thread::sleep(Duration::from_secs(5));
                let listed = server.tool("session_list", json!({})).to_string();
                if listed.contains("expired") {
                    break;
                }
                assert!(Instant::now() < deadline, "never expired: {listed}");
            }
        }
    }
    server.shut_down();
    assert_eq!(host.kept(), before);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta and input devices"]
fn a_default_session_leaves_saved_state_unchanged_at_stop() {
    default_session_keeps_saved_state("stop", End::Stop);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta and input devices"]
fn a_default_session_leaves_saved_state_unchanged_at_server_shutdown() {
    default_session_keeps_saved_state("shutdown", End::Shutdown);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta and input devices"]
fn a_default_session_leaves_saved_state_unchanged_at_expiry() {
    default_session_keeps_saved_state("expiry", End::Expiry);
}
