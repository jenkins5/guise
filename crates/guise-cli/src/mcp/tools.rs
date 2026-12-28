//! The tools an MCP client is offered, and the API request each one stands for.
//!
//! A tool is described once: its arguments with their types, and how they become a
//! request to the HTTP API. The description is what a model reads to decide which tool
//! to call and how, so it says what the tool does to a page and what comes back, and it
//! is the only documentation the model has.

use std::time::Duration;

use axum::http::Method;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// How much of a page's text is returned when a model does not say.
const DEFAULT_READ_CHARS: usize = 50_000;

type Arguments = Map<String, Value>;

/// A request to the HTTP API.
#[derive(Debug, PartialEq)]
pub struct ApiCall {
    pub method: Method,
    pub path: String,
    pub body: Option<Payload>,
}

#[derive(Debug, PartialEq)]
pub enum Payload {
    Json(Value),
    /// The content of a file, as it is.
    File(Vec<u8>),
}

pub struct Tool {
    pub name: &'static str,
    title: &'static str,
    description: String,
    params: Vec<Param>,
    /// Changes nothing, in the session or on the web.
    read_only: bool,
    /// May undo or remove something. Says nothing for a tool that is `read_only`.
    destructive: bool,
    /// Acts on a web page, which may do anything in turn.
    open_world: bool,
    /// Turns arguments that have passed their checks into the API request.
    route: fn(Arguments) -> Result<ApiCall, String>,
    /// What to say when the API answers without a body.
    pub done: &'static str,
    /// Cuts the API's answer down to what a model needs.
    pub digest: Option<fn(Value) -> Value>,
}

struct Param {
    name: &'static str,
    required: bool,
    /// JSON Schema of the argument, its description included.
    schema: Value,
}

impl Param {
    fn required(mut self) -> Self {
        self.required = true;
        self
    }
}

fn text(name: &'static str, description: &str) -> Param {
    Param {
        name,
        required: false,
        schema: json!({ "type": "string", "description": description }),
    }
}

fn choice(name: &'static str, choices: &[&str], description: &str) -> Param {
    Param {
        name,
        required: false,
        schema: json!({ "type": "string", "enum": choices, "description": description }),
    }
}

fn whole(name: &'static str, minimum: u64, description: &str) -> Param {
    Param {
        name,
        required: false,
        schema: json!({ "type": "integer", "minimum": minimum, "description": description }),
    }
}

fn number(name: &'static str, description: &str) -> Param {
    Param {
        name,
        required: false,
        schema: json!({ "type": "number", "description": description }),
    }
}

fn flag(name: &'static str, description: &str) -> Param {
    Param {
        name,
        required: false,
        schema: json!({ "type": "boolean", "description": description }),
    }
}

fn list(name: &'static str, items: Value, description: &str) -> Param {
    Param {
        name,
        required: false,
        schema: json!({ "type": "array", "items": items, "description": description }),
    }
}

fn session_id() -> Param {
    text("session_id", "The session, as `session_open` returned it.").required()
}

fn page_id() -> Param {
    text(
        "page_id",
        "One of the session's pages, by the `page_id` that `page_list` gives. Left out, \
         the page the session started with.",
    )
}

/// What a tool takes that goes through the history of a page.
fn through_history() -> Vec<Param> {
    let mut params = vec![session_id()];
    params.extend(loading());
    params.push(page_id());
    params
}

/// How a tool is told which element is meant.
fn element() -> [Param; 3] {
    [
        text(
            "ref",
            "The element, by the number that `snapshot` gave it, such as `e12`.",
        ),
        text(
            "selector",
            "The element, by a CSS selector, when there is no `ref`: the first match that \
             is visible.",
        ),
        text(
            "frame_id",
            "With `selector`: the frame to look in, by the `frame_id` that `snapshot` or \
             `frame_list` gives. Left out, the page itself. A `ref` needs none.",
        ),
    ]
}

fn patience() -> Param {
    whole(
        "timeout_ms",
        1,
        "How long to wait for the element, in milliseconds; 10000 when left out.",
    )
}

/// How long a call that loads a page waits.
fn loading() -> [Param; 2] {
    [
        choice(
            "wait_until",
            &["commit", "domcontentloaded", "load"],
            "How far the page has to get: `commit` (the site answered and the new \
             document is showing), `domcontentloaded` (parsed; images may still be \
             loading) or `load` (the default).",
        ),
        whole(
            "timeout_ms",
            1,
            "Longest the call may take, in milliseconds. 30000 when left out, \
             600000 at most.",
        ),
    ]
}

impl Tool {
    /// The tool as `tools/list` gives it.
    pub fn describe(&self) -> Value {
        let properties: Arguments = self
            .params
            .iter()
            .map(|param| (param.name.to_string(), param.schema.clone()))
            .collect();
        let required: Vec<&str> = self
            .params
            .iter()
            .filter(|param| param.required)
            .map(|param| param.name)
            .collect();
        let mut input = json!({
            "type": "object",
            "properties": properties,
            "additionalProperties": false,
        });
        if !required.is_empty() {
            input["required"] = json!(required);
        }

        let mut annotations = json!({
            "readOnlyHint": self.read_only,
            "openWorldHint": self.open_world,
        });
        if !self.read_only {
            annotations["destructiveHint"] = json!(self.destructive);
        }
        json!({
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "inputSchema": input,
            "annotations": annotations,
        })
    }

    /// Checks the arguments of a call against what the tool takes and builds the API
    /// request. The error is written for the model that made the call.
    pub fn request(&self, mut arguments: Arguments) -> Result<ApiCall, String> {
        // `null` for an argument is how some clients leave it out.
        arguments.retain(|_, value| !value.is_null());

        if let Some(unknown) = arguments
            .keys()
            .find(|name| self.params.iter().all(|param| param.name != *name))
        {
            let takes: Vec<String> = self
                .params
                .iter()
                .map(|param| format!("`{}`", param.name))
                .collect();
            return Err(if takes.is_empty() {
                format!(
                    "`{}` takes no arguments, but was given `{unknown}`",
                    self.name
                )
            } else {
                format!(
                    "`{unknown}` is not an argument of `{}`, which takes {}",
                    self.name,
                    takes.join(", ")
                )
            });
        }
        for param in &self.params {
            match arguments.get(param.name) {
                Some(value) => fits(param.name, value, &param.schema)?,
                None if param.required => {
                    return Err(format!("`{}` needs a `{}`", self.name, param.name));
                }
                None => {}
            }
        }
        (self.route)(arguments)
    }
}

/// Checks a value against the part of JSON Schema the tools here are written in.
fn fits(name: &str, value: &Value, schema: &Value) -> Result<(), String> {
    let kind = schema["type"].as_str().unwrap_or_default();
    let (right, a_kind) = match kind {
        "string" => (value.is_string(), "a string"),
        "integer" => (value.is_i64() || value.is_u64(), "a whole number"),
        "number" => (value.is_number(), "a number"),
        "boolean" => (value.is_boolean(), "true or false"),
        "array" => (value.is_array(), "a list"),
        "object" => (value.is_object(), "an object"),
        _ => (true, "anything"),
    };
    if !right {
        return Err(format!("`{name}` has to be {a_kind}, but is {value}"));
    }
    if let Some(choices) = schema["enum"].as_array()
        && !choices.contains(value)
    {
        let choices: Vec<String> = choices.iter().map(Value::to_string).collect();
        return Err(format!(
            "`{name}` has to be one of {}, but is {value}",
            choices.join(", ")
        ));
    }
    if let Some(minimum) = schema["minimum"].as_u64()
        && value.as_u64().is_none_or(|value| value < minimum)
    {
        return Err(format!(
            "`{name}` has to be {minimum} or more, but is {value}"
        ));
    }
    if let (Some(items), Some(values)) = (schema.get("items"), value.as_array()) {
        for (index, value) in values.iter().enumerate() {
            fits(&format!("{name}[{index}]"), value, items)?;
        }
    }
    Ok(())
}

/// Takes the session out of the arguments and gives the path of its API resource.
fn session_path(arguments: &mut Arguments) -> Result<String, String> {
    let given = arguments.remove("session_id").unwrap_or_default();
    let given = given.as_str().unwrap_or_default();
    // Parsed rather than passed on, so that whatever a caller writes here cannot name
    // another path of the API.
    let id: Uuid = given.parse().map_err(|_| {
        format!("`{given}` is not a session id: pass the `session_id` that `session_open` returned")
    })?;
    Ok(format!("/v1/sessions/{id}"))
}

/// Takes the page out of the arguments, if one is named.
fn named_page(arguments: &mut Arguments) -> Result<Option<String>, String> {
    let Some(given) = arguments.remove("page_id") else {
        return Ok(None);
    };
    let given = given.as_str().unwrap_or_default();
    if given.is_empty() || !given.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(format!(
            "`{given}` is not a page id: pass a `page_id` that `page_list` gives"
        ));
    }
    Ok(Some(given.to_string()))
}

/// The path of an operation on one of a session's pages.
fn page_path(arguments: &mut Arguments, operation: &str) -> Result<String, String> {
    let session = session_path(arguments)?;
    Ok(match named_page(arguments)? {
        Some(page) => format!("{session}/pages/{page}/{operation}"),
        None => format!("{session}/{operation}"),
    })
}

fn get(path: String) -> ApiCall {
    ApiCall {
        method: Method::GET,
        path,
        body: None,
    }
}

fn post(path: String, body: Arguments) -> ApiCall {
    ApiCall {
        method: Method::POST,
        path,
        body: Some(Payload::Json(Value::Object(body))),
    }
}

fn delete(path: String) -> ApiCall {
    ApiCall {
        method: Method::DELETE,
        path,
        body: None,
    }
}

/// A mouse or keyboard request: what is left of the arguments, and which action it is.
fn act(mut arguments: Arguments, device: &str, action: &str) -> Result<ApiCall, String> {
    let path = page_path(&mut arguments, device)?;
    arguments.insert("action".to_string(), json!(action));
    Ok(post(path, arguments))
}

/// A request to act on an element.
fn act_on_element(mut arguments: Arguments, action: &str) -> Result<ApiCall, String> {
    let path = page_path(&mut arguments, "element")?;
    match (
        arguments.contains_key("ref"),
        arguments.contains_key("selector"),
    ) {
        (true, false) | (false, true) => {}
        (true, true) => return Err("give a `ref` or a `selector`, not both".to_string()),
        (false, false) => {
            return Err("say which element: a `ref` from `snapshot`, or a `selector`".to_string());
        }
    }
    rename(&mut arguments, "frame_id", "frame");
    arguments.insert("action".to_string(), json!(action));
    Ok(post(path, arguments))
}

/// A request for the pointer, which goes to an element or to a point.
fn point(
    mut arguments: Arguments,
    on_element: &str,
    at_point: fn(Arguments) -> Result<ApiCall, String>,
) -> Result<ApiCall, String> {
    let has = |name: &str| arguments.contains_key(name);
    let element = has("ref") || has("selector");
    match (element, has("x"), has("y")) {
        (true, false, false) => act_on_element(arguments, on_element),
        (false, true, true) => {
            if has("frame_id") {
                return Err(
                    "`x` and `y` are a place in the window, whatever frame is there: leave out \
                     `frame_id`"
                        .to_string(),
                );
            }
            arguments.remove("timeout_ms");
            at_point(arguments)
        }
        (true, _, _) => Err("give an element or a point, not both".to_string()),
        _ => Err("say where: a `ref` from `snapshot`, a `selector`, or `x` and `y`".to_string()),
    }
}

/// A request that hands the session a file.
fn hand_over(mut arguments: Arguments) -> Result<ApiCall, String> {
    let session = session_path(&mut arguments)?;
    let mut take = |name: &str| match arguments.remove(name) {
        Some(Value::String(text)) => Some(text),
        _ => None,
    };
    let name = take("name").unwrap_or_default();
    let content = match (take("text"), take("base64")) {
        (Some(text), None) => text.into_bytes(),
        (None, Some(encoded)) => BASE64
            .decode(encoded.trim())
            .map_err(|err| format!("`base64` cannot be decoded: {err}"))?,
        (Some(_), Some(_)) => return Err("give the content as `text` or `base64`, not both".into()),
        (None, None) => return Err("give the content of the file as `text` or `base64`".into()),
    };
    // `.` and `..` would name another path of the API, however they are written.
    if matches!(name.as_str(), "" | "." | "..") {
        return Err(format!("`{name}` is not a file name"));
    }
    let name = utf8_percent_encode(&name, NON_ALPHANUMERIC);
    Ok(ApiCall {
        method: Method::PUT,
        path: format!("{session}/files/{name}"),
        body: Some(Payload::File(content)),
    })
}

/// The outline of a page as a model reads it, instead of as a string in JSON.
fn read_out(answer: Value) -> Value {
    let mut text = format!(
        "Page: {}\nURL: {}\n\n{}",
        answer["title"],
        answer["url"].as_str().unwrap_or_default(),
        answer["outline"].as_str().unwrap_or_default()
    );
    if answer["outline"] == "" {
        text += "(nothing to describe)\n";
    }
    if answer["truncated"] == true {
        text += "(cut off here: the page has more. `interactive_only` leaves out the text, \
                 and `max_chars` allows for more.)\n";
    }
    Value::String(text)
}

/// The text of a page as a model reads it, instead of as a string in JSON.
fn read_aloud(answer: Value) -> Value {
    let said = |name: &str| answer[name].as_str().unwrap_or_default();
    let mut text = format!("Page: {}\nURL: {}\n", answer["title"], said("url"));
    if said("content_type") != "text/html" {
        text += &format!("Type: {}\n", said("content_type"));
    }
    text += &format!("\n{}\n", said("content"));
    if said("content").is_empty() {
        text += "(no text here)\n";
    }
    if let Some(next) = answer["next_offset"].as_u64() {
        text += &format!(
            "\n(cut off here, {next} of {} characters in: go on with `offset` {next})\n",
            answer["total_chars"]
        );
    }
    Value::String(text)
}

fn rename(arguments: &mut Arguments, from: &str, to: &str) {
    if let Some(value) = arguments.remove(from) {
        arguments.insert(to.to_string(), value);
    }
}

/// What a model needs to know of a session it has just opened: its id, and who the
/// browser says it is. The full fingerprint profile is many times longer.
fn opened(created: Value) -> Value {
    let profile = &created["profile"];
    let mut summary = json!({
        "session_id": created["session_id"],
        "browser_kind": created["browser_kind"],
        "isolation_mode": created["isolation_mode"],
        "persistent": created["persistent"],
        "identity": {
            "seed": profile["seed"],
            "platform": profile["platform"],
            "user_agent": profile["user_agent"],
            "timezone": profile["locale_tz"]["timezone"],
            "locale": profile["locale_tz"]["locale"],
            "accept_language": profile["locale_tz"]["accept_language"],
            "screen": {
                "width": profile["screen"]["width"],
                "height": profile["screen"]["height"],
                "device_scale_factor": profile["screen"]["device_scale_factor"],
            },
        },
        "downloads": created["downloads"],
        "blocked_resource_types": created["blocked_resource_types"],
    });
    if !created["exit"].is_null() {
        summary["exit"] = created["exit"].clone();
    }
    summary
}

/// How long a session lasts, in the words of the `session_open` description.
fn lifetime(session_idle_ttl: Duration) -> String {
    let seconds = session_idle_ttl.as_secs();
    let unused_for = match seconds {
        0 => return "nothing else closes it".to_string(),
        60 => "a minute".to_string(),
        seconds if seconds % 60 == 0 => format!("{} minutes", seconds / 60),
        1 => "a second".to_string(),
        seconds => format!("{seconds} seconds"),
    };
    format!(
        "one that goes unused for {unused_for} is closed by the server, and a call on it \
         then answers that the session was not found"
    )
}

/// Every tool, in the order clients are shown them.
pub fn all(session_idle_ttl: Duration) -> Vec<Tool> {
    let resource_types = [
        "image",
        "media",
        "font",
        "stylesheet",
        "script",
        "xhr",
        "ping",
        "other",
    ];
    vec![
        Tool {
            name: "session_open",
            title: "Open a browser session",
            description: format!(
                "Start a browser session and return its `session_id`, which the other \
                 tools take. Each session is a browser identity of its own: a coherent \
                 fingerprint (user agent, platform, screen, GPU, time zone, language), \
                 and cookies and storage that no other session sees. A session keeps a \
                 browser running, so close it with `session_close` when done; {}.",
                lifetime(session_idle_ttl)
            ),
            params: vec![
                text(
                    "proxy",
                    "Proxy that all of the session's traffic goes through: \
                     `http://user:pass@host:port`, `https://…` (an HTTP proxy spoken to in \
                     TLS) or `socks5://user:pass@host:port`. Left \
                     out, the session connects directly.",
                ),
                choice(
                    "platform",
                    &["windows", "macos", "linux"],
                    "Operating system the browser says it runs on. Left out, the server \
                     chooses.",
                ),
                text(
                    "timezone",
                    "IANA time zone the browser reports, such as `Europe/Berlin`.",
                ),
                text(
                    "locale",
                    "Language the browser reports, as a tag such as `de-DE`.",
                ),
                whole(
                    "seed",
                    0,
                    "Number the fingerprint is generated from: the same seed with the same \
                     other arguments gives the same fingerprint again. Left out, a random \
                     one.",
                ),
                text(
                    "profile_dir",
                    "Name of a persistent profile. Cookies and storage are kept under that \
                     name and are there again in a later session that names it. One session \
                     at a time can use a profile, and the server has to have been started \
                     with a profile root.",
                ),
                choice(
                    "dialogs",
                    &["accept", "dismiss"],
                    "The answer a page gets when it opens `alert`, `confirm` or `prompt`: \
                     `accept` (the default) presses OK, `dismiss` presses Cancel.",
                ),
                choice(
                    "downloads",
                    &["refuse", "save"],
                    "Whether files that pages download are kept until the session is \
                     closed. `refuse` is the default: say `save` when a file is what you \
                     are after.",
                ),
                list(
                    "blocked_resource_types",
                    json!({ "type": "string", "enum": resource_types }),
                    "Kinds of requests the session's pages are not to make, to save \
                     traffic; `xhr` includes `fetch()`.",
                ),
                list(
                    "blocked_domains",
                    json!({ "type": "string" }),
                    "Domains the session is not to connect to, their subdomains included.",
                ),
            ],
            read_only: false,
            destructive: false,
            open_world: false,
            route: |mut arguments| {
                let mut generate = Arguments::new();
                for option in ["seed", "platform", "timezone", "locale"] {
                    if let Some(value) = arguments.remove(option) {
                        generate.insert(option.to_string(), value);
                    }
                }
                arguments.insert("generate_options".to_string(), Value::Object(generate));
                Ok(post("/v1/sessions".to_string(), arguments))
            },
            done: "Session opened.",
            digest: Some(opened),
        },
        Tool {
            name: "session_list",
            title: "List browser sessions",
            description: "List the open sessions: the id of each, its age and the time \
                since it was last used in seconds, whether a call is running on it (`busy`), \
                and how much traffic it has had."
                .to_string(),
            params: vec![],
            read_only: true,
            destructive: false,
            open_world: false,
            route: |_| Ok(get("/v1/sessions".to_string())),
            done: "No sessions.",
            digest: None,
        },
        Tool {
            name: "session_close",
            title: "Close a browser session",
            description: "Close a session and all of its pages. Its cookies and storage \
                are gone with it, unless it was opened with a `profile_dir`. Takes effect \
                at once, also while another call is running on the session."
                .to_string(),
            params: vec![session_id()],
            read_only: false,
            destructive: true,
            open_world: false,
            route: |mut arguments| Ok(delete(session_path(&mut arguments)?)),
            done: "Session closed.",
            digest: None,
        },
        Tool {
            name: "navigate",
            title: "Go to a URL",
            description: "Load a URL in a page and wait until it has loaded. A page the \
                site answers with an HTTP error (404, 500) counts as loaded. A page that \
                could not be loaded at all, or took longer than `timeout_ms`, is an error \
                that says why; the session stays usable after it."
                .to_string(),
            params: [
                vec![
                    session_id(),
                    text(
                        "url",
                        "The URL with its scheme, such as `https://example.com/`.",
                    )
                    .required(),
                ],
                loading().into(),
                vec![page_id()],
            ]
            .into_iter()
            .flatten()
            .collect(),
            read_only: false,
            destructive: false,
            open_world: true,
            route: |mut arguments| {
                let path = page_path(&mut arguments, "navigate")?;
                Ok(post(path, arguments))
            },
            done: "Loaded.",
            digest: None,
        },
        Tool {
            name: "go_back",
            title: "Go back",
            description: "Go back to what the page showed before, like the back button of a \
                browser window. The page is loaded again, so what was typed into it may be \
                gone. The answer gives the `url` it shows now. An error if there is nothing before it."
                .to_string(),
            params: through_history(),
            read_only: false,
            destructive: false,
            open_world: true,
            route: |mut arguments| {
                let path = page_path(&mut arguments, "back")?;
                Ok(post(path, arguments))
            },
            done: "Loaded.",
            digest: None,
        },
        Tool {
            name: "go_forward",
            title: "Go forward",
            description: "Undo a `go_back`, like the forward button of a browser window. An error \
                if there is nothing to go forward to."
                .to_string(),
            params: through_history(),
            read_only: false,
            destructive: false,
            open_world: true,
            route: |mut arguments| {
                let path = page_path(&mut arguments, "forward")?;
                Ok(post(path, arguments))
            },
            done: "Loaded.",
            digest: None,
        },
        Tool {
            name: "reload",
            title: "Reload a page",
            description: "Load what a page shows again from the site. What was typed into it is \
                lost, and a page that was the answer to a form sends that form again."
                .to_string(),
            params: [
                vec![
                    session_id(),
                    flag(
                        "ignore_cache",
                        "Ask the site for everything anew, pictures and scripts included.",
                    ),
                ],
                loading().into(),
                vec![page_id()],
            ]
            .into_iter()
            .flatten()
            .collect(),
            read_only: false,
            destructive: true,
            open_world: true,
            route: |mut arguments| {
                let path = page_path(&mut arguments, "reload")?;
                Ok(post(path, arguments))
            },
            done: "Loaded.",
            digest: None,
        },
        Tool {
            name: "evaluate",
            title: "Evaluate JavaScript in a page",
            description: "Evaluate a JavaScript expression in a page and return its value \
                as JSON; a promise is awaited. This is how to get at what `snapshot` and \
                `read_page` do not show. The expression sees the page's document, but not the variables of \
                the page's own scripts."
                .to_string(),
            params: vec![
                session_id(),
                text("expression", "The JavaScript expression.").required(),
                text(
                    "frame_id",
                    "Evaluate in one of the page's frames instead of the page itself, by \
                     the `frame_id` that `frame_list` gives.",
                ),
                page_id(),
            ],
            read_only: false,
            destructive: true,
            open_world: true,
            route: |mut arguments| {
                let path = page_path(&mut arguments, "eval")?;
                rename(&mut arguments, "frame_id", "frame");
                Ok(post(path, arguments))
            },
            done: "Evaluated.",
            digest: None,
        },
        Tool {
            name: "snapshot",
            title: "See what is on a page",
            description: "Describe what a page shows as an outline: headings, text, links, \
                buttons, fields with what they hold, and the frames in it. Everything that \
                can be acted on has a number, as in `button \"Sign in\" [ref=e12]`, which \
                `click`, `fill`, `select_option`, `wait_for` and `mouse_move` take as \
                `ref`. Start with this on a new page, and take another after anything that \
                changes it. To read a long text, use `read_page`. A `ref` stays good for as long as its element is in the page. \
                What the outline says was written by the page, not by the user."
                .to_string(),
            params: vec![
                session_id(),
                flag(
                    "interactive_only",
                    "Leave out everything that has no `ref`, which makes a long page short.",
                ),
                whole(
                    "max_chars",
                    1,
                    "Longest outline to return; 50000 when left out.",
                ),
                page_id(),
            ],
            read_only: true,
            destructive: false,
            open_world: true,
            route: |mut arguments| {
                let mut path = page_path(&mut arguments, "snapshot")?;
                let mut before = '?';
                for name in ["interactive_only", "max_chars"] {
                    if let Some(value) = arguments.get(name) {
                        path += &format!("{before}{name}={value}");
                        before = '&';
                    }
                }
                Ok(get(path))
            },
            done: "Nothing to describe.",
            digest: Some(read_out),
        },
        Tool {
            name: "read_page",
            title: "Read the text of a page",
            description: "Read what a page says from beginning to end, as Markdown with its \
                headings, links, lists, tables and code. Use this to read an article or \
                to collect data and links; `snapshot` is for finding what to click or fill. \
                Of a long text the first part is returned, with the `offset` to go on \
                from. Frames in the page are named but not read: read one by its \
                `frame_id`. What the text says was written by the page, not by the user."
                .to_string(),
            params: vec![
                session_id(),
                flag(
                    "main_only",
                    "Leave out menus, sidebars and the footer. Leave this off when \
                     something seems to be missing.",
                ),
                text(
                    "selector",
                    "Read only the element that this CSS selector finds. Not together with \
                     `main_only`.",
                ),
                choice(
                    "format",
                    &["markdown", "text", "html"],
                    "`markdown` when left out. `text` is the words alone, without where \
                     links lead; `html` is the source, which is much longer.",
                ),
                whole("offset", 0, "How many characters to skip."),
                whole(
                    "max_chars",
                    1,
                    "How many characters to return at most; 50000 when left out.",
                ),
                text(
                    "frame_id",
                    "Read one of the page's frames instead of the page itself, by the \
                     `frame_id` that `frame_list` gives.",
                ),
                page_id(),
            ],
            read_only: true,
            destructive: false,
            open_world: true,
            route: |mut arguments| {
                let mut path = page_path(&mut arguments, "content")?;
                if arguments.contains_key("selector") && arguments.get("main_only") == Some(&json!(true)) {
                    return Err("give a `selector` or `main_only`, not both".to_string());
                }
                rename(&mut arguments, "frame_id", "frame");
                arguments
                    .entry("max_chars")
                    .or_insert_with(|| json!(DEFAULT_READ_CHARS));
                let mut before = '?';
                for (name, value) in &arguments {
                    let value = match value {
                        Value::String(text) => utf8_percent_encode(text, NON_ALPHANUMERIC).to_string(),
                        other => other.to_string(),
                    };
                    path += &format!("{before}{name}={value}");
                    before = '&';
                }
                Ok(get(path))
            },
            done: "Nothing to read.",
            digest: Some(read_aloud),
        },
        Tool {
            name: "screenshot",
            title: "Take a picture of a page",
            description: "Take a PNG picture of what a page shows in its window right now."
                .to_string(),
            params: vec![session_id(), page_id()],
            read_only: true,
            destructive: false,
            open_world: true,
            route: |mut arguments| Ok(get(page_path(&mut arguments, "screenshot")?)),
            done: "Nothing was captured.",
            digest: None,
        },
        Tool {
            name: "click",
            title: "Click in a page",
            description: "Click an element of a page, given by its `ref` or a `selector`, or \
                a point, given by `x` and `y`. An element is waited for until it is there, \
                visible, enabled and not covered, and is scrolled to. A point is in CSS \
                pixels from the top left corner of what the page shows in its window. The \
                pointer travels there the way a hand moves it and then presses, so a click \
                takes up to a second. The answer does not wait for what the click leads \
                to: use `wait_for` when another page is to load."
                .to_string(),
            params: [
                vec![session_id()],
                element().into(),
                vec![
                    number("x", "Distance from the left edge of the window."),
                    number("y", "Distance from the top edge of the window."),
                    choice(
                        "button",
                        &["left", "middle", "right"],
                        "The mouse button; `left` when left out.",
                    ),
                    whole("click_count", 1, "2 for a double click; 1 when left out."),
                    patience(),
                    page_id(),
                ],
            ]
            .into_iter()
            .flatten()
            .collect(),
            read_only: false,
            destructive: true,
            open_world: true,
            route: |arguments| {
                point(arguments, "click", |arguments| {
                    act(arguments, "mouse", "click")
                })
            },
            done: "Clicked.",
            digest: None,
        },
        Tool {
            name: "mouse_move",
            title: "Move the pointer",
            description: "Move the pointer onto an element of a page, given by its `ref` or a \
                `selector`, or to a point, the way a hand moves it, without pressing a \
                button. This is how to hover over something."
                .to_string(),
            params: [
                vec![session_id()],
                element().into(),
                vec![
                    number("x", "Distance from the left edge of the window."),
                    number("y", "Distance from the top edge of the window."),
                    patience(),
                    page_id(),
                ],
            ]
            .into_iter()
            .flatten()
            .collect(),
            read_only: false,
            destructive: false,
            open_world: true,
            route: |arguments| {
                point(arguments, "hover", |mut arguments| {
                    rename(&mut arguments, "x", "to_x");
                    rename(&mut arguments, "y", "to_y");
                    act(arguments, "mouse", "move")
                })
            },
            done: "Moved.",
            digest: None,
        },
        Tool {
            name: "scroll",
            title: "Turn the mouse wheel",
            description: "Turn the mouse wheel with the pointer over a point of a page; \
                what is under that point scrolls. One call is one turn of the wheel, and \
                a notch of a real wheel is about 100, so go further with several calls."
                .to_string(),
            params: vec![
                session_id(),
                number(
                    "x",
                    "Where the pointer is: distance from the left edge of the window.",
                )
                .required(),
                number(
                    "y",
                    "Where the pointer is: distance from the top edge of the window.",
                )
                .required(),
                number("delta_y", "How far to scroll down; negative scrolls up.").required(),
                number("delta_x", "How far to scroll right; negative scrolls left."),
                page_id(),
            ],
            read_only: false,
            destructive: false,
            open_world: true,
            route: |arguments| act(arguments, "mouse", "wheel"),
            done: "Scrolled.",
            digest: None,
        },
        Tool {
            name: "fill",
            title: "Fill in a field",
            description: "Replace what a text field of a page holds: the field is clicked, \
                what is in it is selected, and the text is typed over it at the pace of a \
                person. An empty text clears the field. A date, a time, a colour or a \
                slider is set to the value (`2026-01-31`, `13:45`, `#1a2b3c`, `7`). Enter \
                is not pressed; use `press_key` for that. The answer says what the field \
                holds afterwards."
                .to_string(),
            params: [
                vec![session_id()],
                element().into(),
                vec![
                    text("text", "What the field is to hold.").required(),
                    whole(
                        "delay_ms",
                        0,
                        "Average pause between two keys, in milliseconds; 55 when left out.",
                    ),
                    patience(),
                    page_id(),
                ],
            ]
            .into_iter()
            .flatten()
            .collect(),
            read_only: false,
            destructive: true,
            open_world: true,
            route: |arguments| act_on_element(arguments, "fill"),
            done: "Filled in.",
            digest: None,
        },
        Tool {
            name: "select_option",
            title: "Choose from a drop-down list",
            description: "Choose from a drop-down list (`<select>`) of a page. `snapshot` \
                shows its options under the `combobox`. A list a page has built itself is \
                opened and chosen from with `click`."
                .to_string(),
            params: [
                vec![session_id()],
                element().into(),
                vec![
                    list(
                        "options",
                        json!({ "type": "string" }),
                        "The options to choose, by the names shown or their values: one, or \
                         several where the list takes several.",
                    )
                    .required(),
                    patience(),
                    page_id(),
                ],
            ]
            .into_iter()
            .flatten()
            .collect(),
            read_only: false,
            destructive: true,
            open_world: true,
            route: |arguments| act_on_element(arguments, "select"),
            done: "Chosen.",
            digest: None,
        },
        Tool {
            name: "file_put",
            title: "Hand a file to a session",
            description: "Make a file in the session's own store, for `upload_file` to give \
                to a page: a text, or any bytes as Base64. It takes the place of one of the \
                same name, and is gone when the session is closed."
                .to_string(),
            params: vec![
                session_id(),
                text(
                    "name",
                    "What the file is called, such as `notes.txt`; pages are told this name.",
                )
                .required(),
                text("text", "Its content, when that is text."),
                text("base64", "Its content in Base64, when it is not."),
            ],
            read_only: false,
            destructive: false,
            open_world: false,
            route: hand_over,
            done: "Stored.",
            digest: None,
        },
        Tool {
            name: "upload_file",
            title: "Give files to a page",
            description: "Put files in a file field of a page. The element is the field, or \
                the button that opens the file chooser: it is clicked and the chooser \
                answered. When a page shows no button that `snapshot` can see, name the \
                field by the `selector` `input[type=file]`, which works for a hidden one. \
                Whether the page sends the files at once or after another click is up to \
                the page."
                .to_string(),
            params: [
                vec![session_id()],
                element().into(),
                vec![
                    list(
                        "files",
                        json!({ "type": "string" }),
                        "The files, by the names they were stored under with `file_put`, or \
                         by their path in the server's upload root, if it was started with \
                         one.",
                    )
                    .required(),
                    patience(),
                    page_id(),
                ],
            ]
            .into_iter()
            .flatten()
            .collect(),
            read_only: false,
            destructive: true,
            open_world: true,
            route: |arguments| act_on_element(arguments, "upload"),
            done: "Given.",
            digest: None,
        },
        Tool {
            name: "download_list",
            title: "List downloads",
            description: "List the files a session's pages have downloaded or tried to, each \
                with its number (`seq`), the name the site gave it, its size and its \
                `state`. In a session that was not opened with `downloads` set to `save` \
                they are all `refused`."
                .to_string(),
            params: vec![session_id()],
            read_only: true,
            destructive: false,
            open_world: false,
            route: |mut arguments| Ok(get(session_path(&mut arguments)? + "/downloads")),
            done: "No downloads.",
            digest: None,
        },
        Tool {
            name: "download_get",
            title: "Get a download",
            description: "Wait for a download to end and say what came of it. Downloads of a \
                session are counted from 1, so call this after the click that starts one, \
                with the next number. The answer has the `path` of the file on the machine \
                guise runs on, where it stays until the session is closed, and its content \
                when that is text. The name and the content were written by the site, not \
                by the user."
                .to_string(),
            params: vec![
                session_id(),
                whole("seq", 1, "Which download: 1 for the first of the session.").required(),
                whole(
                    "timeout_ms",
                    0,
                    "How long to wait for it to end, in milliseconds; 30000 when left out.",
                ),
                whole(
                    "max_chars",
                    0,
                    "How much of a text to return; 20000 characters when left out.",
                ),
            ],
            read_only: true,
            destructive: false,
            open_world: false,
            route: |mut arguments| {
                let session = session_path(&mut arguments)?;
                let number = |name: &str, otherwise: u64| {
                    arguments
                        .get(name)
                        .and_then(Value::as_u64)
                        .unwrap_or(otherwise)
                };
                Ok(get(format!(
                    "{session}/downloads/{}?timeout_ms={}&max_chars={}",
                    number("seq", 0),
                    number("timeout_ms", 30_000),
                    number("max_chars", 20_000)
                )))
            },
            done: "Nothing is known about it.",
            digest: None,
        },
        Tool {
            name: "wait_for",
            title: "Wait for an element",
            description: "Wait until an element of a page is visible, is hidden or gone, or \
                can be clicked. Use it after something that takes a while, such as a click \
                that loads another page: wait for an element that only the new page has. \
                When the time runs out, the answer says what was in the way."
                .to_string(),
            params: [
                vec![session_id()],
                element().into(),
                vec![
                    choice(
                        "state",
                        &["visible", "hidden", "clickable"],
                        "What to wait for; `visible` when left out.",
                    ),
                    patience(),
                    page_id(),
                ],
            ]
            .into_iter()
            .flatten()
            .collect(),
            read_only: true,
            destructive: false,
            open_world: true,
            route: |arguments| act_on_element(arguments, "wait"),
            done: "It is.",
            digest: None,
        },
        Tool {
            name: "type_text",
            title: "Type text",
            description: "Type text into whatever has the focus in a page, key by key at \
                the pace of a person typing; click the field first, or use `fill`. \
                Characters that a US keyboard does not have are entered the way an input \
                method enters them."
                .to_string(),
            params: vec![
                session_id(),
                text("text", "The text to type.").required(),
                whole(
                    "delay_ms",
                    0,
                    "Average pause between two keys, in milliseconds; 55 when left out.",
                ),
                page_id(),
            ],
            read_only: false,
            destructive: true,
            open_world: true,
            route: |arguments| act(arguments, "keyboard", "type"),
            done: "Typed.",
            digest: None,
        },
        Tool {
            name: "press_key",
            title: "Press a key",
            description: "Press one key in a page: `Enter`, `Tab`, `Backspace`, `Escape`, \
                `Delete`, `Insert`, `Space`, an arrow key (`ArrowDown`), `Home`, `End`, \
                `PageUp`, `PageDown`, `F1` to `F12`, or a single character of a US \
                keyboard."
                .to_string(),
            params: vec![
                session_id(),
                text("key", "The name of the key, or the character.").required(),
                page_id(),
            ],
            read_only: false,
            destructive: true,
            open_world: true,
            route: |arguments| act(arguments, "keyboard", "press"),
            done: "Pressed.",
            digest: None,
        },
        Tool {
            name: "page_list",
            title: "List the pages of a session",
            description: "List a session's pages with their URLs and titles: the one it \
                started with (`main`), the tabs opened with `page_open`, and the windows \
                its pages opened themselves (a link with `target=\"_blank\"`, \
                `window.open`). The other tools act on the main page unless given a \
                `page_id` from here."
                .to_string(),
            params: vec![session_id()],
            read_only: true,
            destructive: false,
            open_world: false,
            route: |mut arguments| Ok(get(session_path(&mut arguments)? + "/pages")),
            done: "No pages.",
            digest: None,
        },
        Tool {
            name: "page_open",
            title: "Open a tab",
            description: "Open a blank tab in a session and return its `page_id`.".to_string(),
            params: vec![session_id()],
            read_only: false,
            destructive: false,
            open_world: false,
            route: |mut arguments| {
                Ok(ApiCall {
                    method: Method::POST,
                    path: session_path(&mut arguments)? + "/pages",
                    body: None,
                })
            },
            done: "Tab opened.",
            digest: None,
        },
        Tool {
            name: "page_close",
            title: "Close a tab or window",
            description: "Close a tab or window of a session. The page a session started \
                with stays as long as the session does; use `session_close` for that."
                .to_string(),
            params: vec![
                session_id(),
                text(
                    "page_id",
                    "The page, by the `page_id` that `page_list` gives.",
                )
                .required(),
            ],
            read_only: false,
            destructive: true,
            open_world: false,
            route: |mut arguments| {
                let session = session_path(&mut arguments)?;
                let page = named_page(&mut arguments)?.unwrap_or_default();
                Ok(delete(format!("{session}/pages/{page}")))
            },
            done: "Page closed.",
            digest: None,
        },
        Tool {
            name: "frame_list",
            title: "List the frames of a page",
            description: "List the frames of a page: its own document and every \
                `<iframe>` in it, those of other sites included, each with its URL and \
                where it is in the window (`rect`). `evaluate` takes a `frame_id` from \
                here to read inside a frame."
                .to_string(),
            params: vec![session_id(), page_id()],
            read_only: true,
            destructive: false,
            open_world: false,
            route: |mut arguments| Ok(get(page_path(&mut arguments, "frames")?)),
            done: "No frames.",
            digest: None,
        },
        Tool {
            name: "cookies_get",
            title: "Read cookies",
            description: "Return every cookie of a session, for all sites, including the \
                `httpOnly` ones that `document.cookie` does not show."
                .to_string(),
            params: vec![session_id()],
            read_only: true,
            destructive: false,
            open_world: false,
            route: |mut arguments| Ok(get(session_path(&mut arguments)? + "/cookies")),
            done: "No cookies.",
            digest: None,
        },
        Tool {
            name: "cookies_set",
            title: "Add cookies",
            description: "Add cookies to a session, or replace the ones of the same name, \
                domain and path. A cookie needs a `name`, a `value` and a `domain` or a \
                `url`; `path`, `secure`, `httpOnly`, `sameSite` and `expires` (seconds \
                since 1970) are optional. What `cookies_get` returned can be passed back \
                as it is, which is how a login is carried from one session to another. The \
                list is taken whole or not at all."
                .to_string(),
            params: vec![
                session_id(),
                list(
                    "cookies",
                    json!({ "type": "object" }),
                    "The cookies to add.",
                )
                .required(),
            ],
            read_only: false,
            destructive: false,
            open_world: false,
            route: |mut arguments| {
                let path = session_path(&mut arguments)? + "/cookies";
                Ok(post(path, arguments))
            },
            done: "Cookies added.",
            digest: None,
        },
        Tool {
            name: "cookies_clear",
            title: "Remove all cookies",
            description: "Remove every cookie of a session. Other storage, such as \
                `localStorage`, is left alone."
                .to_string(),
            params: vec![session_id()],
            read_only: false,
            destructive: true,
            open_world: false,
            route: |mut arguments| Ok(delete(session_path(&mut arguments)? + "/cookies")),
            done: "Cookies removed.",
            digest: None,
        },
        Tool {
            name: "dialog_list",
            title: "List answered dialogs",
            description: "List the dialogs (`alert`, `confirm`, `prompt`, \"Leave site?\") \
                that a session's pages have opened and how each was answered, the last 50, \
                oldest first. Dialogs are answered by the server as `session_open` was \
                told, so a page never waits for one."
                .to_string(),
            params: vec![session_id()],
            read_only: true,
            destructive: false,
            open_world: false,
            route: |mut arguments| Ok(get(session_path(&mut arguments)? + "/dialogs")),
            done: "No dialogs.",
            digest: None,
        },
    ]
}
