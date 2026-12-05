//! Host serial devices in a session (#981).
//!
//! No serial device is virtual, so a session shows every one the host has, at
//! its own name: each tty whose device number belongs to a driver that the
//! kernel's table of tty drivers (/proc/tty/drivers) types `serial` (ttyS,
//! ttyUSB, ttyACM, ttyAMA, ttyGS, rfcomm and the rest; consoles, virtual
//! terminals and ptys have drivers of other types), and /dev/serial, where
//! udev's by-id and by-path links resolve to those names. sysfs is no guide: a
//! gadget's ttyGS port has no `device` link there. Session processes keep the
//! user's supplementary groups (uucp, dialout).
//!
//! bwrap binds the devices present when the session starts; `--serial-devices`
//! and `--serial-bind` keep the session in step after that (see `session_dev`).

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::time::Duration;

use crate::session_dev::{self, DeviceSet, HOST_DEV, Node, Show, invalid};

/// Server flag: keep a session's serial devices in step with the host's.
pub const WATCH_FLAG: &str = "--serial-devices";
/// The watcher's helper: show or remove devices in the session.
pub const BIND_FLAG: &str = "--serial-bind";

/// udev's directory of links to serial devices (by-id, by-path) in /dev.
const LINKS: &str = "serial";
const TTY_CLASS: &str = "/sys/class/tty";
/// The kernel's tty drivers, each with its device numbers and type.
const TTY_DRIVERS: &str = "/proc/tty/drivers";
/// The longest device name accepted; tty names are short.
const NAME_MAX: usize = 64;

/// How long the watcher lets a burst of /dev changes settle: an adapter makes
/// its nodes one interface at a time.
const SETTLE: Duration = Duration::from_millis(150);

/// A tty's name as /dev and sysfs have it: no path, nothing a shell expands.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name != LINKS
        && name.len() <= NAME_MAX
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

/// The device numbers a serial driver owns: major, first and last minor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Numbers {
    major: u64,
    first: u64,
    last: u64,
}

/// The serial drivers' numbers in /proc/tty/drivers, whose lines end in a
/// major, a minor or range of them, and a type: "acm /dev/ttyACM 166 0-255
/// serial".
fn serial_drivers(table: &str) -> Vec<Numbers> {
    table
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().rev();
            let (kind, minors, major) = (fields.next()?, fields.next()?, fields.next()?);
            if kind != "serial" {
                return None;
            }
            let (first, last) = minors.split_once('-').unwrap_or((minors, minors));
            Some(Numbers {
                major: major.parse().ok()?,
                first: first.parse().ok()?,
                last: last.parse().ok()?,
            })
        })
        .collect()
}

/// The host's serial devices by name, with /dev/serial under `LINKS`.
pub fn host_devices() -> BTreeMap<String, Node> {
    let table = std::fs::read_to_string(TTY_DRIVERS).unwrap_or_default();
    scan(
        Path::new(TTY_CLASS),
        Path::new(HOST_DEV),
        &serial_drivers(&table),
    )
}

fn scan(class: &Path, dev: &Path, drivers: &[Numbers]) -> BTreeMap<String, Node> {
    let mut devices: BTreeMap<String, Node> = serial_names(class, drivers)
        .into_iter()
        .filter_map(|(name, number)| {
            let node = device_node(dev, &name, number)?;
            Some((name, node))
        })
        .collect();
    if let Some(node) = link_directory(dev) {
        devices.insert(LINKS.to_owned(), node);
    }
    devices
}

/// The ttys whose device numbers belong to a serial driver, with them.
fn serial_names(class: &Path, drivers: &[Numbers]) -> Vec<(String, (u64, u64))> {
    let Ok(entries) = std::fs::read_dir(class) else {
        return Vec::new();
    };
    let mut names: Vec<(String, (u64, u64))> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| valid_name(name))
        .filter_map(|name| {
            let number = std::fs::read_to_string(class.join(&name).join("dev")).ok()?;
            let (major, minor) = number.trim().split_once(':')?;
            let (major, minor) = (major.parse::<u64>().ok()?, minor.parse::<u64>().ok()?);
            drivers
                .iter()
                .any(|driver| {
                    driver.major == major && (driver.first..=driver.last).contains(&minor)
                })
                .then_some((name, (major, minor)))
        })
        .collect();
    names.sort();
    names
}

/// `dev/name`, when it is the character device with `number`.
fn device_node(dev: &Path, name: &str, (major, minor): (u64, u64)) -> Option<Node> {
    let metadata = std::fs::symlink_metadata(dev.join(name)).ok()?;
    let rdev = metadata.rdev();
    (metadata.file_type().is_char_device()
        && nix::sys::stat::major(rdev) == major
        && nix::sys::stat::minor(rdev) == minor)
        .then(|| Node::of(&metadata))
}

/// udev's /dev/serial, when it is a directory of the /dev file system.
fn link_directory(dev: &Path) -> Option<Node> {
    let root = std::fs::symlink_metadata(dev).ok()?;
    let metadata = std::fs::symlink_metadata(dev.join(LINKS)).ok()?;
    (metadata.is_dir() && metadata.dev() == root.dev()).then(|| Node::of(&metadata))
}

/// bwrap arguments that show `devices` in the session; they follow `--dev`.
/// The `-try` forms skip a device unplugged before bwrap runs.
pub fn bwrap_args(devices: &BTreeMap<String, Node>) -> Vec<String> {
    devices
        .keys()
        .flat_map(|name| {
            let path = format!("{HOST_DEV}/{name}");
            let kind = if name == LINKS {
                "--ro-bind-try"
            } else {
                "--dev-bind-try"
            };
            [kind.to_owned(), path.clone(), path]
        })
        .collect()
}

/// session_start's list: each port with hardware behind it, and the udev
/// links that name it. A serial-core port of type 0 (PORT_UNKNOWN: the legacy
/// ttyS ports with no UART) is shown in the session but not listed.
pub fn report(devices: &BTreeMap<String, Node>) -> Vec<serde_json::Value> {
    report_under(Path::new(TTY_CLASS), Path::new(HOST_DEV), devices)
}

fn report_under(
    class: &Path,
    dev: &Path,
    devices: &BTreeMap<String, Node>,
) -> Vec<serde_json::Value> {
    let links = udev_links(dev);
    devices
        .keys()
        .filter(|name| *name != LINKS && has_hardware(class, name))
        .map(|name| {
            let named: Vec<&str> = links
                .iter()
                .filter(|(_, target)| target == name)
                .map(|(link, _)| link.as_str())
                .collect();
            let mut entry = serde_json::json!({ "path": format!("{HOST_DEV}/{name}") });
            if !named.is_empty() {
                entry["links"] = serde_json::json!(named);
            }
            entry
        })
        .collect()
}

fn has_hardware(class: &Path, name: &str) -> bool {
    std::fs::read_to_string(class.join(name).join("type")).map_or(true, |kind| kind.trim() != "0")
}

/// udev's links under /dev/serial, each with the /dev name it resolves to.
fn udev_links(dev: &Path) -> Vec<(String, String)> {
    let mut links = Vec::new();
    let Ok(groups) = std::fs::read_dir(dev.join(LINKS)) else {
        return links;
    };
    for group in groups.flatten() {
        let Ok(entries) = std::fs::read_dir(group.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(target) = std::fs::read_link(entry.path()) else {
                continue;
            };
            let Some(name) = target.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            links.push((
                format!(
                    "{HOST_DEV}/{LINKS}/{}/{}",
                    group.file_name().to_string_lossy(),
                    entry.file_name().to_string_lossy()
                ),
                name.to_owned(),
            ));
        }
    }
    links.sort();
    links
}

/// The binder's arguments that make the session show `host`: `+NAME` for a
/// name whose session node is not the host's, `-NAME` for one the session
/// shows that the host no longer has. A name gone from both is forgotten.
fn changes(
    host: &BTreeMap<String, Node>,
    in_session: &dyn Fn(&str) -> Option<Node>,
    shown: &mut BTreeSet<String>,
) -> Vec<String> {
    let mut changes: Vec<String> = host
        .iter()
        .filter(|(name, node)| in_session(name) != Some(**node))
        .map(|(name, _)| format!("+{name}"))
        .collect();
    shown.retain(|name| host.contains_key(name) || in_session(name).is_some());
    changes.extend(
        shown
            .iter()
            .filter(|name| !host.contains_key(*name))
            .map(|name| format!("-{name}")),
    );
    changes
}

/// The serial devices a watcher keeps the session showing: the names it
/// shows.
struct Serial {
    shown: BTreeSet<String>,
}

impl DeviceSet for Serial {
    const BIND_FLAG: &'static str = BIND_FLAG;

    fn changes(&mut self, in_session: &dyn Fn(&str) -> Option<Node>) -> Vec<String> {
        changes(&host_devices(), in_session, &mut self.shown)
    }

    fn made(&mut self, done: &BTreeSet<String>) {
        for change in done {
            if let Some(name) = change.strip_prefix('+') {
                self.shown.insert(name.to_owned());
            } else if let Some(name) = change.strip_prefix('-') {
                self.shown.remove(name);
            }
        }
    }
}

/// `--serial-devices TOP_PID [NAME...]`: keep the session below `TOP_PID`
/// showing the host's serial devices. The NAMEs are the ones bwrap bound.
pub fn run_watcher(mut arguments: impl Iterator<Item = String>) -> std::io::Result<()> {
    use nix::sys::inotify::AddWatchFlags;
    let top: u32 = arguments
        .next()
        .and_then(|pid| pid.parse().ok())
        .ok_or_else(|| {
            invalid(format!(
                "{WATCH_FLAG} needs the PID of the session's top process"
            ))
        })?;
    let mut set = Serial {
        shown: arguments
            .filter(|name| name == LINKS || valid_name(name))
            .collect(),
    };
    let changes = AddWatchFlags::IN_CREATE
        | AddWatchFlags::IN_DELETE
        | AddWatchFlags::IN_MOVED_FROM
        | AddWatchFlags::IN_MOVED_TO;
    session_dev::watch(WATCH_FLAG, top, &[(HOST_DEV, changes)], SETTLE, &mut set)
}

/// `--serial-bind PID [+NAME|-NAME]...`: show (`+`) or remove (`-`) host serial
/// devices in the session whose bwrap child is PID, and print each change done.
pub fn run_binder(mut arguments: impl Iterator<Item = String>) -> std::io::Result<()> {
    let pid = session_dev::binder_pid(BIND_FLAG, &mut arguments)?;
    let (mut adds, mut removes) = (Vec::new(), Vec::new());
    for argument in arguments {
        let (sign, name) = argument
            .split_at_checked(1)
            .ok_or_else(|| invalid(format!("{BIND_FLAG}: empty change")))?;
        if name != LINKS && !valid_name(name) {
            return Err(invalid(format!("{BIND_FLAG}: not a device name: {name}")));
        }
        match sign {
            "+" => adds.push(name.to_owned()),
            "-" => removes.push(name.to_owned()),
            _ => {
                return Err(invalid(format!(
                    "{BIND_FLAG}: {argument} is not +NAME or -NAME"
                )));
            }
        }
    }
    // Only the host's serial devices, as they are now.
    let host = host_devices();
    let mut shows = Vec::new();
    for name in adds {
        match host.get(&name) {
            Some(node) => shows.push(Show {
                change: format!("+{name}"),
                source: name.clone(),
                links: name == LINKS,
                name,
                node: *node,
            }),
            None => eprintln!("{BIND_FLAG}: +{name}: the host has no such serial device"),
        }
    }
    session_dev::apply(BIND_FLAG, pid, &removes, shows)
}

#[cfg(test)]
mod tests {
    use super::{Numbers, changes, report_under, scan, serial_drivers, serial_names, valid_name};
    use crate::session_dev::Node;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};

    /// /proc/tty/drivers of a host with a USB gadget port loaded.
    const DRIVERS: &str = "\
/dev/tty             /dev/tty        5       0 system:/dev/tty
/dev/console         /dev/console    5       1 system:console
/dev/ptmx            /dev/ptmx       5       2 system
/dev/vc/0            /dev/vc/0       4       0 system:vtmaster
g_serial             /dev/ttyGS    511 0-7 serial
acm                  /dev/ttyACM   166 0-255 serial
ttyprintk            /dev/ttyprintk   5       3 console
serial_8250          /dev/ttyS       4 64-95 serial
pty_slave            /dev/pts      136 0-1048575 pty:slave
unknown              /dev/tty        4 1-63 console
";

    struct Tree(PathBuf);

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tree(tag: &str) -> std::io::Result<Tree> {
        let root =
            std::env::temp_dir().join(format!("kwin-mcp-serial-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;
        Ok(Tree(root))
    }

    /// A sysfs tty entry with its device number and, for a serial-core port,
    /// its UART type.
    fn tty(class: &Path, name: &str, number: &str, kind: Option<&str>) -> std::io::Result<()> {
        let entry = class.join(name);
        std::fs::create_dir_all(&entry)?;
        std::fs::write(entry.join("dev"), format!("{number}\n"))?;
        if let Some(kind) = kind {
            std::fs::write(entry.join("type"), format!("{kind}\n"))?;
        }
        Ok(())
    }

    #[test]
    fn the_driver_table_gives_the_serial_numbers() {
        let numbers = |major, first, last| Numbers { major, first, last };
        assert_eq!(
            serial_drivers(DRIVERS),
            [numbers(511, 0, 7), numbers(166, 0, 255), numbers(4, 64, 95)]
        );
    }

    #[test]
    fn names_are_plain_tty_names() {
        for name in [
            "ttyACM1", "ttyUSB0", "ttyS31", "rfcomm0", "ttyGS0", "ttymxc0",
        ] {
            assert!(valid_name(name), "{name}");
        }
        for name in [
            "",
            ".",
            "..",
            "serial",
            "dri/card0",
            "tty name",
            "$(x)",
            &"t".repeat(65),
        ] {
            assert!(!valid_name(name), "{name}");
        }
    }

    #[test]
    fn only_ttys_of_serial_drivers_count() -> std::io::Result<()> {
        let root = tree("names")?;
        let class = root.0.join("class");
        tty(&class, "ttyACM1", "166:1", None)?;
        // A gadget port: no device link in sysfs, still a serial driver's.
        tty(&class, "ttyGS0", "511:0", None)?;
        tty(&class, "ttyS0", "4:64", Some("4"))?;
        tty(&class, "tty1", "4:1", None)?;
        tty(&class, "console", "5:1", None)?;
        tty(&class, "ttyprintk", "5:3", None)?;
        let names: Vec<String> = serial_names(&class, &serial_drivers(DRIVERS))
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["ttyACM1", "ttyGS0", "ttyS0"]);
        Ok(())
    }

    #[test]
    fn a_name_needs_its_character_device() -> std::io::Result<()> {
        let root = tree("nodes")?;
        let (class, dev) = (root.0.join("class"), root.0.join("dev"));
        tty(&class, "ttyACM1", "166:1", None)?;
        std::fs::create_dir_all(&dev)?;
        let drivers = serial_drivers(DRIVERS);
        // A regular file is no device node: nothing to show.
        std::fs::write(dev.join("ttyACM1"), "")?;
        assert!(scan(&class, &dev, &drivers).is_empty());
        // The link directory is kept on its own.
        std::fs::create_dir_all(dev.join("serial/by-id"))?;
        assert_eq!(
            scan(&class, &dev, &drivers).keys().collect::<Vec<_>>(),
            ["serial"]
        );
        Ok(())
    }

    #[test]
    fn the_report_names_ports_with_hardware_and_their_links() -> std::io::Result<()> {
        let root = tree("report")?;
        let (class, dev) = (root.0.join("class"), root.0.join("dev"));
        tty(&class, "ttyACM1", "166:1", None)?;
        tty(&class, "ttyS0", "4:64", Some("4"))?;
        tty(&class, "ttyS1", "4:65", Some("0"))?;
        let by_id = dev.join("serial/by-id");
        std::fs::create_dir_all(&by_id)?;
        std::os::unix::fs::symlink("../../ttyACM1", by_id.join("usb-KitProg3-if02"))?;
        let node = Node { dev: 1, ino: 1 };
        let devices: BTreeMap<String, Node> = ["ttyACM1", "ttyS0", "ttyS1", "serial"]
            .into_iter()
            .map(|name| (name.to_owned(), node))
            .collect();
        assert_eq!(
            serde_json::Value::from(report_under(&class, &dev, &devices)),
            serde_json::json!([
                {"path": "/dev/ttyACM1", "links": ["/dev/serial/by-id/usb-KitProg3-if02"]},
                {"path": "/dev/ttyS0"},
            ])
        );
        Ok(())
    }

    #[test]
    fn changes_bind_new_nodes_and_remove_vanished_ones() {
        let (old, new) = (Node { dev: 9, ino: 1 }, Node { dev: 9, ino: 2 });
        let session: BTreeMap<&str, Node> =
            [("ttyACM0", old), ("ttyACM1", old), ("ttyUSB0", old)].into();
        let host: BTreeMap<String, Node> = [
            ("ttyACM0".to_owned(), old),
            // Unplugged and plugged in again: a new inode.
            ("ttyACM1".to_owned(), new),
            // Plugged in after the session started.
            ("ttyACM2".to_owned(), new),
        ]
        .into();
        let mut shown: BTreeSet<String> = ["ttyACM0", "ttyACM1", "ttyUSB0", "ttyS4"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let wanted = changes(&host, &|name| session.get(name).copied(), &mut shown);
        assert_eq!(wanted, ["+ttyACM1", "+ttyACM2", "-ttyUSB0"]);
        // Gone from the host and from the session: nothing left to remove.
        assert!(!shown.contains("ttyS4"));
    }
}
