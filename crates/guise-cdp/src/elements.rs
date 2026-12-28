//! Acting on elements of a page instead of points in it.
//!
//! An element is named by a CSS selector or by the number a [snapshot](crate::snapshot)
//! gave it. Before anything is done to one it is waited for: until it is there, visible,
//! enabled, in view, holding still, and not covered by something else. The pointer and the
//! keyboard then do the rest, the way they do for a point.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::Instant;
use tracing::debug;

use crate::error::CdpError;
use crate::humanize::Rng;
use crate::session::{DEFAULT_CMD_TIMEOUT, MouseButton, ReachableFrame, TargetSession};

/// Asks an element something; see the file for what.
const SCRIPT: &str = include_str!("elements.js");

/// The elements held on to while one is acted on, given back together afterwards.
const HELD: &str = "guise_elements";

/// Pauses between two looks at an element that is not ready, the last one repeated.
const PAUSES_MS: [u64; 5] = [0, 20, 50, 100, 200];

/// How many numbered elements are remembered for a page.
const MOST_REFS: usize = 20_000;

/// The last look at an element is taken this long before its time is up.
const LAST_LOOK: Duration = Duration::from_millis(20);

/// How long a click on a file field is given to open the file chooser, which it does at
/// once unless the page keeps it from it.
const CHOOSER_AT_ONCE: Duration = Duration::from_secs(1);

/// How far, in CSS pixels, an element may have moved while the pointer was on its way.
const DRIFT: f64 = 1.0;

/// Which element of a page is meant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElementTarget {
    /// The number a snapshot gave it: `e12`.
    Ref(String),
    /// The first visible match of a CSS selector, or the first match when none is
    /// visible, in the page's own document or in one of its frames.
    Selector {
        selector: String,
        frame: Option<String>,
    },
}

impl std::fmt::Display for ElementTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ref(name) => f.write_str(name),
            Self::Selector { selector, .. } => f.write_str(selector),
        }
    }
}

/// What an element is waited for to be.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElementState {
    /// In the page and drawn, in view or not.
    #[default]
    Visible,
    /// Not drawn, or not in the page.
    Hidden,
    /// Ready to be clicked. Waiting for this scrolls to it.
    Clickable,
}

/// What was acted on, and how it is afterwards.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ElementReport {
    /// The element in short, as `<button id="go">Sign in`. `None` when it is not there.
    pub element: Option<String>,
    /// How many elements the selector matches. `None` for one named by its number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matches: Option<u64>,
    /// Where the pointer went, in the page's viewport.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    /// What a field holds now. Left out for a password.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// The options that are chosen now, by the names they are shown under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chosen: Option<Vec<String>>,
}

/// A node of a document. The browser numbers nodes anew for every process, so the number
/// means nothing without the document.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct NodeKey {
    pub frame_id: String,
    /// Tells one document of a frame from the next.
    pub loader_id: String,
    pub backend_id: i64,
}

/// The numbers that snapshots of a page gave to its elements.
///
/// A number is never given to another element, so one from an old snapshot is either
/// still right or known to be of no use.
#[derive(Debug, Default)]
pub(crate) struct ElementRefs {
    last: u64,
    nodes: HashMap<u64, NodeKey>,
}

impl ElementRefs {
    /// Gets ready to number the elements of a new snapshot. One that has a number keeps
    /// it, whether the snapshot gets to it or not, for as long as its document is one of
    /// those `here` says are shown.
    pub(crate) fn renew(&mut self, here: impl Fn(&NodeKey) -> bool) -> Renewal<'_> {
        // A page that keeps making elements would have this grow without end.
        if self.nodes.len() > MOST_REFS {
            self.nodes.clear();
        }
        self.nodes.retain(|_, node| here(node));
        let known = self.nodes.iter().map(|(n, key)| (key.clone(), *n));
        Renewal {
            known: known.collect(),
            refs: self,
        }
    }

    fn get(&self, name: &str) -> RefState {
        let number: Option<u64> = name.strip_prefix('e').and_then(|n| n.parse().ok());
        match number {
            Some(number) => match self.nodes.get(&number) {
                Some(node) => RefState::Known(node.clone()),
                None if (1..=self.last).contains(&number) => RefState::Gone,
                None => RefState::NeverGiven,
            },
            None => RefState::NeverGiven,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RefState {
    Known(NodeKey),
    Gone,
    NeverGiven,
}

pub(crate) struct Renewal<'a> {
    refs: &'a mut ElementRefs,
    known: HashMap<NodeKey, u64>,
}

impl Renewal<'_> {
    pub(crate) fn number(&mut self, key: NodeKey) -> String {
        let number = self.known.get(&key).copied().unwrap_or_else(|| {
            self.refs.last += 1;
            self.refs.nodes.insert(self.refs.last, key);
            self.refs.last
        });
        format!("e{number}")
    }
}

/// Sessions attached to look into frames, given back when dropped at the latest: whoever
/// asked may stop waiting at any moment.
struct Attached<'a> {
    page: &'a TargetSession,
    sessions: Vec<String>,
}

impl Attached<'_> {
    async fn give_back(mut self) {
        let sessions = std::mem::take(&mut self.sessions);
        self.page.detach(sessions).await;
    }
}

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        let sessions = std::mem::take(&mut self.sessions);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let page = self.page.clone();
            runtime.spawn(async move { page.detach(sessions).await });
        }
    }
}

/// An object in a page, and the session it is reached through.
struct Handle {
    session_id: String,
    object_id: String,
}

struct Found<'a> {
    element: Handle,
    /// The `<iframe>` elements around it, the innermost first.
    around: Vec<Handle>,
    attached: Attached<'a>,
}

enum Located<'a> {
    Found(Found<'a>),
    /// Not there, and may come.
    Missing(String),
    /// It was there and will not come back.
    Gone,
}

/// What an element has to be ready for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    Click,
    Text,
    Select,
    /// To be given this many files.
    Files(usize),
}

impl Use {
    fn name(self) -> Option<&'static str> {
        match self {
            Self::Click => None,
            Self::Text => Some("text"),
            Self::Select => Some("select"),
            Self::Files(_) => Some("files"),
        }
    }

    fn count(self) -> usize {
        match self {
            Self::Files(count) => count,
            _ => 0,
        }
    }
}

/// File choosers of a page are answered here instead of being shown, for as long as this
/// is kept: whoever asked may stop waiting at any moment, and a chooser that nobody
/// answers would swallow the next click on a file field.
struct Choosers<'a> {
    page: &'a TargetSession,
    session_id: String,
    kept: bool,
}

impl Choosers<'_> {
    fn turn(on: bool) -> (&'static str, Value) {
        (
            "Page.setInterceptFileChooserDialog",
            json!({ "enabled": on }),
        )
    }

    async fn give_back(mut self) {
        self.kept = false;
        let (method, params) = Self::turn(false);
        if let Err(err) = self.page.send_to(&self.session_id, method, params).await {
            debug!("file choosers were not given back: {err}");
        }
    }
}

impl Drop for Choosers<'_> {
    fn drop(&mut self) {
        if !self.kept {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (page, session_id) = (self.page.clone(), std::mem::take(&mut self.session_id));
            runtime.spawn(async move {
                let (method, params) = Self::turn(false);
                let _ = page.send_to(&session_id, method, params).await;
            });
        }
    }
}

struct Ready<'a> {
    found: Found<'a>,
    what: String,
    /// How a field is filled: `line`, `lines`, `set`, `select` or `files`.
    kind: Option<String>,
    /// The place to click: in the element's own document, and in the page's viewport.
    place: Option<((f64, f64), (f64, f64))>,
}

/// The time an element is given to get ready.
struct Patience {
    target: ElementTarget,
    timeout: Duration,
    deadline: Option<Instant>,
    turn: usize,
    /// Why it was not ready the last time.
    reason: String,
}

impl Patience {
    fn new(target: &ElementTarget, timeout: Duration) -> Self {
        Self {
            target: target.clone(),
            timeout,
            deadline: Instant::now().checked_add(timeout),
            turn: 0,
            reason: "the page did not answer".to_string(),
        }
    }

    fn spent(&self) -> CdpError {
        CdpError::ElementNotReady {
            element: self.target.to_string(),
            timeout_ms: u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX),
            reason: self.reason.clone(),
        }
    }

    /// Runs one look at the element, for no longer than there is time.
    async fn within<T>(
        &self,
        look: impl Future<Output = Result<T, CdpError>>,
    ) -> Result<T, CdpError> {
        match self.deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, look).await {
                Ok(done) => done,
                Err(_) => Err(self.spent()),
            },
            None => look.await,
        }
    }

    /// Waits a little before the next look, or fails when there is no time for one.
    async fn again(&mut self, reason: String) -> Result<(), CdpError> {
        self.reason = reason;
        self.turn += 1;
        let pause = PAUSES_MS[self.turn.min(PAUSES_MS.len() - 1)];
        let now = Instant::now();
        let mut next = now + Duration::from_millis(pause);
        if let Some(deadline) = self.deadline {
            let last = deadline.checked_sub(LAST_LOOK).unwrap_or(now);
            if now >= last {
                tokio::time::sleep_until(deadline).await;
                return Err(self.spent());
            }
            next = next.min(last);
        }
        tokio::time::sleep_until(next).await;
        Ok(())
    }

    /// What a failed look means. A page that is being replaced answers with errors of
    /// many kinds; the next look finds the new one.
    async fn after(&mut self, err: CdpError) -> Result<(), CdpError> {
        match err {
            CdpError::Protocol { message, .. } => {
                self.again(format!("the page did not answer ({message})"))
                    .await
            }
            other => Err(other),
        }
    }
}

impl TargetSession {
    /// Clicks an element: waits until it can be, moves the pointer to a place on it, and
    /// presses once it is certain that the element is still there.
    pub async fn click_element(
        &self,
        target: &ElementTarget,
        button: MouseButton,
        click_count: u32,
        timeout: Duration,
    ) -> Result<ElementReport, CdpError> {
        let mut patience = Patience::new(target, timeout);
        let ready = self.reach(&mut patience, Use::Click).await?;
        let report = self.report(target, &ready).await;
        let done = self.press_on(&ready, button, click_count).await;
        self.let_go(ready.found).await;
        done.map(|()| report)
    }

    /// Moves the pointer onto an element.
    pub async fn hover_element(
        &self,
        target: &ElementTarget,
        timeout: Duration,
    ) -> Result<ElementReport, CdpError> {
        let mut patience = Patience::new(target, timeout);
        let ready = self.reach(&mut patience, Use::Click).await?;
        let report = self.report(target, &ready).await;
        self.let_go(ready.found).await;
        Ok(report)
    }

    /// Replaces what a field holds with `text`: clicks it, selects what is in it and
    /// types over that. An empty `text` clears it. Dates, times, colours and sliders are
    /// set to the value instead, since what they take from a keyboard differs from one
    /// language to the next.
    pub async fn fill_element(
        &self,
        target: &ElementTarget,
        text: &str,
        delay_ms: u64,
        timeout: Duration,
    ) -> Result<ElementReport, CdpError> {
        let mut patience = Patience::new(target, timeout);
        let ready = self.reach(&mut patience, Use::Text).await?;
        let done = self.fill(target, &ready, text, delay_ms).await;
        self.let_go(ready.found).await;
        done
    }

    async fn fill(
        &self,
        target: &ElementTarget,
        ready: &Ready<'_>,
        text: &str,
        delay_ms: u64,
    ) -> Result<ElementReport, CdpError> {
        let element = &ready.found.element;
        let mut report = self.report(target, ready).await;
        let refused = |reason: &str| CdpError::ElementRefused {
            element: target.to_string(),
            reason: reason.to_string(),
        };
        if ready.kind.as_deref() == Some("set") {
            self.agreed(target, element, "set", json!({ "text": text }))
                .await?;
        } else {
            if ready.kind.as_deref() == Some("line") && text.contains(['\n', '\r']) {
                return Err(refused(
                    "holds a single line, and the text has more: Enter is pressed by itself",
                ));
            }
            self.press_on(ready, MouseButton::Left, 1).await?;
            let state = self.agreed(target, element, "begin", json!({})).await?;
            if text.is_empty() {
                if state["empty"] != true {
                    self.press_key("Backspace").await?;
                }
            } else {
                self.type_over(text, delay_ms).await?;
            }
        }
        // It may have gone with what was typed (a form that sends itself when complete).
        match self.ask(element, "value", json!({})).await {
            Ok(value) => report.value = value.as_str().map(str::to_string),
            Err(err) => debug!("what the field holds could not be read back: {err}"),
        }
        Ok(report)
    }

    /// Types into the field that has the focus. A tab is part of the text here and not
    /// the key that leads to the next field.
    async fn type_over(&self, text: &str, delay_ms: u64) -> Result<(), CdpError> {
        for (at, part) in text.split('\t').enumerate() {
            if at > 0 {
                self.send("Input.insertText", Some(json!({ "text": "\t" })))
                    .await?;
            }
            if !part.is_empty() {
                self.human_type(part, delay_ms).await?;
            }
        }
        Ok(())
    }

    /// Chooses from a drop-down list, by the value of an option or the name it is shown
    /// under. A list that takes several has exactly the given ones chosen afterwards.
    pub async fn select_options(
        &self,
        target: &ElementTarget,
        options: &[String],
        timeout: Duration,
    ) -> Result<ElementReport, CdpError> {
        if options.is_empty() {
            return Err(CdpError::ElementRefused {
                element: target.to_string(),
                reason: "was given no option to choose".to_string(),
            });
        }
        let mut patience = Patience::new(target, timeout);
        let ready = self.reach(&mut patience, Use::Select).await?;
        let mut report = self.report(target, &ready).await;
        let chosen = self
            .agreed(
                target,
                &ready.found.element,
                "choose",
                json!({ "options": options }),
            )
            .await;
        self.let_go(ready.found).await;
        report.chosen = serde_json::from_value(chosen?["chosen"].take()).ok();
        Ok(report)
    }

    /// Gives files to a field that takes them, or to whatever opens a file chooser when
    /// it is clicked.
    ///
    /// Where there is something to click, it is clicked, and the chooser it opens is
    /// answered with the files instead of being shown. A field that cannot be clicked,
    /// because the page hides it, is given them directly. The page is told of them by the
    /// browser, as of those a person chose.
    pub async fn upload_files(
        &self,
        target: &ElementTarget,
        files: &[PathBuf],
        timeout: Duration,
    ) -> Result<ElementReport, CdpError> {
        // The browser would do nothing at all, and say nothing.
        if files.is_empty() {
            return Err(CdpError::ElementRefused {
                element: target.to_string(),
                reason: "was given no file".to_string(),
            });
        }
        let mut patience = Patience::new(target, timeout);
        let ready = self.reach(&mut patience, Use::Files(files.len())).await?;
        let mut report = self.report(target, &ready).await;
        let done = self.upload(&mut patience, &ready, files).await;
        self.let_go(ready.found).await;
        done?;
        let name = |file: &PathBuf| Some(file.file_name()?.to_string_lossy().into_owned());
        report.chosen = Some(files.iter().filter_map(name).collect());
        Ok(report)
    }

    async fn upload(
        &self,
        patience: &mut Patience,
        ready: &Ready<'_>,
        files: &[PathBuf],
    ) -> Result<(), CdpError> {
        let element = &ready.found.element;
        let is_field = ready.kind.as_deref() == Some("files");
        if ready.place.is_some() {
            let opened = self.open_chooser(patience, ready, is_field).await?;
            if let Some(chooser) = opened {
                if files.len() > 1 && chooser["mode"] == "selectSingle" {
                    return Err(CdpError::ElementRefused {
                        element: patience.target.to_string(),
                        reason: format!("takes one file, not {}", files.len()),
                    });
                }
                // Nobody finds a file at once.
                tokio::time::sleep(Rng::new().millis(700.0, 1_600.0)).await;
                self.set_files(
                    &element.session_id,
                    json!({ "backendNodeId": chooser["backendNodeId"], "files": files }),
                )
                .await?;
                return Ok(());
            }
            if !is_field {
                patience.reason = "a click on it opened no file chooser".to_string();
                return Err(patience.spent());
            }
        }
        // A label stands for its field.
        let field = self.hold(element, "field").await?;
        self.set_files(
            &element.session_id,
            json!({ "objectId": field, "files": files }),
        )
        .await
    }

    async fn set_files(&self, session_id: &str, params: Value) -> Result<(), CdpError> {
        self.send_to(session_id, "DOM.setFileInputFiles", params)
            .await
            .map(drop)
    }

    /// Clicks an element and returns what is known of the file chooser that opens.
    async fn open_chooser(
        &self,
        patience: &Patience,
        ready: &Ready<'_>,
        is_field: bool,
    ) -> Result<Option<Value>, CdpError> {
        let session_id = &ready.found.element.session_id;
        let mut opened = self.transport.listen(&["Page.fileChooserOpened"]);
        // A frame of another process has a session of its own, which says nothing about
        // it before it is asked to.
        self.send_to(session_id, "Page.enable", json!({})).await?;
        let choosers = Choosers {
            page: self,
            session_id: session_id.clone(),
            kept: true,
        };
        let (method, params) = Choosers::turn(true);
        self.send_to(session_id, method, params).await?;
        self.press_on(ready, MouseButton::Left, 1).await?;

        let soon = Instant::now() + CHOOSER_AT_ONCE;
        let until = match patience.deadline {
            Some(deadline) if !is_field => deadline.max(soon),
            _ => soon,
        };
        let ours = async {
            while let Some(event) = opened.recv().await {
                if event.session_id.as_deref() == Some(session_id) {
                    return Some(event.params);
                }
            }
            None
        };
        let chooser = tokio::time::timeout_at(until, ours).await;
        choosers.give_back().await;
        Ok(chooser.ok().flatten())
    }

    /// Waits until an element is as it should be.
    pub async fn wait_for_element(
        &self,
        target: &ElementTarget,
        state: ElementState,
        timeout: Duration,
    ) -> Result<ElementReport, CdpError> {
        let mut patience = Patience::new(target, timeout);
        if state == ElementState::Clickable {
            self.come_forward().await?;
        }
        loop {
            let look = async {
                Ok(match (state, self.locate(target).await?) {
                    (ElementState::Hidden, Located::Missing(_) | Located::Gone) => {
                        Ok(ElementReport::default())
                    }
                    (_, Located::Missing(reason)) => Err(reason),
                    (_, Located::Gone) => return Err(gone(target)),
                    (ElementState::Clickable, Located::Found(found)) => {
                        match self.aim(found, Use::Click, target, patience.turn).await? {
                            Ok(ready) => {
                                let report = ElementReport {
                                    x: None,
                                    y: None,
                                    ..self.report(target, &ready).await
                                };
                                self.let_go(ready.found).await;
                                Ok(report)
                            }
                            Err(reason) => Err(reason),
                        }
                    }
                    (_, Located::Found(found)) => {
                        let mut seen = self.ask(&found.element, "look", json!({})).await?;
                        let matches = self.matches(target, &found.element).await;
                        self.let_go(found).await;
                        let visible = seen["what"].is_string();
                        let report = ElementReport {
                            element: serde_json::from_value(seen["what"].take()).ok(),
                            matches,
                            ..Default::default()
                        };
                        match state {
                            ElementState::Hidden if visible => Err(it("is visible")),
                            ElementState::Hidden => Ok(report),
                            _ if visible => Ok(report),
                            _ if seen["gone"] == true => return Err(gone(target)),
                            _ => Err(it("is not visible")),
                        }
                    }
                })
            };
            match patience.within(look).await {
                Ok(Ok(report)) => return Ok(report),
                Ok(Err(reason)) => patience.again(reason).await?,
                Err(err) => patience.after(err).await?,
            }
        }
    }

    /// Waits until an element is ready for its use and, if that takes the pointer, brings
    /// the pointer there. What the element does while the pointer is under way counts: one
    /// that has moved or been covered by the time it arrives is gone after again.
    async fn reach(&self, patience: &mut Patience, usage: Use) -> Result<Ready<'_>, CdpError> {
        self.come_forward().await?;
        let target = patience.target.clone();
        loop {
            let look = async {
                Ok(match self.locate(&target).await? {
                    Located::Missing(reason) => Err(reason),
                    Located::Gone => return Err(gone(&target)),
                    Located::Found(found) => self.aim(found, usage, &target, patience.turn).await?,
                })
            };
            let ready = match patience.within(look).await {
                Ok(Ok(ready)) => ready,
                Ok(Err(reason)) => {
                    patience.again(reason).await?;
                    continue;
                }
                Err(err) => {
                    patience.after(err).await?;
                    continue;
                }
            };
            let Some((place, (x, y))) = ready.place else {
                return Ok(ready);
            };
            self.human_move_mouse(None, (x, y), None).await?;
            let still = match self.ask_at(&ready.found, place).await {
                Ok(Ok((now_x, now_y))) => {
                    if (now_x - x).abs() <= DRIFT && (now_y - y).abs() <= DRIFT {
                        return Ok(ready);
                    }
                    Ok(it("is moving"))
                }
                Ok(Err(reason)) => Ok(reason),
                Err(err) => Err(err),
            };
            self.let_go(ready.found).await;
            match still {
                Ok(reason) => patience.again(reason).await?,
                Err(err) => patience.after(err).await?,
            }
        }
    }

    async fn press_on(
        &self,
        ready: &Ready<'_>,
        button: MouseButton,
        click_count: u32,
    ) -> Result<(), CdpError> {
        let Some((_, (x, y))) = ready.place else {
            return Ok(());
        };
        self.human_click(x, y, button, click_count).await
    }

    /// Looks whether an element is ready for its use, scrolling to it. Says why not
    /// otherwise.
    async fn aim<'a>(
        &self,
        found: Found<'a>,
        usage: Use,
        target: &ElementTarget,
        turn: usize,
    ) -> Result<Result<Ready<'a>, String>, CdpError> {
        let mut rng = Rng::new();
        // Nobody hits the exact middle of a button every time.
        let at = [rng.between(0.35, 0.65), rng.between(0.35, 0.65)];
        let seen = self
            .ask(
                &found.element,
                "aim",
                json!({
                    "as": usage.name(), "count": usage.count(), "turn": turn, "at": at
                }),
            )
            .await?;
        if seen["gone"] == true {
            self.let_go(found).await;
            // One that a selector named is looked for again.
            return match target {
                ElementTarget::Ref(_) => Err(gone(target)),
                ElementTarget::Selector { .. } => Ok(Err(it("was taken out of the page"))),
            };
        }
        if let Some(reason) = seen["refused"].as_str() {
            self.let_go(found).await;
            return Err(CdpError::ElementRefused {
                element: target.to_string(),
                reason: reason.to_string(),
            });
        }
        if let Some(reason) = seen["not"].as_str() {
            self.let_go(found).await;
            return Ok(Err(it(reason)));
        }
        let place = match (seen["x"].as_f64(), seen["y"].as_f64()) {
            (Some(x), Some(y)) => match self.outwards(&found, (x, y)).await? {
                Ok(in_page) => Some(((x, y), in_page)),
                Err(reason) => {
                    self.let_go(found).await;
                    return Ok(Err(reason));
                }
            },
            _ => None,
        };
        Ok(Ok(Ready {
            found,
            what: seen["what"].as_str().unwrap_or_default().to_string(),
            kind: seen["kind"].as_str().map(str::to_string),
            place,
        }))
    }

    /// Whether a place on an element still takes a click, and where in the page it is.
    async fn ask_at(
        &self,
        found: &Found<'_>,
        (x, y): (f64, f64),
    ) -> Result<Result<(f64, f64), String>, CdpError> {
        let seen = self
            .ask(&found.element, "at", json!({ "x": x, "y": y }))
            .await?;
        if seen["gone"] == true {
            return Ok(Err(it("was taken out of the page")));
        }
        match seen["not"].as_str() {
            Some(reason) => Ok(Err(it(reason))),
            None => self.outwards(found, (x, y)).await,
        }
    }

    /// Follows a place in an element's document out through the frames around it to the
    /// page's viewport, which is what the pointer goes by. Something may be in front of
    /// each of those frames.
    async fn outwards(
        &self,
        found: &Found<'_>,
        mut place: (f64, f64),
    ) -> Result<Result<(f64, f64), String>, CdpError> {
        for frame in &found.around {
            let seen = self
                .ask(frame, "through", json!({ "x": place.0, "y": place.1 }))
                .await?;
            if let Some(reason) = seen["not"].as_str() {
                return Ok(Err(it(reason)));
            }
            place = (
                seen["x"].as_f64().unwrap_or_default(),
                seen["y"].as_f64().unwrap_or_default(),
            );
        }
        Ok(Ok(place))
    }

    /// Finds the element and the frames around it.
    async fn locate(&self, target: &ElementTarget) -> Result<Located<'_>, CdpError> {
        let (frame_id, node) = match target {
            ElementTarget::Ref(name) => {
                let known = self.element_refs().get(name);
                match known {
                    RefState::Known(node) => (node.frame_id.clone(), Some(node)),
                    RefState::Gone => return Ok(Located::Gone),
                    RefState::NeverGiven => return Err(gone(target)),
                }
            }
            ElementTarget::Selector { frame, .. } => {
                let frame = frame.as_deref().unwrap_or(self.target_id());
                (frame.to_string(), None)
            }
        };

        let mut attached = Attached {
            page: self,
            sessions: Vec::new(),
        };
        let mut frames = self.near_frames().await?;
        if !frames.iter().any(|frame| frame.info.frame_id == frame_id) {
            frames = self.find_frames(&mut attached.sessions).await?;
        }
        let find = |id: &str| frames.iter().find(|frame| frame.info.frame_id == id);
        let Some(home) = find(&frame_id) else {
            attached.give_back().await;
            return match target {
                ElementTarget::Ref(_) => Ok(Located::Gone),
                ElementTarget::Selector { .. } => Err(CdpError::UnknownFrame(frame_id)),
            };
        };
        if node.as_ref().is_some_and(|n| n.loader_id != home.loader_id) {
            attached.give_back().await;
            return Ok(Located::Gone);
        }

        let world = self.world_in(home).await?;
        let object_id = match (target, node) {
            (ElementTarget::Selector { selector, .. }, _) => {
                self.query(home, world, selector).await?
            }
            (_, Some(node)) => self.resolve(home, world, node.backend_id).await?,
            _ => None,
        };
        let Some(object_id) = object_id else {
            let hint = self.missing(target, home, world).await;
            attached.give_back().await;
            return Ok(hint);
        };

        let mut around = Vec::new();
        let mut inner = home;
        while let Some(outer) = inner.info.parent_id.as_deref().and_then(find) {
            let owner = self
                .send_to(
                    &outer.session_id,
                    "DOM.getFrameOwner",
                    json!({ "frameId": inner.info.frame_id }),
                )
                .await?;
            let world = self.world_in(outer).await?;
            let node = owner["backendNodeId"].as_i64().unwrap_or_default();
            let Some(object_id) = self.resolve(outer, world, node).await? else {
                break;
            };
            around.push(Handle {
                session_id: outer.session_id.clone(),
                object_id,
            });
            inner = outer;
        }
        Ok(Located::Found(Found {
            element: Handle {
                session_id: home.session_id.clone(),
                object_id,
            },
            around,
            attached,
        }))
    }

    /// What it means that an element was not found.
    async fn missing(
        &self,
        target: &ElementTarget,
        home: &ReachableFrame,
        world: i64,
    ) -> Located<'_> {
        let ElementTarget::Selector { frame, .. } = target else {
            return Located::Gone;
        };
        let mut reason = "nothing in the page matches it".to_string();
        if frame.is_some() {
            reason = "nothing in the frame matches it".to_string();
        } else if let Ok(frames) = self
            .evaluate_in(home, world, "frames", json!({}), true)
            .await
            && let Some(frames) = frames["value"].as_u64().filter(|frames| *frames > 0)
        {
            reason += &if frames == 1 {
                " (it has a frame, which was not looked into: name it by its frame id)".to_string()
            } else {
                format!(
                    " (it has {frames} frames, which were not looked into: name one by its frame id)"
                )
            };
        }
        Located::Missing(reason)
    }

    async fn query(
        &self,
        home: &ReachableFrame,
        world: i64,
        selector: &str,
    ) -> Result<Option<String>, CdpError> {
        let found = self
            .evaluate_in(home, world, "find", json!({ "selector": selector }), false)
            .await?;
        Ok(found["objectId"].as_str().map(str::to_string))
    }

    /// Asks the document of a frame something.
    async fn evaluate_in(
        &self,
        home: &ReachableFrame,
        world: i64,
        op: &str,
        args: Value,
        by_value: bool,
    ) -> Result<Value, CdpError> {
        let mut answer = self
            .send_to(
                &home.session_id,
                "Runtime.evaluate",
                json!({
                    "expression": format!("({SCRIPT}).call(document, {}, {args})", json!(op)),
                    "contextId": world,
                    "objectGroup": HELD,
                    "awaitPromise": true,
                    "returnByValue": by_value
                }),
            )
            .await?;
        if let Some(thrown) = answer.get("exceptionDetails") {
            return Err(match thrown.pointer("/exception/className") {
                Some(class) if class == "SyntaxError" || class == "DOMException" => {
                    CdpError::InvalidSelector(args["selector"].as_str().unwrap_or("").to_string())
                }
                _ => thrown_in_page(thrown),
            });
        }
        Ok(answer["result"].take())
    }

    /// The element a node number stands for, or `None` if it is no more.
    async fn resolve(
        &self,
        home: &ReachableFrame,
        world: i64,
        backend_id: i64,
    ) -> Result<Option<String>, CdpError> {
        let resolved = self
            .send_to(
                &home.session_id,
                "DOM.resolveNode",
                json!({
                    "backendNodeId": backend_id,
                    "executionContextId": world,
                    "objectGroup": HELD
                }),
            )
            .await;
        match resolved {
            Ok(object) => Ok(object
                .pointer("/object/objectId")
                .and_then(Value::as_str)
                .map(str::to_string)),
            Err(CdpError::Protocol { message, .. }) if message.contains("No node") => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Asks an element something.
    async fn ask(&self, element: &Handle, op: &str, args: Value) -> Result<Value, CdpError> {
        let mut answer = self
            .send_to(
                &element.session_id,
                "Runtime.callFunctionOn",
                json!({
                    "objectId": element.object_id,
                    "functionDeclaration": SCRIPT,
                    "arguments": [{ "value": op }, { "value": args }],
                    "awaitPromise": true,
                    "returnByValue": true
                }),
            )
            .await?;
        if let Some(thrown) = answer.get("exceptionDetails") {
            return Err(thrown_in_page(thrown));
        }
        Ok(answer["result"]["value"].take())
    }

    /// Asks an element for another one, and returns the handle of that.
    async fn hold(&self, element: &Handle, op: &str) -> Result<String, CdpError> {
        let answer = self
            .send_to(
                &element.session_id,
                "Runtime.callFunctionOn",
                json!({
                    "objectId": element.object_id,
                    "functionDeclaration": SCRIPT,
                    "arguments": [{ "value": op }, { "value": {} }],
                    "objectGroup": HELD,
                    "awaitPromise": true
                }),
            )
            .await?;
        if let Some(thrown) = answer.get("exceptionDetails") {
            return Err(thrown_in_page(thrown));
        }
        answer["result"]["objectId"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| CdpError::UnexpectedResponse("missing objectId".to_string()))
    }

    /// Has an element do something it may refuse.
    async fn agreed(
        &self,
        target: &ElementTarget,
        element: &Handle,
        op: &str,
        args: Value,
    ) -> Result<Value, CdpError> {
        let answer = self.ask(element, op, args).await?;
        match answer["refused"].as_str() {
            Some(reason) => Err(CdpError::ElementRefused {
                element: target.to_string(),
                reason: reason.to_string(),
            }),
            None => Ok(answer),
        }
    }

    async fn matches(&self, target: &ElementTarget, element: &Handle) -> Option<u64> {
        let ElementTarget::Selector { selector, .. } = target else {
            return None;
        };
        self.ask(element, "count", json!({ "selector": selector }))
            .await
            .ok()?
            .as_u64()
    }

    async fn report(&self, target: &ElementTarget, ready: &Ready<'_>) -> ElementReport {
        ElementReport {
            element: Some(ready.what.clone()),
            matches: self.matches(target, &ready.found.element).await,
            x: ready.place.map(|(_, (x, _))| x),
            y: ready.place.map(|(_, (_, y))| y),
            ..Default::default()
        }
    }

    /// Gives back what was held on to while an element was acted on.
    async fn let_go(&self, found: Found<'_>) {
        // The page may be gone by now, and what was held with it.
        let released = self
            .send(
                "Runtime.releaseObjectGroup",
                Some(json!({ "objectGroup": HELD })),
            )
            .await;
        if let Err(err) = released {
            debug!("elements were not given back: {err}");
        }
        found.attached.give_back().await;
    }

    async fn world_in(&self, frame: &ReachableFrame) -> Result<i64, CdpError> {
        self.isolated_world(&frame.session_id, &frame.info.frame_id)
            .await
    }

    pub(crate) async fn send_to(
        &self,
        session_id: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, CdpError> {
        self.transport
            .send_command(Some(session_id), method, Some(params), DEFAULT_CMD_TIMEOUT)
            .await
    }
}

/// Makes a sentence of what a script answers.
fn it(is: &str) -> String {
    format!("it {is}")
}

fn gone(target: &ElementTarget) -> CdpError {
    CdpError::UnknownElement(target.to_string())
}

fn thrown_in_page(thrown: &Value) -> CdpError {
    let said = thrown
        .pointer("/exception/description")
        .or_else(|| thrown.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    CdpError::Protocol {
        code: -32000,
        message: format!("JS exception: {said}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(loader_id: &str, backend_id: i64) -> NodeKey {
        NodeKey {
            frame_id: "F".to_string(),
            loader_id: loader_id.to_string(),
            backend_id,
        }
    }

    #[test]
    fn an_element_keeps_its_number_and_no_other_ever_gets_it() {
        let mut refs = ElementRefs::default();
        let mut first = refs.renew(|_| true);
        assert_eq!(first.number(node("one", 7)), "e1");
        assert_eq!(first.number(node("one", 8)), "e2");
        assert_eq!(refs.get("e2"), RefState::Known(node("one", 8)));

        // A snapshot that does not get as far as the second leaves it its number.
        let mut second = refs.renew(|node| node.loader_id == "one");
        assert_eq!(second.number(node("one", 9)), "e3");
        assert_eq!(second.number(node("one", 7)), "e1");
        assert_eq!(refs.get("e2"), RefState::Known(node("one", 8)));

        // The next document counts its nodes from the start.
        let mut third = refs.renew(|node| node.loader_id == "two");
        assert_eq!(third.number(node("two", 7)), "e4");
        assert_eq!(refs.get("e1"), RefState::Gone);
        assert_eq!(refs.get("e4"), RefState::Known(node("two", 7)));
        for name in ["", "4", "e", "e0", "e-4", "x4", "e99"] {
            assert_eq!(refs.get(name), RefState::NeverGiven, "{name}");
        }
    }

    #[tokio::test]
    async fn waiting_ends_with_the_last_reason() {
        let target = ElementTarget::Ref("e1".to_string());
        let mut patience = Patience::new(&target, Duration::from_millis(500));
        let started = Instant::now();
        let err = loop {
            if let Err(err) = patience.again(it("is disabled")).await {
                break err;
            }
        };
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(495), "{took:?}");
        assert!(took <= Duration::from_millis(700), "{took:?}");
        assert_eq!(
            err.to_string(),
            "`e1` was not ready within 500 ms: it is disabled"
        );
    }
}
