//! Tests against a browser that is made up: what a real one does only now and then, or
//! only when it is about to fall over, happens here every time.

use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use crate::{CdpError, StealthCdpClient, TargetSession, WaitUntil};

const PATIENCE: Duration = Duration::from_secs(10);

/// What the made-up browser does about one command.
enum Does {
    /// Reports these events, then answers.
    Answers(Vec<Value>, Value),
    /// Reports these events and leaves the command without an answer.
    Nothing(Vec<Value>),
    HangsUp,
}

/// Something that happened to the page of session `session`.
fn event(session: &str, method: &str, params: Value) -> Value {
    json!({ "method": method, "sessionId": session, "params": params })
}

fn says(value: Value) -> Does {
    Does::Answers(Vec::new(), json!({ "result": { "value": value } }))
}

/// A browser that attaches to any target, with the target's id for the session's, and
/// leaves everything else to `behaves`: it is given the method, the session and the
/// parameters. `None` is an empty answer.
async fn browser(
    mut behaves: impl FnMut(&str, &str, &Value) -> Option<Does> + Send + 'static,
) -> StealthCdpClient {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("ws://{}/", listener.local_addr().expect("address"));
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut socket = tokio_tungstenite::accept_async(stream)
            .await
            .expect("handshake");
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let command: Value = serde_json::from_str(&text).expect("a command");
            let method = command["method"].as_str().expect("a method");
            let session = command["sessionId"].as_str().unwrap_or_default();
            let params = &command["params"];
            let does = match method {
                "Target.attachToTarget" => {
                    Does::Answers(Vec::new(), json!({ "sessionId": params["targetId"] }))
                }
                "Page.createIsolatedWorld" => {
                    Does::Answers(Vec::new(), json!({ "executionContextId": 1 }))
                }
                _ => behaves(method, session, params)
                    .unwrap_or_else(|| Does::Answers(Vec::new(), json!({}))),
            };
            let (events, answer) = match does {
                Does::Answers(events, answer) => (events, Some(answer)),
                Does::Nothing(events) => (events, None),
                Does::HangsUp => return,
            };
            let answer = answer.map(|result| json!({ "id": command["id"], "result": result }));
            for message in events.into_iter().chain(answer) {
                let sent = socket.send(Message::Text(message.to_string().into())).await;
                if sent.is_err() {
                    return;
                }
            }
        }
    });
    StealthCdpClient::connect(&url).await.expect("connect")
}

async fn page(client: &StealthCdpClient, id: &str) -> TargetSession {
    client.attach_flat(id, None).await.expect("attach")
}

fn crashed(session: &str) -> Value {
    event(session, "Inspector.targetCrashed", json!({}))
}

/// The events of a document that is loaded in session `T`.
fn document(loader_id: &str, unreachable: Option<&str>) -> Vec<Value> {
    let frame = json!({
        "id": "T", "loaderId": loader_id, "url": "http://a.test/", "unreachableUrl": unreachable
    });
    let reached = |name: &str| {
        let params = json!({ "frameId": "T", "loaderId": loader_id, "name": name });
        event("T", "Page.lifecycleEvent", params)
    };
    let started = json!({
        "frameId": "T", "loaderId": loader_id, "navigationType": "reload"
    });
    vec![
        event("T", "Page.frameStartedNavigating", started),
        event("T", "Page.frameNavigated", json!({ "frame": frame })),
        reached("DOMContentLoaded"),
        reached("load"),
    ]
}

/// Fails unless `what` ends well before any command would time out.
async fn soon<T>(what: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), what)
        .await
        .expect("it takes no time")
}

#[tokio::test]
async fn an_error_page_is_read_once_it_is_there() {
    // How often the page is looked at before it is parsed, and what it says then.
    let refused = "net::ERR_CONNECTION_REFUSED";
    for (looks, says_then, reason) in [
        (0, json!("ERR_CONNECTION_REFUSED"), refused),
        (4, json!("ERR_CONNECTION_REFUSED"), refused),
        (4, json!("HTTP ERROR 502"), "(HTTP ERROR 502)"),
        // An error page that names no error is not waited for any longer.
        (4, Value::Null, "the page could not be loaded"),
    ] {
        let mut left = looks;
        let client = browser(move |method, _, _| match method {
            "Page.reload" => Some(Does::Answers(
                document("ERROR", Some("http://a.test/")),
                json!({}),
            )),
            "Runtime.evaluate" if left > 0 => {
                left -= 1;
                Some(says(json!([false, null])))
            }
            "Runtime.evaluate" => Some(says(json!([true, says_then]))),
            _ => None,
        })
        .await;
        let page = page(&client, "T").await;
        let failed = soon(page.reload(false, WaitUntil::Load, PATIENCE)).await;
        let Err(CdpError::NavigationFailed { reason: given, .. }) = failed else {
            panic!("{failed:?}");
        };
        assert!(given.contains(reason), "{given}");
    }
}

#[tokio::test]
async fn a_crash_fails_what_the_page_was_asked_and_a_navigation_brings_it_back() {
    let client = browser(|method, session, params| match method {
        "Runtime.evaluate" if params["expression"] == "crash" => {
            Some(Does::Nothing(vec![crashed(session)]))
        }
        "Runtime.evaluate" if params["expression"] == "silence" => Some(Does::Nothing(vec![])),
        "Runtime.evaluate" => Some(says(json!("alive"))),
        "Page.navigate" => {
            let mut events = vec![event(
                session,
                "Inspector.targetReloadedAfterCrash",
                json!({}),
            )];
            events.extend(document("NEXT", None));
            let answer = json!({ "frameId": "T", "loaderId": "NEXT" });
            Some(Does::Answers(events, answer))
        }
        _ => None,
    })
    .await;
    let (lost, other) = (page(&client, "T").await, page(&client, "OTHER").await);

    let waiting = {
        let lost = lost.clone();
        tokio::spawn(async move { lost.eval_isolated("silence").await })
    };
    // Not of the same page, so not lost with it.
    let unconcerned = {
        let other = other.clone();
        tokio::spawn(async move { other.eval_isolated("silence").await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    let crashing = soon(lost.eval_isolated("crash")).await;
    assert!(
        matches!(crashing, Err(CdpError::PageCrashed)),
        "{crashing:?}"
    );
    let waited = soon(waiting).await.expect("the task");
    assert!(matches!(waited, Err(CdpError::PageCrashed)), "{waited:?}");

    // It stays that way, for input as well, which the browser would take without a word.
    for _ in 0..2 {
        let again = soon(lost.eval_isolated("1")).await;
        assert!(matches!(again, Err(CdpError::PageCrashed)), "{again:?}");
    }
    let key = soon(lost.press_key("Enter")).await;
    assert!(matches!(key, Err(CdpError::PageCrashed)), "{key:?}");
    assert_eq!(soon(other.eval_isolated("1")).await.unwrap(), "alive");
    assert!(!unconcerned.is_finished());

    soon(lost.navigate("http://a.test/", WaitUntil::Load, PATIENCE))
        .await
        .expect("a navigation brings it back");
    assert_eq!(soon(lost.eval_isolated("1")).await.unwrap(), "alive");
}

#[tokio::test]
async fn a_crash_ends_a_navigation_at_every_stage() {
    // On its way: it was aborted, the browser says, and afterwards why. An answer without
    // a document is aborted as well, and that is all there is to it.
    for crashes in [true, false] {
        let client = browser(move |method, session, _| match method {
            "Page.navigate" => {
                let answer = json!({ "frameId": "T", "errorText": "net::ERR_ABORTED" });
                Some(Does::Answers(vec![], answer))
            }
            "Page.getFrameTree" if crashes => Some(Does::Nothing(vec![crashed(session)])),
            _ => None,
        })
        .await;
        let page = page(&client, "T").await;
        let outcome = soon(page.navigate("http://a.test/", WaitUntil::Load, PATIENCE)).await;
        match outcome {
            Err(CdpError::PageCrashed) if crashes => {}
            Err(CdpError::NavigationFailed { reason, .. }) if !crashes => {
                assert_eq!(reason, "net::ERR_ABORTED");
            }
            other => panic!("{other:?}"),
        }
    }

    // While the document loads, whichever way it was asked for.
    for method in ["Page.navigate", "Page.reload"] {
        let client = browser(move |asked, session, _| match asked {
            _ if asked == method => {
                let answer = json!({ "frameId": "T", "loaderId": "NEXT" });
                Some(Does::Answers(document("NEXT", None)[..2].to_vec(), answer))
            }
            // Asked by the test below, once the navigation is waiting for the page.
            "Page.stopLoading" => Some(Does::Answers(vec![crashed(session)], json!({}))),
            _ => None,
        })
        .await;
        let page = page(&client, "T").await;
        let moving = {
            let page = page.clone();
            tokio::spawn(async move {
                if method == "Page.navigate" {
                    page.navigate("http://a.test/", WaitUntil::Load, PATIENCE)
                        .await
                } else {
                    page.reload(false, WaitUntil::Load, PATIENCE).await
                }
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!moving.is_finished(), "{method}");
        page.send("Page.stopLoading", None).await.expect("sent");
        let outcome = soon(moving).await.expect("the task");
        assert!(
            matches!(outcome, Err(CdpError::PageCrashed)),
            "{method}: {outcome:?}"
        );
    }
}

#[tokio::test]
async fn a_lost_connection_fails_what_was_asked_at_once() {
    let client = browser(|method, _, params| match method {
        "Runtime.evaluate" if params["expression"] == "bye" => Some(Does::HangsUp),
        "Runtime.evaluate" => Some(Does::Nothing(vec![])),
        _ => None,
    })
    .await;
    let page = page(&client, "T").await;
    let waiting = {
        let page = page.clone();
        tokio::spawn(async move { page.eval_isolated("silence").await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    let started = Instant::now();
    for outcome in [page.eval_isolated("bye").await, waiting.await.unwrap()] {
        assert!(matches!(outcome, Err(CdpError::Closed)), "{outcome:?}");
    }
    // And whatever is asked from then on.
    let later = page.eval_isolated("1").await;
    assert!(matches!(later, Err(CdpError::Closed)), "{later:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(client.is_closed());
}
