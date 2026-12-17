//! MCP over HTTP ("Streamable HTTP"): one endpoint that takes a JSON-RPC message per
//! `POST` and answers a request with one JSON object.
//!
//! Nothing is kept between requests. A modern request says everything about itself, and
//! a legacy client's `initialize` is answered without opening a session, so its later
//! requests are served by what they say alone. The server sends nothing of its own
//! accord, so there is no stream to open with `GET`.

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, post};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use serde_json::Value;

use super::{
    Era, McpServer, Message, RpcError, check_modern, code, is_legacy_version, is_modern_version,
    modern_version, parse, response,
};

/// The protocol version a request speaks. Legacy clients send it after their handshake;
/// a modern request has to say here what it says in its body.
const VERSION_HEADER: &str = "mcp-protocol-version";
/// The method of a modern request, repeated for what sits between client and server.
const METHOD_HEADER: &str = "mcp-method";
/// The tool a modern `tools/call` names, likewise.
const NAME_HEADER: &str = "mcp-name";

/// The version of a client too old to send [`VERSION_HEADER`].
const VERSION_WITHOUT_HEADER: &str = "2025-03-26";

/// The MCP endpoint, to be mounted behind the API's access check.
pub fn endpoint<S>(server: McpServer) -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    post(receive).with_state(server)
}

async fn receive(
    State(server): State<McpServer>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // A page in a browser on this machine can send requests here, and says where it is
    // from. Only a page this server served itself would be let through, and it serves
    // none. Clients that are not browsers send no `Origin`.
    if let Some(origin) = headers.get(header::ORIGIN) {
        let host = headers
            .get(header::HOST)
            .and_then(|host| host.to_str().ok())
            .or_else(|| uri.authority().map(|authority| authority.as_str()));
        let origin = origin.to_str().unwrap_or_default();
        if !same_origin(origin, host) {
            return reply(
                StatusCode::FORBIDDEN,
                None,
                Err(RpcError::new(
                    code::INVALID_REQUEST,
                    format!("requests from origin `{origin}` are not accepted"),
                )),
            );
        }
    }
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|kind| kind.to_str().ok())
        .and_then(|kind| kind.split(';').next())
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"));
    if !is_json {
        return reply(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            None,
            Err(RpcError::new(
                code::INVALID_REQUEST,
                "the body has to be a JSON-RPC message sent as `Content-Type: application/json`",
            )),
        );
    }

    let (id, method, params) = match parse(&body) {
        Ok(Message::Request { id, method, params }) => (id, method, params),
        // Taken note of; there is nothing to answer.
        Ok(Message::Notification { .. } | Message::Response) => {
            return StatusCode::ACCEPTED.into_response();
        }
        Err((id, error)) => return reply(StatusCode::BAD_REQUEST, id.as_ref(), Err(error)),
    };

    let said = |name: &str| headers.get(name).map(|value| value.to_str().unwrap_or(""));
    let version = said(VERSION_HEADER);
    let modern = modern_version(&params).is_some()
        || version.is_some_and(is_modern_version)
        || headers.contains_key(METHOD_HEADER);

    if !modern {
        let version = version.unwrap_or(VERSION_WITHOUT_HEADER);
        if !is_legacy_version(version) {
            return reply(
                StatusCode::BAD_REQUEST,
                Some(&id),
                Err(RpcError::unsupported_version(version)),
            );
        }
        // An error of a legacy request is an answer like any other.
        let outcome = server.answer(Era::Legacy, &method, &params).await;
        return reply(StatusCode::OK, Some(&id), outcome);
    }

    let checked = check_headers(&headers, &method, &params);
    let outcome = match checked {
        Ok(()) => server.answer(Era::Modern, &method, &params).await,
        Err(error) => Err(error),
    };
    let status = match &outcome {
        Ok(_) => StatusCode::OK,
        Err(error) if error.code == code::METHOD_NOT_FOUND => StatusCode::NOT_FOUND,
        Err(_) => StatusCode::BAD_REQUEST,
    };
    reply(status, Some(&id), outcome)
}

/// Checks that the headers of a modern request say what its body says.
fn check_headers(headers: &HeaderMap, method: &str, params: &Value) -> Result<(), RpcError> {
    let mismatch =
        |why: String| RpcError::new(code::HEADER_MISMATCH, format!("Header mismatch: {why}"));
    let said = |name: &str| headers.get(name).map(|value| value.to_str().unwrap_or(""));

    // A body that names no version is wrong before any header is.
    let Some(Value::String(version)) = modern_version(params) else {
        return check_modern(params);
    };
    match said(VERSION_HEADER) {
        Some(header) if header == version => {}
        Some(header) => {
            return Err(mismatch(format!(
                "the MCP-Protocol-Version header says `{header}`, the body `{version}`"
            )));
        }
        None => {
            return Err(mismatch(
                "the MCP-Protocol-Version header is missing".to_string(),
            ));
        }
    }
    // A version this server does not speak may have other rules for its headers. The
    // client is told which versions to choose from instead.
    check_modern(params)?;

    match said(METHOD_HEADER) {
        Some(header) if header == method => {}
        Some(header) => {
            return Err(mismatch(format!(
                "the Mcp-Method header says `{header}`, the body `{method}`"
            )));
        }
        None => return Err(mismatch("the Mcp-Method header is missing".to_string())),
    }
    if method == "tools/call"
        && let Some(name) = params.get("name").and_then(Value::as_str)
    {
        match said(NAME_HEADER).map(decoded) {
            Some(Some(header)) if header == name => {}
            Some(Some(header)) => {
                return Err(mismatch(format!(
                    "the Mcp-Name header says `{header}`, the body `{name}`"
                )));
            }
            Some(None) => {
                return Err(mismatch(
                    "the Mcp-Name header is not valid Base64 of UTF-8 text".to_string(),
                ));
            }
            None => return Err(mismatch("the Mcp-Name header is missing".to_string())),
        }
    }
    Ok(())
}

/// The value of a header that may be written as `=?base64?...?=`, which is how text that
/// cannot stand in a header as it is gets there. `None` when what is between the marks
/// does not decode.
fn decoded(value: &str) -> Option<String> {
    let Some(encoded) = value
        .strip_prefix("=?base64?")
        .and_then(|rest| rest.strip_suffix("?="))
    else {
        return Some(value.to_string());
    };
    let bytes = STANDARD
        .decode(encoded)
        .or_else(|_| STANDARD_NO_PAD.decode(encoded))
        .ok()?;
    String::from_utf8(bytes).ok()
}

/// Whether an `Origin` names the address the request itself was sent to.
fn same_origin(origin: &str, host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .is_some_and(|authority| authority.eq_ignore_ascii_case(host.trim()))
}

fn reply(status: StatusCode, id: Option<&Value>, outcome: Result<Value, RpcError>) -> Response {
    (status, Json(response(id, outcome))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_values_are_read_plain_or_from_base64() {
        assert_eq!(decoded("navigate").as_deref(), Some("navigate"));
        assert_eq!(
            decoded("=?base64?SGVsbG8sIOS4lueVjA==?=").as_deref(),
            Some("Hello, 世界")
        );
        // Without its padding, as some encoders leave it.
        assert_eq!(
            decoded("=?base64?bmF2aWdhdGU?=").as_deref(),
            Some("navigate")
        );
        assert_eq!(decoded("=?base64?not base64?="), None);
        // Bytes that are no text.
        assert_eq!(decoded("=?base64?/w==?="), None);
        // Only the exact marks mean an encoded value.
        assert_eq!(
            decoded("=?BASE64?bmF2aWdhdGU=?=").as_deref(),
            Some("=?BASE64?bmF2aWdhdGU=?=")
        );
    }

    #[test]
    fn an_origin_is_accepted_only_when_it_is_this_server() {
        assert!(same_origin("http://127.0.0.1:8787", Some("127.0.0.1:8787")));
        assert!(same_origin("http://LOCALHOST:8787", Some("localhost:8787")));
        assert!(!same_origin(
            "http://127.0.0.1:3000",
            Some("127.0.0.1:8787")
        ));
        assert!(!same_origin("https://evil.example", Some("127.0.0.1:8787")));
        assert!(!same_origin("null", Some("127.0.0.1:8787")));
        assert!(!same_origin("http://127.0.0.1:8787", None));
        assert!(!same_origin("", Some("")));
    }
}
