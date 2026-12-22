#![allow(clippy::expect_used)]

//! mouse_click_element looks the element up when it clicks, so a layout that moved
//! since the last look does not make the click miss, and it clicks what the element
//! search shows:
//!   a_click_by_name_lands_after_the_layout_moved
//!   a_profile_picker_card_is_clicked_by_name   (#902 #898 #880 #875 #872) a frame whose
//!       accessible name is not its window's caption
//!   a_named_control_is_clicked_or_the_refusal_says_why   (#881 #882) a menu item named
//!       with its shortcut, and a role filter that leaves out the named element
//!   two_windows_with_one_caption_are_refused_with_the_reason   (#907)
//!   a_match_in_another_window_is_clicked_after_activating_it   (#907)
//!   chromes_sign_in_prompt_is_clicked_by_name   (#1110) a prompt that Chrome draws into
//!       its window and KWin lists no window for
//!   a_sign_in_prompt_is_clicked_only_where_it_is_shown   (#1110) refused behind another
//!       tab, clicked in the window behind another one
//!   prompts_at_one_place_are_told_apart_by_the_page_or_all_named   (#1110)
//!   chromes_permission_prompt_is_clicked_by_name   (#1110)
//!   the_closed_popup_of_the_address_bar_is_not_clicked   (#1122) loaded and hidden, over
//!       the button "Bookmark this tab"
//!   a_suggestion_of_the_address_bar_is_clicked_by_name   (#1122) a list that Chrome draws
//!       into its window
//!   an_entry_of_chromes_menu_is_clicked_by_name   (#1131) refused as covered by the menu
//!   a_button_of_a_window_on_half_the_screen_is_clicked_by_name   (#1132) Chrome counts
//!       the shadow of a window that is not maximized
//!   each_control_of_a_page_is_listed_once_and_clicked_at_its_bounds   (#NUMBER) the page's
//!       own search and accessibility both find it
//!
//! Run an ignored case with `systemd-run --user --wait --pipe --collect env
//! KWIN_MCP_E2E_SERVER=<binary> <test exe> --ignored --test-threads=1 NAME`; without
//! KWIN_MCP_E2E_SERVER the binary built with the test is used. KWIN_MCP_E2E_EVIDENCE=<dir>
//! keeps a screenshot before and after each click; tests/evidence/907 holds one run's.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

/// One stdio server with a private HOME and one session, both removed on drop.
struct Desk {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    home: PathBuf,
    session: String,
    workdir: String,
}

impl Desk {
    /// `prepare` fills the private HOME before the server starts.
    fn start(label: &str, prepare: impl FnOnce(&std::path::Path)) -> Self {
        // Not under /tmp: a session has its own /tmp, which would hide what
        // `prepare` wrote.
        let root = std::env::var_os("KWIN_MCP_TEST_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/var/tmp"));
        let home = root.join(format!("kwin-mcp-click-{label}-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".cache")).expect("create private HOME");
        prepare(&home);
        let program = std::env::var_os("KWIN_MCP_E2E_SERVER")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_kwin-mcp")));
        let mut child = Command::new(program)
            .args(["--autoclean", "--no-viewer"])
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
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
            home,
            session: String::new(),
            workdir: String::new(),
        };
        desk.request(
            "initialize",
            json!({
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"click-element-e2e","version":"1"}
            }),
        );
        desk.send(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
        let started = desk.request(
            "tools/call",
            json!({"name":"session_start", "arguments":{
                "width":1280, "height":720}}),
        );
        let field = |key: &str| {
            started["result"]["structuredContent"][key]
                .as_str()
                .unwrap_or_else(|| panic!("session_start has no {key}: {started}"))
                .to_owned()
        };
        desk.session = field("session_id");
        desk.workdir = field("host_shared_dir");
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
        arguments["session_id"] = json!(self.session);
        self.request("tools/call", json!({"name":name, "arguments":arguments}))
    }

    fn launch(&mut self, command: &str) {
        let launched = self.tool(
            "launch_app",
            json!({"command":command, "window_timeout_seconds":40}),
        );
        assert!(launched["error"].is_null(), "{launched}");
    }

    fn windows(&mut self) -> Vec<Value> {
        let listed = self.tool("window_list", json!({}));
        listed["result"]["structuredContent"]["windows"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// The title of the active window.
    fn title(&mut self) -> String {
        self.windows()
            .iter()
            .find_map(|window| (window["active"] == json!(true)).then(|| window["title"].as_str()))
            .flatten()
            .unwrap_or_default()
            .to_owned()
    }

    /// Waits until a window's title contains `part`, and returns that window.
    fn window_titled(&mut self, part: &str, seconds: u64) -> Option<Value> {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        loop {
            let found = self.windows().into_iter().find_map(|window| {
                window["title"]
                    .as_str()
                    .is_some_and(|title| title.contains(part))
                    .then_some(window)
            });
            if found.is_some() || Instant::now() >= deadline {
                return found;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// Waits until the element search returns a match for `query`.
    fn shown(&mut self, query: &str, seconds: u64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        loop {
            let found = self.tool(
                "find_ui_elements",
                json!({"query":query, "timeout_seconds":20}),
            );
            let matches = &found["result"]["structuredContent"]["matches"];
            if matches.as_u64().is_some_and(|matches| matches > 0) || Instant::now() >= deadline {
                return found;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn page(&self, name: &str, html: &str) -> String {
        let path = format!("{}/{name}", self.workdir);
        std::fs::write(&path, html).expect("write page");
        format!("file://{path}")
    }

    /// Saves a screenshot of the active window where KWIN_MCP_E2E_EVIDENCE names a
    /// directory; does nothing otherwise.
    fn evidence(&mut self, name: &str) {
        let Some(dir) = std::env::var_os("KWIN_MCP_E2E_EVIDENCE").map(PathBuf::from) else {
            return;
        };
        std::thread::sleep(Duration::from_millis(1500));
        let target = dir.join(format!("{name}.png"));
        let _ = std::fs::remove_file(&target);
        let shot = self.tool("screenshot", json!({"save_as":target}));
        assert!(shot["error"].is_null(), "{shot}");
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

fn clicked(reply: &Value) -> &Value {
    &reply["result"]["structuredContent"]["clicked"]
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn a_click_by_name_lands_after_the_layout_moved() {
    let mut desk = Desk::start("moved", |_| {});
    // Clicking the first button opens a 400 px gap, moving the second one down.
    let url = desk.page(
        "moving.html",
        "<html><head><title>start</title></head><body style=\"font-size:22px\">\
         <button onclick=\"document.getElementById('gap').style.height='400px';document.title='first-clicked'\">First</button>\
         <div id=gap style=\"height:0\"></div>\
         <button onclick=\"document.title='second-clicked'\">Second</button></body></html>",
    );
    desk.launch(&format!("google-chrome-stable {url}"));
    desk.shown("Second", 30);

    let first = desk.tool(
        "mouse_click_element",
        json!({"query":"First", "role":"button", "exact":true}),
    );
    std::thread::sleep(Duration::from_millis(700));
    let after_first = desk.title();
    // The second button is now 400 px lower than any earlier look would say.
    let second = desk.tool(
        "mouse_click_element",
        json!({"query":"Second", "role":"button", "exact":true}),
    );
    std::thread::sleep(Duration::from_millis(700));
    let after_second = desk.title();
    let missing = desk.tool(
        "mouse_click_element",
        json!({"query":"No such button", "exact":true, "timeout_seconds":5}),
    );

    assert!(first["error"].is_null(), "{first}");
    assert!(
        after_first.contains("first-clicked"),
        "title after first click: {after_first}"
    );
    assert!(second["error"].is_null(), "{second}");
    assert_eq!(clicked(&second)["name"], "Second");
    assert!(
        after_second.contains("second-clicked"),
        "title after second click: {after_second}"
    );
    assert_eq!(
        missing["error"]["data"]["reason"], "no_clickable_element",
        "{missing}"
    );
    assert_eq!(missing["error"]["data"]["cause"], "no_match", "{missing}");
}

/// Chrome shows its profile picker when its data directory lists two profiles. The
/// picker's accessible frame is named "Who's using Chrome?" and its window is
/// captioned "Google Chrome", so the search listed the cards with bounds it could
/// not turn into window pixels and the click refused them.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn a_profile_picker_card_is_clicked_by_name() {
    let mut desk = Desk::start("picker", |home| {
        // Not the default directory: there the wrapper opens the last used
        // profile and no picker shows (#976).
        let chrome = home.join("two-profiles");
        std::fs::create_dir_all(&chrome).expect("create Chrome data directory");
        // Chrome opens the picker only for two profiles used in the last weeks.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_secs_f64();
        let state = json!({"profile":{
            "info_cache":{
                "Default":{"name":"Alpha", "is_using_default_name":false, "active_time":now},
                "Profile 1":{"name":"Beta", "is_using_default_name":false, "active_time":now},
            },
            "last_used":"Default", "last_active_profiles":["Default"],
            "profiles_order":["Default", "Profile 1"], "profiles_created":3,
            "picker_shown":true, "show_picker_on_startup":true,
        }});
        std::fs::write(chrome.join("Local State"), state.to_string()).expect("write Local State");
    });
    desk.launch("google-chrome-stable --user-data-dir=\"$HOME/two-profiles\"");
    let cards = desk.shown("Open Beta profile", 40);
    let card = cards["result"]["structuredContent"]["elements"]
        .as_array()
        .and_then(|elements| {
            let card = elements
                .iter()
                .position(|element| element["role"] == json!("button"))?;
            elements.get(card)
        })
        .cloned()
        .unwrap_or_default();
    let picker = desk.title();
    desk.evidence("picker-before");
    // The query also matches other elements of the picker; the card is the control.
    let reply = desk.tool(
        "mouse_click_element",
        json!({"query":"Beta", "timeout_seconds":20}),
    );
    // Clicking a card closes the picker and opens that profile's browser window.
    let browser = desk.window_titled(" - Google Chrome", 40);
    desk.evidence("picker-after");

    assert_eq!(picker, "Google Chrome", "the picker's window caption");
    assert_eq!(
        card["mouse_coordinates_usable"], true,
        "the card as the search lists it: {cards}"
    );
    assert!(reply["error"].is_null(), "{reply}");
    assert_eq!(clicked(&reply)["role"], "button", "{reply}");
    assert!(
        clicked(&reply)["name"]
            .as_str()
            .is_some_and(|name| name.contains("Open Beta profile")),
        "{reply}"
    );
    assert!(browser.is_some(), "no browser window opened after {reply}");
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn a_named_control_is_clicked_or_the_refusal_says_why() {
    let mut desk = Desk::start("named", |_| {});
    // The menu item's accessible name is its label followed by its shortcut, and the
    // tab's name is its text, which the accessibility tree does not list separately.
    let url = desk.page(
        "named.html",
        "<html><head><title>start</title></head><body style=\"font-size:22px\">\
         <div role=menu><div role=menuitem tabindex=0 style=\"width:400px;padding:16px\" \
         onclick=\"document.title='settings-opened'\"><span>All settings</span> \
         <span style=\"float:right\">Shift+Ctrl+,</span></div></div>\
         <div role=tablist><button role=tab onclick=\"document.title='wallet-opened'\">Wallet</button>\
         <button role=tab>About</button></div>\
         <p>Wallet and All settings are described in this paragraph.</p></body></html>",
    );
    desk.launch(&format!("google-chrome-stable {url}"));
    desk.shown("Wallet", 30);
    desk.evidence("named-before");

    let item = desk.tool(
        "mouse_click_element",
        json!({"query":"All settings", "role":"menu item", "exact":true}),
    );
    std::thread::sleep(Duration::from_millis(700));
    let after_item = desk.title();
    desk.evidence("named-after-menu-item");
    let as_text = desk.tool(
        "mouse_click_element",
        json!({"query":"Wallet", "role":"text", "exact":true}),
    );
    std::thread::sleep(Duration::from_millis(700));
    let after_refusal = desk.title();
    let as_tab = desk.tool(
        "mouse_click_element",
        json!({"query":"Wallet", "role":"page tab", "exact":true}),
    );
    std::thread::sleep(Duration::from_millis(700));
    let after_tab = desk.title();
    desk.evidence("named-after-tab");

    assert!(item["error"].is_null(), "{item}");
    assert_eq!(clicked(&item)["role"], "menu item", "{item}");
    assert!(
        after_item.contains("settings-opened"),
        "title after the menu item: {after_item}"
    );
    let refusal = as_text["error"]["message"].as_str().unwrap_or_default();
    assert_eq!(
        as_text["error"]["data"]["cause"], "role_excluded",
        "{as_text}"
    );
    assert!(
        refusal.contains("page tab 'Wallet'") && refusal.contains("without role"),
        "the refusal names the element and the next step: {refusal}"
    );
    assert!(
        after_refusal.contains("settings-opened"),
        "a refused click changed the page: {after_refusal}"
    );
    assert!(as_tab["error"].is_null(), "{as_tab}");
    assert!(
        after_tab.contains("wallet-opened"),
        "title after the tab: {after_tab}"
    );
}

/// Two browser windows on one page have one caption, and Chrome does not mark the
/// active frame, so nothing tells which frame is the active window. The click is
/// refused with that reason instead of landing on whichever frame was listed first.
/// With CDP the page DOM names the button too, which does not change the reason.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn two_windows_with_one_caption_are_refused_with_the_reason() {
    let mut desk = Desk::start("twins", |_| {});
    let url = desk.page(
        "twin.html",
        "<html><head><title>twin</title></head><body style=\"font-size:22px\">\
         <button onclick=\"document.title='marked'\">Mark this window</button></body></html>",
    );
    desk.launch(&format!("google-chrome-stable {url}"));
    desk.shown("Mark this window", 30);
    desk.launch(&format!("google-chrome-stable --new-window {url}"));
    let deadline = Instant::now() + Duration::from_secs(30);
    while desk.windows().len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(300));
    }
    std::thread::sleep(Duration::from_secs(3));
    let before = desk.windows();

    let reply = desk.tool(
        "mouse_click_element",
        json!({"query":"Mark this window", "role":"button", "exact":true, "timeout_seconds":20}),
    );
    std::thread::sleep(Duration::from_millis(700));
    let after = desk.windows();
    desk.evidence("one-caption-after");

    assert_eq!(before.len(), 2, "two windows: {before:?}");
    assert_eq!(
        before[0]["title"], before[1]["title"],
        "one caption: {before:?}"
    );
    let refusal = reply["error"]["message"].as_str().unwrap_or_default();
    assert_eq!(
        reply["error"]["data"]["cause"], "frame_not_paired_with_window",
        "{reply}"
    );
    assert!(
        refusal.contains("several windows")
            && refusal.contains("caption")
            && refusal.contains("mouse_click"),
        "the refusal says why and what to do: {refusal}"
    );
    assert!(
        after.iter().all(|window| window["title"]
            .as_str()
            .is_some_and(|title| title.contains("twin"))),
        "a refused click changed a page: {after:?}"
    );
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn a_match_in_another_window_is_clicked_after_activating_it() {
    let mut desk = Desk::start("other", |_| {});
    let back = desk.page(
        "back.html",
        "<html><head><title>back-start</title></head><body style=\"font-size:22px\">\
         <button onclick=\"document.title='back-clicked'\">Only in the back window</button></body></html>",
    );
    let front = desk.page(
        "front.html",
        "<html><head><title>front-start</title></head><body style=\"font-size:22px\">\
         <button>Front button</button></body></html>",
    );
    desk.launch(&format!("google-chrome-stable {back}"));
    desk.shown("Only in the back window", 30);
    desk.launch(&format!("google-chrome-stable --new-window {front}"));
    desk.shown("Front button", 30);
    let before = desk.title();
    let back_window = desk.window_titled("back-start", 5).unwrap_or_default();

    let reply = desk.tool(
        "mouse_click_element",
        json!({"query":"Only in the back window", "role":"button", "exact":true}),
    );
    let clicked_window = desk.window_titled("back-clicked", 5);
    desk.evidence("other-window-after");

    assert!(
        before.contains("front-start"),
        "the second window is the active one: {before}"
    );
    assert!(reply["error"].is_null(), "{reply}");
    assert_eq!(
        reply["result"]["structuredContent"]["activated_window"]["id"], back_window["id"],
        "{reply}"
    );
    assert!(
        clicked_window.is_some(),
        "the back window's button was not clicked: {reply}"
    );
}

/// Chrome keeps a popup of its address bar loaded before it is first shown. Accessibility
/// reports its "Dismiss" as visible, around the button that bookmarks the page.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn the_closed_popup_of_the_address_bar_is_not_clicked() {
    let mut desk = Desk::start("closed-popup", |_| {});
    let page = desk.page(
        "plain.html",
        "<html><head><title>plain-start</title></head><body>A plain page.</body></html>",
    );
    desk.launch(&format!("google-chrome-stable {page}"));
    let listed = desk.shown("Dismiss", 40);
    desk.evidence("closed-popup-before");
    let visible = desk.tool(
        "find_ui_elements",
        json!({"query":"Dismiss", "role":"button", "visible_only":true}),
    );
    let reply = desk.tool(
        "mouse_click_element",
        json!({"query":"Dismiss", "role":"button"}),
    );
    std::thread::sleep(Duration::from_millis(700));
    let star = desk.shown("Bookmark this tab", 5);
    desk.evidence("closed-popup-after");

    let element = &listed["result"]["structuredContent"]["elements"][0];
    assert_eq!(element["visible"], false, "{listed}");
    assert_eq!(element["mouse_coordinates_usable"], false, "{listed}");
    assert_eq!(
        visible["result"]["structuredContent"]["matches"], 0,
        "{visible}"
    );
    assert_eq!(reply["error"]["data"]["cause"], "not_shown", "{reply}");
    // The button is named "Edit bookmark for this tab" once the page has a bookmark.
    assert_eq!(
        star["result"]["structuredContent"]["elements"][0]["name"], "Bookmark this tab",
        "the page was bookmarked: {star}"
    );
}

/// The open list below the address bar has no window in KWin either, and its rows reach
/// to its edges.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn a_suggestion_of_the_address_bar_is_clicked_by_name() {
    let mut desk = Desk::start("suggestion", |_| {});
    let wanted = desk.page(
        "wanted.html",
        "<html><head><title>wanted-page</title></head><body>Wanted.</body></html>",
    );
    let other = desk.page(
        "other.html",
        "<html><head><title>other-page</title></head><body><h1>Another page.</h1></body></html>",
    );
    desk.launch(&format!("google-chrome-stable {wanted}"));
    desk.shown("Wanted.", 40);
    desk.tool("browser_navigate", json!({"url":other}));
    let left = desk.window_titled("other-page", 10);
    desk.tool("keyboard_key", json!({"key":"ctrl+l"}));
    let typed = wanted.trim_end_matches("ted.html");
    desk.tool("keyboard_type", json!({"text":typed}));
    desk.shown("wanted-page", 10);
    desk.evidence("suggestion-before");
    let windows = desk.windows();
    let reply = desk.tool(
        "mouse_click_element",
        json!({"query":"wanted-page", "role":"list item", "timeout_seconds":20}),
    );
    let landed = desk.window_titled("wanted-page", 10);
    desk.evidence("suggestion-after");

    assert!(left.is_some(), "the other page was not opened");
    assert_eq!(windows.len(), 1, "the list has no window: {windows:?}");
    assert!(reply["error"].is_null(), "{reply}");
    assert!(landed.is_some(), "the click did not open it: {reply}");
}

/// KWin has a window for the menu, and that window covered the menu's own entries.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn an_entry_of_chromes_menu_is_clicked_by_name() {
    let mut desk = Desk::start("menu-entry", |_| {});
    desk.launch("google-chrome-stable about:blank");
    let opened = desk.tool(
        "mouse_click_element",
        json!({"query":"Chrome", "role":"button", "exact":true, "timeout_seconds":20}),
    );
    desk.shown("New window", 10);
    desk.evidence("menu-entry-before");
    let menu = desk.windows();
    let reply = desk.tool(
        "mouse_click_element",
        json!({"query":"New window", "role":"menu item", "timeout_seconds":20}),
    );
    let second = desk.window_titled("New Tab", 10);
    desk.evidence("menu-entry-after");

    assert!(opened["error"].is_null(), "{opened}");
    assert!(
        menu.iter().any(|window| window["popup"] == json!(true)),
        "the menu has a window: {menu:?}"
    );
    assert!(reply["error"].is_null(), "{reply}");
    assert!(second.is_some(), "no second window after {reply}");
}

/// The accessible frame of a Chrome window that is not maximized is larger than the
/// window, by the shadow around it. The page says where it was clicked.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn a_button_of_a_window_on_half_the_screen_is_clicked_by_name() {
    let mut desk = Desk::start("half", |_| {});
    let page = desk.page(
        "half.html",
        "<html><head><title>half-start</title></head><body>\
         <button style=\"position:fixed;left:200px;top:100px;width:16px;height:16px;padding:0;overflow:hidden\"\
         onclick=\"document.title='half-clicked'\">Small target</button></body></html>",
    );
    desk.launch(&format!("google-chrome-stable {page}"));
    desk.shown("Small target", 40);
    desk.tool("keyboard_key", json!({"key":"super+Right"}));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut width = json!(null);
    while Instant::now() < deadline && width != json!(640.0) {
        std::thread::sleep(Duration::from_millis(300));
        width = desk
            .window_titled("half-start", 1)
            .map(|window| window["w"].clone())
            .unwrap_or_default();
    }
    std::thread::sleep(Duration::from_secs(1));
    desk.evidence("half-before");
    let reply = desk.tool(
        "mouse_click_element",
        json!({"query":"Small target", "role":"button", "timeout_seconds":20}),
    );
    let clicked = desk.window_titled("half-clicked", 10);
    let menu = desk.tool(
        "mouse_click_element",
        json!({"query":"Chrome", "role":"button", "exact":true, "timeout_seconds":20}),
    );
    desk.shown("New window", 10);
    desk.evidence("half-menu");
    let entry = desk.tool(
        "mouse_click_element",
        json!({"query":"New window", "role":"menu item", "timeout_seconds":20}),
    );
    let second = desk.window_titled("New Tab", 10);

    assert_eq!(width, json!(640.0), "the window took half of the screen");
    assert!(reply["error"].is_null(), "{reply}");
    assert!(clicked.is_some(), "the click missed the button: {reply}");
    assert!(menu["error"].is_null(), "{menu}");
    assert!(entry["error"].is_null(), "{entry}");
    assert!(second.is_some(), "no second window after {entry}");
}

/// With CDP the page's own search and accessibility both find each control. Two equal
/// buttons, a link and a button far down stand once each, at 150 % zoom and scrolled, and
/// the page says what a click at the center of their bounds has hit.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn each_control_of_a_page_is_listed_once_and_clicked_at_its_bounds() {
    let mut desk = Desk::start("once", |_| {});
    let page = desk.page(
        "once.html",
        "<html><head><title>once-start</title></head><body style=\"margin:20px;height:2500px\">\
         <button onclick=\"document.title='hit-left'\">Item delete</button>\
         <button onclick=\"document.title='hit-right'\">Item delete</button> \
         <a href=\"#\" onclick=\"document.title='hit-link';return false\">Item more</a>\
         <button style=\"position:absolute;left:40px;top:2400px\" \
         onclick=\"document.title='hit-below'\">Item below</button></body></html>",
    );
    desk.launch(&format!("google-chrome-stable {page}"));
    let items = |desk: &mut Desk| {
        desk.tool(
            "find_ui_elements",
            json!({"query":"Item", "timeout_seconds":20}),
        )["result"]["structuredContent"]
            .clone()
    };
    // Only the page's own search knows the page's address.
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let found = items(&mut desk);
        let asked = found["surfaces"]
            .as_array()
            .is_some_and(|surfaces| surfaces.iter().any(|surface| surface["url"].is_string()));
        if asked {
            break;
        }
        assert!(Instant::now() < deadline, "no answer of the page: {found}");
        std::thread::sleep(Duration::from_millis(500));
    }
    for _ in 0..3 {
        desk.tool("keyboard_key", json!({"key":"ctrl+equal"}));
    }
    let middle = |bounds: &Value, start: &str, length: &str| -> i64 {
        let center = bounds[start].as_f64().unwrap_or_default()
            + bounds[length].as_f64().unwrap_or_default() / 2.0;
        format!("{center:.0}").parse().unwrap_or_default()
    };
    for (scrolled, hits) in [
        (false, ["hit-left", "hit-right", "hit-link"].as_slice()),
        (true, ["hit-below"].as_slice()),
    ] {
        if scrolled {
            desk.tool("keyboard_key", json!({"key":"End"}));
        }
        std::thread::sleep(Duration::from_secs(1));
        desk.evidence(if scrolled {
            "once-scrolled"
        } else {
            "once-zoomed"
        });
        let found = items(&mut desk);
        let elements = found["elements"].as_array().cloned().unwrap_or_default();
        let names: Vec<&str> = elements
            .iter()
            .filter_map(|element| element["name"].as_str())
            .collect();
        assert_eq!(
            names,
            ["Item delete", "Item delete", "Item more", "Item below"],
            "{found}"
        );
        assert_eq!(found["matches"], 4, "{found}");
        let shown: Vec<&Value> = elements
            .iter()
            .filter(|element| element["visible"] != json!(false))
            .collect();
        assert_eq!(shown.len(), hits.len(), "{found}");
        for (element, hit) in shown.into_iter().zip(hits) {
            assert_eq!(element["mouse_coordinates_usable"], true, "{element}");
            let bounds = &element["bounds"];
            desk.tool(
                "mouse_click",
                json!({"x":middle(bounds, "x", "w"), "y":middle(bounds, "y", "h")}),
            );
            assert!(
                desk.window_titled(hit, 5).is_some(),
                "a click on {element} did not give {hit}, but {}",
                desk.title()
            );
        }
    }
}

/// A page that asks for a sign-in and the provider it asks (FedCM), on one port of the
/// host, so Chrome shows its own prompt for a made-up account. Opening `/login` tells
/// Chrome that the provider knows the account and leads to the page, whose title says
/// what came of the prompt. `/where` asks for the location in the same way.
fn sign_in_site() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the sign-in site");
    let port = listener.local_addr().expect("sign-in address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || answer(stream, port));
        }
    });
    port
}

fn answer(stream: TcpStream, port: u16) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let path = line.split(' ').nth(1).unwrap_or_default().to_owned();
    let mut origin = String::new();
    let mut length = 0;
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').unwrap_or_default();
        match name.to_ascii_lowercase().as_str() {
            "origin" => origin = value.trim().to_owned(),
            "content-length" => length = value.trim().parse().unwrap_or(0),
            _ => {}
        }
    }
    let _ = std::io::copy(&mut reader.by_ref().take(length), &mut std::io::sink());

    let provider = format!("http://localhost:{port}");
    let mut kind = "application/json";
    let mut login = "";
    let body = match path.split('?').next().unwrap_or_default() {
        "/.well-known/web-identity" => {
            json!({"provider_urls":[format!("{provider}/config.json")]}).to_string()
        }
        "/config.json" => json!({
            "accounts_endpoint":"/accounts", "client_metadata_endpoint":"/client",
            "id_assertion_endpoint":"/token", "login_url":"/login",
        })
        .to_string(),
        "/accounts" => json!({"accounts":[{
            "id":"1", "name":"Sam Example", "given_name":"Sam", "email":"sam@example.test",
        }]})
        .to_string(),
        "/token" => json!({"token":"signed-in"}).to_string(),
        "/login" => {
            kind = "text/html";
            login = "Set-Login: logged-in\r\n";
            format!(
                "<!doctype html><title>provider</title><script>\
                 setTimeout(() => location.href = 'http://127.0.0.1:{port}/page', 1500)</script>"
            )
        }
        "/page" => {
            kind = "text/html";
            format!(
                "<!doctype html><title>asking</title><p>A page that asks for a sign-in.</p><script>\
                 navigator.credentials.get({{identity:{{providers:[{{\
                 configURL:'{provider}/config.json', clientId:'page', nonce:'1'}}]}}, mediation:'required'}})\
                 .then(got => document.title = 'token ' + got.token,\
                 error => document.title = 'failed ' + error.name)</script>"
            )
        }
        "/where" => {
            kind = "text/html";
            "<!doctype html><title>where</title><p>A page that asks for the location.</p><script>\
             navigator.geolocation.getCurrentPosition(() => document.title = 'allowed',\
             error => document.title = error.code === 1 ? 'refused' : 'allowed')</script>"
                .to_owned()
        }
        _ => json!({}).to_string(),
    };
    let allowed = if origin.is_empty() {
        String::new()
    } else {
        format!(
            "Access-Control-Allow-Origin: {origin}\r\nAccess-Control-Allow-Credentials: true\r\n"
        )
    };
    let _ = write!(
        reader.into_inner(),
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n{login}{allowed}\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// The call of the report in #1110, with the account's name left open.
fn continue_as(desk: &mut Desk) -> Value {
    desk.tool(
        "mouse_click_element",
        json!({"query":"Continue as", "role":"button", "exact":false, "timeout_seconds":20}),
    )
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn chromes_sign_in_prompt_is_clicked_by_name() {
    let port = sign_in_site();
    let mut desk = Desk::start("sign-in", |_| {});
    desk.launch(&format!(
        "google-chrome-stable http://localhost:{port}/login"
    ));
    desk.shown("Continue as Sam", 40);
    // Chrome ignores a click in the first half second of a prompt.
    std::thread::sleep(Duration::from_secs(1));
    desk.evidence("sign-in-before");
    let listed = desk.shown("Continue as Sam", 5);
    let windows = desk.windows();
    let reply = continue_as(&mut desk);
    let signed_in = desk.window_titled("token signed-in", 10);
    desk.evidence("sign-in-after");

    // KWin lists the browser alone: the prompt is no window of its own.
    assert_eq!(windows.len(), 1, "{windows:?}");
    assert_eq!(
        listed["result"]["structuredContent"]["elements"][0]["window_association"],
        "seen_in_window_picture",
        "{listed}"
    );
    assert!(reply["error"].is_null(), "{reply}");
    // The caller reads which site the sign-in was for.
    assert_eq!(
        clicked(&reply)["prompt"],
        "Sign in to 127.0.0.1 with localhost",
        "{reply}"
    );
    assert!(signed_in.is_some(), "the click did not sign in: {reply}");
}

/// Accessibility reports the prompt with the same states and bounds while another tab or
/// another window is in front, so a click at its bounds would land on what is there.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn a_sign_in_prompt_is_clicked_only_where_it_is_shown() {
    let port = sign_in_site();
    let mut desk = Desk::start("sign-in-hidden", |_| {});
    let cover = desk.page(
        "cover.html",
        "<html><head><title>cover-start</title></head>\
         <body onclick=\"document.title='cover-clicked'\" style=\"height:100vh\">A cover.</body></html>",
    );
    desk.launch(&format!(
        "google-chrome-stable http://localhost:{port}/login"
    ));
    desk.shown("Continue as Sam", 40);
    let asking = desk.window_titled("asking", 10).unwrap_or_default();

    desk.launch(&format!("google-chrome-stable {cover}"));
    let tab = desk.window_titled("cover-start", 20).unwrap_or_default();
    std::thread::sleep(Duration::from_secs(1));
    desk.evidence("sign-in-behind-tab");
    let behind_tab = continue_as(&mut desk);
    std::thread::sleep(Duration::from_millis(700));
    let after_refusal = desk.title();
    desk.tool("keyboard_key", json!({"key":"ctrl+w"}));
    let back = desk.window_titled("asking", 10);

    desk.launch(&format!("google-chrome-stable --new-window {cover}"));
    desk.shown("A cover.", 20);
    let front = desk.title();
    desk.evidence("sign-in-behind-window");
    let behind_window = continue_as(&mut desk);
    let signed_in = desk.window_titled("token signed-in", 10);
    let cover_after = desk.window_titled("cover-", 5).unwrap_or_default();
    desk.evidence("sign-in-behind-window-after");

    assert_eq!(tab["id"], asking["id"], "the cover opened as a tab");
    assert_eq!(
        behind_tab["error"]["data"]["cause"], "frame_not_paired_with_window",
        "{behind_tab}"
    );
    assert!(
        behind_tab["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("tab it belongs to")),
        "the refusal says what to do: {behind_tab}"
    );
    assert!(
        after_refusal.contains("cover-start"),
        "a refused click reached the page: {after_refusal}"
    );
    assert!(back.is_some(), "closing the cover's tab shows the page");
    assert!(front.contains("cover-start"), "{front}");
    assert!(behind_window["error"].is_null(), "{behind_window}");
    assert_eq!(
        behind_window["result"]["structuredContent"]["activated_window"]["id"], asking["id"],
        "{behind_window}"
    );
    assert!(signed_in.is_some(), "no sign-in after {behind_window}");
    assert!(
        cover_after["title"]
            .as_str()
            .is_some_and(|title| title.contains("cover-start")),
        "the window in front was clicked: {cover_after}"
    );
}

/// Three tabs ask for a sign-in to three sites. Chrome gives all titles the same bounds,
/// and once each tab was in front, the prompts have one place, so the picture does not
/// tell them apart. The page in front does when one title alone names its site. The host
/// of the third page is the provider's too and stands in every title: nothing is clicked.
#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn prompts_at_one_place_are_told_apart_by_the_page_or_all_named() {
    let port = sign_in_site();
    let mut desk = Desk::start("sites", |_| {});
    desk.launch(&format!(
        "google-chrome-stable http://localhost:{port}/login"
    ));
    desk.shown("Continue as Sam", 40);
    for (tab, host) in [(2, "shop.localhost"), (3, "localhost")] {
        desk.launch(&format!("google-chrome-stable http://{host}:{port}/page"));
        let deadline = Instant::now() + Duration::from_secs(20);
        while prompt_buttons(&mut desk).len() < tab && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    // Two tabs back and to the last one again.
    for key in ["ctrl+shift+tab", "ctrl+shift+tab", "ctrl+tab", "ctrl+tab"] {
        desk.tool("keyboard_key", json!({"key":key}));
        std::thread::sleep(Duration::from_secs(1));
    }
    let three = prompt_buttons(&mut desk);
    desk.evidence("sites-provider-in-front");
    let any = continue_as(&mut desk);
    std::thread::sleep(Duration::from_secs(2));
    let after_refusal = desk.title();
    // The provider's tab goes, and the one beside it comes to the front.
    desk.tool("keyboard_key", json!({"key":"ctrl+w"}));
    std::thread::sleep(Duration::from_secs(1));
    let two = prompt_buttons(&mut desk);
    desk.evidence("sites-shop-in-front");
    let shop = continue_as(&mut desk);
    let signed_in = desk.window_titled("token signed-in", 10);
    desk.evidence("sites-after");

    let one_place = |buttons: &[Value]| {
        let places: Vec<Option<f64>> = buttons
            .iter()
            .map(|button| button["bounds"]["y"].as_f64())
            .collect();
        places.windows(2).all(|pair| pair[0] == pair[1])
    };
    assert!(three.len() == 3 && one_place(&three), "{three:?}");
    assert_eq!(
        any["error"]["data"]["cause"], "frame_not_paired_with_window",
        "{any}"
    );
    let refusal = any["error"]["message"].as_str().unwrap_or_default();
    for site in ["127.0.0.1", "shop.localhost", "localhost"] {
        assert!(
            refusal.contains(&format!("'Sign in to {site} with localhost'")),
            "the refusal names the prompt for {site}: {refusal}"
        );
    }
    assert!(
        after_refusal.contains("asking"),
        "a refused click signed in: {after_refusal}"
    );
    assert!(two.len() == 2 && one_place(&two), "{two:?}");
    assert!(shop["error"].is_null(), "{shop}");
    assert_eq!(
        clicked(&shop)["prompt"],
        "Sign in to shop.localhost with localhost",
        "{shop}"
    );
    assert!(signed_in.is_some(), "no sign-in after {shop}");
}

/// The button of every sign-in prompt that accessibility lists, hidden ones included.
fn prompt_buttons(desk: &mut Desk) -> Vec<Value> {
    let found = desk.tool(
        "find_ui_elements",
        json!({"query":"Continue as Sam", "role":"button", "timeout_seconds":20}),
    );
    found["result"]["structuredContent"]["elements"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, Chrome, and input devices"]
fn chromes_permission_prompt_is_clicked_by_name() {
    let port = sign_in_site();
    let mut desk = Desk::start("permission", |_| {});
    desk.launch(&format!(
        "google-chrome-stable http://127.0.0.1:{port}/where"
    ));
    desk.shown("Never allow", 40);
    std::thread::sleep(Duration::from_secs(1));
    desk.evidence("permission-before");
    let reply = desk.tool(
        "mouse_click_element",
        json!({"query":"Never allow", "role":"button", "exact":true, "timeout_seconds":20}),
    );
    let refused = desk.window_titled("refused", 10);
    desk.evidence("permission-after");

    assert!(reply["error"].is_null(), "{reply}");
    assert!(refused.is_some(), "the click did not refuse: {reply}");
}
