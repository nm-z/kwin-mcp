#![allow(clippy::expect_used)]

//! `keyboard_paste` reads the focused field before and after the paste, so a
//! paste that landed is `verified` and one that cannot be confirmed is not. The
//! tool used to report every paste as unverified, which made "acknowledged but
//! the editor stayed empty" indistinguishable from success.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

struct Wire {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Wire {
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

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name":name, "arguments":arguments}))
    }
}

/// Starts a server with a private HOME (`KWIN_MCP_E2E_SERVER`, else the one of
/// this build) and a session. Returns the session's ID and shared directory.
fn start(home: &Path) -> (Child, Wire, String, String) {
    std::fs::create_dir_all(home.join(".cache")).expect("create private HOME");
    let program = std::env::var_os("KWIN_MCP_E2E_SERVER").map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_kwin-mcp")),
        PathBuf::from,
    );
    let mut child = Command::new(program)
        .args(["--autoclean", "--no-viewer"])
        .env("HOME", home)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(home.join("server.log")).expect("server log"))
        .spawn()
        .expect("spawn kwin-mcp");
    let mut wire = Wire {
        stdin: child.stdin.take().expect("server stdin"),
        stdout: BufReader::new(child.stdout.take().expect("server stdout")),
        next_id: 0,
    };
    let reply = wire.request(
        "initialize",
        json!({
            "protocolVersion":"2025-06-18", "capabilities":{},
            "clientInfo":{"name":"paste-verification-e2e","version":"1"}
        }),
    );
    assert!(reply["result"].is_object(), "{reply}");
    wire.send(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
    let started = wire.tool("session_start", json!({"width":1280, "height":720}));
    let session = started["result"]["structuredContent"]["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let workdir = started["result"]["structuredContent"]["host_shared_dir"]
        .as_str()
        .expect("workdir")
        .to_owned();
    (child, wire, session, workdir)
}

/// Opens `page` in Chrome in the session.
fn open(wire: &mut Wire, session: &str, workdir: &str, page: &str) {
    let file = format!("{workdir}/page.html");
    std::fs::write(&file, page).expect("write page");
    let launched = wire.tool(
        "launch_app",
        json!({"session_id":session,
            "command":format!("google-chrome-stable file://{file}"),
            "window_timeout_seconds":40}),
    );
    assert!(launched["error"].is_null(), "{launched}");
    std::thread::sleep(Duration::from_secs(4));
}

/// Clicks into the field at the top of the page, as a user does. A browser that
/// was just started can still have the focus in its address bar.
fn click_field(wire: &mut Wire, session: &str) {
    wire.tool(
        "mouse_click",
        json!({"session_id":session, "x":300, "y":300}),
    );
    std::thread::sleep(Duration::from_millis(500));
}

/// How often the server read the field to check its last paste, and the calls to
/// the application the last read took. Both are the same on a busy machine.
fn field_reads(home: &Path) -> (usize, usize) {
    let log = std::fs::read_to_string(home.join("server.log")).expect("server log");
    let line = log
        .lines()
        .rfind(|line| line.starts_with("keyboard_paste:"))
        .unwrap_or_default();
    println!("{line}");
    let before = |unit: &str| {
        line.split(unit)
            .next()
            .filter(|start| *start != line)
            .and_then(|start| start.rsplit(' ').next())
            .and_then(|number| number.parse().ok())
            .unwrap_or_else(|| panic!("the server's log does not count {unit}: {line:?}"))
    };
    (before(" times"), before(" calls"))
}

/// Pastes `text` and returns the delivery and how long the call took, which is
/// printed and never a condition.
fn paste(wire: &mut Wire, session: &str, text: &str) -> (Value, Duration) {
    let began = Instant::now();
    let pasted = wire.tool("keyboard_paste", json!({"session_id":session, "text":text}));
    let took = began.elapsed();
    let delivery = pasted["result"]["structuredContent"]["delivery"].clone();
    assert!(delivery.is_object(), "{pasted}");
    println!(
        "{} characters in {took:?}: {} {} {}",
        text.chars().count(),
        delivery["status"],
        delivery["method"],
        delivery["warning"]
    );
    (delivery, took)
}

/// An editor with `lines` paragraphs and the caret at its end.
fn editor(lines: usize) -> String {
    format!(
        "<html><body><div id=box contenteditable=true style=\"height:500px;overflow:auto\"></div><script>\
         for (let i = 0; i < {lines}; i++) {{\
           const p = document.createElement('p');\
           p.textContent = 'Line ' + i + ' of a long message, all of it kept.';\
           box.append(p);\
         }}\
         box.focus();\
         getSelection().collapse(box.lastChild.firstChild, box.lastChild.textContent.length);\
         </script></body></html>"
    )
}

/// Numbered lines of 39 characters, line break included, and an empty one after
/// every fifth.
fn numbered(lines: usize) -> String {
    (1..=lines)
        .map(|line| {
            let end = if line % 5 == 0 { "\n\n" } else { "\n" };
            format!("Line {line:06}: every one, in this order.{end}")
        })
        .collect()
}

/// An editor of a chat page: it takes the paste itself and makes a paragraph of
/// each line, with a break in an empty one.
const PARAGRAPHS: &str = "<div id=box contenteditable=true style=\"width:900px;height:500px;overflow:auto\"><p><br></p></div>\
    <script>document.getElementById('box').addEventListener('paste', event => { \
    event.preventDefault(); \
    const box = event.currentTarget; \
    box.replaceChildren(...event.clipboardData.getData('text/plain').split('\\n').map(line => { \
        const p = document.createElement('p'); \
        p.append(line || document.createElement('br')); \
        return p; })); \
    getSelection().collapse(box.lastChild, 0); });</script>";

/// What the page itself says about its box: how many lines it holds, and the
/// first one that is not where it belongs (-1 for none).
const LINES: &str = "(() => { \
    const box = document.getElementById('box'); \
    const lines = (box.value ?? box.innerText).split('\\n').filter(line => line); \
    const wrong = lines.findIndex((line, at) => \
        line !== 'Line ' + String(at + 1).padStart(6, '0') + ': every one, in this order.'); \
    return JSON.stringify([lines.length, wrong]); })()";

/// #1077: one paste of 100, 10,000 and 100,000 characters into a plain field,
/// into a rich-text box and into the editor of a chat page. The page holds every line in order, the paste is
/// verified, and one check of a rich-text box asks for each line about once.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn a_paste_of_any_size_arrives_whole_and_is_verified_without_a_wait() {
    let home = std::env::temp_dir().join(format!("kwin-mcp-paste-sizes-{}", std::process::id()));
    let (mut child, mut wire, session, workdir) = start(&home);
    let mut wrong = Vec::new();
    for field in [
        "<textarea id=box style=\"width:900px;height:500px\"></textarea>",
        "<div id=box contenteditable=true style=\"width:900px;height:500px;overflow:auto\"></div>",
        PARAGRAPHS,
    ] {
        for lines in [3, 257, 2565] {
            let page = format!(
                "<html><body>{field}<script>document.getElementById('box').focus()</script></body></html>"
            );
            open(&mut wire, &session, &workdir, &page);
            click_field(&mut wire, &session);
            let (delivery, took) = paste(&mut wire, &session, &numbered(lines));
            let held = wire.tool(
                "browser_eval",
                json!({"session_id":session, "expression":LINES}),
            );
            println!("the page holds {}", held["result"]["structuredContent"]);
            let kept = held.to_string().contains(&format!("[{lines},-1]"));
            let (_, calls) = field_reads(&home);
            if !kept || delivery["status"] != "verified" || calls > 3 * lines + 20 {
                wrong.push(format!(
                    "{lines} lines into {}: whole {kept}, {}, {calls} calls, {took:?}",
                    field.split_whitespace().next().unwrap_or_default(),
                    delivery["status"]
                ));
            }
        }
    }
    // A caller that checks for itself does not wait for a check.
    let page = format!(
        "<html><body>{PARAGRAPHS}<script>document.getElementById('box').focus()</script></body></html>"
    );
    open(&mut wire, &session, &workdir, &page);
    let began = Instant::now();
    let unchecked = wire.tool(
        "keyboard_paste",
        json!({"session_id":session, "text":numbered(257), "verify":false}),
    );
    let took = began.elapsed();
    println!("without a check in {took:?}: {unchecked}");
    let mut held = Value::Null;
    for _ in 0..60 {
        held = wire.tool(
            "browser_eval",
            json!({"session_id":session, "expression":LINES}),
        );
        if held.to_string().contains("[257,-1]") {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    if field_reads(&home).0 != 0
        || unchecked["result"]["structuredContent"]["application_text"] != "unverified"
        || !held.to_string().contains("[257,-1]")
    {
        wrong.push(format!("verify=false took {took:?}: {unchecked} {held}"));
    }
    let _ = wire.tool("session_stop", json!({"session_id":session}));
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&home);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// #1077: a message box that holds a long message is read before and after a
/// paste like a short one, and one too large for that costs no waiting.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn a_paste_into_a_long_rich_text_box_is_verified_without_a_wait() {
    let home = std::env::temp_dir().join(format!("kwin-mcp-paste-long-{}", std::process::id()));
    let (mut child, mut wire, session, workdir) = start(&home);
    // About 42,000 characters in 1,000 paragraphs, 2,000 elements.
    open(&mut wire, &session, &workdir, &editor(1000));
    let piece = "One piece of a message. ".repeat(125);
    let (first, _) = paste(&mut wire, &session, &piece);
    let first_calls = field_reads(&home).1;
    let (second, _) = paste(&mut wire, &session, &piece);
    let second_calls = field_reads(&home).1;
    let many_lines = "A line of the piece.\n".repeat(140);
    let (many, _) = paste(&mut wire, &session, &many_lines);
    let many_calls = field_reads(&home).1;
    // More elements than are read.
    open(&mut wire, &session, &workdir, &editor(21_000));
    let (huge, _) = paste(&mut wire, &session, &piece);
    let huge_reads = field_reads(&home).0;
    let _ = wire.tool("session_stop", json!({"session_id":session}));
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&home);

    for (delivery, calls) in [
        (&first, first_calls),
        (&second, second_calls),
        (&many, many_calls),
    ] {
        assert_eq!(delivery["status"], "verified", "{delivery}");
        // 1,000 paragraphs, and at most 140 more of the last paste.
        assert!(calls <= 3 * 1140 + 20, "{calls} calls: {delivery}");
    }
    assert_ne!(huge["status"], "verified", "{huge}");
    assert!(huge_reads <= 1, "read {huge_reads} times: {huge}");
    assert!(
        huge["warning"]
            .as_str()
            .is_some_and(|warning| !warning.is_empty()),
        "the result does not say why: {huge}"
    );
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn a_paste_that_landed_is_verified_and_one_into_a_non_field_is_not() {
    let home = std::env::temp_dir().join(format!("kwin-mcp-paste-verify-{}", std::process::id()));
    let (mut child, mut wire, session, workdir) = start(&home);
    open(
        &mut wire,
        &session,
        &workdir,
        "<html><body style=\"font-size:22px\">\
         <div contenteditable=true style=\"border:2px solid #36c;width:600px;height:80px;margin:10px\">A: </div>\
         <p style=\"margin:10px\">not a field, just text</p></body></html>",
    );

    // Into the editable div: the text appears, so the paste is verified.
    wire.tool(
        "mouse_click",
        json!({"session_id":session, "x":200, "y":135}),
    );
    std::thread::sleep(std::time::Duration::from_millis(500));
    let landed = wire.tool(
        "keyboard_paste",
        json!({"session_id":session, "text":"PASTED-TEXT-123"}),
    );
    // With focus on page text that is not a field nothing can be confirmed.
    wire.tool(
        "mouse_click",
        json!({"session_id":session, "x":100, "y":230}),
    );
    std::thread::sleep(std::time::Duration::from_millis(500));
    let missed = wire.tool(
        "keyboard_paste",
        json!({"session_id":session, "text":"SECOND-PASTE-456"}),
    );
    let _ = wire.tool("session_stop", json!({"session_id":session}));
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&home);

    assert_eq!(
        landed["result"]["structuredContent"]["delivery"]["status"], "verified",
        "{landed}"
    );
    assert_eq!(
        landed["result"]["structuredContent"]["application_text"], "verified",
        "{landed}"
    );
    assert_ne!(
        missed["result"]["structuredContent"]["delivery"]["status"], "verified",
        "a paste with no field focused was reported verified: {missed}"
    );
}
