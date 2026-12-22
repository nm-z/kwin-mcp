#![allow(clippy::expect_used)]

//! The tab a browser window shows is found when its title holds characters that
//! KWin's caption lacks (#1068). The caption of a Wayland window lacks a U+FEFF the
//! title starts with; that of an X11 window lacks every control, format, private
//! use and unassigned character. Chrome joins the lines of a title, and a caption
//! ends at a NUL; the title of a PDF can hold both.
//!   a_pdf_is_read_whatever_invisible_characters_its_title_has
//!   an_x11_window_shows_its_pdf_whatever_invisible_characters_its_title_has
//!   a_pdf_is_read_whatever_the_length_of_its_title (#1072)
//!   the_showing_tab_is_read_beside_a_tab_with_the_same_caption
//!   two_windows_with_one_caption_stay_ambiguous
//!   the_address_bar_is_found_under_a_title_that_starts_with_a_byte_order_mark
//!
//! The pages and their titles are made up and served from 127.0.0.1. Run a case with
//! `systemd-run --user --quiet --wait --pipe --collect --same-dir
//! --setenv=KWIN_MCP_E2E_SERVER=<binary> <test exe> --ignored --test-threads=1 NAME`;
//! without KWIN_MCP_E2E_SERVER the binary built with the test is used.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

const TITLE: &str = "Alpha report";

/// A title as the UTF-16 code units a PDF and a page's URL carry, in hex.
fn units(title: &str) -> String {
    title
        .encode_utf16()
        .map(|unit| format!("{unit:04X}"))
        .collect()
}

/// A PDF of one empty page whose title is `units`.
fn pdf(units: &str) -> String {
    let mut file = String::from("%PDF-1.7\n");
    let mut offsets = Vec::new();
    for body in [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] >>".to_owned(),
        format!("<< /Title <FEFF{units}> >>"),
    ] {
        offsets.push(file.len());
        file.push_str(&format!("{} 0 obj\n{body}\nendobj\n", offsets.len()));
    }
    let table = file.len();
    let entries = offsets.len() + 1;
    file.push_str(&format!("xref\n0 {entries}\n0000000000 65535 f \n"));
    for offset in offsets {
        file.push_str(&format!("{offset:010} 00000 n \n"));
    }
    file.push_str(&format!(
        "trailer\n<< /Size {entries} /Root 1 0 R /Info 4 0 R >>\nstartxref\n{table}\n%%EOF\n"
    ));
    file
}

/// Serves `/pdf?UNITS` and `/html?UNITS` until the test process ends.
fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("fixture listener");
    let address = listener.local_addr().expect("fixture address");
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            std::thread::spawn(move || respond(stream));
        }
    });
    format!("http://{address}")
}

fn respond(mut stream: TcpStream) {
    let mut request = String::new();
    let mut reader = BufReader::new(stream.try_clone().expect("HTTP reader"));
    if reader.read_line(&mut request).unwrap_or(0) == 0 {
        return;
    }
    let mut header = String::new();
    while reader.read_line(&mut header).unwrap_or(0) > 2 {
        header.clear();
    }
    let target = request.split_whitespace().nth(1).unwrap_or("/");
    let (path, title) = target.split_once('?').unwrap_or((target, ""));
    let (status, kind, body) = match path {
        "/pdf" => ("200 OK", "application/pdf", pdf(title)),
        "/html" => {
            let characters: String = title
                .as_bytes()
                .chunks(4)
                .map(|unit| format!("\\u{}", String::from_utf8_lossy(unit)))
                .collect();
            (
                "200 OK",
                "text/html; charset=utf-8",
                format!("<!doctype html><script>document.title=\"{characters}\"</script><p>page"),
            )
        }
        _ => ("404 Not Found", "text/plain", String::new()),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// One stdio server with a private HOME, one session and one Chrome in it.
struct Desk {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    home: PathBuf,
    session: String,
    browser: String,
    cdp_port: u64,
    site: String,
}

impl Desk {
    /// Chrome runs with `flags` and shows an unrelated page.
    fn start(label: &str, flags: &str) -> Self {
        let root = std::env::var_os("KWIN_MCP_TEST_TMPDIR")
            .map_or_else(|| PathBuf::from("/var/tmp"), PathBuf::from);
        let home = root.join(format!("kwin-mcp-caption-{label}-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".cache")).expect("create private HOME");
        let program = std::env::var_os("KWIN_MCP_E2E_SERVER").map_or_else(
            || PathBuf::from(env!("CARGO_BIN_EXE_kwin-mcp")),
            PathBuf::from,
        );
        let mut child = Command::new(program)
            .args(["--autoclean", "--no-viewer"])
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env_remove("CHROME_CONFIG_HOME")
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
            browser: format!(
                "google-chrome-stable {flags} --no-first-run --user-data-dir={}",
                home.join("profile").display()
            ),
            home,
            session: String::new(),
            cdp_port: 0,
            site: serve(),
        };
        desk.request(
            "initialize",
            json!({"protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"caption-titles-e2e", "version":"1"}}),
        );
        desk.send(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
        let started = desk.data("session_start", json!({"width":1100, "height":700}));
        desk.session = started["session_id"]
            .as_str()
            .expect("session ID")
            .to_owned();
        let launched = desk.launch("", "/html", "Unrelated");
        desk.cdp_port = launched["cdp_port"].as_u64().expect("CDP port");
        desk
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

    /// The whole reply to a tool call in this desk's session.
    fn tool(&mut self, name: &str, mut arguments: Value) -> Value {
        if !self.session.is_empty() {
            arguments["session_id"] = json!(self.session);
        }
        self.request("tools/call", json!({"name":name, "arguments":arguments}))
    }

    /// The structured content of a call that must succeed.
    fn data(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self.tool(name, arguments);
        assert!(reply["error"].is_null(), "{name}: {reply}");
        reply["result"]["structuredContent"].clone()
    }

    /// Run the browser's command with `flag` on the page at `path` titled `title`.
    fn launch(&mut self, flag: &str, path: &str, title: &str) -> Value {
        let command = format!(
            "{} {flag} {}{path}?{}",
            self.browser,
            self.site,
            units(title)
        );
        self.data(
            "launch_app",
            json!({"command":command, "window_timeout_seconds":60}),
        )
    }

    /// Open the page at `path` titled `title` in a new tab in front, through
    /// Chrome's own endpoint, and wait until the window's caption is `caption`.
    fn open(&mut self, path: &str, title: &str, caption: &str) {
        let target = format!("{}{path}?{}", self.site, units(title));
        let mut stream =
            TcpStream::connect(("127.0.0.1", u16::try_from(self.cdp_port).expect("port")))
                .expect("CDP endpoint");
        write!(
            stream,
            "PUT /json/new?{target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )
        .expect("ask for a tab");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        let mut status = [0; 12];
        stream.read_exact(&mut status).expect("tab reply");
        assert_eq!(&status, b"HTTP/1.1 200", "/json/new");
        self.wait_for_caption(caption);
    }

    fn wait_for_caption(&mut self, caption: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let shown = self.caption();
            if shown == caption {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the caption is {shown:?}, not {caption:?}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The caption of the active window.
    fn caption(&mut self) -> String {
        self.data("window_list", json!({}))["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|window| window["active"] == json!(true))
            .and_then(|window| window["title"].as_str())
            .unwrap_or_default()
            .to_owned()
    }

    fn eval(&mut self, expression: &str) -> Value {
        self.tool("browser_eval", json!({"expression":expression}))
    }

    /// `browser_eval` and `browser_read` both reach the PDF titled `title`.
    fn reads_pdf(&mut self, title: &str, caption: &str) {
        self.open("/pdf", title, caption);
        let reply = self.eval("document.contentType + location.search");
        assert_eq!(
            reply["result"]["structuredContent"]["content"],
            json!(format!("application/pdf?{}", units(title))),
            "{title:?}: {reply}"
        );
        let read = self.tool("browser_read", json!({"format":"html"}));
        assert!(read["error"].is_null(), "{title:?}: {read}");
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        let _ = self.tool("session_stop", json!({}));
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Google Chrome, and input devices"]
fn a_pdf_is_read_whatever_invisible_characters_its_title_has() {
    let mut desk = Desk::start("wayland", "");
    // The reported caption: U+FEFF, then the browser's suffix.
    desk.reads_pdf(
        &format!("\u{feff}{TITLE}\u{feff}"),
        &format!("{TITLE}\u{feff} - Google Chrome"),
    );
    desk.reads_pdf(
        &format!("\u{feff}{TITLE} 2"),
        &format!("{TITLE} 2 - Google Chrome"),
    );
    for (n, invisible) in ['\u{feff}', '\u{200b}', '\u{200e}', '\u{2060}', '\u{ad}']
        .into_iter()
        .enumerate()
    {
        let title = format!("{TITLE} end {n}{invisible}");
        desk.reads_pdf(&title, &format!("{title} - Google Chrome"));
    }
    desk.reads_pdf("Alpha\nlines", "Alphalines - Google Chrome");
    desk.reads_pdf("Alpha nul\0", "Alpha nul");
    desk.reads_pdf("\u{feff}", "- Google Chrome");
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Google Chrome, and input devices"]
fn an_x11_window_shows_its_pdf_whatever_invisible_characters_its_title_has() {
    let mut desk = Desk::start("x11", "--ozone-platform=x11");
    for (n, invisible) in [
        '\u{feff}', '\u{200b}', '\u{200e}', '\u{2060}', '\u{ad}', '\u{f8ff}', '\u{378}', '\u{ffff}',
    ]
    .into_iter()
    .enumerate()
    {
        desk.reads_pdf(
            &format!("{invisible}{TITLE} {n}{invisible}"),
            &format!("{TITLE} {n} - Google Chrome"),
        );
    }
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Google Chrome, and input devices"]
fn a_pdf_is_read_whatever_the_length_of_its_title() {
    // #1072: Chrome cuts the title of a Wayland window, its own suffix included.
    let mut desk = Desk::start("long", "");
    desk.reads_pdf(&"x".repeat(5000), &"x".repeat(4000));
    let title = "y".repeat(3998);
    desk.reads_pdf(&title, &format!("{title} -"));
    // Three bytes a character: the cut is inside the 1334th.
    desk.reads_pdf(
        &"\u{6f22}".repeat(1500),
        &format!("{}\u{fffd}", "\u{6f22}".repeat(1333)),
    );
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Google Chrome, and input devices"]
fn the_showing_tab_is_read_beside_a_tab_with_the_same_caption() {
    let mut desk = Desk::start("twin", "");
    let caption = format!("{TITLE} - Google Chrome");
    let showing = format!("\u{feff}{TITLE}");
    desk.open("/html", TITLE, &caption);
    desk.open("/html", "Between", "Between - Google Chrome");
    desk.open("/html", &showing, &caption);
    let reply = desk.eval("document.visibilityState + location.search");
    assert_eq!(
        reply["result"]["structuredContent"]["content"],
        json!(format!("visible?{}", units(&showing))),
        "{reply}"
    );
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Google Chrome, and input devices"]
fn two_windows_with_one_caption_stay_ambiguous() {
    let mut desk = Desk::start("windows", "");
    let caption = format!("{TITLE} - Google Chrome");
    desk.open("/html", TITLE, &caption);
    desk.launch("--new-window", "/html", &format!("\u{feff}{TITLE}"));
    desk.wait_for_caption(&caption);
    let reply = desk.eval("location.search");
    assert_eq!(
        reply["error"]["data"]["reason"],
        json!("tab_not_found"),
        "{reply}"
    );
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Google Chrome, and input devices"]
fn the_address_bar_is_found_under_a_title_that_starts_with_a_byte_order_mark() {
    let mut desk = Desk::start("address", "");
    desk.open(
        "/html",
        &format!("\u{feff}{TITLE}"),
        &format!("{TITLE} - Google Chrome"),
    );
    let url = format!("{}/html?{}", desk.site, units("Landed"));
    let reply = desk.tool(
        "browser_navigate",
        json!({"url":url, "method":"address_bar"}),
    );
    assert!(reply["error"].is_null(), "{reply}");
    desk.wait_for_caption("Landed - Google Chrome");
}
