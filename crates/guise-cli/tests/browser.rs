//! End-to-end tests that drive a real browser through the HTTP API.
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

use std::time::{Duration, Instant};

use common::{FakeProxy, Origin, Server, dead_end, eventually, png_size};
use serde_json::{Value, json};

fn windows(seed: u32) -> Value {
    json!({ "generate_options": { "seed": seed, "platform": "windows" } })
}

fn patched(created: &Value) -> bool {
    created["browser_kind"] == "fingerprint_chromium"
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_session_navigates_evaluates_captures_and_closes() {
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
        assert_eq!(
            panel, 2_073_600,
            "{platform}: {}",
            created["profile"]["screen"]
        );
        assert_eq!(server.close(&id).status, 204);
    }
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn shared_sessions_keep_their_own_storage_and_display() {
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
    assert_eq!(
        place_seen_by_the_page(&server, &direct),
        json!({
            "zone": "Asia/Tokyo", "locale": "ja-JP", "language": "ja-JP",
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
            "zone": "Europe/Berlin", "locale": "de-DE", "language": "de-DE",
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
    assert_eq!(names, ["lasting"]);
    assert_eq!(sent_cookies(&server, &origin, &again), "lasting=1");
    assert_eq!(server.close(&again).status, 204);
    // A persistent profile is never deleted by the server.
    assert!(root.path().join("team/account-1").is_dir());
}

#[test]
#[ignore = "needs a browser: cargo test -p guise-cli --test browser -- --ignored"]
fn a_proxy_gets_decoded_credentials_and_failures_are_explained() {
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
fn a_full_pool_turns_requests_away_and_shutdown_leaves_nothing_behind() {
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
