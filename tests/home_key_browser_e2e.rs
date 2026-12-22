#![allow(clippy::expect_used)]

//! What the browsers do with a security key that a program shows with `/dev/uhid` (#1137).
//! The key at home answers a desktop elsewhere through such a device, so its design stands
//! on what a page gets from one:
//!
//! - It signs in with built-in verification, without a PIN token and without U2F.
//! - Chrome keeps a page waiting behind a dialog after every error of a key. An answer that
//!   is well formed and names no site ends the page's request at once, with an error.
//! - The udev rule in `data/` gives the user the device, and its way back takes it away.
//!
//! The key, the site and the account are made up. The cases install that udev rule, so they
//! run in the machine of `ci/` only.

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const RULE: &str = "72-kwin-mcp-home-key.rules";
const NAME: &str = "kwin-mcp test key";
/// The bus of virtual devices, so that no number of a USB vendor is taken.
const BUS_VIRTUAL: u16 = 6;
const VENDOR: u32 = 0x6b77;
const PRODUCT: u32 = 0x6b79;
const CREDENTIAL: [u8; 32] = [0x5a; 32];
const ACCOUNT: u8 = 9;
/// One FIDO report of 64 bytes in each direction.
const DESCRIPTOR: [u8; 34] = [
    0x06, 0xd0, 0xf1, 0x09, 0x01, 0xa1, 0x01, 0x09, 0x20, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08,
    0x95, 0x40, 0x81, 0x02, 0x09, 0x21, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x40, 0x91,
    0x02, 0xc0,
];
/// How long the key takes for an answer.
const THINKING: Duration = Duration::from_secs(1);
/// A page that has no result by then waits for somebody to close a dialog.
const PATIENCE: Duration = Duration::from_secs(12);

// linux/uhid.h
const UHID_DESTROY: u32 = 1;
const UHID_OUTPUT: u32 = 6;
const UHID_GET_REPORT: u32 = 9;
const UHID_GET_REPORT_REPLY: u32 = 10;
const UHID_CREATE2: u32 = 11;
const UHID_INPUT2: u32 = 12;
const UHID_SET_REPORT: u32 = 13;
const UHID_SET_REPORT_REPLY: u32 = 14;
const UHID_DATA_MAX: usize = 4096;

// CTAPHID commands
const PING: u8 = 0x01;
const INIT: u8 = 0x06;
const CBOR: u8 = 0x10;
const CANCEL: u8 = 0x11;
const KEEPALIVE: u8 = 0x3b;
const ERROR: u8 = 0x3f;

/// How the key ends a request that asks for the user's presence.
#[derive(Clone, Copy)]
enum End {
    Sign,
    /// Success, for no site: see `nothing_signed`.
    Empty,
    Status(u8),
    HidError(u8),
    /// The device goes away and comes back after three seconds.
    Removed,
}

struct Case {
    name: &'static str,
    /// The method of `navigator.credentials` and its options.
    method: &'static str,
    options: &'static str,
    end: End,
}

const fn case(
    name: &'static str,
    (method, options): (&'static str, &'static str),
    end: End,
) -> Case {
    Case {
        name,
        method,
        options,
        end,
    }
}

const NAMED: (&str, &str) = (
    "get",
    "allowCredentials: [{type: 'public-key', id: credential, transports: ['usb']}]",
);
const NAMED_VERIFIED: (&str, &str) = (
    "get",
    "allowCredentials: [{type: 'public-key', id: credential, transports: ['usb']}], userVerification: 'required'",
);
const ANY: (&str, &str) = ("get", "userVerification: 'required'");
const REGISTER: (&str, &str) = (
    "create",
    "rp: {name: 'Test'}, user: {id: new Uint8Array([9]), name: 'made-up', displayName: 'Made Up'}, \
     pubKeyCredParams: [{type: 'public-key', alg: -7}], authenticatorSelection: {authenticatorAttachment: 'cross-platform'}",
);

const CHROME: &[Case] = &[
    case("sign, credential named", NAMED, End::Sign),
    case("sign, verification required", NAMED_VERIFIED, End::Sign),
    case("sign, no credential named", ANY, End::Sign),
    case("nothing signed, credential named", NAMED, End::Empty),
    case("nothing signed, no credential named", ANY, End::Empty),
    case("nothing registered", REGISTER, End::Empty),
    case("sign after that", NAMED, End::Sign),
    case("denied, 0x27", NAMED, End::Status(0x27)),
    case("other error, 0x7f", NAMED, End::Status(0x7f)),
];

const FIREFOX: &[Case] = &[
    case("sign, credential named", NAMED, End::Sign),
    case("sign, verification required", NAMED_VERIFIED, End::Sign),
    case("sign, no credential named", ANY, End::Sign),
    case("nothing signed, credential named", NAMED, End::Empty),
    case("nothing signed, no credential named", ANY, End::Empty),
    case("nothing registered", REGISTER, End::Empty),
    case("denied, 0x27", NAMED, End::Status(0x27)),
    case("no credentials, 0x2e", NAMED, End::Status(0x2e)),
    case("user action timeout, 0x2f", NAMED, End::Status(0x2f)),
    case("not allowed, 0x30", NAMED, End::Status(0x30)),
    case("other error, 0x7f", NAMED, End::Status(0x7f)),
    case("HID error", NAMED, End::HidError(0x7f)),
    case("device removed", NAMED, End::Removed),
    case("registration denied, 0x27", REGISTER, End::Status(0x27)),
];

/// What the test asks of the key's thread.
#[derive(Default)]
enum Step {
    #[default]
    Run,
    /// Take the device away and make it again.
    Again,
    /// Close `/dev/uhid`.
    Close,
}

struct Shared {
    cases: &'static [Case],
    /// The case whose page was served last.
    current: usize,
    results: BTreeMap<usize, String>,
    step: Step,
}

// ---- openssl, which signs and hashes for the key and for the site ----

struct Signer {
    directory: tempfile::TempDir,
}

fn openssl(words: &[&str], input: &[u8]) -> (bool, Vec<u8>) {
    let mut child = Command::new("openssl")
        .args(words)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start openssl");
    child
        .stdin
        .take()
        .expect("openssl stdin")
        .write_all(input)
        .expect("write to openssl");
    let done = child.wait_with_output().expect("openssl output");
    (done.status.success(), done.stdout)
}

fn sha256(data: &[u8]) -> Vec<u8> {
    let (made, hash) = openssl(&["dgst", "-sha256", "-binary"], data);
    assert!(made && hash.len() == 32, "openssl hashes");
    hash
}

impl Signer {
    fn new() -> Self {
        let signer = Self {
            directory: tempfile::tempdir().expect("directory for the made-up key"),
        };
        let key = signer.path("key.pem");
        let (made, _) = openssl(
            &[
                "ecparam",
                "-name",
                "prime256v1",
                "-genkey",
                "-noout",
                "-out",
                &key,
            ],
            &[],
        );
        assert!(made, "openssl makes a key");
        signer
    }

    fn path(&self, name: &str) -> String {
        self.directory.path().join(name).display().to_string()
    }

    fn sign(&self, data: &[u8]) -> Vec<u8> {
        let (made, signature) = openssl(&["dgst", "-sha256", "-sign", &self.path("key.pem")], data);
        assert!(made, "openssl signs");
        signature
    }

    fn verifies(&self, data: &[u8], signature: &[u8]) -> bool {
        let file = self.path("signature");
        std::fs::write(&file, signature).expect("write the signature");
        let key = self.path("key.pem");
        openssl(
            &["dgst", "-sha256", "-prverify", &key, "-signature", &file],
            data,
        )
        .0
    }
}

// ---- CBOR, as much as a key needs ----

#[derive(Debug, Clone, PartialEq)]
enum Value {
    Int(i64),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Value>),
    Map(Vec<(Value, Value)>),
    Bool(bool),
    Other,
}

fn decode(bytes: &mut &[u8], depth: usize) -> Option<Value> {
    let head = *bytes.split_off_first()?;
    let size = match head & 31 {
        small @ 0..=23 => u64::from(small),
        width @ 24..=27 => bytes
            .split_off(..1usize << (width - 24))?
            .iter()
            .fold(0, |sum, byte| sum << 8 | u64::from(*byte)),
        _ => return None,
    };
    let length = usize::try_from(size).ok()?;
    let number = i64::try_from(size).ok()?;
    if depth > 8 {
        return None;
    }
    Some(match head >> 5 {
        0 => Value::Int(number),
        1 => Value::Int(-1 - number),
        2 => Value::Bytes(bytes.split_off(..length)?.to_vec()),
        3 => Value::Text(String::from_utf8(bytes.split_off(..length)?.to_vec()).ok()?),
        4 => {
            let mut items = Vec::new();
            for _ in 0..length {
                items.push(decode(bytes, depth + 1)?);
            }
            Value::Array(items)
        }
        5 => {
            let mut pairs = Vec::new();
            for _ in 0..length {
                pairs.push((decode(bytes, depth + 1)?, decode(bytes, depth + 1)?));
            }
            Value::Map(pairs)
        }
        7 if head & 31 == 20 => Value::Bool(false),
        7 if head & 31 == 21 => Value::Bool(true),
        _ => Value::Other,
    })
}

fn head(out: &mut Vec<u8>, major: u8, size: usize) {
    let size = u16::try_from(size).expect("a short item");
    let [high, low] = size.to_be_bytes();
    match size {
        0..=23 => out.push(major << 5 | low),
        24..=255 => out.extend([major << 5 | 24, low]),
        256.. => out.extend([major << 5 | 25, high, low]),
    }
}

fn encode(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Int(number) => {
            let (major, size) = if *number < 0 {
                (1, -1 - number)
            } else {
                (0, *number)
            };
            head(out, major, usize::try_from(size).expect("a small number"));
        }
        Value::Bytes(bytes) => {
            head(out, 2, bytes.len());
            out.extend(bytes);
        }
        Value::Text(text) => {
            head(out, 3, text.len());
            out.extend(text.as_bytes());
        }
        Value::Array(items) => {
            head(out, 4, items.len());
            items.iter().for_each(|item| encode(out, item));
        }
        Value::Map(pairs) => {
            head(out, 5, pairs.len());
            for (key, value) in pairs {
                encode(out, key);
                encode(out, value);
            }
        }
        Value::Bool(flag) => out.push(0xf4 | u8::from(*flag)),
        Value::Other => out.push(0xf6),
    }
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn member<'a>(map: &'a Value, key: &Value) -> Option<&'a Value> {
    let Value::Map(pairs) = map else { return None };
    pairs
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

/// An answer with status 0.
fn success(answer: Vec<(Value, Value)>) -> Vec<u8> {
    let mut out = vec![0];
    encode(&mut out, &Value::Map(answer));
    out
}

// ---- The key ----

fn get_info() -> Vec<u8> {
    success(vec![
        (Value::Int(1), Value::Array(vec![text("FIDO_2_0")])),
        (Value::Int(3), Value::Bytes(vec![0; 16])),
        (
            Value::Int(4),
            Value::Map(vec![
                (text("rk"), Value::Bool(true)),
                (text("up"), Value::Bool(true)),
                (text("uv"), Value::Bool(true)),
                (text("plat"), Value::Bool(false)),
            ]),
        ),
        (Value::Int(5), Value::Int(1200)),
    ])
}

fn assertion(data: Vec<u8>, signature: Vec<u8>) -> Vec<u8> {
    success(vec![
        (
            Value::Int(1),
            Value::Map(vec![
                (text("id"), Value::Bytes(CREDENTIAL.to_vec())),
                (text("type"), text("public-key")),
            ]),
        ),
        (Value::Int(2), Value::Bytes(data)),
        (Value::Int(3), Value::Bytes(signature)),
        (
            Value::Int(4),
            Value::Map(vec![(text("id"), Value::Bytes(vec![ACCOUNT]))]),
        ),
    ])
}

/// Well formed, for no site: the hash of the site is zeros, and so is the signature.
fn nothing_signed() -> Vec<u8> {
    assertion(vec![0; 37], vec![0; 8])
}

/// The same for a registration. Its public key is the base point of the curve.
fn nothing_registered() -> Vec<u8> {
    const X: &str = "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296";
    const Y: &str = "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5";
    let mut data = vec![0; 32];
    // The flag for a credential, the counter, the model and the size of the credential.
    data.push(0x40);
    data.extend([0; 4 + 16]);
    data.extend([0, 32]);
    data.extend(CREDENTIAL);
    encode(
        &mut data,
        &Value::Map(vec![
            (Value::Int(1), Value::Int(2)),
            (Value::Int(3), Value::Int(-7)),
            (Value::Int(-1), Value::Int(1)),
            (Value::Int(-2), Value::Bytes(unhex(X))),
            (Value::Int(-3), Value::Bytes(unhex(Y))),
        ]),
    );
    success(vec![
        (Value::Int(1), text("none")),
        (Value::Int(2), Value::Bytes(data)),
        (Value::Int(3), Value::Map(Vec::new())),
    ])
}

/// The answer to getAssertion, and whether it needed the user's presence.
fn get_assertion(request: &Value, signer: &Signer, counter: &mut u32) -> (bool, Vec<u8>) {
    let option = |name: &str| member(member(request, &Value::Int(5))?, &text(name)).cloned();
    let presence = option("up") != Some(Value::Bool(false));
    let verified = option("uv") == Some(Value::Bool(true));
    let allowed = member(request, &Value::Int(3)).map(|list| {
        let Value::Array(list) = list else {
            return Vec::new();
        };
        list.iter()
            .filter_map(|entry| member(entry, &text("id")).cloned())
            .collect::<Vec<_>>()
    });
    println!(
        "\tkey: getAssertion site={:?} presence={presence} verification={verified} credentials={:?} token={}",
        member(request, &Value::Int(1)),
        allowed.as_ref().map(Vec::len),
        member(request, &Value::Int(6)).is_some(),
    );
    let (Some(Value::Text(site)), Some(Value::Bytes(hash))) = (
        member(request, &Value::Int(1)),
        member(request, &Value::Int(2)),
    ) else {
        return (presence, vec![0x14]);
    };
    let known = allowed.is_none_or(|list| list.contains(&Value::Bytes(CREDENTIAL.to_vec())));
    if site != "localhost" || !known {
        return (false, vec![0x2e]);
    }
    *counter += 1;
    let mut data = sha256(site.as_bytes());
    data.push(u8::from(presence) | u8::from(verified) << 2);
    data.extend(counter.to_be_bytes());
    let signature = signer.sign(&[data.as_slice(), hash.as_slice()].concat());
    (presence, assertion(data, signature))
}

struct Device(File);

impl Device {
    fn event(&mut self, kind: u32, body: &[u8]) {
        let bytes = [&kind.to_ne_bytes()[..], body].concat();
        self.0.write_all(&bytes).expect("write to /dev/uhid");
    }

    fn create(&mut self) {
        let field = |value: &str, size: usize| {
            let mut bytes = value.as_bytes().to_vec();
            bytes.resize(size, 0);
            bytes
        };
        // name, phys, uniq
        let mut body = [field(NAME, 128), field("", 64), field("", 64)].concat();
        let size = u16::try_from(DESCRIPTOR.len()).expect("a short descriptor");
        body.extend(size.to_ne_bytes());
        body.extend(BUS_VIRTUAL.to_ne_bytes());
        for number in [VENDOR, PRODUCT, 1, 0] {
            body.extend(number.to_ne_bytes());
        }
        body.extend(DESCRIPTOR);
        self.event(UHID_CREATE2, &body);
    }

    fn destroy(&mut self) {
        self.event(UHID_DESTROY, &[]);
    }

    /// Sends one CTAPHID message in reports of 64 bytes.
    fn send(&mut self, channel: [u8; 4], command: u8, payload: &[u8]) {
        let size = u16::try_from(payload.len()).expect("a short message");
        let mut start = channel.to_vec();
        start.push(command | 0x80);
        start.extend(size.to_be_bytes());
        let mut rest = payload;
        for sequence in 0u8.. {
            let part = rest.split_off(..rest.len().min(64 - start.len()));
            start.extend(part.unwrap_or_default());
            start.resize(64, 0);
            self.event(UHID_INPUT2, &[&64u16.to_ne_bytes()[..], &start].concat());
            if rest.is_empty() {
                return;
            }
            start = channel.to_vec();
            start.push(sequence);
        }
    }

    /// The next report that a program wrote to the node, or None after 100 ms.
    fn report(&mut self) -> Option<Vec<u8>> {
        let mut wait = [PollFd::new(self.0.as_fd(), PollFlags::POLLIN)];
        if poll(&mut wait, PollTimeout::from(100u8)).ok()? == 0 {
            return None;
        }
        let mut event = vec![0u8; UHID_DATA_MAX + 512];
        let count = self.0.read(&mut event).expect("read from /dev/uhid");
        event.truncate(count);
        let kind = u32::from_ne_bytes(event.get(..4)?.try_into().ok()?);
        if kind == UHID_OUTPUT {
            let size = event.get(4 + UHID_DATA_MAX..6 + UHID_DATA_MAX)?;
            let size = usize::from(u16::from_ne_bytes(size.try_into().ok()?));
            let data = event.get(4..4 + size)?;
            // hidraw passes the number of the report on, which is 0 here.
            return Some(if size == 65 {
                data[1..].to_vec()
            } else {
                data.to_vec()
            });
        }
        // There are no feature reports: EIO.
        let refused = [event.get(4..8)?, &5u16.to_ne_bytes(), &0u16.to_ne_bytes()].concat();
        if kind == UHID_GET_REPORT {
            self.event(UHID_GET_REPORT_REPLY, &refused);
        } else if kind == UHID_SET_REPORT {
            self.event(UHID_SET_REPORT_REPLY, &refused);
        }
        None
    }
}

struct Pending {
    channel: [u8; 4],
    until: Instant,
    end: End,
    answer: Vec<u8>,
}

fn run_key(mut device: Device, signer: &Signer, shared: &Mutex<Shared>) {
    let mut channels = 1u32;
    let mut counter = 0u32;
    let mut message: Option<([u8; 4], u8, usize, Vec<u8>)> = None;
    let mut pending: Option<Pending> = None;
    let mut back: Option<Instant> = None;
    loop {
        let step = std::mem::take(&mut shared.lock().expect("shared state").step);
        match step {
            Step::Run => {}
            Step::Again => {
                device.destroy();
                std::thread::sleep(Duration::from_millis(300));
                device.create();
            }
            Step::Close => return,
        }
        if back.is_some_and(|time| Instant::now() >= time) {
            back = None;
            device.create();
            println!("\tkey: the device is back");
        }
        if let Some(wait) = pending.take() {
            if Instant::now() < wait.until {
                device.send(wait.channel, KEEPALIVE, &[1]);
                pending = Some(wait);
            } else {
                match wait.end {
                    End::Sign | End::Empty => device.send(wait.channel, CBOR, &wait.answer),
                    End::Status(status) => device.send(wait.channel, CBOR, &[status]),
                    End::HidError(code) => device.send(wait.channel, ERROR, &[code]),
                    End::Removed => {
                        device.destroy();
                        back = Some(Instant::now() + Duration::from_secs(3));
                    }
                }
                println!("\tkey: ended the request");
            }
        }
        let Some(packet) = device.report() else {
            continue;
        };
        if packet.len() != 64 {
            println!("\tkey: a report of {} bytes", packet.len());
            continue;
        }
        let channel = [packet[0], packet[1], packet[2], packet[3]];
        if packet[4] & 0x80 != 0 {
            let size = usize::from(u16::from_be_bytes([packet[5], packet[6]]));
            message = Some((channel, packet[4] & 0x7f, size, packet[7..].to_vec()));
        } else if let Some((owner, _, _, data)) = &mut message
            && *owner == channel
        {
            data.extend(&packet[5..]);
        }
        let Some((channel, command, size, mut data)) = message.take() else {
            continue;
        };
        if data.len() < size {
            message = Some((channel, command, size, data));
            continue;
        }
        data.truncate(size);
        match command {
            INIT => {
                channels += 1;
                let new = if channel == [0xff; 4] {
                    channels.to_be_bytes()
                } else {
                    channel
                };
                data.extend(new);
                // Protocol 2, version 1.0.0; CBOR and no U2F.
                data.extend([2, 1, 0, 0, 0x0c]);
                device.send(channel, INIT, &data);
            }
            PING => device.send(channel, PING, &data),
            CANCEL => {
                println!("\tkey: the browser cancels");
                if let Some(ended) = pending.take() {
                    device.send(ended.channel, CBOR, &[0x2d]);
                }
            }
            CBOR => {
                let (kind, mut body) = data
                    .split_first()
                    .map_or((0, &[][..]), |(kind, body)| (*kind, body));
                let request = decode(&mut body, 0).unwrap_or(Value::Other);
                let end = {
                    let state = shared.lock().expect("shared state");
                    state.cases[state.current].end
                };
                let (waits, answer) = match kind {
                    0x01 => {
                        println!("\tkey: makeCredential");
                        (true, nothing_registered())
                    }
                    0x02 => {
                        let (presence, answer) = get_assertion(&request, signer, &mut counter);
                        match end {
                            End::Empty if presence => (true, nothing_signed()),
                            End::Empty
                            | End::Sign
                            | End::Status(_)
                            | End::HidError(_)
                            | End::Removed => (presence, answer),
                        }
                    }
                    0x04 => (false, get_info()),
                    other => {
                        println!("\tkey: command {other:#x} refused");
                        (false, vec![0x01])
                    }
                };
                if waits {
                    let until = Instant::now() + THINKING;
                    pending = Some(Pending {
                        channel,
                        until,
                        end,
                        answer,
                    });
                } else {
                    device.send(channel, CBOR, &answer);
                }
            }
            other => {
                println!("\tkey: CTAPHID command {other:#x} refused");
                device.send(channel, ERROR, &[0x01]);
            }
        }
    }
}

// ---- The site ----

fn unhex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .chunks(2)
        .map(|pair| {
            let pair = std::str::from_utf8(pair).expect("hex digits");
            u8::from_str_radix(pair, 16).expect("hex digits")
        })
        .collect()
}

fn page(number: usize, case: &Case) -> String {
    let Case {
        name,
        method,
        options,
        ..
    } = case;
    format!(
        "<!DOCTYPE html><title>case {number}</title><h1>{name}</h1><script>
const credential = new Uint8Array(32).fill(0x5a);
const hex = data => Array.from(new Uint8Array(data), byte => byte.toString(16).padStart(2, '0')).join('');
addEventListener('load', () => setTimeout(async () => {{
	const start = performance.now();
	let result;
	try {{
		const options = {{challenge: crypto.getRandomValues(new Uint8Array(32)), timeout: 60000, {options}}};
		const answer = (await navigator.credentials.{method}({{publicKey: options}})).response;
		result = answer.signature
			? ['signed', [answer.authenticatorData, answer.signature, answer.clientDataJSON].map(hex).join(' ')]
			: ['registered', ''];
	}} catch (error) {{
		result = [error.name, error.message];
	}}
	const time = Math.round(performance.now() - start);
	const next = await fetch('/result/{number}', {{method: 'POST', body: [time, ...result].join('\\n')}});
	location = await next.text();
}}, 700));
</script>"
    )
}

/// What the site makes of a page's result.
fn judge(body: &str, signer: &Signer) -> String {
    let mut lines = body.splitn(3, '\n').chain(std::iter::repeat(""));
    let mut line = || lines.next().unwrap_or("");
    let (time, kind, rest) = (line(), line(), line());
    if kind != "signed" {
        return format!("the page got {kind} after {time} ms: {rest}");
    }
    let parts: Vec<Vec<u8>> = rest.split(' ').map(unhex).collect();
    let [data, signature, client] = parts.as_slice() else {
        return format!("the page got a part of an answer after {time} ms: {rest}");
    };
    let site = data.get(..32) == Some(sha256(b"localhost").as_slice());
    let valid = signer.verifies(
        &[data.as_slice(), sha256(client).as_slice()].concat(),
        signature,
    );
    let kind = if site && valid {
        "signed in"
    } else {
        "the page got a worthless answer"
    };
    let flags = data.get(32).copied().unwrap_or(0);
    format!(
        "{kind} after {time} ms: hash of the site right={site}, signature valid={valid}, flags={flags:#x}"
    )
}

fn serve(mut stream: TcpStream, signer: &Signer, shared: &Mutex<Shared>) {
    let mut request = Vec::new();
    let mut part = [0u8; 4096];
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let (header, body) = loop {
        let Ok(count @ 1..) = stream.read(&mut part) else {
            return;
        };
        request.extend(&part[..count]);
        let all = String::from_utf8_lossy(&request).into_owned();
        if let Some((header, body)) = all.split_once("\r\n\r\n") {
            let size = header
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, size)| size.trim().parse().ok())
                .unwrap_or(0);
            if body.len() >= size {
                break (header.to_owned(), body.to_owned());
            }
        }
    };
    let path = header.split(' ').nth(1).unwrap_or("/");
    let (place, number) = path.rsplit_once('/').unwrap_or(("", ""));
    let cases = shared.lock().expect("shared state").cases;
    let found = number
        .parse::<usize>()
        .ok()
        .and_then(|number| Some((number, cases.get(number)?)));
    let (status, kind, answer) = match (place, found) {
        ("/case", Some((number, case))) => {
            shared.lock().expect("shared state").current = number;
            ("200 OK", "text/html", page(number, case))
        }
        ("/result", Some((number, _))) => {
            let result = judge(&body, signer);
            shared
                .lock()
                .expect("shared state")
                .results
                .insert(number, result);
            ("200 OK", "text/plain", format!("/case/{}", number + 1))
        }
        _ => ("404 Not Found", "text/plain", String::new()),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{answer}",
        answer.len()
    );
}

// ---- The machine ----

fn shell(script: &str) -> String {
    let done = Command::new("sh")
        .args(["-c", script])
        .stdin(Stdio::null())
        .output()
        .expect("start sh");
    let said = [done.stdout, done.stderr].concat();
    String::from_utf8_lossy(&said).trim_end().to_owned()
}

/// The hidraw node of the key, once udev is done with it.
fn node() -> String {
    for _ in 0..50 {
        for entry in std::fs::read_dir("/sys/class/hidraw")
            .into_iter()
            .flatten()
            .flatten()
        {
            let uevent =
                std::fs::read_to_string(entry.path().join("device/uevent")).unwrap_or_default();
            if uevent.contains(&format!("HID_NAME={NAME}")) {
                shell("udevadm settle");
                return format!("/dev/{}", entry.file_name().display());
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("the kernel shows no hidraw node of the key");
}

fn opens(path: &str) -> std::io::Result<File> {
    OpenOptions::new().read(true).write(true).open(path)
}

fn assert_refused(what: &str, path: &str) {
    println!("{what}: {}", shell(&format!("ls -l {path}")));
    let error = opens(path).map(|_| ()).expect_err(what);
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied,
        "{what}: {error}"
    );
}

struct Browser {
    child: Child,
    process: &'static str,
}

impl Browser {
    fn start(chrome: bool, address: &str, evidence: &Path) -> Self {
        let profile = Path::new("/var/tmp/home-key-browser");
        let process = if chrome { "chrome" } else { "firefox" };
        // A browser that was killed asks about its last pages at the next start.
        let _ = std::fs::remove_dir_all(profile);
        std::fs::create_dir_all(profile).expect("browser profile");
        let mut command = if chrome {
            let mut command = Command::new("google-chrome-stable");
            command
                .args([
                    "--ozone-platform=wayland",
                    "--no-first-run",
                    "--no-default-browser-check",
                ])
                .args(["--password-store=basic", "--disable-gpu"])
                .arg(format!("--user-data-dir={}", profile.display()));
            command
        } else {
            let settings = "user_pref('browser.aboutwelcome.enabled', false);\n\
                user_pref('browser.shell.checkDefaultBrowser', false);\n\
                user_pref('browser.startup.homepage_override.mstone', 'ignore');\n\
                user_pref('datareporting.policy.dataSubmissionEnabled', false);\n\
                user_pref('termsofuse.bypassNotification', true);\n";
            std::fs::write(profile.join("user.js"), settings).expect("Firefox settings");
            let mut command = Command::new("firefox");
            command
                .env("MOZ_ENABLE_WAYLAND", "1")
                .args(["--no-remote", "--profile"])
                .arg(profile);
            command
        };
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(evidence.join(format!("{process}.log")))
            .expect("browser log");
        let child = command
            .arg(address)
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("browser log"))
            .stderr(log)
            .spawn()
            .expect("start the browser");
        Self { child, process }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        // The process that was started can be a script, and both have helpers.
        shell(&format!("pkill -KILL -x {}", self.process));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn browse(chrome: bool, port: u16, shared: &Mutex<Shared>, evidence: &Path) -> Vec<String> {
    let cases = shared.lock().expect("shared state").cases;
    let mut browser = None;
    let mut wrong = Vec::new();
    for (number, case) in cases.iter().enumerate() {
        let address = format!("http://localhost:{port}/case/{number}");
        browser.get_or_insert_with(|| Browser::start(chrome, &address, evidence));
        println!("{number}: {}", case.name);
        let start = Instant::now();
        // The first page also waits for the browser to start.
        let limit = PATIENCE + Duration::from_secs(8);
        let result = loop {
            let result = shared.lock().expect("shared state").results.remove(&number);
            if result.is_some() || start.elapsed() > limit {
                break result;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let result = result.unwrap_or_else(|| {
            let picture = evidence.join(format!("{number}.png"));
            shell(&format!(
                "timeout 20 spectacle --background --nonotify --fullscreen --output {}",
                picture.display()
            ));
            browser = None;
            format!("the page still waits after {} s", limit.as_secs())
        });
        // Without a click Firefox takes one request from a page and refuses the next at
        // once, before the key sees it. Each start gives it one.
        if !chrome {
            browser = None;
        }
        println!("RESULT\t{}\t{result}", case.name);
        let wanted = match case.end {
            End::Sign => "signed in",
            End::Empty | End::Status(_) | End::HidError(_) | End::Removed => {
                "the page got NotAllowedError"
            }
        };
        if !result.starts_with(wanted) {
            wrong.push(format!("{}: {result}", case.name));
        }
    }
    wrong
}

fn run(chrome: bool) {
    assert!(
        Path::new("/var/case/case").exists(),
        "this case installs a udev rule and runs in the machine of ci/ only"
    );
    let evidence = std::env::var_os("KWIN_MCP_E2E_EVIDENCE").expect("KWIN_MCP_E2E_EVIDENCE");
    let evidence = PathBuf::from(evidence);
    println!(
        "{}",
        shell(if chrome {
            "google-chrome-stable --version"
        } else {
            "firefox --version"
        })
    );

    // The commands are the ones at the top of the rule file.
    assert_refused("/dev/uhid before the rule", "/dev/uhid");
    let rule = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("data")
        .join(RULE);
    let installed = format!("/etc/udev/rules.d/{RULE}");
    let module = "/etc/modules-load.d/kwin-mcp-home-key.conf";
    println!(
        "{}",
        shell(&format!(
            "sed \"s/@USER@/$(id -un)/\" {} | sudo -n tee {installed} > /dev/null; echo uhid | sudo -n tee {module} > /dev/null; \
             sudo -n udevadm verify {installed}; \
             sudo -n udevadm control --reload && sudo -n modprobe uhid && sudo -n udevadm trigger --settle /dev/uhid; \
             getfacl --absolute-names /dev/uhid",
            rule.display()
        ))
    );
    let mut device = Device(opens("/dev/uhid").expect("the rule gives the user /dev/uhid"));
    device.create();
    let signer = Arc::new(Signer::new());
    let shared = Arc::new(Mutex::new(Shared {
        cases: if chrome { CHROME } else { FIREFOX },
        current: 0,
        results: BTreeMap::new(),
        step: Step::Run,
    }));
    let key = std::thread::spawn({
        let (signer, shared) = (Arc::clone(&signer), Arc::clone(&shared));
        move || run_key(device, &signer, &shared)
    });
    let first = node();
    println!(
        "{}",
        shell(&format!(
            "getfacl --absolute-names {first}; udevadm info {first}"
        ))
    );
    drop(opens(&first).expect("the rule gives the user the node of the key"));
    let stranger = shell(&format!(
        "sudo -n -u nobody sh -c 'exec 3<>{first}' && echo opened"
    ));
    assert!(
        stranger.contains("Permission denied"),
        "another user at the node: {stranger}"
    );

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the site");
    let port = listener.local_addr().expect("address of the site").port();
    std::thread::spawn({
        let shared = Arc::clone(&shared);
        move || {
            for stream in listener.incoming().flatten() {
                let (signer, shared) = (Arc::clone(&signer), Arc::clone(&shared));
                std::thread::spawn(move || serve(stream, &signer, &shared));
            }
        }
    });
    let wrong = browse(chrome, port, &shared, &evidence);

    println!(
        "{}",
        shell(&format!(
            "sudo -n rm {installed} {module}; sudo -n udevadm control --reload && sudo -n setfacl --remove-all /dev/uhid"
        ))
    );
    assert_refused("/dev/uhid after the way back", "/dev/uhid");
    // The key's thread still has /dev/uhid open and makes a new node, without the rule.
    let tell = |step| shared.lock().expect("shared state").step = step;
    tell(Step::Again);
    std::thread::sleep(Duration::from_secs(1));
    assert_refused("a node made after the way back", &node());
    tell(Step::Close);
    key.join().expect("the key's thread");
    println!(
        "{}",
        shell("sudo -n modprobe --remove uhid && sudo -n modprobe uhid && udevadm settle")
    );
    assert_refused("/dev/uhid made again", "/dev/uhid");

    assert!(wrong.is_empty(), "not as wanted:\n{}", wrong.join("\n"));
}

#[test]
#[ignore = "requires the machine of ci/: installs a udev rule and starts Chrome"]
fn chrome() {
    run(true);
}

#[test]
#[ignore = "requires the machine of ci/: installs a udev rule and starts Firefox"]
fn firefox() {
    run(false);
}
