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
//! A browser lists the hidraw devices once, when a page first asks for a key,
//! and follows udev's events from then on. The watcher (`--security-keys`, see
//! `session_dev`) therefore keeps the session's nodes in step with the host's
//! and announces each change in the session (`session_udev`) once the session's
//! /dev has it: a key switched on while a page waits for one answers the page,
//! and one that re-enumerates (a USB gadget does when its function restarts) is
//! removed and added, under another number while its old node is still open. A
//! removed key's node goes at once: a hidraw node opens whatever device has its
//! number now, so it would open the next device given that number.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::time::Duration;

use crate::session_dev::{self, DeviceSet, HOST_DEV, Node, invalid};
use crate::session_udev::{self, Action, Device};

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

/// The USB vendor and product IDs and the name in a HID device's uevent:
/// `HID_ID=0003:00001209:00000001` (bus, vendor, product), `HID_NAME=…`.
fn identity(uevent: &str) -> Option<((u16, u16), String)> {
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
    Some((
        (number()?, number()?),
        property("HID_NAME").unwrap_or_default(),
    ))
}

/// A security key the host has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    node: Node,
    id: (u16, u16),
    /// Its HID name, which has the maker and the product.
    title: String,
    device: Device,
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
            let (id, title) = identity(&uevent).filter(|(id, _)| selection.admits(*id))?;
            let path = dev.join(&name);
            let metadata = std::fs::symlink_metadata(&path).ok()?;
            let rdev = metadata.rdev();
            let character = metadata.file_type().is_char_device()
                && nix::sys::stat::major(rdev) == major
                && nix::sys::stat::minor(rdev) == minor;
            let sysfs = std::fs::canonicalize(class.join(&name)).ok()?;
            let sysfs = sysfs.to_str()?;
            (character && may_open(&path)).then(|| {
                let device = Device {
                    path: sysfs.strip_prefix("/sys").unwrap_or(sysfs).to_owned(),
                    subsystem: "hidraw",
                    name: name.clone(),
                    major,
                    minor,
                };
                let key = Key {
                    node: Node::of(&metadata),
                    id,
                    title,
                    device,
                };
                (name, key)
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
            let (vendor, product) = key.id;
            serde_json::json!({
                "path": format!("{HOST_DEV}/{name}"),
                "id": format!("{vendor:04x}:{product:04x}"),
                "name": key.title,
            })
        })
        .collect()
}

/// The events that take a program from the devices it knows, `known`, to the
/// ones there are, `present`, both by name: what is gone first, since a name
/// may have passed to another device.
fn events(
    known: &BTreeMap<String, Device>,
    present: &BTreeMap<String, Device>,
) -> Vec<(Action, Device)> {
    let missing = |from: &BTreeMap<String, Device>, to: &BTreeMap<String, Device>, action| {
        from.iter()
            .filter(|(name, device)| to.get(*name) != Some(*device))
            .map(|(_, device)| (action, device.clone()))
            .collect::<Vec<_>>()
    };
    let mut events = missing(known, present, Action::Remove);
    events.extend(missing(present, known, Action::Add));
    events
}

/// The keys a watcher keeps the session showing.
struct Keys {
    selection: Selection,
    /// The keys the session's programs know of, by name.
    known: BTreeMap<String, Device>,
}

impl DeviceSet for Keys {
    const WATCH_FLAG: &'static str = WATCH_FLAG;
    const BIND_FLAG: &'static str = BIND_FLAG;

    fn valid_name(name: &str) -> bool {
        valid_name(name)
    }

    fn host(&self) -> BTreeMap<String, Node> {
        host_keys(&self.selection)
            .into_iter()
            .map(|(name, key)| (name, key.node))
            .collect()
    }

    fn announce(&mut self, pid: u32, in_session: &dyn Fn(&str) -> Option<Node>) -> bool {
        let present = host_keys(&self.selection)
            .into_iter()
            .filter(|(name, key)| in_session(name) == Some(key.node))
            .map(|(name, key)| (name, key.device))
            .collect();
        let events = events(&self.known, &present);
        let announced = events.is_empty() || session_udev::announce(pid, &events);
        if announced {
            self.known = present;
        }
        announced
    }
}

/// `--security-keys TOP_PID SELECTION [NAME...]`: keep the session below
/// `TOP_PID` showing the host's security keys that SELECTION (`all`, or
/// `vendor:product` IDs separated by commas) admits. The NAMEs are the ones
/// bwrap bound.
pub fn run_watcher(mut arguments: impl Iterator<Item = String>) -> std::io::Result<()> {
    use nix::sys::inotify::AddWatchFlags;
    let top = session_dev::watcher_pid(WATCH_FLAG, &mut arguments)?;
    let selection = Selection::from_argument(
        &arguments
            .next()
            .ok_or_else(|| invalid(format!("{WATCH_FLAG} needs the keys to show")))?,
    )?;
    let shown: BTreeSet<String> = arguments.collect();
    // A program of the session lists the keys bwrap bound by itself.
    let known = host_keys(&selection)
        .into_iter()
        .filter(|(name, _)| shown.contains(name))
        .map(|(name, key)| (name, key.device))
        .collect();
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
        top,
        &[(HOST_DEV, nodes), (UDEV_DATA, database)],
        SETTLE,
        shown,
        Keys { selection, known },
    )
}

/// `--security-key-bind PID [+NAME|-NAME]...` (`session_dev::run_binder`): a
/// name shown must be a FIDO token the user may open.
pub fn run_binder(arguments: impl Iterator<Item = String>) -> std::io::Result<()> {
    let keys = Keys {
        selection: Selection::All,
        known: BTreeMap::new(),
    };
    session_dev::run_binder(&keys, arguments)
}

#[cfg(test)]
mod tests {
    use super::{Selection, events, identity, parse_id, scan, valid_name};
    use crate::session_udev::{Action, Device};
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
    fn a_key_has_its_hid_ids_and_name() {
        assert_eq!(
            identity(UEVENT),
            Some((
                (0x1209, 1),
                "Local security key Virtual FIDO2/U2F Security Key".to_owned()
            ))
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

    /// A key at `name`, the `instance`-th HID device the kernel made.
    fn device(name: &str, instance: u32) -> (String, Device) {
        let device = Device {
            path: format!("/devices/usb9/0003:1209:0001.{instance:04X}/hidraw/{name}"),
            subsystem: "hidraw",
            name: name.to_owned(),
            major: 243,
            minor: 6,
        };
        (name.to_owned(), device)
    }

    #[test]
    fn events_remove_what_is_gone_before_they_add_what_is_new() {
        let (_, first) = device("hidraw6", 1);
        let none = BTreeMap::new();
        let before = BTreeMap::from([device("hidraw6", 1)]);
        assert_eq!(events(&none, &before), [(Action::Add, first.clone())]);
        assert_eq!(events(&before, &before), []);
        assert_eq!(events(&before, &none), [(Action::Remove, first.clone())]);
        // Back under another number, and under its own as another device.
        for (name, instance) in [("hidraw7", 2), ("hidraw6", 2)] {
            let (_, second) = device(name, instance);
            assert_eq!(
                events(&before, &BTreeMap::from([device(name, instance)])),
                [(Action::Remove, first.clone()), (Action::Add, second)]
            );
        }
    }
}
