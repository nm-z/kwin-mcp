#![allow(clippy::expect_used)]

//! A session has the user's keys and command line sign-ins only when
//! `session_start` names them in `host_keys_for` (#1147):
//!   the_texts_a_client_reads_name_the_option   needs no desktop
//!   a_session_that_names_nothing_gets_no_key
//!   a_session_that_names_ssh_reaches_the_agent_and_nothing_else
//!   a_home_in_parts_hides_the_keys_too
//!   no_session_reaches_the_user_manager_or_a_container_engine
//!
//! Every key is made up and in a private HOME, with an SSH agent and an SSH server
//! of their own. Needs `sshd`, `ssh-agent` and `git`. Run a case with
//! `systemd-run --user --quiet --wait --pipe --collect --same-dir
//! --setenv=KWIN_MCP_E2E_SERVER=<binary> <test exe> --ignored --test-threads=1 NAME`;
//! without KWIN_MCP_E2E_SERVER the binary built with the test is used.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

const NAMES: [&str; 7] = ["ssh", "gpg", "gh", "aws", "gcloud", "docker", "netrc"];
/// Names the sockets for `listens_at_sockets`.
const SOCKETS: &str = "KWIN_MCP_E2E_SOCKETS";
/// In every key file, so a search of the session finds any that leaked.
const MARKER: &str = "kwin-mcp-1147-marker";
/// A pattern for it that does not find itself.
const PATTERN: &str = "kwin-mcp-1147-mark[e]r";
/// The key files below HOME, some of them where the server's variables say, and
/// kwin-mcp's own secret, which starts sessions on other machines.
const KEY_FILES: &[&str] = &[
    ".ssh/id_other",
    ".gnupg/private-keys-v1.d/made-up.key",
    ".config/gh/hosts.yml",
    ".aws/credentials",
    ".config/gcloud/application_default_credentials.json",
    ".docker/config.json",
    ".netrc",
    "dotfiles/git-credentials",
    "elsewhere/gnupg/made-up.key",
    "elsewhere/gh/hosts.yml",
    "elsewhere/aws-credentials",
    "elsewhere/gcloud/credentials",
    ".config/kwin-mcp/remote-secret",
];
/// A mount below HOME makes one overlay for each of its folders where root has
/// mounted no view of HOME. The user namespace stands in for root.
/// Arguments: HOME, the user, the group.
const WITH_A_MOUNT: &str = "set -e
home=$1 uid=$2 gid=$3; shift 3
mount -t tmpfs none \"$home/mounted\"
exec unshare --user --map-user=\"$uid\" --map-group=\"$gid\" \"$@\"";

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().expect("a folder")).expect("create a folder");
    std::fs::write(path, content).expect("write a file");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("set a mode");
}

fn done(command: &mut Command) {
    let output = command.output().expect("run a program");
    assert!(output.status.success(), "{command:?}: {output:?}");
}

/// The server under test.
fn server() -> PathBuf {
    std::env::var_os("KWIN_MCP_E2E_SERVER").map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_kwin-mcp")),
        PathBuf::from,
    )
}

/// Sockets that a program outside the desktop listens at. This test can have a
/// display, and a session gets no socket of a program that has one.
struct Sockets {
    holder: Child,
    paths: Vec<PathBuf>,
}

impl Sockets {
    fn new(paths: Vec<PathBuf>) -> Self {
        for path in &paths {
            std::fs::create_dir_all(path.parent().expect("a folder")).expect("create a folder");
        }
        let holder = Command::new(std::env::current_exe().expect("this program"))
            .args(["--exact", "listens_at_sockets", "--ignored"])
            .env(
                SOCKETS,
                std::env::join_paths(&paths).expect("paths without a colon"),
            )
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("start the program with the sockets");
        let sockets = Self { holder, paths };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !sockets.paths.iter().all(|path| path.exists()) {
            assert!(Instant::now() < deadline, "the sockets never came");
            std::thread::sleep(Duration::from_millis(50));
        }
        sockets
    }
}

impl Drop for Sockets {
    fn drop(&mut self) {
        let _ = self.holder.kill();
        let _ = self.holder.wait();
        for path in &self.paths {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The program that `Sockets` starts. It listens until it is ended or its standard
/// input closes.
#[test]
#[ignore = "helper that holds the sockets of the other cases"]
fn listens_at_sockets() {
    let paths = std::env::var_os(SOCKETS).expect("the paths");
    let listeners: Vec<UnixListener> = std::env::split_paths(&paths)
        .map(|path| UnixListener::bind(path).expect("listen at a socket"))
        .collect();
    let _ = std::io::stdin().read_line(&mut String::new());
    drop(listeners);
}

/// The user's made-up keys, with the programs that use them.
struct Keys {
    home: PathBuf,
    /// Holds the socket of the agent and is neither in HOME nor in /tmp.
    agent_folder: PathBuf,
    programs: Vec<Child>,
    /// A socket at the top of HOME: a session reaches it through a bind of HOME.
    _socket: Sockets,
    /// Open while the test runs, which gives a session a bind of HOME as well.
    _database: rusqlite::Connection,
}

impl Keys {
    fn new(label: &str) -> Self {
        let root = std::env::var_os("KWIN_MCP_TEST_TMPDIR")
            .map_or_else(|| PathBuf::from("/var/tmp"), PathBuf::from);
        let root = root.canonicalize().expect("resolve the test folder");
        let home = root.join(format!("kwin-mcp-1147-{label}-{}", std::process::id()));
        let agent_folder = root.join(format!("kwin-1147-{label}-{}", std::process::id()));
        for folder in [&home, &agent_folder] {
            let _ = std::fs::remove_dir_all(folder);
            std::fs::create_dir_all(folder).expect("create a folder");
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))
                .expect("set a mode");
        }
        for folder in [".cache", "mounted"] {
            std::fs::create_dir_all(home.join(folder)).expect("create a folder");
        }
        for file in KEY_FILES {
            write(&home.join(file), MARKER);
        }
        write(&home.join("ordinary"), "host");
        std::os::unix::fs::symlink("dotfiles/git-credentials", home.join(".git-credentials"))
            .expect("link the Git credentials");
        write(&agent_folder.join("beside"), MARKER);

        let key = home.join(".ssh/id_made_up");
        let host_key = home.join("server/host_key");
        std::fs::create_dir_all(home.join("server")).expect("create a folder");
        for (path, comment) in [(&key, "made-up-key"), (&host_key, "made-up-server")] {
            done(
                Command::new("ssh-keygen")
                    .args(["-q", "-t", "ed25519", "-N", "", "-C", comment, "-f"])
                    .arg(path),
            );
        }
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("a free port")
            .port();
        let public = |path: &Path| {
            std::fs::read_to_string(path.with_extension("pub")).expect("read a public key")
        };
        write(&home.join("server/authorized"), &public(&key));
        write(
            &home.join("server/config"),
            &format!(
                "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\nPidFile none\nUsePAM no\nStrictModes no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n",
                host_key.display(),
                home.join("server/authorized").display()
            ),
        );
        write(
            &home.join(".ssh/known_hosts"),
            &format!("[127.0.0.1]:{port} {}", public(&host_key)),
        );
        // Relative names of an included file are relative to the real ~/.ssh.
        write(
            &home.join(".ssh/config"),
            &format!("Include {}\n", home.join(".ssh/parts/*.conf").display()),
        );
        write(
            &home.join(".ssh/parts/forge.conf"),
            &format!(
                "Host forge\n\tHostName 127.0.0.1\n\tPort {port}\n\tUserKnownHostsFile {}\n\tIdentityFile {}\n\tIdentitiesOnly yes\n\tBatchMode yes\n",
                home.join(".ssh/known_hosts").display(),
                key.display()
            ),
        );
        done(
            Command::new("git")
                .args(["init", "--quiet", "--bare"])
                .arg(home.join("repository.git")),
        );
        let sshd = ["/usr/bin/sshd", "/usr/sbin/sshd"]
            .into_iter()
            .find(|path| Path::new(path).is_file())
            .expect("sshd is not installed");
        let agent = agent_folder.join("agent");
        let programs = vec![
            Command::new(sshd)
                .args(["-D", "-e", "-f"])
                .arg(home.join("server/config"))
                .stderr(Stdio::null())
                .spawn()
                .expect("start the SSH server"),
            Command::new("ssh-agent")
                .args(["-D", "-a"])
                .arg(&agent)
                .stdout(Stdio::null())
                .spawn()
                .expect("start the SSH agent"),
        ];
        let deadline = Instant::now() + Duration::from_secs(20);
        while !agent.exists() || TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < deadline, "the agent or server never came");
            std::thread::sleep(Duration::from_millis(50));
        }
        done(
            Command::new("ssh-add")
                .arg("-q")
                .arg(&key)
                .env("SSH_AUTH_SOCK", &agent),
        );
        let socket = Sockets::new(vec![home.join("plain.sock")]);
        let database =
            rusqlite::Connection::open(home.join("live.sqlite")).expect("a database in HOME");
        database
            .execute_batch(
                "pragma journal_mode=wal; create table entry (id); insert into entry values (1);",
            )
            .expect("fill the database");
        Self {
            home,
            agent_folder,
            programs,
            _socket: socket,
            _database: database,
        }
    }

    /// `git ls-remote` of the repository, as a script.
    fn git(&self) -> String {
        format!(
            "GIT_SSH_COMMAND='ssh -F {}' git ls-remote forge:{}; echo \"exit $?\"",
            self.home.join(".ssh/config").display(),
            self.home.join("repository.git").display()
        )
    }

    /// Every key file with its content, to compare with later.
    fn files(&self) -> Vec<(PathBuf, Vec<u8>)> {
        KEY_FILES
            .iter()
            .copied()
            .chain([".ssh/id_made_up", ".ssh/config", ".ssh/known_hosts"])
            .map(|file| {
                let path = self.home.join(file);
                let content = std::fs::read(&path).expect("read a key file of the host");
                (path, content)
            })
            .collect()
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        for program in &mut self.programs {
            let _ = program.kill();
            let _ = program.wait();
        }
        let _ = std::fs::remove_dir_all(&self.home);
        let _ = std::fs::remove_dir_all(&self.agent_folder);
    }
}

/// The server under test, started by a user with these keys.
struct Desk {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    session: String,
    workdir: PathBuf,
    steps: u32,
}

impl Desk {
    fn start(keys: &Keys, with_a_mount: bool) -> Self {
        let home = &keys.home;
        let program = server();
        let mut command = if with_a_mount {
            let owner = std::fs::metadata(home).expect("private HOME");
            let mut command = Command::new("unshare");
            command
                .args(["--user", "--map-root-user", "--mount", "sh", "-c"])
                .args([WITH_A_MOUNT, "sh"])
                .arg(home)
                .args([owner.uid().to_string(), owner.gid().to_string()])
                .arg(program);
            command
        } else {
            Command::new(program)
        };
        command
            .args(["--autoclean", "--no-viewer"])
            .env("HOME", home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            // No view of HOME, whatever the machine of the test has.
            .env("KWIN_MCP_TEST_HOME_VIEW", home.join("no-view"))
            .env("SSH_AUTH_SOCK", keys.agent_folder.join("agent"))
            .env("GNUPGHOME", home.join("elsewhere/gnupg"))
            .env("GH_CONFIG_DIR", home.join("elsewhere/gh"))
            .env(
                "AWS_SHARED_CREDENTIALS_FILE",
                home.join("elsewhere/aws-credentials"),
            )
            .env("CLOUDSDK_CONFIG", home.join("elsewhere/gcloud"))
            .env("GH_TOKEN", MARKER)
            .env("AWS_SECRET_ACCESS_KEY", MARKER);
        Self::connect(command)
    }

    fn connect(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kwin-mcp");
        let mut desk = Self {
            stdin: child.stdin.take().expect("server stdin"),
            stdout: BufReader::new(child.stdout.take().expect("server stdout")),
            child,
            next_id: 0,
            session: String::new(),
            workdir: PathBuf::new(),
            steps: 0,
        };
        desk.request(
            "initialize",
            json!({"protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"host-keys-e2e", "version":"1"}}),
        );
        desk.send(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
        desk
    }

    /// Starts a session with `arguments` and returns its structured result.
    fn session(&mut self, mut arguments: Value) -> Value {
        arguments["width"] = json!(1100);
        arguments["height"] = json!(700);
        let started = self.request(
            "tools/call",
            json!({"name":"session_start", "arguments":arguments}),
        );
        let result = started["result"]["structuredContent"].clone();
        self.session = result["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("no session: {started}"))
            .to_owned();
        self.workdir = PathBuf::from(result["host_shared_dir"].as_str().expect("workdir"));
        result
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").expect("send message");
        self.stdin.flush().expect("flush message");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}));
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).expect("read reply");
            assert!(read > 0, "server closed stdout before reply {id}");
            if let Ok(message) = serde_json::from_str::<Value>(&line)
                && message["id"] == id
            {
                return message;
            }
        }
    }

    fn tool(&mut self, name: &str, mut arguments: Value) -> Value {
        arguments["session_id"] = json!(self.session);
        self.request("tools/call", json!({"name":name, "arguments":arguments}))
    }

    /// Runs a shell script in the session and returns what it printed. It goes
    /// there as a file: launch_app refuses a command that names a path the
    /// session does not have.
    fn run(&mut self, script: &str) -> String {
        self.steps += 1;
        let step = |kind: &str| self.workdir.join(format!("step-{}.{kind}", self.steps));
        let (file, part, done) = (step("sh"), step("part"), step("out"));
        std::fs::write(&file, script).expect("write a script");
        let command = format!(
            "sh '{}' > '{}' 2>&1; mv '{}' '{}'",
            file.display(),
            part.display(),
            part.display(),
            done.display()
        );
        let launched = self.tool(
            "launch_app",
            json!({"command":command, "expect_window":false}),
        );
        assert!(launched["error"].is_null(), "{launched}");
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Ok(output) = std::fs::read_to_string(&done) {
                return output.trim_end().to_owned();
            }
            assert!(
                Instant::now() < deadline,
                "the session never finished: {script}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The files with a key in them that the session can read in HOME and in the
    /// binds of host folders below /run.
    fn leaks(&mut self, keys: &Keys) -> String {
        self.run(&format!(
            "grep --recursive --devices=skip --files-with-matches '{PATTERN}' {} /run /tmp 2>/dev/null | sort",
            keys.home.display()
        ))
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        if !self.session.is_empty() {
            let _ = self.tool("session_stop", json!({}));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What a session without any key must do, however its HOME is laid out.
fn has_no_key(desk: &mut Desk, keys: &Keys) {
    let before = keys.files();
    assert_eq!(desk.run("cat ~/ordinary"), "host", "HOME is not the host's");
    assert_eq!(desk.leaks(keys), "", "the session can read these keys");
    assert_eq!(
        desk.run("env | grep -E '^(SSH_AUTH_SOCK|SSH_AGENT_PID|GH_TOKEN|AWS_SECRET_ACCESS_KEY)='"),
        "",
        "the session's environment has a key or an agent"
    );
    // A read-only bind lets a program connect to a socket, so the path is masked.
    let agent = desk.run(&format!(
        "SSH_AUTH_SOCK={}/agent ssh-add -l; echo \"exit $?\"",
        keys.agent_folder.display()
    ));
    assert!(agent.ends_with("exit 2"), "the agent answers: {agent}");
    // The bind of HOME for a socket or a database is a second way to a key.
    assert_eq!(
        desk.run("find /run -name id_made_up -o -name id_other 2>/dev/null; echo searched"),
        "searched"
    );
    assert_eq!(
        desk.run("ls -A ~/.ssh | sort | tr '\\n' ' '"),
        "config known_hosts parts",
        "~/.ssh is not left with what holds no key"
    );
    let git = desk.run(&keys.git());
    assert!(
        git.contains("Permission denied (publickey)") && git.ends_with("exit 128"),
        "git does not say that the key is missing: {git}"
    );
    // A program can sign in anew, and the host keeps what it had.
    assert_eq!(
        desk.run("for f in ~/.netrc ~/.git-credentials ~/.docker/config.json ~/.ssh/id_new ~/.gnupg/new ~/.config/gh/hosts.yml ~/.aws/credentials; do printf session > $f || echo $f; done; cat ~/.netrc ~/.git-credentials ~/.docker/config.json ~/.ssh/id_new ~/.gnupg/new ~/.config/gh/hosts.yml ~/.aws/credentials"),
        "session".repeat(7)
    );
    assert_eq!(keys.files(), before, "the session changed the host's keys");
    for new in [".ssh/id_new", ".gnupg/new"] {
        assert!(!keys.home.join(new).exists(), "{new} reached the host");
    }
}

#[test]
fn the_texts_a_client_reads_name_the_option() {
    let home = tempfile::tempdir().expect("a private HOME");
    let mut command = Command::new(server());
    command
        .args(["--autoclean", "--no-viewer"])
        .env("HOME", home.path())
        .env("XDG_CACHE_HOME", home.path().join(".cache"))
        .env("XDG_STATE_HOME", home.path().join(".local/state"));
    let mut desk = Desk::connect(command);
    let listed = desk.request("tools/list", json!({}));
    let tool = listed["result"]["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|tool| tool["name"] == "session_start")
        .unwrap_or_else(|| panic!("no session_start: {listed}"));
    let description = tool["description"].as_str().expect("a description");
    assert!(description.contains("host_keys_for"), "{description}");
    let length = description.chars().count();
    assert!(length <= 2048, "a client cuts {length} characters");
    let schema = tool["inputSchema"].to_string();
    for name in NAMES {
        assert!(schema.contains(&format!("\"{name}\"")), "{name}: {schema}");
    }
    let refused = desk
        .request(
            "tools/call",
            json!({"name":"session_start", "arguments":{"host_keys_for":["ssh", "keyring"]}}),
        )
        .to_string();
    assert!(refused.contains("keyring"), "{refused}");
    for name in NAMES {
        assert!(refused.contains(&format!("`{name}`")), "{name}: {refused}");
    }
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, sshd, and input devices"]
fn a_session_that_names_nothing_gets_no_key() {
    let keys = Keys::new("none");
    let mut desk = Desk::start(&keys, false);
    let started = desk.session(json!({}));
    assert_eq!(started["home_overlays"], "one overlay", "{started}");
    let note = started["host_keys"]
        .as_str()
        .unwrap_or_else(|| panic!("the result names nothing that is hidden: {started}"));
    assert!(note.contains(&NAMES.join(", ")), "{note}");
    assert!(
        note.contains("git push") && note.contains("host_keys_for"),
        "{note}"
    );
    has_no_key(&mut desk, &keys);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, sshd, and input devices"]
fn a_session_that_names_ssh_reaches_the_agent_and_nothing_else() {
    let keys = Keys::new("ssh");
    let mut desk = Desk::start(&keys, false);
    let started = desk.session(json!({"host_keys_for":["ssh"]}));
    let note = started["host_keys"].as_str().unwrap_or_default();
    assert!(
        note.contains("gpg, gh, aws, gcloud, docker, netrc") && !note.contains("ssh"),
        "{started}"
    );
    let agent = desk.run("ssh-add -l");
    assert!(agent.contains("made-up-key"), "no agent: {agent}");
    let git = desk.run(&keys.git());
    assert_eq!(git, "exit 0");
    // The binds of HOME for its socket and its database show ~/.ssh as well.
    let leaks = desk.leaks(&keys);
    assert!(
        !leaks.is_empty() && leaks.lines().all(|path| path.ends_with("/.ssh/id_other")),
        "the session has other keys than those it asked for: {leaks}"
    );
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, sshd, user namespaces, and input devices"]
fn a_home_in_parts_hides_the_keys_too() {
    let keys = Keys::new("parts");
    let mut desk = Desk::start(&keys, true);
    let started = desk.session(json!({}));
    assert!(
        started["home_overlays"]
            .as_str()
            .is_some_and(|layout| layout.contains(" overlays, since mounts lie below HOME")),
        "{started}"
    );
    has_no_key(&mut desk, &keys);
}

#[test]
#[ignore = "requires KDE, KWin, bubblewrap, pasta, sshd, a systemd user manager, and input devices"]
fn no_session_reaches_the_user_manager_or_a_container_engine() {
    let keys = Keys::new("manager");
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR"));
    assert!(
        runtime.join("systemd/private").exists(),
        "the test needs a user manager"
    );
    let name = format!("kwin-mcp-1147-{}.sock", std::process::id());
    let _sockets = Sockets::new(vec![
        // This one gives the session a bind of the whole runtime directory.
        runtime.join(&name),
        runtime.join("podman").join(&name),
        keys.home.join(".docker/run/docker.sock"),
        keys.home.join(".local/share/containers/podman/podman.sock"),
    ]);
    let mut desk = Desk::start(&keys, false);
    desk.session(json!({"host_keys_for": NAMES}));
    let shown = desk.run(&format!(
        "find /run/kwin-mcp-host-sockets -name '{name}' -type s"
    ));
    assert_eq!(
        shown.lines().count(),
        1,
        "not the one socket at the top of the runtime directory: {shown}"
    );
    // systemctl is no way to ask: it refuses a manager outside its PID namespace by
    // itself, and other programs do not.
    let managers = desk.run(
        "for folder in \"$XDG_RUNTIME_DIR\" /run/kwin-mcp-host-sockets/*; do [ -S \"$folder/systemd/private\" ] && echo \"$folder\"; done; echo searched",
    );
    assert_eq!(
        managers, "searched",
        "a session has the socket of the user manager"
    );
    assert_eq!(
        desk.run("find ~ /run -type s '(' -name docker.sock -o -name podman.sock ')' 2>/dev/null; echo searched"),
        "searched",
        "a session has the socket of a container engine"
    );
}
