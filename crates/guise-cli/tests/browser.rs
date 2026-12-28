//! End-to-end tests that drive a real browser through the HTTP API, and through the MCP
//! tools that stand for it.
//!
//! They are ignored by default, because they need a Chromium on the machine:
//!
//! ```text
//! GUISE_BROWSER_PATH=/path/to/fingerprint-chromium \
//!   cargo test -p guise-cli --test browser -- --ignored
//! ```
//!
//! Without `GUISE_BROWSER_PATH` the first installed Chrome or Chromium is used. What only
//! the patched browser can do (the claimed platform, GPU and memory) is checked only when
//! the server reports that it is running one.

mod common;

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
#[cfg(unix)]
use common::kill_at_once;
use common::{
    Agent, FakeProxy, MCP_VERSION, Origin, Response, Server, dead_end, eventually, http, png_size,
    tool_error, tool_json, tool_text, with_mcp_meta,
};
use serde_json::{Value, json};

/// Held by every test here for as long as it runs. They run side by side, each with
/// browsers of its own, except for the one that measures how input is timed: a page on
/// a busy machine gets its pointer positions late and several at once, whatever it was
/// sent, so that test has the machine to itself.
static MACHINE: RwLock<()> = RwLock::new(());

fn alongside_others() -> RwLockReadGuard<'static, ()> {
    MACHINE.read().unwrap_or_else(PoisonError::into_inner)
}

fn by_itself() -> RwLockWriteGuard<'static, ()> {
    MACHINE.write().unwrap_or_else(PoisonError::into_inner)
}

fn windows(seed: u32) -> Value {
    json!({ "generate_options": { "seed": seed, "platform": "windows" } })
}

fn patched(created: &Value) -> bool {
    created["browser_kind"] == "fingerprint_chromium"
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_session_navigates_evaluates_captures_and_closes() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);

    let (id, created) = server.open(windows(1));
    assert_eq!(created["isolation_mode"], "dedicated");
    assert_eq!(created["persistent"], false);
    assert_eq!(created["profile"]["seed"], 1);

    let listed = server.request("GET", "/v1/sessions", None).json();
    assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
    assert_eq!(listed[0]["session_id"], id.as_str());
    assert_eq!(server.profile_dirs().len(), 1);

    let navigated = server.navigate(&id, &origin.url("/hello"));
    assert_eq!(navigated.status, 200, "{}", navigated.text());
    assert_eq!(navigated.json()["outcome"], "document");
    assert_eq!(server.eval(&id, "document.title"), "/hello");
    // A promise is awaited, and structured values come back as JSON.
    assert_eq!(
        server.eval(
            &id,
            "new Promise(done => setTimeout(() => done({ n: 6 * 7 }), 20))"
        ),
        json!({ "n": 42 })
    );

    let shot = server.request("GET", &format!("/v1/sessions/{id}/screenshot"), None);
    assert_eq!(shot.status, 200);
    assert_eq!(
        shot.headers.get("content-type").map(String::as_str),
        Some("image/png")
    );
    let (width, height) = png_size(&shot.body).expect("a PNG image");
    let scale = created["profile"]["screen"]["device_scale_factor"]
        .as_f64()
        .unwrap();
    let inner = server.eval(&id, "[innerWidth, innerHeight]");
    let expected = |css: &Value| css.as_f64().unwrap() * scale;
    assert!(
        (f64::from(width) - expected(&inner[0])).abs() <= 1.0,
        "{width} for {inner}"
    );
    assert!(
        (f64::from(height) - expected(&inner[1])).abs() <= 1.0,
        "{height} for {inner}"
    );

    assert_eq!(server.close(&id).status, 204);
    assert_eq!(
        server.request("GET", "/v1/sessions", None).json(),
        json!([])
    );
    assert_eq!(server.navigate(&id, &origin.url("/hello")).status, 404);
    assert_eq!(server.close(&id).status, 404);
    // The browser is gone, and so is the profile directory it ran in.
    assert!(
        eventually(Duration::from_secs(10), || server.profile_dirs().is_empty()),
        "{:?}",
        server.profile_dirs()
    );
    let health = server.request("GET", "/health", None).json();
    assert_eq!(health["pool"]["active_browsers"], 0);
}

/// What a page, and a worker it starts, can read about the machine.
const IDENTITY: &str = r#"(async () => {
  const worker = await new Promise(done => {
    const source = 'postMessage({ua: navigator.userAgent, cores: navigator.hardwareConcurrency, languages: navigator.languages})';
    const w = new Worker(URL.createObjectURL(new Blob([source])));
    w.onmessage = e => done(e.data);
    w.onerror = () => done(null);
  });
  const gl = document.createElement('canvas').getContext('webgl');
  const info = gl && gl.getExtension('WEBGL_debug_renderer_info');
  return {
    ua: navigator.userAgent, platform: navigator.platform, languages: navigator.languages,
    timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
    cores: navigator.hardwareConcurrency, memory: navigator.deviceMemory,
    screen: [screen.width, screen.height, screen.availWidth, screen.availHeight],
    dpr: devicePixelRatio, focused: document.hasFocus(), webdriver: navigator.webdriver,
    window: [innerWidth, innerHeight, outerWidth, outerHeight],
    renderer: info ? gl.getParameter(info.UNMASKED_RENDERER_WEBGL) : null,
    worker,
  };
})()"#;

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_dedicated_page_reports_what_its_profile_says() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, created) = server.open(json!({
        "generate_options": {
            "seed": 2, "platform": "windows", "locale": "de-DE", "timezone": "Europe/Berlin"
        }
    }));
    let profile = &created["profile"];
    assert_eq!(server.navigate(&id, &origin.url("/identity")).status, 200);
    let seen = server.eval(&id, IDENTITY);

    assert_eq!(seen["ua"], profile["user_agent"]);
    assert_eq!(seen["languages"][0], "de-DE");
    assert_eq!(seen["timezone"], "Europe/Berlin");
    assert_eq!(seen["cores"], profile["hardware_concurrency"]);
    let screen = &profile["screen"];
    assert_eq!(
        seen["screen"],
        json!([
            screen["width"],
            screen["height"],
            screen["avail_width"],
            screen["avail_height"]
        ])
    );
    assert_eq!(seen["dpr"].as_f64(), screen["device_scale_factor"].as_f64());
    assert_eq!(seen["focused"], true);
    assert_eq!(seen["webdriver"], false);
    // A window with browser chrome, inside the usable part of the screen.
    let window: Vec<f64> = seen["window"]
        .as_array()
        .expect("window sizes")
        .iter()
        .filter_map(Value::as_f64)
        .collect();
    assert!(window[1] < window[3], "no browser chrome: {window:?}");
    assert!(
        window[2] <= screen["avail_width"].as_f64().unwrap(),
        "{window:?}"
    );
    assert!(
        window[3] <= screen["avail_height"].as_f64().unwrap(),
        "{window:?}"
    );

    // The server saw the same identity in the request headers.
    let headers = origin.headers_of("/identity").expect("the page request");
    assert_eq!(
        headers.get("user-agent").map(String::as_str),
        profile["user_agent"].as_str()
    );
    assert_eq!(
        headers.get("accept-language").map(String::as_str),
        profile["locale_tz"]["accept_language"].as_str()
    );

    if patched(&created) {
        assert_eq!(seen["platform"], "Win32");
        assert_eq!(seen["memory"], profile["device_memory_gb"]);
        // Seed 2 selects the third entry of the browser's Windows GPU table.
        let renderer = seen["renderer"].as_str().unwrap_or_default();
        assert!(renderer.contains("RTX 3060 Laptop GPU"), "{renderer}");
        assert_eq!(
            headers.get("sec-ch-ua-platform").map(String::as_str),
            Some("\"Windows\"")
        );
        // Workers are not reached by per-page overrides; the command line covers them.
        assert_eq!(seen["worker"]["ua"], profile["user_agent"]);
        assert_eq!(seen["worker"]["cores"], profile["hardware_concurrency"]);
        assert_eq!(seen["worker"]["languages"], seen["languages"]);
    }
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_display_limit_reaches_the_page() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&["--max-browsers", "2"]);
    // Without a limit seed 2 is an iMac and seed 8 a Windows laptop on a 4K monitor.
    for (platform, seed) in [("macos", 2), ("windows", 8)] {
        let (id, created) = server.open(json!({
            "generate_options": {
                "seed": seed, "platform": platform, "max_display_pixels": 2_073_600
            }
        }));
        assert_eq!(server.navigate(&id, &origin.url("/screen")).status, 200);
        let panel = server.eval(
            &id,
            "Math.round(screen.width * devicePixelRatio) * Math.round(screen.height * devicePixelRatio)",
        );
        let screen = &created["profile"]["screen"];
        assert_eq!(panel, 2_073_600, "{platform}: {screen}");
        // No more of it can be used by windows than there is.
        let seen = server.eval(
            &id,
            "({ width: screen.width, height: screen.height, avail_width: screen.availWidth, \
                avail_height: screen.availHeight, device_scale_factor: devicePixelRatio, \
                color_depth: screen.colorDepth })",
        );
        for (what, value) in screen.as_object().unwrap() {
            assert_eq!(
                seen[what].as_f64(),
                value.as_f64(),
                "{platform}, {what}: {seen} instead of {screen}"
            );
        }
        assert_eq!(server.close(&id).status, 204);
    }
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn shared_sessions_keep_their_own_storage_and_display() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&["--isolation", "shared"]);

    // One generated profile, stored and sent back three times with a display of its own.
    let (first, created) = server.open(windows(1));
    assert_eq!(server.close(&first).status, 204);
    let with_display = |width: u32, height: u32, scale: f64| {
        let mut profile = created["profile"].clone();
        profile["screen"] = json!({
            "width": width, "height": height, "avail_width": width, "avail_height": height - 48,
            "device_scale_factor": scale, "color_depth": 24
        });
        profile
    };
    let displays = [
        (1536, 864, 1.25),
        (1920, 1080, 1.0),
        (1280, 720, 1.5),
        (1440, 900, 2.0),
    ];
    let sessions: Vec<(String, Value)> = displays
        .iter()
        .map(|&(width, height, scale)| {
            server.open(json!({ "profile": with_display(width, height, scale) }))
        })
        .collect();
    let browsers: Vec<&Value> = sessions
        .iter()
        .map(|(_, made)| &made["browser_id"])
        .collect();
    assert!(browsers.iter().all(|id| *id == browsers[0]), "{browsers:?}");
    assert_eq!(
        server.request("GET", "/health", None).json()["pool"]["active_browsers"],
        1
    );

    for ((id, made), &(width, height, scale)) in sessions.iter().zip(&displays) {
        assert_eq!(made["isolation_mode"], "shared");
        assert_eq!(server.navigate(id, &origin.url("/shared")).status, 200);
        let seen = server.eval(
            id,
            "({ dpr: devicePixelRatio, screen: [screen.width, screen.height], \
             focused: document.hasFocus(), ua: navigator.userAgent })",
        );
        // Exactly the scale, not a value that went through a single-precision division.
        assert_eq!(seen["dpr"].as_f64(), Some(scale), "{width}x{height}");
        assert_eq!(seen["screen"], json!([width, height]));
        assert_eq!(seen["focused"], true);
        assert_eq!(seen["ua"], made["profile"]["user_agent"]);
    }

    // Cookies and storage written in one session are not there in the next.
    let (writer, reader) = (&sessions[0].0, &sessions[1].0);
    server.eval(
        writer,
        "(localStorage.setItem('k', 'secret'), document.cookie = 'c=secret; path=/', 1)",
    );
    let read = "[localStorage.getItem('k'), document.cookie]";
    assert_eq!(server.eval(writer, read), json!(["secret", "c=secret"]));
    assert_eq!(server.eval(reader, read), json!([null, ""]));

    for (id, _) in &sessions {
        assert_eq!(server.close(id).status, 204);
    }
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn navigation_reports_how_it_ended() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(windows(1));

    // An error page is still a document.
    let missing = server.navigate(&id, &origin.url("/missing"));
    assert_eq!(missing.status, 200, "{}", missing.text());
    assert_eq!(server.eval(&id, "document.title"), "/missing");

    assert_eq!(server.navigate(&id, &origin.url("/page")).status, 200);
    let fragment = server.navigate(&id, &origin.url("/page#part"));
    assert_eq!(fragment.status, 200);
    assert_eq!(fragment.json()["outcome"], "same_document");

    let started = Instant::now();
    let slow = server.navigate_with(
        &id,
        json!({ "url": origin.url("/slow?ms=8000"), "timeout_ms": 500 }),
    );
    assert_eq!(slow.status, 504, "{}", slow.text());
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    // The navigation was cancelled: the session is still on its page and takes the next.
    assert_eq!(
        server.eval(&id, "location.pathname + location.hash"),
        "/page#part"
    );
    assert_eq!(server.navigate(&id, &origin.url("/after")).status, 200);
    assert_eq!(server.eval(&id, "document.title"), "/after");

    assert_eq!(server.navigate(&id, "not a url").status, 400);
    // Local files are out of reach unless the server was started with --allow-local-urls.
    assert_eq!(server.navigate(&id, "file:///etc/hosts").status, 403);
    assert_eq!(server.eval(&id, "document.title"), "/after");

    // A server that gives no answer leaves the browser on its own error page.
    let failed = server.navigate(&id, &format!("http://{}/", dead_end()));
    assert_eq!(failed.status, 502);
    assert!(
        failed.error().contains("ERR_EMPTY_RESPONSE"),
        "{}",
        failed.error()
    );
    assert_eq!(server.eval(&id, "location.protocol"), "chrome-error:");

    // Another site needs a new renderer process, which is started on demand.
    assert_eq!(
        server
            .navigate(&id, &origin.url_on_localhost("/other-site"))
            .status,
        200
    );
    assert_eq!(
        server.eval(&id, "location.hostname + document.title"),
        "localhost/other-site"
    );
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn closing_a_session_interrupts_what_it_is_doing() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(windows(1));
    assert_eq!(server.navigate(&id, &origin.url("/start")).status, 200);

    std::thread::scope(|scope| {
        let navigation = scope.spawn(|| {
            server.navigate_with(
                &id,
                json!({ "url": origin.url("/slow?ms=20000"), "timeout_ms": 60000 }),
            )
        });
        std::thread::sleep(Duration::from_millis(700));
        let started = Instant::now();
        assert_eq!(server.close(&id).status, 204);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );

        let interrupted = navigation.join().expect("navigation thread");
        assert_eq!(interrupted.status, 410, "{}", interrupted.text());
    });
    assert_eq!(
        server.request("GET", "/v1/sessions", None).json(),
        json!([])
    );
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn mouse_and_keyboard_reach_the_page() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(windows(1));
    assert_eq!(server.navigate(&id, &origin.url("/form")).status, 200);

    let input = |device: &str, body: Value| {
        let sent = server.request("POST", &format!("/v1/sessions/{id}/{device}"), Some(&body));
        assert!(
            sent.status == 200 || sent.status == 204,
            "{device}: {}",
            sent.text()
        );
    };
    input(
        "mouse",
        json!({ "action": "move", "from_x": 400, "from_y": 300, "to_x": 60, "to_y": 40 }),
    );
    input("mouse", json!({ "action": "click", "x": 60, "y": 40 }));
    input(
        "keyboard",
        json!({ "action": "type", "text": "Hello, guise", "delay_ms": 5 }),
    );

    let seen = server.eval(
        &id,
        "({ clicks: document.documentElement.dataset.clicks, \
         active: document.activeElement.id, value: document.getElementById('q').value, \
         focused: document.getElementById('q').matches(':focus') })",
    );
    assert_eq!(
        seen,
        json!({ "clicks": "1", "active": "q", "value": "Hello, guise", "focused": true })
    );
}

/// Has the page note the time and place of every pointer and key event from now on.
const RECORD_INPUT: &str = "(() => { const log = []; \
    const note = event => { \
        log.push([event.type, event.timeStamp, event.clientX ?? 0, event.clientY ?? 0]); \
        document.documentElement.dataset.input = JSON.stringify(log); }; \
    for (const type of ['pointermove', 'mousedown', 'mouseup', 'keydown', 'keyup']) \
        addEventListener(type, note, true); \
    return 0; })()";

/// One recorded event: when, in milliseconds, and where.
#[derive(Debug, Clone, Copy)]
struct Seen {
    at: f64,
    x: f64,
    y: f64,
}

/// The recorded events of one type, in the order they happened.
fn recorded(server: &Server, id: &str, kind: &str) -> Vec<Seen> {
    let log = server.eval(id, "document.documentElement.dataset.input || '[]'");
    let events: Vec<(String, f64, f64, f64)> =
        serde_json::from_str(log.as_str().expect("a log")).expect("recorded events");
    events
        .into_iter()
        .filter(|(seen, ..)| seen == kind)
        .map(|(_, at, x, y)| Seen { at, x, y })
        .collect()
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len() as f64
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn input_arrives_the_way_a_hand_gives_it() {
    let _machine = by_itself();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    // Seed 1 is a 1920x1080 laptop panel at 125%: a CSS pixel is a pixel and a quarter.
    let (id, created) = server.open(windows(1));
    let scale = created["profile"]["screen"]["device_scale_factor"]
        .as_f64()
        .expect("a scale");
    assert_eq!(scale, 1.25);
    assert_eq!(server.navigate(&id, &origin.url("/form")).status, 200);
    server.eval(&id, RECORD_INPUT);
    let input = |device: &str, body: Value| {
        server.request("POST", &format!("/v1/sessions/{id}/{device}"), Some(&body))
    };

    // Across the page, from wherever the pointer is.
    let moved = input(
        "mouse",
        json!({ "action": "move", "to_x": 900, "to_y": 300 }),
    );
    assert_eq!(moved.status, 204, "{}", moved.text());
    let path = recorded(&server, &id, "pointermove");
    assert!(path.len() >= 12, "only {} positions", path.len());
    let end = path[path.len() - 1];
    assert_eq!((end.x, end.y), (900.0, 300.0));
    for seen in &path {
        // A pointer is on a pixel of the display, never between two.
        for value in [seen.x, seen.y] {
            let pixels = value * scale;
            assert!(
                (pixels - pixels.round()).abs() < 1e-3,
                "{value} is between pixels"
            );
        }
    }
    let hops: Vec<(f64, f64)> = path
        .windows(2)
        .map(|pair| {
            let moved = (pair[1].x - pair[0].x).hypot(pair[1].y - pair[0].y);
            (moved, pair[1].at - pair[0].at)
        })
        .collect();
    // One position per frame or so, not at a fixed interval, and no leaps: a longer hop
    // only after a longer time (a busy machine can hold a position back).
    let mut times: Vec<f64> = hops.iter().map(|(_, took)| *took).collect();
    times.sort_by(f64::total_cmp);
    let median = times[times.len() / 2];
    assert!((12.0..24.0).contains(&median), "{hops:?}");
    assert!(
        hops.iter().all(|(moved, took)| *moved < 20.0 + 8.0 * took),
        "{hops:?}"
    );
    let intervals: std::collections::BTreeSet<u64> =
        hops.iter().map(|(_, took)| (took * 10.0) as u64).collect();
    assert!(intervals.len() > hops.len() / 3, "{hops:?}");
    // Slow, fast, slow: at its fastest the pointer covers several times the ground it
    // does on setting off and on coming to rest.
    let speeds: Vec<f64> = hops.iter().map(|(moved, took)| moved / took).collect();
    let mut fastest = speeds.clone();
    fastest.sort_by(f64::total_cmp);
    let peak = mean(&fastest[fastest.len() - 3..]);
    let fifth = speeds.len() / 5;
    assert!(peak > 2.0 * speeds[0], "{speeds:?}");
    assert!(
        peak > 2.0 * mean(&speeds[speeds.len() - fifth..]),
        "{speeds:?}"
    );

    // A click somewhere else takes the pointer there first; it does not jump.
    let clicked = input("mouse", json!({ "action": "click", "x": 60, "y": 40 }));
    assert_eq!(clicked.status, 204, "{}", clicked.text());
    let path = recorded(&server, &id, "pointermove");
    let way = &path[hops.len() + 1..];
    assert!(way.len() >= 10, "only {} positions on the way", way.len());
    let first = way[0];
    assert!(
        (first.x - 900.0).hypot(first.y - 300.0) < 0.5 * (900.0f64 - 60.0).hypot(300.0 - 40.0),
        "the pointer leapt to {first:?}"
    );
    let arrived = way[way.len() - 1];
    assert_eq!((arrived.x, arrived.y), (60.0, 40.0));
    let (down, up) = (
        recorded(&server, &id, "mousedown")[0],
        recorded(&server, &id, "mouseup")[0],
    );
    assert_eq!((down.x, down.y), (60.0, 40.0));
    assert!(down.at - arrived.at > 30.0, "pressed on arrival");
    let held = up.at - down.at;
    assert!((45.0..220.0).contains(&held), "held for {held} ms");

    // Keys are neither held nor spaced evenly.
    let typed = input(
        "keyboard",
        json!({ "action": "type", "text": "the quick brown fox", "delay_ms": 30 }),
    );
    assert_eq!(typed.status, 204, "{}", typed.text());
    assert_eq!(
        server.eval(&id, "document.getElementById('q').value"),
        "the quick brown fox"
    );
    let (downs, ups) = (
        recorded(&server, &id, "keydown"),
        recorded(&server, &id, "keyup"),
    );
    assert_eq!((downs.len(), ups.len()), (19, 19));
    let spread = |values: &[f64]| {
        let low = values.iter().cloned().fold(f64::MAX, f64::min);
        let high = values.iter().cloned().fold(f64::MIN, f64::max);
        (low, high)
    };
    let holds: Vec<f64> = downs.iter().zip(&ups).map(|(d, u)| u.at - d.at).collect();
    let (shortest, longest) = spread(&holds);
    assert!(shortest > 20.0 && longest > 1.2 * shortest, "{holds:?}");
    let gaps: Vec<f64> = downs
        .windows(2)
        .map(|pair| pair[1].at - pair[0].at)
        .collect();
    let (shortest, longest) = spread(&gaps);
    // No two keys are sent closer than 40 ms. A page that is slow to get to one of them
    // sees them closer than they were sent, so less than that is asked for here.
    assert!(shortest > 15.0 && longest > 1.5 * shortest, "{gaps:?}");

    // Half a starting point is a mistake, not a guess to be made.
    let half = input(
        "mouse",
        json!({ "action": "move", "from_x": 300, "to_x": 10, "to_y": 10 }),
    );
    assert_eq!(half.status, 400);
    assert!(half.error().contains("from_y"), "{}", half.error());
}

/// What the dialogs in a list were and how they were answered.
fn answers(dialogs: &[Value]) -> Vec<(&str, &str, bool)> {
    dialogs
        .iter()
        .map(|dialog| {
            (
                dialog["type"].as_str().expect("type"),
                dialog["message"].as_str().expect("message"),
                dialog["accepted"].as_bool().expect("accepted"),
            )
        })
        .collect()
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_dialog_does_not_hold_up_the_session() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(windows(1));
    assert_eq!(server.navigate(&id, &origin.url("/page")).status, 200);
    assert!(server.dialogs(&id).is_empty());

    // Opened by the page on its own, with nothing waiting for it.
    server.eval(
        &id,
        "setTimeout(() => { alert('saved'); document.title = 'after alert'; }, 50); 0",
    );
    assert!(eventually(Duration::from_secs(5), || {
        server.eval(&id, "document.title") == "after alert"
    }));
    let png = server.request("GET", &format!("/v1/sessions/{id}/screenshot"), None);
    assert_eq!(png.status, 200);

    // Each answer is OK, a prompt keeps the text it suggested, and none comes faster
    // than a person could have clicked.
    let seen = server.eval(
        &id,
        "(() => { const start = performance.now(); const sure = confirm('sure?'); \
         const took = performance.now() - start; \
         return [sure, prompt('name?', 'Anna'), prompt('empty?'), took]; })()",
    );
    assert_eq!(seen[0], true);
    assert_eq!(seen[1], "Anna");
    assert_eq!(seen[2], "");
    let took = seen[3].as_f64().expect("a duration");
    assert!((300.0..2000.0).contains(&took), "answered after {took} ms");

    // "Leave site?" is only asked of a page the user has touched.
    server.eval(
        &id,
        "addEventListener('beforeunload', event => { event.preventDefault(); event.returnValue = 'x'; }); 0",
    );
    let click = json!({ "action": "click", "x": 50, "y": 50 });
    let clicked = server.request("POST", &format!("/v1/sessions/{id}/mouse"), Some(&click));
    assert_eq!(clicked.status, 204, "{}", clicked.text());
    let left = server.navigate(&id, &origin.url("/elsewhere"));
    assert_eq!(left.status, 200, "{}", left.text());
    assert_eq!(server.eval(&id, "document.title"), "/elsewhere");

    let dialogs = server.dialogs(&id);
    assert_eq!(
        answers(&dialogs),
        [
            ("alert", "saved", true),
            ("confirm", "sure?", true),
            ("prompt", "name?", true),
            ("prompt", "empty?", true),
            ("beforeunload", "", true),
        ]
    );
    assert_eq!(dialogs[0]["seq"], 1);
    assert_eq!(dialogs[4]["seq"], 5);
    assert_eq!(dialogs[0]["url"], origin.url("/page"));
    assert_eq!(dialogs[2]["default_prompt"], "Anna");
    assert_eq!(dialogs[1].get("default_prompt"), None);
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_dialog_in_a_popup_does_not_hold_up_the_page_that_opened_it() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(windows(1));
    assert_eq!(server.navigate(&id, &origin.url("/page")).status, 200);

    // In the same breath as opening it, before anything else could get to the popup.
    let opened = server.eval(
        &id,
        "(() => { const popup = window.open('/popup'); popup.alert('at once'); return 'returned'; })()",
    );
    assert_eq!(opened, "returned");
    // And from the popup's own script, later on.
    server.eval(
        &id,
        "(() => { const popup = window.open('/popup'); \
         popup.setTimeout(() => { popup.document.title = String(popup.confirm('later')); \
         document.title = 'popup answered'; }, 300); return 0; })()",
    );
    assert!(eventually(Duration::from_secs(5), || {
        server.eval(&id, "document.title") == "popup answered"
    }));

    assert_eq!(
        answers(&server.dialogs(&id)),
        [("alert", "at once", true), ("confirm", "later", true)]
    );
    // A page of its own again right away: opening popups did not leave it waiting.
    assert_eq!(server.navigate(&id, &origin.url("/after")).status, 200);
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn sessions_of_one_browser_answer_dialogs_each_their_own_way() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&["--isolation", "shared"]);
    let mut accepting = windows(1);
    accepting["dialogs"] = json!("accept");
    let mut dismissing = windows(1);
    dismissing["dialogs"] = json!("dismiss");
    let (yes, first) = server.open(accepting);
    let (no, second) = server.open(dismissing);
    assert_eq!(first["browser_id"], second["browser_id"]);

    let ask = "[confirm('sure?'), prompt('name?', 'Anna'), (alert('done'), 'closed')]";
    for id in [&yes, &no] {
        assert_eq!(server.navigate(id, &origin.url("/page")).status, 200);
    }
    assert_eq!(server.eval(&yes, ask), json!([true, "Anna", "closed"]));
    assert_eq!(server.eval(&no, ask), json!([false, null, "closed"]));

    // A session that says no still leaves a page it is sent away from.
    server.eval(
        &no,
        "addEventListener('beforeunload', event => { event.preventDefault(); event.returnValue = 'x'; }); 0",
    );
    let click = json!({ "action": "click", "x": 50, "y": 50 });
    server.request("POST", &format!("/v1/sessions/{no}/mouse"), Some(&click));
    assert_eq!(server.navigate(&no, &origin.url("/elsewhere")).status, 200);

    assert_eq!(
        answers(&server.dialogs(&yes)),
        [
            ("confirm", "sure?", true),
            ("prompt", "name?", true),
            ("alert", "done", true)
        ]
    );
    assert_eq!(
        answers(&server.dialogs(&no)),
        [
            ("confirm", "sure?", false),
            ("prompt", "name?", false),
            ("alert", "done", false),
            ("beforeunload", "", true)
        ]
    );

    // A new session in the same browser starts with a list of its own.
    assert_eq!(server.close(&yes).status, 204);
    let (third, created) = server.open(windows(2));
    assert_eq!(created["browser_id"], first["browser_id"]);
    assert!(server.dialogs(&third).is_empty());
}

/// What a page finds out about where and in what language its visitor lives.
fn place_seen_by_the_page(server: &Server, id: &str) -> Value {
    server.eval(
        id,
        "(() => { const intl = Intl.DateTimeFormat().resolvedOptions(); \
         return { zone: intl.timeZone, locale: intl.locale, language: navigator.language, \
         languages: navigator.languages.join(), \
         january: new Date(2026, 0, 15, 12).getTimezoneOffset() }; })()",
    )
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_profile_follows_where_its_traffic_leaves() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let proxy = FakeProxy::start();
    let server = Server::with_browser(&["--exit-lookup-url", &origin.url("/where")]);

    // Without a proxy the lookup service is asked directly, and sees Tokyo.
    let (direct, created) = server.open(windows(1));
    assert_eq!(
        created["exit"],
        json!({ "ip": "198.51.100.7", "country": "JP", "timezone": "Asia/Tokyo" })
    );
    let claimed = &created["profile"]["locale_tz"];
    assert_eq!(claimed["timezone"], "Asia/Tokyo");
    assert_eq!(claimed["locale"], "ja-JP");
    assert_eq!(
        claimed["accept_language"],
        "ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7"
    );
    assert_eq!(server.navigate(&direct, &origin.url("/page")).status, 200);
    // The locale has the name a browser in that language gives it (see
    // `a_browser_of_its_own_is_in_the_language_of_its_session`).
    assert_eq!(
        place_seen_by_the_page(&server, &direct),
        json!({
            "zone": "Asia/Tokyo", "locale": "ja", "language": "ja-JP",
            "languages": "ja-JP,ja,en-US,en", "january": -540
        })
    );
    let headers = origin.headers_of("/page").expect("the page was asked for");
    assert_eq!(
        headers.get("accept-language").map(String::as_str),
        Some("ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7")
    );

    // Through a proxy it is asked through that proxy, and sees Berlin.
    let mut proxied = windows(2);
    proxied["proxy"] = json!(format!("http://{}", proxy.addr));
    let (through, created) = server.open(proxied);
    assert_eq!(created["exit"]["country"], "DE");
    assert_eq!(created["exit"]["ip"], "203.0.113.9");
    assert!(proxy.request_for("/where").is_some());
    assert_eq!(
        server.navigate(&through, "http://example.test/").status,
        200
    );
    assert_eq!(
        place_seen_by_the_page(&server, &through),
        json!({
            "zone": "Europe/Berlin", "locale": "de", "language": "de-DE",
            "languages": "de-DE,de,en-US,en", "january": -60
        })
    );

    // What a request says itself stands. Only what it leaves open is looked up.
    let mut half = windows(3);
    half["generate_options"]["timezone"] = json!("America/Chicago");
    let (id, created) = server.open(half);
    assert_eq!(server.close(&id).status, 204);
    assert_eq!(created["exit"]["country"], "JP");
    assert_eq!(
        created["profile"]["locale_tz"]["timezone"],
        "America/Chicago"
    );
    assert_eq!(created["profile"]["locale_tz"]["locale"], "ja-JP");

    let mut whole = windows(4);
    whole["generate_options"]["timezone"] = json!("America/Chicago");
    whole["generate_options"]["locale"] = json!("es-MX");
    let (id, created) = server.open(whole);
    assert_eq!(server.close(&id).status, 204);
    assert_eq!(created["exit"], Value::Null);
    assert_eq!(created["profile"]["locale_tz"]["locale"], "es-MX");

    // A profile that is handed in whole is nobody's to change.
    let ready = server
        .request(
            "POST",
            "/v1/profiles/generate",
            Some(&json!({ "seed": 5, "platform": "windows" })),
        )
        .json();
    let (_, created) = server.open(json!({ "profile": ready["profile"] }));
    assert_eq!(created["exit"], Value::Null);
    assert_eq!(
        created["profile"]["locale_tz"]["timezone"],
        "America/New_York"
    );

    // One route is asked about once, however many sessions take it.
    assert_eq!(origin.count_of("/where"), 1);
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn sessions_of_one_browser_follow_each_their_own_exit() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let proxy = FakeProxy::start();
    let server = Server::with_browser(&[
        "--isolation",
        "shared",
        "--exit-lookup-url",
        &origin.url("/where"),
    ]);
    let (direct, first) = server.open(windows(1));
    let mut proxied = windows(2);
    proxied["proxy"] = json!(format!("http://{}", proxy.addr));
    let (through, second) = server.open(proxied);
    assert_eq!(first["browser_id"], second["browser_id"]);

    assert_eq!(server.navigate(&direct, &origin.url("/page")).status, 200);
    assert_eq!(
        server.navigate(&through, "http://example.test/").status,
        200
    );
    let here = place_seen_by_the_page(&server, &direct);
    let there = place_seen_by_the_page(&server, &through);
    assert_eq!(
        (&here["zone"], &here["locale"], &here["january"]),
        (&json!("Asia/Tokyo"), &json!("ja-JP"), &json!(-540))
    );
    assert_eq!(
        (&there["zone"], &there["locale"], &there["january"]),
        (&json!("Europe/Berlin"), &json!("de-DE"), &json!(-60))
    );
}

/// Where, in what `/noting` notes, the date is that is written the way of a locale.
const DATE_AS_WRITTEN: usize = 7;

/// What a document or a worker reads of the language its browser is in: the name of the
/// locale, and a date and a number written its way. The date is the same in every time
/// zone, which is another matter (see [`ZONE`]).
const TONGUE: &str = "[Intl.DateTimeFormat().resolvedOptions().locale, \
                      new Date(Date.UTC(2026, 0, 15, 12)).toLocaleString(undefined, { timeZone: 'UTC' }), \
                      (1234.5).toLocaleString()]";

/// What a document or a worker reads of the time zone it is in: its name, and how many
/// minutes behind UTC it is in January and in July.
const ZONE: &str = "[Intl.DateTimeFormat().resolvedOptions().timeZone, \
                    new Date(2026, 0, 15).getTimezoneOffset(), \
                    new Date(2026, 6, 15).getTimezoneOffset()]";

/// Whether a browser on this machine can be told its time zone when it is started,
/// whatever browser it is: `fingerprint-chromium` has a switch for it everywhere.
const ZONE_IS_TOLD_AT_START: bool = cfg!(any(target_os = "macos", target_os = "linux"));

/// The value of `what` as a worker of the page reads it.
fn read_by_a_worker(server: &Server, id: &str, what: &str) -> Value {
    let asked = format!(
        "new Promise(done => {{ \
         const worker = new Worker(URL.createObjectURL(new Blob([`postMessage({what})`]))); \
         worker.onmessage = said => done(said.data); }})"
    );
    server.eval(id, &asked)
}

/// The value of `what` as a service worker of the page's site reads it.
fn read_by_a_service_worker(server: &Server, id: &str, what: &str) -> Value {
    let asked = format!(
        "(async () => {{ \
         const registered = await navigator.serviceWorker.register('/answering.js'); \
         const worker = registered.installing || registered.waiting || registered.active; \
         const line = new MessageChannel(); \
         return await new Promise(done => {{ \
           line.port1.onmessage = said => done(said.data); \
           worker.postMessage(`{what}`, [line.port2]); }}); }})()"
    );
    server.eval(id, &asked)
}

/// The frame from another site that `/nest` has.
fn frame_from_elsewhere(server: &Server, id: &str) -> String {
    let frames = server.frames(id, None);
    frame(&frames, "/nest-inner", "")["frame_id"]
        .as_str()
        .expect("a frame id")
        .to_string()
}

/// The value of `what` as the frame from another site reads it that `/nest` has.
fn read_by_a_frame_from_elsewhere(server: &Server, id: &str, what: &str) -> Value {
    let far = frame_from_elsewhere(server, id);
    server.eval_in(id, None, Some(&far), what)
}

/// The value of `what` as a worker reads it that the frame from another site starts.
fn read_by_a_worker_from_elsewhere(server: &Server, id: &str, what: &str) -> Value {
    let far = frame_from_elsewhere(server, id);
    let asked = format!(
        "new Promise(done => {{ \
         const worker = new Worker(URL.createObjectURL(new Blob([`postMessage({what})`]))); \
         worker.onmessage = said => done(said.data); }})"
    );
    server.eval_in(id, None, Some(&far), &asked)
}

/// What the browser tells someone who left a required field empty: words of its own,
/// in its own language.
const REMINDER: &str = "(() => { const field = document.createElement('input'); \
                        field.required = true; return field.validationMessage; })()";

fn speaking(seed: u32, locale: &str, timezone: &str) -> Value {
    let mut body = windows(seed);
    body["generate_options"]["locale"] = json!(locale);
    body["generate_options"]["timezone"] = json!(timezone);
    body
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_browser_of_its_own_is_in_the_language_of_its_session() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(speaking(3, "de-DE", "Europe/Berlin"));

    // What tells the browser its language is not taken for a page to open: there is
    // the one page a browser starts with, and it has gone nowhere.
    let pages = server.pages(&id);
    assert_eq!(pages.len(), 1, "{pages:?}");
    let shown = pages[0]["url"].as_str().unwrap_or_default();
    assert!(
        shown == "about:blank" || shown.starts_with("chrome://"),
        "{pages:?}"
    );

    assert_eq!(server.navigate(&id, &origin.url("/nest")).status, 200);
    // The name a German browser has for its locale, which is that of its interface,
    // and its way of writing.
    let german = json!(["de", "15.1.2026, 12:00:00", "1.234,5"]);
    assert_eq!(server.eval(&id, TONGUE), german, "{}", server.log());
    assert_eq!(server.eval(&id, "navigator.language"), "de-DE");
    // The same wherever it is read: nothing was set on the page that the rest of the
    // browser would not have.
    assert_eq!(read_by_a_worker(&server, &id, TONGUE), german);
    assert_eq!(read_by_a_service_worker(&server, &id, TONGUE), german);
    assert_eq!(read_by_a_frame_from_elsewhere(&server, &id, TONGUE), german);
    // A window for another site reads it while its first document loads.
    let far = origin.url_on_localhost("/noting?elsewhere");
    server.eval(&id, &format!("window.open('{far}'); 0"));
    assert!(eventually(Duration::from_secs(5), || {
        page_at(&server, &id, "/noting?elsewhere").is_some()
    }));
    let popup = page_at(&server, &id, "/noting?elsewhere").unwrap();
    assert!(eventually(Duration::from_secs(5), || {
        server.eval_in(&id, Some(&popup), None, "document.readyState") == "complete"
    }));
    let noted = server.eval_in(
        &id,
        Some(&popup),
        None,
        "JSON.parse(document.documentElement.dataset.noted)",
    );
    assert_eq!(noted[DATE_AS_WRITTEN], "1.1.1970, 01:00:00", "{noted}");
    // And the browser speaks it, where a locale set on a page changes only how dates
    // and numbers are written.
    let reminder = server.eval(&id, REMINDER);
    let reminder = reminder.as_str().unwrap_or_default();
    assert!(reminder.contains("Feld"), "{reminder}");
    assert!(
        !server.log().contains("did not start in the language"),
        "{}",
        server.log()
    );
    assert_eq!(server.close(&id).status, 204);

    // No browser has an interface in Maltese. One that is started in it comes up in
    // English, and its page is given the locale, which is all that can be done.
    let (id, _) = server.open(speaking(4, "mt-MT", "Europe/Malta"));
    assert_eq!(server.pages(&id).len(), 1);
    assert_eq!(server.navigate(&id, &origin.url("/nest")).status, 200);
    let page = server.eval(&id, TONGUE);
    assert!(
        page[0].as_str().is_some_and(|name| name.starts_with("mt")),
        "{page}"
    );
    assert_eq!(server.eval(&id, "navigator.language"), "mt-MT");
    let elsewhere = read_by_a_frame_from_elsewhere(&server, &id, TONGUE);
    assert_ne!(elsewhere[0], page[0], "{elsewhere}");
    let log = server.log();
    assert!(
        log.contains("did not start in the language of its profile"),
        "{log}"
    );
    assert!(log.contains("mt-MT"), "{log}");
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_shared_browser_is_in_the_language_of_its_first_session() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&["--isolation", "shared"]);
    let (host, first) = server.open(speaking(1, "ja-JP", "Asia/Tokyo"));
    let (guest, second) = server.open(speaking(7, "de-DE", "Europe/Berlin"));
    assert_eq!(first["browser_id"], second["browser_id"]);

    // Each page is given the locale of its session, under the name the session has
    // for it.
    for (id, locale, written) in [
        (&host, "ja-JP", "2026/1/15 12:00:00"),
        (&guest, "de-DE", "15.1.2026, 12:00:00"),
    ] {
        assert_eq!(server.navigate(id, &origin.url("/nest")).status, 200);
        let page = server.eval(id, TONGUE);
        assert_eq!((&page[0], &page[1]), (&json!(locale), &json!(written)));
        assert_eq!(read_by_a_worker(&server, id, TONGUE), page);
    }
    // What no page setting reaches is in the language the browser was started in,
    // which is that of the session it was started for.
    for id in [&host, &guest] {
        assert_eq!(read_by_a_frame_from_elsewhere(&server, id, TONGUE)[0], "ja");
        let reminder = server.eval(id, REMINDER);
        let reminder = reminder.as_str().unwrap_or_default();
        assert!(
            !reminder.is_empty() && !reminder.contains("field"),
            "{reminder}"
        );
    }
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_browser_of_its_own_is_in_the_time_zone_of_its_session() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);

    // A zone with summer time, one that is 45 minutes off the hour, and one that the
    // browser has under an older name. None of them is where a machine that runs this
    // is likely to be.
    for (seed, zone, as_read) in [
        (3, "Europe/Berlin", json!(["Europe/Berlin", -60, -120])),
        (4, "Asia/Kathmandu", json!(["Asia/Katmandu", -345, -345])),
        (
            5,
            "Australia/Lord_Howe",
            json!(["Australia/Lord_Howe", -660, -630]),
        ),
    ] {
        let (id, _) = server.open(speaking(seed, "en-US", zone));
        assert_eq!(server.navigate(&id, &origin.url("/nest")).status, 200);
        assert_eq!(server.eval(&id, ZONE), as_read);
        assert_eq!(read_by_a_worker(&server, &id, ZONE), as_read);
        assert_eq!(read_by_a_service_worker(&server, &id, ZONE), as_read);
        // A frame from another site runs in a process of its own, which nothing that
        // is set on the page reaches: it is in the zone the browser was started in.
        if ZONE_IS_TOLD_AT_START {
            assert_eq!(read_by_a_frame_from_elsewhere(&server, &id, ZONE), as_read);
            assert_eq!(read_by_a_worker_from_elsewhere(&server, &id, ZONE), as_read);
        }
        assert_eq!(server.close(&id).status, 204);
    }

    // A zone no browser knows is turned away, although a browser that is started in
    // one takes the name on its pages without complaint, and then has no zone at all.
    let nowhere = server.request(
        "POST",
        "/v1/sessions",
        Some(&speaking(9, "en-US", "Mars/Olympus_Mons")),
    );
    assert_eq!(nowhere.status, 400, "{}", nowhere.text());
    assert!(
        nowhere.error().contains("timezone `Mars/Olympus_Mons`"),
        "{}",
        nowhere.error()
    );
    let health = server.request("GET", "/health", None).json();
    assert_eq!(health["pool"]["active_browsers"], 0, "{health}");
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_shared_browser_is_in_the_time_zone_of_its_first_session() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&["--isolation", "shared"]);

    // A session in a zone no browser knows is turned away. The browser that was
    // started for it, in that zone, is not kept for the sessions that follow: it would
    // tell their frames that it has no time zone at all.
    let nowhere = server.request(
        "POST",
        "/v1/sessions",
        Some(&speaking(9, "en-US", "Mars/Olympus_Mons")),
    );
    assert_eq!(nowhere.status, 400, "{}", nowhere.text());
    assert!(
        nowhere.error().contains("Mars/Olympus_Mons"),
        "{}",
        nowhere.error()
    );
    let browsers =
        || server.request("GET", "/health", None).json()["pool"]["active_browsers"].clone();
    assert_eq!(browsers(), 0);

    let (host, first) = server.open(speaking(1, "ja-JP", "Asia/Tokyo"));
    let (guest, second) = server.open(speaking(7, "de-DE", "Europe/Berlin"));
    assert_eq!(first["browser_id"], second["browser_id"]);
    assert_eq!(browsers(), 1);

    // Each page is in the zone of its session.
    let tokyo = json!(["Asia/Tokyo", -540, -540]);
    let berlin = json!(["Europe/Berlin", -60, -120]);
    for (id, zone) in [(&host, &tokyo), (&guest, &berlin)] {
        assert_eq!(server.navigate(id, &origin.url("/nest")).status, 200);
        assert_eq!(server.eval(id, ZONE), *zone);
        assert_eq!(read_by_a_worker(&server, id, ZONE), *zone);
    }
    // What no page setting reaches is in the zone the browser was started in, which
    // is that of the session it was started for, and not where this machine is.
    if ZONE_IS_TOLD_AT_START {
        for id in [&host, &guest] {
            assert_eq!(read_by_a_frame_from_elsewhere(&server, id, ZONE), tokyo);
        }
    }
}

/// Where a page is told its visitor is, or the number of the error it gets instead (1:
/// it may not know).
const POSITION: &str = "new Promise(done => navigator.geolocation.getCurrentPosition( \
                        at => done([at.coords.latitude, at.coords.longitude, at.coords.accuracy]), \
                        err => done(err.code), { timeout: 5000 }))";

/// Whether a page may know where its visitor is, and whether it may notify them.
const PERMISSIONS: &str = "Promise.all(['geolocation', 'notifications'].map(name => \
                           navigator.permissions.query({ name }).then(it => it.state)))";

fn staying_at(seed: u32, latitude: f64, longitude: f64, accuracy: f64) -> Value {
    let mut body = windows(seed);
    body["generate_options"]["geolocation"] =
        json!({ "latitude": latitude, "longitude": longitude, "accuracy": accuracy });
    body
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_page_is_told_the_position_its_profile_has() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);

    let (id, created) = server.open(staying_at(3, 52.52, 13.405, 40.5));
    let berlin = json!([52.52, 13.405, 40.5]);
    assert_eq!(
        created["profile"]["locale_tz"]["geolocation"],
        json!({ "latitude": 52.52, "longitude": 13.405, "accuracy": 40.5 })
    );
    assert_eq!(server.navigate(&id, &origin.url("/nest")).status, 200);
    assert_eq!(server.eval(&id, POSITION), berlin);
    let allowed = server.eval(&id, PERMISSIONS);
    assert_eq!(allowed[0], "granted");

    // A frame of the same site reads what the page does. One from another site is not
    // let near it unless the page says so, as in any browser.
    let near = frame(&server.frames(&id, None), "/form", "near")["frame_id"].clone();
    let near = near.as_str().expect("a frame id");
    assert_eq!(server.eval_in(&id, None, Some(near), POSITION), berlin);
    assert_eq!(read_by_a_frame_from_elsewhere(&server, &id, POSITION), 1);
    server.eval(
        &id,
        &format!(
            "new Promise(done => {{ const it = document.createElement('iframe'); \
             it.allow = 'geolocation'; it.src = '{}'; it.onload = () => done(0); \
             document.body.append(it); }})",
            origin.url_on_localhost("/invited")
        ),
    );
    let invited = frame(&server.frames(&id, None), "/invited", "")["frame_id"].clone();
    let invited = invited.as_str().expect("a frame id");
    assert_eq!(server.eval_in(&id, None, Some(invited), POSITION), berlin);

    // It stays where it is on another site.
    let elsewhere = origin.url_on_localhost("/hello");
    assert_eq!(server.navigate(&id, &elsewhere).status, 200);
    assert_eq!(server.eval(&id, POSITION), berlin);

    // The profile that came back puts another session in the same place.
    let (again, _) = server.open(json!({ "profile": created["profile"] }));
    assert_eq!(server.navigate(&again, &origin.url("/hello")).status, 200);
    assert_eq!(server.eval(&again, POSITION), berlin);

    // Without a position the browser is left as it is, and nothing else a page may do
    // depends on whether there is one.
    let (nowhere, _) = server.open(windows(3));
    assert_eq!(server.navigate(&nowhere, &origin.url("/hello")).status, 200);
    let untouched = server.eval(&nowhere, PERMISSIONS);
    assert_ne!(untouched[0], "granted");
    assert_eq!(untouched[1], allowed[1]);
    assert_eq!(server.eval(&nowhere, POSITION), 1);
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn sessions_of_one_browser_are_each_in_their_own_place() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&["--isolation", "shared"]);

    let (here, first) = server.open(staying_at(1, 35.6812, 139.7671, 25.5));
    let (there, second) = server.open(staying_at(7, -33.8688, 151.2093, 60.5));
    let (nowhere, third) = server.open(windows(8));
    assert_eq!(first["browser_id"], second["browser_id"]);
    assert_eq!(first["browser_id"], third["browser_id"]);

    for (id, place) in [
        (&here, json!([35.6812, 139.7671, 25.5])),
        (&there, json!([-33.8688, 151.2093, 60.5])),
        (&nowhere, json!(1)),
    ] {
        assert_eq!(server.navigate(id, &origin.url("/hello")).status, 200);
        assert_eq!(server.eval(id, POSITION), place);

        // The tabs and windows of a session are where the session is, there too when
        // they go on to another site. Each is asked while it is the one in front:
        // Chrome lets a page that is behind another wait for its answer.
        let stays_there = |page: &str| {
            for url in [origin.url("/near"), origin.url_on_localhost("/further")] {
                let went = server.request(
                    "POST",
                    &Server::on_page(id, Some(page), "navigate"),
                    Some(&json!({ "url": url })),
                );
                assert_eq!(went.status, 200, "{}", went.text());
                assert_eq!(server.eval_in(id, Some(page), None, POSITION), place);
            }
        };
        let opened = server.request("POST", &format!("/v1/sessions/{id}/pages"), None);
        assert_eq!(opened.status, 201, "{}", opened.text());
        stays_there(opened.json()["page_id"].as_str().expect("a page id"));

        server.eval(id, "window.open('/popup'); 0");
        assert!(eventually(Duration::from_secs(5), || {
            page_at(&server, id, "/popup").is_some()
        }));
        let popup = page_at(&server, id, "/popup").unwrap();
        assert_eq!(server.eval_in(id, Some(&popup), None, POSITION), place);
        stays_there(&popup);
    }
}

/// Whether a page is the one in front and has the keyboard.
const IN_FRONT: &str = "[document.visibilityState, document.hasFocus()]";

/// The id of the page of a session whose address ends in `ending`.
fn page_at(server: &Server, session: &str, ending: &str) -> Option<String> {
    server
        .pages(session)
        .iter()
        .find(|page| {
            page["url"]
                .as_str()
                .is_some_and(|url| url.ends_with(ending))
        })
        .and_then(|page| page["page_id"].as_str().map(str::to_string))
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_session_has_tabs_and_the_windows_its_pages_open() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(windows(1));
    assert_eq!(server.navigate(&id, &origin.url("/first")).status, 200);

    let pages = server.pages(&id);
    assert_eq!(pages.len(), 1, "{pages:?}");
    assert_eq!(pages[0]["main"], true);
    assert_eq!(pages[0]["title"], "/first");
    assert_eq!(pages[0]["opener_id"], Value::Null);
    let main = pages[0]["page_id"].as_str().unwrap().to_string();
    // The page a session started with can be named like any other.
    assert_eq!(
        server.eval_in(&id, Some(&main), None, "document.title"),
        "/first"
    );

    // A tab that is opened is blank, in front, and the same browser as the first.
    let opened = server.request("POST", &format!("/v1/sessions/{id}/pages"), None);
    assert_eq!(opened.status, 201, "{}", opened.text());
    let tab = opened.json()["page_id"].as_str().unwrap().to_string();
    let on_tab = |operation: &str| Server::on_page(&id, Some(&tab), operation);
    assert_eq!(
        server.eval_in(&id, Some(&tab), None, "location.href"),
        "about:blank"
    );
    assert_eq!(
        server.eval_in(&id, Some(&tab), None, IN_FRONT),
        json!(["visible", true])
    );
    assert_eq!(server.eval(&id, IN_FRONT), json!(["hidden", false]));
    let who = "[navigator.userAgent, navigator.language, screen.width, innerWidth, \
               Intl.DateTimeFormat().resolvedOptions().timeZone, navigator.hardwareConcurrency]";
    assert_eq!(
        server.eval_in(&id, Some(&tab), None, who),
        server.eval(&id, who)
    );

    // Everything a session does, it does on the page that is named.
    let went = server.request(
        "POST",
        &on_tab("navigate"),
        Some(&json!({ "url": origin.url("/form") })),
    );
    assert_eq!(went.status, 200, "{}", went.text());
    assert_eq!(went.json()["outcome"], "document");
    assert_eq!(server.eval(&id, "document.title"), "/first");
    let click = json!({ "action": "click", "x": 170, "y": 40 });
    assert_eq!(
        server
            .request("POST", &on_tab("mouse"), Some(&click))
            .status,
        204
    );
    let typed = json!({ "action": "type", "text": "in a tab", "delay_ms": 20 });
    assert_eq!(
        server
            .request("POST", &on_tab("keyboard"), Some(&typed))
            .status,
        204
    );
    assert_eq!(
        server.eval_in(&id, Some(&tab), None, "document.getElementById('q').value"),
        "in a tab"
    );
    let shot = server.request("GET", &on_tab("screenshot"), None);
    assert_eq!(shot.status, 200);
    assert!(png_size(&shot.body).is_some());
    // A page in the back can still be looked at and read.
    let shot = server.request("GET", &format!("/v1/sessions/{id}/screenshot"), None);
    assert_eq!(shot.status, 200);
    assert!(png_size(&shot.body).is_some());

    // To be given input it has to come to the front, as a person would bring it. The
    // browser never finishes a mouse event for a page in the back.
    server.eval(
        &id,
        "addEventListener('click', () => { document.title = 'clicked'; }); 0",
    );
    let began = Instant::now();
    let click = json!({ "action": "click", "x": 50, "y": 50 });
    let clicked = server.request("POST", &format!("/v1/sessions/{id}/mouse"), Some(&click));
    assert_eq!(clicked.status, 204, "{}", clicked.text());
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(server.eval(&id, "document.title"), "clicked");
    assert_eq!(server.eval(&id, IN_FRONT), json!(["visible", true]));
    assert_eq!(
        server.eval_in(&id, Some(&tab), None, IN_FRONT),
        json!(["hidden", false])
    );
    // Input to the page that is in front already does not show as a switch of tabs.
    server.eval(
        &id,
        "for (const type of ['focus', 'blur']) addEventListener(type, () => { document.title += ' ' + type; }); \
         document.addEventListener('visibilitychange', () => { document.title += ' visibility'; }); 0",
    );
    let press = json!({ "action": "press", "key": "a" });
    for _ in 0..2 {
        server.request("POST", &format!("/v1/sessions/{id}/keyboard"), Some(&press));
        server.request("POST", &format!("/v1/sessions/{id}/mouse"), Some(&click));
    }
    assert_eq!(server.eval(&id, "document.title"), "clicked");

    // A window a page opens is the session's too, and says who opened it.
    server.eval(&id, "window.open('/popup'); 0");
    assert!(eventually(Duration::from_secs(5), || {
        page_at(&server, &id, "/popup").is_some()
    }));
    let popup = page_at(&server, &id, "/popup").unwrap();
    let pages = server.pages(&id);
    assert_eq!(pages.len(), 3, "{pages:?}");
    assert_eq!(pages[0]["page_id"], main.as_str());
    let listed = pages
        .iter()
        .find(|page| page["page_id"] == popup.as_str())
        .unwrap();
    assert_eq!(listed["opener_id"], main.as_str());
    assert_eq!(listed["main"], false);
    assert!(eventually(Duration::from_secs(5), || {
        server.eval_in(&id, Some(&popup), None, "document.title") == "/popup"
    }));
    assert_eq!(
        server.eval_in(&id, Some(&popup), None, who),
        server.eval(&id, who)
    );

    // It can be closed, once.
    let close =
        |page: &str| server.request("DELETE", &format!("/v1/sessions/{id}/pages/{page}"), None);
    assert_eq!(close(&popup).status, 204);
    assert_eq!(close(&popup).status, 404);
    let gone = server.request(
        "POST",
        &Server::on_page(&id, Some(&popup), "eval"),
        Some(&json!({ "expression": "1" })),
    );
    assert_eq!(gone.status, 404, "{}", gone.text());
    assert!(
        gone.error().contains("not one of this session's pages"),
        "{}",
        gone.error()
    );
    // One a page closes itself is gone from the list as well.
    server.eval(&id, "(() => { const w = window.open('/passing'); setTimeout(() => w.close(), 200); return 0; })()");
    assert!(eventually(Duration::from_secs(5), || {
        let pages = server.pages(&id);
        pages.len() == 2 && page_at(&server, &id, "/passing").is_none()
    }));

    // The first page goes when the session does, not before.
    let refused = close(&main);
    assert_eq!(refused.status, 400);
    assert!(
        refused.error().contains("close the session"),
        "{}",
        refused.error()
    );
    assert_eq!(close("0123456789ABCDEF0123456789ABCDEF").status, 404);
    // With the others gone it is the one in front again.
    assert_eq!(server.pages(&id).len(), 2);
    assert_eq!(close(&tab).status, 204);
    assert_eq!(server.pages(&id).len(), 1);
    assert_eq!(server.eval(&id, IN_FRONT), json!(["visible", true]));
    assert_eq!(server.close(&id).status, 204);
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn every_page_of_a_shared_session_is_who_the_session_is() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&["--isolation", "shared"]);
    let with = |seed: u32, timezone: &str, locale: &str| {
        let mut body = windows(seed);
        body["generate_options"]["timezone"] = json!(timezone);
        body["generate_options"]["locale"] = json!(locale);
        body["dialogs"] = json!("dismiss");
        body
    };
    // The browser is started for the first; the second is a guest in it.
    let (host, first) = server.open(with(1, "Asia/Tokyo", "ja-JP"));
    let (guest, second) = server.open(with(7, "Europe/Berlin", "de-DE"));
    assert_eq!(first["browser_id"], second["browser_id"]);
    assert_ne!(
        first["profile"]["screen"]["width"], second["profile"]["screen"]["width"],
        "the two seeds are meant to have different displays"
    );
    // What `/noting` notes while it loads, asked of a page afterwards.
    let who = "[Intl.DateTimeFormat().resolvedOptions().timeZone, navigator.language, \
               screen.width, screen.height, innerWidth, navigator.userAgent, navigator.platform, \
               new Date(0).toLocaleString(), navigator.hardwareConcurrency, devicePixelRatio]";
    let noted = "JSON.parse(document.documentElement.dataset.noted)";

    for id in [&host, &guest] {
        assert_eq!(server.navigate(id, &origin.url("/noting")).status, 200);
        let main = server.eval(id, who);
        assert_eq!(
            main[0],
            if id == &host {
                "Asia/Tokyo"
            } else {
                "Europe/Berlin"
            }
        );
        assert_eq!(server.eval(id, noted), main);
        // The most recent request for a path: the two sessions ask for the same ones.
        let sent = |path: &str| {
            let headers = origin.headers_of(path).expect("the request");
            ["user-agent", "accept-language", "sec-ch-ua-platform"]
                .map(|name| headers.get(name).cloned())
        };
        let as_main = sent("/noting");
        assert!(as_main.iter().all(Option::is_some), "{as_main:?}");

        // A tab that is opened, at once and after it has gone somewhere.
        let opened = server.request("POST", &format!("/v1/sessions/{id}/pages"), None);
        let tab = opened.json()["page_id"].as_str().unwrap().to_string();
        assert_eq!(server.eval_in(id, Some(&tab), None, who), main);
        let go = json!({ "url": origin.url_on_localhost("/noting?tab") });
        let went = server.request(
            "POST",
            &Server::on_page(id, Some(&tab), "navigate"),
            Some(&go),
        );
        assert_eq!(went.status, 200, "{}", went.text());
        assert_eq!(server.eval_in(id, Some(&tab), None, noted), main);
        assert_eq!(server.eval_in(id, Some(&tab), None, who), main);
        assert_eq!(sent("/noting?tab"), as_main);

        // A window a page opens, from its first moment.
        server.eval(id, "window.open('/noting?popup'); 0");
        assert!(eventually(Duration::from_secs(5), || {
            page_at(&server, id, "/noting?popup").is_some()
        }));
        let popup = page_at(&server, id, "/noting?popup").unwrap();
        assert!(eventually(Duration::from_secs(5), || {
            server.eval_in(id, Some(&popup), None, "document.readyState") == "complete"
        }));
        assert_eq!(server.eval_in(id, Some(&popup), None, noted), main);
        assert_eq!(server.eval_in(id, Some(&popup), None, who), main);
        assert_eq!(sent("/noting?popup"), as_main);
        // And it is answered the way the session answers.
        assert_eq!(
            server.eval_in(id, Some(&popup), None, "confirm('sure?')"),
            false
        );
        // It stays who it is when it goes on to another site, with one exception: the
        // process it started in has its locale from the opener and keeps none for the
        // window, so the first document elsewhere loads with the browser's own way of
        // writing a date. It is told again at once, and has it from then on.
        let onward = |path: &str| {
            let go = json!({ "url": origin.url_on_localhost(path) });
            let went = server.request(
                "POST",
                &Server::on_page(id, Some(&popup), "navigate"),
                Some(&go),
            );
            assert_eq!(went.status, 200, "{}", went.text());
            server.eval_in(id, Some(&popup), None, noted)
        };
        let at_first = onward("/noting?onward");
        for (at, value) in main.as_array().unwrap().iter().enumerate() {
            if at != DATE_AS_WRITTEN {
                assert_eq!(&at_first[at], value, "{at_first}");
            }
        }
        assert!(eventually(Duration::from_secs(2), || {
            server.eval_in(id, Some(&popup), None, who) == main
        }));
        assert_eq!(onward("/noting?further"), main);
        assert_eq!(sent("/noting?further"), as_main);

        // A window for another site that is cut off from its opener is a browser of
        // its own making: nothing can be asked of it until it runs. It opens without
        // delay all the same, and is told who it is before that.
        let began = Instant::now();
        let far = origin.url_on_localhost("/noting?apart");
        server.eval(
            id,
            &format!("window.open('{far}', '_blank', 'noopener'); 0"),
        );
        assert!(eventually(Duration::from_secs(5), || {
            page_at(&server, id, "/noting?apart").is_some()
        }));
        assert!(
            began.elapsed() < Duration::from_secs(4),
            "{:?}",
            began.elapsed()
        );
        let apart = page_at(&server, id, "/noting?apart").unwrap();
        assert!(eventually(Duration::from_secs(5), || {
            server.eval_in(id, Some(&apart), None, "document.readyState") == "complete"
        }));
        assert_eq!(server.eval_in(id, Some(&apart), None, noted), main);
        // Its first request is made up before it can be told anything. A browser that
        // has its identity from the command line does not need telling; another one
        // names its true platform in that one request.
        let asked = sent("/noting?apart");
        let told_at_launch = patched(if id == &host { &first } else { &second });
        let compared = if told_at_launch { 3 } else { 2 };
        assert_eq!(asked[..compared], as_main[..compared]);
        let close = server.request("DELETE", &format!("/v1/sessions/{id}/pages/{apart}"), None);
        assert_eq!(close.status, 204);
        assert_eq!(server.pages(id).len(), 3);
    }

    // One session does not get at the pages of another.
    let foreign = page_at(&server, &host, "/noting?further").unwrap();
    let reach = server.request(
        "POST",
        &Server::on_page(&guest, Some(&foreign), "eval"),
        Some(&json!({ "expression": "1" })),
    );
    assert_eq!(reach.status, 404, "{}", reach.text());
    let close = server.request(
        "DELETE",
        &format!("/v1/sessions/{guest}/pages/{foreign}"),
        None,
    );
    assert_eq!(close.status, 404);
    assert_eq!(server.pages(&host).len(), 3);

    // Closing a session takes all of its pages, and only its own.
    assert_eq!(server.close(&guest).status, 204);
    assert_eq!(server.pages(&host).len(), 3);
    assert_eq!(
        server.eval_in(&host, Some(&foreign), None, "document.title"),
        "/noting"
    );
}

/// The frame of a list whose address ends in `ending`, or that has the name.
fn frame<'a>(frames: &'a [Value], ending: &str, name: &str) -> &'a Value {
    frames
        .iter()
        .find(|frame| {
            frame["url"]
                .as_str()
                .is_some_and(|url| url.ends_with(ending))
                && frame["name"] == name
        })
        .unwrap_or_else(|| panic!("no frame `{ending}` named `{name}` in {frames:?}"))
}

/// Checks where a frame is, to the pixel a display at 125% leaves open.
fn assert_rect(frame: &Value, x: f64, y: f64, width: f64, height: f64) {
    let rect = &frame["rect"];
    for (side, expected) in [("x", x), ("y", y), ("width", width), ("height", height)] {
        let found = rect[side].as_f64().unwrap_or(f64::NAN);
        assert!(
            (found - expected).abs() <= 1.0,
            "{side} is {found}, not {expected}: {frame}"
        );
    }
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn frames_are_listed_read_and_clicked_into() {
    let _machine = alongside_others();
    let origin = Origin::start();
    for mode in ["dedicated", "shared"] {
        let server = Server::with_browser(&["--isolation", mode]);
        let (id, created) = server.open(windows(1));
        assert_eq!(server.navigate(&id, &origin.url("/nest")).status, 200);
        let who = "[navigator.platform, navigator.userAgent, navigator.hardwareConcurrency, \
                   Intl.DateTimeFormat().resolvedOptions().timeZone]";
        let before = server.eval(&id, who);
        assert!(eventually(Duration::from_secs(10), || server
            .frames(&id, None)
            .len()
            == 5));

        // The page itself first, then its frames, each after the one it is in.
        let frames = server.frames(&id, None);
        let main = &frames[0];
        assert_eq!(main["parent_id"], Value::Null);
        assert_eq!(main["frame_id"], server.pages(&id)[0]["page_id"]);
        // The page's place is the window, less the scroll bar a page this tall has.
        let inside = server.eval(
            &id,
            "[document.documentElement.clientWidth, document.documentElement.clientHeight, innerWidth]",
        );
        let (width, height) = (inside[0].as_f64().unwrap(), inside[1].as_f64().unwrap());
        assert!(width < inside[2].as_f64().unwrap(), "{inside}");
        assert_rect(main, 0.0, 0.0, width, height);
        let near = frame(&frames, "/form", "near");
        let unseen = frame(&frames, "/hello", "unseen");
        let far = frame(&frames, "/nest-inner", "");
        let deep = frame(&frames, "/form", "deep");
        for (child, parent) in [(near, main), (unseen, main), (far, main), (deep, far)] {
            assert_eq!(child["parent_id"], parent["frame_id"], "{mode}: {frames:?}");
        }
        let place = |frame: &Value| frames.iter().position(|other| other == frame).unwrap();
        assert!(place(far) < place(deep));
        // Where they are in the page: a border is not part of a frame, and one that is
        // not shown is nowhere.
        assert_rect(near, 40.0, 60.0, 360.0, 100.0);
        assert_rect(far, 34.0, 164.0, 420.0, 160.0);
        assert_rect(deep, 49.0, 189.0, 380.0, 100.0);
        assert_eq!(unseen["rect"], Value::Null);

        // Each is read in its own document, whatever site and process it is from.
        let whereabouts = "[document.title, location.hostname, window.name, window === top]";
        let read =
            |frame: &Value| server.eval_in(&id, None, frame["frame_id"].as_str(), whereabouts);
        assert_eq!(read(main), json!(["/nest", "127.0.0.1", "", true]));
        assert_eq!(read(near), json!(["/form", "127.0.0.1", "near", false]));
        assert_eq!(
            read(unseen),
            json!(["/hello", "127.0.0.1", "unseen", false])
        );
        assert_eq!(read(far), json!(["/nest-inner", "localhost", "", false]));
        assert_eq!(read(deep), json!(["/form", "127.0.0.1", "deep", false]));

        // Looking into its frames leaves the page who it was.
        assert_eq!(server.eval(&id, who), before);

        // The mouse and keyboard are the page's: a place in a frame is the frame's place
        // plus the place in it. The field is at 20, 20 in `/form`, 300 by 40.
        let field = "document.getElementById('q').value";
        //
        // A browser that is not told its display at launch has a pixel ratio set for
        // each page of a shared session, and draws frames from other sites at another
        // scale than it looks for them under the pointer: nothing gets into those.
        let reaches_other_sites = patched(&created) || mode == "dedicated";
        for (target, text) in [(deep, "typed deep down"), (near, "typed nearby")] {
            if target == deep && !reaches_other_sites {
                continue;
            }
            let x = target["rect"]["x"].as_f64().unwrap() + 170.0;
            let y = target["rect"]["y"].as_f64().unwrap() + 40.0;
            let click = json!({ "action": "click", "x": x, "y": y });
            let clicked = server.request("POST", &format!("/v1/sessions/{id}/mouse"), Some(&click));
            assert_eq!(clicked.status, 204, "{}", clicked.text());
            let typed = json!({ "action": "type", "text": text, "delay_ms": 15 });
            let typed =
                server.request("POST", &format!("/v1/sessions/{id}/keyboard"), Some(&typed));
            assert_eq!(typed.status, 204, "{}", typed.text());
            assert_eq!(
                server.eval_in(&id, None, target["frame_id"].as_str(), field),
                text
            );
        }
        if reaches_other_sites {
            assert_eq!(
                server.eval_in(&id, None, deep["frame_id"].as_str(), field),
                "typed deep down"
            );
        }

        // Places are in the window: they move when the page is scrolled.
        server.eval(&id, "scrollTo(0, 50); 0");
        let scrolled = server.frames(&id, None);
        assert_rect(frame(&scrolled, "/form", "near"), 40.0, 10.0, 360.0, 100.0);
        assert_rect(frame(&scrolled, "/form", "deep"), 49.0, 139.0, 380.0, 100.0);

        // A frame that is not this page's is not found, and neither is one that is gone.
        let absent = |frame_id: &str| {
            let body = json!({ "expression": "1", "frame": frame_id });
            server.request("POST", &format!("/v1/sessions/{id}/eval"), Some(&body))
        };
        let nowhere = absent("0123456789ABCDEF0123456789ABCDEF");
        assert_eq!(nowhere.status, 404, "{}", nowhere.text());
        assert!(
            nowhere.error().contains("is not in this page"),
            "{}",
            nowhere.error()
        );
        assert_eq!(server.navigate(&id, &origin.url("/plain")).status, 200);
        assert_eq!(absent(deep["frame_id"].as_str().unwrap()).status, 404);
        assert_eq!(server.frames(&id, None).len(), 1);
        // The session is none the worse for it.
        assert_eq!(server.eval(&id, "document.title"), "/plain");
    }
}

/// The number a snapshot gave to the element of a name, the last one of several.
fn numbered(snapshot: &Value, name: &str) -> String {
    let elements = snapshot["elements"].as_array().expect("elements");
    elements
        .iter()
        .rev()
        .find(|element| element["name"] == name)
        .unwrap_or_else(|| panic!("no `{name}` in {snapshot}"))["ref"]
        .as_str()
        .expect("a ref")
        .to_string()
}

/// What the workshop has noted.
fn workshop_log(server: &Server, id: &str) -> Vec<String> {
    let log = server.eval(id, "document.documentElement.dataset.log || '[]'");
    serde_json::from_str(log.as_str().expect("the log")).expect("a list")
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_snapshot_tells_what_is_on_a_page() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(windows(1));
    assert_eq!(server.navigate(&id, &origin.url("/workshop")).status, 200);

    let seen = server.snapshot(&id, None, "");
    assert_eq!(seen["title"], "Workshop");
    assert_eq!(seen["url"], origin.url("/workshop"));
    assert_eq!(seen["truncated"], false);
    let mut outline = seen["outline"].as_str().unwrap().to_string();
    let frames = server.frames(&id, None);
    for name in ["near", "far", "nested", "tall"] {
        let frame_id = frames.iter().find(|frame| frame["name"] == name).unwrap()["frame_id"]
            .as_str()
            .unwrap();
        outline = outline.replace(frame_id, name);
    }
    assert_eq!(
        outline,
        r#"- heading "Welcome back" [level=1]
- text: "Read"
- link "the terms" [ref=e1]
- text: "first."
- text: "Email"
- textbox "Email" [ref=e2] [required] value="old@x.y"
- textbox "Password" [ref=e3]
- textbox "Notes" [ref=e4]
- textbox "Rich" [ref=e5] value="old text"
- textbox "Fixed" [ref=e6] [readonly] value="as is"
- textbox "Day" [ref=e7]
- slider "Volume" [ref=e8] value="5"
- checkbox "News" [ref=e9]
- combobox "Size" [ref=e10] [collapsed] value="Small"
  - option "Small" [selected]
  - option "Medium"
  - option "Large" [disabled]
- listbox "Tags" [ref=e11]
  - option "red" [ref=e12]
  - option "green" [ref=e13]
  - option "blue" [ref=e14]
- button "Off" [ref=e15] [disabled]
- clickable "Open menu" [ref=e16]
- button "Covered" [ref=e17]
- text: "please wait"
- button "Moving" [ref=e18]
- button "In the open" [ref=e19]
- button "Closed in" [ref=e20]
- iframe [frame_id=near]
  - button "Handle" [ref=e21]
  - textbox "Card" [ref=e22]
- iframe [frame_id=far]: "chest"
  - iframe [frame_id=nested]
    - button "Handle" [ref=e23]
    - textbox "Card" [ref=e24]
- button "Low" [ref=e25]
- iframe [frame_id=tall]
  - button "Handle" [ref=e26]
  - textbox "Card" [ref=e27]
"#
    );
    assert_eq!(seen["elements"].as_array().unwrap().len(), 27);
    assert_eq!(seen["elements"][0]["url"], origin.url("/hello"));

    // The numbers are good for acting on, in closed shadow trees and in frames of other
    // sites as well, and stay what they are while the page changes around them.
    let click =
        |reference: &str| server.element(&id, json!({ "action": "click", "ref": reference }));
    for reference in ["e20", "e16", "e9"] {
        assert_eq!(click(reference).status, 200);
    }
    let log = workshop_log(&server, &id);
    for click in ["click closed true", "click menu true", "click news true"] {
        assert!(log.iter().any(|noted| noted == click), "{click}: {log:?}");
    }
    for (reference, name) in [("e21", "near"), ("e23", "nested"), ("e26", "tall")] {
        let clicked = click(reference);
        assert_eq!(clicked.status, 200, "{name}: {}", clicked.text());
        let frame = frames.iter().find(|frame| frame["name"] == name).unwrap();
        assert_eq!(
            server.eval_in(
                &id,
                None,
                frame["frame_id"].as_str(),
                "document.documentElement.dataset.pulled"
            ),
            "true",
            "{name}"
        );
    }
    server.eval(
        &id,
        "document.querySelector('h1').outerHTML = '<button>New</button>'; \
         document.getElementById('email').remove(); 0",
    );
    let short = server.snapshot(&id, None, "?interactive_only=true&max_chars=120");
    assert_eq!(short["truncated"], true);
    let outline = short["outline"].as_str().unwrap();
    assert!(outline.len() <= 120, "{outline}");
    assert!(
        outline.starts_with(
            "- button \"New\" [ref=e28]\n- link \"the terms\" [ref=e1]\n- textbox \"Password\" [ref=e3]\n"
        ),
        "{outline}"
    );
    // One the short snapshot did not get to is still known; one that is gone is not.
    assert_eq!(click("e18").status, 200);
    for reference in ["e2", "e99", "button"] {
        let nothing = click(reference);
        assert_eq!(nothing.status, 404, "{}", nothing.text());
        assert!(nothing.error().contains("take a new snapshot"));
    }

    // The next page counts on: no number of the last one stands for something on it.
    assert_eq!(server.navigate(&id, &origin.url("/workshop")).status, 200);
    assert_eq!(click("e18").status, 404);
    let next = server.snapshot(&id, None, "");
    assert_eq!(numbered(&next, "the terms"), "e29");
    assert_eq!(click("e18").status, 404);
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn an_element_is_waited_for_until_it_can_be_clicked() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(windows(1));
    assert_eq!(server.navigate(&id, &origin.url("/workshop")).status, 200);

    // What is in the way is said when the time runs out.
    let short = 300;
    for (selector, why) in [
        ("#late", "it is not visible"),
        ("#off", "it is disabled"),
        ("#covered", "it is covered by <div id=\"cover\">please wait"),
        (
            "#nowhere",
            "nothing in the page matches it (it has 3 frames",
        ),
    ] {
        let started = Instant::now();
        let given_up = server.element(
            &id,
            json!({ "action": "click", "selector": selector, "timeout_ms": short }),
        );
        assert!(started.elapsed() >= Duration::from_millis(short));
        assert_eq!(given_up.status, 504, "{}", given_up.text());
        assert!(given_up.error().contains(why), "{}", given_up.error());
    }
    assert_eq!(workshop_log(&server, &id), [""; 0]);

    server.eval(&id, "dispatchEvent(new Event('begin')); 0");
    for selector in ["#moving", "#covered", "#late", "#low", "#inside"] {
        let clicked = server.on_element(&id, json!({ "action": "click", "selector": selector }));
        assert_eq!(clicked["matches"], 1);
    }
    assert_eq!(
        workshop_log(&server, &id),
        ["moving", "covered", "late", "low", "inside"].map(|name| format!("click {name} true"))
    );

    // Waiting alone, for each of the states.
    let wait = |selector: &str, state: &str, timeout_ms: u64| {
        server.element(
            &id,
            json!({ "action": "wait", "selector": selector, "state": state, "timeout_ms": timeout_ms }),
        )
    };
    assert_eq!(wait("#off", "visible", 500).status, 200);
    assert_eq!(wait("#off", "clickable", 200).status, 504);
    assert_eq!(wait("#low", "clickable", 2000).status, 200);
    assert_eq!(
        wait("#nowhere", "hidden", 500).json()["element"],
        Value::Null
    );
    let still = wait("#low", "hidden", 200);
    assert_eq!(still.status, 504);
    assert!(still.error().contains("it is visible"), "{}", still.error());
    server.eval(
        &id,
        "setTimeout(() => document.getElementById('low').remove(), 300); 0",
    );
    assert_eq!(wait("#low", "hidden", 5000).status, 200);

    // One that never holds still, or has something in front of all of it, cannot be
    // clicked. One that is covered in the middle only is clicked beside that.
    server.eval(
        &id,
        "document.body.insertAdjacentHTML('afterbegin', \
         '<button id=\"restless\" style=\"position:relative\">R</button>\
         <div style=\"position:relative;width:300px;height:60px\">\
         <button id=\"behind\" style=\"width:300px;height:60px\">B</button>\
         <div id=\"front\" style=\"position:absolute;left:60px;top:0;width:180px;height:60px\"></div>\
         </div>'); \
         let at = 0; \
         const step = () => { \
           document.getElementById('restless').style.left = (at = (at + 5) % 200) + 'px'; \
           requestAnimationFrame(step); \
         }; \
         step(); 0",
    );
    let restless = wait("#restless", "clickable", 500);
    assert_eq!(restless.status, 504);
    assert!(restless.error().contains("it is moving"));
    server.on_element(&id, json!({ "action": "click", "selector": "#behind" }));
    assert_eq!(
        workshop_log(&server, &id).last().unwrap(),
        "click behind true"
    );
    server.eval(
        &id,
        "document.getElementById('front').style.cssText += ';left:0;width:300px'; 0",
    );
    let behind = wait("#behind", "clickable", 300);
    assert_eq!(behind.status, 504);
    assert!(
        behind
            .error()
            .contains("it is covered by <div id=\"front\"")
    );

    // Of several matches the first one that is visible is meant.
    server.eval(
        &id,
        "document.body.insertAdjacentHTML('afterbegin', \
         '<i class=\"twin\" hidden>a</i><i class=\"twin\">b</i><i class=\"twin\">c</i>'); 0",
    );
    let twin = server.on_element(&id, json!({ "action": "hover", "selector": ".twin" }));
    assert_eq!(twin["matches"], 3);
    assert_eq!(twin["element"], "<i class=\"twin\">b");
    assert_eq!(
        server.eval(
            &id,
            "document.querySelectorAll('.twin')[1].matches(':hover')"
        ),
        true
    );

    // A link leads to another page, and what is only there is waited for.
    server.on_element(&id, json!({ "action": "click", "selector": "p a" }));
    let there = json!({ "action": "wait", "selector": "body > p" });
    assert!(eventually(Duration::from_secs(5), || {
        server.on_element(&id, there.clone())["element"] == "<p>/hello"
    }));

    // Requests that cannot be right are not waited over.
    for (body, status, why) in [
        (json!({ "action": "click" }), 400, "either `ref`"),
        (
            json!({ "action": "click", "ref": "e1", "selector": "p" }),
            400,
            "either `ref`",
        ),
        (
            json!({ "action": "click", "ref": "e1", "frame": "F" }),
            400,
            "leave out `frame`",
        ),
        (
            json!({ "action": "click", "selector": "p >" }),
            400,
            "`p >` is not a CSS selector",
        ),
        (
            json!({ "action": "click", "selector": "p", "frame": "F" }),
            404,
            "frame `F`",
        ),
        (
            json!({ "action": "click", "selector": "p", "timeout_ms": 0 }),
            400,
            "timeout_ms",
        ),
    ] {
        let started = Instant::now();
        let refused = server.element(&id, body.clone());
        assert_eq!(refused.status, status, "{body}: {}", refused.text());
        assert!(refused.error().contains(why), "{body}: {}", refused.error());
        assert!(started.elapsed() < Duration::from_secs(3), "{body}");
    }
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn fields_are_filled_in_and_chosen_from() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&["--isolation", "shared"]);
    let (id, _) = server.open(windows(1));
    assert_eq!(server.navigate(&id, &origin.url("/workshop")).status, 200);
    let fill = |selector: &str, text: &str| {
        server.element(
            &id,
            json!({ "action": "fill", "selector": selector, "text": text, "delay_ms": 10, "timeout_ms": 1000 }),
        )
    };
    let select = |selector: &str, options: &[&str]| {
        server.element(
            &id,
            json!({ "action": "select", "selector": selector, "options": options }),
        )
    };

    // What was there is replaced, by hand: every change is one a person can have made.
    assert_eq!(
        fill("#email", "New@Mail.com").json()["value"],
        "New@Mail.com"
    );
    assert_eq!(fill("#notes", "a\tb\nc").json()["value"], "a\tb\nc");
    assert_eq!(fill("#rich", "new").json()["value"], "new");
    assert_eq!(fill("#email", "").json()["value"], "");
    // A password is not repeated.
    assert_eq!(fill("#secret", "s3cret").json().get("value"), None);
    assert_eq!(
        server.eval(
            &id,
            "[secret.value, email.value, document.activeElement.id]"
                .replace("secret.", "document.getElementById('secret').")
                .replace("email.", "document.getElementById('email').")
                .as_str()
        ),
        json!(["s3cret", "", "secret"])
    );
    let log = workshop_log(&server, &id);
    assert!(log.iter().any(|noted| noted == "input email true"));
    assert!(!log.iter().any(|noted| noted.ends_with("false")), "{log:?}");

    // Fields with a picker are set.
    assert_eq!(fill("#day", "2026-02-03").json()["value"], "2026-02-03");
    assert_eq!(fill("#volume", "7").json()["value"], "7");
    assert_eq!(
        select("#size", &["Medium"]).json()["chosen"],
        json!(["Medium"])
    );
    assert_eq!(
        select("#tags", &["red", "blue"]).json()["chosen"],
        json!(["red", "blue"])
    );
    assert_eq!(
        select("#tags", &["green"]).json()["chosen"],
        json!(["green"])
    );
    assert_eq!(
        server.eval(
            &id,
            "[document.getElementById('size').value, \
              [...document.getElementById('tags').selectedOptions].map(o => o.value).join()]"
        ),
        json!(["m", "green"])
    );
    let log = workshop_log(&server, &id);
    // The page is told, though not by a hand.
    for name in ["day", "volume", "size", "tags"] {
        for told in ["input", "change"] {
            let told = format!("{told} {name} false");
            assert!(log.contains(&told), "{told}: {log:?}");
        }
    }

    for (refused, status, why) in [
        (fill("#fixed", "x"), 504, "it is read-only"),
        (fill("#news", "x"), 400, "not a field that takes text"),
        (fill("#size", "x"), 400, "is a drop-down list"),
        (fill("#email", "a\nb"), 400, "a single line"),
        (fill("#day", "tomorrow"), 400, "a value like 2026-01-31"),
        (fill("#volume", "70"), 400, "from 0 to 10"),
        (
            select("#size", &["Huge"]),
            400,
            "it has `Small`, `Medium`, `Large`",
        ),
        (select("#size", &["l"]), 400, "it is disabled"),
        (select("#size", &["s", "m"]), 400, "takes one option"),
        (select("#size", &[]), 400, "no option to choose"),
        (select("#news", &["x"]), 400, "not a drop-down list"),
    ] {
        assert_eq!(refused.status, status, "{}", refused.text());
        assert!(refused.error().contains(why), "{}", refused.error());
    }
    // None of that has changed anything.
    assert_eq!(
        server.eval(
            &id,
            "['day', 'volume', 'size', 'fixed'].map(id => document.getElementById(id).value)"
        ),
        json!(["2026-02-03", "7", "m", "as is"])
    );
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn an_agent_reads_a_page_and_works_by_its_numbers() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(windows(1));
    // In a tab of its own: every page has its own numbers.
    let opened = server.request("POST", &format!("/v1/sessions/{id}/pages"), None);
    let tab = opened.json()["page_id"].as_str().unwrap().to_string();
    let call = |tool: &str, mut arguments: Value| {
        arguments["session_id"] = json!(id);
        arguments["page_id"] = json!(tab);
        server.mcp_call(tool, arguments)
    };
    call("navigate", json!({ "url": origin.url("/workshop") }));
    let read = tool_text(&call("snapshot", json!({ "interactive_only": true })));
    assert!(
        read.starts_with(&format!(
            "Page: \"Workshop\"\nURL: {}\n\n- link",
            origin.url("/workshop")
        )),
        "{read}"
    );
    let number = |name: &str| {
        let line = read
            .lines()
            .find(|line| line.contains(&format!("\"{name}\"")))
            .unwrap();
        let from = line.find("[ref=").unwrap() + 5;
        line[from..].split(']').next().unwrap().to_string()
    };
    let filled = call(
        "fill",
        json!({ "ref": number("Email"), "text": "a@b.c", "delay_ms": 10 }),
    );
    assert_eq!(tool_json(&filled)["value"], "a@b.c");
    call(
        "select_option",
        json!({ "ref": number("Size"), "options": ["Medium"] }),
    );
    call("click", json!({ "ref": number("News") }));
    call("mouse_move", json!({ "ref": number("Open menu") }));
    call(
        "wait_for",
        json!({ "selector": "#low", "state": "clickable" }),
    );
    let again = tool_text(&call("snapshot", json!({})));
    for line in [
        "- textbox \"Email\" [ref=e2] [required] value=\"a@b.c\"",
        "- checkbox \"News\" [ref=e9] [focused] [checked]",
        "- combobox \"Size\" [ref=e10] [collapsed] value=\"Medium\"",
    ] {
        assert!(again.contains(line), "{line} is not in\n{again}");
    }
    // The first page knows none of them.
    let elsewhere = server.element(&id, json!({ "action": "click", "ref": "e2" }));
    assert_eq!(elsewhere.status, 404, "{}", elsewhere.text());
    let failed = call("click", json!({ "selector": "#off", "timeout_ms": 200 }));
    assert!(tool_error(&failed).contains("it is disabled"));
}

/// What is left once the port of the test's site, another one each time, has a name.
fn without_port(text: &Value, origin: &Origin) -> String {
    let port = origin.addr.port().to_string();
    text.as_str().unwrap().replace(&port, "PORT")
}

#[test]
#[ignore = "needs a browser"]
fn a_page_is_read_from_beginning_to_end() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(windows(1));
    assert_eq!(server.navigate(&id, &origin.url("/library")).status, 200);

    let read = server.read(&id, "main_only=true");
    assert_eq!(read["url"], origin.url("/library"));
    assert_eq!(read["title"], "Library");
    assert_eq!(read["content_type"], "text/html");
    assert!(read.get("next_offset").is_none(), "{read}");
    let main = r"# On tea

Water & leaves,
and [some time](<http://127.0.0.1:PORT/time?a=1&b=(2)>), more. seen

Written by a script

- Green
  - Sencha
  - Matcha
- Black

  strong

3. Boil
7. Pour
8. Wait

Prices

| Tea | Price |  |
| --- | --- | --- |
| [Sencha](http://127.0.0.1:PORT/s) | 9\|5 | ~~12~~ 10 |
|  | 8 | x y |

````rust
fn pour() {
    // ```
}
````

Call `pour( )` now.

> Tea is
>
> good

### [A card](http://127.0.0.1:PORT/card)

with a text

---

![A cup](http://127.0.0.1:PORT/cup.png)[Cart](http://127.0.0.1:PORT/icon)

More
left
right

one
two

In the shade: given

deep down

Cold
[frame: inner](http://localhost:PORT/hello)
laid out";
    assert_eq!(without_port(&read["content"], &origin), main);

    // All of it, with what is around the subject.
    let whole = without_port(&server.read(&id, "")["content"], &origin);
    let around = "## The site\n\n\
                  [Home](http://127.0.0.1:PORT/a) [About](http://127.0.0.1:PORT/b)\n\
                  An advertisement\n[Up](http://127.0.0.1:PORT/up)\n\n# On tea";
    assert!(whole.starts_with(around), "{whole}");
    assert!(whole.ends_with("laid out\nThe end"), "{whole}");

    // In parts, which make up the whole.
    let total = main.chars().count();
    let long = read["total_chars"].as_u64().unwrap();
    let digits = origin.addr.port().to_string().len() as i64 - 4;
    let ports = main.matches("PORT").count() as i64;
    assert_eq!(long as i64, total as i64 + digits * ports);
    let mut parts = String::new();
    let mut next = Some(0);
    while let Some(offset) = next {
        let part = server.read(
            &id,
            &format!("main_only=true&max_chars=400&offset={offset}"),
        );
        assert_eq!(part["total_chars"], long);
        parts += part["content"].as_str().unwrap();
        next = part["next_offset"].as_u64();
    }
    assert_eq!(parts, read["content"].as_str().unwrap());

    // The words alone.
    let text = server.read(&id, "main_only=true&format=text");
    let text = text["content"].as_str().unwrap();
    assert!(
        text.starts_with("On tea\n\nWater & leaves,\nand some time, more. seen\n\n"),
        "{text}"
    );
    assert!(
        text.contains("\n\nGreen\nSencha\nMatcha\n\nBlack\n\nstrong\n\nBoil\nPour\n"),
        "{text}"
    );
    assert!(
        text.contains("\n\nTea\tPrice\nSencha\t9|5\t12 10\n\t8\tx y\n\n"),
        "{text}"
    );
    assert!(
        text.contains("\n\nfn pour() {\n    // ```\n}\n\nCall pour( ) now."),
        "{text}"
    );
    assert!(!text.contains("http") && !text.contains("A cup"), "{text}");

    // One element, also one in a shadow tree and one that is not to be seen.
    let one = |query: &str| {
        server.read(&id, query)["content"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(one("selector=%23deep"), "deep down");
    assert_eq!(one("selector=ol&format=text"), "Boil\nPour\nWait");
    assert_eq!(one("selector=.gone"), "");
    assert_eq!(
        one("selector=.gone&format=html"),
        "<span class=\"gone\">hidden</span>"
    );
    let html = one("format=html");
    assert!(
        html.starts_with("<!DOCTYPE html>\n<html><head><title>Library</title>"),
        "{html}"
    );
    assert!(
        html.contains("Written by a script</p>") && html.ends_with("</html>"),
        "{html}"
    );
    let main_html = one("format=html&main_only=true");
    assert!(main_html.starts_with("<main>") && main_html.ends_with("</main>"));

    // A frame, from another site.
    let frames = server.frames(&id, None);
    let inner = frame(&frames, "/hello", "inner")["frame_id"]
        .as_str()
        .unwrap();
    let inside = server.read(&id, &format!("frame={inner}"));
    assert_eq!(inside["content"], "/hello");
    assert_eq!(inside["url"], origin.url_on_localhost("/hello"));

    // What cannot be read says why.
    let refused = |query: &str| {
        let path = format!("/v1/sessions/{id}/content?{query}");
        let answer = server.request("GET", &path, None);
        (answer.status, answer.error())
    };
    let (status, why) = refused("selector=%23nowhere");
    assert_eq!(
        (status, why.as_str()),
        (404, "nothing in the page matches `#nowhere`")
    );
    assert_eq!(refused("selector=%23%23").0, 400);
    assert_eq!(refused("frame=F404").0, 404);
    assert_eq!(refused("selector=p&main_only=true").0, 400);

    // Reading left no trace a page could find, and an answer that is no page is given as
    // it is.
    assert_eq!(
        server.eval(&id, "document.querySelectorAll('main').length"),
        1
    );
    assert_eq!(server.navigate(&id, &origin.url("/data.json")).status, 200);
    let data = server.read(&id, "");
    assert_eq!(data["content_type"], "application/json");
    assert_eq!(data["content"], "{\"fetched\": true}");
}

#[test]
#[ignore = "needs a browser"]
fn a_page_goes_back_and_forward() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(windows(1));
    let nothing = server.go(&id, "back");
    assert_eq!(nothing.status, 409, "{}", nothing.text());
    assert_eq!(nothing.error(), "there is no page to go back to");

    // On macOS a browser starts on a page of its own, which is in the history but no
    // place to go back to. Elsewhere it is an empty one.
    let start = if cfg!(target_os = "macos") {
        "chrome:complete"
    } else {
        "about:complete"
    };
    assert!(eventually(Duration::from_secs(5), || {
        server.eval(&id, "location.protocol + document.readyState") == start
    }));
    assert_eq!(server.navigate(&id, &origin.url("/form")).status, 200);
    assert_eq!(server.eval(&id, "history.length"), 2);
    let before = server.go(&id, "back");
    if cfg!(target_os = "macos") {
        assert_eq!(before.status, 409, "{}", before.text());
    } else {
        assert_eq!(before.json()["url"], "about:blank", "{}", before.text());
        assert_eq!(server.go(&id, "forward").status, 200);
    }
    let second = server.navigate(&id, &origin.url_on_localhost("/second"));
    assert_eq!(second.json()["url"], origin.url_on_localhost("/second"));
    assert_eq!(server.go(&id, "forward").status, 409);

    let went = |operation: &str, to: &str| {
        let answer = server.go(&id, operation);
        assert_eq!(answer.status, 200, "{operation}: {}", answer.text());
        let answer = answer.json();
        assert_eq!(answer["url"], to, "{operation}");
        // It is there already, and not on its way.
        assert_eq!(server.eval(&id, "location.href"), to, "{operation}");
        assert_eq!(server.eval(&id, "document.readyState"), "complete");
        answer
    };
    let back = went("back", &origin.url("/form"));
    assert_eq!(back["outcome"], "document");
    assert!(back["loaderId"].is_string(), "{back}");
    went("forward", &origin.url_on_localhost("/second"));
    went("back", &origin.url("/form"));

    // Within a document.
    server.eval(&id, "history.pushState(1, '', '/pushed')");
    server.eval(&id, "location.hash = 'part'");
    for to in ["/pushed", "/form"] {
        assert_eq!(went("back", &origin.url(to))["outcome"], "same_document");
    }
    assert_eq!(
        went("forward", &origin.url("/pushed"))["outcome"],
        "same_document"
    );

    // A page that is slow to come again is waited for.
    assert_eq!(
        server.navigate(&id, &origin.url("/slow?ms=700")).status,
        200
    );
    assert_eq!(server.navigate(&id, &origin.url("/third")).status, 200);
    let back =
        |body: Value| server.request("POST", &Server::on_page(&id, None, "back"), Some(&body));
    let late = back(json!({ "timeout_ms": 200 }));
    assert_eq!(late.status, 504, "{}", late.text());
    // The page that was there still is, and answers.
    assert_eq!(server.eval(&id, "location.pathname"), "/third");
    assert_eq!(back(json!({ "wait_until": "commit" })).status, 200);
    assert_eq!(server.eval(&id, "document.title"), "/slow");
    assert_eq!(origin.count_of("/slow?ms=700"), 3);

    // Another page of the session has a history of its own.
    let opened = server.request("POST", &format!("/v1/sessions/{id}/pages"), None);
    let tab = opened.json()["page_id"].as_str().unwrap().to_string();
    let elsewhere = server.request("POST", &Server::on_page(&id, Some(&tab), "back"), None);
    assert_eq!(elsewhere.status, 409, "{}", elsewhere.text());
    let wrong = json!({ "timeout_ms": 0 });
    let refused = server.request("POST", &Server::on_page(&id, None, "back"), Some(&wrong));
    assert_eq!(refused.status, 400, "{}", refused.text());
}

#[test]
#[ignore = "needs a browser"]
fn a_page_is_loaded_again() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(json!({ "generate_options": { "seed": 1 }, "downloads": "save" }));

    assert_eq!(server.navigate(&id, &origin.url("/form")).status, 200);
    server.eval(&id, "document.documentElement.dataset.mark = 'old'");
    let reload = server.go(&id, "reload");
    assert_eq!(reload.status, 200, "{}", reload.text());
    assert_eq!(reload.json()["outcome"], "document");
    assert_eq!(reload.json()["url"], origin.url("/form"));
    assert_eq!(
        server.eval(&id, "document.documentElement.dataset.mark ?? null"),
        Value::Null
    );
    assert_eq!(server.eval(&id, "document.readyState"), "complete");
    let anew = json!({ "ignore_cache": true, "wait_until": "domcontentloaded" });
    let path = Server::on_page(&id, None, "reload");
    assert_eq!(server.request("POST", &path, Some(&anew)).status, 200);
    assert_eq!(origin.count_of("/form"), 3);
    let asked = origin.headers_of("/form").unwrap();
    assert_eq!(
        asked.get("cache-control").map(String::as_str),
        Some("no-cache")
    );

    // As far as it is told to wait: a picture is late here.
    assert_eq!(server.navigate(&id, &origin.url("/late")).status, 200);
    for (wait_until, state) in [("load", "complete"), ("domcontentloaded", "interactive")] {
        let body = json!({ "wait_until": wait_until, "ignore_cache": true });
        assert_eq!(server.request("POST", &path, Some(&body)).status, 200);
        assert_eq!(server.eval(&id, "document.readyState"), state);
    }

    // The answer to a form is asked for with the form.
    assert_eq!(server.navigate(&id, &origin.url("/ask")).status, 200);
    server.on_element(&id, json!({ "action": "click", "selector": "button" }));
    assert!(eventually(Duration::from_secs(5), || {
        server.eval(&id, "document.title") == "Asked"
    }));
    assert_eq!(server.go(&id, "reload").status, 200);
    assert_eq!(server.eval(&id, "document.body.innerText"), "POST");
    assert_eq!(origin.count_of("/asked"), 2);

    // No page comes of it: the one that was there stays.
    let turn = |path: &str| {
        assert_eq!(server.navigate(&id, &origin.url(path)).status, 200);
        let before = Instant::now();
        let hurried = json!({ "timeout_ms": 1500 });
        let answer = server.request(
            "POST",
            &Server::on_page(&id, None, "reload"),
            Some(&hurried),
        );
        (answer, before.elapsed())
    };
    let (nothing, _) = turn("/turn-nothing");
    assert_eq!(nothing.status, 502, "{}", nothing.text());
    assert!(
        nothing.error().ends_with("net::ERR_ABORTED"),
        "{}",
        nothing.error()
    );
    assert_eq!(server.eval(&id, "document.title"), "/turn-nothing");
    let (file, _) = turn("/turn-file");
    assert_eq!(file.status, 200, "{}", file.text());
    assert_eq!(file.json()["outcome"], "download");
    assert_eq!(file.json()["isDownload"], true);
    let (late, took) = turn("/turn-wait");
    assert_eq!(late.status, 504, "{}", late.text());
    assert!(took < Duration::from_millis(2500), "{took:?}");
    assert_eq!(server.eval(&id, "document.title"), "/turn-wait");
    let (silence, _) = turn("/turn-silence");
    assert_eq!(silence.status, 502, "{}", silence.text());
    assert!(
        silence.error().ends_with("net::ERR_EMPTY_RESPONSE"),
        "{}",
        silence.error()
    );
    let (empty, _) = turn("/turn-error");
    assert_eq!(empty.status, 502, "{}", empty.text());
    assert!(
        empty
            .error()
            .contains("net::ERR_HTTP_RESPONSE_CODE_FAILURE"),
        "{}",
        empty.error()
    );
    // Not even an error page is in the way of what comes next.
    assert_eq!(server.navigate(&id, &origin.url("/hello")).status, 200);
}

#[test]
#[ignore = "needs a browser"]
fn an_agent_reads_and_turns_pages() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(windows(1));
    let call = |tool: &str, mut arguments: Value| {
        arguments["session_id"] = json!(id);
        server.mcp_call(tool, arguments)
    };
    call("navigate", json!({ "url": origin.url("/library") }));
    call("navigate", json!({ "url": origin.url("/note") }));
    assert_eq!(
        tool_json(&call("go_back", json!({})))["url"],
        origin.url("/library")
    );
    let read = tool_text(&call(
        "read_page",
        json!({ "selector": "main > h1", "max_chars": 4 }),
    ));
    assert_eq!(
        read,
        format!(
            "Page: \"Library\"\nURL: {}\n\n# On\n\n\
             (cut off here, 4 of 8 characters in: go on with `offset` 4)\n",
            origin.url("/library")
        )
    );
    assert_eq!(
        tool_json(&call("go_forward", json!({})))["url"],
        origin.url("/note")
    );
    assert!(tool_error(&call("go_forward", json!({}))).contains("no page to go forward to"));
    assert_eq!(
        tool_json(&call("reload", json!({ "ignore_cache": true })))["outcome"],
        "document"
    );
    assert_eq!(origin.count_of("/note"), 3);
}

/// The cookie called `name`, which must be there.
fn cookie<'a>(cookies: &'a [Value], name: &str) -> &'a Value {
    cookies
        .iter()
        .find(|cookie| cookie["name"] == name)
        .unwrap_or_else(|| panic!("no cookie `{name}` in {cookies:?}"))
}

/// What the site answers when asked which cookies it was sent.
fn sent_cookies(server: &Server, origin: &Origin, id: &str) -> String {
    assert_eq!(server.navigate(id, &origin.url("/whoami")).status, 200);
    let text = server.eval(id, "document.body.innerText");
    text.as_str().expect("the page's text").trim().to_string()
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn cookies_can_be_read_carried_to_another_session_and_cleared() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let (first, _) = server.open(windows(1));
    assert!(server.cookies(&first).is_empty());

    assert_eq!(server.navigate(&first, &origin.url("/login")).status, 200);
    let cookies = server.cookies(&first);
    assert_eq!(cookies.len(), 2, "{cookies:?}");
    let sid = cookie(&cookies, "sid");
    assert_eq!(sid["value"], "abc123");
    assert_eq!(sid["domain"], "127.0.0.1");
    assert_eq!(sid["httpOnly"], true);
    assert_eq!(sid["sameSite"], "Lax");
    assert_eq!(sid["session"], false);
    let visit = cookie(&cookies, "visit");
    assert_eq!(visit["httpOnly"], false);
    assert_eq!(visit["session"], true);
    // The page's own scripts see less than the API does.
    assert_eq!(server.eval(&first, "document.cookie"), "visit=first");

    // What one session gave is taken by another as it is.
    let (second, _) = server.open(windows(2));
    assert_eq!(sent_cookies(&server, &origin, &second), "");
    let taken = server.set_cookies(&second, json!(cookies));
    assert_eq!(taken.status, 204, "{}", taken.text());
    let sent = sent_cookies(&server, &origin, &second);
    assert!(sent.contains("sid=abc123"), "{sent}");
    assert!(sent.contains("visit=first"), "{sent}");
    let carried = server.cookies(&second);
    assert_eq!(cookie(&carried, "sid")["httpOnly"], true);
    assert_eq!(cookie(&carried, "sid")["expires"], sid["expires"]);
    assert_eq!(cookie(&carried, "visit")["session"], true);

    // A cookie can also be written by hand, with a URL in place of a domain.
    let by_hand = json!([{ "name": "theme", "value": "dark", "url": origin.url("/") }]);
    assert_eq!(server.set_cookies(&second, by_hand).status, 204);
    assert!(sent_cookies(&server, &origin, &second).contains("theme=dark"));

    // One that cannot be stored is refused, and says which one it was.
    let nowhere = json!([
        { "name": "fine", "value": "1", "url": origin.url("/") },
        { "name": "lost", "value": "1" }
    ]);
    let refused = server.set_cookies(&second, nowhere);
    assert_eq!(refused.status, 400);
    assert!(refused.error().contains("cookie 1"), "{}", refused.error());
    // So is one only the browser can tell is wrong, and none of its list is kept.
    let malformed = json!([
        { "name": "fine", "value": "1", "url": origin.url("/") },
        { "name": "odd", "value": "1", "url": "not a url" }
    ]);
    let refused = server.set_cookies(&second, malformed);
    assert_eq!(refused.status, 400);
    assert!(
        refused.error().contains("the browser did not take"),
        "{}",
        refused.error()
    );
    assert!(!sent_cookies(&server, &origin, &second).contains("fine=1"));

    // Clearing one session leaves the other as it was.
    let cleared = server.request("DELETE", &format!("/v1/sessions/{second}/cookies"), None);
    assert_eq!(cleared.status, 204);
    assert!(server.cookies(&second).is_empty());
    assert_eq!(sent_cookies(&server, &origin, &second), "");
    assert_eq!(server.cookies(&first).len(), 2);
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn sessions_of_one_browser_keep_their_cookies_apart() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&["--isolation", "shared"]);
    let (first, one) = server.open(windows(1));
    let (second, other) = server.open(windows(2));
    assert_eq!(one["browser_id"], other["browser_id"]);

    assert_eq!(server.navigate(&first, &origin.url("/login")).status, 200);
    assert_eq!(server.cookies(&first).len(), 2);
    assert!(server.cookies(&second).is_empty());
    assert_eq!(sent_cookies(&server, &origin, &second), "");

    let mine = json!([{ "name": "mine", "value": "1", "url": origin.url("/") }]);
    assert_eq!(server.set_cookies(&second, mine).status, 204);
    assert_eq!(sent_cookies(&server, &origin, &second), "mine=1");
    assert!(!sent_cookies(&server, &origin, &first).contains("mine"));

    let cleared = server.request("DELETE", &format!("/v1/sessions/{first}/cookies"), None);
    assert_eq!(cleared.status, 204);
    assert!(server.cookies(&first).is_empty());
    assert_eq!(server.cookies(&second).len(), 1);
}

/// Opens `/gallery{name}` in the session and waits until the page, its fetch, its
/// worker and its frame from the other site are all done, however they ended.
fn visit_gallery(server: &Server, origin: &Origin, id: &str, name: &str) {
    let url = origin.url(&format!("/gallery{name}"));
    assert_eq!(server.navigate(id, &url).status, 200);
    let done = "(() => { const d = document.documentElement.dataset; \
                return d.framed !== undefined && d.fetched !== undefined \
                && d.worker !== undefined; })()";
    assert!(
        eventually(Duration::from_secs(10), || server.eval(id, done) == true),
        "the gallery did not finish loading"
    );
}

/// Whether the site was asked for `path`.
fn asked_for(origin: &Origin, path: &str) -> bool {
    origin.headers_of(path).is_some()
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn blocked_kinds_of_resources_are_never_asked_for() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[]);
    let mut lean = windows(1);
    lean["blocked_resource_types"] = json!(["image", "stylesheet"]);
    let (id, created) = server.open(lean);
    assert_eq!(
        created["blocked_resource_types"],
        json!(["image", "stylesheet"])
    );

    visit_gallery(&server, &origin, &id, "-a");
    // The page itself, its script and what it fetches arrive as ever.
    assert_eq!(server.eval(&id, "document.title"), "/gallery-a");
    assert_eq!(
        server.eval(&id, "document.documentElement.dataset.script"),
        "ran"
    );
    assert!(asked_for(&origin, "/gallery-a.js"));
    assert!(asked_for(&origin, "/gallery-a.json"));
    assert!(asked_for(&origin, "/framed"));
    // So does its worker, which is not left waiting for anyone.
    assert_eq!(
        server.eval(&id, "document.documentElement.dataset.worker"),
        r#"{"fetched": true}"#
    );
    // The picture and the stylesheet were never asked for, and the page shows it.
    assert!(!asked_for(&origin, "/gallery-a.png"));
    assert!(!asked_for(&origin, "/gallery-a.css"));
    assert_eq!(
        server.eval(&id, "document.getElementById('pic').naturalWidth"),
        0
    );
    assert_ne!(
        server.eval(&id, "getComputedStyle(document.body).backgroundColor"),
        "rgb(1, 2, 3)"
    );
    // Neither was the picture of the frame, which belongs to another site and so
    // lives in another process.
    assert!(!asked_for(&origin, "/framed.png"));
    assert_eq!(
        server.eval(&id, "document.documentElement.dataset.framed"),
        "0"
    );

    // A window the page opens is held to the same.
    server.eval(&id, "window.popup = window.open('/gallery-b'); 0");
    assert!(eventually(Duration::from_secs(10), || {
        server.eval(
            &id,
            // The popup has no document element for a moment while its page arrives.
            "window.popup.document.documentElement?.dataset.framed !== undefined",
        ) == true
    }));
    assert!(asked_for(&origin, "/gallery-b.js"));
    assert!(!asked_for(&origin, "/gallery-b.png"));
    assert!(!asked_for(&origin, "/gallery-b.css"));

    // Two pictures and a stylesheet per gallery, at the least.
    let blocked = server.summary(&id)["blocked_requests"].as_u64().unwrap();
    assert!(blocked >= 6, "{blocked} requests blocked");

    // The session still does everything else.
    assert_eq!(server.navigate(&id, &origin.url("/after")).status, 200);
    assert_eq!(server.eval(&id, "document.title"), "/after");
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn sessions_of_one_browser_block_each_their_own_kinds() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&[
        "--isolation",
        "shared",
        "--block-resource-types",
        "image,font",
    ]);
    // One session takes what the server was started with, one asks for something
    // else, one asks for nothing to be blocked.
    let (usual, first) = server.open(windows(1));
    let mut scripts = windows(2);
    scripts["blocked_resource_types"] = json!(["script", "xhr", "script"]);
    let (scriptless, second) = server.open(scripts);
    let mut nothing = windows(3);
    nothing["blocked_resource_types"] = json!([]);
    let (open, third) = server.open(nothing);
    assert_eq!(first["browser_id"], second["browser_id"]);
    assert_eq!(first["browser_id"], third["browser_id"]);
    assert_eq!(first["blocked_resource_types"], json!(["image", "font"]));
    assert_eq!(second["blocked_resource_types"], json!(["script", "xhr"]));
    assert_eq!(third["blocked_resource_types"], json!([]));

    visit_gallery(&server, &origin, &usual, "-usual");
    assert!(!asked_for(&origin, "/gallery-usual.png"));
    assert!(asked_for(&origin, "/gallery-usual.css"));
    assert!(asked_for(&origin, "/gallery-usual.js"));
    assert!(asked_for(&origin, "/gallery-usual-worker.json"));
    assert!(!asked_for(&origin, "/framed.png"));

    // Only the script that is fetched is a request; the one written into the page runs.
    visit_gallery(&server, &origin, &scriptless, "-scriptless");
    assert!(asked_for(&origin, "/gallery-scriptless.png"));
    assert!(asked_for(&origin, "/gallery-scriptless.css"));
    assert!(!asked_for(&origin, "/gallery-scriptless.js"));
    let came = |what: &str| {
        let read = format!("document.documentElement.dataset.{what}");
        server.eval(&scriptless, &read)
    };
    assert_eq!(came("script"), Value::Null);
    // `xhr` is everything a script asks for itself, in the page or in a worker. The
    // script a worker is started from is neither kind.
    assert_eq!(came("fetched"), "refused");
    assert_eq!(came("worker"), "refused");
    assert!(!asked_for(&origin, "/gallery-scriptless.json"));
    assert!(asked_for(&origin, "/gallery-scriptless-worker.js"));
    assert!(!asked_for(&origin, "/gallery-scriptless-worker.json"));
    assert!(asked_for(&origin, "/framed.png"));

    visit_gallery(&server, &origin, &open, "-open");
    assert!(asked_for(&origin, "/gallery-open.png"));
    assert!(asked_for(&origin, "/gallery-open.css"));
    assert!(asked_for(&origin, "/gallery-open.js"));
    assert_eq!(
        server.eval(&open, "document.getElementById('pic').naturalWidth"),
        1
    );
    assert_eq!(
        server.eval(&open, "getComputedStyle(document.body).backgroundColor"),
        "rgb(1, 2, 3)"
    );
    assert_eq!(
        server.eval(&open, "document.documentElement.dataset.framed"),
        "1"
    );

    assert!(server.summary(&usual)["blocked_requests"].as_u64().unwrap() >= 2);
    assert_eq!(server.summary(&scriptless)["blocked_requests"], 3);
    assert_eq!(server.summary(&open)["blocked_requests"], 0);
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_persistent_profile_keeps_its_storage_between_sessions() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let root = tempfile::tempdir().unwrap();
    let server = Server::with_browser(&["--profile-root", root.path().to_str().unwrap()]);
    let request = json!({
        "generate_options": { "seed": 5, "platform": "windows" },
        "profile_dir": "team/account-1"
    });

    let (first, created) = server.open(request.clone());
    assert_eq!(created["persistent"], true);
    assert_eq!(server.navigate(&first, &origin.url("/account")).status, 200);
    server.eval(&first, "(localStorage.setItem('login', 'kept'), 1)");
    // One cookie with a date to last until, one for as long as the browser runs.
    let in_a_year = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 365 * 24 * 3600;
    let cookies = json!([
        { "name": "lasting", "value": "1", "url": origin.url("/"), "expires": in_a_year },
        { "name": "passing", "value": "1", "url": origin.url("/") }
    ]);
    assert_eq!(server.set_cookies(&first, cookies).status, 204);
    assert_eq!(server.cookies(&first).len(), 2);

    // The directory is in use: a second session on it is turned away.
    let second = server.request("POST", "/v1/sessions", Some(&request));
    assert_eq!(second.status, 409, "{}", second.text());

    assert_eq!(server.close(&first).status, 204);
    assert!(root.path().join("team/account-1").is_dir());

    let (again, _) = server.open(request);
    assert_eq!(server.navigate(&again, &origin.url("/account")).status, 200);
    assert_eq!(server.eval(&again, "localStorage.getItem('login')"), "kept");
    let kept = server.cookies(&again);
    let names: Vec<&str> = kept.iter().filter_map(|c| c["name"].as_str()).collect();
    assert_eq!(names, ["lasting"], "{}", server.log());
    assert_eq!(sent_cookies(&server, &origin, &again), "lasting=1");
    assert_eq!(server.close(&again).status, 204);
    // A persistent profile is never deleted by the server.
    assert!(root.path().join("team/account-1").is_dir());
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_proxy_gets_decoded_credentials_and_failures_are_explained() {
    let _machine = alongside_others();
    let proxy = FakeProxy::start();
    let server = Server::with_browser(&[]);

    // `p@ss:w%rd`, percent-encoded as a URL requires.
    let (id, _) = server.open(json!({
        "generate_options": { "seed": 1, "platform": "windows" },
        "proxy": format!("http://user:p%40ss%3Aw%25rd@{}", proxy.addr)
    }));
    // A name that resolves nowhere: only the proxy can answer for it.
    let through = server.navigate(&id, "http://guise-e2e.test:8080/hello");
    assert_eq!(through.status, 200, "{}", through.text());
    assert_eq!(server.eval(&id, "document.title"), "via proxy");
    let request = proxy
        .request_for("guise-e2e.test:8080/hello")
        .expect("request at the proxy");
    assert_eq!(
        request
            .headers
            .get("proxy-authorization")
            .map(String::as_str),
        Some("Basic dXNlcjpwQHNzOnclcmQ="), // base64 of `user:p@ss:w%rd`
    );
    let listed = server.request("GET", "/v1/sessions", None).json();
    assert!(
        listed[0]["proxy_metrics"]["bytes_rx"].as_u64() > Some(0),
        "{listed}"
    );
    assert_eq!(server.close(&id).status, 204);

    // A proxy that hangs up on every connection.
    let (id, _) = server.open(json!({
        "generate_options": { "seed": 1, "platform": "windows" },
        "proxy": format!("http://{}", dead_end())
    }));
    let failed = server.navigate(&id, "http://guise-e2e.test:8080/hello");
    assert_eq!(failed.status, 502, "{}", failed.text());
    let reason = failed.json()["proxy_error"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!reason.is_empty(), "no proxy_error in {}", failed.text());
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn an_https_proxy_is_spoken_to_in_tls_and_has_to_be_who_it_says() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let (proxy, authority) = FakeProxy::start_in_tls();
    let dir = tempfile::tempdir().expect("temp dir");
    let authority_file = dir.path().join("proxy-ca.pem");
    std::fs::write(&authority_file, authority).expect("write the authority");
    let through_it = || {
        json!({
            "generate_options": { "seed": 1, "platform": "windows" },
            "proxy": format!("https://user:p%40ss@{}", proxy.addr)
        })
    };

    // Told whose word to take, the server asks where the route leaves and loads pages
    // along it, both inside TLS.
    let server = Server::with_browser(&[
        "--proxy-ca-file",
        authority_file.to_str().expect("a path in UTF-8"),
        "--exit-lookup-url",
        &origin.url("/where"),
    ]);
    let (id, created) = server.open(through_it());
    assert_eq!(created["exit"]["country"], "DE", "{created}");
    assert_eq!(created["profile"]["locale_tz"]["timezone"], "Europe/Berlin");
    let through = server.navigate(&id, "http://guise-e2e.test:8080/hello");
    assert_eq!(through.status, 200, "{}", through.text());
    assert_eq!(server.eval(&id, "document.title"), "via proxy");
    let request = proxy
        .request_for("guise-e2e.test:8080/hello")
        .expect("request at the proxy");
    assert_eq!(
        request
            .headers
            .get("proxy-authorization")
            .map(String::as_str),
        Some("Basic dXNlcjpwQHNz"), // base64 of `user:p@ss`
    );
    // A page behind TLS of its own is asked for through a tunnel, which this proxy
    // refuses: the refusal is the proxy's, read inside TLS, and not a failure of it.
    let refused = server.navigate(&id, "https://guise-e2e.test/hello");
    assert_eq!(refused.status, 502, "{}", refused.text());
    let reason = refused.json()["proxy_error"].to_string();
    assert!(reason.contains("upstream HTTPS proxy"), "{reason}");
    assert!(reason.contains("502"), "{reason}");
    assert!(proxy.request_for("CONNECT guise-e2e.test:443").is_some());
    assert_eq!(server.close(&id).status, 204);
    drop(server);

    // Not told, it does not take the proxy's word: nothing is sent to it, the
    // credentials least of all.
    let asked_before = proxy.count();
    let server = Server::with_browser(&[]);
    let (id, _) = server.open(through_it());
    let failed = server.navigate(&id, "http://guise-e2e.test:8080/hello");
    assert_eq!(failed.status, 502, "{}", failed.text());
    let reason = failed.json()["proxy_error"].to_string();
    assert!(
        reason.contains("an authority that is not trusted"),
        "{reason}"
    );
    assert!(reason.contains("--proxy-ca-file"), "{reason}");
    assert!(
        !reason.contains("p@ss") && !reason.contains("p%40ss"),
        "{reason}"
    );
    assert_eq!(server.close(&id).status, 204);
    drop(server);

    // A session whose exit cannot be asked about is not started at all.
    let server = Server::with_browser(&["--exit-lookup-url", &origin.url("/where")]);
    let turned_away = server.request("POST", "/v1/sessions", Some(&through_it()));
    assert_eq!(turned_away.status, 502, "{}", turned_away.text());
    assert!(
        turned_away
            .error()
            .contains("an authority that is not trusted"),
        "{}",
        turned_away.error()
    );
    assert_eq!(proxy.count(), asked_before);
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_session_whose_client_hangs_up_before_it_is_ready_is_not_kept() {
    let _machine = alongside_others();
    for isolation in ["dedicated", "shared"] {
        let server = Server::with_browser(&["--isolation", isolation, "--max-browsers", "1"]);
        let pool = || server.request("GET", "/health", None).json()["pool"].clone();

        let mut client = TcpStream::connect(server.addr).expect("connect");
        let body = windows(1).to_string();
        write!(
            client,
            "POST /v1/sessions HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            server.addr,
            body.len()
        )
        .expect("the request");
        // The browser is on its way when nobody is waiting for it any more.
        assert!(eventually(Duration::from_secs(20), || {
            pool()["spawning_browsers"] == 1
        }));
        drop(client);

        // The session is still set up to the end, and then closed again.
        assert!(
            eventually(Duration::from_secs(20), || {
                let pool = pool();
                pool["total_sessions_created"] == 1 && pool["active_contexts"] == 0
            }),
            "{isolation}: {}",
            pool()
        );
        let listed = server.request("GET", "/v1/sessions", None);
        assert_eq!(listed.json(), json!([]), "{isolation}");
        if isolation == "dedicated" {
            assert!(eventually(Duration::from_secs(5), || {
                server.profile_dirs().is_empty()
            }));
        }
        // Its place is free for someone who stays.
        let (id, _) = server.open(windows(2));
        assert_eq!(server.close(&id).status, 204);
    }
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_full_pool_turns_requests_away_and_shutdown_leaves_nothing_behind() {
    let _machine = alongside_others();
    let mut server = Server::with_browser(&["--max-browsers", "1", "--acquire-timeout-secs", "1"]);
    let (first, _) = server.open(windows(1));

    let started = Instant::now();
    let turned_away = server.request("POST", "/v1/sessions", Some(&windows(2)));
    assert_eq!(turned_away.status, 503, "{}", turned_away.text());
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );

    assert_eq!(server.close(&first).status, 204);
    // Left open on purpose: shutting down has to close it.
    let (_left_open, _) = server.open(windows(3));
    assert_eq!(server.profile_dirs().len(), 1);

    assert_eq!(server.stop(), Some(0), "{}", server.log());
    assert!(
        server.profile_dirs().is_empty(),
        "{:?}",
        server.profile_dirs()
    );
}

/// Calls a tool on one session and returns the JSON it answered with.
fn tool(agent: &mut Agent, name: &str, session: &str, mut arguments: Value) -> Value {
    arguments["session_id"] = json!(session);
    tool_json(&agent.call(name, arguments))
}

/// Evaluates an expression through the `evaluate` tool.
fn evaluated(agent: &mut Agent, session: &str, expression: &str) -> Value {
    tool(
        agent,
        "evaluate",
        session,
        json!({ "expression": expression }),
    )["value"]
        .clone()
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn an_agent_drives_a_session_with_mcp_tools() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let mut agent = Agent::with_browser(&[]);

    // A session is summed up for the model: who the browser is, not its whole profile.
    let opened = tool_json(&agent.call(
        "session_open",
        json!({
            "seed": 7, "timezone": "Asia/Tokyo", "locale": "ja-JP",
            "dialogs": "dismiss", "blocked_resource_types": ["media"],
        }),
    ));
    let id = opened["session_id"]
        .as_str()
        .expect("a session id")
        .to_string();
    let id = id.as_str();
    assert_eq!(opened["identity"]["seed"], 7);
    assert_eq!(opened["identity"]["timezone"], "Asia/Tokyo");
    assert_eq!(opened["identity"]["locale"], "ja-JP");
    assert_eq!(opened["blocked_resource_types"], json!(["media"]));
    assert_eq!(opened["isolation_mode"], "dedicated");
    assert!(opened.get("profile").is_none(), "{opened}");
    let listed = tool_json(&agent.call("session_list", json!({})));
    assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
    assert_eq!(listed[0]["session_id"], id);

    // Reading a page, the way the tool's description says to.
    let loaded = tool(
        &mut agent,
        "navigate",
        id,
        json!({ "url": origin.url("/form") }),
    );
    assert_eq!(loaded["outcome"], "document");
    assert_eq!(
        evaluated(
            &mut agent,
            id,
            "[document.title, Intl.DateTimeFormat().resolvedOptions().timeZone, navigator.language]"
        ),
        json!(["/form", "Asia/Tokyo", "ja-JP"])
    );
    assert_eq!(
        evaluated(
            &mut agent,
            id,
            "new Promise(done => setTimeout(() => done(6 * 7), 20))"
        ),
        42
    );

    // Finding where something is, clicking it and typing into it. The field is 300 by 40
    // inside its padding and border, and the patched browser shifts what it reports by a
    // fraction of a pixel, as it does for every reader of a page's layout.
    let field = evaluated(
        &mut agent,
        id,
        "document.querySelector('#q').getBoundingClientRect().toJSON()",
    );
    let side = |name: &str| field[name].as_f64().expect("a number");
    for (name, expected) in [("x", 20.0), ("y", 20.0), ("width", 308.0), ("height", 46.0)] {
        assert!((side(name) - expected).abs() < 1.0, "{name} of {field}");
    }
    let clicked = agent.call(
        "click",
        json!({
            "session_id": id,
            "x": side("x") + side("width") / 2.0,
            "y": side("y") + side("height") / 2.0,
        }),
    );
    assert_eq!(tool_text(&clicked), "Clicked.");
    let typed = agent.call(
        "type_text",
        json!({ "session_id": id, "text": "Grüße, guise!", "delay_ms": 5 }),
    );
    assert_eq!(tool_text(&typed), "Typed.");
    let pressed = agent.call("press_key", json!({ "session_id": id, "key": "Backspace" }));
    assert_eq!(tool_text(&pressed), "Pressed.");
    assert_eq!(
        evaluated(
            &mut agent,
            id,
            "[document.documentElement.dataset.clicks, document.activeElement.id, \
             document.getElementById('q').value]"
        ),
        json!(["1", "q", "Grüße, guise"])
    );
    let unknown_key = agent.call("press_key", json!({ "session_id": id, "key": "Hyper" }));
    assert_eq!(tool_error(&unknown_key), "unsupported key `Hyper`");

    // A picture of the window, at the size the page has.
    let shot = agent.call("screenshot", json!({ "session_id": id }));
    assert_eq!(shot["isError"], false, "{shot}");
    assert_eq!(shot["content"][0]["type"], "image");
    assert_eq!(shot["content"][0]["mimeType"], "image/png");
    let png = BASE64
        .decode(shot["content"][0]["data"].as_str().expect("image data"))
        .expect("Base64");
    let (width, height) = png_size(&png).expect("a PNG image");
    let scale = opened["identity"]["screen"]["device_scale_factor"]
        .as_f64()
        .expect("a scale");
    let inner = evaluated(&mut agent, id, "[innerWidth, innerHeight]");
    assert!(
        (f64::from(width) - inner[0].as_f64().unwrap() * scale).abs() <= 1.0
            && (f64::from(height) - inner[1].as_f64().unwrap() * scale).abs() <= 1.0,
        "{width}x{height} for {inner} at {scale}"
    );

    // A page with frames, taller than the window: hovering, scrolling, reading a frame.
    tool(
        &mut agent,
        "navigate",
        id,
        json!({ "url": origin.url("/nest") }),
    );
    evaluated(
        &mut agent,
        id,
        "document.body.addEventListener('mousemove', event => { \
         document.documentElement.dataset.pointer = event.clientX + ',' + event.clientY; })",
    );
    let moved = agent.call("mouse_move", json!({ "session_id": id, "x": 700, "y": 30 }));
    assert_eq!(tool_text(&moved), "Moved.");
    assert_eq!(
        evaluated(&mut agent, id, "document.documentElement.dataset.pointer"),
        "700,30"
    );
    let scrolled = agent.call(
        "scroll",
        json!({ "session_id": id, "x": 700, "y": 30, "delta_y": 240 }),
    );
    assert_eq!(tool_text(&scrolled), "Scrolled.");
    assert!(
        eventually(Duration::from_secs(5), || evaluated(
            &mut agent, id, "scrollY"
        ) == 240),
        "{}",
        evaluated(&mut agent, id, "scrollY")
    );
    let frames = tool(&mut agent, "frame_list", id, json!({}));
    let frames = frames["frames"].as_array().expect("frames");
    let near = frame(frames, "/form", "near")["frame_id"]
        .as_str()
        .expect("a frame id");
    assert_eq!(
        tool(
            &mut agent,
            "evaluate",
            id,
            json!({ "expression": "[document.title, window.name]", "frame_id": near })
        )["value"],
        json!(["/form", "near"])
    );
    let no_frame = agent.call(
        "evaluate",
        json!({ "session_id": id, "expression": "1", "frame_id": "nowhere" }),
    );
    assert!(tool_error(&no_frame).contains("`nowhere`"), "{no_frame}");

    // Tabs.
    let tab = tool(&mut agent, "page_open", id, json!({}));
    let tab = tab["page_id"].as_str().expect("a page id");
    tool(
        &mut agent,
        "navigate",
        id,
        json!({ "page_id": tab, "url": origin.url("/hello"), "wait_until": "domcontentloaded" }),
    );
    assert_eq!(
        tool(
            &mut agent,
            "evaluate",
            id,
            json!({ "page_id": tab, "expression": "document.title" })
        )["value"],
        "/hello"
    );
    assert_eq!(evaluated(&mut agent, id, "document.title"), "/nest");
    let pages = tool(&mut agent, "page_list", id, json!({}));
    let pages = pages["pages"].as_array().expect("pages");
    assert_eq!(pages.len(), 2, "{pages:?}");
    let main = pages
        .iter()
        .find(|page| page["main"] == true)
        .expect("a main page");
    assert!(main["url"].as_str().unwrap().ends_with("/nest"), "{main}");
    let main = main["page_id"].as_str().expect("a page id");
    let closed = agent.call("page_close", json!({ "session_id": id, "page_id": tab }));
    assert_eq!(tool_text(&closed), "Page closed.");
    let again = agent.call("page_close", json!({ "session_id": id, "page_id": tab }));
    assert!(tool_error(&again).contains(tab), "{again}");
    let the_first = agent.call("page_close", json!({ "session_id": id, "page_id": main }));
    assert!(
        tool_error(&the_first).contains("close the session instead"),
        "{the_first}"
    );

    // Cookies, those a script cannot see included.
    tool(
        &mut agent,
        "navigate",
        id,
        json!({ "url": origin.url("/login") }),
    );
    assert_eq!(evaluated(&mut agent, id, "document.cookie"), "visit=first");
    let cookies = tool(&mut agent, "cookies_get", id, json!({}))["cookies"].clone();
    let cookies_list = cookies.as_array().expect("cookies");
    assert_eq!(cookie(cookies_list, "sid")["httpOnly"], true);
    assert_eq!(cookie(cookies_list, "visit")["value"], "first");
    let cleared = agent.call("cookies_clear", json!({ "session_id": id }));
    assert_eq!(tool_text(&cleared), "Cookies removed.");
    assert_eq!(
        tool(&mut agent, "cookies_get", id, json!({}))["cookies"],
        json!([])
    );
    let half = agent.call(
        "cookies_set",
        json!({ "session_id": id, "cookies": [cookies[0], { "name": "lonely", "value": "1" }] }),
    );
    assert!(tool_error(&half).starts_with("cookie 1:"), "{half}");
    assert_eq!(
        tool(&mut agent, "cookies_get", id, json!({}))["cookies"],
        json!([])
    );
    let restored = agent.call(
        "cookies_set",
        json!({ "session_id": id, "cookies": cookies }),
    );
    assert_eq!(tool_text(&restored), "Cookies added.");
    tool(
        &mut agent,
        "navigate",
        id,
        json!({ "url": origin.url("/whoami") }),
    );
    let sent = evaluated(&mut agent, id, "document.body.innerText");
    let sent = sent.as_str().expect("text");
    assert!(
        sent.contains("sid=abc123") && sent.contains("visit=first"),
        "{sent}"
    );

    // A dialog is answered the way the session was opened, and listed.
    assert_eq!(evaluated(&mut agent, id, "confirm('Delete it?')"), false);
    let dialogs = tool(&mut agent, "dialog_list", id, json!({}));
    assert_eq!(
        answers(dialogs["dialogs"].as_array().expect("dialogs")),
        [("confirm", "Delete it?", false)]
    );

    // What goes wrong is told in words, and the session goes on.
    let refused = agent.call(
        "navigate",
        json!({ "session_id": id, "url": format!("http://{}/", dead_end()) }),
    );
    assert!(tool_error(&refused).contains("net::ERR_"), "{refused}");
    let late = agent.call(
        "navigate",
        json!({ "session_id": id, "url": origin.url("/slow?ms=5000"), "timeout_ms": 300 }),
    );
    assert!(
        tool_error(&late).contains("timed out after 300 ms"),
        "{late}"
    );
    let thrown = agent.call(
        "evaluate",
        json!({ "session_id": id, "expression": "(() => { throw new Error('boom') })()" }),
    );
    assert!(tool_error(&thrown).contains("boom"), "{thrown}");
    let nowhere = agent.call("session_open", json!({ "timezone": "Mars/Olympus_Mons" }));
    assert!(
        tool_error(&nowhere).contains("Mars/Olympus_Mons"),
        "{nowhere}"
    );
    assert_eq!(evaluated(&mut agent, id, "1 + 1"), 2);

    // Closed means gone, and says so.
    let closed = agent.call("session_close", json!({ "session_id": id }));
    assert_eq!(tool_text(&closed), "Session closed.");
    assert_eq!(tool_json(&agent.call("session_list", json!({}))), json!([]));
    let gone = agent.call("evaluate", json!({ "session_id": id, "expression": "1" }));
    assert_eq!(tool_error(&gone), format!("session {id} not found"));
    assert!(
        eventually(Duration::from_secs(10), || agent.profile_dirs().is_empty()),
        "{:?}",
        agent.profile_dirs()
    );

    // A session that is still open when the client goes away ends with it.
    tool_json(&agent.call("session_open", json!({})));
    assert_eq!(agent.profile_dirs().len(), 1);
    assert_eq!(agent.close(), Some(0), "{}", agent.log());
    assert!(
        agent.profile_dirs().is_empty(),
        "{:?}",
        agent.profile_dirs()
    );
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_tool_call_that_is_cancelled_gives_its_session_back() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let mut agent = Agent::with_browser(&[]);
    let opened = tool_json(&agent.call("session_open", json!({})));
    let id = opened["session_id"]
        .as_str()
        .expect("a session id")
        .to_string();
    let id = id.as_str();
    tool(
        &mut agent,
        "navigate",
        id,
        json!({ "url": origin.url("/hello") }),
    );

    // A page that takes a minute to answer. The call is on its way while others are
    // answered: the list shows its session busy.
    let slow = agent.send(
        "tools/call",
        with_mcp_meta(json!({
            "name": "navigate",
            "arguments": { "session_id": id, "url": origin.url("/slow?ms=60000"), "timeout_ms": 120_000 },
        })),
    );
    assert!(
        eventually(Duration::from_secs(10), || {
            tool_json(&agent.call("session_list", json!({})))[0]["busy"] == true
        }),
        "{}",
        agent.log()
    );

    let cancelled = Instant::now();
    agent.notify(
        "notifications/cancelled",
        json!({ "requestId": slow, "reason": "the user changed their mind" }),
    );
    // The session is free at once, on the page it was showing: the navigation was
    // given up, not left to finish.
    assert_eq!(evaluated(&mut agent, id, "document.title"), "/hello");
    assert!(
        cancelled.elapsed() < Duration::from_secs(10),
        "{:?}",
        cancelled.elapsed()
    );
    tool(
        &mut agent,
        "navigate",
        id,
        json!({ "url": origin.url("/form") }),
    );
    assert_eq!(evaluated(&mut agent, id, "document.title"), "/form");

    // And nothing was said about the call that was cancelled.
    assert_eq!(agent.next(Duration::from_millis(500)), None);

    // A call that is running when the client goes away does not keep the process.
    agent.send(
        "tools/call",
        with_mcp_meta(json!({
            "name": "navigate",
            "arguments": { "session_id": id, "url": origin.url("/slow?ms=60000"), "timeout_ms": 120_000 },
        })),
    );
    std::thread::sleep(Duration::from_millis(300));
    let closing = Instant::now();
    assert_eq!(agent.close(), Some(0), "{}", agent.log());
    assert!(
        closing.elapsed() < Duration::from_secs(15),
        "{:?}",
        closing.elapsed()
    );
    assert!(
        agent.profile_dirs().is_empty(),
        "{:?}",
        agent.profile_dirs()
    );
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn mcp_over_http_and_the_api_are_two_faces_of_the_same_sessions() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let server = Server::with_browser(&["--isolation", "shared"]);
    let call = |name: &str, session: &str, mut arguments: Value| {
        arguments["session_id"] = json!(session);
        tool_json(&server.mcp_call(name, arguments))
    };

    // Opened as a tool, there for the API.
    let opened = tool_json(&server.mcp_call("session_open", json!({ "seed": 11 })));
    let id = opened["session_id"].as_str().expect("a session id");
    assert_eq!(opened["isolation_mode"], "shared");
    assert_eq!(server.summary(id)["profile_seed"], 11);

    // What one face does, the other sees.
    assert_eq!(server.navigate(id, &origin.url("/hello")).status, 200);
    assert_eq!(
        call("evaluate", id, json!({ "expression": "document.title" }))["value"],
        "/hello"
    );
    call("navigate", id, json!({ "url": origin.url("/form") }));
    assert_eq!(server.eval(id, "document.title"), "/form");
    let tab = call("page_open", id, json!({}));
    let tab = tab["page_id"].as_str().expect("a page id");
    assert!(
        server
            .pages(id)
            .iter()
            .any(|page| page["page_id"] == tab && page["main"] == false)
    );

    // The picture a tool returns is the one the API serves.
    let shot = server.mcp_call("screenshot", json!({ "session_id": id }));
    let png = BASE64
        .decode(shot["content"][0]["data"].as_str().expect("image data"))
        .expect("Base64");
    let served = server.request("GET", &format!("/v1/sessions/{id}/screenshot"), None);
    assert_eq!(png_size(&png), png_size(&served.body));
    assert!(png_size(&png).is_some());

    // A client of an earlier protocol version is served the same sessions.
    let legacy = server.request_with(
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", "2025-11-25"),
        ],
        Some(
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "session_list" },
            })
            .to_string()
            .as_bytes(),
        ),
    );
    assert_eq!(legacy.status, 200, "{}", legacy.text());
    assert_eq!(tool_json(&legacy.json()["result"])[0]["session_id"], id);

    // A client that hangs up in the middle of a call has cancelled it.
    let slow = json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": with_mcp_meta(json!({
            "name": "navigate",
            "arguments": { "session_id": id, "url": origin.url("/slow?ms=60000"), "timeout_ms": 120_000 },
        })),
    })
    .to_string();
    let hung_up = http(
        server.addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", MCP_VERSION),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "navigate"),
        ],
        Some(slow.as_bytes()),
        Duration::from_millis(800),
    );
    assert!(hung_up.is_err(), "the page answered after all");
    assert!(
        eventually(Duration::from_secs(10), || server.summary(id)["busy"]
            == false),
        "{}",
        server.log()
    );
    assert_eq!(server.eval(id, "document.title"), "/form");

    // Closed as a tool, gone for the API.
    assert_eq!(
        tool_text(&server.mcp_call("session_close", json!({ "session_id": id }))),
        "Session closed."
    );
    assert_eq!(server.navigate(id, &origin.url("/hello")).status, 404);
    assert_eq!(
        server.request("GET", "/v1/sessions", None).json(),
        json!([])
    );
}

/// The files in the temporary directories the server made for its sessions.
fn session_files(server: &Server) -> Vec<String> {
    fn walk(dir: &std::path::Path, found: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.path().is_dir() {
                walk(&entry.path(), found);
            } else {
                found.push(entry.path().display().to_string());
            }
        }
    }
    let mut found = Vec::new();
    for entry in std::fs::read_dir(server.tmp.path()).unwrap().flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("guise-files-")
        {
            found.push(entry.path().display().to_string());
            walk(&entry.path(), &mut found);
        }
    }
    found
}

#[test]
#[ignore = "needs a Chromium"]
fn what_pages_download_is_kept_until_the_session_ends() {
    let _machine = alongside_others();
    let origin = Origin::start();
    // Two sessions in one browser, which tells about the downloads of both alike.
    let server = Server::with_browser(&["--isolation", "shared", "--max-session-files-mb", "1"]);
    let saving =
        json!({ "generate_options": { "seed": 1, "platform": "windows" }, "downloads": "save" });
    let (id, created) = server.open(saving);
    assert_eq!(created["downloads"], "save");
    let (other, created) = server.open(windows(1));
    assert_eq!(created["downloads"], "refuse");
    for session in [&id, &other] {
        assert_eq!(server.navigate(session, &origin.url("/depot")).status, 200);
    }
    assert_eq!(server.download(&id, "").json(), json!({ "downloads": [] }));
    let click = |session: &str, selector: &str| {
        server.on_element(session, json!({ "action": "click", "selector": selector }))
    };

    // Whatever a page does to start one: a link, a tab, a file made by a script, a frame
    // from another site, and the address itself.
    let annex = server
        .frames(&id, None)
        .iter()
        .find(|f| f["name"] == "annex")
        .unwrap()["frame_id"]
        .clone();
    click(&id, "#report");
    let first = server.download(&id, "/1?max_chars=100").json();
    assert_eq!(first["state"], "completed");
    assert_eq!(first["filename"], "résumé_.._x.csv");
    assert_eq!(first["url"], origin.url("/report"));
    assert_eq!(
        (&first["received_bytes"], &first["total_bytes"]),
        (&json!(5), &json!(5))
    );
    assert_eq!(
        (&first["text"], &first["truncated"]),
        (&json!("é,1\n"), &json!(false))
    );
    let path = PathBuf::from(first["path"].as_str().unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "é,1\n");
    let cut = server.download(&id, "/1?max_chars=1").json();
    assert_eq!(
        (&cut["text"], &cut["truncated"]),
        (&json!("é"), &json!(true))
    );

    let file = server.download(&id, "/1/file");
    assert_eq!((file.status, file.text()), (200, "é,1\n".to_string()));
    assert_eq!(file.headers["content-type"], "application/octet-stream");
    assert_eq!(
        file.headers["content-disposition"],
        "attachment; filename*=UTF-8''r%C3%A9sum%C3%A9%5F%2E%2E%5Fx%2Ecsv"
    );

    click(&id, "#tab");
    assert_eq!(
        server.download(&id, "/2").json()["filename"],
        "résumé_.._x.csv"
    );
    click(&id, "#made");
    let made = server.download(&id, "/3/file");
    assert_eq!(made.text(), "made here");
    server.on_element(
        &id,
        json!({ "action": "click", "selector": "#inner", "frame": annex }),
    );
    assert_eq!(
        server.download(&id, "/4").json()["url"],
        origin.url_on_localhost("/report")
    );
    let there = server.navigate(&id, &origin.url("/report"));
    assert_eq!(there.json()["outcome"], "download");
    assert_eq!(server.download(&id, "/5").json()["state"], "completed");

    // What takes more room than there is, is stopped, whether that is known or not.
    for (selector, seq) in [("#big", 6), ("#endless", 7)] {
        let started = Instant::now();
        click(&id, selector);
        let stopped = server.download(&id, &format!("/{seq}")).json();
        assert_eq!(stopped["state"], "too_large", "{stopped}");
        assert!(started.elapsed() < Duration::from_secs(10));
        let refused = server.download(&id, &format!("/{seq}/file"));
        assert_eq!(refused.status, 409);
        assert!(
            refused
                .error()
                .contains("more than the session has room for")
        );
    }
    // One that is running can be waited for in vain, and stopped.
    click(&id, "#endless");
    let waiting = server.download(&id, "/8?timeout_ms=100");
    assert_eq!(waiting.status, 504);
    assert!(
        waiting.error().contains("has not ended within 100 ms"),
        "{}",
        waiting.error()
    );
    let delete = |seq: u32| {
        server
            .request(
                "DELETE",
                &format!("/v1/sessions/{id}/downloads/{seq}"),
                None,
            )
            .status
    };
    assert_eq!((delete(8), delete(1), delete(99)), (204, 204, 404));
    assert_eq!(server.download(&id, "/8").json()["state"], "deleted");
    assert_eq!(server.download(&id, "/1").json()["state"], "deleted");
    assert_eq!(server.download(&id, "/1/file").status, 409);
    assert!(!path.exists());
    assert!(
        eventually(Duration::from_secs(5), || session_files(&server)
            .iter()
            .all(|f| !f.contains("crdownload"))),
        "{:?}",
        session_files(&server)
    );
    let never = server.download(&id, "/9?timeout_ms=100");
    assert_eq!(never.status, 504);
    assert!(never.error().contains("no download 9 has begun"));
    assert_eq!(server.download(&id, "/0").status, 404);

    // The other session has had none of these. What it wants is refused, and told.
    assert_eq!(
        server.download(&other, "").json(),
        json!({ "downloads": [] })
    );
    click(&other, "#report");
    let refused = server.download(&other, "/1").json();
    assert_eq!(
        (&refused["state"], refused.get("path")),
        (&json!("refused"), None)
    );
    let no_file = server.download(&other, "/1/file");
    assert_eq!(no_file.status, 409);
    assert!(no_file.error().contains("\"downloads\": \"save\""));
    assert_eq!(
        server.download(&id, "").json()["downloads"]
            .as_array()
            .unwrap()
            .len(),
        8
    );

    assert!(!session_files(&server).is_empty());
    server.close(&id);
    assert_eq!(session_files(&server), [""; 0]);
}

#[test]
#[ignore = "needs a Chromium"]
fn pages_are_given_files() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("cv")).unwrap();
    std::fs::write(root.path().join("cv/me.txt"), "from the root").unwrap();
    let server = Server::with_browser(&["--upload-root", root.path().to_str().unwrap()]);
    let (id, _) = server.open(windows(1));
    assert_eq!(server.navigate(&id, &origin.url("/depot")).status, 200);

    for (name, content) in [("a.txt", "one"), ("r%C3%A9sum%C3%A9%202.txt", "two")] {
        let handed = server.hand(&id, name, content.as_bytes());
        assert_eq!((handed.status, &handed.json()["size"]), (201, &json!(3)));
    }
    let listed = server.request("GET", &format!("/v1/sessions/{id}/files"), None);
    assert_eq!(listed.json()["files"][1]["name"], "résumé 2.txt");

    let give = |selector: &str, files: &[&str]| {
        server.element(
            &id,
            json!({ "action": "upload", "selector": selector, "files": files, "timeout_ms": 2000 }),
        )
    };
    let log = |frame: Option<&str>| -> Vec<String> {
        let log = server.eval_in(
            &id,
            None,
            frame,
            "document.documentElement.dataset.log || '[]'",
        );
        serde_json::from_str(log.as_str().unwrap()).unwrap()
    };
    let mut seen = 0;
    let mut told = |given: Response, expected: &[&str]| {
        assert_eq!(given.status, 200, "{}", given.text());
        assert!(eventually(Duration::from_secs(3), || log(None).len()
            >= seen + expected.len()));
        assert_eq!(log(None)[seen..], *expected);
        seen += expected.len();
    };

    // A field that can be clicked is; the page hears of the files as from a person, who
    // takes a moment to find one.
    server.eval(
        &id,
        "{ const field = document.getElementById('one'); let at; \
           field.addEventListener('click', () => at = performance.now(), { once: true }); \
           field.addEventListener('change', () => \
             document.documentElement.dataset.took = performance.now() - at, { once: true }); } 0",
    );
    let given = give("#one", &["a.txt"]);
    assert_eq!(given.json()["chosen"], json!(["a.txt"]));
    told(
        given,
        &[
            "one click true",
            "one input true a.txt",
            "one change true a.txt one",
        ],
    );
    let took = server.eval(&id, "Number(document.documentElement.dataset.took)");
    let took = took.as_f64().unwrap();
    assert!((700.0..5_000.0).contains(&took), "{took}");
    // A label or a button leads to a field that is hidden, or in no page at all. Nobody
    // has clicked a field that a script or a label clicked.
    told(
        give("#styled", &["a.txt", "résumé 2.txt"]),
        &[
            "many click true",
            "many input true a.txt,résumé 2.txt",
            "many change true a.txt,résumé 2.txt one,two",
        ],
    );
    told(
        give("#fresh", &["a.txt"]),
        &[
            "loose click false",
            "loose input true a.txt",
            "loose change true a.txt one",
        ],
    );
    told(
        give("#later", &["cv/me.txt"]),
        &[
            "loose click false",
            "loose input true me.txt",
            "loose change true me.txt from the root",
        ],
    );
    // Named itself, a hidden field is given them directly, and so is one that something
    // lies on, or that opens no chooser.
    told(
        give("#many", &["a.txt"]),
        &["many input true a.txt", "many change true a.txt one"],
    );
    told(
        give("#under", &["a.txt"]),
        &["under input true a.txt", "under change true a.txt one"],
    );
    told(
        give("#stubborn", &["a.txt"]),
        &[
            "stubborn click true",
            "stubborn input true a.txt",
            "stubborn change true a.txt one",
        ],
    );

    for (refused, status, why) in [
        (
            give("#one", &["a.txt", "résumé 2.txt"]),
            400,
            "takes one file, not 2",
        ),
        (
            give("#fresh", &["a.txt", "résumé 2.txt"]),
            400,
            "takes one file, not 2",
        ),
        (give("#one", &[]), 400, "was given no file"),
        (give("#folder", &["a.txt"]), 400, "a whole folder"),
        (give("#off", &["a.txt"]), 504, "it is disabled"),
        (give("#nothing", &["a.txt"]), 504, "opened no file chooser"),
        (give("#one", &["../secret"]), 400, "inside the upload root"),
        (
            give("#one", &["nowhere"]),
            400,
            "was handed no file `nowhere`",
        ),
        (
            server.element(
                &id,
                json!({ "action": "fill", "selector": "#one", "text": "x" }),
            ),
            400,
            "`upload`",
        ),
    ] {
        assert_eq!(refused.status, status, "{why}: {}", refused.text());
        assert!(refused.error().contains(why), "{why}: {}", refused.error());
    }

    // In a frame of another site, by its number.
    let numbers = server.snapshot(&id, None, "");
    let there = numbered(&numbers, "There");
    let given = server.element(
        &id,
        json!({ "action": "upload", "ref": there, "files": ["a.txt"] }),
    );
    assert_eq!(given.status, 200, "{}", given.text());
    let annex = server
        .frames(&id, None)
        .iter()
        .find(|f| f["name"] == "annex")
        .unwrap()["frame_id"]
        .clone();
    assert!(eventually(Duration::from_secs(3), || log(annex.as_str())
        .len()
        == 3));
    assert_eq!(log(annex.as_str())[2], "there change true a.txt one");

    // Choosers are the browser's again: without anyone to answer it, one is cancelled.
    // What a page then hears depends on the version: `cancel`, or that no file is left.
    server.on_element(&id, json!({ "action": "click", "selector": "#one" }));
    let cancelled =
        |noted: &String| noted.starts_with("one cancel true") || noted == "one change true";
    assert!(
        eventually(Duration::from_secs(3), || log(None).iter().any(cancelled)),
        "{:?}",
        log(None)
    );

    let removed = server.request("DELETE", &format!("/v1/sessions/{id}/files/a.txt"), None);
    assert_eq!(removed.status, 204);
    assert_eq!(give("#one", &["a.txt"]).status, 400);
    server.close(&id);
    assert_eq!(session_files(&server), [""; 0]);
    assert!(root.path().join("cv/me.txt").exists());
}

#[test]
#[ignore = "needs a Chromium"]
fn an_agent_downloads_a_file_and_hands_one_in() {
    let _machine = alongside_others();
    let origin = Origin::start();
    let mut agent = Agent::with_browser(&[]);
    let opened = tool_json(&agent.call("session_open", json!({ "seed": 1, "downloads": "save" })));
    assert_eq!(opened["downloads"], "save");
    let id = opened["session_id"].clone();
    agent.call(
        "navigate",
        json!({ "session_id": id, "url": origin.url("/depot") }),
    );
    agent.call("click", json!({ "session_id": id, "selector": "#report" }));
    let got = tool_json(&agent.call("download_get", json!({ "session_id": id, "seq": 1 })));
    assert_eq!(
        (&got["state"], &got["text"]),
        (&json!("completed"), &json!("é,1\n"))
    );
    let listed = tool_json(&agent.call("download_list", json!({ "session_id": id })));
    assert_eq!(listed["downloads"][0]["path"], got["path"]);

    agent.call(
        "file_put",
        json!({ "session_id": id, "name": "answer.txt", "text": "forty-two" }),
    );
    let given = agent.call(
        "upload_file",
        json!({ "session_id": id, "selector": "#styled", "files": ["answer.txt"] }),
    );
    assert_eq!(tool_json(&given)["chosen"], json!(["answer.txt"]));
    let read = agent.call(
        "evaluate",
        json!({ "session_id": id, "expression": "document.querySelector('#many').files[0].text()" }),
    );
    assert!(tool_text(&read).contains("forty-two"), "{read}");
    let path = PathBuf::from(got["path"].as_str().unwrap());
    assert!(path.exists());
    assert_eq!(agent.close(), Some(0));
    assert!(!path.exists());
}

/// Asks for something that takes as long as it is let, and tells how it ended and when.
fn in_the_background(
    server: &Server,
    method: &'static str,
    path: String,
    body: Option<Value>,
) -> std::thread::JoinHandle<(Response, Instant)> {
    let addr = server.addr;
    std::thread::spawn(move || {
        let body = body.map(|body| body.to_string().into_bytes());
        let headers = [("Content-Type", "application/json")];
        let within = Duration::from_secs(60);
        let answer = http(addr, method, &path, &headers, body.as_deref(), within);
        (answer.expect("an answer"), Instant::now())
    })
}

/// Begins to hand a session a file and stops half-way.
fn stalled_upload(server: &Server, session: &str) -> TcpStream {
    let mut stream = TcpStream::connect(server.addr).expect("connect");
    let head = format!(
        "PUT /v1/sessions/{session}/files/half HTTP/1.1\r\nHost: {}\r\n\
         Content-Length: 1000\r\n\r\nhalf",
        server.addr
    );
    stream.write_all(head.as_bytes()).expect("write");
    stream
}

/// The status a server has answered with on a connection, or answers with soon.
fn status_on(mut stream: TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let mut answer = Vec::new();
    // The connection may be reset after the answer: the rest of the file was not taken.
    let mut chunk = [0u8; 1024];
    while let Ok(read) = stream.read(&mut chunk) {
        if read == 0 {
            break;
        }
        answer.extend_from_slice(&chunk[..read]);
    }
    let answer = String::from_utf8_lossy(&answer);
    answer.split(' ').nth(1).unwrap_or("no answer").to_string()
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn stopping_does_not_wait_for_what_clients_wait_for() {
    let _machine = alongside_others();
    let mut server = Server::with_browser(&[]);
    let (id, _) = server.open(json!({ "downloads": "save" }));
    let path = format!("/v1/sessions/{id}/downloads/1?timeout_ms=60000");
    let waiting = in_the_background(&server, "GET", path, None);
    let upload = stalled_upload(&server, &id);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!waiting.is_finished());

    let started = Instant::now();
    assert_eq!(server.stop(), Some(0), "{}", server.log());
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(waiting.join().unwrap().0.status, 410);
    assert_eq!(status_on(upload), "410");
    let left: Vec<_> = std::fs::read_dir(server.tmp.path())
        .expect("the directory")
        .flatten()
        .map(|entry| entry.file_name().into_string().unwrap())
        .filter(|name| name.starts_with("guise-"))
        .collect();
    assert_eq!(left, [""; 0]);
}

/// How soon after a crash the requests that were waiting have to be answered.
#[cfg(unix)]
const SOON: Duration = Duration::from_secs(6);

#[cfg(unix)]
#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_browser_that_crashes_takes_only_its_own_sessions_with_it() {
    let _machine = alongside_others();
    for isolation in ["dedicated", "shared"] {
        // One browser at a time: a new session can only open if the lost one is let go of.
        let server = Server::with_browser(&["--isolation", isolation, "--max-browsers", "1"]);
        let (id, _) = server.open(json!({ "downloads": "save" }));
        let forever = json!({ "expression": "new Promise(() => {})" });
        let eval = format!("/v1/sessions/{id}/eval");
        let running = in_the_background(&server, "POST", eval.clone(), Some(forever));
        let path = format!("/v1/sessions/{id}/downloads/1?timeout_ms=60000");
        let waiting = in_the_background(&server, "GET", path, None);
        let upload = stalled_upload(&server, &id);
        std::thread::sleep(Duration::from_millis(500));
        assert!(!running.is_finished() && !waiting.is_finished());

        let browsers = server.browsers();
        assert_eq!(browsers.len(), 1, "{isolation}");
        let crashed = Instant::now();
        kill_at_once(browsers[0]);

        let (answer, at) = running.join().unwrap();
        assert_eq!(answer.status, 410, "{isolation}: {}", answer.text());
        assert!(answer.error().contains("is gone"), "{}", answer.error());
        assert!(at - crashed < SOON, "{isolation}: {:?}", at - crashed);
        let (answer, at) = waiting.join().unwrap();
        assert_eq!(answer.status, 410, "{isolation}: {}", answer.text());
        assert!(at - crashed < SOON, "{isolation}: {:?}", at - crashed);
        assert_eq!(status_on(upload), "410", "{isolation}");

        let after = server.request("POST", &eval, Some(&json!({ "expression": "1" })));
        assert_eq!(after.status, 404, "{isolation}: {}", after.text());
        let listed = server.request("GET", "/v1/sessions", None).json();
        assert_eq!(listed, json!([]), "{isolation}");
        let health = server.request("GET", "/health", None).json();
        assert_eq!(health["pool"]["active_browsers"], 0, "{isolation}");
        assert_eq!(health["pool"]["active_contexts"], 0, "{isolation}");

        // Its place is free. This one is lost while nobody asks the browser anything;
        // someone waits for a download, and that needs no browser to answer.
        let (next, _) = server.open(json!({ "downloads": "save" }));
        assert_eq!(server.eval(&next, "6 * 7"), 42);
        let path = format!("/v1/sessions/{next}/downloads/1?timeout_ms=60000");
        let waiting = in_the_background(&server, "GET", path, None);
        std::thread::sleep(Duration::from_millis(300));
        let crashed = Instant::now();
        kill_at_once(server.browsers()[0]);
        assert!(
            eventually(SOON, || {
                server.request("GET", "/v1/sessions", None).json() == json!([])
            }),
            "{isolation}"
        );
        assert!(
            eventually(SOON, || server.profile_dirs().is_empty()),
            "{isolation}: {:?}",
            server.profile_dirs()
        );
        let (answer, at) = waiting.join().unwrap();
        assert_eq!(answer.status, 410, "{isolation}: {}", answer.text());
        assert!(at - crashed < SOON, "{isolation}: {:?}", at - crashed);
    }
}

/// What of a page's identity it is told one page at a time.
const TOLD: &str = "[Intl.DateTimeFormat().resolvedOptions().timeZone, \
                     new Intl.NumberFormat().format(1234.5), navigator.userAgent, \
                     navigator.hardwareConcurrency, screen.width, devicePixelRatio]";

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_page_that_crashes_says_so_and_can_be_loaded_again() {
    let _machine = alongside_others();
    let origin = Origin::start();
    for isolation in ["dedicated", "shared"] {
        // For the address that crashes a page, which is one of the browser's own.
        let server = Server::with_browser(&["--isolation", isolation, "--allow-local-urls"]);
        let (id, _) = server.open(json!({
            "generate_options": {
                "seed": 3, "platform": "windows", "locale": "de-DE", "timezone": "Asia/Tokyo"
            }
        }));
        assert_eq!(server.navigate(&id, &origin.url("/hello")).status, 200);
        let who = server.eval(&id, TOLD);
        assert_eq!(who[0], "Asia/Tokyo");

        let pages = format!("/v1/sessions/{id}/pages");
        let opened = server.request("POST", &pages, Some(&json!({})));
        assert_eq!(opened.status, 201, "{}", opened.text());
        let other = opened.json()["page_id"].as_str().unwrap().to_string();

        // Whatever the page is asked for from then on fails at once and says why.
        let says_so = |what: &str, asked: &dyn Fn() -> Response| {
            let started = Instant::now();
            let answer = asked();
            assert_eq!(answer.status, 502, "{isolation}, {what}: {}", answer.text());
            let why = answer.error();
            assert!(why.contains("the page has crashed"), "{what}: {why}");
            assert!(started.elapsed() < SOON_ENOUGH, "{isolation}, {what}");
        };
        let ask = |operation: &str, body: Value| {
            server.request("POST", &Server::on_page(&id, None, operation), Some(&body))
        };
        // The browser is done with this address once it has told the page to end, which may
        // take the page a moment. (Not `chrome://crash`: on GitHub's Linux machines the
        // browser had not noticed that one after 20 seconds, probably because a copy of
        // what crashed is written first.)
        let crash = || {
            assert_eq!(server.navigate(&id, "chrome://kill").status, 502);
            assert!(
                eventually(Duration::from_secs(20), || {
                    let asked = ask("eval", json!({ "expression": "1" }));
                    asked.error().contains("the page has crashed")
                }),
                "{isolation}: {}",
                server.log()
            );
        };
        crash();
        says_so("eval", &|| ask("eval", json!({ "expression": "1" })));
        says_so("click", &|| {
            ask("element", json!({ "action": "click", "selector": "h1" }))
        });
        says_so("key", &|| {
            ask("keyboard", json!({ "action": "press", "key": "Enter" }))
        });
        for operation in ["screenshot", "snapshot", "content"] {
            let path = Server::on_page(&id, None, operation);
            says_so(operation, &|| server.request("GET", &path, None));
        }

        // The rest of the session is as it was, and a page that is loaded again is who
        // it was before.
        assert_eq!(server.pages(&id).len(), 2);
        assert_eq!(server.eval_in(&id, Some(&other), None, "6 * 7"), 42);
        let again = server.go(&id, "reload");
        assert_eq!(again.status, 200, "{isolation}: {}", again.text());
        assert_eq!(server.eval(&id, "document.title"), "/hello");
        assert_eq!(server.eval(&id, TOLD), who, "{isolation}");

        // By its address as well.
        crash();
        assert_eq!(server.navigate(&id, &origin.url("/form")).status, 200);
        assert_eq!(server.eval(&id, "document.title"), "/form");
        assert_eq!(server.eval(&id, TOLD), who, "{isolation}");

        // And by going back.
        crash();
        assert_eq!(server.go(&id, "back").status, 200, "{isolation}");
        assert_eq!(server.eval(&id, "document.title"), "/hello");
        assert_eq!(server.eval(&id, TOLD), who, "{isolation}");

        // What the page was busy with when it crashed is not waited for either.
        #[cfg(unix)]
        for operation in ["eval", "reload", "navigate"] {
            assert_eq!(server.navigate(&id, &origin.url("/hello")).status, 200);
            let body = match operation {
                "eval" => json!({ "expression": "new Promise(() => {})" }),
                "navigate" => json!({ "url": origin.url("/slow?ms=20000") }),
                _ => {
                    server.eval(&id, "history.replaceState(0, '', '/slow?ms=20000'); 0");
                    json!({})
                }
            };
            let path = Server::on_page(&id, None, operation);
            let running = in_the_background(&server, "POST", path, Some(body));
            std::thread::sleep(Duration::from_millis(700));
            assert!(!running.is_finished(), "{isolation}, {operation}");
            let crashed = Instant::now();
            for renderer in server.renderers() {
                kill_at_once(renderer);
            }
            let (answer, at) = running.join().unwrap();
            says_so(operation, &|| Response {
                status: answer.status,
                headers: answer.headers.clone(),
                body: answer.body.clone(),
            });
            assert!(at - crashed < SOON_ENOUGH, "{isolation}, {operation}");
        }
        assert_eq!(server.navigate(&id, &origin.url("/hello")).status, 200);
        assert_eq!(server.eval(&id, TOLD), who, "{isolation}");
    }
}

/// Well below the time a command is given that nobody answers.
const SOON_ENOUGH: Duration = Duration::from_secs(5);
