//! Which machine a `session_start` runs on (#1075).
//!
//! `session-hosts.json` in the kwin-mcp configuration directory lists the
//! machines that may run sessions, and the socket of the daemon that knows how
//! much room each of them has:
//!
//! ```json
//! {"daemon": "placement.sock",
//!  "hosts": {"desk": "desk.lan", "rack": "rack.lan:47913"}}
//! ```
//!
//! `daemon` is the path of the socket, below `$XDG_RUNTIME_DIR` when it is
//! relative. `hosts` maps the daemon's name of a machine to the `host` of the
//! kwin-mcp started there with `--listen`. The daemon says which machine is this
//! one, so every machine can have the same file.
//!
//! kwin-mcp ranks nothing and counts nothing. It says one line of JSON and gets
//! one line back, `{"ok": true, ...}` or `{"ok": false, "error": WORD, "text": LINE}`:
//!
//! - `place` chooses a machine and takes the room there. The answer has the
//!   machine (`target`), whether it is this one (`here`), the `lease` on the room
//!   and the numbers of every machine (`targets`). `no_room` has `targets` too.
//! - `bind` ties the lease to the desktop, so the room is free when it ends. The
//!   kwin-mcp that runs the desktop says it to the daemon of its own machine.
//! - `end` gives back a lease that no desktop was started with.
//!
//! Without the file every session without `host` runs on this machine.

use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

/// Keeps a session on this machine, as `host` and as the daemon's `target`.
pub const LOCAL: &str = "local";
/// `session_start` argument that a kwin-mcp adds for whoever starts the desktop,
/// itself or a listener: the lease on that machine's room.
pub const LEASE_ARGUMENT: &str = "placement_lease";
/// File under the kwin-mcp configuration directory that lists the machines.
const CONFIG_FILE: &str = "session-hosts.json";
/// `session_start` waits for the daemon, so one that hangs is given up.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest line of the daemon.
const ANSWER_MOST: u64 = 1 << 20;
/// Version of the messages.
const VERSION: u32 = 1;
/// The daemon's word for: no machine has room.
const NO_ROOM: &str = "no_room";
/// What a desktop is to the daemon, which keeps the measured use by this name.
const KIND: &str = "kwin-mcp desktop";
/// Memory a desktop asks for: nine of ten stayed below it (#1075).
const MEMORY_MIB: u64 = 1152;
const CORES: u64 = 1;
/// `session_start` arguments that name something only this machine has: a file
/// or directory of it, its user's sign-ins and stored secrets, a key plugged into it.
const NEEDS_THIS_MACHINE: &[&str] = &[
    "host_browser_profile",
    "host_keys_for",
    "host_secrets",
    "host_write_paths",
    "writable_paths",
    "security_keys",
];

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    daemon: PathBuf,
    /// The daemon's name of a machine → a `host` argument.
    hosts: BTreeMap<String, String>,
}

/// One machine as the daemon describes it. A number nobody knows is None.
#[derive(Clone, Debug, Deserialize)]
pub struct Machine {
    pub name: String,
    pub available_mib: Option<f64>,
    pub idle_cpu_percent: Option<f64>,
    pub disk_waits_percent: Option<f64>,
    /// Starts that were placed there and do not run yet.
    pub pending: Option<u64>,
    /// One line with the numbers, or with why there is no room.
    #[serde(default)]
    pub reason: String,
}

/// The machine a session goes to.
#[derive(Clone, Copy, Debug)]
pub enum Wanted<'a> {
    /// The one with the most room, without these.
    MostRoom { not: &'a BTreeSet<String> },
    /// This one, by the daemon's name or [`LOCAL`].
    Only(&'a str),
}

/// Room that was taken on a machine.
#[derive(Debug)]
pub struct Place {
    pub machine: Machine,
    /// Whether it is this machine.
    pub here: bool,
    pub lease: String,
}

/// What the daemon answered to a request for room.
#[derive(Debug)]
pub enum Answer {
    Taken(Place),
    Full(Vec<Machine>),
}

#[derive(Debug, Deserialize)]
struct Reply {
    ok: bool,
    #[serde(default)]
    error: String,
    #[serde(default)]
    text: String,
    target: Option<String>,
    #[serde(default)]
    here: bool,
    lease: Option<String>,
    #[serde(default)]
    targets: Vec<Machine>,
}

impl Machine {
    /// The numbers behind the choice, for the result and for a refusal.
    pub fn report(&self) -> serde_json::Value {
        serde_json::json!({
            "host": self.name,
            "available_mib": self.available_mib,
            "idle_cpu_percent": self.idle_cpu_percent,
            "disk_waits_percent": self.disk_waits_percent,
            "pending": self.pending,
            "reason": self.reason,
        })
    }
}

impl Config {
    /// The configured machines, or None when this server has no list.
    pub fn load() -> Result<Option<Self>, String> {
        let path = config_path()?;
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("read {}: {error}", path.display())),
        };
        let mut config =
            Self::parse(&text).map_err(|error| format!("{}: {error}", path.display()))?;
        if config.daemon.is_relative() {
            let runtime = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    format!(
                        "{}: daemon is a relative path and XDG_RUNTIME_DIR is not set",
                        path.display()
                    )
                })?;
            config.daemon = Path::new(&runtime).join(&config.daemon);
        }
        Ok(Some(config))
    }

    fn parse(text: &str) -> Result<Self, String> {
        let config: Self = serde_json::from_str(text).map_err(|error| error.to_string())?;
        if config.daemon.as_os_str().is_empty() {
            return Err("daemon must name a socket".to_owned());
        }
        for (name, host) in &config.hosts {
            if name.is_empty() || name == LOCAL {
                return Err(format!("'{name}' is not a machine's name"));
            }
            kwin_mcp::remote::authority(host)?;
        }
        Ok(config)
    }

    /// The `host` of a machine of the list.
    pub fn host(&self, name: &str) -> Option<&str> {
        self.hosts.get(name).map(String::as_str)
    }

    /// The daemon's name of the machine `host` means, if it is on the list.
    pub fn name_of(&self, host: &str) -> Option<&str> {
        if host == LOCAL {
            return Some(LOCAL);
        }
        let wanted = kwin_mcp::remote::authority(host).ok()?;
        self.hosts
            .iter()
            .find(|(_, listed)| kwin_mcp::remote::authority(listed).as_ref() == Ok(&wanted))
            .map(|(name, _)| name.as_str())
    }

    /// Says one message to the daemon and returns its answer.
    async fn ask(&self, message: serde_json::Value) -> Result<Reply, String> {
        let exchange = async {
            let mut daemon = tokio::net::UnixStream::connect(&self.daemon).await?;
            daemon.write_all(format!("{message}\n").as_bytes()).await?;
            let mut answer = String::new();
            tokio::io::BufReader::new(daemon.take(ANSWER_MOST))
                .read_line(&mut answer)
                .await?;
            Ok::<_, std::io::Error>(answer)
        };
        let answer = tokio::time::timeout(ANSWER_TIMEOUT, exchange)
            .await
            .map_err(|_| {
                format!(
                    "the placement daemon did not answer within {} s",
                    ANSWER_TIMEOUT.as_secs()
                )
            })?
            .map_err(|error| {
                format!(
                    "the placement daemon at {} cannot be asked: {error}",
                    self.daemon.display()
                )
            })?;
        serde_json::from_str(&answer)
            .map_err(|error| format!("the placement daemon gave no answer to read: {error}"))
    }

    /// Takes room for one desktop on the machine that is `wanted`.
    pub async fn place(&self, wanted: Wanted<'_>) -> Result<Answer, String> {
        answer(wanted, self.ask(request(wanted)).await?)
    }

    /// Ties the lease on this machine's room to a desktop's process `pid`.
    pub fn bind(&self, lease: &str, pid: u32) {
        self.tell(serde_json::json!({
            "v": VERSION, "id": 1, "op": "bind", "lease": lease, "pid": pid,
        }));
    }

    /// Gives back the lease on the room of `target`, which no desktop uses. One
    /// that nobody gives back ends by itself.
    pub fn end(&self, lease: &str, target: &str) {
        self.tell(serde_json::json!({
            "v": VERSION, "id": 1, "op": "end", "lease": lease, "target": target,
        }));
    }

    /// Says a message whose failure changes nothing for the session: the log has it.
    fn tell(&self, message: serde_json::Value) {
        let config = self.clone();
        tokio::spawn(async move {
            match config.ask(message.clone()).await {
                Ok(reply) if reply.ok => {}
                Ok(reply) => eprintln!("placement: {message}: {}: {}", reply.error, reply.text),
                Err(error) => eprintln!("placement: {message}: {error}"),
            }
        });
    }
}

fn request(wanted: Wanted<'_>) -> serde_json::Value {
    let mut message = serde_json::json!({
        "v": VERSION, "id": 1, "op": "place", "for": KIND,
        "needs": {"memory_mib": MEMORY_MIB, "cores": CORES},
    });
    match wanted {
        Wanted::Only(target) => message["target"] = target.into(),
        Wanted::MostRoom { not } if !not.is_empty() => {
            message["not"] = not.iter().cloned().collect::<Vec<_>>().into();
        }
        Wanted::MostRoom { .. } => {}
    }
    message
}

fn answer(wanted: Wanted<'_>, reply: Reply) -> Result<Answer, String> {
    if !reply.ok {
        return if reply.error == NO_ROOM {
            Ok(Answer::Full(reply.targets))
        } else {
            Err(format!(
                "the placement daemon refused: {}: {}",
                reply.error, reply.text
            ))
        };
    }
    let (Some(target), Some(lease)) = (reply.target, reply.lease) else {
        return Err("the placement daemon took no room".to_owned());
    };
    let as_wanted = match wanted {
        Wanted::Only(LOCAL) => reply.here,
        Wanted::Only(name) => target == name,
        Wanted::MostRoom { not } => !not.contains(&target),
    };
    if !as_wanted {
        return Err(format!(
            "the placement daemon chose {target}, which was not asked for"
        ));
    }
    let machine = reply
        .targets
        .into_iter()
        .find(|machine| machine.name == target)
        .ok_or_else(|| format!("the placement daemon gave no numbers of {target}"))?;
    Ok(Answer::Taken(Place {
        machine,
        here: reply.here,
        lease,
    }))
}

fn config_path() -> Result<PathBuf, String> {
    Ok(kwin_mcp::remote::secret_path()?.with_file_name(CONFIG_FILE))
}

/// Takes the lease out of the arguments of a `session_start`.
pub fn take_lease(
    arguments: Option<&mut serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    let lease = arguments?.remove(LEASE_ARGUMENT)?;
    lease.as_str().map(str::to_owned)
}

/// The argument that ties a session to this machine, if one does.
pub fn needs_this_machine(
    arguments: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<&'static str> {
    let arguments = arguments?;
    NEEDS_THIS_MACHINE.iter().copied().find(|name| {
        arguments.get(*name).is_some_and(|value| match value {
            serde_json::Value::Null | serde_json::Value::Bool(false) => false,
            serde_json::Value::Array(entries) => !entries.is_empty(),
            serde_json::Value::Bool(true)
            | serde_json::Value::Number(_)
            | serde_json::Value::String(_)
            | serde_json::Value::Object(_) => true,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(reply: &str) -> Result<Reply, String> {
        serde_json::from_str(reply).map_err(|error| error.to_string())
    }

    #[test]
    fn a_host_is_found_under_the_name_the_daemon_uses() -> Result<(), String> {
        let config = Config::parse(
            r#"{"daemon": "placement.sock", "hosts": {"rack": "rack.lan", "spare": "10.0.0.7:5000"}}"#,
        )?;
        assert_eq!(config.name_of("local"), Some("local"));
        assert_eq!(config.name_of("rack.lan:47913"), Some("rack"));
        assert_eq!(config.name_of("10.0.0.7:5000"), Some("spare"));
        assert_eq!(config.name_of("10.0.0.7"), None);
        assert_eq!(config.host("rack"), Some("rack.lan"));
        Ok(())
    }

    #[test]
    fn a_list_with_a_wrong_host_name_or_field_is_refused() {
        for text in [
            r#"{"daemon": "", "hosts": {}}"#,
            r#"{"hosts": {}}"#,
            r#"{"daemon": "d", "hosts": {"a": "not a host"}}"#,
            r#"{"daemon": "d", "hosts": {"local": "rack.lan"}}"#,
            r#"{"daemon": "d", "hosts": {}, "hots": {}}"#,
        ] {
            assert!(Config::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_request_names_the_machine_or_those_that_do_not_count() {
        let not = BTreeSet::from(["gone".to_owned()]);
        let none = BTreeSet::new();
        assert_eq!(
            request(Wanted::Only(LOCAL)),
            serde_json::json!({
                "v": 1, "id": 1, "op": "place", "for": "kwin-mcp desktop",
                "needs": {"memory_mib": 1152, "cores": 1}, "target": "local",
            })
        );
        assert_eq!(
            request(Wanted::MostRoom { not: &not })["not"],
            serde_json::json!(["gone"])
        );
        let any = request(Wanted::MostRoom { not: &none });
        assert!(any.get("not").is_none() && any.get("target").is_none());
    }

    #[test]
    fn the_chosen_machine_comes_with_its_numbers() -> Result<(), String> {
        let none = BTreeSet::new();
        let any = Wanted::MostRoom { not: &none };
        let taken = r#"{"v": 1, "id": 1, "ok": true, "target": "rack", "here": false,
            "lease": "rack-5f3a09c1", "socket": "/run/rack.sock", "targets": [
            {"name": "rack", "room": true, "available_mib": 33200, "left_mib": 27300, "idle_cpu_percent": 11,
             "disk_waits_percent": 42, "pending": 2, "reason": "most room"},
            {"name": "gone", "room": false, "available_mib": null, "idle_cpu_percent": null, "pending": null}]}"#;
        let Answer::Taken(place) = answer(any, read(taken)?)? else {
            return Err("no room".to_owned());
        };
        assert_eq!(
            (place.lease.as_str(), place.here, place.machine.pending),
            ("rack-5f3a09c1", false, Some(2))
        );
        assert_eq!(place.machine.report()["available_mib"], 33200.0);
        // A machine that was not asked for, or that has no numbers, is no answer.
        let gone = BTreeSet::from(["rack".to_owned()]);
        assert!(answer(Wanted::MostRoom { not: &gone }, read(taken)?).is_err());
        assert!(answer(Wanted::Only(LOCAL), read(taken)?).is_err());
        assert!(answer(Wanted::Only("desk"), read(taken)?).is_err());
        let bare = r#"{"ok": true, "target": "rack", "lease": "l"}"#;
        assert!(answer(any, read(bare)?).is_err());
        assert!(answer(any, read(r#"{"ok": true}"#)?).is_err());
        Ok(())
    }

    #[test]
    fn no_room_is_an_answer_and_any_other_refusal_an_error() -> Result<(), String> {
        let none = BTreeSet::new();
        let any = Wanted::MostRoom { not: &none };
        let full = r#"{"ok": false, "error": "no_room", "text": "none", "targets": [{"name": "rack", "reason": "700 MiB"}]}"#;
        assert!(
            matches!(answer(any, read(full)?), Ok(Answer::Full(machines)) if machines[0].reason == "700 MiB")
        );
        let refused = answer(
            any,
            read(r#"{"ok": false, "error": "unknown_op", "text": "there is no op place"}"#)?,
        );
        assert!(refused.is_err_and(|error| error.contains("unknown_op: there is no op place")));
        Ok(())
    }

    #[test]
    fn only_an_argument_that_asks_for_something_of_this_machine_keeps_a_session_here() {
        let needs = |arguments: serde_json::Value| needs_this_machine(arguments.as_object());
        assert_eq!(needs(serde_json::json!({"width": 800})), None);
        assert_eq!(
            needs(
                serde_json::json!({"host_secrets": false, "security_keys": [], "host_keys_for": []})
            ),
            None
        );
        assert_eq!(
            needs(serde_json::json!({"host_browser_profile": true})),
            Some("host_browser_profile")
        );
        assert_eq!(
            needs(serde_json::json!({"host_secrets": true})),
            Some("host_secrets")
        );
        assert_eq!(
            needs(serde_json::json!({"host_keys_for": ["ssh"]})),
            Some("host_keys_for")
        );
        assert_eq!(
            needs(serde_json::json!({"writable_paths": ["/srv/project"]})),
            Some("writable_paths")
        );
    }
}
