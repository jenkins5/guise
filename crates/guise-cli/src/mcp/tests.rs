//! Tests of the protocol, driven without a browser: the API behind the tools is a
//! stand-in that records what it is asked and answers from a script.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::http::{Method, StatusCode, Uri, header};
use axum::response::IntoResponse;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

use super::*;

const SESSION: &str = "0b9f5a3e-7a52-4a0e-9c53-0d5b8f0f6a11";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n not really";

/// One request the stand-in API received.
type Asked = (String, String, Option<Value>);

/// An MCP server over a stand-in API, and what that API was asked.
struct Fixture {
    server: McpServer,
    asked: Arc<Mutex<Vec<Asked>>>,
}

impl Fixture {
    fn new() -> Self {
        Self::with_idle_ttl(Duration::from_secs(1800))
    }

    fn with_idle_ttl(ttl: Duration) -> Self {
        let asked: Arc<Mutex<Vec<Asked>>> = Arc::default();
        let log = Arc::clone(&asked);
        let api = Router::new().fallback(move |method: Method, uri: Uri, body: Bytes| {
            let log = Arc::clone(&log);
            async move {
                let body: Option<Value> = serde_json::from_slice(&body).ok();
                log.lock()
                    .unwrap()
                    .push((method.to_string(), uri.to_string(), body.clone()));
                // A request that is given up before it is answered leaves a note.
                let unanswered = GivenUp(Arc::clone(&log), uri.path().to_string());
                let answer = answer_of_the_api(&method, uri.path(), body.as_ref()).await;
                std::mem::forget(unanswered);
                answer
            }
        });
        Self {
            server: McpServer::new(api, ttl),
            asked,
        }
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }

    /// Calls a tool the modern way and returns its result.
    async fn call(&self, name: &str, arguments: Value) -> Value {
        let params = modern(json!({ "name": name, "arguments": arguments }));
        self.server
            .answer(Era::Modern, "tools/call", &params)
            .await
            .unwrap_or_else(|error| panic!("{name} was refused: {error:?}"))
    }

    /// Calls a tool that is expected to fail and returns what the model is told.
    async fn refusal(&self, name: &str, arguments: Value) -> String {
        let result = self.call(name, arguments).await;
        assert_eq!(result["isError"], true, "{name} did not fail: {result}");
        said(&result)
    }
}

/// Notes in the log of the stand-in API that a request to it was dropped unanswered.
struct GivenUp(Arc<Mutex<Vec<Asked>>>, String);

impl Drop for GivenUp {
    fn drop(&mut self) {
        let note = ("given up".to_string(), self.1.clone(), None);
        self.0.lock().unwrap().push(note);
    }
}

/// What the stand-in API answers. A navigation's URL chooses among the answers a real
/// one can give.
async fn answer_of_the_api(
    method: &Method,
    path: &str,
    body: Option<&Value>,
) -> axum::response::Response {
    let url = body
        .and_then(|body| body["url"].as_str())
        .unwrap_or_default();
    if path.ends_with("/screenshot") {
        return ([(header::CONTENT_TYPE, "image/png")], PNG).into_response();
    }
    if path.ends_with("/snapshot") {
        return axum::Json(json!({
            "url": "https://shop.example/", "title": "A \"shop\"",
            "outline": "- button \"Buy\" [ref=e1]\n", "elements": [{ "ref": "e1" }],
            "truncated": true,
        }))
        .into_response();
    }
    if path.contains("/content") {
        return axum::Json(json!({
            "url": "https://shop.example/", "title": "Shop", "content_type": "text/plain",
            "content": "# Shop", "total_chars": 9, "next_offset": 6,
        }))
        .into_response();
    }
    if path == "/v1/sessions" && method == Method::POST {
        let created = json!({
            "session_id": SESSION,
            "browser_id": "6d0a5a4c-58a5-4e7b-b9a2-7f1c3e7a9d10",
            "browser_context_id": "CTX",
            "browser_kind": "fingerprint_chromium",
            "isolation_mode": "dedicated",
            "persistent": false,
            "worker_seed": 7,
            "downloads": "save",
            "blocked_resource_types": ["image"],
            "exit": null,
            "profile": {
                "id": "f3b1a2c4-0000-4000-8000-000000000000",
                "seed": 42,
                "platform": "windows",
                "user_agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
                "screen": { "width": 1920, "height": 1080, "avail_width": 1920,
                            "avail_height": 1040, "device_scale_factor": 1.25, "color_depth": 24 },
                "locale_tz": { "timezone": "Europe/Berlin", "locale": "de-DE",
                               "accept_language": "de-DE,de;q=0.9", "geolocation": null },
                "webgl_mode": { "mode": "spoofed", "vendor": "a long story" },
            },
        });
        return (StatusCode::CREATED, axum::Json(created)).into_response();
    }
    match url {
        "https://brief.example/" => {
            tokio::time::sleep(Duration::from_millis(300)).await;
            StatusCode::NO_CONTENT.into_response()
        }
        "https://slow.example/" => {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            StatusCode::NO_CONTENT.into_response()
        }
        "https://refused.example/" => (
            StatusCode::BAD_GATEWAY,
            axum::Json(json!({
                "error": "navigation to `https://refused.example/` failed: net::ERR_TUNNEL_CONNECTION_FAILED",
                "proxy_error": "upstream refused the connection",
            })),
        )
            .into_response(),
        "https://gone.example/" => (
            StatusCode::NOT_FOUND,
            axum::Json(json!({ "error": format!("session {SESSION} not found") })),
        )
            .into_response(),
        "https://unreadable.example/" => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Failed to deserialize the JSON body into the target type: timeout_ms: invalid \
             type: string \"soon\", expected u64 at line 1 column 52",
        )
            .into_response(),
        "https://silent.example/" => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        "https://example.com/" => axum::Json(json!({
            "frameId": "F1", "loaderId": "L1", "isDownload": false, "outcome": "document",
        }))
        .into_response(),
        _ => StatusCode::NO_CONTENT.into_response(),
    }
}

/// Parameters as a modern client sends them.
fn modern(mut params: Value) -> Value {
    params["_meta"] = json!({ META_VERSION: "2026-07-28", META_CAPABILITIES: {} });
    params
}

/// The text of a tool result.
fn said(result: &Value) -> String {
    assert_eq!(
        result["content"].as_array().map(Vec::len),
        Some(1),
        "{result}"
    );
    assert_eq!(result["content"][0]["type"], "text", "{result}");
    result["content"][0]["text"]
        .as_str()
        .expect("text")
        .to_string()
}

fn request(id: Value, method: &str, params: Value) -> Message {
    Message::Request {
        id,
        method: method.to_string(),
        params,
    }
}

#[test]
fn messages_are_told_apart() {
    assert_eq!(
        parse(br#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"cursor":null}}"#),
        Ok(request(json!(1), "tools/list", json!({ "cursor": null })))
    );
    // Without parameters, and with a string for an id.
    assert_eq!(
        parse(br#"{"jsonrpc":"2.0","id":"a-1","method":"ping"}"#),
        Ok(request(json!("a-1"), "ping", Value::Null))
    );
    assert_eq!(
        parse(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
        Ok(Message::Notification {
            method: "notifications/initialized".to_string(),
            params: Value::Null,
        })
    );
    for answer in [
        r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"no"}}"#,
    ] {
        assert_eq!(parse(answer.as_bytes()), Ok(Message::Response), "{answer}");
    }
}

#[test]
fn what_is_no_message_is_refused_under_its_id_when_it_has_one() {
    let refused = |text: &str| parse(text.as_bytes()).expect_err(text);

    let (id, error) = refused("{ not json");
    assert_eq!((id, error.code), (None, code::PARSE_ERROR));

    for (text, id) in [
        (r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#, None),
        (r#""ping""#, None),
        (r#"{"id":1,"method":"ping"}"#, Some(json!(1))),
        (
            r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#,
            Some(json!(1)),
        ),
        (r#"{"jsonrpc":"2.0","id":1,"method":7}"#, Some(json!(1))),
        (r#"{"jsonrpc":"2.0","id":1}"#, Some(json!(1))),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":[1]}"#,
            Some(json!(1)),
        ),
        // Ids that are neither a string nor a whole number cannot be answered under.
        (r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#, None),
        (r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#, None),
        (r#"{"jsonrpc":"2.0","id":{"a":1},"method":"ping"}"#, None),
    ] {
        let (answer_under, error) = refused(text);
        assert_eq!(error.code, code::INVALID_REQUEST, "{text}");
        assert_eq!(answer_under, id, "{text}");
    }
}

#[test]
fn answers_carry_the_id_they_belong_to() {
    assert_eq!(
        response(Some(&json!(7)), Ok(json!({ "ok": true }))),
        json!({ "jsonrpc": "2.0", "id": 7, "result": { "ok": true } })
    );
    assert_eq!(
        response(
            Some(&json!("x")),
            Err(RpcError::unsupported_version("1999-01-01"))
        ),
        json!({
            "jsonrpc": "2.0",
            "id": "x",
            "error": {
                "code": -32022,
                "message": "Unsupported protocol version: 1999-01-01",
                "data": {
                    "supported": ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"],
                    "requested": "1999-01-01",
                },
            },
        })
    );
    // Nothing to answer under: the message has no `id` at all, rather than a null one.
    let nameless = response(None, Err(RpcError::new(code::PARSE_ERROR, "Parse error")));
    assert_eq!(
        nameless,
        json!({ "jsonrpc": "2.0", "error": { "code": -32700, "message": "Parse error" } })
    );
}

#[tokio::test]
async fn a_modern_client_is_told_who_the_server_is_without_a_handshake() {
    let fixture = Fixture::new();
    let result = fixture
        .server
        .answer(Era::Modern, "server/discover", &modern(json!({})))
        .await
        .expect("discover");

    assert_eq!(result["resultType"], "complete");
    assert_eq!(
        result["supportedVersions"],
        json!([
            "2026-07-28",
            "2025-11-25",
            "2025-06-18",
            "2025-03-26",
            "2024-11-05"
        ])
    );
    assert_eq!(result["capabilities"], json!({ "tools": {} }));
    assert_eq!(result["cacheScope"], "public");
    assert!(result["ttlMs"].as_u64().is_some());
    assert_eq!(
        result["_meta"][META_SERVER_INFO],
        json!({ "name": "guise", "version": env!("CARGO_PKG_VERSION") })
    );
    assert!(
        result["instructions"]
            .as_str()
            .unwrap()
            .contains("session_open")
    );
    assert!(fixture.asked().is_empty());
}

#[tokio::test]
async fn a_modern_request_has_to_say_what_it_speaks() {
    let fixture = Fixture::new();
    let refused = async |params: Value| {
        fixture
            .server
            .answer(Era::Modern, "tools/list", &params)
            .await
            .expect_err("refused")
    };

    // Nothing at all, and each required part missing or of the wrong kind.
    for params in [
        Value::Null,
        json!({}),
        json!({ "_meta": {} }),
        json!({ "_meta": { META_CAPABILITIES: {} } }),
        json!({ "_meta": { META_VERSION: 20260728, META_CAPABILITIES: {} } }),
        json!({ "_meta": { META_VERSION: "2026-07-28" } }),
        json!({ "_meta": { META_VERSION: "2026-07-28", META_CAPABILITIES: [] } }),
    ] {
        let error = refused(params.clone()).await;
        assert_eq!(error.code, code::INVALID_PARAMS, "{params}");
    }

    // A version this server does not serve that way, be it unknown or a legacy one.
    for version in ["2030-01-01", "2025-11-25", ""] {
        let error = refused(json!({
            "_meta": { META_VERSION: version, META_CAPABILITIES: {} }
        }))
        .await;
        assert_eq!(error.code, code::UNSUPPORTED_PROTOCOL_VERSION, "{version}");
        let data = error.data.expect("data");
        assert_eq!(data["requested"], version);
        assert_eq!(data["supported"][0], "2026-07-28");
    }

    // The check comes before the method is looked at, so an unknown method does not
    // hide it.
    let error = fixture
        .server
        .answer(Era::Modern, "no/such", &json!({}))
        .await
        .expect_err("refused");
    assert_eq!(error.code, code::INVALID_PARAMS);
}

#[tokio::test]
async fn each_generation_has_its_own_methods() {
    let fixture = Fixture::new();
    let server = &fixture.server;
    let unknown = |outcome: Result<Value, RpcError>| {
        assert_eq!(outcome.expect_err("unknown").code, code::METHOD_NOT_FOUND);
    };

    // What the handshake generation had is gone from the modern one.
    let handshake = modern(json!({ "protocolVersion": "2025-11-25" }));
    unknown(server.answer(Era::Modern, "initialize", &handshake).await);
    unknown(server.answer(Era::Modern, "ping", &modern(json!({}))).await);
    // And the other way round.
    unknown(
        server
            .answer(Era::Legacy, "server/discover", &json!({}))
            .await,
    );
    // What this server does not offer in either.
    unknown(
        server
            .answer(Era::Modern, "resources/list", &modern(json!({})))
            .await,
    );
    unknown(
        server
            .answer(Era::Legacy, "prompts/list", &Value::Null)
            .await,
    );

    assert_eq!(
        server.answer(Era::Legacy, "ping", &Value::Null).await,
        Ok(json!({}))
    );
}

#[tokio::test]
async fn the_handshake_settles_on_a_version_both_speak() {
    let fixture = Fixture::new();
    let initialize = async |params: Value| {
        fixture
            .server
            .answer(Era::Legacy, "initialize", &params)
            .await
    };

    for version in LEGACY_VERSIONS {
        let result = initialize(json!({
            "protocolVersion": version,
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "1" },
        }))
        .await
        .expect("initialize");
        assert_eq!(result["protocolVersion"], version);
        assert_eq!(result["capabilities"], json!({ "tools": {} }));
        assert_eq!(result["serverInfo"]["name"], "guise");
        assert!(result["instructions"].is_string());
        // A legacy result is not dressed as a modern one.
        assert!(result.get("resultType").is_none());
        assert!(result.get("_meta").is_none());
    }

    // A version from the future, or the modern one asked for the old way: the newest
    // version there is a handshake for, which the client may take or leave.
    for version in ["2030-01-01", "2026-07-28", "banana"] {
        let result = initialize(json!({ "protocolVersion": version }))
            .await
            .expect("initialize");
        assert_eq!(result["protocolVersion"], "2025-11-25", "{version}");
    }

    for params in [
        Value::Null,
        json!({}),
        json!({ "protocolVersion": 20251125 }),
    ] {
        let error = initialize(params.clone()).await.expect_err("refused");
        assert_eq!(error.code, code::INVALID_PARAMS, "{params}");
    }
}

#[tokio::test]
async fn the_tools_are_listed_the_same_way_every_time() {
    let fixture = Fixture::new();
    let server = &fixture.server;
    let listed = server
        .answer(Era::Modern, "tools/list", &modern(json!({})))
        .await
        .expect("tools/list");
    assert_eq!(listed["resultType"], "complete");
    assert_eq!(listed["cacheScope"], "public");
    assert!(listed["ttlMs"].as_u64().is_some());

    let tools = listed["tools"].as_array().expect("tools");
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "session_open",
            "session_list",
            "session_close",
            "navigate",
            "go_back",
            "go_forward",
            "reload",
            "evaluate",
            "snapshot",
            "read_page",
            "screenshot",
            "click",
            "mouse_move",
            "scroll",
            "fill",
            "select_option",
            "file_put",
            "upload_file",
            "download_list",
            "download_get",
            "wait_for",
            "type_text",
            "press_key",
            "page_list",
            "page_open",
            "page_close",
            "frame_list",
            "cookies_get",
            "cookies_set",
            "cookies_clear",
            "dialog_list",
        ]
    );

    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        assert!(
            (1..=128).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)),
            "{name}"
        );
        assert!(
            tool["description"]
                .as_str()
                .is_some_and(|text| text.len() > 20),
            "{name}"
        );
        assert!(
            tool["title"].as_str().is_some_and(|text| !text.is_empty()),
            "{name}"
        );

        let input = &tool["inputSchema"];
        assert_eq!(input["type"], "object", "{name}");
        assert_eq!(input["additionalProperties"], false, "{name}");
        let properties = input["properties"].as_object().expect("properties");
        for (argument, schema) in properties {
            assert!(schema["type"].is_string(), "{name}.{argument}");
            assert!(
                schema["description"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty()),
                "{name}.{argument}"
            );
        }
        for required in input["required"].as_array().into_iter().flatten() {
            assert!(
                properties.contains_key(required.as_str().unwrap()),
                "{name}: {required}"
            );
        }
        // Every tool but the two about sessions as a whole acts on one.
        let on_a_session = !matches!(name, "session_open" | "session_list");
        assert_eq!(
            input["required"]
                .as_array()
                .is_some_and(|required| required.contains(&json!("session_id"))),
            on_a_session,
            "{name}"
        );

        let hints = &tool["annotations"];
        assert!(
            hints["readOnlyHint"].is_boolean() && hints["openWorldHint"].is_boolean(),
            "{name}"
        );
        assert_eq!(
            hints.get("destructiveHint").is_some(),
            hints["readOnlyHint"] == false,
            "{name}"
        );
    }

    // The same list for a legacy client, without what only a modern result has.
    let legacy = server
        .answer(Era::Legacy, "tools/list", &Value::Null)
        .await
        .expect("tools/list");
    assert_eq!(legacy, json!({ "tools": tools }));
    // And the same again when asked again.
    let again = server
        .answer(
            Era::Modern,
            "tools/list",
            &modern(json!({ "cursor": null })),
        )
        .await;
    assert_eq!(again, Ok(listed));

    // There is one page, so no cursor leads anywhere.
    let error = server
        .answer(Era::Legacy, "tools/list", &json!({ "cursor": "next" }))
        .await
        .expect_err("refused");
    assert_eq!(error.code, code::INVALID_PARAMS);
}

#[tokio::test]
async fn opening_a_session_says_how_long_it_lasts() {
    let description = async |ttl: u64| {
        let fixture = Fixture::with_idle_ttl(Duration::from_secs(ttl));
        let listed = fixture
            .server
            .answer(Era::Legacy, "tools/list", &Value::Null)
            .await
            .expect("tools/list");
        listed["tools"][0]["description"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(
        description(1800)
            .await
            .contains("unused for 30 minutes is closed")
    );
    assert!(
        description(60)
            .await
            .contains("unused for a minute is closed")
    );
    assert!(
        description(90)
            .await
            .contains("unused for 90 seconds is closed")
    );
    assert!(description(0).await.contains("nothing else closes it"));
}

#[tokio::test]
async fn every_tool_asks_the_api_what_its_http_call_would() {
    let page = "8F3A0C1D2B4E5F60718293A4B5C6D7E8";
    let on_session = |rest: &str| format!("/v1/sessions/{SESSION}{rest}");
    let on_page = |rest: &str| format!("/v1/sessions/{SESSION}/pages/{page}{rest}");

    let cases: Vec<(&str, Value, &str, String, Option<Value>)> = vec![
        // The body of these two is the file itself.
        (
            "file_put",
            json!({ "session_id": SESSION, "name": "r\u{e9}sum\u{e9} 1/2.txt", "text": "[1, 2]" }),
            "PUT",
            on_session("/files/r%C3%A9sum%C3%A9%201%2F2%2Etxt"),
            Some(json!([1, 2])),
        ),
        (
            "file_put",
            json!({ "session_id": SESSION, "name": "a", "base64": "eyJhIjogMX0=" }),
            "PUT",
            on_session("/files/a"),
            Some(json!({ "a": 1 })),
        ),
        (
            "upload_file",
            json!({ "session_id": SESSION, "selector": "input[type=file]", "files": ["a", "b/c.pdf"] }),
            "POST",
            on_session("/element"),
            Some(json!({
                "action": "upload", "selector": "input[type=file]", "files": ["a", "b/c.pdf"],
            })),
        ),
        (
            "download_list",
            json!({ "session_id": SESSION }),
            "GET",
            on_session("/downloads"),
            None,
        ),
        (
            "download_get",
            json!({ "session_id": SESSION, "seq": 2 }),
            "GET",
            on_session("/downloads/2?timeout_ms=30000&max_chars=20000"),
            None,
        ),
        (
            "download_get",
            json!({ "session_id": SESSION, "seq": 1, "timeout_ms": 0, "max_chars": 5 }),
            "GET",
            on_session("/downloads/1?timeout_ms=0&max_chars=5"),
            None,
        ),
        (
            "session_open",
            json!({}),
            "POST",
            "/v1/sessions".to_string(),
            Some(json!({ "generate_options": {} })),
        ),
        (
            "session_open",
            json!({
                "proxy": "socks5://u:p@127.0.0.1:1080", "platform": "windows",
                "timezone": "Europe/Berlin", "locale": "de-DE", "seed": 42,
                "profile_dir": "work", "dialogs": "dismiss", "downloads": "save",
                "blocked_resource_types": ["image", "font"], "blocked_domains": ["ads.example"],
            }),
            "POST",
            "/v1/sessions".to_string(),
            Some(json!({
                "proxy": "socks5://u:p@127.0.0.1:1080",
                "generate_options": {
                    "platform": "windows", "timezone": "Europe/Berlin", "locale": "de-DE", "seed": 42,
                },
                "profile_dir": "work", "dialogs": "dismiss", "downloads": "save",
                "blocked_resource_types": ["image", "font"], "blocked_domains": ["ads.example"],
            })),
        ),
        (
            "session_list",
            json!({}),
            "GET",
            "/v1/sessions".to_string(),
            None,
        ),
        (
            "session_close",
            json!({ "session_id": SESSION }),
            "DELETE",
            on_session(""),
            None,
        ),
        (
            "navigate",
            json!({ "session_id": SESSION, "url": "https://example.org/" }),
            "POST",
            on_session("/navigate"),
            Some(json!({ "url": "https://example.org/" })),
        ),
        (
            "navigate",
            json!({
                "session_id": SESSION, "page_id": page, "url": "https://example.org/",
                "wait_until": "commit", "timeout_ms": 5000,
            }),
            "POST",
            on_page("/navigate"),
            Some(
                json!({ "url": "https://example.org/", "wait_until": "commit", "timeout_ms": 5000 }),
            ),
        ),
        (
            "go_back",
            json!({ "session_id": SESSION }),
            "POST",
            on_session("/back"),
            Some(json!({})),
        ),
        (
            "go_forward",
            json!({ "session_id": SESSION, "page_id": page, "wait_until": "commit" }),
            "POST",
            on_page("/forward"),
            Some(json!({ "wait_until": "commit" })),
        ),
        (
            "reload",
            json!({ "session_id": SESSION, "ignore_cache": true, "timeout_ms": 5000 }),
            "POST",
            on_session("/reload"),
            Some(json!({ "ignore_cache": true, "timeout_ms": 5000 })),
        ),
        (
            "evaluate",
            json!({ "session_id": SESSION, "expression": "1 + 1" }),
            "POST",
            on_session("/eval"),
            Some(json!({ "expression": "1 + 1" })),
        ),
        (
            "evaluate",
            json!({ "session_id": SESSION, "page_id": page, "expression": "1", "frame_id": "F2" }),
            "POST",
            on_page("/eval"),
            Some(json!({ "expression": "1", "frame": "F2" })),
        ),
        (
            "screenshot",
            json!({ "session_id": SESSION }),
            "GET",
            on_session("/screenshot"),
            None,
        ),
        (
            "screenshot",
            json!({ "session_id": SESSION, "page_id": page }),
            "GET",
            on_page("/screenshot"),
            None,
        ),
        (
            "click",
            json!({ "session_id": SESSION, "x": 10, "y": 20.5 }),
            "POST",
            on_session("/mouse"),
            Some(json!({ "action": "click", "x": 10, "y": 20.5 })),
        ),
        (
            "click",
            json!({
                "session_id": SESSION, "page_id": page, "x": 1, "y": 2,
                "button": "right", "click_count": 2,
            }),
            "POST",
            on_page("/mouse"),
            Some(json!({ "action": "click", "x": 1, "y": 2, "button": "right", "click_count": 2 })),
        ),
        (
            "click",
            json!({ "session_id": SESSION, "ref": "e12", "click_count": 2 }),
            "POST",
            on_session("/element"),
            Some(json!({ "action": "click", "ref": "e12", "click_count": 2 })),
        ),
        (
            "click",
            json!({
                "session_id": SESSION, "page_id": page, "selector": "#go", "frame_id": "F2",
                "timeout_ms": 500, "button": "middle",
            }),
            "POST",
            on_page("/element"),
            Some(json!({
                "action": "click", "selector": "#go", "frame": "F2", "timeout_ms": 500,
                "button": "middle",
            })),
        ),
        (
            "snapshot",
            json!({ "session_id": SESSION }),
            "GET",
            on_session("/snapshot"),
            None,
        ),
        (
            "snapshot",
            json!({
                "session_id": SESSION, "page_id": page, "interactive_only": true, "max_chars": 900,
            }),
            "GET",
            on_page("/snapshot?interactive_only=true&max_chars=900"),
            None,
        ),
        (
            "read_page",
            json!({ "session_id": SESSION, "main_only": true }),
            "GET",
            on_session("/content?main_only=true&max_chars=50000"),
            None,
        ),
        (
            "read_page",
            json!({
                "session_id": SESSION, "page_id": page, "selector": "a&b=c #d", "format": "text",
                "offset": 10, "max_chars": 5, "frame_id": "F2",
            }),
            "GET",
            on_page(
                "/content?format=text&frame=F2&max_chars=5&offset=10&selector=a%26b%3Dc%20%23d",
            ),
            None,
        ),
        (
            "mouse_move",
            json!({ "session_id": SESSION, "selector": "nav" }),
            "POST",
            on_session("/element"),
            Some(json!({ "action": "hover", "selector": "nav" })),
        ),
        (
            "fill",
            json!({ "session_id": SESSION, "ref": "e3", "text": "", "delay_ms": 10 }),
            "POST",
            on_session("/element"),
            Some(json!({ "action": "fill", "ref": "e3", "text": "", "delay_ms": 10 })),
        ),
        (
            "select_option",
            json!({ "session_id": SESSION, "ref": "e3", "options": ["M"] }),
            "POST",
            on_session("/element"),
            Some(json!({ "action": "select", "ref": "e3", "options": ["M"] })),
        ),
        (
            "wait_for",
            json!({ "session_id": SESSION, "selector": ".done", "state": "hidden" }),
            "POST",
            on_session("/element"),
            Some(json!({ "action": "wait", "selector": ".done", "state": "hidden" })),
        ),
        (
            "mouse_move",
            json!({ "session_id": SESSION, "x": 300, "y": 200 }),
            "POST",
            on_session("/mouse"),
            Some(json!({ "action": "move", "to_x": 300, "to_y": 200 })),
        ),
        (
            "scroll",
            json!({ "session_id": SESSION, "x": 5, "y": 6, "delta_y": 100, "delta_x": -3 }),
            "POST",
            on_session("/mouse"),
            Some(json!({ "action": "wheel", "x": 5, "y": 6, "delta_y": 100, "delta_x": -3 })),
        ),
        (
            "type_text",
            json!({ "session_id": SESSION, "text": "hello", "delay_ms": 0 }),
            "POST",
            on_session("/keyboard"),
            Some(json!({ "action": "type", "text": "hello", "delay_ms": 0 })),
        ),
        (
            "press_key",
            json!({ "session_id": SESSION, "page_id": page, "key": "Enter" }),
            "POST",
            on_page("/keyboard"),
            Some(json!({ "action": "press", "key": "Enter" })),
        ),
        (
            "page_list",
            json!({ "session_id": SESSION }),
            "GET",
            on_session("/pages"),
            None,
        ),
        (
            "page_open",
            json!({ "session_id": SESSION }),
            "POST",
            on_session("/pages"),
            None,
        ),
        (
            "page_close",
            json!({ "session_id": SESSION, "page_id": page }),
            "DELETE",
            on_page(""),
            None,
        ),
        (
            "frame_list",
            json!({ "session_id": SESSION }),
            "GET",
            on_session("/frames"),
            None,
        ),
        (
            "frame_list",
            json!({ "session_id": SESSION, "page_id": page }),
            "GET",
            on_page("/frames"),
            None,
        ),
        (
            "cookies_get",
            json!({ "session_id": SESSION }),
            "GET",
            on_session("/cookies"),
            None,
        ),
        (
            "cookies_set",
            json!({ "session_id": SESSION, "cookies": [{ "name": "a", "value": "b", "domain": "example.com" }] }),
            "POST",
            on_session("/cookies"),
            Some(json!({ "cookies": [{ "name": "a", "value": "b", "domain": "example.com" }] })),
        ),
        (
            "cookies_clear",
            json!({ "session_id": SESSION }),
            "DELETE",
            on_session("/cookies"),
            None,
        ),
        (
            "dialog_list",
            json!({ "session_id": SESSION }),
            "GET",
            on_session("/dialogs"),
            None,
        ),
    ];

    let fixture = Fixture::new();
    let mut seen = std::collections::HashSet::new();
    for (tool, arguments, method, path, body) in cases {
        let result = fixture.call(tool, arguments.clone()).await;
        assert_eq!(result["isError"], false, "{tool} {arguments}: {result}");
        let asked = fixture.asked().pop().expect("the API was asked");
        assert_eq!(
            asked,
            (method.to_string(), path, body),
            "{tool} {arguments}"
        );
        seen.insert(tool);
    }

    // No tool is left out above.
    let listed = fixture
        .server
        .answer(Era::Legacy, "tools/list", &Value::Null)
        .await
        .unwrap();
    for tool in listed["tools"].as_array().unwrap() {
        assert!(
            seen.contains(tool["name"].as_str().unwrap()),
            "{} is not covered",
            tool["name"]
        );
    }
}

#[tokio::test]
async fn an_element_is_named_in_one_way_only() {
    let fixture = Fixture::new();
    let refused = async |tool: &str, mut arguments: Value| {
        arguments["session_id"] = json!(SESSION);
        fixture.refusal(tool, arguments).await
    };
    for (tool, arguments, why) in [
        ("click", json!({}), "say where"),
        ("click", json!({ "x": 1 }), "say where"),
        ("click", json!({ "ref": "e1", "x": 1, "y": 2 }), "not both"),
        ("click", json!({ "ref": "e1", "selector": "a" }), "not both"),
        (
            "click",
            json!({ "x": 1, "y": 2, "frame_id": "F2" }),
            "leave out `frame_id`",
        ),
        ("mouse_move", json!({ "y": 2 }), "say where"),
        ("fill", json!({ "text": "x" }), "say which element"),
        ("fill", json!({ "ref": "e1" }), "needs a `text`"),
        (
            "select_option",
            json!({ "ref": "e1", "options": [1] }),
            "options[0]",
        ),
        (
            "wait_for",
            json!({ "ref": "e1", "state": "gone" }),
            "has to be one of",
        ),
        (
            "snapshot",
            json!({ "interactive_only": "yes" }),
            "true or false",
        ),
        (
            "read_page",
            json!({ "selector": "p", "main_only": true }),
            "not both",
        ),
    ] {
        let said = refused(tool, arguments.clone()).await;
        assert!(said.contains(why), "{tool} {arguments}: {said}");
    }
    assert!(fixture.asked().is_empty());
}

#[tokio::test]
async fn the_answer_of_the_api_becomes_the_result_of_the_tool() {
    let fixture = Fixture::new();
    let on = |url: &str| json!({ "session_id": SESSION, "url": url });

    // JSON is passed on as it is.
    let loaded = fixture.call("navigate", on("https://example.com/")).await;
    assert_eq!(loaded["isError"], false);
    assert_eq!(loaded["resultType"], "complete");
    assert_eq!(
        serde_json::from_str::<Value>(&said(&loaded)).unwrap(),
        json!({ "frameId": "F1", "loaderId": "L1", "isDownload": false, "outcome": "document" })
    );

    // An answer without a body is put into a word.
    assert_eq!(
        said(
            &fixture
                .call("session_close", json!({ "session_id": SESSION }))
                .await
        ),
        "Session closed."
    );
    assert_eq!(
        said(
            &fixture
                .call("click", json!({ "session_id": SESSION, "x": 1, "y": 2 }))
                .await
        ),
        "Clicked."
    );

    // A page is read as text, not as a string in JSON.
    let read = fixture
        .call("snapshot", json!({ "session_id": SESSION }))
        .await;
    let read = said(&read);
    assert!(
        read.starts_with(
            "Page: \"A \\\"shop\\\"\"\nURL: https://shop.example/\n\n- button \"Buy\" [ref=e1]\n(cut off"
        ),
        "{read}"
    );

    let text = fixture
        .call("read_page", json!({ "session_id": SESSION }))
        .await;
    assert_eq!(
        said(&text),
        "Page: \"Shop\"\nURL: https://shop.example/\nType: text/plain\n\n# Shop\n\n\
         (cut off here, 6 of 9 characters in: go on with `offset` 6)\n"
    );

    // A picture is a picture.
    let shot = fixture
        .call("screenshot", json!({ "session_id": SESSION }))
        .await;
    assert_eq!(shot["isError"], false);
    assert_eq!(
        shot["content"],
        json!([{ "type": "image", "mimeType": "image/png", "data": BASE64.encode(PNG) }])
    );

    // A new session is summed up: the profile itself is far longer than what it says
    // that matters to a model.
    let opened = fixture.call("session_open", json!({})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&said(&opened)).unwrap(),
        json!({
            "session_id": SESSION,
            "browser_kind": "fingerprint_chromium",
            "isolation_mode": "dedicated",
            "persistent": false,
            "identity": {
                "seed": 42,
                "platform": "windows",
                "user_agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
                "timezone": "Europe/Berlin",
                "locale": "de-DE",
                "accept_language": "de-DE,de;q=0.9",
                "screen": { "width": 1920, "height": 1080, "device_scale_factor": 1.25 },
            },
            "downloads": "save",
            "blocked_resource_types": ["image"],
        })
    );
}

#[tokio::test]
async fn a_failure_of_the_api_is_told_to_the_model_in_the_result() {
    let fixture = Fixture::new();
    let failure = async |url: &str| {
        fixture
            .refusal("navigate", json!({ "session_id": SESSION, "url": url }))
            .await
    };

    assert_eq!(
        failure("https://refused.example/").await,
        "navigation to `https://refused.example/` failed: net::ERR_TUNNEL_CONNECTION_FAILED\n\
         The session's proxy reported: upstream refused the connection"
    );
    assert_eq!(
        failure("https://gone.example/").await,
        format!("session {SESSION} not found")
    );
    // Where in a JSON body the caller never wrote something went wrong is left out.
    assert_eq!(
        failure("https://unreadable.example/").await,
        "timeout_ms: invalid type: string \"soon\", expected u64"
    );
    assert_eq!(
        failure("https://silent.example/").await,
        "the request failed with status 500 Internal Server Error"
    );
}

#[test]
fn only_a_place_in_a_body_is_cut_from_what_the_api_said() {
    assert_eq!(failure_text(b"  plain words \n"), "plain words");
    assert_eq!(
        failure_text(b"met him at line 3 of the queue"),
        "met him at line 3 of the queue"
    );
    assert_eq!(failure_text(b"bad value at line 1 column 9"), "bad value");
    assert_eq!(failure_text(br#"{"error": 5}"#), r#"{"error": 5}"#);
    assert_eq!(failure_text(b""), "");
}

#[tokio::test]
async fn arguments_are_checked_before_the_api_is_asked() {
    let fixture = Fixture::new();
    let cases = [
        (
            "navigate",
            json!({ "session_id": SESSION }),
            "`navigate` needs a `url`",
        ),
        (
            "navigate",
            json!({ "url": "https://example.com/" }),
            "`navigate` needs a `session_id`",
        ),
        // `null` is an argument left out.
        (
            "navigate",
            json!({ "session_id": SESSION, "url": null }),
            "`navigate` needs a `url`",
        ),
        (
            "navigate",
            json!({ "session_id": SESSION, "url": "https://example.com/", "wait": "load" }),
            "`wait` is not an argument of `navigate`, which takes `session_id`, `url`, `wait_until`, `timeout_ms`, `page_id`",
        ),
        (
            "session_list",
            json!({ "all": true }),
            "`session_list` takes no arguments, but was given `all`",
        ),
        (
            "navigate",
            json!({ "session_id": SESSION, "url": 5 }),
            "`url` has to be a string, but is 5",
        ),
        (
            "navigate",
            json!({ "session_id": SESSION, "url": "https://example.com/", "wait_until": "idle" }),
            "`wait_until` has to be one of \"commit\", \"domcontentloaded\", \"load\", but is \"idle\"",
        ),
        (
            "navigate",
            json!({ "session_id": SESSION, "url": "https://example.com/", "timeout_ms": 0 }),
            "`timeout_ms` has to be 1 or more, but is 0",
        ),
        (
            "navigate",
            json!({ "session_id": SESSION, "url": "https://example.com/", "timeout_ms": 1.5 }),
            "`timeout_ms` has to be a whole number, but is 1.5",
        ),
        (
            "session_open",
            json!({ "seed": -1 }),
            "`seed` has to be 0 or more, but is -1",
        ),
        (
            "click",
            json!({ "session_id": SESSION, "x": "10", "y": 2 }),
            "`x` has to be a number, but is \"10\"",
        ),
        (
            "session_open",
            json!({ "blocked_resource_types": "image" }),
            "`blocked_resource_types` has to be a list, but is \"image\"",
        ),
        (
            "session_open",
            json!({ "blocked_resource_types": ["image", "video"] }),
            "`blocked_resource_types[1]` has to be one of \"image\", \"media\", \"font\", \"stylesheet\", \"script\", \"xhr\", \"ping\", \"other\", but is \"video\"",
        ),
        (
            "cookies_set",
            json!({ "session_id": SESSION, "cookies": ["a=b"] }),
            "`cookies[0]` has to be an object, but is \"a=b\"",
        ),
        (
            "page_close",
            json!({ "session_id": SESSION }),
            "`page_close` needs a `page_id`",
        ),
    ];
    for (tool, arguments, expected) in cases {
        assert_eq!(
            fixture.refusal(tool, arguments.clone()).await,
            expected,
            "{tool} {arguments}"
        );
    }
    assert!(fixture.asked().is_empty(), "{:?}", fixture.asked());
}

#[tokio::test]
async fn an_id_cannot_name_another_part_of_the_api() {
    let fixture = Fixture::new();
    for session in [
        "",
        "abc",
        "../../health",
        "0b9f5a3e-7a52-4a0e-9c53-0d5b8f0f6a11/../other",
        "0b9f5a3e-7a52-4a0e-9c53-0d5b8f0f6a11?x=1",
        "0b9f5a3e-7a52-4a0e-9c53-0d5b8f0f6a11 ",
    ] {
        let said = fixture
            .refusal("session_close", json!({ "session_id": session }))
            .await;
        assert_eq!(
            said,
            format!(
                "`{session}` is not a session id: pass the `session_id` that `session_open` returned"
            )
        );
    }
    for page in ["", "..", "A/../B", "A?b", "A B", "A%2FB", "é"] {
        for tool in ["page_close", "screenshot"] {
            let said = fixture
                .refusal(tool, json!({ "session_id": SESSION, "page_id": page }))
                .await;
            assert_eq!(
                said,
                format!("`{page}` is not a page id: pass a `page_id` that `page_list` gives")
            );
        }
    }
    assert!(fixture.asked().is_empty(), "{:?}", fixture.asked());

    // A session id in another spelling is the same session.
    let braced = format!("{{{}}}", SESSION.to_uppercase());
    fixture
        .call("session_close", json!({ "session_id": braced }))
        .await;
    assert_eq!(
        fixture.asked().pop().unwrap().1,
        format!("/v1/sessions/{SESSION}")
    );
}

#[tokio::test]
async fn what_is_no_tool_call_is_an_error_of_the_protocol() {
    let fixture = Fixture::new();
    for params in [
        json!({}),
        json!({ "name": 5 }),
        json!({ "name": "no_such_tool" }),
        json!({ "name": "session_list", "arguments": [] }),
        json!({ "name": "session_list", "arguments": "none" }),
    ] {
        let error = fixture
            .server
            .answer(Era::Modern, "tools/call", &modern(params.clone()))
            .await
            .expect_err("refused");
        assert_eq!(error.code, code::INVALID_PARAMS, "{params}");
    }
    let error = fixture
        .server
        .answer(
            Era::Legacy,
            "tools/call",
            &json!({ "name": "no_such_tool" }),
        )
        .await
        .expect_err("refused");
    assert_eq!(error.message, "Unknown tool: no_such_tool");
    assert!(fixture.asked().is_empty());

    // Arguments may be left out, or be null, for a tool that needs none; a legacy
    // result has only what that generation knew.
    for params in [
        json!({ "name": "session_list" }),
        json!({ "name": "session_list", "arguments": null }),
    ] {
        let result = fixture
            .server
            .answer(Era::Legacy, "tools/call", &params)
            .await
            .expect("called");
        assert_eq!(
            result,
            json!({ "content": [{ "type": "text", "text": "No sessions." }], "isError": false })
        );
    }
}

/// A client at the other end of the pipes of [`serve_stdio`].
struct Pipe {
    to_server: Option<DuplexStream>,
    from_server: tokio::io::Lines<BufReader<DuplexStream>>,
    served: tokio::task::JoinHandle<()>,
    asked: Arc<Mutex<Vec<Asked>>>,
}

impl Pipe {
    fn open() -> Self {
        let fixture = Fixture::new();
        let (to_server, input) = tokio::io::duplex(1 << 16);
        let (output, from_server) = tokio::io::duplex(1 << 16);
        Self {
            to_server: Some(to_server),
            from_server: BufReader::new(from_server).lines(),
            served: tokio::spawn(serve_stdio(fixture.server, input, output)),
            asked: fixture.asked,
        }
    }

    async fn write(&mut self, line: &str) {
        let to_server = self.to_server.as_mut().expect("input is open");
        to_server.write_all(line.as_bytes()).await.unwrap();
        to_server.write_all(b"\n").await.unwrap();
    }

    async fn send(&mut self, message: Value) {
        self.write(&message.to_string()).await;
    }

    /// The next line the server writes, which has to be one JSON object.
    async fn next(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(10), self.from_server.next_line())
            .await
            .expect("an answer in time")
            .unwrap()
            .expect("the output is still open");
        let message: Value =
            serde_json::from_str(&line).unwrap_or_else(|_| panic!("not JSON: {line}"));
        assert!(message.is_object(), "{line}");
        assert_eq!(message["jsonrpc"], "2.0", "{line}");
        message
    }

    /// Sends a request and returns its answer.
    async fn ask(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await;
        let answer = self.next().await;
        assert_eq!(answer["id"], id, "{answer}");
        answer
    }

    /// Closes the input and returns whatever the server still writes before it ends.
    async fn finish(mut self) -> Vec<Value> {
        drop(self.to_server.take());
        let mut rest = Vec::new();
        while let Some(line) = self.from_server.next_line().await.unwrap() {
            rest.push(serde_json::from_str(&line).unwrap_or_else(|_| panic!("not JSON: {line}")));
        }
        self.served.await.expect("the server ended");
        rest
    }
}

#[tokio::test]
async fn a_modern_client_talks_over_the_pipes_without_a_handshake() {
    let mut pipe = Pipe::open();
    let discovered = pipe.ask(1, "server/discover", modern(json!({}))).await;
    assert_eq!(discovered["result"]["resultType"], "complete");

    let listed = pipe.ask(2, "tools/list", modern(json!({}))).await;
    assert_eq!(listed["result"]["tools"][0]["name"], "session_open");

    let called = pipe
        .ask(
            3,
            "tools/call",
            modern(json!({ "name": "session_close", "arguments": { "session_id": SESSION } })),
        )
        .await;
    assert_eq!(said(&called["result"]), "Session closed.");

    assert!(pipe.finish().await.is_empty());
}

#[tokio::test]
async fn a_legacy_client_has_to_begin_with_the_handshake() {
    let mut pipe = Pipe::open();

    // Before it, a request that names no version belongs to neither generation. The
    // answer is what a client trying the modern way first takes as "use that way".
    let early = pipe.ask(1, "tools/list", json!({})).await;
    assert_eq!(early["error"]["code"], code::INVALID_PARAMS);
    assert!(
        early["error"]["message"]
            .as_str()
            .unwrap()
            .contains("initialize")
    );
    let early = pipe
        .ask(2, "tools/call", json!({ "name": "session_list" }))
        .await;
    assert_eq!(early["error"]["code"], code::INVALID_PARAMS);
    // Asking whether the server is there is allowed at any time.
    assert_eq!(pipe.ask(3, "ping", Value::Null).await["result"], json!({}));

    // A handshake that fails changes nothing.
    assert_eq!(
        pipe.ask(4, "initialize", json!({})).await["error"]["code"],
        code::INVALID_PARAMS
    );
    assert_eq!(
        pipe.ask(5, "tools/list", json!({})).await["error"]["code"],
        code::INVALID_PARAMS
    );

    let shaken = pipe
        .ask(
            6,
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {} }),
        )
        .await;
    assert_eq!(shaken["result"]["protocolVersion"], "2025-06-18");
    pipe.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;

    let listed = pipe.ask(7, "tools/list", json!({})).await;
    assert_eq!(listed["result"]["tools"].as_array().map(Vec::len), Some(31));
    assert!(listed["result"].get("resultType").is_none());
    let called = pipe
        .ask(8, "tools/call", json!({ "name": "session_list" }))
        .await;
    assert_eq!(said(&called["result"]), "No sessions.");

    // A modern request is still served as one, next to the legacy ones.
    let modern_one = pipe.ask(9, "tools/list", modern(json!({}))).await;
    assert_eq!(modern_one["result"]["resultType"], "complete");

    assert!(pipe.finish().await.is_empty());
}

#[tokio::test]
async fn only_requests_are_answered_and_every_answer_is_one_line() {
    let mut pipe = Pipe::open();
    // None of these is a request.
    pipe.write("").await;
    pipe.write("   \t").await;
    pipe.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    pipe.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 99 } })).await;
    pipe.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled" }))
        .await;
    pipe.send(json!({ "jsonrpc": "2.0", "method": "tools/list", "params": modern(json!({})) }))
        .await;
    pipe.send(json!({ "jsonrpc": "2.0", "id": 5, "result": {} }))
        .await;
    // What cannot be read is answered, without an id when none could be made out.
    pipe.write("{ not json").await;
    let unreadable = pipe.next().await;
    assert_eq!(unreadable["error"]["code"], code::PARSE_ERROR);
    assert!(unreadable.get("id").is_none());
    pipe.write(r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#)
        .await;
    assert_eq!(pipe.next().await["error"]["code"], code::INVALID_REQUEST);
    pipe.write(r#"{"jsonrpc":"2.0","id":"x","method":5}"#).await;
    let invalid = pipe.next().await;
    assert_eq!(
        (&invalid["id"], &invalid["error"]["code"]),
        (&json!("x"), &json!(code::INVALID_REQUEST))
    );
    // Bytes that are no text at all.
    pipe.to_server
        .as_mut()
        .unwrap()
        .write_all(b"\xff\xfe\n")
        .await
        .unwrap();
    assert_eq!(pipe.next().await["error"]["code"], code::PARSE_ERROR);

    // Text with line breaks in it stays inside its one line.
    let called = pipe
        .ask(
            6,
            "tools/call",
            modern(json!({ "name": "navigate", "arguments": { "session_id": SESSION, "url": "https://refused.example/" } })),
        )
        .await;
    assert!(said(&called["result"]).contains('\n'));

    // The last line needs no line break to count.
    let last = json!({ "jsonrpc": "2.0", "id": 7, "method": "ping" }).to_string();
    pipe.to_server
        .as_mut()
        .unwrap()
        .write_all(last.as_bytes())
        .await
        .unwrap();
    let rest = pipe.finish().await;
    assert_eq!(rest, [json!({ "jsonrpc": "2.0", "id": 7, "result": {} })]);
}

#[tokio::test]
async fn a_call_that_takes_long_holds_up_nothing_and_can_be_cancelled() {
    let mut pipe = Pipe::open();
    let slow = |id: i64| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": modern(json!({
                "name": "navigate",
                "arguments": { "session_id": SESSION, "url": "https://slow.example/" },
            })),
        })
    };
    pipe.send(slow(1)).await;
    pipe.send(slow(2)).await;

    // Both are on their way; other requests are answered meanwhile.
    let quick = pipe
        .ask(
            3,
            "tools/call",
            modern(json!({ "name": "session_close", "arguments": { "session_id": SESSION } })),
        )
        .await;
    assert_eq!(said(&quick["result"]), "Session closed.");
    assert_eq!(pipe.asked.lock().unwrap().len(), 3);

    // Cancelling one of them ends it without an answer; a second notice for it, and one
    // for a request that was answered long ago, change nothing.
    for id in [1, 1, 3] {
        pipe.send(json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": { "requestId": id, "reason": "changed my mind" },
        }))
        .await;
    }
    assert_eq!(
        pipe.ask(4, "ping", modern(json!({}))).await["error"]["code"],
        code::METHOD_NOT_FOUND
    );

    // The call that was cancelled has been given up, the other has not.
    let asked = Arc::clone(&pipe.asked);
    let given_up = move || {
        let asked = asked.lock().unwrap();
        asked
            .iter()
            .filter(|(what, _, _)| what == "given up")
            .count()
    };
    for _ in 0..200 {
        if given_up() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(given_up(), 1);

    // The other is still running when the input ends, and is not waited for for long.
    let started = std::time::Instant::now();
    let rest = pipe.finish().await;
    assert!(rest.is_empty(), "{rest:?}");
    assert_eq!(given_up(), 2);
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn calls_that_are_nearly_done_when_the_input_ends_are_still_answered() {
    let mut pipe = Pipe::open();
    for id in 1..=20 {
        pipe.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": modern(json!({ "name": "session_list" })),
        }))
        .await;
    }
    // One that still has a moment's work ahead of it when the input ends, as a request
    // piped in from a shell has.
    pipe.send(json!({
        "jsonrpc": "2.0", "id": 21, "method": "tools/call",
        "params": modern(json!({
            "name": "navigate",
            "arguments": { "session_id": SESSION, "url": "https://brief.example/" },
        })),
    }))
    .await;
    let mut answered: Vec<i64> = pipe
        .finish()
        .await
        .iter()
        .map(|answer| answer["id"].as_i64().expect("an id"))
        .collect();
    answered.sort_unstable();
    assert_eq!(answered, (1..=21).collect::<Vec<_>>());
}
