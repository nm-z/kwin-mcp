//! Finds the session's KWin on the private session bus, and says what KWin was
//! doing when it cannot (#1067).
//!
//! KWin creates its Wayland socket before it opens the GPU, so that socket
//! proves only that the process started. The input interface follows when KWin
//! loads its plugins, after its renderer and workspace exist. A KWin that ends
//! or blocks in between leaves a ready socket and no interface.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use zbus::fdo::DBusProxy;

use super::graphics_cards;

const COMPOSITOR: &str = "kwin_wayland";
const EIS_PATH: &str = "/org/kde/KWin/EIS/RemoteDesktop";
const EIS_METHOD: &str = "connectToEIS";
/// The KWin plugin that registers `EIS_PATH`, and where KWin lists its plugins.
const EIS_PLUGIN: &str = "eis";
const PLUGINS_PATH: &str = "/Plugins";
const PLUGINS_INTERFACE: &str = "org.kde.KWin.Plugins";
/// Where KWin says whether it draws.
const COMPOSITOR_PATH: &str = "/Compositor";
const COMPOSITING: &str = "org.kde.kwin.Compositing";

/// The time each of the two questions asked after a failed search may take.
const FOLLOW_UP: Duration = Duration::from_secs(1);
/// What a search leaves of the start's budget, so its explanation is returned
/// instead of the hard limit's error.
pub(super) const EXPLANATION_MARGIN: Duration = Duration::from_secs(3);
/// A question open for this long counts as unanswered, whatever came before it.
const SILENCE: Duration = Duration::from_secs(1);
/// How long the end of the sandbox may take to show after its bus went away.
const EXIT_GRACE: Duration = Duration::from_secs(1);

/// How often the search looks at what KWin's threads wait for, and how long one
/// of them may stay in the graphics driver before KWin counts as hung there. A
/// driver that resets its card does so sooner, and KWin then goes on.
const LOOK: Duration = Duration::from_secs(1);
const HANG: Duration = Duration::from_secs(15);
/// At the end of the search a shorter wait is enough to blame the card.
const HANG_AT_THE_END: Duration = Duration::from_secs(5);

/// How long KWin may take to say whether it draws.
const DRAWS_LIMIT: Duration = Duration::from_secs(5);

/// The error data `reason` of a start whose KWin cannot use a graphics card,
/// while another render device is left for it.
pub(super) const CARD_UNUSABLE: &str = "graphics_card_unusable";

/// Kernel functions of the graphics stack, by the start of their names.
const GRAPHICS_WAITS: [&str; 9] = [
    "amdgpu",
    "dma_fence",
    "dma_resv",
    "drm_",
    "i915",
    "nouveau",
    "nv_drm",
    "radeon",
    "xe_",
];

/// What a connection answered to the question for the input interface.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Answer {
    WithoutInterface,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Finding {
    Silent(Duration),
    Answered(Answer),
}

impl Finding {
    /// The outcome without its duration, which counts connections alike.
    fn label(&self) -> String {
        match self {
            Self::Silent(_) => "did not answer".to_owned(),
            Self::Answered(Answer::WithoutInterface) => format!("answered without {EIS_METHOD}"),
            Self::Answered(Answer::Error(name)) => format!("answered {name}"),
        }
    }
}

/// The questions put to one connection.
#[derive(Clone, Debug, Default)]
struct Probe {
    open_since: Option<Instant>,
    answer: Option<Answer>,
}

impl Probe {
    fn finding(&self, now: Instant) -> Finding {
        let open = self
            .open_since
            .map(|since| now.saturating_duration_since(since));
        match (open, &self.answer) {
            (Some(open), Some(answer)) if open < SILENCE => Finding::Answered(answer.clone()),
            (None, Some(answer)) => Finding::Answered(answer.clone()),
            (open, _) => Finding::Silent(open.unwrap_or_default()),
        }
    }
}

/// A connection that was asked: its unique name, its process when the bus
/// named one, and what came of the questions.
type Asked = (String, Option<u32>, Finding);

type Probes = Arc<Mutex<BTreeMap<String, Probe>>>;

fn update(probes: &Probes, name: &str, change: impl FnOnce(&mut Probe)) {
    let mut probes = probes.lock().unwrap_or_else(PoisonError::into_inner);
    change(probes.entry(name.to_owned()).or_default());
}

fn error_name(error: &zbus::Error) -> String {
    if let zbus::Error::MethodError(name, _, _) = error {
        name.as_str().to_owned()
    } else {
        error.to_string()
    }
}

/// Asks one connection for the input interface until it has it. A question
/// stays open until it is answered, however long that takes: a KWin that is
/// slow to answer is still KWin. None once the connection is gone.
async fn probe(
    connection: zbus::Connection,
    name: String,
    poll: Duration,
    probes: Probes,
) -> Option<String> {
    loop {
        update(&probes, &name, |probe| {
            probe.open_since = Some(Instant::now());
        });
        let reply = connection
            .call_method(
                Some(name.as_str()),
                EIS_PATH,
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .await
            .and_then(|message| message.body().deserialize::<String>());
        let answer = match reply {
            Ok(xml) if xml.contains(EIS_METHOD) => return Some(name),
            Ok(_) => Answer::WithoutInterface,
            Err(error) => Answer::Error(error_name(&error)),
        };
        // The bus never gives a unique name to a second connection.
        if matches!(&answer, Answer::Error(error)
            if error == "org.freedesktop.DBus.Error.ServiceUnknown"
                || error == "org.freedesktop.DBus.Error.NameHasNoOwner")
        {
            probes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&name);
            return None;
        }
        update(&probes, &name, |probe| {
            probe.open_since = None;
            probe.answer = Some(answer);
        });
        tokio::time::sleep(poll).await;
    }
}

/// A process of the sandbox, with the PID it has there.
#[derive(Clone, Debug)]
struct Process {
    pid: u32,
    state: char,
    wait_channel: Option<String>,
    /// The wait of any of its threads in the graphics driver.
    driver_wait: Option<String>,
    /// The device nodes under /dev/dri that it holds open.
    cards: BTreeSet<PathBuf>,
}

impl Process {
    fn describe(&self) -> String {
        let state = super::process_state_label(self.state);
        let state = self
            .wait_channel
            .as_ref()
            .map_or_else(|| state.to_owned(), |symbol| format!("{state} in {symbol}"));
        match &self.driver_wait {
            Some(wait) if self.wait_channel.as_ref() == Some(wait) => {
                format!("{state}, a wait in the graphics driver")
            }
            Some(wait) => {
                format!("{state}, one of its threads in {wait}, a wait in the graphics driver")
            }
            None => state,
        }
    }
}

fn in_graphics_driver(symbol: &str) -> bool {
    GRAPHICS_WAITS
        .iter()
        .any(|prefix| symbol.starts_with(prefix))
}

/// The compositor's live processes below a sandbox root, oldest first: a wrapper
/// script of the same name comes before the KWin it started. A child that KWin
/// forked and has not reaped keeps the name after it ended, so it is left out.
fn compositor_processes(root: &Path) -> std::io::Result<Vec<Process>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(root.join("proc"))?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Some((name, state, _)) = std::fs::read_to_string(entry.path().join("stat"))
            .ok()
            .and_then(|text| super::parse_proc_stat(&text))
        else {
            continue;
        };
        if name != COMPOSITOR || matches!(state, 'Z' | 'X') {
            continue;
        }
        let list = |name: &str| {
            std::fs::read_dir(entry.path().join(name))
                .into_iter()
                .flatten()
                .flatten()
                .map(|item| item.path())
        };
        let wait_channel = super::kernel_wait(&entry.path());
        let driver_wait = wait_channel
            .clone()
            .into_iter()
            .chain(list("task").filter_map(|thread| super::kernel_wait(&thread)))
            .find(|symbol| in_graphics_driver(symbol));
        let cards = list("fd")
            .filter_map(|descriptor| std::fs::read_link(descriptor).ok())
            .filter(|target| graphics_cards::is_card_node(target))
            .collect();
        found.push(Process {
            pid,
            state,
            wait_channel,
            driver_wait,
            cards,
        });
    }
    found.sort_by_key(|process| process.pid);
    Ok(found)
}

/// What is known about KWin when the search ends without it.
struct Facts {
    waited: Duration,
    /// Live ones only. None when the sandbox's process table could not be read.
    compositors: Option<Vec<Process>>,
    connections: Vec<Asked>,
    /// The plugins KWin says it has loaded, when it answers that question.
    plugins: Option<Vec<String>>,
}

impl Facts {
    /// KWin's process and its connection. A process without a connection is
    /// the newest one, which is KWin itself where a wrapper started it.
    fn compositor(&self) -> (Option<&Process>, Option<&Asked>) {
        let processes = self.compositors.as_deref().unwrap_or_default();
        for process in processes.iter().rev() {
            let connection = self
                .connections
                .iter()
                .find(|(_, pid, _)| *pid == Some(process.pid));
            if connection.is_some() {
                return (Some(process), connection);
            }
        }
        (processes.last(), None)
    }

    fn cause(&self) -> String {
        let (process, connection) = self.compositor();
        let Some(process) = process else {
            return if self.compositors.is_some() {
                format!(
                    "KWin has ended: no process named {COMPOSITOR} is running in the sandbox, and it recorded no exit status"
                )
            } else {
                "KWin's state is unknown: the sandbox's processes could not be read".to_owned()
            };
        };
        let state = process.describe();
        let Some((name, _, finding)) = connection else {
            return format!(
                "KWin has not finished starting: {COMPOSITOR} is alive ({state}) but has not connected to the session bus"
            );
        };
        match finding {
            Finding::Silent(open) => format!(
                "KWin does not answer: {COMPOSITOR} is alive ({state}) and connected to the session bus as {name}, but has left a question open for {} s",
                open.as_secs()
            ),
            Finding::Answered(_) => {
                let (cause, plugins) = match &self.plugins {
                    None => (
                        "KWin has not finished starting",
                        "it does not list its plugins yet, which KWin does once it has loaded them"
                            .to_owned(),
                    ),
                    Some(loaded) if loaded.iter().any(|plugin| plugin == EIS_PLUGIN) => (
                        "KWin has started without its input interface",
                        format!(
                            "its {EIS_PLUGIN} plugin is loaded but registered no such interface"
                        ),
                    ),
                    Some(loaded) => (
                        "KWin has started without its input interface",
                        format!(
                            "its {EIS_PLUGIN} plugin, which provides the interface, is not loaded (loaded: {})",
                            if loaded.is_empty() {
                                "none".to_owned()
                            } else {
                                loaded.join(", ")
                            }
                        ),
                    ),
                };
                format!(
                    "{cause}: {COMPOSITOR} is alive ({state}) and {} on the session bus as {name}; {plugins}",
                    finding.label()
                )
            }
        }
    }

    fn describe(&self) -> String {
        let compositor = self.compositor().1.map(|(name, _, _)| name.as_str());
        let mut others: BTreeMap<String, usize> = BTreeMap::new();
        for (name, _, finding) in &self.connections {
            if Some(name.as_str()) != compositor {
                let count = others.entry(finding.label()).or_default();
                *count = count.saturating_add(1);
            }
        }
        let others = if others.is_empty() {
            "none".to_owned()
        } else {
            others
                .iter()
                .map(|(label, count)| format!("{count} {label}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!(
            "KWin's Wayland socket was ready, but KWin did not offer its input interface ({EIS_METHOD}) within {} s: {}; other connections on the session bus: {others}",
            self.waited.as_secs(),
            self.cause()
        )
    }
}

/// How KWin ended, from the file the entrypoint writes its exit status to. The
/// shell creates that file before it writes the status, so an empty one says
/// nothing yet.
pub(super) fn recorded_exit(exit_file: &Path) -> Option<String> {
    let status = std::fs::read_to_string(exit_file).ok()?;
    let status = status.trim();
    (!status.is_empty()).then(|| exit_words(status))
}

/// A shell's exit status in words: above the base it is a signal.
fn exit_words(status: &str) -> String {
    let signal = status
        .parse::<i32>()
        .ok()
        .and_then(|code| code.checked_sub(super::netns_holder::SIGNAL_EXIT_BASE))
        .filter(|signal| *signal > 0)
        .map(|signal| format!(", killed by {}", super::signal_label(signal)))
        .unwrap_or_default();
    format!("exited with status {status}{signal}")
}

/// Why there is no KWin to talk to.
pub(super) struct Failure {
    pub(super) message: String,
    /// Set when graphics are the cause: the nodes of the cards to do without.
    pub(super) cards: Option<Vec<PathBuf>>,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            cards: None,
        }
    }
}

/// Whether KWin draws. Since 6.8 its virtual desktop needs OpenGL, and so a
/// render device. Without one KWin stays up and answers, but has no renderer, and
/// it crashes when the first program opens a window. A KWin that does not answer
/// this question is taken at its word that it is ready.
pub(super) async fn draws(connection: &zbus::Connection, name: &str) -> bool {
    let question = property(connection, name, COMPOSITOR_PATH, COMPOSITING, "active");
    let answer = tokio::time::timeout(DRAWS_LIMIT, question).await;
    !matches!(answer, Ok(Ok(value)) if bool::try_from(&value).is_ok_and(|active| !active))
}

async fn property(
    connection: &zbus::Connection,
    name: &str,
    path: &str,
    interface: &str,
    property: &str,
) -> zbus::Result<zbus::zvariant::OwnedValue> {
    connection
        .call_method(
            Some(name),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(interface, property),
        )
        .await?
        .body()
        .deserialize()
}

/// KWin in one and the same wait of the graphics driver.
struct Hang {
    process: Process,
    since: Instant,
}

impl Hang {
    /// The wait seen now, which goes on from `before` when it is the same one.
    fn follow(before: Option<Self>, processes: Vec<Process>, now: Instant) -> Option<Self> {
        let process = processes
            .into_iter()
            .rev()
            .find(|process| process.driver_wait.is_some())?;
        let since = before
            .filter(|before| {
                before.process.pid == process.pid
                    && before.process.driver_wait == process.driver_wait
            })
            .map_or(now, |before| before.since);
        Some(Self { process, since })
    }

    fn failure(&self, now: Instant) -> Failure {
        let cards = graphics_cards::suspects(&self.process.cards);
        let open = if cards.is_empty() {
            "no graphics device that could be read".to_owned()
        } else {
            cards
                .iter()
                .map(|node| graphics_cards::describe(node))
                .collect::<Vec<_>>()
                .join(", ")
        };
        Failure {
            message: format!(
                "KWin hangs in the graphics driver: {COMPOSITOR} is alive ({}) and has been in that wait for {} s, with {open} open",
                self.process.describe(),
                now.saturating_duration_since(self.since).as_secs()
            ),
            cards: Some(cards),
        }
    }
}

pub(super) struct Search<'a> {
    pub(super) connection: &'a zbus::Connection,
    /// The unique names of this server's own connections, which are not asked.
    pub(super) own_names: [String; 2],
    pub(super) sandbox_pid: u32,
    /// The file the entrypoint writes KWin's exit status to.
    pub(super) exit_file: &'a Path,
    pub(super) limit: Duration,
    pub(super) poll: Duration,
}

impl Search<'_> {
    /// KWin's unique bus name, or why there is none.
    pub(super) async fn run(&self, sandbox: &mut std::process::Child) -> Result<String, Failure> {
        let started = Instant::now();
        let deadline = tokio::time::Instant::now() + self.limit;
        let bus = DBusProxy::new(self.connection)
            .await
            .map_err(|error| format!("DBus proxy: {error}"))?;
        let probes = Probes::default();
        let mut asked = BTreeSet::from(self.own_names.clone());
        // Dropping the set ends every question that is still open.
        let mut tasks = tokio::task::JoinSet::new();
        let mut hang: Option<Hang> = None;
        let mut looked = started;
        loop {
            if let Some(ended) = self.ended(sandbox)? {
                return Err(ended.into());
            }
            match tokio::time::timeout_at(deadline, bus.list_names()).await {
                Ok(Ok(names)) => {
                    for name in names {
                        let name = name.as_str().to_owned();
                        if name.starts_with(':') && asked.insert(name.clone()) {
                            tasks.spawn(probe(
                                self.connection.clone(),
                                name,
                                self.poll,
                                probes.clone(),
                            ));
                        }
                    }
                }
                Ok(Err(error)) => return Err(self.bus_lost(sandbox, &error).await.into()),
                Err(_) => {}
            }
            tokio::select! {
                biased;
                Some(Ok(Some(name))) = tasks.join_next() => return Ok(name),
                () = tokio::time::sleep(self.poll) => {}
            }
            let over = tokio::time::Instant::now() >= deadline;
            if over || looked.elapsed() >= LOOK {
                looked = Instant::now();
                hang = Hang::follow(hang, self.compositors().await.unwrap_or_default(), looked);
                let limit = if over { HANG_AT_THE_END } else { HANG };
                if let Some(hang) = &hang
                    && looked.saturating_duration_since(hang.since) >= limit
                {
                    return Err(hang.failure(looked));
                }
            }
            if over {
                let facts = self.facts(&bus, &probes, started.elapsed()).await;
                return Err(format!(
                    "{}; {}",
                    facts.describe(),
                    super::startup_sandbox_process_diagnostic(self.sandbox_pid)
                )
                .into());
            }
        }
    }

    /// KWin's processes in the sandbox, or None when they could not be read.
    async fn compositors(&self) -> Option<Vec<Process>> {
        let sandbox_pid = self.sandbox_pid;
        tokio::task::spawn_blocking(move || {
            super::sandbox_root(sandbox_pid).and_then(|root| compositor_processes(&root).ok())
        })
        .await
        .ok()
        .flatten()
    }

    /// Why no KWin can appear any more, once its process or the sandbox ended.
    fn ended(&self, sandbox: &mut std::process::Child) -> Result<Option<String>, String> {
        if let Some(exit) = recorded_exit(self.exit_file) {
            return Ok(Some(format!(
                "KWin has ended: {COMPOSITOR} {exit} after creating its Wayland socket and before offering its input interface ({EIS_METHOD})"
            )));
        }
        let status = sandbox
            .try_wait()
            .map_err(|error| format!("check startup sandbox while KWin was starting: {error}"))?;
        Ok(status.map(|status| {
            format!("startup sandbox exited with {status} while {COMPOSITOR} was starting")
        }))
    }

    /// The bus daemon runs in the sandbox, so losing it is usually the
    /// sandbox's end, whose status follows a moment later.
    async fn bus_lost(
        &self,
        sandbox: &mut std::process::Child,
        error: &zbus::fdo::Error,
    ) -> String {
        let deadline = Instant::now() + EXIT_GRACE;
        while Instant::now() < deadline {
            match self.ended(sandbox) {
                Ok(Some(ended)) => return ended,
                Ok(None) => tokio::time::sleep(self.poll).await,
                Err(error) => return error,
            }
        }
        format!("the session's D-Bus daemon failed while {COMPOSITOR} was starting: {error}")
    }

    async fn facts(&self, bus: &DBusProxy<'_>, probes: &Probes, waited: Duration) -> Facts {
        let now = Instant::now();
        let asked = probes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut connections = Vec::new();
        let deadline = tokio::time::Instant::now() + FOLLOW_UP;
        for (name, probe) in asked {
            // The bus daemon shares the sandbox's PID namespace with KWin.
            let pid = match zbus::names::BusName::try_from(name.as_str()) {
                Ok(name) => {
                    tokio::time::timeout_at(deadline, bus.get_connection_unix_process_id(name))
                        .await
                        .ok()
                        .and_then(Result::ok)
                }
                Err(_) => None,
            };
            connections.push((name, pid, probe.finding(now)));
        }
        let compositors = self.compositors().await;
        let mut facts = Facts {
            waited,
            compositors,
            connections,
            plugins: None,
        };
        let answering = facts
            .compositor()
            .1
            .filter(|(_, _, finding)| matches!(finding, Finding::Answered(_)))
            .map(|(name, _, _)| name.clone());
        if let Some(name) = answering {
            facts.plugins = tokio::time::timeout(FOLLOW_UP, self.loaded_plugins(&name))
                .await
                .ok()
                .and_then(Result::ok);
        }
        facts
    }

    async fn loaded_plugins(&self, name: &str) -> zbus::Result<Vec<String>> {
        let value = property(
            self.connection,
            name,
            PLUGINS_PATH,
            PLUGINS_INTERFACE,
            "LoadedPlugins",
        )
        .await?;
        Ok(Vec::<String>::try_from(value)?)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Answer, Facts, Finding, HANG, Hang, Probe, Process, compositor_processes,
        in_graphics_driver, recorded_exit,
    };
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn process(pid: u32, state: char, wait_channel: Option<&str>) -> Process {
        Process {
            pid,
            state,
            wait_channel: wait_channel.map(str::to_owned),
            driver_wait: wait_channel
                .filter(|symbol| in_graphics_driver(symbol))
                .map(str::to_owned),
            cards: BTreeSet::from([PathBuf::from("/dev/dri/renderD9999")]),
        }
    }

    #[test]
    fn only_one_long_wait_in_the_driver_is_a_hang() {
        let start = Instant::now();
        let look = |before, symbol, seconds| {
            Hang::follow(
                before,
                vec![process(31, 'D', Some(symbol))],
                start + Duration::from_secs(seconds),
            )
        };
        let hang = look(None, "dma_fence_default_wait", 0);
        let hang = look(hang, "dma_fence_default_wait", 15);
        assert!(hang.as_ref().is_some_and(|hang| hang.since == start));
        let message = hang
            .as_ref()
            .map(|hang| hang.failure(start + HANG))
            .map(|failure| (failure.message, failure.cards))
            .unwrap_or_default();
        assert!(
            message.0.starts_with("KWin hangs in the graphics driver: kwin_wayland is alive (uninterruptible kernel wait in dma_fence_default_wait, a wait in the graphics driver) and has been in that wait for 15 s, with /dev/dri/renderD9999 open"),
            "{}",
            message.0
        );
        assert_eq!(message.1, Some(vec![PathBuf::from("/dev/dri/renderD9999")]));
        // Another wait starts anew, and a wait elsewhere is none.
        let other = look(hang, "drm_sched_entity_flush", 16);
        assert!(other.as_ref().is_some_and(|hang| hang.since > start));
        assert!(look(other, "futex_do_wait", 17).is_none());
    }

    fn facts(
        state: char,
        wait_channel: Option<&str>,
        connection: Option<Finding>,
        plugins: Option<&[&str]>,
    ) -> Facts {
        let mut connections = vec![(
            ":1.2".to_owned(),
            Some(20),
            Finding::Answered(Answer::Error(
                "org.freedesktop.DBus.Error.UnknownObject".to_owned(),
            )),
        )];
        connections.extend(connection.map(|finding| (":1.3".to_owned(), Some(31), finding)));
        Facts {
            waited: Duration::from_secs(30),
            compositors: Some(vec![
                process(30, 'S', Some("do_wait")),
                process(31, state, wait_channel),
            ]),
            connections,
            plugins: plugins.map(|names| names.iter().map(|name| (*name).to_owned()).collect()),
        }
    }

    #[test]
    fn a_compositor_blocked_in_the_graphics_driver_is_named_with_its_wait() {
        let text = facts(
            'D',
            Some("dma_fence_default_wait"),
            Some(Finding::Silent(Duration::from_secs(28))),
            None,
        )
        .describe();
        assert!(
            text.contains("KWin does not answer: kwin_wayland is alive (uninterruptible kernel wait in dma_fence_default_wait, a wait in the graphics driver)"),
            "{text}"
        );
        assert!(
            text.contains(
                "connected to the session bus as :1.3, but has left a question open for 28 s"
            ),
            "{text}"
        );
        assert!(
            text.ends_with("other connections on the session bus: 1 answered org.freedesktop.DBus.Error.UnknownObject"),
            "{text}"
        );
    }

    #[test]
    fn a_compositor_that_never_reached_the_bus_is_told_from_a_silent_one() {
        let text = facts('S', Some("futex_wait_queue"), None, None).describe();
        assert!(
            text.contains("KWin has not finished starting: kwin_wayland is alive (sleeping in futex_wait_queue) but has not connected to the session bus"),
            "{text}"
        );
    }

    #[test]
    fn a_compositor_without_its_input_plugin_lists_what_it_loaded() {
        let answered = || Some(Finding::Answered(Answer::WithoutInterface));
        let text = facts('S', None, answered(), Some(&["nightlight", "screenshot"])).describe();
        assert!(
            text.contains("its eis plugin, which provides the interface, is not loaded (loaded: nightlight, screenshot)"),
            "{text}"
        );
        let text = facts('S', None, answered(), None).describe();
        assert!(
            text.contains("KWin has not finished starting: ")
                && text.contains("it does not list its plugins yet"),
            "{text}"
        );
    }

    #[test]
    fn a_missing_process_and_an_unreadable_sandbox_are_different_causes() {
        let mut facts = facts('S', None, None, None);
        facts.compositors = Some(Vec::new());
        let text = facts.describe();
        assert!(
            text.contains("KWin has ended: no process named kwin_wayland is running"),
            "{text}"
        );
        facts.compositors = None;
        let text = facts.describe();
        assert!(
            text.contains("the sandbox's processes could not be read"),
            "{text}"
        );
    }

    #[test]
    fn a_child_that_ended_is_not_taken_for_the_compositor() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        for (pid, state) in [(31, 'T'), (32, 'Z')] {
            let process = root.path().join(format!("proc/{pid}"));
            std::fs::create_dir_all(&process)?;
            std::fs::write(
                process.join("stat"),
                format!("{pid} (kwin_wayland) {state} 30 30 30 0 -1 0"),
            )?;
        }
        let found = compositor_processes(root.path())?;
        let pids: Vec<u32> = found.iter().map(|process| process.pid).collect();
        assert_eq!(pids, [31]);
        Ok(())
    }

    #[test]
    fn an_exit_status_above_128_names_the_signal() -> std::io::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        assert_eq!(
            recorded_exit(file.path()),
            None,
            "the shell has not written"
        );
        for (status, words) in [
            (
                "134\n",
                "exited with status 134, killed by SIGABRT (signal 6)",
            ),
            ("1\n", "exited with status 1"),
        ] {
            std::fs::write(file.path(), status)?;
            assert_eq!(recorded_exit(file.path()).as_deref(), Some(words));
        }
        Ok(())
    }

    #[test]
    fn a_connection_that_stops_answering_no_longer_counts_as_answering() {
        let now = Instant::now();
        let mut probe = Probe {
            open_since: Some(now),
            answer: Some(Answer::WithoutInterface),
        };
        assert_eq!(
            probe.finding(now),
            Finding::Answered(Answer::WithoutInterface)
        );
        assert_eq!(
            probe.finding(now + Duration::from_secs(9)),
            Finding::Silent(Duration::from_secs(9))
        );
        probe.open_since = None;
        assert_eq!(
            probe.finding(now + Duration::from_secs(9)),
            Finding::Answered(Answer::WithoutInterface)
        );
    }
}
