//! The dialogs pages open: `alert`, `confirm`, `prompt` and the "Leave site?" question
//! of a `beforeunload` handler, and what to answer them.
//!
//! While a dialog is open its page does nothing else, and neither does any command sent to
//! it: an `alert()` left alone holds up every evaluation and screenshot, and an unanswered
//! "Leave site?" every navigation. A dialog in a popup holds up the page that opened the
//! popup just the same. Nobody is there to click, so each dialog is answered (see
//! [`crate::pages`]), after about as long as a person takes to read one.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Dialogs remembered per session; older ones are forgotten.
const KEPT_DIALOGS: usize = 50;

/// A dialog answered sooner than a person can read and click gives the automation away
/// to a page that times its own `alert()`.
pub(crate) const SHORTEST_ANSWER: Duration = Duration::from_millis(350);
const LONGEST_ANSWER: Duration = Duration::from_millis(800);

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

    pub(crate) fn record(&self, dialog: &Dialog, accepted: bool) -> DialogRecord {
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

    fn lock(&self) -> MutexGuard<'_, LogInner> {
        // A panic while the lock was held leaves the list as it was: still worth reading.
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A `Page.javascriptDialogOpening` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Dialog {
    pub kind: DialogKind,
    pub message: String,
    pub url: String,
    default_prompt: String,
}

impl Dialog {
    pub(crate) fn parse(params: &Value) -> Option<Self> {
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
    pub(crate) fn accepted_under(&self, policy: DialogPolicy) -> bool {
        self.kind == DialogKind::Beforeunload || policy == DialogPolicy::Accept
    }

    /// Parameters of the `Page.handleJavaScriptDialog` that gives this answer.
    pub(crate) fn answer(&self, accepted: bool) -> Value {
        if accepted && self.kind == DialogKind::Prompt {
            // OK on a prompt nobody typed into returns the suggested text.
            json!({ "accept": true, "promptText": self.default_prompt })
        } else {
            json!({ "accept": accepted })
        }
    }
}

/// How long to leave a dialog open, different each time.
pub(crate) fn reading_time() -> Duration {
    let spread = (LONGEST_ANSWER - SHORTEST_ANSWER).as_millis() as u64;
    // The clock's sub-millisecond digits are as good a source as any for this.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| u64::from(since.subsec_nanos()))
        .unwrap_or_default();
    SHORTEST_ANSWER + Duration::from_millis((nanos / 1_000) % (spread + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn dialog(kind: &str, default_prompt: &str) -> Dialog {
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
}
