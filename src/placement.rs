//! Which machine a `session_start` runs on (#1075).
//!
//! `session-hosts.json` in the kwin-mcp configuration directory lists the
//! machines that may run sessions, and the command that knows how much room
//! they have:
//!
//! ```json
//! {"place": ["rank-machines"],
//!  "hosts": {"desk": "local", "rack": "rack.lan:47913"}}
//! ```
//!
//! `hosts` maps the command's name of a machine to `local`, this machine, or to
//! the `host` of a kwin-mcp started there with `--listen`. The command ranks the
//! machines and takes a place on the best one, so starts of other servers and
//! other programs that do not run yet count too:
//!
//! - `COMMAND --json --take --among NAME,NAME` prints `{"machines": [...],
//!   "host": NAME, "place": ID}`, the machines best first. It ends with 0, or
//!   with [`NO_ROOM`] when no machine has room, and then takes nothing.
//! - `COMMAND --free ID` gives the place back.
//!
//! Without the file every session without `host` runs on this machine.

use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

/// Keeps a session on this machine, as `host` and in the list of machines.
pub const LOCAL: &str = "local";
/// File under the kwin-mcp configuration directory that lists the machines.
const CONFIG_FILE: &str = "session-hosts.json";
/// `session_start` waits for the command, so one that hangs is ended.
const PLACE_TIMEOUT: Duration = Duration::from_secs(10);
/// Exit status of the command when no machine has room.
const NO_ROOM: i32 = 3;
/// `session_start` arguments that name something only this machine has: a file
/// or directory of it, its user's sign-ins and stored secrets, a key plugged into it.
const NEEDS_THIS_MACHINE: &[&str] = &[
    "host_browser_profile",
    "host_keys_for",
    "host_secrets",
    "host_sockets",
    "host_write_paths",
    "writable_paths",
    "security_keys",
];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The command, as program and first arguments.
    place: Vec<String>,
    /// The command's name of a machine → `local` or a `host` argument.
    hosts: BTreeMap<String, String>,
}

/// One machine as the command ranks it.
#[derive(Clone, Debug, Deserialize)]
pub struct Machine {
    pub name: String,
    pub available_mib: Option<u64>,
    pub idle_cpu_percent: Option<f64>,
    pub free_disk_mib: Option<u64>,
    /// Starts that were placed there and do not run yet.
    pub pending: Option<u64>,
    /// One sentence with the numbers, or with why there is no room.
    #[serde(default)]
    pub reason: String,
}

#[derive(Deserialize)]
struct Ranking {
    machines: Vec<Machine>,
    host: Option<String>,
    place: Option<String>,
}

/// What the command answered to a request for a place.
#[derive(Debug)]
pub enum Answer {
    Taken { machine: Machine, place: String },
    Full(Vec<Machine>),
}

impl Machine {
    /// The numbers behind the choice, for the result and for a refusal.
    pub fn report(&self) -> serde_json::Value {
        serde_json::json!({
            "host": self.name,
            "available_mib": self.available_mib,
            "idle_cpu_percent": self.idle_cpu_percent,
            "free_disk_mib": self.free_disk_mib,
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
        Self::parse(&text)
            .map(Some)
            .map_err(|error| format!("{}: {error}", path.display()))
    }

    fn parse(text: &str) -> Result<Self, String> {
        let config: Self = serde_json::from_str(text).map_err(|error| error.to_string())?;
        if config.place.is_empty() {
            return Err("place must name a command".to_owned());
        }
        for (name, host) in &config.hosts {
            if name.is_empty() || name.contains(',') {
                return Err(format!("'{name}' is not a machine's name"));
            }
            if host != LOCAL {
                kwin_mcp::remote::authority(host)?;
            }
        }
        Ok(config)
    }

    /// Every machine of the list, by the command's names.
    pub fn names(&self) -> BTreeSet<String> {
        self.hosts.keys().cloned().collect()
    }

    /// The `host` of a machine of the list.
    pub fn host(&self, name: &str) -> Option<&str> {
        self.hosts.get(name).map(String::as_str)
    }

    /// The command's name of the machine `host` means, if it is on the list.
    pub fn name_of(&self, host: &str) -> Option<&str> {
        let meant = |host: &str| {
            if host == LOCAL {
                Some(LOCAL.to_owned())
            } else {
                kwin_mcp::remote::authority(host).ok()
            }
        };
        let wanted = meant(host)?;
        self.hosts
            .iter()
            .find(|(_, listed)| meant(listed).as_ref() == Some(&wanted))
            .map(|(name, _)| name.as_str())
    }

    fn command(&self, arguments: &[&str]) -> Result<tokio::process::Command, String> {
        let (program, first) = self
            .place
            .split_first()
            .ok_or_else(|| "place must name a command".to_owned())?;
        let mut command = tokio::process::Command::new(program);
        command
            .args(first)
            .args(arguments)
            .stdin(std::process::Stdio::null());
        Ok(command)
    }

    /// Takes a place on the machine with the most room among `names`.
    pub async fn take(&self, names: &BTreeSet<String>) -> Result<Answer, String> {
        let among = names.iter().cloned().collect::<Vec<_>>().join(",");
        let mut command = self.command(&["--json", "--take", "--among", &among])?;
        command.kill_on_drop(true);
        let output = tokio::time::timeout(PLACE_TIMEOUT, command.output())
            .await
            .map_err(|_| {
                format!(
                    "the placement command did not answer within {} s",
                    PLACE_TIMEOUT.as_secs()
                )
            })?
            .map_err(|error| format!("the placement command did not start: {error}"))?;
        match output.status.code() {
            Some(0) => taken(&output.stdout),
            Some(NO_ROOM) => ranking(&output.stdout).map(|ranking| Answer::Full(ranking.machines)),
            _ => Err(format!(
                "the placement command ended with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .next()
                    .unwrap_or_default()
            )),
        }
    }

    /// Gives a place back. A place nobody gives back ends by itself, so a
    /// failure here is only logged.
    pub fn free(&self, place: String) {
        let Ok(mut command) = self.command(&["--free", &place]) else {
            return;
        };
        tokio::spawn(async move {
            command
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            match command.status().await {
                Ok(status) if status.success() => {}
                Ok(status) => eprintln!("placement: giving back {place} ended with {status}"),
                Err(error) => eprintln!("placement: giving back {place}: {error}"),
            }
        });
    }
}

fn ranking(output: &[u8]) -> Result<Ranking, String> {
    serde_json::from_slice(output)
        .map_err(|error| format!("the placement command printed no ranking: {error}"))
}

fn taken(output: &[u8]) -> Result<Answer, String> {
    let ranking = ranking(output)?;
    let (Some(host), Some(place)) = (ranking.host, ranking.place) else {
        return Err("the placement command took no place".to_owned());
    };
    let machine = ranking
        .machines
        .into_iter()
        .find(|machine| machine.name == host)
        .ok_or_else(|| "the placement command chose a machine it did not rank".to_owned())?;
    Ok(Answer::Taken { machine, place })
}

fn config_path() -> Result<PathBuf, String> {
    Ok(kwin_mcp::remote::secret_path()?.with_file_name(CONFIG_FILE))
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

    #[test]
    fn a_host_is_found_under_the_name_the_command_uses() -> Result<(), String> {
        let config = Config::parse(
            r#"{"place": ["rank"], "hosts": {"desk": "local", "rack": "rack.lan", "spare": "10.0.0.7:5000"}}"#,
        )?;
        assert_eq!(config.name_of("local"), Some("desk"));
        assert_eq!(config.name_of("rack.lan:47913"), Some("rack"));
        assert_eq!(config.name_of("10.0.0.7:5000"), Some("spare"));
        assert_eq!(config.name_of("10.0.0.7"), None);
        assert_eq!(config.host("rack"), Some("rack.lan"));
        Ok(())
    }

    #[test]
    fn a_list_with_a_wrong_host_name_or_field_is_refused() {
        for text in [
            r#"{"place": [], "hosts": {}}"#,
            r#"{"place": ["rank"], "hosts": {"a": "not a host"}}"#,
            r#"{"place": ["rank"], "hosts": {"a,b": "local"}}"#,
            r#"{"place": ["rank"], "hosts": {}, "hots": {}}"#,
        ] {
            assert!(Config::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_chosen_machine_comes_with_its_numbers() -> Result<(), String> {
        let answer = taken(
            br#"{"machines": [
                {"name": "rack", "here": false, "room": true, "available_mib": 9000, "idle_cpu_percent": 71,
                 "free_disk_mib": 5000, "pending": 2, "reason": "most room"},
                {"name": "gone", "here": false, "room": false, "available_mib": null, "idle_cpu_percent": null,
                 "free_disk_mib": null, "pending": null, "reason": "no answer"}],
                "host": "rack", "place": "p1"}"#,
        )?;
        let Answer::Taken { machine, place } = answer else {
            return Err("no place".to_owned());
        };
        assert_eq!((place.as_str(), machine.pending), ("p1", Some(2)));
        assert_eq!(machine.report()["available_mib"], 9000);
        assert!(taken(br#"{"machines": [], "host": "rack", "place": "p1"}"#).is_err());
        assert!(taken(br#"{"machines": [], "host": null, "place": null}"#).is_err());
        Ok(())
    }

    #[test]
    fn only_an_argument_that_asks_for_something_of_this_machine_keeps_a_session_here() {
        let needs = |arguments: serde_json::Value| needs_this_machine(arguments.as_object());
        assert_eq!(needs(serde_json::json!({"width": 800})), None);
        assert_eq!(
            needs(
                serde_json::json!({"host_secrets": false, "security_keys": [], "host_keys_for": [], "host_sockets": []})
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
            needs(serde_json::json!({"host_sockets": ["/run/user/1000/tool.sock"]})),
            Some("host_sockets")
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
