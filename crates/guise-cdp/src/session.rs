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

    /// Applies Phase-1 context-level overrides via CDP `Emulation` APIs.
    ///
    /// In Phase 2, Per-Context C++ patches will consume `ContextOverride` directly
    /// inside Blink/V8 without needing CDP emulation calls.
    pub async fn apply_context_override(&self, ov: &ContextOverride) -> Result<(), CdpError> {
        let _ = self
            .send(
                "Emulation.setUserAgentOverride",
                Some(json!({
                    "userAgent": ov.user_agent,
                    "acceptLanguage": ov.accept_language,
                    "platform": ov.platform
                })),
            )
            .await?;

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

        if let Err(err) = self
            .send(
                "Emulation.setTimezoneOverride",
                Some(json!({ "timezoneId": ov.timezone })),
            )
            .await
        {
            debug!("Emulation.setTimezoneOverride skipped: {err}");
        }

        if let Err(err) = self
            .send(
                "Emulation.setLocaleOverride",
                Some(json!({ "locale": ov.locale })),
            )
            .await
        {
            debug!("Emulation.setLocaleOverride skipped: {err}");
        }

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

    /// Presses a named special key (`Enter`, `Tab`, `Backspace`, `Escape`, `ArrowDown`, etc.)
    /// with realistic DOM `key`, `code`, and `windowsVirtualKeyCode` fields.
    pub async fn press_key(&self, key_name: &str) -> Result<(), CdpError> {
        let (key, code, vk, text) = map_named_key(key_name);
        let mut down = json!({
            "type": if text.is_some() { "keyDown" } else { "rawKeyDown" },
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk
        });
        if let Some(t) = text {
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
                    "key": key,
                    "code": code,
                    "windowsVirtualKeyCode": vk,
                    "nativeVirtualKeyCode": vk
                })),
            )
            .await?;
        Ok(())
    }

    /// Types text key-by-key with full `key`, `code`, and `windowsVirtualKeyCode` metadata.
    pub async fn human_type(&self, text: &str, delay_ms: u64) -> Result<(), CdpError> {
        let delay = Duration::from_millis(delay_ms.max(10));
        for ch in text.chars() {
            if ch == '\n' {
                self.press_key("Enter").await?;
                tokio::time::sleep(delay).await;
                continue;
            }
            let (key, code, vk, modifiers) = map_char_key(ch);
            let s = ch.to_string();
            let _ = self
                .send(
                    "Input.dispatchKeyEvent",
                    Some(json!({
                        "type": "keyDown",
                        "key": key,
                        "code": code,
                        "text": s,
                        "unmodifiedText": s,
                        "modifiers": modifiers,
                        "windowsVirtualKeyCode": vk,
                        "nativeVirtualKeyCode": vk
                    })),
                )
                .await?;
            tokio::time::sleep(Duration::from_millis(18)).await;
            let _ = self
                .send(
                    "Input.dispatchKeyEvent",
                    Some(json!({
                        "type": "keyUp",
                        "key": key,
                        "code": code,
                        "modifiers": modifiers,
                        "windowsVirtualKeyCode": vk,
                        "nativeVirtualKeyCode": vk
                    })),
                )
                .await?;
            tokio::time::sleep(delay).await;
        }
        Ok(())
    }
}

fn map_named_key(name: &str) -> (&str, &str, u32, Option<&'static str>) {
    match name {
        "Enter" => ("Enter", "Enter", 13, Some("\r")),
        "Tab" => ("Tab", "Tab", 9, None),
        "Backspace" => ("Backspace", "Backspace", 8, None),
        "Escape" => ("Escape", "Escape", 27, None),
        "Delete" => ("Delete", "Delete", 46, None),
        "ArrowUp" => ("ArrowUp", "ArrowUp", 38, None),
        "ArrowDown" => ("ArrowDown", "ArrowDown", 40, None),
        "ArrowLeft" => ("ArrowLeft", "ArrowLeft", 37, None),
        "ArrowRight" => ("ArrowRight", "ArrowRight", 39, None),
        "Home" => ("Home", "Home", 36, None),
        "End" => ("End", "End", 35, None),
        "PageUp" => ("PageUp", "PageUp", 33, None),
        "PageDown" => ("PageDown", "PageDown", 34, None),
        "Space" | " " => (" ", "Space", 32, Some(" ")),
        other => (other, other, 0, None),
    }
}

fn map_char_key(ch: char) -> (String, String, u32, u32) {
    match ch {
        'a'..='z' => {
            let upper = ch.to_ascii_uppercase();
            (ch.to_string(), format!("Key{upper}"), upper as u32, 0)
        }
        'A'..='Z' => (ch.to_string(), format!("Key{ch}"), ch as u32, 8), // Shift = 8 in CDP
        '0'..='9' => (ch.to_string(), format!("Digit{ch}"), ch as u32, 0),
        ' ' => (" ".to_string(), "Space".to_string(), 32, 0),
        '-' => ("-".to_string(), "Minus".to_string(), 189, 0),
        '_' => ("_".to_string(), "Minus".to_string(), 189, 8),
        '=' => ("=".to_string(), "Equal".to_string(), 187, 0),
        '+' => ("+".to_string(), "Equal".to_string(), 187, 8),
        '.' => (".".to_string(), "Period".to_string(), 190, 0),
        ',' => (",".to_string(), "Comma".to_string(), 188, 0),
        '/' => ("/".to_string(), "Slash".to_string(), 191, 0),
        '?' => ("?".to_string(), "Slash".to_string(), 191, 8),
        ':' => (":".to_string(), "Semicolon".to_string(), 186, 8),
        ';' => (";".to_string(), "Semicolon".to_string(), 186, 0),
        '@' => ("@".to_string(), "Digit2".to_string(), '2' as u32, 8),
        other => (other.to_string(), String::new(), 0, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_ascii_and_named_keys_to_dom_codes() {
        assert_eq!(map_char_key('a'), ("a".into(), "KeyA".into(), 65, 0));
        assert_eq!(map_char_key('A'), ("A".into(), "KeyA".into(), 65, 8));
        assert_eq!(map_char_key('5'), ("5".into(), "Digit5".into(), 53, 0));
        assert_eq!(map_named_key("Enter"), ("Enter", "Enter", 13, Some("\r")));
    }
}
