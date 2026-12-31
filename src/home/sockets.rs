//! Sockets of the home machine, offered on the machine it borrowed.

use super::Question;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

/// The home machine's answer to a [`Question`] is one short line.
const ANSWER_MAX: usize = 64;

/// A socket here that leads to one of the home machine, until this is dropped.
pub struct Offered(tokio::task::AbortHandle);

impl Drop for Offered {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Asks the home machine through its socket here for a connection.
pub async fn connect(questions: &Path, question: &Question) -> std::io::Result<UnixStream> {
    let mut stream = UnixStream::connect(questions).await?;
    let mut line = serde_json::to_string(question).map_err(std::io::Error::other)?;
    line.push('\n');
    stream.write_all(line.as_bytes()).await?;
    let mut answer = String::new();
    loop {
        // Byte by byte: what follows the line belongs to the connection.
        let byte = stream.read_u8().await?;
        if byte == b'\n' {
            break;
        }
        answer.push(char::from(byte));
        if answer.len() > ANSWER_MAX {
            return Err(std::io::Error::other("no answer of the home machine"));
        }
    }
    match answer.strip_prefix("error ") {
        None if answer == "ok" => Ok(stream),
        None => Err(std::io::Error::other(answer)),
        Some(errno) => Err(std::io::Error::from_raw_os_error(
            errno.parse().unwrap_or(libc::EIO),
        )),
    }
}

/// Listens at `here` and joins each connection to the home machine's socket
/// `there`. It has to be called on a thread of the runtime.
pub fn offer(here: &Path, there: PathBuf, questions: PathBuf) -> std::io::Result<Offered> {
    let runtime = tokio::runtime::Handle::try_current().map_err(std::io::Error::other)?;
    let _entered = runtime.enter();
    let listener = UnixListener::bind(here)?;
    let serving = runtime.spawn(async move {
        while let Ok((mut inbound, _)) = listener.accept().await {
            let (question, questions) = (Question::Unix(there.clone()), questions.clone());
            tokio::spawn(async move {
                // Refused there: the program here sees its connection end.
                if let Ok(mut outbound) = connect(&questions, &question).await {
                    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                }
            });
        }
    });
    Ok(Offered(serving.abort_handle()))
}
