//! How a viewer ended, when, and with what on the screen (#1081).
//!
//! A viewer is a child process, and its pidfd becomes readable the moment it
//! ends, so no end has to be asked for. [`watch`] turns that moment into one
//! [`End`]; [`Viewers`] keeps it for the next results of the session and hands
//! it to whoever waits.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use tokio::sync::broadcast;

/// Ends that wait to be handed on; a session has one viewer at a time.
const EVENTS: usize = 64;

/// Every way a viewer ends, each with its own word.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    ClosedByUser,
    ClosedByAgent,
    Crashed,
    ConnectionLost,
    SessionEnded,
    /// viewer_open closed it for a new one, which did not open.
    NotReopened,
}

impl Reason {
    const fn text(self) -> &'static str {
        match self {
            Self::ClosedByUser => "closed by the user",
            Self::ClosedByAgent => "closed by the agent",
            Self::Crashed => "crashed",
            Self::ConnectionLost => "connection lost",
            Self::SessionEnded => "ended with its session",
            Self::NotReopened => "closed for a new one that did not open",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct End {
    pub reason: Reason,
    /// Unix time in seconds.
    pub at: u64,
    pub detail: Option<String>,
    /// The title of the active window then, and a picture of the whole screen.
    pub window: Option<String>,
    pub screenshot: Option<PathBuf>,
}

impl End {
    pub fn now(reason: Reason, detail: Option<String>) -> Self {
        Self {
            reason,
            at: crate::unix_now(),
            detail,
            window: None,
            screenshot: None,
        }
    }

    /// `viewer: closed by the user at 5:52:10 PM, 95 s ago; ...`
    pub fn line(&self) -> String {
        let mut line = format!(
            "viewer: {} at {}, {}",
            self.reason.text(),
            clock(self.at),
            age(crate::unix_now().saturating_sub(self.at))
        );
        if let Some(detail) = &self.detail {
            line.push_str(&format!(" ({detail})"));
        }
        if let Some(window) = &self.window {
            line.push_str(&format!("; on the screen: {window:?}"));
        }
        if let Some(screenshot) = &self.screenshot {
            line.push_str(&format!("; picture: {}", screenshot.display()));
        }
        line
    }

    fn report(&self) -> serde_json::Value {
        let mut report = serde_json::json!({
            "state": "ended",
            "reason": self.reason,
            "ended_at": clock(self.at),
            "seconds_ago": crate::unix_now().saturating_sub(self.at),
        });
        let optional = [
            ("detail", self.detail.clone()),
            ("window", self.window.clone()),
            (
                "screenshot",
                self.screenshot
                    .as_ref()
                    .map(|path| path.display().to_string()),
            ),
        ];
        for (name, value) in optional {
            if let Some(value) = value {
                report[name] = value.into();
            }
        }
        report
    }
}

fn clock(at: u64) -> String {
    i64::try_from(at)
        .ok()
        .and_then(crate::local_clock_12h)
        .unwrap_or_else(|| format!("Unix time {at}"))
}

fn age(seconds: u64) -> String {
    if seconds < 120 {
        format!("{seconds} s ago")
    } else {
        format!("{} min ago", seconds / 60)
    }
}

/// What is known of a session's viewer, from viewer_open until viewer_close or
/// session_stop.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum State {
    Open(Open),
    /// `told` once the end went out with the screen it left behind.
    Ended {
        pid: u32,
        end: End,
        told: bool,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Open {
    since: u64,
    pub pid: u32,
    /// The directory of the viewer's status file and log.
    pub files: PathBuf,
    /// The kwin-mcp process that watches the viewer, when it is another one.
    pub owner: Option<u32>,
}

impl Open {
    /// Whether the viewer has shown its first picture, as its own status says.
    pub fn shown(&self) -> bool {
        !matches!(
            status(&self.files, self.pid)["state"].as_str(),
            None | Some("starting")
        )
    }

    /// Waits for that picture; false when the viewer ends without one.
    pub async fn first_picture(&self) -> bool {
        let shown = async {
            while status(&self.files, self.pid)["state"] != "ready" {
                tokio::time::sleep(crate::VIEWER_READY_POLL).await;
            }
        };
        tokio::select! {
            () = shown => true,
            _ = exited(self.pid) => false,
        }
    }
}

impl State {
    pub fn line(&self) -> String {
        match self {
            Self::Open(open) if !open.shown() => {
                format!(
                    "viewer: starting since {}, no picture yet",
                    clock(open.since)
                )
            }
            Self::Open(open) => format!("viewer: open since {}", clock(open.since)),
            Self::Ended { end, .. } => end.line(),
        }
    }

    pub fn report(&self) -> serde_json::Value {
        match self {
            Self::Open(open) => {
                let state = if open.shown() { "open" } else { "starting" };
                serde_json::json!({"state": state, "since": clock(open.since)})
            }
            Self::Ended { end, .. } => end.report(),
        }
    }
}

#[derive(Default)]
struct Records {
    states: BTreeMap<String, State>,
    /// Sessions with a viewer_open under way, and how many.
    opening: BTreeMap<String, usize>,
}

/// The viewers of this server's sessions, by session.
pub struct Viewers {
    records: Mutex<Records>,
    events: broadcast::Sender<(String, End)>,
}

impl Default for Viewers {
    fn default() -> Self {
        Self {
            records: Mutex::default(),
            events: broadcast::Sender::new(EVENTS),
        }
    }
}

/// A viewer_open under way. When it is dropped, whatever the call returned, the
/// record says what is true.
pub struct Opening {
    viewers: std::sync::Arc<Viewers>,
    session: String,
}

impl Drop for Opening {
    fn drop(&mut self) {
        self.viewers.settle(&self.session);
    }
}

impl Viewers {
    fn records(&self) -> MutexGuard<'_, Records> {
        self.records.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn state(&self, session: &str) -> Option<State> {
        self.records().states.get(session).cloned()
    }

    /// All of them, for the image this server re-executes into.
    pub fn saved(&self) -> BTreeMap<String, State> {
        self.records().states.clone()
    }

    /// Takes over what [`Self::saved`] kept. Nobody is left to finish an end
    /// that was not told yet, so it counts as told.
    pub fn restore(&self, mut saved: BTreeMap<String, State>) {
        for state in saved.values_mut() {
            if let State::Ended { told, .. } = state {
                *told = true;
            }
        }
        self.records().states = saved;
    }

    /// The open viewers after [`Self::restore`], which nobody watches yet.
    pub fn unwatched(&self) -> Vec<(String, Open)> {
        let mut unwatched = Vec::new();
        for (session, state) in &self.records().states {
            if let State::Open(open) = state {
                unwatched.push((session.clone(), open.clone()));
            }
        }
        unwatched
    }

    /// To be called before a viewer_open and held until its viewer is recorded.
    pub fn opening(self: &std::sync::Arc<Self>, session: &str) -> Opening {
        let mut records = self.records();
        *records.opening.entry(session.to_owned()).or_default() += 1;
        drop(records);
        Opening {
            viewers: self.clone(),
            session: session.to_owned(),
        }
    }

    /// The end of a viewer_open: a viewer it closed for a new one that is not
    /// there has ended like any other.
    fn settle(&self, session: &str) {
        let mut records = self.records();
        if let Some(running) = records.opening.get_mut(session) {
            *running -= 1;
            if *running > 0 {
                return;
            }
        }
        records.opening.remove(session);
        let Some(state) = records.states.get_mut(session) else {
            return;
        };
        let (pid, end) = match state {
            State::Ended {
                pid,
                end,
                told: false,
            } if end.reason == Reason::NotReopened => (*pid, end.clone()),
            State::Open(open)
                if open.owner.is_none() && planned(open.pid) == Some(Plan::Replaced) =>
            {
                (open.pid, End::now(Reason::NotReopened, None))
            }
            State::Ended { .. } | State::Open(_) => return,
        };
        *state = State::Ended {
            pid,
            end: end.clone(),
            told: true,
        };
        drop(records);
        self.send(session, end);
    }

    /// Records that `session` shows its viewer in process `pid`. Returns it
    /// for watching, unless that process is recorded already.
    pub fn open(
        &self,
        session: &str,
        pid: u32,
        files: PathBuf,
        owner: Option<u32>,
    ) -> Option<Open> {
        let mut records = self.records();
        if let Some(State::Open(open)) = records.states.get(session)
            && open.pid == pid
        {
            return None;
        }
        let open = Open {
            since: crate::unix_now(),
            pid,
            files,
            owner,
        };
        records
            .states
            .insert(session.to_owned(), State::Open(open.clone()));
        Some(open)
    }

    /// Records the end of process `pid` at once, before its screen is known.
    pub fn ended(&self, session: &str, pid: u32, end: &End) {
        if let Some(state) = self.records().states.get_mut(session)
            && matches!(state, State::Open(open) if open.pid == pid)
        {
            *state = State::Ended {
                pid,
                end: end.clone(),
                told: false,
            };
        }
    }

    /// Hands the finished `end` of process `pid` to everyone who waits, once.
    /// An end the agent asked for is no news in the results that follow.
    pub fn tell(&self, session: &str, pid: u32, end: End) {
        self.ended(session, pid, &end);
        let mut records = self.records();
        // The viewer_open that closed it may still bring the new one.
        if end.reason == Reason::NotReopened && records.opening.contains_key(session) {
            return;
        }
        match records.states.get_mut(session) {
            Some(State::Ended {
                pid: ended,
                end: kept,
                told,
            }) if *ended == pid && !*told => {
                *kept = end.clone();
                *told = true;
            }
            _ => return,
        }
        if end.reason == Reason::ClosedByAgent {
            records.states.remove(session);
        }
        drop(records);
        self.send(session, end);
    }

    /// Drops what is known of the session's viewer. Who still waits for its end
    /// gets it: the one on record, or `end`.
    pub fn forget(&self, session: &str, end: End) {
        let end = match self.records().states.remove(session) {
            None | Some(State::Ended { told: true, .. }) => return,
            Some(State::Ended { end, .. }) => end,
            Some(State::Open(_)) => end,
        };
        self.send(session, end);
    }

    fn send(&self, session: &str, end: End) {
        let _ = self.events.send((session.to_owned(), end));
    }

    pub fn events(&self) -> broadcast::Receiver<(String, End)> {
        self.events.subscribe()
    }

    /// Waits for the end of the viewer `session` has; none when it has none.
    pub async fn end(&self, session: &str) -> Option<End> {
        let mut events = self.events();
        loop {
            match self.state(session)? {
                State::Ended {
                    end, told: true, ..
                } => return Some(end),
                State::Ended { told: false, .. } | State::Open(_) => {}
            }
            loop {
                match events.recv().await {
                    Ok((ended, end)) if ended == session => return Some(end),
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => break,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        }
    }
}

/// The end this server is about to give a viewer it terminates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    End(Reason),
    /// Another window takes its place, and that viewer_open says how it went.
    Replaced,
}

/// The processes being watched, each with the plan for it. A process nobody
/// watches takes no plan, so none is left for a later process of that PID.
static WATCHED: LazyLock<Mutex<BTreeMap<u32, Option<Plan>>>> = LazyLock::new(Mutex::default);

fn watched() -> MutexGuard<'static, BTreeMap<u32, Option<Plan>>> {
    WATCHED.lock().unwrap_or_else(PoisonError::into_inner)
}

fn planned(pid: u32) -> Option<Plan> {
    watched().get(&pid).copied().flatten()
}

/// Says why process `pid` is going to end, before it is terminated.
pub fn plan(pid: u32, plan: Plan) {
    if let Some(planned) = watched().get_mut(&pid) {
        planned.get_or_insert(plan);
    }
}

/// How a process ended: the plan for it, and what its exit status says.
pub struct Exit {
    pub plan: Option<Plan>,
    status: Option<String>,
}

/// Waits until viewer `pid`, a child of this process, has ended.
pub async fn watch(pid: u32) -> Exit {
    watched().insert(pid, None);
    let status = exited(pid).await;
    let plan = watched().remove(&pid).flatten();
    Exit { plan, status }
}

/// Waits until child `pid` has ended and reads its exit status, which stays
/// for whoever reaps it. None for a clean exit, and for one already reaped.
pub async fn exited(pid: u32) -> Option<String> {
    use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
    let process = match pidfd(i32::try_from(pid).ok()?) {
        Err(error) if error.raw_os_error() == Some(nix::libc::ESRCH) => return None,
        opened => opened.and_then(|descriptor| {
            tokio::io::unix::AsyncFd::with_interest(descriptor, tokio::io::Interest::READABLE)
        }),
    };
    let process = match process {
        Ok(process) => process,
        Err(error) => {
            // Without a descriptor nothing is known, least of all that it ended.
            eprintln!("process {pid} cannot be watched: {error}");
            std::future::pending().await
        }
    };
    let _ = process.readable().await;
    let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG;
    let status = waitid(Id::PIDFd(process.get_ref().as_fd()), flags).ok()?;
    if let WaitStatus::Signaled(_, signal, _) = status {
        return Some(format!("signal {signal}"));
    }
    if let WaitStatus::Exited(_, code) = status
        && code != 0
    {
        return Some(format!("exit status {code}"));
    }
    None
}

/// A descriptor of process `pid` that becomes readable when the process ends.
pub fn pidfd(pid: i32) -> std::io::Result<OwnedFd> {
    // SAFETY: pidfd_open takes a PID and flags, with no pointer arguments.
    let descriptor = unsafe { nix::libc::syscall(nix::libc::SYS_pidfd_open, pid, 0) };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let descriptor = i32::try_from(descriptor).map_err(std::io::Error::other)?;
    // SAFETY: pidfd_open returned a new descriptor, owned by this process.
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

/// What viewer `pid` last wrote about itself in `files`; null before that.
fn status(files: &Path, pid: u32) -> serde_json::Value {
    std::fs::read_to_string(files.join(crate::VIEWER_STATUS_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .filter(|status| status["pid"] == pid)
        .unwrap_or_default()
}

/// The end of viewer `pid` that this server did not plan, as the viewer's own
/// last status in `files` and its exit tell it.
pub fn unplanned(files: &Path, pid: u32, exit: Exit) -> End {
    let status = status(files, pid);
    // A clean end has no detail beyond its cause.
    let failure = status["detail"]
        .as_str()
        .filter(|_| status["state"] == "failed")
        .map(str::to_owned);
    let (reason, detail) = match status["cause"].as_str() {
        Some("window_closed") => (Reason::ClosedByUser, None),
        Some("connection_lost") => (Reason::ConnectionLost, failure),
        Some("signal") => (
            Reason::Crashed,
            Some("stopped by a signal from another program".to_owned()),
        ),
        _ => (Reason::Crashed, failure.or(exit.status)),
    };
    End::now(reason, detail)
}

/// The last line of the viewer's log in `files`.
pub fn log(files: &Path, end: &End) {
    use std::io::Write;
    let file = std::fs::OpenOptions::new()
        .append(true)
        .open(files.join("viewer.log"));
    if let Ok(mut file) = file {
        let detail = end
            .detail
            .as_ref()
            .map(|detail| format!(" ({detail})"))
            .unwrap_or_default();
        let _ = writeln!(
            file,
            "kwin-mcp: viewer {} at {}{detail}",
            end.reason.text(),
            clock(end.at)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn end_of(status: serde_json::Value, exit: Option<&str>) -> Result<End, String> {
        let files = tempfile::tempdir().map_err(|error| error.to_string())?;
        std::fs::write(
            files.path().join(crate::VIEWER_STATUS_FILE),
            status.to_string(),
        )
        .map_err(|error| error.to_string())?;
        let exit = Exit {
            plan: None,
            status: exit.map(str::to_owned),
        };
        Ok(unplanned(files.path(), 7, exit))
    }

    #[test]
    fn a_viewers_last_status_and_its_exit_say_how_it_ended() -> Result<(), String> {
        let status = |state: &str, cause: Option<&str>| serde_json::json!({"state": state, "detail": "why", "cause": cause, "pid": 7});
        let cases = [
            (
                status("closed", Some("window_closed")),
                None,
                Reason::ClosedByUser,
                None,
            ),
            (
                status("closed", Some("connection_lost")),
                None,
                Reason::ConnectionLost,
                None,
            ),
            (
                status("failed", Some("connection_lost")),
                Some("exit status 1"),
                Reason::ConnectionLost,
                Some("why"),
            ),
            (
                status("ready", None),
                Some("signal SIGKILL"),
                Reason::Crashed,
                Some("signal SIGKILL"),
            ),
            (
                status("failed", None),
                Some("exit status 1"),
                Reason::Crashed,
                Some("why"),
            ),
            // The status of a viewer before this one says nothing about it.
            (
                serde_json::json!({"state": "closed", "cause": "window_closed", "pid": 6}),
                Some("signal SIGSEGV"),
                Reason::Crashed,
                Some("signal SIGSEGV"),
            ),
        ];
        for (status, exit, reason, detail) in cases {
            let end = end_of(status.clone(), exit)?;
            assert_eq!(end.reason, reason, "{status}");
            assert_eq!(end.detail.as_deref(), detail, "{status}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_end_reaches_who_waits_and_stays_for_the_results() -> Result<(), String> {
        let viewers = std::sync::Arc::new(Viewers::default());
        assert_eq!(viewers.end("s1-1").await, None);
        viewers
            .open("s1-1", 7, PathBuf::new(), None)
            .ok_or("not recorded")?;
        assert!(viewers.open("s1-1", 7, PathBuf::new(), None).is_none());
        let waiting = tokio::spawn({
            let viewers = viewers.clone();
            async move { viewers.end("s1-1").await }
        });
        tokio::task::yield_now().await;
        let end = End::now(Reason::ClosedByUser, None);
        viewers.tell("s1-1", 7, end.clone());
        let heard = waiting.await.map_err(|error| error.to_string())?;
        assert_eq!(heard, Some(end.clone()));
        // Whoever asks later still gets it.
        assert_eq!(viewers.end("s1-1").await, Some(end.clone()));

        // A viewer opened meanwhile is not the one that ended.
        viewers.open("s1-1", 8, PathBuf::new(), None);
        viewers.tell("s1-1", 7, end);
        assert!(matches!(viewers.state("s1-1"), Some(State::Open(_))));

        // One viewer ends once, whoever tells it again.
        let mut events = viewers.events();
        viewers.tell("s1-1", 7, End::now(Reason::Crashed, None));
        assert!(events.try_recv().is_err());

        // What the agent did itself is no news.
        viewers.tell("s1-1", 8, End::now(Reason::ClosedByAgent, None));
        assert!(viewers.state("s1-1").is_none());
        Ok(())
    }

    async fn heard(waiting: tokio::task::JoinHandle<Option<End>>) -> Result<Reason, String> {
        tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .map_err(|_| "nobody told the end".to_owned())?
            .map_err(|error| error.to_string())?
            .map(|end| end.reason)
            .ok_or_else(|| "no viewer".to_owned())
    }

    // The review of #1101.
    #[tokio::test]
    async fn a_replaced_viewer_without_a_successor_has_ended() -> Result<(), String> {
        let viewers = std::sync::Arc::new(Viewers::default());
        let wait = || {
            let viewers = viewers.clone();
            tokio::spawn(async move { viewers.end("s1-1").await })
        };
        let replaced = || End::now(Reason::NotReopened, None);
        // Its process ends while viewer_open runs, and no new one opens.
        viewers.open("s1-1", 7, PathBuf::new(), None);
        let waiting = wait();
        tokio::task::yield_now().await;
        let opening = viewers.opening("s1-1");
        viewers.tell("s1-1", 7, replaced());
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        drop(opening);
        assert_eq!(heard(waiting).await?, Reason::NotReopened);
        let line = viewers.state("s1-1").map(|state| state.line());
        assert!(line.is_some_and(|line| line.contains("did not open")));

        // Its watcher is later than viewer_open.
        viewers.open("s1-1", 8, PathBuf::new(), None);
        let waiting = wait();
        tokio::task::yield_now().await;
        drop(viewers.opening("s1-1"));
        viewers.tell("s1-1", 8, replaced());
        assert_eq!(heard(waiting).await?, Reason::NotReopened);

        // Its process is still ending when viewer_open returns. PID 0 is no
        // child of anybody.
        viewers.open("s1-1", 0, PathBuf::new(), None);
        let waiting = wait();
        tokio::task::yield_now().await;
        watched().insert(0, Some(Plan::Replaced));
        drop(viewers.opening("s1-1"));
        watched().remove(&0);
        assert_eq!(heard(waiting).await?, Reason::NotReopened);

        // The new one is there: who waited hears of that one's end.
        viewers.open("s1-1", 9, PathBuf::new(), None);
        let waiting = wait();
        tokio::task::yield_now().await;
        let opening = viewers.opening("s1-1");
        viewers.tell("s1-1", 9, replaced());
        viewers.open("s1-1", 10, PathBuf::new(), None);
        drop(opening);
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        viewers.tell("s1-1", 10, End::now(Reason::ClosedByUser, None));
        assert_eq!(heard(waiting).await?, Reason::ClosedByUser);

        // Forgetting one that is open tells its end too.
        viewers.open("s1-1", 11, PathBuf::new(), None);
        let waiting = wait();
        tokio::task::yield_now().await;
        viewers.forget("s1-1", End::now(Reason::ClosedByAgent, None));
        assert_eq!(heard(waiting).await?, Reason::ClosedByAgent);
        assert!(viewers.state("s1-1").is_none());

        // An end that a re-execution cut short is told by the new image.
        viewers.open("s1-1", 12, PathBuf::new(), None);
        viewers.ended("s1-1", 12, &End::now(Reason::Crashed, None));
        viewers.restore(viewers.saved());
        assert_eq!(heard(wait()).await?, Reason::Crashed);
        Ok(())
    }

    #[tokio::test]
    async fn a_child_is_watched_until_it_ends_and_its_plan_is_kept() -> Result<(), String> {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .map_err(|error| error.to_string())?;
        let pid = child.id();
        let watching = tokio::spawn(watch(pid));
        while !watched().contains_key(&pid) {
            tokio::task::yield_now().await;
        }
        plan(pid, Plan::End(Reason::ClosedByAgent));
        plan(pid, Plan::Replaced);
        child.kill().map_err(|error| error.to_string())?;
        let exit = watching.await.map_err(|error| error.to_string())?;
        assert_eq!(exit.plan, Some(Plan::End(Reason::ClosedByAgent)));
        assert_eq!(exit.status.as_deref(), Some("signal SIGKILL"));
        child.wait().map_err(|error| error.to_string())?;
        assert!(watched().get(&pid).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_viewer_is_starting_until_its_own_status_says_ready() -> Result<(), String> {
        let files = tempfile::tempdir().map_err(|error| error.to_string())?;
        // No process has this PID, so nothing but the status decides.
        let pid = u32::MAX >> 1;
        let write = |state: &str, pid: u32| {
            std::fs::write(
                files.path().join(crate::VIEWER_STATUS_FILE),
                serde_json::json!({"state": state, "pid": pid}).to_string(),
            )
            .map_err(|error| error.to_string())
        };
        let open = Open {
            since: crate::unix_now(),
            pid,
            files: files.path().to_owned(),
            owner: None,
        };
        let state = State::Open(open.clone());
        assert!(state.line().starts_with("viewer: starting since "));
        // The status of the viewer before it does not count.
        write("ready", 6)?;
        assert_eq!(state.report()["state"], "starting");
        write("starting", pid)?;
        assert_eq!(state.report()["state"], "starting");
        assert!(!open.first_picture().await);
        write("ready", pid)?;
        assert!(state.line().starts_with("viewer: open since "));
        assert_eq!(state.report()["state"], "open");
        Ok(())
    }

    #[test]
    fn a_line_names_the_time_on_a_twelve_hour_clock() {
        let mut end = End::now(Reason::ConnectionLost, Some("why".to_owned()));
        end.window = Some("Sign in".to_owned());
        let line = end.line();
        assert!(line.starts_with("viewer: connection lost at "), "{line}");
        assert!(line.contains(" AM, ") || line.contains(" PM, "), "{line}");
        assert!(
            line.ends_with("(why); on the screen: \"Sign in\""),
            "{line}"
        );
        assert_eq!(age(119), "119 s ago");
        assert_eq!(age(120), "2 min ago");
    }
}
