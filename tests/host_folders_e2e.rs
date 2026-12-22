#![allow(clippy::expect_used)]

//! `kwin-mcp --hold-host-folders`, the step that a session's sandbox takes
//! before bwrap (#1102, #1108). Each case runs it as pasta does, as root of a
//! user namespace, with the real bwrap behind it, while this process is the
//! host that removes folders and entries. It needs user namespaces and
//! bubblewrap, and no desktop.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(20);

struct Lab(PathBuf);

impl Lab {
    fn new(name: &str) -> Self {
        let root = std::env::var_os("KWIN_MCP_TEST_TMPDIR")
            .or_else(|| std::env::var_os("TMPDIR"))
            .map_or_else(|| PathBuf::from("/var/tmp"), PathBuf::from);
        let lab = Self(root.join(format!("k1102-{}-{name}", std::process::id())));
        // As in a session: its files, the stage among them, are below HOME.
        for directory in ["stage", "upper", "work", "upper-lock", "work-lock"] {
            std::fs::create_dir_all(lab.twin(directory)).expect("make the session's files");
        }
        lab
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn twin(&self, name: &str) -> PathBuf {
        self.0.join("home/twin").join(name)
    }

    fn write(&self, name: &str) {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("make a folder");
        std::fs::write(path, name).expect("write a file");
    }

    /// Runs the step with `folders`, then bwrap with `binds` and `script` in
    /// it. The host removes something with `removes` before the step starts,
    /// or between the step and bwrap.
    fn run(
        &self,
        folders: &[&str],
        binds: &[&str],
        script: &str,
        late: bool,
        removes: impl FnOnce(),
    ) -> Output {
        let place = |argument: &&str| {
            argument
                .replace("{lab}", &self.0.display().to_string())
                .replace("{stage}", &self.twin("stage").display().to_string())
        };
        let (reached, removed) = (self.path("reached"), self.path("removed"));
        let wait = format!(
            "touch '{}'; n=0; while [ ! -e '{}' ] && [ $n -lt 200 ]; do sleep 0.05; n=$((n+1)); done; \
             exec \"$@\"",
            reached.display(),
            removed.display()
        );
        let removes = if late {
            Some(removes)
        } else {
            removes();
            std::fs::write(&removed, "").expect("let the step go on");
            None
        };
        let server = std::env::var_os("KWIN_MCP_E2E_SERVER")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_kwin-mcp").into());
        let child = Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount"])
            .arg(server)
            .arg("--hold-host-folders")
            .arg(self.twin("stage"))
            .args(["--shown", "/", "root"])
            .args(folders.iter().map(place))
            .args(["--", "sh", "-c", &wait, "sh", "bwrap"])
            .args(["--unshare-user", "--unshare-pid", "--die-with-parent"])
            .arg("--ro-bind")
            .arg(self.twin("stage/root"))
            .args(["/", "--tmpfs", "/run"])
            .args(binds.iter().map(place))
            .args(["--dev", "/dev", "--proc", "/proc", "--"])
            .args(["sh", "-c", &place(&script)])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the step");
        if let Some(removes) = removes {
            let deadline = Instant::now() + LIMIT;
            while !reached.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            removes();
            std::fs::write(&removed, "").expect("let bwrap start");
        }
        child.wait_with_output().expect("wait for the session")
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn starts_without_what_the_host_removed(late: bool) {
    let lab = Lab::new(if late { "late" } else { "early" });
    for file in [
        "home/kept",
        "home/lock/held",
        "goes/plain",
        "goes/desktop",
        "stays/plain",
        "stays/leaves",
        "stays/desktop",
        "stays/secret/key",
        "becomes/file",
    ] {
        lab.write(file);
    }
    let output = lab.run(
        &[
            "--layer",
            "{lab}/home",
            "layers/0",
            "--same-as",
            "{lab}/home",
            "--layer",
            "{lab}/home/lock",
            "layers/1",
            "--shown",
            "{lab}/goes",
            "sockets/0",
            "--mask",
            "desktop",
            "--shown",
            "{lab}/stays",
            "sockets/1",
            "--mask",
            "leaves",
            "--mask",
            "desktop",
            "--mask",
            "secret",
            "--mask",
            "secret/key",
            "--mask",
            "never/there",
            "--shown",
            "{lab}/becomes",
            "sockets/2",
        ],
        &[
            "--overlay-src",
            "{stage}/layers/0",
            "--overlay",
            "{lab}/home/twin/upper",
            "{lab}/home/twin/work",
            "{lab}/home",
            "--overlay-src",
            "{stage}/layers/1",
            "--overlay",
            "{lab}/home/twin/upper-lock",
            "{lab}/home/twin/work-lock",
            "{lab}/home/lock",
            "--ro-bind",
            "{stage}/sockets",
            "/run/sockets",
        ],
        "cd {lab}/home && cat kept && echo && echo new > kept \
         && test ! -e lock/held && echo new > lock/new && cat lock/new \
         && cd /run/sockets && stat -c '%F, %n' * */* \
         && echo \"in the mask and the stage: $(ls -A 1/secret)$(ls -A {stage})\" \
         && echo \"mounts of the stage: $(cut -d ' ' -f 5 /proc/self/mountinfo | grep -c {stage})\"; \
         touch 1/new 1/secret/new; exit 0",
        late,
        || {
            std::fs::remove_dir_all(lab.path("home/lock")).expect("remove a lower folder");
            std::fs::remove_dir_all(lab.path("goes")).expect("remove a folder of sockets");
            std::fs::remove_file(lab.path("stays/leaves")).expect("remove a masked entry");
            std::fs::remove_dir_all(lab.path("becomes")).expect("remove another folder");
            std::fs::write(lab.path("becomes"), "").expect("put a file in its place");
        },
    );
    let stderr = text(&output.stderr);
    assert!(output.status.success(), "{}: {stderr}", output.status);
    // The two folders that are gone are there and empty, the masks of the two
    // entries that stay are there, and nothing of the stage itself is. The file in
    // lock is read by its name: the kernel lists no overlay whose lower folder was
    // removed (getdents64 gives ENOENT), also when it goes after the mount.
    let expected = "home/kept\nnew\n\
         directory, 0\ndirectory, 1\ndirectory, 2\n\
         character special file, 1/desktop\nregular file, 1/plain\ndirectory, 1/secret\n\
         in the mask and the stage: \nmounts of the stage: 0\n";
    assert_eq!(text(&output.stdout), expected, "{stderr}");
    assert_eq!(
        stderr.matches("Read-only file system").count(),
        2,
        "a shown folder and its masks are read-only: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(lab.path("home/kept")).expect("the host's file"),
        "home/kept",
        "the session writes to its own layer"
    );
}

#[test]
#[ignore = "requires user namespaces and bubblewrap"]
fn a_session_starts_without_what_the_host_removed_before_the_step() {
    starts_without_what_the_host_removed(false);
}

#[test]
#[ignore = "requires user namespaces and bubblewrap"]
fn a_session_starts_without_what_the_host_removed_after_the_step() {
    starts_without_what_the_host_removed(true);
}

#[test]
#[ignore = "requires user namespaces and bubblewrap"]
fn a_shared_folder_is_written_through_and_a_missing_one_is_named() {
    let lab = Lab::new("shared");
    lab.write("home/state/database");
    lab.write("home/state/app.sock");
    let folders = [
        "--shared",
        "{lab}/home/state",
        "shared/0",
        "--mask",
        "app.sock",
        "--mask",
        "gone.sock",
    ];
    let binds = ["--bind", "{stage}/shared/0", "{lab}/home/state"];
    let script = "cd {lab}/home/state && echo new > database && stat -c '%F, %n' *";
    let output = lab.run(&folders, &binds, script, false, || {});
    let stderr = text(&output.stderr);
    assert!(output.status.success(), "{}: {stderr}", output.status);
    assert_eq!(
        text(&output.stdout),
        "character special file, app.sock\nregular file, database\n",
        "{stderr}"
    );
    let state = lab.path("home/state");
    let read = |name: &str| std::fs::read_to_string(state.join(name));
    assert_eq!(read("database").expect("the shared file"), "new\n");
    assert_eq!(
        read("app.sock").expect("the masked file"),
        "home/state/app.sock"
    );
    assert!(
        !Path::new(&state).join("gone.sock").exists(),
        "a mask made a file on the host"
    );

    let output = lab.run(&folders, &binds, script, false, || {
        std::fs::remove_dir_all(&state).expect("remove the shared folder");
    });
    let stderr = text(&output.stderr);
    assert!(!output.status.success(), "{}", text(&output.stdout));
    assert!(
        stderr.contains(&state.display().to_string()) && stderr.contains("No such file"),
        "the reason must name the folder: {stderr}"
    );
    assert!(output.stdout.is_empty(), "bwrap must not have run");
}

#[test]
#[ignore = "requires user namespaces and bubblewrap"]
fn a_home_that_is_gone_or_another_folder_ends_the_start() {
    let lab = Lab::new("home");
    lab.write("home/kept");
    // The directory that an unmounted view of HOME leaves behind.
    std::fs::create_dir(lab.path("view")).expect("make the mount point");
    for (source, reason) in [
        ("{lab}/view", "view is not"),
        ("{lab}/absent", "No such file"),
    ] {
        let output = lab.run(
            &["--layer", source, "layers/0", "--same-as", "{lab}/home"],
            &[],
            "echo started",
            false,
            || {},
        );
        let stderr = text(&output.stderr);
        assert!(!output.status.success(), "{source}: {stderr}");
        assert!(stderr.contains(reason), "{source}: {stderr}");
        assert!(output.stdout.is_empty(), "{source}: bwrap ran");
    }
}

#[test]
#[ignore = "requires user namespaces and bubblewrap"]
fn a_socket_is_shown_without_its_neighbours() {
    use std::os::unix::net::UnixListener;
    let lab = Lab::new("one");
    std::fs::create_dir(lab.path("run")).expect("make a folder of sockets");
    let named = lab.path("run/named");
    let _named = UnixListener::bind(&named).expect("listen at the named socket");
    let _beside = UnixListener::bind(lab.path("run/beside")).expect("listen beside it");
    let folders = ["--socket", "{lab}/run/named", "sockets/0"];
    let binds = ["--ro-bind", "{stage}/sockets", "/run/sockets"];
    let script = "stat -c '%F, %n' /run/sockets/*";
    let output = lab.run(&folders, &binds, script, false, || {});
    let stderr = text(&output.stderr);
    assert!(output.status.success(), "{}: {stderr}", output.status);
    assert_eq!(text(&output.stdout), "socket, /run/sockets/0\n", "{stderr}");

    // The session asked for this one, so it does not start without it.
    for (file, reason) in [(false, "No such file"), (true, "is no socket any more")] {
        let output = lab.run(&folders, &binds, script, false, || {
            std::fs::remove_file(&named).expect("remove the named socket");
            if file {
                std::fs::write(&named, "").expect("put a file in its place");
            }
        });
        let stderr = text(&output.stderr);
        assert!(!output.status.success(), "{}", text(&output.stdout));
        assert!(
            stderr.contains(&named.display().to_string()) && stderr.contains(reason),
            "the reason must name the socket: {stderr}"
        );
        std::fs::write(&named, "").expect("something for the next case to remove");
    }
}
