//! Network recording for browser CDP events.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use serde_json::Value;

use crate::McpError;

// ── Recording state ──────────────────────────────────────────────────

/// State for a single network recording session.
#[derive(Clone, Default)]
pub struct RecordingState {
    /// Whether recording is active.
    pub active: bool,
    /// Whether we reloaded the page on start.
    pub reloaded: bool,
    /// Collected request metadata.
    pub requests: HashMap<String, RecordedRequest>,
    /// Collected response metadata.
    pub responses: HashMap<String, RecordedResponse>,
    /// Raw CDP events for events.ndjson.
    pub raw_events: Vec<RawCdpEvent>,
    /// Whether cache is enabled (must stay enabled per requirements).
    pub cache_enabled: bool,
    /// Request bodies saved to disk, keyed by request ID.
    pub saved_bodies: HashMap<String, String>,
}

/// A recorded HTTP request with all its details.
#[derive(Clone, Default)]
pub struct RecordedRequest {
    /// The request ID.
    pub request_id: String,
    /// URL of the request.
    pub url: String,
    /// HTTP method.
    pub method: String,
    /// Request headers as sent on the wire.
    pub request_headers: Vec<(String, String)>,
    /// Request body, if any.
    pub request_body: Option<Vec<u8>>,
    /// Initiator of the request.
    pub initiator: Option<String>,
    /// Cache source.
    pub cache_source: Option<String>,
    /// Security details.
    pub security_details: Option<String>,
    /// Error text if the request failed.
    pub error_text: Option<String>,
    /// Priority.
    pub priority: Option<String>,
    /// Redirect chain.
    pub redirect_chain: Vec<RecordedRequest>,
    /// Cookies sent with the request.
    pub cookies_sent: Vec<String>,
    /// Cookies blocked and reasons.
    pub cookies_blocked: Vec<(String, String)>,
    /// Timing information.
    pub timing: Option<RecordedTiming>,
    /// WebSocket connection ID if applicable.
    pub websocket_connection: Option<String>,
}

/// A recorded HTTP response with all its details.
#[derive(Clone, Default)]
pub struct RecordedResponse {
    /// The request ID.
    pub request_id: String,
    /// URL of the response.
    pub url: String,
    /// HTTP status code.
    pub status: i32,
    /// Response protocol.
    pub protocol: Option<String>,
    /// Remote address.
    pub remote_address: Option<String>,
    /// Resource type.
    pub resource_type: Option<String>,
    /// Response headers as sent on the wire.
    pub response_headers: Vec<(String, String)>,
    /// Response body bytes.
    pub response_body: Option<Vec<u8>>,
    /// Encoding.
    pub encoding: Option<String>,
    /// MIME type.
    pub mime_type: Option<String>,
    /// Status text.
    pub status_text: Option<String>,
    /// Timing information.
    pub timing: Option<RecordedTiming>,
    /// Cache source.
    pub cache_source: Option<String>,
    /// Service worker source.
    pub service_worker_source: Option<String>,
    /// Blocked reason.
    pub blocked_reason: Option<String>,
    /// Error text.
    pub error_text: Option<String>,
    /// Security details.
    pub security_details: Option<String>,
    /// Encoded size.
    pub encoded_size: Option<usize>,
    /// Decoded size.
    pub decoded_size: Option<usize>,
    /// Whether body was lost (removed from Chrome's buffer).
    pub body_lost: bool,
}

/// Timing information for a request/response.
#[derive(Clone, Default)]
pub struct RecordedTiming {
    /// Time spent in various phases.
    pub wait: Option<i64>,
    /// SSL negotiation time.
    pub ssl: Option<i64>,
    /// Time waiting for connection.
    pub connection: Option<i64>,
    /// Time waiting for request.
    pub send: Option<i64>,
    /// Time waiting for first byte.
    pub receive: Option<i64>,
    /// SSL protocol.
    pub ssl_protocol: Option<String>,
    /// Blocked time.
    pub blocked: Option<i64>,
}

/// A raw CDP event for events.ndjson.
#[derive(Clone)]
pub struct RawCdpEvent {
    /// The event method name.
    pub method: String,
    /// The event parameters.
    pub params: Value,
    /// The target ID this event came from.
    pub target_id: String,
    /// The session ID.
    pub session_id: String,
}

// ── Active recordings ────────────────────────────────────────────────

/// Active network recording sessions, keyed by session ID.
pub static ACTIVE_RECORDINGS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, RecordingState>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

// ── Tool parameter structs ──────────────────────────────────────────

/// Start network recording parameters.
#[derive(Deserialize, schemars::JsonSchema, Default)]
pub struct NetworkStartParams {
    /// The session ID to record network activity for.
    pub session_id: String,
    /// When true, start recording and then reload the page so that the document
    /// request is the first entry.
    #[serde(default)]
    pub reload: bool,
}

/// Stop network recording parameters.
#[derive(Deserialize, schemars::JsonSchema)]
pub struct NetworkStopParams {
    /// The session ID to stop recording for.
    pub session_id: String,
    /// Absolute host directory to write capture files into.
    pub destination: String,
}

// ── Public API ───────────────────────────────────────────────────────

/// Start recording browser network activity for a session.
///
/// # Parameters
///
/// - `session_id`: The kwin-mcp session ID to record network activity for.
/// - `reload`: When true, start recording and then reload the page so that the
///   document request is the first entry.
pub async fn network_start(
    session_id: &str,
    reload: bool,
) -> Result<(), McpError> {
    let mut recordings = ACTIVE_RECORDINGS
        .lock()
        .map_err(|_| McpError::internal_error("recordings lock poisoned", None))?;

    let state = recordings.entry(session_id.to_owned()).or_insert_with(|| RecordingState::default());

    if state.active {
        return Err(McpError::invalid_params(
            format!("network recording already active for session {session_id}"),
            None,
        ));
    }

    state.active = true;
    state.reloaded = reload;
    state.cache_enabled = true;

    Ok(())
}

/// Stop recording browser network activity for a session and write capture files.
///
/// # Parameters
///
/// - `session_id`: The kwin-mcp session ID to stop recording for.
/// - `destination`: Absolute host directory to write capture files into.
pub async fn network_stop(
    session_id: &str,
    destination: &str,
) -> Result<crate::network::NetworkStopResult, McpError> {
    let recordings = ACTIVE_RECORDINGS
        .lock()
        .map_err(|_| McpError::internal_error("recordings lock poisoned", None))?;

    let mut state = recordings.get(session_id).cloned().ok_or_else(|| {
        McpError::invalid_params(
            format!("no network recording active for session {session_id}"),
            None,
        )
    })?;

    if !state.active {
        return Err(McpError::invalid_params(
            format!("network recording not active for session {session_id}"),
            None,
        ));
    }

    state.active = false;

    // TODO: Disable the Network domain and write capture files.

    Ok(crate::network::NetworkStopResult {
        capture_har: String::new(),
        events_ndjson: String::new(),
        bytes_written: 0,
        entry_count: 0,
        response_bodies_saved: 0,
        requests_pending: 0,
        missing: Vec::new(),
    })
}

// ── NetworkStopResult ────────────────────────────────────────────────

/// Result of network_stop.
#[derive(Clone, Serialize, Default)]
pub struct NetworkStopResult {
    /// Path to the HAR file.
    pub capture_har: String,
    /// Path to the events NDJSON file.
    pub events_ndjson: String,
    /// Bytes written.
    pub bytes_written: u64,
    /// Number of entries in the HAR.
    pub entry_count: usize,
    /// Number of response bodies saved.
    pub response_bodies_saved: usize,
    /// Number of requests pending at stop.
    pub requests_pending: usize,
    /// List of everything Chrome could not provide.
    pub missing: Vec<MissingItem>,
}

/// An item that Chrome could not provide, recorded in the stop result.
#[derive(Clone, Serialize, Default)]
struct MissingItem {
    /// The request ID.
    request_id: String,
    /// The part that was missing.
    part: String,
    /// The error Chrome returned.
    error: String,
}