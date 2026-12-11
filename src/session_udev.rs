//! udev events for a session's programs (#1025).
//!
//! A browser lists the devices in sysfs once, when it first needs them, and
//! from then on learns of one that comes or goes from udev's events alone. A
//! session gets none of the host's: the kernel and udevd send them in the
//! host's network namespace, and the session has its own. So a key switched on
//! while a page waited for it was in the session's /dev and stayed unknown to
//! the browser until it restarted.
//!
//! A watcher (`session_dev`) therefore announces what it changes. An event is
//! a netlink message to the group udevd sends to, in the session's network
//! namespace, which takes `CAP_NET_ADMIN` in the user namespace that owns it.
//! That namespace is one this user made (pasta's, or the namespace holder's),
//! so a process of this user on the host may enter it with every capability
//! there: the sender, a process of its own because entering a user namespace
//! takes a single-threaded one. libudev (sd-device) checks three things before
//! it hands an event on:
//!
//! - It subscribes to udevd's group only where /run/udev/control exists, so a
//!   session has a file at that name (`bwrap_args`). Nothing answers on it.
//! - The sender is root or the program's own user, which the sender is.
//! - The message has udevd's private header or the kernel's uevent format.
//!   The events sent here have the kernel's, which is stable.

use std::os::fd::AsRawFd;

use nix::sys::socket::{
    AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType, sendto, socket,
};

use crate::session_dev::{binder_pid, namespace_owner};

/// Server flag: send udev events in a session.
pub const SEND_FLAG: &str = "--session-udev-events";
/// The file by which libudev tells that udevd runs.
const CONTROL: &str = "/run/udev/control";
/// The netlink multicast group of udevd's events, as a mask: group 2.
const UDEV_GROUP: u32 = 1 << 1;
/// The kernel's number of the last event it sent on the host.
const SEQUENCE: &str = "/sys/kernel/uevent_seqnum";

/// What an event says of a device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Its directory in sysfs, without `/sys`.
    pub path: String,
    pub subsystem: &'static str,
    /// Its name in /dev.
    pub name: String,
    pub major: u64,
    pub minor: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Add,
    Remove,
}

/// bwrap arguments that let the session's programs listen for udev events;
/// they follow the ones that make its /run.
pub const fn bwrap_args() -> [&'static str; 3] {
    ["--ro-bind", "/dev/null", CONTROL]
}

/// The kernel's uevent for `device`, a line per string: `add@PATH`, then a
/// `KEY=VALUE` per property. libudev refuses one without a sequence number.
fn uevent(action: Action, device: &Device, sequence: u64) -> String {
    let action = match action {
        Action::Add => "add",
        Action::Remove => "remove",
    };
    let Device {
        path,
        subsystem,
        name,
        major,
        minor,
    } = device;
    format!(
        "{action}@{path}\nACTION={action}\nDEVPATH={path}\nSUBSYSTEM={subsystem}\n\
         MAJOR={major}\nMINOR={minor}\nDEVNAME={name}\nSEQNUM={sequence}\n"
    )
}

/// Tell the programs of the session whose bwrap child is `pid` of `events`, in
/// order; false when the sender failed, with the reason on stderr.
pub fn announce(pid: u32, events: &[(Action, Device)]) -> bool {
    let sequence = std::fs::read_to_string(SEQUENCE)
        .ok()
        .and_then(|number| number.trim().parse().ok())
        .unwrap_or(1);
    let status = std::process::Command::new("/proc/self/exe")
        .arg(SEND_FLAG)
        .arg(pid.to_string())
        .args(
            events
                .iter()
                .map(|(action, device)| uevent(*action, device, sequence)),
        )
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .status();
    match status {
        Ok(status) => status.success(),
        Err(error) => {
            eprintln!("start {SEND_FLAG}: {error}");
            false
        }
    }
}

/// `--session-udev-events PID EVENT...`: send each EVENT, as `uevent` writes
/// it, to the programs that listen for udev's in the network namespace of PID.
/// It must run before the process has a second thread: a user namespace can
/// only be entered by a single-threaded process.
pub fn run_sender(mut arguments: impl Iterator<Item = String>) -> std::io::Result<()> {
    use nix::sched::{CloneFlags, setns};
    let pid = binder_pid(SEND_FLAG, &mut arguments)?;
    // While it is in the session, no session process may read this one.
    nix::sys::prctl::set_dumpable(false)?;
    let namespace = std::fs::File::open(format!("/proc/{pid}/ns/net"))?;
    setns(&namespace_owner(&namespace)?, CloneFlags::CLONE_NEWUSER)?;
    setns(&namespace, CloneFlags::CLONE_NEWNET)?;
    let socket = socket(
        AddressFamily::Netlink,
        SockType::Raw,
        SockFlag::SOCK_CLOEXEC,
        SockProtocol::NetlinkKObjectUEvent,
    )?;
    for event in arguments {
        sendto(
            socket.as_raw_fd(),
            event.replace('\n', "\0").as_bytes(),
            &NetlinkAddr::new(0, UDEV_GROUP),
            MsgFlags::empty(),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Action, Device, uevent};

    #[test]
    fn an_event_has_what_libudev_requires() {
        let path =
            "/devices/platform/dummy_hcd.0/usb9/9-1/9-1:1.0/0003:1209:0001.0057/hidraw/hidraw6";
        let device = Device {
            path: path.to_owned(),
            subsystem: "hidraw",
            name: "hidraw6".to_owned(),
            major: 243,
            minor: 6,
        };
        assert_eq!(
            uevent(Action::Add, &device, 9),
            format!(
                "add@{path}\nACTION=add\nDEVPATH={path}\nSUBSYSTEM=hidraw\n\
                 MAJOR=243\nMINOR=6\nDEVNAME=hidraw6\nSEQNUM=9\n"
            )
        );
        assert!(uevent(Action::Remove, &device, 9).starts_with("remove@/devices/"));
    }
}
