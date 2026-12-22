//! Whether the page of a tab runs script, asked on a connection to that tab alone.
//!
//! chromiumoxide sends a page's requests only once it has set the tab up, and the
//! setup needs answers of the page itself. A script to a page that hangs is
//! therefore never sent on such a connection, and on a slow machine the setup used
//! up the time the script was meant to have (#1115). Here the script is the first
//! request, and the browser's own answers beside it are the measure of time.

use async_tungstenite::tungstenite;
use futures::{Stream, StreamExt};
use std::time::Duration;

/// Requests the browser process has to answer while the script gets no answer
/// before the page counts as held. They are counted, so that a slow machine gives
/// the page more time.
const BROWSER_ANSWERS: u64 = 20;
/// The pause between two of these requests: together two seconds where the browser
/// answers at once.
const PAUSE: Duration = Duration::from_millis(100);
/// How long the whole check may take.
const TIMEOUT: Duration = Duration::from_secs(10);
const SCRIPT: u64 = 1;

#[derive(Debug, PartialEq, Eq)]
pub enum ScriptCheck {
    /// The page answered the script.
    Ran,
    /// The page did not, while the browser answered everything else.
    Held,
    /// The check did not come to an end, for this reason.
    Unfinished(String),
}

/// The number of the request that the browser answers next. Events are passed over.
async fn next_answer<S>(socket: &mut S) -> Result<u64, String>
where
    S: Stream<Item = Result<tungstenite::Message, tungstenite::Error>> + Unpin,
{
    while let Some(message) = socket.next().await {
        if let tungstenite::Message::Text(text) = message.map_err(|error| error.to_string())?
            && let Ok(reply) = serde_json::from_str::<serde_json::Value>(text.as_str())
            && let Some(id) = reply["id"].as_u64()
        {
            return Ok(id);
        }
    }
    Err("the browser closed the connection".to_owned())
}

async fn ask(port: u16, target_id: &str) -> Result<ScriptCheck, String> {
    let (mut socket, _) = async_tungstenite::tokio::connect_async(format!(
        "ws://127.0.0.1:{port}/devtools/page/{target_id}"
    ))
    .await
    .map_err(|error| error.to_string())?;
    let script = serde_json::json!({
        "id": SCRIPT, "method": "Runtime.evaluate",
        "params": {"expression": "1", "returnByValue": true},
    });
    socket
        .send(tungstenite::Message::text(script.to_string()))
        .await
        .map_err(|error| error.to_string())?;
    for question in SCRIPT + 1..=SCRIPT + BROWSER_ANSWERS {
        // The browser process answers this one without the page.
        let history = serde_json::json!({"id": question, "method": "Page.getNavigationHistory", "params": {}});
        socket
            .send(tungstenite::Message::text(history.to_string()))
            .await
            .map_err(|error| error.to_string())?;
        loop {
            match next_answer(&mut socket).await? {
                SCRIPT => return Ok(ScriptCheck::Ran),
                answered if answered == question => break,
                _ => {}
            }
        }
        if let Ok(answered) = tokio::time::timeout(PAUSE, next_answer(&mut socket)).await
            && answered? == SCRIPT
        {
            return Ok(ScriptCheck::Ran);
        }
    }
    Ok(ScriptCheck::Held)
}

/// Runs a one-line script in the tab `target_id` of the browser on CDP port `port`.
pub async fn script_check(port: u16, target_id: &str) -> ScriptCheck {
    match tokio::time::timeout(TIMEOUT, ask(port, target_id)).await {
        Ok(Ok(check)) => check,
        Ok(Err(error)) => {
            ScriptCheck::Unfinished(format!("a new connection to the tab failed ({error})"))
        }
        Err(_) => ScriptCheck::Unfinished(format!(
            "the browser took more than {} seconds for a few short questions on a new connection",
            TIMEOUT.as_secs()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{BROWSER_ANSWERS, SCRIPT, ScriptCheck, script_check};
    use async_tungstenite::tungstenite::Message;
    use futures::StreamExt;
    use std::time::Duration;

    /// A browser with one tab, whose process takes `pace` for each answer. The page
    /// answers the script after the browser's answer number `script_after`, or never.
    async fn browser(pace: Duration, script_after: Option<u64>) -> anyhow::Result<u16> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            let mut socket = async_tungstenite::tokio::accept_async(stream).await?;
            let mut answered = 0;
            while let Some(Ok(message)) = socket.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let request: serde_json::Value = serde_json::from_str(text.as_str())?;
                let id = request["id"].as_u64();
                let mut replies = Vec::new();
                if id == Some(SCRIPT) {
                    assert_eq!(request["method"], "Runtime.evaluate");
                } else {
                    tokio::time::sleep(pace).await;
                    answered += 1;
                    // An event between two answers is not one.
                    replies.push(serde_json::json!({"method":"Page.lifecycleEvent"}));
                    replies.push(serde_json::json!({"id":id, "result":{}}));
                }
                if script_after == Some(answered) {
                    replies.push(serde_json::json!({"id":SCRIPT, "result":{}}));
                }
                for reply in replies {
                    socket.send(Message::text(reply.to_string())).await?;
                }
            }
            anyhow::Ok(())
        });
        Ok(port)
    }

    #[tokio::test]
    async fn a_free_page_answers_before_the_browser_is_asked_twice() -> anyhow::Result<()> {
        let port = browser(Duration::ZERO, Some(0)).await?;
        assert_eq!(script_check(port, "tab").await, ScriptCheck::Ran);
        Ok(())
    }

    #[tokio::test]
    async fn a_page_that_never_answers_is_held_once_the_browser_answered_everything()
    -> anyhow::Result<()> {
        let port = browser(Duration::ZERO, None).await?;
        let asked = std::time::Instant::now();
        assert_eq!(script_check(port, "tab").await, ScriptCheck::Held);
        assert!(asked.elapsed() >= Duration::from_secs(2));
        Ok(())
    }

    /// #1115: the page of a slow machine was called busy or held after 2 seconds.
    #[tokio::test]
    async fn a_slow_machine_gives_the_page_more_time() -> anyhow::Result<()> {
        let port = browser(Duration::from_millis(350), Some(BROWSER_ANSWERS / 2)).await?;
        let asked = std::time::Instant::now();
        assert_eq!(script_check(port, "tab").await, ScriptCheck::Ran);
        assert!(asked.elapsed() > Duration::from_secs(3));
        Ok(())
    }

    #[tokio::test]
    async fn a_browser_that_does_not_answer_says_nothing_about_the_page() -> anyhow::Result<()> {
        let port = browser(Duration::from_secs(60), None).await?;
        let check = script_check(port, "tab").await;
        assert!(
            matches!(&check, ScriptCheck::Unfinished(why) if why.contains("more than 10 seconds")),
            "{check:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_connection_says_nothing_about_the_page() -> anyhow::Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        drop(listener);
        let check = script_check(port, "tab").await;
        assert!(
            matches!(&check, ScriptCheck::Unfinished(why) if why.contains("failed")),
            "{check:?}"
        );
        Ok(())
    }
}
