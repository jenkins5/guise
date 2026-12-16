use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use guise_profile::ContextOverride;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;
use tracing::debug;

use crate::error::CdpError;
use crate::humanize::{
    PointerStep, Rng, Typing, click_hold, double_click_gap, key_hold, pointer_path, resting_place,
    settle_time, snap,
};
use crate::navigation::{
    self, LoadProgress, LoadTracker, Navigation, NavigationOutcome, WaitUntil,
};
use crate::pages::{PageMinder, PageReport, PageRules};
use crate::transport::{CdpEvent, CdpTransport};

const DEFAULT_CMD_TIMEOUT: Duration = Duration::from_secs(20);

/// Two pointer positions are never sent closer together than this, also when catching up.
const SHORTEST_POINTER_INTERVAL: Duration = Duration::from_millis(10);

/// The pace of a single key pressed on its own.
const DEFAULT_TYPING_PACE: Duration = Duration::from_millis(55);

/// Most page events kept while `Page.navigate` is still waiting for the server. They are
/// only needed for a handful of events around the commit; the cap bounds memory when a
/// busy page keeps producing events during a slow response.
const MAX_NAVIGATION_BACKLOG: usize = 256;

/// How long cancelling a navigation that ran out of time may take itself.
const STOP_LOADING_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// Looks after every page of the browser (its dialogs, the requests it may not
    /// make), for as long as a clone of this client is kept.
    pages: Arc<PageMinder>,
}

impl StealthCdpClient {
    pub async fn connect(ws_url: &str) -> Result<Self, CdpError> {
        let transport = Arc::new(CdpTransport::connect(ws_url).await?);
        let pages = Arc::new(PageMinder::start(&transport).await?);
        Ok(Self { transport, pages })
    }

    /// Sets what holds for the pages of one browser context, the popups they open and
    /// the frames they embed: how dialogs are answered and which kinds of requests are
    /// refused. Returns what is noted about those pages from now on. Call it before the
    /// context's pages load anything.
    pub async fn set_page_rules(
        &self,
        browser_context_id: &str,
        rules: PageRules,
    ) -> Result<PageReport, CdpError> {
        self.pages.set_rules(browser_context_id, rules).await
    }

    /// All cookies of a browser context, or of the browser's own default context for
    /// `None`, as the browser describes them (`Network.Cookie`). They include the ones
    /// scripts cannot read (`httpOnly`).
    pub async fn cookies(&self, browser_context_id: Option<&str>) -> Result<Vec<Value>, CdpError> {
        let res = self
            .browser_command("Storage.getCookies", in_context(browser_context_id))
            .await?;
        match res.get("cookies") {
            Some(Value::Array(cookies)) => Ok(cookies.clone()),
            _ => Err(CdpError::UnexpectedResponse(
                "Storage.getCookies without cookies".to_string(),
            )),
        }
    }

    /// Stores cookies in a browser context (`None`: the default one). Each is what
    /// [`Self::cookies`] returns, or less: a name, a value and a `url` or `domain`.
    pub async fn set_cookies(
        &self,
        browser_context_id: Option<&str>,
        cookies: Vec<Value>,
    ) -> Result<(), CdpError> {
        let mut params = in_context(browser_context_id).unwrap_or_else(|| json!({}));
        params["cookies"] = Value::Array(cookies);
        self.browser_command("Storage.setCookies", Some(params))
            .await
            .map(drop)
    }

    /// Removes every cookie of a browser context (`None`: the default one).
    pub async fn clear_cookies(&self, browser_context_id: Option<&str>) -> Result<(), CdpError> {
        self.browser_command("Storage.clearCookies", in_context(browser_context_id))
            .await
            .map(drop)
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

    /// Makes the browser refuse downloads in one browser context, or in the default
    /// context when `browser_context_id` is `None`. Without this, a download a page or a
    /// client starts is written to the downloads folder of the user running the browser.
    pub async fn deny_downloads(&self, browser_context_id: Option<&str>) -> Result<(), CdpError> {
        let mut params = json!({ "behavior": "deny" });
        if let Some(id) = browser_context_id {
            params["browserContextId"] = Value::String(id.to_string());
        }
        let _ = self
            .browser_command("Browser.setDownloadBehavior", Some(params))
            .await?;
        Ok(())
    }

    pub async fn dispose_browser_context(&self, browser_context_id: &str) -> Result<(), CdpError> {
        self.pages.forget(browser_context_id);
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
            pointer: Arc::default(),
            pointer_grid: 1.0,
        })
    }
}

/// Parameters naming a browser context. The default context has an id too, but the
/// `Storage` commands only take it as "no id given".
fn in_context(browser_context_id: Option<&str>) -> Option<Value> {
    browser_context_id.map(|id| json!({ "browserContextId": id }))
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
    /// Where the pointer was last moved to; `None` until its first move.
    pointer: Arc<std::sync::Mutex<Option<(f64, f64)>>>,
    /// Display pixels per CSS pixel that pointer positions fall on.
    pointer_grid: f64,
}

/// Cancels a navigation whose `Page.navigate` request is still unanswered if the caller
/// stops waiting for it (its future is dropped), so that the page is not left with
/// commands held back behind a navigation nobody is waiting for.
struct PendingNavigation<'a> {
    target: Option<&'a TargetSession>,
}

impl<'a> PendingNavigation<'a> {
    fn new(target: &'a TargetSession) -> Self {
        Self {
            target: Some(target),
        }
    }

    /// The request was answered (or timed out and is dealt with by the caller).
    fn disarm(&mut self) {
        self.target = None;
    }
}

impl Drop for PendingNavigation<'_> {
    fn drop(&mut self) {
        let Some(target) = self.target.take() else {
            return;
        };
        // Dropped outside a runtime (the runtime itself is going away): nothing to do.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let target = target.clone();
            runtime.spawn(async move { target.stop_loading().await });
        }
    }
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

    /// Says how fine the positions of the pointer are: `pixels_per_css_pixel` display
    /// pixels to a CSS pixel. A pointer is always on a pixel of the display, so at a
    /// scale of 1.25 its positions are 0.8 CSS pixels apart. Without this, whole CSS
    /// pixels are used.
    pub fn with_pointer_grid(mut self, pixels_per_css_pixel: f64) -> Self {
        if pixels_per_css_pixel.is_finite() && pixels_per_css_pixel > 0.0 {
            self.pointer_grid = pixels_per_css_pixel;
        }
        self
    }

    pub async fn send(&self, method: &str, params: Option<Value>) -> Result<Value, CdpError> {
        self.transport
            .send_command(Some(&self.session_id), method, params, DEFAULT_CMD_TIMEOUT)
            .await
    }

    /// Enables only the `Page` domain (never `Runtime.enable`), with lifecycle events so
    /// that `navigate` can tell which document a `load` belongs to.
    pub async fn enable_page(&self) -> Result<(), CdpError> {
        let _ = self.send("Page.enable", None).await?;
        let _ = self
            .send(
                "Page.setLifecycleEventsEnabled",
                Some(json!({ "enabled": true })),
            )
            .await?;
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

    /// Navigates to `url` and waits until the new document reaches `wait_until`.
    ///
    /// `timeout` bounds the whole call, from sending the request to the awaited event,
    /// and the call fails with [`CdpError::NavigationTimeout`] when it expires. What the
    /// page is left showing depends on how far the navigation got:
    ///
    /// - The server had not answered yet: the navigation is cancelled and the page stays
    ///   on its document. Chromium holds back every command for a page (script
    ///   evaluation, input) while such a navigation is pending, so leaving it running
    ///   would stall the session until the server answers. The same happens when the
    ///   returned future is dropped at that stage.
    /// - The new document was already showing: it is left to finish loading.
    ///
    /// Navigations that load no document return as soon as the browser reports them:
    /// fragment changes, downloads and `javascript:` URLs (see [`NavigationOutcome`]).
    /// One the browser could not carry out fails with [`CdpError::NavigationFailed`].
    pub async fn navigate(
        &self,
        url: &str,
        wait_until: WaitUntil,
        timeout: Duration,
    ) -> Result<Navigation, CdpError> {
        let started = Instant::now();
        let timed_out = |waiting_for: &'static str| CdpError::NavigationTimeout {
            url: navigation::url_for_error(url),
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            waiting_for,
        };

        // Subscribed before the request is sent, so no event of this navigation is missed.
        // Events are collected while the request is pending: the browser answers only once
        // the server did, and the channel would overflow if nobody read it meanwhile.
        let mut events = self.transport.subscribe();
        let mut backlog: VecDeque<CdpEvent> = VecDeque::new();
        let mut events_lost = false;

        let request = self.transport.send_command(
            Some(&self.session_id),
            "Page.navigate",
            Some(json!({ "url": url })),
            timeout,
        );
        tokio::pin!(request);
        let mut pending = PendingNavigation::new(self);
        let response = loop {
            tokio::select! {
                response = &mut request => break response,
                event = events.recv() => match event {
                    Ok(event) => {
                        if self.owns(&event) && LoadTracker::is_relevant(&event.method) {
                            if backlog.len() == MAX_NAVIGATION_BACKLOG {
                                backlog.pop_front();
                                events_lost = true;
                            }
                            backlog.push_back(event);
                        }
                    }
                    Err(RecvError::Lagged(_)) => events_lost = true,
                    Err(RecvError::Closed) => return Err(CdpError::Closed),
                },
            }
        };

        pending.disarm();

        let result = match response {
            Ok(result) => result,
            Err(CdpError::Timeout(_)) => {
                self.stop_loading().await;
                return Err(timed_out(WaitUntil::Commit.description()));
            }
            Err(CdpError::Protocol { message, .. }) if message.contains("invalid URL") => {
                return Err(CdpError::InvalidUrl(navigation::url_for_error(url)));
            }
            Err(err) => return Err(err),
        };

        let navigation = navigation::classify(url, &result)?;
        let tracker = match (&navigation.outcome, &navigation.loader_id) {
            (NavigationOutcome::Document, Some(loader_id)) => {
                LoadTracker::new(&navigation.frame_id, loader_id, wait_until)
            }
            _ => None,
        };
        let Some(mut tracker) = tracker else {
            return Ok(navigation);
        };

        let failed = |unreachable: String| CdpError::NavigationFailed {
            url: navigation::url_for_error(url),
            reason: format!(
                "the page redirected to `{}`, which could not be loaded",
                navigation::url_for_error(&unreachable)
            ),
        };

        for event in backlog {
            match tracker.observe(&event.method, &event.params) {
                LoadProgress::Waiting => {}
                LoadProgress::Reached => return Ok(navigation),
                LoadProgress::Failed { url } => return Err(failed(url)),
            }
        }

        // `timeout` is a duration the caller chose; one too large to add to a clock means
        // "no limit in practice".
        let deadline = started.checked_add(timeout);
        loop {
            if events_lost {
                // The awaited event may be among the lost ones, so ask the page directly,
                // and from here on accept whichever document the frame is showing.
                events_lost = false;
                tracker.accept_any_document();
                if self.document_reached(wait_until, deadline).await {
                    return Ok(navigation);
                }
            }

            let received = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, events.recv())
                    .await
                    .map_err(|_| timed_out(wait_until.description()))?,
                None => events.recv().await,
            };
            match received {
                Ok(event) if self.owns(&event) => {
                    match tracker.observe(&event.method, &event.params) {
                        LoadProgress::Waiting => {}
                        LoadProgress::Reached => return Ok(navigation),
                        LoadProgress::Failed { url } => return Err(failed(url)),
                    }
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => events_lost = true,
                Err(RecvError::Closed) => return Err(CdpError::Closed),
            }
        }
    }

    /// Cancels the navigation in progress, if any. Best effort: the caller is already
    /// reporting why it gave up.
    async fn stop_loading(&self) {
        let stop = self.transport.send_command(
            Some(&self.session_id),
            "Page.stopLoading",
            None,
            STOP_LOADING_TIMEOUT,
        );
        if let Err(err) = stop.await {
            debug!("Page.stopLoading failed: {err}");
        }
    }

    /// Whether `event` came from this page's CDP session.
    fn owns(&self, event: &CdpEvent) -> bool {
        event.session_id.as_deref() == Some(self.session_id.as_str())
    }

    /// Asks the page whether its current document has reached `wait_until`. Any failure
    /// counts as "not yet": while a document is being replaced there is nothing to ask.
    async fn document_reached(&self, wait_until: WaitUntil, deadline: Option<Instant>) -> bool {
        let ready_state = self.eval_isolated("document.readyState");
        let ready_state = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, ready_state).await {
                Ok(ready_state) => ready_state,
                Err(_) => return false,
            },
            None => ready_state.await,
        };
        ready_state
            .ok()
            .and_then(|value| value.as_str().map(|state| wait_until.reached_by(state)))
            .unwrap_or(false)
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

    /// Makes this page the active one of its window, with keyboard focus, as the page a
    /// user is looking at is. Until then `document.hasFocus()` is false and `:focus`
    /// matches nothing. Pages opened with `Target.createTarget` start out that way; the
    /// tab a browser opens by itself at launch does not.
    pub async fn bring_to_front(&self) -> Result<(), CdpError> {
        self.send("Page.bringToFront", None).await.map(|_| ())
    }

    pub async fn screenshot_png(&self) -> Result<Vec<u8>, CdpError> {
        let res = self
            .send("Page.captureScreenshot", Some(json!({ "format": "png" })))
            .await?;
        let data = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| CdpError::UnexpectedResponse("missing screenshot data".to_string()))?;
        BASE64
            .decode(data)
            .map_err(|e| CdpError::UnexpectedResponse(format!("invalid base64 png: {e}")))
    }

    /// Moves the pointer to `to` the way a hand does: along a slightly bent path, slowly
    /// at first, fastest half-way and slowing into the target, one position per frame and
    /// each on a pixel of the display.
    ///
    /// It starts where the pointer is, or at `from` if one is given. With `steps` the way
    /// has about that many positions; without, it takes as long as a hand needs for the
    /// distance (some 250 ms for a short hop, 600 ms across the page).
    pub async fn human_move_mouse(
        &self,
        from: Option<(f64, f64)>,
        to: (f64, f64),
        steps: Option<usize>,
    ) -> Result<(), CdpError> {
        let mut rng = Rng::new();
        let from = match from {
            Some(from) => from,
            None => self.pointer_position(to, &mut rng),
        };
        let path = pointer_path(from, to, steps, self.pointer_grid, &mut rng);
        self.follow(&path).await
    }

    /// Where the pointer is. Before its first move it is taken to rest somewhere short of
    /// `target`: a real one is always somewhere when a page opens.
    fn pointer_position(&self, target: (f64, f64), rng: &mut Rng) -> (f64, f64) {
        let known = *self.pointer.lock().unwrap_or_else(|p| p.into_inner());
        known.unwrap_or_else(|| resting_place(target, self.pointer_grid, rng))
    }

    async fn follow(&self, path: &[PointerStep]) -> Result<(), CdpError> {
        // Each position is due at a set time after the one before, however long the
        // browser took over that one: waiting from answer to answer would stretch the way.
        let mut due = Instant::now();
        let mut last_sent: Option<Instant> = None;
        let mut steps = path.iter().peekable();
        while let Some(step) = steps.next() {
            due += step.wait;
            // Held up (a busy machine, a slow page): the positions whose time has passed
            // are left out, the way a pointer is simply further along after a frozen
            // moment. Sending them all at once would show a burst no hand produces.
            if let Some(next) = steps.peek()
                && due + next.wait <= Instant::now()
            {
                continue;
            }
            let earliest = last_sent.map_or(due, |sent| sent + SHORTEST_POINTER_INTERVAL);
            tokio::time::sleep_until(due.max(earliest)).await;
            let _ = self
                .send(
                    "Input.dispatchMouseEvent",
                    Some(json!({
                        "type": "mouseMoved",
                        "x": step.x,
                        "y": step.y
                    })),
                )
                .await?;
            last_sent = Some(Instant::now());
            *self.pointer.lock().unwrap_or_else(|p| p.into_inner()) = Some((step.x, step.y));
        }
        Ok(())
    }

    /// Clicks at `(x, y)`: the pointer travels there from wherever it is, rests a moment,
    /// and the button goes down and up again after as long as a finger takes.
    pub async fn human_click(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        click_count: u32,
    ) -> Result<(), CdpError> {
        let count = click_count.max(1);
        let btn = button.as_cdp_str();
        let mut rng = Rng::new();

        let from = self.pointer_position((x, y), &mut rng);
        let path = pointer_path(from, (x, y), None, self.pointer_grid, &mut rng);
        self.follow(&path).await?;
        // The button is pressed where the pointer is: on a pixel.
        let (x, y) = (snap(x, self.pointer_grid), snap(y, self.pointer_grid));
        tokio::time::sleep(settle_time(&mut rng)).await;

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
            tokio::time::sleep(click_hold(&mut rng)).await;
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
                tokio::time::sleep(double_click_gap(&mut rng)).await;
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
            let mut rhythm = (Typing::at(DEFAULT_TYPING_PACE), Rng::new());
            let typed = self
                .type_layout_key(ch, key, &mut shift_held, &mut rhythm)
                .await;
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
        tokio::time::sleep(key_hold(&mut Rng::new())).await;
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
    ///
    /// `delay_ms` is the pace: the average pause between two keys. The actual pauses
    /// vary around it and are longer after a word, and no two keys are held equally long.
    pub async fn human_type(&self, text: &str, delay_ms: u64) -> Result<(), CdpError> {
        let mut rhythm = (
            Typing::at(Duration::from_millis(delay_ms.max(10))),
            Rng::new(),
        );
        let mut shift_held = false;
        let typed = self.type_text(text, &mut rhythm, &mut shift_held).await;
        // Also on failure, so a broken run does not leave Shift stuck down in the page.
        self.release_shift(&mut shift_held).await.and(typed)
    }

    async fn type_text(
        &self,
        text: &str,
        rhythm: &mut (Typing, Rng),
        shift_held: &mut bool,
    ) -> Result<(), CdpError> {
        for ch in text.chars() {
            match ch {
                '\r' => continue,
                '\n' | '\t' => {
                    self.release_shift(shift_held).await?;
                    let name = if ch == '\n' { "Enter" } else { "Tab" };
                    self.press_named(named_key(name).expect("built-in key"))
                        .await?;
                }
                _ => match us_layout_key(ch) {
                    Some(key) => self.type_layout_key(ch, key, shift_held, rhythm).await?,
                    None => {
                        self.release_shift(shift_held).await?;
                        let _ = self
                            .send("Input.insertText", Some(json!({ "text": ch.to_string() })))
                            .await?;
                    }
                },
            }
            let pause = rhythm.0.pause_after(ch, &mut rhythm.1);
            tokio::time::sleep(pause).await;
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
        rhythm: &mut (Typing, Rng),
    ) -> Result<(), CdpError> {
        let (typing, rng) = rhythm;
        if key.shift && !*shift_held {
            self.shift_event("rawKeyDown", SHIFT_MODIFIER).await?;
            *shift_held = true;
            tokio::time::sleep(typing.shift_lead(rng)).await;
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
        tokio::time::sleep(typing.hold(rng)).await;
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
        assert_eq!(
            (enter.key, enter.code, enter.vk, enter.text),
            ("Enter", "Enter", 13, Some("\r"))
        );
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
            CdpError::InvalidOverride {
                field: "timezone",
                ..
            }
        ));
        assert!(matches!(
            rejected_override("timezone", "UTC", CdpError::Closed),
            CdpError::Closed
        ));
    }
}
