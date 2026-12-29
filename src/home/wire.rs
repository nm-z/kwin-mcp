//! The connection between the home machine and a machine that lends it its
//! processor and memory (#1163).
//!
//! Both ends ask and answer on one byte stream, the input and output of an ssh
//! that the home machine opened. A frame is its length (u32, little endian) and
//! one [`Message`]. Asks are answered in any order. What must happen in the
//! order of arrival, naming an open file, is done by [`Serve::take`] on the
//! thread that reads the stream; the work itself runs on a pool. Nobody waits
//! to send: a thread of its own writes the stream, so the two ends can never
//! both wait for the other to read.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};

pub type Bytes = serde_bytes::ByteBuf;
/// The error of an ask: an errno of the machine that answers.
pub type Errno = i32;

/// A frame larger than this is a broken stream.
const FRAME_MAX: u32 = 256 << 20;
/// Threads that answer asks about files. A read of a slow disk holds one.
const WORKERS: usize = 16;
/// Bytes one tunnel may have under way before the other end has passed them on.
const TUNNEL_WINDOW: usize = 1 << 20;
const TUNNEL_CHUNK: usize = 64 << 10;

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Time {
    pub seconds: i64,
    pub nanos: u32,
}

/// What `lstat` says of a file, and what tells it from a later file with the
/// same number.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attr {
    /// The file's number, different on each file system of the machine.
    pub id: u64,
    /// When the file was made: a number is given to a new file again.
    pub born: u64,
    pub mode: u32,
    pub links: u32,
    pub uid: u32,
    pub gid: u32,
    pub device: u32,
    pub size: u64,
    pub blocks: u64,
    pub accessed: Time,
    pub modified: Time,
    pub changed: Time,
    /// Where a symlink leads.
    pub target: Option<Bytes>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SetAttr {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub size: Option<u64>,
    pub accessed: Option<SetTime>,
    pub modified: Option<SetTime>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum SetTime {
    Now,
    At(Time),
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Lock {
    /// F_RDLCK, F_WRLCK or F_UNLCK.
    pub kind: i32,
    pub start: u64,
    /// The last byte, `u64::MAX` for the end of the file.
    pub end: u64,
    pub pid: u32,
}

/// Paths are absolute paths of the machine that answers. `file` is a number
/// the asking end gave to an open file.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Ask {
    List {
        path: Bytes,
    },
    Stat {
        path: Bytes,
    },
    Open {
        file: u64,
        path: Bytes,
        flags: i32,
    },
    Create {
        file: u64,
        path: Bytes,
        flags: i32,
        mode: u32,
    },
    Read {
        file: u64,
        offset: u64,
        length: u32,
    },
    Write {
        file: u64,
        offset: u64,
        bytes: Bytes,
    },
    Sync {
        file: u64,
        data: bool,
    },
    Close {
        file: u64,
    },
    GetLock {
        file: u64,
        lock: Lock,
    },
    /// Answered with the file's attributes, as it is once the lock is held.
    SetLock {
        file: u64,
        lock: Lock,
        wait: bool,
    },
    Change {
        path: Bytes,
        file: Option<u64>,
        change: SetAttr,
    },
    MakeDirectory {
        path: Bytes,
        mode: u32,
    },
    MakeNode {
        path: Bytes,
        mode: u32,
        device: u32,
    },
    MakeSymlink {
        path: Bytes,
        target: Bytes,
    },
    MakeLink {
        path: Bytes,
        to: Bytes,
    },
    Remove {
        path: Bytes,
    },
    RemoveDirectory {
        path: Bytes,
    },
    Rename {
        from: Bytes,
        to: Bytes,
        flags: u32,
    },
    Space {
        path: Bytes,
    },
    /// Joins tunnel `tunnel` to a socket of the answering machine.
    Connect {
        tunnel: u64,
        to: Endpoint,
    },
    /// A question to the program itself, in JSON.
    Call {
        name: String,
        arguments: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Endpoint {
    Unix(Bytes),
    /// A port of the loopback, IPv4 or IPv6.
    Port {
        port: u16,
        v6: bool,
    },
    /// A security key, by its node.
    Key(Bytes),
    /// No socket: the lock on this file, held until the tunnel ends.
    Lock(Bytes),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Listing {
    pub entries: Vec<(Bytes, Attr)>,
    /// Names this directory in [`Note::Changed`]. None when nobody watches it,
    /// and then the listing holds for a moment only.
    pub watch: Option<i32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Answer {
    Done,
    Listing(Listing),
    Attr(Attr),
    Bytes(Bytes),
    Lock(Lock),
    /// The file's attributes since the write.
    Written(Attr),
    Space {
        blocks: u64,
        free: u64,
        available: u64,
        files: u64,
        files_free: u64,
        block: u32,
        name: u32,
        fragment: u32,
    },
    Text(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Note {
    /// Something happened to an entry of a listed directory, which is now as
    /// `attr` says, or gone.
    Changed {
        watch: i32,
        name: Bytes,
        attr: Option<Attr>,
    },
    /// Something happened to a listed directory itself.
    Moved {
        watch: i32,
    },
    /// Events were lost: nothing that was listed or read holds any more.
    Everything,
    Data {
        tunnel: u64,
        bytes: Bytes,
    },
    /// The sender of these bytes sends no more.
    End {
        tunnel: u64,
    },
    /// So many bytes of the tunnel have been passed on.
    Passed {
        tunnel: u64,
        bytes: u32,
    },
}

#[derive(Serialize, Deserialize)]
enum Message {
    Ask {
        id: u64,
        ask: Ask,
    },
    Answer {
        id: u64,
        answer: Result<Answer, Errno>,
    },
    Note(Note),
}

/// What answers the asks of the other end.
pub trait Serve: Send + Sync + 'static {
    /// Called in the order the asks arrived; the work it returns is done later.
    fn take(&self, ask: Ask) -> Work;
    fn note(&self, note: Note);
}

pub type Work = Box<dyn FnOnce() -> Result<Answer, Errno> + Send>;
type Then = Box<dyn FnOnce(Result<Answer, Errno>) + Send>;

/// One end of the connection.
pub struct Peer {
    out: mpsc::Sender<Vec<u8>>,
    waiting: Mutex<HashMap<u64, Then>>,
    next: AtomicU64,
    ended: AtomicBool,
    tunnels: Mutex<HashMap<u64, Arc<Tunnel>>>,
    /// Added to the numbers of tunnels, so the two ends never give the same.
    side: u64,
}

/// A connection of two sockets on the two machines.
struct Tunnel {
    /// Bytes for the socket here; None ends its writer.
    arrived: Mutex<mpsc::Sender<Option<Vec<u8>>>>,
    room: Mutex<usize>,
    more_room: Condvar,
}

impl Peer {
    /// `home` is true on the home machine.
    pub fn new(mut stream: impl Write + Send + 'static, home: bool) -> Arc<Self> {
        let (out, frames) = mpsc::channel::<Vec<u8>>();
        let _ = std::thread::Builder::new()
            .name("writer".to_owned())
            .spawn(move || {
                for frame in frames {
                    if stream
                        .write_all(&frame)
                        .and_then(|()| stream.flush())
                        .is_err()
                    {
                        // The end of the connection shows in what is read.
                        return;
                    }
                }
            });
        Arc::new(Self {
            out,
            waiting: Mutex::default(),
            next: AtomicU64::new(1),
            ended: AtomicBool::new(false),
            tunnels: Mutex::default(),
            side: u64::from(home),
        })
    }

    fn send(&self, message: &Message) -> std::io::Result<()> {
        let mut frame = vec![0; 4];
        frame = postcard::to_extend(message, frame).map_err(std::io::Error::other)?;
        let length = u32::try_from(frame.len() - 4).map_err(std::io::Error::other)?;
        if let Some(head) = frame.get_mut(..4) {
            head.copy_from_slice(&length.to_le_bytes());
        }
        self.out.send(frame).map_err(std::io::Error::other)
    }

    /// Asks, and calls `then` with the answer on the thread that reads the
    /// stream, so `then` must not ask and wait.
    pub fn ask_then(&self, ask: Ask, then: impl FnOnce(Result<Answer, Errno>) + Send + 'static) {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        lock(&self.waiting).insert(id, Box::new(then));
        // The end of the connection may have emptied the table before.
        let refused =
            self.ended.load(Ordering::SeqCst) || self.send(&Message::Ask { id, ask }).is_err();
        if refused && let Some(then) = lock(&self.waiting).remove(&id) {
            then(Err(libc::EIO));
        }
    }

    pub fn ask(&self, ask: Ask) -> Result<Answer, Errno> {
        let (sender, receiver) = mpsc::sync_channel(1);
        self.ask_then(ask, move |answer| {
            let _ = sender.send(answer);
        });
        receiver.recv().unwrap_or(Err(libc::EIO))
    }

    pub fn tell(&self, note: Note) {
        let _ = self.send(&Message::Note(note));
    }

    /// Reads the stream until it ends. Every ask still open then fails.
    pub fn run(self: &Arc<Self>, input: impl Read, serve: &Arc<dyn Serve>) -> std::io::Result<()> {
        let (jobs, queue) = mpsc::channel::<(u64, Work)>();
        let queue = Arc::new(Mutex::new(queue));
        for number in 0..WORKERS {
            let (queue, peer) = (Arc::clone(&queue), Arc::clone(self));
            std::thread::Builder::new()
                .name(format!("answer-{number}"))
                .spawn(move || {
                    loop {
                        let job = lock(&queue).recv();
                        let Ok((id, work)) = job else { return };
                        let answer = work();
                        let _ = peer.send(&Message::Answer { id, answer });
                    }
                })?;
        }
        let ended = self.read(input, serve, &jobs);
        self.ended.store(true, Ordering::SeqCst);
        let waiting = std::mem::take(&mut *lock(&self.waiting));
        for then in waiting.into_values() {
            then(Err(libc::EIO));
        }
        for tunnel in std::mem::take(&mut *lock(&self.tunnels)).into_values() {
            let _ = lock(&tunnel.arrived).send(None);
            *lock(&tunnel.room) = usize::MAX / 2;
            tunnel.more_room.notify_all();
        }
        ended
    }

    /// Answers an ask that may wait for something else than the disk: on a
    /// thread of its own, so it holds up no other.
    fn answer_apart(self: &Arc<Self>, id: u64, work: Work) {
        let peer = Arc::clone(self);
        let started = std::thread::Builder::new()
            .name("answer".to_owned())
            .spawn(move || {
                let answer = work();
                let _ = peer.send(&Message::Answer { id, answer });
            });
        if started.is_err() {
            let _ = self.send(&Message::Answer {
                id,
                answer: Err(libc::EAGAIN),
            });
        }
    }

    fn read(
        self: &Arc<Self>,
        input: impl Read,
        serve: &Arc<dyn Serve>,
        jobs: &mpsc::Sender<(u64, Work)>,
    ) -> std::io::Result<()> {
        let mut input = std::io::BufReader::with_capacity(256 << 10, input);
        let mut frame = Vec::new();
        loop {
            let mut head = [0; 4];
            if let Err(error) = input.read_exact(&mut head) {
                return if error.kind() == std::io::ErrorKind::UnexpectedEof {
                    Ok(())
                } else {
                    Err(error)
                };
            }
            let length = u32::from_le_bytes(head);
            if length > FRAME_MAX {
                return Err(std::io::Error::other(format!("a frame of {length} bytes")));
            }
            frame.resize(usize::try_from(length).map_err(std::io::Error::other)?, 0);
            input.read_exact(&mut frame)?;
            match postcard::from_bytes(&frame).map_err(std::io::Error::other)? {
                Message::Ask { id, ask } => {
                    let waits = matches!(
                        ask,
                        Ask::Call { .. } | Ask::Connect { .. } | Ask::SetLock { wait: true, .. }
                    );
                    let work = serve.take(ask);
                    if waits {
                        self.answer_apart(id, work);
                    } else {
                        let _ = jobs.send((id, work));
                    }
                }
                Message::Answer { id, answer } => {
                    let then = lock(&self.waiting).remove(&id);
                    if let Some(then) = then {
                        then(answer);
                    }
                }
                Message::Note(note) => self.noted(note, serve),
            }
        }
    }

    fn noted(&self, note: Note, serve: &Arc<dyn Serve>) {
        let tunnel = |number: &u64| lock(&self.tunnels).get(number).cloned();
        match note {
            Note::Data {
                tunnel: number,
                bytes,
            } => {
                if let Some(tunnel) = tunnel(&number) {
                    let _ = lock(&tunnel.arrived).send(Some(bytes.into_vec()));
                }
            }
            Note::End { tunnel: number } => {
                if let Some(tunnel) = tunnel(&number) {
                    let _ = lock(&tunnel.arrived).send(None);
                }
            }
            Note::Passed {
                tunnel: number,
                bytes,
            } => {
                if let Some(tunnel) = tunnel(&number) {
                    *lock(&tunnel.room) += usize::try_from(bytes).unwrap_or(0);
                    tunnel.more_room.notify_all();
                }
            }
            Note::Changed { .. } | Note::Moved { .. } | Note::Everything => serve.note(note),
        }
    }

    /// Joins `socket` of this machine to `to` on the other one. `told` gets the
    /// outcome before a byte moves in either direction.
    pub fn tunnel(
        self: &Arc<Self>,
        socket: Socket,
        to: Endpoint,
        told: impl FnOnce(Result<(), Errno>) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let number = self.next.fetch_add(1, Ordering::Relaxed) * 2 + self.side;
        let start = self.carry(number, socket);
        let connected = self.ask(Ask::Connect { tunnel: number, to }).map(|_| ());
        let told = told(connected);
        if connected.is_ok() && told.is_ok() {
            start.go();
        } else if let Some(tunnel) = lock(&self.tunnels).remove(&number) {
            let _ = lock(&tunnel.arrived).send(None);
        }
        told
    }

    /// Joins `socket` to tunnel `number`, which the other end asked for.
    pub fn join(self: &Arc<Self>, number: u64, socket: Socket) {
        self.carry(number, socket).go();
    }

    /// Copies both directions, each on a thread of its own, once the returned
    /// value says so; when it is dropped nothing is copied.
    fn carry(self: &Arc<Self>, number: u64, socket: Socket) -> Start {
        let (arrived, incoming) = mpsc::channel::<Option<Vec<u8>>>();
        let (start, started) = mpsc::channel::<()>();
        let (start_inward, inward_started) = mpsc::channel::<()>();
        let start = Start([start, start_inward]);
        let tunnel = Arc::new(Tunnel {
            arrived: Mutex::new(arrived),
            room: Mutex::new(TUNNEL_WINDOW),
            more_room: Condvar::new(),
        });
        lock(&self.tunnels).insert(number, Arc::clone(&tunnel));
        let Ok(reader) = socket.try_clone() else {
            return start;
        };
        let (peer, mut writer) = (Arc::clone(self), socket);
        let outward = std::thread::Builder::new()
            .name("tunnel-out".to_owned())
            .spawn(move || {
                if started.recv().is_ok() {
                    peer.send_from(reader, number, &tunnel);
                }
                let _ = peer.send(&Message::Note(Note::End { tunnel: number }));
            });
        let peer = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("tunnel-in".to_owned())
            .spawn(move || {
                if inward_started.recv().is_ok() {
                    while let Ok(Some(bytes)) = incoming.recv() {
                        if writer.write_all(&bytes).is_err() {
                            break;
                        }
                        let passed = u32::try_from(bytes.len()).unwrap_or(0);
                        peer.tell(Note::Passed {
                            tunnel: number,
                            bytes: passed,
                        });
                    }
                }
                writer.end();
                if let Ok(outward) = outward {
                    let _ = outward.join();
                }
                lock(&peer.tunnels).remove(&number);
            });
        start
    }

    fn send_from(&self, mut reader: Socket, number: u64, tunnel: &Tunnel) {
        let mut buffer = vec![0; TUNNEL_CHUNK];
        let mut greets = matches!(reader, Socket::Bus(_));
        loop {
            let most = {
                let mut room = lock(&tunnel.room);
                while *room == 0 {
                    room = tunnel
                        .more_room
                        .wait(room)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                (*room).min(TUNNEL_CHUNK)
            };
            let Some(space) = buffer.get_mut(..most) else {
                return;
            };
            let read = match reader.read(space) {
                Ok(0) | Err(_) => return,
                Ok(read) => read,
            };
            {
                let mut room = lock(&tunnel.room);
                *room = room.saturating_sub(read);
            }
            let mut bytes = Bytes::from(buffer.get(..read).unwrap_or_default().to_vec());
            if greets {
                greets = !without_descriptors(&mut bytes);
            }
            if self
                .send(&Message::Note(Note::Data {
                    tunnel: number,
                    bytes,
                }))
                .is_err()
            {
                return;
            }
        }
    }
}

/// A client of a message bus asks before its first message whether both ends
/// can pass descriptors. Over a tunnel none arrives, and a client that waits
/// for one waits for ever, so the question becomes one that the bus refuses.
/// Returns whether the greeting is over.
fn without_descriptors(bytes: &mut [u8]) -> bool {
    const ASKS: &[u8] = b"NEGOTIATE_UNIX_FD";
    const REFUSED: &[u8] = b"NEGOTIATE_UNIX_NO";
    if let Some(at) = bytes.windows(ASKS.len()).position(|window| window == ASKS)
        && let Some(place) = bytes.get_mut(at..at + ASKS.len())
    {
        place.copy_from_slice(REFUSED);
    }
    bytes.windows(5).any(|window| window == b"BEGIN")
}

/// Lets the two directions of a tunnel go.
struct Start([mpsc::Sender<()>; 2]);

impl Start {
    fn go(self) {
        for direction in self.0 {
            let _ = direction.send(());
        }
    }
}

/// A connected stream socket.
pub enum Socket {
    Unix(std::os::unix::net::UnixStream),
    /// A client of a message bus.
    Bus(std::os::unix::net::UnixStream),
    Tcp(std::net::TcpStream),
}

impl Socket {
    fn try_clone(&self) -> std::io::Result<Self> {
        match self {
            Self::Unix(socket) => socket.try_clone().map(Self::Unix),
            Self::Bus(socket) => socket.try_clone().map(Self::Bus),
            Self::Tcp(socket) => socket.try_clone().map(Self::Tcp),
        }
    }

    /// Nothing more is written; what still arrives is read.
    fn end(&self) {
        let _ = match self {
            Self::Unix(socket) | Self::Bus(socket) => socket.shutdown(std::net::Shutdown::Write),
            Self::Tcp(socket) => socket.shutdown(std::net::Shutdown::Write),
        };
    }
}

impl Read for Socket {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Unix(socket) | Self::Bus(socket) => socket.read(buffer),
            Self::Tcp(socket) => socket.read(buffer),
        }
    }
}

impl Write for Socket {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Unix(socket) | Self::Bus(socket) => socket.write(bytes),
            Self::Tcp(socket) => socket.write(bytes),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
