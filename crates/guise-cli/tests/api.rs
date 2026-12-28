//! The command line and the parts of the HTTP API that need no browser. These run with a
//! plain `cargo test`.

mod common;

use std::io::Write as _;
use std::net::TcpStream;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{
    Agent, GUISE, MCP_VERSION, Origin, Server, dead_end, http, tool_error, tool_json, with_mcp_meta,
};
#[cfg(unix)]
use common::{StandIn, is_running};
use serde_json::{Value, json};

fn guise(args: &[&str]) -> (Option<i32>, String, String) {
    let output = Command::new(GUISE)
        .args(args)
        .env_remove("GUISE_BROWSER_PATH")
        .env_remove("GUISE_API_TOKEN")
        .env_remove("GUISE_PROXY_CA_FILE")
        .env_remove("GUISE_EXIT_LOOKUP_URL")
        .output()
        .expect("run guise");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn profile_command_prints_the_same_device_for_the_same_seed() {
    let print = || -> Value {
        let (code, stdout, stderr) = guise(&[
            "profile",
            "--seed",
            "1000",
            "--platform",
            "windows",
            "--show-args",
        ]);
        assert_eq!(code, Some(0), "{stderr}");
        serde_json::from_str(&stdout).expect("JSON on stdout")
    };
    let (mut first, mut second) = (print(), print());
    assert_eq!(first["profile"]["seed"], 1000);
    assert_eq!(first["profile"]["platform"], "windows");
    assert_eq!(first["coherence_issues"], json!([]));
    let args: Vec<&str> = first["chromium_args"]
        .as_array()
        .expect("chromium_args")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(args.contains(&"--fingerprint=1000"), "{args:?}");
    assert!(args.contains(&"--fingerprint-platform=windows"), "{args:?}");

    // Only the profile's id is drawn anew.
    for printed in [&mut first, &mut second] {
        printed["profile"]["id"] = Value::Null;
    }
    assert_eq!(first["profile"], second["profile"]);
}

#[test]
fn profile_command_shows_how_this_machine_tells_a_browser_its_language() {
    let (code, stdout, stderr) = guise(&[
        "profile",
        "--seed",
        "7",
        "--platform",
        "windows",
        "--locale",
        "de-DE",
        "--show-args",
    ]);
    assert_eq!(code, Some(0), "{stderr}");
    let printed: Value = serde_json::from_str(&stdout).expect("JSON on stdout");
    let args: Vec<&str> = printed["chromium_args"]
        .as_array()
        .expect("chromium_args")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(args.contains(&"--lang=de-DE"), "{args:?}");
    assert!(
        args.contains(&"--accept-lang=de-DE,de,en-US,en"),
        "{args:?}"
    );
    // Nothing is opened that nobody asked for. (On macOS no page can be named.)
    let empty = args.contains(&"about:blank");
    assert_eq!(empty, !cfg!(target_os = "macos"), "{args:?}");
    // macOS has the list of preferred languages for it, Linux the environment.
    let listed = args
        .windows(2)
        .any(|pair| pair == ["-AppleLanguages", "<array><string>de-DE</string></array>"]);
    assert_eq!(listed, cfg!(target_os = "macos"), "{args:?}");
    // Both have the environment for the time zone, which here is the one a profile
    // has when nothing names another.
    let environment = &printed["chromium_env"];
    if cfg!(target_os = "linux") {
        assert_eq!(
            *environment,
            json!({ "LANGUAGE": "de_DE", "LC_ALL": "C.UTF-8", "TZ": "America/New_York" })
        );
    } else if cfg!(target_os = "macos") {
        assert_eq!(*environment, json!({ "TZ": "America/New_York" }));
    } else {
        assert_eq!(*environment, Value::Null);
    }
}

#[test]
fn doctor_reports_an_unusable_browser_path() {
    let (code, stdout, _) = guise(&["doctor", "--browser-path", "/nonexistent/browser"]);
    assert_eq!(code, Some(0));
    let report: Value = serde_json::from_str(&stdout).expect("JSON on stdout");
    assert_eq!(report["ready"], false);
    assert_eq!(report["browser"], Value::Null);
    let hint = report["hint"].as_str().unwrap_or_default();
    assert!(hint.contains("does not exist"), "{hint}");
}

#[test]
fn serve_refuses_to_start_with_an_unusable_browser_path() {
    let (code, _, stderr) = guise(&[
        "serve",
        "--bind",
        "127.0.0.1:0",
        "--browser-path",
        "/nonexistent/browser",
    ]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("does not exist"), "{stderr}");
    assert!(stderr.contains("no other browser is tried"), "{stderr}");
}

#[test]
fn serve_refuses_a_kind_of_resource_it_does_not_know() {
    let (code, _, stderr) = guise(&[
        "serve",
        "--bind",
        "127.0.0.1:0",
        "--browser-path",
        GUISE,
        "--block-resource-types",
        "image,fonts",
    ]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("unknown resource type `fonts`"), "{stderr}");
    assert!(stderr.contains("font,"), "{stderr}");
}

#[test]
fn serve_refuses_a_public_address_without_a_token() {
    let (code, _, stderr) = guise(&["serve", "--bind", "0.0.0.0:0", "--browser-path", GUISE]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("without authentication"), "{stderr}");
}

#[test]
fn health_is_open_and_reports_the_pool() {
    let server = Server::without_browser(&["--max-browsers", "3", "--isolation", "shared"]);
    let health = server.request("GET", "/health", None);
    assert_eq!(health.status, 200);
    let body = health.json();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["pool"]["max_browsers"], 3);
    assert_eq!(body["pool"]["isolation_mode"], "shared");
    assert_eq!(body["pool"]["active_browsers"], 0);
}

#[test]
fn a_token_is_required_once_one_is_set() {
    let server = Server::without_browser(&["--api-token", "s3cret"]);
    let call = |authorization: Option<&str>| {
        let headers: Vec<(&str, &str)> = authorization
            .map(|value| ("Authorization", value))
            .into_iter()
            .collect();
        http(
            server.addr,
            "GET",
            "/v1/sessions",
            &headers,
            None,
            Duration::from_secs(10),
        )
        .expect("answer")
    };
    assert_eq!(call(None).status, 401);
    assert_eq!(call(Some("Bearer wrong")).status, 401);
    assert_eq!(call(Some("s3cret")).status, 401);
    let listed = call(Some("Bearer s3cret"));
    assert_eq!(listed.status, 200);
    assert_eq!(listed.json(), json!([]));

    // The health check stays open, for load balancers and supervisors.
    let health = http(
        server.addr,
        "GET",
        "/health",
        &[],
        None,
        Duration::from_secs(10),
    )
    .expect("answer");
    assert_eq!(health.status, 200);
}

#[test]
fn without_a_token_a_foreign_host_header_is_refused() {
    // A web page in the user's own browser can reach 127.0.0.1 under a name it controls
    // (DNS rebinding); the Host header is what tells such a request apart.
    let server = Server::without_browser(&[]);
    let call = |host: &str| {
        http(
            server.addr,
            "GET",
            "/v1/sessions",
            &[("Host", host)],
            None,
            Duration::from_secs(10),
        )
        .expect("answer")
        .status
    };
    assert_eq!(call(&server.addr.to_string()), 200);
    assert_eq!(call(&format!("localhost:{}", server.addr.port())), 200);
    assert_eq!(call("evil.example"), 403);
    assert_eq!(call(&format!("evil.example:{}", server.addr.port())), 403);
}

#[test]
fn generate_endpoint_is_deterministic_and_flags_implausible_seeds() {
    let server = Server::without_browser(&[]);
    let generate = |body: Value| {
        let response = server.request("POST", "/v1/profiles/generate", Some(&body));
        assert_eq!(response.status, 200, "{}", response.text());
        response.json()
    };

    let mut first = generate(json!({ "seed": 7, "platform": "macos" }));
    let mut second = generate(json!({ "seed": 7, "platform": "macos" }));
    assert_eq!(first["coherence_issues"], json!([]));
    for generated in [&mut first, &mut second] {
        generated["profile"]["id"] = Value::Null;
    }
    assert_eq!(first["profile"], second["profile"]);

    // Seed 6 makes the browser report an Apple M4 with 8 GB, which no Mac has.
    let odd = generate(json!({ "seed": 6, "platform": "macos" }));
    let codes: Vec<&str> = odd["coherence_issues"]
        .as_array()
        .expect("issues")
        .iter()
        .filter_map(|issue| issue["code"].as_str())
        .collect();
    assert_eq!(codes, ["seed_gpu_memory_mismatch"]);

    // A seed the server draws itself is never one of those.
    for _ in 0..20 {
        let drawn = generate(json!({ "platform": "macos" }));
        assert_eq!(
            drawn["coherence_issues"],
            json!([]),
            "{}",
            drawn["profile"]["seed"]
        );
    }
}

#[test]
fn a_position_is_part_of_the_profile_and_has_to_be_one() {
    let server = Server::without_browser(&[]);
    let asked = |latitude: f64| {
        json!({
            "seed": 1,
            "platform": "windows",
            "geolocation": { "latitude": latitude, "longitude": 13.405, "accuracy": 40.5 }
        })
    };
    let generate = |body: &Value| {
        let response = server.request("POST", "/v1/profiles/generate", Some(body));
        assert_eq!(response.status, 200, "{}", response.text());
        response.json()
    };

    let berlin = generate(&asked(52.52));
    assert_eq!(berlin["coherence_issues"], json!([]));
    assert_eq!(
        berlin["profile"]["locale_tz"]["geolocation"],
        asked(52.52)["geolocation"]
    );
    let nowhere = generate(&json!({ "seed": 1, "platform": "windows" }));
    assert_eq!(nowhere["profile"]["locale_tz"]["geolocation"], Value::Null);

    // One that is not on Earth is turned away before a browser is looked for, whether
    // it is asked for or comes in a finished profile.
    let off = generate(&asked(152.52));
    assert_eq!(off["coherence_issues"][0]["code"], "invalid_geolocation");
    for body in [
        json!({ "generate_options": asked(152.52) }),
        json!({ "profile": off["profile"] }),
    ] {
        let refused = server.request("POST", "/v1/sessions", Some(&body));
        assert_eq!(refused.status, 400, "{}", refused.text());
        assert!(
            refused.error().contains("geolocation 152.52, 13.405"),
            "{}",
            refused.error()
        );
    }
}

#[test]
fn a_display_limit_is_kept_or_refused() {
    let server = Server::without_browser(&[]);
    let generate = |body: Value| server.request("POST", "/v1/profiles/generate", Some(&body));

    for platform in ["windows", "macos", "linux"] {
        for seed in 1..=40 {
            let response = generate(json!({
                "seed": seed,
                "platform": platform,
                "max_display_pixels": 2_073_600
            }));
            assert_eq!(response.status, 200, "{}", response.text());
            let screen = &response.json()["profile"]["screen"];
            let scale = screen["device_scale_factor"].as_f64().expect("scale");
            let side = |name: &str| (screen[name].as_f64().expect(name) * scale).round();
            assert!(
                side("width") * side("height") <= 2_073_600.0,
                "{platform} seed {seed}: {screen}"
            );
        }
    }

    // Lower than any device can go: said so, instead of quietly generating something else.
    let too_low = json!({ "seed": 1, "max_display_pixels": 1000 });
    let refused = generate(too_low.clone());
    assert_eq!(refused.status, 400);
    assert!(
        refused.error().contains("max_display_pixels"),
        "{}",
        refused.error()
    );
    let refused = server.request(
        "POST",
        "/v1/sessions",
        Some(&json!({ "generate_options": too_low })),
    );
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert!(
        refused.error().contains("max_display_pixels"),
        "{}",
        refused.error()
    );

    let (code, _, stderr) = guise(&["profile", "--max-display-pixels", "1000"]);
    assert_eq!(code, Some(2));
    assert!(stderr.contains("max_display_pixels"), "{stderr}");
    let (code, stdout, _) = guise(&[
        "profile",
        "--seed",
        "1",
        "--platform",
        "linux",
        "--max-display-pixels",
        "2073600",
    ]);
    assert_eq!(code, Some(0));
    let printed: Value = serde_json::from_str(&stdout).expect("profile JSON");
    assert_eq!(printed["profile"]["screen"]["device_scale_factor"], 1.0);
}

#[test]
fn bad_session_requests_are_answered_without_starting_a_browser() {
    let server = Server::without_browser(&[]);
    let create = |body: Value| server.request("POST", "/v1/sessions", Some(&body));

    // No --profile-root: persistent profiles are off.
    let refused = create(json!({ "profile_dir": "account-1" }));
    assert_eq!(refused.status, 400);
    assert!(
        refused.error().contains("--profile-root"),
        "{}",
        refused.error()
    );

    let refused = create(json!({ "proxy": "ftp://proxy.example:21" }));
    assert_eq!(refused.status, 400);
    assert!(
        refused.error().contains("unsupported proxy scheme"),
        "{}",
        refused.error()
    );

    // A proxy URL with credentials is not echoed back.
    let refused = create(json!({ "proxy": "http://user:hunter2@[bad" }));
    assert_eq!(refused.status, 400);
    assert!(!refused.error().contains("hunter2"), "{}", refused.error());

    // Not one of the two ways to answer a dialog.
    assert_eq!(create(json!({ "dialogs": "ignore" })).status, 422);

    let unknown = "00000000-0000-0000-0000-000000000000";
    let dialogs = server.request("GET", &format!("/v1/sessions/{unknown}/dialogs"), None);
    assert_eq!(dialogs.status, 404);
    assert_eq!(server.close(unknown).status, 404);
    assert_eq!(server.navigate(unknown, "https://example.com/").status, 404);

    // A kind of resource there is no such thing as, and the one that is the page itself.
    for kind in ["images", "document"] {
        let refused = create(json!({ "blocked_resource_types": [kind] }));
        assert_eq!(refused.status, 422, "{kind}: {}", refused.text());
        assert!(refused.text().contains("stylesheet"), "{}", refused.text());
    }

    // The pages and frames of a session that is not there, however they are asked for.
    let page = "0123456789ABCDEF0123456789ABCDEF";
    let one = json!({ "expression": "1" });
    for (method, path, body) in [
        ("GET", "pages".to_string(), None),
        ("POST", "pages".to_string(), None),
        ("DELETE", format!("pages/{page}"), None),
        ("GET", "frames".to_string(), None),
        ("GET", format!("pages/{page}/frames"), None),
        ("GET", format!("pages/{page}/screenshot"), None),
        ("POST", "eval".to_string(), Some(&one)),
        ("POST", format!("pages/{page}/eval"), Some(&one)),
    ] {
        let absent = server.request(method, &format!("/v1/sessions/{unknown}/{path}"), body);
        assert_eq!(absent.status, 404, "{method} {path}: {}", absent.text());
        assert!(absent.error().contains("not found"), "{}", absent.error());
        // And of what is not a session at all.
        let wrong = server.request(method, &format!("/v1/sessions/nobody/{path}"), body);
        assert_eq!(wrong.status, 400, "{method} {path}: {}", wrong.text());
    }
    // There is nothing to do to a page but what there is to do to a session.
    let nothing = server.request(
        "POST",
        &format!("/v1/sessions/{unknown}/pages/{page}/close"),
        None,
    );
    assert_eq!(nothing.status, 404);

    let cookies = format!("/v1/sessions/{unknown}/cookies");
    assert_eq!(server.request("GET", &cookies, None).status, 404);
    assert_eq!(server.request("DELETE", &cookies, None).status, 404);
    let one = json!({ "cookies": [{ "name": "a", "value": "b", "domain": "example.com" }] });
    assert_eq!(server.request("POST", &cookies, Some(&one)).status, 404);
    // What is wrong with a cookie is said before the session is looked for.
    for (wrong, why) in [
        (json!("a=b"), "not an object"),
        (json!({ "name": "a", "domain": "example.com" }), "`value`"),
        (
            json!({ "name": "a", "value": 1, "url": "https://example.com/" }),
            "`value`",
        ),
        (json!({ "name": "a", "value": "b" }), "`domain` or a `url`"),
        (
            json!({ "name": "a", "value": "b", "domain": "example.com", "sameSite": "None" }),
            "`secure: true`",
        ),
    ] {
        let body = json!({ "cookies": [one["cookies"][0], wrong] });
        let refused = server.request("POST", &cookies, Some(&body));
        assert_eq!(refused.status, 400, "{}", refused.text());
        assert!(refused.error().contains("cookie 1"), "{}", refused.error());
        assert!(refused.error().contains(why), "{}", refused.error());
    }

    let health = server.request("GET", "/health", None).json();
    assert_eq!(health["pool"]["active_browsers"], 0);
    assert_eq!(health["pool"]["total_sessions_created"], 0);
}

#[test]
fn a_session_is_not_started_when_its_exit_cannot_be_found_out() {
    let origin = Origin::start();
    let create = |server: &Server, body: Value| {
        let refused = server.request("POST", "/v1/sessions", Some(&body));
        assert_eq!(refused.status, 502, "{}", refused.text());
        let health = server.request("GET", "/health", None).json();
        assert_eq!(health["pool"]["active_browsers"], 0);
        refused.error()
    };

    // A service that hangs up, and one behind a proxy that does. The key in the
    // service's URL is nobody's business.
    let silent = format!("http://{}/where?key=hunter2", dead_end());
    let server = Server::without_browser(&["--exit-lookup-url", &silent]);
    let error = create(&server, json!({}));
    assert!(error.contains("could not ask http://127.0.0.1"), "{error}");
    assert!(error.contains("`timezone` and `locale`"), "{error}");
    assert!(!error.contains("hunter2"), "{error}");
    let broken = format!("http://{}", dead_end());
    let error = create(&server, json!({ "proxy": broken }));
    assert!(error.contains("upstream proxy"), "{error}");
    assert!(!error.contains("hunter2"), "{error}");

    // One that answers, but not with what was asked.
    let unsure = Server::without_browser(&["--exit-lookup-url", &origin.url("/where-unsure")]);
    let error = create(&unsure, json!({}));
    assert!(error.contains("named no time zone"), "{error}");
    let error = create(
        &unsure,
        json!({ "generate_options": { "timezone": "Asia/Tokyo" } }),
    );
    assert!(error.contains("named no country"), "{error}");
    let page = Server::without_browser(&["--exit-lookup-url", &origin.url("/a-page")]);
    let error = create(&page, json!({}));
    assert!(error.contains("not JSON"), "{error}");

    // With both given there is nothing to look up, and the request gets as far as the
    // browser, which here is none.
    let both = json!({ "generate_options": { "timezone": "Asia/Tokyo", "locale": "ja-JP" } });
    let past = server.request("POST", "/v1/sessions", Some(&both));
    assert_ne!(past.status, 502, "{}", past.text());
}

#[test]
fn serve_refuses_a_file_of_proxy_authorities_it_cannot_use() {
    let dir = tempfile::tempdir().expect("temp dir");
    let key_only = dir.path().join("key.pem");
    std::fs::write(
        &key_only,
        "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
    )
    .expect("write");
    let missing = dir.path().join("missing.pem");
    // Every system has its own words for it.
    let not_there = std::fs::read(&missing).expect_err("no file").to_string();
    for (file, why) in [
        (&missing, not_there.as_str()),
        (&key_only, "holds no certificate"),
    ] {
        let file = file.to_str().expect("a path in UTF-8");
        let (code, _, stderr) = guise(&[
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--browser-path",
            GUISE,
            "--proxy-ca-file",
            file,
        ]);
        assert_eq!(code, Some(2), "{stderr}");
        assert!(
            stderr.contains(&format!("--proxy-ca-file {file} cannot be used")),
            "{stderr}"
        );
        assert!(stderr.contains(why), "{stderr}");
    }

    // A variable that is set to nothing names no file. (`mcp` ends at once here: there
    // is nobody on its standard input.)
    let output = Command::new(GUISE)
        .args(["mcp", "--browser-path", GUISE])
        .env("GUISE_PROXY_CA_FILE", "")
        .env_remove("GUISE_EXIT_LOOKUP_URL")
        .output()
        .expect("run guise");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("proxy-ca-file"), "{stderr}");
}

#[test]
fn serve_refuses_a_lookup_service_it_cannot_ask() {
    for (url, why) in [
        ("geo.example/json", "not a URL"),
        ("ftp://geo.example/json", "neither http:// nor https://"),
    ] {
        let (code, _, stderr) = guise(&[
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--browser-path",
            GUISE,
            "--exit-lookup-url",
            url,
        ]);
        assert_eq!(code, Some(2), "{stderr}");
        assert!(
            stderr.contains("--exit-lookup-url cannot be used"),
            "{stderr}"
        );
        assert!(stderr.contains(why), "{stderr}");
    }
}

#[test]
fn profile_root_confines_persistent_profiles() {
    let root = tempfile::tempdir().unwrap();
    let server = Server::without_browser(&["--profile-root", root.path().to_str().unwrap()]);
    for escape in ["../outside", "/etc", "a/../../outside"] {
        let refused = server.request(
            "POST",
            "/v1/sessions",
            Some(&json!({ "profile_dir": escape })),
        );
        assert_eq!(refused.status, 400, "{escape}: {}", refused.text());
    }
    assert!(!root.path().parent().unwrap().join("outside").exists());
}

#[test]
fn server_exits_cleanly_on_interrupt() {
    let mut server = Server::without_browser(&[]);
    assert_eq!(server.stop(), Some(0), "{}", server.log());
}

#[test]
fn a_client_that_does_not_finish_its_request_does_not_keep_the_server() {
    let mut server = Server::without_browser(&[]);
    let mut stalled = TcpStream::connect(server.addr).expect("connect");
    let head = format!(
        "POST /v1/sessions HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
         Content-Length: 100\r\n\r\n{{",
        server.addr
    );
    stalled.write_all(head.as_bytes()).expect("write");
    std::thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    assert_eq!(server.stop(), Some(0));
    assert!(started.elapsed() < Duration::from_secs(8));
}

#[cfg(unix)]
#[test]
fn stopping_the_server_does_not_wait_for_a_browser_that_is_starting() {
    let stand_in = StandIn::new();
    let mut server = stand_in.serve();
    let addr = server.addr;
    let opening = std::thread::spawn(move || {
        let headers = [("Content-Type", "application/json")];
        let path = "/v1/sessions";
        http(
            addr,
            "POST",
            path,
            &headers,
            Some(b"{}"),
            Duration::from_secs(60),
        )
    });
    let browser = StandIn::pid(server.tmp.path());
    let started = Instant::now();
    assert_eq!(server.stop(), Some(0));
    assert!(started.elapsed() < Duration::from_secs(8));
    assert!(!is_running(browser));
    assert!(
        server.profile_dirs().is_empty(),
        "{:?}",
        server.profile_dirs()
    );
    let answer = opening.join().unwrap().expect("an answer");
    assert_eq!(answer.status, 503, "{}", answer.text());
}

#[cfg(unix)]
#[test]
fn mcp_leaves_no_browser_behind_that_was_still_starting() {
    std::thread::scope(|tests| {
        for signalled in [false, true] {
            tests.spawn(move || {
                let stand_in = StandIn::new();
                let mut agent = stand_in.mcp();
                let open = json!({ "name": "session_open", "arguments": {} });
                agent.send("tools/call", with_mcp_meta(open));
                let browser = StandIn::pid(agent.tmp.path());
                assert_eq!(agent.profile_dirs().len(), 1);

                let started = Instant::now();
                let code = if signalled {
                    let pid = agent.pid().to_string();
                    let sent = Command::new("kill").args(["-TERM", &pid]).status();
                    assert!(sent.expect("run kill").success());
                    agent.wait()
                } else {
                    agent.close()
                };
                assert_eq!(code, Some(0), "signalled: {signalled}");
                assert!(started.elapsed() < Duration::from_secs(8));
                // At once: nobody is left to do it later.
                assert!(!is_running(browser), "signalled: {signalled}");
                assert!(agent.profile_dirs().is_empty(), "signalled: {signalled}");
            });
        }
    });
}

/// The names of the tools a `tools/list` answer offers.
fn tool_names(listed: &Value) -> Vec<&str> {
    listed["tools"]
        .as_array()
        .expect("a list of tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect()
}

#[test]
fn mcp_over_stdio_writes_nothing_but_answers_and_ends_with_its_input() {
    let mut agent = Agent::without_browser(&[]);

    // The current protocol: no handshake, every request says what it speaks.
    let discovered = agent.ask("server/discover", json!({}));
    assert_eq!(discovered["result"]["resultType"], "complete");
    assert_eq!(
        discovered["result"]["supportedVersions"][0], MCP_VERSION,
        "{discovered}"
    );
    let listed = agent.ask("tools/list", json!({}));
    let names = tool_names(&listed["result"]);
    assert_eq!(names.len(), 31, "{names:?}");
    assert!(
        names.contains(&"session_open") && names.contains(&"navigate"),
        "{names:?}"
    );
    // Sessions last longer by default here than under `serve`: a model thinks between
    // two calls, and its user reads.
    let opening = listed["result"]["tools"][0]["description"]
        .as_str()
        .expect("a description");
    assert!(opening.contains("unused for 30 minutes"), "{opening}");

    // A tool that needs no browser, and one that fails in a way a model can act on.
    let sessions = agent.call("session_list", json!({}));
    assert_eq!(tool_json(&sessions), json!([]));
    let unknown = "0b9f5a3e-7a52-4a0e-9c53-0d5b8f0f6a11";
    let lost = agent.call(
        "navigate",
        json!({ "session_id": unknown, "url": "https://example.com/" }),
    );
    assert_eq!(tool_error(&lost), format!("session {unknown} not found"));
    let local = agent.call(
        "navigate",
        json!({ "session_id": unknown, "url": "file:///etc/passwd" }),
    );
    assert!(
        tool_error(&local).contains("`file:` URLs is disabled"),
        "{local}"
    );
    let no_profiles = agent.call("session_open", json!({ "profile_dir": "work" }));
    assert!(
        tool_error(&no_profiles).contains("persistent profiles are disabled"),
        "{no_profiles}"
    );

    // What is no request gets no answer, and what cannot be read gets one.
    agent.notify("notifications/cancelled", json!({ "requestId": 99 }));
    agent.write_line("");
    agent.write_line("not json");
    let unreadable = agent.next(Duration::from_secs(10)).expect("an answer");
    assert_eq!(unreadable["error"]["code"], -32700);
    let unversioned = agent.ask_plainly("tools/list", json!({}));
    assert_eq!(unversioned["error"]["code"], -32602, "{unversioned}");

    // Everything has been answered, so nothing more is on its way; the log went
    // elsewhere all along.
    assert_eq!(agent.next(Duration::from_millis(300)), None);
    assert!(agent.log().contains("MCP server ready"), "{}", agent.log());

    assert_eq!(agent.close(), Some(0), "{}", agent.log());
    assert_eq!(agent.next(Duration::from_millis(300)), None);
    assert!(
        agent.log().contains("the client closed the input"),
        "{}",
        agent.log()
    );
}

#[test]
fn mcp_over_stdio_takes_the_handshake_of_earlier_versions() {
    let mut agent = Agent::without_browser(&["--session-idle-ttl-secs", "0"]);
    let shaken = agent.ask_plainly(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "1" },
        }),
    );
    assert_eq!(shaken["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(shaken["result"]["serverInfo"]["name"], "guise");
    assert_eq!(shaken["result"]["capabilities"], json!({ "tools": {} }));
    agent.notify("notifications/initialized", json!({}));

    assert_eq!(agent.ask_plainly("ping", json!({}))["result"], json!({}));
    let listed = agent.ask_plainly("tools/list", json!({}));
    assert_eq!(tool_names(&listed["result"]).len(), 31);
    assert!(listed["result"].get("resultType").is_none(), "{listed}");
    let opening = listed["result"]["tools"][0]["description"]
        .as_str()
        .expect("a description");
    assert!(opening.contains("nothing else closes it"), "{opening}");

    let called = agent.ask_plainly("tools/call", json!({ "name": "session_list" }));
    assert_eq!(tool_json(&called["result"]), json!([]));
    let unknown = agent.ask_plainly("tools/call", json!({ "name": "teleport" }));
    assert_eq!(unknown["error"]["code"], -32602);
    assert_eq!(unknown["error"]["message"], "Unknown tool: teleport");
    assert_eq!(agent.close(), Some(0), "{}", agent.log());
}

#[test]
fn mcp_refuses_to_start_with_what_it_cannot_do_and_says_so_on_stderr() {
    let (code, stdout, stderr) = guise(&["mcp", "--browser-path", "/nonexistent/chromium"]);
    assert_eq!(code, Some(2));
    assert!(stderr.contains("/nonexistent/chromium"), "{stderr}");
    assert_eq!(stdout, "");

    let (code, stdout, stderr) = guise(&[
        "mcp",
        "--browser-path",
        GUISE,
        "--exit-lookup-url",
        "ftp://lookup.example/",
    ]);
    assert_eq!(code, Some(2));
    assert!(stderr.contains("--exit-lookup-url"), "{stderr}");
    assert_eq!(stdout, "");
}

#[cfg(unix)]
#[test]
fn mcp_over_stdio_exits_cleanly_when_told_to_stop() {
    let mut agent = Agent::without_browser(&[]);
    // Answered, so the process is up and has its signal handlers.
    agent.ask("server/discover", json!({}));
    let stopped = Command::new("kill")
        .args(["-TERM", &agent.pid().to_string()])
        .status()
        .expect("send SIGTERM");
    assert!(stopped.success());
    // Its input is still open: it is the signal that ends it.
    assert_eq!(agent.wait(), Some(0), "{}", agent.log());
    assert!(
        agent.log().contains("received shutdown signal"),
        "{}",
        agent.log()
    );
}

/// A request to the MCP endpoint as a client of the current protocol sends it, with a
/// set of headers the test has changed.
fn mcp_post(server: &Server, headers: &[(&str, &str)], body: &Value) -> common::Response {
    server.request_with("POST", "/mcp", headers, Some(body.to_string().as_bytes()))
}

#[test]
fn mcp_over_http_is_served_behind_the_access_check() {
    let server = Server::without_browser(&["--api-token", "s3cret-token-for-tests"]);
    let discover = json!({
        "jsonrpc": "2.0", "id": 1, "method": "server/discover",
        "params": with_mcp_meta(json!({})),
    })
    .to_string();
    let modern = [
        ("Content-Type", "application/json"),
        ("MCP-Protocol-Version", MCP_VERSION),
        ("Mcp-Method", "server/discover"),
    ];

    // Without the token, nothing about the endpoint is said, whatever the method.
    for method in ["POST", "GET", "DELETE"] {
        let body = (method == "POST").then_some(discover.as_bytes());
        let refused = http(
            server.addr,
            method,
            "/mcp",
            &modern,
            body,
            Duration::from_secs(5),
        )
        .expect("an answer");
        assert_eq!(refused.status, 401, "{method}");
    }
    let mut wrong = modern.to_vec();
    wrong.push(("Authorization", "Bearer guess"));
    let refused = http(
        server.addr,
        "POST",
        "/mcp",
        &wrong,
        Some(discover.as_bytes()),
        Duration::from_secs(5),
    )
    .expect("an answer");
    assert_eq!(refused.status, 401);

    // With it, the endpoint answers, and the tools are the API's.
    let discovered = server.mcp("server/discover", json!({}));
    assert_eq!(discovered.status, 200, "{}", discovered.text());
    assert_eq!(
        discovered.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(discovered.json()["result"]["resultType"], "complete");
    assert_eq!(
        tool_json(&server.mcp_call("session_list", json!({}))),
        json!([])
    );
    // Under `serve`, sessions last as long as `serve` lets them.
    let listed = server.mcp("tools/list", json!({})).json();
    assert_eq!(tool_names(&listed["result"]).len(), 31);
    let opening = listed["result"]["tools"][0]["description"]
        .as_str()
        .expect("a description");
    assert!(opening.contains("unused for 5 minutes"), "{opening}");

    // There is no stream to open and no session to end.
    for method in ["GET", "DELETE", "PUT"] {
        let refused = server.request_with(method, "/mcp", &[], None);
        assert_eq!(refused.status, 405, "{method}");
        assert_eq!(
            refused.headers.get("allow").map(String::as_str),
            Some("POST"),
            "{method}"
        );
    }
}

#[test]
fn mcp_over_http_holds_a_request_to_what_it_says_about_itself() {
    let server = Server::without_browser(&[]);
    let request = |method: &str, params: Value| json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params });
    let listing = request("tools/list", with_mcp_meta(json!({})));
    let json_type = ("Content-Type", "application/json");
    let version = ("MCP-Protocol-Version", MCP_VERSION);
    let lists = ("Mcp-Method", "tools/list");
    let calls = ("Mcp-Method", "tools/call");

    let refusal = |headers: &[(&str, &str)], body: &Value| {
        let response = mcp_post(&server, headers, body);
        let answer = response.json();
        (
            response.status,
            answer["error"]["code"].as_i64().unwrap_or_default(),
            answer,
        )
    };

    // As it should be.
    let listed = mcp_post(&server, &[json_type, version, lists], &listing);
    assert_eq!(listed.status, 200, "{}", listed.text());
    assert_eq!(listed.json()["id"], 7);

    // Headers that are missing, or say something else than the body.
    for headers in [
        vec![json_type, lists],
        vec![json_type, version],
        vec![json_type, ("MCP-Protocol-Version", "2025-11-25"), lists],
        vec![json_type, version, calls],
        vec![json_type, version, ("Mcp-Method", "Tools/List")],
    ] {
        let (status, code, answer) = refusal(&headers, &listing);
        assert_eq!((status, code), (400, -32020), "{headers:?}: {answer}");
        assert_eq!(answer["id"], 7);
    }

    // The tool a call names has to be in the headers too, plainly or encoded.
    let calling = request(
        "tools/call",
        with_mcp_meta(json!({ "name": "session_list" })),
    );
    for name in ["session_list", "=?base64?c2Vzc2lvbl9saXN0?="] {
        let called = mcp_post(
            &server,
            &[json_type, version, calls, ("Mcp-Name", name)],
            &calling,
        );
        assert_eq!(called.status, 200, "{name}: {}", called.text());
        assert_eq!(tool_json(&called.json()["result"]), json!([]));
    }
    for headers in [
        vec![json_type, version, calls],
        vec![json_type, version, calls, ("Mcp-Name", "session_close")],
        vec![json_type, version, calls, ("Mcp-Name", "=?base64?!!!?=")],
    ] {
        let (status, code, answer) = refusal(&headers, &calling);
        assert_eq!((status, code), (400, -32020), "{headers:?}: {answer}");
    }

    // A version this server does not speak: the answer lists the ones it does.
    let future = json!({
        "io.modelcontextprotocol/protocolVersion": "2031-01-01",
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let (status, code, answer) = refusal(
        &[json_type, ("MCP-Protocol-Version", "2031-01-01")],
        &request("tools/list", json!({ "_meta": future })),
    );
    assert_eq!((status, code), (400, -32022), "{answer}");
    assert_eq!(answer["error"]["data"]["requested"], "2031-01-01");
    assert_eq!(answer["error"]["data"]["supported"][0], MCP_VERSION);
    // The same when only the header names it.
    let (status, code, answer) = refusal(
        &[json_type, ("MCP-Protocol-Version", "2031-01-01")],
        &request("tools/list", json!({})),
    );
    assert_eq!((status, code), (400, -32022), "{answer}");

    // A body that does not say what it speaks, sent the modern way.
    let (status, code, answer) = refusal(
        &[json_type, version, lists],
        &request("tools/list", json!({})),
    );
    assert_eq!((status, code), (400, -32602), "{answer}");

    // A method there is not, and a tool there is not.
    let (status, code, answer) = refusal(
        &[json_type, version, ("Mcp-Method", "resources/list")],
        &request("resources/list", with_mcp_meta(json!({}))),
    );
    assert_eq!((status, code), (404, -32601), "{answer}");
    let (status, code, answer) = refusal(
        &[json_type, version, calls, ("Mcp-Name", "teleport")],
        &request("tools/call", with_mcp_meta(json!({ "name": "teleport" }))),
    );
    assert_eq!((status, code), (400, -32602), "{answer}");

    // What is no JSON-RPC message at all.
    let garbled = server.request_with("POST", "/mcp", &[json_type], Some(b"{ not json"));
    assert_eq!(garbled.status, 400);
    assert_eq!(garbled.json()["error"]["code"], -32700);
    let (status, code, _) = refusal(&[json_type], &json!([listing]));
    assert_eq!((status, code), (400, -32600));
    let untyped = mcp_post(&server, &[version, lists], &listing);
    assert_eq!(untyped.status, 415);
    let as_text = mcp_post(
        &server,
        &[("Content-Type", "text/plain"), version, lists],
        &listing,
    );
    assert_eq!(as_text.status, 415);

    // A notification is taken note of and not answered.
    let noted = mcp_post(
        &server,
        &[json_type],
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );
    assert_eq!(noted.status, 202);
    assert!(noted.body.is_empty(), "{}", noted.text());
}

#[test]
fn mcp_over_http_serves_clients_of_earlier_versions() {
    let server = Server::without_browser(&[]);
    let json_type = ("Content-Type", "application/json");
    let request = |id: u32, method: &str, params: Value| json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });

    let shaken = mcp_post(
        &server,
        &[json_type],
        &request(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" },
            }),
        ),
    );
    assert_eq!(shaken.status, 200, "{}", shaken.text());
    assert_eq!(shaken.json()["result"]["protocolVersion"], "2025-11-25");
    // No session is opened for such a client: each of its requests stands alone.
    assert!(!shaken.headers.contains_key("mcp-session-id"));

    let negotiated = ("MCP-Protocol-Version", "2025-11-25");
    let listed = mcp_post(
        &server,
        &[json_type, negotiated],
        &request(2, "tools/list", json!({})),
    );
    assert_eq!(listed.status, 200, "{}", listed.text());
    assert_eq!(tool_names(&listed.json()["result"]).len(), 31);
    assert!(listed.json()["result"].get("resultType").is_none());

    // Clients older than the version header send none.
    let called = mcp_post(
        &server,
        &[json_type],
        &request(3, "tools/call", json!({ "name": "session_list" })),
    );
    assert_eq!(called.status, 200, "{}", called.text());
    assert_eq!(tool_json(&called.json()["result"]), json!([]));

    // An error of such a request is an answer like any other.
    let unknown = mcp_post(
        &server,
        &[json_type, negotiated],
        &request(4, "prompts/list", json!({})),
    );
    assert_eq!(unknown.status, 200);
    assert_eq!(unknown.json()["error"]["code"], -32601);
    assert_eq!(unknown.json()["id"], 4);

    // A version nobody ever spoke.
    let odd = mcp_post(
        &server,
        &[json_type, ("MCP-Protocol-Version", "2019-01-01")],
        &request(5, "tools/list", json!({})),
    );
    assert_eq!(odd.status, 400);
    assert_eq!(odd.json()["error"]["code"], -32022);
}

#[test]
fn mcp_over_http_turns_away_pages_of_other_sites() {
    let server = Server::without_browser(&[]);
    let own = format!("http://{}", server.addr);
    let listing = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/list",
        "params": with_mcp_meta(json!({})),
    });
    let headers = |origin: &'static str| {
        vec![
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", MCP_VERSION),
            ("Mcp-Method", "tools/list"),
            ("Origin", origin),
        ]
    };

    for origin in [
        "https://evil.example",
        "http://127.0.0.1:1",
        "http://localhost",
        "null",
    ] {
        let refused = mcp_post(&server, &headers(origin), &listing);
        assert_eq!(refused.status, 403, "{origin}");
        assert!(
            refused.json()["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(origin)),
            "{}",
            refused.text()
        );
    }
    // A page this server had served itself would be let through.
    let mut same = headers("");
    same.last_mut().expect("the origin").1 = &own;
    assert_eq!(mcp_post(&server, &same, &listing).status, 200);

    // And a name that only resolves to this machine is not this machine's name.
    let mut rebound = headers("");
    rebound.pop();
    rebound.push(("Host", "attacker.example:8787"));
    assert_eq!(mcp_post(&server, &rebound, &listing).status, 403);
}
