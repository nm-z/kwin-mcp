#![allow(clippy::expect_used)]

//! Counts how often `keyboard_paste` does not report the dialog with which
//! Konsole answers a paste (#1111). Each case pastes fifty texts that Konsole asks
//! about, in turn one with a control character and one of 9,000 characters, and
//! some of several lines, which it takes without asking.
//!
//! What really happened is read from the window list after each result: a dialog
//! that is there, or opens later, and that the result did not name is a miss.
//!
//! - `fresh_konsole_*`: a new Konsole for every two dialogs, nothing slowed down.
//! - `late_konsole_*`: Konsole alone is stopped for 0.2 to 3 seconds in the middle
//!   of the shortcut.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const DIALOG_TITLE: &str = "Confirm Paste";
/// How long a dialog may take to open after the result, and how long a text that
/// Konsole takes without asking is watched for one.
const DIALOG_LATEST: Duration = Duration::from_secs(8);
const NO_DIALOG_WATCH: Duration = Duration::from_millis(1200);
const LATE_MS: [u64; 8] = [200, 400, 600, 800, 1000, 1500, 2000, 3000];
const DIALOGS: usize = 50;

struct Desktop {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    home: PathBuf,
    session: String,
    workdir: String,
    /// Konsole's Wayland messages.
    log: String,
}

impl Drop for Desktop {
    fn drop(&mut self) {
        let session = self.session.clone();
        let _ = self.tool("session_stop", json!({"session_id":session}));
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

impl Desktop {
    fn start(name: &str) -> Self {
        let home = std::env::temp_dir().join(format!("kwin-mcp-{name}-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".cache")).expect("create private HOME");
        let server = std::env::var_os("KWIN_MCP_E2E_SERVER")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_kwin-mcp").into());
        let mut child = Command::new(server)
            .args(["--autoclean", "--no-viewer"])
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kwin-mcp");
        let mut desktop = Self {
            stdin: child.stdin.take().expect("server stdin"),
            stdout: BufReader::new(child.stdout.take().expect("server stdout")),
            child,
            next_id: 0,
            home,
            session: String::new(),
            workdir: String::new(),
            log: String::new(),
        };
        let reply = desktop.request(
            "initialize",
            json!({
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":name,"version":"1"}
            }),
        );
        println!("server {}", reply["result"]["serverInfo"]);
        writeln!(
            desktop.stdin,
            "{}",
            json!({"jsonrpc":"2.0", "method":"notifications/initialized"})
        )
        .expect("send initialized");
        let started = desktop.request(
            "tools/call",
            json!({"name":"session_start", "arguments":{"width":1280, "height":800}}),
        );
        let content = &started["result"]["structuredContent"];
        assert!(content["session_id"].is_string(), "{started}");
        desktop.session = content["session_id"]
            .as_str()
            .expect("session id")
            .to_owned();
        desktop.workdir = content["host_shared_dir"]
            .as_str()
            .expect("workdir")
            .to_owned();
        desktop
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

    fn tool(&mut self, name: &str, mut arguments: Value) -> Value {
        arguments["session_id"] = json!(self.session);
        self.request("tools/call", json!({"name":name, "arguments":arguments}))
    }

    fn key(&mut self, key: &str) {
        let reply = self.tool("keyboard_key", json!({"key":key}));
        assert!(reply["error"].is_null(), "{key}: {reply}");
    }

    /// The titles of all windows.
    fn titles(&mut self) -> Vec<String> {
        let listed = self.tool("window_list", json!({}));
        listed["result"]["structuredContent"]["windows"]
            .as_array()
            .unwrap_or_else(|| panic!("no window list: {listed}"))
            .iter()
            .map(|window| window["title"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    fn asks(&mut self) -> bool {
        self.titles()
            .iter()
            .any(|title| title.contains(DIALOG_TITLE))
    }

    /// Waits until `done` holds for the titles of the windows.
    fn until(&mut self, what: &str, done: impl Fn(&[String]) -> bool) {
        let begin = Instant::now();
        while !done(&self.titles()) {
            assert!(begin.elapsed() < Duration::from_secs(20), "{what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Starts a Konsole that writes its Wayland messages to `log`.
    fn konsole(&mut self) {
        self.log = format!("{}/konsole-wayland.log", self.workdir);
        let log = self.log.clone();
        let launched = self.tool(
            "launch_app",
            json!({"command":format!("WAYLAND_DEBUG=client konsole 2>{log}"), "window_timeout_seconds":60}),
        );
        assert!(launched["error"].is_null(), "{launched}");
        std::thread::sleep(Duration::from_secs(1));
    }

    fn log_length(&self) -> u64 {
        std::fs::metadata(&self.log)
            .expect("Konsole's Wayland log")
            .len()
    }

    fn log_since(&self, length: u64) -> String {
        let mut log = std::fs::File::open(&self.log).expect("open Konsole's Wayland log");
        log.seek(SeekFrom::Start(length)).expect("go to the paste");
        let mut bytes = Vec::new();
        log.read_to_end(&mut bytes).expect("read the log");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// The process of Konsole in this desktop.
    fn konsole_process(&self) -> String {
        let scope = format!("kwin-mcp-{}.scope", self.session.trim_start_matches('s'));
        std::fs::read_dir("/proc")
            .expect("list processes")
            .flatten()
            .find(|process| {
                let text = |file: &str| {
                    std::fs::read_to_string(process.path().join(file)).unwrap_or_default()
                };
                text("comm").trim() == "konsole" && text("cgroup").contains(&scope)
            })
            .unwrap_or_else(|| panic!("no konsole in {scope}"))
            .file_name()
            .to_string_lossy()
            .into_owned()
    }
}

fn signal(process: &str, name: &str) {
    let sent = Command::new("kill")
        .args([format!("-{name}").as_str(), process])
        .status()
        .expect("run kill");
    assert!(sent.success(), "kill -{name} {process}");
}

/// Stops `process` for `hold` as soon as its Wayland log shows the next press of
/// Shift, so that Konsole alone handles the rest of the shortcut late.
fn hold_at_shift(process: &str, log: &str, hold: Duration) -> JoinHandle<bool> {
    let process = process.to_owned();
    let mut log = std::fs::File::open(log).expect("open Konsole's Wayland log");
    log.seek(SeekFrom::End(0)).expect("go to the log's end");
    std::thread::spawn(move || {
        let begin = Instant::now();
        let mut news = Vec::new();
        while begin.elapsed() < Duration::from_secs(20) {
            log.read_to_end(&mut news).expect("read the log");
            if String::from_utf8_lossy(&news)
                .lines()
                .any(|line| line.contains(".key(") && line.ends_with(", 42, 1)"))
            {
                signal(&process, "STOP");
                std::thread::sleep(hold);
                signal(&process, "CONT");
                return true;
            }
            std::thread::sleep(Duration::from_millis(3));
        }
        false
    })
}

/// Writes `text` beside the case's log, when it keeps files.
fn keep(name: &str, text: &str) {
    if let Some(directory) = std::env::var_os("KWIN_MCP_E2E_EVIDENCE") {
        std::fs::write(PathBuf::from(directory).join(name), text).expect("keep the log");
    }
}

#[derive(Default)]
struct Count {
    name: String,
    pastes: usize,
    dialogs: usize,
    missed: usize,
    missed_by_name: usize,
    no_dialog: usize,
    without_asking: usize,
    wrongly_named: usize,
    not_asked: usize,
    timeouts: usize,
    fields: std::collections::BTreeSet<String>,
}

impl Count {
    fn of(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            ..Self::default()
        }
    }

    /// Pastes `text`, compares the result with the windows, and clears the prompt.
    fn paste(&mut self, desktop: &mut Desktop, kind: &str, text: &str, held_ms: u64) {
        let asks = kind != "several lines";
        let logged = desktop.log_length();
        let held = (held_ms > 0).then(|| {
            hold_at_shift(
                &desktop.konsole_process(),
                &desktop.log,
                Duration::from_millis(held_ms),
            )
        });
        let begin = Instant::now();
        let pasted = desktop.tool("keyboard_paste", json!({"text":text}));
        let answered = begin.elapsed();
        let content = &pasted["result"]["structuredContent"];
        let method = content["delivery"]["method"].as_str().unwrap_or("none");
        let reported = method == "paste_dialog";
        let named = content["dialog"]["title"]
            .as_str()
            .is_some_and(|title| title.contains(DIALOG_TITLE));
        let watch = if asks { DIALOG_LATEST } else { NO_DIALOG_WATCH };
        let replied = Instant::now();
        if let Some(held) = held {
            assert!(held.join().expect("hold Konsole"), "Konsole was not held");
        }
        let mut opened = desktop.asks();
        while !opened && replied.elapsed() < watch {
            std::thread::sleep(Duration::from_millis(30));
            opened = desktop.asks();
        }
        let seen = replied.elapsed();
        let log = desktop.log_since(logged);
        let asked = log.contains(".receive(");
        // Qt asks twice, so one timeout is no lost paste yet.
        let timeouts = log.matches("timeout reading from pipe").count();
        self.pastes += 1;
        keep(&format!("{}-{:03}.wl", self.name, self.pastes), &log);
        self.not_asked += usize::from(!asked);
        self.timeouts += timeouts;
        self.dialogs += usize::from(opened);
        self.missed += usize::from(opened && !reported);
        self.missed_by_name += usize::from(opened && reported && !named);
        self.no_dialog += usize::from(asks && !opened);
        self.without_asking += usize::from(!asks);
        self.wrongly_named += usize::from(!opened && reported);
        if let Some(dialog) = content["dialog"].as_object() {
            self.fields.extend(dialog.keys().cloned());
        }
        println!(
            "paste {}\t{kind}\theld {held_ms} ms\tresult {method}\tafter {} ms\tclipboard asked for {asked}\tpipe timeouts {timeouts}\tdialog {}",
            self.pastes,
            answered.as_millis(),
            if opened {
                format!("seen {} ms after the result", seen.as_millis())
            } else {
                "none".to_owned()
            }
        );
        if method == "none" {
            println!("{pasted}");
        }
        if opened {
            desktop.key("Escape");
            desktop.until("the dialog stays open", |titles| {
                titles.iter().all(|title| !title.contains(DIALOG_TITLE))
            });
        } else {
            desktop.key("ctrl+c");
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    fn finish(&self) {
        let line = format!(
            "{}: {} pastes, {} dialogs, {} missed, {} reported without their title, {} texts without the dialog that was expected, {} pastes of several lines, {} dialogs reported that did not open, {} pastes without a request for the clipboard, {} timeouts of its pipe, fields of dialog: {:?}",
            self.name,
            self.pastes,
            self.dialogs,
            self.missed,
            self.missed_by_name,
            self.no_dialog,
            self.without_asking,
            self.wrongly_named,
            self.not_asked,
            self.timeouts,
            self.fields
        );
        println!("COUNT {line}");
        assert_eq!(self.dialogs, DIALOGS, "{line}");
        assert_eq!(
            (self.missed, self.missed_by_name, self.wrongly_named),
            (0, 0, 0),
            "{line}"
        );
    }
}

const CONTROL: &str = "echo ctl\u{1}char";
const LINES: &str = "echo one\necho two\necho three";

fn long() -> String {
    "word ".repeat(1800)
}

fn fresh_konsole(name: &str) {
    let mut desktop = Desktop::start(name);
    let mut count = Count::of(name);
    let long = long();
    for round in 0..DIALOGS / 2 {
        desktop.konsole();
        let process = desktop.konsole_process();
        // The first dialog of a Konsole is its slowest: each kind is it in turn.
        let mut texts = [
            ("control character", CONTROL),
            ("9,000 characters", long.as_str()),
        ];
        if round % 2 == 1 {
            texts.reverse();
        }
        for (kind, text) in texts {
            count.paste(&mut desktop, kind, text, 0);
        }
        if round % 2 == 0 {
            count.paste(&mut desktop, "several lines", LINES, 0);
        }
        signal(&process, "KILL");
        desktop.until("Konsole stays open", <[String]>::is_empty);
    }
    drop(desktop);
    count.finish();
}

fn late_konsole(name: &str) {
    let mut desktop = Desktop::start(name);
    desktop.konsole();
    let long = long();
    let mut count = Count::of(name);
    let mut late = LATE_MS.iter().copied().cycle();
    for pair in 0..DIALOGS / 2 {
        let mut texts = vec![
            ("control character", CONTROL),
            ("9,000 characters", long.as_str()),
        ];
        // The third text moves the holds on by one, so that each kind gets each hold.
        if pair % 4 == 0 {
            texts.push(("several lines", LINES));
        }
        for (kind, text) in texts {
            let held_ms = late.next().expect("a hold");
            count.paste(&mut desktop, kind, text, held_ms);
        }
    }
    drop(desktop);
    count.finish();
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Konsole, and input devices"]
fn fresh_konsole_1() {
    fresh_konsole("fresh-konsole-1");
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Konsole, and input devices"]
fn fresh_konsole_2() {
    fresh_konsole("fresh-konsole-2");
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Konsole, and input devices"]
fn late_konsole_1() {
    late_konsole("late-konsole-1");
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Konsole, and input devices"]
fn late_konsole_2() {
    late_konsole("late-konsole-2");
}
