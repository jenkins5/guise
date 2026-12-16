//! The command line and the parts of the HTTP API that need no browser. These run with a
//! plain `cargo test`.

mod common;

use std::process::Command;
use std::time::Duration;

use common::{GUISE, Server, http};
use serde_json::{Value, json};

fn guise(args: &[&str]) -> (Option<i32>, String, String) {
    let output = Command::new(GUISE)
        .args(args)
        .env_remove("GUISE_BROWSER_PATH")
        .env_remove("GUISE_API_TOKEN")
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
