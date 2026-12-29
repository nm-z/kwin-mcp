//! `kwin-mcp --borrow HOST NAME`: the home side of a machine that lends itself.
//!
//! One process of the user for each such machine, shared by all kwin-mcp
//! servers of one build and one set of directories, so what one desktop has
//! read is there for the next. systemd holds its socket and starts it when a
//! server first connects; the connection of a server is its lease.

use super::files::{Calls, Files, Served};
use super::lend::{self, await_greeting};
use super::view::View;
use super::wire::{Answer, Ask, Bytes, Peer, Serve};
use super::{Entered, Entering};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

pub const FLAG: &str = "--borrow";

/// A gap in the network of ten minutes does not end the connection.
const SSH: &[&str] = &[
    "-T",
    "-oBatchMode=yes",
    "-oControlMaster=no",
    "-oControlPath=none",
    "-oCompression=no",
    "-oConnectTimeout=10",
    "-oServerAliveInterval=15",
    "-oServerAliveCountMax=40",
    "-oClearAllForwardings=yes",
];
/// The machine is given back when nobody has used it for so long.
const IDLE: Duration = Duration::from_secs(8 * 3600);
/// How long the program may take to start over there.
const START_WAIT: Duration = Duration::from_secs(120);
/// Tries to bind a port for the forward that another program took meanwhile.
const PORT_TRIES: usize = 5;

/// What a server learns when it connects.
#[derive(Debug, Serialize, Deserialize)]
pub enum Lease {
    /// The desktop's kwin-mcp answers on this port of the loopback here, and
    /// what is in its /tmp over there is in this directory.
    Ready {
        port: u16,
        files: PathBuf,
    },
    Failed(String),
}

fn runtime() -> anyhow::Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .context("XDG_RUNTIME_DIR is not set")?;
    let path = base.join("kwin-mcp-borrow");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&path)?;
    Ok(path)
}

/// What tells one user's directories from another set of them.
const DIRECTORIES: &[&str] = &[
    "HOME",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
];

/// The name of the process that borrows `host` for this server, in files and
/// units: another build of this program, or a server with other directories,
/// gets a process of its own.
fn name(host: &str) -> anyhow::Result<String> {
    use std::hash::{Hash, Hasher};
    use std::os::unix::fs::MetadataExt;
    let mut hasher = std::hash::DefaultHasher::new();
    let program = std::fs::metadata("/proc/self/exe").context("read this program")?;
    (
        program.dev(),
        program.ino(),
        program.size(),
        program.mtime(),
        program.mtime_nsec(),
    )
        .hash(&mut hasher);
    for directory in DIRECTORIES {
        std::env::var_os(directory).hash(&mut hasher);
    }
    let plain: String = host
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect();
    Ok(format!("{plain}-{:08x}", hasher.finish() >> 32))
}

fn ssh(host: &str) -> Command {
    let mut command = Command::new("ssh");
    command.args(SSH).arg("--").arg(host);
    // SAFETY: prctl is async-signal-safe and takes plain integers.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
}

/// The line that starts this very program over there. The machine keeps it, by
/// its contents, and says `need` when it does not have it yet.
fn script(name: &str, length: usize) -> String {
    format!(
        "umask 077; d=/var/tmp/kwin-mcp-$(id -u); f=$d/program-{name}; mkdir -p \"$d\" && [ -O \"$d\" ] || exit 1; \
         if [ -x \"$f\" ]; then echo have; else echo need; head -c {length} > \"$f.$$\" && chmod 700 \"$f.$$\" && mv -f \"$f.$$\" \"$f\" || exit 1; fi; \
         exec \"$f\" {}\n",
        lend::FLAG
    )
}

fn contents_name(program: &[u8]) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    program.hash(&mut hasher);
    format!("{:x}-{:016x}", program.len(), hasher.finish())
}

/// Starts this program on `host`, and returns the ssh that carries it.
fn start(
    host: &str,
) -> anyhow::Result<(
    Child,
    BufReader<std::process::ChildStdout>,
    std::process::ChildStdin,
)> {
    let program = std::fs::read("/proc/self/exe").context("read this program")?;
    let mut child = ssh(host)
        .arg("sh")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("start ssh")?;
    let (Some(mut input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
        anyhow::bail!("ssh has no input or output");
    };
    let mut output = BufReader::with_capacity(256 << 10, output);
    input.write_all(script(&contents_name(&program), program.len()).as_bytes())?;
    input.flush()?;
    loop {
        let mut line = String::new();
        if output.read_line(&mut line)? == 0 {
            let status = child.wait()?;
            anyhow::bail!(
                "ssh {host} ended ({status}); it has to work without a question: ssh -o BatchMode=yes {host} true"
            );
        }
        match line.trim_end() {
            "have" => break,
            "need" => {
                input.write_all(&program)?;
                input.flush()?;
                break;
            }
            // Something the shell's profile prints.
            _ => {}
        }
    }
    await_greeting(&mut output)
        .with_context(|| format!("{host} did not start the program it was sent"))?;
    Ok((child, output, input))
}

/// Carries a port of the loopback here to `remote` on the loopback of `host`,
/// on a connection of its own, so pictures and files do not wait for each other.
fn forward(host: &str, remote: u16) -> anyhow::Result<(Child, u16)> {
    let mut last = None;
    for _ in 0..PORT_TRIES {
        let free = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let local = free.local_addr()?.port();
        drop(free);
        let mut command = Command::new("ssh");
        command
            .args(
                SSH.iter()
                    .filter(|option| **option != "-oClearAllForwardings=yes"),
            )
            .args(["-N", "-oExitOnForwardFailure=yes", "-L"])
            .arg(format!("127.0.0.1:{local}:127.0.0.1:{remote}"))
            .arg("--")
            .arg(host)
            .stdin(Stdio::null());
        // SAFETY: prctl is async-signal-safe and takes plain integers.
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().context("start ssh")?;
        let since = std::time::Instant::now();
        while since.elapsed() < Duration::from_secs(15) {
            if let Some(status) = child.try_wait()? {
                last = Some(format!("ssh -L ended: {status}"));
                break;
            }
            if std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, local)).is_ok() {
                return Ok((child, local));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    anyhow::bail!(
        "no port could be forwarded to {host}: {}",
        last.unwrap_or_default()
    )
}

/// Waits until the program behind `port` answers. Its port is open before it
/// runs, and a busy machine can take long to start it.
fn await_answer(port: u16) -> anyhow::Result<()> {
    let mut stream = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(START_WAIT))?;
    // It refuses this request, with an answer or by closing the connection:
    // either way it runs.
    stream.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    match stream.read(&mut [0]) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => Ok(()),
        Err(error) => Err(error).context("the program did not answer"),
    }
}

/// The path of the user's session bus, when it is a socket with a name.
fn session_bus() -> Option<Bytes> {
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok();
    let path = match address {
        Some(address) => address
            .split(';')
            .find_map(|one| {
                one.strip_prefix("unix:path=")
                    .map(|path| path.split(',').next().unwrap_or(path).to_owned())
            })
            .map(PathBuf::from),
        None => {
            std::env::var_os("XDG_RUNTIME_DIR").map(|runtime| PathBuf::from(runtime).join("bus"))
        }
    }?;
    path.exists()
        .then(|| Bytes::from(path.into_os_string().into_vec()))
}

/// Where the process `name` shows the files of the machine it borrows.
pub fn files_of(name: &str) -> anyhow::Result<PathBuf> {
    Ok(runtime()?.join(name))
}

/// This process's own description for the other machine.
fn entering(program: PathBuf, arguments: Vec<String>) -> anyhow::Result<Entering> {
    let host_name = nix::unistd::gethostname()?.to_string_lossy().into_owned();
    Ok(Entering {
        program,
        arguments,
        environment: std::env::vars_os()
            // Of this process, not of the user.
            .filter(|(name, _)| {
                let name = name.as_bytes();
                !name.starts_with(b"LISTEN_")
                    && !matches!(
                        name,
                        b"INVOCATION_ID"
                            | b"JOURNAL_STREAM"
                            | b"SYSTEMD_EXEC_PID"
                            | b"MANAGERPID"
                            | b"MANAGERPIDFDID"
                    )
            })
            .map(|(name, value)| (name.into_vec(), value.into_vec()))
            .collect(),
        directory: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        host_name,
        uid: nix::unistd::geteuid().as_raw(),
        gid: nix::unistd::getegid().as_raw(),
        session_bus: session_bus(),
    })
}

/// Everything that stands between this machine and `host`.
pub struct Borrowed {
    pub port: u16,
    pub files: PathBuf,
    peer: Arc<Peer>,
    _connection: Child,
    _forward: Child,
}

/// Borrows `host` and starts `program` there in the files of this machine. With
/// `waits` the program is one that answers on its port, and this returns then.
pub fn borrow(
    host: &str,
    name: &str,
    program: PathBuf,
    arguments: Vec<String>,
    calls: Calls,
    waits: bool,
) -> anyhow::Result<Borrowed> {
    // Modes come with each ask; the other end has applied its umask.
    nix::sys::stat::umask(nix::sys::stat::Mode::empty());
    let (connection, output, input) = start(host)?;
    let peer = Peer::new(input, true);
    let files = Files::new(&peer, calls);
    let (view, notes) = View::new(Arc::clone(&peer), Arc::new(Served(files)));
    let (reader, serve): (Arc<Peer>, Arc<dyn Serve>) = (Arc::clone(&peer), Arc::new(notes));
    let lender = host.to_owned();
    std::thread::Builder::new()
        .name("connection".to_owned())
        .spawn(move || {
            let ended = reader.run(output, &serve);
            eprintln!("borrow: the connection to {lender} ended: {ended:?}");
            std::process::exit(1);
        })?;
    let entering = serde_json::to_string(&entering(program, arguments)?)?;
    let entered = match peer.ask(Ask::Call {
        name: super::ENTER.to_owned(),
        arguments: entering,
    }) {
        Ok(Answer::Text(text)) => serde_json::from_str::<Entered>(&text)?,
        Ok(_) => anyhow::bail!("{host} gave another answer"),
        Err(errno) => anyhow::bail!(
            "{host} could not run a program in this machine's files: {}; the journal of this service has the reason",
            std::io::Error::from_raw_os_error(errno)
        ),
    };
    let (forward, port) = forward(host, entered.port)?;
    if waits {
        await_answer(port)
            .with_context(|| format!("{host} started the program in this machine's files"))?;
    }
    let files = files_of(name)?;
    // A mount that a killed process left behind.
    let _ = Command::new("fusermount3")
        .args(["-u", "-z", "-q", "--"])
        .arg(&files)
        .status();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&files)?;
    let place = files.clone();
    std::thread::Builder::new()
        .name("files".to_owned())
        .spawn(move || {
            if let Err(error) = view.mount(Path::new("/"), &place) {
                eprintln!(
                    "borrow: the other machine's files at {}: {error}",
                    place.display()
                );
            }
        })?;
    let files = super::seen_at(&files, &entered.temporary);
    Ok(Borrowed {
        port,
        files,
        peer,
        _connection: connection,
        _forward: forward,
    })
}

/// The listening socket systemd passed, or one of this process.
fn socket(name: &str) -> anyhow::Result<UnixListener> {
    let passed = std::env::var("LISTEN_PID")
        .ok()
        .and_then(|pid| pid.parse::<u32>().ok())
        == Some(std::process::id());
    if passed {
        use std::os::fd::FromRawFd;
        // SAFETY: systemd passes the first socket as descriptor 3.
        return Ok(unsafe { UnixListener::from_raw_fd(3) });
    }
    let path = runtime()?.join(format!("{name}.sock"));
    let _ = std::fs::remove_file(&path);
    Ok(UnixListener::bind(path)?)
}

/// The `--borrow HOST NAME` process: `program` runs on the other machine, and
/// `calls` answers its questions.
pub fn run(
    host: &str,
    name: &str,
    program: PathBuf,
    arguments: Vec<String>,
    calls: Calls,
) -> anyhow::Result<()> {
    let listener = socket(name)?;
    let borrowed = borrow(host, name, program, arguments, calls, true)
        .inspect_err(|error| eprintln!("borrow: {error:#}"));
    let (lease, peer) = match &borrowed {
        Ok(borrowed) => (
            Lease::Ready {
                port: borrowed.port,
                files: borrowed.files.clone(),
            },
            Some(Arc::clone(&borrowed.peer)),
        ),
        Err(error) => (Lease::Failed(format!("{error:#}")), None),
    };
    let mut line = serde_json::to_string(&lease)?;
    line.push('\n');
    let leases = Arc::new(AtomicUsize::new(0));
    let last = Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    let failed = peer.is_none();
    if let Some(peer) = peer {
        let (leases, last) = (Arc::clone(&leases), Arc::clone(&last));
        std::thread::Builder::new()
            .name("idle".to_owned())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(60));
                    if leases.load(Ordering::SeqCst) > 0
                        || super::wire::lock(&last).elapsed() <= IDLE
                    {
                        continue;
                    }
                    // A server that was started anew holds no lease for the
                    // sessions it kept.
                    let sessions = peer.ask(Ask::Call {
                        name: super::IN_USE.to_owned(),
                        arguments: String::new(),
                    });
                    if matches!(sessions, Ok(Answer::Text(used)) if used == "false") {
                        eprintln!(
                            "borrow: nobody has used the machine for {} hours",
                            IDLE.as_secs() / 3600
                        );
                        std::process::exit(0);
                    }
                }
            })?;
    }
    for stream in listener.incoming() {
        let mut stream = stream?;
        if stream.write_all(line.as_bytes()).is_err() {
            continue;
        }
        if failed {
            // The next server tries again: systemd starts a new process for it.
            return Ok(());
        }
        let (leases, last) = (Arc::clone(&leases), Arc::clone(&last));
        leases.fetch_add(1, Ordering::SeqCst);
        std::thread::Builder::new()
            .name("lease".to_owned())
            .spawn(move || {
                let mut rest = [0; 16];
                while matches!(stream.read(&mut rest), Ok(read) if read > 0) {}
                *super::wire::lock(&last) = std::time::Instant::now();
                leases.fetch_sub(1, Ordering::SeqCst);
            })?;
    }
    Ok(())
}

/// A server's hold on a borrowed machine: it ends with this value.
pub struct Held {
    pub port: u16,
    pub files: PathBuf,
    _lease: UnixStream,
}

/// Borrows `host` for this server: its process is started when there is none,
/// and then with `options` for the kwin-mcp over there.
pub fn hold(host: &str, options: &[String]) -> anyhow::Result<Held> {
    let name = name(host)?;
    let path = runtime()?.join(format!("{name}.sock"));
    let unit = format!("kwin-mcp-borrow-{name}");
    let stream = match UnixStream::connect(&path) {
        Ok(stream) => stream,
        Err(_) => {
            // A socket unit that failed would refuse the new one its name.
            let _ = Command::new("systemctl")
                .args(["--user", "--quiet", "reset-failed"])
                .args([format!("{unit}.socket"), format!("{unit}.service")])
                .stderr(Stdio::null())
                .status();
            let made = Command::new("systemd-run")
                .args(["--user", "--quiet", "--collect"])
                .arg(format!("--unit={unit}"))
                .arg(format!("--description=kwin-mcp borrows {host}"))
                .arg(format!("--socket-property=ListenStream={}", path.display()))
                .arg("--socket-property=SocketMode=0600")
                // By name alone: a value on the command line is there for
                // everyone to read.
                .args(std::env::vars_os().filter_map(|(variable, value)| {
                    let variable = variable.into_string().ok()?;
                    value.to_str()?;
                    // systemd refuses the call for any other name.
                    let plain = variable
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
                    plain.then(|| format!("--setenv={variable}"))
                }))
                .arg("--")
                .arg(std::env::current_exe()?)
                .args([FLAG, host, &name])
                .args(options)
                .output()
                .context("start systemd-run")?;
            UnixStream::connect(&path).with_context(|| {
                format!(
                    "no process for {host}: {}",
                    String::from_utf8_lossy(&made.stderr).trim()
                )
            })?
        }
    };
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    match serde_json::from_str(&line)
        .with_context(|| format!("the process for {host} ended; see journalctl --user -u {unit}"))?
    {
        Lease::Ready { port, files } => Ok(Held {
            port,
            files,
            _lease: stream,
        }),
        Lease::Failed(reason) => anyhow::bail!("{reason}"),
    }
}
