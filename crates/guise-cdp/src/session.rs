use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use guise_profile::ContextOverride;
use serde_json::{Value, json};
use tracing::debug;

use crate::error::CdpError;
use crate::transport::CdpTransport;

const DEFAULT_CMD_TIMEOUT: Duration = Duration::from_secs(20);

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

    /// Types text key-by-key using Chromium's native input pipeline.
    pub async fn human_type(&self, text: &str, delay_ms: u64) -> Result<(), CdpError> {
        for ch in text.chars() {
            let s = ch.to_string();
            let _ = self
                .send(
                    "Input.dispatchKeyEvent",
                    Some(json!({
                        "type": "keyDown",
                        "text": s
                    })),
                )
                .await?;
            let _ = self
                .send(
                    "Input.dispatchKeyEvent",
                    Some(json!({
                        "type": "keyUp",
                        "text": s
                    })),
                )
                .await?;
            tokio::time::sleep(Duration::from_millis(delay_ms.max(10))).await;
        }
        Ok(())
    }
}
