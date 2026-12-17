//! Host device nodes in a session's /dev, kept in step with the host's: the
//! serial devices (`serial_devices`, #981) and the FIDO security keys
//! (`security_keys`, #1025).
//!
//! A session's /dev is bwrap's own (`--dev`): null, zero, the pty multiplexer,
//! and the nodes kwin-mcp binds. A shown node is the host's inode, so its
//! owner, mode and ACL are the host's. bwrap binds the nodes present when the
//! session starts. A device plugged in later, or one that comes back as a new
//! node, reaches the session through a watcher, a host process per session and
//! device set like the loopback forwarder: it watches the host directories the
//! set depends on with inotify, compares what the session has at each name
//! with what the host has there through /proc/PID/root, where a shown node has
//! the host's inode, hands each difference to the set's binder, and then lets
//! the set tell the session's programs (`session_udev`).
//!
//! A binder attaches host nodes in the session's mount namespace, where the
//! host's /dev cannot be reached and a bind needs its source in the namespace
//! it is made in. The session's mount namespace belongs to the user namespace
//! bwrap made, which descends from one this user made (pasta's, or the
//! namespace holder's), so a process of this user on the host may enter it
//! with every capability there. The binder enters it, makes a copy of the
//! host's mount namespace owned by it, clones each node from that copy with
//! `open_tree(OPEN_TREE_CLONE)` into a detached mount its descriptor keeps,
//! enters the session's mount namespace and attaches each one with
//! `move_mount`. A node the host removes is unmounted lazily, so a program that
//! has it open keeps its descriptor, and its mount point is deleted. Entering a
//! user namespace takes a single-threaded process, so the binder is a process of
//! its own, started before any runtime.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::sys::inotify::{AddWatchFlags, Inotify};

pub const HOST_DEV: &str = "/dev";

/// How often a watcher checks that its session is still there.
const POLL: Duration = Duration::from_secs(1);
/// Delays before a failed comparison or bind is tried again, doubling.
const RETRY_FIRST: Duration = Duration::from_millis(500);
const RETRY_LAST: Duration = Duration::from_secs(30);
/// Mounts stacked on one name that `clear` takes off before it gives up.
const STACKED_MOUNTS: usize = 8;

/// linux/nsfs.h: the user namespace that owns a namespace, as a new descriptor.
const NS_GET_USERNS: libc::Ioctl = 0xb701;
/// linux/mount.h
const OPEN_TREE_CLONE: libc::c_uint = 1;
const OPEN_TREE_CLOEXEC: libc::c_uint = libc::O_CLOEXEC.unsigned_abs();
const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 0x4;
const MOUNT_ATTR_RDONLY: u64 = 0x1;

/// linux/mount.h `struct mount_attr`, for mount_setattr.
#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

/// A name's file: a bind shows the host's inode, so the same pair in the
/// session means the session shows this node.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Node {
    pub dev: u64,
    pub ino: u64,
}

impl Node {
    pub fn of(metadata: &std::fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
}

pub fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message.into())
}

/// The PID a process mode takes as its first argument; `what` says whose.
fn pid_argument(
    flag: &str,
    what: &str,
    arguments: &mut impl Iterator<Item = String>,
) -> std::io::Result<u32> {
    arguments
        .next()
        .and_then(|pid| pid.parse().ok())
        .ok_or_else(|| invalid(format!("{flag} needs the PID of {what}")))
}

/// A watcher's first argument.
pub fn watcher_pid(
    flag: &str,
    arguments: &mut impl Iterator<Item = String>,
) -> std::io::Result<u32> {
    pid_argument(flag, "the session's top process", arguments)
}

/// The first argument of a process that enters the session.
pub fn binder_pid(
    flag: &str,
    arguments: &mut impl Iterator<Item = String>,
) -> std::io::Result<u32> {
    pid_argument(flag, "bwrap's child", arguments)
}

/// A device set a watcher keeps the session showing.
pub trait DeviceSet {
    /// The set's watcher: `FLAG TOP_PID ...`.
    const WATCH_FLAG: &'static str;
    /// The set's binder: `FLAG PID [+NAME|-NAME]...` (`run_binder`).
    const BIND_FLAG: &'static str;
    /// Whether the set may have a device of this name.
    fn valid_name(name: &str) -> bool;
    /// The set's devices on the host now, by name.
    fn host(&self) -> BTreeMap<String, Node>;
    /// Tell the programs of the session, whose bwrap child is `pid` and whose
    /// /dev has `in_session` at each name, what changed there since the last
    /// call; false to be called again soon.
    fn announce(&mut self, _pid: u32, _in_session: &dyn Fn(&str) -> Option<Node>) -> bool {
        true
    }
}

/// The binder's arguments that make the session, which has shown `shown`, show
/// `host`: `+NAME` for a name whose session node is not the host's, `-NAME` for
/// one the session shows that the host no longer has. A name gone from both is
/// forgotten.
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

/// bwrap's child in the session, two levels below the top process (pasta, or
/// the namespace holder, whose other child, pasta, has none).
fn session_process(top: u32) -> Option<u32> {
    let top = i32::try_from(top).ok()?;
    let parents: Vec<(i32, i32)> = procfs::process::all_processes()
        .ok()?
        .flatten()
        .filter_map(|process| Some((process.pid, process.stat().ok()?.ppid)))
        .collect();
    let children = |parent: i32| {
        parents
            .iter()
            .filter(move |(_, ppid)| *ppid == parent)
            .map(|(pid, _)| *pid)
    };
    children(top)
        .flat_map(children)
        .min()
        .and_then(|pid| u32::try_from(pid).ok())
}

/// Wait up to `timeout` for a change in a watched directory; true when there
/// was one.
fn wait_for_change(inotify: &Inotify, timeout: Duration) -> std::io::Result<bool> {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    let mut descriptors = [PollFd::new(inotify.as_fd(), PollFlags::POLLIN)];
    let timeout = PollTimeout::try_from(timeout).unwrap_or(PollTimeout::MAX);
    match poll(&mut descriptors, timeout) {
        Ok(0) | Err(nix::errno::Errno::EINTR) => Ok(false),
        Ok(_) => {
            drain(inotify);
            Ok(true)
        }
        Err(error) => Err(error.into()),
    }
}

fn drain(inotify: &Inotify) {
    while inotify.read_events().is_ok_and(|events| !events.is_empty()) {}
}

/// Run the binder `flag` in the session of `pid`; the changes it reports done.
fn bind(flag: &str, pid: u32, changes: &[String]) -> BTreeSet<String> {
    let output = std::process::Command::new("/proc/self/exe")
        .arg(flag)
        .arg(pid.to_string())
        .args(changes)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .output();
    match output {
        Ok(output) => String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect(),
        Err(error) => {
            eprintln!("start {flag}: {error}");
            BTreeSet::new()
        }
    }
}

/// Keep the session below `top`, which shows the devices named `shown`,
/// showing `set` until it ends. `watches` are the host directories whose
/// changes may change the set, each with the events that do; one that does not
/// exist is left out. After a change the watcher waits `settle` for the rest of
/// a burst.
pub fn watch<S: DeviceSet>(
    top: u32,
    watches: &[(&str, AddWatchFlags)],
    settle: Duration,
    mut shown: BTreeSet<String>,
    mut set: S,
) -> std::io::Result<()> {
    use nix::sys::inotify::InitFlags;
    let flag = S::WATCH_FLAG;
    shown.retain(|name| S::valid_name(name));
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)?;
    for (path, mask) in watches {
        match inotify.add_watch(*path, *mask) {
            Ok(_) => {}
            Err(nix::errno::Errno::ENOENT) => eprintln!("{flag}: {path} does not exist"),
            Err(error) => return Err(error.into()),
        }
    }
    let host_dev = std::fs::metadata(HOST_DEV)?.dev();
    let alive = |pid: u32| Path::new(&format!("/proc/{pid}")).exists();
    let mut session: Option<u32> = None;
    // Compare at once: the host may have changed since bwrap's arguments.
    let mut due = Some(Instant::now());
    let mut retry = RETRY_FIRST;
    loop {
        if !alive(top) || session.is_some_and(|pid| !alive(pid)) {
            return Ok(());
        }
        if wait_for_change(&inotify, POLL)? {
            std::thread::sleep(settle);
            drain(&inotify);
            due = Some(Instant::now());
            retry = RETRY_FIRST;
        }
        if due.is_none_or(|at| Instant::now() < at) {
            continue;
        }
        let ready = session.or_else(|| session_process(top)).filter(|pid| {
            // Until bwrap has made the session's /dev, this is the host's.
            std::fs::metadata(format!("/proc/{pid}/root{HOST_DEV}"))
                .is_ok_and(|metadata| metadata.dev() != host_dev)
        });
        let Some(pid) = ready else {
            due = Some(Instant::now() + retry);
            retry = (retry * 2).min(RETRY_LAST);
            continue;
        };
        session = Some(pid);
        let session_dev = PathBuf::from(format!("/proc/{pid}/root{HOST_DEV}"));
        let in_session = |name: &str| {
            std::fs::symlink_metadata(session_dev.join(name))
                .ok()
                .map(|metadata| Node::of(&metadata))
        };
        let wanted = changes(&set.host(), &in_session, &mut shown);
        let done = if wanted.is_empty() {
            BTreeSet::new()
        } else {
            bind(S::BIND_FLAG, pid, &wanted)
        };
        shown.extend(
            done.iter()
                .filter_map(|change| change.strip_prefix('+'))
                .map(str::to_owned),
        );
        let announced = set.announce(pid, &in_session);
        if announced && wanted.iter().all(|change| done.contains(change)) {
            due = None;
            retry = RETRY_FIRST;
        } else {
            due = Some(Instant::now() + retry);
            retry = (retry * 2).min(RETRY_LAST);
        }
    }
}

/// Open `path` as a directory handle that only names it (O_PATH).
fn directory_handle(path: &str) -> std::io::Result<OwnedFd> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open(path)
        .map(OwnedFd::from)
}

fn node_of_descriptor(descriptor: OwnedFd) -> std::io::Result<(OwnedFd, Node)> {
    let file = std::fs::File::from(descriptor);
    let node = file.metadata().map(|metadata| Node::of(&metadata));
    let descriptor = OwnedFd::from(file);
    Ok((descriptor, node?))
}

/// The user namespace that owns `namespace`.
pub fn namespace_owner(namespace: &std::fs::File) -> std::io::Result<OwnedFd> {
    // SAFETY: NS_GET_USERNS reads no argument and returns a new descriptor.
    let descriptor = unsafe { libc::ioctl(namespace.as_raw_fd(), NS_GET_USERNS) };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

/// A host node for a binder to show in the session.
struct Show {
    /// Its name in the host's /dev and the session's.
    name: String,
    /// The host's node there when the change was checked.
    node: Node,
    /// A directory of udev links, shown read-only, rather than a device.
    links: bool,
}

/// A detached mount of the host's node, cloned from this process's mount
/// namespace, when it is still `show`'s.
fn clone_node(show: &Show) -> std::io::Result<OwnedFd> {
    let path = CString::new(format!("{HOST_DEV}/{}", show.name)).map_err(std::io::Error::other)?;
    // SAFETY: the path is a NUL-terminated string that outlives the call.
    let descriptor = unsafe {
        libc::syscall(
            libc::SYS_open_tree,
            libc::c_long::from(libc::AT_FDCWD),
            path.as_ptr(),
            libc::c_long::from(OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC),
        )
    };
    let descriptor = i32::try_from(descriptor).map_err(std::io::Error::other)?;
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: open_tree returned a new descriptor that nothing else owns.
    let tree = unsafe { OwnedFd::from_raw_fd(descriptor) };
    let (tree, cloned) = node_of_descriptor(tree)?;
    if cloned != show.node {
        return Err(std::io::Error::other("the host replaced it meanwhile"));
    }
    if show.links {
        read_only(&tree);
    }
    Ok(tree)
}

/// Make a detached mount read-only, as bwrap's --ro-bind does. Best effort:
/// nobody in the session may write to the host's link directories either way.
fn read_only(tree: &OwnedFd) {
    let attributes = MountAttr {
        attr_set: MOUNT_ATTR_RDONLY,
        attr_clr: 0,
        propagation: 0,
        userns_fd: 0,
    };
    // SAFETY: the empty path and the attributes outlive the call, and the
    // size passed is that of the structure.
    let _ = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            libc::c_long::from(tree.as_raw_fd()),
            c"".as_ptr(),
            libc::c_long::from(libc::AT_EMPTY_PATH),
            std::ptr::from_ref(&attributes),
            std::mem::size_of::<MountAttr>(),
        )
    };
}

/// What the current directory has at `name`.
fn current(name: &str) -> Option<Node> {
    std::fs::symlink_metadata(name)
        .ok()
        .map(|metadata| Node::of(&metadata))
}

fn unmount(name: &str) -> std::io::Result<()> {
    let path = CString::new(name).map_err(std::io::Error::other)?;
    // SAFETY: the path is a NUL-terminated string that outlives the call.
    if unsafe { libc::umount2(path.as_ptr(), libc::MNT_DETACH | libc::UMOUNT_NOFOLLOW) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Remove what the current directory (the session's /dev) has at `name`:
/// unmount it, lazily so a program that has the device open keeps it, and
/// delete the mount point under it.
fn clear(name: &str) -> std::io::Result<()> {
    let own = std::fs::symlink_metadata(".")?.dev();
    for _ in 0..STACKED_MOUNTS {
        match std::fs::symlink_metadata(name) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
            // Another file system's inode here is a mount.
            Ok(metadata) if metadata.dev() != own => unmount(name)?,
            Ok(metadata) if metadata.is_dir() => return std::fs::remove_dir(name),
            Ok(_) => return std::fs::remove_file(name),
        }
    }
    Err(std::io::Error::other("still mounted after unmounting"))
}

/// Attach `tree`, a clone of `show`'s node, at its name in the current
/// directory.
fn attach(show: &Show, tree: &OwnedFd) -> std::io::Result<()> {
    let name = show.name.as_str();
    if current(name) == Some(show.node) {
        return Ok(());
    }
    clear(name)?;
    if show.links {
        std::fs::DirBuilder::new().mode(0o755).create(name)?;
    } else {
        // A device node is mounted on a file.
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(name)?;
    }
    let target = CString::new(name).map_err(std::io::Error::other)?;
    // SAFETY: both paths are NUL-terminated strings that outlive the call. The
    // target is not followed if it is a symlink: MOVE_MOUNT_T_SYMLINKS is unset.
    let moved = unsafe {
        libc::syscall(
            libc::SYS_move_mount,
            libc::c_long::from(tree.as_raw_fd()),
            c"".as_ptr(),
            libc::c_long::from(libc::AT_FDCWD),
            target.as_ptr(),
            libc::c_long::from(MOVE_MOUNT_F_EMPTY_PATH),
        )
    };
    if moved != 0 {
        let error = std::io::Error::last_os_error();
        let _ = clear(name);
        return Err(error);
    }
    Ok(())
}

/// `FLAG PID [+NAME|-NAME]...`: show (`+`) or remove (`-`) devices of `set`, as
/// the host has them now, in the session whose bwrap child is PID, and print
/// each change made. It must run before the process has a second thread: a user
/// namespace can only be entered by a single-threaded process.
pub fn run_binder<S: DeviceSet>(
    set: &S,
    mut arguments: impl Iterator<Item = String>,
) -> std::io::Result<()> {
    let flag = S::BIND_FLAG;
    let pid = binder_pid(flag, &mut arguments)?;
    let host = set.host();
    let (mut shows, mut removes) = (Vec::new(), Vec::new());
    for change in arguments {
        let (sign, name) = change
            .split_at_checked(1)
            .filter(|(sign, name)| matches!(*sign, "+" | "-") && S::valid_name(name))
            .ok_or_else(|| {
                invalid(format!(
                    "{flag}: {change} is not +NAME or -NAME with a device name of the set"
                ))
            })?;
        if sign == "-" {
            removes.push(name.to_owned());
            continue;
        }
        match host.get(name) {
            Some(node) => shows.push(Show {
                name: name.to_owned(),
                node: *node,
                links: Path::new(HOST_DEV).join(name).is_dir(),
            }),
            None => eprintln!("{flag}: {change}: the host has no such device"),
        }
    }
    apply(flag, pid, &removes, shows)
}

/// Enter the session whose bwrap child is `pid`, remove each name in
/// `removes` from its /dev and show `shows` there; print each change made.
fn apply(flag: &str, pid: u32, removes: &[String], shows: Vec<Show>) -> std::io::Result<()> {
    use nix::sched::{CloneFlags, setns, unshare};
    // While it is in the session, no session process may read this one.
    nix::sys::prctl::set_dumpable(false)?;
    let host_dev = std::fs::metadata(HOST_DEV)?.dev();
    let namespace = std::fs::File::open(format!("/proc/{pid}/ns/mnt"))?;
    // The session's /dev, held before entering: everything below is relative
    // to it, and the namespace's root need not be the session's.
    let session_dev = directory_handle(&format!("/proc/{pid}/root{HOST_DEV}"))?;
    let (session_dev, session_dev_node) = node_of_descriptor(session_dev)?;
    if session_dev_node.dev == host_dev {
        return Err(std::io::Error::other(
            "the session's /dev is not set up yet",
        ));
    }
    let owner = namespace_owner(&namespace)?;
    setns(&owner, CloneFlags::CLONE_NEWUSER)?;
    // A copy of the host's mount namespace that the session's user namespace
    // owns, so that its nodes may be cloned.
    unshare(CloneFlags::CLONE_NEWNS)?;
    let mut trees = Vec::new();
    for show in shows {
        match clone_node(&show) {
            Ok(tree) => trees.push((show, tree)),
            Err(error) => eprintln!("{flag}: +{}: {error}", show.name),
        }
    }
    setns(&namespace, CloneFlags::CLONE_NEWNS)?;
    // SAFETY: fchdir reads the descriptor, which stays open for the call.
    if unsafe { libc::fchdir(session_dev.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut done = std::io::stdout().lock();
    for name in removes {
        match clear(name) {
            Ok(()) => writeln!(done, "-{name}")?,
            Err(error) => eprintln!("{flag}: -{name}: {error}"),
        }
    }
    for (show, tree) in trees {
        match attach(&show, &tree) {
            Ok(()) => writeln!(done, "+{}", show.name)?,
            Err(error) => eprintln!("{flag}: +{}: {error}", show.name),
        }
    }
    done.flush()
}

#[cfg(test)]
mod tests {
    use super::{Node, changes};
    use std::collections::{BTreeMap, BTreeSet};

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
