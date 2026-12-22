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
}

impl Reason {
    const fn text(self) -> &'static str {
        match self {
            Self::ClosedByUser => "closed by the user",
            Self::ClosedByAgent => "closed by the agent",
            Self::Crashed => "crashed",
            Self::ConnectionLost => "connection lost",
            Self::SessionEnded => "ended with its session",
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

impl State {
    pub fn line(&self) -> String {
        match self {
            Self::Open(open) => format!("viewer: open since {}", clock(open.since)),
            Self::Ended { end, .. } => end.line(),
        }
    }

    pub fn report(&self) -> serde_json::Value {
        match self {
            Self::Open(open) => {
                serde_json::json!({"state": "open", "since": clock(open.since)})
            }
            Self::Ended { end, .. } => end.report(),
        }
    }
}

/// The viewers of this server's sessions, by session.
pub struct Viewers {
    states: Mutex<BTreeMap<String, State>>,
    events: broadcast::Sender<(String, End)>,
}

impl Default for Viewers {
    fn default() -> Self {
        Self {
            states: Mutex::default(),
            events: broadcast::Sender::new(EVENTS),
        }
    }
}

impl Viewers {
    fn states(&self) -> MutexGuard<'_, BTreeMap<String, State>> {
        self.states.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn state(&self, session: &str) -> Option<State> {
        self.states().get(session).cloned()
    }

    /// All of them, for the image this server re-executes into.
    pub fn saved(&self) -> BTreeMap<String, State> {
        self.states().clone()
    }

    /// Takes over what [`Self::saved`] kept.
    pub fn restore(&self, saved: BTreeMap<String, State>) {
        *self.states() = saved;
    }

    /// The open viewers after [`Self::restore`], which nobody watches yet.
    pub fn unwatched(&self) -> Vec<(String, Open)> {
        let mut unwatched = Vec::new();
        for (session, state) in self.states().iter() {
            if let State::Open(open) = state {
                unwatched.push((session.clone(), open.clone()));
            }
        }
        unwatched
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
        let mut states = self.states();
        if let Some(State::Open(open)) = states.get(session)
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
        states.insert(session.to_owned(), State::Open(open.clone()));
        Some(open)
    }

    /// Records the end of process `pid` at once, before its screen is known.
    pub fn ended(&self, session: &str, pid: u32, end: &End) {
        if let Some(state) = self.states().get_mut(session)
            && matches!(state, State::Open(open) if open.pid == pid)
        {
            *state = State::Ended {
                end: end.clone(),
                told: false,
            };
        }
    }

    /// Hands the finished `end` to everyone who waits. An end the agent asked
    /// for is no news in the results that follow.
    pub fn tell(&self, session: &str, pid: u32, end: End) {
        self.ended(session, pid, &end);
        let mut states = self.states();
        if let Some(State::Ended { .. }) = states.get(session) {
            if end.reason == Reason::ClosedByAgent {
                states.remove(session);
            } else {
                let end = end.clone();
                states.insert(session.to_owned(), State::Ended { end, told: true });
            }
        }
        drop(states);
        let _ = self.events.send((session.to_owned(), end));
    }

    pub fn forget(&self, session: &str) {
        self.states().remove(session);
    }

    pub fn events(&self) -> broadcast::Receiver<(String, End)> {
        self.events.subscribe()
    }

    /// Waits for the end of the viewer `session` has; none when it has none.
    pub async fn end(&self, session: &str) -> Option<End> {
        let mut events = self.events();
        loop {
            match self.state(session)? {
                State::Ended { end, told: true } => return Some(end),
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

/// The end of viewer `pid` that this server did not plan, as the viewer's own
/// last status in `files` and its exit tell it.
pub fn unplanned(files: &Path, pid: u32, exit: Exit) -> End {
    let status = std::fs::read_to_string(files.join(crate::VIEWER_STATUS_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .filter(|status| status["pid"] == pid)
        .unwrap_or_default();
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

        // What the agent did itself is no news.
        viewers.tell("s1-1", 8, End::now(Reason::ClosedByAgent, None));
        assert!(viewers.state("s1-1").is_none());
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
