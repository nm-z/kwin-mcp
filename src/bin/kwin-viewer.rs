#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::as_conversions,
    clippy::wildcard_enum_match_arm,
    clippy::wildcard_imports,
    dead_code
)]

//! Live viewer for a kwin-mcp container.
//!
//! Connects to /tmp/kwin-mcp-<pid>/ (passed as argv[1]), negotiates a
//! zkde_screencast_unstable_v1 feed against the container's KWin, consumes
//! the resulting PipeWire video node, and renders frames into a screen-13
//! window. Mouse/keyboard events on the window are forwarded back into the
//! container via org_kde_kwin_fake_input.

use async_tungstenite::tungstenite::Message;
use kwin_mcp::clipboard::{
    Cause, ClipContents, Clipboard, DISPATCH_POLL_INTERVAL, DispatchThread, Shutdown, text_contents,
};
use kwin_mcp::viewer_stream::{ClipText, Header, Mode, ModeControl, Notice, Payload, Request};
use kwin_mcp::{dsc, links, remote, viewer_stream};
use screen_13::driver::ash::vk;
use screen_13::driver::buffer::Buffer;
use screen_13::driver::image::{Image, ImageInfo};
use screen_13_window::{FrameContext, WindowBuilder};
use std::cell::Cell;
use std::collections::HashSet;
use std::io::{Cursor, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;
use wayland_protocols_plasma::keystate::client::org_kde_kwin_keystate::{
    self as kde_keystate, OrgKdeKwinKeystate,
};
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_stream_unstable_v1::{
    self as zs_stream, ZkdeScreencastStreamUnstableV1,
};
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::{
    Pointer as ScPointer, ZkdeScreencastUnstableV1,
};
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent};
use winit::keyboard::PhysicalKey;
use winit::platform::wayland::WindowAttributesExtWayland;

// Bindings ceilings — the wayland-protocols-plasma 0.3.12 XMLs cap here even
// though the container's KWin advertises higher. Binding above a binding's
// known version panics the scanner-generated code.
const FAKE_INPUT_VERSION: u32 = 5;
const KEYSTATE_VERSION: u32 = 5;
const SCREENCAST_VERSION: u32 = 4;
const WL_OUTPUT_VERSION: u32 = 4;

// Linux input event codes — evdev BTN_* constants (see linux/input-event-codes.h).
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

// fake_input axis ids (matches wl_pointer axis): 0=vertical, 1=horizontal.
const AXIS_VERTICAL: u32 = 0;
const AXIS_HORIZONTAL: u32 = 1;

const NUMLOCK_CONFIRM_TIMEOUT: Duration = Duration::from_secs(2);

// How long after a viewer copy chord the session's next selection change is
// taken as that copy. A memory-throttled browser can take seconds to answer
// Ctrl+C; the next clipboard shortcut ends the wait early.
const COPY_TIMEOUT: Duration = Duration::from_secs(10);
const COPY_POLL: Duration = Duration::from_millis(100);
// A viewer paste hands the agent's selection back after the pasting app has
// been quiet this long, or after PASTE_TIMEOUT if it never reads.
const PASTE_SETTLE: Duration = Duration::from_millis(200);
const PASTE_TIMEOUT: Duration = Duration::from_secs(2);

// A drag delivers a Resized per pointer step; the aspect correction waits until
// the size has held this long, so it never fights the compositor mid-drag.
const RESIZE_SETTLE: Duration = Duration::from_millis(150);
// A compositor that is not showing the window (it is minimized or hidden, or
// the outputs are powered off) sends no frame callbacks, so nothing asks the
// window to redraw. A frame that has waited this long for a redraw is drawn
// and presented without one, so the window's content is current whenever it
// is looked at: by a person once it shows again, by a screenshot or a window
// thumbnail before that. A shown window redraws on every frame callback, far
// sooner than this.
const UNSHOWN_DRAW_AFTER: Duration = Duration::from_millis(100);
// How often the window looks for such a frame.
const UNSHOWN_DRAW_POLL: Duration = Duration::from_millis(50);

// Whether to draw without the compositor asking: the window has shown its
// first frame, something waits to be drawn, and no draw has run for
// UNSHOWN_DRAW_AFTER.
fn draws_unshown(ready: bool, waiting: bool, since_last_draw: Duration) -> bool {
    ready && waiting && since_last_draw >= UNSHOWN_DRAW_AFTER
}
const VIEWER_STATUS_HEARTBEAT: Duration = Duration::from_secs(1);
// The window's application ID: how a desktop, and keyboard_type in one, knows it.
const APPLICATION_ID: &str = "kwin-viewer";
const INITIAL_VIEWER_WIDTH: f64 = 1920.0;
const INITIAL_VIEWER_HEIGHT: f64 = 1080.0;

// How long a starting viewer waits for one step of its start before it ends
// with that step as the reason.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(20);
// How long a viewer that has to end before its first picture may take to leave
// by itself. Shorter than the grace kwin-mcp gives a viewer it terminates.
const START_LEAVE_GRACE: Duration = Duration::from_secs(1);

// The steps of a start: what a viewer waits for that is not its own work.
const DESKTOP_ANSWER: &str = "an answer from the desktop its window opens on";
const SESSION_ANSWER: &str = "an answer from the session";
const MACHINE_ANSWER: &str = "an answer from the session's machine";
const WINDOW_SIZE: &str = "a size for its window from the desktop";
const FIRST_PICTURE: &str = "a picture from the session";
const FIRST_DRAW: &str = "the first picture to be drawn";
// What a frame sender says once its own start is done.
const SENT_PICTURE: &str = "waiting for the viewer's window to show the first picture";

// How far the start is, and what is known of why the viewer has to end.
#[derive(Default)]
struct Progress {
    // What the viewer waits for, and for how long. None once the first picture
    // is here, or the main thread says itself how the viewer ended.
    waits: Option<(&'static str, Duration)>,
    // The step that never came.
    missed: Option<&'static str>,
    // Why the capture ended, when PipeWire ended it.
    failure: Option<String>,
    // How long the main thread has had to leave since the reason is known.
    leaving: Duration,
}

impl Progress {
    // One turn of the limit's thread, true when that thread has to end the
    // viewer. The turns are counted and not the clock: a viewer that gets no
    // CPU, or that is frozen, gets no turns either, so a slow machine has more
    // time for the same step (#1112).
    fn turn(&mut self, cause: Option<Cause>) -> bool {
        let Some((step, waited)) = self.waits.as_mut() else {
            return false;
        };
        *waited += DISPATCH_POLL_INTERVAL;
        if *waited >= FIRST_FRAME_TIMEOUT && self.failure.is_none() {
            self.missed.get_or_insert(*step);
        }
        // Without one of these the reason is the main thread's to say: an
        // error it leaves with is known to nobody else yet.
        if self.missed.is_some() || self.failure.is_some() || cause == Some(Cause::Signal) {
            self.leaving += DISPATCH_POLL_INTERVAL;
        }
        self.leaving >= START_LEAVE_GRACE
    }
}

// The start of a viewer or of a frame sender, up to its first picture, and the
// one place that says why it ended. A thread of its own ends a start whose step
// never comes, because the main thread may be held by that step: a compositor
// that does not answer keeps it in a round trip, and a window without a size
// never draws.
#[derive(Clone)]
struct Start {
    dir: Option<PathBuf>,
    shutdown: Shutdown,
    progress: Arc<Mutex<Progress>>,
}

impl Start {
    fn new(
        dir: Option<&std::path::Path>,
        shutdown: &Shutdown,
        first: &'static str,
    ) -> std::io::Result<Self> {
        let start = Self::untimed(dir, shutdown, first);
        start.waits_for(first);
        let limited = start.clone();
        std::thread::Builder::new()
            .name("start-limit".to_owned())
            .spawn(move || limited.limit())?;
        Ok(start)
    }

    fn untimed(dir: Option<&std::path::Path>, shutdown: &Shutdown, first: &'static str) -> Self {
        let progress = Progress {
            waits: Some((first, Duration::ZERO)),
            ..Progress::default()
        };
        Self {
            dir: dir.map(std::path::Path::to_owned),
            shutdown: shutdown.clone(),
            progress: Arc::new(Mutex::new(progress)),
        }
    }

    fn progress(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // The step before this one came, and this one has the full limit.
    fn waits_for(&self, next: &'static str) {
        let mut progress = self.progress();
        if progress.waits.is_none() || progress.missed.is_some() || progress.failure.is_some() {
            return;
        }
        progress.waits = Some((next, Duration::ZERO));
        eprintln!("kwin-viewer: waiting for {next}");
        if let Some(dir) = &self.dir {
            write_status(dir, "starting", &format!("waiting for {next}"));
        }
    }

    // The first picture is here. True once, for the call that says so first.
    fn done(&self) -> bool {
        let mut progress = self.progress();
        progress.waits.take().is_some() && progress.missed.is_none()
    }

    // PipeWire ended the capture, before or after the first picture.
    fn capture_failed(&self, reason: String) {
        self.progress().failure.get_or_insert(reason);
        self.shutdown.because(Cause::ConnectionLost);
    }

    // How the viewer ended, for a main thread that leaves with `result`.
    fn result(&self, result: anyhow::Result<()>) -> anyhow::Result<()> {
        let mut progress = self.progress();
        progress.waits = None;
        self.end(&progress, result)
    }

    // After a missed step whatever the viewer says of its end is only the
    // consequence. The window and the senders leave quietly once the capture
    // requests shutdown, so its failure stands in for a result without one.
    fn end(&self, progress: &Progress, result: anyhow::Result<()>) -> anyhow::Result<()> {
        if let Some(step) = progress.missed {
            let pipewire = self
                .dir
                .as_ref()
                .and_then(|dir| std::fs::read_to_string(dir.join("viewer-pipewire.json")).ok())
                .map(|state| format!("; last PipeWire state: {}", state.trim()))
                .unwrap_or_default();
            anyhow::bail!(
                "no first picture: {} seconds passed without {step}{pipewire}",
                FIRST_FRAME_TIMEOUT.as_secs()
            );
        }
        match (result, &progress.failure) {
            (Ok(()), Some(reason)) => Err(anyhow::anyhow!(reason.clone())),
            (result, _) => result,
        }
    }

    fn limit(&self) {
        loop {
            std::thread::sleep(DISPATCH_POLL_INTERVAL);
            let mut progress = self.progress();
            if progress.waits.is_none() {
                return;
            }
            let held = progress.turn(self.shutdown.cause());
            if progress.missed.is_some() {
                self.shutdown.request();
            }
            if !held {
                continue;
            }
            // The main thread is still held, so the end is written here, under
            // the lock it needs to say one of its own. No key is down: input
            // needs a window that has drawn.
            let result = self.end(&progress, Ok(()));
            if let Err(error) = &result {
                eprintln!("Error: {error:#}");
            }
            if let Some(dir) = &self.dir {
                write_end(dir, &self.shutdown, &result);
            }
            // SAFETY: _exit takes an integer and does not return. exit would
            // run the graphics driver's handlers, which may wait for the held
            // thread.
            unsafe { libc::_exit(i32::from(result.is_err())) }
        }
    }
}

/// Status file kwin-mcp reads to report the viewer outcome; the name is shared
/// with src/main.rs.
const VIEWER_STATUS_FILE: &str = "viewer-status.json";
const VIEWER_INPUT_ACTIVITY_FILE: &str = "viewer-input-activity";

fn open_input_activity(session: &std::path::Path) -> anyhow::Result<std::fs::File> {
    let path = session.join(VIEWER_INPUT_ACTIVITY_FILE);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => {
            file.set_times(
                std::fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH),
            )?;
            Ok(file)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .map_err(Into::into)
        }
        Err(error) => Err(error.into()),
    }
}

/// Appends the keys a viewer forwards into the session input log and tracks
/// which ones it currently holds down. The keys then appear in the log with
/// source "viewer" so a stuck modifier can be traced, the held set drives the
/// release-on-exit, and its modifier names go to the viewer-held file that
/// window_list reads (#1006). The three injecting entry points — the local
/// viewer, `--serve` and `--stream-serve` — each own one.
struct KeyAudit {
    log: Mutex<Option<std::fs::File>>,
    held: Mutex<std::collections::BTreeSet<u32>>,
    held_path: std::path::PathBuf,
}

impl KeyAudit {
    /// Open the session input log named by KWIN_MCP_INPUT_LOG for appending (the
    /// server sets it to the same file it writes agent events to) and start with
    /// nothing held, clearing a stale held file an earlier viewer left.
    fn new(session: &std::path::Path) -> Arc<Self> {
        let log = std::env::var_os("KWIN_MCP_INPUT_LOG")
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from)
            .and_then(|path| {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .inspect_err(|error| {
                        eprintln!(
                            "kwin-viewer: cannot append forwarded keys to input log {}: {error}",
                            path.display()
                        );
                    })
                    .ok()
            });
        let held_path = session.join(kwin_mcp::VIEWER_HELD_FILE);
        let _ = std::fs::remove_file(&held_path);
        Arc::new(Self {
            log: Mutex::new(log),
            held: Mutex::new(std::collections::BTreeSet::new()),
            held_path,
        })
    }

    /// Record one forwarded key transition: update the held set and its file and
    /// append the event to the session input log. `released_by` names why a
    /// release was synthesized rather than sent by the user (focus loss, exit).
    fn record_key(&self, code: u32, pressed: bool, released_by: Option<&str>) {
        let modifier = modifier_name(code);
        {
            let mut held = self
                .held
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if pressed {
                held.insert(code);
            } else {
                held.remove(&code);
            }
            if modifier.is_some() {
                self.write_held(&held);
            }
        }
        let mut guard = self
            .log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(file) = guard.as_mut() else {
            return;
        };
        let Ok((mono, wall)) = kwin_mcp::input_clock() else {
            return;
        };
        let mut record = serde_json::json!({
            "type": "event", "source": "viewer", "event": "key",
            "pressed": pressed,
            "monotonic_ns": mono, "wall_time_unix_ns": wall,
        });
        // Keep non-modifier key identities in memory only. Viewers are used
        // for passwords and OTPs; their text must not be reconstructible.
        if modifier.is_some() {
            record["keycode"] = serde_json::json!(code);
        }
        if let Some(reason) = released_by {
            record["released_by"] = serde_json::json!(reason);
        }
        if let Ok(mut line) = serde_json::to_vec(&record) {
            line.push(b'\n');
            if let Err(error) = std::io::Write::write_all(file, &line) {
                eprintln!("kwin-viewer: input log append failed: {error}");
                *guard = None;
            }
        }
    }

    /// Publish the modifier names currently held to the viewer-held file, or
    /// remove it when none remain, so window_list reports a live view.
    fn write_held(&self, held: &std::collections::BTreeSet<u32>) {
        let names = held_modifier_names(held);
        if names.is_empty() {
            let _ = std::fs::remove_file(&self.held_path);
            return;
        }
        let temporary = self
            .held_path
            .with_extension(format!("{}.tmp", std::process::id()));
        if let Ok(mut file) = std::fs::File::create_new(&temporary) {
            if serde_json::to_writer(&mut file, &names).is_ok()
                && std::fs::rename(&temporary, &self.held_path).is_ok()
            {
                return;
            }
            let _ = std::fs::remove_file(temporary);
        }
    }

    /// The evdev codes the viewer still holds down, for release on exit.
    fn held_keys(&self) -> Vec<u32> {
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .copied()
            .collect()
    }
}

/// The modifier names among a set of held evdev codes, in a stable order and
/// with the left and right key of each modifier collapsed to one name, for the
/// viewer-held file (#1006).
fn modifier_name(code: u32) -> Option<&'static str> {
    use evdev::KeyCode as K;
    match K::new(u16::try_from(code).ok()?) {
        K::KEY_LEFTCTRL | K::KEY_RIGHTCTRL => Some("ctrl"),
        K::KEY_LEFTSHIFT | K::KEY_RIGHTSHIFT => Some("shift"),
        K::KEY_LEFTALT | K::KEY_RIGHTALT => Some("alt"),
        K::KEY_LEFTMETA | K::KEY_RIGHTMETA => Some("super"),
        _ => None,
    }
}

fn held_modifier_names(held: &std::collections::BTreeSet<u32>) -> Vec<&'static str> {
    let names: std::collections::BTreeSet<_> =
        held.iter().copied().filter_map(modifier_name).collect();
    names.into_iter().collect()
}

/// Atomically publish the viewer's lifecycle state: starting,
/// ready (the first session frame's render graph was submitted successfully), closed, or failed.
fn write_status(session: &std::path::Path, state: &str, detail: &str) {
    publish_status(session, state, detail, None);
}

/// The last status of a viewer kwin-mcp started: how `result` and the first
/// cause of its shutdown say it ended (#1081).
fn write_end(session: &std::path::Path, shutdown: &Shutdown, result: &anyhow::Result<()>) {
    let cause = shutdown.cause().map(Cause::name);
    match result {
        Ok(()) => publish_status(session, "closed", "viewer exited", cause),
        Err(error) => publish_status(session, "failed", &format!("{error:#}"), cause),
    }
}

fn publish_status(session: &std::path::Path, state: &str, detail: &str, cause: Option<&str>) {
    let temporary = session.join(format!("{VIEWER_STATUS_FILE}.tmp"));
    let body = serde_json::json!({"state": state, "detail": detail, "cause": cause, "pid": std::process::id(), "input_activity_reporting": true});
    if std::fs::write(&temporary, body.to_string()).is_ok() {
        let _ = std::fs::rename(&temporary, session.join(VIEWER_STATUS_FILE));
    }
}

struct Frame {
    width: u32,
    height: u32,
    // Tightly packed 4-byte pixels (stride == 4 * width) in the layout the
    // consumer asked for: RGBA8 for a window, BGRx for the stream sender.
    // Video format conversion happens in the pipewire callback so the render
    // path stays trivial.
    pixels: Vec<u8>,
    // When PipeWire delivered the picture, in microseconds since the Unix
    // epoch on the clock of the machine that captured it.
    captured_micros: u64,
    // Counts the pictures of one source: PipeWire deliveries, or the sequence
    // number a stream sender gave.
    serial: u64,
}

// Pixel layout the PipeWire callback hands out. The stream sender's captures
// take their buffers from the pool it returns them to.
#[derive(Clone)]
enum CaptureLayout {
    Rgba,
    Bgrx(BufferPool),
}

fn unix_micros() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_micros() as u64)
}

// Latest-frame mailbox. PipeWire's process callback writes; the window's
// draw_fn reads. No queue, no backpressure: at <60fps the window simply
// redraws the last frame. Wrapped in Mutex instead of a channel of 1 so the
// producer never blocks if the consumer is slow.
type FrameMailbox = Arc<(Mutex<Option<Frame>>, Condvar)>;

// Puts `frame` in the mailbox and returns the one it replaced, which nobody
// took.
fn store_frame(mailbox: &FrameMailbox, frame: Frame) -> Option<Frame> {
    let (latest, ready) = &**mailbox;
    let mut latest = latest.lock().ok()?;
    let replaced = latest.replace(frame);
    ready.notify_one();
    replaced
}

fn take_frame(mailbox: &FrameMailbox) -> Option<Frame> {
    let (latest, _) = &**mailbox;
    latest.lock().ok().and_then(|mut latest| latest.take())
}

// None when the viewer has to end; `Start` ends it when no frame comes.
fn wait_for_first_frame(mailbox: &FrameMailbox, shutdown: &Shutdown) -> Option<Frame> {
    let (latest, ready) = &**mailbox;
    let mut latest = latest.lock().ok()?;
    loop {
        if let Some(frame) = latest.take() {
            return Some(frame);
        }
        if shutdown.requested() {
            return None;
        }
        // Shutdown is an atomic flag rather than a condition-variable event;
        // bounded waits make teardown responsive without spinning the UI thread.
        let (next, _) = ready.wait_timeout(latest, DISPATCH_POLL_INTERVAL).ok()?;
        latest = next;
    }
}

// Cooperative stop signal shared by every thread the viewer owns. Whatever
// ends first sets it: the user closing the window, a compositor dropping a
// connection, or the screencast stream failing. The winit loop leaves on the
// next frame and main then joins the threads and closes the connections.
struct WlState {
    output: Option<wl_output::WlOutput>,
    screencast: Option<ZkdeScreencastUnstableV1>,
    fake_input: Option<OrgKdeKwinFakeInput>,
    stream: Option<ZkdeScreencastStreamUnstableV1>,
    node_id: Option<u32>,
    failed: Option<String>,
    closed: bool,
    shutdown: Shutdown,
}

impl Dispatch<wl_registry::WlRegistry, ()> for WlState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_output" if state.output.is_none() => {
                    state.output =
                        Some(registry.bind(name, version.min(WL_OUTPUT_VERSION), qh, ()));
                }
                "zkde_screencast_unstable_v1" => {
                    state.screencast =
                        Some(registry.bind(name, version.min(SCREENCAST_VERSION), qh, ()));
                }
                "org_kde_kwin_fake_input" => {
                    state.fake_input =
                        Some(registry.bind(name, version.min(FAKE_INPUT_VERSION), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<ZkdeScreencastStreamUnstableV1, ()> for WlState {
    fn event(
        state: &mut Self,
        _: &ZkdeScreencastStreamUnstableV1,
        event: zs_stream::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zs_stream::Event::Created { node } => state.node_id = Some(node),
            // The feed is the reason the viewer exists: once KWin fails or
            // closes the stream there is nothing left to show, so shut down
            // instead of holding the window open on a stale frame.
            zs_stream::Event::Failed { error } => {
                state.failed = Some(error);
                state.shutdown.because(Cause::ConnectionLost);
            }
            zs_stream::Event::Closed => {
                state.closed = true;
                state.shutdown.because(Cause::ConnectionLost);
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(WlState: ignore wl_output::WlOutput);
wayland_client::delegate_noop!(WlState: ignore ZkdeScreencastUnstableV1);
wayland_client::delegate_noop!(WlState: ignore OrgKdeKwinFakeInput);

// Newest Num Lock state a compositor confirmed over org_kde_kwin_keystate,
// shared between the watcher thread that dispatches the key-state queue and
// the winit thread that synchronizes on focus.
#[derive(Default)]
struct NumLockWatch {
    // None until the compositor reports Num Lock for the first time.
    enabled: Option<bool>,
    // Set when the watcher's queue stops dispatching, so a waiter fails at
    // once instead of blocking on a connection that is already gone.
    ended: bool,
}

#[derive(Default)]
struct NumLockShared {
    watch: Mutex<NumLockWatch>,
    updated: Condvar,
}

impl NumLockShared {
    fn publish(&self, enabled: bool) {
        if let Ok(mut watch) = self.watch.lock() {
            watch.enabled = Some(enabled);
            self.updated.notify_all();
        }
    }

    fn end(&self) {
        if let Ok(mut watch) = self.watch.lock() {
            watch.ended = true;
            self.updated.notify_all();
        }
    }

    // Newest state the compositor confirmed, without asking it again.
    fn latest(&self, source: &str) -> anyhow::Result<bool> {
        let watch = self
            .watch
            .lock()
            .map_err(|_| anyhow::anyhow!("{source} key-state mutex poisoned"))?;
        watch
            .enabled
            .ok_or_else(|| anyhow::anyhow!("{source} compositor did not report Num Lock state"))
    }
}

struct NumLockState {
    proxy: Option<OrgKdeKwinKeystate>,
    shared: Arc<NumLockShared>,
}

impl Drop for NumLockState {
    // The dispatch thread owns this state and drops it when it stops, so a
    // waiter learns immediately that this compositor can no longer confirm
    // anything instead of waiting out the full confirmation timeout.
    fn drop(&mut self) {
        self.shared.end();
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for NumLockState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
            && interface == "org_kde_kwin_keystate"
        {
            state.proxy = Some(registry.bind(name, version.min(KEYSTATE_VERSION), qh, ()));
        }
    }
}

impl Dispatch<OrgKdeKwinKeystate, ()> for NumLockState {
    fn event(
        state: &mut Self,
        _: &OrgKdeKwinKeystate,
        event: kde_keystate::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let kde_keystate::Event::StateChanged {
            key,
            state: key_state,
        } = event
            && key == kde_keystate::Key::Numlock as u32
        {
            state
                .shared
                .publish(key_state == kde_keystate::State::Locked as u32);
        }
    }
}

struct NumLockWatcher {
    source: &'static str,
    shared: Arc<NumLockShared>,
    // Dropped last in this struct, after the fields above, so the thread is
    // joined and the key-state socket is closed when the watcher goes away.
    dispatch: DispatchThread,
}

impl NumLockWatcher {
    // KWin republishes the whole key-state set to every bound
    // org_kde_kwin_keystate resource on every LED or modifier change, so at
    // version 5 plain Shift/Ctrl/Alt/Meta typing produces events too. A
    // resource that is only read on demand therefore grows an unread backlog
    // until the compositor tears the connection down. Each watcher owns a
    // dispatch thread that services its queue for the viewer's lifetime and
    // keeps only the newest confirmed Num Lock state.
    fn spawn(conn: Connection, source: &'static str, shutdown: &Shutdown) -> anyhow::Result<Self> {
        let mut queue = conn.new_event_queue::<NumLockState>();
        let _registry = conn.display().get_registry(&queue.handle(), ());
        let shared = Arc::new(NumLockShared::default());
        let mut state = NumLockState {
            proxy: None,
            shared: Arc::clone(&shared),
        };
        queue.roundtrip(&mut state)?;
        let proxy = state.proxy.clone().ok_or_else(|| {
            anyhow::anyhow!("{source} compositor did not advertise org_kde_kwin_keystate")
        })?;
        // The compositor only pushes changes, so ask once for the current set.
        proxy.fetchStates();
        queue.roundtrip(&mut state)?;
        // Confirm the compositor answered before handing the queue to a
        // thread, so a watcher that never reports fails on its own instead of
        // tripping the shared shutdown through the thread it would own.
        shared.latest(source)?;
        Ok(Self {
            source,
            shared,
            dispatch: DispatchThread::spawn(
                format!("keystate-{source}"),
                conn,
                queue,
                state,
                shutdown,
            )?,
        })
    }

    fn latest(&self) -> anyhow::Result<bool> {
        self.shared.latest(self.source)
    }

    // Block until the compositor confirms `expected`, so callers never assume
    // an injected transition landed. The wait ends early when the watcher
    // stops or the viewer starts shutting down, and it is bounded by `timeout`
    // in every case, so a wedged compositor cannot pin the caller.
    fn wait_for(
        &self,
        expected: bool,
        timeout: Duration,
        shutdown: &Shutdown,
    ) -> anyhow::Result<()> {
        let wanted = if expected { "enabled" } else { "disabled" };
        let deadline = Instant::now() + timeout;
        let mut watch = self
            .shared
            .watch
            .lock()
            .map_err(|_| anyhow::anyhow!("{} key-state mutex poisoned", self.source))?;
        loop {
            if watch.enabled == Some(expected) {
                return Ok(());
            }
            anyhow::ensure!(
                !watch.ended,
                "{} key-state watcher stopped before confirming Num Lock {wanted}",
                self.source
            );
            anyhow::ensure!(
                !shutdown.requested(),
                "{} Num Lock confirmation dropped: the viewer is shutting down",
                self.source
            );
            let remaining = deadline.saturating_duration_since(Instant::now());
            anyhow::ensure!(
                !remaining.is_zero(),
                "{} compositor did not confirm Num Lock {wanted} within {timeout:?}",
                self.source
            );
            // Wake at least once per dispatch poll interval so a shutdown
            // request is never ignored for the whole confirmation timeout.
            let slice = remaining.min(DISPATCH_POLL_INTERVAL);
            let (guard, _) = self
                .shared
                .updated
                .wait_timeout(watch, slice)
                .map_err(|_| anyhow::anyhow!("{} key-state mutex poisoned", self.source))?;
            watch = guard;
        }
    }
}

fn evdev_code(key: evdev::KeyCode) -> u32 {
    u32::from(key.0)
}

struct NumLockSync {
    host: NumLockWatcher,
    isolated: NumLockWatcher,
    shutdown: Shutdown,
}

impl NumLockSync {
    // Drive the isolated compositor to the host's newest confirmed Num Lock
    // state. Both states come from the watchers, so this never stalls on a
    // round trip and never races the modifier traffic they are draining.
    fn apply(&self, fake_input: &OrgKdeKwinFakeInput, conn: &Connection) -> anyhow::Result<()> {
        let host_enabled = self.host.latest()?;
        if host_enabled == self.isolated.latest()? {
            return Ok(());
        }
        let code = evdev_code(evdev::KeyCode::KEY_NUMLOCK);
        fake_input.keyboard_key(code, 1);
        fake_input.keyboard_key(code, 0);
        conn.flush()?;
        self.isolated
            .wait_for(host_enabled, NUMLOCK_CONFIRM_TIMEOUT, &self.shutdown)?;
        eprintln!(
            "kwin-viewer: synchronized isolated Num Lock {}",
            if host_enabled { "enabled" } else { "disabled" }
        );
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum ClipChord {
    Copy,
    Paste,
}

// The chord the user pressed, if it is a standard copy, cut, or paste
// shortcut. `held` already includes `code`.
fn clipboard_chord(code: u32, held: &HashSet<u32>) -> Option<ClipChord> {
    use evdev::KeyCode as K;
    let any = |keys: &[K]| keys.iter().any(|key| held.contains(&evdev_code(*key)));
    if any(&[
        K::KEY_LEFTALT,
        K::KEY_RIGHTALT,
        K::KEY_LEFTMETA,
        K::KEY_RIGHTMETA,
    ]) {
        return None;
    }
    let ctrl = any(&[K::KEY_LEFTCTRL, K::KEY_RIGHTCTRL]);
    let shift = any(&[K::KEY_LEFTSHIFT, K::KEY_RIGHTSHIFT]);
    let is = |key: K| code == evdev_code(key);
    if ctrl && (is(K::KEY_C) || is(K::KEY_X) || is(K::KEY_INSERT))
        || !ctrl && shift && is(K::KEY_DELETE)
    {
        Some(ClipChord::Copy)
    } else if ctrl && is(K::KEY_V) || !ctrl && shift && is(K::KEY_INSERT) {
        Some(ClipChord::Paste)
    } else {
        None
    }
}

// The session's side of a clipboard handoff. The agent owns the isolated
// session's clipboard, so a copy made through the viewer moves to the viewer
// user's clipboard and a paste made through the viewer reads that one; the
// agent's selection is put back afterwards either way.
struct SessionClipboard {
    isolated: Arc<Clipboard>,
    restore: Option<JoinHandle<()>>,
    // Set by the next chord so a pending copy wait stops instead of blocking it.
    superseded: Arc<AtomicBool>,
}

impl SessionClipboard {
    fn connect(session_path: &std::path::Path, shutdown: &Shutdown) -> anyhow::Result<Self> {
        let isolated = Clipboard::spawn(
            Connection::from_socket(UnixStream::connect(session_path.join("wayland-0"))?)
                .map_err(|e| anyhow::anyhow!("isolated clipboard connect: {e:?}"))?,
            "isolated",
            shutdown,
        )?;
        Ok(Self {
            isolated: Arc::new(isolated),
            restore: None,
            superseded: Arc::default(),
        })
    }

    // Ends the handoff before this one and returns the agent's selection.
    fn begin(&mut self) -> anyhow::Result<ClipContents> {
        self.superseded.store(true, Ordering::Relaxed);
        if let Some(restore) = self.restore.take()
            && restore.join().is_err()
        {
            eprintln!("kwin-viewer: clipboard restore thread panicked");
        }
        self.superseded = Arc::new(AtomicBool::new(false));
        self.isolated.read()
    }

    fn finish(
        &mut self,
        restore: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
    ) -> anyhow::Result<()> {
        self.restore = Some(
            std::thread::Builder::new()
                .name("clipboard-restore".to_owned())
                .spawn(move || {
                    if let Err(error) = restore() {
                        eprintln!("kwin-viewer: clipboard handoff failed: {error:#}");
                    }
                })?,
        );
        Ok(())
    }

    // Runs before a copy or cut chord's key press reaches the session. Once
    // the session's selection changes, `deliver` takes it to the viewer
    // user's clipboard and the agent's selection returns. `deliver` answers
    // false for a selection that is not the chord's, which then stays.
    fn copy(
        &mut self,
        deliver: impl FnOnce(&Clipboard) -> anyhow::Result<bool> + Send + 'static,
    ) -> anyhow::Result<()> {
        let agent = self.begin()?;
        let isolated = Arc::clone(&self.isolated);
        let before = isolated.generation()?;
        let superseded = Arc::clone(&self.superseded);
        let pressed = Instant::now();
        self.finish(move || {
            while !isolated.wait_for_change(before, COPY_POLL)? {
                if superseded.load(Ordering::Relaxed) {
                    return Ok(());
                }
                if pressed.elapsed() >= COPY_TIMEOUT {
                    eprintln!(
                        "kwin-viewer: copy shortcut: the session clipboard did not change within {COPY_TIMEOUT:?}; the viewer user's clipboard is unchanged"
                    );
                    return Ok(());
                }
            }
            let delivered = deliver(&isolated);
            if !matches!(delivered, Ok(false)) {
                isolated.write(agent)?;
            }
            if delivered? {
                eprintln!(
                    "kwin-viewer: copy shortcut: took the session selection after {} ms and put the agent's back",
                    pressed.elapsed().as_millis()
                );
            }
            Ok(())
        })
    }

    // Runs before a paste chord's key press reaches the session, which then
    // pastes `contents`: the viewer user's clipboard.
    fn paste(&mut self, contents: ClipContents) -> anyhow::Result<()> {
        let agent = self.begin()?;
        let isolated = Arc::clone(&self.isolated);
        isolated.write(contents)?;
        let pasted = Instant::now();
        // Hand the agent's selection back once the pasting app stops
        // reading the user's.
        self.finish(move || {
            isolated.wait_for_read_since(pasted, PASTE_SETTLE, PASTE_TIMEOUT)?;
            isolated.write(agent)
        })
    }
}

// The local viewer's handoff: the viewer user's clipboard is this host's.
struct ClipboardBridge {
    host: Arc<Clipboard>,
    session: SessionClipboard,
}

impl ClipboardBridge {
    // Runs before the chord's key press reaches the session.
    fn before(&mut self, chord: ClipChord) -> anyhow::Result<()> {
        match chord {
            ClipChord::Copy => {
                let host = Arc::clone(&self.host);
                self.session
                    .copy(move |session| host.write(session.read()?).map(|()| true))
            }
            ClipChord::Paste => self.session.paste(self.host.read()?),
        }
    }
}

// How long after a copy chord a stream viewer still takes the session's
// answer: the sender's own wait for the selection to change, and the way back.
const COPY_ANSWER_TIMEOUT: Duration = Duration::from_secs(COPY_TIMEOUT.as_secs() + 5);

// What a stream viewer's socket thread needs to finish a copy chord: the
// clipboard of this machine, and the copy request still waiting for its text.
struct CopyAnswer {
    host: Arc<Clipboard>,
    // The request's number and when it went out. A text that names another
    // number, or that nobody asked for, is not taken.
    pending: Mutex<Option<(u64, Instant)>>,
}

impl CopyAnswer {
    fn pending(&self) -> std::sync::MutexGuard<'_, Option<(u64, Instant)>> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // The session's host answered copy request `id`.
    fn receive(self: &Arc<Self>, id: u64, text: Option<ClipText>) {
        let asked = {
            let mut pending = self.pending();
            let asked = pending
                .is_some_and(|(asked, at)| asked == id && at.elapsed() <= COPY_ANSWER_TIMEOUT);
            if asked {
                *pending = None;
            }
            asked
        };
        if !asked {
            eprintln!(
                "kwin-viewer: stream: ignored a clipboard text this viewer is not waiting for"
            );
            return;
        }
        let Some(text) = text else {
            eprintln!(
                "kwin-viewer: copy shortcut: the session's selection is not text of at most {} bytes; this machine's clipboard is unchanged",
                viewer_stream::CLIPBOARD_TEXT_BYTES
            );
            return;
        };
        // The compositor may take seconds to answer; frames keep arriving.
        let answer = Arc::clone(self);
        let written = std::thread::Builder::new().name("clipboard-copy".to_owned()).spawn(move || {
            match answer.host.write(text_contents(text.as_str(), false)) {
                Ok(()) => eprintln!("kwin-viewer: copy shortcut: put the session's selection on this machine's clipboard"),
                Err(error) => eprintln!("kwin-viewer: copy shortcut: this machine's clipboard: {error:#}"),
            }
        });
        if let Err(error) = written {
            eprintln!("kwin-viewer: copy shortcut: {error}");
        }
    }
}

// A stream viewer's handoff: the viewer user's clipboard is this machine's,
// and the session's is beside the sender, across the frame socket.
struct StreamClipboard {
    answer: Arc<CopyAnswer>,
    out: OpSink,
    // The longest text both ends carry, in bytes.
    limit: usize,
    copies: u64,
}

impl StreamClipboard {
    // Runs before the chord's key press is queued for the session's host, so
    // the request reaches it first.
    fn before(&mut self, chord: ClipChord) {
        let request = match chord {
            ClipChord::Copy => {
                self.copies += 1;
                *self.answer.pending() = Some((self.copies, Instant::now()));
                Request::ClipboardCopy {
                    id: self.copies,
                    max_bytes: self.limit as u64,
                }
            }
            ClipChord::Paste => {
                *self.answer.pending() = None;
                // Without a text the session pastes nothing: never the agent's
                // selection, which the user did not ask for.
                let (text, secret) = match self.answer.host.read_utf8(self.limit) {
                    Ok(Some((text, secret))) => (ClipText::new(text, self.limit), secret),
                    Ok(None) => {
                        eprintln!(
                            "kwin-viewer: paste shortcut: this machine's clipboard holds no text; nothing is pasted"
                        );
                        (None, false)
                    }
                    Err(error) => {
                        eprintln!("kwin-viewer: paste shortcut: {error:#}; nothing is pasted");
                        (None, false)
                    }
                };
                Request::ClipboardPaste {
                    secret: secret && text.is_some(),
                    text,
                }
            }
        };
        self.out.request(request);
    }
}

// The clipboard handoff of the viewer's kind.
enum ViewerClipboard {
    Local(ClipboardBridge),
    Stream(StreamClipboard),
}

impl ViewerClipboard {
    fn before(&mut self, chord: ClipChord) -> anyhow::Result<()> {
        match self {
            Self::Local(bridge) => bridge.before(chord),
            Self::Stream(bridge) => {
                bridge.before(chord);
                Ok(())
            }
        }
    }
}

// A stream sender's handoff: its session's clipboard, and the answer to the
// viewer's copy request until the picture loop sends it.
struct SenderClipboard {
    session: SessionClipboard,
    outbox: Arc<Mutex<Option<Notice>>>,
    mailbox: FrameMailbox,
}

impl SenderClipboard {
    // Stored under the mailbox lock, as a viewer's size is, so the picture
    // loop's wake-up cannot fall between its check and its wait.
    fn post(outbox: &Mutex<Option<Notice>>, mailbox: &FrameMailbox, notice: Notice) {
        let (latest, ready) = &**mailbox;
        let guard = latest.lock();
        *outbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(notice);
        drop(guard);
        ready.notify_all();
    }

    // A text message from the viewer. It is handled before the key record
    // that follows it on the socket.
    fn receive(&mut self, message: &str) {
        let Some(request) = Request::decode(message) else {
            eprintln!(
                "kwin-viewer: stream: unreadable request of {} bytes",
                message.len()
            );
            return;
        };
        let handled = match request {
            Request::ClipboardPaste { text, secret } => {
                eprintln!(
                    "kwin-viewer: paste shortcut: {}",
                    if text.is_some() {
                        "the session pastes the text of the viewer's machine, then gets the agent's selection back"
                    } else {
                        "the viewer's machine sent no text, so the session pastes nothing"
                    }
                );
                let contents =
                    text.map_or_else(Arc::default, |text| text_contents(text.as_str(), secret));
                self.session.paste(contents)
            }
            Request::ClipboardCopy { id, max_bytes } => {
                let limit = usize::try_from(max_bytes)
                    .unwrap_or(usize::MAX)
                    .min(viewer_stream::CLIPBOARD_TEXT_BYTES);
                let (outbox, mailbox) = (Arc::clone(&self.outbox), Arc::clone(&self.mailbox));
                self.session.copy(move |session| {
                    let text = match session.read_utf8(limit) {
                        // The marker is on the agent's own generated secret,
                        // never on what an application copied: the selection
                        // is not the viewer's copy, so it stays and is not sent.
                        Ok(Some((_, true))) => {
                            eprintln!("kwin-viewer: copy shortcut: the session's selection is a generated secret of the agent's; it is not sent");
                            return Ok(false);
                        }
                        Ok(Some((text, false))) => ClipText::new(text, limit),
                        Ok(None) => None,
                        Err(error) => {
                            eprintln!("kwin-viewer: copy shortcut: {error:#}");
                            None
                        }
                    };
                    if text.is_none() {
                        eprintln!("kwin-viewer: copy shortcut: the session's selection is not text of at most {limit} bytes; nothing is sent");
                    }
                    Self::post(&outbox, &mailbox, Notice::Clipboard { id, text });
                    Ok(true)
                })
            }
            // The sender's reader takes a path report before it gets here.
            Request::Path { .. } | Request::Unknown => Ok(()),
        };
        if let Err(error) = handled {
            eprintln!("kwin-viewer: clipboard handoff failed: {error:#}");
        }
    }
}

const USAGE: &str = "usage: kwin-viewer /tmp/kwin-mcp-<pid> [width height]\n       kwin-viewer --remote HOST /tmp/kwin-mcp-<pid> [width height]\n       kwin-viewer --serve /tmp/kwin-mcp-<pid> [width height]\n       kwin-viewer --stream HOST:PORT STATUS_DIR          (started by kwin-mcp viewer_open)\n       kwin-viewer --stream-serve /tmp/kwin-mcp-<pid> width height [--link-mbps N]   (started by kwin-mcp --listen)\n       kwin-viewer --version | -V\n       kwin-viewer --help | -h";

fn main() -> anyhow::Result<()> {
    let mut argv = std::env::args().skip(1).peekable();
    match argv.peek().map(String::as_str) {
        Some("-h" | "--help") => {
            println!("{USAGE}");
            Ok(())
        }
        Some("-V" | "--version") => {
            println!(
                "kwin-viewer v{}.{} ({})",
                env!("CARGO_PKG_VERSION"),
                env!("BUILD_NUMBER"),
                env!("GIT_HASH")
            );
            Ok(())
        }
        Some("--serve") => {
            argv.next();
            serve(argv)
        }
        Some("--stream-serve") => {
            argv.next();
            stream_serve(argv)
        }
        Some("--stream") => {
            argv.next();
            run_stream(argv)
        }
        Some("--remote") => {
            argv.next();
            run_remote(argv)
        }
        _ => {
            let session_dir = argv.next().ok_or_else(|| anyhow::anyhow!(USAGE))?;
            let session_path = std::path::PathBuf::from(&session_dir);
            let shutdown = Shutdown::default();
            let start = Start::new(Some(&session_path), &shutdown, DESKTOP_ANSWER)?;
            let result = start.result(run(session_dir, argv, shutdown.clone(), &start));
            write_end(&session_path, &shutdown, &result);
            result
        }
    }
}

// Virtual display size, passed by kwin-mcp at spawn. A manual invocation
// without one gets the server's default size.
fn parse_size(argv: &mut impl Iterator<Item = String>) -> anyhow::Result<(u32, u32)> {
    let mut next = |default: u32, name: &str| -> anyhow::Result<u32> {
        match argv.next() {
            Some(v) => v.parse().map_err(|e| anyhow::anyhow!("{name} '{v}': {e}")),
            None => Ok(default),
        }
    };
    let size = (
        next(kwin_mcp::VIRTUAL_SCREEN_WIDTH, "width")?,
        next(kwin_mcp::VIRTUAL_SCREEN_HEIGHT, "height")?,
    );
    anyhow::ensure!(
        size.0 > 0 && size.1 > 0,
        "viewer dimensions must be positive"
    );
    Ok(size)
}

// The link to a session's compositor: its fake_input, the PipeWire loop that
// feeds the frame mailbox, and the dispatch thread that ends the viewer when
// the screencast stream closes.
struct SessionLink {
    fake_input: OrgKdeKwinFakeInput,
    conn: Connection,
    _wl_dispatch: DispatchThread,
    pw_quit: pipewire::channel::Sender<()>,
    pw_thread: JoinHandle<()>,
}

// The media class PipeWire gives the compositor's screencast stream.
const SCREENCAST_MEDIA_CLASS: &str = "Stream/Output/Video";

// The compositor named a node that the PipeWire daemon the viewer reads does
// not have, so the compositor is connected to another daemon. No stream to
// that node can be linked here; the session manager would answer "no target
// node available" and the window would wait for a frame that never comes.
fn foreign_node_reason(node_id: u32, socket: &std::path::Path) -> String {
    format!(
        "the session compositor's screencast node {node_id} is not in the session's PipeWire daemon ({}): the compositor is connected to another PipeWire daemon, so its picture cannot reach the viewer. This happens when pipewire-0 in the session's runtime directory named the host's daemon while the compositor started. Stop this session and start a new one",
        socket.display()
    )
}

fn write_pipewire_state(path: &std::path::Path, node_id: u32, state: &str) {
    let temporary = path.with_extension("tmp");
    if std::fs::write(
        &temporary,
        serde_json::json!({"node_id": node_id, "state": state}).to_string(),
    )
    .is_ok()
    {
        let _ = std::fs::rename(temporary, path);
    }
}

impl SessionLink {
    fn connect(
        session_path: &std::path::Path,
        virt: (u32, u32),
        start: &Start,
        mailbox: &FrameMailbox,
        layout: CaptureLayout,
    ) -> anyhow::Result<Self> {
        let shutdown = &start.shutdown;
        anyhow::ensure!(
            session_path.join("wayland-0").exists(),
            "wayland-0 socket missing in {} — is the session running?",
            session_path.display()
        );
        let wayland_sock = UnixStream::connect(session_path.join("wayland-0"))?;
        let conn = Connection::from_socket(wayland_sock)
            .map_err(|e| anyhow::anyhow!("wayland connect: {e:?}"))?;
        let mut event_queue = conn.new_event_queue::<WlState>();
        let qh = event_queue.handle();
        let _registry = conn.display().get_registry(&qh, ());

        let mut state = WlState {
            output: None,
            screencast: None,
            fake_input: None,
            stream: None,
            node_id: None,
            failed: None,
            closed: false,
            shutdown: shutdown.clone(),
        };

        event_queue.roundtrip(&mut state)?;

        let output = state
            .output
            .clone()
            .ok_or_else(|| anyhow::anyhow!("compositor did not advertise wl_output"))?;
        let screencast = state.screencast.clone().ok_or_else(|| {
            anyhow::anyhow!("compositor did not advertise zkde_screencast_unstable_v1")
        })?;
        let fake_input = state.fake_input.clone().ok_or_else(|| {
            anyhow::anyhow!("compositor did not advertise org_kde_kwin_fake_input")
        })?;

        // KWin silently drops input from unauthenticated fake_input clients — no
        // error event, just nothing happens. Must be the first request on the
        // proxy, before any pointer/button/key call.
        fake_input.authenticate("kwin-viewer".into(), "live viewer input forwarding".into());

        let stream = screencast.stream_output(&output, ScPointer::Embedded.into(), &qh, ());
        state.stream = Some(stream);

        // Drive the queue until the stream either succeeds or reports failure.
        let node_id: u32 = loop {
            event_queue.blocking_dispatch(&mut state)?;
            if let Some(err) = state.failed.as_deref() {
                anyhow::bail!("zkde_screencast stream failed: {err}");
            }
            if let Some(id) = state.node_id {
                break id;
            }
        };
        eprintln!("kwin-viewer: connected to pipewire node {node_id}");

        // The pipewire loop runs on its own thread and is stopped through this
        // channel, so main can join it instead of leaving it behind on exit.
        let pipewire_sock = session_path.join("pipewire-0");
        let (pw_quit, pw_quit_rx) = pipewire::channel::channel::<()>();
        let pw_thread = {
            let mailbox = Arc::clone(mailbox);
            let start = start.clone();
            std::thread::Builder::new()
                .name("pipewire".to_owned())
                .spawn(move || {
                    if let Err(e) =
                        run_pipewire(pipewire_sock, node_id, mailbox, virt, pw_quit_rx, layout)
                    {
                        eprintln!("kwin-viewer: pipewire loop exited: {e}");
                        start.capture_failed(format!("{e:#}"));
                    }
                    // Losing the video feed ends the viewer the same way a dead
                    // wayland connection does.
                    start.shutdown.request();
                })?
        };

        // The screencast connection keeps serving the queue that carries the
        // stream's Closed and Failed events, and it stays the connection the
        // fake_input requests are sent on. Moving the real state here, instead
        // of dispatching a throwaway copy, is what lets a closed stream end the
        // viewer.
        let wl_dispatch =
            DispatchThread::spawn("screencast".to_owned(), conn, event_queue, state, shutdown)?;
        let conn = wl_dispatch.connection().clone();
        Ok(Self {
            fake_input,
            conn,
            _wl_dispatch: wl_dispatch,
            pw_quit,
            pw_thread,
        })
    }

    // Stop the PipeWire loop and wait for it. The caller has already requested
    // shutdown. `Start` knows then why the capture ended, if PipeWire ended it.
    fn close(self) {
        if self.pw_quit.send(()).is_err() {
            eprintln!("kwin-viewer: pipewire loop already gone");
        }
        if self.pw_thread.join().is_err() {
            eprintln!("kwin-viewer: pipewire thread panicked");
        }
    }
}

fn session_title_fallback(path: &std::path::Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("unknown");
    let id = name
        .strip_prefix("kwin-mcp-")
        .map(|suffix| format!("s{suffix}"))
        .unwrap_or_else(|| name.to_owned());
    format!("kwin-viewer {id}")
}
fn session_title(path: &std::path::Path) -> String {
    std::fs::read_to_string(path.join("viewer-title"))
        .unwrap_or_else(|_| session_title_fallback(path))
}

fn viewer_options(argv: impl Iterator<Item = String>) -> anyhow::Result<((u32, u32), bool)> {
    let mut args = argv.peekable();
    let before = args.next_if(|v| v == "--frameless").is_some();
    let size = parse_size(&mut args)?;
    let after = args.next_if(|v| v == "--frameless").is_some();
    anyhow::ensure!(args.next().is_none(), "{USAGE}");
    Ok((size, before || after))
}

// `shutdown` is one signal for the whole process. Every thread created here
// watches it, and every one of them sets it when its own connection ends.
fn run(
    session_dir: String,
    argv: impl Iterator<Item = String>,
    shutdown: Shutdown,
    start: &Start,
) -> anyhow::Result<()> {
    let (virt, frameless) = viewer_options(argv)?;
    let session_path = std::path::PathBuf::from(&session_dir);
    anyhow::ensure!(
        session_path.join("wayland-0").exists(),
        "wayland-0 socket missing in {session_dir} — is the session running?"
    );

    // Do NOT touch process env — env vars are process-global, and the host
    // winit/vulkan stack later inherits whatever we set, making it try to
    // connect to the container instead of the host compositor. Both the
    // wayland Connection and the pipewire Context accept explicit socket
    // paths bypassing the env entirely.

    pipewire::init();

    // A server-initiated close (viewer_close, a session stop) sends SIGTERM.
    // Catch the stop signals so the window loop leaves through its ordered
    // teardown, which releases held keys, instead of the process dying and
    // leaving a modifier stuck in the session (#1006). The handler only stores
    // an atomic, which is async-signal-safe; the loop polls it and exits.
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let shutdown = shutdown.clone();
        // SAFETY: Shutdown::request only does an atomic store.
        if let Err(error) = unsafe {
            signal_hook_registry::register(signal, move || shutdown.because(Cause::Signal))
        } {
            eprintln!("kwin-viewer: cannot catch signal {signal}: {error}");
        }
    }

    let host_numlock = NumLockWatcher::spawn(Connection::connect_to_env()?, "host", &shutdown)?;
    let host_clipboard = Clipboard::spawn(Connection::connect_to_env()?, "host", &shutdown)?;
    start.waits_for(SESSION_ANSWER);
    let isolated_numlock_sock = UnixStream::connect(session_path.join("wayland-0"))?;
    let isolated_numlock = NumLockWatcher::spawn(
        Connection::from_socket(isolated_numlock_sock)
            .map_err(|e| anyhow::anyhow!("isolated key-state connect: {e:?}"))?,
        "isolated",
        &shutdown,
    )?;
    let numlock = NumLockSync {
        host: host_numlock,
        isolated: isolated_numlock,
        shutdown: shutdown.clone(),
    };

    let clipboard = ClipboardBridge {
        host: Arc::new(host_clipboard),
        session: SessionClipboard::connect(&session_path, &shutdown)?,
    };

    let mailbox: FrameMailbox = Arc::new((Mutex::new(None), Condvar::new()));
    let link = SessionLink::connect(&session_path, virt, start, &mailbox, CaptureLayout::Rgba)?;
    numlock.apply(&link.fake_input, &link.conn)?;

    let mut input_state = InputState {
        out: InputOut::Local {
            fake_input: link.fake_input.clone(),
            conn: link.conn.clone(),
            activity: open_input_activity(&session_path)?,
            audit: KeyAudit::new(&session_path),
        },
        last_pos: None,
        held_buttons: 0,
        active_touch: None,
        held_keys: HashSet::new(),
        clipboard: Some(ViewerClipboard::Local(clipboard)),
    };

    let run_result = window_loop(
        ViewerTitle::Local(&session_path),
        start,
        &mailbox,
        &shutdown,
        virt,
        &mut input_state,
        Some((&numlock, &link.fake_input, &link.conn)),
        None,
        frameless,
    );

    // Whatever ended the window loop — the user closing it, a caught stop
    // signal, or an error — release any keys still held so a modifier does not
    // stay stuck in the session (#1006). The Wayland link is still open here.
    input_state.out.release_held("viewer exit");

    // Ordered teardown, reached on every exit including a window error, which
    // is why the run result is held instead of propagated straight away.
    // Requesting shutdown lets every dispatch thread leave its poll within
    // DISPATCH_POLL_INTERVAL; the pipewire loop is quit through its channel and
    // joined here, and dropping the link and numlock joins the remaining
    // threads and closes their sockets.
    shutdown.request();
    link.close();
    run_result
}

// The viewer window: shows the latest frame from the mailbox and forwards the
// window's input through `input_state`. `start` has the directory where a viewer
// that kwin-mcp started reports readiness; `--remote` has none. `stream`
// collects what a `--stream` viewer presented.
enum ViewerTitle<'a> {
    Local(&'a std::path::Path),
    Remote(&'a Mutex<String>, &'a str),
}
impl ViewerTitle<'_> {
    fn text(&self) -> String {
        match self {
            Self::Local(path) => session_title(path),
            Self::Remote(title, host) => {
                let title = title
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                format!("{title} ({host})")
            }
        }
    }
}

// The session's pixels are 8-bit sRGB-encoded values, uploaded to an
// R8G8B8A8_UNORM image. A UNORM swapchain takes them from a blit unchanged
// (only the channel order follows the format), where an _SRGB swapchain
// format would run them through the transfer curve. The sRGB non-linear
// colour space tells the compositor they are sRGB-encoded, which is what the
// session rendered. The first such format the surface offers is used, then
// the first UNORM one, then the surface's first.
fn exact_surface_format(formats: &[vk::SurfaceFormatKHR]) -> vk::SurfaceFormatKHR {
    let rank = |format: &vk::SurfaceFormatKHR| {
        let unorm = matches!(
            format.format,
            vk::Format::B8G8R8A8_UNORM | vk::Format::R8G8B8A8_UNORM
        );
        match (
            unorm,
            format.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR,
        ) {
            (true, true) => 0,
            (true, false) => 1,
            (false, _) => 2,
        }
    };
    let chosen = formats
        .iter()
        .min_by_key(|format| rank(format))
        .copied()
        .unwrap_or_default();
    eprintln!(
        "kwin-viewer: swapchain {}{}",
        surface_text(chosen),
        if rank(&chosen) == 0 {
            ": session pixels are presented unchanged"
        } else {
            ": NOT an 8-bit UNORM sRGB surface, colours may be converted"
        }
    );
    chosen
}

fn surface_text(surface: vk::SurfaceFormatKHR) -> String {
    format!("{:?} {:?}", surface.format, surface.color_space)
}

#[allow(clippy::too_many_arguments)]
fn window_loop(
    title: ViewerTitle<'_>,
    start: &Start,
    mailbox: &FrameMailbox,
    shutdown: &Shutdown,
    virt: (u32, u32),
    input_state: &mut InputState,
    numlock: Option<(&NumLockSync, &OrgKdeKwinFakeInput, &Connection)>,
    stream: Option<&StreamStats>,
    frameless: bool,
) -> anyhow::Result<()> {
    let status_dir = start.dir.as_deref();
    start.waits_for(WINDOW_SIZE);
    let initial_title = title.text();
    let initial_scale = (INITIAL_VIEWER_WIDTH / f64::from(virt.0))
        .min(INITIAL_VIEWER_HEIGHT / f64::from(virt.1))
        .min(1.0);
    let initial_size = LogicalSize::new(
        f64::from(virt.0) * initial_scale,
        f64::from(virt.1) * initial_scale,
    );
    let surface = Arc::new(Mutex::new(None::<vk::SurfaceFormatKHR>));
    let window = WindowBuilder::default()
        .window(|wa| {
            wa.with_name(APPLICATION_ID, APPLICATION_ID)
                .with_title(&initial_title)
                .with_inner_size(initial_size)
                .with_decorations(!frameless)
        })
        // Mailbox presentation: a present never waits for the compositor to
        // show the previous one, which it does not do while the window is
        // not shown. Redraws of a shown window still follow the compositor's
        // frame callbacks, one per refresh.
        .v_sync(false)
        .desired_surface_format({
            let surface = Arc::clone(&surface);
            move |formats| {
                let chosen = exact_surface_format(formats);
                *surface
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(chosen);
                chosen
            }
        })
        .build()?;
    let device = Arc::clone(&window.device);

    // Source image + its GPU upload buffer are recreated on size change.
    // Starting as None so the first frame triggers allocation.
    let mut src_image: Option<Arc<Image>> = None;
    let mut src_dims: (u32, u32) = (0, 0);
    let ready_reported = Cell::new(false);
    let first_frame_queued = Cell::new(false);
    let mut first_host_redraw = false;
    let mut first_frame_consumed = false;
    let last_status_heartbeat = Cell::new(Instant::now());
    let window_closed = Cell::new(false);
    let mut shown_title = initial_title;
    let mut next_title_check = Instant::now();
    let mut aspect = ViewerAspect::new(virt);
    let resized = Cell::new(None::<(PhysicalSize<u32>, Instant)>);

    let remote_output = match &input_state.out {
        InputOut::Local { .. } => None,
        InputOut::Remote(sink) => Some(sink.clone()),
    };
    // A stream sender scales to the drawable size, so it is told at the first
    // draw and whenever it changes.
    let reported_size = Cell::new(None::<(u32, u32)>);
    let report_size = |size: PhysicalSize<u32>| {
        let Some(OpSink::Socket(..)) = remote_output.as_ref() else {
            return;
        };
        let size = (size.width, size.height);
        if size.0 == 0 || size.1 == 0 || reported_size.get() == Some(size) {
            return;
        }
        reported_size.set(Some(size));
        eprintln!(
            "kwin-viewer: stream: drawable size {}x{} reported to the sender",
            size.0, size.1
        );
        if let Some(sink) = remote_output.as_ref() {
            sink.send(Op::Size(size.0, size.1));
        }
    };
    // Capture time of the picture staged by the current draw, until its
    // submission is counted.
    // With it, whether that draw was one the compositor did not ask for.
    let staged_capture = Cell::new(None::<(u64, bool)>);
    // The swapchain format the stream's counters already name.
    let noted_surface = Cell::new(None::<vk::SurfaceFormatKHR>);
    // When the window last handed a picture over, and whether the draw now
    // running is one the idle callback asked for because the compositor asks for
    // none. A draw can take long, the first one waits for the session's first
    // picture, and that time is no silence of the compositor (#1134).
    let last_draw = Cell::new(Instant::now());
    let unshown_draw = Cell::new(false);
    let mut draw_frame = |mut frame: FrameContext<'_>| {
        // Leave as soon as anything the viewer depends on has ended, so the
        // window never sits on a dead session and main can join the threads.
        if shutdown.requested() {
            frame.exit();
            return;
        }
        let unshown = unshown_draw.take();
        report_size(frame.window.inner_size());

        if !first_host_redraw {
            first_host_redraw = true;
            eprintln!("kwin-viewer: first host window redraw");
            start.waits_for(FIRST_PICTURE);
        }
        if let Some((size, at)) = resized.get()
            && at.elapsed() >= RESIZE_SETTLE
        {
            resized.set(None);
            aspect.resize(frame.window, size);
        }
        if Instant::now() >= next_title_check {
            let next = title.text();
            if next != shown_title {
                frame.window.set_title(&next);
                shown_title = next;
            }
            next_title_check = Instant::now() + Duration::from_millis(250);
        }
        // Consume the latest frame if one arrived; upload into src_image.
        // Retain src_image across frames so when the mailbox is momentarily
        // empty we still re-blit the last known picture instead of flashing
        // black.
        let latest = if first_frame_queued.get() {
            take_frame(mailbox)
        } else {
            let Some(first) = wait_for_first_frame(mailbox, shutdown) else {
                frame.exit();
                return;
            };
            Some(first)
        };
        let mut session_frame_queued = false;
        if let Some(f) = latest {
            if !first_frame_consumed {
                first_frame_consumed = true;
                eprintln!("kwin-viewer: first PipeWire frame consumed by host window");
                start.waits_for(FIRST_DRAW);
            }
            if src_dims != (f.width, f.height) {
                let info = ImageInfo::image_2d(
                    f.width,
                    f.height,
                    vk::Format::R8G8B8A8_UNORM,
                    vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST,
                );
                match Image::create(&device, info) {
                    Ok(img) => {
                        src_image = Some(Arc::new(img));
                        src_dims = (f.width, f.height);
                    }
                    Err(e) => eprintln!("kwin-viewer: image alloc failed: {e:?}"),
                }
            }
            if let Some(image) = src_image.as_ref() {
                match Buffer::create_from_slice(
                    &device,
                    vk::BufferUsageFlags::TRANSFER_SRC,
                    &f.pixels,
                ) {
                    Ok(staging) => {
                        let staging_node = frame.render_graph.bind_node(staging);
                        let image_node = frame.render_graph.bind_node(image);
                        frame
                            .render_graph
                            .copy_buffer_to_image(staging_node, image_node);
                        session_frame_queued = true;
                        staged_capture.set(Some((f.captured_micros, unshown)));
                    }
                    Err(e) => eprintln!("kwin-viewer: staging buffer failed: {e:?}"),
                }
            }
            if let Some(stream) = stream {
                stream.shown(f);
            }
        }
        let chosen = *surface
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if chosen != noted_surface.get() {
            noted_surface.set(chosen);
            if let (Some(stream), Some(chosen)) = (stream, chosen) {
                stream.surface(&surface_text(chosen));
            }
        }

        if let Some(image) = src_image.as_ref() {
            let image_node = frame.render_graph.bind_node(image);
            // A picture of the window's own size is copied texel for texel;
            // any other size is interpolated.
            let filter = if src_dims == (frame.width, frame.height) {
                vk::Filter::NEAREST
            } else {
                vk::Filter::LINEAR
            };
            frame
                .render_graph
                .blit_image(image_node, frame.swapchain_image, filter);
            if session_frame_queued {
                first_frame_queued.set(true);
            }
        } else {
            frame.render_graph.clear_color_image(frame.swapchain_image);
        }

        // winit on Wayland won't re-fire RedrawRequested on its own once it
        // decides the queue is idle, and screen-13-window's about_to_wait
        // hook doesn't reliably keep the pump running when no input events
        // are arriving. Explicitly requesting a redraw each frame guarantees
        // PipeWire's async frame arrivals get picked up.
        frame.window.request_redraw();
    };
    window.run_with_submission_idle_and_event_callbacks(
        &mut draw_frame,
        || {
            last_draw.set(Instant::now());
            if let Some((captured, unshown)) = staged_capture.take()
                && let Some(stream) = stream
            {
                stream.presented(captured, unshown);
            }
            if !ready_reported.get() && first_frame_queued.get() {
                ready_reported.set(true);
                start.done();
                eprintln!("kwin-viewer: first frame submitted for presentation");
                if let Some(dir) = status_dir {
                    write_status(
                        dir,
                        "ready",
                        "first session frame render submitted to the host window",
                    );
                }
                last_status_heartbeat.set(Instant::now());
                if let Some(sink) = remote_output.as_ref() {
                    sink.send(Op::Presented);
                }
            } else if ready_reported.get()
                && !window_closed.get()
                && last_status_heartbeat.get().elapsed() >= VIEWER_STATUS_HEARTBEAT
            {
                if let Some(dir) = status_dir {
                    write_status(dir, "ready", "host window is showing the session");
                }
                last_status_heartbeat.set(Instant::now());
            }
        },
        Some(UNSHOWN_DRAW_POLL),
        || {
            if ready_reported.get()
                && !window_closed.get()
                && last_status_heartbeat.get().elapsed() >= VIEWER_STATUS_HEARTBEAT
            {
                if let Some(dir) = status_dir {
                    write_status(dir, "ready", "host window event loop is responsive");
                }
                last_status_heartbeat.set(Instant::now());
            }
            // The compositor asks for no redraw while it does not show the
            // window. A frame that has waited this long is drawn without one.
            // The same draw is where the window leaves when the viewer has to
            // end, also a window that has not drawn yet.
            let waiting = mailbox.0.lock().is_ok_and(|frame| frame.is_some());
            let draw = shutdown.requested()
                || draws_unshown(first_frame_queued.get(), waiting, last_draw.get().elapsed());
            unshown_draw.set(draw);
            draw
        },
        |window, event| {
            // Input and focus-loss releases must run even when a minimized surface
            // receives no redraws. The idle heartbeat follows this same event loop.
            if matches!(event, WindowEvent::CloseRequested) {
                window_closed.set(true);
                if let Some(dir) = status_dir {
                    write_status(dir, "closed", "host window closed");
                }
                shutdown.because(Cause::WindowClosed);
            }
            if let WindowEvent::Resized(size) = event {
                resized.set(Some((*size, Instant::now())));
                report_size(*size);
            }
            let size = window.inner_size();
            forward_input(event, (size.width, size.height), virt, input_state, numlock);
            true
        },
    )?;
    Ok(())
}

// Follow the changed edge instead of undoing a vertical drag with a width-only
// correction. Window and input dimensions remain physical pixels.
struct ViewerAspect {
    source: (u32, u32),
    previous: Option<PhysicalSize<u32>>,
    requested: Option<(PhysicalSize<u32>, PhysicalSize<u32>)>,
}

impl ViewerAspect {
    fn new(source: (u32, u32)) -> Self {
        Self {
            source,
            previous: None,
            requested: None,
        }
    }

    fn resize(&mut self, window: &winit::window::Window, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        let previous = self.previous.replace(size);
        let height = (u64::from(size.width) * u64::from(self.source.1)
            + u64::from(self.source.0) / 2)
            / u64::from(self.source.0);
        let width = (u64::from(size.height) * u64::from(self.source.0)
            + u64::from(self.source.1) / 2)
            / u64::from(self.source.1);
        let height = u32::try_from(height.clamp(1, u64::from(u32::MAX))).unwrap_or(u32::MAX);
        let width = u32::try_from(width.clamp(1, u64::from(u32::MAX))).unwrap_or(u32::MAX);
        if height == size.height || width == size.width {
            self.requested = None;
            return;
        }
        let follow_width = match previous {
            Some(old) => {
                u64::from(size.width.abs_diff(old.width)) * u64::from(old.height)
                    >= u64::from(size.height.abs_diff(old.height)) * u64::from(old.width)
            }
            None => height <= size.height,
        };
        let target = if follow_width {
            PhysicalSize::new(size.width, height)
        } else {
            PhysicalSize::new(width, size.height)
        };
        if self.requested == Some((size, target)) {
            return;
        }
        self.requested = Some((size, target));
        let applied = window.request_inner_size(target);
        eprintln!(
            "kwin-viewer: aspect resize configured={}x{} requested={}x{} applied={applied:?}",
            size.width, size.height, target.width, target.height
        );
    }
}

// Wire format between `--serve` (on the host that runs the session) and
// `--remote` (on the host with the screen), carried over one ssh stdio pipe.
// Server to client: WIRE_FRAME, a u32 little-endian length, then a PNG of the
// frame. WIRE_TITLE uses the same length prefix followed by UTF-8 title text.
// Client to server: fixed 17-byte input records (see Op::encode).
const WIRE_FRAME: u8 = 1;
const WIRE_TITLE: u8 = 2;

fn write_title(out: &mut impl Write, title: &str) -> anyhow::Result<()> {
    out.write_all(&[WIRE_TITLE])?;
    out.write_all(&u32::try_from(title.len())?.to_le_bytes())?;
    out.write_all(title.as_bytes())?;
    out.flush()?;
    Ok(())
}

// Frames are sent at most this often; the mailbox keeps only the newest.
const SERVE_FRAME_INTERVAL: Duration = Duration::from_millis(100);
const SERVE_IDLE_POLL: Duration = Duration::from_millis(20);

fn write_frame(out: &mut impl Write, frame: &Frame) -> anyhow::Result<()> {
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, frame.width, frame.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder.set_filter(png::FilterType::Sub);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&frame.pixels)?;
    }
    out.write_all(&[WIRE_FRAME])?;
    out.write_all(&u32::try_from(png_bytes.len())?.to_le_bytes())?;
    out.write_all(&png_bytes)?;
    out.flush()?;
    Ok(())
}

// Read one frame; None when the stream ends.
fn read_frame(
    input: &mut impl Read,
    title: Option<&Mutex<String>>,
) -> anyhow::Result<Option<Frame>> {
    loop {
        let mut head = [0u8; 5];
        match input.read_exact(&mut head) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        anyhow::ensure!(
            matches!(head[0], WIRE_FRAME | WIRE_TITLE),
            "unknown message type {}",
            head[0]
        );
        let length = usize::try_from(u32::from_le_bytes([head[1], head[2], head[3], head[4]]))?;
        anyhow::ensure!(length <= 64 << 20, "frame of {length} bytes is too large");
        let mut payload = vec![0u8; length];
        input.read_exact(&mut payload)?;
        if head[0] == WIRE_TITLE {
            let text = String::from_utf8(payload)?;
            if let Some(title) = title {
                *title
                    .lock()
                    .map_err(|_| anyhow::anyhow!("viewer title lock poisoned"))? = text;
            }
            continue;
        }
        let mut reader = png::Decoder::new(Cursor::new(payload)).read_info()?;
        let mut rgba = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut rgba)?;
        rgba.truncate(info.buffer_size());
        return Ok(Some(Frame {
            width: info.width,
            height: info.height,
            pixels: rgba,
            captured_micros: unix_micros(),
            serial: 0,
        }));
    }
}

// Run on the host that owns the session: no window. Streams the session's
// frames to stdout and applies each input record read from stdin immediately.
fn serve(mut argv: impl Iterator<Item = String>) -> anyhow::Result<()> {
    let session_dir = argv.next().ok_or_else(|| anyhow::anyhow!(USAGE))?;
    let virt = parse_size(&mut argv)?;
    let session_path = std::path::PathBuf::from(&session_dir);
    pipewire::init();
    let shutdown = Shutdown::default();
    let start = Start::new(Some(&session_path), &shutdown, SESSION_ANSWER)?;
    let mailbox: FrameMailbox = Arc::new((Mutex::new(None), Condvar::new()));
    let link = SessionLink::connect(&session_path, virt, &start, &mailbox, CaptureLayout::Rgba)?;
    let input = InputOut::Local {
        fake_input: link.fake_input.clone(),
        conn: link.conn.clone(),
        activity: open_input_activity(&session_path)?,
        audit: KeyAudit::new(&session_path),
    };

    // Input records come in until the client's ssh pipe closes. The thread
    // blocks in read, so it is left to end with the process.
    {
        let (input, shutdown) = (input, shutdown.clone());
        let session_path = session_path.clone();
        std::thread::Builder::new()
            .name("remote-input".to_owned())
            .spawn(move || {
                let mut stdin = std::io::stdin().lock();
                while let Ok(Some(op)) = Op::decode(&mut stdin) {
                    if matches!(op, Op::Presented) {
                        write_status(
                            &session_path,
                            "ready",
                            "remote viewer submitted its first frame for presentation",
                        );
                    } else {
                        input.send(op);
                    }
                }
                // The client's ssh pipe closed: the remote viewer is gone.
                // Release anything it left held before the capture ends (#1006).
                input.release_held("remote viewer disconnect");
                shutdown.request();
            })?;
    }

    start.waits_for(FIRST_PICTURE);
    let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
    let mut result = Ok(());
    let mut sent_title = String::new();
    while !shutdown.requested() {
        let title = session_title(&session_path);
        if title != sent_title {
            if let Err(error) = write_title(&mut stdout, &title) {
                result = Err(error);
                break;
            }
            sent_title = title;
        }
        let latest = take_frame(&mailbox);
        match latest {
            Some(frame) => {
                if start.done() {
                    write_status(&session_path, "starting", SENT_PICTURE);
                }
                if let Err(error) = write_frame(&mut stdout, &frame) {
                    result = Err(error);
                    break;
                }
                std::thread::sleep(SERVE_FRAME_INTERVAL);
            }
            None => std::thread::sleep(SERVE_IDLE_POLL),
        }
    }
    shutdown.request();
    link.close();
    let result = start.result(result);
    match &result {
        Ok(()) => write_status(&session_path, "closed", "remote viewer disconnected"),
        Err(error) => write_status(&session_path, "failed", &error.to_string()),
    }
    result
}

// Run on the host with the screen: opens the window and starts `--serve` on
// HOST over ssh. The session keeps running where it is.
/// The Wayland socket of the desktop session in `runtime`, found the way a login
/// finds it: the first `wayland-N` there that still accepts a connection.
fn find_wayland_socket(runtime: &std::path::Path) -> Option<String> {
    let mut names: Vec<String> = std::fs::read_dir(runtime)
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| {
            name.strip_prefix("wayland-").is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
            })
        })
        .collect();
    names.sort();
    names
        .into_iter()
        .find(|name| UnixStream::connect(runtime.join(name)).is_ok())
}

/// `--remote` runs on the machine with the screen, often from an SSH shell that
/// has no display variables although the machine's desktop session is up. Point
/// winit at that session. The local viewer never does this: its environment is
/// set up by kwin-mcp, and a host display must not leak into it.
fn ensure_host_display() -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let present = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    if present("WAYLAND_DISPLAY") || present("WAYLAND_SOCKET") || present("DISPLAY") {
        return Ok(());
    }
    let runtime = match std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()) {
        Some(runtime) => PathBuf::from(runtime),
        None => PathBuf::from(format!(
            "/run/user/{}",
            std::fs::metadata("/proc/self")?.uid()
        )),
    };
    let socket = find_wayland_socket(&runtime).ok_or_else(|| {
        anyhow::anyhow!(
            "no display: WAYLAND_DISPLAY, WAYLAND_SOCKET and DISPLAY are unset and {} has no live wayland-N socket. Run this on the machine whose screen should show the session, from its desktop session or with that session's XDG_RUNTIME_DIR and WAYLAND_DISPLAY set",
            runtime.display()
        )
    })?;
    eprintln!(
        "kwin-viewer: no display variables set; using {socket} in {}",
        runtime.display()
    );
    // SAFETY: this runs first in `--remote`, before any thread exists, so nothing
    // can read the environment while it changes.
    unsafe {
        std::env::set_var("XDG_RUNTIME_DIR", &runtime);
        std::env::set_var("WAYLAND_DISPLAY", &socket);
    }
    Ok(())
}

fn run_remote(mut argv: impl Iterator<Item = String>) -> anyhow::Result<()> {
    ensure_host_display()?;
    let host = argv.next().ok_or_else(|| anyhow::anyhow!(USAGE))?;
    let session_dir = argv.next().ok_or_else(|| anyhow::anyhow!(USAGE))?;
    let (virt, frameless) = viewer_options(argv)?;
    let plain = |text: &str| {
        !text.is_empty()
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./@:".contains(c))
    };
    anyhow::ensure!(
        plain(&host) && plain(&session_dir),
        "host and session directory must be plain names"
    );
    let remote_bin = std::env::var("KWIN_VIEWER_REMOTE_BIN")
        .ok()
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|path| path.display().to_string())
        })
        .ok_or_else(|| {
            anyhow::anyhow!("cannot locate the remote kwin-viewer; set KWIN_VIEWER_REMOTE_BIN")
        })?;
    anyhow::ensure!(
        plain(&remote_bin),
        "remote kwin-viewer path must be a plain name"
    );
    let shutdown = Shutdown::default();
    let mailbox: FrameMailbox = Arc::new((Mutex::new(None), Condvar::new()));
    let title = Arc::new(Mutex::new(session_title_fallback(std::path::Path::new(
        &session_dir,
    ))));
    // Carry the session input log path to the `--serve` side, if the caller set
    // it, so the keys it injects are appended to the same log there (#1006).
    let input_log = std::env::var("KWIN_MCP_INPUT_LOG")
        .ok()
        .filter(|value| plain(value));
    let mut command = std::process::Command::new("ssh");
    command
        .args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ServerAliveInterval=10",
            "-o",
            "ServerAliveCountMax=3",
        ])
        .arg(&host);
    if let Some(log) = &input_log {
        // `env VAR=value cmd` sets it for the remote command only.
        command.arg("env").arg(format!("KWIN_MCP_INPUT_LOG={log}"));
    }
    let mut child = command
        .arg(&remote_bin)
        .args([
            "--serve",
            &session_dir,
            &virt.0.to_string(),
            &virt.1.to_string(),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("ssh stdin missing"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("ssh stdout missing"))?;

    let reader = {
        let title = Arc::clone(&title);
        let (mailbox, shutdown) = (Arc::clone(&mailbox), shutdown.clone());
        std::thread::Builder::new()
            .name("remote-frames".to_owned())
            .spawn(move || {
                loop {
                    match read_frame(&mut stdout, Some(&title)) {
                        Ok(Some(frame)) => {
                            store_frame(&mailbox, frame);
                        }
                        Ok(None) => break,
                        Err(error) => {
                            eprintln!("kwin-viewer: remote stream ended: {error:#}");
                            break;
                        }
                    }
                }
                shutdown.request();
            })?
    };

    let mut input_state = InputState {
        out: InputOut::Remote(OpSink::Pipe(Arc::new(Mutex::new(stdin)))),
        last_pos: None,
        held_buttons: 0,
        active_touch: None,
        held_keys: HashSet::new(),
        clipboard: None,
    };
    let start = Start::new(None, &shutdown, WINDOW_SIZE)?;
    let result = start.result(window_loop(
        ViewerTitle::Remote(&title, &host),
        &start,
        &mailbox,
        &shutdown,
        virt,
        &mut input_state,
        None,
        None,
        frameless,
    ));
    shutdown.request();
    // Closing the pipe ends `--serve` on the far side; ssh then exits.
    drop(input_state);
    let _ = child.kill();
    let _ = child.wait();
    if reader.join().is_err() {
        eprintln!("kwin-viewer: remote frame thread panicked");
    }
    result
}

// ── Remote viewer stream ────────────────────────────────────────────────────
// `--stream-serve` beside the session and `--stream` on the machine with the
// screen, joined by one WebSocket. kwin_mcp::viewer_stream documents what the
// socket carries and the rule that picks each picture's encoding.

const STREAM_REPORT_INTERVAL: Duration = Duration::from_secs(1);
// While the screen is unchanged the sender wakes this often for the window
// title and its own deadlines.
const STREAM_IDLE_POLL: Duration = Duration::from_millis(250);
// The sender speaks first, once the listener has handed it the socket.
const STREAM_HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const STREAM_CLOSE_TIMEOUT: Duration = Duration::from_millis(500);
// While a message waits for a slow or stalled viewer, the sender looks this
// often whether the stream has ended.
const STREAM_SEND_POLL: Duration = Duration::from_millis(100);
// Capture buffers kept for the next captures instead of being freed.
const CAPTURE_POOL_BUFFERS: usize = 3;
// Input records a viewer may have waiting for the session's host. A host that
// stopped reading them ends the stream instead of growing the queue.
const STREAM_INPUT_QUEUE: usize = 4096;

type FrameSink = futures::stream::SplitSink<remote::FrameSocket, Message>;

// One worker drives the socket; pictures are coded on the calling thread and
// the stream's picture workers.
fn stream_runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("frame-socket")
        .enable_all()
        .build()?)
}

fn codec_threads() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

fn megabits(bits: u64) -> f64 {
    bits as f64 / 1e6
}

fn bits_per_pixel(bpp_x16: u16) -> f64 {
    f64::from(bpp_x16) / 16.0
}

fn milliseconds(micros: u64, count: u64) -> f64 {
    micros as f64 / 1e3 / count.max(1) as f64
}

fn mode_text(mode: Mode) -> String {
    match mode {
        Mode::Raw => "raw".to_owned(),
        Mode::Dsc { bpp_x16 } => format!("dsc at {:.2} bpp", bits_per_pixel(bpp_x16)),
    }
}

// Pixel buffers of captures that are no longer needed, for the captures to come.
type BufferPool = Arc<Mutex<Vec<Vec<u8>>>>;

fn recycle(pool: &BufferPool, buffer: Vec<u8>) {
    let mut pool = pool
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if pool.len() < CAPTURE_POOL_BUFFERS {
        pool.push(buffer);
    }
}

fn recycled(pool: &BufferPool) -> Vec<u8> {
    pool.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pop()
        .unwrap_or_default()
}

// What the viewer told the sender.
struct ViewerLink {
    // Drawable size in physical pixels; None until the first report.
    size: Mutex<Option<(u32, u32)>>,
    presented: AtomicBool,
}

impl ViewerLink {
    fn size(&self) -> Option<(u32, u32)> {
        *self
            .size
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // Stored under the mailbox lock, which the sender holds from its check of
    // the size until it waits, so the wake-up cannot fall between the two.
    fn resize(&self, mailbox: &FrameMailbox, size: (u32, u32)) {
        let (latest, ready) = &**mailbox;
        let guard = latest.lock();
        *self
            .size
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(size);
        drop(guard);
        ready.notify_all();
    }
}

struct DscStream {
    size: (u32, u32),
    encoder: dsc::Encoder,
    // Whether the viewer has the current picture parameter set.
    pps_sent: bool,
}

// What went out since the last log line.
#[derive(Default)]
struct SendWindow {
    frames: u64,
    raw: u64,
    settles: u64,
    bytes: u64,
    pps: u64,
    // Captures identical to the picture already sent.
    unchanged: u64,
    // Captures replaced by a newer one before the sender was free.
    dropped: u64,
    scale: Duration,
    // Packing a raw picture or encoding a DSC one.
    prepare: Duration,
    // From handing a picture to the socket until its last byte left.
    wire: Duration,
    slowest: Duration,
}

// The scaler for the sizes of the last picture.
struct SizedScaler {
    source: (u32, u32),
    target: (u32, u32),
    scaler: viewer_stream::Scaler,
}

// The stream ended while a message waited for the viewer.
#[derive(Debug, thiserror::Error)]
#[error("the stream ended while a message waited for the viewer")]
struct StreamEnded;

// A picture on the wire, as the listener's scheduler knows it
// (links::Report::Wire): from the moment the socket has the picture until
// its last byte has left, but not while the socket sends nothing, because
// the viewer takes nothing or the path is dead. Such a stream would hold
// its part of the link, unused, until the kernel gives the connection up.
struct OnWire<'a> {
    share: &'a ShareLink,
    probe: &'a std::net::TcpStream,
    started: Instant,
    looked: Instant,
    told: bool,
}

impl<'a> OnWire<'a> {
    // A socket that has sent no data for this long is stalled.
    const STALLED_AFTER: Duration = links::SHARE_LINGER;
    const LOOK_EVERY: Duration = Duration::from_millis(50);

    fn begin(share: &'a ShareLink, probe: &'a std::net::TcpStream) -> Self {
        share.report(links::Report::Wire(true));
        let now = Instant::now();
        Self {
            share,
            probe,
            started: now,
            looked: now,
            told: true,
        }
    }

    // Tells the scheduler when the socket stalled or sends again.
    fn look(&mut self) {
        if self.started.elapsed() < Self::STALLED_AFTER || self.looked.elapsed() < Self::LOOK_EVERY
        {
            return;
        }
        self.looked = Instant::now();
        let sending = !viewer_stream::since_data_sent(self.probe)
            .is_ok_and(|idle| idle >= Self::STALLED_AFTER);
        if sending != self.told {
            self.told = sending;
            self.share.report(links::Report::Wire(sending));
        }
    }
}

impl Drop for OnWire<'_> {
    fn drop(&mut self) {
        if self.told {
            self.share.report(links::Report::Wire(false));
        }
    }
}

// Sends `message` and returns once its last byte has left for the viewer, or
// with an error when the socket or the stream ended first. A viewer that
// takes nothing holds the sender here: nothing queues behind the message.
// With `share`, the message is a picture, which the listener's scheduler
// counts as on the wire meanwhile.
fn deliver(
    runtime: &tokio::runtime::Runtime,
    sink: &mut FrameSink,
    probe: &std::net::TcpStream,
    shutdown: &Shutdown,
    message: Message,
    share: Option<&ShareLink>,
) -> anyhow::Result<()> {
    use futures::SinkExt;
    let mut on_wire = share.map(|share| OnWire::begin(share, probe));
    runtime.block_on(async {
        let mut send = std::pin::pin!(sink.send(message));
        loop {
            tokio::select! {
                sent = &mut send => break sent.map_err(anyhow::Error::from),
                () = tokio::time::sleep(STREAM_SEND_POLL) => {
                    if shutdown.requested() {
                        break Err(StreamEnded.into());
                    }
                    if let Some(on_wire) = on_wire.as_mut() {
                        on_wire.look();
                    }
                }
            }
        }
    })?;
    // The library has written the message to the socket; the kernel still
    // holds what the link or the viewer has not taken.
    while viewer_stream::unsent_bytes(probe).is_ok_and(|unsent| unsent > 0) {
        if shutdown.requested() {
            return Err(StreamEnded.into());
        }
        if let Some(on_wire) = on_wire.as_mut() {
            on_wire.look();
        }
        std::thread::sleep(viewer_stream::LINK_SAMPLE_TIME);
    }
    Ok(())
}

// How long a sender waits for the listener's first grant.
const SHARE_FIRST_GRANT_WAIT: Duration = Duration::from_secs(1);

// A frame sender's word from the listener on what its stream may send
// (kwin_mcp::links): the listener divides the interface's budget among the
// senders that have a picture on the wire. The listener's socket is this
// process's standard output. Without one (an unlimited link, a listener that
// predates the sharing) the stream has the whole budget, as a stream alone has.
#[derive(Clone)]
struct ShareLink {
    grant: Arc<Mutex<links::Grant>>,
    changed: Arc<AtomicBool>,
    reports: Option<Arc<Mutex<std::os::unix::net::UnixStream>>>,
    // Without a scheduler: the budget and the frame socket, for a viewer
    // that reports a slower link of its own.
    alone: Option<(Option<u64>, Arc<std::net::TcpStream>)>,
}

impl ShareLink {
    // `frames` is the frame socket, which every grant paces.
    fn connect(budget: Option<u64>, frames: &std::net::TcpStream) -> Self {
        use nix::sys::socket::{AddressFamily, SockaddrLike, SockaddrStorage, getsockname};
        use std::io::Read;
        use std::os::fd::{AsFd, AsRawFd};
        let whole = links::Grant {
            pace: budget.unwrap_or(0),
            share: budget.unwrap_or(0),
            streams: 1,
        };
        let mut link = Self {
            grant: Arc::new(Mutex::new(whole)),
            changed: Arc::new(AtomicBool::new(false)),
            reports: None,
            alone: frames
                .try_clone()
                .ok()
                .map(|frames| (budget, Arc::new(frames))),
        };
        let Some(budget) = budget else { return link };
        let stdout = std::io::stdout();
        let shared = getsockname::<SockaddrStorage>(stdout.as_fd().as_raw_fd())
            .is_ok_and(|name| name.family() == Some(AddressFamily::Unix));
        let listener = shared
            .then(|| stdout.as_fd().try_clone_to_owned().ok())
            .flatten()
            .map(std::os::unix::net::UnixStream::from);
        let (Some(listener), Ok(frames)) = (listener, frames.try_clone()) else {
            eprintln!(
                "kwin-viewer: stream: no link scheduler; this stream paces itself to the whole budget"
            );
            return link;
        };
        let mut record = [0u8; links::GRANT_BYTES];
        let _ = listener.set_read_timeout(Some(SHARE_FIRST_GRANT_WAIT));
        if let Err(error) = (&listener).read_exact(&mut record) {
            eprintln!(
                "kwin-viewer: stream: the link scheduler granted nothing ({error}); this stream paces itself to the whole budget"
            );
            return link;
        }
        let _ = listener.set_read_timeout(None);
        *link
            .grant
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = links::Grant::decode(&record);
        let Ok(reader) = listener.try_clone() else {
            return link;
        };
        link.reports = Some(Arc::new(Mutex::new(listener)));
        link.alone = None;
        let (grant, changed) = (Arc::clone(&link.grant), Arc::clone(&link.changed));
        let spawned = std::thread::Builder::new()
            .name("link-share".to_owned())
            .spawn(move || {
                let mut record = [0u8; links::GRANT_BYTES];
                loop {
                    // A listener that is gone grants nothing more: the whole
                    // budget again, as before there was a scheduler.
                    let (next, last) = match (&reader).read_exact(&mut record) {
                        Ok(()) => (links::Grant::decode(&record), false),
                        Err(_) => (
                            links::Grant {
                                pace: budget,
                                share: budget,
                                streams: 1,
                            },
                            true,
                        ),
                    };
                    if next.pace > 0 {
                        let _ = viewer_stream::pace(&frames, next.pace);
                    }
                    *grant
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
                    changed.store(true, Ordering::Release);
                    if last {
                        break;
                    }
                }
            });
        if let Err(error) = spawned {
            eprintln!("kwin-viewer: stream: link scheduler thread: {error}");
        }
        link
    }

    fn grant(&self) -> links::Grant {
        *self
            .grant
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // The grant, when it changed since the last call.
    fn take_change(&self) -> Option<links::Grant> {
        self.changed
            .swap(false, Ordering::AcqRel)
            .then(|| self.grant())
    }

    fn report(&self, report: links::Report) {
        use std::io::Write;
        if let Some(reports) = &self.reports {
            let mut reports = reports
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = reports.write_all(&report.encode());
        } else if let (links::Report::Cap(Some(cap)), Some((budget, frames))) =
            (report, &self.alone)
        {
            // Nobody to share with: the stream holds itself to the slower of
            // its own link and the viewer's.
            let pace = budget.map_or(cap, |budget| budget.min(cap)).max(1);
            let _ = viewer_stream::pace(&**frames, pace);
            *self
                .grant
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = links::Grant {
                pace,
                share: pace,
                streams: 1,
            };
            self.changed.store(true, Ordering::Release);
        }
    }
}

struct PictureSender {
    // Bits per second the interface's streams may fill; None is unlimited.
    budget: Option<u64>,
    // Where that number came from.
    link: String,
    share: ShareLink,
    // The share and stream count the viewer was last told.
    told: (u64, u32),
    control: ModeControl,
    settle: viewer_stream::Settle,
    workers: viewer_stream::Workers,
    threads: usize,
    // The frame socket again, to ask the kernel what it has not sent.
    probe: std::net::TcpStream,
    shutdown: Shutdown,
    sequence: u32,
    scaler: Option<SizedScaler>,
    scaled: Vec<u8>,
    dsc: Option<DscStream>,
    // A size the DSC encoder has no slice layout for goes out raw.
    dsc_unsupported: Option<(u32, u32)>,
    encoded: Vec<u8>,
    // The last picture's message, kept for the next one of the same length.
    message: Vec<u8>,
    // Mode and size of the last picture, to log each change once.
    mode: Option<(Mode, (u32, u32))>,
    settles: u64,
    window: SendWindow,
    window_started: Instant,
    last_serial: u64,
}

impl PictureSender {
    fn new(
        budget: &viewer_stream::LinkBudget,
        share: ShareLink,
        probe: std::net::TcpStream,
        shutdown: Shutdown,
    ) -> Self {
        let mut control = ModeControl::new(budget.bits_per_second);
        // A stream that starts beside others decides its first picture for
        // its share.
        let granted = share.grant();
        if budget.bits_per_second.is_some() {
            control.share(granted.share);
        }
        Self {
            budget: budget.bits_per_second,
            link: budget.link.clone(),
            share,
            told: (budget.bits_per_second.unwrap_or(0), 1),
            control,
            settle: viewer_stream::Settle::default(),
            workers: viewer_stream::Workers::all_cores(),
            threads: codec_threads(),
            probe,
            shutdown,
            sequence: 0,
            scaler: None,
            scaled: Vec::new(),
            dsc: None,
            dsc_unsupported: None,
            encoded: Vec::new(),
            message: Vec::new(),
            mode: None,
            settles: 0,
            window: SendWindow::default(),
            window_started: Instant::now(),
            last_serial: 0,
        }
    }

    // Counts the captures the mailbox replaced before this one was taken.
    fn captured(&mut self, frame: &Frame) {
        self.window.dropped += frame.serial.saturating_sub(self.last_serial + 1);
        self.last_serial = frame.serial;
    }

    // How long until the picture last sent is due again as exact pixels.
    fn settle_due_in(&self) -> Option<Duration> {
        self.settle.due_in(Instant::now())
    }

    // Takes a changed grant into the mode rule, and returns what the viewer
    // has to be told when the share or the streams it is divided among
    // differ from what it knows.
    fn share_changed(&mut self) -> Option<Notice> {
        if let Some(grant) = self.share.take_change() {
            self.control.share(grant.share);
        }
        let grant = self.share.grant();
        let now = (grant.share, grant.streams);
        (self.budget.is_some() && now != self.told).then(|| {
            self.told = now;
            eprintln!(
                "kwin-viewer: stream: this stream now has {}",
                self.share_text()
            );
            Notice::Share {
                bits_per_second: grant.share,
                streams: grant.streams,
            }
        })
    }

    // `450 Mb/s, its share of 900 Mb/s among 2 streams on enp0s25, 1000 Mb/s`.
    fn share_text(&self) -> String {
        let grant = self.share.grant();
        match self.budget {
            None => format!("unlimited on {}", self.link),
            Some(budget) if grant.streams <= 1 && grant.share == budget => {
                format!("{} on {}", budget_text(Some(budget)), self.link)
            }
            Some(budget) => format!(
                "{}, its share of {} among {} streams on {}",
                budget_text(Some(grant.share)),
                budget_text(Some(budget)),
                grant.streams,
                self.link
            ),
        }
    }

    // Whether the DSC encoder for `target` exists; a size it cannot cut into
    // slices is remembered and goes out raw.
    fn encoder_for(&mut self, target: (u32, u32)) -> bool {
        if self.dsc_unsupported == Some(target) {
            return false;
        }
        if self.dsc.as_ref().is_some_and(|dsc| dsc.size == target) {
            return true;
        }
        match dsc::Config::new(target.0, target.1).and_then(dsc::Encoder::new) {
            Ok(encoder) => {
                self.dsc = Some(DscStream {
                    size: target,
                    encoder,
                    pps_sent: false,
                });
                true
            }
            Err(error) => {
                eprintln!(
                    "kwin-viewer: stream: no DSC layout for {}x{} ({error}); sending raw",
                    target.0, target.1
                );
                self.dsc_unsupported = Some(target);
                false
            }
        }
    }

    // Scales `frame` to the viewer's drawable size and sends it in the mode
    // the rule gives (viewer_stream::ModeControl), or raw and marked when
    // `settle` repeats a still DSC picture exactly.
    fn send(
        &mut self,
        runtime: &tokio::runtime::Runtime,
        sink: &mut FrameSink,
        frame: &Frame,
        drawable: (u32, u32),
        captured_micros: u64,
        settle: bool,
    ) -> anyhow::Result<()> {
        let started = Instant::now();
        let source = (frame.width, frame.height);
        let target = viewer_stream::fit_size(source, drawable);
        let source_stride = frame.width as usize * 4;
        let resized = target != source;
        if resized {
            let sized = match self.scaler.take() {
                Some(sized) if (sized.source, sized.target) == (source, target) => sized,
                _ => SizedScaler {
                    source,
                    target,
                    scaler: viewer_stream::Scaler::new(source, target)?,
                },
            };
            let sized = self.scaler.insert(sized);
            if self.scaled.len() != sized.scaler.scaled_len() {
                self.scaled.resize(sized.scaler.scaled_len(), 0);
            }
            sized.scaler.scale(
                &mut self.workers,
                &frame.pixels,
                source_stride,
                &mut self.scaled,
            )?;
        }
        let scaled = Instant::now();

        let pixel_count = u64::from(target.0) * u64::from(target.1);
        // The encoder is made only for a size the rule may send as DSC.
        let dsc_ready =
            !settle && self.control.may_choose_dsc(pixel_count) && self.encoder_for(target);
        let (pixels, stride): (&[u8], usize) = if resized {
            (&self.scaled, target.0 as usize * 4)
        } else {
            (&frame.pixels, source_stride)
        };
        if dsc_ready
            && self.control.wants_encode_time(pixel_count)
            && let Some(dsc) = self.dsc.as_ref()
        {
            // The rule needs an encode time no picture has given it yet.
            let trial = Instant::now();
            let picture = dsc::Frame {
                data: pixels,
                stride,
                format: dsc::PixelFormat::Bgrx,
            };
            dsc.encoder
                .encode_parallel(&picture, &mut self.encoded, self.threads)?;
            let took = trial.elapsed();
            self.control.encode_measured(pixel_count, took);
            eprintln!(
                "kwin-viewer: stream: measured the encoder: {:.1} ms for {}x{}",
                took.as_secs_f64() * 1e3,
                target.0,
                target.1
            );
        }
        let before = self.control.switches();
        let mode = if settle {
            Mode::Raw
        } else {
            self.control.mode(pixel_count, dsc_ready)
        };
        let estimate = self.control.estimate(pixel_count);
        let prepare_started = Instant::now();
        let mut header = Header {
            payload: Payload::Raw,
            settle,
            width: u16::try_from(target.0)?,
            height: u16::try_from(target.1)?,
            bpp_x16: viewer_stream::RAW_BPP_X16,
            sequence: self.sequence,
            captured_micros,
            sender_micros: 0,
        };
        match (mode, self.dsc.as_mut()) {
            (Mode::Dsc { bpp_x16 }, Some(dsc)) => {
                if dsc.encoder.config().bits_per_pixel_x16 != bpp_x16 {
                    // On an error the encoder keeps its rate, which the header reports.
                    match dsc.encoder.set_bits_per_pixel_x16(bpp_x16) {
                        Ok(()) => dsc.pps_sent = false,
                        Err(error) => eprintln!(
                            "kwin-viewer: stream: rate stays at {:.2} bpp: {error}",
                            bits_per_pixel(dsc.encoder.config().bits_per_pixel_x16)
                        ),
                    }
                }
                header.payload = Payload::Dsc;
                header.bpp_x16 = dsc.encoder.config().bits_per_pixel_x16;
                if !dsc.pps_sent {
                    let mut pps = Header {
                        payload: Payload::Pps,
                        ..header
                    }
                    .encode()
                    .to_vec();
                    pps.extend_from_slice(&dsc.encoder.pps().to_bytes());
                    deliver(
                        runtime,
                        sink,
                        &self.probe,
                        &self.shutdown,
                        Message::Binary(pps.into()),
                        None,
                    )?;
                    dsc.pps_sent = true;
                    self.window.pps += 1;
                }
                let picture = dsc::Frame {
                    data: pixels,
                    stride,
                    format: dsc::PixelFormat::Bgrx,
                };
                dsc.encoder
                    .encode_parallel(&picture, &mut self.encoded, self.threads)?;
                self.message
                    .resize(viewer_stream::HEADER_BYTES + self.encoded.len(), 0);
                self.message[viewer_stream::HEADER_BYTES..].copy_from_slice(&self.encoded);
            }
            (Mode::Raw | Mode::Dsc { .. }, _) => {
                let length = viewer_stream::HEADER_BYTES + viewer_stream::packed_len(target);
                if self.message.len() != length {
                    self.message.resize(length, 0);
                }
                viewer_stream::pack_rgb(
                    &mut self.workers,
                    pixels,
                    stride,
                    target,
                    &mut self.message[viewer_stream::HEADER_BYTES..],
                )?;
            }
        }
        let sent_mode = match header.payload {
            Payload::Dsc => Mode::Dsc {
                bpp_x16: header.bpp_x16,
            },
            Payload::Raw | Payload::Pps => Mode::Raw,
        };
        let prepared = Instant::now();
        header.sender_micros =
            u32::try_from(unix_micros().saturating_sub(captured_micros)).unwrap_or(u32::MAX);
        self.message[..viewer_stream::HEADER_BYTES].copy_from_slice(&header.encode());
        let bytes = self.message.len();
        // The message goes to the socket without a copy and comes back for
        // the next picture once the socket has let go of it.
        let message =
            async_tungstenite::tungstenite::Bytes::from(std::mem::take(&mut self.message));
        // The listener divides the interface among the streams that are on
        // the wire while this one delivers.
        let delivered = deliver(
            runtime,
            sink,
            &self.probe,
            &self.shutdown,
            Message::Binary(message.clone()),
            Some(&self.share),
        );
        self.message = Vec::from(message);
        delivered?;
        let sent = Instant::now();
        self.sequence = self.sequence.wrapping_add(1);
        self.settle.sent(!sent_mode.is_raw(), sent);
        self.control.sent(&viewer_stream::Sent {
            mode: sent_mode,
            pixels: pixel_count,
            prepare: prepared - prepare_started,
            bytes,
            wire: sent - prepared,
        });

        if !settle && self.mode != Some((sent_mode, target)) {
            self.mode = Some((sent_mode, target));
            eprintln!(
                "kwin-viewer: stream: sending {} {}x{}, {bytes} bytes per frame; expected raw {:.1} ms, dsc {:.1} ms at {:.2} bpp, link {}{}",
                mode_text(sent_mode),
                target.0,
                target.1,
                estimate.raw.as_secs_f64() * 1e3,
                estimate.dsc.as_secs_f64() * 1e3,
                bits_per_pixel(estimate.dsc_bpp_x16),
                budget_text(estimate.link_bits_per_second),
                if self.control.switches() > before {
                    "; mode switched"
                } else {
                    ""
                },
            );
        }
        let time = sent - started;
        self.window.frames += 1;
        self.window.raw += u64::from(sent_mode.is_raw());
        if settle {
            self.settles += 1;
            self.window.settles += 1;
        }
        self.window.bytes += bytes as u64;
        self.window.scale += scaled - started;
        self.window.prepare += prepared - prepare_started;
        self.window.wire += sent - prepared;
        self.window.slowest = self.window.slowest.max(time);
        Ok(())
    }

    // One log line per second in which something was captured.
    fn report(&mut self) {
        let elapsed = self.window_started.elapsed();
        if elapsed < STREAM_REPORT_INTERVAL {
            return;
        }
        let window = std::mem::take(&mut self.window);
        self.window_started = Instant::now();
        if window.frames == 0 && window.unchanged == 0 && window.dropped == 0 {
            return;
        }
        let per_frame = |total: Duration| total.as_secs_f64() * 1e3 / window.frames.max(1) as f64;
        eprintln!(
            "kwin-viewer: stream: sent {:.1} frames/s ({} raw, {} dsc, {} of the raw to settle), {:.1} Mb/s of {}; per frame scale {:.1} ms, pack or encode {:.1} ms, wire {:.1} ms, slowest {:.1} ms; {} parameter sets, {} unchanged captures skipped, {} captures replaced by a newer one; {} mode switches and {} settles in total",
            window.frames as f64 / elapsed.as_secs_f64(),
            window.raw,
            window.frames - window.raw,
            window.settles,
            megabits(window.bytes * 8) / elapsed.as_secs_f64(),
            self.share_text(),
            per_frame(window.scale),
            per_frame(window.prepare),
            per_frame(window.wire),
            window.slowest.as_secs_f64() * 1e3,
            window.pps,
            window.unchanged,
            window.dropped,
            self.control.switches(),
            self.settles,
        );
    }
}

fn budget_text(budget: Option<u64>) -> String {
    budget.map_or_else(
        || "unlimited".to_owned(),
        |bits| format!("{:.0} Mb/s", megabits(bits)),
    )
}

fn send_notice(
    runtime: &tokio::runtime::Runtime,
    sink: &mut FrameSink,
    notice: &Notice,
) -> anyhow::Result<()> {
    use futures::SinkExt;
    let text = serde_json::to_string(notice)?;
    runtime.block_on(sink.send(Message::text(text)))?;
    Ok(())
}

// Run by `kwin-mcp --listen` beside the session, with the viewer's frame
// socket as stdin: no window. Sends each changed picture of the session,
// scaled to the viewer's size, and applies the input records that come back.
fn stream_serve(mut argv: impl Iterator<Item = String>) -> anyhow::Result<()> {
    let session_dir = argv.next().ok_or_else(|| anyhow::anyhow!(USAGE))?;
    let session_path = PathBuf::from(&session_dir);
    let shutdown = Shutdown::default();
    let start = Start::new(Some(&session_path), &shutdown, SESSION_ANSWER)?;
    let result = start.result(stream_sender(&session_path, argv, &shutdown, &start));
    match &result {
        Ok(()) => write_status(&session_path, "closed", "remote viewer disconnected"),
        Err(error) => write_status(&session_path, "failed", &format!("{error:#}")),
    }
    result
}

// `start` ends a sender that gets no picture from the session. The window that
// shows them has a limit of its own, and its end closes the frame socket.
fn stream_sender(
    session_path: &std::path::Path,
    mut argv: impl Iterator<Item = String>,
    shutdown: &Shutdown,
    start: &Start,
) -> anyhow::Result<()> {
    use futures::{SinkExt, StreamExt};
    use std::os::fd::AsFd;
    let virt = parse_size(&mut argv)?;
    let link_mbps = match argv.next().as_deref() {
        None => None,
        Some("--link-mbps") => {
            let value = argv.next().ok_or_else(|| anyhow::anyhow!(USAGE))?;
            Some(
                value
                    .parse::<u64>()
                    .map_err(|error| anyhow::anyhow!("--link-mbps '{value}': {error}"))?,
            )
        }
        Some(other) => anyhow::bail!("unknown argument '{other}'\n{USAGE}"),
    };
    let socket = std::net::TcpStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let probe = socket.try_clone()?;
    let budget = viewer_stream::link_budget(socket.local_addr()?.ip(), link_mbps);
    // The interface's budget is shared with the other streams that leave on
    // it, and the kernel keeps this one inside what it is granted.
    let share = ShareLink::connect(budget.bits_per_second, &socket);
    let granted = share.grant();
    let paced = match budget
        .bits_per_second
        .map(|_| viewer_stream::pace(&socket, granted.pace))
    {
        None => "not paced".to_owned(),
        Some(Ok(())) => format!("paced to {}", budget_text(Some(granted.pace))),
        Some(Err(error)) => format!("not paced ({error})"),
    };
    eprintln!(
        "kwin-viewer: stream: viewer {} over {}; budget {}, share {} among {} streams, {paced}",
        socket.peer_addr()?,
        budget.link,
        budget_text(budget.bits_per_second),
        budget_text(budget.bits_per_second.map(|_| granted.share)),
        granted.streams,
    );

    pipewire::init();
    let mailbox: FrameMailbox = Arc::new((Mutex::new(None), Condvar::new()));
    let pool: BufferPool = Arc::default();
    let link = SessionLink::connect(
        session_path,
        virt,
        start,
        &mailbox,
        CaptureLayout::Bgrx(Arc::clone(&pool)),
    )?;
    start.waits_for(FIRST_PICTURE);
    let input = InputOut::Local {
        fake_input: link.fake_input.clone(),
        conn: link.conn.clone(),
        activity: open_input_activity(session_path)?,
        audit: KeyAudit::new(session_path),
    };
    // This session's clipboard, and no other: the frame socket was paired
    // with this session by its ticket. Without it the stream runs unbridged.
    let clipboard_answer: Arc<Mutex<Option<Notice>>> = Arc::default();
    let mut clipboard = match SessionClipboard::connect(session_path, shutdown) {
        Ok(session) => Some(SenderClipboard {
            session,
            outbox: Arc::clone(&clipboard_answer),
            mailbox: Arc::clone(&mailbox),
        }),
        Err(error) => {
            eprintln!("kwin-viewer: stream: no clipboard bridge: {error:#}");
            None
        }
    };
    let clipboard_text_bytes = clipboard
        .as_ref()
        .map(|_| viewer_stream::CLIPBOARD_TEXT_BYTES as u64);
    let runtime = stream_runtime()?;
    let socket = runtime
        .block_on(remote::adopt_frames(socket))
        .map_err(anyhow::Error::msg)?;
    let (mut sink, mut stream) = StreamExt::split(socket);

    let viewer = Arc::new(ViewerLink {
        size: Mutex::new(None),
        presented: AtomicBool::new(false),
    });
    runtime.spawn({
        let (viewer, mailbox, shutdown) = (Arc::clone(&viewer), Arc::clone(&mailbox), shutdown.clone());
        let session_path = session_path.to_owned();
        let share = share.clone();
        async move {
            while let Some(Ok(message)) = stream.next().await {
                let record = match message {
                    Message::Binary(record) => record,
                    Message::Close(_) => break,
                    // A clipboard request, handled before the next record is
                    // read: the key that follows it finds the selection set.
                    // The compositor's answers are waited for off this
                    // worker, so pictures keep going out meanwhile.
                    Message::Text(text) => {
                        // The viewer's own link is slower than this
                        // stream's share may be: the listener gives the
                        // difference to the other streams.
                        if let Some(Request::Path { bits_per_second }) = Request::decode(text.as_str()) {
                            eprintln!(
                                "kwin-viewer: stream: the viewer's path carries {}; this stream is paced to no more",
                                budget_text(Some(bits_per_second))
                            );
                            share.report(links::Report::Cap(Some(bits_per_second)));
                            continue;
                        }
                        if let Some(clipboard) = clipboard.as_mut() {
                            tokio::task::block_in_place(|| clipboard.receive(text.as_str()));
                        }
                        continue;
                    }
                    Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => continue,
                };
                let Ok(Some(op)) = Op::decode(&mut &record[..]) else {
                    eprintln!("kwin-viewer: stream: invalid input record of {} bytes", record.len());
                    break;
                };
                match op {
                    Op::Presented => {
                        viewer.presented.store(true, Ordering::Release);
                        write_status(
                            &session_path,
                            "ready",
                            "remote viewer submitted its first frame for presentation",
                        );
                    }
                    Op::Size(width, height) => viewer.resize(&mailbox, (width, height)),
                    Op::Motion(..) | Op::Button(..) | Op::Axis(..) | Op::Key(..) => input.send(op),
                }
            }
            // The frame socket ended: the capture ends with it. Release any
            // keys the remote viewer left held before it does (#1006).
            input.release_held("remote viewer disconnect");
            shutdown.request();
            mailbox.1.notify_all();
        }
    });

    let mut sent_title = session_title(session_path);
    send_notice(
        &runtime,
        &mut sink,
        &Notice::Hello {
            width: virt.0,
            height: virt.1,
            title: sent_title.clone(),
            budget_bits_per_second: budget.bits_per_second,
            link: budget.link.clone(),
            clipboard_text_bytes,
        },
    )?;
    let mut sender = PictureSender::new(&budget, share, probe, shutdown.clone());
    let mut heartbeat = Instant::now();
    // The newest capture, whether it still has to go out, and the size the
    // last picture went out at.
    let mut latest: Option<Frame> = None;
    let mut pending = false;
    let mut sent_size = None;
    let result = loop {
        if shutdown.requested() {
            break Ok(());
        }
        let presented = viewer.presented.load(Ordering::Acquire);
        if presented && heartbeat.elapsed() >= VIEWER_STATUS_HEARTBEAT {
            write_status(
                session_path,
                "ready",
                "remote viewer is showing the session",
            );
            heartbeat = Instant::now();
        }
        let title = session_title(session_path);
        if title != sent_title {
            if let Err(error) = send_notice(
                &runtime,
                &mut sink,
                &Notice::Title {
                    title: title.clone(),
                },
            ) {
                eprintln!("kwin-viewer: stream: frame socket closed: {error:#}");
                break Ok(());
            }
            sent_title = title;
        }
        if let Some(share) = sender.share_changed()
            && let Err(error) = send_notice(&runtime, &mut sink, &share)
        {
            eprintln!("kwin-viewer: stream: frame socket closed: {error:#}");
            break Ok(());
        }
        // The answer to the viewer's copy request goes out between two
        // pictures, like them once its last byte has left: it is that
        // viewer's own request, on that viewer's own socket.
        let answer = clipboard_answer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(answer) = answer {
            let sent = serde_json::to_string(&answer)
                .map_err(anyhow::Error::from)
                .and_then(|text| {
                    deliver(
                        &runtime,
                        &mut sink,
                        &sender.probe,
                        shutdown,
                        Message::text(text),
                        None,
                    )
                });
            if let Err(error) = sent {
                eprintln!("kwin-viewer: stream: frame socket closed: {error:#}");
                break Ok(());
            }
        }
        // Wait for the screen to change, unless the picture in hand has to go
        // out again: the viewer changed size, or a still DSC picture is due
        // as exact pixels.
        let fresh = {
            let (slot, ready) = &*mailbox;
            let mut slot = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let resized =
                latest.is_some() && viewer.size().is_some_and(|size| Some(size) != sent_size);
            let answering = clipboard_answer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some();
            let wait = sender
                .settle_due_in()
                .map_or(STREAM_IDLE_POLL, |due| due.min(STREAM_IDLE_POLL));
            if slot.is_none() && !resized && !answering && !wait.is_zero() && !shutdown.requested()
            {
                slot = ready
                    .wait_timeout(slot, wait)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0;
            }
            slot.take()
        };
        let mut captured_micros = None;
        if let Some(frame) = fresh {
            if start.done() && !presented {
                write_status(session_path, "starting", SENT_PICTURE);
            }
            sender.captured(&frame);
            // PipeWire delivers on damage; a delivery with the same pixels is
            // still not a change and is never sent.
            let unchanged = latest.as_ref().is_some_and(|shown| {
                (shown.width, shown.height) == (frame.width, frame.height)
                    && shown.pixels == frame.pixels
            });
            let spare = if unchanged {
                sender.window.unchanged += 1;
                Some(frame)
            } else {
                pending = true;
                captured_micros = Some(frame.captured_micros);
                latest.replace(frame)
            };
            if let Some(spare) = spare {
                recycle(&pool, spare.pixels);
            }
        }
        sender.report();
        let Some(size) = viewer.size() else { continue };
        pending |= Some(size) != sent_size;
        // A still picture that went out as DSC goes out once more, exactly.
        let settle = !pending && sender.settle_due_in().is_some_and(|due| due.is_zero());
        let Some(frame) = latest.as_ref().filter(|_| pending || settle) else {
            continue;
        };
        // A picture sent again is timed from now.
        let captured_micros = captured_micros.unwrap_or_else(unix_micros);
        if let Err(error) = sender.send(&runtime, &mut sink, frame, size, captured_micros, settle) {
            if error.is::<async_tungstenite::tungstenite::Error>() || error.is::<StreamEnded>() {
                eprintln!("kwin-viewer: stream: frame socket closed: {error:#}");
                break Ok(());
            }
            break Err(error);
        }
        pending = false;
        sent_size = Some(size);
    };
    shutdown.request();
    let _ =
        runtime.block_on(async { tokio::time::timeout(STREAM_CLOSE_TIMEOUT, sink.close()).await });
    link.close();
    result
}

// What a `--stream` viewer received and presented.
#[derive(Default)]
struct StreamStats {
    counters: Mutex<StreamCounters>,
    // The picture the window presented last, kept for the dump file, and the
    // buffers of the ones before it, kept for the pictures to come.
    shown: Mutex<Option<Frame>>,
    pool: BufferPool,
    // The swapchain's format and colour space, once the window has drawn.
    surface: Mutex<String>,
    // The path the frame socket is on, and the stream's share.
    path: Mutex<StreamPath>,
}

#[derive(Default, Clone)]
struct StreamCounters {
    // Since the viewer started.
    frames: u64,
    bytes: u64,
    presented: u64,
    presented_unshown: u64,
    parameter_sets: u64,
    // Changes between raw and DSC, and raw pictures that repeated a still
    // DSC picture exactly. A settle picture is not a change of mode.
    mode_switches: u64,
    settles: u64,
    // Whether the stream's pictures are raw, a settle picture aside.
    stream_raw: Option<bool>,
    // The last picture.
    width: u16,
    height: u16,
    raw: bool,
    bpp_x16: u16,
    frame_bytes: u64,
    // Since the last report.
    recent: RecentCounters,
}

#[derive(Default, Clone)]
struct RecentCounters {
    frames: u64,
    bytes: u64,
    // Pictures a newer one replaced before they were decoded.
    skipped: u64,
    presented: u64,
    // Of those, the ones drawn without the compositor asking, because it was
    // not showing the window.
    presented_unshown: u64,
    decode_micros: u64,
    sender_micros: u64,
    // Capture on the session's host to submission for presentation here, on
    // the two machines' wall clocks.
    latency_micros: u64,
    latency_max_micros: u64,
}

impl StreamStats {
    fn counters(&self) -> std::sync::MutexGuard<'_, StreamCounters> {
        self.counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn path(&self) -> std::sync::MutexGuard<'_, StreamPath> {
        self.path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // A picture message came off the socket.
    fn arrived(&self, header: &Header, bytes: usize) {
        let mut counters = self.counters();
        counters.bytes += bytes as u64;
        counters.recent.bytes += bytes as u64;
        if header.settle {
            counters.settles += 1;
            return;
        }
        let raw = header.payload == Payload::Raw;
        if counters.stream_raw.is_some_and(|before| before != raw) {
            counters.mode_switches += 1;
        }
        counters.stream_raw = Some(raw);
    }

    // A picture was decoded. Its bytes were counted when it arrived.
    fn received(&self, header: &Header, bytes: usize, decode: Duration) {
        let mut counters = self.counters();
        counters.frames += 1;
        counters.width = header.width;
        counters.height = header.height;
        counters.raw = header.payload == Payload::Raw;
        counters.bpp_x16 = header.bpp_x16;
        counters.frame_bytes = bytes as u64;
        counters.recent.frames += 1;
        counters.recent.decode_micros += decode.as_micros() as u64;
        counters.recent.sender_micros += u64::from(header.sender_micros);
    }

    fn presented(&self, captured_micros: u64, unshown: bool) {
        let latency = unix_micros().saturating_sub(captured_micros);
        let mut counters = self.counters();
        counters.presented += 1;
        counters.presented_unshown += u64::from(unshown);
        counters.recent.presented += 1;
        counters.recent.presented_unshown += u64::from(unshown);
        counters.recent.latency_micros += latency;
        counters.recent.latency_max_micros = counters.recent.latency_max_micros.max(latency);
    }

    // The window uploaded `frame`: it is the picture on screen now.
    fn shown(&self, frame: Frame) {
        let before = self
            .shown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(frame);
        if let Some(before) = before {
            recycle(&self.pool, before.pixels);
        }
    }

    fn surface(&self, format: &str) {
        format.clone_into(
            &mut self
                .surface
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }

    // The counters, with `recent` starting again.
    fn take(&self) -> StreamCounters {
        let mut counters = self.counters();
        let taken = counters.clone();
        counters.recent = RecentCounters::default();
        taken
    }

    // Writes the picture on screen to `path` as a PNG, once per picture.
    fn dump(&self, path: &std::path::Path, dumped: &mut Option<u64>) {
        let shown = self
            .shown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(frame) = shown.as_ref().filter(|frame| *dumped != Some(frame.serial)) else {
            return;
        };
        let temporary = path.with_extension("tmp");
        let written = (|| -> anyhow::Result<()> {
            let mut encoder = png::Encoder::new(
                std::io::BufWriter::new(std::fs::File::create(&temporary)?),
                frame.width,
                frame.height,
            );
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::Fast);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(&frame.pixels)?;
            writer.finish()?;
            std::fs::rename(&temporary, path)?;
            Ok(())
        })();
        match written {
            Ok(()) => *dumped = Some(frame.serial),
            Err(error) => eprintln!("kwin-viewer: stream: dump to {}: {error:#}", path.display()),
        }
    }
}

// Once a second: a log line while pictures arrive and one when they stop, and
// the counters file whenever a line is written.
fn report_stream(stats: &StreamStats, status_dir: &std::path::Path, shutdown: &Shutdown) {
    let dump = std::env::var_os(viewer_stream::DUMP_ENV).map(PathBuf::from);
    let mut dumped = None;
    let mut active = false;
    let mut last = Instant::now();
    while !shutdown.requested() {
        std::thread::sleep(DISPATCH_POLL_INTERVAL.min(STREAM_REPORT_INTERVAL));
        let elapsed = last.elapsed();
        if elapsed < STREAM_REPORT_INTERVAL {
            continue;
        }
        last = Instant::now();
        let counters = stats.take();
        let recent = &counters.recent;
        if recent.frames == 0
            && recent.presented == 0
            && let Some(path) = dump.as_deref()
        {
            stats.dump(path, &mut dumped);
        }
        if recent.frames == 0 && recent.presented == 0 && !active {
            continue;
        }
        active = recent.frames > 0 || recent.presented > 0;
        let mode = if counters.raw { "raw" } else { "dsc" };
        let stream_mode = match counters.stream_raw {
            Some(false) => "dsc",
            Some(true) | None => "raw",
        };
        let megabits_per_second = megabits(recent.bytes * 8) / elapsed.as_secs_f64();
        let frames_per_second = recent.frames as f64 / elapsed.as_secs_f64();
        let latency = milliseconds(recent.latency_micros, recent.presented);
        let latency_max = milliseconds(recent.latency_max_micros, 1);
        let sender = milliseconds(recent.sender_micros, recent.frames);
        let decode = milliseconds(recent.decode_micros, recent.frames);
        let path = stats.path().clone();
        if active {
            eprintln!(
                "kwin-viewer: stream: {frames_per_second:.1} frames/s {mode} {}x{} at {:.2} bpp, {} bytes/frame, {megabits_per_second:.1} Mb/s; capture to present {latency:.1} ms mean, {latency_max:.1} ms max (sender {sender:.1} ms, decode {decode:.1} ms); {} presented ({} of them while the window was not shown), {} skipped for a newer one; {} frames and {} parameter sets in total; {} mode switches, {} settles; {}",
                counters.width,
                counters.height,
                bits_per_pixel(counters.bpp_x16),
                counters.frame_bytes,
                recent.presented,
                recent.presented_unshown,
                recent.skipped,
                counters.frames,
                counters.parameter_sets,
                counters.mode_switches,
                counters.settles,
                path.text(),
            );
        } else {
            eprintln!(
                "kwin-viewer: stream: idle, 0 frames in the last second; {} frames and {} bytes in total; {} mode switches, {} settles; the last picture is {}",
                counters.frames,
                counters.bytes,
                counters.mode_switches,
                counters.settles,
                if counters.raw { "exact" } else { "dsc" },
            );
        }
        let surface = stats
            .surface
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let body = serde_json::json!({
            "frames": counters.frames, "bytes": counters.bytes, "presented": counters.presented,
            "presented_unshown": counters.presented_unshown,
            "parameter_sets": counters.parameter_sets,
            "mode_switches": counters.mode_switches, "settles": counters.settles,
            "width": counters.width, "height": counters.height, "mode": mode, "stream_mode": stream_mode,
            "bits_per_pixel": bits_per_pixel(counters.bpp_x16), "frame_bytes": counters.frame_bytes,
            "swapchain": surface,
            "path": path.json(),
            "last_second": {
                "frames": recent.frames, "presented": recent.presented,
                "presented_unshown": recent.presented_unshown, "skipped": recent.skipped,
                "frames_per_second": frames_per_second, "megabits_per_second": megabits_per_second,
                "latency_ms": latency, "latency_max_ms": latency_max,
                "sender_ms": sender, "decode_ms": decode,
            },
        });
        let temporary = status_dir.join(format!("{}.tmp", viewer_stream::COUNTERS_FILE));
        if std::fs::write(&temporary, body.to_string()).is_ok() {
            let _ = std::fs::rename(&temporary, status_dir.join(viewer_stream::COUNTERS_FILE));
        }
    }
}

// The newest picture message that is not decoded yet, with the decoder for
// the parameter set that was current when it arrived.
type Undecoded = Arc<(
    Mutex<
        Option<(
            async_tungstenite::tungstenite::Bytes,
            Option<Arc<dsc::Decoder>>,
        )>,
    >,
    Condvar,
)>;

// One picture message from the sender, decoded for the window.
fn receive_picture(
    message: &[u8],
    decoder: Option<&dsc::Decoder>,
    mailbox: &FrameMailbox,
    stats: &StreamStats,
    workers: &mut viewer_stream::Workers,
) -> anyhow::Result<()> {
    let arrived = Instant::now();
    let (header, payload) = Header::decode(message)
        .ok_or_else(|| anyhow::anyhow!("unknown frame message of {} bytes", message.len()))?;
    let (width, height) = (usize::from(header.width), usize::from(header.height));
    let mut rgba = recycled(&stats.pool);
    if rgba.len() != width * height * 4 {
        rgba.resize(width * height * 4, 0);
    }
    match header.payload {
        Payload::Pps => anyhow::bail!("a picture parameter set where a picture belongs"),
        Payload::Raw => {
            anyhow::ensure!(
                payload.len() == header.raw_len(),
                "raw {width}x{height} frame has {} bytes",
                payload.len()
            );
            viewer_stream::unpack_rgb(workers, payload, width, &mut rgba)?;
        }
        Payload::Dsc => {
            let decoder = decoder
                .filter(|decoder| {
                    (decoder.pps().pic_width, decoder.pps().pic_height)
                        == (header.width, header.height)
                })
                .ok_or_else(|| {
                    anyhow::anyhow!("DSC {width}x{height} frame without its parameter set")
                })?;
            decoder.decode_parallel(
                payload,
                &mut rgba,
                width * 4,
                dsc::PixelFormat::Rgbx,
                workers.threads(),
            )?;
        }
    }
    stats.received(&header, message.len(), arrived.elapsed());
    let replaced = store_frame(
        mailbox,
        Frame {
            width: u32::from(header.width),
            height: u32::from(header.height),
            pixels: rgba,
            captured_micros: header.captured_micros,
            serial: u64::from(header.sequence),
        },
    );
    if let Some(replaced) = replaced {
        recycle(&stats.pool, replaced.pixels);
    }
    Ok(())
}

// Started by kwin-mcp `viewer_open` for a session on another machine: the
// window on this machine, the session's pictures from that machine's listener.
fn run_stream(mut argv: impl Iterator<Item = String>) -> anyhow::Result<()> {
    let authority = argv.next().ok_or_else(|| anyhow::anyhow!(USAGE))?;
    let status_dir = PathBuf::from(argv.next().ok_or_else(|| anyhow::anyhow!(USAGE))?);
    let frameless = argv.next().as_deref() == Some("--frameless");
    let shutdown = Shutdown::default();
    // It sets environment variables, so it comes before the first thread.
    let display = ensure_host_display();
    let start = Start::new(Some(&status_dir), &shutdown, MACHINE_ANSWER)?;
    let result = start.result(display.and_then(|()| {
        stream_viewer(&authority, &status_dir, frameless, shutdown.clone(), &start)
    }));
    write_end(&status_dir, &shutdown, &result);
    result
}

// How often a stream viewer that receives nothing looks whether the path its
// frame socket is on is still usable.
const STREAM_PATH_CHECK: Duration = Duration::from_secs(1);
// Frame sockets a viewer tries to open in place of one whose path died.
const STREAM_RECONNECT_ATTEMPTS: usize = 3;
// How long the server that started the viewer may take to hand out a ticket.
const STREAM_TICKET_WAIT: Duration = Duration::from_secs(5);

type FrameStream = futures::stream::SplitStream<remote::FrameSocket>;

// Where a stream viewer's pictures arrive on this machine, and what the
// sender said of the link they leave on and of this stream's share of it.
#[derive(Clone, Default)]
struct StreamPath {
    interface: String,
    source: String,
    // Mb/s the interface reports.
    mbps: Option<u64>,
    wireless: bool,
    // How the socket came to be on the interface: "route" (the routing
    // table's choice, nothing bound), "device" (bound to the address and,
    // with SO_BINDTODEVICE, to the interface) or "address" (bound to the
    // address alone).
    bound: &'static str,
    peer: String,
    sender_link: String,
    // Bits per second: what the sender's interface gives its streams
    // together, and what this stream has of it.
    budget: Option<u64>,
    share: Option<u64>,
    streams: u32,
    // Times the stream moved to another path because its own died.
    reconnects: u64,
}

impl StreamPath {
    fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "interface": self.interface, "source": self.source, "link_mbps": self.mbps,
            "wireless": self.wireless, "bound": self.bound, "peer": self.peer,
            "sender_link": self.sender_link,
            "budget_mbps": self.budget.map(megabits), "share_mbps": self.share.map(megabits),
            "streams": self.streams, "reconnects": self.reconnects,
        })
    }

    // `enp10s0 (192.168.1.211, 1000 Mb/s) from sentry:47913 (enp0s25, 1000
    // Mb/s); share 450 Mb/s of 900 Mb/s among 2 streams`.
    fn text(&self) -> String {
        let speed = self.mbps.map_or_else(
            || "no speed reported".to_owned(),
            |mbps| format!("{mbps} Mb/s"),
        );
        let share = match (self.share, self.budget) {
            (Some(share), Some(budget)) => format!(
                "share {} of {} among {} streams",
                budget_text(Some(share)),
                budget_text(Some(budget)),
                self.streams
            ),
            _ => "share unlimited".to_owned(),
        };
        format!(
            "path {} ({}, {speed}{}) from {} ({}); {share}",
            self.interface,
            self.source,
            if self.wireless { ", wireless" } else { "" },
            self.peer,
            self.sender_link,
        )
    }

    // Beside the log, for the server's viewer_open result.
    fn write(&self, status_dir: &std::path::Path) {
        let temporary = status_dir.join(format!("{}.tmp", links::PATH_FILE));
        if std::fs::write(&temporary, self.json().to_string()).is_ok() {
            let _ = std::fs::rename(&temporary, status_dir.join(links::PATH_FILE));
        }
    }
}

// The paths from this machine to a session's listener.
struct StreamPaths {
    authority: String,
    peer: Option<std::net::SocketAddr>,
    // A file that lists the paths in place of this machine's interfaces.
    listed: Option<PathBuf>,
}

impl StreamPaths {
    fn new(authority: &str) -> Self {
        use std::net::ToSocketAddrs;
        Self {
            authority: authority.to_owned(),
            peer: authority
                .to_socket_addrs()
                .ok()
                .and_then(|mut addresses| addresses.next()),
            listed: std::env::var_os(links::PATHS_ENV).map(PathBuf::from),
        }
    }

    // The usable paths now, the preferred first, and where the streams on
    // them are counted.
    fn table(&self) -> (Vec<links::Path>, links::Registry) {
        let routed = self.peer.and_then(links::routed_source);
        let Some(file) = &self.listed else {
            // A listener on this machine is reached over no interface.
            let paths = self
                .peer
                .filter(|peer| !peer.ip().to_canonical().is_loopback())
                .map_or_else(Vec::new, |peer| {
                    links::paths_to(&links::interfaces(), peer.ip(), routed)
                });
            return (paths, links::Registry::new(None));
        };
        let table = std::fs::read_to_string(file)
            .map_err(anyhow::Error::from)
            .and_then(|text| Ok(serde_json::from_str::<links::PathTable>(&text)?))
            .unwrap_or_else(|error| {
                eprintln!(
                    "kwin-viewer: stream: path table {}: {error:#}",
                    file.display()
                );
                links::PathTable::default()
            });
        let mut paths = table.paths;
        for path in &mut paths {
            path.routed = Some(path.source) == routed;
        }
        links::prefer(&mut paths);
        (paths, links::Registry::new(table.registry))
    }

    // Why a stream on `interface` should move: the interface is no longer a
    // usable path while another one is.
    fn dead(&self, interface: &str) -> Option<String> {
        let (paths, _) = self.table();
        (!paths.is_empty() && !paths.iter().any(|path| path.interface == interface)).then(|| {
            format!(
                "{interface} is no longer up with an address that reaches {}",
                self.authority
            )
        })
    }

    // Whether a stream could move off `interface`.
    fn has_other(&self, interface: &str) -> bool {
        self.table()
            .0
            .iter()
            .any(|path| path.interface != interface)
    }
}

// A frame socket after the sender's hello.
struct OpenedStream {
    sink: FrameSink,
    stream: FrameStream,
    path: StreamPath,
    // Where the stream is counted, when this machine has a choice of paths.
    registry: Option<links::Registry>,
    virt: (u32, u32),
    title: String,
    clipboard_text_bytes: Option<u64>,
    // Bits per second the sender is asked to pace to: the usable speed of a
    // path this viewer bound its socket to.
    cap: Option<u64>,
}

// Opens the frame socket `ticket` names and reads the sender's hello. On a
// machine with several paths to the listener the socket is bound to the one
// kwin_mcp::links chooses, never `avoid`'s; otherwise, and for the routing
// table's own path, nothing is bound.
fn open_stream(
    runtime: &tokio::runtime::Handle,
    paths: &StreamPaths,
    secret: &remote::Secret,
    ticket: &str,
    avoid: Option<&str>,
) -> anyhow::Result<OpenedStream> {
    use futures::StreamExt;
    let authority = paths.authority.as_str();
    let (mut table, registry) = paths.table();
    let choice = table.len() >= 2 || paths.listed.is_some();
    if let Some(avoid) = avoid {
        table.retain(|path| path.interface != avoid);
    }
    let mut chosen = if choice {
        registry
            .claim(&table, authority)
            .unwrap_or_else(|error| {
                eprintln!("kwin-viewer: stream: the streams on this machine's paths cannot be counted: {error}");
                None
            })
            .or_else(|| table.first().cloned())
    } else {
        None
    };
    let source = chosen
        .as_ref()
        .filter(|path| !path.routed)
        .map(|path| remote::Source {
            address: path.source,
            interface: path.interface.clone(),
        });
    let connected = runtime.block_on(remote::connect_frames(
        authority,
        secret,
        ticket,
        source.as_ref(),
    ));
    let (socket, bound) = match connected {
        Ok(connected) => connected,
        // A first socket that does not connect from the chosen path uses the
        // routing table's, as a viewer without a choice does.
        Err(error) if source.is_some() && avoid.is_none() => {
            eprintln!("kwin-viewer: stream: {error}; using the routing table's path");
            chosen = None;
            runtime
                .block_on(remote::connect_frames(authority, secret, ticket, None))
                .map_err(|error| anyhow::anyhow!("frame socket to {authority}: {error}"))?
        }
        Err(error) => anyhow::bail!("frame socket to {authority}: {error}"),
    };
    let local = socket.get_ref().get_ref().local_addr()?.ip().to_canonical();
    // The routing table's path is the interface that holds the socket's address.
    let path = chosen.unwrap_or_else(|| {
        let interfaces = links::interfaces();
        match links::first(&interfaces, |interface| interface.holds(local)) {
            Some(interface) => links::Path {
                interface: interface.name.clone(),
                source: local,
                wireless: interface.wireless,
                mbps: interface.mbps,
                routed: true,
            },
            None => links::Path {
                interface: "unknown interface".to_owned(),
                source: local,
                wireless: false,
                mbps: None,
                routed: true,
            },
        }
    });
    let (sink, mut stream) = StreamExt::split(socket);
    let hello =
        runtime.block_on(async { tokio::time::timeout(STREAM_HELLO_TIMEOUT, stream.next()).await });
    let (virt, title, clipboard_text_bytes, budget, sender_link) = match hello {
        Ok(Some(Ok(Message::Text(text)))) => match Notice::decode(text.as_str()) {
            Ok(Notice::Hello {
                width,
                height,
                title,
                budget_bits_per_second,
                link,
                clipboard_text_bytes,
            }) => (
                (width, height),
                title,
                clipboard_text_bytes,
                budget_bits_per_second,
                link,
            ),
            Ok(
                Notice::Title { .. }
                | Notice::Clipboard { .. }
                | Notice::Share { .. }
                | Notice::Unknown,
            ) => {
                anyhow::bail!("{authority} did not begin the frame socket with hello")
            }
            Err(reason) => anyhow::bail!(
                "{authority} began the frame socket with an unreadable notice: {reason}"
            ),
        },
        Ok(Some(Ok(_))) => anyhow::bail!("{authority} did not begin the frame socket with hello"),
        Ok(Some(Err(error))) => anyhow::bail!("frame socket to {authority}: {error}"),
        Ok(None) => anyhow::bail!(
            "{authority} closed the frame socket before sending anything: the session's capture did not start"
        ),
        Err(_) => anyhow::bail!(
            "{authority} sent nothing on the frame socket within {STREAM_HELLO_TIMEOUT:?}"
        ),
    };
    anyhow::ensure!(
        virt.0 > 0 && virt.1 > 0,
        "session dimensions must be positive"
    );
    let bound_text = match bound {
        None => "route",
        Some(remote::Bound::Device) => "device",
        Some(remote::Bound::Address) => "address",
    };
    eprintln!(
        "kwin-viewer: stream: session {}x{} on {authority}; path {}, {}; sender link {sender_link}, budget {}",
        virt.0,
        virt.1,
        path.describe(),
        match bound {
            None => "the routing table's choice, nothing bound".to_owned(),
            Some(remote::Bound::Device) => format!(
                "socket bound to {} and to the interface (SO_BINDTODEVICE)",
                path.source
            ),
            Some(remote::Bound::Address) => format!(
                "socket bound to {} only: SO_BINDTODEVICE {} was refused, so what this side sends leaves on the routing table's interface",
                path.source, path.interface
            ),
        },
        budget_text(budget)
    );
    let registry = choice.then_some(registry);
    if let Some(registry) = &registry
        && let Err(error) = registry.sender_budget(&path.interface, authority, budget)
    {
        eprintln!("kwin-viewer: stream: this stream is not counted on its path: {error}");
    }
    Ok(OpenedStream {
        sink,
        stream,
        cap: bound
            .map(|_| path.usable_bits_per_second())
            .filter(|bits| *bits > 0),
        path: StreamPath {
            interface: path.interface,
            source: local.to_string(),
            mbps: path.mbps,
            wireless: path.wireless,
            bound: bound_text,
            peer: authority.to_owned(),
            sender_link,
            budget,
            share: budget,
            streams: 1,
            reconnects: 0,
        },
        registry,
        virt,
        title,
        clipboard_text_bytes,
    })
}

// Asks the kwin-mcp server that started this viewer for the ticket of a new
// frame socket: it has the session's listener start a frame sender on the
// socket that presents the ticket.
fn request_ticket(status_dir: &std::path::Path) -> anyhow::Result<String> {
    use std::io::{BufRead, Write};
    let mut socket =
        std::os::unix::net::UnixStream::connect(status_dir.join(links::RECONNECT_SOCKET))?;
    socket.set_read_timeout(Some(STREAM_TICKET_WAIT))?;
    socket.set_write_timeout(Some(STREAM_TICKET_WAIT))?;
    writeln!(socket, "{}", links::RECONNECT_REQUEST)?;
    let mut line = String::new();
    std::io::BufReader::new(&socket).read_line(&mut line)?;
    let ticket = line.trim();
    anyhow::ensure!(
        remote::valid_ticket(ticket),
        "the server gave no ticket: {ticket}"
    );
    Ok(ticket.to_owned())
}

// Whether a frame socket ended because nothing crosses its path any more:
// the kernel gave up waiting for the peer, or has no way to it. A socket the
// peer closed or reset ended over a path that works.
fn path_died(error: &async_tungstenite::tungstenite::Error) -> bool {
    use nix::libc::{EHOSTUNREACH, ENETDOWN, ENETUNREACH, ETIMEDOUT};
    matches!(
        error,
        async_tungstenite::tungstenite::Error::Io(error)
            if matches!(error.raw_os_error(), Some(ETIMEDOUT | EHOSTUNREACH | ENETUNREACH | ENETDOWN))
    )
}

// What writes a stream viewer's input records and requests to its frame
// socket, and moves on to the socket that replaces it.
enum Wrote {
    Sent,
    Failed,
    // The socket, and what its sender is asked to pace to.
    Replaced((FrameSink, Option<u64>)),
}

fn stream_viewer(
    authority: &str,
    status_dir: &std::path::Path,
    frameless: bool,
    shutdown: Shutdown,
    start: &Start,
) -> anyhow::Result<()> {
    use futures::{SinkExt, StreamExt};
    let ticket = std::env::var(remote::TICKET_ENV).map_err(|_| {
        anyhow::anyhow!(
            "{} is not set; kwin-mcp viewer_open starts this viewer",
            remote::TICKET_ENV
        )
    })?;
    let secret = remote::read_secret().map_err(anyhow::Error::msg)?;
    let runtime = stream_runtime()?;
    let paths = StreamPaths::new(authority);
    let OpenedStream {
        sink,
        mut stream,
        path,
        registry,
        virt,
        title: first_title,
        clipboard_text_bytes,
        cap,
    } = open_stream(runtime.handle(), &paths, &secret, &ticket, None)?;
    let sender_clipboard = clipboard_text_bytes;

    let title = Arc::new(Mutex::new(first_title));
    let mailbox: FrameMailbox = Arc::new((Mutex::new(None), Condvar::new()));
    let stats = Arc::new(StreamStats::default());
    path.write(status_dir);
    *stats.path() = path;
    let registry = Arc::new(Mutex::new(registry));

    // Input records go out as they are queued, whatever the frame thread
    // does. When the socket's path dies, the frame thread hands over the
    // socket that replaces it: the drawable size, the first-presentation
    // notice and the pointer's position are said again on it, because the
    // frame sender there is new.
    let (ops, mut queued) = tokio::sync::mpsc::channel::<Outgoing>(STREAM_INPUT_QUEUE);
    let (sinks, mut replaced) = tokio::sync::mpsc::unbounded_channel::<(FrameSink, Option<u64>)>();
    let (closed, sink_closed) = tokio::sync::oneshot::channel::<()>();
    runtime.spawn(async move {
        let mut sink = Some(sink);
        let mut size = None;
        let mut presented = false;
        // Where the pointer was last, in the session.
        let mut pointer = None;
        loop {
            let wrote = {
                let outgoing = tokio::select! {
                    biased;
                    Some(next) = replaced.recv() => Err(next),
                    outgoing = queued.recv() => Ok(outgoing),
                };
                match outgoing {
                    Err(next) => Wrote::Replaced(next),
                    Ok(None) => break,
                    Ok(Some(outgoing)) => {
                        let message = match outgoing {
                            Outgoing::Op(op) => {
                                match op {
                                    Op::Size(..) => size = Some(op),
                                    Op::Presented => presented = true,
                                    Op::Motion(..) => pointer = Some(op),
                                    Op::Button(..) | Op::Axis(..) | Op::Key(..) => {}
                                }
                                Message::Binary(op.encode().to_vec().into())
                            }
                            Outgoing::Request(request) => match serde_json::to_string(&request) {
                                Ok(text) => Message::text(text),
                                Err(_) => continue,
                            },
                        };
                        // Without a socket, between one whose path died and
                        // its replacement, input goes nowhere.
                        let Some(current) = sink.as_mut() else { continue };
                        tokio::select! {
                            biased;
                            Some(next) = replaced.recv() => Wrote::Replaced(next),
                            sent = current.send(message) => if sent.is_ok() { Wrote::Sent } else { Wrote::Failed },
                        }
                    }
                }
            };
            match wrote {
                Wrote::Sent => {}
                Wrote::Failed => sink = None,
                Wrote::Replaced((mut next, cap)) => {
                    let path = cap
                        .and_then(|bits_per_second| serde_json::to_string(&Request::Path { bits_per_second }).ok())
                        .map(Message::text);
                    // The new sender's pointer device has not moved yet, and
                    // the session shows no cursor until it does.
                    let again = size
                        .into_iter()
                        .chain(presented.then_some(Op::Presented))
                        .chain(pointer)
                        .map(|op| Message::Binary(op.encode().to_vec().into()));
                    let mut said = true;
                    for message in path.into_iter().chain(again) {
                        said &= next.send(message).await.is_ok();
                    }
                    sink = said.then_some(next);
                }
            }
        }
        if let Some(mut sink) = sink {
            let _ = sink.close().await;
        }
        let _ = closed.send(());
    });
    let ops = OpSink::Socket(ops, shutdown.clone());
    if let Some(bits_per_second) = cap {
        ops.request(Request::Path { bits_per_second });
    }
    // The clipboard of this machine, where the window and its user are. A
    // sender that does not bridge the clipboard gets no request, and the
    // window works without the bridge when this machine's compositor gives
    // no access to its clipboard.
    let clipboard = match sender_clipboard {
        None => {
            eprintln!(
                "kwin-viewer: stream: {authority} does not bridge the clipboard; copy and paste shortcuts stay in the session"
            );
            None
        }
        Some(limit) => match Connection::connect_to_env()
            .map_err(anyhow::Error::from)
            .and_then(|conn| Clipboard::spawn(conn, "host", &shutdown))
        {
            Ok(host) => {
                let limit = usize::try_from(limit)
                    .unwrap_or(usize::MAX)
                    .min(viewer_stream::CLIPBOARD_TEXT_BYTES);
                eprintln!(
                    "kwin-viewer: stream: clipboard bridge: copy and paste shortcuts use this machine's clipboard; UTF-8 text of at most {limit} bytes, unencrypted on the frame socket"
                );
                Some(StreamClipboard {
                    answer: Arc::new(CopyAnswer {
                        host: Arc::new(host),
                        pending: Mutex::new(None),
                    }),
                    out: ops.clone(),
                    limit,
                    copies: 0,
                })
            }
            Err(error) => {
                eprintln!(
                    "kwin-viewer: stream: no clipboard bridge: this machine's clipboard: {error:#}"
                );
                None
            }
        },
    };
    let copy_answer = clipboard
        .as_ref()
        .map(|clipboard| Arc::clone(&clipboard.answer));
    // One thread takes messages off the socket as they arrive and keeps only
    // the newest picture; another decodes it. A viewer that decodes slower
    // than pictures arrive therefore skips to the newest instead of falling
    // behind, and the sender's send time measures the link, not this machine.
    let undecoded: Undecoded = Arc::new((Mutex::new(None), Condvar::new()));
    {
        let (undecoded, mailbox, stats, shutdown) = (
            Arc::clone(&undecoded),
            Arc::clone(&mailbox),
            Arc::clone(&stats),
            shutdown.clone(),
        );
        std::thread::Builder::new()
            .name("stream-decode".to_owned())
            .spawn(move || {
                let mut workers = viewer_stream::Workers::all_cores();
                let (newest, arrived) = &*undecoded;
                loop {
                    let picture = {
                        let mut newest = newest
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        while newest.is_none() && !shutdown.requested() {
                            newest = arrived
                                .wait_timeout(newest, DISPATCH_POLL_INTERVAL)
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .0;
                        }
                        newest.take()
                    };
                    let Some((message, decoder)) = picture else {
                        break;
                    };
                    if let Err(error) = receive_picture(
                        &message,
                        decoder.as_deref(),
                        &mailbox,
                        &stats,
                        &mut workers,
                    ) {
                        eprintln!("kwin-viewer: stream: {error:#}");
                        shutdown.request();
                        break;
                    }
                }
            })?;
    }
    {
        let (title, stats, shutdown, registry) = (
            Arc::clone(&title),
            Arc::clone(&stats),
            shutdown.clone(),
            Arc::clone(&registry),
        );
        let (handle, status_dir) = (runtime.handle().clone(), status_dir.to_owned());
        std::thread::Builder::new().name("stream-frames".to_owned()).spawn(move || {
            let mut decoder: Option<Arc<dsc::Decoder>> = None;
            // One pass for each frame socket: the first, and one for every
            // time the path of the one before died.
            loop {
                let mut path_checked = Instant::now();
                let died = loop {
                    // Once a second, whether pictures arrive or not (a dead
                    // path delivers none): is the socket's path still one?
                    if path_checked.elapsed() >= STREAM_PATH_CHECK {
                        path_checked = Instant::now();
                        let interface = stats.path().interface.clone();
                        if let Some(reason) = paths.dead(&interface) {
                            break Some(reason);
                        }
                    }
                    let next = handle
                        .block_on(async { tokio::time::timeout(STREAM_PATH_CHECK, stream.next()).await });
                    match next {
                        Err(_) => {
                            if shutdown.requested() {
                                break None;
                            }
                        }
                        Ok(Some(Ok(Message::Binary(message)))) => {
                            let Some((header, payload)) = Header::decode(&message) else {
                                eprintln!("kwin-viewer: stream: unknown frame message of {} bytes", message.len());
                                break None;
                            };
                            if header.payload == Payload::Pps {
                                match dsc::Pps::from_bytes(payload).and_then(dsc::Decoder::new) {
                                    Ok(next) => decoder = Some(Arc::new(next)),
                                    Err(error) => {
                                        eprintln!("kwin-viewer: stream: picture parameter set: {error}");
                                        break None;
                                    }
                                }
                                stats.counters().parameter_sets += 1;
                                continue;
                            }
                            stats.arrived(&header, message.len());
                            let (newest, arrived) = &*undecoded;
                            let replaced = newest
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .replace((message, decoder.clone()));
                            if replaced.is_some() {
                                stats.counters().recent.skipped += 1;
                            }
                            arrived.notify_one();
                        }
                        Ok(Some(Ok(Message::Text(text)))) => match Notice::decode(text.as_str()) {
                            Ok(Notice::Title { title: next }) => {
                                *title.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = next;
                            }
                            Ok(Notice::Clipboard { id, text }) => match &copy_answer {
                                Some(answer) => answer.receive(id, text),
                                None => eprintln!("kwin-viewer: stream: ignored a clipboard text this viewer did not ask for"),
                            },
                            Ok(Notice::Share { bits_per_second, streams }) => {
                                let mut path = stats.path();
                                path.share = Some(bits_per_second);
                                path.streams = streams;
                                eprintln!("kwin-viewer: stream: {}", path.text());
                                path.write(&status_dir);
                            }
                            Ok(Notice::Hello { .. } | Notice::Unknown) => {}
                            Err(reason) => eprintln!("kwin-viewer: stream: unreadable notice: {reason}"),
                        },
                        Ok(Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)))) => {}
                        Ok(Some(Ok(Message::Close(_))) | None) => {
                            eprintln!("kwin-viewer: stream: the session's host closed the frame socket");
                            break None;
                        }
                        Ok(Some(Err(error))) => {
                            eprintln!("kwin-viewer: stream: frame socket: {error}");
                            break path_died(&error).then(|| error.to_string());
                        }
                    }
                };
                // A stream moves only off a dead path, and only when this
                // machine has another one: the window keeps the picture it
                // shows until the first one arrives on the new socket.
                let Some(reason) = died else { break };
                let before = stats.path().clone();
                if shutdown.requested() || !paths.has_other(&before.interface) {
                    break;
                }
                eprintln!(
                    "kwin-viewer: stream: the path over {} died ({reason}); the window keeps its picture while the stream moves to another path",
                    before.interface
                );
                let mut moved = None;
                for attempt in 1..=STREAM_RECONNECT_ATTEMPTS {
                    let opened = request_ticket(&status_dir)
                        .and_then(|ticket| open_stream(&handle, &paths, &secret, &ticket, Some(&before.interface)));
                    match opened {
                        Ok(opened) => {
                            moved = Some(opened);
                            break;
                        }
                        Err(error) => eprintln!(
                            "kwin-viewer: stream: no frame socket on another path (attempt {attempt} of {STREAM_RECONNECT_ATTEMPTS}): {error:#}"
                        ),
                    }
                    if shutdown.requested() {
                        break;
                    }
                }
                let Some(opened) = moved else { break };
                stream = opened.stream;
                decoder = None;
                *title.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = opened.title;
                let path = StreamPath { reconnects: before.reconnects + 1, ..opened.path };
                eprintln!("kwin-viewer: stream: reconnected: {}", path.text());
                path.write(&status_dir);
                *stats.path() = path;
                *registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = opened.registry;
                if sinks.send((opened.sink, opened.cap)).is_err() {
                    break;
                }
            }
            // Every way out of the loop but a shutdown is the end of the stream.
            shutdown.because(Cause::ConnectionLost);
        })?;
    }
    {
        let (stats, shutdown, status_dir) =
            (Arc::clone(&stats), shutdown.clone(), status_dir.to_owned());
        std::thread::Builder::new()
            .name("stream-report".to_owned())
            .spawn(move || report_stream(&stats, &status_dir, &shutdown))?;
    }

    let mut input_state = InputState {
        out: InputOut::Remote(ops),
        last_pos: None,
        held_buttons: 0,
        active_touch: None,
        held_keys: HashSet::new(),
        clipboard: clipboard.map(ViewerClipboard::Stream),
    };
    let result = window_loop(
        ViewerTitle::Remote(&title, authority),
        start,
        &mailbox,
        &shutdown,
        virt,
        &mut input_state,
        None,
        Some(&stats),
        frameless,
    );
    shutdown.request();
    // Dropping the queue closes the socket, which ends the capture on the
    // session's host. The frame thread may still be parked on the socket; it
    // ends with the process.
    drop(input_state);
    let _ =
        runtime.block_on(async { tokio::time::timeout(STREAM_CLOSE_TIMEOUT, sink_closed).await });
    // The next viewer no longer counts this stream on its path.
    if let Some(registry) = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        registry.release();
    }
    result
}

#[derive(Clone, Copy)]
enum Op {
    Motion(f64, f64),
    Button(u32, u32),
    Axis(u32, f64),
    Key(u32, u32),
    // The remote viewer has queued its first rendered frame for presentation.
    Presented,
    // A stream viewer's drawable size in physical pixels.
    Size(u32, u32),
}

impl Op {
    // One input record on the remote pipe: a tag and two 8-byte little-endian
    // words (coordinates as f64 bits, codes and states as u64).
    fn encode(self) -> [u8; 17] {
        let (tag, a, b) = match self {
            Op::Motion(x, y) => (1u8, x.to_bits(), y.to_bits()),
            Op::Button(code, state) => (2, u64::from(code), u64::from(state)),
            Op::Axis(axis, value) => (3, u64::from(axis), value.to_bits()),
            Op::Key(code, state) => (4, u64::from(code), u64::from(state)),
            Op::Presented => (5, 0, 0),
            Op::Size(width, height) => (6, u64::from(width), u64::from(height)),
        };
        let mut record = [0u8; 17];
        record[0] = tag;
        record[1..9].copy_from_slice(&a.to_le_bytes());
        record[9..17].copy_from_slice(&b.to_le_bytes());
        record
    }

    // Read one record; None when the pipe closed or the record is not valid.
    fn decode(input: &mut impl Read) -> std::io::Result<Option<Op>> {
        let mut record = [0u8; 17];
        match input.read_exact(&mut record) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => return Err(error),
        }
        let word = |at: usize| {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&record[at..at + 8]);
            u64::from_le_bytes(bytes)
        };
        let (a, b) = (word(1), word(9));
        let narrow = |value: u64| u32::try_from(value).ok();
        Ok(match record[0] {
            1 => Some(Op::Motion(f64::from_bits(a), f64::from_bits(b))),
            2 => narrow(a)
                .zip(narrow(b))
                .map(|(code, state)| Op::Button(code, state)),
            3 => narrow(a).map(|axis| Op::Axis(axis, f64::from_bits(b))),
            4 => narrow(a)
                .zip(narrow(b))
                .map(|(code, state)| Op::Key(code, state)),
            5 if a == 0 && b == 0 => Some(Op::Presented),
            6 => narrow(a)
                .zip(narrow(b))
                .map(|(width, height)| Op::Size(width, height)),
            _ => None,
        })
    }

    /// What kind of input this is, for the activity marker.
    fn kind(&self) -> &'static str {
        match self {
            Op::Motion(..) => "pointer motion",
            Op::Button(..) => "mouse button",
            Op::Axis(..) => "scroll wheel",
            Op::Key(..) => "key",
            Op::Presented => "presented frame",
            Op::Size(..) => "viewer size",
        }
    }

    fn emit(self, fake_input: &OrgKdeKwinFakeInput) {
        match self {
            Op::Motion(x, y) => fake_input.pointer_motion_absolute(x, y),
            Op::Button(code, state) => fake_input.button(code, state),
            Op::Axis(axis, value) => fake_input.axis(axis, value),
            Op::Key(code, state) => fake_input.keyboard_key(code, state),
            Op::Presented | Op::Size(..) => {}
        }
    }
}

// The way to the process beside the session: the ssh pipe of `--serve`, or the
// frame socket of `--stream-serve` (a task writes each record as one binary
// WebSocket message).
#[derive(Clone)]
enum OpSink {
    Pipe(Arc<Mutex<std::process::ChildStdin>>),
    Socket(tokio::sync::mpsc::Sender<Outgoing>, Shutdown),
}

// What a stream viewer sends, in the order it was queued: an input record (a
// binary message) or a clipboard request (a text message).
enum Outgoing {
    Op(Op),
    Request(Request),
}

impl OpSink {
    fn send(&self, op: Op) {
        match self {
            OpSink::Pipe(pipe) => send_remote_op(pipe, op),
            OpSink::Socket(..) => self.queue(Outgoing::Op(op)),
        }
    }

    // Queued like an input record, so it reaches the session's host before
    // the key record queued after it. The pipe of `--serve` carries none.
    fn request(&self, request: Request) {
        self.queue(Outgoing::Request(request));
    }

    fn queue(&self, outgoing: Outgoing) {
        use tokio::sync::mpsc::error::TrySendError;
        let OpSink::Socket(queue, shutdown) = self else {
            return;
        };
        match queue.try_send(outgoing) {
            Ok(()) => {}
            Err(TrySendError::Closed(_)) => eprintln!("kwin-viewer: frame socket closed"),
            // A dropped record could leave a key held in the session, so
            // the stream ends instead.
            Err(TrySendError::Full(_)) => {
                if !shutdown.requested() {
                    eprintln!(
                        "kwin-viewer: stream: the session's host took none of {STREAM_INPUT_QUEUE} input records; closing"
                    );
                }
                shutdown.because(Cause::ConnectionLost);
            }
        }
    }
}

// Where forwarded input goes: directly to the local compositor, or to the
// process beside a remote session that forwards it to its local compositor.
enum InputOut {
    Local {
        fake_input: OrgKdeKwinFakeInput,
        conn: Connection,
        activity: std::fs::File,
        audit: Arc<KeyAudit>,
    },
    Remote(OpSink),
}

impl InputOut {
    fn send(&self, op: Op) {
        match self {
            InputOut::Local {
                fake_input,
                conn,
                activity,
                audit,
            } => {
                if let Op::Key(code, state) = op {
                    audit.record_key(code, state != 0, None);
                }
                if !matches!(op, Op::Presented | Op::Size(..)) {
                    // The marker's time is the last input; its content names the
                    // kind, so a pause the user did not cause can be traced.
                    let kind = op.kind();
                    if let Err(error) = activity
                        .set_len(kind.len() as u64)
                        .and_then(|()| {
                            std::os::unix::fs::FileExt::write_all_at(activity, kind.as_bytes(), 0)
                        })
                        .and_then(|()| {
                            activity.set_times(
                                std::fs::FileTimes::new()
                                    .set_modified(std::time::SystemTime::now()),
                            )
                        })
                    {
                        eprintln!("kwin-viewer: update input activity marker: {error}");
                    }
                }
                op.emit(fake_input);
                let _ = conn.flush();
            }
            InputOut::Remote(sink) => sink.send(op),
        }
    }

    /// Release every key the local injector still holds down, logging each as a
    /// synthesized release named by `reason`, so a modifier held when the viewer
    /// exits does not stay stuck in the session (#1006). A no-op for a remote
    /// sink: the session-side `--serve`/`--stream-serve` injector releases when
    /// its own frame socket or pipe closes.
    fn release_held(&self, reason: &str) {
        let InputOut::Local {
            fake_input,
            conn,
            audit,
            ..
        } = self
        else {
            return;
        };
        let held = audit.held_keys();
        if held.is_empty() {
            return;
        }
        for code in &held {
            fake_input.keyboard_key(*code, 0);
            audit.record_key(*code, false, Some(reason));
        }
        let _ = conn.flush();
        eprintln!(
            "kwin-viewer: {reason} — released {} held key(s) in the session",
            held.len()
        );
    }
}

fn send_remote_op(pipe: &Arc<Mutex<std::process::ChildStdin>>, op: Op) {
    let Ok(mut pipe) = pipe.lock() else { return };
    if pipe
        .write_all(&op.encode())
        .and_then(|()| pipe.flush())
        .is_err()
    {
        eprintln!("kwin-viewer: remote input pipe closed");
    }
}

struct InputState {
    out: InputOut,
    // Last cursor position in window pixel coords, updated on every
    // CursorMoved regardless of whether the move is forwarded. Needed so a
    // fresh click can snap the container's cursor to the click position
    // before the button press, without ever leaking intervening moves.
    last_pos: Option<(f64, f64)>,
    // Currently-held mouse buttons. Non-empty means we're in a drag and
    // pointer motions should be forwarded so the drag actually drags.
    held_buttons: u32,
    // One touch controls the same pointer used by local and remote mouse input.
    active_touch: Option<u64>,
    // Evdev keycodes currently held inside the container. We forcibly
    // release them on focus loss; otherwise a missed Released event (e.g.
    // user releases Shift outside the viewer window) leaves a modifier
    // stuck inside the container, and every subsequent letter the user
    // types arrives shifted — looks exactly like "I cant type."
    held_keys: HashSet<u32>,
    // Copy/paste handoff between the viewer user's clipboard and the
    // session's. The `--remote` viewer has none, and neither has a stream
    // viewer whose machine or whose sender cannot bridge.
    clipboard: Option<ViewerClipboard>,
}

fn map_window_to_virtual(
    pos: (f64, f64),
    win_w: u32,
    win_h: u32,
    virt: (u32, u32),
) -> Option<(f64, f64)> {
    if win_w == 0 || win_h == 0 {
        return None;
    }
    Some((
        pos.0 * f64::from(virt.0) / f64::from(win_w),
        pos.1 * f64::from(virt.1) / f64::from(win_h),
    ))
}

fn forward_input(
    event: &WindowEvent,
    window_size: (u32, u32),
    virt: (u32, u32),
    state: &mut InputState,
    numlock: Option<(&NumLockSync, &OrgKdeKwinFakeInput, &Connection)>,
) {
    if let WindowEvent::Focused(true) = event
        && let Some((numlock, fake_input, conn)) = numlock
        && let Err(error) = numlock.apply(fake_input, conn)
    {
        eprintln!("kwin-viewer: Num Lock synchronization failed: {error}");
    }
    if let WindowEvent::Focused(false) = event {
        if state.active_touch.take().is_some() {
            state.out.send(Op::Button(BTN_LEFT, 0));
        }
        // Drain any keys that were forwarded as pressed but whose Released
        // event we may not see — release them all so no modifier stays
        // stuck inside the container while the user is elsewhere on host.
        for &code in &state.held_keys {
            state.out.send(Op::Key(code, 0));
        }
        if !state.held_keys.is_empty() {
            eprintln!(
                "kwin-viewer: focus lost — released {} held key(s)",
                state.held_keys.len()
            );
            state.held_keys.clear();
        }
    }
    match event {
        WindowEvent::Touch(touch) => {
            let begin = touch.phase == TouchPhase::Started
                && state.active_touch.is_none()
                && state.held_buttons == 0;
            let mapped = map_window_to_virtual(
                (touch.location.x, touch.location.y),
                window_size.0,
                window_size.1,
                virt,
            );
            if begin {
                if mapped.is_none() {
                    return;
                }
                state.active_touch = Some(touch.id);
            }
            if state.active_touch != Some(touch.id) {
                return;
            }
            if touch.phase != TouchPhase::Cancelled
                && let Some((x, y)) = mapped
            {
                state.last_pos = Some((touch.location.x, touch.location.y));
                state.out.send(Op::Motion(x, y));
            }
            if begin {
                state.out.send(Op::Button(BTN_LEFT, 1));
            } else if matches!(touch.phase, TouchPhase::Ended | TouchPhase::Cancelled) {
                state.out.send(Op::Button(BTN_LEFT, 0));
                state.active_touch = None;
            }
        }
        WindowEvent::CursorMoved { position, .. } => {
            // Keep the latest host cursor position for a subsequent click,
            // while forwarding motion only during an active drag. Idle hover
            // does not change the agent's session pointer.
            state.last_pos = Some((position.x, position.y));
            if state.held_buttons == 0 {
                return;
            }
            if let Some((x, y)) =
                map_window_to_virtual((position.x, position.y), window_size.0, window_size.1, virt)
            {
                state.out.send(Op::Motion(x, y));
            }
        }
        WindowEvent::MouseInput {
            state: btn_state,
            button,
            ..
        } => {
            if state.active_touch.is_some() {
                return;
            }
            let code = match button {
                MouseButton::Left => BTN_LEFT,
                MouseButton::Right => BTN_RIGHT,
                MouseButton::Middle => BTN_MIDDLE,
                _ => return,
            };
            let pressed = matches!(btn_state, ElementState::Pressed);
            if pressed {
                // Snap the session cursor to the latest host position before
                // the button press so the click lands where the user expects.
                if let Some(pos) = state.last_pos
                    && let Some((x, y)) =
                        map_window_to_virtual(pos, window_size.0, window_size.1, virt)
                {
                    state.out.send(Op::Motion(x, y));
                }
                state.held_buttons = state.held_buttons.saturating_add(1);
            } else {
                state.held_buttons = state.held_buttons.saturating_sub(1);
            }
            state
                .out
                .send(Op::Button(code, if pressed { 1 } else { 0 }));
        }
        WindowEvent::MouseWheel { delta, .. } => {
            let (dx, dy) = match delta {
                MouseScrollDelta::LineDelta(x, y) => (f64::from(*x) * 15.0, f64::from(*y) * 15.0),
                MouseScrollDelta::PixelDelta(p) => (p.x, p.y),
            };
            if dy != 0.0 {
                state.out.send(Op::Axis(AXIS_VERTICAL, -dy));
            }
            if dx != 0.0 {
                state.out.send(Op::Axis(AXIS_HORIZONTAL, -dx));
            }
        }
        WindowEvent::KeyboardInput { event: key, .. } => {
            let PhysicalKey::Code(kc) = key.physical_key else {
                return;
            };
            let Some(evdev) = key_code_to_evdev(kc) else {
                return;
            };
            let op = key_op(evdev, key.state, key.repeat);
            if matches!(key.state, ElementState::Pressed) {
                let first_press = state.held_keys.insert(evdev);
                if first_press
                    && let Some(chord) = clipboard_chord(evdev, &state.held_keys)
                    && let Some(bridge) = state.clipboard.as_mut()
                    && let Err(error) = bridge.before(chord)
                {
                    eprintln!("kwin-viewer: clipboard handoff failed: {error:#}");
                }
            } else {
                state.held_keys.remove(&evdev);
            }
            if let Some(op) = op {
                state.out.send(op);
            }
        }
        _ => {}
    }
}

/// Forward initial key presses and releases. The session generates its own
/// repeats for a held key, so forwarding the host's repeats would double them.
fn key_op(evdev: u32, state: ElementState, repeat: bool) -> Option<Op> {
    if repeat {
        return None;
    }
    Some(Op::Key(
        evdev,
        u32::from(matches!(state, ElementState::Pressed)),
    ))
}

fn key_code_to_evdev(kc: winit::keyboard::KeyCode) -> Option<u32> {
    use winit::keyboard::KeyCode as K;
    // Linux input-event-codes.h values. Intentionally a flat match — expands
    // only for keys we actually need to forward.
    Some(match kc {
        K::KeyA => 30,
        K::KeyB => 48,
        K::KeyC => 46,
        K::KeyD => 32,
        K::KeyE => 18,
        K::KeyF => 33,
        K::KeyG => 34,
        K::KeyH => 35,
        K::KeyI => 23,
        K::KeyJ => 36,
        K::KeyK => 37,
        K::KeyL => 38,
        K::KeyM => 50,
        K::KeyN => 49,
        K::KeyO => 24,
        K::KeyP => 25,
        K::KeyQ => 16,
        K::KeyR => 19,
        K::KeyS => 31,
        K::KeyT => 20,
        K::KeyU => 22,
        K::KeyV => 47,
        K::KeyW => 17,
        K::KeyX => 45,
        K::KeyY => 21,
        K::KeyZ => 44,
        K::Digit0 => 11,
        K::Digit1 => 2,
        K::Digit2 => 3,
        K::Digit3 => 4,
        K::Digit4 => 5,
        K::Digit5 => 6,
        K::Digit6 => 7,
        K::Digit7 => 8,
        K::Digit8 => 9,
        K::Digit9 => 10,
        K::Enter => 28,
        K::Escape => 1,
        K::Backspace => 14,
        K::Tab => 15,
        K::Space => 57,
        K::Minus => 12,
        K::Equal => 13,
        K::BracketLeft => 26,
        K::BracketRight => 27,
        K::Backslash => 43,
        K::Semicolon => 39,
        K::Quote => 40,
        K::Backquote => 41,
        K::Comma => 51,
        K::Period => 52,
        K::Slash => 53,
        K::CapsLock => 58,
        K::NumLock => evdev_code(evdev::KeyCode::KEY_NUMLOCK),
        K::Numpad0 => evdev_code(evdev::KeyCode::KEY_KP0),
        K::Numpad1 => evdev_code(evdev::KeyCode::KEY_KP1),
        K::Numpad2 => evdev_code(evdev::KeyCode::KEY_KP2),
        K::Numpad3 => evdev_code(evdev::KeyCode::KEY_KP3),
        K::Numpad4 => evdev_code(evdev::KeyCode::KEY_KP4),
        K::Numpad5 => evdev_code(evdev::KeyCode::KEY_KP5),
        K::Numpad6 => evdev_code(evdev::KeyCode::KEY_KP6),
        K::Numpad7 => evdev_code(evdev::KeyCode::KEY_KP7),
        K::Numpad8 => evdev_code(evdev::KeyCode::KEY_KP8),
        K::Numpad9 => evdev_code(evdev::KeyCode::KEY_KP9),
        K::NumpadAdd => evdev_code(evdev::KeyCode::KEY_KPPLUS),
        K::NumpadComma => evdev_code(evdev::KeyCode::KEY_KPCOMMA),
        K::NumpadDecimal => evdev_code(evdev::KeyCode::KEY_KPDOT),
        K::NumpadDivide => evdev_code(evdev::KeyCode::KEY_KPSLASH),
        K::NumpadEnter => evdev_code(evdev::KeyCode::KEY_KPENTER),
        K::NumpadEqual => evdev_code(evdev::KeyCode::KEY_KPEQUAL),
        K::NumpadMultiply => evdev_code(evdev::KeyCode::KEY_KPASTERISK),
        K::NumpadSubtract => evdev_code(evdev::KeyCode::KEY_KPMINUS),
        K::F1 => 59,
        K::F2 => 60,
        K::F3 => 61,
        K::F4 => 62,
        K::F5 => 63,
        K::F6 => 64,
        K::F7 => 65,
        K::F8 => 66,
        K::F9 => 67,
        K::F10 => 68,
        K::F11 => 87,
        K::F12 => 88,
        K::ArrowUp => 103,
        K::ArrowDown => 108,
        K::ArrowLeft => 105,
        K::ArrowRight => 106,
        K::Home => 102,
        K::End => 107,
        K::PageUp => 104,
        K::PageDown => 109,
        K::Delete => 111,
        K::Insert => 110,
        K::ShiftLeft => 42,
        K::ShiftRight => 54,
        K::ControlLeft => 29,
        K::ControlRight => 97,
        K::AltLeft => 56,
        K::AltRight => 100,
        K::SuperLeft => 125,
        K::SuperRight => 126,
        _ => return None,
    })
}

// PipeWire path: connect to the container's PIPEWIRE_REMOTE socket, create an
// input stream targeting the screencast node KWin handed us, advertise SHM
// RGBA-family formats, and copy each frame into the mailbox.
fn run_pipewire(
    socket_path: PathBuf,
    node_id: u32,
    mailbox: FrameMailbox,
    virt: (u32, u32),
    quit: pipewire::channel::Receiver<()>,
    layout: CaptureLayout,
) -> anyhow::Result<()> {
    use pipewire as pw;
    use pw::spa;
    use spa::pod::Pod;

    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    // Lets main stop this loop and join the thread instead of leaving it
    // running on a session that is going away.
    let quit_requested = std::rc::Rc::new(Cell::new(false));
    let _quit = quit.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        let quit_requested = std::rc::Rc::clone(&quit_requested);
        move |()| {
            quit_requested.set(true);
            mainloop.quit();
        }
    });
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    // remote.name as an absolute path bypasses XDG_RUNTIME_DIR joining, so we
    // can keep the host's env untouched and still land on the container's
    // pipewire socket.
    let remote_props = pw::properties::properties! {
        *pw::keys::REMOTE_NAME => socket_path.to_string_lossy().to_string(),
    };
    let core = context.connect_rc(Some(remote_props))?;

    let state_path = socket_path
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join("viewer-pipewire.json");
    // The node the compositor named must be one of this daemon's. The list
    // of its objects is complete once the daemon answers the sync that
    // follows the registry request.
    write_pipewire_state(
        &state_path,
        node_id,
        "listing the nodes of the session's PipeWire daemon",
    );
    let node_listed = std::rc::Rc::new(Cell::new(false));
    {
        let registry = core.get_registry()?;
        let _globals = registry
            .add_listener_local()
            .global({
                let node_listed = std::rc::Rc::clone(&node_listed);
                move |global| {
                    // Another daemon's node number can be some other node
                    // here, a camera for one; only a screencast stream is
                    // what the compositor named.
                    if global.id == node_id
                        && global.type_ == pw::types::ObjectType::Node
                        && global.props.is_some_and(|props| {
                            props.get("media.class") == Some(SCREENCAST_MEDIA_CLASS)
                        })
                    {
                        node_listed.set(true);
                    }
                }
            })
            .register();
        let listed = core.sync(0)?;
        let _done = core
            .add_listener_local()
            .done({
                let mainloop = mainloop.clone();
                move |id, seq| {
                    if id == pw::core::PW_ID_CORE && seq == listed {
                        mainloop.quit();
                    }
                }
            })
            .register();
        mainloop.run();
    }
    if quit_requested.get() {
        return Ok(());
    }
    if !node_listed.get() {
        let reason = foreign_node_reason(node_id, &socket_path);
        write_pipewire_state(&state_path, node_id, &reason);
        anyhow::bail!(reason);
    }

    struct UserData {
        format: spa::param::video::VideoInfoRaw,
        mailbox: FrameMailbox,
        first_frame_received: bool,
        layout: CaptureLayout,
        serial: u64,
    }
    let data = UserData {
        format: spa::param::video::VideoInfoRaw::default(),
        mailbox,
        first_frame_received: false,
        layout,
        serial: 0,
    };

    let stream = pw::stream::StreamBox::new(
        &core,
        "kwin-viewer",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    // What PipeWire said when it ended the stream. Nothing puts a stream that
    // is in the error state back to work, so the loop ends with it.
    let stream_error = std::rc::Rc::new(std::cell::RefCell::new(None::<String>));
    let _listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed({
            let stream_error = std::rc::Rc::clone(&stream_error);
            let mainloop = mainloop.clone();
            move |_, _, old, new| {
                eprintln!("kwin-viewer: pw stream {old:?} -> {new:?}");
                write_pipewire_state(&state_path, node_id, &format!("{new:?}"));
                if let pw::stream::StreamState::Error(message) = new {
                    stream_error.borrow_mut().get_or_insert(message);
                    mainloop.quit();
                }
            }
        })
        .param_changed(|_, ud, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() { return }
            let Ok((media_type, media_subtype)) = spa::param::format_utils::parse_format(param) else { return };
            if media_type != spa::param::format::MediaType::Video
                || media_subtype != spa::param::format::MediaSubtype::Raw
            {
                return;
            }
            if ud.format.parse(param).is_err() { return }
            eprintln!(
                "kwin-viewer: negotiated {:?} {}x{} @ {}/{}",
                ud.format.format(),
                ud.format.size().width,
                ud.format.size().height,
                ud.format.framerate().num,
                ud.format.framerate().denom,
            );
        })
        .process(|stream, ud| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let datas = buffer.datas_mut();
            if datas.is_empty() { return }
            let d = &mut datas[0];
            let chunk = d.chunk();
            let size = chunk.size() as usize;
            let stride = chunk.stride() as usize;
            let Some(raw) = d.data() else { return };
            if raw.is_empty() || size == 0 { return }
            let w = ud.format.size().width;
            let h = ud.format.size().height;
            if w == 0 || h == 0 { return }
            let src_fmt = ud.format.format();

            let captured_micros = unix_micros();
            let pixels = match &ud.layout {
                CaptureLayout::Rgba => {
                    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
                    convert_to_rgba(raw, &mut rgba, w as usize, h as usize, stride, src_fmt);
                    rgba
                }
                CaptureLayout::Bgrx(pool) => {
                    copy_as_bgrx(raw, w as usize, h as usize, stride, src_fmt, recycled(pool))
                }
            };
            ud.serial += 1;

            if !ud.first_frame_received {
                eprintln!(
                    "kwin-viewer: first PipeWire frame received: {}x{}, chunk={}, stride={}, mapped={}",
                    w,
                    h,
                    size,
                    stride,
                    raw.len()
                );
                ud.first_frame_received = true;
            }
            let replaced =
                store_frame(&ud.mailbox, Frame { width: w, height: h, pixels, captured_micros, serial: ud.serial });
            if let (Some(replaced), CaptureLayout::Bgrx(pool)) = (replaced, &ud.layout) {
                recycle(pool, replaced.pixels);
            }
        })
        .register()?;

    let format_pod = build_format_pod(virt)?;
    let mut params =
        [Pod::from_bytes(&format_pod).ok_or_else(|| anyhow::anyhow!("format pod invalid"))?];

    stream.connect(
        spa::utils::Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    mainloop.run();
    if let Some(message) = stream_error.borrow_mut().take() {
        anyhow::bail!(
            "the session's PipeWire daemon ended the stream from screencast node {node_id}: {message}"
        );
    }
    Ok(())
}

fn build_format_pod(virt: (u32, u32)) -> anyhow::Result<Vec<u8>> {
    use pipewire as pw;
    use pw::spa;
    let obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaType,
            Id,
            spa::param::format::MediaType::Video
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            spa::param::video::VideoFormat::BGRx,
            spa::param::video::VideoFormat::BGRx,
            spa::param::video::VideoFormat::BGRA,
            spa::param::video::VideoFormat::RGBx,
            spa::param::video::VideoFormat::RGBA,
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle {
                width: virt.0,
                height: virt.1
            },
            spa::utils::Rectangle {
                width: 1,
                height: 1
            },
            spa::utils::Rectangle {
                width: 8192,
                height: 8192
            }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: 60, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: 240, denom: 1 }
        ),
    );
    let bytes = spa::pod::serialize::PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|e| anyhow::anyhow!("pod serialize: {e}"))?
    .0
    .into_inner();
    Ok(bytes)
}

// The captured rows without their stride padding, as BGRx: the layout KWin
// delivers and the DSC encoder and the raw packer read. `out` is a buffer to
// fill; one that held a picture of this size is not allocated again.
fn copy_as_bgrx(
    src: &[u8],
    w: usize,
    h: usize,
    stride: usize,
    fmt: pipewire::spa::param::video::VideoFormat,
    mut out: Vec<u8>,
) -> Vec<u8> {
    use pipewire::spa::param::video::VideoFormat as F;
    let row = w * 4;
    out.clear();
    out.reserve_exact(row * h);
    for y in 0..h {
        let Some(line) = src.get(y * stride..y * stride + row) else {
            break;
        };
        out.extend_from_slice(line);
    }
    out.resize(row * h, 0);
    if matches!(fmt, F::RGBA | F::RGBx) {
        for pixel in out.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
    }
    out
}

fn convert_to_rgba(
    src: &[u8],
    dst: &mut [u8],
    w: usize,
    h: usize,
    stride: usize,
    fmt: pipewire::spa::param::video::VideoFormat,
) {
    use pipewire::spa::param::video::VideoFormat as F;
    for y in 0..h {
        let row_off = y * stride;
        let dst_off = y * w * 4;
        if row_off + w * 4 > src.len() || dst_off + w * 4 > dst.len() {
            break;
        }
        let row = &src[row_off..row_off + w * 4];
        let out = &mut dst[dst_off..dst_off + w * 4];
        match fmt {
            F::RGBA | F::RGBx => out.copy_from_slice(row),
            F::BGRA | F::BGRx => {
                for x in 0..w {
                    let i = x * 4;
                    out[i] = row[i + 2];
                    out[i + 1] = row[i + 1];
                    out[i + 2] = row[i];
                    out[i + 3] = if matches!(fmt, F::BGRA) {
                        row[i + 3]
                    } else {
                        255
                    };
                }
            }
            _ => {
                // Unsupported — paint magenta so the bug is visible.
                for x in 0..w {
                    let i = x * 4;
                    out[i] = 255;
                    out[i + 1] = 0;
                    out[i + 2] = 255;
                    out[i + 3] = 255;
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod display_discovery_tests {
    use super::find_wayland_socket;
    use std::os::unix::net::UnixListener;

    #[test]
    fn the_live_wayland_socket_wins_over_stale_and_unrelated_names() {
        let runtime =
            std::env::temp_dir().join(format!("kwin-viewer-display-{}", std::process::id()));
        std::fs::create_dir_all(&runtime).expect("create runtime directory");
        // A bound-then-dropped listener leaves a socket file nothing answers on.
        drop(UnixListener::bind(runtime.join("wayland-0")).expect("stale socket"));
        let _live = UnixListener::bind(runtime.join("wayland-1")).expect("live socket");
        std::fs::write(runtime.join("wayland-0.lock"), []).expect("lock file");
        std::fs::write(runtime.join("wayland-x"), []).expect("unrelated file");
        let found = find_wayland_socket(&runtime);
        let _ = std::fs::remove_dir_all(&runtime);
        assert_eq!(found.as_deref(), Some("wayland-1"));
    }

    #[test]
    fn no_display_socket_is_none() {
        let runtime =
            std::env::temp_dir().join(format!("kwin-viewer-nodisplay-{}", std::process::id()));
        std::fs::create_dir_all(&runtime).expect("create runtime directory");
        assert_eq!(find_wayland_socket(&runtime), None);
        assert_eq!(find_wayland_socket(&runtime.join("missing")), None);
        let _ = std::fs::remove_dir_all(&runtime);
    }
}

#[cfg(test)]
mod start_tests {
    use super::*;

    // A start whose limit has no thread: the tests take its turns.
    fn start(dir: Option<&std::path::Path>) -> Start {
        Start::untimed(dir, &Shutdown::default(), DESKTOP_ANSWER)
    }

    // Takes all turns of `time`, and says whether the limit's thread would have
    // ended the viewer in one of them.
    fn turns(start: &Start, time: Duration) -> bool {
        let mut ends = false;
        for _ in 0..time.as_millis() / DISPATCH_POLL_INTERVAL.as_millis() {
            ends |= start.progress().turn(start.shutdown.cause());
        }
        ends
    }

    const ONE_TURN: Duration = DISPATCH_POLL_INTERVAL;

    fn why(result: anyhow::Result<()>) -> String {
        result.map_or_else(|error| error.to_string(), |()| "no reason".to_owned())
    }

    #[test]
    fn every_step_of_a_start_has_the_full_limit() {
        let start = start(None);
        for step in [SESSION_ANSWER, WINDOW_SIZE, FIRST_PICTURE, FIRST_DRAW] {
            assert!(!turns(&start, FIRST_FRAME_TIMEOUT - ONE_TURN));
            assert!(start.progress().missed.is_none(), "{step}");
            start.waits_for(step);
        }
        assert!(!turns(&start, FIRST_FRAME_TIMEOUT));
        // Nothing that comes afterwards takes the end back.
        start.waits_for(FIRST_PICTURE);
        assert!(turns(&start, START_LEAVE_GRACE));
        assert!(!start.done());
        let reason = why(start.result(Ok(())));
        assert!(reason.contains(FIRST_DRAW), "{reason}");
    }

    #[test]
    fn a_viewer_with_a_picture_has_no_limit_and_keeps_its_own_end() {
        let start = start(None);
        assert!(start.done());
        assert!(!start.done());
        assert!(!turns(&start, 2 * FIRST_FRAME_TIMEOUT));
        assert_eq!(why(start.result(Ok(()))), "no reason");
        let ended = start.result(Err(anyhow::anyhow!("the stream broke")));
        assert_eq!(why(ended), "the stream broke");
    }

    #[test]
    fn a_missed_step_is_named_with_the_stage_of_the_stream() -> std::io::Result<()> {
        let dir = std::env::temp_dir().join(format!("kwin-viewer-start-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let start = start(Some(&dir));
        start.waits_for(FIRST_PICTURE);
        let status = std::fs::read_to_string(dir.join(VIEWER_STATUS_FILE))?;
        assert!(
            status.contains("starting") && status.contains(FIRST_PICTURE),
            "{status}"
        );
        write_pipewire_state(&dir.join("viewer-pipewire.json"), 40, "Connecting");
        assert!(turns(&start, FIRST_FRAME_TIMEOUT + START_LEAVE_GRACE));
        // What the viewer itself says of its end is only the consequence.
        let reason = why(start.result(Err(anyhow::anyhow!("the window left"))));
        std::fs::remove_dir_all(&dir)?;
        assert!(
            reason.contains(FIRST_PICTURE) && reason.contains("Connecting"),
            "{reason}"
        );
        Ok(())
    }

    // The capture can fail while the main thread still makes its window.
    #[test]
    fn a_start_whose_capture_failed_ends_with_that_reason() {
        let start = start(None);
        start.capture_failed("another daemon".to_owned());
        start.capture_failed("a later one".to_owned());
        assert_eq!(start.shutdown.cause(), Some(Cause::ConnectionLost));
        assert!(!turns(&start, START_LEAVE_GRACE - ONE_TURN));
        assert!(turns(&start, ONE_TURN));
        assert_eq!(why(start.end(&start.progress(), Ok(()))), "another daemon");
        // Nor does the limit put its own reason in that place.
        turns(&start, FIRST_FRAME_TIMEOUT);
        assert_eq!(why(start.result(Ok(()))), "another daemon");

        // A picture was there before it failed.
        let start = self::start(None);
        assert!(start.done());
        start.capture_failed("the stream broke".to_owned());
        assert!(!turns(&start, FIRST_FRAME_TIMEOUT));
        assert_eq!(why(start.result(Ok(()))), "the stream broke");
    }

    // The threads a failing main thread drops request the shutdown before its
    // error is known, so nobody else may write the end then.
    #[test]
    fn a_main_thread_that_leaves_says_itself_why() {
        let start = start(None);
        start.shutdown.request();
        assert!(!turns(&start, FIRST_FRAME_TIMEOUT - ONE_TURN));
        let ended = start.result(Err(anyhow::anyhow!("no such output")));
        assert_eq!(why(ended), "no such output");
        assert!(!turns(&start, 2 * FIRST_FRAME_TIMEOUT));

        // One that never leaves still ends, and after a signal at once.
        let start = self::start(None);
        start.shutdown.request();
        assert!(turns(&start, FIRST_FRAME_TIMEOUT + START_LEAVE_GRACE));
        let start = self::start(None);
        start.shutdown.because(Cause::Signal);
        assert!(turns(&start, START_LEAVE_GRACE));
        assert_eq!(why(start.result(Ok(()))), "no reason");
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;

    fn same(a: Op, b: Op) -> bool {
        a.encode() == b.encode()
    }

    #[test]
    fn input_records_round_trip() -> std::io::Result<()> {
        let ops = [
            Op::Motion(12.5, 700.25),
            Op::Button(BTN_LEFT, 1),
            Op::Axis(AXIS_VERTICAL, -30.0),
            Op::Key(30, 0),
            Op::Presented,
            Op::Size(1280, 720),
        ];
        let bytes: Vec<u8> = ops.iter().flat_map(|op| op.encode()).collect();
        let mut input = Cursor::new(bytes);
        for op in ops {
            let decoded = Op::decode(&mut input)?.ok_or(std::io::ErrorKind::InvalidData)?;
            assert!(same(op, decoded));
        }
        assert!(Op::decode(&mut input)?.is_none());
        Ok(())
    }

    #[test]
    fn host_auto_repeat_sends_nothing() {
        assert!(key_op(30, ElementState::Pressed, true).is_none());
        assert!(
            key_op(30, ElementState::Pressed, false).is_some_and(|op| same(op, Op::Key(30, 1)))
        );
        assert!(
            key_op(30, ElementState::Released, false).is_some_and(|op| same(op, Op::Key(30, 0)))
        );
    }

    #[test]
    fn unknown_or_out_of_range_records_end_the_stream() -> std::io::Result<()> {
        let mut record = Op::Key(30, 1).encode();
        record[0] = 99;
        assert!(Op::decode(&mut Cursor::new(record))?.is_none());
        let mut record = Op::Key(30, 1).encode();
        record[1..9].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(Op::decode(&mut Cursor::new(record))?.is_none());
        Ok(())
    }

    fn picture(payload: Payload, settle: bool) -> Header {
        Header {
            payload,
            settle,
            width: 4,
            height: 2,
            bpp_x16: 96,
            sequence: 0,
            captured_micros: 0,
            sender_micros: 0,
        }
    }

    #[test]
    fn a_frame_no_redraw_comes_for_is_drawn_after_a_tenth_of_a_second() {
        let long = UNSHOWN_DRAW_AFTER;
        let short = long - Duration::from_millis(1);
        assert!(draws_unshown(true, true, long));
        // A shown window redraws on a frame callback well before that.
        assert!(!draws_unshown(true, true, short));
        // Nothing waits to be drawn.
        assert!(!draws_unshown(true, false, long));
        // The first frame comes with the window's first redraw.
        assert!(!draws_unshown(false, true, long));
        assert!(UNSHOWN_DRAW_POLL <= UNSHOWN_DRAW_AFTER);
    }

    #[test]
    fn presents_the_compositor_did_not_ask_for_are_counted_apart() {
        let stats = StreamStats::default();
        stats.presented(unix_micros(), false);
        stats.presented(unix_micros(), true);
        stats.presented(unix_micros(), true);
        let counters = stats.take();
        assert_eq!((counters.presented, counters.presented_unshown), (3, 2));
        assert_eq!(
            (counters.recent.presented, counters.recent.presented_unshown),
            (3, 2)
        );
        let next = stats.take();
        assert_eq!(
            (next.presented_unshown, next.recent.presented_unshown),
            (2, 0)
        );
    }

    #[test]
    fn a_settle_frame_is_counted_and_is_not_a_mode_switch() {
        let stats = StreamStats::default();
        // DSC, the still frame once more exactly, DSC again: one settle, and
        // the stream's mode never changed.
        stats.arrived(&picture(Payload::Dsc, false), 100);
        stats.arrived(&picture(Payload::Raw, true), 300);
        stats.arrived(&picture(Payload::Dsc, false), 100);
        {
            let counters = stats.counters();
            assert_eq!(
                (
                    counters.mode_switches,
                    counters.settles,
                    counters.stream_raw
                ),
                (0, 1, Some(false))
            );
            assert_eq!((counters.bytes, counters.recent.bytes), (500, 500));
        }
        // The stream turns raw and back to DSC: two switches.
        stats.arrived(&picture(Payload::Raw, false), 300);
        stats.arrived(&picture(Payload::Raw, false), 300);
        assert_eq!(stats.counters().stream_raw, Some(true));
        stats.arrived(&picture(Payload::Dsc, false), 100);
        stats.arrived(&picture(Payload::Raw, true), 300);
        let counters = stats.counters();
        assert_eq!(
            (
                counters.mode_switches,
                counters.settles,
                counters.stream_raw
            ),
            (2, 2, Some(false))
        );
    }

    #[test]
    fn a_capture_takes_the_buffer_of_one_that_is_done_with() {
        use pipewire::spa::param::video::VideoFormat;
        let pool: BufferPool = Arc::default();
        let (width, height, stride) = (3usize, 2usize, 3 * 4 + 4);
        let source: Vec<u8> = (0..stride * height).map(|index| index as u8).collect();
        let rows: Vec<u8> = source
            .chunks_exact(stride)
            .flat_map(|row| row[..width * 4].to_vec())
            .collect();
        let first = copy_as_bgrx(
            &source,
            width,
            height,
            stride,
            VideoFormat::BGRx,
            recycled(&pool),
        );
        assert_eq!(first, rows);
        let address = first.as_ptr();
        recycle(&pool, first);
        // The next capture of the same size fills the same allocation.
        let second = copy_as_bgrx(
            &source,
            width,
            height,
            stride,
            VideoFormat::RGBx,
            recycled(&pool),
        );
        assert_eq!(second.as_ptr(), address);
        let swapped: Vec<u8> = rows
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[2], pixel[1], pixel[0], pixel[3]])
            .collect();
        assert_eq!(second, swapped);
        // The pool keeps a few buffers, not every one it is handed.
        for _ in 0..3 * CAPTURE_POOL_BUFFERS {
            recycle(&pool, vec![0; 16]);
        }
        assert_eq!(pool.lock().unwrap().len(), CAPTURE_POOL_BUFFERS);
    }

    #[test]
    fn the_swapchain_is_unorm_in_the_srgb_colour_space_when_the_surface_offers_it() {
        let offer = |format, color_space| vk::SurfaceFormatKHR {
            format,
            color_space,
        };
        let srgb = vk::ColorSpaceKHR::SRGB_NONLINEAR;
        let offered = [
            offer(vk::Format::B8G8R8A8_SRGB, srgb),
            offer(vk::Format::A2B10G10R10_UNORM_PACK32, srgb),
            offer(
                vk::Format::B8G8R8A8_UNORM,
                vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT,
            ),
            offer(vk::Format::R8G8B8A8_UNORM, srgb),
            offer(vk::Format::B8G8R8A8_UNORM, srgb),
        ];
        // The first UNORM sRGB format, before an _SRGB format that would
        // apply the transfer curve to the session's values.
        assert_eq!(exact_surface_format(&offered), offered[3]);
        // Without one: any 8-bit UNORM format, then whatever comes first.
        assert_eq!(exact_surface_format(&offered[..3]), offered[2]);
        assert_eq!(exact_surface_format(&offered[..2]), offered[0]);
    }
    #[test]
    fn frames_keep_their_pixels_across_the_wire() -> anyhow::Result<()> {
        let rgba: Vec<u8> = (0..4 * 6 * 3)
            .map(|i| u8::try_from(i * 7 % 256).unwrap_or(0))
            .collect();
        let frame = Frame {
            width: 6,
            height: 3,
            pixels: rgba.clone(),
            captured_micros: 0,
            serial: 0,
        };
        let mut wire = Vec::new();
        write_title(&mut wire, "kwin-viewer s1: First instruction")?;
        write_frame(&mut wire, &frame)?;
        write_title(&mut wire, "kwin-viewer s1: Updated instruction")?;
        write_frame(&mut wire, &frame)?;
        let mut input = Cursor::new(wire);
        let title = Mutex::new(String::new());
        for expected in [
            "kwin-viewer s1: First instruction",
            "kwin-viewer s1: Updated instruction",
        ] {
            let got = read_frame(&mut input, Some(&title))?
                .ok_or_else(|| anyhow::anyhow!("stream ended early"))?;
            assert_eq!(*title.lock().unwrap(), expected);
            assert_eq!((got.width, got.height), (6, 3));
            assert_eq!(got.pixels, rgba);
        }
        assert!(read_frame(&mut input, None)?.is_none());
        Ok(())
    }
}

#[cfg(test)]
mod key_audit_tests {
    use super::*;

    // Build a KeyAudit writing to a throwaway directory, bypassing the env the
    // real one reads, so the log append and held tracking can be checked.
    fn audit(dir: &std::path::Path) -> std::io::Result<Arc<KeyAudit>> {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("input.jsonl"))?;
        Ok(Arc::new(KeyAudit {
            log: Mutex::new(Some(log)),
            held: Mutex::new(std::collections::BTreeSet::new()),
            held_path: dir.join(kwin_mcp::VIEWER_HELD_FILE),
        }))
    }

    fn records(dir: &std::path::Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(dir.join("input.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn held_file(dir: &std::path::Path) -> Option<Vec<String>> {
        std::fs::read_to_string(dir.join(kwin_mcp::VIEWER_HELD_FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
    }

    fn scratch(name: &str) -> std::io::Result<std::path::PathBuf> {
        let dir =
            std::env::temp_dir().join(format!("kwin-mcp-keyaudit-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn a_forwarded_key_is_logged_with_its_source() -> std::io::Result<()> {
        let dir = scratch("logged")?;
        let audit = audit(&dir)?;
        let shift = evdev_code(evdev::KeyCode::KEY_LEFTSHIFT);
        audit.record_key(shift, true, None);
        let record = records(&dir).pop().ok_or(std::io::ErrorKind::NotFound)?;
        assert_eq!(record["source"], "viewer");
        assert_eq!(record["event"], "key");
        assert_eq!(record["pressed"], true);
        assert_eq!(record["keycode"], shift);
        assert_eq!(held_file(&dir), Some(vec!["shift".to_owned()]));
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn releasing_the_last_modifier_clears_the_held_file() -> std::io::Result<()> {
        let dir = scratch("cleared")?;
        let audit = audit(&dir)?;
        let ctrl = evdev_code(evdev::KeyCode::KEY_LEFTCTRL);
        audit.record_key(ctrl, true, None);
        audit.record_key(30, true, None); // a letter: held, but not a modifier
        assert!(
            records(&dir)
                .last()
                .is_some_and(|r| r.get("keycode").is_none())
        );
        assert_eq!(held_file(&dir), Some(vec!["ctrl".to_owned()]));
        assert!(audit.held_keys().contains(&ctrl));
        audit.record_key(ctrl, false, Some("viewer exit"));
        let record = records(&dir).pop().ok_or(std::io::ErrorKind::NotFound)?;
        assert_eq!(record["pressed"], false);
        assert_eq!(record["released_by"], "viewer exit");
        assert_eq!(held_file(&dir), None);
        assert!(!audit.held_keys().contains(&ctrl));
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn the_held_file_collapses_left_and_right_modifiers() {
        let mut held = std::collections::BTreeSet::new();
        held.insert(evdev_code(evdev::KeyCode::KEY_RIGHTSHIFT));
        held.insert(evdev_code(evdev::KeyCode::KEY_LEFTCTRL));
        held.insert(30); // a letter is not a modifier
        assert_eq!(held_modifier_names(&held), vec!["ctrl", "shift"]);
    }
}
