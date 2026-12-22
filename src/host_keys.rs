//! The user's keys and command line sign-ins, which a session has only when
//! `session_start` names them in `host_keys_for` (#1147).
//!
//! A name stands for directories, files, agent sockets and environment
//! variables, wherever this host has them. What a session does not get:
//!
//! - A directory is an empty one on the session's disk, so a program can sign in
//!   anew and what it writes ends with the session.
//! - A file is absent, and a socket has no name in the session. The aliases under
//!   which a session reaches host sockets and databases mask them as well.
//! - A variable is unset.
//!
//! From `~/.ssh` a session keeps copies of `config` and `known_hosts`. They hold no
//! key, and without them SSH blames an unknown host name or host key, not the key
//! that is missing.

use crate::{OverlayMount, OverlayPlan};
use std::ffi::OsString;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Keys {
    Ssh,
    Gpg,
    Gh,
    Aws,
    Gcloud,
    Docker,
    Netrc,
}

const ALL: [Keys; 7] = [
    Keys::Ssh,
    Keys::Gpg,
    Keys::Gh,
    Keys::Aws,
    Keys::Gcloud,
    Keys::Docker,
    Keys::Netrc,
];

/// The variable that names the SSH agent's socket.
const SSH_AGENT: &str = "SSH_AUTH_SOCK";
/// Name in the session's runtime directory of an SSH agent that is neither in
/// HOME nor in the user's runtime directory.
pub const AGENT_LINK: &str = "host-ssh-agent";
/// The most configuration files of SSH that are read, against files that include
/// each other.
const MAX_SSH_FILES: usize = 64;
/// Names below HOME under which password managers offer an SSH agent.
const HOME_AGENTS: &[&str] = &[
    ".1password/agent.sock",
    ".bitwarden-ssh-agent.sock",
    ".var/app/com.bitwarden.desktop/data/.bitwarden-ssh-agent.sock",
];
/// Names below the user's runtime directory under which SSH agents listen.
const RUNTIME_AGENTS: &[&str] = &[
    "ssh-agent.socket",
    "ssh-agent",
    "openssh_agent",
    "gcr/ssh",
    GPG_SSH_AGENT,
];
/// Directory of GnuPG's sockets below the user's runtime directory.
const GPG_SOCKETS: &str = "gnupg";
/// gpg-agent in the place of an SSH agent.
const GPG_SSH_AGENT: &str = "gnupg/S.gpg-agent.ssh";
/// Directories of the host that a session has its own of, without any host file.
const PRIVATE_IN_SESSION: &[&str] = &["/run", "/tmp"];
/// Where container engines keep their sockets below HOME. Whoever reaches one can
/// start a program that sees all of this machine, so no session has them. Those in
/// the runtime directory are in HOST_SECRET_ENTRIES of `main.rs`.
const ENGINES: &[&str] = &[
    ".docker/run",
    ".docker/desktop",
    ".local/share/docker",
    ".local/share/containers",
    ".local/share/containerd",
];
/// The directory in a session's disk twin that holds its empty key directories.
const EMPTY_KEYS_DIR: &str = "key-stores";

impl Keys {
    const fn name(self) -> &'static str {
        match self {
            Self::Ssh => "ssh",
            Self::Gpg => "gpg",
            Self::Gh => "gh",
            Self::Aws => "aws",
            Self::Gcloud => "gcloud",
            Self::Docker => "docker",
            Self::Netrc => "netrc",
        }
    }

    /// The variables that hold a key, or that lead to an agent.
    const fn variables(self) -> &'static [&'static str] {
        match self {
            Self::Ssh => &[SSH_AGENT, "SSH_AGENT_PID"],
            Self::Gpg => &["GPG_AGENT_INFO"],
            Self::Gh => &[
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "GH_ENTERPRISE_TOKEN",
                "GITHUB_ENTERPRISE_TOKEN",
            ],
            Self::Aws => &[
                "AWS_ACCESS_KEY_ID",
                "AWS_SECRET_ACCESS_KEY",
                "AWS_SESSION_TOKEN",
                "AWS_SECURITY_TOKEN",
                "AWS_BEARER_TOKEN_BEDROCK",
                "AWS_CONTAINER_AUTHORIZATION_TOKEN",
            ],
            Self::Gcloud => &["CLOUDSDK_AUTH_ACCESS_TOKEN", "GOOGLE_OAUTH_ACCESS_TOKEN"],
            Self::Docker => &["DOCKER_AUTH_CONFIG"],
            Self::Netrc => &[],
        }
    }
}

/// Where a name's keys are, whether or not this host has them.
#[derive(Default)]
struct Places {
    directories: Vec<PathBuf>,
    /// Files and sockets.
    files: Vec<PathBuf>,
}

/// This host, as far as it decides where keys are.
struct Host<'a> {
    /// HOME, as the session sees it.
    home: &'a Path,
    /// The user's home directory in the user database, which ssh goes by.
    account_home: Option<PathBuf>,
    /// The folder of kwin-mcp's own settings: the secret with which a program starts
    /// sessions on other machines, and which machine may ask for what.
    settings: Option<PathBuf>,
    /// The user's runtime directory.
    runtime: &'a Path,
    variable: &'a dyn Fn(&str) -> Option<OsString>,
}

impl Host<'_> {
    /// The path that `name` holds.
    fn path(&self, name: &str) -> Option<PathBuf> {
        (self.variable)(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    }

    /// `relative` in each configuration directory of the user.
    fn config(&self, relative: &str) -> Vec<PathBuf> {
        std::iter::once(self.home.join(".config"))
            .chain(self.path("XDG_CONFIG_HOME"))
            .map(|config| config.join(relative))
            .collect()
    }

    fn places(&self, keys: Keys) -> Places {
        let home = |name: &str| self.home.join(name);
        let named = |names: &[&str]| -> Vec<PathBuf> {
            names.iter().filter_map(|name| self.path(name)).collect()
        };
        match keys {
            Keys::Ssh => {
                let directories: Vec<PathBuf> = std::iter::once(self.home)
                    .chain(self.account_home.as_deref())
                    .map(|home| home.join(".ssh"))
                    .collect();
                let mut files = named(&[SSH_AGENT]);
                files.extend(HOME_AGENTS.iter().map(|name| home(name)));
                files.extend(RUNTIME_AGENTS.iter().map(|name| self.runtime.join(name)));
                for directory in &directories {
                    for (_, text) in ssh_configuration(directory, self.home) {
                        files.extend(
                            settings(&text, "IdentityAgent")
                                .map(|agent| in_home(agent, self.home))
                                .filter(|agent| agent.is_absolute()),
                        );
                    }
                }
                Places { directories, files }
            }
            Keys::Gpg => Places {
                directories: std::iter::once(home(".gnupg"))
                    .chain(self.path("GNUPGHOME"))
                    .chain([self.runtime.join(GPG_SOCKETS)])
                    .collect(),
                files: Vec::new(),
            },
            Keys::Gh => Places {
                directories: self
                    .config("gh")
                    .into_iter()
                    .chain(self.path("GH_CONFIG_DIR"))
                    .collect(),
                files: Vec::new(),
            },
            Keys::Aws => Places {
                directories: vec![home(".aws")],
                files: named(&[
                    "AWS_SHARED_CREDENTIALS_FILE",
                    "AWS_CONFIG_FILE",
                    "AWS_WEB_IDENTITY_TOKEN_FILE",
                    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
                ]),
            },
            Keys::Gcloud => Places {
                directories: self
                    .config("gcloud")
                    .into_iter()
                    .chain(self.path("CLOUDSDK_CONFIG"))
                    .collect(),
                files: named(&[
                    "GOOGLE_APPLICATION_CREDENTIALS",
                    "CLOUDSDK_AUTH_ACCESS_TOKEN_FILE",
                    "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE",
                ]),
            },
            Keys::Docker => Places {
                directories: Vec::new(),
                files: std::iter::once(home(".docker"))
                    .chain(self.path("DOCKER_CONFIG"))
                    .map(|directory| directory.join("config.json"))
                    .chain(self.config("containers/auth.json"))
                    .chain([self.runtime.join("containers/auth.json")])
                    .chain(self.path("REGISTRY_AUTH_FILE"))
                    .collect(),
            },
            Keys::Netrc => Places {
                directories: Vec::new(),
                files: [home(".netrc"), home(".git-credentials")]
                    .into_iter()
                    .chain(self.config("git/credentials"))
                    .chain(self.path("NETRC"))
                    .collect(),
            },
        }
    }

    /// What no session has, whatever it asks for.
    fn never_lent(&self) -> Places {
        Places {
            // A program with the secret in the settings starts a session of its own, with
            // any key it names.
            directories: ENGINES
                .iter()
                .map(|name| self.home.join(name))
                .chain(self.settings.clone())
                .collect(),
            files: Vec::new(),
        }
    }

    /// The names under which a session sees what is really at `path`: links are
    /// resolved, because a mount has to go where the file is. A HOME that is itself
    /// a link has two.
    fn seen(&self, path: &Path) -> Vec<PathBuf> {
        let Ok(real) = std::fs::canonicalize(path) else {
            return Vec::new();
        };
        let mut names = vec![real.clone()];
        for root in [self.home, self.runtime] {
            if let Ok(canonical) = std::fs::canonicalize(root)
                && let Ok(relative) = real.strip_prefix(&canonical)
            {
                names.push(root.join(relative));
            }
        }
        names.sort();
        names.dedup();
        names
    }
}

/// The values that an SSH configuration gives `name`.
fn settings<'a>(text: &'a str, name: &'a str) -> impl Iterator<Item = &'a str> {
    text.lines().filter_map(move |line| {
        let line = line.trim_start();
        let end = line.find(|letter: char| letter.is_whitespace() || letter == '=')?;
        let (keyword, value) = line.split_at(end);
        keyword.eq_ignore_ascii_case(name).then(|| {
            value
                .trim_matches(|letter: char| letter.is_whitespace() || letter == '=')
                .trim_matches('"')
        })
    })
}

/// A path of an SSH configuration, where `~` and `%d` stand for HOME.
fn in_home(path: &str, home: &Path) -> PathBuf {
    path.strip_prefix("~/")
        .or_else(|| path.strip_prefix("%d/"))
        .map_or_else(|| PathBuf::from(path), |relative| home.join(relative))
}

/// The configuration in the `~/.ssh` at `directory` and the files that it includes,
/// each with its text. A pattern that also names a key does not bring the key.
fn ssh_configuration(directory: &Path, home: &Path) -> Vec<(PathBuf, String)> {
    let mut read: Vec<(PathBuf, String)> = Vec::new();
    let mut waiting = vec![directory.join("config")];
    while let Some(path) = waiting.pop() {
        if read.len() >= MAX_SSH_FILES
            || read.iter().any(|(known, _)| *known == path)
            || !path.is_file()
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if text.contains("PRIVATE KEY-----") {
            continue;
        }
        let patterns = settings(&text, "Include").flat_map(str::split_whitespace);
        for pattern in patterns {
            let pattern = directory.join(in_home(pattern.trim_matches('"'), home));
            let found = pattern
                .to_str()
                .and_then(|pattern| glob::glob(pattern).ok());
            waiting.extend(found.into_iter().flatten().flatten());
        }
        read.push((path, text));
    }
    read
}

/// What stays out of a session.
#[derive(Default)]
pub struct Hidden {
    /// Directories this host has, each to be an empty one in the session.
    directories: Vec<PathBuf>,
    /// Those of them that are the user's `~/.ssh`.
    ssh: Vec<PathBuf>,
    /// The files and sockets this host has, and the directories of sockets in the
    /// runtime directory.
    files: Vec<PathBuf>,
    /// Places in HOME where this host has nothing yet.
    vacant: Vec<PathBuf>,
    /// The names of the user's SSH agent, for a session that asks for `ssh`.
    agent: Vec<PathBuf>,
    /// The names of which this host has something.
    names: Vec<&'static str>,
    variables: Vec<&'static str>,
}

impl Hidden {
    /// What a session that asks for `wanted` does not get. `home` is HOME as the
    /// session sees it, and `runtime` the user's runtime directory.
    pub fn find(wanted: &[Keys], home: &Path, runtime: &Path) -> Self {
        let account_home = nix::unistd::User::from_uid(nix::unistd::geteuid())
            .ok()
            .flatten()
            .map(|user| user.dir);
        Self::on(
            wanted,
            &Host {
                home,
                account_home,
                runtime,
                settings: kwin_mcp::remote::secret_path()
                    .ok()
                    .and_then(|secret| secret.parent().map(Path::to_path_buf)),
                variable: &|name| std::env::var_os(name).filter(|value| !value.is_empty()),
            },
        )
    }

    fn on(wanted: &[Keys], host: &Host) -> Self {
        let mut hidden = Self::default();
        if wanted.contains(&Keys::Ssh) {
            hidden.lend_agent(host, wanted.contains(&Keys::Gpg));
        }
        for keys in ALL.into_iter().filter(|keys| !wanted.contains(keys)) {
            let given = |name: &&str| (host.variable)(name).is_some();
            if keys == Keys::Ssh {
                hidden.ssh = host
                    .places(keys)
                    .directories
                    .iter()
                    .flat_map(|ssh| host.seen(ssh))
                    .collect();
            }
            if hidden.add(host.places(keys), host) || keys.variables().iter().any(given) {
                hidden.names.push(keys.name());
            }
            hidden.variables.extend(keys.variables());
        }
        hidden.add(host.never_lent(), host);
        hidden.vacant.retain(|place| place.starts_with(host.home));
        for paths in [&mut hidden.files, &mut hidden.vacant] {
            paths.retain(|path| {
                !hidden
                    .directories
                    .iter()
                    .any(|hides| path.starts_with(hides))
            });
        }
        for paths in [
            &mut hidden.directories,
            &mut hidden.files,
            &mut hidden.vacant,
        ] {
            paths.sort();
            paths.dedup();
        }
        hidden
    }

    /// Gives the session the user's SSH agent. A session reaches a socket through
    /// the directory that holds it, so what else lies there is hidden, unless the
    /// session has that directory anyway: one in HOME, the runtime directory, and
    /// that of gpg-agent, which can be the SSH agent, with `gpg`.
    fn lend_agent(&mut self, host: &Host, gpg: bool) {
        let Some(named) = host.path(SSH_AGENT) else {
            return;
        };
        let names = host.seen(&named);
        let Some(folder) = names.first().and_then(|real| real.parent()) else {
            return;
        };
        let shown = names.iter().filter_map(|name| name.parent()).any(|folder| {
            folder.starts_with(host.home)
                || folder == host.runtime
                || (gpg && folder == host.runtime.join(GPG_SOCKETS))
        });
        if !shown {
            // Others can add to a directory such as /tmp at any time.
            let private = std::fs::metadata(folder)
                .is_ok_and(|folder| folder.permissions().mode() & 0o022 == 0);
            if !private {
                return;
            }
            let siblings = std::fs::read_dir(folder).into_iter().flatten().flatten();
            self.files.extend(
                siblings
                    .flat_map(|entry| host.seen(&entry.path()))
                    .filter(|name| !names.contains(name)),
            );
        }
        self.agent = names;
        self.agent.push(named);
    }

    /// Hides what this host has at `places`, and says whether it has anything.
    fn add(&mut self, places: Places, host: &Host) -> bool {
        let mut has = false;
        for place in places.directories {
            let names = host.seen(&place);
            if names.is_empty() {
                self.vacant.push(place);
                continue;
            }
            // Hiding HOME, or a directory above it, would hide everything.
            if !place.is_dir() || names.iter().any(|name| host.home.starts_with(name)) {
                continue;
            }
            has = true;
            if !names.iter().any(|name| name.starts_with(host.runtime)) {
                self.directories.extend(names);
            } else if !names
                .iter()
                .any(|name| self.agent.iter().any(|agent| agent.starts_with(name)))
            {
                self.files.extend(names);
            }
        }
        for place in places.files {
            let names = host.seen(&place);
            if names.is_empty() {
                self.vacant.push(place);
            } else if !names.iter().any(|name| self.agent.contains(name))
                && std::fs::metadata(&place)
                    .is_ok_and(|data| data.is_file() || data.file_type().is_socket())
            {
                has = true;
                self.files.extend(names);
            }
        }
        has
    }

    /// The directories, which a caller cannot share. A file or socket in a shared
    /// directory is masked there.
    pub fn directories(&self) -> &[PathBuf] {
        &self.directories
    }

    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    /// Whether a session does not get what is at `path`.
    pub fn covers(&self, path: &Path) -> bool {
        let mut hidden = self.directories.iter().chain(&self.files);
        hidden.any(|hidden| path.starts_with(hidden))
    }

    /// Whether the socket at `path` is the SSH agent that the session asked for.
    pub fn lends(&self, path: &Path) -> bool {
        self.agent.iter().any(|agent| agent == path)
    }

    /// Puts an empty directory over each directory of keys. This comes before the
    /// sockets and databases of the host, which leave out what is hidden.
    pub fn hide_directories(
        &self,
        plan: &mut OverlayPlan,
        target: &Path,
        disk: &Path,
    ) -> anyhow::Result<()> {
        let root = disk.join(EMPTY_KEYS_DIR);
        for (index, directory) in self.directories.iter().enumerate() {
            let mount = OverlayMount::empty(&root.join(index.to_string()), directory.clone())?;
            std::fs::set_permissions(&mount.upper, std::fs::Permissions::from_mode(0o700))?;
            if self.ssh.contains(directory) {
                keep_ssh_files(directory, target, &mount.upper)?;
            }
            plan.empty_dirs.push(directory.clone());
            plan.disk_dirs.push(mount);
        }
        Ok(())
    }

    /// Takes the names of key files and agents out of the session. This comes after
    /// `OverlayPlan::expose_sockets`, which makes the lists of hidden names.
    pub fn hide_files(&self, plan: &mut OverlayPlan, target: &Path) {
        for path in &self.files {
            plan.graphical_socket_paths.push(path.clone());
            plan.sqlite_blocked_sockets.push(path.clone());
            // One file can be a mount of its own, which would be bound over the mask.
            plan.read_only_binds.retain(|mount| mount != path);
            if path.starts_with(target) {
                if plan.hide_host_socket(target, path) {
                    plan.absent_socket_paths.push(path.clone());
                }
            } else if !PRIVATE_IN_SESSION.iter().any(|own| path.starts_with(own)) {
                plan.masked_files.push(path.clone());
            }
        }
        // The session sees HOME live, so a key that the host gets later would show.
        for place in &self.vacant {
            if place.parent().is_some_and(Path::is_dir) {
                plan.hide_host_socket(target, place);
            }
        }
    }

    /// Takes the variables that hold a key out of a session's environment, and
    /// names the SSH agent as the session reaches it.
    pub fn set_environment(&self, agent: Option<&Path>, command: &mut Command) {
        for name in self.variables.iter().chain(&[SSH_AGENT]) {
            command.env_remove(name);
        }
        if let Some(agent) = agent {
            command.env(SSH_AGENT, agent);
        }
    }

    /// One line for the result of session_start; None where nothing is hidden.
    pub fn note(&self) -> Option<String> {
        (!self.names.is_empty()).then(|| {
            format!(
                "Not in this session: the host's keys and sign-ins for {}. A command that needs one, such as git push, fails here. If the task needs one, start another session with host_keys_for naming it.",
                self.names.join(", "),
            )
        })
    }
}

/// Copies what holds no key from the host's `~/.ssh` at `directory` to `session`: the
/// configuration, with the files that it includes from there, and `known_hosts`.
fn keep_ssh_files(directory: &Path, home: &Path, session: &Path) -> std::io::Result<()> {
    let mut kept = ssh_configuration(directory, home);
    let known = directory.join("known_hosts");
    match std::fs::read_to_string(&known) {
        Ok(text) => kept.push((known, text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => eprintln!("session_start: known_hosts is not in the session: {error}"),
    }
    let named = home.join(".ssh");
    for (path, text) in kept {
        let relative = path
            .strip_prefix(directory)
            .or_else(|_| path.strip_prefix(&named));
        // Any other file is an ordinary one of HOME, which the session has.
        let Some(relative) = relative.ok().filter(|relative| {
            let mut parts = relative.components();
            parts.all(|part| matches!(part, std::path::Component::Normal(_)))
        }) else {
            continue;
        };
        let copy = session.join(relative);
        copy.parent().map_or(Ok(()), std::fs::create_dir_all)?;
        std::fs::write(&copy, text)?;
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    /// A made-up host: HOME, the runtime directory, and one more folder.
    struct Made {
        root: tempfile::TempDir,
        variables: Vec<(&'static str, PathBuf)>,
    }

    impl Made {
        fn new() -> std::io::Result<Self> {
            let made = Self {
                root: tempfile::Builder::new().prefix("keys").tempdir_in("/tmp")?,
                variables: Vec::new(),
            };
            for folder in ["home", "run", "other"] {
                std::fs::create_dir(made.path(folder))?;
            }
            Ok(made)
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.root.path().join(relative)
        }

        fn file(&self, relative: &str) -> std::io::Result<PathBuf> {
            let path = self.path(relative);
            path.parent().map_or(Ok(()), std::fs::create_dir_all)?;
            std::fs::write(&path, "made up")?;
            Ok(path)
        }

        fn hidden(&self, wanted: &[Keys]) -> Hidden {
            Hidden::on(
                wanted,
                &Host {
                    home: &self.path("home"),
                    account_home: None,
                    runtime: &self.path("run"),
                    settings: Some(self.path("home/.config/kwin-mcp")),
                    variable: &|name| {
                        let found = self.variables.iter().find(|(known, _)| *known == name);
                        found.map(|(_, value)| value.clone().into_os_string())
                    },
                },
            )
        }
    }

    #[test]
    fn a_session_that_names_nothing_gets_none_of_the_keys() -> std::io::Result<()> {
        let mut made = Made::new()?;
        let files = [
            made.file("home/.netrc")?,
            made.file("home/.docker/config.json")?,
            made.file("home/key.json")?,
        ];
        let folders = [".ssh", ".gnupg", ".config/gh", ".aws", ".config/gcloud"]
            .map(|folder| made.path("home").join(folder));
        for folder in &folders {
            std::fs::create_dir_all(folder)?;
        }
        made.variables
            .push(("GOOGLE_APPLICATION_CREDENTIALS", files[2].clone()));
        let hidden = made.hidden(&[]);
        assert_eq!(hidden.directories.len(), folders.len());
        for path in files.iter().chain(&folders) {
            assert!(hidden.covers(path), "{}", path.display());
        }
        assert!(!hidden.covers(&made.path("home/.docker")));
        assert_eq!(
            hidden.names,
            ["ssh", "gpg", "gh", "aws", "gcloud", "docker", "netrc"]
        );
        let note = hidden.note().unwrap_or_default();
        assert!(note.contains("ssh, gpg, gh, aws, gcloud, docker, netrc"));
        // This host has none yet, and could get one while the session runs.
        assert!(hidden.vacant.contains(&made.path("home/.git-credentials")));
        Ok(())
    }

    #[test]
    fn each_name_gives_its_own_keys_only() -> std::io::Result<()> {
        let made = Made::new()?;
        let netrc = made.file("home/.netrc")?;
        let aws = made.file("home/.aws/credentials")?;
        let hidden = made.hidden(&[Keys::Netrc]);
        assert!(!hidden.covers(&netrc));
        assert!(hidden.covers(&aws));
        assert_eq!(hidden.names, ["aws"]);
        assert!(hidden.variables.contains(&"AWS_SECRET_ACCESS_KEY"));
        let hidden = made.hidden(&ALL);
        assert!(!hidden.covers(&netrc) && !hidden.covers(&aws));
        assert!(hidden.note().is_none() && hidden.variables.is_empty());
        Ok(())
    }

    #[test]
    fn a_host_without_keys_has_nothing_to_tell() -> std::io::Result<()> {
        let hidden = Made::new()?.hidden(&[]);
        assert!(hidden.note().is_none());
        assert!(hidden.directories.is_empty() && hidden.files.is_empty());
        Ok(())
    }

    #[test]
    fn no_session_gets_the_settings_of_kwin_mcp() -> std::io::Result<()> {
        let made = Made::new()?;
        let secret = made.file("home/.config/kwin-mcp/remote-secret")?;
        let lent = made.file("home/.config/kwin-mcp/wallet-home.json")?;
        for wanted in [Vec::new(), ALL.to_vec()] {
            let hidden = made.hidden(&wanted);
            assert!(hidden.covers(&secret) && hidden.covers(&lent));
            assert!(hidden.note().is_none(), "they are not to ask for");
        }
        Ok(())
    }

    #[test]
    fn links_and_variables_lead_to_where_the_keys_are() -> std::io::Result<()> {
        let mut made = Made::new()?;
        let ssh = made.file("home/dotfiles/ssh/id")?;
        let netrc = made.file("home/dotfiles/netrc")?;
        let gnupg = made.file("other/gnupg/key")?;
        std::os::unix::fs::symlink("dotfiles/ssh", made.path("home/.ssh"))?;
        std::os::unix::fs::symlink("dotfiles/netrc", made.path("home/.netrc"))?;
        made.variables.push(("GNUPGHOME", made.path("other/gnupg")));
        // One that names HOME must not hide all of it.
        made.variables.push(("GH_CONFIG_DIR", made.path("home")));
        let hidden = made.hidden(&[]);
        assert!(hidden.covers(&ssh) && hidden.covers(&netrc) && hidden.covers(&gnupg));
        assert!(!hidden.covers(&made.path("home/dotfiles")));
        assert_eq!(hidden.ssh, [made.path("home/dotfiles/ssh")]);
        Ok(())
    }

    #[test]
    fn the_agent_comes_with_ssh_and_without_its_neighbours() -> std::io::Result<()> {
        let mut made = Made::new()?;
        let socket = |path: PathBuf| -> std::io::Result<(PathBuf, UnixListener)> {
            path.parent().map_or(Ok(()), std::fs::create_dir_all)?;
            Ok((path.clone(), UnixListener::bind(path)?))
        };
        let (agent, _agent) = socket(made.path("run/gnupg/S.gpg-agent.ssh"))?;
        let (signer, _signer) = socket(made.path("run/gnupg/S.gpg-agent"))?;
        let (wallet, _wallet) = socket(made.path("home/.1password/agent.sock"))?;
        made.variables.push(("SSH_AUTH_SOCK", agent.clone()));
        let hidden = made.hidden(&[]);
        assert!(!hidden.lends(&agent));
        for path in [&agent, &signer, &wallet] {
            assert!(hidden.covers(path), "{}", path.display());
        }
        let hidden = made.hidden(&[Keys::Ssh]);
        assert!(hidden.lends(&agent) && !hidden.covers(&agent));
        assert!(hidden.covers(&signer), "gpg was not asked for");
        assert!(!hidden.covers(&wallet));
        let hidden = made.hidden(&[Keys::Ssh, Keys::Gpg]);
        assert!(!hidden.covers(&agent) && !hidden.covers(&signer));
        Ok(())
    }

    #[test]
    fn an_agent_beside_other_users_files_is_not_lent() -> std::io::Result<()> {
        let mut made = Made::new()?;
        let agent = made.path("other/agent");
        let _socket = UnixListener::bind(&agent)?;
        made.variables.push(("SSH_AUTH_SOCK", agent.clone()));
        let beside = made.file("other/beside")?;
        for (mode, lent) in [(0o700, true), (0o1777, false)] {
            std::fs::set_permissions(made.path("other"), std::fs::Permissions::from_mode(mode))?;
            let hidden = made.hidden(&[Keys::Ssh]);
            assert_eq!(hidden.lends(&agent), lent, "{mode:o}");
            assert_eq!(hidden.covers(&beside), lent, "{mode:o}");
        }
        Ok(())
    }

    #[test]
    fn the_configuration_of_ssh_brings_what_it_includes_and_no_key() -> std::io::Result<()> {
        let made = Made::new()?;
        let (home, ssh) = (made.path("home"), made.path("home/.ssh"));
        for file in [
            "config",
            "parts/a.conf",
            "parts/b.conf",
            "key.conf",
            "../work",
        ] {
            made.file(&format!("home/.ssh/{file}"))?;
        }
        let write = |file: &str, text: &str| std::fs::write(ssh.join(file), text);
        write(
            "config",
            "Include parts/*.conf \"~/.ssh/key.conf\"\ninclude=../work\nHost *\n\tIdentityAgent none\n",
        )?;
        write("parts/a.conf", "IdentityAgent ~/a.sock\nInclude config\n")?;
        write(
            "parts/b.conf",
            "  identityagent=\"%d/b b.sock\"\nIdentityAgent $OTHER\n",
        )?;
        write("key.conf", "-----BEGIN OPENSSH PRIVATE KEY-----\nmade up\n")?;
        write("../work", "Host work\n")?;
        let found = ssh_configuration(&ssh, &home);
        assert_eq!(found.len(), 4);
        let mut agents: Vec<PathBuf> = found
            .iter()
            .flat_map(|(_, text)| settings(text, "IdentityAgent"))
            .map(|agent| in_home(agent, &home))
            .filter(|agent| agent.is_absolute())
            .collect();
        agents.sort();
        assert_eq!(agents, [home.join("a.sock"), home.join("b b.sock")]);
        let session = made.path("other/session/ssh");
        keep_ssh_files(&ssh, &home, &session)?;
        for (file, kept) in [
            ("config", true),
            ("parts/a.conf", true),
            ("parts/b.conf", true),
            ("key.conf", false),
            ("../work", false),
        ] {
            assert_eq!(session.join(file).exists(), kept, "{file}");
        }
        Ok(())
    }

    #[test]
    fn no_session_reaches_a_container_engine() -> std::io::Result<()> {
        let made = Made::new()?;
        let engine = made.file("home/.docker/run/docker.sock")?;
        let storage = made.file("home/.local/share/containers/podman/podman.sock")?;
        for wanted in [Vec::new(), ALL.to_vec()] {
            let hidden = made.hidden(&wanted);
            assert!(hidden.covers(&engine) && hidden.covers(&storage));
            assert!(!hidden.covers(&made.path("home/.docker")));
            assert!(hidden.note().is_none(), "an engine is not to ask for");
        }
        Ok(())
    }
}
