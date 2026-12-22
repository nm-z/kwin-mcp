//! What the desktop tests share about viewer_open.

use serde_json::Value;
use std::time::{Duration, Instant};

/// Longer than a viewer may wait for one step of its start.
const START: Duration = Duration::from_secs(60);

/// The reply to `call`, a call of the tool `name`. On a loaded machine a viewer
/// needs longer for its first picture than viewer_open waits, which then says
/// "starting" (#1112), and it is called again, as an agent does, until the
/// viewer shows the session or has ended. These calls count as one: when the
/// first of them started the viewer, the status is "opened".
pub fn shown(name: &str, mut call: impl FnMut() -> Value) -> Value {
    let first = call();
    let status = |reply: &Value| reply["result"]["structuredContent"]["status"].clone();
    if name != "viewer_open" || status(&first) != "starting" {
        return first;
    }
    let deadline = Instant::now() + START;
    loop {
        let mut reply = call();
        if status(&reply) == "starting" {
            assert!(
                Instant::now() < deadline,
                "the viewer never started: {reply}"
            );
            continue;
        }
        let pid = |reply: &Value| reply["result"]["structuredContent"]["viewer"]["pid"].clone();
        if status(&reply) == "already_open" && pid(&reply) == pid(&first) {
            reply["result"]["structuredContent"]["status"] = "opened".into();
        }
        return reply;
    }
}
