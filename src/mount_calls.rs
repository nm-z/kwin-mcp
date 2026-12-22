//! The mount calls of linux/mount.h that libc has no functions for. A mount is
//! copied into a descriptor, gets its flags there and is attached to what a
//! second descriptor names, so nothing is looked up by a path in between.

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// linux/mount.h
const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 0x4;
const MOVE_MOUNT_T_EMPTY_PATH: libc::c_uint = 0x40;

/// A copy of what `path` leads to, as a mount that only the returned descriptor
/// holds. With `whole` the mounts below it are copied as well.
pub fn detached(path: &Path, whole: bool) -> std::io::Result<OwnedFd> {
    let path = CString::new(path.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    let mut flags = libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC;
    if whole {
        flags |= libc::AT_RECURSIVE.unsigned_abs();
    }
    // SAFETY: the path is a NUL-terminated string that outlives the call.
    let descriptor = unsafe {
        libc::syscall(
            libc::SYS_open_tree,
            libc::c_long::from(libc::AT_FDCWD),
            path.as_ptr(),
            libc::c_long::from(flags),
        )
    };
    let descriptor = i32::try_from(descriptor).map_err(std::io::Error::other)?;
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: open_tree returned a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

/// Adds `flags` (MOUNT_ATTR_*) to a detached mount and to the mounts below it.
pub fn restrict(tree: &OwnedFd, flags: u64) -> std::io::Result<()> {
    let attributes = libc::mount_attr {
        attr_set: flags,
        attr_clr: 0,
        propagation: 0,
        userns_fd: 0,
    };
    // SAFETY: the empty path and the attributes outlive the call, and the
    // size passed is that of the structure.
    let changed = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            libc::c_long::from(tree.as_raw_fd()),
            c"".as_ptr(),
            libc::c_long::from(libc::AT_EMPTY_PATH | libc::AT_RECURSIVE),
            std::ptr::from_ref(&attributes),
            std::mem::size_of::<libc::mount_attr>(),
        )
    };
    if changed != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// A descriptor that only names what is at `path`, a symlink included.
pub fn handle(path: &Path) -> std::io::Result<OwnedFd> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)
        .map(OwnedFd::from)
}

/// Mounts a detached tree on what `target` names. The error is NotFound when
/// one of the two has been removed.
pub fn attach(tree: &OwnedFd, target: &OwnedFd) -> std::io::Result<()> {
    // SAFETY: both paths are empty strings that outlive the call, and both
    // descriptors stay open for it.
    let moved = unsafe {
        libc::syscall(
            libc::SYS_move_mount,
            libc::c_long::from(tree.as_raw_fd()),
            c"".as_ptr(),
            libc::c_long::from(target.as_raw_fd()),
            c"".as_ptr(),
            libc::c_long::from(MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH),
        )
    };
    if moved != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
