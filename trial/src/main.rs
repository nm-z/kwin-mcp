//! Trial for #1137: does a browser sign in with a security key that a program shows with
//! /dev/uhid, which offers built-in verification and no PIN token, and what does the page
//! get when that key ends a request with an error? The key and the site are made up.

use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const EVIDENCE: &str = "/var/case/evidence";
const RULES: &str = "/etc/udev/rules.d/72-kwin-mcp-key.rules";
const MODULE: &str = "/etc/modules-load.d/kwin-mcp-key.conf";
const CREDENTIAL: [u8; 32] = [0x5a; 32];
const DESCRIPTOR: [u8; 34] = [
    0x06, 0xd0, 0xf1, 0x09, 0x01, 0xa1, 0x01, 0x09, 0x20, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08,
    0x95, 0x40, 0x81, 0x02, 0x09, 0x21, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x40, 0x91,
    0x02, 0xc0,
];

/// How the key ends a request with user presence, one second after it came.
#[derive(Clone, Copy, PartialEq)]
enum End {
    Sign,
    Status(u8),
    HidError(u8),
    Removed,
    /// Success, but for no site (`empty_assertion`).
    Empty,
}

struct Case {
    name: &'static str,
    /// The options of the page's request, as JavaScript.
    request: &'static str,
    end: End,
}

const ALLOW: &str = "get:{allowCredentials:[{type:'public-key',id:credential,transports:['usb']}],userVerification:'preferred'}";
const ALLOW_VERIFIED: &str = "get:{allowCredentials:[{type:'public-key',id:credential,transports:['usb']}],userVerification:'required'}";
const DISCOVER: &str = "get:{userVerification:'required'}";
const REGISTER: &str = "create:{rp:{name:'Trial'},user:{id:new Uint8Array([9]),name:'made-up',displayName:'Made Up'},pubKeyCredParams:[{type:'public-key',alg:-7}],authenticatorSelection:{authenticatorAttachment:'cross-platform'}}";

/// What Chrome is asked. Its dialog holds the page after every error of the key, which
/// the first round showed for nine of them, so one stands here for its picture.
const CHROME: &[Case] = &[
    Case { name: "sign, credential named", request: ALLOW, end: End::Sign },
    Case { name: "empty answer, credential named", request: ALLOW, end: End::Empty },
    Case { name: "empty answer, no credential named", request: DISCOVER, end: End::Empty },
    Case { name: "register, empty answer", request: REGISTER, end: End::Empty },
    Case { name: "sign after the empty answers", request: DISCOVER, end: End::Sign },
    Case { name: "0x27 operation denied", request: ALLOW, end: End::Status(0x27) },
    Case { name: "0x7f other", request: ALLOW, end: End::Status(0x7f) },
];

const FIREFOX: &[Case] = &[
    Case { name: "sign, credential named", request: ALLOW, end: End::Sign },
    Case { name: "sign, verification required", request: ALLOW_VERIFIED, end: End::Sign },
    Case { name: "sign, no credential named", request: DISCOVER, end: End::Sign },
    Case { name: "empty answer, credential named", request: ALLOW, end: End::Empty },
    Case { name: "empty answer, no credential named", request: DISCOVER, end: End::Empty },
    Case { name: "register, empty answer", request: REGISTER, end: End::Empty },
    Case { name: "0x27 operation denied", request: ALLOW, end: End::Status(0x27) },
    Case { name: "0x2e no credentials", request: ALLOW, end: End::Status(0x2e) },
    Case { name: "0x2f user action timeout", request: ALLOW, end: End::Status(0x2f) },
    Case { name: "0x30 not allowed", request: ALLOW, end: End::Status(0x30) },
    Case { name: "0x3a action timeout", request: ALLOW, end: End::Status(0x3a) },
    Case { name: "0x7f other", request: ALLOW, end: End::Status(0x7f) },
    Case { name: "HID error 0x7f", request: ALLOW, end: End::HidError(0x7f) },
    Case { name: "device removed", request: ALLOW, end: End::Removed },
    Case { name: "register, 0x27", request: REGISTER, end: End::Status(0x27) },
];

/// What the program asks of the key's thread.
#[derive(Default)]
enum Step {
    #[default]
    Run,
    /// Take the device away and make it again.
    Again,
    /// Close /dev/uhid.
    Close,
}

#[derive(Default)]
struct Shared {
    /// The case whose page was served last.
    current: usize,
    cases: &'static [Case],
    results: Vec<Option<String>>,
    step: Step,
}

fn say(text: &str) {
    println!("{text}");
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(format!("{EVIDENCE}/trial.log")) {
        let _ = writeln!(file, "{text}");
    }
}


fn unhex(text: &str) -> Vec<u8> {
    (0..text.len() / 2).filter_map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()).collect()
}

fn signing_key() -> SigningKey {
    SigningKey::from_slice(&[7u8; 32]).expect("a made-up secret")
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

fn decode(bytes: &[u8], at: &mut usize, depth: usize) -> Option<Value> {
    let head = *bytes.get(*at)?;
    *at += 1;
    let size = match head & 31 {
        small @ 0..=23 => u64::from(small),
        width @ 24..=27 => {
            let count = 1usize << (width - 24);
            let part = bytes.get(*at..*at + count)?;
            *at += count;
            part.iter().fold(0, |sum, byte| sum << 8 | u64::from(*byte))
        }
        _ => return None,
    };
    let length = usize::try_from(size).ok()?;
    if depth > 8 {
        return None;
    }
    let take = |at: &mut usize| {
        let part = bytes.get(*at..at.checked_add(length)?)?.to_vec();
        *at += length;
        Some(part)
    };
    Some(match head >> 5 {
        0 => Value::Int(i64::try_from(size).ok()?),
        1 => Value::Int(-1 - i64::try_from(size).ok()?),
        2 => Value::Bytes(take(at)?),
        3 => Value::Text(String::from_utf8(take(at)?).ok()?),
        4 => {
            let mut items = Vec::new();
            for _ in 0..length {
                items.push(decode(bytes, at, depth + 1)?);
            }
            Value::Array(items)
        }
        5 => {
            let mut pairs = Vec::new();
            for _ in 0..length {
                pairs.push((decode(bytes, at, depth + 1)?, decode(bytes, at, depth + 1)?));
            }
            Value::Map(pairs)
        }
        7 if head & 31 == 20 => Value::Bool(false),
        7 if head & 31 == 21 => Value::Bool(true),
        _ => Value::Other,
    })
}

fn head(out: &mut Vec<u8>, major: u8, size: usize) {
    match size {
        0..=23 => out.push(major << 5 | size as u8),
        24..=255 => out.extend([major << 5 | 24, size as u8]),
        _ => out.extend([major << 5 | 25, (size >> 8) as u8, size as u8]),
    }
}

fn encode(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Int(number) if *number >= 0 => head(out, 0, *number as usize),
        Value::Int(number) => head(out, 1, (-1 - number) as usize),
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
        Value::Bool(flag) => out.push(if *flag { 0xf5 } else { 0xf4 }),
        Value::Other => out.push(0xf6),
    }
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn member<'a>(map: &'a Value, key: &Value) -> Option<&'a Value> {
    match map {
        Value::Map(pairs) => pairs.iter().find(|(name, _)| name == key).map(|(_, value)| value),
        _ => None,
    }
}

fn ok(answer: Vec<(Value, Value)>) -> Vec<u8> {
    let mut out = vec![0];
    encode(&mut out, &Value::Map(answer));
    out
}

// ---- The key ----

fn get_info() -> Vec<u8> {
    ok(vec![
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

/// Answers that are well formed and name no site: the hash of the site is zeros, and so is
/// the signature. A browser that checks the hash ends the page's request at once.
fn empty_assertion() -> Vec<u8> {
    ok(vec![
        (
            Value::Int(1),
            Value::Map(vec![(text("id"), Value::Bytes(CREDENTIAL.to_vec())), (text("type"), text("public-key"))]),
        ),
        (Value::Int(2), Value::Bytes(vec![0; 37])),
        (Value::Int(3), Value::Bytes(vec![0; 8])),
        (Value::Int(4), Value::Map(vec![(text("id"), Value::Bytes(vec![9]))])),
    ])
}

fn empty_attestation() -> Vec<u8> {
    let point = signing_key().verifying_key().to_encoded_point(false);
    // Hash of the site, the flag for a credential, counter, model, credential, public key.
    let mut data = vec![0; 32];
    data.push(0x40);
    data.extend([0; 4 + 16]);
    data.extend([0, 32]);
    data.extend(CREDENTIAL);
    let coordinate = |part: Option<&_>| Value::Bytes(part.map(|bytes: &p256::FieldBytes| bytes.to_vec()).unwrap_or_default());
    encode(
        &mut data,
        &Value::Map(vec![
            (Value::Int(1), Value::Int(2)),
            (Value::Int(3), Value::Int(-7)),
            (Value::Int(-1), Value::Int(1)),
            (Value::Int(-2), coordinate(point.x())),
            (Value::Int(-3), coordinate(point.y())),
        ]),
    );
    ok(vec![
        (Value::Int(1), text("none")),
        (Value::Int(2), Value::Bytes(data)),
        (Value::Int(3), Value::Map(Vec::new())),
    ])
}

struct Asked {
    presence: bool,
    answer: Vec<u8>,
}

fn get_assertion(request: &Value, counter: &mut u32) -> Asked {
    let option = |name: &str| member(request, &Value::Int(5)).and_then(|options| member(options, &text(name))).cloned();
    let presence = option("up") != Some(Value::Bool(false));
    let verified = option("uv") == Some(Value::Bool(true));
    let allowed = match member(request, &Value::Int(3)) {
        Some(Value::Array(list)) => Some(
            list.iter()
                .filter_map(|entry| member(entry, &text("id")).cloned())
                .collect::<Vec<_>>(),
        ),
        _ => None,
    };
    say(&format!(
        "\tkey: getAssertion site={:?} options={:?} credentials={:?} token={}",
        member(request, &Value::Int(1)),
        member(request, &Value::Int(5)),
        allowed.as_ref().map(Vec::len),
        member(request, &Value::Int(6)).is_some(),
    ));
    let refuse = |status| Asked { presence, answer: vec![status] };
    let (Some(Value::Text(site)), Some(Value::Bytes(hash))) = (member(request, &Value::Int(1)), member(request, &Value::Int(2))) else {
        return refuse(0x14);
    };
    if site != "localhost" || allowed.is_some_and(|list| !list.contains(&Value::Bytes(CREDENTIAL.to_vec()))) {
        return refuse(0x2e);
    }
    *counter += 1;
    let mut data = Sha256::digest(site.as_bytes()).to_vec();
    data.push(u8::from(presence) | u8::from(verified) << 2);
    data.extend(counter.to_be_bytes());
    let signature: Signature = signing_key().sign(&[data.as_slice(), hash.as_slice()].concat());
    Asked {
        presence,
        answer: ok(vec![
            (
                Value::Int(1),
                Value::Map(vec![(text("id"), Value::Bytes(CREDENTIAL.to_vec())), (text("type"), text("public-key"))]),
            ),
            (Value::Int(2), Value::Bytes(data)),
            (Value::Int(3), Value::Bytes(signature.to_der().as_bytes().to_vec())),
            (Value::Int(4), Value::Map(vec![(text("id"), Value::Bytes(vec![9]))])),
        ]),
    }
}

/// The device of the kernel: linux/uhid.h.
struct Device(File);

impl Device {
    fn open() -> std::io::Result<Self> {
        OpenOptions::new().read(true).write(true).open("/dev/uhid").map(Self)
    }

    fn event(&mut self, kind: u32, body: &[u8]) {
        let bytes = [&kind.to_ne_bytes()[..], body].concat();
        if let Err(error) = self.0.write_all(&bytes) {
            say(&format!("\tkey: uhid event {kind}: {error}"));
        }
    }

    fn create(&mut self) {
        let field = |value: &str, size: usize| {
            let mut bytes = value.as_bytes().to_vec();
            bytes.resize(size, 0);
            bytes
        };
        let mut body = [field("kwin-mcp trial key", 128), field("", 64), field("trial", 64)].concat();
        body.extend(u16::try_from(DESCRIPTOR.len()).expect("short").to_ne_bytes());
        body.extend(3u16.to_ne_bytes());
        for number in [0x1209u32, 0x000f, 1, 0] {
            body.extend(number.to_ne_bytes());
        }
        body.extend(DESCRIPTOR);
        self.event(11, &body);
    }

    fn destroy(&mut self) {
        self.event(1, &[]);
    }

    fn send(&mut self, channel: [u8; 4], command: u8, payload: &[u8]) {
        let mut rest = payload;
        let mut sequence = None;
        loop {
            let mut packet = channel.to_vec();
            match sequence {
                None => {
                    packet.push(command | 0x80);
                    packet.extend((payload.len() as u16).to_be_bytes());
                }
                Some(number) => packet.push(number),
            }
            let (now, later) = rest.split_at(rest.len().min(64 - packet.len()));
            packet.extend(now);
            packet.resize(64, 0);
            self.event(12, &[&64u16.to_ne_bytes()[..], &packet].concat());
            rest = later;
            sequence = Some(sequence.map_or(0, |number: u8| number + 1));
            if rest.is_empty() {
                return;
            }
        }
    }

    /// The next report a program wrote to the node, or None after 100 ms.
    fn report(&mut self) -> Option<Vec<u8>> {
        #[repr(C)]
        struct Poll {
            fd: i32,
            events: i16,
            revents: i16,
        }
        unsafe extern "C" {
            fn poll(fds: *mut Poll, count: u64, timeout: i32) -> i32;
        }
        let mut wait = Poll { fd: self.0.as_raw_fd(), events: 1, revents: 0 };
        if unsafe { poll(&mut wait, 1, 100) } <= 0 {
            return None;
        }
        let mut event = vec![0u8; 4380];
        let count = self.0.read(&mut event).ok()?;
        event.truncate(count);
        let kind = u32::from_ne_bytes(event.get(..4)?.try_into().ok()?);
        match kind {
            4 => say("\tkey: a program opened the node"),
            5 => say("\tkey: the last program closed the node"),
            6 => {
                let size = usize::from(u16::from_ne_bytes(event.get(4100..4102)?.try_into().ok()?));
                let data = event.get(4..4 + size)?;
                // hidraw passes the number of the report on, which is 0 here.
                return Some(if size == 65 { data[1..].to_vec() } else { data.to_vec() });
            }
            9 | 13 => {
                // No feature reports: answer with EIO.
                let id = event.get(4..8)?.to_vec();
                let reply = if kind == 9 { 10 } else { 14 };
                self.event(reply, &[id.as_slice(), &5u16.to_ne_bytes(), &0u16.to_ne_bytes()].concat());
            }
            _ => {}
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

fn run_key(mut device: Device, shared: &Mutex<Shared>) {
    let mut channels = 1u32;
    let mut counter = 0u32;
    let mut message: Option<([u8; 4], u8, usize, Vec<u8>)> = None;
    let mut pending: Option<Pending> = None;
    let mut back: Option<Instant> = None;
    loop {
        let step = shared.lock().map_or(Step::Run, |mut state| std::mem::take(&mut state.step));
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
            say("\tkey: the device is back");
        }
        if let Some(wait) = &pending {
            if Instant::now() < wait.until {
                device.send(wait.channel, 0x3b, &[1]);
            } else if let Some(done) = pending.take() {
                match done.end {
                    End::Sign | End::Empty => device.send(done.channel, 0x10, &done.answer),
                    End::Status(status) => device.send(done.channel, 0x10, &[status]),
                    End::HidError(code) => device.send(done.channel, 0x3f, &[code]),
                    End::Removed => {
                        device.destroy();
                        say(&shell("sleep 0.3; ls -l /dev/hidraw*"));
                        back = Some(Instant::now() + Duration::from_secs(3));
                    }
                }
                say("\tkey: ended the request");
            }
        }
        let Some(packet) = device.report() else { continue };
        if packet.len() < 64 {
            say(&format!("\tkey: a report of {} bytes", packet.len()));
            continue;
        }
        let channel: [u8; 4] = packet[..4].try_into().expect("four bytes");
        if packet[4] & 0x80 != 0 {
            let size = usize::from(u16::from_be_bytes([packet[5], packet[6]]));
            message = Some((channel, packet[4] & 0x7f, size, packet[7..].to_vec()));
        } else if let Some((owner, _, _, data)) = &mut message
            && *owner == channel
        {
            data.extend(&packet[5..]);
        }
        if !message.as_ref().is_some_and(|(_, _, size, data)| data.len() >= *size) {
            continue;
        }
        let Some((channel, command, size, mut data)) = message.take() else { continue };
        data.truncate(size);
        match command {
            0x06 => {
                channels += 1;
                let mut answer = data;
                answer.extend(if channel == [0xff; 4] { channels.to_be_bytes() } else { channel });
                // Protocol 2, version 1.0.0; CBOR and no U2F.
                answer.extend([2, 1, 0, 0, 0x0c]);
                device.send(channel, 0x06, &answer);
            }
            0x01 => device.send(channel, 0x01, &data),
            0x11 => {
                say("\tkey: the browser cancels");
                if let Some(ended) = pending.take() {
                    device.send(ended.channel, 0x10, &[0x2d]);
                }
            }
            0x10 => {
                let request = decode(&data[1.min(data.len())..], &mut 0, 0).unwrap_or(Value::Other);
                let end = shared.lock().map_or(End::Sign, |state| state.cases.get(state.current).map_or(End::Sign, |case| case.end));
                match data.first() {
                    Some(4) => {
                        say("\tkey: getInfo");
                        device.send(channel, 0x10, &get_info());
                    }
                    Some(2) => {
                        let asked = get_assertion(&request, &mut counter);
                        if asked.presence && asked.answer.first() == Some(&0) {
                            pending = Some(Pending { channel, until: Instant::now() + Duration::from_secs(1), end, answer: if end == End::Empty { empty_assertion() } else { asked.answer } });
                        } else {
                            device.send(channel, 0x10, &asked.answer);
                        }
                    }
                    Some(1) => {
                        say(&format!("\tkey: makeCredential site={:?}", member(&request, &Value::Int(2)).and_then(|site| member(site, &text("id")))));
                        pending = Some(Pending { channel, until: Instant::now() + Duration::from_secs(1), end, answer: empty_attestation() });
                    }
                    other => {
                        say(&format!("\tkey: command {other:?} refused"));
                        device.send(channel, 0x10, &[0x01]);
                    }
                }
            }
            other => {
                say(&format!("\tkey: CTAPHID command {other:#x} refused"));
                device.send(channel, 0x3f, &[0x01]);
            }
        }
    }
}

// ---- The site ----

fn page(number: usize, case: &Case) -> String {
    let (method, options) = case.request.split_once(':').expect("method:options");
    format!(
        "<!DOCTYPE html><title>case {number}</title><h1>{}</h1><script>
const credential = new Uint8Array(32).fill(0x5a);
const hex = data => Array.from(new Uint8Array(data), byte => byte.toString(16).padStart(2, '0')).join('');
addEventListener('load', () => setTimeout(async () => {{
	const start = performance.now();
	let result;
	try {{
		const options = {{challenge: crypto.getRandomValues(new Uint8Array(32)), timeout: 30000, ...{options}}};
		const answer = (await navigator.credentials.{method}({{publicKey: options}})).response;
		result = ['answer', answer.signature ? hex(answer.authenticatorData) + ' ' + hex(answer.signature) + ' ' + hex(answer.clientDataJSON) + ' ' + hex(options.challenge) : 'registered'];
	}} catch (error) {{
		result = [error.name, error.message];
	}}
	const next = await fetch('/result/{number}', {{method: 'POST', body: [Math.round(performance.now() - start), ...result].join('\\n')}});
	location = await next.text();
}}, 700));
</script>",
        case.name
    )
}

/// What the site makes of a page's result.
fn judge(body: &str) -> String {
    let mut lines = body.splitn(3, '\n');
    let (time, kind, rest) = (lines.next().unwrap_or(""), lines.next().unwrap_or(""), lines.next().unwrap_or(""));
    if kind != "answer" {
        return format!("page got {kind} after {time} ms: {rest}");
    }
    let parts: Vec<Vec<u8>> = rest.split(' ').map(unhex).collect();
    let [data, signature, client, challenge] = parts.as_slice() else {
        return format!("page got an answer after {time} ms: {rest}");
    };
    let signed = [data.as_slice(), &Sha256::digest(client)].concat();
    let site = data.get(..32) == Some(Sha256::digest(b"localhost").as_slice());
    let valid = Signature::from_der(signature).is_ok_and(|signature| signing_key().verifying_key().verify(&signed, &signature).is_ok());
    let flags = data.get(32).copied().unwrap_or(0);
    format!(
        "{} after {time} ms: site hash right={site} signature valid={valid} presence={} verified={} challenge of {} bytes, client data {}",
        if site && valid { "SIGNED IN" } else { "THE PAGE GOT A WORTHLESS ANSWER" },
        flags & 1 != 0,
        flags & 4 != 0,
        challenge.len(),
        String::from_utf8_lossy(client)
    )
}

fn serve(mut stream: TcpStream, shared: &Mutex<Shared>) {
    let mut request = Vec::new();
    let mut part = [0u8; 4096];
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let (header, body) = loop {
        let Ok(count) = stream.read(&mut part) else { return };
        if count == 0 {
            return;
        }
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
    let cases = shared.lock().map_or(CHROME, |state| state.cases);
    let path = header.split(' ').nth(1).unwrap_or("/");
    let number = path.rsplit('/').next().and_then(|last| last.parse::<usize>().ok()).filter(|number| *number < cases.len());
    let (status, kind, answer) = match (path, number) {
        (path, Some(number)) if path.starts_with("/case/") => {
            if let Ok(mut state) = shared.lock() {
                state.current = number;
            }
            ("200 OK", "text/html", page(number, &cases[number]))
        }
        (path, Some(number)) if path.starts_with("/result/") => {
            if let Ok(mut state) = shared.lock()
                && let Some(slot) = state.results.get_mut(number)
            {
                *slot = Some(judge(&body));
            }
            let next = if number + 1 < cases.len() { format!("/case/{}", number + 1) } else { "/done".to_owned() };
            ("200 OK", "text/plain", next)
        }
        ("/done", _) => ("200 OK", "text/html", "<title>done</title>".to_owned()),
        _ => ("404 Not Found", "text/plain", String::new()),
    };
    let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{answer}", answer.len());
}

// ---- The machine ----

fn output(program: &str, words: &[&str]) -> String {
    match Command::new(program).args(words).stdin(Stdio::null()).output() {
        Ok(done) => format!("{}{}[{}]", String::from_utf8_lossy(&done.stdout), String::from_utf8_lossy(&done.stderr), done.status),
        Err(error) => format!("{program}: {error}"),
    }
}

fn shell(script: &str) -> String {
    output("sh", &["-c", script])
}

fn node() -> Option<String> {
    for _ in 0..50 {
        for entry in std::fs::read_dir("/sys/class/hidraw").into_iter().flatten().flatten() {
            let uevent = std::fs::read_to_string(entry.path().join("device/uevent")).unwrap_or_default();
            if uevent.contains("HID_NAME=kwin-mcp trial key") {
                return Some(entry.file_name().to_string_lossy().into_owned());
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn try_open(path: &str) -> String {
    match OpenOptions::new().read(true).write(true).open(path) {
        Ok(_) => "opened".to_owned(),
        Err(error) => error.to_string(),
    }
}

fn browser(name: &str, address: &str) -> std::io::Result<Child> {
    let profile = format!("/var/tmp/trial-{name}");
    let log = File::create(format!("{EVIDENCE}/{name}.log"))?;
    let mut command = if name == "chrome" {
        let mut chrome = Command::new("google-chrome-stable");
        chrome.args(["--ozone-platform=wayland", "--no-first-run", "--no-default-browser-check", "--password-store=basic", "--disable-gpu", "--enable-logging=stderr", "--vmodule=*fido*=2,*webauthn*=2"]);
        chrome.arg(format!("--user-data-dir={profile}"));
        chrome
    } else {
        // A browser that was killed asks about its last pages at the next start.
        let _ = std::fs::remove_dir_all(&profile);
        std::fs::create_dir_all(&profile)?;
        std::fs::write(
            format!("{profile}/user.js"),
            "user_pref('browser.aboutwelcome.enabled', false);\nuser_pref('datareporting.policy.dataSubmissionEnabled', false);\nuser_pref('browser.shell.checkDefaultBrowser', false);\nuser_pref('browser.startup.homepage_override.mstone', 'ignore');\nuser_pref('termsofuse.bypassNotification', true);\n",
        )?;
        let mut firefox = Command::new("firefox");
        firefox.env("MOZ_ENABLE_WAYLAND", "1").env("RUST_LOG", "authenticator=debug").args(["--no-remote", "--profile", &profile]);
        firefox
    };
    command.arg(address).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    command.spawn()
}

fn picture(name: &str) {
    let file = format!("{EVIDENCE}/{name}.png");
    let said = output("timeout", &["20", "spectacle", "--background", "--nonotify", "--fullscreen", "--output", &file]);
    say(&format!("\tpicture {name}.png {}", said.lines().last().unwrap_or("")));
}

/// The number of cases that did not end as wanted.
fn run_browser(name: &str, port: u16, shared: &Mutex<Shared>) -> usize {
    let cases = if name == "chrome" { CHROME } else { FIREFOX };
    let mut failed = 0;
    say(&format!("== {name}: {}", output(if name == "chrome" { "google-chrome-stable" } else { "firefox" }, &["--version"]).trim()));
    if let Ok(mut state) = shared.lock() {
        state.cases = cases;
        state.results = vec![None; cases.len()];
    }
    let mut child: Option<Child> = None;
    for (number, case) in cases.iter().enumerate() {
        if child.is_none() {
            child = browser(name, &format!("http://localhost:{port}/case/{number}")).map_err(|error| say(&format!("{name}: {error}"))).ok();
        }
        say(&format!("{name} {number}: {}", case.name));
        let start = Instant::now();
        let mut pictured = false;
        let result = loop {
            if let Some(result) = shared.lock().ok().and_then(|mut state| state.results[number].take()) {
                break Some(result);
            }
            if !pictured && start.elapsed() > Duration::from_secs(9) {
                pictured = true;
                picture(&format!("{name}-{number}"));
            }
            if start.elapsed() > Duration::from_secs(50) {
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        // An answer of zeros has to reach the page as this error, and never as an answer.
        let wanted = match case.end {
            End::Sign => "SIGNED IN",
            End::Empty => "page got NotAllowedError",
            End::Status(_) | End::HidError(_) | End::Removed => "",
        };
        if !result.as_deref().unwrap_or("").starts_with(wanted) {
            say(&format!("NOT AS WANTED\t{name}\t{}", case.name));
            failed += 1;
        }
        match result {
            Some(result) => {
                say(&format!("RESULT\t{name}\t{}\t{result}", case.name));
                // Without a click Firefox takes one request from a page, and refuses the
                // next at once. Each start gives it one.
                if name == "firefox" {
                    stop(child.take(), name);
                }
            }
            None => {
                picture(&format!("{name}-{number}-end"));
                say(&format!("RESULT\t{name}\t{}\tno answer in 50 s", case.name));
                stop(child.take(), name);
            }
        }
    }
    stop(child, name);
    failed
}

fn stop(child: Option<Child>, name: &str) {
    if let Some(mut child) = child {
        let _ = child.kill();
        let _ = child.wait();
    }
    // Both browsers start through a script or leave helpers.
    let _ = shell(if name == "chrome" { "pkill -KILL -u tester chrome" } else { "pkill -KILL -u tester firefox" });
    std::thread::sleep(Duration::from_secs(1));
}

fn main() {
    println!("running 1 test");
    say("== the rule");
    say(&format!("before: {}open: {}", shell("ls -l /dev/uhid"), try_open("/dev/uhid")));
    say(&shell(&format!(
        "sed 's/@USER@/tester/' /build/source/72-kwin-mcp-key.rules | sudo tee {RULES} > /dev/null; echo uhid | sudo tee {MODULE} > /dev/null; sudo udevadm verify {RULES}; sudo udevadm control --reload && sudo modprobe uhid && sudo udevadm trigger --settle /dev/uhid; ls -l /dev/uhid; getfacl -p /dev/uhid"
    )));
    let mut device = Device::open().unwrap_or_else(|error| panic!("open /dev/uhid: {error}"));
    device.create();
    let shared = Arc::new(Mutex::new(Shared::default()));
    let state = Arc::clone(&shared);
    std::thread::spawn(move || run_key(device, &state));
    let first = node().expect("the kernel shows the device");
    let path = format!("/dev/{first}");
    let _ = shell("udevadm settle");
    say(&format!("node: {}open as this user: {}", shell(&format!("ls -l {path}")), try_open(&path)));
    say(&format!("open as another user: {}", shell(&format!("sudo -u nobody sh -c 'exec 3<>{path}'"))));
    say(&shell(&format!("udevadm info {path}; loginctl list-sessions; timeout 20 fido2-token -L; timeout 20 fido2-token -I {path}")));

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    let state = Arc::clone(&shared);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let state = Arc::clone(&state);
            std::thread::spawn(move || serve(stream, &state));
        }
    });
    // The case is chrome_1 to firefox_5, the last word that the machine gives.
    let case = std::env::args().last().unwrap_or_default();
    let name = case.split('_').next().unwrap_or_default();
    let mut failed = run_browser(name, port, &shared);

    say("== the way back");
    say(&shell(&format!("sudo rm {RULES} {MODULE}; sudo udevadm control --reload && sudo setfacl --remove-all /dev/uhid; ls -l /dev/uhid; getfacl -p /dev/uhid")));
    let mut refused = |what: &str, path: &str| {
        let answer = try_open(path);
        say(&format!("{what}: {}{answer}", shell(&format!("ls -l {path}"))));
        if !answer.contains("Permission denied") {
            say(&format!("NOT AS WANTED\tthe user still opens {what}"));
            failed += 1;
        }
    };
    refused("/dev/uhid after the way back", "/dev/uhid");
    // A key that is made without the rule, by a program that opened /dev/uhid before.
    let tell = |step| {
        if let Ok(mut state) = shared.lock() {
            state.step = step;
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    tell(Step::Again);
    let made_again = node().expect("the kernel shows the device again");
    let _ = shell("udevadm settle");
    refused("a node made after the way back", &format!("/dev/{made_again}"));
    tell(Step::Close);
    say(&shell("sudo modprobe --remove uhid && sudo modprobe uhid && udevadm settle; lsmod | grep uhid"));
    refused("/dev/uhid made again", "/dev/uhid");
    say(&format!("{failed} not as wanted"));
    println!("finished in 0.0s");
    // The files of a case that passed are not kept, and those of the first run are wanted.
    std::process::exit(i32::from(failed > 0 || case.ends_with("_1")));
}
