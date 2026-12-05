//! FIDO security keys in a session (#1025).
//!
//! A browser reaches a USB security key through its hidraw node, and learns
//! of the node from sysfs, which a session sees as the host has it: libudev
//! lists the hidraw devices there without the udev database, and Chrome reads
//! the parent's HID_ID, HID_NAME and report descriptor from sysfs as well. So
//! a key is usable in a session once the session's /dev has its node. Of the
//! host's raw HID devices, a session shows only those that udev's `fido_id`
//! marks as FIDO tokens (`ID_FIDO_TOKEN=1` in the device's database entry) and
//! that this user may open for reading and writing (the `uaccess` ACL udev
//! gives a seat's user), and of those the ones session_start's `security_keys`
//! selects by USB ID. Keyboards, mice and game controllers stay out.
//!
//! No udev event reaches a session: its udev monitor sees no
//! /run/udev/control and subscribes to nothing, and udev's messages would fail
//! its check of the sender, uid 0, which the session's user namespace does not
//! map. So a browser keeps the hidraw names it listed when it first asked for
//! HID devices for as long as it runs. A key that re-enumerates (a USB gadget
//! does when its function restarts) comes back as a new node, and under
//! another number while its old one is still open. The watcher
//! (`--security-keys`, see `session_dev`) therefore keeps every name the
//! session has shown a key at bound to that key's current node, a key being
//! its HID_ID, HID_UNIQ and HID_NAME, until another FIDO token of the host
//! takes the name. While the key is gone the names are removed, and at once: a
//! hidraw node opens whatever device has its number now, so a bound node of a
//! removed key would open the next device given that number.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::time::Duration;

use crate::session_dev::{self, DeviceSet, HOST_DEV, Node, Show, invalid};

/// Server flag: keep a session's security keys in step with the host's.
pub const WATCH_FLAG: &str = "--security-keys";
/// The watcher's helper: show or remove keys in the session.
pub const BIND_FLAG: &str = "--security-key-bind";

const HIDRAW_CLASS: &str = "/sys/class/hidraw";
/// udev's database: one file per device, `c<major>:<minor>` for a character
/// device, with an `E:KEY=VALUE` line per property.
const UDEV_DATA: &str = "/run/udev/data";
/// The property udev's `fido_id` builtin sets on a FIDO token's hidraw device.
const FIDO_TOKEN: &str = "E:ID_FIDO_TOKEN=1";
const NAME_PREFIX: &str = "hidraw";
/// hidraw minors are below HIDRAW_MAX_DEVICES (64) on Linux; four digits is
/// more than any kernel gives.
const NUMBER_DIGITS: usize = 4;
/// The watcher's argument for every key the user may open.
const ALL: &str = "all";

/// A removal must not wait for the rest of a burst (see the module comment).
const SETTLE: Duration = Duration::ZERO;

/// Which keys a session shows: every FIDO token the user may open, or those
/// with these USB vendor and product IDs (none when empty).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection {
    All,
    Ids(BTreeSet<(u16, u16)>),
}

impl Selection {
    /// session_start's `security_keys`: omitted for every key, otherwise USB
    /// `vendor:product` IDs in hex, as lsusb prints them.
    pub fn parse(ids: Option<&[String]>) -> Result<Self, String> {
        let Some(ids) = ids else {
            return Ok(Self::All);
        };
        ids.iter()
            .map(|id| {
                parse_id(id).ok_or_else(|| {
                    format!(
                        "security_keys: '{id}' is not a USB vendor:product ID such as 1050:0407"
                    )
                })
            })
            .collect::<Result<BTreeSet<_>, _>>()
            .map(Self::Ids)
    }

    /// No key can be shown.
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Ids(ids) if ids.is_empty())
    }

    fn admits(&self, id: (u16, u16)) -> bool {
        match self {
            Self::All => true,
            Self::Ids(ids) => ids.contains(&id),
        }
    }

    /// The watcher's argument: `all`, or the IDs separated by commas.
    pub fn argument(&self) -> String {
        match self {
            Self::All => ALL.to_owned(),
            Self::Ids(ids) => ids
                .iter()
                .map(|(vendor, product)| format!("{vendor:04x}:{product:04x}"))
                .collect::<Vec<_>>()
                .join(","),
        }
    }

    fn from_argument(argument: &str) -> std::io::Result<Self> {
        if argument == ALL {
            return Ok(Self::All);
        }
        let ids: Vec<String> = argument
            .split(',')
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect();
        Self::parse(Some(&ids)).map_err(invalid)
    }
}

/// `vendor:product`, four hex digits each.
fn parse_id(id: &str) -> Option<(u16, u16)> {
    let (vendor, product) = id.split_once(':')?;
    let field = |text: &str| {
        (text.len() == 4)
            .then(|| u16::from_str_radix(text, 16).ok())
            .flatten()
    };
    Some((field(vendor)?, field(product)?))
}

/// What makes two hidraw devices the same key: its parent's HID_ID (USB
/// vendor and product), HID_UNIQ (its serial number, when it has one) and
/// HID_NAME. A key keeps them when it re-enumerates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    id: (u16, u16),
    serial: String,
    name: String,
}

/// The HID device's uevent: `HID_ID=0003:00001209:00000001` (bus, vendor,
/// product), `HID_NAME=…`, `HID_UNIQ=…`.
fn identity(uevent: &str) -> Option<Identity> {
    let property = |key: &str| {
        uevent
            .lines()
            .filter_map(|line| line.split_once('='))
            .filter(|(name, _)| *name == key)
            .map(|(_, value)| value.to_owned())
            .next_back()
    };
    let hid_id = property("HID_ID")?;
    let mut fields = hid_id.split(':').skip(1);
    let mut number = || {
        fields
            .next()
            .and_then(|field| u32::from_str_radix(field, 16).ok())
            .and_then(|value| u16::try_from(value).ok())
    };
    let id = (number()?, number()?);
    Some(Identity {
        id,
        serial: property("HID_UNIQ").unwrap_or_default(),
        name: property("HID_NAME").unwrap_or_default(),
    })
}

/// A security key the host has: its node in /dev, and the key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    node: Node,
    identity: Identity,
}

/// A hidraw device's name: `hidraw` and its number, nothing a path or shell
/// would read differently.
fn valid_name(name: &str) -> bool {
    name.strip_prefix(NAME_PREFIX).is_some_and(|number| {
        !number.is_empty()
            && number.len() <= NUMBER_DIGITS
            && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// The host's selected keys by name.
pub fn host_keys(selection: &Selection) -> BTreeMap<String, Key> {
    scan(
        Path::new(HIDRAW_CLASS),
        Path::new(HOST_DEV),
        Path::new(UDEV_DATA),
        selection,
        &|path| {
            nix::unistd::access(
                path,
                nix::unistd::AccessFlags::R_OK | nix::unistd::AccessFlags::W_OK,
            )
            .is_ok()
        },
    )
}

/// The hidraw devices in `class` that the udev database in `udev` marks as
/// FIDO tokens, that `selection` admits and whose node in `dev` `may_open`.
fn scan(
    class: &Path,
    dev: &Path,
    udev: &Path,
    selection: &Selection,
    may_open: &dyn Fn(&Path) -> bool,
) -> BTreeMap<String, Key> {
    let Ok(entries) = std::fs::read_dir(class) else {
        return BTreeMap::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| valid_name(name))
        .filter_map(|name| {
            let number = std::fs::read_to_string(class.join(&name).join("dev")).ok()?;
            let (major, minor) = number.trim().split_once(':')?;
            let (major, minor) = (major.parse::<u64>().ok()?, minor.parse::<u64>().ok()?);
            let database = std::fs::read_to_string(udev.join(format!("c{major}:{minor}"))).ok()?;
            if !database.lines().any(|line| line == FIDO_TOKEN) {
                return None;
            }
            let uevent =
                std::fs::read_to_string(class.join(&name).join("device").join("uevent")).ok()?;
            let identity = identity(&uevent).filter(|identity| selection.admits(identity.id))?;
            let path = dev.join(&name);
            let metadata = std::fs::symlink_metadata(&path).ok()?;
            let rdev = metadata.rdev();
            let device = metadata.file_type().is_char_device()
                && nix::sys::stat::major(rdev) == major
                && nix::sys::stat::minor(rdev) == minor;
            (device && may_open(&path)).then(|| {
                (
                    name,
                    Key {
                        node: Node::of(&metadata),
                        identity,
                    },
                )
            })
        })
        .collect()
}

/// bwrap arguments that show `keys` in the session; they follow `--dev`. The
/// `-try` form skips a key unplugged before bwrap runs.
pub fn bwrap_args(keys: &BTreeMap<String, Key>) -> Vec<String> {
    keys.keys()
        .flat_map(|name| {
            let path = format!("{HOST_DEV}/{name}");
            ["--dev-bind-try".to_owned(), path.clone(), path]
        })
        .collect()
}

/// session_start's list: each key's node, USB ID and HID name.
pub fn report(keys: &BTreeMap<String, Key>) -> Vec<serde_json::Value> {
    keys.iter()
        .map(|(name, key)| {
            let (vendor, product) = key.identity.id;
            serde_json::json!({
                "path": format!("{HOST_DEV}/{name}"),
                "id": format!("{vendor:04x}:{product:04x}"),
                "name": key.identity.name,
            })
        })
        .collect()
}

/// The binder's arguments that make the session show `host`: `+NAME=SOURCE`
/// to show the host's SOURCE at NAME, `-NAME` to remove what NAME shows.
/// `names` has each name the session has shown a key at, with the key (none
/// for a name bwrap bound before the watcher knew the key): a host key's name
/// shows it, another name the key it stood for wherever that key is now, and
/// nothing while the key is gone.
fn changes(
    host: &BTreeMap<String, Key>,
    in_session: &dyn Fn(&str) -> Option<Node>,
    names: &mut BTreeMap<String, Option<Identity>>,
) -> Vec<String> {
    for (name, key) in host {
        names.insert(name.clone(), Some(key.identity.clone()));
    }
    let mut changes = Vec::new();
    for (name, identity) in names.iter() {
        let source = if host.contains_key(name) {
            Some(name)
        } else {
            host.iter()
                .filter(|(_, key)| Some(&key.identity) == identity.as_ref())
                .map(|(source, _)| source)
                .min()
        };
        match source.and_then(|source| Some((source, host.get(source)?))) {
            Some((source, key)) if in_session(name) != Some(key.node) => {
                changes.push(format!("+{name}={source}"));
            }
            Some(_) => {}
            None if in_session(name).is_some() => changes.push(format!("-{name}")),
            None => {}
        }
    }
    changes
}

/// The keys a watcher keeps the session showing.
struct Keys {
    selection: Selection,
    names: BTreeMap<String, Option<Identity>>,
}

impl DeviceSet for Keys {
    const BIND_FLAG: &'static str = BIND_FLAG;

    fn changes(&mut self, in_session: &dyn Fn(&str) -> Option<Node>) -> Vec<String> {
        changes(&host_keys(&self.selection), in_session, &mut self.names)
    }

    /// `changes` keeps every name with its key whether or not it is shown.
    fn made(&mut self, _done: &BTreeSet<String>) {}
}

/// `--security-keys TOP_PID SELECTION [NAME...]`: keep the session below
/// `TOP_PID` showing the host's security keys that SELECTION (`all`, or
/// `vendor:product` IDs separated by commas) admits. The NAMEs are the ones
/// bwrap bound.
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
    let selection = Selection::from_argument(
        &arguments
            .next()
            .ok_or_else(|| invalid(format!("{WATCH_FLAG} needs the keys to show")))?,
    )?;
    // The keys bwrap bound are those the host has now, unless one changed in
    // the moment since: the session's names stand for them from the start,
    // before the session can be compared.
    let host = host_keys(&selection);
    let names = arguments
        .filter(|name| valid_name(name))
        .map(|name| {
            let identity = host.get(&name).map(|key| key.identity.clone());
            (name, identity)
        })
        .collect();
    let mut set = Keys { selection, names };
    // A node comes and goes in /dev; udev writes the database entry that
    // marks it a FIDO token, then sets the ACL that lets the user open it.
    let nodes = AddWatchFlags::IN_CREATE
        | AddWatchFlags::IN_DELETE
        | AddWatchFlags::IN_MOVED_FROM
        | AddWatchFlags::IN_MOVED_TO
        | AddWatchFlags::IN_ATTRIB;
    let database = AddWatchFlags::IN_CREATE
        | AddWatchFlags::IN_DELETE
        | AddWatchFlags::IN_MOVED_TO
        | AddWatchFlags::IN_CLOSE_WRITE;
    session_dev::watch(
        WATCH_FLAG,
        top,
        &[(HOST_DEV, nodes), (UDEV_DATA, database)],
        SETTLE,
        &mut set,
    )
}

/// `--security-key-bind PID [+NAME=SOURCE|-NAME]...`: show the host's key
/// SOURCE at NAME, or remove NAME, in the session whose bwrap child is PID,
/// and print each change done. SOURCE must be a FIDO token the user may open.
pub fn run_binder(mut arguments: impl Iterator<Item = String>) -> std::io::Result<()> {
    let pid = session_dev::binder_pid(BIND_FLAG, &mut arguments)?;
    let (mut adds, mut removes) = (Vec::new(), Vec::new());
    for argument in arguments {
        if let Some(name) = argument.strip_prefix('-') {
            if !valid_name(name) {
                return Err(invalid(format!("{BIND_FLAG}: not a hidraw name: {name}")));
            }
            removes.push(name.to_owned());
            continue;
        }
        let Some((name, source)) = argument
            .strip_prefix('+')
            .and_then(|change| change.split_once('='))
            .filter(|(name, source)| valid_name(name) && valid_name(source))
        else {
            return Err(invalid(format!(
                "{BIND_FLAG}: {argument} is not +NAME=SOURCE or -NAME with hidraw names"
            )));
        };
        adds.push((argument.clone(), name.to_owned(), source.to_owned()));
    }
    // Only FIDO tokens the user may open, as they are now.
    let host = host_keys(&Selection::All);
    let mut shows = Vec::new();
    for (change, name, source) in adds {
        match host.get(&source) {
            Some(key) => shows.push(Show {
                change,
                name,
                source,
                node: key.node,
                links: false,
            }),
            None => eprintln!("{BIND_FLAG}: {change}: the host has no such security key"),
        }
    }
    session_dev::apply(BIND_FLAG, pid, &removes, shows)
}

#[cfg(test)]
mod tests {
    use super::{Identity, Key, Selection, changes, identity, parse_id, scan, valid_name};
    use crate::session_dev::Node;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    /// The uevent of the user's software key's HID device.
    const UEVENT: &str = "DRIVER=hid-generic
HID_ID=0003:00001209:00000001
HID_NAME=Local security key Virtual FIDO2/U2F Security Key
HID_PHYS=usb-dummy_hcd.0-1/input0
HID_UNIQ=key-0001
MODALIAS=hid:b0003g0001v00001209p00000001
";

    struct Tree(PathBuf);

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tree(tag: &str) -> std::io::Result<Tree> {
        let root = std::env::temp_dir().join(format!("kwin-mcp-keys-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;
        Ok(Tree(root))
    }

    /// A sysfs hidraw entry with its device number, its HID device's uevent
    /// and udev's database entry.
    fn hidraw(
        root: &Path,
        name: &str,
        number: &str,
        uevent: &str,
        database: &str,
    ) -> std::io::Result<()> {
        let entry = root.join("class").join(name);
        std::fs::create_dir_all(entry.join("device"))?;
        std::fs::write(entry.join("dev"), format!("{number}\n"))?;
        std::fs::write(entry.join("device/uevent"), uevent)?;
        std::fs::create_dir_all(root.join("udev"))?;
        std::fs::write(root.join("udev").join(format!("c{number}")), database)
    }

    fn key(ino: u64, serial: &str) -> Key {
        Key {
            node: Node { dev: 5, ino },
            identity: Identity {
                id: (0x1209, 1),
                serial: serial.to_owned(),
                name: "key".to_owned(),
            },
        }
    }

    #[test]
    fn ids_are_vendor_and_product_in_hex() {
        assert_eq!(parse_id("1050:0407"), Some((0x1050, 0x0407)));
        assert_eq!(parse_id("1209:BEEE"), Some((0x1209, 0xbeee)));
        for id in [
            "",
            "1050",
            "1050:407",
            "1050:04070",
            "x050:0407",
            "1050-0407",
        ] {
            assert_eq!(parse_id(id), None, "{id}");
        }
        assert_eq!(Selection::parse(None), Ok(Selection::All));
        assert!(Selection::parse(Some(&[])).is_ok_and(|selection| selection.is_empty()));
        assert!(Selection::parse(Some(&["yubikey".to_owned()])).is_err());
        let selection = Selection::parse(Some(&["1209:0001".to_owned(), "1050:0407".to_owned()]));
        assert_eq!(
            selection.as_ref().map(Selection::argument).as_deref(),
            Ok("1050:0407,1209:0001")
        );
        for selection in [Selection::All, Selection::Ids(Default::default())] {
            assert_eq!(
                Selection::from_argument(&selection.argument()).ok(),
                Some(selection)
            );
        }
    }

    #[test]
    fn names_are_hidraw_numbers() {
        for name in ["hidraw0", "hidraw6", "hidraw63"] {
            assert!(valid_name(name), "{name}");
        }
        for name in [
            "",
            "hidraw",
            "hidraw-1",
            "hidraw6/..",
            "hidraw12345",
            "ttyACM0",
        ] {
            assert!(!valid_name(name), "{name}");
        }
    }

    #[test]
    fn a_key_is_its_hid_ids_serial_and_name() {
        assert_eq!(
            identity(UEVENT),
            Some(Identity {
                id: (0x1209, 1),
                serial: "key-0001".to_owned(),
                name: "Local security key Virtual FIDO2/U2F Security Key".to_owned(),
            })
        );
        assert_eq!(identity("HID_NAME=keyboard\n"), None);
    }

    #[test]
    fn only_fido_tokens_the_user_may_open_are_keys() -> std::io::Result<()> {
        let root = tree("scan")?;
        let (class, dev, udev) = (
            root.0.join("class"),
            root.0.join("dev"),
            root.0.join("udev"),
        );
        hidraw(&root.0, "hidraw6", "243:6", UEVENT, "E:ID_FIDO_TOKEN=1\n")?;
        let keyboard = UEVENT.replace("00001209:00000001", "00003434:000006E0");
        hidraw(&root.0, "hidraw3", "243:3", &keyboard, "E:ID_INPUT=1\n")?;
        std::fs::create_dir_all(&dev)?;
        // A regular file is no device node: no key without its node.
        std::fs::write(dev.join("hidraw6"), "")?;
        let anything = |_: &Path| true;
        assert!(scan(&class, &dev, &udev, &Selection::All, &anything).is_empty());
        Ok(())
    }

    #[test]
    fn a_renumbered_key_keeps_its_old_names() {
        let (old, new) = (key(1, "key-0001"), key(2, "key-0001"));
        let mut names = BTreeMap::new();
        // Shown at hidraw6.
        let host: BTreeMap<String, Key> = [("hidraw6".to_owned(), old.clone())].into();
        let session: BTreeMap<&str, Node> = BTreeMap::new();
        let wanted = changes(&host, &|name| session.get(name).copied(), &mut names);
        assert_eq!(wanted, ["+hidraw6=hidraw6"]);
        // Gone: removed at once.
        let session: BTreeMap<&str, Node> = [("hidraw6", old.node)].into();
        let wanted = changes(
            &BTreeMap::new(),
            &|name| session.get(name).copied(),
            &mut names,
        );
        assert_eq!(wanted, ["-hidraw6"]);
        // Back as hidraw7: both names show it.
        let host: BTreeMap<String, Key> = [("hidraw7".to_owned(), new.clone())].into();
        let session: BTreeMap<&str, Node> = BTreeMap::new();
        let wanted = changes(&host, &|name| session.get(name).copied(), &mut names);
        assert_eq!(wanted, ["+hidraw6=hidraw7", "+hidraw7=hidraw7"]);
        // Another key takes hidraw6 on the host: hidraw6 shows that one.
        let other = key(3, "key-0002");
        let host: BTreeMap<String, Key> = [
            ("hidraw6".to_owned(), other.clone()),
            ("hidraw7".to_owned(), new.clone()),
        ]
        .into();
        let session: BTreeMap<&str, Node> = [("hidraw6", new.node), ("hidraw7", new.node)].into();
        let wanted = changes(&host, &|name| session.get(name).copied(), &mut names);
        assert_eq!(wanted, ["+hidraw6=hidraw6"]);
    }

    #[test]
    fn a_name_bound_before_the_watcher_knew_its_key_is_removed_once_gone() {
        let mut names = BTreeMap::from([("hidraw6".to_owned(), None)]);
        let host: BTreeMap<String, Key> = [("hidraw7".to_owned(), key(2, "key-0001"))].into();
        let session: BTreeMap<&str, Node> = [("hidraw6", Node { dev: 5, ino: 1 })].into();
        let wanted = changes(&host, &|name| session.get(name).copied(), &mut names);
        assert_eq!(wanted, ["-hidraw6", "+hidraw7=hidraw7"]);
    }
}
