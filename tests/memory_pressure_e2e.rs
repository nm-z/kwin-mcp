#![allow(clippy::expect_used)]

//! An idle desktop outlives a memory stall it did not cause (#1066):
//!   on_a_host_low_on_ram          the server pages it out before the job starts
//!   on_a_host_with_ram_to_spare   the same, because it has been idle for long
//!   when_the_ram_is_nearly_gone   the server freezes it as well, and the next
//!       request resumes it
//!
//! A Chrome tab holds hundreds of MiB and a half-written draft, and the client goes
//! quiet. Then a job outside the session needs more RAM than is free. A watchdog that
//! SIGKILLs every kwin-mcp process and session scope after 1 s of memory stall in 2 s
//! (`fixtures/stall_watchdog.c`) runs from the moment the client goes quiet until the
//! tab has been read back in full.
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
    });
}

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Client {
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

fn idle_desktop_outlives_a_job(case: &Case) {
    let ram = host_memory("MemTotal");
    assert!(
        ram < LARGEST_MACHINE_MIB,
        "this machine has {ram} MiB of RAM; the test takes nearly all there is, so it runs only on one with less than {LARGEST_MACHINE_MIB} MiB, such as a virtual machine"
    );
    let expect_ended = std::env::var("KWIN_MCP_E2E_EXPECT").is_ok_and(|value| value == "ended");
    let home = PathBuf::from(format!(
        "/var/tmp/kwin-mcp-1066-{}-{}",
        case.name,
        std::process::id()
    ));
    std::fs::create_dir_all(home.join(".cache")).expect("create private HOME");
    std::fs::create_dir_all(home.join(".config")).expect("create private config home");
    let evidence = std::env::var_os("KWIN_MCP_E2E_EVIDENCE")
        .map_or(home.clone(), |kept| PathBuf::from(kept).join(case.name));
    std::fs::create_dir_all(&evidence).expect("create the evidence directory");
    let watchdog = compiled("stall_watchdog", &home);
    let job = compiled("memory_load", &home);

    let server = std::env::var_os("KWIN_MCP_E2E_SERVER")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_kwin-mcp")));
    let help = Command::new(&server)
        .arg("--help")
        .output()
        .expect("run --help");
    let reclaims = String::from_utf8_lossy(&help.stdout).contains("--idle-reclaim");
    let mut command = Command::new(&server);
    command.arg("--autoclean");
    if reclaims {
        command.args(["--idle-reclaim", &case.idle_seconds.to_string()]);
    }
    let mut child = command
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(evidence.join("server.log")).expect("create the server log"))
        .spawn()
        .expect("spawn kwin-mcp");
    let mut client = Client {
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

    let started = client
        .tool("session_start", json!({"width":1280, "height":720}))
        .expect("session_start");
    let content = &started["result"]["structuredContent"];
    let session = content["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{started}"))
        .to_owned();
    let workdir = content["host_shared_dir"]
        .as_str()
        .expect("host_shared_dir");
    std::fs::write(format!("{workdir}/tab.html"), page(case.tab_mib)).expect("write the page");
    let launched = client
        .tool(
            "launch_app",
            json!({"session_id":session, "window_timeout_seconds":60,
                "command":format!("google-chrome-stable --user-data-dir={workdir}/profile file://{workdir}/tab.html")}),
        )
        .expect("launch_app");
    assert!(launched["error"].is_null(), "{launched}");
    let filled = Instant::now() + Duration::from_secs(60);
    let loaded = loop {
        let read = client
            .eval(
                &session,
                &format!(
                    "document.querySelector('#draft').value = '{DRAFT}'; document.title + ' ' + document.body.dataset.loaded"
                ),
            )
            .expect("the server while the tab fills");
        let text = read["result"].to_string();
        if let Some(sum) = text.split("filled ").nth(1) {
            break sum
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>();
        }
        assert!(Instant::now() < filled, "the tab never filled: {read}");
        std::thread::sleep(Duration::from_millis(500));
    };
    assert!(!loaded.is_empty(), "the tab reported no sum");

    let before = client.record(&session).expect("the running desktop");
    let host_before = host_state();
    let open = host_memory("MemAvailable");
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
            .arg("240")
            .arg(&watchdog)
            .arg(&watchdog_log)
            .stdin(Stdio::piped())
            .spawn()
            .expect("start the watchdog"),
    );
    std::thread::sleep(QUIET);
    let quiet = client.record(&session).expect("the idle desktop");
    let host_quiet = host_state();

    // What the job needs is the same for either server: the RAM that was free while
    // the tab was in use, and part of what the tab holds.
    let job_mib = host_before["available_mib"].as_u64().expect("available") + case.extra_mib;
    let mut load = Running(
        Command::new(&job)
            .args([job_mib.to_string(), JOB_MIB_PER_SECOND.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the job"),
    );
    let mut held = String::new();
    BufReader::new(load.0.stdout.take().expect("job output"))
        .read_line(&mut held)
        .expect("read the job's output");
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
        "server": server, "job_mib": job_mib, "job": held.trim(), "tab_mib": case.tab_mib,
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
