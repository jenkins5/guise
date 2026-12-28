//! Navigation results and load tracking for [`TargetSession::navigate`].
//!
//! Everything here is pure: it interprets what the browser reported, so it can be tested
//! without a browser.
//!
//! [`TargetSession::navigate`]: crate::TargetSession::navigate

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::CdpError;

/// Longest URL shown in an error message; `data:` URLs can be megabytes long.
const MAX_URL_IN_ERROR: usize = 200;

/// Says that the process of the page is gone. No navigation gets past it.
pub(crate) const CRASHED: &str = "Inspector.targetCrashed";

/// How far a navigation has to get before `navigate` returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WaitUntil {
    /// The server answered and the new document replaced the old one.
    Commit,
    /// The document is parsed (`DOMContentLoaded`); images and frames may still be loading.
    DomContentLoaded,
    /// The `load` event fired.
    #[default]
    Load,
}

impl WaitUntil {
    /// Name of the `Page.lifecycleEvent` that marks this point, if it is one.
    fn lifecycle_event(self) -> Option<&'static str> {
        match self {
            Self::Commit => None,
            Self::DomContentLoaded => Some("DOMContentLoaded"),
            Self::Load => Some("load"),
        }
    }

    /// What a timed-out navigation was still waiting for.
    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::Commit => "the server's response",
            Self::DomContentLoaded => "DOMContentLoaded",
            Self::Load => "the load event",
        }
    }

    /// Whether a document in `ready_state` (`document.readyState`) has reached this point.
    pub(crate) fn reached_by(self, ready_state: &str) -> bool {
        match self {
            Self::Commit => true,
            Self::DomContentLoaded => matches!(ready_state, "interactive" | "complete"),
            Self::Load => ready_state == "complete",
        }
    }
}

/// What a navigation request turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NavigationOutcome {
    /// A new document was loaded, up to the requested [`WaitUntil`] point.
    Document,
    /// Only the fragment or history state changed; the document stayed.
    SameDocument,
    /// The response was a download; the page stayed on its document.
    Download,
    /// A `javascript:` URL ran in the page; nothing was navigated.
    Script,
}

/// The result of a successful [`TargetSession::navigate`](crate::TargetSession::navigate).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Navigation {
    pub frame_id: String,
    /// Identifies the new document; absent when no document was loaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loader_id: Option<String>,
    pub is_download: bool,
    pub outcome: NavigationOutcome,
    /// What the page shows now, which a redirect may have made another address than the
    /// one that was asked for. Absent if the page could not say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Which way to go in what a page has shown before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Back,
    Forward,
}

impl Direction {
    pub fn name(self) -> &'static str {
        match self {
            Self::Back => "back",
            Self::Forward => "forward",
        }
    }

    /// The entry next to the current one, of what `Page.getNavigationHistory` returned.
    pub(crate) fn entry(self, history: &Value) -> Option<HistoryEntry> {
        let current = usize::try_from(history["currentIndex"].as_u64()?).ok()?;
        let at = match self {
            Self::Back => current.checked_sub(1)?,
            Self::Forward => current + 1,
        };
        HistoryEntry::at(history, at)
    }
}

/// Something a page has shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub(crate) id: i64,
    pub url: String,
}

impl HistoryEntry {
    fn at(history: &Value, at: usize) -> Option<Self> {
        let entry = history["entries"].get(at)?;
        Some(Self {
            id: entry["id"].as_i64()?,
            url: entry["url"].as_str()?.to_string(),
        })
    }

    /// What the page shows now.
    pub(crate) fn current(history: &Value) -> Option<Self> {
        let current = usize::try_from(history["currentIndex"].as_u64()?).ok()?;
        Self::at(history, current)
    }
}

/// Shortens a URL for use in an error message.
pub fn url_for_error(url: &str) -> String {
    if url.len() <= MAX_URL_IN_ERROR {
        return url.to_string();
    }
    let mut end = MAX_URL_IN_ERROR;
    while !url.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &url[..end])
}

fn is_javascript_url(url: &str) -> bool {
    const SCHEME: &str = "javascript:";
    url.trim_start()
        .get(..SCHEME.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(SCHEME))
}

/// Interprets the result of `Page.navigate`.
///
/// A navigation the browser could not carry out still "succeeds" at the protocol level
/// and only carries an `errorText`; that becomes [`CdpError::NavigationFailed`] here.
/// Downloads and `javascript:` URLs also carry `net::ERR_ABORTED`, because no document
/// was loaded, but they did what was asked.
pub(crate) fn classify(url: &str, result: &Value) -> Result<Navigation, CdpError> {
    let text = |key: &str| result.get(key).and_then(Value::as_str);
    let frame_id = text("frameId")
        .ok_or_else(|| CdpError::UnexpectedResponse("Page.navigate without frameId".to_string()))?
        .to_string();
    let loader_id = text("loaderId").map(str::to_string);
    let is_download = result.get("isDownload").and_then(Value::as_bool) == Some(true);
    let error_text = text("errorText");

    let outcome = if is_download {
        NavigationOutcome::Download
    } else if loader_id.is_none() && is_javascript_url(url) {
        NavigationOutcome::Script
    } else if let Some(reason) = error_text {
        return Err(CdpError::NavigationFailed {
            url: url_for_error(url),
            reason: reason.to_string(),
        });
    } else if loader_id.is_none() {
        NavigationOutcome::SameDocument
    } else {
        NavigationOutcome::Document
    };

    Ok(Navigation {
        frame_id,
        loader_id,
        is_download,
        outcome,
        url: None,
    })
}

/// What an event means for the navigation being waited on.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LoadProgress {
    Waiting,
    Reached,
    /// The page moved on to a document that could not be loaded (an error page).
    Failed {
        url: String,
    },
}

/// Follows the main frame from the document a navigation committed until it reaches the
/// requested point.
///
/// Events are matched on the document's loader id, so a `load` event of the page that
/// was showing before cannot end the wait. A page that redirects from script or
/// `<meta refresh>` before it finished loading never fires its own `load` event; the
/// tracker then follows the frame to the document that replaced it.
#[derive(Debug)]
pub(crate) struct LoadTracker {
    frame_id: String,
    /// The document being waited on; `None` accepts whichever document is showing.
    loader_id: Option<String>,
    /// Set once the navigation's own document was seen. Documents committed earlier
    /// belong to an older navigation and are not followed.
    committed: bool,
    event_name: &'static str,
}

impl LoadTracker {
    /// Returns `None` for [`WaitUntil::Commit`], which has nothing left to wait for.
    pub(crate) fn new(frame_id: &str, loader_id: &str, wait_until: WaitUntil) -> Option<Self> {
        Some(Self {
            frame_id: frame_id.to_string(),
            loader_id: Some(loader_id.to_string()),
            committed: false,
            event_name: wait_until.lifecycle_event()?,
        })
    }

    /// Whether `observe` looks at events of this kind at all.
    pub(crate) fn is_relevant(method: &str) -> bool {
        matches!(method, "Page.frameNavigated" | "Page.lifecycleEvent")
    }

    /// Stops matching on the loader id. Used after events were lost, when it is no longer
    /// known which document the frame is showing.
    pub(crate) fn accept_any_document(&mut self) {
        self.loader_id = None;
        self.committed = true;
    }

    /// Feeds one event of the page's own CDP session.
    pub(crate) fn observe(&mut self, method: &str, params: &Value) -> LoadProgress {
        match method {
            "Page.frameNavigated" => self.on_frame_navigated(&params["frame"]),
            "Page.lifecycleEvent" => self.on_lifecycle_event(params),
            _ => LoadProgress::Waiting,
        }
    }

    fn on_frame_navigated(&mut self, frame: &Value) -> LoadProgress {
        let is_main_frame =
            frame["id"].as_str() == Some(&self.frame_id) && frame.get("parentId").is_none();
        let (true, Some(loader)) = (is_main_frame, frame["loaderId"].as_str()) else {
            return LoadProgress::Waiting;
        };
        let Some(current) = self.loader_id.as_deref() else {
            return LoadProgress::Waiting;
        };

        if loader == current {
            self.committed = true;
        } else if self.committed {
            // The document redirected before it finished loading.
            if let Some(unreachable) = frame["unreachableUrl"].as_str() {
                return LoadProgress::Failed {
                    url: unreachable.to_string(),
                };
            }
            self.loader_id = Some(loader.to_string());
        }
        LoadProgress::Waiting
    }

    fn on_lifecycle_event(&mut self, params: &Value) -> LoadProgress {
        if params["frameId"].as_str() != Some(&self.frame_id) {
            return LoadProgress::Waiting;
        }
        if let Some(current) = self.loader_id.as_deref() {
            if params["loaderId"].as_str() != Some(current) {
                return LoadProgress::Waiting;
            }
            self.committed = true;
        }
        if params["name"].as_str() == Some(self.event_name) {
            LoadProgress::Reached
        } else {
            LoadProgress::Waiting
        }
    }
}

/// Where a move through the history, or a reload, has got to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Progress {
    Waiting,
    Arrived(NavigationOutcome),
    /// The page shows an error instead of what was asked for.
    Unreachable,
    /// The page it arrived at went on to one that could not be loaded.
    Redirected {
        unreachable: String,
    },
}

/// Follows a move through the history, or a reload.
///
/// The browser answers these before anything has happened, so all there is to go by are
/// its events. They differ from those of a navigation to a URL: a page that was kept in
/// the back/forward cache is shown again as it was, loaded already, and has no `load`
/// event any more.
#[derive(Debug)]
pub(crate) struct Journey {
    frame_id: String,
    wait_until: WaitUntil,
    /// The document that is being fetched, once that has begun.
    loader_id: Option<String>,
    /// It leads to another place in the document that is showing already.
    within: bool,
    /// Follows the new document once it is showing.
    loading: Option<LoadTracker>,
    stopped: bool,
}

impl Journey {
    pub(crate) const EVENTS: &'static [&'static str] = &[
        "Page.frameStartedNavigating",
        "Page.frameStoppedLoading",
        "Page.frameNavigated",
        "Page.navigatedWithinDocument",
        "Page.lifecycleEvent",
        "Page.downloadWillBegin",
        CRASHED,
    ];

    pub(crate) fn new(frame_id: &str, wait_until: WaitUntil) -> Self {
        Self {
            frame_id: frame_id.to_string(),
            wait_until,
            loader_id: None,
            within: false,
            loading: None,
            stopped: false,
        }
    }

    /// The document it arrived at.
    pub(crate) fn loader_id(&self) -> Option<&str> {
        self.loader_id.as_deref()
    }

    /// Whether the new document is showing, loaded or not.
    pub(crate) fn committed(&self) -> bool {
        self.loading.is_some()
    }

    /// Whether the browser gave up fetching without a document to show for it. It says
    /// the same just before it brings back a page from its cache, or tells of a download,
    /// so this means something only when nothing else follows.
    pub(crate) fn stopped(&self) -> bool {
        self.stopped && !self.committed()
    }

    pub(crate) fn observe(&mut self, method: &str, params: &Value) -> Progress {
        let frame = &params["frame"];
        let about = params["frameId"].as_str().or(frame["id"].as_str());
        if about != Some(&self.frame_id) {
            return Progress::Waiting;
        }
        if let Some(loading) = &mut self.loading {
            return match loading.observe(method, params) {
                LoadProgress::Waiting => Progress::Waiting,
                LoadProgress::Reached => Progress::Arrived(NavigationOutcome::Document),
                LoadProgress::Failed { url } => Progress::Redirected { unreachable: url },
            };
        }
        if method == "Page.frameStartedNavigating" {
            let kind = params["navigationType"].as_str().unwrap_or_default();
            // What the page itself was up to before is of no interest. Once this has
            // begun, though, another document takes its place.
            let ours = ["history", "reload", "restore"]
                .iter()
                .any(|start| kind.starts_with(start));
            if ours || (self.loader_id.is_some() && kind == "differentDocument") {
                self.loader_id = params["loaderId"].as_str().map(str::to_string);
                self.within = kind == "historySameDocument";
                self.stopped = false;
            }
            return Progress::Waiting;
        }
        let Some(loader_id) = self.loader_id.clone() else {
            return Progress::Waiting;
        };
        match method {
            "Page.navigatedWithinDocument" if self.within => {
                self.loader_id = None;
                Progress::Arrived(NavigationOutcome::SameDocument)
            }
            "Page.downloadWillBegin" => {
                self.loader_id = None;
                Progress::Arrived(NavigationOutcome::Download)
            }
            "Page.frameStoppedLoading" => {
                self.stopped = true;
                Progress::Waiting
            }
            // It has a document of its own, and not the one that was going to be fetched.
            "Page.frameNavigated" if params["type"] == "BackForwardCacheRestore" => {
                self.loader_id = frame["loaderId"].as_str().map(str::to_string);
                Progress::Arrived(NavigationOutcome::Document)
            }
            "Page.frameNavigated" if frame["loaderId"] == *loader_id => {
                if !frame["unreachableUrl"].is_null() {
                    return Progress::Unreachable;
                }
                self.loading = LoadTracker::new(&self.frame_id, &loader_id, self.wait_until);
                match &mut self.loading {
                    Some(loading) => {
                        loading.observe(method, params);
                        Progress::Waiting
                    }
                    None => Progress::Arrived(NavigationOutcome::Document),
                }
            }
            _ => Progress::Waiting,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const FRAME: &str = "F1";

    fn navigated(loader: &str) -> Value {
        json!({ "frame": { "id": FRAME, "loaderId": loader, "url": "http://a.test/" } })
    }

    fn lifecycle(loader: &str, name: &str) -> Value {
        json!({ "frameId": FRAME, "loaderId": loader, "name": name })
    }

    fn started(kind: &str) -> Value {
        json!({ "frameId": FRAME, "loaderId": "L2", "navigationType": kind, "url": "u" })
    }

    /// A journey that has been told these events, and what it said to the last one.
    fn told(wait_until: WaitUntil, events: &[(&str, Value)]) -> (Journey, Progress) {
        let mut journey = Journey::new(FRAME, wait_until);
        let mut said = Progress::Waiting;
        for (at, (method, params)) in events.iter().enumerate() {
            assert_eq!(said, Progress::Waiting, "done before event {at}");
            said = journey.observe(&format!("Page.{method}"), params);
        }
        (journey, said)
    }

    #[test]
    fn a_page_from_the_cache_is_there_at_once() {
        let mut restored = navigated("L1");
        restored["type"] = json!("BackForwardCacheRestore");
        let stopped = json!({ "frameId": FRAME });
        let (journey, said) = told(
            WaitUntil::Load,
            &[
                (
                    "frameStartedNavigating",
                    started("historyDifferentDocument"),
                ),
                ("frameStoppedLoading", stopped),
                ("frameNavigated", restored),
            ],
        );
        assert_eq!(said, Progress::Arrived(NavigationOutcome::Document));
        assert_eq!(journey.loader_id(), Some("L1"));
    }

    #[test]
    fn a_reload_is_followed_to_its_own_load_event() {
        let (journey, said) = told(
            WaitUntil::Load,
            &[
                // Of the document that was there before, and of a navigation of the page's.
                ("lifecycleEvent", lifecycle("L1", "load")),
                ("frameStartedNavigating", started("differentDocument")),
                ("frameNavigated", navigated("L2")),
                ("frameStartedNavigating", started("reload")),
                ("lifecycleEvent", lifecycle("L1", "load")),
                ("frameNavigated", navigated("L2")),
                ("lifecycleEvent", lifecycle("L2", "DOMContentLoaded")),
                ("lifecycleEvent", lifecycle("L2", "load")),
            ],
        );
        assert_eq!(said, Progress::Arrived(NavigationOutcome::Document));
        assert_eq!(journey.loader_id(), Some("L2"));

        let committed = [
            ("frameStartedNavigating", started("reload")),
            ("frameNavigated", navigated("L2")),
        ];
        let (_, said) = told(WaitUntil::Commit, &committed);
        assert_eq!(said, Progress::Arrived(NavigationOutcome::Document));
        let (journey, said) = told(WaitUntil::Load, &committed);
        assert_eq!((said, journey.committed()), (Progress::Waiting, true));
    }

    #[test]
    fn a_page_that_goes_elsewhere_meanwhile_is_followed() {
        let mut other = started("differentDocument");
        other["loaderId"] = json!("L3");
        let (journey, said) = told(
            WaitUntil::Commit,
            &[
                ("frameStartedNavigating", started("reload")),
                ("frameStartedNavigating", other),
                ("frameNavigated", navigated("L3")),
            ],
        );
        assert_eq!(said, Progress::Arrived(NavigationOutcome::Document));
        assert_eq!(journey.loader_id(), Some("L3"));
    }

    #[test]
    fn a_move_can_end_without_a_document() {
        let start = |kind| ("frameStartedNavigating", started(kind));
        let on_frame = json!({ "frameId": FRAME });
        // The page adding to its history by itself while something else is on its way.
        let (_, said) = told(
            WaitUntil::Load,
            &[
                start("reload"),
                ("navigatedWithinDocument", on_frame.clone()),
            ],
        );
        assert_eq!(said, Progress::Waiting);
        let (journey, said) = told(
            WaitUntil::Load,
            &[
                start("historySameDocument"),
                ("navigatedWithinDocument", on_frame.clone()),
            ],
        );
        assert_eq!(said, Progress::Arrived(NavigationOutcome::SameDocument));
        assert_eq!(journey.loader_id(), None);

        let (mut journey, said) = told(
            WaitUntil::Load,
            &[start("reload"), ("frameStoppedLoading", on_frame.clone())],
        );
        assert_eq!((said, journey.stopped()), (Progress::Waiting, true));
        assert_eq!(
            journey.observe("Page.downloadWillBegin", &on_frame),
            Progress::Arrived(NavigationOutcome::Download)
        );

        let mut error_page = navigated("L2");
        error_page["frame"]["unreachableUrl"] = json!("http://a.test/");
        let (_, said) = told(
            WaitUntil::Load,
            &[start("reload"), ("frameNavigated", error_page)],
        );
        assert_eq!(said, Progress::Unreachable);

        // What happens in the frames of a page is not about the page.
        let elsewhere = json!({ "frameId": "F2" });
        let (journey, said) = told(
            WaitUntil::Load,
            &[start("reload"), ("frameStoppedLoading", elsewhere)],
        );
        assert_eq!((said, journey.stopped()), (Progress::Waiting, false));
    }

    #[test]
    fn the_history_has_an_end_in_both_directions() {
        let history = |current: u64| {
            json!({ "currentIndex": current, "entries": [
                { "id": 2, "url": "about:blank" }, { "id": 7, "url": "http://a.test/" }
            ]})
        };
        let there = Some(HistoryEntry {
            id: 7,
            url: "http://a.test/".to_string(),
        });
        assert_eq!(Direction::Forward.entry(&history(0)), there);
        assert_eq!(HistoryEntry::current(&history(1)), there);
        assert_eq!(Direction::Back.entry(&history(0)), None);
        assert_eq!(Direction::Back.entry(&history(1)).map(|e| e.id), Some(2));
        assert_eq!(Direction::Forward.entry(&history(1)), None);
    }

    fn tracker(loader: &str, wait_until: WaitUntil) -> LoadTracker {
        LoadTracker::new(FRAME, loader, wait_until).expect("waits for an event")
    }

    #[test]
    fn classifies_a_new_document() {
        let nav = classify(
            "http://a.test/",
            &json!({ "frameId": "F1", "loaderId": "L1", "isDownload": false }),
        )
        .unwrap();
        assert_eq!(nav.outcome, NavigationOutcome::Document);
        assert_eq!(nav.loader_id.as_deref(), Some("L1"));
    }

    #[test]
    fn a_result_without_a_loader_is_a_same_document_navigation() {
        let nav = classify(
            "http://a.test/#top",
            &json!({ "frameId": "F1", "isDownload": false }),
        )
        .unwrap();
        assert_eq!(nav.outcome, NavigationOutcome::SameDocument);
        assert_eq!(nav.loader_id, None);
    }

    #[test]
    fn a_download_is_not_a_failure() {
        let nav = classify(
            "http://a.test/file.bin",
            &json!({
                "frameId": "F1", "loaderId": "L1", "isDownload": true,
                "errorText": "net::ERR_ABORTED"
            }),
        )
        .unwrap();
        assert_eq!(nav.outcome, NavigationOutcome::Download);
        assert!(nav.is_download);
    }

    #[test]
    fn a_javascript_url_is_a_script_run() {
        let result = json!({ "frameId": "F1", "errorText": "net::ERR_ABORTED" });
        for url in ["javascript:void(0)", "  JavaScript:alert(1)"] {
            assert_eq!(
                classify(url, &result).unwrap().outcome,
                NavigationOutcome::Script,
                "{url}"
            );
        }
    }

    #[test]
    fn an_error_text_is_a_failed_navigation() {
        let failed = |result: Value| match classify("http://a.test/", &result) {
            Err(CdpError::NavigationFailed { reason, .. }) => reason,
            other => panic!("expected a failed navigation, got {other:?}"),
        };
        assert_eq!(
            failed(json!({
                "frameId": "F1", "loaderId": "L1", "isDownload": false,
                "errorText": "net::ERR_CONNECTION_REFUSED"
            })),
            "net::ERR_CONNECTION_REFUSED"
        );
        // An aborted navigation that is neither a download nor a script (HTTP 204, say).
        assert_eq!(
            failed(json!({
                "frameId": "F1", "loaderId": "L1", "isDownload": false,
                "errorText": "net::ERR_ABORTED"
            })),
            "net::ERR_ABORTED"
        );
        // Without a loader, an error is only expected for `javascript:` URLs.
        assert_eq!(
            failed(json!({ "frameId": "F1", "errorText": "net::ERR_ABORTED" })),
            "net::ERR_ABORTED"
        );
    }

    #[test]
    fn long_urls_are_shortened_in_errors() {
        let url = format!("data:text/html,{}", "é".repeat(500));
        let shown = url_for_error(&url);
        assert!(shown.len() <= MAX_URL_IN_ERROR + '…'.len_utf8());
        assert!(shown.ends_with('…'));
        assert_eq!(url_for_error("http://a.test/"), "http://a.test/");
    }

    #[test]
    fn wait_until_parses_from_lowercase_names() {
        let parse = |s: &str| serde_json::from_value::<WaitUntil>(json!(s));
        assert_eq!(parse("commit").unwrap(), WaitUntil::Commit);
        assert_eq!(
            parse("domcontentloaded").unwrap(),
            WaitUntil::DomContentLoaded
        );
        assert_eq!(parse("load").unwrap(), WaitUntil::Load);
        assert!(parse("networkidle").is_err());
        assert_eq!(WaitUntil::default(), WaitUntil::Load);
    }

    #[test]
    fn commit_has_nothing_to_track() {
        assert!(LoadTracker::new(FRAME, "L1", WaitUntil::Commit).is_none());
    }

    #[test]
    fn reaches_load_on_the_navigations_own_document() {
        let mut t = tracker("L2", WaitUntil::Load);
        assert_eq!(
            t.observe("Page.frameNavigated", &navigated("L2")),
            LoadProgress::Waiting
        );
        assert_eq!(
            t.observe("Page.lifecycleEvent", &lifecycle("L2", "DOMContentLoaded")),
            LoadProgress::Waiting
        );
        assert_eq!(
            t.observe("Page.lifecycleEvent", &lifecycle("L2", "load")),
            LoadProgress::Reached
        );
    }

    #[test]
    fn dom_content_loaded_ends_the_wait_early() {
        let mut t = tracker("L2", WaitUntil::DomContentLoaded);
        assert_eq!(
            t.observe("Page.lifecycleEvent", &lifecycle("L2", "DOMContentLoaded")),
            LoadProgress::Reached
        );
    }

    #[test]
    fn ignores_the_previous_documents_load_event() {
        let mut t = tracker("L2", WaitUntil::Load);
        // The page that was showing before finishes loading while the new one is requested.
        assert_eq!(
            t.observe("Page.frameNavigated", &navigated("L1")),
            LoadProgress::Waiting
        );
        assert_eq!(
            t.observe("Page.lifecycleEvent", &lifecycle("L1", "load")),
            LoadProgress::Waiting
        );
        assert_eq!(
            t.observe("Page.frameNavigated", &navigated("L2")),
            LoadProgress::Waiting
        );
        assert_eq!(
            t.observe("Page.lifecycleEvent", &lifecycle("L2", "load")),
            LoadProgress::Reached
        );
    }

    #[test]
    fn ignores_other_frames() {
        let mut t = tracker("L2", WaitUntil::Load);
        let child_load = json!({ "frameId": "CHILD", "loaderId": "L2", "name": "load" });
        assert_eq!(
            t.observe("Page.lifecycleEvent", &child_load),
            LoadProgress::Waiting
        );
        let child_nav = json!({ "frame": { "id": "CHILD", "parentId": FRAME, "loaderId": "L9" } });
        assert_eq!(
            t.observe("Page.frameNavigated", &child_nav),
            LoadProgress::Waiting
        );
        assert_eq!(
            t.observe("Page.lifecycleEvent", &lifecycle("L9", "load")),
            LoadProgress::Waiting
        );
    }

    #[test]
    fn follows_a_redirect_made_before_the_document_loaded() {
        let mut t = tracker("L2", WaitUntil::Load);
        assert_eq!(
            t.observe("Page.frameNavigated", &navigated("L2")),
            LoadProgress::Waiting
        );
        // The page set `location.href` while parsing: its own load event never comes.
        assert_eq!(
            t.observe("Page.frameNavigated", &navigated("L3")),
            LoadProgress::Waiting
        );
        assert_eq!(
            t.observe("Page.lifecycleEvent", &lifecycle("L2", "load")),
            LoadProgress::Waiting
        );
        assert_eq!(
            t.observe("Page.lifecycleEvent", &lifecycle("L3", "load")),
            LoadProgress::Reached
        );
    }

    #[test]
    fn a_redirect_to_an_unreachable_page_fails() {
        let mut t = tracker("L2", WaitUntil::Load);
        t.observe("Page.lifecycleEvent", &lifecycle("L2", "init"));
        let error_page = json!({ "frame": {
            "id": FRAME, "loaderId": "L3", "url": "chrome-error://chromewebdata/",
            "unreachableUrl": "http://gone.test/"
        } });
        assert_eq!(
            t.observe("Page.frameNavigated", &error_page),
            LoadProgress::Failed {
                url: "http://gone.test/".to_string()
            }
        );
    }

    #[test]
    fn accepts_any_document_after_events_were_lost() {
        let mut t = tracker("L2", WaitUntil::Load);
        t.accept_any_document();
        assert_eq!(
            t.observe("Page.frameNavigated", &navigated("L7")),
            LoadProgress::Waiting
        );
        assert_eq!(
            t.observe("Page.lifecycleEvent", &lifecycle("L7", "load")),
            LoadProgress::Reached
        );
    }

    #[test]
    fn ready_state_tells_whether_the_point_was_reached() {
        assert!(!WaitUntil::Load.reached_by("interactive"));
        assert!(WaitUntil::Load.reached_by("complete"));
        assert!(!WaitUntil::DomContentLoaded.reached_by("loading"));
        assert!(WaitUntil::DomContentLoaded.reached_by("interactive"));
    }
}
