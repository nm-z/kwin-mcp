//! The files of this machine, for the other end of the connection.
//!
//! It answers with this user's rights and keeps an inotify watch on each
//! directory it has listed, so the other end can keep what it was told until
//! the note comes that something changed. A file it opened stays open here, so
//! a program over there goes on with the file it started with after a package
//! manager has put another one in its place.

use super::wire::{
    Answer, Ask, Attr, Bytes, Endpoint, Errno, Listing, Lock, Note, Peer, Serve, SetAttr, SetTime,
    Socket, Time, Work, lock,
};
use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};

/// How long another program may hold a lock that is asked for.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// Bits of a file number that hold the number its file system gave it.
const INODE_BITS: u32 = 56;

fn path(bytes: &Bytes) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(bytes))
}

fn errno(error: &std::io::Error) -> Errno {
    error.raw_os_error().unwrap_or(libc::EIO)
}

fn done<T>(result: std::io::Result<T>) -> Result<Answer, Errno> {
    result.map(|_| Answer::Done).map_err(|error| errno(&error))
}

fn check(result: libc::c_int) -> std::io::Result<()> {
    if result < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn c_path(path: &Path) -> std::io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))
}

/// A file the other end has open. It is named before it is opened, because the
/// other end does not wait for the opening before it reads.
struct Open {
    state: Mutex<Option<Result<Arc<File>, Errno>>>,
    opened: Condvar,
    /// Writes that arrived, and those that are done: they are done in order.
    writes: Mutex<(u64, u64)>,
    written: Condvar,
}

impl Open {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(None),
            opened: Condvar::new(),
            writes: Mutex::default(),
            written: Condvar::new(),
        })
    }

    /// The place of a write that just arrived.
    fn arrive(&self) -> u64 {
        let mut writes = lock(&self.writes);
        writes.0 += 1;
        writes.0
    }

    /// Runs `write` once those that arrived before it are done.
    fn in_turn<T>(&self, place: u64, write: impl FnOnce() -> T) -> T {
        let mut writes = lock(&self.writes);
        while writes.1 + 1 != place {
            writes = self
                .written
                .wait(writes)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(writes);
        let result = write();
        lock(&self.writes).1 = place;
        self.written.notify_all();
        result
    }

    fn set(&self, result: Result<Arc<File>, Errno>) {
        *lock(&self.state) = Some(result);
        self.opened.notify_all();
    }

    fn get(&self) -> Result<Arc<File>, Errno> {
        let mut state = lock(&self.state);
        loop {
            if let Some(result) = &*state {
                return result.clone();
            }
            state = self
                .opened
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// The program's own questions, answered on this machine.
pub type Calls = Box<dyn Fn(&str, &str) -> Result<String, Errno> + Send + Sync>;

pub struct Files {
    open: Mutex<HashMap<u64, Arc<Open>>>,
    /// The directory of each watch.
    watched: Mutex<HashMap<i32, PathBuf>>,
    /// The file systems seen so far; a number is a place in this list.
    devices: Mutex<Vec<u64>>,
    watcher: Option<Arc<Watcher>>,
    peer: Mutex<Weak<Peer>>,
    calls: Calls,
}

/// Lets this process have as many files open as the system allows: it holds
/// each one that is open on the other machine, some thousands for a desktop.
fn raise_open_files() {
    use nix::sys::resource::{Resource, getrlimit, setrlimit};
    let raised = getrlimit(Resource::RLIMIT_NOFILE)
        .and_then(|(_, most)| setrlimit(Resource::RLIMIT_NOFILE, most, most));
    if let Err(error) = raised {
        eprintln!("files: the limit of open files stays: {error}");
    }
}

impl Files {
    pub fn new(peer: &Arc<Peer>, calls: Calls) -> Arc<Self> {
        raise_open_files();
        let watcher = Watcher::new().ok().map(Arc::new);
        let files = Arc::new(Self {
            open: Mutex::default(),
            watched: Mutex::default(),
            devices: Mutex::default(),
            watcher: watcher.clone(),
            peer: Mutex::new(Arc::downgrade(peer)),
            calls,
        });
        if let Some(watcher) = watcher {
            let (files, peer) = (Arc::clone(&files), Arc::clone(peer));
            let _ = std::thread::Builder::new()
                .name("changes".to_owned())
                .spawn(move || files.tell_changes(&watcher, &peer));
        }
        files
    }

    fn attr(&self, path: &Path, metadata: &std::fs::Metadata) -> Attr {
        let device = {
            let mut devices = lock(&self.devices);
            let place = devices.iter().position(|device| *device == metadata.dev());
            place.unwrap_or_else(|| {
                devices.push(metadata.dev());
                devices.len() - 1
            })
        };
        let device = u64::try_from(device).unwrap_or(0).saturating_add(1);
        let time = |seconds: i64, nanos: i64| Time {
            seconds,
            nanos: u32::try_from(nanos).unwrap_or(0),
        };
        let born = metadata
            .created()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|age| u64::try_from(age.as_nanos()).ok())
            .unwrap_or(0);
        Attr {
            id: (device << INODE_BITS) | (metadata.ino() & ((1 << INODE_BITS) - 1)),
            born,
            mode: metadata.mode(),
            links: u32::try_from(metadata.nlink()).unwrap_or(u32::MAX),
            uid: metadata.uid(),
            gid: metadata.gid(),
            device: u32::try_from(metadata.rdev()).unwrap_or(0),
            size: metadata.size(),
            blocks: metadata.blocks(),
            accessed: time(metadata.atime(), metadata.atime_nsec()),
            modified: time(metadata.mtime(), metadata.mtime_nsec()),
            changed: time(metadata.ctime(), metadata.ctime_nsec()),
            target: metadata
                .file_type()
                .is_symlink()
                .then(|| std::fs::read_link(path).ok())
                .flatten()
                .map(|target| Bytes::from(target.as_os_str().as_bytes().to_vec())),
        }
    }

    fn stat(&self, path: &Path) -> Result<Answer, Errno> {
        let metadata = std::fs::symlink_metadata(path).map_err(|error| errno(&error))?;
        Ok(Answer::Attr(self.attr(path, &metadata)))
    }

    /// The watch comes before the listing, so a change in between is told.
    fn list(&self, path: &Path) -> Result<Answer, Errno> {
        let watch = self
            .watcher
            .as_ref()
            .and_then(|watcher| watcher.add(path).ok());
        if let Some(watch) = watch {
            lock(&self.watched).insert(watch, path.to_path_buf());
        }
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(path)
            .map_err(|error| errno(&error))?
            .flatten()
        {
            // An entry that is gone by now is none.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let name = Bytes::from(entry.file_name().as_bytes().to_vec());
            entries.push((name, self.attr(&entry.path(), &metadata)));
        }
        Ok(Answer::Listing(Listing { entries, watch }))
    }

    fn change(
        &self,
        path: &Path,
        open: Option<Arc<Open>>,
        change: &SetAttr,
    ) -> Result<Answer, Errno> {
        let run = || -> std::io::Result<()> {
            let name = c_path(path)?;
            if let Some(size) = change.size {
                let length = i64::try_from(size).map_err(std::io::Error::other)?;
                match open.as_ref().map(|open| open.get()) {
                    // SAFETY: the descriptor stays open for the call.
                    Some(Ok(file)) => check(unsafe { libc::ftruncate(file.as_raw_fd(), length) })?,
                    // SAFETY: the path is NUL-terminated and outlives the call.
                    Some(Err(_)) | None => check(unsafe { libc::truncate(name.as_ptr(), length) })?,
                }
            }
            if change.uid.is_some() || change.gid.is_some() {
                let keep = u32::MAX;
                // SAFETY: as above.
                check(unsafe {
                    libc::lchown(
                        name.as_ptr(),
                        change.uid.unwrap_or(keep),
                        change.gid.unwrap_or(keep),
                    )
                })?;
            }
            if let Some(mode) = change.mode {
                // SAFETY: as above.
                check(unsafe { libc::chmod(name.as_ptr(), mode & 0o7777) })?;
            }
            if change.accessed.is_some() || change.modified.is_some() {
                let times = [spec(change.accessed), spec(change.modified)];
                // SAFETY: as above, and the two times outlive the call.
                check(unsafe {
                    libc::utimensat(
                        libc::AT_FDCWD,
                        name.as_ptr(),
                        times.as_ptr(),
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                })?;
            }
            Ok(())
        };
        run().map_err(|error| errno(&error))?;
        self.stat(path)
    }

    /// Sends a note for each entry that changed, once for all events of it that
    /// come together, and with its attributes: the other end sees from them
    /// whether it knows the change, because it made it.
    fn tell_changes(&self, watcher: &Watcher, peer: &Peer) {
        let mut buffer = vec![0; 256 << 10];
        while let Ok(events) = watcher.next(&mut buffer) {
            let mut told = std::collections::BTreeSet::new();
            for event in events {
                let watch = event.watch;
                if event.mask & libc::IN_Q_OVERFLOW != 0 {
                    peer.tell(Note::Everything);
                    continue;
                }
                if event.mask & libc::IN_IGNORED != 0 {
                    lock(&self.watched).remove(&watch);
                }
                if !told.insert((watch, event.name.clone())) {
                    continue;
                }
                let directory = lock(&self.watched).get(&watch).cloned();
                match (event.name, directory) {
                    (Some(name), Some(directory)) => {
                        let path = directory.join(OsStr::from_bytes(&name));
                        let attr = std::fs::symlink_metadata(&path)
                            .ok()
                            .map(|metadata| self.attr(&path, &metadata));
                        peer.tell(Note::Changed {
                            watch,
                            name: Bytes::from(name),
                            attr,
                        });
                    }
                    (Some(_) | None, _) => peer.tell(Note::Moved { watch }),
                }
            }
        }
    }

    fn connect(&self, tunnel: u64, to: Endpoint) -> Result<Answer, Errno> {
        let socket = match to {
            Endpoint::Unix(name) => {
                std::os::unix::net::UnixStream::connect(path(&name)).map(Socket::Unix)
            }
            Endpoint::Key(node) => super::key::open(&path(&node)).map(Socket::Unix),
            Endpoint::Lock(file) => hold_lock(&path(&file)).map(Socket::Unix),
            Endpoint::Port { port, v6 } => {
                let address: std::net::IpAddr = if v6 {
                    std::net::Ipv6Addr::LOCALHOST.into()
                } else {
                    std::net::Ipv4Addr::LOCALHOST.into()
                };
                std::net::TcpStream::connect((address, port)).map(|stream| {
                    let _ = stream.set_nodelay(true);
                    Socket::Tcp(stream)
                })
            }
        }
        .map_err(|error| errno(&error))?;
        let peer = lock(&self.peer).upgrade().ok_or(libc::EIO)?;
        peer.join(tunnel, socket);
        Ok(Answer::Done)
    }

    fn opened(&self, file: u64) -> Option<Arc<Open>> {
        lock(&self.open).get(&file).cloned()
    }

    fn name(&self, file: u64) -> Arc<Open> {
        let open = Open::new();
        lock(&self.open).insert(file, Arc::clone(&open));
        open
    }
}

/// Takes the lock on a file, and returns a socket whose other end holds it.
fn hold_lock(path: &Path) -> std::io::Result<std::os::unix::net::UnixStream> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let until = std::time::Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < until => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(std::io::Error::from_raw_os_error(libc::EWOULDBLOCK));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
    let (theirs, mut ours) = std::os::unix::net::UnixStream::pair()?;
    std::thread::Builder::new()
        .name("lock".to_owned())
        .spawn(move || {
            while matches!(ours.read(&mut [0; 16]), Ok(read) if read > 0) {}
            drop(file);
        })?;
    Ok(theirs)
}

fn spec(time: Option<SetTime>) -> libc::timespec {
    let (tv_sec, tv_nsec) = match time {
        None => (0, libc::UTIME_OMIT),
        Some(SetTime::Now) => (0, libc::UTIME_NOW),
        Some(SetTime::At(time)) => (time.seconds, i64::from(time.nanos)),
    };
    libc::timespec { tv_sec, tv_nsec }
}

/// The kernel's notes about directories (inotify).
struct Watcher(File);

struct Event {
    watch: i32,
    mask: u32,
    name: Option<Vec<u8>>,
}

impl Watcher {
    fn new() -> std::io::Result<Self> {
        // SAFETY: inotify_init1 takes plain flags and returns a new descriptor.
        let descriptor = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
        check(descriptor)?;
        // SAFETY: nothing else owns the descriptor.
        Ok(Self(unsafe { File::from_raw_fd(descriptor) }))
    }

    fn add(&self, path: &Path) -> std::io::Result<i32> {
        let mask = libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO
            | libc::IN_MODIFY
            | libc::IN_ATTRIB
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF
            | libc::IN_ONLYDIR
            | libc::IN_EXCL_UNLINK;
        let name = c_path(path)?;
        // SAFETY: the path is NUL-terminated and outlives the call.
        let watch = unsafe { libc::inotify_add_watch(self.0.as_raw_fd(), name.as_ptr(), mask) };
        check(watch)?;
        Ok(watch)
    }

    /// Waits for the next events. Each is four integers and a padded name.
    fn next(&self, buffer: &mut [u8]) -> std::io::Result<Vec<Event>> {
        let read = (&self.0).read(buffer)?;
        let mut rest = buffer.get(..read).unwrap_or_default();
        let mut events = Vec::new();
        while let Some((head, after)) = rest.split_first_chunk::<16>() {
            let word = |at: usize| {
                let bytes = head.get(at..at + 4).and_then(|bytes| bytes.try_into().ok());
                u32::from_ne_bytes(bytes.unwrap_or_default())
            };
            let length = usize::try_from(word(12)).unwrap_or(0).min(after.len());
            let (name, next) = after.split_at(length);
            let name: Vec<u8> = name.iter().copied().take_while(|byte| *byte != 0).collect();
            events.push(Event {
                watch: word(0).cast_signed(),
                mask: word(4),
                name: (!name.is_empty()).then_some(name),
            });
            rest = next;
        }
        Ok(events)
    }
}

/// What of the flags of a file over there is for the file here. The kernel
/// there adds some for itself: an overlay opens its layers with O_NOATIME,
/// which only the owner of a file may ask for.
const FLAGS: i32 = libc::O_ACCMODE
    | libc::O_APPEND
    | libc::O_CREAT
    | libc::O_EXCL
    | libc::O_TRUNC
    | libc::O_SYNC
    | libc::O_DSYNC;

fn open(path: &Path, flags: i32, mode: u32) -> Result<Arc<File>, Errno> {
    let name = c_path(path).map_err(|error| errno(&error))?;
    // The kernel over there has resolved the path: a symlink that is here now
    // was put in the file's place since.
    let flags = (flags & FLAGS) | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    // SAFETY: the path is NUL-terminated and outlives the call.
    let descriptor = unsafe { libc::open(name.as_ptr(), flags, mode) };
    if descriptor < 0 {
        return Err(errno(&std::io::Error::last_os_error()));
    }
    // SAFETY: open returned a new descriptor that nothing else owns.
    Ok(Arc::new(unsafe { File::from_raw_fd(descriptor) }))
}

fn read(open: &Open, offset: u64, length: u32) -> Result<Answer, Errno> {
    let file = open.get()?;
    let mut bytes = vec![0; usize::try_from(length).map_err(|_| libc::EINVAL)?];
    let mut filled = 0;
    while let Some(rest) = bytes.get_mut(filled..).filter(|rest| !rest.is_empty()) {
        let at = offset.saturating_add(u64::try_from(filled).unwrap_or(0));
        match file.read_at(rest, at) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if filled == 0 => return Err(errno(&error)),
            Err(_) => break,
        }
    }
    bytes.truncate(filled);
    Ok(Answer::Bytes(Bytes::from(bytes)))
}

/// Locks belong to the open file here (F_OFD_*), as every open file over there
/// is one of its own here.
fn file_lock(open: &Open, command: i32, wanted: Lock) -> Result<Lock, Errno> {
    let file = open.get()?;
    let start = i64::try_from(wanted.start).map_err(|_| libc::EINVAL)?;
    let length = if wanted.end >= u64::try_from(i64::MAX).unwrap_or(u64::MAX) {
        0
    } else {
        i64::try_from(wanted.end).map_err(|_| libc::EINVAL)? - start + 1
    };
    // SAFETY: a flock is plain integers, for which zero is a value.
    let mut request: libc::flock = unsafe { std::mem::zeroed() };
    request.l_type = i16::try_from(wanted.kind).map_err(|_| libc::EINVAL)?;
    request.l_whence = i16::try_from(libc::SEEK_SET).map_err(|_| libc::EINVAL)?;
    request.l_start = start;
    request.l_len = length;
    // SAFETY: the descriptor stays open and the request outlives the call.
    check(unsafe { libc::fcntl(file.as_raw_fd(), command, &raw mut request) })
        .map_err(|error| errno(&error))?;
    Ok(Lock {
        kind: i32::from(request.l_type),
        start: u64::try_from(request.l_start).unwrap_or(0),
        end: if request.l_len == 0 {
            u64::MAX
        } else {
            u64::try_from(request.l_start + request.l_len - 1).unwrap_or(u64::MAX)
        },
        pid: u32::try_from(request.l_pid).unwrap_or(0),
    })
}

fn space(path: &Path) -> Result<Answer, Errno> {
    let stat = nix::sys::statvfs::statvfs(path).map_err(number)?;
    let small = |value: u64| u32::try_from(value).unwrap_or(u32::MAX);
    Ok(Answer::Space {
        blocks: stat.blocks(),
        free: stat.blocks_free(),
        available: stat.blocks_available(),
        files: stat.files(),
        files_free: stat.files_free(),
        block: small(stat.block_size()),
        name: small(stat.name_max()),
        fragment: small(stat.fragment_size()),
    })
}

/// `Files` in the hands of the connection.
pub struct Served(pub Arc<Files>);

impl Serve for Served {
    fn take(&self, ask: Ask) -> Work {
        let files = Arc::clone(&self.0);
        let missing = || -> Work { Box::new(|| Err(libc::EBADF)) };
        match ask {
            Ask::List { path: name } => Box::new(move || files.list(&path(&name))),
            Ask::Stat { path: name } => Box::new(move || files.stat(&path(&name))),
            Ask::Open {
                file,
                path: name,
                flags,
            } => {
                let slot = files.name(file);
                Box::new(move || {
                    let result = open(&path(&name), flags & !(libc::O_CREAT | libc::O_EXCL), 0);
                    slot.set(result.clone());
                    result.map(|_| Answer::Done)
                })
            }
            Ask::Create {
                file,
                path: name,
                flags,
                mode,
            } => {
                let slot = files.name(file);
                Box::new(move || {
                    let result = open(&path(&name), flags | libc::O_CREAT, mode);
                    slot.set(result.clone());
                    result?;
                    files.stat(&path(&name))
                })
            }
            Ask::Read {
                file,
                offset,
                length,
            } => match files.opened(file) {
                Some(open) => Box::new(move || read(&open, offset, length)),
                None => missing(),
            },
            Ask::Write {
                file,
                offset,
                bytes,
            } => match files.opened(file) {
                Some(open) => {
                    let place = open.arrive();
                    Box::new(move || {
                        open.in_turn(place, || {
                            let file = open.get()?;
                            file.write_all_at(&bytes, offset)
                                .map_err(|error| errno(&error))?;
                            let metadata = file.metadata().map_err(|error| errno(&error))?;
                            Ok(Answer::Written(files.attr(Path::new(""), &metadata)))
                        })
                    })
                }
                None => missing(),
            },
            Ask::Sync { file, data } => match files.opened(file) {
                Some(open) => Box::new(move || {
                    let file = open.get()?;
                    done(if data {
                        file.sync_data()
                    } else {
                        file.sync_all()
                    })
                }),
                None => missing(),
            },
            Ask::Close { file } => {
                let open = lock(&files.open).remove(&file);
                Box::new(move || {
                    drop(open);
                    Ok(Answer::Done)
                })
            }
            Ask::GetLock { file, lock } => match files.opened(file) {
                Some(open) => {
                    Box::new(move || file_lock(&open, libc::F_OFD_GETLK, lock).map(Answer::Lock))
                }
                None => missing(),
            },
            Ask::SetLock { file, lock, wait } => match files.opened(file) {
                Some(open) => {
                    let command = if wait {
                        libc::F_OFD_SETLKW
                    } else {
                        libc::F_OFD_SETLK
                    };
                    Box::new(move || {
                        file_lock(&open, command, lock)?;
                        // What another program wrote before it let go of the
                        // lock shows in the times and the size.
                        let metadata = open.get()?.metadata().map_err(|error| errno(&error))?;
                        Ok(Answer::Attr(files.attr(Path::new(""), &metadata)))
                    })
                }
                None => missing(),
            },
            Ask::Change {
                path: name,
                file,
                change,
            } => {
                let open = file.and_then(|file| files.opened(file));
                Box::new(move || files.change(&path(&name), open, &change))
            }
            Ask::MakeDirectory { path: name, mode } => Box::new(move || {
                let name = path(&name);
                nix::unistd::mkdir(&name, nix::sys::stat::Mode::from_bits_truncate(mode))
                    .map_err(number)?;
                files.stat(&name)
            }),
            Ask::MakeNode {
                path: name,
                mode,
                device,
            } => Box::new(move || {
                let name = path(&name);
                let c_name = c_path(&name).map_err(|error| errno(&error))?;
                // SAFETY: the path is NUL-terminated and outlives the call.
                check(unsafe { libc::mknod(c_name.as_ptr(), mode, u64::from(device)) })
                    .map_err(|error| errno(&error))?;
                files.stat(&name)
            }),
            Ask::MakeSymlink { path: name, target } => Box::new(move || {
                let name = path(&name);
                std::os::unix::fs::symlink(path(&target), &name).map_err(|error| errno(&error))?;
                files.stat(&name)
            }),
            Ask::MakeLink { path: name, to } => Box::new(move || {
                let to = path(&to);
                std::fs::hard_link(path(&name), &to).map_err(|error| errno(&error))?;
                files.stat(&to)
            }),
            Ask::Remove { path: name } => Box::new(move || done(std::fs::remove_file(path(&name)))),
            Ask::RemoveDirectory { path: name } => {
                Box::new(move || done(std::fs::remove_dir(path(&name))))
            }
            Ask::Rename { from, to, flags } => Box::new(move || {
                let (from, to) = (c_path(&path(&from)), c_path(&path(&to)));
                let (from, to) = (
                    from.map_err(|error| errno(&error))?,
                    to.map_err(|error| errno(&error))?,
                );
                // SAFETY: both paths are NUL-terminated and outlive the call.
                done(check(unsafe {
                    libc::renameat2(
                        libc::AT_FDCWD,
                        from.as_ptr(),
                        libc::AT_FDCWD,
                        to.as_ptr(),
                        flags,
                    )
                }))
            }),
            Ask::Space { path: name } => Box::new(move || space(&path(&name))),
            Ask::Connect { tunnel, to } => Box::new(move || files.connect(tunnel, to)),
            Ask::Call { name, arguments } => Box::new(move || {
                if name == super::key::KEYS {
                    return serde_json::to_string(&super::key::keys())
                        .map(Answer::Text)
                        .map_err(|_| libc::EIO);
                }
                (files.calls)(&name, &arguments).map(Answer::Text)
            }),
        }
    }

    fn note(&self, _note: Note) {}
}

/// The number of an error of nix.
fn number(error: nix::errno::Errno) -> Errno {
    errno(&std::io::Error::from(error))
}
