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

# Optional: Shared multi-context mode for higher density (cookies/storage/proxy/UA/viewport/timezone isolated per context;
# process-level Canvas/Audio/Font/WebGL share the worker seed until Phase 2 Per-Context C++ patches land)
GUISE_BROWSER_PATH=/path/to/fingerprint-chromium \
  cargo run -- serve --isolation shared --max-browsers 4 --max-contexts-per-browser 16
```

> Note: Launching stock Chrome/Chromium is refused by default because `--fingerprint` flags would be silently ignored. Pass `--allow-stock-chromium` only for non-stealth local testing.

## HTTP API (Phase 1)

| Endpoint | Description |
| :--- | :--- |
| `GET /health` | Host OS, idle TTL, and live browser pool statistics. |
| `POST /v1/profiles/generate` | Generate and coherence-validate a `FingerprintProfile`. |
| `GET /v1/sessions` | List active sessions with isolation mode, age/idle time, and proxy metrics. |
| `POST /v1/sessions` | Acquire a session (supports `proxy`, `blocked_domains`, and persistent `profile_dir`). |
| `POST /v1/sessions/{id}/navigate` | Navigate to a URL and wait for `Page.loadEventFired`. |
| `POST /v1/sessions/{id}/eval` | Evaluate JavaScript inside an isolated world (without `Runtime.enable`). |
| `GET /v1/sessions/{id}/screenshot` | Capture the page as `image/png`. |
| `POST /v1/sessions/{id}/mouse` | Dispatch `move` (Bezier path), `click`, or `wheel` input events. |
| `POST /v1/sessions/{id}/keyboard` | Dispatch `type` (with DOM `key`/`code`/`virtualKeyCode`) or named `press`. |
| `DELETE /v1/sessions/{id}` | Dispose the `BrowserContext`, stop its proxy bridge, and release pool capacity. |

## Operational Behaviour

- **Capacity and queueing**: when every slot is taken, `POST /v1/sessions` waits up to `--acquire-timeout-secs` (default 30, `0` fails immediately) for one to free up, then answers `503`. `GET /health` reports the queue length as `pool.waiting_requests`. Concurrent requests that arrive while a shared worker is still starting wait for it instead of failing.
- **Abandoned requests**: session setup keeps running if the client disconnects mid-request; the half-built session is torn down and its slot returned to the pool.
- **Browser crashes**: a session whose browser has died is closed automatically (within about 2 seconds, or on its next request). Requests against it answer `410 Gone`, after that `404`. Its capacity is released, so a replacement can be created right away.
- **Shutdown**: `SIGINT`, `SIGTERM` and `SIGHUP` all stop the server gracefully: queued requests get `503`, every browser process tree is killed and ephemeral profile directories are removed. A `SIGKILL` of `guise` itself cannot be intercepted; on macOS and Windows the browsers it started keep running in that case.
- **Large CDP messages**: responses up to 256 MiB are accepted (for example big `eval` results). Chromium does not deliver anything larger; such a call times out with `502` and the session stays usable.

## License

SPDX-License-Identifier: BSD-3-Clause. See [LICENSE](LICENSE).
