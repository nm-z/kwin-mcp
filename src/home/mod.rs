//! A desktop on another machine that runs in this machine's files (#1163).
//!
//! The *home* machine is the user's: the caller, the files, the sign-ins, the
//! keys. Another machine *lends* its processor, memory and graphics card. The
//! desktop over there is a kwin-mcp of the same build that sees the home
//! machine's files as its own ([`enter`]), so it finds the same programs,
//! settings and profiles in the same places and does with them what it does at
//! home. What is not a file comes over the same connection: the user's session
//! bus with wallet and keyring, sockets, ports of the loopback.
//!
//! [`borrow`] is the home side, [`lend`] the other. They speak over an ssh that
//! the home side opens; nothing logs in to the home machine, and nothing has to
//! be installed or configured over there.

pub mod borrow;
pub mod enter;
pub mod files;
pub mod key;
pub mod lend;
pub mod sockets;
pub mod view;
pub mod wire;

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Names the socket on which a program in the home machine's files asks the
/// home machine; set means that it runs on a machine that lends itself.
pub const QUESTION: &str = "KWIN_MCP_HOME";
/// The inherited descriptor of the port on which the home machine is served.
pub const LISTENER: &str = "KWIN_MCP_LISTENER";
/// Where the lending machine keeps what sessions write.
pub const DISK: &str = "KWIN_MCP_DISK";
/// Questions to the lending machine: start a program in the home machine's
/// files, and whether that program runs sessions now.
const ENTER: &str = "enter";
const IN_USE: &str = "in-use";
/// Questions kwin-mcp asks at home ([`Question::Call`]): the databases and
/// sockets that are in use, and the listening ports once they change.
pub const STATE: &str = "state";
pub const LISTENERS: &str = "listeners";
/// And at the end of a session: keep its cookies. That is done at home, where
/// the store is, because it takes hundreds of small steps in a database there.
pub const COOKIES: &str = "cookies";
/// Folder in [`DISK`] with files of the home machine that never change, which
/// the sessions link to. It goes when the machine is given back.
pub const KEPT: &str = "kept";
/// How long the entered program has to end its sessions.
const END_GRACE: Duration = Duration::from_secs(10);

/// The socket for questions to the home machine, in a program that runs in its
/// files on a machine it borrowed. None at home.
pub fn questions() -> Option<PathBuf> {
    std::env::var_os(QUESTION)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// `path` of another machine whose files are seen at `place`.
pub fn seen_at(place: &Path, path: &Path) -> PathBuf {
    place.join(path.strip_prefix("/").unwrap_or(path))
}

/// Asks the home machine, through its socket `questions` here, for text.
pub fn call(questions: &Path, name: &str, arguments: String) -> std::io::Result<String> {
    use std::io::Read;
    let question = Question::Call {
        name: name.to_owned(),
        arguments,
    };
    let mut text = String::new();
    lend::question(questions, &question)?
        .map_err(std::io::Error::from_raw_os_error)?
        .read_to_string(&mut text)?;
    Ok(text)
}

/// What the home machine sends once: which program is to run in its files.
#[derive(Debug, Serialize, Deserialize)]
pub struct Entering {
    pub program: PathBuf,
    pub arguments: Vec<String>,
    pub environment: Vec<(Vec<u8>, Vec<u8>)>,
    pub directory: PathBuf,
    pub host_name: String,
    pub uid: u32,
    pub gid: u32,
    /// The socket of the user's session bus at home.
    pub session_bus: Option<wire::Bytes>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Entered {
    /// The port on the lending machine's loopback that the program inherited.
    pub port: u16,
    /// The directory of the lending machine that is the program's /tmp.
    pub temporary: PathBuf,
}

/// What a program in the home machine's files can ask the home machine.
#[derive(Debug, Serialize, Deserialize)]
pub enum Question {
    /// A question to kwin-mcp itself, answered with text.
    Call { name: String, arguments: String },
    /// A connection to a socket there.
    Unix(PathBuf),
    /// A connection to a port of its loopback.
    Port { port: u16, v6: bool },
    /// The lock on a file there (flock), held until the connection ends. A lock
    /// taken through the file system here holds on this machine only.
    Lock(PathBuf),
}
