//! `kwin-mcp --lend`: a machine lends its processor, memory and graphics card.
//!
//! The home machine starts it over ssh, with its own build of this program, so
//! nothing has to be installed here and both ends are the same version. Its
//! input and output are the connection. When that ends, all of it ends.

use super::enter::{self, Program};
use super::files::{Files, Served};
use super::view::View;
use super::wire::{Answer, Endpoint, Errno, Peer, Serve, Socket, lock};
use super::{Entered, Entering, QUESTION, Question};
use anyhow::Context;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub const FLAG: &str = "--lend";
/// The first line of the output: the shell's profile may print before it.
pub const GREETING: &str = "kwin-mcp lends";

/// The name of this process's directories, before its process ID.
const PLACE: &str = "kwin-mcp-home-";
/// The directories of this process, which go with it.
static PLACES: OnceLock<Vec<PathBuf>> = OnceLock::new();

/// Makes this process's directory in each of `roots`, and removes those that a
/// killed one left there.
fn make_places(roots: &[PathBuf]) -> anyhow::Result<Vec<PathBuf>> {
    let mut places = Vec::new();
    for root in roots {
        for entry in std::fs::read_dir(root)?.flatten() {
            let owner = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(PLACE)?.parse::<u32>().ok());
            if owner.is_some_and(|owner| !Path::new(&format!("/proc/{owner}")).exists()) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        let place = root.join(format!("{PLACE}{}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&place)
            .with_context(|| format!("make {}", place.display()))?;
        places.push(place);
    }
    let _ = PLACES.set(places.clone());
    Ok(places)
}

/// Programs of the home machine that nobody has started for this long go.
const PROGRAM_AGE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// Removes older builds that a home machine sent here. The one that runs is
/// marked as used now.
fn remove_old_programs() -> std::io::Result<()> {
    let own = std::fs::read_link("/proc/self/exe")?;
    let now = std::time::SystemTime::now();
    File::open(&own)?.set_modified(now)?;
    let folder = own.parent().unwrap_or(Path::new("/"));
    for entry in std::fs::read_dir(folder)?.flatten() {
        let ours = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("program-"));
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|used| now.duration_since(used).is_ok_and(|age| age > PROGRAM_AGE));
        if ours && old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// Ends this process and removes its directories.
fn leave() -> ! {
    let kept = disk().map(|disk| disk.join(super::KEPT)).ok();
    for place in PLACES.get().into_iter().flatten().chain(&kept) {
        let _ = std::fs::remove_dir_all(place);
    }
    std::process::exit(0)
}

struct Lender {
    peer: Arc<Peer>,
    view: Mutex<Option<View>>,
    place: PathBuf,
    temporary: PathBuf,
    /// The entered program, by its process ID.
    program: Mutex<Option<u32>>,
}

fn own_runtime() -> PathBuf {
    let uid = nix::unistd::geteuid();
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")))
}

/// Keeps `descriptor` open in the next program.
fn inherit(descriptor: &impl AsRawFd) -> std::io::Result<()> {
    // SAFETY: the descriptor is open, and its flags are a plain integer.
    if unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_SETFD, 0) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The speed in Mb/s of the interface over which the home machine is connected.
/// The program sees only a connection of the loopback, which has no limit, and
/// paces a viewer's pictures by this instead.
fn link_speed() -> Option<u64> {
    let connection = std::env::var("SSH_CONNECTION").ok()?;
    let own: std::net::IpAddr = connection.split(' ').nth(2)?.parse().ok()?;
    let interface = nix::ifaddrs::getifaddrs().ok()?.find(|interface| {
        let Some(address) = &interface.address else {
            return false;
        };
        match own {
            std::net::IpAddr::V4(own) => address
                .as_sockaddr_in()
                .is_some_and(|address| address.ip() == own),
            std::net::IpAddr::V6(own) => address
                .as_sockaddr_in6()
                .is_some_and(|address| address.ip() == own),
        }
    })?;
    let speed =
        std::fs::read_to_string(format!("/sys/class/net/{}/speed", interface.interface_name))
            .ok()?;
    speed.trim().parse().ok().filter(|speed| *speed > 0)
}

impl Lender {
    fn call(&self, name: &str, arguments: &str) -> Result<String, Errno> {
        if name == super::IN_USE {
            let program = lock(&self.program).unwrap_or(0);
            return Ok(has_children(program).to_string());
        }
        if name != super::ENTER {
            return Err(libc::ENOSYS);
        }
        let entered = serde_json::from_str(arguments)
            .map_err(anyhow::Error::from)
            .and_then(|asked| self.enter(asked))
            .map_err(|error| {
                eprintln!("lend: {error:#}");
                libc::EIO
            })?;
        serde_json::to_string(&entered).map_err(|_| libc::EIO)
    }

    /// Makes the home machine's security keys devices of this one.
    fn offer_keys(&self) {
        let ask = super::wire::Ask::Call {
            name: super::key::KEYS.to_owned(),
            arguments: String::new(),
        };
        let Ok(Answer::Text(keys)) = self.peer.ask(ask) else {
            return;
        };
        for key in serde_json::from_str::<Vec<super::key::Key>>(&keys).unwrap_or_default() {
            let name = key.name.clone();
            if let Err(error) = super::key::offer(Arc::clone(&self.peer), key) {
                eprintln!(
                    "lend: the key {name} of the home machine is not here: /dev/uhid: {error}; see data/70-kwin-mcp-home.rules"
                );
            }
        }
    }

    fn enter(&self, asked: Entering) -> anyhow::Result<Entered> {
        let view = lock(&self.view)
            .take()
            .context("the home machine's files are entered already")?;
        let port = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let number = port.local_addr()?.port();
        inherit(&port)?;

        let questions = self.place.join("home.sock");
        serve_questions(UnixListener::bind(&questions)?, Arc::clone(&self.peer))?;
        let mut environment = asked.environment;
        let mut set = |name: &str, value: String| {
            environment.retain(|(old, _)| old != name.as_bytes());
            environment.push((name.as_bytes().to_vec(), value.into_bytes()));
        };
        if let Some(bus) = asked.session_bus {
            let here = self.place.join("bus");
            serve_bus(
                UnixListener::bind(&here)?,
                Arc::clone(&self.peer),
                Endpoint::Unix(bus),
            )?;
            set(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", here.display()),
            );
        }
        set("XDG_RUNTIME_DIR", own_runtime().display().to_string());
        set(QUESTION, questions.display().to_string());
        set(super::LISTENER, port.as_raw_fd().to_string());
        set(super::DISK, disk()?.display().to_string());

        self.offer_keys();
        let files = self.place.join("files");
        std::fs::create_dir(&files)?;
        let mut arguments = asked.arguments;
        if let Some(speed) = link_speed()
            && arguments.iter().any(|argument| argument == "--listen")
        {
            arguments.extend(["--link-mbps".to_owned(), speed.to_string()]);
        }
        let program = Program {
            path: asked.program,
            arguments,
            environment,
            directory: asked.directory,
            host_name: asked.host_name,
            uid: asked.uid,
            gid: asked.gid,
            place: files,
            temporary: self.temporary.clone(),
        };
        let (mut here, there) = UnixStream::pair()?;
        inherit(&there)?;
        let mut command = std::process::Command::new("/proc/self/exe");
        command
            .arg(enter::FLAG)
            .arg(there.as_raw_fd().to_string())
            .stdin(std::process::Stdio::null());
        // SAFETY: prctl is async-signal-safe and takes plain integers.
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // The kernel ends the program with the thread that started it, so that
        // thread waits for it. The program is what this process is for.
        let (started, child) = std::sync::mpsc::channel();
        let (entered, is_entered) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("program".to_owned())
            .spawn(move || {
                let mut child = match command.spawn() {
                    Ok(child) => child,
                    Err(error) => {
                        let _ = started.send(Err(error));
                        return;
                    }
                };
                let _ = started.send(Ok(child.id()));
                let status = child.wait();
                eprintln!("lend: the program ended: {status:?}");
                if is_entered.recv().is_ok() {
                    leave();
                }
            })?;
        let child = child
            .recv()?
            .context("start the program in the home machine's files")?;
        drop(there);
        drop(port);
        let text = serde_json::to_vec(&program)?;
        here.write_all(&u32::try_from(text.len())?.to_le_bytes())?;
        here.write_all(&text)?;
        let device = enter::receive_descriptor(&here)?;
        std::thread::Builder::new()
            .name("files".to_owned())
            .spawn(move || {
                if let Err(error) = view.serve(Path::new("/"), device) {
                    eprintln!("lend: the home machine's files: {error}");
                }
            })?;
        here.write_all(b"g")?;
        here.read_exact(&mut [0])
            .context("the home machine's files could not be entered")?;
        *lock(&self.program) = Some(child);
        let _ = entered.send(());
        Ok(Entered {
            port: number,
            temporary: self.temporary.clone(),
        })
    }
}

/// Whether the program runs sessions: their processes are its children.
fn has_children(program: u32) -> bool {
    std::fs::read_dir(format!("/proc/{program}/task")).is_ok_and(|threads| {
        threads.flatten().any(|thread| {
            std::fs::read_to_string(thread.path().join("children"))
                .is_ok_and(|children| !children.trim().is_empty())
        })
    })
}

/// Where this machine keeps what sessions write: its own disk.
fn disk() -> anyhow::Result<PathBuf> {
    let path = PathBuf::from(format!("/var/tmp/kwin-mcp-{}/disk", nix::unistd::geteuid()));
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

/// Joins each connection to `listener` to the message bus `to` of the home
/// machine.
fn serve_bus(listener: UnixListener, peer: Arc<Peer>, to: Endpoint) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("bus".to_owned())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let (peer, to) = (Arc::clone(&peer), to.clone());
                let _ = std::thread::Builder::new()
                    .name("connect".to_owned())
                    .spawn(move || {
                        // Refused there: the caller sees its connection end.
                        let _ = peer.tunnel(Socket::Bus(stream), to, |_| Ok(()));
                    });
            }
        })?;
    Ok(())
}

/// The socket on which programs here ask the home machine: a line of JSON, a
/// [`Question`]. The answer is `ok` or `error ERRNO` in a line of its own, and
/// then the text of a call, or the connection itself.
fn serve_questions(listener: UnixListener, peer: Arc<Peer>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("questions".to_owned())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let peer = Arc::clone(&peer);
                let _ = std::thread::Builder::new()
                    .name("question".to_owned())
                    .spawn(move || {
                        let _ = answer_question(stream, &peer);
                    });
            }
        })?;
    Ok(())
}

fn answer_question(mut stream: UnixStream, peer: &Arc<Peer>) -> std::io::Result<()> {
    let mut line = String::new();
    // Without a buffer: what follows the line belongs to the connection.
    let mut byte = [0];
    while stream.read(&mut byte)? == 1 && byte != *b"\n" {
        line.push(char::from(byte[0]));
    }
    let refuse = |stream: &mut UnixStream, errno: Errno| writeln!(stream, "error {errno}");
    let Ok(question) = serde_json::from_str::<Question>(&line) else {
        return refuse(&mut stream, libc::EINVAL);
    };
    let to = match question {
        Question::Call { name, arguments } => {
            return match peer.ask(super::wire::Ask::Call { name, arguments }) {
                Ok(Answer::Text(text)) => {
                    stream.write_all(b"ok\n")?;
                    stream.write_all(text.as_bytes())
                }
                Ok(_) => refuse(&mut stream, libc::EIO),
                Err(errno) => refuse(&mut stream, errno),
            };
        }
        Question::Unix(path) => {
            use std::os::unix::ffi::OsStrExt;
            Endpoint::Unix(super::wire::Bytes::from(
                path.as_os_str().as_bytes().to_vec(),
            ))
        }
        Question::Port { port, v6 } => Endpoint::Port { port, v6 },
        Question::Lock(path) => {
            use std::os::unix::ffi::OsStrExt;
            Endpoint::Lock(super::wire::Bytes::from(
                path.as_os_str().as_bytes().to_vec(),
            ))
        }
    };
    let mut told = stream.try_clone()?;
    peer.tunnel(Socket::Unix(stream), to, |result| match result {
        Ok(()) => told.write_all(b"ok\n"),
        Err(errno) => refuse(&mut told, errno),
    })
}

/// The `--lend` process.
pub fn run() -> anyhow::Result<()> {
    // The output is the connection; what the program prints goes to the log.
    // SAFETY: the standard descriptors are open, and dup returns new ones.
    let (input, output) = unsafe {
        let (input, output) = (libc::dup(0), libc::dup(1));
        anyhow::ensure!(input >= 0 && output >= 0, "no input or output");
        libc::dup2(2, 1);
        (OwnedFd::from_raw_fd(input), OwnedFd::from_raw_fd(output))
    };
    for descriptor in [&input, &output] {
        // SAFETY: the descriptor is open, and its flags are a plain integer.
        unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let mut output = File::from(output);
    writeln!(output, "{GREETING}")?;
    let _ = remove_old_programs();
    // Its sessions' folders do not lie among those of this machine's own, which
    // each side would take for leftovers of the other.
    let places = make_places(&[own_runtime(), PathBuf::from("/tmp")])?;
    let [place, temporary] = places.as_slice() else {
        anyhow::bail!("this process has no directories");
    };

    let peer = Peer::new(output, false);
    let lender: Arc<Mutex<Option<Arc<Lender>>>> = Arc::default();
    let called = Arc::clone(&lender);
    let files = Files::new(
        &peer,
        Box::new(move |name, arguments| {
            let lender = lock(&called).clone().ok_or(libc::EAGAIN)?;
            lender.call(name, arguments)
        }),
    );
    let (view, notes) = View::new(Arc::clone(&peer), Arc::new(Served(files)));
    let own = Arc::new(Lender {
        peer: Arc::clone(&peer),
        view: Mutex::new(Some(view)),
        place: place.clone(),
        temporary: temporary.clone(),
        program: Mutex::default(),
    });
    *lock(&lender) = Some(Arc::clone(&own));
    let serve: Arc<dyn Serve> = Arc::new(notes);
    let ended = peer.run(File::from(input), &serve);
    eprintln!("lend: the connection ended: {ended:?}");
    if let Some(program) = lock(&own.program).take()
        && let Ok(program) = i32::try_from(program)
    {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(program),
            nix::sys::signal::Signal::SIGTERM,
        );
        std::thread::sleep(super::END_GRACE);
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(program),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    leave()
}

/// Asks the home machine from a program that runs in its files here.
pub fn question(socket: &Path, question: &Question) -> std::io::Result<Result<UnixStream, Errno>> {
    let mut stream = UnixStream::connect(socket)?;
    let mut line = serde_json::to_string(question).map_err(std::io::Error::other)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    let mut answer = String::new();
    let mut byte = [0];
    while stream.read(&mut byte)? == 1 && byte != *b"\n" {
        answer.push(char::from(byte[0]));
    }
    Ok(match answer.strip_prefix("error ") {
        None if answer == "ok" => Ok(stream),
        None => Err(libc::EIO),
        Some(errno) => Err(errno.parse().unwrap_or(libc::EIO)),
    })
}

/// Reads lines up to the greeting, and returns what came before it.
pub fn await_greeting(input: &mut BufReader<impl Read>) -> std::io::Result<Vec<String>> {
    let mut before = Vec::new();
    loop {
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Err(std::io::Error::other(before.join("; ")));
        }
        let line = line.trim_end().to_owned();
        if line == GREETING {
            return Ok(before);
        }
        before.push(line);
    }
}

/// The descriptor this process inherited under `name`.
pub fn inherited(name: &str) -> Option<OwnedFd> {
    let number: i32 = std::env::var(name).ok()?.parse().ok()?;
    // SAFETY: the parent passed this descriptor for this process alone.
    let descriptor = unsafe { OwnedFd::from_raw_fd(number) };
    // SAFETY: the descriptor is open, and its flags are a plain integer.
    if unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        let _ = descriptor.into_raw_fd();
        return None;
    }
    Some(descriptor)
}
