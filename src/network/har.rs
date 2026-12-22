//! Writes a recording as `capture.har` and `events.ndjson`.
//!
//! The entries follow DevTools' own export with sensitive data: `NetworkManager.ts`
//! and `NetworkRequest.ts` for the state of a request, `har/Log.ts` and `Writer.ts`
//! for its fields, so each field DevTools writes is there under the same name.
//! Fields DevTools has none of begin with an underscore: `_requestId`, `_target`,
//! `_securityDetails`, `_blockedRequestCookies` and so on. Bodies and socket
//! messages go from file to file and are never held whole.
use super::{Body, Capture, Chain, Gap, Hop, Kind, float, request_path, response_path};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

type Object = Map<String, Value>;

/// An address without what it may carry in secret: credentials, query and
/// fragment, and the content of a `data:` URL. Results name requests by it.
pub fn plain_url(url: &str) -> String {
    if url.starts_with("data:") {
        return url.split(',').next().unwrap_or_default().to_owned();
    }
    let end = url.find(['?', '#']).unwrap_or(url.len());
    let address = url.get(..end).unwrap_or_default();
    match address.split_once("://") {
        Some((scheme, rest)) => {
            let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            let host = host.rsplit('@').next().unwrap_or_default();
            format!("{scheme}://{host}{path}")
        }
        None => address.to_owned(),
    }
}

pub fn origin(url: &str) -> Option<String> {
    let address = plain_url(url);
    let (scheme, rest) = address.split_once("://")?;
    Some(format!("{scheme}://{}", rest.split('/').next()?))
}

/// Protocol headers in their order; a repeated header is one line for each value.
#[derive(Clone, Default)]
struct Headers(Vec<(String, String)>);

impl<'de> Deserialize<'de> for Headers {
    fn deserialize<D: serde::Deserializer<'de>>(source: D) -> Result<Self, D::Error> {
        struct Lines;
        impl<'de> serde::de::Visitor<'de> for Lines {
            type Value = Headers;
            fn expecting(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
                out.write_str("a map of headers")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Headers, M::Error> {
                let mut lines = Vec::new();
                while let Some((name, value)) = map.next_entry::<String, String>()? {
                    lines.extend(
                        value
                            .split('\n')
                            .map(|value| (name.clone(), value.to_owned())),
                    );
                }
                Ok(Headers(lines))
            }
        }
        source.deserialize_map(Lines)
    }
}

impl Headers {
    fn all(&self, name: &str) -> Vec<&str> {
        self.0
            .iter()
            .filter(|(known, _)| known.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect()
    }

    fn joined(&self, name: &str) -> Option<String> {
        Some(self.all(name))
            .filter(|values| !values.is_empty())
            .map(|values| values.join(", "))
    }

    fn json(&self) -> Value {
        self.0
            .iter()
            .map(|(name, value)| json!({"name": name, "value": value}))
            .collect()
    }
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Timing {
    request_time: f64,
    proxy_start: f64,
    proxy_end: f64,
    dns_start: f64,
    dns_end: f64,
    connect_start: f64,
    connect_end: f64,
    ssl_start: f64,
    ssl_end: f64,
    send_start: f64,
    send_end: f64,
    receive_headers_end: f64,
    #[serde(flatten)]
    rest: Object,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Response {
    url: String,
    status: i64,
    status_text: String,
    headers: Headers,
    headers_text: Option<String>,
    mime_type: String,
    charset: String,
    request_headers: Option<Headers>,
    request_headers_text: Option<String>,
    connection_id: Value,
    #[serde(rename = "remoteIPAddress")]
    remote_address: Option<String>,
    remote_port: Option<i64>,
    from_disk_cache: bool,
    from_service_worker: bool,
    from_prefetch_cache: bool,
    from_early_hints: bool,
    service_worker_router_info: Value,
    encoded_data_length: f64,
    timing: Option<Timing>,
    service_worker_response_source: Value,
    cache_storage_cache_name: Value,
    protocol: Option<String>,
    alternate_protocol_usage: Value,
    security_state: Value,
    security_details: Value,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Request {
    method: String,
    headers: Headers,
    post_data: Option<String>,
    initial_priority: Value,
}

/// `requestWillBeSent`, and the events that begin a socket.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Sent {
    request: Request,
    timestamp: f64,
    wall_time: f64,
    initiator: Value,
    redirect_response: Option<Response>,
    r#type: Option<String>,
}

#[derive(Deserialize)]
struct Arrived {
    timestamp: f64,
    r#type: Option<String>,
    response: Response,
}

/// `loadingFinished`, `loadingFailed` or a closed socket.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct End {
    timestamp: f64,
    encoded_data_length: Option<f64>,
    r#type: Option<String>,
    error_text: Option<String>,
    #[serde(default)]
    canceled: bool,
    #[serde(default)]
    blocked_reason: Value,
    #[serde(default)]
    cors_error_status: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssociatedCookie {
    cookie: Value,
    blocked_reasons: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectTiming {
    request_time: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestExtra {
    associated_cookies: Vec<AssociatedCookie>,
    headers: Headers,
    connect_timing: Option<ConnectTiming>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResponseExtra {
    headers: Headers,
    headers_text: Option<String>,
    status_code: i64,
    #[serde(default)]
    blocked_cookies: Value,
    #[serde(default)]
    exempted_cookies: Value,
    #[serde(default)]
    cookie_partition_key: Value,
}

#[derive(Deserialize)]
struct Frame {
    opcode: f64,
    #[serde(rename = "payloadData")]
    data: String,
}

/// A socket frame, an event stream message or a handshake.
#[derive(Deserialize)]
struct Any<T> {
    method: String,
    params: T,
}

struct Events(BufReader<File>);

impl Events {
    fn line<T: DeserializeOwned>(&mut self, offset: u64) -> anyhow::Result<T> {
        self.0.seek(SeekFrom::Start(offset))?;
        let mut line = Vec::new();
        self.0.read_until(b'\n', &mut line)?;
        Ok(serde_json::from_slice(&line)?)
    }

    fn at<T: DeserializeOwned>(&mut self, offset: u64) -> anyhow::Result<T> {
        #[derive(Deserialize)]
        struct Line<T> {
            params: T,
        }
        Ok(self.line::<Line<T>>(offset)?.params)
    }

    fn maybe<T: DeserializeOwned>(&mut self, offset: Option<u64>) -> anyhow::Result<Option<T>> {
        offset.map(|offset| self.at(offset)).transpose()
    }
}

/// A number as JavaScript writes it: without a fraction when it has none.
fn number(value: f64) -> Value {
    serde_json::from_str(&value.to_string()).unwrap_or(Value::Null)
}

/// Milliseconds from seconds, with DevTools' -1 for a time that is not known.
fn milliseconds(seconds: f64) -> f64 {
    if seconds == -1.0 {
        -1.0
    } else {
        seconds * 1000.0
    }
}

/// JavaScript's `new Date(milliseconds).toJSON()`.
fn date(milliseconds: f64) -> Value {
    let Ok(time) = format!("{:.0}", milliseconds.trunc()).parse::<i64>() else {
        return Value::Null;
    };
    let (days, rest) = (time.div_euclid(86_400_000), time.rem_euclid(86_400_000));
    // Days to a civil date, in years that begin on 1 March.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day = shifted.rem_euclid(146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let date = day - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year + era * 400 + i64::from(month <= 2);
    json!(format!(
        "{year:04}-{month:02}-{date:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3_600_000,
        rest / 60_000 % 60,
        rest / 1000 % 60,
        rest % 1000
    ))
}

/// The time of a cookie's `Expires`, in milliseconds.
fn cookie_time(text: &str) -> Option<f64> {
    const MONTHS: &str = "janfebmaraprmayjunjulaugsepoctnovdec";
    let mut parts = text
        .split([' ', '-', ','])
        .filter(|part| !part.is_empty())
        .skip_while(|part| part.parse::<i64>().is_err());
    let day: i64 = parts.next()?.parse().ok()?;
    let name = parts.next()?.get(..3)?.to_ascii_lowercase();
    let month = i64::try_from(MONTHS.find(&name)? / 3).ok()? + 1;
    let year: i64 = parts.next()?.parse().ok()?;
    let year = match year {
        0..=49 => year + 2000,
        50..=99 => year + 1900,
        _ => year,
    };
    let mut clock = parts.next()?.split(':').map(str::parse::<i64>);
    let mut field = || clock.next()?.ok();
    let seconds = field()? * 3600 + field()? * 60 + field()?;
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days = 365 * year + year.div_euclid(4) - year.div_euclid(100)
        + year.div_euclid(400)
        + (153 * month + 2) / 5
        + day
        - 719_469;
    (days * 86_400_000 + seconds * 1000)
        .to_string()
        .parse()
        .ok()
}

fn request_cookie(cookie: &Value) -> Value {
    let flag = |name: &str| cookie[name].as_bool().unwrap_or(false);
    let mut out = json!({"name": cookie["name"], "value": cookie["value"],
        "path": cookie["path"], "domain": cookie["domain"],
        "expires": cookie["expires"].as_f64().filter(|time| *time != 0.0)
            .map_or(Value::Null, |time| date(time * 1000.0)),
        "httpOnly": flag("httpOnly"), "secure": flag("secure")});
    for name in ["sameSite", "partitionKey"] {
        if !cookie[name].is_null() {
            out[name] = cookie[name].clone();
        }
    }
    out
}

/// One `Set-Cookie` line, as DevTools' `CookieParser` reads it.
fn response_cookie(line: &str, host: &str, at: f64, partition: &Value) -> Value {
    let mut parts = line.split(';');
    let first = parts.next().unwrap_or_default();
    let (name, value) = first.split_once('=').unwrap_or(("", first));
    let mut out = json!({"name": name.trim(), "value": value.trim(), "domain": host,
        "expires": null, "httpOnly": false, "secure": false});
    let (mut expires, mut max_age) = (None, None);
    for part in parts {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "domain" => out["domain"] = json!(value),
            "path" => out["path"] = json!(value),
            "samesite" => out["sameSite"] = json!(value),
            "httponly" => out["httpOnly"] = json!(true),
            "secure" => out["secure"] = json!(true),
            "partitioned" if !partition.is_null() => out["partitionKey"] = partition.clone(),
            "max-age" => max_age = value.parse::<f64>().ok(),
            "expires" => expires = cookie_time(value),
            _ => {}
        }
    }
    if let Some(time) = max_age.map(|age| at + 1000.0 * age).or(expires) {
        out["expires"] = date(time);
    }
    out
}

fn parameters(text: &str) -> Value {
    text.split('&')
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            json!({"name": name, "value": value})
        })
        .collect()
}

fn query(url: &str) -> Value {
    let query = url.split_once('?').map_or("", |(_, query)| query);
    match query.split('#').next().unwrap_or_default() {
        "" => json!([]),
        query => parameters(query),
    }
}

/// The fields of a form, or None for a body that is no form.
fn form(kind: &str, text: &str) -> Option<Value> {
    let mime = kind.split(';').next().unwrap_or_default().trim();
    if mime.eq_ignore_ascii_case("application/x-www-form-urlencoded") {
        return Some(parameters(text));
    }
    let boundary = kind
        .strip_prefix("multipart/form-data")?
        .split_once("boundary=")?
        .1
        .trim();
    let mut fields = Vec::new();
    for part in text.split(&format!("--{boundary}")) {
        let Some((head, value)) = part.split_once("\r\n\r\n") else {
            continue;
        };
        let Some(value) = value.strip_suffix("\r\n") else {
            continue;
        };
        let Some((_, rest)) = head.split_once(" name=\"") else {
            continue;
        };
        let Some((name, rest)) = rest.split_once('"') else {
            continue;
        };
        let lower = rest.to_ascii_lowercase();
        let file = lower.contains("filename=\"") || lower.contains("\r\ncontent-type:");
        fields.push(json!({"name": name, "value": if file { "(binary)" } else { value }}));
    }
    Some(Value::Array(fields))
}

/// DevTools' name of a protocol resource type.
fn type_name(kind: &str, mime: &str) -> String {
    match (mime, kind) {
        ("application/manifest+json", _) => "manifest".to_owned(),
        ("application/wasm", _) => "wasm".to_owned(),
        (_, "SignedExchange") => "signed-exchange".to_owned(),
        (_, "CSPViolationReport") => "csp-violation-report".to_owned(),
        (_, kind) => kind.to_ascii_lowercase(),
    }
}

fn http_version(text: Option<&str>, headers: &Headers, protocol: &str) -> String {
    let version = |word: &str| {
        let digits = word.strip_prefix("HTTP/")?;
        let (major, minor) = digits.split_once('.')?;
        let plain = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
        (plain(major) && plain(minor)).then(|| word.to_owned())
    };
    match text.filter(|text| !text.is_empty()) {
        Some(text) => text
            .lines()
            .next()
            .unwrap_or_default()
            .split(' ')
            .find_map(version)
            .unwrap_or_else(|| "HTTP/0.9".to_owned()),
        None => headers
            .joined("version")
            .or_else(|| headers.joined(":version"))
            .unwrap_or_else(|| {
                let protocol = protocol.to_ascii_lowercase();
                match protocol.as_str() {
                    "h2" => "http/2.0".to_owned(),
                    _ => match protocol.strip_prefix("http/2+") {
                        Some(rest) => format!("http/2.0+{rest}"),
                        None => protocol,
                    },
                }
            }),
    }
}

/// The state of one request in DevTools' `NetworkRequest`.
struct Model {
    sent: Sent,
    url: String,
    issued: f64,
    wall: f64,
    started: f64,
    received: f64,
    ended: f64,
    transfer: f64,
    kind: String,
    response: Response,
    timing: Option<Timing>,
    request_headers: Headers,
    request_text: Option<String>,
    response_headers: Headers,
    response_text: Option<String>,
    status: i64,
    status_text: String,
    request_extra: Option<RequestExtra>,
    response_extra: Option<ResponseExtra>,
    end: Option<End>,
}

impl Model {
    fn wall_time(&self, time: f64) -> f64 {
        let seconds = if self.wall == 0.0 {
            time
        } else {
            self.wall - self.issued + time
        };
        seconds * 1000.0
    }

    /// `responseReceived`: its times and head, as far as they are not raw yet.
    fn answer(&mut self, arrived: Arrived, from_memory: bool) {
        let response = arrived.response;
        self.received = arrived.timestamp;
        self.kind = arrived.r#type.unwrap_or_else(|| "Other".to_owned());
        if !response.url.is_empty() {
            self.url.clone_from(&response.url);
        }
        self.status = response.status;
        self.status_text.clone_from(&response.status_text);
        self.response_headers = response.headers.clone();
        self.response_text.clone_from(&response.headers_text);
        if response.encoded_data_length >= 0.0 {
            self.transfer = response.encoded_data_length;
        }
        if let Some(headers) = &response.request_headers {
            self.request_headers = headers.clone();
            self.request_text.clone_from(&response.request_headers_text);
        }
        if let Some(timing) = response.timing.clone().filter(|_| !from_memory) {
            self.started = timing.request_time;
            let headers = timing.request_time + timing.receive_headers_end / 1000.0;
            if self.received < 0.0 || self.received > headers {
                self.received = headers;
            }
            self.received = self.received.max(self.started);
            self.timing = Some(timing);
        }
        self.response = response;
    }

    /// The raw headers as they were on the wire.
    fn extra(&mut self, request: Option<RequestExtra>, response: Option<ResponseExtra>) {
        if let Some(extra) = &request {
            self.request_headers = extra.headers.clone();
            self.request_text = None;
            if let Some(timing) = &extra.connect_timing {
                self.started = timing.request_time;
            }
        }
        if let Some(extra) = &response {
            self.response_headers = extra.headers.clone();
            if let Some(text) = extra.headers_text.as_ref().filter(|text| !text.is_empty()) {
                self.response_text = Some(text.clone());
                if self.request_text.as_ref().is_none_or(String::is_empty) {
                    self.request_text = Some(self.request_head());
                }
                let status = text.split('\r').next().unwrap_or_default();
                self.status_text = status.splitn(3, ' ').nth(2).unwrap_or_default().to_owned();
            }
            if extra.status_code != 0 {
                self.status = extra.status_code;
            }
        }
        self.request_extra = request;
        self.response_extra = response;
    }

    fn request_head(&self) -> String {
        let address = self.url.split_once("://").map_or("", |(_, rest)| rest);
        let path = address.find(['/', '?']).and_then(|at| address.get(at..));
        let path = path.unwrap_or("/").split('#').next().unwrap_or_default();
        let mut head = format!("{} {path} HTTP/1.1\r\n", self.sent.request.method);
        for (name, value) in &self.request_headers.0 {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head
    }

    fn end_at(&mut self, time: f64) {
        if self
            .timing
            .as_ref()
            .is_some_and(|timing| timing.request_time != 0.0)
        {
            self.ended = time.max(self.received);
        } else {
            self.ended = time;
            if self.received > time {
                self.received = time;
            }
        }
    }

    /// `Log.ts` `#buildTimings`, and the total time of the entry.
    fn timings(&self) -> (Value, f64) {
        let queued = if self.issued < self.started {
            milliseconds(self.started - self.issued)
        } else {
            -1.0
        };
        let mut blocked = queued;
        let (mut dns, mut ssl, mut connect, mut send) = (-1.0, -1.0, -1.0, 0.0);
        let mut out = Object::new();
        let mut highest: f64 = 0.0;
        let total = |parts: [f64; 6]| parts.into_iter().map(|part| part.max(0.0)).sum::<f64>();
        if let Some(timing) = &self.timing {
            let least = |times: &[f64]| {
                times
                    .iter()
                    .copied()
                    .filter(|time| *time >= 0.0)
                    .fold(f64::INFINITY, f64::min)
            };
            let start = least(&[timing.dns_start, timing.connect_start, timing.send_start]);
            if start.is_finite() {
                blocked += start;
            }
            if timing.proxy_end != -1.0 {
                let proxy = timing.proxy_end - timing.proxy_start;
                out.insert("_blocked_proxy".to_owned(), number(proxy));
                if proxy > blocked {
                    blocked = proxy;
                }
            }
            let dns_end = if timing.dns_end >= 0.0 {
                timing.dns_end
            } else {
                -1.0
            };
            dns = dns_end - if timing.dns_end >= 0.0 { start } else { 0.0 };
            let ssl_end = if timing.ssl_end > 0.0 {
                timing.ssl_end
            } else {
                -1.0
            };
            ssl = ssl_end
                - if timing.ssl_end > 0.0 {
                    timing.ssl_start
                } else {
                    0.0
                };
            let connect_end = timing.connect_end.max(-1.0);
            connect = connect_end
                - if timing.connect_end >= 0.0 {
                    least(&[dns_end, start])
                } else {
                    0.0
                };
            let send_end = timing.send_end.max(0.0);
            if timing.send_end >= 0.0 {
                send = (send_end - connect_end.max(dns_end).max(start)).max(0.0);
            }
            highest = send_end
                .max(connect_end)
                .max(ssl_end)
                .max(dns_end)
                .max(start)
                .max(0.0);
            for name in [
                "workerStart",
                "workerReady",
                "workerFetchStart",
                "workerRespondWithSettled",
                "workerRouterEvaluationStart",
                "workerCacheLookupStart",
            ] {
                if let Some(value) = timing.rest.get(name) {
                    out.insert(format!("_{name}"), value.clone());
                }
            }
        } else if self.received == -1.0 {
            // Nothing is known after the block, so all the time is attributed to it.
            blocked = milliseconds(self.ended - self.issued);
        }
        let (mut wait, mut receive) = (0.0, 0.0);
        if self.timing.is_some() || self.received != -1.0 {
            let base = self
                .timing
                .as_ref()
                .map_or(self.started, |timing| timing.request_time);
            let received = milliseconds(self.received - base);
            wait = received - highest;
            receive = (milliseconds(self.ended - base) - received).max(0.0);
        }
        for (name, value) in [
            ("blocked", blocked),
            ("dns", dns),
            ("ssl", ssl),
            ("connect", connect),
            ("send", send),
            ("wait", wait),
            ("receive", receive),
            ("_blocked_queueing", queued),
        ] {
            out.insert(name.to_owned(), number(value));
        }
        let time = total([blocked, dns, connect, send, wait, receive]);
        (Value::Object(out), time)
    }
}

/// How a body can be written.
enum Shape {
    Text,
    Binary,
}

/// Whether a file is text in the sense of `Writer.ts`: UTF-8 without characters
/// that DevTools writes in base64 (those beyond U+FFFF and the noncharacters).
fn shape(path: &Path) -> anyhow::Result<Shape> {
    let mut file = File::open(path)?;
    let mut block = vec![0; 65_536];
    let mut held = 0;
    loop {
        let read = file.read(block.get_mut(held..).unwrap_or_default())?;
        let filled = block.get(..held + read).unwrap_or_default();
        let (text, rest) = match std::str::from_utf8(filled) {
            Ok(text) => (text, 0),
            Err(error) if error.error_len().is_none() && read > 0 => {
                let valid = filled.get(..error.valid_up_to()).unwrap_or_default();
                let rest = filled.len() - valid.len();
                (std::str::from_utf8(valid)?, rest)
            }
            Err(_) => return Ok(Shape::Binary),
        };
        let encoded = |c: char| c > '\u{fffd}' || ('\u{fdd0}'..='\u{fdef}').contains(&c);
        if text.contains(encoded) {
            return Ok(Shape::Binary);
        }
        if read == 0 {
            return Ok(Shape::Text);
        }
        let end = held + read;
        block.copy_within(end - rest..end, 0);
        held = rest;
    }
}

/// Copies a file into a JSON string, whose quotes the caller writes.
fn write_text(path: &Path, out: &mut impl Write) -> anyhow::Result<()> {
    let mut file = File::open(path)?;
    let mut block = vec![0; 65_536];
    let mut held = 0;
    loop {
        let read = file.read(block.get_mut(held..).unwrap_or_default())?;
        if read == 0 {
            return Ok(());
        }
        let end = held + read;
        let filled = block.get(..end).unwrap_or_default();
        let valid = match std::str::from_utf8(filled) {
            Ok(text) => text.len(),
            Err(error) => error.valid_up_to(),
        };
        let text = std::str::from_utf8(filled.get(..valid).unwrap_or_default())?;
        let quoted = serde_json::to_string(text)?;
        let inner = quoted
            .strip_prefix('"')
            .and_then(|text| text.strip_suffix('"'));
        out.write_all(inner.unwrap_or_default().as_bytes())?;
        block.copy_within(valid..end, 0);
        held = end - valid;
    }
}

fn write_base64(path: &Path, out: &mut impl Write) -> anyhow::Result<()> {
    let mut encoder = base64::write::EncoderWriter::new(out, &STANDARD);
    std::io::copy(&mut File::open(path)?, &mut encoder)?;
    encoder.finish()?;
    Ok(())
}

/// Writes an object without its closing brace, for a field that is streamed.
fn write_open(object: &Object, out: &mut impl Write) -> anyhow::Result<()> {
    let text = serde_json::to_string(object)?;
    out.write_all(text.strip_suffix('}').unwrap_or_default().as_bytes())?;
    Ok(())
}

/// Whether Chrome returns a body of this type as text.
fn textual(mime: &str, charset: &str) -> bool {
    let kinds = ["json", "javascript", "ecmascript", "xml"];
    !charset.is_empty()
        || mime.is_empty()
        || mime.starts_with("text/")
        || kinds.iter().any(|kind| mime.contains(kind))
}

fn insert(object: &mut Object, name: &str, value: &Value) {
    let empty =
        value.is_null() || value == &json!(false) || value.as_array().is_some_and(Vec::is_empty);
    if !empty {
        object.insert(name.to_owned(), value.clone());
    }
}

struct Written {
    body: bool,
    pending: bool,
}

impl Capture {
    pub(super) fn export(&self, directory: &Path) -> anyhow::Result<Value> {
        std::fs::create_dir_all(directory)?;
        let har_path = directory.join("capture.har");
        let events_path = directory.join("events.ndjson");
        if har_path.try_exists()? || events_path.try_exists()? {
            anyhow::bail!("{} already holds a capture", directory.display());
        }
        // Both are created with mode 0600 and appear only once they are whole.
        let mut har = BufWriter::new(tempfile::NamedTempFile::new_in(directory)?);
        let mut copy = tempfile::NamedTempFile::new_in(directory)?;
        let source = self.dir.path().join("events.ndjson");
        std::io::copy(&mut File::open(&source)?, &mut copy)?;
        let mut events = Events(BufReader::new(File::open(&source)?));

        let mut order: Vec<(usize, usize, f64)> = Vec::new();
        for (index, chain) in self.chains.iter().enumerate() {
            for (position, hop) in chain.hops.iter().enumerate() {
                order.push((index, position, hop.issued));
            }
        }
        // DevTools sorts its entries by issue time, which is startedDateTime.
        order.sort_by(|one, other| one.2.total_cmp(&other.2));

        let engine = self.agent.split("AppleWebKit/").nth(1);
        let engine = engine
            .and_then(|rest| rest.split(' ').next())
            .unwrap_or("n/a");
        let creator = json!({"name": "WebInspector", "version": engine,
            "comment": "written by kwin-mcp network_stop"});
        write!(
            har,
            "{{\"log\":{{\"version\":\"1.2\",\"creator\":{creator},\"entries\":["
        )?;
        let mut pages = BTreeMap::new();
        let mut numbers = BTreeMap::new();
        let (mut bodies, mut pending) = (0_usize, Vec::new());
        for (number, (index, position, _)) in order.iter().enumerate() {
            let Some(chain) = self.chains.get(*index) else {
                continue;
            };
            let Some(hop) = chain.hops.get(*position) else {
                continue;
            };
            let model = model(&mut events, chain, *position, hop)?;
            if let Some(page) = hop.page
                && self
                    .pages
                    .get(page)
                    .is_some_and(|load| load.main == (*index, *position))
            {
                let wall = model.wall_time(model.started);
                pages.insert(page, (model.started, wall));
            }
            if number > 0 {
                har.write_all(b",")?;
            }
            let written = self.entry(&mut events, &mut har, (*index, *position), &model)?;
            bodies += usize::from(written.body);
            if written.pending {
                pending.push(json!({"entry": number, "url": plain_url(&hop.url)}));
            }
            numbers.insert((*index, *position), number);
        }
        har.write_all(b"],\"pages\":")?;
        let pages: Vec<Value> = pages
            .iter()
            .filter_map(|(page, (start, wall))| self.page(*page, *start, *wall))
            .collect();
        serde_json::to_writer(&mut har, &pages)?;
        har.write_all(b",\"_certificates\":")?;
        serde_json::to_writer(&mut har, &self.certificates)?;
        har.write_all(b"}}\n")?;
        let har = har.into_inner().map_err(|error| error.into_error())?;
        let har = har.persist_noclobber(&har_path)?;
        let copy = match copy.persist_noclobber(&events_path) {
            Ok(copy) => copy,
            Err(error) => {
                // Only a pair is a capture, and this half was just written here.
                std::fs::remove_file(&har_path)?;
                return Err(error.into());
            }
        };
        Ok(json!({
            "har_path": har_path, "har_bytes": har.metadata()?.len(),
            "events_path": events_path, "events_bytes": copy.metadata()?.len(),
            "entry_count": order.len(), "response_bodies_saved": bodies,
            "pending_count": pending.len(), "pending": pending,
            "missing": self.missing(&numbers),
        }))
    }

    /// `Log.ts` `#convertPage`. `start` is its first request's, `wall` the same as a date.
    fn page(&self, page: usize, start: f64, wall: f64) -> Option<Value> {
        let load = self.pages.get(page)?;
        let main = self.chains.get(load.main.0)?.hops.get(load.main.1)?;
        let since =
            |time: Option<f64>| time.map_or(Value::Null, |time| number(milliseconds(time - start)));
        Some(json!({
            "id": format!("page_{}", page + 1),
            "title": main.url,
            "startedDateTime": date(wall),
            "pageTimings": {"onContentLoad": since(load.content_load), "onLoad": since(load.load)},
        }))
    }

    /// The gaps, with the requests that share a part and an error together.
    fn missing(&self, numbers: &BTreeMap<(usize, usize), usize>) -> Value {
        let mut groups: BTreeMap<(&str, &str), Vec<Value>> = BTreeMap::new();
        for Gap {
            request,
            subject,
            part,
            error,
        } in &self.gaps
        {
            let named = request.and_then(|(index, position)| {
                let hop = self.chains.get(index)?.hops.get(position)?;
                let entry = numbers.get(&(index, position));
                Some(json!({"entry": entry, "url": plain_url(&hop.url)}))
            });
            groups
                .entry((part, error))
                .or_default()
                .push(named.unwrap_or_else(|| json!(subject)));
        }
        groups
            .into_iter()
            .map(|((part, error), of)| json!({"part": part, "error": error, "of": of}))
            .collect()
    }

    fn entry(
        &self,
        events: &mut Events,
        out: &mut impl Write,
        at: (usize, usize),
        model: &Model,
    ) -> anyhow::Result<Written> {
        let Some(chain) = self.chains.get(at.0) else {
            anyhow::bail!("a request has no record");
        };
        let Some(hop) = chain.hops.get(at.1) else {
            anyhow::bail!("a request has no record");
        };
        let last = at.1 + 1 == chain.hops.len();
        let mut entry = head(chain, hop, model);
        let gaps = self.gaps.iter().filter(|gap| gap.request == Some(at));
        let missing: Vec<Value> = gaps
            .clone()
            .map(|gap| json!({"part": gap.part, "error": gap.error}))
            .collect();
        insert(&mut entry, "_missing", &json!(missing));
        if let Some(offset) = chain.early_hints.filter(|_| last) {
            #[derive(Deserialize)]
            struct Hints {
                headers: Headers,
            }
            let hints: Hints = events.at(offset)?;
            entry.insert("_earlyHintsHeaders".to_owned(), hints.headers.json());
        }
        let posted = request_path(self.dir.path(), at.0, at.1);
        let request = request(model, hop.posted.then_some(posted.as_path()))?;
        entry.insert("request".to_owned(), request);
        write_open(&entry, out)?;

        let (response, mut content) = response(hop, model);
        for gap in gaps.filter(|gap| gap.part == "response body") {
            content.insert("comment".to_owned(), json!(gap.error));
        }
        out.write_all(b",\"response\":")?;
        write_open(&response, out)?;
        out.write_all(b",\"content\":")?;
        let saved = match &chain.body {
            Body::Saved { whole } if last => Some(*whole),
            Body::Saved { .. }
            | Body::None
            | Body::Asked
            | Body::Streaming
            | Body::Refused(_)
            | Body::Reading => None,
        };
        let failed = model
            .end
            .as_ref()
            .is_some_and(|end| end.error_text.is_some());
        if let Some(whole) = saved {
            if !whole || failed {
                let comment = format!("incomplete: the {} bytes that arrived", chain.written);
                content.insert("comment".to_owned(), json!(comment));
            }
            let path = response_path(self.dir.path(), at.0);
            super::private_file(&path)?;
            let mime = &model.response.mime_type;
            let text =
                textual(mime, &model.response.charset) && matches!(shape(&path)?, Shape::Text);
            if !text {
                content.insert("encoding".to_owned(), json!("base64"));
            }
            write_open(&content, out)?;
            out.write_all(b",\"text\":\"")?;
            if text {
                write_text(&path, out)?;
            } else {
                write_base64(&path, out)?;
            }
            out.write_all(b"\"}}")?;
        } else {
            serde_json::to_writer(&mut *out, &content)?;
            out.write_all(b"}")?;
        }
        messages(events, out, chain, hop, model)?;
        out.write_all(b"}")?;
        Ok(Written {
            body: saved == Some(true) && !failed,
            pending: hop.end.is_none(),
        })
    }
}

/// Replays the events of one hop in the order DevTools handles them.
fn model(events: &mut Events, chain: &Chain, position: usize, hop: &Hop) -> anyhow::Result<Model> {
    let mut sent: Sent = events.at(hop.request)?;
    // DevTools gives every hop of a redirect chain the first one's initiator.
    if position > 0
        && let Some(first) = chain.hops.first()
    {
        sent.initiator = events.at::<Sent>(first.request)?.initiator;
    }
    let kind = match chain.kind {
        Kind::Http => sent.r#type.clone().unwrap_or_else(|| "Other".to_owned()),
        Kind::WebSocket => "WebSocket".to_owned(),
        Kind::WebTransport => "WebTransport".to_owned(),
    };
    let mut model = Model {
        url: hop.url.clone(),
        issued: hop.issued,
        wall: sent.wall_time,
        started: hop.issued,
        received: -1.0,
        ended: -1.0,
        transfer: 0.0,
        kind,
        response: Response::default(),
        timing: None,
        request_headers: sent.request.headers.clone(),
        request_text: None,
        response_headers: Headers::default(),
        response_text: None,
        status: 0,
        status_text: String::new(),
        request_extra: None,
        response_extra: None,
        end: None,
        sent,
    };
    let redirected = position + 1 < chain.hops.len();
    if chain.kind != Kind::Http {
        handshake(events, hop, &mut model)?;
    } else if let Some(offset) = hop.response {
        let arrived = if redirected {
            let next: Sent = events.at(offset)?;
            Arrived {
                timestamp: next.timestamp,
                r#type: next.r#type,
                response: next.redirect_response.unwrap_or_default(),
            }
        } else {
            events.at(offset)?
        };
        model.answer(arrived, hop.from_memory);
    }
    // A request without a response can have raw headers too, and gets them.
    if chain.has_extra.get(position).copied().unwrap_or(true) {
        let request = chain.request_extra.get(position).copied().flatten();
        let response = chain.response_extra.get(position).copied().flatten();
        let (request, response) = (events.maybe(request)?, events.maybe(response)?);
        model.extra(request, response);
    }
    model.transfer += hop.encoded;
    if let Some(time) = hop.last_data {
        model.end_at(time);
    }
    if let Some(offset) = hop.end {
        let end: End = events.at(offset)?;
        model.end_at(end.timestamp);
        if !redirected {
            if let Some(length) = end.encoded_data_length.filter(|length| *length >= 0.0) {
                model.transfer = length;
            }
            if let Some(kind) = &end.r#type {
                model.kind.clone_from(kind);
            }
            model.end = Some(end);
        }
    }
    Ok(model)
}

/// The two halves of a WebSocket's handshake, and the time of its last frame.
fn handshake(events: &mut Events, hop: &Hop, model: &mut Model) -> anyhow::Result<()> {
    for offset in &hop.messages {
        let event: Any<Value> = events.line(*offset)?;
        match event.method.as_str() {
            // Both are read from their line again: a `Value` sorts the headers.
            "Network.webSocketWillSendHandshakeRequest" => {
                let sent: Sent = events.at(*offset)?;
                model.wall = sent.wall_time;
                model.issued = sent.timestamp;
                model.started = sent.timestamp;
                "GET".clone_into(&mut model.sent.request.method);
                model.request_headers = sent.request.headers;
            }
            "Network.webSocketHandshakeResponseReceived" => {
                let arrived: Arrived = events.at(*offset)?;
                let response = arrived.response;
                model.received = arrived.timestamp;
                model.status = response.status;
                model.status_text.clone_from(&response.status_text);
                model.response_headers = response.headers.clone();
                model.response_text.clone_from(&response.headers_text);
                if let Some(headers) = &response.request_headers {
                    model.request_headers = headers.clone();
                }
                model
                    .request_text
                    .clone_from(&response.request_headers_text);
                model.response = response;
                model.response.protocol = Some("websocket".to_owned());
            }
            "Network.webTransportConnectionEstablished" => {
                model.received = event.params["timestamp"].as_f64().unwrap_or(-1.0);
                model.ended = model.received + 0.001;
            }
            _ => {
                if let Some(time) = event.params["timestamp"].as_f64() {
                    model.received = time;
                }
            }
        }
    }
    Ok(())
}

/// The fields of an entry beside its request and response.
fn head(chain: &Chain, hop: &Hop, model: &Model) -> Object {
    let (timings, time) = model.timings();
    let mut initiator = Object::new();
    for name in ["type", "url", "requestId", "lineNumber", "stack"] {
        let value = &model.sent.initiator[name];
        if !value.is_null() {
            initiator.insert(name.to_owned(), value.clone());
        }
    }
    let initial = &model.sent.request.initial_priority;
    let response = &model.response;
    let mut entry = Object::new();
    let mut put = |name: &str, value: Value| entry.insert(name.to_owned(), value);
    put("_initialPriority", initial.clone());
    put(
        "_priority",
        hop.priority
            .as_ref()
            .map_or(initial.clone(), |priority| json!(priority)),
    );
    put(
        "_initiator",
        if initiator.is_empty() {
            Value::Null
        } else {
            Value::Object(initiator)
        },
    );
    put(
        "_resourceType",
        json!(type_name(&model.kind, &response.mime_type)),
    );
    put("cache", json!({}));
    put("startedDateTime", date(model.wall_time(model.issued)));
    put("time", number(time));
    put("timings", timings);
    put(
        "serverIPAddress",
        json!(response.remote_address.as_deref().unwrap_or_default()),
    );
    if response.remote_address.is_some() {
        put(
            "connection",
            json!(response.remote_port.unwrap_or(-1).to_string()),
        );
    }
    if model.transfer == 0.0 && (hop.from_memory || response.from_disk_cache) {
        put(
            "_fromCache",
            json!(if hop.from_memory { "memory" } else { "disk" }),
        );
    }
    let connection = response.connection_id.as_f64().unwrap_or(0.0);
    if connection != 0.0 {
        put("_connectionId", json!(connection.to_string()));
    }
    if let Some(page) = hop.page {
        put("pageref", json!(format!("page_{}", page + 1)));
    }

    // What the protocol says and DevTools' export leaves out.
    put("_requestId", json!(chain.id));
    put(
        "_target",
        json!({"id": chain.target, "type": chain.target_kind}),
    );
    insert(&mut entry, "_securityState", &response.security_state);
    insert(&mut entry, "_securityDetails", &response.security_details);
    insert(
        &mut entry,
        "_alternateProtocolUsage",
        &response.alternate_protocol_usage,
    );
    insert(
        &mut entry,
        "_fromPrefetchCache",
        &json!(response.from_prefetch_cache),
    );
    insert(
        &mut entry,
        "_fromEarlyHints",
        &json!(response.from_early_hints),
    );
    if let Some(end) = &model.end {
        insert(&mut entry, "_canceled", &json!(end.canceled));
        insert(&mut entry, "_blockedReason", &end.blocked_reason);
        insert(&mut entry, "_corsErrorStatus", &end.cors_error_status);
    }
    if let Some(extra) = &model.request_extra {
        let blocked: Vec<Value> = extra
            .associated_cookies
            .iter()
            .filter(|known| !known.blocked_reasons.is_empty())
            .map(|known| json!({"cookie": known.cookie, "blockedReasons": known.blocked_reasons}))
            .collect();
        insert(&mut entry, "_blockedRequestCookies", &json!(blocked));
    }
    if let Some(extra) = &model.response_extra {
        insert(
            &mut entry,
            "_blockedResponseCookies",
            &extra.blocked_cookies,
        );
        insert(
            &mut entry,
            "_exemptedResponseCookies",
            &extra.exempted_cookies,
        );
    }
    entry
}

/// `Log.ts` `#buildRequest`. `posted` is the file of the request body.
fn request(model: &Model, posted: Option<&Path>) -> anyhow::Result<Value> {
    let headers = &model.request_headers;
    let text = model
        .request_text
        .as_deref()
        .filter(|text| !text.is_empty());
    let cookies: Vec<Value> = model
        .request_extra
        .iter()
        .flat_map(|extra| &extra.associated_cookies)
        .filter(|known| known.blocked_reasons.is_empty())
        .map(|known| request_cookie(&known.cookie))
        .collect();
    let mut out = json!({
        "method": model.sent.request.method,
        "url": model.url.split('#').next(),
        "httpVersion": http_version(
            text,
            headers,
            model.response.protocol.as_deref().unwrap_or_default(),
        ),
        "headers": headers.json(),
        "queryString": query(&model.url),
        "cookies": cookies,
        "headersSize": text.map_or(json!(-1), |text| json!(text.encode_utf16().count())),
        "bodySize": 0,
    });
    let bytes = posted.map(std::fs::read).transpose()?;
    let post = match (&model.sent.request.post_data, &bytes) {
        (Some(text), _) => text.clone(),
        (None, Some(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        (None, None) => String::new(),
    };
    if !post.is_empty() {
        let kind = headers.joined("content-type").unwrap_or_default();
        out["bodySize"] = json!(bytes.as_ref().map_or(post.len(), Vec::len));
        out["postData"] = json!({"mimeType": kind, "text": post});
        if let Some(fields) = form(&kind, &post) {
            out["postData"]["params"] = fields;
        }
        // The text of a binary body is garbled, in DevTools' export as well.
        if let Some(bytes) = bytes.filter(|bytes| bytes.as_slice() != post.as_bytes()) {
            out["postData"]["_base64"] = json!(STANDARD.encode(bytes));
        }
    }
    Ok(out)
}

/// `Log.ts` `#buildResponse` and `#buildContent`, apart from the body.
fn response(hop: &Hop, model: &Model) -> (Object, Object) {
    let headers = &model.response_headers;
    let response = &model.response;
    let text = model
        .response_text
        .as_deref()
        .filter(|text| !text.is_empty());
    let cached = model.transfer == 0.0 && (hop.from_memory || response.from_disk_cache);
    let head = text.map(|text| float(text.encode_utf16().count()));
    let size = if cached || model.status == 304 {
        0.0
    } else {
        head.map_or(-1.0, |head| model.transfer - head)
    };
    let host = origin(&model.url).unwrap_or_default();
    let host = host.split_once("://").map_or("", |(_, host)| host);
    let host = host.rsplit_once(':').map_or(host, |(host, _)| host);
    let partition = model
        .response_extra
        .as_ref()
        .map_or(Value::Null, |extra| extra.cookie_partition_key.clone());
    let at = model.wall_time(model.started);
    let cookies: Vec<Value> = headers
        .all("set-cookie")
        .into_iter()
        .map(|line| response_cookie(line, host, at, &partition))
        .collect();
    let mut out = Object::new();
    let mut put = |name: &str, value: Value| out.insert(name.to_owned(), value);
    put("status", json!(model.status));
    put("statusText", json!(model.status_text));
    put(
        "httpVersion",
        json!(http_version(
            text,
            headers,
            response.protocol.as_deref().unwrap_or_default()
        )),
    );
    put("headers", headers.json());
    put("cookies", json!(cookies));
    put(
        "redirectURL",
        json!(headers.joined("location").unwrap_or_default()),
    );
    put("headersSize", number(head.unwrap_or(-1.0)));
    put("bodySize", number(size));
    put("_transferSize", number(model.transfer));
    let error = model.end.as_ref().and_then(|end| end.error_text.as_ref());
    put("_error", json!(error));
    put(
        "_fetchedViaServiceWorker",
        json!(response.from_service_worker),
    );
    let router = &response.service_worker_router_info;
    for (name, value) in [
        (
            "_responseCacheStorageCacheName",
            &response.cache_storage_cache_name,
        ),
        (
            "_serviceWorkerResponseSource",
            &response.service_worker_response_source,
        ),
        (
            "_serviceWorkerRouterRuleIdMatched",
            &router["ruleIdMatched"],
        ),
        (
            "_serviceWorkerRouterMatchedSourceType",
            &router["matchedSourceType"],
        ),
        (
            "_serviceWorkerRouterActualSourceType",
            &router["actualSourceType"],
        ),
    ] {
        insert(&mut out, name, value);
    }
    let mut content = Object::new();
    content.insert("size".to_owned(), number(hop.size));
    let mime = Some(response.mime_type.as_str()).filter(|mime| !mime.is_empty());
    content.insert("mimeType".to_owned(), json!(mime.unwrap_or("x-unknown")));
    if !cached && ![304, 206].contains(&model.status) && head.is_some() {
        content.insert("compression".to_owned(), number(hop.size - size));
    }
    (out, content)
}

/// Socket frames and event stream messages, one at a time.
fn messages(
    events: &mut Events,
    out: &mut impl Write,
    chain: &Chain,
    hop: &Hop,
    model: &Model,
) -> anyhow::Result<()> {
    let socket = chain.kind == Kind::WebSocket;
    let mut first = true;
    for offset in &hop.messages {
        let mut event: Any<Value> = events.line(*offset)?;
        let time = event.params["timestamp"].as_f64().unwrap_or(-1.0);
        let time = number(model.wall_time(time) / 1000.0);
        let message = match event.method.as_str() {
            "Network.webSocketFrameSent" | "Network.webSocketFrameReceived" => {
                let frame: Frame = serde_json::from_value(event.params["response"].take())?;
                let sent = event.method.ends_with("Sent");
                json!({"type": if sent { "send" } else { "receive" }, "time": time,
                    "opcode": number(frame.opcode), "data": frame.data})
            }
            "Network.webSocketFrameError" => json!({"type": "error", "time": time,
                "opcode": -1, "data": event.params["errorMessage"]}),
            "Network.eventSourceMessageReceived" => json!({"time": time,
                "eventName": event.params["eventName"], "eventId": event.params["eventId"],
                "data": event.params["data"]}),
            _ => continue,
        };
        if first {
            let name = if socket {
                "_webSocketMessages"
            } else {
                "_eventSourceMessages"
            };
            write!(out, ",\"{name}\":[{message}")?;
        } else {
            write!(out, ",{message}")?;
        }
        first = false;
    }
    if !first {
        out.write_all(b"]")?;
    } else if socket {
        out.write_all(b",\"_webSocketMessages\":[]")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{cookie_time, date, form, number, plain_url, response_cookie};
    use serde_json::{Value, json};

    #[test]
    fn times_are_written_as_javascript_writes_them() {
        assert_eq!(date(-1000.0), "1969-12-31T23:59:59.000Z");
        assert_eq!(date(951_782_400_123.9), "2000-02-29T00:00:00.123Z");
        assert_eq!(
            cookie_time("Wed, 21 Oct 2015 07:28:00 GMT").map(date),
            Some(json!("2015-10-21T07:28:00.000Z"))
        );
        assert_eq!(
            cookie_time("Sunday, 06-Nov-94 08:49:37 GMT").map(date),
            Some(json!("1994-11-06T08:49:37.000Z"))
        );
        assert_eq!(number(2.0).to_string(), "2");
        assert_eq!(number(0.25).to_string(), "0.25");
    }

    #[test]
    fn a_named_address_carries_no_secret() {
        assert_eq!(
            plain_url("https://me:word@host.example:8443/a/b?token=1#part"),
            "https://host.example:8443/a/b"
        );
        assert_eq!(
            plain_url("data:text/plain;base64,c2VjcmV0"),
            "data:text/plain;base64"
        );
    }

    #[test]
    fn cookies_and_forms_are_read_as_devtools_reads_them() {
        let cookie = response_cookie(
            "id=a=b; Path=/; Max-Age=60; HttpOnly; SameSite=Lax",
            "host.example",
            0.0,
            &Value::Null,
        );
        assert_eq!(
            cookie,
            json!({"name": "id", "value": "a=b", "path": "/", "domain": "host.example",
                "expires": "1970-01-01T00:01:00.000Z", "httpOnly": true, "secure": false,
                "sameSite": "Lax"})
        );
        let body = "--b\r\nContent-Disposition: form-data; name=\"one\"\r\n\r\n1\r\n--b\r\nContent-Disposition: form-data; name=\"two\"; filename=\"f\"\r\nContent-Type: image/png\r\n\r\nx\r\n--b--\r\n";
        assert_eq!(
            form("multipart/form-data; boundary=b", body),
            Some(json!([{"name": "one", "value": "1"}, {"name": "two", "value": "(binary)"}]))
        );
    }
}
