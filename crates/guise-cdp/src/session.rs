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

use crate::downloads::DownloadLog;
use crate::elements::ElementRefs;
use crate::error::CdpError;
use crate::humanize::{
    PointerStep, Rng, Typing, click_hold, double_click_gap, key_hold, pointer_path, resting_place,
    settle_time, snap,
};
use crate::navigation::{
    self, Direction, HistoryEntry, Journey, LoadProgress, LoadTracker, Navigation,
    NavigationOutcome, Progress, WaitUntil,
};
use crate::pages::{PageMinder, PageReport, PageRules};
use crate::transport::{CdpEvent, CdpTransport};

pub(crate) const DEFAULT_CMD_TIMEOUT: Duration = Duration::from_secs(20);

/// How long the browser's error page is given to say what went wrong.
const ERROR_PAGE_PATIENCE: Duration = Duration::from_secs(3);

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

/// How long a page may take to show that it is there after a navigation was aborted.
const SIGN_OF_LIFE_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the browser is given to say that a page came from its cache, or that a
/// download began, after it has said that it stopped loading. It does so at once.
const STOPPED_FOR_GOOD: Duration = Duration::from_millis(500);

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

    /// Says where the downloads of one browser context go, or of the default context when
    /// `browser_context_id` is `None`; without a directory they are refused. Unless this
    /// is called, a download a page or a client starts is written to the downloads folder
    /// of the user running the browser.
    pub async fn direct_downloads(
        &self,
        browser_context_id: Option<&str>,
        dir: Option<&std::path::Path>,
    ) -> Result<(), CdpError> {
        let mut params = match dir {
            // Under a name of the browser's making, not the one the site suggests.
            Some(dir) => json!({ "behavior": "allowAndName", "downloadPath": dir }),
            None => json!({ "behavior": "deny" }),
        };
        params["eventsEnabled"] = Value::Bool(true);
        if let Some(id) = browser_context_id {
            params["browserContextId"] = Value::String(id.to_string());
        }
        let _ = self
            .browser_command("Browser.setDownloadBehavior", Some(params))
            .await?;
        Ok(())
    }

    /// Lets every site in one browser context, or in the default context when
    /// `browser_context_id` is `None`, read the visitor's position without asking. The
    /// position itself is set per page (see [`override_commands`]).
    ///
    /// Only this permission is touched. `Browser.grantPermissions` would refuse all the
    /// ones it is not given, which a page can tell from a browser nobody has set up.
    pub async fn allow_geolocation(
        &self,
        browser_context_id: Option<&str>,
    ) -> Result<(), CdpError> {
        let mut params = json!({
            "permission": { "name": "geolocation" },
            "setting": "granted"
        });
        if let Some(id) = browser_context_id {
            params["browserContextId"] = Value::String(id.to_string());
        }
        let _ = self
            .browser_command("Browser.setPermission", Some(params))
            .await?;
        Ok(())
    }

    /// Strikes out a download of a session (see [`DownloadLog`]): one that is running is
    /// stopped, the file of one that is complete is removed. `false` if there is none
    /// under that number.
    pub async fn delete_download(
        &self,
        browser_context_id: &str,
        log: &DownloadLog,
        seq: u64,
    ) -> Result<bool, CdpError> {
        match log.delete(seq) {
            Some(Some(guid)) => {
                let command = cancel_download(browser_context_id, &guid);
                match self.browser_command(command.0, Some(command.1)).await {
                    // It may have come to its end by itself.
                    Ok(_) | Err(CdpError::Protocol { .. }) => Ok(true),
                    Err(err) => Err(err),
                }
            }
            Some(None) => Ok(true),
            None => Ok(false),
        }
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

    /// The pages (tabs and popup windows) of one browser context, in the order the
    /// browser lists them.
    pub async fn pages_of(&self, browser_context_id: &str) -> Result<Vec<PageInfo>, CdpError> {
        let res = self.browser_command("Target.getTargets", None).await?;
        let infos = res
            .get("targetInfos")
            .and_then(Value::as_array)
            .ok_or_else(|| CdpError::UnexpectedResponse("missing targetInfos".to_string()))?;
        let text = |info: &Value, key: &str| info[key].as_str().map(str::to_string);
        Ok(infos
            .iter()
            .filter(|info| info["type"] == "page" && info["browserContextId"] == browser_context_id)
            .filter_map(|info| {
                Some(PageInfo {
                    page_id: text(info, "targetId")?,
                    url: text(info, "url").unwrap_or_default(),
                    title: text(info, "title").unwrap_or_default(),
                    opener_id: text(info, "openerId"),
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
            setup: Arc::default(),
            refs: Arc::default(),
        })
    }
}

/// The command that stops a download.
pub(crate) fn cancel_download(browser_context_id: &str, guid: &str) -> (&'static str, Value) {
    let params = json!({ "guid": guid, "browserContextId": browser_context_id });
    ("Browser.cancelDownload", params)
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
    /// Override the locale that `Intl` and the `toLocale...String()` methods use. Left
    /// out for a browser that was started in the profile's language: it has the locale
    /// in every page, frame and worker by itself, and under the name a browser of that
    /// language gives it (`de`, where the profile says `de-DE`).
    pub locale: bool,
}

impl OverrideScope {
    /// Everything, for a page whose browser process serves other identities too.
    pub const ALL: Self = Self {
        user_agent: true,
        device_metrics: true,
        locale: true,
    };
}

/// An open page (tab) as reported by `Target.getTargets`.
#[derive(Debug, Clone)]
pub struct PageTarget {
    pub target_id: String,
    pub browser_context_id: Option<String>,
}

/// A page of a session: a tab, or a window a page opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PageInfo {
    pub page_id: String,
    pub url: String,
    pub title: String,
    /// The page that opened this one with `window.open()` or a link, if one did.
    pub opener_id: Option<String>,
}

/// Where a frame is in its page's viewport, in CSS pixels: what `mouse` takes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct FrameRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl FrameRect {
    /// To a hundredth of a pixel.
    fn rounded(self) -> Self {
        let round = |value: f64| (value * 100.0).round() / 100.0;
        Self {
            x: round(self.x),
            y: round(self.y),
            width: round(self.width),
            height: round(self.height),
        }
    }
}

/// A frame of a page: the page's own document first, then every `<iframe>` in it, each
/// after its parent.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FrameInfo {
    pub frame_id: String,
    /// `None` for the page's own document.
    pub parent_id: Option<String>,
    pub url: String,
    /// The `name` (or `id`) of the `<iframe>` element.
    pub name: String,
    /// `None` for a frame that is not laid out, such as one inside `display: none`.
    pub rect: Option<FrameRect>,
}

/// A frame and the CDP session that can reach into it: the page's own for a frame that
/// lives in the page's process, one attached for the purpose for a frame that does not.
pub(crate) struct ReachableFrame {
    pub(crate) info: FrameInfo,
    pub(crate) session_id: String,
    /// The document it shows now. The next one has another.
    pub(crate) loader_id: String,
}

/// Multiplexed CDP session attached to a single page target.
#[derive(Clone)]
pub struct TargetSession {
    pub(crate) transport: Arc<CdpTransport>,
    session_id: String,
    target_id: String,
    browser_context_id: Option<String>,
    /// Where the pointer was last moved to; `None` until its first move.
    pointer: Arc<std::sync::Mutex<Option<(f64, f64)>>>,
    /// Display pixels per CSS pixel that pointer positions fall on.
    pointer_grid: f64,
    /// What the page was told about who it is when it started.
    setup: Arc<Vec<(&'static str, Value)>>,
    /// The numbers the last snapshot gave to the page's elements.
    refs: Arc<std::sync::Mutex<ElementRefs>>,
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

    pub(crate) fn element_refs(&self) -> std::sync::MutexGuard<'_, ElementRefs> {
        self.refs.lock().unwrap_or_else(|p| p.into_inner())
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
    /// `Emulation` APIs. Timezone and core count are always applied.
    ///
    /// These overrides reach only this page (and the workers of its process), not popups
    /// or service workers, so whatever the browser can be given on its command line
    /// instead is better left out of `scope`.
    /// Notes what the page was told about who it is when it started
    /// ([`PageRules::setup`](crate::PageRules)), for the times it has to be said again
    /// (see [`repeat_setup`](Self::repeat_setup)).
    pub fn with_setup(mut self, commands: Vec<(&'static str, Value)>) -> Self {
        self.setup = Arc::new(commands);
        self
    }

    pub async fn apply_context_override(
        &self,
        ov: &ContextOverride,
        scope: OverrideScope,
    ) -> Result<(), CdpError> {
        for (method, params) in override_commands(ov, scope)? {
            let sent = self.send(method, Some(params)).await;
            match (method, sent) {
                (_, Ok(_)) => {}
                // Timezone and locale must not be skipped on failure: the page would then
                // see the host machine's own timezone or locale instead of the profile's.
                ("Emulation.setTimezoneOverride", Err(err)) => {
                    return Err(rejected_override("timezone", &ov.timezone, err));
                }
                // The process has a locale already, which it takes from one session only.
                // The one that minds the pages of this context sets the same when a page
                // moves on, and a browser's start page may do so at this very moment.
                ("Emulation.setLocaleOverride", Err(err))
                    if is_locale_taken(&err) && self.has_locale(&ov.locale).await => {}
                ("Emulation.setLocaleOverride", Err(err)) => {
                    return Err(rejected_override("locale", &ov.locale, err));
                }
                ("Emulation.setHardwareConcurrencyOverride", Err(err)) => {
                    debug!("Emulation.setHardwareConcurrencyOverride skipped: {err}");
                }
                (_, Err(err)) => return Err(err),
            }
        }
        Ok(())
    }

    /// Whether the page writes dates and numbers the way `locale` does.
    async fn has_locale(&self, locale: &str) -> bool {
        let name = |of: &str| format!("new Intl.DateTimeFormat({of}).resolvedOptions().locale");
        let same = format!("{} === {}", name(&json!(locale).to_string()), name(""));
        matches!(self.eval_isolated(&same).await, Ok(Value::Bool(true)))
    }

    /// Says once more, through this session, what a page was told when it started
    /// ([`PageRules::setup`](crate::PageRules)), and returns when the page has taken
    /// note of it.
    ///
    /// For a session that joins a page it did not set up itself. A tab that was asked
    /// for (`Target.createTarget`) runs while it is being set up, so only this tells
    /// when it is who it is meant to be. And a page keeps what it was told across
    /// navigations only as long as every session that joined it later has said the
    /// same: Chromium brings back the state of each session in the order they joined,
    /// and one that never set a platform puts the browser's own back. What cannot be
    /// said twice (a process takes its locale from one session only) stays as the
    /// first one set it.
    pub async fn repeat_setup(&self) {
        self.say_again(|_| true).await;
    }

    async fn say_again(&self, which: impl Fn(&str) -> bool) {
        for (method, params) in self.setup.iter().filter(|(method, _)| which(method)) {
            if let Err(err) = self.send(method, Some(params.clone())).await {
                debug!(method, "not repeated for a page that has it already: {err}");
            }
        }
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
        let mut navigation = self.go_to(url, wait_until, timeout).await?;
        navigation.url = self.shown_url().await;
        Ok(navigation)
    }

    /// What the back or the forward button of a browser window would lead to.
    pub async fn history_entry(&self, direction: Direction) -> Result<HistoryEntry, CdpError> {
        let history = self.send("Page.getNavigationHistory", None).await?;
        direction
            .entry(&history)
            .ok_or(CdpError::NoHistory(direction.name()))
    }

    /// Shows something the page has shown before. `timeout` works as for
    /// [`navigate`](Self::navigate).
    ///
    /// The page is loaded again, unless the browser has kept it; then it is as it was left.
    pub async fn revisit(
        &self,
        entry: &HistoryEntry,
        wait_until: WaitUntil,
        timeout: Duration,
    ) -> Result<Navigation, CdpError> {
        let method = "Page.navigateToHistoryEntry";
        let params = json!({ "entryId": entry.id });
        self.travel(method, params, &entry.url, wait_until, timeout)
            .await
    }

    /// Loads the page's document again, past the browser's cache if `ignore_cache` says
    /// so. A page that was the answer to a form is asked for by sending the form again.
    pub async fn reload(
        &self,
        ignore_cache: bool,
        wait_until: WaitUntil,
        timeout: Duration,
    ) -> Result<Navigation, CdpError> {
        let url = self.shown_url().await.unwrap_or_default();
        let params = json!({ "ignoreCache": ignore_cache });
        self.travel("Page.reload", params, &url, wait_until, timeout)
            .await
    }

    /// The address of what the page shows.
    async fn shown_url(&self) -> Option<String> {
        let history = self.send("Page.getNavigationHistory", None).await.ok()?;
        HistoryEntry::current(&history).map(|entry| entry.url)
    }

    /// Has the page move to a document it does not name by a URL, and waits for that.
    async fn travel(
        &self,
        method: &str,
        params: Value,
        url: &str,
        wait_until: WaitUntil,
        timeout: Duration,
    ) -> Result<Navigation, CdpError> {
        let deadline = Instant::now().checked_add(timeout);
        let timed_out = |waiting_for: WaitUntil| CdpError::NavigationTimeout {
            url: navigation::url_for_error(url),
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            waiting_for: waiting_for.description(),
        };
        let failed = |reason: String| CdpError::NavigationFailed {
            url: navigation::url_for_error(url),
            reason,
        };

        // Listening before asking: the browser answers before it has done anything.
        let mut events = self.transport.listen(Journey::EVENTS);
        let mut pending = PendingNavigation::new(self);
        let asked = self
            .transport
            .send_command(Some(&self.session_id), method, Some(params), timeout)
            .await;
        match asked {
            Ok(_) => {}
            Err(CdpError::Timeout(_)) => {
                pending.disarm();
                self.stop_loading().await;
                return Err(timed_out(WaitUntil::Commit));
            }
            Err(err) => return Err(err),
        }

        let mut journey = Journey::new(&self.target_id, wait_until);
        let mut gives_up: Option<Instant> = None;
        let outcome = loop {
            let until = match (gives_up, deadline) {
                (Some(soon), Some(deadline)) => Some(soon.min(deadline)),
                (soon, deadline) => soon.or(deadline),
            };
            let event = match until {
                Some(until) => tokio::time::timeout_at(until, events.recv()).await,
                None => Ok(events.recv().await),
            };
            let event = match event {
                Ok(Some(event)) if self.owns(&event) => event,
                Ok(Some(_)) => continue,
                Ok(None) => return Err(CdpError::Closed),
                Err(_) if journey.stopped() => {
                    pending.disarm();
                    // What the browser says of such an answer to a navigation.
                    return Err(failed("net::ERR_ABORTED".to_string()));
                }
                Err(_) if journey.committed() => return Err(timed_out(wait_until)),
                Err(_) => {
                    pending.disarm();
                    self.stop_loading().await;
                    return Err(timed_out(WaitUntil::Commit));
                }
            };
            if event.method == navigation::CRASHED {
                // That ends a navigation on its way, too.
                pending.disarm();
                return Err(CdpError::PageCrashed);
            }
            let progress = journey.observe(&event.method, &event.params);
            if journey.committed() || progress != Progress::Waiting {
                pending.disarm();
            }
            gives_up = journey
                .stopped()
                .then(|| gives_up.unwrap_or_else(|| Instant::now() + STOPPED_FOR_GOOD));
            match progress {
                Progress::Waiting => {}
                Progress::Arrived(outcome) => break outcome,
                Progress::Unreachable => {
                    return Err(failed(self.shown_error().await));
                }
                Progress::Redirected { unreachable } => {
                    return Err(failed(format!(
                        "the page redirected to `{}`, which could not be loaded",
                        navigation::url_for_error(&unreachable)
                    )));
                }
            }
        };
        Ok(Navigation {
            frame_id: self.target_id.clone(),
            loader_id: journey.loader_id().map(str::to_string),
            is_download: outcome == NavigationOutcome::Download,
            outcome,
            url: self.shown_url().await,
        })
    }

    /// The browser's name for what went wrong, from the error page it shows. It says so
    /// nowhere else when the page was not asked for by its URL.
    ///
    /// The error page is a document like any other: when the browser tells of it, it has
    /// yet to be parsed, and on a busy machine what it says is not there for a while.
    async fn shown_error(&self) -> String {
        const LOOK: &str = "[document.readyState !== 'loading', \
                            document.querySelector('.error-code')?.textContent.trim()]";
        let look = async {
            loop {
                let seen = match self.eval_isolated(LOOK).await {
                    Ok(seen) => seen,
                    // Asked while the documents changed over.
                    Err(CdpError::Protocol { .. }) => Value::Null,
                    Err(_) => return None,
                };
                let code = seen[1].as_str().filter(|code| !code.is_empty());
                if code.is_some() || seen[0] == true {
                    return code.map(str::to_string);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let code = tokio::time::timeout(ERROR_PAGE_PATIENCE, look).await;
        match code.ok().flatten().as_deref() {
            Some(code) if code.starts_with("ERR_") => format!("net::{code}"),
            // An error status without a page to go with it: `HTTP ERROR 502`.
            Some(code) if code.starts_with("HTTP ERROR") => {
                format!("net::ERR_HTTP_RESPONSE_CODE_FAILURE ({code})")
            }
            _ => "the page could not be loaded".to_string(),
        }
    }

    async fn go_to(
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
        // One that has crashed already is what a navigation brings back.
        let crashed_before = self.transport.has_crashed(&self.session_id).await;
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

        let navigation = navigation::classify(url, &result);
        let crashed = match &navigation {
            // Of a page that has crashed, one that is over leaves nothing.
            Ok(_) => self.transport.has_crashed(&self.session_id).await,
            // A crash ends one that is on its way. What the browser says then is that it
            // was aborted, as it does of an answer without a document, and only then what
            // has happened.
            Err(CdpError::NavigationFailed { reason, .. }) if reason == "net::ERR_ABORTED" => {
                self.is_lost().await
            }
            Err(_) => false,
        };
        if crashed && !crashed_before {
            return Err(CdpError::PageCrashed);
        }
        let navigation = navigation?;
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
                    if event.method == navigation::CRASHED {
                        return Err(CdpError::PageCrashed);
                    }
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

    /// Whether the page has crashed, also if the browser is just about to say so: a page
    /// that is there answers, and one that is not is reported before long.
    async fn is_lost(&self) -> bool {
        let asked = self.transport.send_command(
            Some(&self.session_id),
            "Page.getFrameTree",
            None,
            SIGN_OF_LIFE_TIMEOUT,
        );
        matches!(asked.await, Err(CdpError::PageCrashed))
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
        self.eval_in_frame(None, expression).await
    }

    /// Like [`eval_isolated`](Self::eval_isolated), in the document of one of the page's
    /// frames (see [`frames`](Self::frames)); `None` is the page's own document. A frame
    /// from another site is reached the same way as one from the page's own.
    pub async fn eval_in_frame(
        &self,
        frame_id: Option<&str>,
        expression: &str,
    ) -> Result<Value, CdpError> {
        let Some(frame_id) = frame_id.filter(|id| *id != self.target_id) else {
            // The page's own document has the id of the page.
            return self
                .eval_through(&self.session_id, &self.target_id, expression)
                .await;
        };
        // A frame in the page's own process answers through the page's session.
        match self
            .eval_through(&self.session_id, frame_id, expression)
            .await
        {
            Err(err) if is_no_such_frame(&err) => {}
            done => return done,
        }
        let (frames, attached) = self.reachable_frames().await;
        let result = match frames {
            Ok(frames) => match frames.iter().find(|frame| frame.info.frame_id == frame_id) {
                Some(frame) => {
                    self.eval_through(&frame.session_id, frame_id, expression)
                        .await
                }
                None => Err(CdpError::UnknownFrame(frame_id.to_string())),
            },
            Err(err) => Err(err),
        };
        self.detach(attached).await;
        result
    }

    /// The world guise's own scripts run in, in one frame. It is the same one each time.
    pub(crate) async fn isolated_world(
        &self,
        session_id: &str,
        frame_id: &str,
    ) -> Result<i64, CdpError> {
        self.send_to(
            session_id,
            "Page.createIsolatedWorld",
            json!({
                "frameId": frame_id,
                "worldName": "guise_isolated",
                "grantUniveralAccess": false
            }),
        )
        .await?
        .get("executionContextId")
        .and_then(Value::as_i64)
        .ok_or_else(|| CdpError::UnexpectedResponse("missing executionContextId".to_string()))
    }

    async fn eval_through(
        &self,
        session_id: &str,
        frame_id: &str,
        expression: &str,
    ) -> Result<Value, CdpError> {
        let context_id = self.isolated_world(session_id, frame_id).await?;
        let eval = self
            .send_to(
                session_id,
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "contextId": context_id,
                    "returnByValue": true,
                    "awaitPromise": true
                }),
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

    /// The frames of the page: its own document first, then every `<iframe>` in it at
    /// any depth, each after its parent, with where it is in the page's viewport.
    pub async fn frames(&self) -> Result<Vec<FrameInfo>, CdpError> {
        let (frames, attached) = self.reachable_frames().await;
        let result = match frames {
            Ok(mut frames) => {
                self.measure(&mut frames).await;
                Ok(frames.into_iter().map(|frame| frame.info).collect())
            }
            Err(err) => Err(err),
        };
        self.detach(attached).await;
        result
    }

    /// Finds every frame of the page and a session to reach it through. The second
    /// value is the sessions attached on the way, to be given back by the caller whether
    /// or not the first is an error.
    ///
    /// A page's session only knows the frames in the page's own process. One from another
    /// site lives in a process of its own and is a target of its own, which names the
    /// frame it hangs under; so does a frame nested in it, of whatever site.
    pub(crate) async fn reachable_frames(
        &self,
    ) -> (Result<Vec<ReachableFrame>, CdpError>, Vec<String>) {
        let mut attached = Vec::new();
        let frames = self.find_frames(&mut attached).await;
        (frames, attached)
    }

    /// The frames that run in the page's own process, the page's own document first.
    pub(crate) async fn near_frames(&self) -> Result<Vec<ReachableFrame>, CdpError> {
        let tree = self.send("Page.getFrameTree", None).await?;
        let mut frames = Vec::new();
        collect_frames(&tree["frameTree"], None, &self.session_id, &mut frames);
        Ok(frames)
    }

    pub(crate) async fn find_frames(
        &self,
        attached: &mut Vec<String>,
    ) -> Result<Vec<ReachableFrame>, CdpError> {
        let browser = |method: &'static str, params: Option<Value>| {
            self.transport
                .send_command(None, method, params, DEFAULT_CMD_TIMEOUT)
        };
        let mut frames = self.near_frames().await?;
        let targets = browser("Target.getTargets", None).await?;
        let mut elsewhere: Vec<(String, String)> = targets["targetInfos"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|info| info["type"] == "iframe")
            .filter_map(|info| {
                Some((
                    info["targetId"].as_str()?.to_string(),
                    info["parentFrameId"].as_str()?.to_string(),
                ))
            })
            .collect();
        // Parents before children: a frame is only ours once the one above it is.
        loop {
            let known = |id: &str| frames.iter().any(|frame| frame.info.frame_id == id);
            let Some(at) = elsewhere.iter().position(|(_, parent)| known(parent)) else {
                break;
            };
            let (target_id, parent_id) = elsewhere.remove(at);
            let session = browser(
                "Target.attachToTarget",
                Some(json!({ "targetId": target_id, "flatten": true })),
            )
            .await;
            // Gone since it was listed: a frame can go away at any moment.
            let Ok(session) = session else { continue };
            let Some(session_id) = session["sessionId"].as_str() else {
                continue;
            };
            attached.push(session_id.to_string());
            let tree = self
                .transport
                .send_command(
                    Some(session_id),
                    "Page.getFrameTree",
                    None,
                    DEFAULT_CMD_TIMEOUT,
                )
                .await;
            if let Ok(tree) = tree {
                collect_frames(
                    &tree["frameTree"],
                    Some(&parent_id),
                    session_id,
                    &mut frames,
                );
            }
        }
        Ok(frames)
    }

    /// Fills in where each frame is in the page's viewport.
    ///
    /// An `<iframe>` element is measured in the document that holds it, which gives its
    /// place among the frames that share that document's process. For a frame in another
    /// process that is its place in its own root frame, whose place is added.
    async fn measure(&self, frames: &mut [ReachableFrame]) {
        let viewport = self.send("Page.getLayoutMetrics", None).await.ok();
        // Where the root frame of each session is in the page.
        let mut origins: Vec<(String, Option<(f64, f64)>)> =
            vec![(self.session_id.clone(), Some((0.0, 0.0)))];
        for at in 0..frames.len() {
            let Some(parent_id) = frames[at].info.parent_id.clone() else {
                let size = viewport.as_ref().and_then(|metrics| {
                    let visible = &metrics["cssVisualViewport"];
                    Some((
                        visible["clientWidth"].as_f64()?,
                        visible["clientHeight"].as_f64()?,
                    ))
                });
                frames[at].info.rect = size.map(|(width, height)| {
                    FrameRect {
                        x: 0.0,
                        y: 0.0,
                        width,
                        height,
                    }
                    .rounded()
                });
                continue;
            };
            let Some(parent_session) = frames[..at]
                .iter()
                .find(|frame| frame.info.frame_id == parent_id)
                .map(|frame| frame.session_id.clone())
            else {
                continue;
            };
            let origin = origins
                .iter()
                .find(|(session, _)| *session == parent_session)
                .and_then(|(_, origin)| *origin);
            let rect = match origin {
                Some((left, top)) => self
                    .frame_element_rect(&parent_session, &frames[at].info.frame_id)
                    .await
                    .map(|rect| FrameRect {
                        x: rect.x + left,
                        y: rect.y + top,
                        ..rect
                    }),
                // Its parent is not laid out, so neither is it.
                None => None,
            };
            // What the browser measured in device pixels comes back a hair off.
            frames[at].info.rect = rect.map(FrameRect::rounded);
            if frames[at].session_id != parent_session {
                origins.push((
                    frames[at].session_id.clone(),
                    rect.map(|rect| (rect.x, rect.y)),
                ));
            }
        }
    }

    /// The content box of the `<iframe>` element that holds `frame_id`, as the session
    /// of its parent document sees it. `None` if the element has no box.
    async fn frame_element_rect(&self, parent_session: &str, frame_id: &str) -> Option<FrameRect> {
        let send = |method: &'static str, params: Value| {
            self.transport.send_command(
                Some(parent_session),
                method,
                Some(params),
                DEFAULT_CMD_TIMEOUT,
            )
        };
        let owner = send("DOM.getFrameOwner", json!({ "frameId": frame_id }))
            .await
            .ok()?;
        let model = send(
            "DOM.getBoxModel",
            json!({ "backendNodeId": owner["backendNodeId"] }),
        )
        .await
        .ok()?;
        let quad: Vec<f64> = model["model"]["content"]
            .as_array()?
            .iter()
            .filter_map(Value::as_f64)
            .collect();
        rect_around(&quad)
    }

    /// Gives back the sessions attached to look into frames.
    pub(crate) async fn detach(&self, sessions: Vec<String>) {
        let any = !sessions.is_empty();
        for session_id in &sessions {
            let _ = self
                .transport
                .send_command(
                    None,
                    "Target.detachFromTarget",
                    Some(json!({ "sessionId": session_id })),
                    DEFAULT_CMD_TIMEOUT,
                )
                .await;
        }
        // A browser that has its platform from this session puts its own back for the
        // whole page when a session leaves a frame that runs in the page's process (a
        // frame of the page's site inside one of another site), until the page next
        // navigates. One that has it from its command line is told nothing here.
        if any {
            self.say_again(|method| method == "Emulation.setUserAgentOverride")
                .await;
        }
    }

    /// Makes this page the one in front before it is given input, as a person has to
    /// switch to a tab before using it. A tab in the back is not drawn, and the browser
    /// never finishes delivering a mouse event to one. Nothing happens, and the page
    /// sees nothing, when it is in front already.
    pub(crate) async fn come_forward(&self) -> Result<(), CdpError> {
        self.bring_to_front().await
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
        self.come_forward().await?;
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
        self.come_forward().await?;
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
        self.come_forward().await?;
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
        self.come_forward().await?;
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
        self.come_forward().await?;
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

/// The commands that give a page the parts of a profile `scope` asks for, in the order
/// they are sent. Timezone and core count are always among them, and a position is when the
/// profile has one.
///
/// They hold for the page they are sent to and for as long as the session they were sent
/// through stays attached to it.
pub fn override_commands(
    ov: &ContextOverride,
    scope: OverrideScope,
) -> Result<Vec<(&'static str, Value)>, CdpError> {
    let mut commands = Vec::new();
    if scope.user_agent {
        commands.push((
            "Emulation.setUserAgentOverride",
            json!({
                "userAgent": ov.user_agent,
                "acceptLanguage": ov.accept_language,
                "platform": ov.platform,
                // Without the metadata the browser drops its `Sec-CH-UA` headers.
                "userAgentMetadata": serde_json::to_value(&ov.user_agent_metadata)?
            }),
        ));
    }
    if scope.device_metrics {
        commands.push((
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": ov.viewport_width,
                "height": ov.viewport_height,
                "screenWidth": ov.screen_width,
                "screenHeight": ov.screen_height,
                "deviceScaleFactor": ov.device_scale_factor,
                "mobile": false
            }),
        ));
    }
    commands.push((
        "Emulation.setTimezoneOverride",
        json!({ "timezoneId": ov.timezone }),
    ));
    if scope.locale {
        commands.push((
            "Emulation.setLocaleOverride",
            json!({ "locale": ov.locale }),
        ));
    }
    commands.push((
        "Emulation.setHardwareConcurrencyOverride",
        json!({ "hardwareConcurrency": ov.hardware_concurrency }),
    ));
    if let Some(position) = &ov.geolocation {
        commands.push((
            "Emulation.setGeolocationOverride",
            json!({
                "latitude": position.latitude,
                "longitude": position.longitude,
                "accuracy": position.accuracy
            }),
        ));
    }
    Ok(commands)
}

/// Whether a session said it has no frame of the id it was asked about: the frame is in
/// another process, or nowhere.
fn is_no_such_frame(err: &CdpError) -> bool {
    matches!(err, CdpError::Protocol { message, .. } if message.contains("No frame"))
}

/// Lists a frame tree as `Page.getFrameTree` gives it, parents first. `parent` overrides
/// the parent of the tree's root, which a session only knows for frames of its process.
fn collect_frames(
    tree: &Value,
    parent: Option<&str>,
    session_id: &str,
    out: &mut Vec<ReachableFrame>,
) {
    let frame = &tree["frame"];
    let Some(frame_id) = frame["id"].as_str() else {
        return;
    };
    let text = |key: &str| frame[key].as_str().unwrap_or_default().to_string();
    out.push(ReachableFrame {
        info: FrameInfo {
            frame_id: frame_id.to_string(),
            parent_id: parent.or(frame["parentId"].as_str()).map(str::to_string),
            url: text("url"),
            name: text("name"),
            rect: None,
        },
        session_id: session_id.to_string(),
        loader_id: text("loaderId"),
    });
    for child in tree["childFrames"].as_array().into_iter().flatten() {
        collect_frames(child, None, session_id, out);
    }
}

/// The upright rectangle around a quad given as `x1, y1, ..., x4, y4`. A frame that is
/// rotated or skewed has no rectangle of its own.
fn rect_around(quad: &[f64]) -> Option<FrameRect> {
    if quad.len() != 8 {
        return None;
    }
    let span = |offset: usize| {
        let values = || quad.iter().skip(offset).step_by(2).copied();
        (
            values().fold(f64::INFINITY, f64::min),
            values().fold(f64::NEG_INFINITY, f64::max),
        )
    };
    let ((left, right), (top, bottom)) = (span(0), span(1));
    Some(FrameRect {
        x: left,
        y: top,
        width: right - left,
        height: bottom - top,
    })
}

/// Whether a locale was refused because another session has set one for the process.
fn is_locale_taken(err: &CdpError) -> bool {
    matches!(err, CdpError::Protocol { message, .. } if message.contains("already in effect"))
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
    fn a_frame_tree_is_listed_parents_first() {
        let tree = json!({
            "frame": { "id": "ROOT", "url": "https://a.example/", "name": "" },
            "childFrames": [
                {
                    "frame": { "id": "A", "parentId": "ROOT", "url": "https://a.example/a", "name": "left" },
                    "childFrames": [
                        { "frame": { "id": "A1", "parentId": "A", "url": "about:blank" } }
                    ]
                },
                { "frame": { "id": "B", "parentId": "ROOT", "url": "https://a.example/b" } }
            ]
        });
        let mut frames = Vec::new();
        collect_frames(&tree, None, "S", &mut frames);
        let listed: Vec<_> = frames
            .iter()
            .map(|frame| {
                (
                    frame.info.frame_id.as_str(),
                    frame.info.parent_id.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("ROOT", None),
                ("A", Some("ROOT")),
                ("A1", Some("A")),
                ("B", Some("ROOT"))
            ]
        );
        assert_eq!(frames[1].info.name, "left");
        assert!(frames.iter().all(|frame| frame.session_id == "S"));

        // The root of a frame from another process is told where it hangs.
        let elsewhere = json!({ "frame": { "id": "X", "url": "https://b.example/" } });
        collect_frames(&elsewhere, Some("A"), "S2", &mut frames);
        let last = frames.last().unwrap();
        assert_eq!(last.info.parent_id.as_deref(), Some("A"));
        assert_eq!(last.session_id, "S2");
    }

    #[test]
    fn a_quad_is_given_as_the_rectangle_around_it() {
        let upright = [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0];
        assert_eq!(
            rect_around(&upright),
            Some(FrameRect {
                x: 10.0,
                y: 20.0,
                width: 100.0,
                height: 50.0
            })
        );
        // Turned by a quarter: the corners come in another order.
        let turned = [60.0, 0.0, 60.0, 100.0, 10.0, 100.0, 10.0, 0.0];
        assert_eq!(
            rect_around(&turned),
            Some(FrameRect {
                x: 10.0,
                y: 0.0,
                width: 50.0,
                height: 100.0
            })
        );
        assert_eq!(rect_around(&[1.0, 2.0]), None);
        let fine = FrameRect {
            x: 54.79999923706055,
            y: 215.1999969482422,
            width: 200.00000381469727,
            height: 80.0,
        };
        assert_eq!(
            fine.rounded(),
            FrameRect {
                x: 54.8,
                y: 215.2,
                width: 200.0,
                height: 80.0
            }
        );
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
