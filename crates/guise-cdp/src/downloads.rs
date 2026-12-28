//! What the pages of a session download.
//!
//! A session either refuses downloads or keeps them in a directory of its own. Either way
//! each one is noted, so that a click that led to a file can be told from one that led to
//! nothing. The browser names the files in the directory by an id of its own: the name a
//! site suggests is told, but never used as a path.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

/// Downloads remembered per session. When there are more, the oldest that has ended is
/// forgotten, and its file removed.
const KEPT_DOWNLOADS: usize = 200;

/// What a session does with the files its pages download.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadPolicy {
    #[default]
    Refuse,
    /// Keeps them until the session is closed.
    Save,
}

/// Where a session's downloads go, and how much they may take there together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadDir {
    pub path: PathBuf,
    pub max_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    InProgress,
    Completed,
    /// The session does not keep downloads.
    Refused,
    /// Stopped, because it would have taken more room than the session has.
    TooLarge,
    /// The connection broke, or the browser gave it up.
    Failed,
    /// Stopped or removed by whoever uses the session.
    Deleted,
}

/// A file a page started to download, and what became of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DownloadRecord {
    /// Counts the session's downloads from 1.
    pub seq: u64,
    pub state: DownloadState,
    /// The name the site suggests. It is what a stranger wrote: nothing to build a path
    /// from without a look at it.
    pub filename: String,
    pub url: String,
    pub received_bytes: u64,
    /// `None` when the site did not say.
    pub total_bytes: Option<u64>,
    /// Where the file is on the machine guise runs on, once it is complete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

/// The downloads of a session so far, newest last.
#[derive(Debug, Clone)]
pub struct DownloadLog(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    dir: Option<DownloadDir>,
    inner: Mutex<LogInner>,
    /// Counts the changes to `inner`, for those who wait for one.
    changes: watch::Sender<u64>,
}

#[derive(Debug, Default)]
struct LogInner {
    seen: u64,
    kept: VecDeque<Entry>,
}

#[derive(Debug)]
struct Entry {
    guid: String,
    record: DownloadRecord,
}

impl Default for DownloadLog {
    fn default() -> Self {
        Self::new(None)
    }
}

impl DownloadLog {
    /// `dir` is where the browser was told to put files; `None` if it refuses them.
    pub(crate) fn new(dir: Option<DownloadDir>) -> Self {
        Self(Arc::new(Shared {
            dir,
            inner: Mutex::default(),
            changes: watch::Sender::new(0),
        }))
    }

    /// The last downloads, at most [`KEPT_DOWNLOADS`] of them.
    pub fn snapshot(&self) -> Vec<DownloadRecord> {
        let inner = self.lock();
        inner
            .kept
            .iter()
            .map(|entry| entry.record.clone())
            .collect()
    }

    /// One download as it is now. `None` if it has not begun, or is forgotten.
    pub fn get(&self, seq: u64) -> Option<DownloadRecord> {
        let inner = self.lock();
        inner
            .kept
            .iter()
            .find(|entry| entry.record.seq == seq)
            .map(|entry| entry.record.clone())
    }

    /// Waits until a download has ended, one way or another, also one that has yet to
    /// begin. `None` if it is forgotten by now.
    pub async fn ended(&self, seq: u64) -> Option<DownloadRecord> {
        let mut changes = self.0.changes.subscribe();
        loop {
            changes.mark_unchanged();
            match self.get(seq) {
                Some(record) if record.state != DownloadState::InProgress => return Some(record),
                None if seq <= self.lock().seen => return None,
                _ => {}
            }
            // The sender lives in `self`, so this cannot fail while it is awaited.
            let _ = changes.changed().await;
        }
    }

    /// Strikes out a download: the file is removed. Returns the browser's id of one that
    /// is still running and has to be stopped.
    pub(crate) fn delete(&self, seq: u64) -> Option<Option<String>> {
        let mut inner = self.lock();
        let entry = inner
            .kept
            .iter_mut()
            .find(|entry| entry.record.seq == seq)?;
        let running = entry.record.state == DownloadState::InProgress;
        let guid = running.then(|| entry.guid.clone());
        if running || entry.record.state == DownloadState::Completed {
            entry.record.state = DownloadState::Deleted;
        }
        let file = entry.record.path.take();
        drop(inner);
        remove(file.as_deref());
        self.changed();
        Some(guid)
    }

    pub(crate) fn begin(&self, guid: &str, params: &Value) {
        let text = |name: &str| params[name].as_str().unwrap_or_default().to_string();
        let mut inner = self.lock();
        if inner.kept.iter().any(|entry| entry.guid == guid) {
            return;
        }
        inner.seen += 1;
        let record = DownloadRecord {
            seq: inner.seen,
            state: match self.0.dir {
                Some(_) => DownloadState::InProgress,
                None => DownloadState::Refused,
            },
            filename: text("suggestedFilename"),
            url: text("url"),
            received_bytes: 0,
            total_bytes: None,
            path: None,
        };
        let mut forgotten = None;
        if inner.kept.len() >= KEPT_DOWNLOADS
            && let Some(at) = inner
                .kept
                .iter()
                .position(|entry| entry.record.state != DownloadState::InProgress)
        {
            forgotten = inner.kept.remove(at);
        }
        inner.kept.push_back(Entry {
            guid: guid.to_string(),
            record,
        });
        drop(inner);
        remove(forgotten.and_then(|entry| entry.record.path).as_deref());
        self.changed();
    }

    /// Notes what the browser says about a download. Returns `true` when it is to be
    /// stopped, because there is no room for it.
    pub(crate) fn progress(&self, guid: &str, params: &Value) -> bool {
        let Some(dir) = &self.0.dir else {
            return false;
        };
        let mut inner = self.lock();
        let Some(at) = inner.kept.iter().position(|entry| entry.guid == guid) else {
            return false;
        };
        // The browser names the file itself. That it is where it was told to put it is
        // not taken on trust.
        let file = dir.path.join(guid);
        let others: u64 = inner
            .kept
            .iter()
            .enumerate()
            .filter(|(other, entry)| {
                let state = entry.record.state;
                *other != at
                    && matches!(state, DownloadState::InProgress | DownloadState::Completed)
            })
            .map(|(_, entry)| entry.record.received_bytes)
            .sum();
        let record = &mut inner.kept[at].record;
        let completed = params["state"] == "completed";
        if record.state != DownloadState::InProgress {
            // Ended as far as the session goes, and completed all the same.
            let unwanted = completed && record.path.is_none();
            drop(inner);
            if unwanted {
                remove(Some(&file));
            }
            return false;
        }
        let bytes = |name: &str| params[name].as_f64().unwrap_or_default().max(0.0) as u64;
        record.received_bytes = record.received_bytes.max(bytes("receivedBytes"));
        record.total_bytes = Some(bytes("totalBytes")).filter(|total| *total > 0);
        let room = record
            .total_bytes
            .unwrap_or_default()
            .max(record.received_bytes);
        let mut stop = false;
        if params["state"] == "canceled" {
            record.state = DownloadState::Failed;
        } else if others.saturating_add(room) > dir.max_bytes {
            record.state = DownloadState::TooLarge;
            stop = !completed;
        } else if completed {
            record.state = DownloadState::Completed;
            record.path = Some(file.clone());
        }
        let unwanted = completed && record.path.is_none();
        drop(inner);
        if unwanted {
            remove(Some(&file));
        }
        self.changed();
        stop
    }

    /// Whether the browser is writing a download to this session's directory.
    pub(crate) fn holds(&self, guid: &str) -> bool {
        self.0.dir.as_ref().is_some_and(|dir| {
            dir.path.join(format!("{guid}.crdownload")).exists() || dir.path.join(guid).exists()
        })
    }

    fn changed(&self) {
        self.0.changes.send_modify(|count| *count += 1);
    }

    fn lock(&self) -> MutexGuard<'_, LogInner> {
        // A panic while the lock was held leaves the list as it was: still worth reading.
        self.0
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn remove(file: Option<&Path>) {
    if let Some(file) = file
        && let Err(err) = std::fs::remove_file(file)
    {
        tracing::debug!(file = %file.display(), "a download was not removed: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn began(name: &str) -> Value {
        json!({ "url": "https://example.com/f", "suggestedFilename": name })
    }

    fn at(received: u64, total: u64, state: &str) -> Value {
        json!({ "receivedBytes": received, "totalBytes": total, "state": state })
    }

    /// A log whose directory has room for `max_bytes`.
    fn log(tag: &str, max_bytes: u64) -> (DownloadLog, PathBuf) {
        let path = std::env::temp_dir().join(format!("guise-dl-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        let dir = DownloadDir {
            path: path.clone(),
            max_bytes,
        };
        (DownloadLog::new(Some(dir)), path)
    }

    #[test]
    fn a_download_is_followed_to_its_end() {
        let (log, dir) = log("end", 100);
        log.begin("G1", &began("a.csv"));
        assert!(!log.progress("G1", &at(0, 0, "inProgress")));
        let running = log.get(1).unwrap();
        assert_eq!(running.state, DownloadState::InProgress);
        assert_eq!((running.total_bytes, running.path), (None, None));

        assert!(!log.progress("G1", &at(12, 12, "completed")));
        let done = log.get(1).unwrap();
        assert_eq!(done.state, DownloadState::Completed);
        assert_eq!(done.filename, "a.csv");
        assert_eq!((done.received_bytes, done.total_bytes), (12, Some(12)));
        assert_eq!(done.path, Some(dir.join("G1")));

        log.begin("G2", &began("b"));
        log.progress("G2", &at(3, 9, "canceled"));
        assert_eq!(log.get(2).unwrap().state, DownloadState::Failed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_session_that_keeps_nothing_notes_what_it_refused() {
        let log = DownloadLog::default();
        log.begin("G1", &began("a.csv"));
        assert!(!log.progress("G1", &at(0, 12, "canceled")));
        assert_eq!(log.get(1).unwrap().state, DownloadState::Refused);
        assert!(!log.holds("G1"));
    }

    #[test]
    fn what_there_is_no_room_for_is_stopped() {
        let (log, dir) = log("room", 100);
        // Known from the start.
        log.begin("G1", &began("a"));
        assert!(log.progress("G1", &at(0, 101, "inProgress")));
        assert_eq!(log.get(1).unwrap().state, DownloadState::TooLarge);
        // Said once.
        assert!(!log.progress("G1", &at(5, 101, "inProgress")));

        // Found out on the way, and with what is there already counted in.
        log.begin("G2", &began("b"));
        assert!(!log.progress("G2", &at(60, 60, "completed")));
        log.begin("G3", &began("c"));
        assert!(!log.progress("G3", &at(40, 0, "inProgress")));
        assert!(log.progress("G3", &at(41, 0, "inProgress")));

        // Over before it could be stopped: the file goes.
        log.begin("G4", &began("d"));
        std::fs::write(dir.join("G4"), "x").unwrap();
        assert!(!log.progress("G4", &at(50, 50, "completed")));
        assert_eq!(log.get(4).unwrap().state, DownloadState::TooLarge);
        assert!(!dir.join("G4").exists());

        // What is deleted makes room again.
        assert_eq!(log.delete(2), Some(None));
        log.begin("G5", &began("e"));
        assert!(!log.progress("G5", &at(100, 100, "completed")));
        assert_eq!(log.get(5).unwrap().state, DownloadState::Completed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_deleted_download_leaves_no_file() {
        let (log, dir) = log("delete", 100);
        for guid in ["G1", "G2"] {
            log.begin(guid, &began("a"));
            std::fs::write(dir.join(guid), "x").unwrap();
        }
        log.progress("G1", &at(1, 1, "completed"));
        assert_eq!(log.delete(1), Some(None));
        // The other one is running, and may complete before it is stopped.
        assert_eq!(log.delete(2), Some(Some("G2".to_string())));
        log.progress("G2", &at(1, 1, "completed"));
        for (seq, guid) in [(1, "G1"), (2, "G2")] {
            let gone = log.get(seq).unwrap();
            assert_eq!((gone.state, gone.path), (DownloadState::Deleted, None));
            assert!(!dir.join(guid).exists());
        }
        assert_eq!(log.delete(3), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_oldest_that_has_ended_is_forgotten() {
        let (log, dir) = log("forget", 1_000);
        log.begin("running", &began("a"));
        log.begin("old", &began("b"));
        std::fs::write(dir.join("old"), "x").unwrap();
        log.progress("old", &at(1, 1, "completed"));
        for n in 2..=KEPT_DOWNLOADS {
            log.begin(&format!("G{n}"), &began("c"));
        }
        assert_eq!(log.snapshot().len(), KEPT_DOWNLOADS);
        assert_eq!(log.get(1).unwrap().state, DownloadState::InProgress);
        assert_eq!(log.get(2), None);
        assert!(!dir.join("old").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_end_is_waited_for() {
        let (log, dir) = log("wait", 100);
        // Asked for before it has begun.
        let waiting = tokio::spawn({
            let log = log.clone();
            async move { log.ended(1).await }
        });
        tokio::task::yield_now().await;
        log.begin("G1", &began("a"));
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        log.progress("G1", &at(1, 1, "completed"));
        let ended = waiting.await.unwrap().unwrap();
        assert_eq!(ended.state, DownloadState::Completed);
        assert_eq!(log.ended(1).await.unwrap(), ended);
        assert_eq!(log.ended(0).await, None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
