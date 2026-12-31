//! A process of the lending machine whose files are those of the home machine.
//!
//! `kwin-mcp --enter-home` starts with this machine's files, makes a user and
//! a mount namespace of its own, mounts the home machine's files over it and
//! puts into them what has to be this machine's: devices, processes, the
//! kernel's settings, runtime directory and temporary files. Then it becomes
//! the program it was asked to start, which so finds every file, program and
//! setting where it is at home.

use anyhow::Context;
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sched::CloneFlags;
use nix::sys::socket::{ControlMessage, ControlMessageOwned, MsgFlags, UnixAddr, recvmsg, sendmsg};
use serde::{Deserialize, Serialize};
use std::io::{IoSlice, IoSliceMut, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};

pub const FLAG: &str = "--enter-home";

/// What this machine gives: the rest is the home machine's. Its /tmp is one of
/// the program's own ([`Program::temporary`]).
const OWN: &[&str] = &["dev", "proc", "sys", "run", "var/tmp"];
const DEVICE: &str = "/dev/fuse";

/// What the process is asked to become.
#[derive(Debug, Serialize, Deserialize)]
pub struct Program {
    pub path: PathBuf,
    pub arguments: Vec<String>,
    /// The whole environment, as bytes that need not be UTF-8.
    pub environment: Vec<(Vec<u8>, Vec<u8>)>,
    pub directory: PathBuf,
    /// The home machine's name, and the numbers its user has there.
    pub host_name: String,
    pub uid: u32,
    pub gid: u32,
    /// Where the files are mounted first; an empty directory of this machine.
    pub place: PathBuf,
    /// The directory of this machine that becomes /tmp.
    pub temporary: PathBuf,
}

/// Sends `descriptor` over `socket`.
fn send_descriptor(socket: &UnixStream, descriptor: RawFd) -> anyhow::Result<()> {
    let descriptors = [descriptor];
    sendmsg::<UnixAddr>(
        socket.as_raw_fd(),
        &[IoSlice::new(b"f")],
        &[ControlMessage::ScmRights(&descriptors)],
        MsgFlags::empty(),
        None,
    )?;
    Ok(())
}

pub fn receive_descriptor(socket: &UnixStream) -> anyhow::Result<OwnedFd> {
    let mut byte = [0];
    let mut parts = [IoSliceMut::new(&mut byte)];
    let mut space = nix::cmsg_space!([RawFd; 1]);
    let message = recvmsg::<UnixAddr>(
        socket.as_raw_fd(),
        &mut parts,
        Some(&mut space),
        MsgFlags::MSG_CMSG_CLOEXEC,
    )?;
    for control in message.cmsgs()? {
        if let ControlMessageOwned::ScmRights(descriptors) = control
            && let Some(descriptor) = descriptors.first()
        {
            // SAFETY: the kernel made this descriptor for the message just read.
            return Ok(unsafe { OwnedFd::from_raw_fd(*descriptor) });
        }
    }
    anyhow::bail!(
        "the process that enters the home machine's files ended before it had mounted them"
    )
}

fn write(path: &str, text: &str) -> anyhow::Result<()> {
    std::fs::write(path, text).with_context(|| format!("write {path}"))
}

/// The `--enter-home FD` process: FD is a socket to the process that serves
/// the files, which gets the FUSE device over it.
pub fn run(descriptor: RawFd) -> anyhow::Result<()> {
    // SAFETY: the parent passed this descriptor for this process alone.
    let mut socket = unsafe { UnixStream::from_raw_fd(descriptor) };
    let mut length = [0; 4];
    socket.read_exact(&mut length)?;
    let mut text = vec![0; usize::try_from(u32::from_le_bytes(length))?];
    socket.read_exact(&mut text)?;
    let program: Program = serde_json::from_slice(&text)?;

    let (uid, gid) = (nix::unistd::geteuid(), nix::unistd::getegid());
    nix::sched::unshare(
        CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWUTS,
    )
    .context(
        "make a user namespace (kernel.unprivileged_userns_clone, user.max_user_namespaces)",
    )?;
    write("/proc/self/setgroups", "deny")?;
    write("/proc/self/uid_map", &format!("{} {uid} 1\n", program.uid))?;
    write("/proc/self/gid_map", &format!("{} {gid} 1\n", program.gid))?;
    nix::unistd::sethostname(&program.host_name).context("take the home machine's name")?;
    mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_SLAVE,
        None::<&str>,
    )
    .context("detach the mounts from this machine's")?;

    let device = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(DEVICE)
        .with_context(|| format!("open {DEVICE}"))?;
    let place = &program.place;
    let options = format!(
        "fd={},rootmode=40000,user_id={},group_id={},default_permissions,allow_other,max_read=1048576",
        device.as_raw_fd(),
        program.uid,
        program.gid
    );
    mount(
        Some(program.host_name.as_str()),
        place,
        Some("fuse.kwin-mcp-home"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some(options.as_str()),
    )
    .context("mount the home machine's files")?;
    send_descriptor(&socket, device.as_raw_fd())?;
    drop(device);
    // The files are served from here on.
    socket.read_exact(&mut [0])?;

    let own = OWN
        .iter()
        .map(|name| (Path::new("/").join(name), place.join(name)));
    for (own, there) in own.chain([(program.temporary.clone(), place.join("tmp"))]) {
        mount(
            Some(&own),
            &there,
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_REC,
            None::<&str>,
        )
        .with_context(|| {
            format!(
                "put this machine's {} into the home machine's files",
                own.display()
            )
        })?;
    }
    std::env::set_current_dir(place)?;
    nix::unistd::pivot_root(".", ".").context("make the home machine's files the root")?;
    umount2(".", MntFlags::MNT_DETACH).context("leave this machine's files")?;
    std::env::set_current_dir("/")?;
    socket.write_all(b"e")?;
    drop(socket);

    use std::os::unix::ffi::OsStrExt;
    let text = |bytes: &[u8]| std::ffi::OsStr::from_bytes(bytes).to_owned();
    let directory = if program.directory.is_dir() {
        program.directory.as_path()
    } else {
        Path::new("/")
    };
    let error = std::process::Command::new(&program.path)
        .args(&program.arguments)
        .env_clear()
        .envs(
            program
                .environment
                .iter()
                .map(|(name, value)| (text(name), text(value))),
        )
        .current_dir(directory)
        .exec();
    Err(error).with_context(|| format!("start {}", program.path.display()))
}
