//! Looks after every page of a browser: answers its dialogs and keeps it from loading
//! what its session does not want loaded.
//!
//! Both have to be arranged before a page runs its first script. The browser reports a
//! dialog only to a client that enabled the `Page` domain for that page before the dialog
//! opened; any other dialog stays open for good. And a request is only held back for a
//! decision if that was asked for before it was made. So the browser is told to hand over
//! each new page paused (`Target.setAutoAttach`), also a popup nobody asked for, and the
//! page is let go once everything is set up for it.
//!
//! Requests are held back per frame process: a frame from another site than its page runs
//! in a process of its own and is handed over paused the same way, but only in a context
//! that blocks something. Sessions that block nothing get no `Fetch` domain and no hold
//! on their frames.
//!
//! The browser tells about downloads as well, but not whose they are (see
//! [`Pages::on_download`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, info};

use crate::dialogs::{Dialog, DialogLog, DialogPolicy, reading_time};
use crate::downloads::{DownloadDir, DownloadLog};
use crate::error::CdpError;
use crate::resources::ResourceType;
use crate::session::cancel_download;
use crate::transport::{CdpEvent, CdpTransport, Posted};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// The events that must not be missed: a page that is not let go never starts, a dialog
/// that is not answered never closes, and a request that is held back and not decided
/// never ends.
const WATCHED_EVENTS: &[&str] = &[
    "Target.attachedToTarget",
    "Target.detachedFromTarget",
    "Page.javascriptDialogOpening",
    "Page.frameNavigated",
    "Fetch.requestPaused",
    "Page.downloadWillBegin",
    "Browser.downloadWillBegin",
    "Browser.downloadProgress",
];

/// What a renderer process takes from one session only, and refuses from the others
/// that share the process ("Another locale override is already in effect").
const ONE_PER_PROCESS: &str = "Emulation.setLocaleOverride";

/// What holds for the pages of one browser context, popups and frames included.
#[derive(Debug, Clone, Default)]
pub struct PageRules {
    /// How dialogs are answered.
    pub dialogs: DialogPolicy,
    /// The kinds of requests that are refused.
    pub blocked_resources: Vec<ResourceType>,
    /// Where the browser was told to put the downloads of this context
    /// ([`direct_downloads`](crate::StealthCdpClient::direct_downloads)), if it keeps any.
    pub downloads: Option<DownloadDir>,
    /// Commands every page the context gets from now on is sent before it starts: the
    /// identity a page is given one at a time (see
    /// [`override_commands`](crate::override_commands)). Pages the context has already
    /// are not sent them.
    pub setup: Vec<(&'static str, Value)>,
}

/// What was noted about the pages of one browser context.
#[derive(Debug, Clone, Default)]
pub struct PageReport {
    /// The dialogs they opened and the answers given.
    pub dialogs: DialogLog,
    /// What they downloaded, or tried to.
    pub downloads: DownloadLog,
    blocked: Arc<AtomicU64>,
}

impl PageReport {
    /// How many requests were refused because of their kind.
    pub fn blocked_requests(&self) -> u64 {
        self.blocked.load(Ordering::Relaxed)
    }
}

struct Context {
    rules: PageRules,
    report: PageReport,
}

/// One command to a page.
#[derive(Debug, PartialEq)]
struct Step {
    /// How long to wait before sending it.
    after: Duration,
    method: &'static str,
    params: Option<Value>,
    /// The session to send it through, where that is not the one the work is for.
    through: Option<String>,
}

impl Step {
    fn now(method: &'static str) -> Self {
        Self::with(method, None)
    }

    fn with(method: &'static str, params: Option<Value>) -> Self {
        Self {
            after: Duration::ZERO,
            method,
            params,
            through: None,
        }
    }
}

/// What to send to one page in answer to an event, in this order.
#[derive(Debug, PartialEq)]
struct Work {
    session_id: String,
    steps: Vec<Step>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Page,
    /// A frame that runs in another process than the page it is part of.
    Frame,
}

struct Minded {
    target_id: String,
    browser_context_id: String,
    kind: Kind,
}

/// The pages and frames of a browser and the session each one is looked after through.
#[derive(Default)]
struct Pages {
    contexts: HashMap<String, Context>,
    /// Session id to what it belongs to.
    minded: HashMap<String, Minded>,
    /// Target id to the session that minds it. A page can have more sessions (the one a
    /// caller drives it through hears of its dialogs too); only the first one acts.
    sessions: HashMap<String, String>,
    /// The downloads that are running, by the browser's id.
    downloads: HashMap<String, Download>,
}

/// Whose a download is.
enum Download {
    Of(String),
    /// Not known yet. Holds what the browser said when it began.
    Unplaced(Value),
}

impl Pages {
    /// Notes what the browser says about a download. Returns the context and id of one
    /// that is to be stopped.
    ///
    /// The browser tells of the downloads of all contexts alike. Whose one is shows in
    /// the page it is told to first; a frame that runs in a process of its own has none
    /// that hears of it. That one is told by the directory it is written to. What such a
    /// frame was refused in a browser with several contexts stays unknown.
    fn on_download(&mut self, event: &CdpEvent) -> Option<(String, String)> {
        let params = &event.params;
        let guid = params["guid"].as_str()?;
        match event.method.as_str() {
            "Page.downloadWillBegin" => {
                let page = self.minded.get(event.session_id.as_deref()?)?;
                let context_id = page.browser_context_id.clone();
                self.place_download(guid, context_id, params);
                None
            }
            "Browser.downloadWillBegin" => {
                if !self.downloads.contains_key(guid) {
                    let mut contexts = self.contexts.keys();
                    match (contexts.next().cloned(), contexts.next()) {
                        (Some(only), None) => self.place_download(guid, only, params),
                        _ => {
                            let unplaced = Download::Unplaced(params.clone());
                            self.downloads.insert(guid.to_string(), unplaced);
                        }
                    }
                }
                None
            }
            "Browser.downloadProgress" => {
                if let Some(Download::Unplaced(began)) = self.downloads.get(guid) {
                    let began = began.clone();
                    let holder = self
                        .contexts
                        .iter()
                        .find(|(_, context)| context.report.downloads.holds(guid))
                        .map(|(context_id, _)| context_id.clone());
                    if let Some(holder) = holder {
                        self.place_download(guid, holder, &began);
                    }
                }
                let context_id = match self.downloads.get(guid) {
                    Some(Download::Of(context_id)) => Some(context_id.clone()),
                    _ => None,
                };
                if params["state"] != "inProgress" {
                    self.downloads.remove(guid);
                }
                let context_id = context_id?;
                let log = &self.contexts.get(&context_id)?.report.downloads;
                log.progress(guid, params)
                    .then(|| (context_id, guid.to_string()))
            }
            _ => None,
        }
    }

    fn place_download(&mut self, guid: &str, context_id: String, began: &Value) {
        if let Some(context) = self.contexts.get(&context_id) {
            info!(url = %began["url"], context_id, "a page started a download");
            context.report.downloads.begin(guid, began);
            self.downloads
                .insert(guid.to_string(), Download::Of(context_id));
        }
    }

    fn on_event(&mut self, event: &CdpEvent) -> Option<Work> {
        match event.method.as_str() {
            "Target.attachedToTarget" => {
                self.on_attached(event.session_id.as_deref(), &event.params)
            }
            "Target.detachedFromTarget" => {
                let session_id = event.params["sessionId"].as_str()?;
                if let Some(page) = self.minded.remove(session_id) {
                    self.sessions.remove(&page.target_id);
                }
                None
            }
            "Page.javascriptDialogOpening" => {
                self.on_dialog(event.session_id.as_deref()?, &event.params)
            }
            "Page.frameNavigated" => self.on_navigated(event.session_id.as_deref()?, &event.params),
            "Fetch.requestPaused" => self.on_request(event.session_id.as_deref()?, &event.params),
            _ => None,
        }
    }

    /// `parent` is the session of the page or frame a target was handed over through;
    /// pages come from the browser itself and have none.
    fn on_attached(&mut self, parent: Option<&str>, params: &Value) -> Option<Work> {
        let session_id = params["sessionId"].as_str()?;
        let target = &params["targetInfo"];
        let kind = match target["type"].as_str() {
            Some("page") => Some(Kind::Page),
            Some("iframe") => Some(Kind::Frame),
            _ => None,
        };
        let mut steps = Vec::new();
        if let (Some(kind), Some(target_id)) = (kind, target["targetId"].as_str())
            && !self.sessions.contains_key(target_id)
        {
            let browser_context_id = target["browserContextId"].as_str().unwrap_or_default();
            debug!(session_id, target_id, ?kind, browser_context_id, "minding");
            if kind == Kind::Page {
                steps.push(Step::now("Page.enable"));
                // Before it runs anything: a popup is to be who its opener is.
                if let Some(context) = self.contexts.get(browser_context_id) {
                    let setup = context.rules.setup.iter();
                    steps.extend(
                        setup.map(|(method, params)| Step::with(method, Some(params.clone()))),
                    );
                }
            }
            steps.extend(self.blocking_steps(browser_context_id));
            self.sessions
                .insert(target_id.to_string(), session_id.to_string());
            self.minded.insert(
                session_id.to_string(),
                Minded {
                    target_id: target_id.to_string(),
                    browser_context_id: browser_context_id.to_string(),
                    kind,
                },
            );
        }
        // Whatever was handed over paused is let go, or it would never start.
        if params["waitingForDebugger"].as_bool() == Some(true) {
            steps.push(Step::now("Runtime.runIfWaitingForDebugger"));
        }
        // A page hands over its workers along with its frames. There is nothing to set
        // up in them (what a worker asks for is held back through its page), so they
        // are given back once they run.
        if kind.is_none()
            && let Some(parent) = parent.filter(|parent| self.minded.contains_key(*parent))
        {
            steps.push(Step {
                through: Some(parent.to_string()),
                ..Step::with(
                    "Target.detachFromTarget",
                    Some(json!({ "sessionId": session_id })),
                )
            });
        }
        (!steps.is_empty()).then(|| Work {
            session_id: session_id.to_string(),
            steps,
        })
    }

    /// What makes a page or frame of this context hold back the requests its session
    /// refuses, and hand over its frames from other sites to do the same.
    ///
    /// Everything a page starts is handed over, not its frames alone: a worker waits to
    /// be let go whether or not it was asked for, and one that is not handed over can
    /// never be.
    fn blocking_steps(&self, browser_context_id: &str) -> Vec<Step> {
        let blocked = match self.contexts.get(browser_context_id) {
            Some(context) if !context.rules.blocked_resources.is_empty() => {
                &context.rules.blocked_resources
            }
            _ => return Vec::new(),
        };
        let patterns: Vec<Value> = blocked
            .iter()
            .flat_map(|kind| kind.cdp_names())
            .map(|name| json!({ "resourceType": name, "requestStage": "Request" }))
            .collect();
        vec![
            Step::with("Fetch.enable", Some(json!({ "patterns": patterns }))),
            Step::with(
                "Target.setAutoAttach",
                Some(json!({
                    "autoAttach": true,
                    "waitForDebuggerOnStart": true,
                    "flatten": true
                })),
            ),
        ]
    }

    /// Sets the rules of a context. The pages it has already are brought in line.
    fn set_rules(
        &mut self,
        browser_context_id: String,
        rules: PageRules,
        report: PageReport,
    ) -> Vec<Work> {
        self.contexts
            .insert(browser_context_id.clone(), Context { rules, report });
        let steps = || self.blocking_steps(&browser_context_id);
        self.minded
            .iter()
            .filter(|(_, minded)| minded.browser_context_id == browser_context_id)
            .filter(|_| !steps().is_empty())
            .map(|(session_id, _)| Work {
                session_id: session_id.clone(),
                steps: steps(),
            })
            .collect()
    }

    /// A page that has gone to another document is told its locale once more.
    ///
    /// A window a page opens starts in the process of its opener, which has the locale
    /// from the opener already and takes it from nobody else. Nothing is kept for the
    /// window itself then, and when it moves on to another site, and with that to
    /// another process, it would be left with the browser's own locale for good. This
    /// is too late for what the first document there reads while it loads.
    fn on_navigated(&self, session_id: &str, params: &Value) -> Option<Work> {
        if !params["frame"]["parentId"].is_null() {
            return None;
        }
        let page = self.minded.get(session_id)?;
        let context = self.contexts.get(&page.browser_context_id)?;
        let steps: Vec<Step> = context
            .rules
            .setup
            .iter()
            .filter(|(method, _)| *method == ONE_PER_PROCESS)
            .map(|(method, params)| Step::with(method, Some(params.clone())))
            .collect();
        (page.kind == Kind::Page && !steps.is_empty()).then(|| Work {
            session_id: session_id.to_string(),
            steps,
        })
    }

    fn on_dialog(&mut self, session_id: &str, params: &Value) -> Option<Work> {
        // Heard through another session of a page that is answered through its first.
        let page = self.minded.get(session_id)?;
        if page.kind != Kind::Page {
            return None;
        }
        let Some(dialog) = Dialog::parse(params) else {
            debug!(%params, "dialog of an unknown kind");
            return None;
        };
        let context = self.contexts.get(&page.browser_context_id);
        let policy = context.map(|c| c.rules.dialogs).unwrap_or_default();
        let accepted = dialog.accepted_under(policy);
        if let Some(context) = context {
            context.report.dialogs.record(&dialog, accepted);
        }
        info!(
            kind = ?dialog.kind,
            message = %dialog.message,
            url = %dialog.url,
            accepted,
            "answering a page dialog"
        );
        Some(Work {
            session_id: session_id.to_string(),
            steps: vec![Step {
                after: reading_time(),
                ..Step::with("Page.handleJavaScriptDialog", Some(dialog.answer(accepted)))
            }],
        })
    }

    /// Decides a request that was held back: refused if its kind is blocked in the
    /// context, let through otherwise. Every held request gets a decision.
    fn on_request(&mut self, session_id: &str, params: &Value) -> Option<Work> {
        // Held back at the asking of someone else.
        let page = self.minded.get(session_id)?;
        let request_id = params["requestId"].as_str()?;
        let kind = params["resourceType"]
            .as_str()
            .and_then(ResourceType::from_cdp_name);
        let context = self.contexts.get(&page.browser_context_id);
        let blocked = match (kind, context) {
            (Some(kind), Some(context)) => context.rules.blocked_resources.contains(&kind),
            _ => false,
        };
        let step = if blocked {
            if let Some(context) = context {
                context.report.blocked.fetch_add(1, Ordering::Relaxed);
            }
            // What a content blocker answers; a page cannot tell the two apart.
            Step::with(
                "Fetch.failRequest",
                Some(json!({ "requestId": request_id, "errorReason": "BlockedByClient" })),
            )
        } else {
            Step::with(
                "Fetch.continueRequest",
                Some(json!({ "requestId": request_id })),
            )
        };
        Some(Work {
            session_id: session_id.to_string(),
            steps: vec![step],
        })
    }
}

enum Control {
    Rules {
        browser_context_id: String,
        rules: PageRules,
        report: PageReport,
        /// Signalled once the pages the context has already follow the rules.
        done: oneshot::Sender<()>,
    },
    Forget(String),
}

/// Looks after every page of one browser for as long as it is kept.
pub(crate) struct PageMinder {
    controls: mpsc::UnboundedSender<Control>,
    task: JoinHandle<()>,
}

impl PageMinder {
    /// Has the browser hand over every page it has and every page it opens from now on.
    pub(crate) async fn start(transport: &Arc<CdpTransport>) -> Result<Self, CdpError> {
        // Listening before asking: the pages that exist already are handed over at once.
        let mut events = transport.listen(WATCHED_EVENTS);
        let (controls, mut asked) = mpsc::unbounded_channel();
        // Not a strong reference: it would keep the connection, and with it this task,
        // alive after everyone else has let go of it.
        let weak = Arc::downgrade(transport);
        let task = tokio::spawn(async move {
            let mut pages = Pages::default();
            loop {
                tokio::select! {
                    // Events first: a page that was handed over before the rules of its
                    // context changed is known by the time they are applied.
                    biased;
                    event = events.recv() => {
                        let Some(event) = event else { break };
                        if let Some((context_id, guid)) = pages.on_download(&event) {
                            tokio::spawn(stop_download(weak.clone(), context_id, guid));
                        }
                        if let Some(work) = pages.on_event(&event) {
                            // On the side: a page that is slow to answer must not keep
                            // the others waiting to be let go.
                            tokio::spawn(carry_out(weak.clone(), work));
                        }
                    }
                    control = asked.recv() => match control {
                        Some(Control::Rules { browser_context_id, rules, report, done }) => {
                            let work = pages.set_rules(browser_context_id, rules, report);
                            let transport = weak.clone();
                            tokio::spawn(async move {
                                for work in work {
                                    carry_out(transport.clone(), work).await;
                                }
                                let _ = done.send(());
                            });
                        }
                        Some(Control::Forget(browser_context_id)) => {
                            pages.contexts.remove(&browser_context_id);
                            pages.downloads.retain(|_, download| {
                                !matches!(download, Download::Of(id) if *id == browser_context_id)
                            });
                        }
                        None => break,
                    },
                }
            }
        });
        let minder = Self { controls, task };

        transport
            .send_command(
                None,
                "Target.setAutoAttach",
                Some(json!({
                    "autoAttach": true,
                    // A page that is running already may have a dialog open that nobody
                    // was told about.
                    "waitForDebuggerOnStart": true,
                    "flatten": true,
                    "filter": [{ "type": "page" }]
                })),
                COMMAND_TIMEOUT,
            )
            .await?;
        Ok(minder)
    }

    /// Sets what holds for the pages of a browser context and returns once its existing
    /// pages follow it. Pages of a context this was not called for have their dialogs
    /// accepted and nothing blocked.
    pub(crate) async fn set_rules(
        &self,
        browser_context_id: &str,
        rules: PageRules,
    ) -> Result<PageReport, CdpError> {
        let report = PageReport {
            downloads: DownloadLog::new(rules.downloads.clone()),
            ..Default::default()
        };
        let (done, applied) = oneshot::channel();
        self.controls
            .send(Control::Rules {
                browser_context_id: browser_context_id.to_string(),
                rules,
                report: report.clone(),
                done,
            })
            .map_err(|_| CdpError::Closed)?;
        match tokio::time::timeout(COMMAND_TIMEOUT * 2, applied).await {
            Ok(Ok(())) => Ok(report),
            Ok(Err(_)) => Err(CdpError::Closed),
            Err(_) => Err(CdpError::Timeout("page rules".to_string())),
        }
    }

    pub(crate) fn forget(&self, browser_context_id: &str) {
        let _ = self
            .controls
            .send(Control::Forget(browser_context_id.to_string()));
    }
}

impl Drop for PageMinder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn stop_download(transport: Weak<CdpTransport>, context_id: String, guid: String) {
    let Some(transport) = transport.upgrade() else {
        return;
    };
    let (method, params) = cancel_download(&context_id, &guid);
    info!(guid, "stopping a download there is no room for");
    if let Err(err) = transport
        .send_command(None, method, Some(params), COMMAND_TIMEOUT)
        .await
    {
        debug!(guid, "a download was not stopped: {err}");
    }
}

/// Sends the steps of a piece of work in their order, without waiting for the answer to
/// one before sending the next.
///
/// A window opened for another site without an opener answers nothing at all until it
/// is let go: waiting for it to take note of each step would keep it, and the step that
/// lets it go, waiting for the full time allowed. What is sent ahead of that step is
/// still in effect before the page runs anything.
async fn carry_out(transport: Weak<CdpTransport>, work: Work) {
    let mut posted = Vec::new();
    for step in work.steps {
        // A step for another session is not in line with the ones before it, and one
        // that is to wait has nothing to be ahead of.
        if step.through.is_some() || !step.after.is_zero() {
            answers(&transport, &work.session_id, std::mem::take(&mut posted)).await;
        }
        if !step.after.is_zero() {
            tokio::time::sleep(step.after).await;
        }
        let Some(transport) = transport.upgrade() else {
            return;
        };
        let session_id = step.through.as_deref().unwrap_or(&work.session_id);
        match transport
            .post_command(Some(session_id), step.method, step.params)
            .await
        {
            Ok(sent) => posted.push((step.method, sent)),
            Err(err) => not_carried_out(&work.session_id, step.method, &err),
        }
    }
    answers(&transport, &work.session_id, posted).await;
}

/// Waits until everything that was sent is answered, for [`COMMAND_TIMEOUT`] in all.
async fn answers(
    transport: &Weak<CdpTransport>,
    session_id: &str,
    posted: Vec<(&'static str, Posted)>,
) {
    let deadline = tokio::time::Instant::now() + COMMAND_TIMEOUT;
    for (method, sent) in posted {
        let Some(transport) = transport.upgrade() else {
            return;
        };
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if let Err(err) = transport.answer(sent, left).await {
            not_carried_out(session_id, method, &err);
        }
    }
}

/// Carried on with all the same: a page is let go even if something could not be set up
/// for it. A dialog or request that cannot be answered went away by itself, because its
/// page was closed or left meanwhile.
fn not_carried_out(session_id: &str, method: &str, err: &CdpError) {
    debug!(session = %session_id, method, "not carried out: {err}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialogs::{DialogKind, SHORTEST_ANSWER};

    fn event(session_id: Option<&str>, method: &str, params: Value) -> CdpEvent {
        CdpEvent {
            session_id: session_id.map(str::to_string),
            method: method.to_string(),
            params,
        }
    }

    /// A target handed over, waiting, through the session of the page it belongs to.
    fn attached_through(parent: &str, session_id: &str, target_id: &str, kind: &str) -> CdpEvent {
        CdpEvent {
            session_id: Some(parent.to_string()),
            ..attached(session_id, target_id, kind, true)
        }
    }

    fn attached(session_id: &str, target_id: &str, kind: &str, waiting: bool) -> CdpEvent {
        event(
            None,
            "Target.attachedToTarget",
            json!({
                "sessionId": session_id,
                "targetInfo": {
                    "targetId": target_id, "type": kind, "url": "", "browserContextId": "CTX"
                },
                "waitingForDebugger": waiting
            }),
        )
    }

    fn opening(session_id: &str, kind: &str) -> CdpEvent {
        event(
            Some(session_id),
            "Page.javascriptDialogOpening",
            json!({ "type": kind, "message": "Sure?", "url": "https://example.com/" }),
        )
    }

    fn paused(session_id: &str, kind: &str) -> CdpEvent {
        event(
            Some(session_id),
            "Fetch.requestPaused",
            json!({
                "requestId": "R1", "resourceType": kind,
                "request": { "url": "https://example.com/x" }
            }),
        )
    }

    fn methods(work: Option<Work>) -> Vec<&'static str> {
        work.map(|work| work.steps.into_iter().map(|step| step.method).collect())
            .unwrap_or_default()
    }

    /// Pages with rules for the context every test event is in.
    fn pages_with(rules: PageRules) -> (Pages, PageReport) {
        let mut pages = Pages::default();
        let report = PageReport::default();
        assert!(
            pages
                .set_rules("CTX".to_string(), rules, report.clone())
                .is_empty()
        );
        (pages, report)
    }

    fn blocking(kinds: &[ResourceType]) -> PageRules {
        PageRules {
            blocked_resources: kinds.to_vec(),
            ..Default::default()
        }
    }

    #[test]
    fn a_new_page_is_let_go_only_after_its_dialogs_are_reported() {
        let mut pages = Pages::default();
        let work = pages.on_event(&attached("S1", "T1", "page", true)).unwrap();
        assert_eq!(work.session_id, "S1");
        assert_eq!(
            work.steps,
            [
                Step::now("Page.enable"),
                Step::now("Runtime.runIfWaitingForDebugger")
            ]
        );
        // A page that was open before is running already.
        let existing = pages.on_event(&attached("S2", "T2", "page", false));
        assert_eq!(methods(existing), ["Page.enable"]);
    }

    #[test]
    fn whatever_is_handed_over_paused_is_let_go() {
        let mut pages = Pages::default();
        let worker = pages.on_event(&attached("S1", "T1", "service_worker", true));
        assert_eq!(methods(worker), ["Runtime.runIfWaitingForDebugger"]);
        assert_eq!(pages.on_event(&attached("S2", "T2", "worker", false)), None);
        // Its dialogs, if it could have any, are nobody's business.
        assert_eq!(pages.on_event(&opening("S1", "alert")), None);
    }

    #[test]
    fn a_dialog_is_answered_once_however_many_sessions_hear_of_it() {
        let mut pages = Pages::default();
        pages.on_event(&attached("AUTO", "T1", "page", true));
        // The session a caller attaches to drive the page.
        assert_eq!(pages.on_event(&attached("OWN", "T1", "page", false)), None);

        let work = pages.on_event(&opening("AUTO", "confirm")).unwrap();
        assert_eq!(work.session_id, "AUTO");
        assert_eq!(work.steps.len(), 1);
        assert_eq!(work.steps[0].method, "Page.handleJavaScriptDialog");
        assert_eq!(work.steps[0].params, Some(json!({ "accept": true })));
        assert!(work.steps[0].after >= SHORTEST_ANSWER);
        assert_eq!(pages.on_event(&opening("OWN", "confirm")), None);
    }

    #[test]
    fn a_context_gets_the_answer_it_asked_for_and_a_list() {
        let (mut pages, report) = pages_with(PageRules {
            dialogs: DialogPolicy::Dismiss,
            ..Default::default()
        });
        // A popup is in the context of the page that opened it.
        pages.on_event(&attached("MAIN", "T1", "page", false));
        pages.on_event(&attached("POPUP", "T2", "page", true));

        let work = pages.on_event(&opening("POPUP", "confirm")).unwrap();
        assert_eq!(work.steps[0].params, Some(json!({ "accept": false })));
        let work = pages.on_event(&opening("MAIN", "beforeunload")).unwrap();
        assert_eq!(work.steps[0].params, Some(json!({ "accept": true })));

        let noted: Vec<_> = report
            .dialogs
            .snapshot()
            .into_iter()
            .map(|dialog| (dialog.seq, dialog.kind, dialog.accepted))
            .collect();
        assert_eq!(
            noted,
            [
                (1, DialogKind::Confirm, false),
                (2, DialogKind::Beforeunload, true)
            ]
        );
    }

    #[test]
    fn a_closed_page_is_forgotten() {
        let mut pages = Pages::default();
        pages.on_event(&attached("S1", "T1", "page", true));
        let detached = event(
            None,
            "Target.detachedFromTarget",
            json!({ "sessionId": "S1" }),
        );
        assert_eq!(pages.on_event(&detached), None);
        assert!(pages.minded.is_empty() && pages.sessions.is_empty());
        assert_eq!(pages.on_event(&opening("S1", "alert")), None);
    }

    #[test]
    fn a_page_holds_back_what_its_context_blocks_before_it_starts() {
        let (mut pages, _) = pages_with(blocking(&[ResourceType::Image, ResourceType::Font]));
        let work = pages.on_event(&attached("S1", "T1", "page", true)).unwrap();
        let sent: Vec<&str> = work.steps.iter().map(|step| step.method).collect();
        assert_eq!(
            sent,
            [
                "Page.enable",
                "Fetch.enable",
                "Target.setAutoAttach",
                "Runtime.runIfWaitingForDebugger"
            ]
        );
        assert_eq!(
            work.steps[1].params,
            Some(json!({ "patterns": [
                { "resourceType": "Image", "requestStage": "Request" },
                { "resourceType": "Font", "requestStage": "Request" }
            ] }))
        );
        // What it starts is handed over next, all of it: a worker left out would wait
        // to be let go for ever.
        let handed_over = work.steps[2].params.as_ref().unwrap();
        assert_eq!(handed_over["waitForDebuggerOnStart"], true);
        assert_eq!(handed_over.get("filter"), None);

        // A frame from another site holds back the same, and has no dialogs to report.
        let frame = pages.on_event(&attached_through("S1", "S2", "T2", "iframe"));
        assert_eq!(
            methods(frame),
            [
                "Fetch.enable",
                "Target.setAutoAttach",
                "Runtime.runIfWaitingForDebugger"
            ]
        );
    }

    #[test]
    fn a_worker_is_let_go_and_given_back() {
        let (mut pages, _) = pages_with(blocking(&[ResourceType::Image]));
        pages.on_event(&attached("S1", "T1", "page", true));
        pages.on_event(&attached_through("S1", "S2", "T2", "iframe"));
        // Of the page and of its frame alike.
        for (parent, session) in [("S1", "S3"), ("S2", "S4")] {
            let work = pages
                .on_event(&attached_through(parent, session, "W", "worker"))
                .unwrap();
            assert_eq!(work.session_id, session);
            let sent: Vec<_> = work
                .steps
                .iter()
                .map(|step| (step.method, step.through.as_deref()))
                .collect();
            assert_eq!(
                sent,
                [
                    ("Runtime.runIfWaitingForDebugger", None),
                    ("Target.detachFromTarget", Some(parent))
                ]
            );
            assert_eq!(work.steps[1].params, Some(json!({ "sessionId": session })));
            // Its requests are decided through the page; nothing is asked of it.
            assert_eq!(pages.on_event(&paused(session, "Image")), None);
        }
        // What someone else attached to is theirs to give back.
        let foreign = pages.on_event(&attached_through("OTHER", "S5", "W2", "worker"));
        assert_eq!(methods(foreign), ["Runtime.runIfWaitingForDebugger"]);
    }

    #[test]
    fn a_new_page_is_set_up_before_it_starts() {
        let (mut pages, _) = pages_with(PageRules {
            setup: vec![
                (
                    "Emulation.setTimezoneOverride",
                    json!({ "timezoneId": "Asia/Tokyo" }),
                ),
                ("Emulation.setLocaleOverride", json!({ "locale": "ja-JP" })),
            ],
            ..Default::default()
        });
        let work = pages.on_event(&attached("S1", "T1", "page", true)).unwrap();
        let sent: Vec<&str> = work.steps.iter().map(|step| step.method).collect();
        assert_eq!(
            sent,
            [
                "Page.enable",
                "Emulation.setTimezoneOverride",
                "Emulation.setLocaleOverride",
                "Runtime.runIfWaitingForDebugger"
            ]
        );
        assert_eq!(
            work.steps[1].params,
            Some(json!({ "timezoneId": "Asia/Tokyo" }))
        );
        // Where it goes, it is told again what a process takes from one session only.
        let navigated = |session: &str, frame: Value| {
            event(
                Some(session),
                "Page.frameNavigated",
                json!({ "frame": frame }),
            )
        };
        let moved = pages.on_event(&navigated("S1", json!({ "id": "T1", "url": "http://b/" })));
        let moved = moved.unwrap();
        assert_eq!(moved.steps.len(), 1);
        assert_eq!(moved.steps[0].method, "Emulation.setLocaleOverride");
        assert_eq!(moved.steps[0].params, Some(json!({ "locale": "ja-JP" })));
        // Not for a frame in it, and not when heard through someone else's session.
        let inner = json!({ "id": "F1", "parentId": "T1", "url": "http://b/frame" });
        assert_eq!(pages.on_event(&navigated("S1", inner)), None);
        let other = json!({ "id": "T1", "url": "http://b/" });
        assert_eq!(pages.on_event(&navigated("S7", other)), None);
        // A frame is part of its page, and a second session on a page changes nothing.
        let frame = pages.on_event(&attached_through("S1", "S2", "T2", "iframe"));
        assert_eq!(methods(frame), ["Runtime.runIfWaitingForDebugger"]);
        assert_eq!(pages.on_event(&attached("S3", "T1", "page", false)), None);
        // A page of a context nothing was said about gets none of it.
        let other = json!({
            "sessionId": "S9",
            "targetInfo": { "targetId": "T9", "type": "page", "browserContextId": "ELSEWHERE" },
            "waitingForDebugger": true
        });
        let elsewhere = pages.on_event(&event(None, "Target.attachedToTarget", other));
        assert_eq!(
            methods(elsewhere),
            ["Page.enable", "Runtime.runIfWaitingForDebugger"]
        );
    }

    #[test]
    fn a_context_that_blocks_nothing_is_left_alone() {
        let (mut pages, _) = pages_with(PageRules::default());
        let page = pages.on_event(&attached("S1", "T1", "page", true));
        assert_eq!(
            methods(page),
            ["Page.enable", "Runtime.runIfWaitingForDebugger"]
        );
        // A request held back by someone else is not ours to decide.
        assert_eq!(pages.on_event(&paused("OTHER", "Image")), None);
    }

    #[test]
    fn a_download_is_noted_for_the_session_it_belongs_to() {
        let dir = std::env::temp_dir().join(format!("guise-pages-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let keeping = |max_bytes| PageReport {
            downloads: DownloadLog::new(Some(DownloadDir {
                path: dir.clone(),
                max_bytes,
            })),
            ..Default::default()
        };
        let began = |guid: &str| json!({ "guid": guid, "url": "u", "suggestedFilename": "f" });
        let at = |guid: &str, bytes: u64| {
            event(
                None,
                "Browser.downloadProgress",
                json!({ "guid": guid, "receivedBytes": bytes, "totalBytes": 0, "state": "inProgress" }),
            )
        };
        let mut pages = Pages::default();
        let (ours, other) = (keeping(10), PageReport::default());
        pages.set_rules("CTX".into(), PageRules::default(), ours.clone());
        // With one context there is nothing to tell apart.
        pages.on_download(&event(None, "Browser.downloadWillBegin", began("G0")));
        assert_eq!(ours.downloads.snapshot().len(), 1);

        pages.set_rules("ELSEWHERE".into(), PageRules::default(), other.clone());
        pages.on_event(&attached("S1", "T1", "page", true));
        // A page hears of its own; the browser then says it once more.
        pages.on_download(&event(Some("S1"), "Page.downloadWillBegin", began("G1")));
        pages.on_download(&event(None, "Browser.downloadWillBegin", began("G1")));
        assert_eq!(ours.downloads.snapshot().len(), 2);
        // Heard through a session of the page that nobody is minded through.
        pages.on_download(&event(Some("S7"), "Page.downloadWillBegin", began("G2")));
        assert_eq!(ours.downloads.snapshot().len(), 2);

        // From a frame of its own process: known once the file is there.
        pages.on_download(&event(None, "Browser.downloadWillBegin", began("G3")));
        assert_eq!(pages.on_download(&at("G3", 0)), None);
        assert_eq!(ours.downloads.snapshot().len(), 2);
        std::fs::write(dir.join("G3.crdownload"), "x").unwrap();
        assert_eq!(
            pages.on_download(&at("G3", 11)),
            Some(("CTX".to_string(), "G3".to_string())),
            "more than there is room for"
        );
        assert_eq!(ours.downloads.snapshot().len(), 3);
        assert!(other.downloads.snapshot().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rules_reach_the_pages_a_context_has_already() {
        let mut pages = Pages::default();
        // The tab a browser opens at launch, before any session asked for anything.
        pages.on_event(&attached("S1", "T1", "page", false));
        let other = json!({
            "sessionId": "S9",
            "targetInfo": { "targetId": "T9", "type": "page", "browserContextId": "ELSEWHERE" },
            "waitingForDebugger": false
        });
        pages.on_event(&event(None, "Target.attachedToTarget", other));

        let work = pages.set_rules(
            "CTX".to_string(),
            blocking(&[ResourceType::Media]),
            PageReport::default(),
        );
        assert_eq!(work.len(), 1);
        assert_eq!(work[0].session_id, "S1");
        let sent: Vec<&str> = work[0].steps.iter().map(|step| step.method).collect();
        assert_eq!(sent, ["Fetch.enable", "Target.setAutoAttach"]);
    }

    #[test]
    fn every_held_request_is_decided_and_the_refused_ones_counted() {
        let (mut pages, report) = pages_with(blocking(&[ResourceType::Image]));
        pages.on_event(&attached("S1", "T1", "page", true));

        let refused = pages.on_event(&paused("S1", "Image")).unwrap();
        assert_eq!(refused.session_id, "S1");
        assert_eq!(
            refused.steps,
            [Step::with(
                "Fetch.failRequest",
                Some(json!({ "requestId": "R1", "errorReason": "BlockedByClient" }))
            )]
        );
        // Not asked for, but held back all the same: it must not be left hanging.
        for kind in ["Script", "Document", "SomethingNew"] {
            let passed = pages.on_event(&paused("S1", kind)).unwrap();
            assert_eq!(
                passed.steps,
                [Step::with(
                    "Fetch.continueRequest",
                    Some(json!({ "requestId": "R1" }))
                )]
            );
        }
        assert_eq!(report.blocked_requests(), 1);
    }
}
