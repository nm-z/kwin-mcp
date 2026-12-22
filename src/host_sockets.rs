//! Which Unix sockets of the host's programs a session gets: those that
//! `session_start` names in `host_sockets`, and the agents of the keys that it asks
//! for in `host_keys_for`. The default is none.
//!
//! What a session has without them is its own: its bus, display and sound, and the
//! filtered proxies for the host's buses. Avahi's socket, which resolves `.local`
//! names, is bound as well.
//!
//! - A named socket is mounted alone (`host_folders::Kind::Socket`), so nothing
//!   beside it is there. It is the socket that exists when the session starts.
//! - A named folder is mounted as it is, so the session also reaches a socket that
//!   its program makes anew there under the same name.
//!
//! In both cases the session finds the socket under the host's path below HOME, or
//! under the same name below its own runtime directory.
//!
//! Every other socket that exists when the session starts is out of reach. A bind
//! of a folder lets a program connect to the sockets in it, also a read-only one, so
//! the binds of the root, of mounts below HOME, of `host_write_paths` and of the
//! folders of live databases mask them. An overlay does not: below HOME a host
//! socket refuses every connection. Its name is taken away there too, so that a
//! program finds no trace of another instance and can listen under that name itself
//! (#869).

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

/// The directories that a session has for itself, whatever the host has there.
const OWN_IN_SESSION: [&str; 5] = ["/run", "/tmp", "/dev", "/proc", "/sys"];

/// Whether the session sees the host's file at `path` through the bind of the root.
pub fn in_root(path: &Path, home: &Path) -> bool {
    !path.starts_with(home) && !OWN_IN_SESSION.iter().any(|own| path.starts_with(own))
}

/// A directory of the user in which `host_sockets` may name something.
struct Place {
    /// Links resolved, as the paths of sockets are compared.
    real: PathBuf,
    /// Where the session has what the host has in it.
    session: PathBuf,
}

/// HOME and the user's runtime directory.
pub struct Places([Place; 2]);

impl Places {
    /// `own_runtime` is the session's runtime directory.
    pub fn new(home: &Path, runtime: &Path, own_runtime: &Path) -> std::io::Result<Self> {
        Ok(Self([
            Place {
                real: std::fs::canonicalize(home)?,
                session: home.to_path_buf(),
            },
            Place {
                real: std::fs::canonicalize(runtime)?,
                session: own_runtime.to_path_buf(),
            },
        ]))
    }

    /// Where the session has the host's file at `real`.
    pub fn in_session(&self, real: &Path) -> Option<PathBuf> {
        self.0.iter().find_map(|place| {
            let relative = real.strip_prefix(&place.real).ok()?;
            Some(place.session.join(relative))
        })
    }

    /// `real` below the user's runtime directory.
    pub fn in_runtime<'a>(&self, real: &'a Path) -> Option<&'a Path> {
        real.strip_prefix(&self.0[1].real).ok()
    }

    /// `name` in the session's own runtime directory.
    pub fn own_runtime(&self, name: &str) -> PathBuf {
        self.0[1].session.join(name)
    }

    fn is_one(&self, real: &Path) -> bool {
        self.0.iter().any(|place| place.real == real)
    }
}

/// One socket or one folder of sockets that the session gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    /// Links resolved.
    pub source: PathBuf,
    pub folder: bool,
    /// Each socket: its path below `source`, which is empty for a single one, and
    /// its path in the session.
    pub links: Vec<(PathBuf, PathBuf)>,
}

impl Shown {
    pub fn one(source: PathBuf, session: PathBuf) -> Self {
        Self {
            source,
            folder: false,
            links: vec![(PathBuf::new(), session)],
        }
    }

    pub fn has(&self, socket: &Path) -> bool {
        if self.folder {
            socket.starts_with(&self.source)
        } else {
            socket == self.source
        }
    }
}

/// What is known of a socket with a path.
#[derive(Clone, Copy, Default)]
struct Socket {
    /// A program waits there for connections or messages.
    listens: bool,
    /// A program of the host's desktop does, or nothing can tell who.
    desktop: bool,
    /// There is no file at the path.
    gone: bool,
}

/// The sockets with a path on this host, by their path with links resolved.
#[derive(Default)]
pub struct Sockets(BTreeMap<PathBuf, Socket>);

impl Sockets {
    /// Adds a line of /proc/net/unix. Its path is the one the program gave, which
    /// can be that of another mount namespace: a path at which this host has another
    /// kind of file, or no folder, is left out. One without a file is kept, because
    /// its program may be about to make the socket anew.
    pub fn add(&mut self, path: &Path, listens: bool, desktop: bool) {
        let Some(real) = path
            .parent()
            .filter(|_| path.is_absolute())
            .and_then(|folder| std::fs::canonicalize(folder).ok())
            .zip(path.file_name())
            .map(|(folder, name)| folder.join(name))
        else {
            return;
        };
        let gone = match std::fs::symlink_metadata(&real) {
            Ok(file) if file.file_type().is_socket() => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            _ => return,
        };
        let socket = self.0.entry(real).or_default();
        socket.listens |= listens;
        socket.desktop |= listens && desktop;
        socket.gone = gone;
    }

    /// Adds the sockets that their programs renamed: /proc/net/unix keeps the first
    /// name of a socket, so the file that a program moved over the last one of its
    /// sockets is not in it. Such a file lies beside the known sockets, and what is
    /// known of those without a file there holds for it.
    pub fn add_renamed(&mut self) {
        let folders: BTreeSet<PathBuf> = self
            .0
            .keys()
            .filter_map(|real| real.parent().map(Path::to_path_buf))
            .collect();
        for folder in folders {
            let mut moved = Socket::default();
            for (_, known) in self
                .0
                .iter()
                .filter(|(real, known)| known.gone && real.parent() == Some(folder.as_path()))
            {
                moved.listens |= known.listens;
                moved.desktop |= known.desktop;
            }
            for file in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
                if file.file_type().is_ok_and(|kind| kind.is_socket()) {
                    self.0.entry(file.path()).or_insert(moved);
                }
            }
        }
    }

    /// The sockets that the session gets for what `host_sockets` names.
    /// `kept_out` says why no session gets what is at a path, and `desktop` why it
    /// does not get a socket of the host's desktop.
    pub fn named(
        &self,
        paths: &[PathBuf],
        places: &Places,
        kept_out: &dyn Fn(&Path) -> Option<&'static str>,
        desktop: &'static str,
    ) -> Result<Vec<Shown>, String> {
        let found = paths
            .iter()
            .map(|path| {
                self.find(path, places, kept_out, desktop)
                    .map_err(|reason| format!("host_sockets: {} {reason}", path.display()))
            })
            .collect::<Result<Vec<Shown>, String>>()?;
        let mut shown: Vec<Shown> = Vec::new();
        for one in &found {
            // A folder that is named as well has the socket already.
            let inside = found
                .iter()
                .any(|other| other.folder && other.source != one.source && other.has(&one.source));
            if !inside && !shown.contains(one) {
                shown.push(one.clone());
            }
        }
        Ok(shown)
    }

    fn find(
        &self,
        path: &Path,
        places: &Places,
        kept_out: &dyn Fn(&Path) -> Option<&'static str>,
        desktop: &'static str,
    ) -> Result<Shown, String> {
        if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
            return Err("is not an absolute path without '..'".to_owned());
        }
        let real = std::fs::canonicalize(path).map_err(|error| format!("is not there: {error}"))?;
        if places.is_one(&real) {
            return Err(
                "is all of HOME or of the runtime directory; name a socket in it, or its folder"
                    .to_owned(),
            );
        }
        let Some(session) = places.in_session(&real) else {
            return Err("is neither below HOME nor in the user's runtime directory".to_owned());
        };
        let refusal = |socket: &Path| {
            let held = self.0.get(socket).is_some_and(|known| known.desktop);
            kept_out(socket).or(held.then_some(desktop))
        };
        if let Some(reason) = refusal(&real) {
            return Err(reason.to_owned());
        }
        let file = std::fs::metadata(&real).map_err(|error| format!("is not there: {error}"))?;
        if file.uid() != nix::unistd::geteuid().as_raw() {
            return Err("belongs to another user".to_owned());
        }
        if file.file_type().is_socket() {
            return if self.0.get(&real).is_some_and(|known| known.listens) {
                Ok(Shown::one(real, session))
            } else {
                Err("is a socket on which no program listens".to_owned())
            };
        }
        if !file.is_dir() {
            return Err("is neither a socket nor a folder of sockets".to_owned());
        }
        let mut links = Vec::new();
        for (socket, known) in &self.0 {
            let Ok(relative) = socket.strip_prefix(&real) else {
                continue;
            };
            if let Some(reason) = refusal(socket) {
                return Err(format!(
                    "holds {}, which {reason}; name the sockets that the session needs one by one",
                    relative.display()
                ));
            }
            if known.listens {
                links.push((relative.to_path_buf(), session.join(relative)));
            }
        }
        if links.is_empty() {
            return Err("holds no socket on which a program listens".to_owned());
        }
        Ok(Shown {
            source: real,
            folder: true,
            links,
        })
    }

    /// The sockets on which a program listens, with whether the desktop's does.
    pub fn listening(&self) -> impl Iterator<Item = (&Path, bool)> {
        self.0
            .iter()
            .filter(|(_, known)| known.listens)
            .map(|(real, known)| (real.as_path(), known.desktop))
    }

    /// The names of every socket that the session does not get: where it really is,
    /// and, below HOME, where the session sees it.
    pub fn hidden(&self, shown: &[Shown], places: &Places) -> Vec<PathBuf> {
        self.0
            .keys()
            .filter(|real| !shown.iter().any(|one| one.has(real)))
            .flat_map(|real| {
                let home = places.0[0].real.as_path();
                let seen = real
                    .starts_with(home)
                    .then(|| places.in_session(real))
                    .flatten();
                std::iter::once(real.clone()).chain(seen)
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{Places, Shown, Sockets, in_root};
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};

    const DESKTOP: &str = "is held by a program of the desktop";

    /// A made-up host with sockets in HOME, the runtime directory and one more.
    struct Made {
        root: tempfile::TempDir,
        sockets: Sockets,
        listeners: Vec<UnixListener>,
    }

    impl Made {
        fn new(listening: &[&str]) -> std::io::Result<Self> {
            let mut made = Self {
                root: tempfile::Builder::new().prefix("so").tempdir_in("/tmp")?,
                sockets: Sockets::default(),
                listeners: Vec::new(),
            };
            for folder in ["home", "run", "other"] {
                std::fs::create_dir(made.path(folder))?;
            }
            for name in listening {
                let path = made.path(name);
                path.parent().map_or(Ok(()), std::fs::create_dir_all)?;
                made.listeners.push(UnixListener::bind(&path)?);
                made.sockets.add(&path, true, name.contains("desktop"));
            }
            Ok(made)
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.root.path().join(relative)
        }

        fn places(&self) -> std::io::Result<Places> {
            Places::new(
                &self.path("home"),
                &self.path("run"),
                Path::new("/session/run"),
            )
        }

        fn named(&self, names: &[&str]) -> Result<Vec<Shown>, String> {
            let paths: Vec<PathBuf> = names.iter().map(|name| self.path(name)).collect();
            let places = self.places().map_err(|error| error.to_string())?;
            let bus = self.path("run/bus");
            self.sockets.named(
                &paths,
                &places,
                &|path| (path == bus).then_some("is the user's bus"),
                DESKTOP,
            )
        }

        fn refused(&self, name: &str) -> String {
            self.named(&[name]).err().unwrap_or_default()
        }
    }

    #[test]
    fn a_named_socket_comes_alone_and_a_folder_with_all_of_its_sockets() -> Result<(), String> {
        let made = Made::new(&["home/a/one.sock", "home/a/two.sock", "run/tool/x.sock"])
            .map_err(|error| error.to_string())?;
        let home = made.path("home");
        assert_eq!(
            made.named(&["home/a/one.sock"])?,
            [Shown::one(home.join("a/one.sock"), home.join("a/one.sock"))]
        );
        let folder = Shown {
            source: made.path("run/tool"),
            folder: true,
            links: vec![("x.sock".into(), "/session/run/tool/x.sock".into())],
        };
        assert_eq!(made.named(&["run/tool"])?, [folder.clone()]);
        // Named twice, by itself and with its folder, it is there once.
        assert_eq!(
            made.named(&["run/tool/x.sock", "run/tool", "run/tool"])?,
            [folder]
        );
        assert_eq!(made.named(&["home/a"])?[0].links.len(), 2);
        assert!(made.named(&[])?.is_empty());
        Ok(())
    }

    #[test]
    fn what_a_session_cannot_get_is_refused_with_the_reason() -> std::io::Result<()> {
        let made = Made::new(&[
            "home/desktop.sock",
            "home/mixed/desktop.sock",
            "home/mixed/tool.sock",
            "run/bus",
            "other/far.sock",
        ])?;
        std::fs::write(made.path("home/file"), "")?;
        std::fs::create_dir(made.path("home/empty"))?;
        drop(UnixListener::bind(made.path("home/dead.sock"))?);
        for (name, reason) in [
            ("home/desktop.sock", DESKTOP),
            ("home/mixed", "holds desktop.sock, which is held by"),
            ("run/bus", "is the user's bus"),
            ("run", "is all of HOME or of the runtime directory"),
            ("home", "is all of HOME or of the runtime directory"),
            ("other/far.sock", "is neither below HOME nor in"),
            ("home/../other/far.sock", "is not an absolute path"),
            ("home/file", "is neither a socket nor a folder"),
            ("home/empty", "holds no socket"),
            ("home/dead.sock", "on which no program listens"),
            ("home/absent", "is not there"),
        ] {
            let said = made.refused(name);
            assert!(
                said.starts_with("host_sockets: ") && said.contains(reason),
                "{name}: {said}"
            );
        }
        Ok(())
    }

    #[test]
    fn every_other_socket_is_hidden_and_no_other_file() -> Result<(), String> {
        let mut made = Made::new(&[
            "home/named.sock",
            "home/tool/a.sock",
            "home/desktop.sock",
            "other/b.sock",
        ])
        .map_err(|error| error.to_string())?;
        let path = |name: &str| made.root.path().join(name);
        // A program that makes its socket anew, and paths of another mount namespace.
        let (again, file, absent) = (
            path("home/again.sock"),
            path("home/file"),
            path("home/no/folder.sock"),
        );
        std::fs::write(&file, "").map_err(|error| error.to_string())?;
        for name in [&again, &file, &absent] {
            made.sockets.add(name, true, false);
        }
        made.sockets.add(Path::new("relative.sock"), true, false);
        let shown = made.named(&["home/named.sock", "home/tool"])?;
        let places = made.places().map_err(|error| error.to_string())?;
        assert_eq!(
            made.sockets.hidden(&shown, &places),
            [
                again,
                made.path("home/desktop.sock"),
                made.path("other/b.sock")
            ]
        );
        assert_eq!(made.sockets.hidden(&[], &places).len(), 5);
        Ok(())
    }

    #[test]
    fn a_renamed_socket_is_known_by_what_its_folder_lost() -> Result<(), String> {
        let mut made = Made::new(&["home/a/x.next", "home/b/desktop.next", "home/c/kept.sock"])
            .map_err(|error| error.to_string())?;
        for (from, to) in [
            ("home/a/x.next", "home/a/x.sock"),
            ("home/b/desktop.next", "home/b/y.sock"),
        ] {
            std::fs::rename(made.path(from), made.path(to)).map_err(|error| error.to_string())?;
        }
        drop(UnixListener::bind(made.path("home/c/dead.sock")));
        // As the server reads them: after the programs renamed them.
        let mut sockets = Sockets::default();
        for name in ["home/a/x.next", "home/b/desktop.next", "home/c/kept.sock"] {
            sockets.add(&made.path(name), true, name.contains("desktop"));
        }
        sockets.add_renamed();
        made.sockets = sockets;
        assert_eq!(made.named(&["home/a/x.sock"])?.len(), 1);
        assert!(made.refused("home/b/y.sock").contains(DESKTOP));
        assert!(made.refused("home/c/dead.sock").contains("no program"));
        let places = made.places().map_err(|error| error.to_string())?;
        let hidden = made.sockets.hidden(&[], &places);
        for name in ["home/a/x.sock", "home/b/y.sock", "home/c/dead.sock"] {
            assert!(hidden.contains(&made.path(name)), "{name}");
        }
        Ok(())
    }

    #[test]
    fn the_root_shows_what_the_session_has_no_place_of_its_own_for() {
        let home = Path::new("/home/user");
        for (path, shown) in [
            ("/var/lib/db.sock", true),
            ("/data/x", true),
            ("/run/user/1000/x", false),
            ("/tmp/x", false),
            ("/home/user/x", false),
            ("/home/other/x", true),
        ] {
            assert_eq!(in_root(Path::new(path), home), shown, "{path}");
        }
    }
}
