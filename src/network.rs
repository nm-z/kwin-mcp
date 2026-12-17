//! The browser's Resource Timing API describes completed loads in one
//! document. Read that timeline in an isolated world without intercepting
//! traffic or touching the page's timing buffers, cookies or request data.
use crate::{McpError, PAGE_READ_TIMEOUT, read_in_isolated_world};
use chromiumoxide::Page;
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
use tempfile::NamedTempFile;

pub const SCOPE: &str = "Active document only, completed entries still in Chrome's timing buffer. Origins and timing metadata only. Other tabs, previous documents, pending requests, headers and payloads are unavailable.";

#[derive(Deserialize, schemars::JsonSchema)]
pub struct NetworkStartParams {
    /// Reload the active page once after starting the interval.
    #[serde(default)]
    pub reload: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct NetworkStopParams {
    /// Absolute directory on the server. Existing files are never overwritten.
    pub destination: PathBuf,
}

pub struct Interval {
    target: String,
    start: f64,
    document: f64,
    reload: bool,
}

impl Interval {
    pub async fn tab_closed(&self, slot: &crate::CdpSlot) -> bool {
        let Some(link) = slot.current() else {
            return false;
        };
        crate::cdp_targets(&link.browser)
            .await
            .is_some_and(|tabs| !tabs.iter().any(|t| t.target_id.inner() == &self.target))
    }
}

fn error(message: impl Into<String>) -> McpError {
    McpError::invalid_params(message.into(), None)
}

async fn read(page: &Page, script: String) -> Result<Value, McpError> {
    let data = tokio::time::timeout(PAGE_READ_TIMEOUT, read_in_isolated_world(page, script))
        .await
        .map_err(|_| error("timing read timed out"))?
        .map_err(error)?;
    let report: Value = data
        .value()
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str(s).ok())
        .ok_or_else(|| error("timing read returned no data"))?;
    if report.is_null() {
        return Err(error("network timing requires an HTTP or HTTPS document"));
    }
    Ok(report)
}

pub async fn start(page: &Page, reload: bool) -> Result<Interval, McpError> {
    let clock = read(
        page,
        r#"JSON.stringify(/^https?:$/.test(location.protocol) ?
        [performance.timeOrigin, performance.now()] : null)"#
            .into(),
    )
    .await?;
    let document = clock[0]
        .as_f64()
        .ok_or_else(|| error("no document time origin"))?;
    let start = clock[1]
        .as_f64()
        .ok_or_else(|| error("no performance clock"))?;
    if reload {
        use chromiumoxide::cdp::browser_protocol::page::ReloadParams;
        tokio::time::timeout(PAGE_READ_TIMEOUT, page.execute(ReloadParams::default()))
            .await
            .map_err(|_| error("reload timed out"))?
            .map_err(|e| error(format!("reload failed: {e}")))?;
    }
    Ok(Interval {
        target: page.target_id().inner().to_owned(),
        start,
        document,
        reload,
    })
}

pub async fn finish(page: &Page, timing: &Interval, dir: PathBuf) -> Result<Value, McpError> {
    if !dir.is_absolute() {
        return Err(error("destination must be an absolute host directory"));
    }
    if page.target_id().inner() != &timing.target {
        return Err(error("switch back to the tab where timing started"));
    }
    // The RPC packet size is independent of the total number of entries.
    const BATCH: usize = 128;
    let mut output = disk(move || Export::open(dir)).await?;
    let mut cursor = 0;
    loop {
        let args = json!({"document": timing.document, "start": timing.start,
            "cursor": cursor, "batch": BATCH});
        let script = format!("{}({args})", include_str!("resource_timing.js").trim_end());
        let mut data = read(page, script).await?;
        if timing.reload && data["sameDocument"] == true {
            return Err(error(
                "reload has not committed yet, retry network_stop after the page loads",
            ));
        }
        let end = data["end"]
            .as_u64()
            .ok_or_else(|| error("the document changed during export, no capture published"))?;
        let rows = data["entries"].take();
        output = disk(move || output.append(rows)).await?;
        if data["done"] == true {
            return disk(move || output.finish()).await;
        }
        if end <= cursor {
            return Err(error("timing export stopped advancing"));
        }
        cursor = end;
    }
}

async fn disk<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, McpError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| error(e.to_string()))?
        .map_err(|e| error(format!("could not write network timing: {e}")))
}

fn har_entry(row: &Value) -> Value {
    let duration = row["duration"].as_f64().unwrap_or_default();
    let wait = row["wait"]
        .as_f64()
        .unwrap_or_default()
        .clamp(0.0, duration);
    json!({
        "startedDateTime": row["start"], "time": duration,
        "request":{"method":"UNKNOWN","url":row["origin"],"httpVersion":"",
            "cookies":[],"headers":[],"queryString":[],"headersSize":-1,"bodySize":-1},
        "response":{"status":row["status"],"statusText":"","httpVersion":row["protocol"],
            "cookies":[],"headers":[],"content":{"size":row["decoded"],"mimeType":""},
            "redirectURL":"","headersSize":-1,"bodySize":row["encoded"],"_transferSize":row["transfer"]},
        "cache":{},"timings":{"send":0,"wait":wait,"receive":duration-wait},
        "_initiatorType":row["initiator"],"_source":row["type"],"comment":SCOPE
    })
}

struct Export {
    har: NamedTempFile,
    events: NamedTempFile,
    har_path: PathBuf,
    events_path: PathBuf,
    count: usize,
}

impl Export {
    fn open(dir: PathBuf) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let har_path = dir.join("capture.har");
        let events_path = dir.join("events.ndjson");
        if har_path.try_exists()? || events_path.try_exists()? {
            anyhow::bail!("destination already contains a capture");
        }
        let mut har = NamedTempFile::new_in(&dir)?;
        let events = NamedTempFile::new_in(&dir)?;
        har.write_all(br#"{"log":{"version":"1.2","creator":{"name":"kwin-mcp resource timing","version":"1"},"entries":["#)?;
        Ok(Self {
            har,
            events,
            har_path,
            events_path,
            count: 0,
        })
    }

    fn append(mut self, batch: Value) -> anyhow::Result<Self> {
        let rows = batch
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("missing timeline"))?;
        for row in rows {
            if self.count > 0 {
                self.har.write_all(b",")?;
            }
            serde_json::to_writer(&mut self.har, &har_entry(row))?;
            serde_json::to_writer(&mut self.events, row)?;
            self.events.write_all(b"\n")?;
            self.count += 1;
        }
        Ok(self)
    }

    fn finish(mut self) -> anyhow::Result<Value> {
        self.har.write_all(b"]}}\n")?;
        let hf = self.har.persist_noclobber(&self.har_path)?;
        let ef = self.events.persist_noclobber(&self.events_path)?;
        Ok(json!({
            "har_path":self.har_path,"events_path":self.events_path,"entry_count":self.count,
            "har_bytes":hf.metadata()?.len(),"events_bytes":ef.metadata()?.len(),
            "response_bodies_saved":0,"pending_requests":null,"scope":SCOPE
        }))
    }
}
