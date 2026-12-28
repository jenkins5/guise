# guise

A cross-platform, low-memory, high-concurrency stealth Chromium runtime written in Rust for unattended web scraping and AI Agent clusters.

## Architecture

`guise` is organized as a Rust Cargo workspace with five crates:

| Crate | Responsibility |
| :--- | :--- |
| `crates/guise-profile` | Deterministic device profile synthesis aligned with `fingerprint-chromium` 148 (a device catalogue built around the GPU and `deviceMemory` the browser derives from the seed, coherence checks, effective Chromium CLI flags). |
| `crates/guise-proxy` | Embedded async local HTTP/CONNECT proxy bridge supporting authenticated HTTP, HTTPS (TLS to the proxy) and SOCKS5 (`ATYP=0x03` remote DNS) upstreams, domain blocking, traffic counters, and explained failures. |
| `crates/guise-cdp` | Multiplexed stealth CDP client over a single WebSocket (`flatten: true`), blocking `Runtime.enable` at the transport boundary, evaluating scripts in isolated worlds, and dispatching realistic mouse/keyboard input. |
| `crates/guise-pool` | Cross-platform Chromium process pool with binary capability probing, `Dedicated` vs `Shared` isolation modes, ephemeral or persistent `profile_dir`, zero-race `--remote-debugging-port=0` stderr discovery, and OS process-tree cleanup. |
| `crates/guise-cli` | `guise` CLI (`doctor`, `profile`, `serve`, `mcp`), the Axum HTTP/JSON control API with automatic idle session TTL reaping, and the same API as MCP tools for AI agents. |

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

# Or let an AI agent drive the browsers as MCP tools (see "MCP")
GUISE_BROWSER_PATH=/path/to/fingerprint-chromium cargo run -- mcp
```

> Note: Launching stock Chrome/Chromium is refused by default because `--fingerprint` flags would be silently ignored. Pass `--allow-stock-chromium` only for non-stealth local testing.

> Note: A browser named with `--browser-path` or `GUISE_BROWSER_PATH` is the only one used. If that path does not exist, is a directory (such as a macOS `.app` bundle rather than the executable inside it) or is not executable, `serve` refuses to start and `doctor` reports the problem; no other browser is tried. Only without a path are the usual install locations searched.

> Note: The server only starts on a non-loopback address when an API token is set. See [Security](#security) before exposing it.

## HTTP API (Phase 1)

| Endpoint | Description |
| :--- | :--- |
| `GET /health` | Host OS, idle TTL, and live browser pool statistics. Needs no API token. |
| `POST /v1/profiles/generate` | Generate and coherence-validate a `FingerprintProfile`. Takes the same fields as a session's `generate_options` (`seed`, `platform`, `timezone`, `locale`, `accept_language`, `geolocation`, `chromium_version`, `max_display_pixels`, ...). |
| `GET /v1/sessions` | List active sessions with isolation mode, age/idle time, whether an operation is running (`busy`), how many requests were refused (`blocked_requests`), and proxy metrics. Never waits for a busy session. |
| `POST /v1/sessions` | Acquire a session (supports `proxy`, `blocked_domains`, `blocked_resource_types`, persistent `profile_dir`, `downloads` and `dialogs`; see [Proxies](#proxies), [Resource blocking](#resource-blocking), [Persistent profiles](#persistent-profiles), [Downloads and uploads](#downloads-and-uploads) and [Dialogs](#dialogs)). With `--exit-lookup-url` the generated profile takes its time zone and language from where the session's traffic leaves (see [Time zone and language of the proxy exit](#time-zone-and-language-of-the-proxy-exit)). |
| `POST /v1/sessions/{id}/navigate` | Navigate to a URL and wait until it has loaded (see [Navigation](#navigation)). |
| `POST /v1/sessions/{id}/back`, `forward`, `reload` | What these buttons do in a browser window, waiting the way `navigate` does (see [Navigation](#navigation)). |
| `GET /v1/sessions/{id}/content` | What the page says, as Markdown, plain text or HTML (see [Reading a page](#reading-a-page)). |
| `POST /v1/sessions/{id}/eval` | Evaluate JavaScript inside an isolated world (without `Runtime.enable`), in the page or, with `frame`, in one of its frames (see [Pages and frames](#pages-and-frames)). |
| `GET /v1/sessions/{id}/screenshot` | Capture the page as `image/png`. |
| `GET /v1/sessions/{id}/snapshot` | The page as an outline in words, with a number for everything that can be acted on (see [Snapshots and elements](#snapshots-and-elements)). |
| `POST /v1/sessions/{id}/element` | `click`, `hover`, `fill`, `select`, `upload` to or `wait` for an element, by its number or a CSS selector, once it is ready (see [Snapshots and elements](#snapshots-and-elements)). |
| `POST /v1/sessions/{id}/mouse` | `move` the pointer, `click`, or turn the `wheel` (see [Input and locale fidelity](#input-and-locale-fidelity)). |
| `POST /v1/sessions/{id}/keyboard` | `type` text as US-keyboard key presses, or `press` one key (see [Input and locale fidelity](#input-and-locale-fidelity)). |
| `GET /v1/sessions/{id}/frames` | The page's frames, those from other sites included, and where each one is in the window. |
| `GET /v1/sessions/{id}/pages` | The session's pages: the one it started with, the tabs opened since and the windows its pages opened (see [Pages and frames](#pages-and-frames)). |
| `POST /v1/sessions/{id}/pages` | Open a blank tab. |
| `DELETE /v1/sessions/{id}/pages/{page_id}` | Close a tab or window. |
| `.../pages/{page_id}/navigate`, `back`, `forward`, `reload`, `content`, `eval`, `screenshot`, `snapshot`, `element`, `mouse`, `keyboard`, `frames` | The twelve calls above, for a page other than the one the session started with. |
| `GET /v1/sessions/{id}/downloads` | What the session's pages downloaded or tried to (see [Downloads and uploads](#downloads-and-uploads)). |
| `GET /v1/sessions/{id}/downloads/{seq}` | One download, once it has ended; `/file` is its content, and `DELETE` stops or removes it. |
| `GET /v1/sessions/{id}/files` | The files the session was handed to give to pages. |
| `PUT /v1/sessions/{id}/files/{name}` | Hand the session a file, the body of the request. `DELETE` removes it. |
| `GET /v1/sessions/{id}/dialogs` | The dialogs the session's pages opened and how each was answered (see [Dialogs](#dialogs)). |
| `GET /v1/sessions/{id}/cookies` | Every cookie of the session, those scripts cannot read included (see [Cookies](#cookies)). |
| `POST /v1/sessions/{id}/cookies` | Add cookies, such as the ones another session's `GET` returned. |
| `DELETE /v1/sessions/{id}/cookies` | Remove every cookie of the session. |
| `DELETE /v1/sessions/{id}` | Dispose the `BrowserContext`, stop its proxy bridge, and release pool capacity. Does not wait for an operation running on the session (see [Operational Behaviour](#operational-behaviour)). |
| `POST /mcp` | The calls above as tools of the Model Context Protocol (see [MCP](#mcp)). |

## MCP

An agent framework or a desktop assistant that speaks the [Model Context Protocol](https://modelcontextprotocol.io) can drive sessions as tools, with nothing written in between. There are two ways in, and both offer the same tools on the same sessions.

**Started by the client** (`stdio`). The client runs `guise mcp` and talks to it through its pipes. In the configuration most clients read, that is:

```json
{
  "mcpServers": {
    "guise": {
      "command": "/path/to/guise",
      "args": ["mcp"],
      "env": { "GUISE_BROWSER_PATH": "/path/to/fingerprint-chromium" }
    }
  }
}
```

`guise mcp` takes the options of `serve` that are about browsers and sessions (`--isolation`, `--max-browsers`, `--profile-root`, `--block-resource-types`, `--exit-lookup-url`, `--headed`, ...), and none of those about the network: it listens nowhere. Its log goes to standard error; standard output carries protocol messages and nothing else. When the client closes the pipe, or the process gets `SIGINT`, `SIGTERM` or `SIGHUP`, every browser is closed before it exits.

**On a running server** (Streamable HTTP). `guise serve` answers MCP at `POST /mcp`, behind the same token as the rest of the API. Point a client at `http://127.0.0.1:8787/mcp` and, if the server has a token, have it send `Authorization: Bearer <TOKEN>`. Sessions opened this way are the API's sessions: `GET /v1/sessions` lists them, and either side can act on them.

| Tool | Does | HTTP call it stands for |
| :--- | :--- | :--- |
| `session_open` | Start a session; returns its `session_id` and a summary of who the browser says it is. Takes `proxy`, `platform`, `timezone`, `locale`, `seed`, `profile_dir`, `dialogs`, `downloads`, `blocked_resource_types`, `blocked_domains`. | `POST /v1/sessions` |
| `session_list` | The open sessions. | `GET /v1/sessions` |
| `session_close` | Close a session. | `DELETE /v1/sessions/{id}` |
| `navigate` | Load a URL and wait (`wait_until`, `timeout_ms`). | `POST .../navigate` |
| `go_back`, `go_forward`, `reload` | The buttons of a browser window; they wait as `navigate` does. | `POST .../back`, `/forward`, `/reload` |
| `snapshot` | The page as an outline, with a number (`ref`) for everything that can be acted on. This is how an agent finds its way. | `GET .../snapshot` |
| `read_page` | The text of the page, or of a part of it, as Markdown. This is how a long page is read. | `GET .../content` |
| `evaluate` | Evaluate JavaScript in the page, or in a frame (`frame_id`), and return the value. | `POST .../eval` |
| `screenshot` | A PNG of the window, as an image for the model. | `GET .../screenshot` |
| `click`, `mouse_move` | Click an element (`ref` or `selector`) or a point (`x`, `y`), or move the pointer there. | `POST .../element`, `POST .../mouse` |
| `fill`, `select_option`, `wait_for` | Fill in a field, choose from a drop-down list, or wait for an element. | `POST .../element` |
| `file_put`, `upload_file` | Make a file in the session's store (from text or Base64), and give files to a page. | `PUT .../files/{name}`, `POST .../element` |
| `download_list`, `download_get` | The session's downloads; one of them, once it has ended, with its content if that is text. | `GET .../downloads` |
| `scroll` | Turn the wheel. | `POST .../mouse` |
| `type_text`, `press_key` | Type text, or press one key. | `POST .../keyboard` |
| `page_list`, `page_open`, `page_close` | The session's tabs and windows. | `.../pages` |
| `frame_list` | The frames of a page and where each is. | `GET .../frames` |
| `cookies_get`, `cookies_set`, `cookies_clear` | The session's cookies. | `.../cookies` |
| `dialog_list` | The dialogs that were answered. | `GET .../dialogs` |

Every tool but the first two takes the `session_id`; those that act on a page take an optional `page_id` for a page other than the one the session started with. A tool does what its HTTP call does, with the same checks and the same limits (see the sections on each).

- **Failures are told to the model.** A session that is gone, a page that did not load, a URL that is not allowed, an argument of the wrong kind: each comes back as the tool's result with `isError: true` and the sentence the API would have answered with, so that the model can correct itself and call again. Only what is not a tool call at all (an unknown tool, a malformed request) is a protocol error.
- **Sessions outlive calls, not clients' patience.** A session that no tool has used for `--session-idle-ttl-secs` is closed: 1800 seconds under `guise mcp`, where a model thinks and its user reads between two calls, and 300 under `guise serve`. `0` keeps sessions until they are closed. The description of `session_open` tells the model which applies.
- **Cancelling.** A client that gives up on a call (`notifications/cancelled` on `stdio`, hanging up on HTTP) gets the session back at once: a navigation that has not been answered yet is abandoned, as it is when an HTTP client drops the request (see [Navigation](#navigation)). Calls on different sessions run side by side; calls on one session take their turn. Over HTTP a `notifications/cancelled` from a client of an earlier version is accepted and changes nothing, because nothing ties it to the request it means: hang up instead.
- **Protocol versions.** `2026-07-28` is served as that version defines it, without a handshake: every request names its version, `server/discover` describes the server, and nothing is kept between requests. Clients of `2025-11-25`, `2025-06-18`, `2025-03-26` and `2024-11-05` begin with `initialize` and are served the same tools. A client that tries the new way first and falls back gets either.
- **Over HTTP** every answer is one JSON object. The server never sends anything of its own accord, so there is no event stream: `GET` and `DELETE` on `/mcp` answer `405`, and no `Mcp-Session-Id` is given out. A request of version `2026-07-28` has to repeat in its headers (`MCP-Protocol-Version`, `Mcp-Method`, and `Mcp-Name` for a tool call) what its body says, or it answers `400`. A request that carries an `Origin` other than the server's own answers `403`: only a browser sends one, and a web page has no business here.

What this does not do:

- It offers tools only: no MCP resources, prompts or notifications. The tool list never changes while a server runs.
- `session_open` generates the session's fingerprint from the arguments above. A hand-written `profile` and the less common `generate_options` are for the HTTP API.
- Sessions do not belong to the client that opened them. Over HTTP, whoever has the token sees and can use every session, as with the rest of the API.
- There is no raw DevTools connection for Playwright or Puppeteer to attach to. Both turn on `Runtime.enable`, which is the very thing pages detect and `guise` keeps off.
- Nothing limits how often tools are called, other than the pool's capacity and one call at a time per session.

What a page says reaches the model: a snapshot, text read with `read_page` or `evaluate`, the name and content of a download and whatever a screenshot shows are written by the sites the agent visits, and a site may write instructions there. An agent given these tools can also go wherever the server lets sessions go (see [Security](#security)), so keep `--allow-local-urls` off unless the model is meant to read this machine's files.

## Isolation Modes and Fidelity

**Dedicated (default)** gives each session a browser process and profile directory of its own, running in that browser's ordinary default context. The whole identity is set when the browser is started (`--fingerprint*`, `--user-agent`, `--accept-lang`, `--timezone`, `--screen-info`, `--window-size`, and the language and time zone the browser itself is in, see [Language of the browser](#language-of-the-browser) and [Time zone of the browser](#time-zone-of-the-browser)), so the page, its iframes, web workers, service workers, popups and the request headers all report the same thing: user agent, `Sec-CH-UA` client hints, languages, timezone, core count, screen size, usable screen area and a focused window with real browser chrome. Verified against `fingerprint-chromium` 148.0.7778.215.

**Shared** multiplexes several sessions onto one browser process, each in its own browser context with its own cookies, storage, proxy, timezone, locale, user agent and screen size, applied per page over CDP. It uses far less memory (see [Memory](#memory)) and is less convincing:

- Canvas, audio, font and WebGL fingerprints, the claimed platform and the core count come from the process, so all sessions on a worker share those of its first profile.
- Per-page overrides reach the tabs and windows of a session (see [Pages and frames](#pages-and-frames)), but not frames from other sites or service workers: those do not tell the session's screen, and are in the time zone the browser was started in, which is that of the session it was started for (see [Time zone of the browser](#time-zone-of-the-browser)).
- The contexts are off-the-record ones, in which the browser exposes a single language to workers.
- The browser itself is in the language of the session it was started for. Each page is given the locale of its own session, but what no page setting reaches is in that first language for every session on the worker: frames from other sites, service workers and the messages of form controls.
- `screen.availHeight` equals `screen.height`, and the window has no browser chrome.

Limits that apply to both modes:

- **Linux profiles need a Linux host.** `fingerprint-chromium` picks a WebGL identity from the seed for Windows and macOS profiles only; a Linux profile would show the host's real GPU, so it is rejected with `400` elsewhere.
- **Headed mode shows the real display.** `--screen-info` works in headless mode only; with `--headed` pages see the screen of the machine. On Windows they also see the scale it is set to (`devicePixelRatio`) instead of that of the profile: a browser there that is given a scale takes it off its screen twice.
- **A browser is only in a language it has an interface in**, and on Linux only with its language packs installed. Otherwise the locale is set on its pages alone (see [Language of the browser](#language-of-the-browser)).
- **The claimed version follows the browser.** Generated profiles take their Chromium version from the binary being launched (`generate_options.chromium_version` overrides it); a profile claiming another major version only gets a warning in the log.
- **All spoofing features are on by default**, also for profiles that claim the host's own OS. Turning canvas or audio noise off (`noise_policy`) makes every such session on one machine report the same canvas and audio fingerprint.

## Generated Devices

A profile generated from a seed describes one plausible machine. `fingerprint-chromium` derives two of its properties from the seed on its own, and nothing on the command line changes them: the GPU that WebGL reports (one of thirteen Windows laptop GPUs, `seed % 13`, or the Apple M4 and M2, `seed % 2`) and `navigator.deviceMemory` (8, 16 or 32 GB, `seed % 3`). guise chooses the rest to fit that GPU:

- **Windows**: the logical core count of the CPUs the GPU is built into or sold with (8 for Tiger Lake's Iris Xe, 18 or 22 for Meteor Lake's Arc graphics), Windows 10 or 11 as the age of the hardware allows, and one of 15 displays, from 1366x768 to a 4K monitor at 150% scaling.
- **macOS**: a Mac that was sold with the plain M2 or M4 (MacBook Air 13" and 15", MacBook Pro 13" and 14", iMac 24", Mac mini on a desk monitor), with its core count, its display at the default or a scaled resolution, a macOS release it can run, and a Dock size.
- **Linux**: the browser reports the host's GPU, so core count, display and kernel are drawn independently of it.

Common configurations are drawn more often than rare ones. Counting display, core count and OS release, 100000 seeds give 185 different Windows machines, 270 Macs and 343 Linux machines.

- **A seed keeps its device only within one guise version.** The same seed and platform always produce the same profile, but the tables change between versions (OS releases age fastest). To keep an identity, store the `profile` object that `POST /v1/sessions` returned and send it back as `profile` instead of `generate_options`.
- **On macOS a third of all seeds are best avoided**: the browser pairs the chip with an amount of memory it was never sold with (an M4 with 8 GB, an M2 with 32 GB). Seeds that guise draws itself skip them; a seed you pass is used as given, and `POST /v1/profiles/generate` and the server log report it as `seed_gpu_memory_mismatch`.
- A profile of your own whose `hardware_concurrency` does not occur with the seed's GPU gets a `hardware_concurrency_gpu_mismatch` warning the same way.
- In `shared` mode the GPU, memory and OS release that a page sees are those of the worker's first profile, so they need not fit the session's own core count and display.
- The Windows display list leaves out settings whose size in CSS pixels is not a whole number, such as a 2560x1600 panel at 150%.
- **`max_display_pixels` keeps large displays out**, for when memory matters more than variety (see [Memory](#memory)). It is a field of `generate_options` and counts the pixels of the panel, `screen.width * devicePixelRatio` times the same for the height:

  | `max_display_pixels` | Largest display | What is left |
  | :--- | :--- | :--- |
  | not set | 5120x2880 | everything |
  | `8294400` | 3840x2160 | no 5K display and so no iMac; every MacBook stays |
  | `3686400` | 2560x1440 | no 4K or ultrawide monitor and no high-density laptop panel; on macOS only the Mac mini on a monitor |
  | `2073600` | 1920x1080 | the lowest value accepted (`400` below it); on macOS only the Mac mini on a 1920x1080 monitor |

  The limit is part of what a seed stands for: the same seed gives a different display, and on macOS a different Mac, under a different limit. Set it when an identity is created, and keep the returned `profile` afterwards. It has no effect on a `profile` you send yourself.

## Memory

Measured with `fingerprint-chromium` 148 on macOS (Apple silicon), headless, every session on a small static page. Linux and Windows hosts have not been measured.

| Mode | Processes | Memory |
| :--- | :--- | :--- |
| Dedicated | 5 per session: browser, GPU, network, storage and one renderer | about 190 MB per session |
| Shared | 4 for the browser, and one renderer per session | about 190 MB for the browser and 55 MB per session |

The figures are each process's own footprint (the Memory column of Activity Monitor), added up. Adding up RSS instead counts the browser binary and other shared memory once per process and comes out three to four times too high: 2.5 GB rather than 0.75 GB for four dedicated sessions.

What comes on top:

- **The page.** A real site adds its own renderer memory, often several hundred MB, and every cross-site frame gets a renderer process of its own, in both modes.
- **The display.** The GPU process holds buffers the size of the window in physical pixels, so a profile with a large or high-density screen costs more. macOS profiles are all high-density and cost more than most Windows ones.
- **Screenshots of a page that is not changing.** The GPU process keeps the buffers of the last captures until the page draws again or navigates.

| Profile display | Dedicated session | After two screenshots of a static page |
| :--- | :--- | :--- |
| 1366x768 | 185 MB | 199 MB |
| 1536x864 at 125% (1920x1080 panel) | 186 MB | 214 MB |
| 1470x956 at 2x (MacBook Air 13") | 199 MB | 266 MB |
| 2560x1440 at 150% (4K monitor) | 205 MB | 319 MB |
| 2560x1440 at 2x (5K display) | 224 MB | 422 MB |

To get by with less: use `shared` mode where its lower fidelity is acceptable, lower `--max-browsers`, or keep large displays out of generated profiles with `"generate_options": {"max_display_pixels": 3686400}` (see [Generated Devices](#generated-devices)). guise already starts the browser with its caches and background services cut down and without Chromium's spare renderer process, which saves about 25 MB per browser and makes a navigation to another site take some 30 ms longer.

## Navigation

```bash
curl -X POST http://127.0.0.1:8787/v1/sessions/$ID/navigate \
  -H 'content-type: application/json' \
  -d '{"url": "https://example.com", "wait_until": "load", "timeout_ms": 30000}'
```

- `wait_until` says how far the page has to get: `commit` (the server answered and the new document is showing), `domcontentloaded` (parsed; images and frames may still be loading) or `load` (the default).
- `timeout_ms` (default 30000, 1 to 600000) bounds the whole call, from the request to the `wait_until` point.
- The answer is `{"frameId", "loaderId", "isDownload", "outcome", "url"}`. `url` is what the page shows afterwards, which a redirect may have made another address than the one asked for. `outcome` tells what the navigation was: `document` (a new document, loaded up to `wait_until`), `same_document` (only the `#fragment` changed), `download` (the page stays where it was, and the file is not saved: see [Security](#security)) or `script` (a `javascript:` URL ran in the page). The last three load no document and return at once.

| Status | Meaning |
| :--- | :--- |
| `200` | The navigation did what was asked. An HTTP error page (404, 500) is still a loaded document. |
| `400` | The URL is not valid (no scheme, say), or `timeout_ms` is out of range. |
| `409` | There is no page to go `back` or `forward` to. |
| `403` | The URL is not a web URL (`file://`, `chrome://`, a custom protocol) and the server was not started with `--allow-local-urls`. |
| `502` | The browser could not load the page; the message carries Chromium's error, e.g. `net::ERR_CONNECTION_REFUSED`. Also given for a response without a document (HTTP 204: `net::ERR_ABORTED`) and for a page that redirects from script to a URL that cannot be loaded. When the session's proxy could not forward a request, `proxy_error` says why (see [Proxies](#proxies)). A page that crashes meanwhile answers `the page has crashed`. |
| `504` | `timeout_ms` ran out; the message says whether the server had answered. |
| `410` | The browser is gone; the session has been closed. |

After a `504` the session stays open and usable. If the server had **not answered yet**, the navigation is cancelled and the page stays on the document it was showing; Chromium holds back script evaluation and input for a page while such a navigation is pending, so leaving it running would stall the session. The same happens when the client drops the request at that stage. If the new document was **already showing** (the message says it was waiting for `DOMContentLoaded` or the load event), it is left to finish loading.

The wait follows the main frame: a page that redirects from script before it has loaded is followed to the page it ends up on, while a redirect that fires after the load event (`<meta http-equiv="refresh">`, a timer) happens after the call has returned. A `load` event of the page that was showing before never ends the wait for the next one.

`back`, `forward` and `reload` move a page the way the buttons of a browser window do:

```bash
curl -X POST http://127.0.0.1:8787/v1/sessions/$ID/back
curl -X POST http://127.0.0.1:8787/v1/sessions/$ID/reload \
  -H 'content-type: application/json' -d '{"ignore_cache": true, "timeout_ms": 10000}'
```

- They take `wait_until` and `timeout_ms`, and `reload` takes `ignore_cache` as well. All of it is optional, and so is the body. The wait, the answer and the errors are those of `navigate`.
- The first page of a session can have an empty one before it (`about:blank`), except on macOS, where that is a page of the browser's own and going back to it answers `409`.
- Going back or forward loads the page again: the back/forward cache is switched off to save memory, so what was typed into a page may be gone. Within a document (`#fragment`, `history.pushState`) nothing is loaded and the `outcome` is `same_document`.
- **A page that was the answer to a form sends the form again** when it is reloaded, without the question a browser window would ask. That can place an order twice.

## Pages and Frames

A session starts with one page, and the calls directly under `/v1/sessions/{id}/` act on that one. It can have more: tabs it is asked to open, and windows its pages open themselves (`window.open`, a link with `target="_blank"`).

```bash
curl http://127.0.0.1:8787/v1/sessions/$ID/pages
# {"pages": [{"page_id": "8B9F02...", "url": "https://example.com/", "title": "Example",
#             "opener_id": null, "main": true},
#            {"page_id": "5C1D77...", "url": "https://login.example.net/", "title": "Sign in",
#             "opener_id": "8B9F02...", "main": false}]}

TAB=$(curl -s -X POST http://127.0.0.1:8787/v1/sessions/$ID/pages | jq -r .page_id)
curl -X POST http://127.0.0.1:8787/v1/sessions/$ID/pages/$TAB/navigate \
  -H 'content-type: application/json' -d '{"url": "https://example.org"}'
curl -X DELETE http://127.0.0.1:8787/v1/sessions/$ID/pages/$TAB
```

- The page the session started with is listed first and marked `main`. A window a page opened names that page as its `opener_id`. A page that closes itself leaves the list.
- Every page of a session is the same browser: tabs and windows get the session's user agent, screen, time zone, language and core count before they load anything, share its cookies and proxy, have their dialogs answered and their requests blocked the same way.
- `navigate`, `back`, `forward`, `reload`, `content`, `eval`, `screenshot`, `snapshot`, `element`, `mouse`, `keyboard` and `frames` under `/pages/{page_id}/` do what they do for the first page. The operations of a session run one at a time, whichever of its pages they are for.
- One page is in front, as in a window with tabs: a tab that is opened and a window a page opens take the front, and closing it brings back the one behind. The others report `document.visibilityState` as `hidden`. They can still be navigated, read and captured, but **input goes to the front**: a `mouse`, `keyboard` or `element` call (other than waiting for something to be visible or hidden) first brings its page forward, the way a person switches tabs, and the page sees that (`visibilitychange`, `focus`). On a page that is in front already this costs about 1 ms and shows nothing.
- `DELETE` returns `204` once the page is gone, `404` for a page that is not this session's (or is closed already), and `400` for the first page, which lasts as long as its session.

**Frames.** A frame from another site runs in a process of its own, and `eval` in the page cannot look into it. `frames` lists them all:

```bash
curl http://127.0.0.1:8787/v1/sessions/$ID/frames
# {"frames": [{"frame_id": "8B9F02...", "parent_id": null, "url": "https://shop.example/pay", "name": "",
#              "rect": {"x": 0, "y": 0, "width": 1521.6, "height": 730}},
#             {"frame_id": "E41A90...", "parent_id": "8B9F02...", "url": "https://cards.example/form",
#              "name": "card", "rect": {"x": 40, "y": 312, "width": 360, "height": 100}}]}

curl -X POST http://127.0.0.1:8787/v1/sessions/$ID/eval -H 'content-type: application/json' \
  -d '{"frame": "E41A90...", "expression": "document.querySelector(\"#number\").getBoundingClientRect().toJSON()"}'
```

- The page's own document comes first (its `frame_id` is the `page_id`), and every frame after the one it is in (`parent_id`), however deep and whichever site it is from.
- `eval` with `frame` runs in that frame's document. A frame that is not in the page (any more) gives `404`; frames are listed anew after a navigation.
- `rect` is where the frame's content is in the window, in CSS pixels, with the frames around it and the scrolling of each taken into account; it is `null` for a frame that is not displayed. An element in a frame is easiest clicked as such (see [Snapshots and elements](#snapshots-and-elements)). The `mouse` call works on the page, so a place inside a frame is the frame's `x`, `y` plus the place in it: to click the field above, add its rectangle to `40, 312`. The frame has to be in view; scroll the page (`wheel`) and list the frames again if it is not.

What does not hold up:

- **The page that opens a window is not told it left the front.** It turns `hidden` and loses focus, as it would, but without the `blur` and `visibilitychange` events: the browser drops them while the new window is held back to be given its identity. It does get `visibilitychange` and `focus` when it comes forward again.
- **A window opened for another site reads the browser's own locale while its first document loads** (`Intl`, `toLocaleString()`), where the locale is set per page: in shared mode, and in a browser that did not start in the session's language (see [Language of the browser](#language-of-the-browser)). The window starts in the process of its opener, which takes its locale from the opener alone, and is told again only after it has moved. `navigator.language`, the `Accept-Language` header and the time zone are right from the start, and so is the locale of a window opened with `noopener`.
- With stock Chromium (`--allow-stock-chromium`), which has its identity from guise instead of its command line, the first request of a `noopener` window names the machine's real platform in `Sec-CH-UA-Platform`, and in shared mode the pointer does not reach frames from other sites (the browser draws them at another scale than it looks for them).

## Snapshots and Elements

A snapshot says what a page shows, in words, with a number for everything that can be acted on. An element is then clicked, filled in or waited for by that number, or by a CSS selector, without anyone working out where it is.

```bash
curl -s http://127.0.0.1:8787/v1/sessions/$ID/snapshot | jq -r .outline
# - heading "Sign in" [level=1]
# - textbox "Email" [ref=e1] [required]
# - textbox "Password" [ref=e2]
# - checkbox "Stay signed in" [ref=e3]
# - combobox "Country" [ref=e4] [collapsed] value="Germany"
#   - option "Germany" [selected]
#   - option "France"
# - button "Continue" [ref=e5] [disabled]
# - iframe [frame_id=E41A90...]
#   - link "Privacy" [ref=e6]

act() { curl -X POST http://127.0.0.1:8787/v1/sessions/$ID/element -H 'content-type: application/json' -d "$1"; }
act '{"action": "fill", "ref": "e1", "text": "me@example.com"}'
act '{"action": "select", "ref": "e4", "options": ["France"]}'
act '{"action": "click", "selector": "button[type=submit]"}'
# {"element": "<button type=\"submit\">Continue", "matches": 1, "x": 412.0, "y": 377.0}
act '{"action": "wait", "selector": "#inbox", "timeout_ms": 20000}'
```

**The snapshot** is made from the browser's accessibility tree, so roles and names are those a screen reader would say. Frames are part of it, whichever site they are from, and so are closed shadow trees. An element whose role says nothing but which listens for clicks, or shows a hand as its pointer, is listed as `clickable`. Taking one runs no script in the page.

- The answer has the `outline`, the page's `url` and `title`, and `elements`: what has a number, as a list with `ref`, `role`, `name`, `states`, and where they apply `value`, `url` and `frame_id`.
- `?interactive_only=true` leaves out everything without a number. `?max_chars=` (default 50000) limits the outline; one that was cut off there is marked `"truncated": true`.
- A number belongs to its element for as long as that is in the page, across later snapshots too, and is never given to another one. One whose element is gone answers `404`: take a new snapshot. Another page in the same tab ends all of them, and the numbers count on.

**The actions** of `POST .../element`:

| `action` | Does | Takes |
| :--- | :--- | :--- |
| `click` | Moves the pointer onto the element and clicks. | `button`, `click_count` |
| `hover` | Moves the pointer onto the element. | |
| `fill` | Replaces what a field holds: clicks it, selects what is in it and types over that. An empty `text` clears it. The answer has the `value` it holds afterwards, except for a password. | `text`, `delay_ms` |
| `select` | Chooses from a `<select>`, by the value of an option or the name shown. A list that takes several has exactly the given ones chosen afterwards. | `options` |
| `upload` | Gives files to a file field, or to what opens a file chooser (see [Downloads and uploads](#downloads-and-uploads)). | `files` |
| `wait` | Waits until the element is `visible` (the default), `hidden` (or not there), or `clickable`. | `state` |

- Every action takes a `ref`, or a `selector` with an optional `frame` (a `frame_id`). A selector means its first visible match, `matches` in the answer says how many there are, and it finds what is in open shadow trees as well. It does not look into frames unless `frame` names one.
- **An element is waited for**, up to `timeout_ms` (default 10000, at most 600000): until it is there, visible, enabled, holds still, and nothing covers the place that is to be clicked, after scrolling to it. It is looked at once more when the pointer has arrived, before the button goes down. When the time is up the answer is `504` with what was in the way: `` `#go` was not ready within 10000 ms: it is covered by <div class="cookie-banner">We use cookies ``.
- What waiting cannot change is said at once: `400` for a selector that is not valid CSS, a `fill` of something that is no text field, an option the list does not have or a date the field does not take; `404` for a number that is not (or no longer) good.
- The pointer and the keyboard work as described under [Input and locale fidelity](#input-and-locale-fidelity). The pointer goes to a place near the middle of the element, a different one each time. `timeout_ms` covers the waiting, not the time the pointer takes to press or the text takes to type.
- All of it works on other pages of the session as well (`/pages/{page_id}/snapshot`, `/pages/{page_id}/element`); numbers are per page.

What to know:

- **Some fields are set, not operated.** The lists and pickers of `<select>`, dates, times, colours and sliders are windows of the browser, not part of the page. guise sets the value and sends the `input` and `change` events itself, so these have `isTrusted: false`, and a page that looks can tell. Everything else is real input; only the selecting of what a field held, before `fill` types over it, is done by script as well.
- **Scrolling to an element is done by the browser in one step**, without wheel events. Where that matters, turn the `wheel` first; an element that is in view, with nothing in front of it, is not scrolled to.
- **`click` does not wait for what it leads to.** After one that loads another page, `wait` for something only that page has.
- Elements are found by number or CSS selector. There is no search by text or XPath; the snapshot's `elements` have the names.
- With stock Chromium in shared mode, elements in frames from other sites cannot be clicked (see [Pages and frames](#pages-and-frames)).

## Reading a Page

A snapshot is for finding what to click. `content` is for reading: the text of a page from beginning to end, with its headings, links, lists, tables and code as Markdown.

```bash
curl -s "http://127.0.0.1:8787/v1/sessions/$ID/content?main_only=true" | jq -r .content
# # Prices
#
# Valid from [1 May](https://shop.example/terms).
#
# | Tea | Price |
# | --- | --- |
# | [Sencha](https://shop.example/sencha) | ~~12~~ 10 |
```

| Parameter | Meaning |
| :--- | :--- |
| `format` | `markdown` (the default), `text` for the words alone, or `html` for the document as it is now. |
| `main_only` | Leaves out what is around the subject: reads the page's `<main>`, or its only `<article>`; without either, everything but menus, sidebars, header and footer. |
| `selector` | Reads only what this CSS selector finds: the first visible match, or the first when none is visible. Not together with `main_only`. |
| `frame` | Reads this frame (a `frame_id`) instead of the page. |
| `max_chars`, `offset` | Returns a part. `total_chars` in the answer is the length of the whole, and `next_offset`, there as long as something is left, is the `offset` to go on from. Without `max_chars` all of it is returned. |

- The answer has `url`, `title`, `content_type`, `content` and `total_chars`. An answer that is no page (JSON, plain text) is given as it is.
- **What is hidden is left out** of Markdown and text, going by the styles in effect: also what is in a closed `<details>`. What is in open shadow trees is read; closed ones are not (a [snapshot](#snapshots-and-elements) has those).
- Frames are named (`[frame: card](https://…)`) but not read. What fields hold is not part of the text, apart from what a `<select>` shows.
- The Markdown is for reading: characters that mean something in Markdown are not escaped, emphasis is dropped, and a link within the same document is only its text.
- The page is read as it is at that moment. One that fetches its text after it has loaded needs a `wait` for an element first.
- Each part is cut from the page as it is then, so a page that changes in between can repeat or skip something.
- Reading happens in guise's isolated world, where the page cannot see it. A selector that is not valid CSS answers `400`, one that finds nothing `404`.

## Downloads and Uploads

**Downloads** are refused unless the session is opened with `"downloads": "save"`. They then go to a temporary directory of the session's own, which is removed when the session is closed.

```bash
ID=$(curl -s -X POST http://127.0.0.1:8787/v1/sessions -H 'content-type: application/json' \
  -d '{"downloads": "save"}' | jq -r .session_id)
S=http://127.0.0.1:8787/v1/sessions/$ID
# ... navigate, then click what starts a download ...
curl "$S/downloads/1?timeout_ms=60000"
# {"seq": 1, "state": "completed", "filename": "report.csv", "url": "https://example.com/report",
#  "received_bytes": 48211, "total_bytes": 48211, "path": "/tmp/guise-files-x7Kq2A/downloads/5f0c..."}
curl -o report.csv "$S/downloads/1/file"
```

- A session's downloads are counted from 1 (`seq`), and `GET .../downloads/{seq}` waits up to `timeout_ms` (default 30000, at most 600000) for one to end, also if it has yet to begin. So the call can follow the click at once. When the time is up it answers `504`; the session can be used for other things meanwhile.
- `state` is `completed`, `refused`, `too_large`, `failed` (the connection broke) or `deleted`; `in_progress` shows in the list only. `/file` answers `409` for anything but a completed one.
- `?max_chars=` adds the content as `text`, up to that many characters, if the file is text in UTF-8.
- However a page starts a download, it counts: a link, a new tab, a file a script makes (`blob:`, `data:`), a frame from another site, or a `navigate` to the file (`outcome` is `download`).
- `path` is where the file is on the machine `guise` runs on, under a name the browser made up. `filename` is what the site suggests: have a look at it before you make a path of it.
- `GET .../downloads` lists the last 200, the refused ones too, so that a click that led to a file can be told from one that led to nothing. In shared mode, what a frame from another site was refused is not listed, because the browser does not say whose it was. `DELETE .../downloads/{seq}` stops one or removes its file.

**Uploads** take two steps: the session is handed the file, and an element is given it.

```bash
curl -T resume.pdf "$S/files/resume.pdf"
# {"name": "resume.pdf", "size": 120334}
curl -X POST "$S/element" -H 'content-type: application/json' \
  -d '{"action": "upload", "selector": "#attach", "files": ["resume.pdf"]}'
# {"element": "<button id=\"attach\">Attach a file", "matches": 1, "x": 214.0, "y": 388.0, "chosen": ["resume.pdf"]}
```

- The element is the file field, its label, or a button that opens the file chooser. It is clicked, and the chooser is answered after about a second instead of being shown. The page gets the same trusted `input` and `change` events as from a person.
- A file field that cannot be clicked, because the page hides it (as most do), is given the files without a click: `"selector": "input[type=file]"` works on such pages.
- Several files go to a field with `multiple`; any other answers `400`. So does a field that takes a whole folder. A button that opened no chooser within `timeout_ms` answers `504`.
- Pages see the name the file was handed over under. `GET .../files` lists the files, `DELETE .../files/{name}` removes one, and a second `PUT` of the same name replaces it. They go with the session.
- **From a directory.** `--upload-root <DIR>` (or `GUISE_UPLOAD_ROOT`) lets `files` name what is in that directory (`"cv/resume.pdf"`) without handing it over. A file the session was handed comes first. Nothing outside the directory can be named, not through a symbolic link either.
- A file that a page only takes by being dragged onto it cannot be given to it. Most such places have a file field as well.

The files a session was handed may take 1024 MiB together, and its downloads as much again (`--max-session-files-mb`). A download that would go beyond that is stopped; a `PUT` answers `413`.

## Dialogs

A page that opens `alert()`, `confirm()`, `prompt()` or the "Leave site?" question of a `beforeunload` handler does nothing else until someone answers, and neither does any command sent to it. guise answers every dialog itself, so that a page cannot bring its session to a halt.

```bash
curl -X POST http://127.0.0.1:8787/v1/sessions \
  -H 'content-type: application/json' \
  -d '{"dialogs": "dismiss"}'

curl http://127.0.0.1:8787/v1/sessions/$ID/dialogs
# {"dialogs": [{"seq": 1, "type": "confirm", "message": "Delete it?",
#               "url": "https://example.com/items", "accepted": false}]}
```

- `"dialogs": "accept"` (the default) presses OK: `confirm()` gives `true` and `prompt()` the text it suggested. `"dismiss"` presses Cancel: `confirm()` gives `false` and `prompt()` gives `null`. An `alert()` is closed either way.
- "Leave site?" always gets a yes. It only comes up when the session is sent elsewhere, and a no would leave it stuck on the page.
- The answer comes 350 to 800 ms after the dialog opened. A page can time its own `alert()`, and one that returns at once was read by nobody. An `eval` that opens a dialog takes that much longer.
- Dialogs in frames and in popups the page opens are answered the same way and listed with the session's own.
- `GET /v1/sessions/{id}/dialogs` lists the last 50, oldest first. `seq` counts a session's dialogs from 1, which tells new ones from those already seen. A `prompt` also carries its `default_prompt`. The call never waits for an operation running on the session.
- The answer is the same for every dialog of a session; a single dialog cannot be answered differently, and no text can be typed into a `prompt()`.

## Cookies

A login is a handful of cookies, and the ones that matter are usually `HttpOnly`: `document.cookie` in an `eval` does not show them. These calls read and write the browser's own cookie store.

```bash
curl http://127.0.0.1:8787/v1/sessions/$ID/cookies
# {"cookies": [{"name": "sid", "value": "abc123", "domain": "example.com", "path": "/",
#               "expires": 1831969417.6, "httpOnly": true, "secure": true, "session": false,
#               "sameSite": "Lax", "priority": "Medium", ...}]}

curl -X POST http://127.0.0.1:8787/v1/sessions/$OTHER/cookies \
  -H 'content-type: application/json' \
  -d '{"cookies": [{"name": "sid", "value": "abc123", "domain": "example.com",
                    "secure": true, "httpOnly": true}]}'

curl -X DELETE http://127.0.0.1:8787/v1/sessions/$ID/cookies
```

- `GET` lists every cookie the session has, for all sites. A cookie is given the way the browser's DevTools protocol gives it (`Network.Cookie`), so the fields are camelCase, and `expires` is seconds since 1970 or `-1` for a cookie that lasts until the browser closes.
- `POST` adds cookies or replaces the ones of the same name, domain and path. What `GET` returned can be sent back as it is, to the same session later or to another one; that is how a login is carried over. Written by hand, a cookie needs a `name`, a `value` and either a `domain` or a `url` it belongs to; the rest is optional.
- A list is taken whole or not at all. `400` says what is wrong: `cookie 1: needs a `domain` or a `url` to belong to` for the second cookie of the list, or what the browser itself objected to.
- The browser has rules of its own, and these were seen with Chromium 148: a cookie whose `expires` has passed is not kept and removes the one it would have replaced (which is how a single cookie is deleted), an expiry more than 400 days ahead is cut to 400 days, and an unknown `sameSite` is dropped from the cookie. `"sameSite": "None"` without `"secure": true` would be thrown away silently, so it is refused with `400`.
- `DELETE` removes all of the session's cookies. Storage other than cookies (`localStorage`, IndexedDB) is not touched.
- In `shared` mode each session has its own cookies. In `dedicated` mode they are the browser's. With a `profile_dir`, those that have an expiry are in the profile for the next session to find; those without one end with the session, as they do when a browser is closed.
- The three calls wait for an operation running on the session, such as a navigation, to end. A page that is already loaded does not change when its cookies do; the next request carries them.

## Resource Blocking

A session can be told not to load kinds of things it has no use for. What is blocked is never asked for, so it costs no time and no proxy traffic.

```bash
curl -X POST http://127.0.0.1:8787/v1/sessions \
  -H 'content-type: application/json' \
  -d '{"blocked_resource_types": ["image", "media", "font"]}'

# Or for every session that does not say otherwise:
guise serve --block-resource-types image,media,font
```

| Kind | What it covers |
| :--- | :--- |
| `image` | Pictures in the page and in its stylesheets. |
| `media` | Audio and video, and the subtitle tracks that go with them. |
| `font` | Web fonts. |
| `stylesheet` | Stylesheets, including the ones another stylesheet imports. |
| `script` | Scripts fetched by the page, modules and what a worker imports. A script written into the page itself is no request and runs. |
| `xhr` | What scripts ask for themselves: `fetch()`, `XMLHttpRequest` and `EventSource`, in the page and in its workers. |
| `ping` | `navigator.sendBeacon()`. |
| `other` | The rest: favicons, web app manifests, the scripts workers are started from, and `<link rel="prefetch">`. |

These are the kinds the browser tells apart at the point where a request can still be refused, which are fewer than its developer tools show: there is no `fetch` apart from `xhr`. Pages and frames themselves cannot be blocked by kind; `blocked_domains` keeps out whole sites.

- The rule holds for the session's page, the frames in it (those of other sites too, which live in processes of their own), the popups it opens and the workers they start.
- A request's kind in the session's list is refused the way a content blocker refuses it (`net::ERR_BLOCKED_BY_CLIENT`). **A site can see this.** A picture that fails to load fires `error` instead of `load`, and a page that checks will know, as it knows of any visitor with an ad blocker. Blocking `image`, `media` and `font` is common among real visitors; blocking `script`, `stylesheet` or `xhr` breaks most sites.
- `"blocked_resource_types": []` in a request blocks nothing, whatever the server was started with. The session's answer on creation lists what applies, and `blocked_requests` in `GET /v1/sessions` counts what has been refused so far.
- **Not covered:** what a site's service worker or shared worker fetches itself. That includes a page's own requests when its service worker passes them on, as those of many installable web apps do: by then the browser no longer says what a request is for. WebSockets are not requests in this sense and are not affected.
- A session that blocks nothing is not touched by any of this. One that does takes about 1 ms longer per navigation, and about 4 ms more on a page with a frame from another site, measured on local pages.

## Proxies

`"proxy"` on `POST /v1/sessions` routes that session through an upstream proxy:

```bash
curl -s -X POST http://127.0.0.1:8787/v1/sessions -H 'content-type: application/json' \
  -d '{"proxy": "socks5://user:p%40ss@203.0.113.7:1080", "blocked_domains": ["doubleclick.net"]}'
```

- **Schemes**: `http://` (default port 8080), `https://` (default port 443) and `socks5://` or `socks5h://` (default port 1080). An explicit port is always used as written.
- **`https://`** is an HTTP proxy that is spoken to inside TLS, so the proxy's username and password and the names of the sites asked for cross the network encrypted. See [HTTPS proxies](#https-proxies) for whose certificate is accepted.
- **Credentials** are percent-decoded, so write `@`, `:`, `/`, `%` and spaces in a username or password as `%40`, `%3A`, `%2F`, `%25` and `%20`.
- **IPv6** proxy addresses go in brackets: `socks5://[2001:db8::7]:1080`.
- **DNS** for a SOCKS5 proxy is resolved by the proxy: host names are passed on as names, IP addresses as addresses.

Each such session gets a small proxy of its own on `127.0.0.1` that the browser talks to. When it cannot forward a request it answers the browser with an error instead of dropping the connection:

| Answer | When |
| :--- | :--- |
| `403` | The host is on the session's `blocked_domains`. |
| `502` | The upstream proxy is unreachable, rejected the configured credentials, refused the target or closed the connection; an `https://` proxy presented a certificate that is not accepted, or did not answer in TLS; or, without an upstream proxy, the target itself is unreachable. |
| `504` | The upstream proxy or the target did not answer within 15 seconds when it was connected to. Also when an HTTP upstream proxy has taken a plain `http://` request and passes on no answer within 120 seconds: whether the proxy or the site is the slow one cannot be told then, and some sites hold a request back on purpose. |
| `400` | The request is not a proxy request. |

A page load that hits one of these fails: `navigate` answers `502` with Chromium's error (`net::ERR_TUNNEL_CONNECTION_FAILED` for `https://`, `net::ERR_HTTP_RESPONSE_CODE_FAILURE` for `http://`) and adds the reason:

```json
{
  "error": "navigation to `https://example.com/` failed: net::ERR_TUNNEL_CONNECTION_FAILED",
  "proxy_error": "upstream proxy 203.0.113.7:8080 rejected the configured username and password (HTTP 407)"
}
```

The same reason is the `details` of the `Proxy-Status` header on the answer the browser received, and it is kept per session: `proxy_metrics` in `GET /v1/sessions` counts `total_requests`, `blocked_requests`, `failed_requests`, `bytes_tx` and `bytes_rx`, and carries the most recent reason as `last_error`. A broken upstream proxy is also logged as a warning, once per distinct reason. Reasons never include the proxy password.

### HTTPS proxies

```bash
guise serve --proxy-ca-file /etc/guise/proxy-ca.pem     # or GUISE_PROXY_CA_FILE; only for a proxy with a private authority
curl -s -X POST http://127.0.0.1:8787/v1/sessions -H 'content-type: application/json' \
  -d '{"proxy": "https://user:pass@proxy.example.net"}'
```

- **The proxy has to be who its certificate says.** The certificate is checked against the name or address in the proxy URL, its dates, and the public certificate authorities built into guise (Mozilla's list; the machine's own certificate store is not read). Nothing is sent to a proxy that fails the check, the credentials least of all, and there is no option that skips it: a proxy that anyone can stand in for is worse than one that says plainly it is not encrypted.
- **A proxy of your own** with a certificate from a private authority: name a PEM file with that authority's certificate (or several) in `--proxy-ca-file`. They are trusted in addition to the public ones, and only for proxies: which sites a page trusts stays the browser's business. The server does not start when the file cannot be read or holds no certificate.
- **A certificate that signs itself** can be named as its own authority if it is an ordinary server certificate. One marked as a certificate authority is refused as a server's own, and `openssl req -x509` marks them that way unless told `-addext basicConstraints=critical,CA:FALSE`. Making a small authority and a server certificate issued by it avoids the question.
- **What fails is said**, as `proxy_error` and in the log like any other proxy failure:

  | Reason | Meaning |
  | :--- | :--- |
  | `presented a certificate from an authority that is not trusted` | Not issued by a public authority or one in `--proxy-ca-file`. |
  | `presented a certificate that is for another name` | The URL names the proxy differently than its certificate does (an IP address instead of the host name, say). |
  | `presented a certificate that has expired` / `that is not valid yet` | Its dates, by this machine's clock. |
  | `did not answer in TLS` | The port speaks something else: most often a plain HTTP proxy, which is named with `http://`. |
  | `answered in TLS`, or `closed the connection without answering (an HTTPS proxy does that when it is named with http://)` | The reverse: an `http://` URL for a proxy that expects TLS. Some say so in TLS; others, Squid among them, hang up without a word, which a proxy may also do for reasons of its own. |

- **What the proxy sees** is a TLS connection made by guise, not by the browser, so its TLS fingerprint is that of a Rust program. Sites do not see this connection: to them the browser's own TLS arrives through the tunnel, as with any other proxy. A proxy that looks at how its clients speak TLS can tell that it is not being spoken to by Chrome.
- HTTP/1.1 is spoken inside the TLS. Proxies that only take HTTP/2 or HTTP/3 (`h2`, QUIC, MASQUE) are not supported.

## Time Zone and Language of the Proxy Exit

A site sees the address a visitor's requests come from and knows roughly where that is. A generated profile is on New York time and speaks American English unless told otherwise, so a session behind a proxy in Berlin claims to be in two places at once. With a lookup service configured, guise asks where each session's traffic leaves and generates the profile for that place.

```bash
guise serve --exit-lookup-url https://ipwho.is/        # or GUISE_EXIT_LOOKUP_URL

curl -s -X POST http://127.0.0.1:8787/v1/sessions -H 'content-type: application/json' \
  -d '{"proxy": "socks5://user:pass@203.0.113.7:1080"}'
# {"exit": {"ip": "203.0.113.9", "country": "DE", "timezone": "Europe/Berlin"},
#  "profile": {"locale_tz": {"timezone": "Europe/Berlin", "locale": "de-DE",
#                            "accept_language": "de-DE,de;q=0.9,en-US;q=0.8,en;q=0.7"}, ...}, ...}
```

- **Off by default.** Without `--exit-lookup-url` nothing is asked of anyone, and profiles get `America/New_York` and `en-US` unless `generate_options` names a `timezone` and `locale`. The service is one you choose and whose terms you accept; it learns the address of every proxy exit you use.
- **The question takes the session's own route.** It is sent before the browser is started, through the session's `proxy`, or directly when it has none. The answer is therefore about the address sites will see, not about the proxy server's own.
- **What a service has to answer.** A `GET` gets a JSON object back that names a time zone (`timezone` or `time_zone`, as a name such as `Europe/Berlin` or as an object with the name under `id` or `name`) and a country (`country_code`, `countryCode`, `country_code2`, or a two-letter `country`). `ip`, `query` or `ip_address` is reported as the exit's address when present. `https://ipwho.is/`, `https://ipinfo.io/json` and `http://ip-api.com/json` answered that way when tried; a URL with an access key in its query works too, and the key is kept out of logs and errors.
- **What follows the exit.** The time zone is the one the service names. The language is the one browsers in that country are usually set to (`de-DE` in Germany, `pt-BR` in Brazil, `ja-JP` in Japan; about a hundred countries are known), with `navigator.languages` and the `Accept-Language` header to match. Other countries get `en-US`: for some languages, Icelandic and Georgian among them, the browser has no data, and the rest have no one usual language.
- **What a request says itself stands.** A `timezone` in `generate_options` is kept and only the language is looked up, and the other way round. A request that names its `accept_language` has chosen its languages, so its `locale` is left alone as well. With both settled, and for a `profile` handed in whole, nothing is looked up and `exit` is `null`.
- **A lookup that fails fails the session** with `502` and the reason, before any browser is started: the proxy does not work (the same reasons as under [Proxies](#proxies)), the service did not answer within 20 seconds, answered with an error, or named no time zone or country. A session on guessed settings would be worse than none. Giving `timezone` and `locale` in the request does without the lookup.
- **One route is asked about once in five minutes.** Sessions that use the same proxy URL within that time share the answer. A proxy that hands out a new exit for every connection may therefore have moved on, within those five minutes or within one session; a time zone can only be right for a proxy that stays in one place.
- A lookup adds the time of one request through the proxy to creating a session, a few tenths of a second on a fast route.
- The position is not taken from the exit. A page that asks where its visitor is gets an answer only when the profile has one (see [Geolocation](#geolocation)).

## Language of the Browser

A browser is in a language of its own, apart from the languages it tells sites it prefers: the one its interface is in. `Intl` and `toLocaleString()` write dates and numbers in it, form controls speak it ("Fülle dieses Feld aus." under a required field left empty), and date fields are as wide as it needs.

- **A dedicated session's browser is started in the `locale` of its profile**, so every page, frame from another site, worker, service worker and window has it from its first moment. Each system has its own way: macOS takes the list of preferred languages (`-AppleLanguages`), Linux the `LANGUAGE` environment variable, Windows `--lang`. `guise profile --show-args` prints what this machine would use.
- **`Intl` names the locale as a browser in that language does**, which is by the language of its interface and not by the profile's `locale`. A German browser says `de`, in Germany and Austria alike, a Japanese one `ja`, an Australian one `en-GB`, a Mexican one `es-419`. `navigator.language` and the `Accept-Language` header are the profile's (`de-DE`).
- **Each browser is asked at its start what it came up in.** If that is not the session's language, the locale is set on its pages one by one instead, under the profile's name for it (`mt-MT`), and the log says so once. Dates and numbers are then right on the page, but frames from other sites and service workers write them the browser's way, and the browser's own words stay in its language. This happens in two cases:
  - The browser has no interface in the language. No Chromium has one in Maltese or Irish; Chrome 159 has none in Icelandic or Georgian, `fingerprint-chromium` 148 has.
  - On Linux, the browser's language packs are not installed (the `locales/*.pak` files beside the binary; Debian and Ubuntu package them separately as `chromium-l10n`). Every browser then comes up in English.
- **In shared mode** the browser is in the language of the session it was started for, and each page is given the locale of its own session.

Measured with `fingerprint-chromium` 148 and Chrome 159 on macOS, where the tests run, and with Debian's Chromium 156 on Linux started by hand in a container. Windows was not measured; a browser there is asked at its start like any other.

## Time Zone of the Browser

A time zone that is set on a page reaches the process that page runs in, and no further. A frame from another site runs in a process of its own, with the workers it starts, and tells the time zone the browser itself is in. So the browser is started in the zone of its session's profile:

- **On macOS and Linux through the `TZ` environment variable**, which a browser there takes for the zone of the machine. It is all stock Chrome has: without it, a frame from another site told where the machine really is. `guise profile --show-args` prints it under `chromium_env`.
- **`fingerprint-chromium` has `--timezone`**, on every system, and goes by the switch where both are given.
- **On Windows with stock Chrome** nothing tells the browser at its start (the variable means something else there), and frames from other sites tell the zone of the machine.
- **In shared mode** the browser is in the zone of the session it was started for. Each page is in the zone of its own session; frames from other sites are in that first zone for every session on the worker, and no longer in the machine's.
- **The zone is still set on every page** as well, so a page is right whatever became of the browser's start.
- **A zone the browser does not know is refused with `400`**, and the browser that was started for that session is not kept for others: started in a zone it does not know, a browser has none at all.
- **The browser has its own name for some zones**, as every Chrome does: `Intl` says `Asia/Calcutta` for `Asia/Kolkata`, `Europe/Kiev` for `Europe/Kyiv`, `America/Buenos_Aires` for `America/Argentina/Buenos_Aires`. The times are the same.

Measured with `fingerprint-chromium` 148 and Chrome 159 on macOS, where the tests run, and with Debian's Chromium 156 on Linux started by hand in a container. Windows was not measured.

## Geolocation

A page that asks for its visitor's position (`navigator.geolocation`) is told the one in the profile:

```bash
curl -s -X POST http://127.0.0.1:8787/v1/sessions -H 'content-type: application/json' \
  -d '{"generate_options": {"timezone": "Europe/Berlin", "locale": "de-DE",
       "geolocation": {"latitude": 52.52, "longitude": 13.405, "accuracy": 40}}}'
```

It is kept in the profile as `locale_tz.geolocation`, so a `profile` that is sent back is in the same place. `accuracy` is in metres.

- **It holds for the whole session**: every tab, every window its pages open, and any site they go on to. In shared mode each session has its own.
- **Pages need not ask.** With a position, `navigator.permissions` says `granted` for every site from the start, where an ordinary visitor's browser says `prompt` until they have answered. There is nobody to answer here, and a site that looks for it can tell. Leave the position out where no site needs it.
- **Without a position** nothing is set: headless, a page that asks is refused.
- **A page behind another one waits.** Chrome 159 answers a page only while it is the one in front, so on a tab with another over it `getCurrentPosition` gives no answer, and an `eval` that awaits one times out. This is so with and without a position; `fingerprint-chromium` 148 answers either way.
- **Frames from other sites** only get it when the page allows them to (`allow="geolocation"`), and only secure pages can ask (`https`, or `localhost`), as in any browser.
- **It is taken as given.** guise does not check that the place fits the time zone, the language or where the traffic leaves. A latitude, longitude or accuracy that cannot be one is refused with `400`.

## Input and Locale Fidelity

- **Languages**: `accept_language` may be given as a header (`fr-FR,fr;q=0.9,en;q=0.8`) or a bare list (`fr-FR,fr,en`). The browser is configured with the list and assigns the weights itself, so `navigator.languages` is `["fr-FR", "fr", "en"]` and the request header is `fr-FR,fr;q=0.9,en;q=0.8`. Generated profiles store the header that is really sent. Without `accept_language`, the list follows `locale` (`ja-JP` gives `ja-JP,ja,en-US,en`).
- **Timezone and locale**: a malformed `timezone`, `locale` or `accept_language` is rejected with `400` before a browser is started, and so is a timezone the browser does not know. They are never skipped silently, because the page would then see the host machine's own settings.
- **Moving the pointer**: `{"action": "move", "to_x": 640, "to_y": 360}` takes the pointer there from where it is, the way a hand does: along a slightly bent path, slowly at first, fastest half-way and slowing into the target. A page gets one position per frame (about every 16.7 ms, not at a fixed interval), each on a pixel of the display: whole CSS pixels on macOS, steps of 0.8 on a Windows display at 125%. The way takes as long as the distance asks for, some 250 ms for a short hop and 600 ms across the page. `from_x` and `from_y` start it somewhere else, and `steps` sets about how many positions it has (one per frame, so 30 is half a second). Before its first move the pointer is taken to rest at a random place between the top left corner and its first target.
- **Clicking**: `{"action": "click", "x": 60, "y": 40}` first moves the pointer to the place, as above, unless it is there already; it never jumps. The button goes down 50 to 160 ms after arriving and stays down for 55 to 125 ms. `button` is `left`, `right` or `middle`; `click_count: 2` is a double click, with 60 to 130 ms between the two. A click therefore takes up to a second, most of it the way there.
- **Typing rhythm**: `delay_ms` (default 55) is the pace of `type`, the average pause between two keys. The actual pauses vary around it, from about half to more than twice as long, and are longer after a space or punctuation. Keys are held for about 50 to 100 ms at the default pace and shorter when typing faster; no two are held equally long. At the default pace sixteen characters take about 2.4 seconds.
- **The wheel** is passed on as given: one event with the `delta_x` and `delta_y` of the request. Split a long scroll into several requests of about 100 each yourself.
- **Typing**: `type` presses the keys of a US keyboard with their real `key`, `code` and `keyCode`, holding Shift for capitals and shifted symbols. Characters that keyboard cannot produce (accented letters, CJK, emoji) are inserted as text without key events, as an input method would.
- **Pressing a key**: `press` takes `Enter`, `Tab`, `Backspace`, `Escape`, `Delete`, `Insert`, `Space`, the arrow keys, `Home`, `End`, `PageUp`, `PageDown`, `F1`-`F12`, or a single US-keyboard character. Any other name answers `400`.

## Persistent Profiles

Start the server with a directory to keep profiles in, then pass a name inside it as `profile_dir` to `POST /v1/sessions` to keep an identity's cookies, `localStorage` and IndexedDB between sessions:

```bash
guise serve --profile-root /var/lib/guise/profiles   # or GUISE_PROFILE_ROOT

curl -X POST http://127.0.0.1:8787/v1/sessions \
  -H 'content-type: application/json' \
  -d '{"generate_options": {"seed": 1000}, "profile_dir": "account-1"}'
```

- `profile_dir` is a name or relative path (`team-a/account-1`) under `--profile-root`. An absolute path, `..`, or a symbolic link that leads out of the root answers `400`, and so does any `profile_dir` when the server has no `--profile-root`. Clients therefore cannot open other directories of the host as a browser profile, your own Chrome profile for one.

- The session gets a browser process of its own (also in `shared` mode) and runs in that browser's default context, so its data is written to the directory. The response and `GET /v1/sessions` report `"persistent": true`.
- The directory is created if missing and is never deleted. Use it with the same identity every time, so that the stored cookies keep meeting the same fingerprint: send back the `profile` the first session returned (see [Generated Devices](#generated-devices)), or at least the same seed.
- One session per directory: a second request for a directory that is in use answers `409`, as does a directory that another browser process has open. A path that cannot be created or is not a directory answers `400`.
- On Windows the directory has to be on a drive (not a network share), with a path of at most 256 characters and without a name Windows reserves (`aux`, `con`, …). Anything else answers `400`, because a browser keeps no cookies there.
- Data is saved when the session is closed (`DELETE`, idle TTL or server shutdown): the browser is asked to exit normally and is given 10 seconds before it is killed. If the browser crashes or is killed, cookies and `localStorage` written in the last moments can be lost.
- Cookies without an expiry date (session cookies) are not kept, the same as when a regular browser is restarted.
- A `proxy` or `blocked_domains` setting applies to the whole browser process of that session.

## Security

A session is a browser running on the host with the rights of the user who started `guise`, so the control API is as sensitive as a shell on that machine.

- **Authentication.** `--api-token <TOKEN>` (or `GUISE_API_TOKEN`) makes every `/v1` and `/mcp` request require `Authorization: Bearer <TOKEN>`; anything else answers `401`. `GET /health` stays open for liveness probes. Use a long random token (`openssl rand -hex 32`); prefer the environment variable, since command-line arguments are visible to other users of the machine. Traffic is plain HTTP: put a TLS-terminating proxy in front when the token crosses a network.
- **Non-loopback addresses need a token.** `guise serve --bind 0.0.0.0:8787` without one refuses to start. `--allow-unauthenticated` overrides that for networks you fully trust.
- **Loopback without a token** (the default) answers only requests addressed to `localhost`, `127.0.0.1` or `[::1]`; another `Host` answers `403`. That stops a web page open in a browser on the same machine from reaching the API through DNS rebinding. Behind a reverse proxy or port forward that sends another host name, set a token.
- **Web URLs only.** Sessions navigate to `http`, `https`, `data`, `blob` and `javascript` URLs and `about:blank`. `file://`, `view-source:`, `chrome://` and custom protocols answer `403`, because they read the host's files, expose browser internals or launch installed applications. `--allow-local-urls` lifts this and lets API clients read local files.
- **Downloads are not saved** unless a session asks for it, and never in the downloads folder of the user running `guise`: they go to a temporary directory only that user can read, up to `--max-session-files-mb`, and are never opened or run. Treat them as what they are, files from strangers.
- **Pages get no files of this machine** beyond those a client handed to the session, unless `--upload-root` names a directory. Whoever uses the API, a model included, can then send anything in it to any site: make one for the purpose.
- **Profiles stay under `--profile-root`** (see [Persistent profiles](#persistent-profiles)).
- **`guise mcp` has no network face.** Whoever starts it is its only client. The limits on what sessions may reach (web URLs only, profiles under `--profile-root`) apply to its tools as they do to the API.

What this does not cover: each browser's DevTools port and each session's proxy bridge listen on `127.0.0.1` without credentials, so other local users of a shared machine can reach them. Run `guise` on a host, container or VM that only you can log in to.

## Operational Behaviour

- **Capacity and queueing**: when every slot is taken, `POST /v1/sessions` waits up to `--acquire-timeout-secs` (default 30, `0` fails immediately) for one to free up, then answers `503`. `GET /health` reports the queue length as `pool.waiting_requests`. Concurrent requests that arrive while a shared worker is still starting wait for it instead of failing.
- **Abandoned requests**: session setup keeps running if the client disconnects mid-request; the half-built session is torn down and its slot returned to the pool. Once the answer with the `session_id` has been sent, the session is the client's: it stays until it is deleted or has been idle for `--session-idle-ttl-secs`, also when the client left without reading the answer.
- **Deleting a busy session**: `DELETE /v1/sessions/{id}` takes effect at once, even in the middle of a navigation. The request that was running on the session, and any queued behind it, answer `410 Gone`.
- **Browser crashes**: a session whose browser has died is closed automatically (within about 2 seconds, or on its next request). Requests against it answer `410 Gone`, after that `404`. Its capacity is released, so a replacement can be created right away.
- **Page crashes**: when only the process of a page dies, the session and its other pages go on. Whatever the page is asked for answers `502` with `the page has crashed` at once, also what it was busy with, until it is loaded again with `navigate`, `reload` or `back`. It is then who it was before.
- **Shutdown**: `SIGINT`, `SIGTERM` and `SIGHUP` (on Windows Ctrl-C and Ctrl-Break) all stop the server gracefully: queued requests get `503`, also those whose browser is still starting, requests on a session get `410`, every browser process tree is killed and ephemeral profile directories are removed. A client that has not sent the whole of its request, or not taken the whole of its answer, is given 3 seconds more. A `SIGKILL` of `guise` itself cannot be intercepted; on macOS and Windows the browsers it started keep running in that case.
- **Profile directories of closed sessions**: a temporary profile directory is removed when its browser has been killed and the last of its helper processes is gone. Those die a moment after the browser and may still be writing, so a removal that fails is tried again for about a second and a half. A directory that could not be removed after that is named in a warning in the log and left where it is.
- **Browser inspection**: telling `fingerprint-chromium` from stock Chromium means reading the whole binary, so the result is kept and reused for every later launch. A browser that is updated or replaced while the server runs (its size or modification time changes) is inspected again at the next launch.
- **Large CDP messages**: responses up to 256 MiB are accepted (for example big `eval` results). Chromium does not deliver anything larger; such a call times out with `502` and the session stays usable.

## Development

```bash
cargo test --workspace                     # unit tests, and the CLI, API and MCP tests that need no browser
cargo clippy --workspace --all-targets
cargo fmt --all --check

# End-to-end tests that drive a real browser through the HTTP API and the MCP tools
GUISE_BROWSER_PATH=/path/to/fingerprint-chromium \
  cargo test -p guise-cli --test browser -- --ignored
```

All of them pass on macOS (Apple silicon) and on Linux (Debian 13, ARM). On another machine, or from a Mac, Linux can be had in a container. The tests expect the language packs, which Debian packages separately, and the browser's sandbox needs what Docker's default seccomp profile keeps from it:

```bash
docker run -it --init --shm-size 2g --security-opt seccomp=unconfined -v "$PWD":/src:ro rust:1.95-trixie bash
apt-get update && apt-get install -y chromium chromium-l10n
useradd -m tester && cp -r /src /work && chown -R tester /work && su tester
cd /work && export PATH=/usr/local/cargo/bin:$PATH CARGO_HOME=/home/tester/.cargo CARGO_TARGET_DIR=/home/tester/target
GUISE_BROWSER_PATH=/usr/bin/chromium cargo test -p guise-cli --test browser -- --ignored --test-threads 5
```

The end-to-end tests are ignored by default because they need a Chromium on the machine. Without `GUISE_BROWSER_PATH` they use the first installed Chrome or Chromium; what only the patched browser can do (the claimed platform, GPU and memory) is then not checked. Each test starts a `guise serve` of its own on a free loopback port (or a `guise mcp` at the end of a pipe), with local stand-ins for the web site and the proxy, and stops it when it ends.

## License

SPDX-License-Identifier: BSD-3-Clause. See [LICENSE](LICENSE).
