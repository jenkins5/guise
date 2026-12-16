//! Answers the dialogs pages open: `alert`, `confirm`, `prompt` and the "Leave site?"
//! question of a `beforeunload` handler.
//!
//! While a dialog is open its page does nothing else, and neither does any command sent to
//! it: an `alert()` left alone holds up every evaluation and screenshot, and an unanswered
//! "Leave site?" every navigation. A dialog in a popup holds up the page that opened the
//! popup just the same. Nobody is there to click, so each dialog is answered here, after
//! about as long as a person takes to read one.
//!
//! The browser reports a dialog only to a client that enabled the `Page` domain for that
//! page before the dialog opened; any other dialog stays open for good. So every page has
//! to be reached before its first script runs, also a popup nobody asked for: the browser
//! is told to hand over each new page paused (`Target.setAutoAttach`), and the page is let
//! go once `Page` is enabled for it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tracing::{debug, info};

use crate::error::CdpError;
use crate::transport::{CdpEvent, CdpTransport};

/// Dialogs remembered per session; older ones are forgotten.
const KEPT_DIALOGS: usize = 50;

/// A dialog answered sooner than a person can read and click gives the automation away
/// to a page that times its own `alert()`.
const SHORTEST_ANSWER: Duration = Duration::from_millis(350);
const LONGEST_ANSWER: Duration = Duration::from_millis(800);

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// The events that must not be missed: a page that is not let go never starts, and a
/// dialog that is not answered never closes.
const WATCHED_EVENTS: &[&str] = &[
    "Target.attachedToTarget",
    "Target.detachedFromTarget",
    "Page.javascriptDialogOpening",
];

/// What a session does with the dialogs its pages open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DialogPolicy {
    /// Presses OK: `confirm()` gives `true` and `prompt()` the text it suggested.
    #[default]
    Accept,
    /// Presses Cancel: `confirm()` gives `false` and `prompt()` gives `null`.
    Dismiss,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DialogKind {
    Alert,
    Confirm,
    Prompt,
    Beforeunload,
}

impl DialogKind {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "alert" => Some(Self::Alert),
            "confirm" => Some(Self::Confirm),
            "prompt" => Some(Self::Prompt),
            "beforeunload" => Some(Self::Beforeunload),
            _ => None,
        }
    }
}

/// A dialog a page opened and the answer it got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DialogRecord {
    /// Counts the session's dialogs from 1, so that new ones can be told from those
    /// already seen.
    pub seq: u64,
    #[serde(rename = "type")]
    pub kind: DialogKind,
    pub message: String,
    /// The frame that opened it.
    pub url: String,
    /// The text a `prompt()` suggested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_prompt: Option<String>,
    /// `true` for OK (or "Leave"), `false` for Cancel.
    pub accepted: bool,
}

/// The dialogs a session's page has opened so far, newest last.
#[derive(Debug, Clone, Default)]
pub struct DialogLog(Arc<Mutex<LogInner>>);

#[derive(Debug, Default)]
struct LogInner {
    seen: u64,
    kept: VecDeque<DialogRecord>,
}

impl DialogLog {
    /// The last dialogs, at most [`KEPT_DIALOGS`] of them.
    pub fn snapshot(&self) -> Vec<DialogRecord> {
        self.lock().kept.iter().cloned().collect()
    }

    fn record(&self, dialog: &Dialog, accepted: bool) -> DialogRecord {
        let mut inner = self.lock();
        inner.seen += 1;
        let record = DialogRecord {
            seq: inner.seen,
            kind: dialog.kind,
            message: dialog.message.clone(),
            url: dialog.url.clone(),
            default_prompt: (dialog.kind == DialogKind::Prompt)
                .then(|| dialog.default_prompt.clone()),
            accepted,
        };
        if inner.kept.len() == KEPT_DIALOGS {
            inner.kept.pop_front();
        }
        inner.kept.push_back(record.clone());
        record
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LogInner> {
        // A panic while the lock was held leaves the list as it was: still worth reading.
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A `Page.javascriptDialogOpening` event.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Dialog {
    kind: DialogKind,
    message: String,
    url: String,
    default_prompt: String,
}

impl Dialog {
    fn parse(params: &Value) -> Option<Self> {
        let text = |name: &str| params[name].as_str().unwrap_or_default().to_string();
        Some(Self {
            kind: DialogKind::parse(params["type"].as_str()?)?,
            message: text("message"),
            url: text("url"),
            default_prompt: text("defaultPrompt"),
        })
    }

    /// Whether to press OK. "Leave site?" always gets a yes: it only comes up when the
    /// session was told to go elsewhere, and a no would leave it stuck on the page.
    fn accepted_under(&self, policy: DialogPolicy) -> bool {
        self.kind == DialogKind::Beforeunload || policy == DialogPolicy::Accept
    }

    /// Parameters of the `Page.handleJavaScriptDialog` that gives this answer.
    fn answer(&self, accepted: bool) -> Value {
        if accepted && self.kind == DialogKind::Prompt {
            // OK on a prompt nobody typed into returns the suggested text.
            json!({ "accept": true, "promptText": self.default_prompt })
        } else {
            json!({ "accept": accepted })
        }
    }
}

/// How long to leave a dialog open, different each time.
fn reading_time() -> Duration {
    let spread = (LONGEST_ANSWER - SHORTEST_ANSWER).as_millis() as u64;
    // The clock's sub-millisecond digits are as good a source as any for this.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| u64::from(since.subsec_nanos()))
        .unwrap_or_default();
    SHORTEST_ANSWER + Duration::from_millis((nanos / 1_000) % (spread + 1))
}

/// How the dialogs of one browser context are answered, and where they are noted.
#[derive(Clone)]
struct Answering {
    policy: DialogPolicy,
    log: DialogLog,
}

type Contexts = Arc<Mutex<HashMap<String, Answering>>>;

/// One command to a page.
#[derive(Debug, PartialEq)]
struct Step {
    /// How long to wait before sending it.
    after: Duration,
    method: &'static str,
    params: Option<Value>,
}

impl Step {
    fn now(method: &'static str) -> Self {
        Self {
            after: Duration::ZERO,
            method,
            params: None,
        }
    }
}

/// What to send to one page in answer to an event, in this order.
#[derive(Debug, PartialEq)]
struct Work {
    session_id: String,
    steps: Vec<Step>,
}

/// The pages of a browser and the session each one's dialogs are answered through.
#[derive(Default)]
struct Pages {
    contexts: Contexts,
    /// Session id to the page it belongs to.
    minded: HashMap<String, Minded>,
    /// Target id to the session that minds it. A page can have more sessions (the one a
    /// caller drives it through hears of its dialogs too); only the first one answers.
    sessions: HashMap<String, String>,
}

struct Minded {
    target_id: String,
    browser_context_id: String,
}

impl Pages {
    fn on_event(&mut self, event: &CdpEvent) -> Option<Work> {
        match event.method.as_str() {
            "Target.attachedToTarget" => self.on_attached(&event.params),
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
            _ => None,
        }
    }

    fn on_attached(&mut self, params: &Value) -> Option<Work> {
        let session_id = params["sessionId"].as_str()?;
        let target = &params["targetInfo"];
        let mut steps = Vec::new();
        if let (Some("page"), Some(target_id)) =
            (target["type"].as_str(), target["targetId"].as_str())
            && !self.sessions.contains_key(target_id)
        {
            self.sessions
                .insert(target_id.to_string(), session_id.to_string());
            self.minded.insert(
                session_id.to_string(),
                Minded {
                    target_id: target_id.to_string(),
                    browser_context_id: target["browserContextId"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                },
            );
            steps.push(Step::now("Page.enable"));
        }
        // Whatever was handed over paused is let go, or it would never start.
        if params["waitingForDebugger"].as_bool() == Some(true) {
            steps.push(Step::now("Runtime.runIfWaitingForDebugger"));
        }
        (!steps.is_empty()).then(|| Work {
            session_id: session_id.to_string(),
            steps,
        })
    }

    fn on_dialog(&mut self, session_id: &str, params: &Value) -> Option<Work> {
        // Heard through another session of a page that is answered through its first.
        let page = self.minded.get(session_id)?;
        let Some(dialog) = Dialog::parse(params) else {
            debug!(%params, "dialog of an unknown kind");
            return None;
        };
        let answering = lock(&self.contexts).get(&page.browser_context_id).cloned();
        let policy = answering.as_ref().map(|a| a.policy).unwrap_or_default();
        let accepted = dialog.accepted_under(policy);
        if let Some(answering) = &answering {
            answering.log.record(&dialog, accepted);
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
                method: "Page.handleJavaScriptDialog",
                params: Some(dialog.answer(accepted)),
            }],
        })
    }
}

fn lock(contexts: &Contexts) -> MutexGuard<'_, HashMap<String, Answering>> {
    contexts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Answers the dialogs of every page of one browser for as long as it is kept.
pub(crate) struct DialogMinder {
    contexts: Contexts,
    task: JoinHandle<()>,
}

impl DialogMinder {
    /// Has the browser hand over every page it has and every page it opens from now on.
    pub(crate) async fn start(transport: &Arc<CdpTransport>) -> Result<Self, CdpError> {
        let contexts = Contexts::default();
        let mut pages = Pages {
            contexts: Arc::clone(&contexts),
            ..Default::default()
        };
        // Listening before asking: the pages that exist already are handed over at once.
        let mut events = transport.listen(WATCHED_EVENTS);
        // Not a strong reference: it would keep the connection, and with it this task,
        // alive after everyone else has let go of it.
        let weak = Arc::downgrade(transport);
        let task = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if let Some(work) = pages.on_event(&event) {
                    // On the side: a page that is slow to answer must not keep the others
                    // waiting to be let go.
                    tokio::spawn(carry_out(weak.clone(), work));
                }
            }
        });
        let minder = Self { contexts, task };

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

    pub(crate) fn answer_in(&self, browser_context_id: &str, policy: DialogPolicy) -> DialogLog {
        let log = DialogLog::default();
        lock(&self.contexts).insert(
            browser_context_id.to_string(),
            Answering {
                policy,
                log: log.clone(),
            },
        );
        log
    }

    pub(crate) fn forget(&self, browser_context_id: &str) {
        lock(&self.contexts).remove(browser_context_id);
    }
}

impl Drop for DialogMinder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn carry_out(transport: Weak<CdpTransport>, work: Work) {
    for step in work.steps {
        if !step.after.is_zero() {
            tokio::time::sleep(step.after).await;
        }
        let Some(transport) = transport.upgrade() else {
            return;
        };
        let sent = transport
            .send_command(
                Some(&work.session_id),
                step.method,
                step.params,
                COMMAND_TIMEOUT,
            )
            .await;
        // Carried on with all the same: a page is let go even if `Page` could not be
        // enabled for it. A dialog that cannot be answered went away by itself, because
        // its page was closed or left meanwhile.
        if let Err(err) = sent {
            debug!(session = %work.session_id, method = step.method, "not carried out: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dialog(kind: &str, default_prompt: &str) -> Dialog {
        Dialog::parse(&json!({
            "url": "https://example.com/",
            "message": "Sure?",
            "type": kind,
            "hasBrowserHandler": false,
            "defaultPrompt": default_prompt
        }))
        .expect("a dialog")
    }

    #[test]
    fn accepting_presses_ok_and_keeps_the_suggested_text() {
        for kind in ["alert", "confirm", "beforeunload"] {
            let dialog = dialog(kind, "");
            assert!(dialog.accepted_under(DialogPolicy::Accept));
            assert_eq!(dialog.answer(true), json!({ "accept": true }));
        }
        let prompt = dialog("prompt", "Anna");
        assert!(prompt.accepted_under(DialogPolicy::Accept));
        assert_eq!(
            prompt.answer(true),
            json!({ "accept": true, "promptText": "Anna" })
        );
    }

    #[test]
    fn dismissing_presses_cancel_except_on_leave_site() {
        for kind in ["alert", "confirm", "prompt"] {
            let dialog = dialog(kind, "Anna");
            assert!(!dialog.accepted_under(DialogPolicy::Dismiss));
            assert_eq!(dialog.answer(false), json!({ "accept": false }));
        }
        // Staying would leave the session stuck on a page it was told to leave.
        assert!(dialog("beforeunload", "").accepted_under(DialogPolicy::Dismiss));
    }

    #[test]
    fn an_event_of_an_unknown_kind_is_not_a_dialog() {
        assert_eq!(
            Dialog::parse(&json!({ "type": "sheet", "message": "?" })),
            None
        );
        assert_eq!(Dialog::parse(&json!({ "message": "?" })), None);
    }

    #[test]
    fn the_log_numbers_dialogs_and_forgets_the_oldest() {
        let log = DialogLog::default();
        assert!(log.snapshot().is_empty());
        for _ in 0..KEPT_DIALOGS + 5 {
            log.record(&dialog("confirm", ""), true);
        }
        let last = log.record(&dialog("prompt", "Anna"), false);
        assert_eq!(last.seq, KEPT_DIALOGS as u64 + 6);

        let kept = log.snapshot();
        assert_eq!(kept.len(), KEPT_DIALOGS);
        assert_eq!(kept[0].seq, 7);
        assert_eq!(kept.last(), Some(&last));
        assert_eq!(
            serde_json::to_value(&last).unwrap(),
            json!({
                "seq": 56, "type": "prompt", "message": "Sure?",
                "url": "https://example.com/", "default_prompt": "Anna", "accepted": false
            })
        );
        // Only a prompt suggests a text.
        assert_eq!(kept[0].default_prompt, None);
    }

    #[test]
    fn a_dialog_is_left_open_for_a_moment() {
        for _ in 0..200 {
            let time = reading_time();
            assert!(
                (SHORTEST_ANSWER..=LONGEST_ANSWER).contains(&time),
                "{time:?}"
            );
        }
    }

    #[test]
    fn the_policy_reads_as_one_word() {
        let parse = |text: &str| serde_json::from_str::<DialogPolicy>(text);
        assert_eq!(parse(r#""accept""#).unwrap(), DialogPolicy::Accept);
        assert_eq!(parse(r#""dismiss""#).unwrap(), DialogPolicy::Dismiss);
        assert!(parse(r#""ignore""#).is_err());
        assert_eq!(DialogPolicy::default(), DialogPolicy::Accept);
    }

    fn event(session_id: Option<&str>, method: &str, params: Value) -> CdpEvent {
        CdpEvent {
            session_id: session_id.map(str::to_string),
            method: method.to_string(),
            params,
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

    fn methods(work: Option<Work>) -> Vec<&'static str> {
        work.map(|work| work.steps.into_iter().map(|step| step.method).collect())
            .unwrap_or_default()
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
        let mut pages = Pages::default();
        let log = DialogLog::default();
        lock(&pages.contexts).insert(
            "CTX".to_string(),
            Answering {
                policy: DialogPolicy::Dismiss,
                log: log.clone(),
            },
        );
        // A popup is in the context of the page that opened it.
        pages.on_event(&attached("MAIN", "T1", "page", false));
        pages.on_event(&attached("POPUP", "T2", "page", true));

        let work = pages.on_event(&opening("POPUP", "confirm")).unwrap();
        assert_eq!(work.steps[0].params, Some(json!({ "accept": false })));
        let work = pages.on_event(&opening("MAIN", "beforeunload")).unwrap();
        assert_eq!(work.steps[0].params, Some(json!({ "accept": true })));

        let noted: Vec<_> = log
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
}
