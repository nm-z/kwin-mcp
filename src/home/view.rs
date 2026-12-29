//! The files of the other machine as a file system of this one (FUSE).
//!
//! A directory is asked for as a whole, with what `lstat` says of each entry,
//! and kept: names that do not exist are answered here too, which is most of
//! what a program's search paths ask for. File contents stay in the kernel's
//! page cache. Both hold until the other end notes a change, so what was used
//! once costs nothing more than a file of this machine.

use super::wire::{
    Answer, Ask, Attr, Bytes, Errno, Lock, Note, Peer, Serve, SetAttr, SetTime, Time, Work, lock,
};
use fuser::consts::{
    FOPEN_CACHE_DIR, FOPEN_KEEP_CACHE, FUSE_ASYNC_READ, FUSE_CACHE_SYMLINKS, FUSE_DO_READDIRPLUS,
    FUSE_PARALLEL_DIROPS, FUSE_POSIX_LOCKS, FUSE_READDIRPLUS_AUTO,
};
use fuser::{
    FileAttr, FileType, Filesystem, KernelConfig, Notifier, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyLock, ReplyOpen, ReplyStatfs,
    ReplyWrite, Request, TimeOrNow,
};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ROOT: u64 = fuser::FUSE_ROOT_ID;
/// How long the kernel keeps a name or attributes that are watched at home: it
/// is told of every change.
const WATCHED: Duration = Duration::from_secs(24 * 3600);
/// How long something holds that nobody watches: a directory without a watch,
/// a file whose other names lie in directories that were never listed.
const UNWATCHED: Duration = Duration::from_secs(1);
/// The kernel is told of a change once more after this time. A program there
/// can be putting an older answer into its tables just when it is told first.
const AGAIN: Duration = Duration::from_millis(100);
/// A file up to this size comes whole with its first opening.
const WHOLE: u64 = 128 << 10;
/// Listed entries kept at most, about 200 bytes each.
const ENTRIES_MAX: usize = 1_000_000;
const MAX_WRITE: u32 = 1 << 20;
/// A program goes on after a write before home has confirmed it, as with a disk
/// that has a cache, up to so many bytes for all files.
const UNCONFIRMED_MAX: u64 = 32 << 20;

/// An entry of a listed directory.
#[derive(Default)]
struct Entry {
    /// None when it has to be asked for again.
    attr: Option<Attr>,
    /// The number the kernel was given for it.
    given: Option<u64>,
}

impl From<Attr> for Entry {
    fn from(attr: Attr) -> Self {
        Self {
            attr: Some(attr),
            given: None,
        }
    }
}

struct Known {
    entries: HashMap<OsString, Entry>,
    watch: Option<i32>,
    at: Instant,
}

/// What is known of the entries of a directory.
enum Listed {
    All(Known),
    /// Too many entries, or not to be listed: each name is asked for alone.
    Single,
}

struct Node {
    parent: u64,
    name: OsString,
    attr: Attr,
    at: Instant,
    /// `attr` holds.
    fresh: bool,
    /// How often the kernel was given this node and has not forgotten it.
    lookups: u64,
    /// Its contents were read since they changed, so the kernel has them.
    read: bool,
}

type Waiting = Box<dyn FnOnce(&Arc<Shared>) + Send>;

#[derive(Default)]
struct Tree {
    nodes: HashMap<u64, Node>,
    listed: HashMap<u64, Listed>,
    /// Which directory a watch at home is on, also after its listing is gone:
    /// the kernel still has names of it.
    watches: HashMap<i32, u64>,
    entries: usize,
    /// Directories asked for now, and who waits for each.
    asked: HashMap<u64, Vec<Waiting>>,
}

/// What `readdir` goes through: names, numbers and kinds.
type Shown = Arc<Vec<(OsString, u64, FileType, Option<Attr>)>>;

/// The first bytes of a small file, asked for together with its opening.
enum Early {
    Coming(Vec<(u64, u32, ReplyData)>),
    /// With the moment it came: the file can change while it is open.
    Here(Result<Bytes, Errno>, Instant),
}

/// What the kernel is told, in this order.
/// The writes to a file that home has not confirmed yet.
#[derive(Default)]
struct Writes {
    open: usize,
    /// What home refused, for the next who asks (fsync, close).
    refused: Option<Errno>,
    /// What waits until all are confirmed.
    waiting: Vec<Waiting>,
}

enum Tell {
    Entry(u64, OsString),
    Contents(u64),
    /// Everything before has been told: the caller goes on.
    Locked(ReplyEmpty),
}

/// The shared memory of a database (SQLite's WAL index) is written through a
/// mapping, which changes no time and sends no event.
const SHARED_MEMORY: &[u8] = b"-shm";

struct Shared {
    peer: Arc<Peer>,
    /// The directory of the other machine that is the root here.
    root: OnceLock<Vec<u8>>,
    tree: Mutex<Tree>,
    early: Mutex<HashMap<u64, Early>>,
    /// By file: writes under way.
    writes: Mutex<HashMap<u64, Writes>>,
    /// Bytes of all writes under way.
    unconfirmed: AtomicU64,
    /// Open directories: what `readdir` goes through.
    directories: Mutex<HashMap<u64, Shown>>,
    next: AtomicU64,
    notifier: Arc<OnceLock<Notifier>>,
    tell: Mutex<mpsc::Sender<Tell>>,
}

pub struct View(Arc<Shared>);

/// Takes the notes of the other end for a [`View`]; asks go to `files`.
pub struct Notes {
    shared: Arc<Shared>,
    files: Arc<dyn Serve>,
}

impl Serve for Notes {
    fn take(&self, ask: Ask) -> Work {
        self.files.take(ask)
    }
    fn note(&self, note: Note) {
        match note {
            Note::Changed { watch, name, attr } => {
                self.shared
                    .changed(watch, &OsString::from_vec(name.into_vec()), attr);
            }
            Note::Moved { watch } => self.shared.moved(watch),
            Note::Everything => self.shared.forget_all(),
            Note::Data { .. } | Note::End { .. } | Note::Passed { .. } => {}
        }
    }
}

fn kind(mode: u32) -> FileType {
    match mode & libc::S_IFMT {
        libc::S_IFDIR => FileType::Directory,
        libc::S_IFLNK => FileType::Symlink,
        libc::S_IFIFO => FileType::NamedPipe,
        libc::S_IFSOCK => FileType::Socket,
        libc::S_IFCHR => FileType::CharDevice,
        libc::S_IFBLK => FileType::BlockDevice,
        _ => FileType::RegularFile,
    }
}

fn is_directory(attr: &Attr) -> bool {
    attr.mode & libc::S_IFMT == libc::S_IFDIR
}

fn system_time(time: Time) -> SystemTime {
    let part = Duration::from_nanos(u64::from(time.nanos));
    match u64::try_from(time.seconds) {
        Ok(seconds) => UNIX_EPOCH + Duration::from_secs(seconds) + part,
        Err(_) => UNIX_EPOCH - Duration::from_secs(time.seconds.unsigned_abs()) + part,
    }
}

fn wire_time(time: SystemTime) -> Time {
    let whole = |seconds: u64| i64::try_from(seconds).unwrap_or(i64::MAX);
    match time.duration_since(UNIX_EPOCH) {
        Ok(since) => Time {
            seconds: whole(since.as_secs()),
            nanos: since.subsec_nanos(),
        },
        Err(before) => {
            let before = before.duration();
            let round = u64::from(before.subsec_nanos() > 0);
            Time {
                seconds: -whole(before.as_secs() + round),
                nanos: (1_000_000_000 - before.subsec_nanos()) % 1_000_000_000,
            }
        }
    }
}

fn set_time(time: TimeOrNow) -> SetTime {
    match time {
        TimeOrNow::SpecificTime(time) => SetTime::At(wire_time(time)),
        TimeOrNow::Now => SetTime::Now,
    }
}

/// `attr` under the number the kernel knows the file by.
fn file_attr(id: u64, attr: &Attr) -> FileAttr {
    FileAttr {
        ino: id,
        size: attr.size,
        blocks: attr.blocks,
        atime: system_time(attr.accessed),
        mtime: system_time(attr.modified),
        ctime: system_time(attr.changed),
        crtime: UNIX_EPOCH,
        kind: kind(attr.mode),
        perm: u16::try_from(attr.mode & 0o7777).unwrap_or(0),
        nlink: attr.links,
        uid: attr.uid,
        gid: attr.gid,
        rdev: attr.device,
        blksize: 4096,
        flags: 0,
    }
}

/// Tells the kernel that there is no such name, and for how long.
fn absent(reply: ReplyEntry, holds: Duration) {
    let nothing = Attr {
        id: 0,
        born: 0,
        mode: libc::S_IFREG,
        links: 0,
        uid: 0,
        gid: 0,
        device: 0,
        size: 0,
        blocks: 0,
        accessed: Time::default(),
        modified: Time::default(),
        changed: Time::default(),
        target: None,
    };
    reply.entry(&holds, &file_attr(0, &nothing), 0);
}

fn slice(bytes: &[u8], offset: u64, size: u32) -> &[u8] {
    let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    let end = start
        .saturating_add(usize::try_from(size).unwrap_or(0))
        .min(bytes.len());
    bytes.get(start..end).unwrap_or_default()
}

impl Tree {
    /// The path of a node on the other machine.
    fn path(&self, root: &[u8], id: u64) -> Option<Vec<u8>> {
        let mut names = Vec::new();
        let mut at = id;
        while at != ROOT {
            let node = self.nodes.get(&at)?;
            names.push(node.name.as_bytes());
            at = node.parent;
            // A directory moved into itself by crossing notes has no path.
            if names.len() > 4096 {
                return None;
            }
        }
        let mut path = root.to_vec();
        for name in names.iter().rev() {
            if path.last() != Some(&b'/') {
                path.push(b'/');
            }
            path.extend_from_slice(name);
        }
        Some(path)
    }

    fn path_in(&self, root: &[u8], parent: u64, name: &OsStr) -> Option<Bytes> {
        let mut path = self.path(root, parent)?;
        if path.last() != Some(&b'/') {
            path.push(b'/');
        }
        path.extend_from_slice(name.as_bytes());
        Some(Bytes::from(path))
    }

    /// The number the kernel gets for an entry: the file's own, so that two
    /// names of one file are one file. A directory that is seen at a second
    /// place too (a bind mount over there) gets another, because the kernel
    /// allows a directory one place only.
    fn number(&self, parent: u64, name: &OsStr, attr: &Attr) -> u64 {
        if !is_directory(attr) {
            return attr.id;
        }
        let elsewhere = self.nodes.get(&attr.id).is_some_and(|node| {
            (node.parent != parent || node.name != name)
                && matches!(
                    self.listed.get(&node.parent),
                    Some(Listed::All(known))
                        if known.entries.get(&node.name).is_some_and(|entry| {
                            entry.attr.as_ref().is_some_and(|there| there.id == attr.id)
                        })
                )
        });
        if !elsewhere {
            return attr.id;
        }
        use std::hash::{Hash, Hasher};
        let mut hasher = std::hash::DefaultHasher::new();
        (attr.id, parent, name).hash(&mut hasher);
        hasher.finish() | 1 << 63
    }

    /// How long the kernel may keep what it is told of an entry in `parent`.
    /// Other names of the file can lie in directories nobody watches.
    fn holds(&self, parent: u64, attr: Option<&Attr>) -> Duration {
        let watched =
            matches!(self.listed.get(&parent), Some(Listed::All(known)) if known.watch.is_some());
        let elsewhere = attr.is_some_and(|attr| attr.links > 1 && !is_directory(attr));
        if watched && !elsewhere {
            WATCHED
        } else {
            UNWATCHED
        }
    }

    /// Counts the entry as given to the kernel.
    fn give(&mut self, parent: u64, name: &OsStr, attr: &Attr) -> u64 {
        let id = self.number(parent, name, attr);
        if let Some(Listed::All(known)) = self.listed.get_mut(&parent)
            && let Some(entry) = known.entries.get_mut(name)
        {
            entry.given = Some(id);
        }
        let node = self.nodes.entry(id).or_insert_with(|| Node {
            parent,
            name: name.to_owned(),
            attr: attr.clone(),
            at: Instant::now(),
            fresh: true,
            lookups: 0,
            read: false,
        });
        if node.attr.modified != attr.modified || node.attr.size != attr.size {
            node.read = false;
        }
        node.parent = parent;
        node.name = name.to_owned();
        node.attr = attr.clone();
        node.at = Instant::now();
        node.fresh = true;
        node.lookups += 1;
        id
    }

    fn unlist(&mut self, directory: u64) {
        if let Some(Listed::All(known)) = self.listed.remove(&directory) {
            self.entries = self.entries.saturating_sub(known.entries.len());
        }
    }

    /// Records what is now known of an entry. `entry` None: it is gone.
    fn record(&mut self, parent: u64, name: &OsStr, entry: Option<&Attr>) {
        if let Some(Listed::All(known)) = self.listed.get_mut(&parent) {
            let change = match entry {
                Some(attr) => match known.entries.get_mut(name) {
                    Some(entry) => {
                        entry.attr = Some(attr.clone());
                        false
                    }
                    None => known
                        .entries
                        .insert(name.to_owned(), attr.clone().into())
                        .is_none(),
                },
                None => {
                    if known.entries.remove(name).is_some() {
                        self.entries = self.entries.saturating_sub(1);
                    }
                    false
                }
            };
            self.entries += usize::from(change);
        }
    }

    /// The directory's own times change with its entries.
    fn touched(&mut self, directory: u64) {
        let Some(node) = self.nodes.get_mut(&directory) else {
            return;
        };
        node.fresh = false;
        let (parent, name) = (node.parent, node.name.clone());
        self.stale(parent, &name);
    }

    /// The entry has to be asked for again.
    fn stale(&mut self, parent: u64, name: &OsStr) {
        if let Some(Listed::All(known)) = self.listed.get_mut(&parent)
            && let Some(entry) = known.entries.get_mut(name)
        {
            entry.attr = None;
        }
    }
}

/// What the table says of a name.
enum Look {
    There(Attr),
    Absent,
    /// The name has to be asked for alone.
    Ask,
    /// The directory has to be listed first.
    List,
}

impl Shared {
    fn root(&self) -> &[u8] {
        self.root.get().map(Vec::as_slice).unwrap_or(b"/")
    }

    fn look(&self, tree: &Tree, parent: u64, name: &OsStr) -> Look {
        match tree.listed.get(&parent) {
            None => Look::List,
            Some(Listed::Single) => Look::Ask,
            Some(Listed::All(known)) if known.watch.is_none() && known.at.elapsed() > UNWATCHED => {
                Look::List
            }
            Some(Listed::All(known)) => match known.entries.get(name).map(|entry| &entry.attr) {
                None => Look::Absent,
                Some(None) => Look::Ask,
                // Its other names can lie in directories nobody watches.
                Some(Some(attr))
                    if attr.links > 1 && !is_directory(attr) && known.at.elapsed() > UNWATCHED =>
                {
                    Look::Ask
                }
                Some(Some(attr)) => Look::There(attr.clone()),
            },
        }
    }

    fn file(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    fn tell(&self, tell: Tell) {
        let _ = lock(&self.tell).send(tell);
    }

    /// Lists `directory` and then calls everyone who waits for it.
    fn list(self: &Arc<Self>, tree: &mut Tree, directory: u64, then: Waiting) {
        if let Some(waiting) = tree.asked.get_mut(&directory) {
            waiting.push(then);
            return;
        }
        tree.asked.insert(directory, vec![then]);
        let path = tree.path(self.root(), directory).unwrap_or_default();
        let shared = Arc::clone(self);
        self.peer.ask_then(
            Ask::List {
                path: Bytes::from(path),
            },
            move |answer| {
                let waiting = {
                    let mut tree = lock(&shared.tree);
                    tree.unlist(directory);
                    let listed = match answer {
                        Ok(Answer::Listing(listing)) => {
                            if let Some(watch) = listing.watch {
                                tree.watches.insert(watch, directory);
                            }
                            tree.entries += listing.entries.len();
                            Listed::All(Known {
                                entries: listing
                                    .entries
                                    .into_iter()
                                    .map(|(name, attr)| {
                                        (OsString::from_vec(name.into_vec()), attr.into())
                                    })
                                    .collect(),
                                watch: listing.watch,
                                at: Instant::now(),
                            })
                        }
                        Ok(_) | Err(_) => Listed::Single,
                    };
                    if tree.entries > ENTRIES_MAX {
                        let all: Vec<u64> = tree.listed.keys().copied().collect();
                        for other in all {
                            tree.unlist(other);
                        }
                    }
                    tree.listed.insert(directory, listed);
                    tree.asked.remove(&directory).unwrap_or_default()
                };
                for then in waiting {
                    then(&shared);
                }
            },
        );
    }

    fn look_up(self: &Arc<Self>, parent: u64, name: OsString, reply: ReplyEntry, again: bool) {
        let mut tree = lock(&self.tree);
        match self.look(&tree, parent, &name) {
            Look::There(attr) => {
                let id = tree.give(parent, &name, &attr);
                reply.entry(
                    &tree.holds(parent, Some(&attr)),
                    &file_attr(id, &attr),
                    attr.born,
                );
            }
            Look::Absent => absent(reply, tree.holds(parent, None)),
            Look::List if again => {
                self.list(
                    &mut tree,
                    parent,
                    Box::new(move |shared| shared.look_up(parent, name, reply, false)),
                );
            }
            Look::List | Look::Ask => {
                let Some(path) = tree.path_in(self.root(), parent, &name) else {
                    drop(tree);
                    reply.error(libc::ESTALE);
                    return;
                };
                drop(tree);
                let shared = Arc::clone(self);
                self.peer.ask_then(Ask::Stat { path }, move |answer| {
                    shared.found(parent, &name, answer, reply)
                });
            }
        }
    }

    /// Hands the kernel the entry an answer brought.
    fn found(&self, parent: u64, name: &OsStr, answer: Result<Answer, Errno>, reply: ReplyEntry) {
        let mut tree = lock(&self.tree);
        match answer {
            Ok(Answer::Attr(attr)) => {
                tree.record(parent, name, Some(&attr));
                let id = tree.give(parent, name, &attr);
                reply.entry(
                    &tree.holds(parent, Some(&attr)),
                    &file_attr(id, &attr),
                    attr.born,
                );
            }
            Ok(_) => reply.error(libc::EIO),
            Err(libc::ENOENT) => {
                tree.record(parent, name, None);
                absent(reply, tree.holds(parent, None));
            }
            Err(errno) => reply.error(errno),
        }
    }

    /// The directory itself was moved, removed or given other attributes.
    fn moved(&self, watch: i32) {
        let mut tree = lock(&self.tree);
        let Some(directory) = tree.watches.get(&watch).copied() else {
            return;
        };
        tree.touched(directory);
        tree.unlist(directory);
        drop(tree);
        self.tell(Tell::Contents(directory));
    }

    fn changed(&self, watch: i32, name: &OsStr, attr: Option<Attr>) {
        let mut tree = lock(&self.tree);
        let Some(directory) = tree.watches.get(&watch).copied() else {
            return;
        };
        let given = match tree.listed.get(&directory) {
            Some(Listed::All(known)) => known.entries.get(name).and_then(|entry| entry.given),
            // Its listing was dropped, and the kernel still has the name.
            Some(Listed::Single) | None => tree
                .nodes
                .iter()
                .find(|(_, node)| node.parent == directory && node.name == name)
                .map(|(id, _)| *id),
        };
        let node = given.and_then(|id| tree.nodes.get(&id));
        // The note of a write from here can come before its answer, which
        // brings the attributes as well.
        if let (Some(id), Some(node), Some(attr)) = (given, node, &attr)
            && node.attr.id == attr.id
            && lock(&self.writes)
                .get(&id)
                .is_some_and(|file| file.open > 0)
        {
            return;
        }
        // What was done from here is known here, and the kernel has it.
        if let (Some(node), Some(attr)) = (node, &attr)
            && node.fresh
            && (Attr {
                accessed: attr.accessed,
                ..node.attr.clone()
            }) == *attr
        {
            return;
        }
        let same_file = node
            .zip(attr.as_ref())
            .is_some_and(|(node, attr)| node.attr.id == attr.id);
        tree.record(directory, name, attr.as_ref());
        if !same_file {
            tree.touched(directory);
        }
        if let Some(node) = given.and_then(|id| tree.nodes.get_mut(&id)) {
            node.read = false;
            node.fresh = same_file;
            if let Some(attr) = attr.filter(|_| same_file) {
                node.attr = attr;
                node.at = Instant::now();
            }
        }
        drop(tree);
        if !same_file {
            self.tell(Tell::Entry(directory, name.to_owned()));
        }
        if let Some(id) = given {
            self.tell(Tell::Contents(id));
        }
    }

    fn forget_all(&self) {
        let known: Vec<(u64, u64, OsString)> = {
            let mut tree = lock(&self.tree);
            let listed: Vec<u64> = tree.listed.keys().copied().collect();
            for directory in listed {
                tree.unlist(directory);
            }
            for node in tree.nodes.values_mut() {
                node.fresh = false;
                node.read = false;
            }
            tree.nodes
                .iter()
                .map(|(id, node)| (*id, node.parent, node.name.clone()))
                .collect()
        };
        for (id, parent, name) in known {
            self.tell(Tell::Entry(parent, name));
            self.tell(Tell::Contents(id));
        }
    }

    fn path(&self, id: u64) -> Option<Bytes> {
        lock(&self.tree).path(self.root(), id).map(Bytes::from)
    }

    fn path_in(&self, parent: u64, name: &OsStr) -> Option<Bytes> {
        lock(&self.tree).path_in(self.root(), parent, name)
    }

    /// After a change made from here: what it did to an entry.
    fn made(&self, parent: u64, name: &OsStr, entry: Option<&Attr>) {
        let mut tree = lock(&self.tree);
        tree.record(parent, name, entry);
        tree.touched(parent);
    }

    /// The file was changed from here, and is now as `attr` says. Answers to
    /// two writes can cross: the later time is the true one.
    fn written(&self, id: u64, attr: Attr) {
        let mut tree = lock(&self.tree);
        let Some(node) = tree.nodes.get_mut(&id) else {
            return;
        };
        let time = |attr: &Attr| (attr.changed.seconds, attr.changed.nanos);
        if node.attr.id != attr.id || time(&node.attr) > time(&attr) {
            return;
        }
        node.attr = Attr {
            target: node.attr.target.take(),
            ..attr
        };
        node.at = Instant::now();
        node.fresh = true;
        let (parent, name, attr) = (node.parent, node.name.clone(), node.attr.clone());
        tree.record(parent, &name, Some(&attr));
    }

    /// Sends a write, and returns whether the program can go on at once.
    fn write(self: &Arc<Self>, id: u64, file: u64, offset: u64, bytes: &[u8], reply: ReplyWrite) {
        let size = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        let weight = u64::from(size);
        lock(&self.writes).entry(id).or_default().open += 1;
        let before = self.unconfirmed.fetch_add(weight, Ordering::SeqCst);
        // Beyond the limit the program waits for this write to be confirmed.
        let (now, later) = if before + weight <= UNCONFIRMED_MAX {
            (Some(reply), None)
        } else {
            (None, Some(reply))
        };
        let shared = Arc::clone(self);
        let ask = Ask::Write {
            file,
            offset,
            bytes: Bytes::from(bytes.to_vec()),
        };
        self.peer.ask_then(ask, move |answer| {
            shared.unconfirmed.fetch_sub(weight, Ordering::SeqCst);
            let refused = match answer {
                Ok(Answer::Written(attr)) => {
                    shared.written(id, attr);
                    None
                }
                Ok(_) => Some(libc::EIO),
                Err(errno) => Some(errno),
            };
            if let Some(reply) = later {
                match refused {
                    None => reply.written(size),
                    Some(errno) => reply.error(errno),
                }
            }
            shared.confirmed(id, refused);
        });
        if let Some(reply) = now {
            reply.written(size);
        }
    }

    /// A write to the file was confirmed or refused.
    fn confirmed(self: &Arc<Self>, id: u64, refused: Option<Errno>) {
        let mut writes = lock(&self.writes);
        let Some(file) = writes.get_mut(&id) else {
            return;
        };
        file.open = file.open.saturating_sub(1);
        if refused.is_some() {
            file.refused = refused;
        }
        if file.open > 0 {
            return;
        }
        let waiting = std::mem::take(&mut file.waiting);
        if file.refused.is_none() {
            writes.remove(&id);
        }
        drop(writes);
        for then in waiting {
            then(self);
        }
    }

    /// Runs `then` when all writes to the file so far are confirmed, now if
    /// there is none.
    fn after_writes(self: &Arc<Self>, id: u64, then: impl FnOnce(&Arc<Self>) + Send + 'static) {
        let mut writes = lock(&self.writes);
        match writes.get_mut(&id) {
            Some(file) if file.open > 0 => file.waiting.push(Box::new(then)),
            Some(_) | None => {
                drop(writes);
                then(self);
            }
        }
    }

    /// What home refused of the writes to the file, said once.
    fn refused(&self, id: u64) -> Option<Errno> {
        let mut writes = lock(&self.writes);
        let refused = writes.get_mut(&id)?.refused.take();
        if writes.get(&id).is_some_and(|file| file.open == 0) {
            writes.remove(&id);
        }
        refused
    }

    /// The file has to be asked for again.
    fn stale(&self, id: u64) {
        let mut tree = lock(&self.tree);
        let Some(node) = tree.nodes.get_mut(&id) else {
            return;
        };
        node.fresh = false;
        let (parent, name) = (node.parent, node.name.clone());
        tree.stale(parent, &name);
    }

    /// Whether the contents the kernel may have are not those of `attr`, which
    /// is recorded.
    fn differs(&self, id: u64, attr: &Attr) -> bool {
        let mut tree = lock(&self.tree);
        let Some(node) = tree.nodes.get_mut(&id) else {
            return true;
        };
        let differs = node.name.as_bytes().ends_with(SHARED_MEMORY)
            || node.attr.size != attr.size
            || node.attr.modified != attr.modified;
        node.attr = Attr {
            target: node.attr.target.take(),
            ..attr.clone()
        };
        node.at = Instant::now();
        differs
    }

    fn attributes(self: &Arc<Self>, id: u64, reply: ReplyAttr) {
        let path = {
            let tree = lock(&self.tree);
            if let Some(node) = tree.nodes.get(&id)
                && node.fresh
                && (node.attr.links <= 1
                    || is_directory(&node.attr)
                    || node.at.elapsed() <= UNWATCHED)
            {
                reply.attr(
                    &tree.holds(node.parent, Some(&node.attr)),
                    &file_attr(id, &node.attr),
                );
                return;
            }
            tree.path(self.root(), id)
        };
        let Some(path) = path else {
            reply.error(libc::ESTALE);
            return;
        };
        let shared = Arc::clone(self);
        self.peer.ask_then(
            Ask::Stat {
                path: Bytes::from(path),
            },
            move |answer| match answer {
                Ok(Answer::Attr(attr)) => shared.attributes_are(id, &attr, reply),
                Ok(_) => reply.error(libc::EIO),
                Err(errno) => shared.last_known(id, errno, reply),
            },
        );
    }

    fn attributes_are(&self, id: u64, attr: &Attr, reply: ReplyAttr) {
        let mut tree = lock(&self.tree);
        // Another file has the name by now: this one is only held open.
        if id != ROOT && attr.id != id && id >> 63 == 0 {
            drop(tree);
            self.last_known(id, libc::ESTALE, reply);
            return;
        }
        let mut holds = UNWATCHED;
        if let Some(node) = tree.nodes.get_mut(&id) {
            node.attr = attr.clone();
            node.at = Instant::now();
            node.fresh = true;
            let (parent, name) = (node.parent, node.name.clone());
            if id != ROOT {
                tree.record(parent, &name, Some(attr));
                holds = tree.holds(parent, Some(attr));
            }
        }
        reply.attr(&holds, &file_attr(id, attr));
    }

    /// A file without a name any more, open here, is as it was.
    fn last_known(&self, id: u64, errno: Errno, reply: ReplyAttr) {
        let tree = lock(&self.tree);
        match tree.nodes.get(&id) {
            Some(node) if matches!(errno, libc::ENOENT | libc::ESTALE) => {
                let mut attr = node.attr.clone();
                attr.links = 0;
                reply.attr(&UNWATCHED, &file_attr(id, &attr));
            }
            Some(_) | None => reply.error(errno),
        }
    }

    fn read(&self, file: u64, offset: u64, size: u32, reply: ReplyData) {
        {
            let mut early = lock(&self.early);
            match early.get_mut(&file) {
                Some(Early::Coming(waiting)) => {
                    waiting.push((offset, size, reply));
                    return;
                }
                Some(Early::Here(result, at)) if at.elapsed() <= UNWATCHED => {
                    match result {
                        Ok(bytes) => reply.data(slice(bytes, offset, size)),
                        Err(errno) => reply.error(*errno),
                    }
                    return;
                }
                Some(Early::Here(..)) => {
                    early.remove(&file);
                }
                None => {}
            }
        }
        self.peer.ask_then(
            Ask::Read {
                file,
                offset,
                length: size,
            },
            move |answer| match answer {
                Ok(Answer::Bytes(bytes)) => reply.data(&bytes),
                Ok(_) => reply.error(libc::EIO),
                Err(errno) => reply.error(errno),
            },
        );
    }

    /// Asks for the whole of a small file that was just opened.
    fn read_whole(self: &Arc<Self>, file: u64, size: u64) {
        lock(&self.early).insert(file, Early::Coming(Vec::new()));
        let shared = Arc::clone(self);
        let length = u32::try_from(size).unwrap_or(u32::MAX);
        self.peer.ask_then(
            Ask::Read {
                file,
                offset: 0,
                length,
            },
            move |answer| {
                let result = match answer {
                    Ok(Answer::Bytes(bytes)) => Ok(bytes),
                    Ok(_) => Err(libc::EIO),
                    Err(errno) => Err(errno),
                };
                let mut early = lock(&shared.early);
                // Closed before it came: the entry is gone, and nobody waits.
                let Some(place) = early.get_mut(&file) else {
                    return;
                };
                let before = std::mem::replace(place, Early::Here(result.clone(), Instant::now()));
                drop(early);
                if let Early::Coming(waiting) = before {
                    for (offset, size, reply) in waiting {
                        match &result {
                            Ok(bytes) => reply.data(slice(bytes, offset, size)),
                            Err(errno) => reply.error(*errno),
                        }
                    }
                }
            },
        );
    }

    /// What `readdir` shows of a directory, once every entry is known.
    fn open_directory(self: &Arc<Self>, id: u64, reply: ReplyOpen, again: bool) {
        let mut tree = lock(&self.tree);
        let ready = match tree.listed.get(&id) {
            Some(Listed::All(known)) => {
                (known.watch.is_some() || known.at.elapsed() <= UNWATCHED)
                    && known.entries.values().all(|entry| entry.attr.is_some())
            }
            Some(Listed::Single) | None => false,
        };
        if !ready && again {
            self.list(
                &mut tree,
                id,
                Box::new(move |shared| shared.open_directory(id, reply, false)),
            );
            return;
        }
        let mut shown = vec![
            (OsString::from("."), id, FileType::Directory, None),
            (
                OsString::from(".."),
                tree.nodes.get(&id).map_or(ROOT, |node| node.parent),
                FileType::Directory,
                None,
            ),
        ];
        match tree.listed.get(&id) {
            Some(Listed::All(known)) => {
                shown.extend(known.entries.iter().filter_map(|(name, entry)| {
                    let attr = entry.attr.as_ref()?;
                    Some((name.clone(), attr.id, kind(attr.mode), Some(attr.clone())))
                }));
            }
            Some(Listed::Single) | None => {
                let path = tree.path(self.root(), id).unwrap_or_default();
                drop(tree);
                // The reason, which the listing did not keep.
                self.peer.ask_then(
                    Ask::List {
                        path: Bytes::from(path),
                    },
                    move |answer| {
                        reply.error(answer.err().unwrap_or(libc::EIO));
                    },
                );
                return;
            }
        }
        let watched = tree.holds(id, None) == WATCHED;
        drop(tree);
        let handle = self.file();
        lock(&self.directories).insert(handle, Arc::new(shown));
        reply.opened(
            handle,
            if watched {
                FOPEN_CACHE_DIR | FOPEN_KEEP_CACHE
            } else {
                0
            },
        );
    }

    fn entry_made(self: &Arc<Self>, parent: u64, name: OsString, ask: Ask, reply: ReplyEntry) {
        let shared = Arc::clone(self);
        self.peer.ask_then(ask, move |answer| {
            if let Ok(Answer::Attr(attr)) = &answer {
                shared.made(parent, &name, Some(attr));
            }
            shared.found(parent, &name, answer, reply);
        });
    }

    fn entry_removed(self: &Arc<Self>, parent: u64, name: OsString, ask: Ask, reply: ReplyEmpty) {
        let shared = Arc::clone(self);
        self.peer.ask_then(ask, move |answer| match answer {
            Ok(_) => {
                shared.made(parent, &name, None);
                reply.ok();
            }
            Err(errno) => reply.error(errno),
        });
    }

    fn run(&self, mut session: fuser::Session<View>) -> std::io::Result<()> {
        let _ = self.notifier.set(session.notifier());
        session.run()
    }

    fn empty(&self, ask: Ask, reply: ReplyEmpty) {
        self.peer.ask_then(ask, move |answer| match answer {
            Ok(_) => reply.ok(),
            Err(errno) => reply.error(errno),
        });
    }
}

/// Passes on what the kernel is to be told, each change twice (see [`AGAIN`]).
fn tell_kernel(told: &mpsc::Receiver<Tell>, kernel: &OnceLock<Notifier>) {
    let mut again: std::collections::VecDeque<(Instant, Tell)> = std::collections::VecDeque::new();
    loop {
        let next = match again.front() {
            Some((due, _)) => {
                match told.recv_timeout(due.saturating_duration_since(Instant::now())) {
                    Ok(tell) => Some(tell),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
            None => match told.recv() {
                Ok(tell) => Some(tell),
                Err(mpsc::RecvError) => return,
            },
        };
        let first = next.is_some();
        let Some(tell) = next.or_else(|| again.pop_front().map(|(_, tell)| tell)) else {
            continue;
        };
        // The kernel may know nothing of it: then there is nothing to drop.
        match (&tell, kernel.get()) {
            (Tell::Entry(parent, name), Some(kernel)) => {
                let _ = kernel.inval_entry(*parent, name);
            }
            (Tell::Contents(id), Some(kernel)) => {
                let _ = kernel.inval_inode(*id, 0, 0);
            }
            (Tell::Entry(..) | Tell::Contents(_), None) => {}
            (Tell::Locked(_), _) => {
                if let Tell::Locked(reply) = tell {
                    reply.ok();
                }
                continue;
            }
        }
        if first {
            again.push_back((Instant::now() + AGAIN, tell));
        }
    }
}

impl View {
    /// The files of the other end of `peer`, and what has to serve that peer so
    /// the view learns of changes; `files` answers its asks.
    pub fn new(peer: Arc<Peer>, files: Arc<dyn Serve>) -> (Self, Notes) {
        let (tell, told) = mpsc::channel();
        let notifier = Arc::new(OnceLock::<Notifier>::new());
        // The kernel can hold a directory while it waits for an answer here, and
        // a note about that directory waits too, so notes have their own thread.
        let kernel = Arc::clone(&notifier);
        let _ = std::thread::Builder::new()
            .name("kernel-notes".to_owned())
            .spawn(move || tell_kernel(&told, &kernel));
        let shared = Arc::new(Shared {
            peer,
            root: OnceLock::new(),
            tree: Mutex::default(),
            early: Mutex::default(),
            writes: Mutex::default(),
            unconfirmed: AtomicU64::new(0),
            directories: Mutex::default(),
            next: AtomicU64::new(1),
            notifier,
            tell: Mutex::new(tell),
        });
        (Self(Arc::clone(&shared)), Notes { shared, files })
    }

    /// Serves the kernel on `device`, which is mounted, until it is unmounted;
    /// its root is `root` of the other machine.
    pub fn serve(self, root: &Path, device: std::os::fd::OwnedFd) -> std::io::Result<()> {
        let shared = self.with_root(root)?;
        let session = fuser::Session::from_fd(self, device, fuser::SessionACL::All);
        shared.run(session)
    }

    /// Mounts `root` of the other machine at `place` for this user, and serves it.
    pub fn mount(self, root: &Path, place: &Path) -> std::io::Result<()> {
        use fuser::MountOption;
        let shared = self.with_root(root)?;
        let options = [
            MountOption::FSName("kwin-mcp".to_owned()),
            MountOption::NoSuid,
            MountOption::NoDev,
            MountOption::DefaultPermissions,
        ];
        let session = fuser::Session::new(self, place, &options)?;
        shared.run(session)
    }

    /// Reads the root, which the kernel never looks up.
    fn with_root(&self, root: &Path) -> std::io::Result<Arc<Shared>> {
        let shared = Arc::clone(&self.0);
        let root = root.as_os_str().as_bytes().to_vec();
        let _ = shared.root.set(root.clone());
        let root = Bytes::from(root);
        let Ok(Answer::Attr(attr)) = shared.peer.ask(Ask::Stat { path: root }) else {
            return Err(std::io::Error::other(
                "the other end does not show its root",
            ));
        };
        lock(&shared.tree).nodes.insert(
            ROOT,
            Node {
                parent: ROOT,
                name: OsString::new(),
                attr,
                at: Instant::now(),
                fresh: true,
                lookups: 1,
                read: false,
            },
        );
        Ok(shared)
    }
}

impl Filesystem for View {
    fn init(
        &mut self,
        _request: &Request<'_>,
        config: &mut KernelConfig,
    ) -> Result<(), libc::c_int> {
        let _ = config.add_capabilities(
            FUSE_ASYNC_READ
                | FUSE_CACHE_SYMLINKS
                | FUSE_DO_READDIRPLUS
                | FUSE_PARALLEL_DIROPS
                | FUSE_POSIX_LOCKS
                | FUSE_READDIRPLUS_AUTO,
        );
        let _ = config.set_max_write(MAX_WRITE);
        let _ = config.set_max_readahead(MAX_WRITE);
        let _ = config.set_max_background(128);
        let _ = config.set_congestion_threshold(96);
        Ok(())
    }

    fn lookup(&mut self, _request: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        self.0.look_up(parent, name.to_owned(), reply, true);
    }

    fn forget(&mut self, _request: &Request<'_>, id: u64, count: u64) {
        let mut tree = lock(&self.0.tree);
        let Some(node) = tree.nodes.get_mut(&id) else {
            return;
        };
        node.lookups = node.lookups.saturating_sub(count);
        if node.lookups == 0 && id != ROOT {
            tree.nodes.remove(&id);
            // Its path is gone with it, and so is what a listing is found by.
            tree.unlist(id);
        }
    }

    fn getattr(&mut self, _request: &Request<'_>, id: u64, _file: Option<u64>, reply: ReplyAttr) {
        self.0
            .after_writes(id, move |shared| shared.attributes(id, reply));
    }

    fn setattr(
        &mut self,
        _request: &Request<'_>,
        id: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        accessed: Option<TimeOrNow>,
        modified: Option<TimeOrNow>,
        _changed: Option<SystemTime>,
        file: Option<u64>,
        _created: Option<SystemTime>,
        _change_time: Option<SystemTime>,
        _backup_time: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        let Some(path) = self.0.path(id) else {
            reply.error(libc::ESTALE);
            return;
        };
        let change = SetAttr {
            mode,
            uid,
            gid,
            size,
            accessed: accessed.map(set_time),
            modified: modified.map(set_time),
        };
        self.0.after_writes(id, move |shared| {
            let peer = Arc::clone(&shared.peer);
            let shared = Arc::clone(shared);
            peer.ask_then(
                Ask::Change { path, file, change },
                move |answer| match answer {
                    Ok(Answer::Attr(attr)) => shared.attributes_are(id, &attr, reply),
                    Ok(_) => reply.error(libc::EIO),
                    Err(errno) => reply.error(errno),
                },
            );
        });
    }

    fn readlink(&mut self, _request: &Request<'_>, id: u64, reply: ReplyData) {
        let known = lock(&self.0.tree)
            .nodes
            .get(&id)
            .filter(|node| node.fresh)
            .and_then(|node| node.attr.target.clone());
        if let Some(target) = known {
            reply.data(&target);
            return;
        }
        let Some(path) = self.0.path(id) else {
            reply.error(libc::ESTALE);
            return;
        };
        self.0
            .peer
            .ask_then(Ask::Stat { path }, move |answer| match answer {
                Ok(Answer::Attr(Attr {
                    target: Some(target),
                    ..
                })) => reply.data(&target),
                Ok(_) => reply.error(libc::EINVAL),
                Err(errno) => reply.error(errno),
            });
    }

    fn mknod(
        &mut self,
        _request: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        device: u32,
        reply: ReplyEntry,
    ) {
        let Some(path) = self.0.path_in(parent, name) else {
            reply.error(libc::ESTALE);
            return;
        };
        self.0.entry_made(
            parent,
            name.to_owned(),
            Ask::MakeNode { path, mode, device },
            reply,
        );
    }

    fn mkdir(
        &mut self,
        _request: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let Some(path) = self.0.path_in(parent, name) else {
            reply.error(libc::ESTALE);
            return;
        };
        self.0.entry_made(
            parent,
            name.to_owned(),
            Ask::MakeDirectory { path, mode },
            reply,
        );
    }

    fn unlink(&mut self, _request: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(path) = self.0.path_in(parent, name) else {
            reply.error(libc::ESTALE);
            return;
        };
        self.0
            .entry_removed(parent, name.to_owned(), Ask::Remove { path }, reply);
    }

    fn rmdir(&mut self, _request: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(path) = self.0.path_in(parent, name) else {
            reply.error(libc::ESTALE);
            return;
        };
        self.0.entry_removed(
            parent,
            name.to_owned(),
            Ask::RemoveDirectory { path },
            reply,
        );
    }

    fn symlink(
        &mut self,
        _request: &Request<'_>,
        parent: u64,
        name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        let Some(path) = self.0.path_in(parent, name) else {
            reply.error(libc::ESTALE);
            return;
        };
        let target = Bytes::from(target.as_os_str().as_bytes().to_vec());
        self.0.entry_made(
            parent,
            name.to_owned(),
            Ask::MakeSymlink { path, target },
            reply,
        );
    }

    fn rename(
        &mut self,
        _request: &Request<'_>,
        parent: u64,
        name: &OsStr,
        new_parent: u64,
        new_name: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        let (Some(from), Some(to)) = (
            self.0.path_in(parent, name),
            self.0.path_in(new_parent, new_name),
        ) else {
            reply.error(libc::ESTALE);
            return;
        };
        let (name, new_name) = (name.to_owned(), new_name.to_owned());
        let shared = Arc::clone(&self.0);
        self.0.peer.ask_then(
            Ask::Rename { from, to, flags },
            move |answer| match answer {
                Ok(_) => {
                    {
                        let mut tree = lock(&shared.tree);
                        // Both names are asked for again; the node goes along, so
                        // open files and directories below it keep their path.
                        let moved = tree
                            .nodes
                            .iter()
                            .find(|(_, node)| node.parent == parent && node.name == name)
                            .map(|(id, _)| *id);
                        if let Some(node) = moved.and_then(|id| tree.nodes.get_mut(&id)) {
                            node.parent = new_parent;
                            node.name = new_name.clone();
                            node.fresh = false;
                        }
                        for (directory, name) in [(parent, &name), (new_parent, &new_name)] {
                            if let Some(Listed::All(known)) = tree.listed.get_mut(&directory)
                                && known
                                    .entries
                                    .insert(name.clone(), Entry::default())
                                    .is_none()
                            {
                                tree.entries += 1;
                            }
                            tree.touched(directory);
                        }
                    }
                    reply.ok();
                }
                Err(errno) => reply.error(errno),
            },
        );
    }

    fn link(
        &mut self,
        _request: &Request<'_>,
        id: u64,
        parent: u64,
        name: &OsStr,
        reply: ReplyEntry,
    ) {
        let (Some(path), Some(to)) = (self.0.path(id), self.0.path_in(parent, name)) else {
            reply.error(libc::ESTALE);
            return;
        };
        self.0
            .entry_made(parent, name.to_owned(), Ask::MakeLink { path, to }, reply);
    }

    fn open(&mut self, _request: &Request<'_>, id: u64, flags: i32, reply: ReplyOpen) {
        let (path, whole) = {
            let mut tree = lock(&self.0.tree);
            let path = tree.path(self.0.root(), id).map(Bytes::from);
            let whole = tree.nodes.get_mut(&id).and_then(|node| {
                let first = !std::mem::replace(&mut node.read, true);
                let size = node.attr.size;
                (first && node.fresh && size > 0 && size <= WHOLE).then_some(size)
            });
            (path, whole)
        };
        let Some(path) = path else {
            reply.error(libc::ESTALE);
            return;
        };
        let file = self.0.file();
        let ask = Ask::Open { file, path, flags };
        if flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_TRUNC != 0 {
            let shared = Arc::clone(&self.0);
            self.0.peer.ask_then(ask, move |answer| match answer {
                Ok(_) => {
                    if flags & libc::O_TRUNC != 0 {
                        shared.stale(id);
                    }
                    reply.opened(file, FOPEN_KEEP_CACHE);
                }
                Err(errno) => reply.error(errno),
            });
            return;
        }
        // The kernel has checked the rights; a file that cannot be opened all
        // the same says so when it is read.
        let shared = Arc::clone(&self.0);
        self.0.peer.ask_then(ask, move |answer| {
            if let Err(errno) = answer {
                let path = shared.path(id).unwrap_or_default();
                let error = std::io::Error::from_raw_os_error(errno);
                eprintln!("files: open {}: {error}", String::from_utf8_lossy(&path));
            }
        });
        if let Some(size) = whole {
            self.0.read_whole(file, size);
        }
        reply.opened(file, FOPEN_KEEP_CACHE);
    }

    fn read(
        &mut self,
        _request: &Request<'_>,
        id: u64,
        file: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _owner: Option<u64>,
        reply: ReplyData,
    ) {
        let offset = u64::try_from(offset).unwrap_or(0);
        self.0
            .after_writes(id, move |shared| shared.read(file, offset, size, reply));
    }

    fn write(
        &mut self,
        _request: &Request<'_>,
        id: u64,
        file: u64,
        offset: i64,
        bytes: &[u8],
        _write_flags: u32,
        _flags: i32,
        _owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        self.0
            .write(id, file, u64::try_from(offset).unwrap_or(0), bytes, reply);
    }

    /// Whoever closes a file learns whether its writes arrived.
    fn flush(
        &mut self,
        _request: &Request<'_>,
        id: u64,
        _file: u64,
        _owner: u64,
        reply: ReplyEmpty,
    ) {
        self.0
            .after_writes(id, move |shared| match shared.refused(id) {
                None => reply.ok(),
                Some(errno) => reply.error(errno),
            });
    }

    fn release(
        &mut self,
        _request: &Request<'_>,
        _id: u64,
        file: u64,
        _flags: i32,
        _owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        lock(&self.0.early).remove(&file);
        self.0.peer.ask_then(Ask::Close { file }, |_| {});
        reply.ok();
    }

    fn fsync(&mut self, _request: &Request<'_>, id: u64, file: u64, data: bool, reply: ReplyEmpty) {
        self.0
            .after_writes(id, move |shared| match shared.refused(id) {
                None => shared.empty(Ask::Sync { file, data }, reply),
                Some(errno) => reply.error(errno),
            });
    }

    fn opendir(&mut self, _request: &Request<'_>, id: u64, _flags: i32, reply: ReplyOpen) {
        self.0.open_directory(id, reply, true);
    }

    fn readdir(
        &mut self,
        _request: &Request<'_>,
        _id: u64,
        handle: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let shown = lock(&self.0.directories).get(&handle).cloned();
        let Some(shown) = shown else {
            reply.error(libc::EBADF);
            return;
        };
        let from = usize::try_from(offset).unwrap_or(0);
        for (place, (name, id, kind, _)) in shown.iter().enumerate().skip(from) {
            let next = i64::try_from(place + 1).unwrap_or(i64::MAX);
            if reply.add(*id, next, *kind, name) {
                break;
            }
        }
        reply.ok();
    }

    /// The entries with what the kernel would look up of each next.
    fn readdirplus(
        &mut self,
        _request: &Request<'_>,
        directory: u64,
        handle: u64,
        offset: i64,
        mut reply: ReplyDirectoryPlus,
    ) {
        let shown = lock(&self.0.directories).get(&handle).cloned();
        let Some(shown) = shown else {
            reply.error(libc::EBADF);
            return;
        };
        let from = usize::try_from(offset).unwrap_or(0);
        let mut tree = lock(&self.0.tree);
        for (place, (name, id, _, attr)) in shown.iter().enumerate().skip(from) {
            let next = i64::try_from(place + 1).unwrap_or(i64::MAX);
            // The entry of a name that has changed since is not to be kept.
            let current = matches!(tree.listed.get(&directory), Some(Listed::All(known))
                if known.entries.get(name).is_some_and(|entry| entry.attr.is_some()));
            let full = match attr {
                None => {
                    let own = tree.nodes.get(&directory).map(|node| node.attr.clone());
                    let Some(own) = own else { break };
                    reply.add(*id, next, name, &Duration::ZERO, &file_attr(*id, &own), 0)
                }
                Some(attr) => {
                    let id = tree.number(directory, name, attr);
                    let holds = if current {
                        tree.holds(directory, Some(attr))
                    } else {
                        Duration::ZERO
                    };
                    let full = reply.add(id, next, name, &holds, &file_attr(id, attr), attr.born);
                    if !full {
                        tree.give(directory, name, attr);
                    }
                    full
                }
            };
            if full {
                break;
            }
        }
        drop(tree);
        reply.ok();
    }

    fn releasedir(
        &mut self,
        _request: &Request<'_>,
        _id: u64,
        handle: u64,
        _flags: i32,
        reply: ReplyEmpty,
    ) {
        lock(&self.0.directories).remove(&handle);
        reply.ok();
    }

    fn statfs(&mut self, _request: &Request<'_>, id: u64, reply: ReplyStatfs) {
        let Some(path) = self.0.path(id) else {
            reply.error(libc::ESTALE);
            return;
        };
        self.0
            .peer
            .ask_then(Ask::Space { path }, move |answer| match answer {
                Ok(Answer::Space {
                    blocks,
                    free,
                    available,
                    files,
                    files_free,
                    block,
                    name,
                    fragment,
                }) => {
                    reply.statfs(
                        blocks, free, available, files, files_free, block, name, fragment,
                    );
                }
                Ok(_) => reply.error(libc::EIO),
                Err(errno) => reply.error(errno),
            });
    }

    fn create(
        &mut self,
        _request: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let Some(path) = self.0.path_in(parent, name) else {
            reply.error(libc::ESTALE);
            return;
        };
        let (file, name) = (self.0.file(), name.to_owned());
        let shared = Arc::clone(&self.0);
        self.0.peer.ask_then(
            Ask::Create {
                file,
                path,
                flags,
                mode,
            },
            move |answer| match answer {
                Ok(Answer::Attr(attr)) => {
                    shared.made(parent, &name, Some(&attr));
                    let mut tree = lock(&shared.tree);
                    let id = tree.give(parent, &name, &attr);
                    if let Some(node) = tree.nodes.get_mut(&id) {
                        node.read = true;
                    }
                    let holds = tree.holds(parent, Some(&attr));
                    reply.created(
                        &holds,
                        &file_attr(id, &attr),
                        attr.born,
                        file,
                        FOPEN_KEEP_CACHE,
                    );
                }
                Ok(_) => reply.error(libc::EIO),
                Err(errno) => reply.error(errno),
            },
        );
    }

    fn getlk(
        &mut self,
        _request: &Request<'_>,
        _id: u64,
        file: u64,
        _owner: u64,
        start: u64,
        end: u64,
        kind: i32,
        pid: u32,
        reply: ReplyLock,
    ) {
        let lock = Lock {
            kind,
            start,
            end,
            pid,
        };
        self.0
            .peer
            .ask_then(Ask::GetLock { file, lock }, move |answer| match answer {
                Ok(Answer::Lock(lock)) => reply.locked(lock.start, lock.end, lock.kind, lock.pid),
                Ok(_) => reply.error(libc::EIO),
                Err(errno) => reply.error(errno),
            });
    }

    /// A program that takes a lock wants to see what the last holder wrote, so
    /// the kernel forgets the contents first where they changed.
    fn setlk(
        &mut self,
        _request: &Request<'_>,
        id: u64,
        file: u64,
        _owner: u64,
        start: u64,
        end: u64,
        kind: i32,
        _pid: u32,
        wait: bool,
        reply: ReplyEmpty,
    ) {
        let lock = Lock {
            kind,
            start,
            end,
            pid: 0,
        };
        // The next holder of the lock is to find what was written under it.
        self.0.after_writes(id, move |shared| {
            let peer = Arc::clone(&shared.peer);
            let shared = Arc::clone(shared);
            peer.ask_then(
                Ask::SetLock { file, lock, wait },
                move |answer| match answer {
                    Ok(Answer::Attr(attr)) => {
                        if kind != libc::F_UNLCK && shared.differs(id, &attr) {
                            shared.tell(Tell::Contents(id));
                        }
                        shared.tell(Tell::Locked(reply));
                    }
                    Ok(_) => reply.error(libc::EIO),
                    Err(errno) => reply.error(errno),
                },
            );
        });
    }
}
