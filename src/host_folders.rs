//! The host's folders in a session, taken hold of just before bwrap runs.
//!
//! A session shows folders that belong to other programs: the host's root, the
//! lower layers of its HOME overlay, the folders of live databases, those shared
//! with `host_write_paths`, and the sockets and folders that `host_sockets` names.
//! Every other socket in them (see `host_sockets`) is covered by a mask, a mount of
//! /dev/null or of an empty directory. The server decides on all of it seconds
//! before bwrap runs, and on a loaded host a minute before. The other programs go
//! on meanwhile, and bwrap ends when a folder or an entry it was told of is gone:
//! `Can't find source path` for a folder (#1102), and for the mask of an entry
//! `Can't create file: Read-only file system`, because it would have to make
//! the missing entry in a folder that is mounted read-only (#1108).
//!
//! So bwrap is told of no such path. `kwin-mcp --hold-host-folders` runs in its
//! place, takes the folders as they are at that moment, leaves out what is
//! gone, and then executes bwrap. It holds them in a tmpfs, the stage, mounted
//! on a directory of the session in a mount namespace of its own:
//!
//! - a folder the host has removed is an empty directory there. Three kinds may
//!   not be missed, and a start without them fails: HOME, whose overlay would
//!   show an empty HOME, a folder of `host_write_paths`, and a named socket;
//! - an entry that is gone gets no mask, and every entry that is there gets one.
//!
//! From then on until bwrap has bound them, a few milliseconds, the host may
//! still remove something. The kernel drops the mask of a removed entry with the
//! entry. A removed folder can still be the lower layer of an overlay: a session
//! writes there and opens files by name, but the kernel lists no such folder
//! (getdents64 gives ENOENT, which `ls` shows as an empty one), as for a lower
//! folder that the host removes later. It can no longer be mounted by its own
//! path, but it is copied with the mounts around it, so bwrap binds the directory
//! of the stage that holds the sockets, and the one of databases, and not each
//! folder. Only a folder of `host_write_paths` and a mount below HOME with a mask
//! in it have to be bound alone, and bwrap ends when one of them is removed in that
//! time.
//!
//! bwrap also sets its flags on each mount below a bind, by path, and ends when
//! one is gone by then. It passes over mounts that have the flags already, and
//! these have them.
//!
//! The host's root is taken before the stage is mounted, and bwrap binds that
//! copy and not `/`: the mounts of the stage would otherwise be in the session a
//! second time, one for each folder of a HOME with mounts below it (#1094), and
//! would show there what the session hides.
//!
//! The process keeps its PID when it becomes bwrap, so the session's process
//! tree is the one it has without this step.

use anyhow::Context;
use nix::errno::Errno;
use nix::fcntl::{OFlag, OpenHow, ResolveFlag, openat2};
use nix::mount::{MsFlags, mount};
use std::ffi::OsString;
use std::io::ErrorKind;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::mount_calls;

/// First argument that makes this binary hold host folders:
/// `kwin-mcp --hold-host-folders STAGE [FOLDER]... -- COMMAND...`, each folder
/// being `--layer|--shown|--shared|--socket SOURCE PLACE [--same-as PATH] [--mask ENTRY]...`.
pub const FLAG: &str = "--hold-host-folders";
const MASK: &str = "--mask";
const SAME_AS: &str = "--same-as";

/// The session's directory on which the stage is mounted.
pub const STAGE: &str = "host-folders";
/// Where the stage holds the host's root, without the stage in it.
pub const ROOT: &str = "root";
/// Where the stage holds the lower layers of overlays, by their number.
pub const LAYERS: &str = "layers";
/// The mounts below HOME that a session shows with a mask in them.
pub const MOUNTS: &str = "mounts";
/// The folders of `host_write_paths`.
pub const SHARED: &str = "shared";
/// The folders of live databases, which bwrap binds together.
pub const DATABASES: &str = "databases";
/// The folders of host sockets, which bwrap binds together.
pub const SOCKETS: &str = "sockets";
/// The empty directory that covers a directory.
const EMPTY: &str = "empty";

/// The place of the folder with this number below `root`, relative to the stage.
pub fn place(root: &str, index: usize) -> PathBuf {
    Path::new(root).join(index.to_string())
}

/// What a session gets of a host folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The lower layer of an overlay: the folder without the mounts below it,
    /// which the kernel refuses in a layer.
    Layer,
    /// The folder and the mounts below it, read-only.
    Shown,
    /// The folder and the mounts below it, writable.
    Shared,
    /// One socket, without what lies beside it.
    Socket,
}

impl Kind {
    const ALL: [Self; 4] = [Self::Layer, Self::Shown, Self::Shared, Self::Socket];

    fn option(self) -> &'static str {
        match self {
            Self::Layer => "--layer",
            Self::Shown => "--shown",
            Self::Shared => "--shared",
            Self::Socket => "--socket",
        }
    }
}

/// A host folder, or a socket, and its place in the stage.
#[derive(Debug, PartialEq, Eq)]
pub struct Folder {
    pub kind: Kind,
    pub source: PathBuf,
    /// Relative to the stage.
    pub place: PathBuf,
    /// The path at which the host has this very folder as well. A source that
    /// is a mount of it may have been unmounted, and then the directory under
    /// the mount is left there.
    pub same_as: Option<PathBuf>,
    /// The entries to cover, relative to the folder.
    pub masks: Vec<PathBuf>,
}

impl Folder {
    /// Whether the session is wrong without it.
    fn required(&self) -> bool {
        matches!(self.kind, Kind::Shared | Kind::Socket) || self.same_as.is_some()
    }
}

/// The arguments of this binary up to the command it becomes.
pub fn arguments(stage: &Path, folders: &[Folder]) -> Vec<OsString> {
    let mut arguments = vec![OsString::from(FLAG), OsString::from(stage)];
    for folder in folders {
        arguments.push(OsString::from(folder.kind.option()));
        arguments.push(OsString::from(&folder.source));
        arguments.push(OsString::from(&folder.place));
        if let Some(path) = &folder.same_as {
            arguments.push(OsString::from(SAME_AS));
            arguments.push(OsString::from(path));
        }
        for entry in &folder.masks {
            arguments.push(OsString::from(MASK));
            arguments.push(OsString::from(entry));
        }
    }
    arguments.push(OsString::from("--"));
    arguments
}

#[derive(Debug, PartialEq, Eq)]
pub struct Invocation {
    stage: PathBuf,
    folders: Vec<Folder>,
    command: Vec<OsString>,
}

impl Invocation {
    /// The arguments after [`FLAG`].
    pub fn parse(mut arguments: impl Iterator<Item = OsString>) -> Result<Self, String> {
        let usage = || {
            format!(
                "usage: kwin-mcp {FLAG} STAGE [--layer|--shown|--shared|--socket SOURCE PLACE [{SAME_AS} PATH] [{MASK} ENTRY]...]... -- COMMAND..."
            )
        };
        let stage = arguments.next().map(PathBuf::from).ok_or_else(usage)?;
        let mut folders: Vec<Folder> = Vec::new();
        loop {
            let option = arguments.next().ok_or_else(usage)?;
            if option == "--" {
                break;
            }
            let path = arguments.next().map(PathBuf::from).ok_or_else(usage)?;
            if option == MASK {
                folders.last_mut().ok_or_else(usage)?.masks.push(path);
                continue;
            }
            if option == SAME_AS {
                folders.last_mut().ok_or_else(usage)?.same_as = Some(path);
                continue;
            }
            folders.push(Folder {
                kind: Kind::ALL
                    .into_iter()
                    .find(|kind| option == kind.option())
                    .ok_or_else(usage)?,
                source: path,
                place: arguments.next().map(PathBuf::from).ok_or_else(usage)?,
                same_as: None,
                masks: Vec::new(),
            });
        }
        let command: Vec<OsString> = arguments.collect();
        if command.is_empty() {
            return Err(usage());
        }
        Ok(Self {
            stage,
            folders,
            command,
        })
    }
}

/// Hold the folders and become the command. Returns this process's exit code
/// when that fails, with the reason on stderr, which is the session's log.
pub fn run(invocation: &Invocation) -> i32 {
    if let Err(error) = hold(invocation) {
        eprintln!("kwin-mcp: {error:#}");
        return 1;
    }
    let Some((program, arguments)) = invocation.command.split_first() else {
        return 1;
    };
    let error = Command::new(program).args(arguments).exec();
    eprintln!("kwin-mcp: start {}: {error}", Path::new(program).display());
    crate::netns_holder::EXEC_FAILED
}

fn hold(invocation: &Invocation) -> anyhow::Result<()> {
    let stage = &invocation.stage;
    nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWNS)
        .context("make a mount namespace for the host's folders")?;
    // What the host mounts later still arrives here, and no mount made here
    // reaches the host. bwrap asks for the same.
    mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_SLAVE,
        None::<&str>,
    )
    .context("detach the mounts from the host's")?;
    // All of them before the stage is mounted, which lies in the root and may lie
    // in others.
    let mut held = Vec::new();
    for folder in &invocation.folders {
        held.push((folder, take(folder)?));
    }
    mount(
        Some("tmpfs"),
        stage,
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some("mode=0755"),
    )
    .with_context(|| format!("mount a tmpfs on {}", stage.display()))?;
    for name in [EMPTY, DATABASES, SOCKETS] {
        let directory = stage.join(name);
        std::fs::create_dir(&directory).with_context(|| format!("make {}", directory.display()))?;
    }
    let empty = stage.join(EMPTY);
    for (folder, tree) in held {
        let place = stage.join(&folder.place);
        // A socket is mounted on a file, in the directory of its kind.
        if folder.kind == Kind::Socket {
            std::fs::File::create(&place).map(drop)
        } else {
            std::fs::create_dir_all(&place)
        }
        .with_context(|| format!("make {}", place.display()))?;
        if let Some(tree) = tree {
            show(folder, &tree, &place, &empty)?;
        }
    }
    Ok(())
}

/// Whether the error says that the host has no such folder or entry any more,
/// or another kind of file in its place.
fn gone(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// The directory that something leads to, by device and inode.
fn identity(metadata: &std::fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

/// A copy of the folder's mount, or None when the host has removed the folder
/// and the session does without it.
fn take(folder: &Folder) -> anyhow::Result<Option<OwnedFd>> {
    let taken = if folder.kind == Kind::Socket {
        mount_calls::detached(&folder.source, false)
    } else {
        // With a slash at its end the path leads to a directory or to nothing.
        let path = folder.source.join("");
        mount_calls::detached(&path, folder.kind != Kind::Layer)
    };
    if !folder.required() && taken.as_ref().is_err_and(gone) {
        return Ok(None);
    }
    let tree =
        taken.with_context(|| format!("take the host's folder {}", folder.source.display()))?;
    let tree = std::fs::File::from(tree);
    anyhow::ensure!(
        folder.kind != Kind::Socket || tree.metadata()?.file_type().is_socket(),
        "{} is no socket any more; start the session again",
        folder.source.display()
    );
    let Some(other) = &folder.same_as else {
        return Ok(Some(OwnedFd::from(tree)));
    };
    let expected = std::fs::metadata(other).with_context(|| format!("read {}", other.display()))?;
    anyhow::ensure!(
        identity(&tree.metadata()?) == identity(&expected),
        "{} is not {} any more; start the session again",
        folder.source.display(),
        other.display()
    );
    Ok(Some(OwnedFd::from(tree)))
}

/// Mount the folder at its place and cover its entries.
fn show(folder: &Folder, tree: &OwnedFd, place: &Path, empty: &Path) -> anyhow::Result<()> {
    restrict(tree, folder.kind != Kind::Shared);
    match mount_calls::handle(place).and_then(|target| mount_calls::attach(tree, &target)) {
        Ok(()) => {}
        // Removed since it was taken: the kernel mounts no removed folder.
        Err(error) if !folder.required() && gone(&error) => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("mount the host's folder {}", folder.source.display()));
        }
    }
    for entry in &folder.masks {
        cover(tree, entry, empty).with_context(|| {
            format!(
                "hide {} in the host's folder {}",
                entry.display(),
                folder.source.display()
            )
        })?;
    }
    Ok(())
}

/// Give a detached tree the flags bwrap gives every mount it binds. A kernel
/// before 5.12 cannot, and bwrap then sets them itself.
fn restrict(tree: &OwnedFd, read_only: bool) {
    let mut flags = libc::MOUNT_ATTR_NOSUID | libc::MOUNT_ATTR_NODEV;
    if read_only {
        flags |= libc::MOUNT_ATTR_RDONLY;
    }
    if let Err(error) = mount_calls::restrict(tree, flags) {
        eprintln!("kwin-mcp: set the mount flags of a host folder: {error}");
    }
}

/// Cover what the folder has at `entry`. Nothing there needs no mask, and
/// neither does what only a way out of the folder or no way at all leads to.
fn cover(folder: &OwnedFd, entry: &Path, empty: &Path) -> std::io::Result<()> {
    loop {
        let target = match openat2(
            folder,
            entry,
            OpenHow::new()
                .flags(OFlag::O_PATH | OFlag::O_CLOEXEC)
                .resolve(ResolveFlag::RESOLVE_BENEATH | ResolveFlag::RESOLVE_NO_MAGICLINKS),
        ) {
            Ok(target) => std::fs::File::from(target),
            Err(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP | Errno::EXDEV | Errno::EACCES) => {
                return Ok(());
            }
            // The host renamed something on the way there.
            Err(Errno::EAGAIN) => continue,
            Err(error) => return Err(error.into()),
        };
        let mask = if target.metadata()?.is_dir() {
            empty
        } else {
            Path::new("/dev/null")
        };
        let mask = mount_calls::detached(mask, false)?;
        restrict(&mask, true);
        match mount_calls::attach(&mask, &OwnedFd::from(target)) {
            Ok(()) => return Ok(()),
            // Removed since it was opened. Its program may have made it anew,
            // and the new one needs the mask as well.
            Err(error) if gone(&error) => {}
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Folder, Invocation, Kind, arguments};
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::path::{Path, PathBuf};

    #[test]
    fn the_arguments_name_the_folders_and_the_command() -> Result<(), String> {
        // A host's names need not be UTF-8, and one may look like an option.
        let odd = PathBuf::from(OsString::from_vec(b"/home/user/\xff".to_vec()));
        let folders = || {
            vec![
                Folder {
                    kind: Kind::Layer,
                    source: odd.clone(),
                    place: PathBuf::from("layers/0"),
                    same_as: Some(PathBuf::from("/home/user")),
                    masks: Vec::new(),
                },
                Folder {
                    kind: Kind::Shown,
                    source: PathBuf::from("/run/user/1000"),
                    place: PathBuf::from("sockets/0"),
                    same_as: None,
                    masks: vec![PathBuf::from("bus"), PathBuf::from("--mask")],
                },
                Folder {
                    kind: Kind::Shared,
                    source: PathBuf::from("/home/user/state"),
                    place: PathBuf::from("shared/0"),
                    same_as: None,
                    masks: Vec::new(),
                },
            ]
        };
        let mut line = arguments(Path::new("/disk/stage"), &folders());
        line.extend(["bwrap", "--ro-bind", "/", "/", "--", "bash"].map(OsString::from));
        let invocation = Invocation::parse(line.into_iter().skip(1))?;
        assert_eq!(
            invocation,
            Invocation {
                stage: PathBuf::from("/disk/stage"),
                folders: folders(),
                command: ["bwrap", "--ro-bind", "/", "/", "--", "bash"]
                    .map(OsString::from)
                    .to_vec(),
            }
        );
        Ok(())
    }

    #[test]
    fn an_incomplete_line_is_a_usage_error() {
        for incomplete in [
            &[][..],
            &["/disk/stage"][..],
            &["/disk/stage", "--"][..],
            &["/disk/stage", "--mask", "bus", "--", "bwrap"][..],
            &["/disk/stage", "--same-as", "/home/user", "--", "bwrap"][..],
            &["/disk/stage", "--layer", "/home/user", "--"][..],
            &[
                "/disk/stage",
                "--other",
                "/home/user",
                "layers/0",
                "--",
                "bwrap",
            ][..],
        ] {
            let parsed = Invocation::parse(incomplete.iter().map(OsString::from));
            assert!(
                parsed.is_err_and(|usage| usage.starts_with("usage:")),
                "{incomplete:?}"
            );
        }
    }
}
