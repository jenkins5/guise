use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use guise_profile::ContextOverride;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::debug;

use crate::error::CdpError;
use crate::transport::CdpTransport;

const DEFAULT_CMD_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Middle,
    Right,
}

impl MouseButton {
    fn as_cdp_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Middle => "middle",
            Self::Right => "right",
        }
    }
}

/// Browser-level stealth CDP client.
#[derive(Clone)]
pub struct StealthCdpClient {
    transport: Arc<CdpTransport>,
}

impl StealthCdpClient {
    pub async fn connect(ws_url: &str) -> Result<Self, CdpError> {
        let transport = CdpTransport::connect(ws_url).await?;
        Ok(Self {
            transport: Arc::new(transport),
        })
    }

    /// Returns `true` once the connection to the browser is gone; it never recovers.
    pub fn is_closed(&self) -> bool {
        self.transport.is_closed()
    }

    pub async fn browser_command(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, CdpError> {
        self.transport
            .send_command(None, method, params, DEFAULT_CMD_TIMEOUT)
            .await
    }

    /// Creates an isolated Chromium `BrowserContext` (separate cookies, storage, and optional proxy).
    pub async fn create_browser_context(
        &self,
        proxy_server: Option<&str>,
    ) -> Result<String, CdpError> {
        let mut params = json!({
            "disposeOnDetach": true
        });
        if let Some(proxy) = proxy_server {
            params["proxyServer"] = Value::String(proxy.to_string());
        }

        let res = self
            .browser_command("Target.createBrowserContext", Some(params))
            .await?;
        res.get("browserContextId")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| CdpError::UnexpectedResponse("missing browserContextId".to_string()))
    }

    pub async fn dispose_browser_context(&self, browser_context_id: &str) -> Result<(), CdpError> {
        let _ = self
            .browser_command(
                "Target.disposeBrowserContext",
                Some(json!({ "browserContextId": browser_context_id })),
            )
            .await?;
        Ok(())
    }

    pub async fn create_target(
        &self,
        url: &str,
        browser_context_id: Option<&str>,
    ) -> Result<String, CdpError> {
        let mut params = json!({ "url": url });
        if let Some(ctx) = browser_context_id {
            params["browserContextId"] = Value::String(ctx.to_string());
        }
        let res = self
            .browser_command("Target.createTarget", Some(params))
            .await?;
        res.get("targetId")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| CdpError::UnexpectedResponse("missing targetId".to_string()))
    }

    /// Lists the open page targets (tabs) of the browser, across all contexts.
    pub async fn page_targets(&self) -> Result<Vec<PageTarget>, CdpError> {
        let res = self.browser_command("Target.getTargets", None).await?;
        let infos = res
            .get("targetInfos")
            .and_then(Value::as_array)
            .ok_or_else(|| CdpError::UnexpectedResponse("missing targetInfos".to_string()))?;
        Ok(infos
            .iter()
            .filter(|info| info.get("type").and_then(Value::as_str) == Some("page"))
            .filter_map(|info| {
                Some(PageTarget {
                    target_id: info.get("targetId")?.as_str()?.to_string(),
                    browser_context_id: info
                        .get("browserContextId")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                })
            })
            .collect())
    }

    /// Asks the browser to exit normally (`Browser.close`), which lets it write cookies and
    /// storage to its profile directory. Waits at most `wait` for the acknowledgement; the
    /// caller is expected to wait for the process to exit afterwards.
    pub async fn close_browser(&self, wait: Duration) -> Result<(), CdpError> {
        self.transport
            .send_command(None, "Browser.close", None, wait)
            .await
            .map(|_| ())
    }

    pub async fn close_target(&self, target_id: &str) -> Result<(), CdpError> {
        let _ = self
            .browser_command("Target.closeTarget", Some(json!({ "targetId": target_id })))
            .await?;
        Ok(())
    }

    /// Attaches to a target using flat session multiplexing (`flatten: true`).
    pub async fn attach_flat(
        &self,
        target_id: &str,
        browser_context_id: Option<String>,
    ) -> Result<TargetSession, CdpError> {
        let res = self
            .browser_command(
                "Target.attachToTarget",
                Some(json!({
                    "targetId": target_id,
                    "flatten": true
                })),
            )
            .await?;
        let session_id = res
            .get("sessionId")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| CdpError::UnexpectedResponse("missing sessionId".to_string()))?;

        Ok(TargetSession {
            transport: Arc::clone(&self.transport),
            session_id,
            target_id: target_id.to_string(),
            browser_context_id,
        })
    }
}

/// Which page-level identity overrides `TargetSession::apply_context_override` installs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverrideScope {
    /// Override the user agent, `navigator.platform`, languages and client hints.
    pub user_agent: bool,
    /// Override the screen and viewport size. This pins the window to the viewport, so
    /// `outerHeight` equals `innerHeight` and `screen.availHeight` equals `screen.height`.
    pub device_metrics: bool,
}

impl OverrideScope {
    /// Everything, for a page whose browser process serves other identities too.
    pub const ALL: Self = Self {
        user_agent: true,
        device_metrics: true,
    };
}

/// An open page (tab) as reported by `Target.getTargets`.
#[derive(Debug, Clone)]
pub struct PageTarget {
    pub target_id: String,
    pub browser_context_id: Option<String>,
}

/// Multiplexed CDP session attached to a single page target.
#[derive(Clone)]
pub struct TargetSession {
    transport: Arc<CdpTransport>,
    session_id: String,
    target_id: String,
    browser_context_id: Option<String>,
}

impl TargetSession {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn target_id(&self) -> &str {
        &self.target_id
    }

    pub fn browser_context_id(&self) -> Option<&str> {
        self.browser_context_id.as_deref()
    }

    pub async fn send(&self, method: &str, params: Option<Value>) -> Result<Value, CdpError> {
        self.transport
            .send_command(Some(&self.session_id), method, params, DEFAULT_CMD_TIMEOUT)
            .await
    }

    /// Enables only the `Page` domain (never `Runtime.enable`).
    pub async fn enable_page(&self) -> Result<(), CdpError> {
        let _ = self.send("Page.enable", None).await?;
        Ok(())
    }

    /// Applies the parts of a profile that `scope` asks for to this page via CDP
    /// `Emulation` APIs. Timezone, locale and core count are always applied.
    ///
    /// These overrides reach only this page (and the workers of its process), not popups
    /// or service workers, so whatever the browser can be given on its command line
    /// instead is better left out of `scope`.
    pub async fn apply_context_override(
        &self,
        ov: &ContextOverride,
        scope: OverrideScope,
    ) -> Result<(), CdpError> {
        if scope.user_agent {
            let _ = self
                .send(
                    "Emulation.setUserAgentOverride",
                    Some(json!({
                        "userAgent": ov.user_agent,
                        "acceptLanguage": ov.accept_language,
                        "platform": ov.platform,
                        // Without the metadata the browser drops its `Sec-CH-UA` headers.
                        "userAgentMetadata": serde_json::to_value(&ov.user_agent_metadata)?
                    })),
                )
                .await?;
        }

        if scope.device_metrics {
            let _ = self
                .send(
                    "Emulation.setDeviceMetricsOverride",
                    Some(json!({
                        "width": ov.viewport_width,
                        "height": ov.viewport_height,
                        "screenWidth": ov.screen_width,
                        "screenHeight": ov.screen_height,
                        "deviceScaleFactor": ov.device_scale_factor,
                        "mobile": false
                    })),
                )
                .await?;
        }

        // Timezone and locale must not be skipped on failure: the page would then see the
        // host machine's own timezone or locale instead of the profile's.
        self.send(
            "Emulation.setTimezoneOverride",
            Some(json!({ "timezoneId": ov.timezone })),
        )
        .await
        .map_err(|err| rejected_override("timezone", &ov.timezone, err))?;

        self.send(
            "Emulation.setLocaleOverride",
            Some(json!({ "locale": ov.locale })),
        )
        .await
        .map_err(|err| rejected_override("locale", &ov.locale, err))?;

        if let Err(err) = self
            .send(
                "Emulation.setHardwareConcurrencyOverride",
                Some(json!({ "hardwareConcurrency": ov.hardware_concurrency })),
            )
            .await
        {
            debug!("Emulation.setHardwareConcurrencyOverride skipped: {err}");
        }

        Ok(())
    }

    /// Navigates to `url` and waits for `Page.loadEventFired` up to `wait_timeout`.
    pub async fn navigate(&self, url: &str, wait_timeout: Duration) -> Result<Value, CdpError> {
        let mut events = self.transport.subscribe();
        let nav_res = self
            .send("Page.navigate", Some(json!({ "url": url })))
            .await?;

        let deadline = tokio::time::Instant::now() + wait_timeout;
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Ok(ev))
                    if ev.session_id.as_deref() == Some(&self.session_id)
                        && ev.method == "Page.loadEventFired" =>
                {
                    return Ok(nav_res);
                }
                Ok(Ok(_)) => continue,
                Ok(Err(_)) | Err(_) => break,
            }
        }

        Ok(nav_res)
    }

    /// Evaluates JavaScript inside a dedicated isolated world (`Page.createIsolatedWorld`),
    /// avoiding `Runtime.enable` and leaving the page's main world untouched.
    pub async fn eval_isolated(&self, expression: &str) -> Result<Value, CdpError> {
        let frame_tree = self.send("Page.getFrameTree", None).await?;
        let frame_id = frame_tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .ok_or_else(|| CdpError::UnexpectedResponse("missing root frame id".to_string()))?;

        let world = self
            .send(
                "Page.createIsolatedWorld",
                Some(json!({
                    "frameId": frame_id,
                    "worldName": "guise_isolated",
                    "grantUniveralAccess": false
                })),
            )
            .await?;
        let context_id = world
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or_else(|| {
                CdpError::UnexpectedResponse("missing executionContextId".to_string())
            })?;

        let eval = self
            .send(
                "Runtime.evaluate",
                Some(json!({
                    "expression": expression,
                    "contextId": context_id,
                    "returnByValue": true,
                    "awaitPromise": true
                })),
            )
            .await?;

        if let Some(exc) = eval.get("exceptionDetails") {
            return Err(CdpError::Protocol {
                code: -32000,
                message: format!("JS exception: {exc}"),
            });
        }

        Ok(eval
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub async fn screenshot_png(&self) -> Result<Vec<u8>, CdpError> {
        let res = self
            .send(
                "Page.captureScreenshot",
                Some(json!({ "format": "png" })),
            )
            .await?;
        let data = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| CdpError::UnexpectedResponse("missing screenshot data".to_string()))?;
        BASE64
            .decode(data)
            .map_err(|e| CdpError::UnexpectedResponse(format!("invalid base64 png: {e}")))
    }

    /// Dispatches a smooth quadratic-Bezier mouse path paced at ~125 Hz (8 ms per tick).
    pub async fn human_move_mouse(
        &self,
        from: (f64, f64),
        to: (f64, f64),
        steps: usize,
    ) -> Result<(), CdpError> {
        let steps = steps.max(4);
        let ctrl_x = (from.0 + to.0) * 0.5 + (to.1 - from.1) * 0.12;
        let ctrl_y = (from.1 + to.1) * 0.5 - (to.0 - from.0) * 0.12;

        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let inv = 1.0 - t;
            let x = inv * inv * from.0 + 2.0 * inv * t * ctrl_x + t * t * to.0;
            let y = inv * inv * from.1 + 2.0 * inv * t * ctrl_y + t * t * to.1;

            let _ = self
                .send(
                    "Input.dispatchMouseEvent",
                    Some(json!({
                        "type": "mouseMoved",
                        "x": x,
                        "y": y
                    })),
                )
                .await?;
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
        Ok(())
    }

    /// Performs a realistic mouse click (move -> mousePressed -> short hold -> mouseReleased).
    pub async fn human_click(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        click_count: u32,
    ) -> Result<(), CdpError> {
        let count = click_count.max(1);
        let btn = button.as_cdp_str();

        let _ = self
            .send(
                "Input.dispatchMouseEvent",
                Some(json!({
                    "type": "mouseMoved",
                    "x": x,
                    "y": y
                })),
            )
            .await?;

        for n in 1..=count {
            let _ = self
                .send(
                    "Input.dispatchMouseEvent",
                    Some(json!({
                        "type": "mousePressed",
                        "x": x,
                        "y": y,
                        "button": btn,
                        "clickCount": n
                    })),
                )
                .await?;
            tokio::time::sleep(Duration::from_millis(35)).await;
            let _ = self
                .send(
                    "Input.dispatchMouseEvent",
                    Some(json!({
                        "type": "mouseReleased",
                        "x": x,
                        "y": y,
                        "button": btn,
                        "clickCount": n
                    })),
                )
                .await?;
            if n < count {
                tokio::time::sleep(Duration::from_millis(55)).await;
            }
        }
        Ok(())
    }

    /// Dispatches a native mouse wheel scroll event at `(x, y)`.
    pub async fn mouse_wheel(
        &self,
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
    ) -> Result<(), CdpError> {
        let _ = self
            .send(
                "Input.dispatchMouseEvent",
                Some(json!({
                    "type": "mouseWheel",
                    "x": x,
                    "y": y,
                    "deltaX": delta_x,
                    "deltaY": delta_y
                })),
            )
            .await?;
        Ok(())
    }

    /// Presses one key: a named key (`Enter`, `Tab`, `Backspace`, `Escape`, `ArrowDown`,
    /// `F5`, ...) or a single character found on a US keyboard (`a`, `A`, `?`).
    /// Fails with `CdpError::UnsupportedKey` for anything else.
    pub async fn press_key(&self, key_name: &str) -> Result<(), CdpError> {
        if let Some(named) = named_key(key_name) {
            return self.press_named(named).await;
        }
        let mut chars = key_name.chars();
        if let (Some(ch), None) = (chars.next(), chars.next())
            && let Some(key) = us_layout_key(ch)
        {
            let mut shift_held = false;
            let typed = self.type_layout_key(ch, key, &mut shift_held).await;
            return self.release_shift(&mut shift_held).await.and(typed);
        }
        Err(CdpError::UnsupportedKey(key_name.to_string()))
    }

    async fn press_named(&self, named: NamedKey) -> Result<(), CdpError> {
        let mut down = json!({
            "type": if named.text.is_some() { "keyDown" } else { "rawKeyDown" },
            "key": named.key,
            "code": named.code,
            "windowsVirtualKeyCode": named.vk
        });
        if let Some(t) = named.text {
            down["text"] = Value::String(t.to_string());
            down["unmodifiedText"] = Value::String(t.to_string());
        }
        let _ = self.send("Input.dispatchKeyEvent", Some(down)).await?;
        tokio::time::sleep(Duration::from_millis(25)).await;
        let _ = self
            .send(
                "Input.dispatchKeyEvent",
                Some(json!({
                    "type": "keyUp",
                    "key": named.key,
                    "code": named.code,
                    "windowsVirtualKeyCode": named.vk
                })),
            )
            .await?;
        Ok(())
    }

    /// Types text the way a person on a US keyboard would.
    ///
    /// Characters on that keyboard are sent as key presses with their real `key`, `code`
    /// and key code, holding Shift for capitals and shifted symbols. Characters that have
    /// no key there (accented letters, CJK, emoji) are inserted as text without key events,
    /// as an input method or the emoji picker would.
    pub async fn human_type(&self, text: &str, delay_ms: u64) -> Result<(), CdpError> {
        let delay = Duration::from_millis(delay_ms.max(10));
        let mut shift_held = false;
        let typed = self.type_text(text, delay, &mut shift_held).await;
        // Also on failure, so a broken run does not leave Shift stuck down in the page.
        self.release_shift(&mut shift_held).await.and(typed)
    }

    async fn type_text(
        &self,
        text: &str,
        delay: Duration,
        shift_held: &mut bool,
    ) -> Result<(), CdpError> {
        for ch in text.chars() {
            match ch {
                '\r' => continue,
                '\n' | '\t' => {
                    self.release_shift(shift_held).await?;
                    let name = if ch == '\n' { "Enter" } else { "Tab" };
                    self.press_named(named_key(name).expect("built-in key")).await?;
                }
                _ => match us_layout_key(ch) {
                    Some(key) => self.type_layout_key(ch, key, shift_held).await?,
                    None => {
                        self.release_shift(shift_held).await?;
                        let _ = self
                            .send("Input.insertText", Some(json!({ "text": ch.to_string() })))
                            .await?;
                    }
                },
            }
            tokio::time::sleep(delay).await;
        }
        Ok(())
    }

    /// Presses and releases the key that produces `ch`, pressing or releasing Shift first
    /// when the key needs a different Shift state than the current one.
    async fn type_layout_key(
        &self,
        ch: char,
        key: LayoutKey,
        shift_held: &mut bool,
    ) -> Result<(), CdpError> {
        if key.shift && !*shift_held {
            self.shift_event("rawKeyDown", SHIFT_MODIFIER).await?;
            *shift_held = true;
            tokio::time::sleep(Duration::from_millis(30)).await;
        } else if !key.shift {
            self.release_shift(shift_held).await?;
        }

        let modifiers = if key.shift { SHIFT_MODIFIER } else { 0 };
        let text = ch.to_string();
        let _ = self
            .send(
                "Input.dispatchKeyEvent",
                Some(json!({
                    "type": "keyDown",
                    "key": text,
                    "code": key.code,
                    "text": text,
                    "unmodifiedText": text,
                    "modifiers": modifiers,
                    "windowsVirtualKeyCode": key.vk
                })),
            )
            .await?;
        tokio::time::sleep(Duration::from_millis(18)).await;
        let _ = self
            .send(
                "Input.dispatchKeyEvent",
                Some(json!({
                    "type": "keyUp",
                    "key": text,
                    "code": key.code,
                    "modifiers": modifiers,
                    "windowsVirtualKeyCode": key.vk
                })),
            )
            .await?;
        Ok(())
    }

    async fn release_shift(&self, shift_held: &mut bool) -> Result<(), CdpError> {
        if !*shift_held {
            return Ok(());
        }
        *shift_held = false;
        self.shift_event("keyUp", 0).await
    }

    async fn shift_event(&self, kind: &str, modifiers: u32) -> Result<(), CdpError> {
        let _ = self
            .send(
                "Input.dispatchKeyEvent",
                Some(json!({
                    "type": kind,
                    "key": "Shift",
                    "code": "ShiftLeft",
                    "location": 1,
                    "modifiers": modifiers,
                    "windowsVirtualKeyCode": 16
                })),
            )
            .await?;
        Ok(())
    }
}

/// Reports a value the browser refused as such; any other failure is passed through.
fn rejected_override(field: &'static str, value: &str, err: CdpError) -> CdpError {
    match err {
        CdpError::Protocol { message, .. } if message.to_ascii_lowercase().contains("invalid") => {
            CdpError::InvalidOverride {
                field,
                value: value.to_string(),
                reason: message,
            }
        }
        other => other,
    }
}

/// CDP bit for the Shift modifier.
const SHIFT_MODIFIER: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NamedKey {
    key: &'static str,
    code: &'static str,
    vk: u32,
    /// Text the key inserts, for keys that produce a character.
    text: Option<&'static str>,
}

fn named_key(name: &str) -> Option<NamedKey> {
    let (key, code, vk, text) = match name {
        "Enter" => ("Enter", "Enter", 13, Some("\r")),
        "Tab" => ("Tab", "Tab", 9, None),
        "Backspace" => ("Backspace", "Backspace", 8, None),
        "Escape" => ("Escape", "Escape", 27, None),
        "Delete" => ("Delete", "Delete", 46, None),
        "Insert" => ("Insert", "Insert", 45, None),
        "ArrowUp" => ("ArrowUp", "ArrowUp", 38, None),
        "ArrowDown" => ("ArrowDown", "ArrowDown", 40, None),
        "ArrowLeft" => ("ArrowLeft", "ArrowLeft", 37, None),
        "ArrowRight" => ("ArrowRight", "ArrowRight", 39, None),
        "Home" => ("Home", "Home", 36, None),
        "End" => ("End", "End", 35, None),
        "PageUp" => ("PageUp", "PageUp", 33, None),
        "PageDown" => ("PageDown", "PageDown", 34, None),
        "Space" | " " => (" ", "Space", 32, Some(" ")),
        "F1" => ("F1", "F1", 112, None),
        "F2" => ("F2", "F2", 113, None),
        "F3" => ("F3", "F3", 114, None),
        "F4" => ("F4", "F4", 115, None),
        "F5" => ("F5", "F5", 116, None),
        "F6" => ("F6", "F6", 117, None),
        "F7" => ("F7", "F7", 118, None),
        "F8" => ("F8", "F8", 119, None),
        "F9" => ("F9", "F9", 120, None),
        "F10" => ("F10", "F10", 121, None),
        "F11" => ("F11", "F11", 122, None),
        "F12" => ("F12", "F12", 123, None),
        _ => return None,
    };
    Some(NamedKey {
        key,
        code,
        vk,
        text,
    })
}

/// The physical key, and Shift state, that produce a character on a US keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LayoutKey {
    code: &'static str,
    /// Windows virtual key code, which is what `KeyboardEvent.keyCode` reports.
    vk: u32,
    shift: bool,
}

/// Non-letter keys of a US keyboard: (plain character, shifted character, code, key code).
const US_SYMBOL_KEYS: &[(char, char, &str, u32)] = &[
    ('`', '~', "Backquote", 192),
    ('1', '!', "Digit1", 49),
    ('2', '@', "Digit2", 50),
    ('3', '#', "Digit3", 51),
    ('4', '$', "Digit4", 52),
    ('5', '%', "Digit5", 53),
    ('6', '^', "Digit6", 54),
    ('7', '&', "Digit7", 55),
    ('8', '*', "Digit8", 56),
    ('9', '(', "Digit9", 57),
    ('0', ')', "Digit0", 48),
    ('-', '_', "Minus", 189),
    ('=', '+', "Equal", 187),
    ('[', '{', "BracketLeft", 219),
    (']', '}', "BracketRight", 221),
    ('\\', '|', "Backslash", 220),
    (';', ':', "Semicolon", 186),
    ('\'', '"', "Quote", 222),
    (',', '<', "Comma", 188),
    ('.', '>', "Period", 190),
    ('/', '?', "Slash", 191),
];

const US_LETTER_CODES: [&str; 26] = [
    "KeyA", "KeyB", "KeyC", "KeyD", "KeyE", "KeyF", "KeyG", "KeyH", "KeyI", "KeyJ", "KeyK", "KeyL",
    "KeyM", "KeyN", "KeyO", "KeyP", "KeyQ", "KeyR", "KeyS", "KeyT", "KeyU", "KeyV", "KeyW", "KeyX",
    "KeyY", "KeyZ",
];

/// Looks up the key for `ch` on a US keyboard; `None` if the layout cannot produce it.
fn us_layout_key(ch: char) -> Option<LayoutKey> {
    if ch.is_ascii_alphabetic() {
        let upper = ch.to_ascii_uppercase();
        return Some(LayoutKey {
            code: US_LETTER_CODES[(upper as u8 - b'A') as usize],
            vk: upper as u32,
            shift: ch.is_ascii_uppercase(),
        });
    }
    if ch == ' ' {
        return Some(LayoutKey {
            code: "Space",
            vk: 32,
            shift: false,
        });
    }
    US_SYMBOL_KEYS
        .iter()
        .find_map(|&(plain, shifted, code, vk)| {
            (ch == plain || ch == shifted).then_some(LayoutKey {
                code,
                vk,
                shift: ch == shifted,
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_printable_ascii_character_has_a_real_key() {
        for ch in ' '..='~' {
            let key = us_layout_key(ch).unwrap_or_else(|| panic!("no key for {ch:?}"));
            assert!(!key.code.is_empty() && key.vk != 0, "{ch:?}: {key:?}");
        }
    }

    #[test]
    fn maps_characters_to_their_key_and_shift_state() {
        let key = |ch| us_layout_key(ch).map(|k| (k.code, k.vk, k.shift));
        assert_eq!(key('a'), Some(("KeyA", 65, false)));
        assert_eq!(key('A'), Some(("KeyA", 65, true)));
        assert_eq!(key('5'), Some(("Digit5", 53, false)));
        assert_eq!(key('%'), Some(("Digit5", 53, true)));
        assert_eq!(key('!'), Some(("Digit1", 49, true)));
        assert_eq!(key('['), Some(("BracketLeft", 219, false)));
        assert_eq!(key('{'), Some(("BracketLeft", 219, true)));
        assert_eq!(key('"'), Some(("Quote", 222, true)));
        assert_eq!(key('~'), Some(("Backquote", 192, true)));
        assert_eq!(key(' '), Some(("Space", 32, false)));
    }

    #[test]
    fn characters_without_a_us_key_are_not_given_a_made_up_one() {
        for ch in ['é', 'ñ', '你', '😀', '€', '\u{7f}'] {
            assert_eq!(us_layout_key(ch), None, "{ch:?}");
        }
    }

    #[test]
    fn knows_named_keys_and_rejects_unknown_names() {
        let enter = named_key("Enter").unwrap();
        assert_eq!((enter.key, enter.code, enter.vk, enter.text), ("Enter", "Enter", 13, Some("\r")));
        assert_eq!(named_key("F5").map(|k| k.vk), Some(116));
        assert_eq!(named_key("Space").map(|k| k.code), Some("Space"));
        assert_eq!(named_key("NoSuchKey"), None);
        assert_eq!(named_key("enter"), None);
    }

    #[test]
    fn only_a_refused_value_counts_as_an_invalid_override() {
        let refused = rejected_override(
            "timezone",
            "Not/AZone",
            CdpError::Protocol {
                code: -32602,
                message: "Invalid timezone id".to_string(),
            },
        );
        assert!(matches!(
            refused,
            CdpError::InvalidOverride { field: "timezone", .. }
        ));
        assert!(matches!(
            rejected_override("timezone", "UTC", CdpError::Closed),
            CdpError::Closed
        ));
    }
}
