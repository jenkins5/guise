//! The Model Context Protocol face of the control API.
//!
//! An MCP client (an agent framework, a desktop assistant) sees the API as a set of
//! tools. A tool call is turned into the request the HTTP API would have been sent and
//! handed to the same routes inside this process, so both faces check their input, lock
//! sessions and report failures alike, and there is one implementation to keep right.
//!
//! Two generations of the protocol are spoken, chosen by how a client opens:
//!
//! - *modern* (2026-07-28): no handshake. Every request names its protocol version and
//!   the client's capabilities in `params._meta`, and `server/discover` describes the
//!   server;
//! - *legacy* (2025-11-25 and earlier): the client begins with `initialize`.
//!
//! The transports ([`serve_stdio`] and the `/mcp` [`endpoint`]) tell which generation a
//! request belongs to; what a request is answered with is decided here.

mod http;
mod stdio;
mod tools;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Map, Value, json};
use tower::ServiceExt;

pub use http::endpoint;
pub use stdio::serve as serve_stdio;

use tools::{ApiCall, Payload, Tool};

/// Protocol versions served without a handshake, newest first.
const MODERN_VERSIONS: [&str; 1] = ["2026-07-28"];

/// Protocol versions served after `initialize`, newest first.
const LEGACY_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Where a modern request names the protocol version it speaks.
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
/// Where a modern request says what its client can do.
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
/// Where a modern result says which server produced it.
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

/// How long a client may keep what `server/discover` and `tools/list` told it. Neither
/// changes while a server runs.
const LIST_TTL_MS: u64 = 300_000;

/// JSON-RPC error codes, and the ones MCP adds to them.
mod code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    /// The HTTP headers of a request do not say what its body says.
    pub const HEADER_MISMATCH: i64 = -32020;
    pub const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;
}

/// A request that is answered with an error rather than a result.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(code::INVALID_PARAMS, message)
    }

    /// The answer to a version this server does not speak. It lists the ones it does,
    /// for the client to pick from and try again.
    fn unsupported_version(requested: &str) -> Self {
        let supported: Vec<&str> = MODERN_VERSIONS
            .iter()
            .chain(&LEGACY_VERSIONS)
            .copied()
            .collect();
        Self {
            code: code::UNSUPPORTED_PROTOCOL_VERSION,
            message: format!("Unsupported protocol version: {requested}"),
            data: Some(json!({ "supported": supported, "requested": requested })),
        }
    }
}

/// One JSON-RPC message from a client.
#[derive(Debug, PartialEq)]
pub enum Message {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// Not answered, whatever it says.
    Notification { method: String, params: Value },
    /// An answer to a request. This server asks its clients nothing, so there is nothing
    /// such an answer could belong to.
    Response,
}

/// Reads one message. On failure, the error comes with the id to answer under when the
/// message had a usable one.
pub fn parse(bytes: &[u8]) -> Result<Message, (Option<Value>, RpcError)> {
    let value: Value = serde_json::from_slice(bytes).map_err(|err| {
        (
            None,
            RpcError::new(code::PARSE_ERROR, format!("Parse error: {err}")),
        )
    })?;
    let invalid = |id: Option<Value>, why: &str| {
        (
            id,
            RpcError::new(code::INVALID_REQUEST, format!("Invalid request: {why}")),
        )
    };
    let Value::Object(mut message) = value else {
        let why = if value.is_array() {
            "a message is one JSON object; batches are not accepted"
        } else {
            "a message is a JSON object"
        };
        return Err(invalid(None, why));
    };

    // A request id is a string or a whole number. Anything else cannot be answered under.
    let id = match message.remove("id") {
        None => None,
        Some(id) if id.is_string() || id.is_i64() || id.is_u64() => Some(id),
        Some(_) => return Err(invalid(None, "`id` has to be a string or an integer")),
    };
    if message.get("jsonrpc") != Some(&json!("2.0")) {
        return Err(invalid(id, "`jsonrpc` has to be \"2.0\""));
    }
    let method = match message.remove("method") {
        Some(Value::String(method)) => method,
        Some(_) => return Err(invalid(id, "`method` has to be a string")),
        None if message.contains_key("result") || message.contains_key("error") => {
            return Ok(Message::Response);
        }
        None => return Err(invalid(id, "a message needs a `method`")),
    };
    let params = match message.remove("params") {
        // `null` is how some clients write "none".
        None | Some(Value::Null) => Value::Null,
        Some(params) if params.is_object() => params,
        Some(_) => return Err(invalid(id, "`params` has to be an object")),
    };
    Ok(match id {
        Some(id) => Message::Request { id, method, params },
        None => Message::Notification { method, params },
    })
}

/// The JSON-RPC answer to a request. Without an `id` it answers a message that had none
/// to go by.
pub fn response(id: Option<&Value>, outcome: Result<Value, RpcError>) -> Value {
    let mut message = Map::new();
    message.insert("jsonrpc".to_string(), json!("2.0"));
    if let Some(id) = id {
        message.insert("id".to_string(), id.clone());
    }
    match outcome {
        Ok(result) => {
            message.insert("result".to_string(), result);
        }
        Err(error) => {
            let mut body = json!({ "code": error.code, "message": error.message });
            if let Some(data) = error.data {
                body["data"] = data;
            }
            message.insert("error".to_string(), body);
        }
    }
    Value::Object(message)
}

/// The protocol version a request names in its `_meta`, which is what makes it a modern
/// request. Whatever is there is returned, a string or not.
pub fn modern_version(params: &Value) -> Option<&Value> {
    params.get("_meta")?.get(META_VERSION)
}

pub fn is_modern_version(version: &str) -> bool {
    MODERN_VERSIONS.contains(&version)
}

pub fn is_legacy_version(version: &str) -> bool {
    LEGACY_VERSIONS.contains(&version)
}

/// Checks what every modern request has to carry: a protocol version this server speaks
/// and the client's capabilities.
pub fn check_modern(params: &Value) -> Result<(), RpcError> {
    let meta = params.get("_meta");
    let version = match meta.and_then(|meta| meta.get(META_VERSION)) {
        Some(Value::String(version)) => version,
        Some(_) => {
            return Err(RpcError::invalid_params(format!(
                "`_meta[\"{META_VERSION}\"]` has to be a string"
            )));
        }
        None => {
            return Err(RpcError::invalid_params(format!(
                "this request names no protocol version: send `_meta[\"{META_VERSION}\"]` \
                 with every request (MCP {} and later), or begin with `initialize` (MCP {} \
                 and earlier)",
                MODERN_VERSIONS[MODERN_VERSIONS.len() - 1],
                LEGACY_VERSIONS[0],
            )));
        }
    };
    if !is_modern_version(version) {
        return Err(RpcError::unsupported_version(version));
    }
    match meta.and_then(|meta| meta.get(META_CAPABILITIES)) {
        Some(Value::Object(_)) => Ok(()),
        Some(_) => Err(RpcError::invalid_params(format!(
            "`_meta[\"{META_CAPABILITIES}\"]` has to be an object"
        ))),
        None => Err(RpcError::invalid_params(format!(
            "`_meta[\"{META_CAPABILITIES}\"]` is missing; `{{}}` says the client has no \
             optional capabilities"
        ))),
    }
}

/// Which generation of the protocol a request is answered in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Era {
    Modern,
    Legacy,
}

/// The API as an MCP server. Cheap to clone; every clone serves the same sessions.
#[derive(Clone)]
pub struct McpServer {
    inner: Arc<Inner>,
}

struct Inner {
    /// The HTTP API's routes, called in-process. Whoever reaches this server has been let
    /// in already, so the routes come without the access check.
    api: Router,
    tools: Vec<Tool>,
    instructions: String,
}

impl McpServer {
    /// `session_idle_ttl` is how long a session may go unused before it is closed (zero:
    /// for ever). Clients are told, so that a model can tell an expired session from a
    /// mistake.
    pub fn new(api: Router, session_idle_ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                api,
                tools: tools::all(session_idle_ttl),
                instructions: "guise drives real Chromium browsers, each session with a \
                    browser fingerprint (user agent, screen, time zone, language, GPU) and \
                    cookies of its own. Open a session with `session_open`, pass its \
                    `session_id` to the other tools and close it with `session_close` when \
                    done. Read a page with `snapshot`, which numbers everything that can be \
                    acted on, and pass such a number as `ref` to `click`, `fill`, \
                    `select_option`, `upload_file` and `wait_for`."
                    .to_string(),
            }),
        }
    }

    /// Answers one request.
    pub async fn answer(&self, era: Era, method: &str, params: &Value) -> Result<Value, RpcError> {
        if era == Era::Modern {
            check_modern(params)?;
        }
        let result = match (method, era) {
            ("server/discover", Era::Modern) => self.discover(),
            ("initialize", Era::Legacy) => self.initialize(params)?,
            // Later versions dropped it; clients of the earlier ones use it to see whether
            // the server is still there.
            ("ping", Era::Legacy) => json!({}),
            ("tools/list", _) => self.list_tools(params, era)?,
            ("tools/call", _) => self.call_tool(params).await?,
            _ => {
                return Err(RpcError::new(
                    code::METHOD_NOT_FOUND,
                    format!("Method not found: {method}"),
                ));
            }
        };
        Ok(match era {
            Era::Modern => completed(result),
            Era::Legacy => result,
        })
    }

    fn discover(&self) -> Value {
        let versions: Vec<&str> = MODERN_VERSIONS
            .iter()
            .chain(&LEGACY_VERSIONS)
            .copied()
            .collect();
        json!({
            "supportedVersions": versions,
            "capabilities": { "tools": {} },
            "instructions": self.inner.instructions,
            "ttlMs": LIST_TTL_MS,
            "cacheScope": "public",
        })
    }

    /// The legacy handshake. A client that asks for a version this server speaks gets
    /// that version, any other the newest legacy one, which it may take or leave.
    fn initialize(&self, params: &Value) -> Result<Value, RpcError> {
        let Some(requested) = params.get("protocolVersion").and_then(Value::as_str) else {
            return Err(RpcError::invalid_params(
                "`initialize` needs a `protocolVersion`",
            ));
        };
        let version = if is_legacy_version(requested) {
            requested
        } else {
            LEGACY_VERSIONS[0]
        };
        Ok(json!({
            "protocolVersion": version,
            "capabilities": { "tools": {} },
            "serverInfo": server_info(),
            "instructions": self.inner.instructions,
        }))
    }

    fn list_tools(&self, params: &Value, era: Era) -> Result<Value, RpcError> {
        // Everything fits on the first page, so there is no cursor a client could hold.
        if params.get("cursor").is_some_and(|cursor| !cursor.is_null()) {
            return Err(RpcError::invalid_params("Invalid cursor"));
        }
        let tools: Vec<Value> = self.inner.tools.iter().map(Tool::describe).collect();
        Ok(match era {
            Era::Modern => json!({
                "tools": tools,
                "ttlMs": LIST_TTL_MS,
                "cacheScope": "public",
            }),
            Era::Legacy => json!({ "tools": tools }),
        })
    }

    /// Runs a tool. A request that cannot be a tool call at all is an error; everything
    /// a model could put right by calling again is a result marked `isError`.
    async fn call_tool(&self, params: &Value) -> Result<Value, RpcError> {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Err(RpcError::invalid_params(
                "`tools/call` needs the `name` of a tool",
            ));
        };
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(arguments)) => arguments.clone(),
            Some(_) => {
                return Err(RpcError::invalid_params("`arguments` has to be an object"));
            }
        };
        let Some(tool) = self.inner.tools.iter().find(|tool| tool.name == name) else {
            return Err(RpcError::invalid_params(format!("Unknown tool: {name}")));
        };

        let call = match tool.request(arguments) {
            Ok(call) => call,
            Err(wrong) => return Ok(failed(wrong)),
        };
        Ok(self.carry_out(tool, call).await)
    }

    /// Sends a tool's request through the API and puts the answer in a tool result.
    async fn carry_out(&self, tool: &Tool, call: ApiCall) -> Value {
        let mut request = Request::builder().method(call.method).uri(call.path);
        let body = match &call.body {
            Some(Payload::Json(body)) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            Some(Payload::File(bytes)) => Body::from(bytes.clone()),
            None => Body::empty(),
        };
        let request = match request.body(body) {
            Ok(request) => request,
            Err(err) => return failed(format!("the request could not be built: {err}")),
        };

        // The router's error type is `Infallible`.
        let Ok(answer) = self.inner.api.clone().oneshot(request).await;
        let status = answer.status();
        let is_image = answer
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|kind| kind.to_str().ok())
            .is_some_and(|kind| kind.starts_with("image/"));
        let body = match axum::body::to_bytes(answer.into_body(), usize::MAX).await {
            Ok(body) => body,
            Err(err) => return failed(format!("the answer could not be read: {err}")),
        };

        if !status.is_success() {
            let said = failure_text(&body);
            return failed(if said.is_empty() {
                format!("the request failed with status {status}")
            } else {
                said
            });
        }
        if is_image {
            return json!({
                "content": [{
                    "type": "image",
                    "data": BASE64.encode(&body),
                    "mimeType": "image/png",
                }],
                "isError": false,
            });
        }
        let text = if body.is_empty() {
            tool.done.to_string()
        } else {
            match serde_json::from_slice::<Value>(&body) {
                Ok(answer) => match tool.digest {
                    Some(digest) => match digest(answer) {
                        Value::String(text) => text,
                        digest => digest.to_string(),
                    },
                    None => answer.to_string(),
                },
                Err(_) => String::from_utf8_lossy(&body).into_owned(),
            }
        };
        json!({ "content": [{ "type": "text", "text": text }], "isError": false })
    }
}

/// Who answers, as clients are told.
fn server_info() -> Value {
    json!({ "name": "guise", "version": env!("CARGO_PKG_VERSION") })
}

/// Marks a modern result as final and signs it.
fn completed(mut result: Value) -> Value {
    result["resultType"] = json!("complete");
    result["_meta"] = json!({ META_SERVER_INFO: server_info() });
    result
}

/// A tool result that tells the model what went wrong.
fn failed(why: String) -> Value {
    json!({ "content": [{ "type": "text", "text": why }], "isError": true })
}

/// What an error answer of the API says, in words meant for a model.
fn failure_text(body: &[u8]) -> String {
    if let Ok(Value::Object(error)) = serde_json::from_slice::<Value>(body)
        && let Some(said) = error.get("error").and_then(Value::as_str)
    {
        return match error.get("proxy_error").and_then(Value::as_str) {
            Some(proxy) => format!("{said}\nThe session's proxy reported: {proxy}"),
            None => said.to_string(),
        };
    }
    // A body the API could not read is refused in plain text, with the place in a JSON
    // document that the caller of a tool never wrote.
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    let text = match text.rfind(" at line ") {
        Some(at)
            if text[at..]
                .split(' ')
                .filter(|word| !word.is_empty())
                .all(|word| {
                    matches!(word, "at" | "line" | "column") || word.parse::<u64>().is_ok()
                }) =>
        {
            &text[..at]
        }
        _ => text,
    };
    text.strip_prefix("Failed to deserialize the JSON body into the target type: ")
        .unwrap_or(text)
        .to_string()
}

#[cfg(test)]
mod tests;
