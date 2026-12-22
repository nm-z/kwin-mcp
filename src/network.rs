//! `network_start` and `network_stop` (#1026): everything Chrome reports about
//! network activity between the two calls, in every target of the browser.
//!
//! The recording has a DevTools connection of its own. A task moves messages
//! between the socket and one thread, and that thread owns the recording: it
//! appends each event to `events.ndjson` as it arrives and each piece of a body
//! to the body's own file, and keeps in memory only where each request's events
//! are. The files live in a private directory of the session's disk twin until
//! `network_stop` writes them out (`network/har.rs`).
//!
//! A response body is streamed (`Network.streamResourceContent`) from its first
//! byte, so Chrome's buffer and a navigation do not matter to it. A response
//! that ends before the stream is granted is read whole with
//! `Network.getResponseBody` as soon as it ends. Whatever Chrome does not give
//! becomes a [`Gap`], which the result of `network_stop` names.
//!
//! `Network.configureDurableMessages` is left alone on purpose: it turns off the
//! renderer's own buffer, which has the beginning of each stream and the only
//! copy of a body that comes from a `data:` or `blob:` URL or a service worker.
use async_tungstenite::tungstenite::{Message, Utf8Bytes, protocol::WebSocketConfig};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

mod har;

/// Chrome's buffers for bodies that cannot be streamed, in bytes. They are
/// memory of the browser, and a body leaves them soon after its request ends.
const BODY_BUFFER: i32 = 512 * 1024 * 1024;
/// The longest request body Chrome puts in an event: any.
const POST_BUFFER: i32 = i32::MAX;
/// How long Chrome may leave every awaited answer out before what it still
/// owes is given up and named.
const ANSWER_WAIT: Duration = Duration::from_secs(10);
const TICK: Duration = Duration::from_millis(200);
/// Messages waiting for the disk, and their size in KiB. A full queue holds the
/// socket back.
const QUEUE: usize = 64;
const QUEUE_KIB: u32 = 16 * 1024;
/// From this size on a message is a whole body.
const WHOLE_KIB: u32 = 1024;
/// Releases a target Chrome holds, and does nothing to any other. A session
/// answers it in the order of its events, so its answer marks the stop.
const RELEASE: &str = "Runtime.runIfWaitingForDebugger";

#[derive(Deserialize, schemars::JsonSchema)]
pub struct NetworkStartParams {
    /// Reload the active tab once the recording runs, so its document is the tab's first entry.
    #[serde(default)]
    pub reload: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct NetworkStopParams {
    /// Absolute host directory for capture.har and events.ndjson. Existing files are never overwritten.
    pub destination: PathBuf,
}

/// Something Chrome did not provide.
struct Gap {
    /// The request, as chain and hop, or None for a whole target or the browser.
    request: Option<(usize, usize)>,
    /// What it concerns when there is no request.
    subject: String,
    part: &'static str,
    error: String,
}

/// A target's session on the recording's connection.
struct Session {
    target: String,
    kind: String,
    url: String,
    /// The page load its new requests belong to.
    page: Option<usize>,
    /// The stop has passed this session: its later events are not recorded.
    closed: bool,
}

impl Session {
    fn name(&self) -> String {
        format!("{} {}", self.kind, har::plain_url(&self.url))
    }
}

/// One document load of a tab, as DevTools groups requests by it.
struct PageLoad {
    /// Its first request, as chain and hop.
    main: (usize, usize),
    content_load: Option<f64>,
    load: Option<f64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Http,
    WebSocket,
    WebTransport,
}

/// One request: a redirect chain has one hop for each address. Offsets are
/// those of lines in events.ndjson.
struct Hop {
    request: u64,
    /// The event with the response: `responseReceived`, or for a redirect the
    /// next hop's `requestWillBeSent`.
    response: Option<u64>,
    end: Option<u64>,
    /// Handshakes, WebSocket frames, event stream messages.
    messages: Vec<u64>,
    url: String,
    loader: String,
    issued: f64,
    priority: Option<String>,
    size: f64,
    encoded: f64,
    last_data: Option<f64>,
    from_memory: bool,
    page: Option<usize>,
    /// Whether its request body has a file.
    posted: bool,
}

#[derive(PartialEq)]
enum Body {
    /// No response, or one Chrome keeps no body of.
    None,
    /// The stream was asked for and not answered yet.
    Asked,
    Streaming,
    Refused(String),
    /// `Network.getResponseBody` was asked after the end.
    Reading,
    /// The file holds the body, or with `whole` false what arrived of it.
    Saved {
        whole: bool,
    },
}

/// The requests that share one request ID.
struct Chain {
    id: String,
    kind: Kind,
    /// The session whose events describe the request now.
    session: String,
    /// The target that made it.
    target: String,
    target_kind: String,
    hops: Vec<Hop>,
    /// DevTools' pairing of the raw headers with the hops: each response says
    /// whether it has them, and they can come before or after it.
    has_extra: Vec<bool>,
    request_extra: Vec<Option<u64>>,
    response_extra: Vec<Option<u64>>,
    early_hints: Option<u64>,
    body: Body,
    written: f64,
}

impl Chain {
    /// DevTools' `ExtraInfoBuilder.addHasExtraInfo`: a response without raw
    /// headers leaves its place in both lists empty.
    fn answered(&mut self, has_extra: bool) {
        self.has_extra.push(has_extra);
        if !has_extra {
            let place = self.hops.len().saturating_sub(1);
            for list in [&mut self.request_extra, &mut self.response_extra] {
                list.insert(place.min(list.len()), None);
            }
        }
    }
}

/// What a command was sent for.
enum Asked {
    /// Its answer is needed before the recording counts as started.
    Setup {
        subject: String,
    },
    Version,
    /// Chrome may not know it; nothing is lost without it.
    Extra,
    Barrier,
    Stream(usize),
    Body(usize),
    Post(usize, usize),
    Certificate(String),
}

struct Pending {
    session: String,
    asked: Asked,
}

/// A recording that has ended, on disk and ready to be written out.
struct Capture {
    dir: tempfile::TempDir,
    chains: Vec<Chain>,
    pages: Vec<PageLoad>,
    gaps: Vec<Gap>,
    /// The DER certificate chains of the origins that showed one.
    certificates: HashMap<String, Value>,
    agent: String,
}

type Reply = oneshot::Sender<Result<(), String>>;

enum Input {
    /// With its share of the queue's size.
    Message(Utf8Bytes, OwnedSemaphorePermit),
    Ended(String),
    /// Answered once every target that exists is being recorded.
    Started(Reply),
    /// Reload the tab with this target ID.
    Reload(String, Reply),
    Stop(oneshot::Sender<Capture>),
    Tick,
}

#[derive(Deserialize)]
struct Received<'a> {
    id: Option<u64>,
    #[serde(borrow)]
    method: Option<&'a str>,
    #[serde(borrow, rename = "sessionId")]
    session: Option<&'a str>,
    #[serde(borrow)]
    params: Option<&'a RawValue>,
    #[serde(borrow)]
    result: Option<&'a RawValue>,
    error: Option<ProtocolError>,
}

#[derive(Deserialize)]
struct ProtocolError {
    message: String,
}

/// A body as `getResponseBody` and `getRequestPostData` return it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Text<'a> {
    #[serde(borrow, alias = "postData")]
    body: Cow<'a, str>,
    #[serde(default)]
    base64_encoded: bool,
}

impl Text<'_> {
    /// Appends the body to a file and returns its length.
    fn save(&self, path: &Path) -> std::io::Result<u64> {
        let mut file = private_file(path)?;
        if self.base64_encoded {
            save_base64(&self.body, &mut file)
        } else {
            std::io::copy(&mut self.body.as_bytes(), &mut file)
        }
    }
}

/// Decodes piece by piece: a body can be as long as the message it came in.
fn save_base64(text: &str, file: &mut File) -> std::io::Result<u64> {
    let mut decoder = base64::read::DecoderReader::new(text.as_bytes(), &STANDARD);
    std::io::copy(&mut decoder, file)
}

fn content<'a, T: Deserialize<'a>>(raw: Option<&'a RawValue>) -> anyhow::Result<T> {
    let raw = raw.ok_or_else(|| anyhow::anyhow!("a protocol message has no content"))?;
    Ok(serde_json::from_str(raw.get())?)
}

/// Lengths as JavaScript holds them.
fn float(length: impl TryInto<u32>) -> f64 {
    f64::from(length.try_into().unwrap_or(u32::MAX))
}

/// Bytes 80 to 9F of windows-1252, which browsers also use for iso-8859-1.
const WINDOWS_1252: &str = "\u{20ac}\u{81}\u{201a}\u{192}\u{201e}\u{2026}\u{2020}\u{2021}\u{2c6}\u{2030}\u{160}\u{2039}\u{152}\u{8d}\u{17d}\u{8f}\u{90}\u{2018}\u{2019}\u{201c}\u{201d}\u{2022}\u{2013}\u{2014}\u{2dc}\u{2122}\u{161}\u{203a}\u{153}\u{9d}\u{17e}\u{178}";

/// The bytes that windows-1252 reads as `text`. Chrome reads a body with it when
/// the page did not say how, even one that is UTF-8.
fn windows_1252(text: &str) -> Option<Vec<u8>> {
    text.chars()
        .map(|character| {
            let place = WINDOWS_1252.chars().position(|known| known == character);
            match place {
                Some(place) => u8::try_from(place + 0x80).ok(),
                None => u8::try_from(character).ok(),
            }
        })
        .collect()
}

/// Every kind of target but the browser itself, its tabs, whose pages are
/// targets of their own, and the pages of its user interface.
fn targets() -> Value {
    json!([
        {"type": "browser", "exclude": true},
        {"type": "tab", "exclude": true},
        {"type": "browser_ui", "exclude": true},
        {}
    ])
}

fn private_file(path: &Path) -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
}

fn response_path(dir: &Path, chain: usize) -> PathBuf {
    dir.join(format!("response-{chain}"))
}

fn request_path(dir: &Path, chain: usize, hop: usize) -> PathBuf {
    dir.join(format!("request-{chain}-{hop}"))
}

struct Recorder {
    dir: tempfile::TempDir,
    outgoing: mpsc::UnboundedSender<String>,
    events: BufWriter<File>,
    offset: u64,
    next_id: u64,
    pending: HashMap<u64, Pending>,
    sessions: HashMap<String, Session>,
    chains: Vec<Chain>,
    by_id: HashMap<String, usize>,
    /// Requests that began before the recording, named once each.
    unknown: HashSet<String>,
    pages: Vec<PageLoad>,
    gaps: Vec<Gap>,
    certificates: HashMap<String, Value>,
    agent: String,
    started: Option<Reply>,
    reload: Option<(u64, Reply)>,
    stop: Option<oneshot::Sender<Capture>>,
    /// Why nothing more is recorded, once the browser or the disk is gone.
    over: Option<String>,
    progress: Instant,
}

impl Recorder {
    fn new(
        dir: tempfile::TempDir,
        outgoing: mpsc::UnboundedSender<String>,
    ) -> std::io::Result<Self> {
        let events = BufWriter::new(private_file(&dir.path().join("events.ndjson"))?);
        let mut recorder = Self {
            dir,
            outgoing,
            events,
            offset: 0,
            next_id: 1,
            pending: HashMap::new(),
            sessions: HashMap::new(),
            chains: Vec::new(),
            by_id: HashMap::new(),
            unknown: HashSet::new(),
            pages: Vec::new(),
            gaps: Vec::new(),
            certificates: HashMap::new(),
            agent: String::new(),
            started: None,
            reload: None,
            stop: None,
            over: None,
            progress: Instant::now(),
        };
        let browser = || Asked::Setup {
            subject: "the browser".to_owned(),
        };
        recorder.ask("", "Browser.getVersion", json!({}), Asked::Version);
        recorder.hold_new_targets("", browser());
        // Discovery also lists the kinds of targets auto-attach passes over.
        recorder.ask(
            "",
            "Target.setDiscoverTargets",
            json!({"discover": true, "filter": targets()}),
            browser(),
        );
        Ok(recorder)
    }

    fn ask(&mut self, session: &str, method: &str, params: Value, asked: Asked) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let mut command = json!({"id": id, "method": method, "params": params});
        if !session.is_empty() {
            command["sessionId"] = json!(session);
        }
        let session = session.to_owned();
        self.pending.insert(id, Pending { session, asked });
        // Without a socket there is no answer, and `Input::Ended` settles it.
        let _ = self.outgoing.send(command.to_string());
        id
    }

    /// Have Chrome hold each new target of `session` until it is recorded.
    fn hold_new_targets(&mut self, session: &str, asked: Asked) {
        self.ask(
            session,
            "Target.setAutoAttach",
            json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true,
                "filter": targets()}),
            asked,
        );
    }

    fn run(mut self, mut inputs: mpsc::Receiver<Input>) {
        while let Some(input) = inputs.blocking_recv() {
            match input {
                Input::Message(text, _share) => {
                    if self.over.is_none()
                        && let Err(error) = self.message(text.as_str())
                    {
                        self.end(format!("the recording could not go on: {error}"));
                    }
                }
                Input::Ended(reason) => self.end(reason),
                Input::Started(reply) => self.started = Some(reply),
                Input::Reload(target, reply) => self.reload_tab(&target, reply),
                Input::Stop(reply) => {
                    self.stop = Some(reply);
                    self.progress = Instant::now();
                    if self.over.is_none() {
                        let sessions: Vec<String> = self.sessions.keys().cloned().collect();
                        for session in sessions {
                            self.ask(&session, RELEASE, json!({}), Asked::Barrier);
                        }
                    }
                }
                Input::Tick => {}
            }
            if self.settle() {
                return self.deliver();
            }
        }
    }

    /// The connection or the disk is gone: nothing asked is answered any more.
    fn end(&mut self, reason: String) {
        if self.over.is_some() {
            return;
        }
        self.whole_gap("the browser".to_owned(), "everything after this", &reason);
        self.over = Some(reason.clone());
        self.give_up(None, &reason);
    }

    fn reload_tab(&mut self, target: &str, reply: Reply) {
        let session = self
            .sessions
            .iter()
            .find(|(_, session)| session.target == target)
            .map(|(id, _)| id.clone());
        let Some(session) = session else {
            let _ = reply.send(Err("the recording does not reach the active tab".to_owned()));
            return;
        };
        let id = self.ask(&session, "Page.reload", json!({}), Asked::Extra);
        self.reload = Some((id, reply));
    }

    /// Settles what start and stop wait for. True once the stop is complete.
    fn settle(&mut self) -> bool {
        let late = self.progress.elapsed() >= ANSWER_WAIT;
        let silent = format!("no answer within {} s", ANSWER_WAIT.as_secs());
        if self.started.is_some() {
            let waiting: HashSet<String> = self
                .pending
                .values()
                .filter_map(|pending| {
                    if let Asked::Setup { subject } = &pending.asked {
                        Some(subject.clone())
                    } else {
                        None
                    }
                })
                .collect();
            if (waiting.is_empty() || late || self.over.is_some())
                && let Some(reply) = self.started.take()
            {
                // A tab that does not answer, a frozen one for example, stays
                // asked and is recorded from the moment it wakes up.
                for subject in waiting {
                    self.whole_gap(subject, "requests at the start of the recording", &silent);
                }
                let _ = reply.send(self.over.clone().map_or(Ok(()), Err));
            }
        }
        if self.stop.is_none() {
            return false;
        }
        let waiting = self
            .pending
            .values()
            .any(|pending| !matches!(pending.asked, Asked::Extra));
        if waiting && late {
            self.give_up(None, &silent);
        }
        !waiting || late
    }

    /// Names what the unanswered commands of one session, or of all, were for.
    fn give_up(&mut self, session: Option<&str>, reason: &str) {
        // A refused stream asks for the body once more, which is refused too.
        loop {
            let lost = self
                .pending
                .iter()
                .find(|(_, pending)| session.is_none_or(|session| pending.session == session))
                .map(|(id, _)| *id);
            let Some(pending) = lost.and_then(|id| self.pending.remove(&id)) else {
                return;
            };
            self.refused(pending, reason.to_owned());
        }
    }

    fn deliver(mut self) {
        for index in 0..self.chains.len() {
            self.close_body(index);
        }
        if let Err(error) = self.events.flush() {
            let error = error.to_string();
            self.whole_gap("events.ndjson".to_owned(), "the last events", &error);
        }
        if let Some(reply) = self.stop.take() {
            let _ = reply.send(Capture {
                dir: self.dir,
                chains: self.chains,
                pages: self.pages,
                gaps: self.gaps,
                certificates: self.certificates,
                agent: self.agent,
            });
        }
    }

    /// Settles the body of a request that still ran at the stop.
    fn close_body(&mut self, index: usize) {
        let Some(chain) = self.chains.get_mut(index) else {
            return;
        };
        let refusal = match &chain.body {
            Body::Streaming => {
                chain.body = Body::Saved { whole: false };
                return;
            }
            Body::Refused(error) => error.clone(),
            Body::Asked | Body::Reading => "Chrome did not answer".to_owned(),
            Body::None | Body::Saved { .. } => return,
        };
        chain.body = Body::None;
        self.gap(index, "response body", refusal);
    }

    fn gap(&mut self, chain: usize, part: &'static str, error: String) {
        let hop = self
            .chains
            .get(chain)
            .map_or(0, |chain| chain.hops.len().saturating_sub(1));
        self.gaps.push(Gap {
            request: Some((chain, hop)),
            subject: String::new(),
            part,
            error,
        });
    }

    /// A gap that is no single request's.
    fn whole_gap(&mut self, subject: String, part: &'static str, error: &str) {
        self.gaps.push(Gap {
            request: None,
            subject,
            part,
            error: error.to_owned(),
        });
    }

    fn message(&mut self, text: &str) -> anyhow::Result<()> {
        let message: Received = serde_json::from_str(text)?;
        if let Some(id) = message.id {
            return self.answer(id, &message);
        }
        let Some(method) = message.method else {
            return Ok(());
        };
        let session = message.session.unwrap_or_default();
        let known = self.sessions.get(session);
        let closed = known.is_some_and(|session| session.closed);
        let offset = self.offset;
        if !closed {
            let target = json!(known.map(|session| session.target.as_str()));
            let event = text.get(1..).unwrap_or_default();
            let line = format!("{{\"targetId\":{target},{event}\n");
            self.events.write_all(line.as_bytes())?;
            self.offset += u64::try_from(line.len())?;
        }
        if let Some(event) = method.strip_prefix("Network.") {
            if known.is_some() && !closed {
                self.network_event(event, session, offset, message.params)?;
            }
            return Ok(());
        }
        // Targets come and go during the stop too, and held ones are released.
        self.target_event(method, session, message.params)
    }

    fn target_event(
        &mut self,
        method: &str,
        session: &str,
        raw: Option<&RawValue>,
    ) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Info {
            target_id: String,
            r#type: String,
            url: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Attached {
            session_id: String,
            target_info: Info,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Created {
            target_info: Info,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Detached {
            session_id: String,
        }
        #[derive(Deserialize)]
        struct Fired {
            timestamp: f64,
        }
        match method {
            "Target.attachedToTarget" => {
                let attached: Attached = content(raw)?;
                let info = attached.target_info;
                self.attached(&attached.session_id, info.target_id, info.r#type, info.url);
            }
            "Target.targetCreated" => {
                let Created { target_info: info } = content(raw)?;
                let automatic = ["page", "iframe", "worker"];
                let known = self
                    .sessions
                    .values()
                    .any(|session| session.target == info.target_id);
                if !known && !automatic.contains(&info.r#type.as_str()) {
                    self.ask(
                        "",
                        "Target.attachToTarget",
                        json!({"targetId": info.target_id, "flatten": true}),
                        Asked::Extra,
                    );
                }
            }
            "Target.detachedFromTarget" => {
                let Detached { session_id } = content(raw)?;
                if self.sessions.remove(&session_id).is_some() {
                    self.give_up(
                        Some(&session_id),
                        "the target closed before Chrome answered",
                    );
                }
            }
            "Page.frameNavigated" => self.navigated(session, raw)?,
            "Page.domContentEventFired" | "Page.loadEventFired" => {
                let Fired { timestamp } = content(raw)?;
                let page = self
                    .sessions
                    .get(session)
                    .and_then(|session| session.page)
                    .and_then(|page| self.pages.get_mut(page));
                if let Some(page) = page {
                    if method == "Page.loadEventFired" {
                        page.load = Some(timestamp);
                    } else {
                        page.content_load = Some(timestamp);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn attached(&mut self, session: &str, target: String, kind: String, url: String) {
        if self.sessions.values().any(|known| known.target == target) {
            // A second session would report every request of the target twice.
            self.ask(session, RELEASE, json!({}), Asked::Extra);
            let detach = json!({"sessionId": session});
            self.ask("", "Target.detachFromTarget", detach, Asked::Extra);
            return;
        }
        let known = Session {
            target,
            kind,
            url,
            page: None,
            // A target that appears during the stop is behind it.
            closed: self.stop.is_some(),
        };
        let subject = known.name();
        self.sessions.insert(session.to_owned(), known);
        self.ask(
            session,
            "Network.enable",
            json!({"maxTotalBufferSize": BODY_BUFFER, "maxResourceBufferSize": BODY_BUFFER,
                "maxPostDataSize": POST_BUFFER, "reportDirectSocketTraffic": true}),
            Asked::Setup {
                subject: subject.clone(),
            },
        );
        self.ask(session, "Page.enable", json!({}), Asked::Extra);
        self.hold_new_targets(session, Asked::Setup { subject });
        self.ask(session, RELEASE, json!({}), Asked::Extra);
    }

    /// A tab shows a new document: its requests, and the tab's from now on,
    /// belong to a new page load.
    fn navigated(&mut self, session: &str, raw: Option<&RawValue>) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Frame {
            id: String,
            loader_id: String,
        }
        #[derive(Deserialize)]
        struct Navigated {
            frame: Frame,
        }
        let Navigated { frame } = content(raw)?;
        let Some(known) = self.sessions.get_mut(session) else {
            return Ok(());
        };
        if known.kind != "page" || known.target != frame.id {
            return Ok(());
        }
        let page = self.pages.len();
        let mut main = None;
        for (index, chain) in self.chains.iter_mut().enumerate() {
            if chain.target != known.target {
                continue;
            }
            for (position, hop) in chain.hops.iter_mut().enumerate() {
                if hop.loader == frame.loader_id {
                    main.get_or_insert((index, position));
                    hop.page = Some(page);
                }
            }
        }
        if let Some(main) = main {
            known.page = Some(page);
            self.pages.push(PageLoad {
                main,
                content_load: None,
                load: None,
            });
        }
        Ok(())
    }

    fn network_event(
        &mut self,
        event: &str,
        session: &str,
        offset: u64,
        raw: Option<&RawValue>,
    ) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct About {
            #[serde(alias = "transportId")]
            request_id: Option<String>,
            timestamp: Option<f64>,
            new_priority: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Data {
            timestamp: f64,
            data_length: f64,
            encoded_data_length: f64,
            data: Option<String>,
        }
        let about: About = content(raw)?;
        let Some(id) = about.request_id else {
            return Ok(());
        };
        match event {
            "requestWillBeSent" => return self.request(&id, session, offset, raw),
            "webSocketCreated" => return self.socket(&id, session, offset, Kind::WebSocket, raw),
            "webTransportCreated" => {
                return self.socket(&id, session, offset, Kind::WebTransport, raw);
            }
            _ => {}
        }
        let raw_headers = matches!(
            event,
            "requestWillBeSentExtraInfo"
                | "responseReceivedExtraInfo"
                | "responseReceivedEarlyHints"
        );
        let index = match self.by_id.get(&id) {
            Some(index) => *index,
            // Raw headers can come before the request they belong to.
            None if raw_headers => self.open(&id, session, Kind::Http),
            None => {
                self.began_before(event, id, session);
                return Ok(());
            }
        };
        let Some(chain) = self.chains.get_mut(index) else {
            return Ok(());
        };
        if raw_headers {
            let count = chain.hops.len();
            let list = match event {
                "requestWillBeSentExtraInfo" => &mut chain.request_extra,
                "responseReceivedExtraInfo" => &mut chain.response_extra,
                _ => {
                    chain.early_hints = Some(offset);
                    return Ok(());
                }
            };
            // Two sessions can both report the raw headers of one request.
            if chain.session == session || list.len() < count {
                list.push(Some(offset));
            }
            return Ok(());
        }
        let Some(hop) = chain.hops.last_mut() else {
            return Ok(());
        };
        if chain.session != session {
            // The main script of a worker and the document of a cross-origin
            // frame begin in the parent's session and go on in their own.
            let known = event == "responseReceived" && hop.response.is_some();
            if known || hop.end.is_some() || hop.size > 0.0 {
                return Ok(());
            }
            session.clone_into(&mut chain.session);
        }
        match event {
            "requestServedFromCache" => hop.from_memory = true,
            "resourceChangedPriority" => hop.priority = about.new_priority,
            "responseReceived" => self.response(index, session, offset, raw)?,
            "dataReceived" => {
                let data: Data = content(raw)?;
                hop.size += data.data_length;
                if data.encoded_data_length >= 0.0 {
                    hop.encoded += data.encoded_data_length;
                }
                hop.last_data = Some(data.timestamp);
                if let Some(data) = data.data {
                    self.append(index, &data)?;
                }
            }
            "loadingFinished" | "loadingFailed" | "webSocketClosed" | "webTransportClosed" => {
                hop.end = Some(offset);
                let unanswered = event == "loadingFinished" && hop.response.is_none();
                if unanswered && chain.kind == Kind::Http && chain.body == Body::None {
                    // As with the main script of a service worker.
                    chain.body = Body::Refused(String::new());
                    let error = "Chrome reported the end of the request and no response";
                    self.gap(index, "response status and headers", error.to_owned());
                }
                self.ended(index);
            }
            _ => {
                if event == "webSocketWillSendHandshakeRequest" {
                    hop.issued = about.timestamp.unwrap_or(hop.issued);
                }
                hop.messages.push(offset);
            }
        }
        Ok(())
    }

    fn began_before(&mut self, event: &str, id: String, session: &str) {
        let traffic = matches!(
            event,
            "responseReceived"
                | "dataReceived"
                | "eventSourceMessageReceived"
                | "webSocketFrameReceived"
                | "webSocketFrameSent"
        );
        if traffic && self.unknown.insert(id) {
            let subject = self
                .sessions
                .get(session)
                .map_or_else(String::new, |known| {
                    format!("a request of {}", known.name())
                });
            self.whole_gap(
                subject,
                "an entry in capture.har",
                "it began before the recording; its later events are in events.ndjson",
            );
        }
    }

    fn open(&mut self, id: &str, session: &str, kind: Kind) -> usize {
        let (target, target_kind) = self
            .sessions
            .get(session)
            .map(|known| (known.target.clone(), known.kind.clone()))
            .unwrap_or_default();
        let index = self.chains.len();
        self.chains.push(Chain {
            id: id.to_owned(),
            kind,
            session: session.to_owned(),
            target,
            target_kind,
            hops: Vec::new(),
            has_extra: Vec::new(),
            request_extra: Vec::new(),
            response_extra: Vec::new(),
            early_hints: None,
            body: Body::None,
            written: 0.0,
        });
        self.by_id.insert(id.to_owned(), index);
        index
    }

    fn hop(&mut self, index: usize, session: &str, request: u64, url: String, issued: f64) {
        let page = self.sessions.get(session).and_then(|known| known.page);
        if let Some(chain) = self.chains.get_mut(index) {
            chain.hops.push(Hop {
                request,
                response: None,
                end: None,
                messages: Vec::new(),
                url,
                loader: String::new(),
                issued,
                priority: None,
                size: 0.0,
                encoded: 0.0,
                last_data: None,
                from_memory: false,
                page,
                posted: false,
            });
        }
    }

    fn socket(
        &mut self,
        id: &str,
        session: &str,
        offset: u64,
        kind: Kind,
        raw: Option<&RawValue>,
    ) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        struct Created {
            url: String,
            timestamp: Option<f64>,
        }
        let created: Created = content(raw)?;
        let index = match self.by_id.get(id) {
            Some(index) => *index,
            None => self.open(id, session, kind),
        };
        if let Some(chain) = self.chains.get_mut(index) {
            if !chain.hops.is_empty() {
                return Ok(());
            }
            chain.kind = kind;
        }
        let issued = created.timestamp.unwrap_or(-1.0);
        self.hop(index, session, offset, created.url, issued);
        Ok(())
    }

    fn request(
        &mut self,
        id: &str,
        session: &str,
        offset: u64,
        raw: Option<&RawValue>,
    ) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        struct Part {
            bytes: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Request {
            url: String,
            #[serde(default)]
            has_post_data: bool,
            #[serde(default)]
            post_data_entries: Vec<Part>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Sent {
            request: Request,
            loader_id: String,
            timestamp: f64,
            #[serde(default)]
            redirect_has_extra_info: bool,
            redirect_response: Option<Value>,
        }
        let sent: Sent = content(raw)?;
        let index = match self.by_id.get(id) {
            Some(index) => *index,
            None => self.open(id, session, Kind::Http),
        };
        let mut discarded = None;
        if let Some(chain) = self.chains.get_mut(index)
            && let Some(previous) = chain.hops.last_mut()
        {
            // As DevTools does: a second report of a known request is no new one.
            let Some(redirect) = &sent.redirect_response else {
                return Ok(());
            };
            previous.response = Some(offset);
            previous.end = Some(offset);
            discarded = redirect["headers"]
                .as_object()
                .into_iter()
                .flatten()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, length)| length.as_str())
                .filter(|length| *length != "0")
                .map(|length| format!("Chrome discards the body of a redirect ({length} bytes)"));
            chain.answered(sent.redirect_has_extra_info);
        }
        if let Some(error) = discarded {
            self.gap(index, "response body", error);
        }
        self.hop(index, session, offset, sent.request.url, sent.timestamp);
        let Some(chain) = self.chains.get_mut(index) else {
            return Ok(());
        };
        let position = chain.hops.len().saturating_sub(1);
        let Some(hop) = chain.hops.last_mut() else {
            return Ok(());
        };
        hop.loader = sent.loader_id;
        if !sent.request.has_post_data {
            return Ok(());
        }
        let parts = sent.request.post_data_entries;
        if parts.is_empty() || parts.iter().any(|part| part.bytes.is_none()) {
            // Files and blobs are not in the event.
            self.ask(
                session,
                "Network.getRequestPostData",
                json!({"requestId": id}),
                Asked::Post(index, position),
            );
            return Ok(());
        }
        hop.posted = true;
        let mut file = private_file(&request_path(self.dir.path(), index, position))?;
        for bytes in parts.into_iter().filter_map(|part| part.bytes) {
            file.write_all(&STANDARD.decode(bytes)?)?;
        }
        Ok(())
    }

    fn response(
        &mut self,
        index: usize,
        session: &str,
        offset: u64,
        raw: Option<&RawValue>,
    ) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Response {
            url: String,
            security_details: Option<Value>,
            #[serde(default)]
            from_disk_cache: bool,
            #[serde(default)]
            from_service_worker: bool,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Arrived {
            r#type: String,
            response: Response,
            #[serde(default)]
            has_extra_info: bool,
        }
        let arrived: Arrived = content(raw)?;
        let Some(chain) = self.chains.get_mut(index) else {
            return Ok(());
        };
        let mut from_memory = false;
        if let Some(hop) = chain.hops.last_mut() {
            hop.response = Some(offset);
            from_memory = hop.from_memory;
        }
        if chain.has_extra.len() < chain.hops.len() {
            chain.answered(arrived.has_extra_info);
        }
        let response = &arrived.response;
        let local = from_memory || response.from_disk_cache || response.from_service_worker;
        let bare = !local && !arrived.has_extra_info && response.url.starts_with("http");
        if arrived.r#type != "Preflight" && chain.body == Body::None {
            chain.body = Body::Asked;
            let request = json!({"requestId": chain.id});
            self.ask(
                session,
                "Network.streamResourceContent",
                request,
                Asked::Stream(index),
            );
        }
        if bare {
            let error = "Chrome reported none; the entry has the headers the page set and saw";
            self.gap(index, "raw headers and sent cookies", error.to_owned());
        }
        if arrived.response.security_details.is_some()
            && let Some(origin) = har::origin(&arrived.response.url)
            && !self.certificates.contains_key(&origin)
        {
            self.certificates.insert(origin.clone(), Value::Null);
            self.ask(
                session,
                "Network.getCertificate",
                json!({"origin": origin}),
                Asked::Certificate(origin),
            );
        }
        Ok(())
    }

    /// Adds a base64 piece to a response body's file.
    fn append(&mut self, index: usize, data: &str) -> anyhow::Result<()> {
        let mut file = private_file(&response_path(self.dir.path(), index))?;
        let length = save_base64(data, &mut file)?;
        if let Some(chain) = self.chains.get_mut(index) {
            chain.written += float(length);
        }
        Ok(())
    }

    /// A request has ended, or the stream of an ended one was answered: keep
    /// the streamed body if it is whole, else read what Chrome still has.
    fn ended(&mut self, index: usize) {
        let Some(chain) = self.chains.get_mut(index) else {
            return;
        };
        let Some(hop) = chain.hops.last() else {
            return;
        };
        if hop.end.is_none() || chain.kind != Kind::Http {
            return;
        }
        let whole = chain.written > 0.0 && chain.written >= hop.size;
        match &chain.body {
            Body::Streaming if whole => chain.body = Body::Saved { whole },
            Body::Streaming | Body::Refused(_) => {
                chain.body = Body::Reading;
                let session = chain.session.clone();
                let request = json!({"requestId": chain.id});
                self.ask(
                    &session,
                    "Network.getResponseBody",
                    request,
                    Asked::Body(index),
                );
            }
            // No response, a preflight, or an answer that is still due.
            Body::None | Body::Asked | Body::Reading | Body::Saved { .. } => {}
        }
    }

    fn answer(&mut self, id: u64, message: &Received) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Buffered<'a> {
            #[serde(borrow)]
            buffered_data: Cow<'a, str>,
        }
        if self.reload.as_ref().is_some_and(|(asked, _)| *asked == id)
            && let Some((_, reply)) = self.reload.take()
        {
            let refusal = message.error.as_ref().map(|error| error.message.clone());
            let _ = reply.send(refusal.map_or(Ok(()), Err));
        }
        let Some(pending) = self.pending.remove(&id) else {
            return Ok(());
        };
        if !matches!(pending.asked, Asked::Extra) {
            self.progress = Instant::now();
        }
        if let Some(error) = &message.error {
            self.refused(pending, error.message.clone());
            return Ok(());
        }
        match pending.asked {
            Asked::Setup { .. } | Asked::Extra => {}
            Asked::Version => {
                let version: Value = content(message.result)?;
                version["userAgent"]
                    .as_str()
                    .unwrap_or_default()
                    .clone_into(&mut self.agent);
            }
            Asked::Barrier => {
                if let Some(session) = self.sessions.get_mut(&pending.session) {
                    session.closed = true;
                }
            }
            Asked::Stream(index) => {
                let Buffered { buffered_data } = content(message.result)?;
                self.append(index, &buffered_data)?;
                if let Some(chain) = self.chains.get_mut(index) {
                    chain.body = Body::Streaming;
                }
                self.ended(index);
            }
            Asked::Body(index) => {
                let text: Text = content(message.result)?;
                self.read_whole(index, &text)?;
            }
            Asked::Post(index, position) => {
                let text: Text = content(message.result)?;
                let path = request_path(self.dir.path(), index, position);
                text.save(&path)?;
                let chain = self.chains.get_mut(index);
                if let Some(hop) = chain.and_then(|chain| chain.hops.get_mut(position)) {
                    hop.posted = true;
                }
            }
            Asked::Certificate(origin) => {
                let mut table: Value = content(message.result)?;
                self.certificates.insert(origin, table["tableNames"].take());
            }
        }
        Ok(())
    }

    /// Keeps a body Chrome returned in one piece, in place of a partial one.
    fn read_whole(&mut self, index: usize, body: &Text) -> anyhow::Result<()> {
        let path = response_path(self.dir.path(), index);
        private_file(&path)?.set_len(0)?;
        let length = float(body.save(&path)?);
        let Some(chain) = self.chains.get_mut(index) else {
            return Ok(());
        };
        chain.written = length;
        chain.body = Body::Saved { whole: true };
        let (size, encoded, answered) = chain.hops.last().map_or((0.0, 0.0, false), |hop| {
            (hop.size, hop.encoded, hop.response.is_some())
        });
        let differs = |length: f64| size > 0.0 && (size - length).abs() > 0.5;
        if length == 0.0 && (encoded > 0.0 || !answered) {
            // A service worker that passes a response on does not read it, and
            // Chrome can end the load of its main script without a word on it.
            chain.body = Body::None;
            let error = if answered {
                format!("Chrome reported {encoded} bytes on the wire and no content")
            } else {
                "Chrome reported no response and no content".to_owned()
            };
            self.gap(index, "response body", error);
        } else if differs(length)
            && !body.base64_encoded
            && let Some(bytes) = windows_1252(&body.body)
            && !differs(float(bytes.len()))
        {
            chain.written = float(bytes.len());
            let mut file = private_file(&path)?;
            file.set_len(0)?;
            file.write_all(&bytes)?;
        } else if differs(length) {
            self.gap(
                index,
                "original bytes of the response body",
                format!(
                    "Chrome returned {length} bytes for {size}: text it had converted to UTF-8"
                ),
            );
        }
        Ok(())
    }

    /// What a refused or unanswered command leaves out of the capture.
    fn refused(&mut self, pending: Pending, error: String) {
        match pending.asked {
            Asked::Extra | Asked::Version => {}
            Asked::Setup { subject } => {
                self.whole_gap(subject, "requests of this target", &error);
            }
            Asked::Barrier => {
                let name = self.sessions.get_mut(&pending.session).map(|known| {
                    known.closed = true;
                    known.name()
                });
                if let Some(name) = name {
                    self.whole_gap(name, "the last events before the stop", &error);
                }
            }
            Asked::Stream(index) => {
                if let Some(chain) = self.chains.get_mut(index) {
                    chain.body = Body::Refused(error);
                }
                self.ended(index);
            }
            Asked::Body(index) => {
                let Some(chain) = self.chains.get_mut(index) else {
                    return;
                };
                let lost = chain.hops.last().is_some_and(|hop| {
                    hop.size > 0.0 || hop.from_memory || !hop.url.starts_with("http")
                });
                // When nothing arrived the body is empty and not missing.
                chain.body = if !lost {
                    Body::Saved { whole: true }
                } else if chain.written > 0.0 {
                    Body::Saved { whole: false }
                } else {
                    Body::None
                };
                if lost {
                    self.gap(index, "response body", error);
                }
            }
            Asked::Post(index, position) => self.gaps.push(Gap {
                request: Some((index, position)),
                subject: String::new(),
                part: "request body",
                error,
            }),
            Asked::Certificate(origin) => {
                self.certificates.remove(&origin);
                self.whole_gap(origin, "certificate", &error);
            }
        }
    }
}

enum State {
    Running(mpsc::Sender<Input>, tokio::task::AbortHandle),
    /// Stopped and not written out yet: a refused destination loses nothing.
    Stopped(std::sync::Arc<Capture>),
}

pub struct Recording(State);

impl Drop for Recording {
    fn drop(&mut self) {
        // Closing the socket ends the thread, which removes the files.
        if let State::Running(_, pump) = &self.0 {
            pump.abort();
        }
    }
}

type Socket = async_tungstenite::WebSocketStream<async_tungstenite::tokio::ConnectStream>;

async fn pump(
    mut socket: Socket,
    mut outgoing: mpsc::UnboundedReceiver<String>,
    inputs: mpsc::Sender<Input>,
) {
    let room = std::sync::Arc::new(Semaphore::new(QUEUE_KIB.try_into().unwrap_or(QUEUE)));
    let reason = loop {
        tokio::select! {
            command = outgoing.recv() => {
                let Some(command) = command else { return };
                if let Err(error) = socket.send(Message::text(command)).await {
                    break error.to_string();
                }
            }
            message = socket.next() => match message {
                Some(Ok(message)) => {
                    if let Message::Text(text) = message {
                        let size = u32::try_from(text.len() / 1024).unwrap_or(u32::MAX);
                        let share = room.clone().acquire_many_owned(size.min(QUEUE_KIB)).await;
                        let Ok(share) = share else { return };
                        if inputs.send(Input::Message(text, share)).await.is_err() {
                            return;
                        }
                        // After a body in one message nothing is read until it is on
                        // the disk, so that there is one of them in memory at a time.
                        if size >= WHOLE_KIB {
                            let _all = room.acquire_many(QUEUE_KIB).await;
                        }
                    }
                }
                Some(Err(error)) => break error.to_string(),
                None => break "the browser closed the connection".to_owned(),
            },
        }
    };
    let _ = inputs.send(Input::Ended(reason)).await;
}

/// Sends `input` and waits for its reply, giving the thread the time.
async fn exchange<T>(
    inputs: &mpsc::Sender<Input>,
    input: Input,
    mut reply: oneshot::Receiver<T>,
) -> Result<T, String> {
    let gone = || "the recording ended unexpectedly".to_owned();
    inputs.send(input).await.map_err(|_| gone())?;
    loop {
        tokio::select! {
            answer = &mut reply => return answer.map_err(|_| gone()),
            () = tokio::time::sleep(TICK) => {
                let _ = inputs.send(Input::Tick).await;
            }
        }
    }
}

impl Recording {
    /// Records the browser at `address`, its DevTools WebSocket, with its files
    /// in a private directory below `disk`. `reload` is the tab to reload.
    pub async fn start(address: &str, disk: &Path, reload: Option<&str>) -> Result<Self, String> {
        std::fs::create_dir_all(disk).map_err(|error| error.to_string())?;
        let dir = tempfile::Builder::new()
            .prefix("network-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(disk)
            .map_err(|error| error.to_string())?;
        // A body read whole is one message of any length.
        let config = WebSocketConfig::default()
            .max_message_size(None)
            .max_frame_size(None);
        let connection = async_tungstenite::tokio::connect_async_with_config(address, Some(config));
        let (socket, _) = tokio::time::timeout(ANSWER_WAIT, connection)
            .await
            .map_err(|_| "the browser did not accept a connection".to_owned())?
            .map_err(|error| error.to_string())?;
        let (outgoing, commands) = mpsc::unbounded_channel();
        let (inputs, messages) = mpsc::channel(QUEUE);
        let recorder = Recorder::new(dir, outgoing).map_err(|error| error.to_string())?;
        std::thread::Builder::new()
            .name("network-recording".to_owned())
            .spawn(move || recorder.run(messages))
            .map_err(|error| error.to_string())?;
        let pump = tokio::spawn(pump(socket, commands, inputs.clone()));
        let recording = Self(State::Running(inputs.clone(), pump.abort_handle()));
        let (reply, started) = oneshot::channel();
        exchange(&inputs, Input::Started(reply), started).await??;
        if let Some(target) = reload {
            let (reply, reloaded) = oneshot::channel();
            let request = Input::Reload(target.to_owned(), reply);
            tokio::time::timeout(ANSWER_WAIT, exchange(&inputs, request, reloaded))
                .await
                .map_err(|_| "the tab did not answer the reload".to_owned())???;
        }
        Ok(recording)
    }

    /// Ends the recording and writes its two files into `destination`. After an
    /// error the capture is kept and can be written elsewhere.
    pub async fn stop(&mut self, destination: PathBuf) -> Result<Value, String> {
        if !destination.is_absolute() {
            return Err("destination must be an absolute host directory".to_owned());
        }
        if let State::Running(inputs, pump) = &self.0 {
            let (reply, stopped) = oneshot::channel();
            let capture = exchange(inputs, Input::Stop(reply), stopped).await?;
            pump.abort();
            self.0 = State::Stopped(std::sync::Arc::new(capture));
        }
        let State::Stopped(capture) = &self.0 else {
            return Err("the recording still runs".to_owned());
        };
        let capture = capture.clone();
        tokio::task::spawn_blocking(move || capture.export(&destination))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("the capture could not be written: {error}"))
    }
}
