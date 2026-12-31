//! The security key of the home machine on the machine it borrowed (#1137).
//!
//! The key and its secret stay at home. The lending machine gets a device of
//! the kernel's making (uhid) that looks like the key, with its name, numbers
//! and report descriptor, so a browser there finds it the way it does at home.
//! What the browser sends to it is a sequence of 64-byte reports; they go to
//! the key at home, and its answers come back. Each command is written to the
//! journal at home, without its contents.

use super::wire::{Endpoint, Errno, Peer, Socket};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Question to the home machine for its keys ([`Key`]).
pub const KEYS: &str = "keys";
const DEVICE: &str = "/dev/uhid";
/// The size of a report of a FIDO key (CTAP 2.1, 11.2.4).
const REPORT: usize = 64;
/// linux/uhid.h: the events, and the sizes and places of what they hold.
const CREATE: u32 = 11;
const DESTROY: u32 = 1;
const OUTPUT: u32 = 6;
const GET_REPORT: u32 = 9;
const GET_REPORT_REPLY: u32 = 10;
const INPUT: u32 = 12;
const SET_REPORT: u32 = 13;
const SET_REPORT_REPLY: u32 = 14;
const DATA_MAX: usize = 4096;
const EVENT_MAX: usize = 4 + 128 + 64 + 64 + 2 + 2 + 4 * 4 + DATA_MAX;
const BUS_USB: u16 = 3;

/// A key as sysfs shows it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Key {
    /// Its node in /dev.
    pub node: PathBuf,
    pub name: String,
    pub vendor: u32,
    pub product: u32,
    pub descriptor: Vec<u8>,
}

/// Whether udev marks the device at `node` as a FIDO token.
fn is_key(node: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(node) else {
        return false;
    };
    let (major, minor) = (libc::major(metadata.rdev()), libc::minor(metadata.rdev()));
    std::fs::read_to_string(format!("/run/udev/data/c{major}:{minor}"))
        .is_ok_and(|data| data.lines().any(|line| line == "E:ID_FIDO_TOKEN=1"))
}

/// The keys of this machine that this user may use.
pub fn keys() -> Vec<Key> {
    let Ok(devices) = std::fs::read_dir("/sys/class/hidraw") else {
        return Vec::new();
    };
    let mut keys: Vec<Key> = devices
        .flatten()
        .filter_map(|device| {
            let node = Path::new("/dev").join(device.file_name());
            if !is_key(&node) || File::options().read(true).write(true).open(&node).is_err() {
                return None;
            }
            let device = device.path().join("device");
            let facts = std::fs::read_to_string(device.join("uevent")).ok()?;
            let fact = |name: &str| {
                facts
                    .lines()
                    .find_map(|line| line.strip_prefix(name))
                    .map(str::to_owned)
            };
            // HID_ID=0003:00001050:00000407
            let id = fact("HID_ID=")?;
            let mut numbers = id
                .split(':')
                .skip(1)
                .map(|number| u32::from_str_radix(number, 16));
            Some(Key {
                node,
                name: fact("HID_NAME=").unwrap_or_default(),
                vendor: numbers.next()?.ok()?,
                product: numbers.next()?.ok()?,
                descriptor: std::fs::read(device.join("report_descriptor")).ok()?,
            })
        })
        .collect();
    keys.sort_by(|left, right| left.node.cmp(&right.node));
    keys
}

/// The name of the command in the first report of a message.
fn command(report: &[u8]) -> Option<String> {
    let code = report.get(4).copied().filter(|code| code & 0x80 != 0)? & 0x7f;
    let first = |at: usize| report.get(at).copied().unwrap_or(0);
    Some(match code {
        0x03 => format!("U2F {}", first(8)),
        0x10 => match first(7) {
            0x01 => "make a credential".to_owned(),
            0x02 => "sign in".to_owned(),
            0x04 => return None,
            other => format!("CTAP {other:#04x}"),
        },
        _ => return None,
    })
}

/// Joins the key at `node` to a new socket, for the other end of a tunnel.
pub fn open(node: &Path) -> std::io::Result<UnixStream> {
    if !is_key(node) {
        return Err(std::io::Error::from_raw_os_error(libc::ENODEV));
    }
    let mut device = File::options().read(true).write(true).open(node)?;
    let mut answers = device.try_clone()?;
    let (theirs, mut ours) = UnixStream::pair()?;
    let mut back = ours.try_clone()?;
    std::thread::Builder::new()
        .name("key-answers".to_owned())
        .spawn(move || {
            let mut report = [0; REPORT];
            while answers.read_exact(&mut report).is_ok() && back.write_all(&report).is_ok() {}
            let _ = back.shutdown(std::net::Shutdown::Both);
        })?;
    std::thread::Builder::new()
        .name("key-requests".to_owned())
        .spawn(move || {
            let mut report = [0; REPORT + 1];
            while let Some(body) = report.get_mut(1..)
                && ours.read_exact(body).is_ok()
            {
                if let Some(command) = command(body) {
                    eprintln!("key: a desktop on the borrowed machine: {command}");
                }
                // The first byte is the number of the report: a key has but one.
                if device.write_all(&report).is_err() {
                    break;
                }
            }
            let _ = ours.shutdown(std::net::Shutdown::Both);
        })?;
    Ok(theirs)
}

/// An event for the kernel: its kind and what it holds.
fn event(kind: u32, parts: &[&[u8]]) -> Vec<u8> {
    let mut event = kind.to_ne_bytes().to_vec();
    for part in parts {
        event.extend_from_slice(part);
    }
    event
}

/// `text` in a field of `size` bytes that ends with a zero.
fn field(text: &str, size: usize) -> Vec<u8> {
    let mut field: Vec<u8> = text.bytes().take(size - 1).collect();
    field.resize(size, 0);
    field
}

/// Makes a device here that is `key` of the home machine, until this process
/// ends. A browser that opens it speaks with the key.
pub fn offer(peer: Arc<Peer>, key: Key) -> std::io::Result<()> {
    let mut device = File::options().read(true).write(true).open(DEVICE)?;
    let size = u16::try_from(key.descriptor.len()).map_err(std::io::Error::other)?;
    let mut descriptor = key.descriptor.clone();
    descriptor.resize(DATA_MAX, 0);
    device.write_all(&event(
        CREATE,
        &[
            &field(&key.name, 128),
            &field("kwin-mcp-home", 64),
            &field("", 64),
            &size.to_ne_bytes(),
            &BUS_USB.to_ne_bytes(),
            &key.vendor.to_ne_bytes(),
            &key.product.to_ne_bytes(),
            &0_u32.to_ne_bytes(),
            &0_u32.to_ne_bytes(),
            &descriptor,
        ],
    ))?;
    std::thread::Builder::new()
        .name("key".to_owned())
        .spawn(move || {
            let ended = serve(&peer, &key, &mut device);
            let _ = device.write_all(&event(DESTROY, &[]));
            eprintln!("lend: the key {} ended: {ended:?}", key.name);
        })?;
    Ok(())
}

/// A connection to the key at home, whose answers go to `device`.
fn connect(peer: &Arc<Peer>, key: &Key, device: &File) -> std::io::Result<UnixStream> {
    use std::os::unix::ffi::OsStrExt;
    let (ours, theirs) = UnixStream::pair()?;
    let node = super::wire::Bytes::from(key.node.as_os_str().as_bytes().to_vec());
    peer.tunnel(
        Socket::Unix(theirs),
        Endpoint::Key(node),
        |result: Result<(), Errno>| result.map_err(std::io::Error::from_raw_os_error),
    )?;
    let (mut answers, mut device) = (ours.try_clone()?, device.try_clone()?);
    std::thread::Builder::new()
        .name("key-answers".to_owned())
        .spawn(move || {
            let mut report = [0; REPORT];
            let length = u16::try_from(REPORT).unwrap_or(0).to_ne_bytes();
            while answers.read_exact(&mut report).is_ok()
                && device.write_all(&event(INPUT, &[&length, &report])).is_ok()
            {}
        })?;
    Ok(ours)
}

/// Serves the kernel's side of the device.
fn serve(peer: &Arc<Peer>, key: &Key, device: &mut File) -> std::io::Result<()> {
    let mut home: Option<UnixStream> = None;
    let mut buffer = vec![0; EVENT_MAX];
    loop {
        let read = device.read(&mut buffer)?;
        let Some((kind, body)) = buffer
            .get(..read)
            .and_then(|event| event.split_first_chunk::<4>())
        else {
            continue;
        };
        match u32::from_ne_bytes(*kind) {
            OUTPUT => {
                // The data, its size, and before the report its number.
                let size = body
                    .get(DATA_MAX..DATA_MAX + 2)
                    .and_then(|size| size.try_into().ok())
                    .map_or(0, |size| usize::from(u16::from_ne_bytes(size)));
                let mut report = [0; REPORT];
                let sent = body.get(1..size.min(REPORT + 1)).unwrap_or_default();
                if let Some(place) = report.get_mut(..sent.len()) {
                    place.copy_from_slice(sent);
                }
                // The key can have been taken away and come back meanwhile.
                for _ in 0..2 {
                    if home.is_none() {
                        home = connect(peer, key, device).ok();
                    }
                    if home
                        .as_mut()
                        .is_some_and(|home| home.write_all(&report).is_ok())
                    {
                        break;
                    }
                    home = None;
                }
            }
            // A FIDO key has no feature reports.
            asked @ (GET_REPORT | SET_REPORT) => {
                let number = body.get(..4).unwrap_or(&[0; 4]);
                let refused = u16::try_from(libc::EIO).unwrap_or(0).to_ne_bytes();
                let answer = if asked == GET_REPORT {
                    GET_REPORT_REPLY
                } else {
                    SET_REPORT_REPLY
                };
                device.write_all(&event(answer, &[number, &refused, &[0; 2]]))?;
            }
            _ => {}
        }
    }
}
