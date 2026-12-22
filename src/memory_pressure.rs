//! Keeps idle desktops through a shortage of RAM on the host (#1066).
//!
//! A desktop that is far below its own limits still ends when the host runs out:
//! the kernel swaps its pages out while other tasks wait for them, and a watchdog
//! or the OOM killer then ends whole sessions. By the time tasks wait it is late,
//! so this acts on the RAM still available, once a second:
//!
//! - At any level, a desktop idle for [`LONG_IDLE`] times as long as one has to be is
//!   paged out once, so that a sudden job finds the RAM free.
//! - `Low`: every idle desktop is paged out once, the longest idle first and one at a
//!   time, until enough is available.
//! - `Tight`: idle desktops are frozen too, so their timers cannot bring the pages
//!   back. The next tool call for one, or a host with RAM to spare, resumes it.
//! - `Exhausted` for [`EXHAUSTED_BEFORE_STOP`], with no swap left to page out to:
//!   one idle desktop is stopped (see [`to_stop`]), at most one on the host in
//!   [`BETWEEN_STOPS`].
//!
//! A desktop is frozen while it is paged out and runs on afterwards. The kernel does not
//! count `memory.reclaim` as memory pressure, but it does count a running desktop that
//! asks for its pages back and waits behind the writes: enough of that makes the very
//! stall this is meant to prevent.
//!
//! A desktop with an open viewer, a tool call under way or work of its own on the
//! CPU is left alone at every level. Several servers on one host take turns
//! through a lock file, so each sees what the one before it has freed.

use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Seconds without a tool call before a desktop counts as idle, unless
/// --idle-reclaim says otherwise.
pub(crate) const DEFAULT_IDLE_SECONDS: u64 = 60;

/// Shares of the host's RAM, in percent, still available at each level.
const LOW_PERCENT: u64 = 25;
const TIGHT_PERCENT: u64 = 10;
const EXHAUSTED_PERCENT: u64 = 5;
/// Paging out stops, and frozen desktops resume, at this share. It is above
/// `LOW_PERCENT` so that a host at the edge does not go back and forth.
const RELIEVED_PERCENT: u64 = 35;
/// Below this share of free swap nothing more is paged out: the last of it is
/// what an allocation that cannot wait falls back on.
const SWAP_RESERVE_PERCENT: u64 = 10;
const SWAP_EXHAUSTED_PERCENT: u64 = 5;
/// Tasks waiting on memory for this share of the last 10 s make a low host tight.
const STALLED_PERCENT: f64 = 10.0;

/// How long the host must stay exhausted before a desktop is stopped for it.
pub(crate) const EXHAUSTED_BEFORE_STOP: Duration = Duration::from_secs(10);
const BETWEEN_STOPS: Duration = Duration::from_secs(30);
/// A tool call interrupts a reclaim between two of these.
const RECLAIM_STEP: u64 = 64 << 20;
/// How many refused steps in a row end a reclaim, and the pause after each. The size of
/// the desktop does not tell: pages count until swap has them, so it stays the same
/// for the first few hundred MiB, and steps are refused while those are written.
const RECLAIM_REFUSALS: u32 = 8;
const RECLAIM_PAUSE: Duration = Duration::from_millis(250);
/// A desktop whose processes used this share of one core since the last look is
/// working, whether or not a client is calling.
const BUSY_CPU_PERCENT: u128 = 10;
const CPU_WINDOW: Duration = Duration::from_secs(5);

/// A desktop idle for this many times as long as one has to be is paged out once even
/// on a host with RAM to spare: a job can take all of it faster than swap takes an idle
/// desktop, and then it is too late to begin.
pub(crate) const LONG_IDLE: u32 = 10;

/// An amount of a /proc file with `Name:   N kB` lines, in bytes.
fn amount(text: &str, name: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

fn below(part: u64, percent: u64, whole: u64) -> bool {
    u128::from(part) * 100 < u128::from(whole) * u128::from(percent)
}

/// How short of RAM the host is, least to most.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    Ample,
    Low,
    Tight,
    Exhausted,
}

/// The host's memory at one moment, in bytes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HostMemory {
    total: u64,
    available: u64,
    swap_total: u64,
    swap_free: u64,
    /// Percent of the last 10 s in which some task waited on memory.
    stalled: f64,
}

impl HostMemory {
    pub(crate) fn read() -> Option<Self> {
        let info = std::fs::read_to_string("/proc/meminfo").ok()?;
        // A kernel without PSI still has the amounts.
        let pressure = std::fs::read_to_string("/proc/pressure/memory").unwrap_or_default();
        Self::parse(&info, &pressure)
    }

    fn parse(info: &str, pressure: &str) -> Option<Self> {
        Some(Self {
            total: amount(info, "MemTotal")?,
            available: amount(info, "MemAvailable")?,
            swap_total: amount(info, "SwapTotal")?,
            swap_free: amount(info, "SwapFree")?,
            stalled: super::parse_pressure_avg10(pressure, "some").unwrap_or(0.0),
        })
    }

    pub(crate) fn level(self) -> Level {
        if below(self.available, EXHAUSTED_PERCENT, self.total)
            && (self.swap_total == 0
                || below(self.swap_free, SWAP_EXHAUSTED_PERCENT, self.swap_total))
        {
            Level::Exhausted
        } else if !below(self.available, LOW_PERCENT, self.total) {
            // Tasks also wait when one session is at its own limit, which
            // another session's RAM does not help.
            Level::Ample
        } else if below(self.available, TIGHT_PERCENT, self.total)
            || self.stalled >= STALLED_PERCENT
        {
            Level::Tight
        } else {
            Level::Low
        }
    }

    pub(crate) fn relieved(self) -> bool {
        !below(self.available, RELIEVED_PERCENT, self.total)
    }

    /// Bytes of RAM missing until the host is no longer exhausted.
    pub(crate) fn missing(self) -> u64 {
        (self.total / 100 * EXHAUSTED_PERCENT).saturating_sub(self.available)
    }

    fn can_page_out(self) -> bool {
        self.swap_total > 0 && !below(self.swap_free, SWAP_RESERVE_PERCENT, self.swap_total)
    }

    pub(crate) fn describe(self) -> String {
        format!(
            "host has {} of {} MiB RAM available, {} of {} MiB swap free, tasks waited on memory {}% of the last 10 s",
            self.available >> 20,
            self.total >> 20,
            self.swap_free >> 20,
            self.swap_total >> 20,
            self.stalled
        )
    }
}

pub(crate) fn frozen(directory: &Path) -> bool {
    super::read_cgroup_number(directory, "cgroup.freeze") == Some(1)
}

/// Let a frozen cgroup run again. Its state is the kernel's, so this holds for a
/// desktop that an earlier image of this server, or another server, froze.
pub(crate) fn thaw(directory: &Path) -> bool {
    if !frozen(directory) {
        return false;
    }
    match std::fs::write(directory.join("cgroup.freeze"), "0") {
        Ok(()) => true,
        Err(error) => {
            eprintln!("memory: could not resume {}: {error}", directory.display());
            false
        }
    }
}

/// Resume a session scope known only by its name, before it is stopped: a frozen
/// process does not act on SIGTERM.
pub(crate) fn thaw_unit(unit: &str) {
    let uid = nix::unistd::geteuid();
    thaw(&PathBuf::from(format!(
        "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/{unit}"
    )));
}

/// Which idle desktop an exhausted host stops. `held` is the RAM and swap of each, the
/// longest idle first. The first that has the `missing` bytes is enough, and the one
/// least likely to be missed; when none has them, the largest gives the most.
pub(crate) fn to_stop(held: &[u64], missing: u64) -> Option<usize> {
    held.iter().position(|bytes| *bytes >= missing).or_else(|| {
        let largest = held.iter().enumerate().max_by_key(|(_, bytes)| **bytes)?;
        Some(largest.0)
    })
}

#[derive(Default)]
struct SaverState {
    /// When the desktop's CPU time was last read, and what it was.
    cpu: Option<(Instant, u64)>,
    /// Whether the desktop was working over the last window; None before one ended.
    busy: Option<bool>,
    reclaimed: Option<(Instant, u64)>,
    /// Frozen for want of RAM since it was last paged out: what it had fetched back is
    /// worth taking now.
    page_out_again: bool,
}

/// One desktop's part in this: the tool calls it is serving, and what was done to it.
#[derive(Default)]
pub(crate) struct Saver {
    calls: AtomicUsize,
    /// Tool calls that ever began, to notice one that came and went.
    calls_begun: AtomicUsize,
    /// Held while the desktop is frozen or resumed, so a call that arrives while
    /// the guard freezes it finds it frozen and resumes it.
    transition: std::sync::Mutex<()>,
    state: std::sync::Mutex<SaverState>,
}

/// A tool call under way. The desktop is neither frozen nor stopped until it ends.
pub(crate) struct Call(std::sync::Arc<Saver>);

impl Drop for Call {
    fn drop(&mut self) {
        self.0.calls.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Saver {
    pub(crate) fn call(self: &std::sync::Arc<Self>) -> Call {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.calls_begun.fetch_add(1, Ordering::SeqCst);
        Call(std::sync::Arc::clone(self))
    }

    pub(crate) fn serving(&self) -> bool {
        self.calls.load(Ordering::SeqCst) > 0
    }

    fn state(&self) -> std::sync::MutexGuard<'_, SaverState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn transition(&self) -> std::sync::MutexGuard<'_, ()> {
        self.transition
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Resume the desktop for the call that holds a [`Call`].
    pub(crate) fn wake(&self, directory: &Path) -> bool {
        let _transition = self.transition();
        thaw(directory)
    }

    /// Stop the desktop's processes where they are, unless a call is under way.
    /// Whether they are stopped now.
    pub(crate) fn freeze(&self, directory: &Path) -> bool {
        let _transition = self.transition();
        if self.serving() {
            return false;
        }
        if frozen(directory) {
            return true;
        }
        match std::fs::write(directory.join("cgroup.freeze"), "1") {
            Ok(()) => {
                self.state().page_out_again = true;
                true
            }
            Err(error) => {
                eprintln!("memory: could not freeze {}: {error}", directory.display());
                false
            }
        }
    }

    /// Read how much CPU the desktop used, once per [`CPU_WINDOW`].
    pub(crate) fn watch_cpu(&self, directory: &Path) {
        let now = Instant::now();
        let mut state = self.state();
        if state
            .cpu
            .is_some_and(|(at, _)| now.duration_since(at) < CPU_WINDOW)
        {
            return;
        }
        let Some(used) = std::fs::read_to_string(directory.join("cpu.stat"))
            .ok()
            .and_then(|stat| super::parse_keyed_value(&stat, "usage_usec"))
        else {
            return;
        };
        if let Some((at, before)) = state.cpu {
            state.busy = Some(busy(
                Duration::from_micros(used.saturating_sub(before)),
                now.duration_since(at),
            ));
        }
        state.cpu = Some((now, used));
    }

    /// Whether the desktop may be paged out, frozen or stopped.
    pub(crate) fn eligible(&self, idle: Duration, threshold: Duration, viewer: bool) -> bool {
        idle >= threshold && !viewer && !self.serving() && self.state().busy == Some(false)
    }

    /// Whether paging the desktop out now is worth it: once after each use, `idle` ago.
    /// What it fetches back by itself is what it needs to run.
    pub(crate) fn page_out_due(&self, host: HostMemory, idle: Duration) -> bool {
        let state = self.state();
        host.can_page_out()
            && (state.page_out_again || state.reclaimed.is_none_or(|(at, _)| at.elapsed() > idle))
    }

    /// Page a frozen desktop out, until nothing more comes free, swap runs short or a
    /// call has begun. Blocks for as long as swap takes to write. Returns the bytes the
    /// desktop's RAM shrank by, or None when the desktop is gone.
    pub(crate) fn page_out(&self, directory: &Path) -> Option<u64> {
        let begun = self.calls_begun.load(Ordering::SeqCst);
        let before = super::read_cgroup_number(directory, "memory.current")?;
        {
            let mut state = self.state();
            state.page_out_again = false;
            state.reclaimed = Some((Instant::now(), 0));
        }
        let mut refused = 0;
        // Enough for all of it, should the kernel never refuse.
        let mut steps = 2 * (before / RECLAIM_STEP + 1);
        while steps > 0
            && refused < RECLAIM_REFUSALS
            && !self.serving()
            && self.calls_begun.load(Ordering::SeqCst) == begun
        {
            match std::fs::write(directory.join("memory.reclaim"), RECLAIM_STEP.to_string()) {
                Ok(()) => {
                    refused = 0;
                    steps -= 1;
                }
                Err(error) if error.raw_os_error() == Some(libc::EAGAIN) => {
                    refused += 1;
                    std::thread::sleep(RECLAIM_PAUSE);
                }
                Err(error) => {
                    eprintln!(
                        "memory: could not page out {}: {error}",
                        directory.display()
                    );
                    break;
                }
            }
            let freed =
                before.saturating_sub(super::read_cgroup_number(directory, "memory.current")?);
            self.state().reclaimed = Some((Instant::now(), freed));
            if !HostMemory::read().is_some_and(HostMemory::can_page_out) {
                break;
            }
        }
        self.state().reclaimed.map(|(_, freed)| freed)
    }

    /// What session_list says about it, or None while nothing was done.
    pub(crate) fn report(&self, directory: &Path) -> Option<serde_json::Value> {
        let frozen = frozen(directory);
        let reclaimed = self.state().reclaimed;
        if !frozen && reclaimed.is_none() {
            return None;
        }
        Some(serde_json::json!({
            "frozen": frozen,
            "paged_out_bytes": reclaimed.map(|(_, bytes)| bytes),
            "paged_out_seconds_ago": reclaimed.map(|(at, _)| at.elapsed().as_secs()),
        }))
    }
}

fn busy(used: Duration, window: Duration) -> bool {
    used.as_micros() * 100 >= window.as_micros() * BUSY_CPU_PERCENT
}

/// The turn of one server to act on its desktops. The lock ends with the value.
pub(crate) struct Turn(nix::fcntl::Flock<std::fs::File>);

impl Turn {
    /// None while another server has the turn.
    pub(crate) fn take() -> Option<Self> {
        let path = super::host_environment::runtime_dir()
            .ok()?
            .join("kwin-mcp-memory.lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .ok()?;
        nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock)
            .ok()
            .map(Self)
    }

    /// Whether a desktop may be stopped now. The file holds when the last one was.
    pub(crate) fn may_stop(&mut self) -> bool {
        let mut last = String::new();
        if self.0.rewind().is_err() || self.0.read_to_string(&mut last).is_err() {
            return false;
        }
        last.trim()
            .parse::<u64>()
            .is_ok_and(|at| super::unix_now().saturating_sub(at) >= BETWEEN_STOPS.as_secs())
            || last.trim().is_empty()
    }

    pub(crate) fn stopped(&mut self) {
        let written = self
            .0
            .rewind()
            .and_then(|()| self.0.set_len(0))
            .and_then(|()| write!(*self.0, "{}", super::unix_now()));
        if let Err(error) = written {
            eprintln!("memory: could not note when a desktop was stopped: {error}");
        }
    }
}

/// Which part of a desktop a process belongs to.
fn role(name: &str) -> &'static str {
    match name {
        "kwin_wayland" | "Xwayland" => "compositor",
        "chrome" | "chromium" | "msedge" | "brave" | "vivaldi-bin" | "firefox" | "opera" => {
            "browser"
        }
        _ => "other",
    }
}

/// RAM only this process has, and what it has in swap, from /proc/PID/status.
fn private_memory(status: &str) -> (u64, u64) {
    let bytes = |name| amount(status, name).unwrap_or(0);
    (bytes("RssAnon"), bytes("VmSwap"))
}

/// One process outside the session's scope, such as the viewer or this server.
pub(crate) fn process_memory(pid: u32) -> Option<serde_json::Value> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let (anonymous, swapped) = private_memory(&status);
    Some(serde_json::json!({"anonymous_bytes": anonymous, "swapped_bytes": swapped}))
}

/// What a desktop's RAM is: by kind for the whole scope, and by part for the
/// anonymous memory, which is what has to go to swap.
pub(crate) fn breakdown(directory: &Path) -> Option<serde_json::Value> {
    let stat = std::fs::read_to_string(directory.join("memory.stat")).ok()?;
    let sum = |keys: &[&str]| {
        keys.iter()
            .filter_map(|key| super::parse_keyed_value(&stat, key))
            .fold(0, u64::saturating_add)
    };
    let mut parts = std::collections::BTreeMap::<&str, (u64, u64)>::new();
    for pid in std::fs::read_to_string(directory.join("cgroup.procs"))
        .unwrap_or_default()
        .lines()
    {
        let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
            continue;
        };
        let name = status
            .lines()
            .find_map(|line| line.strip_prefix("Name:"))
            .unwrap_or_default()
            .trim();
        let (anonymous, swapped) = private_memory(&status);
        let part = parts.entry(role(name)).or_default();
        part.0 = part.0.saturating_add(anonymous);
        part.1 = part.1.saturating_add(swapped);
    }
    Some(serde_json::json!({
        "anonymous_bytes": sum(&["anon"]),
        // shmem is counted in file as well.
        "file_bytes": sum(&["file"]).saturating_sub(sum(&["shmem"])),
        "shared_bytes": sum(&["shmem"]),
        "unreclaimable_bytes": sum(&["unevictable", "slab_unreclaimable", "kernel_stack", "pagetables", "percpu", "sock"]),
        "parts": parts.into_iter().map(|(name, (anonymous, swapped))| {
            (name.to_owned(), serde_json::json!({"anonymous_bytes": anonymous, "swapped_bytes": swapped}))
        }).collect::<serde_json::Map<_, _>>(),
    }))
}

/// Give the pages of freed capture buffers back to the host.
pub(crate) fn release_freed_buffers() {
    #[cfg(target_env = "gnu")]
    // SAFETY: malloc_trim takes no pointer and locks the allocator itself.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(available: u64, swap_free: u64, stalled: &str) -> HostMemory {
        HostMemory::parse(
            &format!(
                "MemTotal: 1000000 kB\nMemFree: 1 kB\nMemAvailable: {available} kB\nSwapCached: 0 kB\nSwapTotal: 100000 kB\nSwapFree: {swap_free} kB\n"
            ),
            &format!(
                "some avg10={stalled} avg60=0.00 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=1\n"
            ),
        )
        .unwrap_or(HostMemory {
            total: 0,
            available: 0,
            swap_total: 0,
            swap_free: 0,
            stalled: 0.0,
        })
    }

    #[test]
    fn the_level_follows_the_ram_still_available() {
        assert_eq!(host(250_000, 100_000, "0.00").level(), Level::Ample);
        assert_eq!(host(249_999, 100_000, "0.00").level(), Level::Low);
        assert_eq!(host(99_999, 100_000, "0.00").level(), Level::Tight);
        assert_eq!(host(200_000, 100_000, "10.00").level(), Level::Tight);
        // A session waiting at its own limit does not make the host short of RAM.
        assert_eq!(host(600_000, 100_000, "90.00").level(), Level::Ample);
    }

    #[test]
    fn a_host_is_exhausted_only_once_swap_is_gone_too() {
        assert_eq!(host(49_999, 5_000, "0.00").level(), Level::Tight);
        assert_eq!(host(49_999, 4_999, "0.00").level(), Level::Exhausted);
    }

    #[test]
    fn the_longest_idle_desktop_that_is_enough_is_stopped() {
        assert_eq!(host(40_000, 0, "0.00").missing(), 10_000 * 1024);
        assert_eq!(to_stop(&[30, 90, 60], 20), Some(0));
        assert_eq!(to_stop(&[10, 60, 90], 50), Some(1));
        assert_eq!(to_stop(&[10, 90, 60], 100), Some(1));
        assert_eq!(to_stop(&[], 1), None);
    }

    #[test]
    fn the_last_of_the_swap_is_left_alone() {
        assert!(host(200_000, 10_000, "0.00").can_page_out());
        assert!(!host(200_000, 9_999, "0.00").can_page_out());
    }

    #[test]
    fn a_desktop_is_left_alone_while_it_is_used_or_working() {
        let saver = std::sync::Arc::new(Saver::default());
        let minute = Duration::from_secs(60);
        assert!(!saver.eligible(minute, minute, false), "CPU use unknown");
        saver.state().busy = Some(false);
        assert!(saver.eligible(minute, minute, false));
        assert!(!saver.eligible(Duration::from_secs(59), minute, false));
        assert!(!saver.eligible(minute, minute, true), "viewer open");
        let call = saver.call();
        assert!(!saver.eligible(minute, minute, false), "call under way");
        drop(call);
        assert!(saver.eligible(minute, minute, false));
        saver.state().busy = Some(true);
        assert!(!saver.eligible(minute, minute, false), "working");
    }

    #[test]
    fn a_tenth_of_a_core_counts_as_working() {
        let window = Duration::from_secs(5);
        assert!(!busy(Duration::from_millis(499), window));
        assert!(busy(Duration::from_millis(500), window));
    }
}
