#![allow(clippy::expect_used)]

//! What an idle desktop goes through when the host runs short of RAM (#1066):
//!   on_a_host_low_on_ram          the server pages it out before the job starts
//!   on_a_host_with_ram_to_spare   the same, because it has been idle for long
//!   when_the_ram_is_nearly_gone   the server freezes it as well, and the next request
//!       resumes it. The job starts 45 s after the last request, whether or not the
//!       desktop is in swap by then: one that is still being written is lost.
//!   when_the_ram_is_nearly_gone_and_the_desktop_is_in_swap   the same job, once the
//!       server is done writing
//!   when_ram_and_swap_are_gone_one_desktop_is_stopped   of three desktops the longest
//!       idle one that is big enough, with its reason; the one in use runs on
//!
//! In all but the last a Chrome tab holds hundreds of MiB and a half-written draft, and
//! the client goes quiet. Then a job outside the session needs more RAM than is free. A
//! watchdog that SIGKILLs every kwin-mcp process and session scope after 1 s of memory
//! stall in 2 s (`fixtures/stall_watchdog.c`) runs from the moment the client goes quiet
//! until the tab has been read back in full.
//!
//! A case takes nearly all the RAM there is, so it runs only on a small machine: a
//! virtual one with 2432 MiB of RAM, a swap disk and a systemd user session. Run it
//! there with KWIN_MCP_E2E_SERVER=<binary> <test exe> --ignored --nocapture
//! --test-threads=1. With the server from before #1066, KWIN_MCP_E2E_EXPECT=ended makes
//! the watchdog ending the desktop the passing result. KWIN_MCP_E2E_EVIDENCE=<dir>
//! keeps what each case measured.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

/// How long the client stays quiet before the job starts.
const QUIET: Duration = Duration::from_secs(45);
/// How long the server may take to write the idle desktop to swap.
const MOST_PAGE_OUT: Duration = Duration::from_secs(120);
const JOB_MIB_PER_SECOND: u64 = 400;
/// The job keeps its memory in use this long before the client comes back.
const HOLD: Duration = Duration::from_secs(10);
/// A machine with more RAM than this is somebody's, and is not to be put under pressure.
const LARGEST_MACHINE_MIB: u64 = 6 * 1024;
/// With less than this share of its RAM available a host is low, and the server makes
/// room with every idle desktop instead of the long idle ones.
const LOW_PERCENT: u64 = 25;
const DRAFT: &str = "a draft nobody saved";

struct Case {
    name: &'static str,
    tab_mib: u64,
    /// Seconds without a tool call after which a desktop counts as idle here.
    idle_seconds: u64,
    /// What the job needs on top of the RAM that is free with the tab open.
    extra_mib: u64,
    /// Whether that RAM is less than [`LOW_PERCENT`].
    host_is_low: bool,
    /// Whether the job leaves so little that the server has to freeze the desktop.
    frozen: bool,
    /// Whether the job waits until the server has written the desktop to swap, however
    /// long that takes.
    waits_for_swap: bool,
}

#[test]
#[ignore = "needs KDE, KWin, bubblewrap, pasta, Chrome, passwordless sudo and a machine short of RAM"]
fn on_a_host_low_on_ram() {
    idle_desktop_outlives_a_job(&Case {
        name: "low",
        tab_mib: 1200,
        idle_seconds: 15,
        extra_mib: 1000,
        host_is_low: true,
        frozen: false,
        waits_for_swap: false,
    });
}

#[test]
#[ignore = "needs KDE, KWin, bubblewrap, pasta, Chrome, passwordless sudo and a machine short of RAM"]
fn on_a_host_with_ram_to_spare() {
    idle_desktop_outlives_a_job(&Case {
        name: "spare",
        tab_mib: 700,
        idle_seconds: 1,
        extra_mib: 500,
        host_is_low: false,
        frozen: false,
        waits_for_swap: false,
    });
}

#[test]
#[ignore = "needs KDE, KWin, bubblewrap, pasta, Chrome, passwordless sudo and a machine short of RAM"]
fn when_the_ram_is_nearly_gone() {
    idle_desktop_outlives_a_job(&Case {
        name: "frozen",
        tab_mib: 1200,
        idle_seconds: 15,
        extra_mib: 1300,
        host_is_low: true,
        frozen: true,
        waits_for_swap: false,
    });
}

#[test]
#[ignore = "needs KDE, KWin, bubblewrap, pasta, Chrome, passwordless sudo and a machine short of RAM"]
fn when_the_ram_is_nearly_gone_and_the_desktop_is_in_swap() {
    idle_desktop_outlives_a_job(&Case {
        name: "in-swap",
        tab_mib: 1200,
        idle_seconds: 15,
        extra_mib: 1300,
        host_is_low: true,
        frozen: true,
        waits_for_swap: true,
    });
}

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Client {
    /// A server that counts a desktop as idle after `idle_seconds`, if it knows how to,
    /// and logs to `evidence`.
    fn start(home: &Path, evidence: &Path, idle_seconds: u64) -> Self {
        let server = server_program();
        let help = Command::new(&server)
            .arg("--help")
            .output()
            .expect("run --help");
        let reclaims = String::from_utf8_lossy(&help.stdout).contains("--idle-reclaim");
        let mut command = Command::new(&server);
        command.arg("--autoclean");
        if reclaims {
            command.args(["--idle-reclaim", &idle_seconds.to_string()]);
        }
        let log = std::fs::File::create(evidence.join("server.log"));
        let mut child = command
            .env("HOME", home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log.expect("create the server log"))
            .spawn()
            .expect("spawn kwin-mcp");
        let mut client = Self {
            stdin: child.stdin.take().expect("server stdin"),
            stdout: BufReader::new(child.stdout.take().expect("server stdout")),
            child,
            next_id: 0,
        };
        client
            .request(
                "initialize",
                json!({"protocolVersion":"2025-06-18", "capabilities":{},
                    "clientInfo":{"name":"memory-pressure-e2e","version":"1"}}),
            )
            .expect("initialize");
        writeln!(
            client.stdin,
            "{}",
            json!({"jsonrpc":"2.0", "method":"notifications/initialized"})
        )
        .expect("send initialized");
        client
    }

    /// A desktop, and its shared directory on the host.
    fn desktop(&mut self) -> (String, String) {
        let started = self
            .tool("session_start", json!({"width":1280, "height":720}))
            .expect("session_start");
        let field = |name: &str| {
            started["result"]["structuredContent"][name]
                .as_str()
                .unwrap_or_else(|| panic!("{started}"))
                .to_owned()
        };
        (field("session_id"), field("host_shared_dir"))
    }

    /// A desktop with a Chrome tab that holds `mib` MiB and a draft. Returns its session
    /// and the sum of what the tab holds.
    fn desktop_with_tab(&mut self, mib: u64) -> (String, String) {
        let (session, workdir) = self.desktop();
        std::fs::write(format!("{workdir}/tab.html"), page(mib)).expect("write the page");
        let launched = self
            .tool(
                "launch_app",
                json!({"session_id":session, "window_timeout_seconds":60,
                    "command":format!("google-chrome-stable --user-data-dir={workdir}/profile file://{workdir}/tab.html")}),
            )
            .expect("launch_app");
        assert!(launched["error"].is_null(), "{launched}");
        let filled = Instant::now() + Duration::from_secs(60);
        loop {
            let read = self
                .eval(
                    &session,
                    &format!(
                        "document.querySelector('#draft').value = '{DRAFT}'; document.title + ' ' + document.body.dataset.loaded"
                    ),
                )
                .expect("the server while the tab fills");
            let text = read["result"].to_string();
            if let Some(sum) = text.split("filled ").nth(1) {
                let sum: String = sum.chars().take_while(char::is_ascii_digit).collect();
                assert!(!sum.is_empty(), "the tab reported no sum: {read}");
                return (session, sum);
            }
            assert!(Instant::now() < filled, "the tab never filled: {read}");
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// The reply, or None once the server is gone.
    fn request(&mut self, method: &str, params: Value) -> Option<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        writeln!(self.stdin, "{message}").ok()?;
        self.stdin.flush().ok()?;
        loop {
            let mut line = String::new();
            if self.stdout.read_line(&mut line).ok()? == 0 {
                return None;
            }
            if let Ok(message) = serde_json::from_str::<Value>(&line)
                && message["id"] == id
            {
                return Some(message);
            }
        }
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Option<Value> {
        self.request("tools/call", json!({"name":name, "arguments":arguments}))
    }

    /// The desktop's session_list record.
    fn record(&mut self, session: &str) -> Option<Value> {
        let listed = self.tool("session_list", json!({}))?;
        listed["result"]["structuredContent"]["sessions"]
            .as_array()?
            .iter()
            .find(|record| record["session_id"] == session)
            .cloned()
    }

    fn eval(&mut self, session: &str, expression: &str) -> Option<Value> {
        self.tool(
            "browser_eval",
            json!({"session_id":session, "expression":expression}),
        )
    }
}

/// Ends with the test, whatever the test's result.
struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn host_memory(field: &str) -> u64 {
    let info = std::fs::read_to_string("/proc/meminfo").expect("read /proc/meminfo");
    info.lines()
        .find_map(|line| line.strip_prefix(field)?.strip_prefix(':'))
        .and_then(|value| value.split_whitespace().next()?.parse::<u64>().ok())
        .expect("a /proc/meminfo field")
        / 1024
}

fn host_state() -> Value {
    json!({
        "available_mib": host_memory("MemAvailable"),
        "swap_free_mib": host_memory("SwapFree"),
        "pressure": std::fs::read_to_string("/proc/pressure/memory").unwrap_or_default(),
    })
}

fn compiled(name: &str, directory: &Path) -> PathBuf {
    let binary = directory.join(name);
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.c"));
    let status = Command::new("cc")
        .args(["-O2", "-o"])
        .arg(&binary)
        .arg(source)
        .status()
        .expect("run cc");
    assert!(status.success(), "cc {name}: {status}");
    binary
}

/// Fills `mib` MiB with data that does not compress, and adds it up again on request.
fn page(mib: u64) -> String {
    format!(
        r#"<!doctype html><title>filling</title><input id="draft" autofocus>
<script>
const words = new Uint32Array({mib} * 1048576 / 4);
let word = 2463534242;
for (let i = 0; i < words.length; i++) {{
  word ^= word << 13; word ^= word >>> 17; word ^= word << 5;
  words[i] = word;
}}
function total() {{
  let sum = 0;
  for (let i = 0; i < words.length; i++) sum = (sum + words[i]) >>> 0;
  return String(sum);
}}
document.body.dataset.loaded = total();
document.addEventListener('recount', () => setTimeout(() => {{ document.body.dataset.recounted = total(); }}));
document.title = 'filled';
</script>"#
    )
}

fn server_program() -> PathBuf {
    std::env::var_os("KWIN_MCP_E2E_SERVER").map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_kwin-mcp")),
        PathBuf::from,
    )
}

/// Starts `memory_load`, with its output to read.
fn start_load(program: &Path, mib: &str) -> (Running, BufReader<ChildStdout>) {
    let mut load = Command::new(program)
        .args([mib, &JOB_MIB_PER_SECOND.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start the job");
    let output = BufReader::new(load.stdout.take().expect("job output"));
    (Running(load), output)
}

/// The private HOME of the case `name`, and the directory for what it measures. Refuses a
/// machine that somebody could be using.
fn prepare(name: &str) -> (PathBuf, PathBuf) {
    let ram = host_memory("MemTotal");
    assert!(
        ram < LARGEST_MACHINE_MIB,
        "this machine has {ram} MiB of RAM; the test takes nearly all there is, so it runs only on one with less than {LARGEST_MACHINE_MIB} MiB, such as a virtual machine"
    );
    let home = PathBuf::from(format!(
        "/var/tmp/kwin-mcp-1066-{name}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(home.join(".cache")).expect("create private HOME");
    std::fs::create_dir_all(home.join(".config")).expect("create private config home");
    let evidence = std::env::var_os("KWIN_MCP_E2E_EVIDENCE")
        .map_or(home.clone(), |kept| PathBuf::from(kept).join(name));
    std::fs::create_dir_all(&evidence).expect("create the evidence directory");
    (home, evidence)
}

fn idle_desktop_outlives_a_job(case: &Case) {
    let (home, evidence) = prepare(case.name);
    let expect_ended = std::env::var("KWIN_MCP_E2E_EXPECT").is_ok_and(|value| value == "ended");
    let watchdog = compiled("stall_watchdog", &home);
    let job = compiled("memory_load", &home);

    let mut client = Client::start(&home, &evidence, case.idle_seconds);
    let (session, loaded) = client.desktop_with_tab(case.tab_mib);

    let before = client.record(&session).expect("the running desktop");
    let host_before = host_state();
    let (open, ram) = (host_memory("MemAvailable"), host_memory("MemTotal"));
    assert!(
        (open * 100 < ram * LOW_PERCENT) == case.host_is_low,
        "{open} of {ram} MiB of RAM are available with the tab open: this case needs a machine of another size"
    );
    // Armed before the server makes room, which must not cause a stall of its own.
    let watchdog_log = evidence.join("watchdog.log");
    let _watchdog = Running(
        Command::new("sudo")
            .arg("-n")
            .arg("timeout")
            .arg("360")
            .arg(&watchdog)
            .arg(&watchdog_log)
            .stdin(Stdio::piped())
            .spawn()
            .expect("start the watchdog"),
    );
    let gone_quiet = Instant::now();
    let quiet = loop {
        std::thread::sleep(Duration::from_secs(1));
        let record = client.record(&session).expect("the idle desktop");
        let saver = &record["memory_saver"];
        let in_swap = saver["paged_out_bytes"].is_u64() && saver["frozen"] == false;
        if gone_quiet.elapsed() >= QUIET && (in_swap || expect_ended || !case.waits_for_swap) {
            break record;
        }
        assert!(
            gone_quiet.elapsed() < MOST_PAGE_OUT,
            "the server did not finish writing the desktop to swap: {record}"
        );
    };
    let quiet_for = gone_quiet.elapsed();
    let host_quiet = host_state();

    // What the job needs is the same for either server: the RAM that was free while
    // the tab was in use, and part of what the tab holds.
    let job_mib = host_before["available_mib"].as_u64().expect("available") + case.extra_mib;
    let (load, mut output) = start_load(&job, &job_mib.to_string());
    let mut held = String::new();
    output.read_line(&mut held).expect("read the job's output");
    std::thread::sleep(HOLD);
    let host_held = host_state();
    let during = client.record(&session);
    let asked = Instant::now();
    let resumed = client.eval(&session, "document.querySelector('#draft').value");
    let resumed_in = asked.elapsed();
    drop(load);
    // Reading 1.2 GB back from swap takes longer than browser_eval waits for a page.
    let mut recounted = client.eval(
        &session,
        "document.dispatchEvent(new Event('recount')); 'counting'",
    );
    let counted = Instant::now() + Duration::from_secs(90);
    while recounted.is_some() && Instant::now() < counted {
        std::thread::sleep(Duration::from_secs(1));
        recounted = client.eval(&session, "document.body.dataset.recounted || 'counting'");
        if recounted.as_ref().is_some_and(|reply| {
            reply["error"].is_null() && !reply.to_string().contains("counting")
        }) {
            break;
        }
    }
    let after = client.record(&session);
    let watched = std::fs::read_to_string(&watchdog_log).expect("read the watchdog's log");
    let measured = json!({
        "server": server_program(), "quiet_seconds": quiet_for.as_secs(), "job_mib": job_mib, "job": held.trim(), "tab_mib": case.tab_mib,
        "host": {"before": host_before, "quiet": host_quiet, "held": host_held},
        "desktop": {"before": before, "quiet": quiet, "during": during, "after": after},
        "resumed": resumed, "resumed_in_ms": u64::try_from(resumed_in.as_millis()).expect("milliseconds"),
        "loaded": loaded, "recounted": recounted, "watchdog": watched,
    });
    std::fs::write(
        evidence.join("measured.json"),
        serde_json::to_string_pretty(&measured).expect("format the measurements"),
    )
    .expect("write the measurements");
    println!("{measured:#}");
    let _ = client.tool("session_stop", json!({"session_id":session}));
    let _ = client.child.kill();
    let _ = client.child.wait();
    let _ = std::fs::remove_dir_all(&home);

    assert!(watched.starts_with("armed"), "{watched}");
    assert!(held.starts_with("held"), "the job ended early: {held}");
    if expect_ended {
        assert!(watched.contains("stall: killed"), "{watched}");
        assert!(during.is_none_or(|record| record["status"] != "running"));
        assert!(resumed.is_none_or(|reply| !reply["error"].is_null()));
        return;
    }
    assert!(
        !watched.contains("stall: killed"),
        "the watchdog ended the desktop: {watched}"
    );
    if case.frozen {
        let during = during.expect("the desktop during the job");
        assert_eq!(during["memory_saver"]["frozen"], true, "{during}");
    }
    let after = after.expect("the desktop after the stall");
    assert_eq!(after["status"], "running", "{after}");
    assert_eq!(after["sandbox_pid"], before["sandbox_pid"], "{after}");
    let resumed = resumed.expect("a reply to the first request");
    assert!(resumed["result"].to_string().contains(DRAFT), "{resumed}");
    let recounted = recounted.expect("a reply to the recount");
    assert!(
        recounted["result"].to_string().contains(&loaded),
        "the tab's memory changed: {loaded} became {recounted}"
    );
}

/// The last resort. No watchdog runs here: this server decides alone.
#[test]
#[ignore = "needs KDE, KWin, bubblewrap, pasta, Chrome, passwordless sudo and a machine short of RAM"]
fn when_ram_and_swap_are_gone_one_desktop_is_stopped() {
    let (home, evidence) = prepare("stopped");
    let job = compiled("memory_load", &home);
    let mut client = Client::start(&home, &evidence, 15);
    // Both hold far more than the host is short of, so the longer idle one is enough.
    let (longest, _) = client.desktop_with_tab(1);
    let (bigger, _) = client.desktop_with_tab(300);
    let (used, _) = client.desktop();
    let names = [(&longest, "longest"), (&bigger, "bigger"), (&used, "used")];

    let (mut load, _output) = start_load(&job, "all");
    let started = Instant::now();
    let mut stopped_after = None;
    let mut seen = Vec::new();
    // Filling the swap takes minutes on a slow disk.
    // Twice as long as the server waits between two stops, once the first has been seen.
    while stopped_after.map_or(
        started.elapsed() < Duration::from_secs(300),
        |at: Instant| at.elapsed() < Duration::from_secs(60),
    ) {
        let answer = client
            .tool("window_list", json!({"session_id":used}))
            .expect("the server");
        assert!(answer["error"].is_null(), "the desktop in use: {answer}");
        let states: Vec<String> = names
            .iter()
            .map(|(session, name)| {
                let record = client.record(session).expect("a record of each desktop");
                format!("{name} {}", record["status"])
            })
            .collect();
        if states.iter().any(|state| state.contains("dead")) && stopped_after.is_none() {
            stopped_after = Some(Instant::now());
        }
        if seen.last() != Some(&states) {
            seen.push(states);
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    let job_runs = matches!(load.0.try_wait(), Ok(None));
    let dead = client.record(&longest).expect("the longest idle desktop");
    let refused = client
        .tool("window_list", json!({"session_id":longest}))
        .expect("an answer for the stopped desktop");
    let kept = client
        .tool("window_list", json!({"session_id":bigger}))
        .expect("an answer for the bigger desktop");
    let host = host_state();
    drop(load);
    let history =
        std::fs::read_to_string(home.join(".local/state/kwin-mcp/session-lifecycle-v2.jsonl"))
            .unwrap_or_default();
    let measured = json!({
        "server": server_program(), "seen": seen, "job_runs": job_runs, "host": host,
        "dead": dead, "refused": refused, "kept": kept, "history": history,
    });
    std::fs::write(
        evidence.join("measured.json"),
        serde_json::to_string_pretty(&measured).expect("format the measurements"),
    )
    .expect("write the measurements");
    println!("{measured:#}");
    let _ = client.child.kill();
    let _ = client.child.wait();

    let running = r#"longest "running", bigger "running", used "running""#;
    let stopped = r#"longest "dead", bigger "running", used "running""#;
    let seen: Vec<String> = seen.iter().map(|states| states.join(", ")).collect();
    assert_eq!(seen, [running, stopped]);
    assert!(
        job_runs,
        "the kernel ended the job, so the shortage was over"
    );
    let error = &refused["error"];
    assert_eq!(
        error["data"]["reason"], "host_memory_exhausted",
        "{refused}"
    );
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("out of both for")),
        "{refused}"
    );
    assert!(kept["error"].is_null(), "{kept}");
    assert!(
        history
            .lines()
            .any(|line| { line.contains(&longest) && line.contains("host_memory_exhausted") }),
        "the history does not say why the desktop ended: {history}"
    );
}
