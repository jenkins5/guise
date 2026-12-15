# guise

A cross-platform, low-memory, high-concurrency stealth Chromium runtime written in Rust for unattended web scraping and AI Agent clusters.

## Architecture

`guise` is organized as a Rust Cargo workspace with five crates:

| Crate | Responsibility |
| :--- | :--- |
| `crates/guise-profile` | Deterministic device profile synthesis aligned with `fingerprint-chromium` 148 (`deviceMemory` `{8, 16, 32}`, WebGL seed mode, coherence checks, effective Chromium CLI flags). |
| `crates/guise-proxy` | Embedded async local HTTP/CONNECT proxy bridge supporting authenticated HTTP and SOCKS5 (`ATYP=0x03` remote DNS) upstreams, domain blocking, and atomic traffic counters. |
| `crates/guise-cdp` | Multiplexed stealth CDP client over a single WebSocket (`flatten: true`), blocking `Runtime.enable` at the transport boundary, evaluating scripts in isolated worlds, and dispatching realistic mouse/keyboard input. |
| `crates/guise-pool` | Cross-platform Chromium process pool with binary capability probing, `Dedicated` vs `Shared` isolation modes, ephemeral or persistent `profile_dir`, zero-race `--remote-debugging-port=0` stderr discovery, and OS process-tree cleanup. |
| `crates/guise-cli` | `guise` CLI (`doctor`, `profile`, `serve`) and Axum HTTP/JSON control API with automatic idle session TTL reaping. |

## Quick Start

```bash
# 1. Verify environment and detect whether a patched fingerprint-chromium binary is present
cargo run -- doctor

# 2. Preview a coherent fingerprint profile and Chromium flags
cargo run -- profile --seed 1000 --show-args

# 3. Start the HTTP/JSON control server (Dedicated isolation by default)
GUISE_BROWSER_PATH=/path/to/fingerprint-chromium \
  cargo run -- serve --bind 127.0.0.1:8787 --isolation dedicated --max-browsers 4

# Optional: Shared multi-context mode for higher density at lower fidelity (see "Isolation Modes and Fidelity")
GUISE_BROWSER_PATH=/path/to/fingerprint-chromium \
  cargo run -- serve --isolation shared --max-browsers 4 --max-contexts-per-browser 16
```

> Note: Launching stock Chrome/Chromium is refused by default because `--fingerprint` flags would be silently ignored. Pass `--allow-stock-chromium` only for non-stealth local testing.

## HTTP API (Phase 1)

| Endpoint | Description |
| :--- | :--- |
| `GET /health` | Host OS, idle TTL, and live browser pool statistics. |
| `POST /v1/profiles/generate` | Generate and coherence-validate a `FingerprintProfile`. |
| `GET /v1/sessions` | List active sessions with isolation mode, age/idle time, whether an operation is running (`busy`), and proxy metrics. Never waits for a busy session. |
| `POST /v1/sessions` | Acquire a session (supports `proxy`, `blocked_domains`, and persistent `profile_dir`; see [Persistent profiles](#persistent-profiles)). |
| `POST /v1/sessions/{id}/navigate` | Navigate to a URL and wait until it has loaded (see [Navigation](#navigation)). |
| `POST /v1/sessions/{id}/eval` | Evaluate JavaScript inside an isolated world (without `Runtime.enable`). |
| `GET /v1/sessions/{id}/screenshot` | Capture the page as `image/png`. |
| `POST /v1/sessions/{id}/mouse` | Dispatch `move` (Bezier path), `click`, or `wheel` input events. |
| `POST /v1/sessions/{id}/keyboard` | `type` text as US-keyboard key presses, or `press` one key (see [Input and locale fidelity](#input-and-locale-fidelity)). |
| `DELETE /v1/sessions/{id}` | Dispose the `BrowserContext`, stop its proxy bridge, and release pool capacity. |

## Isolation Modes and Fidelity

**Dedicated (default)** gives each session a browser process and profile directory of its own, running in that browser's ordinary default context. The whole identity is set on the command line (`--fingerprint*`, `--user-agent`, `--accept-lang`, `--timezone`, `--screen-info`, `--window-size`), so the page, its iframes, web workers, service workers, popups and the request headers all report the same thing: user agent, `Sec-CH-UA` client hints, languages, timezone, core count, screen size, usable screen area and a window with real browser chrome. Verified against `fingerprint-chromium` 148.0.7778.215.

**Shared** multiplexes several sessions onto one browser process, each in its own browser context with its own cookies, storage, proxy, timezone, locale, user agent and screen size, applied per page over CDP. It uses far less memory and is less convincing:

- Canvas, audio, font and WebGL fingerprints, the claimed platform and the core count come from the process, so all sessions on a worker share those of its first profile.
- Per-page overrides do not reach popups or service workers.
- The contexts are off-the-record ones, in which the browser exposes a single language to workers.
- `screen.availHeight` equals `screen.height`, and the window has no browser chrome.

Limits that apply to both modes:

- **Linux profiles need a Linux host.** `fingerprint-chromium` picks a WebGL identity from the seed for Windows and macOS profiles only; a Linux profile would show the host's real GPU, so it is rejected with `400` elsewhere.
- **Headed mode shows the real display.** `--screen-info` works in headless mode only; with `--headed` pages see the screen of the machine.
- **On a macOS host the browser's own UI language follows the system**, so workers and popups report the system locale through `Intl` even though the page itself is overridden.
- **The claimed version follows the browser.** Generated profiles take their Chromium version from the binary being launched (`generate_options.chromium_version` overrides it); a profile claiming another major version only gets a warning in the log.
- **All spoofing features are on by default**, also for profiles that claim the host's own OS. Turning canvas or audio noise off (`noise_policy`) makes every such session on one machine report the same canvas and audio fingerprint.

## Navigation

```bash
curl -X POST http://127.0.0.1:8787/v1/sessions/$ID/navigate \
  -H 'content-type: application/json' \
  -d '{"url": "https://example.com", "wait_until": "load", "timeout_ms": 30000}'
```

- `wait_until` says how far the page has to get: `commit` (the server answered and the new document is showing), `domcontentloaded` (parsed; images and frames may still be loading) or `load` (the default).
- `timeout_ms` (default 30000, 1 to 600000) bounds the whole call, from the request to the `wait_until` point.
- The answer is `{"frameId", "loaderId", "isDownload", "outcome"}`. `outcome` tells what the navigation was: `document` (a new document, loaded up to `wait_until`), `same_document` (only the `#fragment` changed), `download` (the page stays where it was) or `script` (a `javascript:` URL ran in the page). The last three load no document and return at once.

| Status | Meaning |
| :--- | :--- |
| `200` | The navigation did what was asked. An HTTP error page (404, 500) is still a loaded document. |
| `400` | The URL is not valid (no scheme, say), or `timeout_ms` is out of range. |
| `502` | The browser could not load the page; the message carries Chromium's error, e.g. `net::ERR_CONNECTION_REFUSED`. Also given for a response without a document (HTTP 204: `net::ERR_ABORTED`) and for a page that redirects from script to a URL that cannot be loaded. |
| `504` | `timeout_ms` ran out; the message says whether the server had answered. |
| `410` | The browser is gone; the session has been closed. |

After a `504` the session stays open and usable. If the server had **not answered yet**, the navigation is cancelled and the page stays on the document it was showing; Chromium holds back script evaluation and input for a page while such a navigation is pending, so leaving it running would stall the session. The same happens when the client drops the request at that stage. If the new document was **already showing** (the message says it was waiting for `DOMContentLoaded` or the load event), it is left to finish loading.

The wait follows the main frame: a page that redirects from script before it has loaded is followed to the page it ends up on, while a redirect that fires after the load event (`<meta http-equiv="refresh">`, a timer) happens after the call has returned. A `load` event of the page that was showing before never ends the wait for the next one.

## Input and Locale Fidelity

- **Languages**: `accept_language` may be given as a header (`fr-FR,fr;q=0.9,en;q=0.8`) or a bare list (`fr-FR,fr,en`). The browser is configured with the list and assigns the weights itself, so `navigator.languages` is `["fr-FR", "fr", "en"]` and the request header is `fr-FR,fr;q=0.9,en;q=0.8`. Generated profiles store the header that is really sent. Without `accept_language`, the list follows `locale` (`ja-JP` gives `ja-JP,ja,en-US,en`).
- **Timezone and locale**: a malformed `timezone`, `locale` or `accept_language` is rejected with `400` before a browser is started, and so is a timezone the browser does not know. They are never skipped silently, because the page would then see the host machine's own settings.
- **Typing**: `type` presses the keys of a US keyboard with their real `key`, `code` and `keyCode`, holding Shift for capitals and shifted symbols. Characters that keyboard cannot produce (accented letters, CJK, emoji) are inserted as text without key events, as an input method would.
- **Pressing a key**: `press` takes `Enter`, `Tab`, `Backspace`, `Escape`, `Delete`, `Insert`, `Space`, the arrow keys, `Home`, `End`, `PageUp`, `PageDown`, `F1`-`F12`, or a single US-keyboard character. Any other name answers `400`.

## Persistent Profiles

Pass `profile_dir` to `POST /v1/sessions` to keep an identity's cookies, `localStorage` and IndexedDB between sessions:

```bash
curl -X POST http://127.0.0.1:8787/v1/sessions \
  -H 'content-type: application/json' \
  -d '{"generate_options": {"seed": 1000}, "profile_dir": "/var/lib/guise/profiles/account-1"}'
```

- The session gets a browser process of its own (also in `shared` mode) and runs in that browser's default context, so its data is written to the directory. The response and `GET /v1/sessions` report `"persistent": true`.
- The directory is created if missing and is never deleted. Reuse the same seed with it, so the stored identity keeps the same fingerprint.
- One session per directory: a second request for a directory that is in use answers `409`, as does a directory that another browser process has open. A path that cannot be created or is not a directory answers `400`.
- Data is saved when the session is closed (`DELETE`, idle TTL or server shutdown): the browser is asked to exit normally and is given 10 seconds before it is killed. If the browser crashes or is killed, cookies and `localStorage` written in the last moments can be lost.
- Cookies without an expiry date (session cookies) are not kept, the same as when a regular browser is restarted.
- A `proxy` or `blocked_domains` setting applies to the whole browser process of that session.

## Operational Behaviour

- **Capacity and queueing**: when every slot is taken, `POST /v1/sessions` waits up to `--acquire-timeout-secs` (default 30, `0` fails immediately) for one to free up, then answers `503`. `GET /health` reports the queue length as `pool.waiting_requests`. Concurrent requests that arrive while a shared worker is still starting wait for it instead of failing.
- **Abandoned requests**: session setup keeps running if the client disconnects mid-request; the half-built session is torn down and its slot returned to the pool.
- **Browser crashes**: a session whose browser has died is closed automatically (within about 2 seconds, or on its next request). Requests against it answer `410 Gone`, after that `404`. Its capacity is released, so a replacement can be created right away.
- **Shutdown**: `SIGINT`, `SIGTERM` and `SIGHUP` all stop the server gracefully: queued requests get `503`, every browser process tree is killed and ephemeral profile directories are removed. A `SIGKILL` of `guise` itself cannot be intercepted; on macOS and Windows the browsers it started keep running in that case.
- **Large CDP messages**: responses up to 256 MiB are accepted (for example big `eval` results). Chromium does not deliver anything larger; such a call times out with `502` and the session stays usable.

## License

SPDX-License-Identifier: BSD-3-Clause. See [LICENSE](LICENSE).
