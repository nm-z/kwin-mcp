//! The graphics cards that a session must not see, because KWin would hang on
//! them (#1067). A card that dropped off the PCI bus keeps its device nodes: a
//! program that opens them waits in the driver for work that never finishes,
//! and KWin does that after it has created its Wayland socket.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

const SYSFS_DRM: &str = "/sys/class/drm";
const DEVICE_NODES: &str = "/dev/dri";
const RENDER_NODE: &str = "renderD";
/// The kernel's software DRM device. It has no card that could be lost.
const SOFTWARE_DEVICE: &str = "vgem";

/// The cards a KWin of this server hung on, by sysfs device, with what it did
/// there. Shared by the server's sessions, so that one hang is enough.
#[derive(Clone, Default)]
pub(super) struct Hung(Arc<Mutex<BTreeMap<PathBuf, String>>>);

impl Hung {
    pub(super) fn add(&self, nodes: &[PathBuf], why: &str) {
        let mut cards = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for device in nodes
            .iter()
            .filter_map(|node| device_of(Path::new(SYSFS_DRM), node))
        {
            cards.insert(device, why.to_owned());
        }
    }

    /// Every card to hide from a session that starts now: those KWin hung on,
    /// and those that are off the bus at this moment.
    pub(super) fn hidden(&self) -> Hidden {
        let mut cards = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for device in render_devices(Path::new(SYSFS_DRM)) {
            if off_bus(&device) {
                cards.insert(device, "it no longer answers on the PCI bus".to_owned());
            }
        }
        Hidden(cards)
    }
}

/// Cards hidden from one session, by sysfs device, with the reason.
pub(super) struct Hidden(BTreeMap<PathBuf, String>);

impl Hidden {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn covers(&self, node: &Path) -> bool {
        device_of(Path::new(SYSFS_DRM), node).is_some_and(|device| self.0.contains_key(&device))
    }

    /// What `session_start` reports about them. `nodes` are the device nodes
    /// the session got instead.
    pub(super) fn warning(&self, nodes: &[PathBuf]) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let cards = self
            .0
            .iter()
            .map(|(device, why)| format!("{}: {why}", device_name(device)))
            .collect::<Vec<_>>()
            .join("; ");
        let drm = Path::new(SYSFS_DRM);
        let (software, cards_left): (Vec<_>, Vec<_>) = nodes
            .iter()
            .filter(|node| is_render_node(node))
            .partition(|node| device_of(drm, node).is_some_and(|device| is_software(&device)));
        let rest = if !cards_left.is_empty() {
            "Another graphics card draws this session.".to_owned()
        } else if !software.is_empty() {
            format!("The software device {SOFTWARE_DEVICE} draws this session.")
        } else {
            format!("No other card is left, so {}", super::SOFTWARE_DRAWING)
        };
        Some(format!(
            "graphics card hidden from this session: {cards}. {rest}"
        ))
    }
}

/// The nodes to blame when a program that holds `open` hangs in the driver:
/// those of cards that are off the bus, or those of every card when none is.
/// The software device stays, so that the next desktop has it to draw on.
pub(super) fn suspects(open: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    suspects_in(Path::new(SYSFS_DRM), open)
}

fn suspects_in(drm: &Path, open: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    let device_is = |node: &Path, what: fn(&Path) -> bool| {
        device_of(drm, node).is_some_and(|device| what(&device))
    };
    let cards: Vec<&PathBuf> = open
        .iter()
        .filter(|node| !device_is(node, is_software))
        .collect();
    let lost = cards.iter().any(|node| device_is(node, off_bus));
    cards
        .into_iter()
        .filter(|node| !lost || device_is(node, off_bus))
        .cloned()
        .collect()
}

/// A node with its driver, its PCI address and whether the card is gone.
pub(super) fn describe(node: &Path) -> String {
    let Some(device) = device_of(Path::new(SYSFS_DRM), node) else {
        return node.display().to_string();
    };
    let lost = if off_bus(&device) {
        ", which no longer answers on the PCI bus"
    } else {
        ""
    };
    format!("{} ({}{lost})", node.display(), device_name(&device))
}

pub(super) fn is_card_node(path: &Path) -> bool {
    path.starts_with(DEVICE_NODES)
}

pub(super) fn is_render_node(node: &Path) -> bool {
    node.file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(RENDER_NODE))
}

fn device_of(drm: &Path, node: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(drm.join(node.file_name()?).join("device")).ok()
}

fn render_devices(drm: &Path) -> BTreeSet<PathBuf> {
    std::fs::read_dir(drm)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_render_node(path))
        .filter_map(|path| device_of(drm, &path))
        .collect()
}

fn is_software(device: &Path) -> bool {
    device
        .file_name()
        .is_some_and(|name| name == SOFTWARE_DEVICE)
        || device_driver(device).is_some_and(|driver| driver == SOFTWARE_DEVICE)
}

/// Whether a PCI card is gone from the bus. Reads of a missing device return
/// all ones, which no device has as its vendor and device ID. A sleeping card
/// is left asleep: reading its configuration would wake it.
fn off_bus(device: &Path) -> bool {
    use std::io::Read;
    let asleep = std::fs::read_to_string(device.join("power/runtime_status"))
        .is_ok_and(|status| status.trim() == "suspended");
    let mut identity = [0_u8; 4];
    !asleep
        && std::fs::File::open(device.join("config"))
            .and_then(|mut file| file.read_exact(&mut identity))
            .is_ok()
        && identity == [0xff; 4]
}

/// The kernel driver of a device node's card.
pub(super) fn driver(node: &Path) -> Option<String> {
    device_driver(&device_of(Path::new(SYSFS_DRM), node)?)
}

fn device_driver(device: &Path) -> Option<String> {
    std::fs::read_link(device.join("driver"))
        .ok()?
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

fn device_name(device: &Path) -> String {
    let address = device
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    match device_driver(device) {
        Some(driver) => format!("{driver} {address}"),
        None => address,
    }
}

#[cfg(test)]
mod tests {
    use super::{Hidden, device_name, device_of, off_bus, render_devices, suspects_in};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};

    /// A sysfs tree with one card per entry: its render node, PCI address,
    /// first configuration bytes and power state.
    fn sysfs(cards: &[(&str, &str, [u8; 4], &str)]) -> std::io::Result<tempfile::TempDir> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("drm"))?;
        std::fs::create_dir_all(root.path().join("drivers/amdgpu"))?;
        for (node, address, identity, power) in cards {
            let device = root.path().join(address);
            std::fs::create_dir_all(device.join("power"))?;
            std::fs::write(device.join("config"), identity)?;
            std::fs::write(device.join("power/runtime_status"), format!("{power}\n"))?;
            std::os::unix::fs::symlink("../drivers/amdgpu", device.join("driver"))?;
            let entry = root.path().join("drm").join(node);
            std::fs::create_dir(&entry)?;
            std::os::unix::fs::symlink(&device, entry.join("device"))?;
        }
        Ok(root)
    }

    #[test]
    fn a_card_that_reads_as_all_ones_is_off_the_bus() -> std::io::Result<()> {
        let root = sysfs(&[
            ("renderD128", "0000:04:00.0", [0xff; 4], "active"),
            (
                "renderD129",
                "0000:05:00.0",
                [0x02, 0x10, 0x0f, 0x74],
                "active",
            ),
            ("renderD130", "0000:06:00.0", [0xff; 4], "suspended"),
        ])?;
        let drm = root.path().join("drm");
        let lost: Vec<String> = render_devices(&drm)
            .iter()
            .filter(|device| off_bus(device))
            .map(|device| device_name(device))
            .collect();
        assert_eq!(lost, ["amdgpu 0000:04:00.0"]);
        assert_eq!(
            device_of(&drm, Path::new("/dev/dri/renderD128")),
            Some(std::fs::canonicalize(root.path().join("0000:04:00.0"))?)
        );
        // A software device has no PCI configuration to read.
        assert!(!off_bus(root.path()));
        Ok(())
    }

    #[test]
    fn a_hang_is_blamed_on_the_lost_card_and_never_on_the_software_device() -> std::io::Result<()> {
        let present = [0x02, 0x10, 0x0f, 0x74];
        let root = sysfs(&[
            ("renderD128", "0000:04:00.0", [0xff; 4], "active"),
            ("renderD129", "0000:05:00.0", present, "active"),
        ])?;
        let drm = root.path().join("drm");
        let vgem = root.path().join("vgem");
        std::fs::create_dir(&vgem)?;
        std::fs::create_dir(drm.join("renderD130"))?;
        std::os::unix::fs::symlink(&vgem, drm.join("renderD130/device"))?;
        let blamed = |nodes: &[&str]| {
            let open: BTreeSet<PathBuf> = nodes
                .iter()
                .map(|node| Path::new("/dev/dri").join(node))
                .collect();
            suspects_in(&drm, &open)
                .iter()
                .filter_map(|node| Some(node.file_name()?.to_string_lossy().into_owned()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            blamed(&["renderD128", "renderD129", "renderD130"]),
            ["renderD128"]
        );
        assert_eq!(blamed(&["renderD129", "renderD130"]), ["renderD129"]);
        assert!(blamed(&["renderD130"]).is_empty());
        Ok(())
    }

    #[test]
    fn the_warning_says_what_draws_the_session_instead() {
        let hidden = Hidden(BTreeMap::from([(
            PathBuf::from("/nonexistent/0000:04:00.0"),
            "it no longer answers on the PCI bus".to_owned(),
        )]));
        let software = hidden.warning(&[]).unwrap_or_default();
        assert!(
            software.contains("0000:04:00.0: it no longer answers on the PCI bus")
                && software.contains("No other card is left, so KWin composites without OpenGL")
                && software.contains("sudo modprobe vgem"),
            "{software}"
        );
        let other = hidden
            .warning(&[PathBuf::from("/dev/dri/renderD129")])
            .unwrap_or_default();
        assert!(
            other.contains("Another graphics card draws this session"),
            "{other}"
        );
        assert_eq!(Hidden(BTreeMap::new()).warning(&[]), None);
    }
}
