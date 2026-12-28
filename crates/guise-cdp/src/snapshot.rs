//! A page in words: what is on it, as someone who is read the screen would be told, with
//! a number for everything that can be acted on.
//!
//! The browser works this out itself for assistive software (its accessibility tree), so
//! names and roles are the ones a screen reader would say. Frames are part of it,
//! whichever site they are from, and so is what a page keeps in closed shadow trees.
//! Reading it changes nothing a page can see.

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use serde_json::{Value, json};
use tracing::debug;

use crate::elements::{ElementRefs, NodeKey};
use crate::error::CdpError;
use crate::session::{ReachableFrame, TargetSession};

/// Longest name given in full. What is longer is the text of a whole passage.
const LONGEST_NAME: usize = 200;

/// Longest name made up for an element that has none, from the text in it.
const LONGEST_MADE_UP_NAME: usize = 80;

/// Roles of what a person acts on.
const INTERACTIVE: &[&str] = &[
    "button",
    "checkbox",
    "combobox",
    "gridcell",
    "link",
    "listbox",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "option",
    "radio",
    "searchbox",
    "slider",
    "spinbutton",
    "switch",
    "tab",
    "textbox",
    "treeitem",
];

/// Roles that say how a page is put together, worth a line without a name as well.
const STRUCTURE: &[&str] = &[
    "alert",
    "alertdialog",
    "article",
    "banner",
    "cell",
    "columnheader",
    "complementary",
    "contentinfo",
    "dialog",
    "form",
    "heading",
    "iframe",
    "list",
    "listitem",
    "main",
    "menu",
    "menubar",
    "navigation",
    "radiogroup",
    "region",
    "row",
    "rowheader",
    "search",
    "status",
    "table",
    "tablist",
    "tabpanel",
    "toolbar",
    "tree",
];

/// Roles that are worth a line when they have a name.
const NAMED: &[&str] = &["figure", "group", "image", "meter", "progressbar"];

/// Roles of a few words within a passage, which do not end it.
const INLINE: &[&str] = &[
    "abbr",
    "code",
    "deletion",
    "emphasis",
    "insertion",
    "link",
    "mark",
    "strong",
    "subscript",
    "superscript",
    "time",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotOptions {
    /// Leave out everything that cannot be acted on.
    pub interactive_only: bool,
    /// Where to stop: the outline has no more characters than this.
    pub max_chars: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Snapshot {
    pub url: String,
    pub title: String,
    /// The page as an outline, one thing to a line.
    pub outline: String,
    /// What can be acted on, in the order it has in the outline.
    pub elements: Vec<SnapshotElement>,
    /// The page had more than `max_chars` allows.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SnapshotElement {
    /// Names the element for as long as it is in the page, and never another one.
    #[serde(rename = "ref")]
    pub reference: String,
    pub role: String,
    pub name: String,
    /// `checked`, `disabled`, `expanded` and the like, as far as they apply.
    pub states: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Where a link leads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The frame it is in, for one that is not in the page's own document.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
}

/// What the browser said about one document.
#[derive(Default)]
struct Document {
    frame_id: String,
    loader_id: String,
    /// The accessibility tree, as `Accessibility.getFullAXTree` lists it.
    nodes: Vec<Value>,
    /// Elements that take a click although their role does not say so.
    clickable: HashSet<i64>,
    /// The documents in its frames, by the node of the `<iframe>` element.
    frames: HashMap<i64, usize>,
}

impl TargetSession {
    /// Describes what the page shows, and numbers what can be acted on
    /// ([`ElementTarget::Ref`](crate::ElementTarget::Ref)).
    pub async fn snapshot(&self, options: SnapshotOptions) -> Result<Snapshot, CdpError> {
        let (frames, attached) = self.reachable_frames().await;
        let read = match frames {
            Ok(frames) => self.read_documents(&frames).await,
            Err(err) => Err(err),
        };
        self.detach(attached).await;
        let (url, documents) = read?;
        Ok(outline(url, &documents, &mut self.element_refs(), options))
    }

    async fn read_documents(
        &self,
        frames: &[ReachableFrame],
    ) -> Result<(String, Vec<Document>), CdpError> {
        let mut clickable: HashMap<&str, HashSet<i64>> = HashMap::new();
        let mut documents: Vec<Document> = Vec::new();
        for (at, frame) in frames.iter().enumerate() {
            let session = frame.session_id.as_str();
            if !clickable.contains_key(session) {
                // Without it a page is still described, only for some elements it stays
                // unsaid that they can be clicked.
                let layout = self
                    .send_to(
                        session,
                        "DOMSnapshot.captureSnapshot",
                        json!({ "computedStyles": ["cursor"] }),
                    )
                    .await
                    .unwrap_or_else(|err| {
                        debug!("what can be clicked in a page is not known: {err}");
                        Value::Null
                    });
                clickable.insert(session, clickable_nodes(&layout));
            }
            let tree = self
                .send_to(
                    session,
                    "Accessibility.getFullAXTree",
                    json!({ "frameId": frame.info.frame_id }),
                )
                .await;
            let mut tree = match tree {
                Ok(tree) => tree,
                Err(err) if at == 0 => return Err(err),
                // A frame can go away at any moment.
                Err(_) => Value::Null,
            };
            let nodes = match tree["nodes"].take() {
                Value::Array(nodes) => nodes,
                _ => Vec::new(),
            };
            let parent = frames[..at]
                .iter()
                .position(|other| Some(&other.info.frame_id) == frame.info.parent_id.as_ref());
            if let Some(parent) = parent {
                let owner = self
                    .send_to(
                        &frames[parent].session_id,
                        "DOM.getFrameOwner",
                        json!({ "frameId": frame.info.frame_id }),
                    )
                    .await;
                if let Some(node) = owner.ok().and_then(|o| o["backendNodeId"].as_i64()) {
                    documents[parent].frames.insert(node, at);
                }
            }
            documents.push(Document {
                frame_id: frame.info.frame_id.clone(),
                loader_id: frame.loader_id.clone(),
                nodes,
                clickable: clickable[session].clone(),
                frames: HashMap::new(),
            });
        }
        let url = frames
            .first()
            .map(|page| page.info.url.clone())
            .unwrap_or_default();
        Ok((url, documents))
    }
}

/// The elements that a click does something to, as far as the browser can tell: they
/// listen for one, or the pointer turns into a hand over them.
fn clickable_nodes(layout: &Value) -> HashSet<i64> {
    let mut found = HashSet::new();
    let strings = &layout["strings"];
    for document in layout["documents"].as_array().into_iter().flatten() {
        let nodes = &document["nodes"];
        let name = |at: usize| {
            nodes["nodeName"][at]
                .as_u64()
                .and_then(|name| strings[name as usize].as_str())
                .unwrap_or("#")
        };
        let indexes = |list: &Value| -> Vec<usize> {
            list.as_array()
                .into_iter()
                .flatten()
                .filter_map(|at| at.as_u64().map(|at| at as usize))
                .collect()
        };
        let mut hits = indexes(&nodes["isClickable"]["index"]);

        let drawn = indexes(&document["layout"]["nodeIndex"]);
        let hand: HashSet<usize> = drawn
            .iter()
            .enumerate()
            .filter(|(at, _)| {
                document["layout"]["styles"][*at][0]
                    .as_u64()
                    .and_then(|style| strings[style as usize].as_str())
                    == Some("pointer")
            })
            .map(|(_, node)| *node)
            .collect();
        // What is in such an element has the same pointer; only the outermost is meant.
        hits.extend(hand.iter().filter(|at| {
            nodes["parentIndex"][**at]
                .as_i64()
                .and_then(|parent| usize::try_from(parent).ok())
                .is_none_or(|parent| !hand.contains(&parent))
        }));
        for at in hits {
            // Text has no click of its own, and a listener on the whole page says nothing
            // about any place on it.
            if name(at).starts_with('#') || matches!(name(at), "HTML" | "BODY") {
                continue;
            }
            found.extend(nodes["backendNodeId"][at].as_i64());
        }
    }
    found
}

/// A node of an accessibility tree, as far as it matters here.
struct Node<'a> {
    raw: &'a Value,
    role: String,
    backend_id: i64,
    children: Vec<usize>,
    /// Something that can be acted on is in it.
    holds_action: bool,
}

impl Node<'_> {
    fn name(&self) -> String {
        one_line(self.raw["name"]["value"].as_str().unwrap_or_default())
    }

    fn property(&self, name: &str) -> &Value {
        self.raw["properties"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|property| property["name"] == name)
            .map_or(&Value::Null, |property| &property["value"]["value"])
    }

    fn acts(&self) -> bool {
        INTERACTIVE.contains(&self.role.as_str())
    }

    /// Stands for nothing but its content.
    fn is_wrapper(&self) -> bool {
        matches!(self.role.as_str(), "none" | "generic" | "labelText")
    }

    /// Is one field to a person, put together by the browser from several.
    fn has_parts(&self) -> bool {
        matches!(
            self.raw["role"]["value"].as_str(),
            Some("Date" | "DateTime" | "InputTime" | "ColorWell")
        )
    }

    fn states(&self) -> Vec<String> {
        let mut states = Vec::new();
        for name in [
            "focused", "disabled", "required", "readonly", "selected", "modal",
        ] {
            // A cell of any table is said to be writable or not.
            if self.property(name) == true && (name != "readonly" || self.acts()) {
                states.push(name.to_string());
            }
        }
        for name in ["checked", "pressed"] {
            // `true`, `false` or `mixed`, as a word.
            match self.property(name).as_str() {
                Some("true") => states.push(name.to_string()),
                Some("mixed") => states.push(format!("partly {name}")),
                _ => {}
            }
        }
        match self.property("expanded").as_bool() {
            Some(true) => states.push("expanded".to_string()),
            Some(false) => states.push("collapsed".to_string()),
            None => {}
        }
        if self
            .property("invalid")
            .as_str()
            .is_some_and(|invalid| invalid != "false")
        {
            states.push("invalid".to_string());
        }
        if self.role == "heading"
            && let Some(level) = self.property("level").as_u64()
        {
            states.push(format!("level={level}"));
        }
        states
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_string(),
    }
}

/// The role by the name it has in HTML and ARIA. The browser has names of its own for
/// what these have no word for.
fn role_of(node: &Value) -> String {
    if node["ignored"] == true {
        return "none".to_string();
    }
    let role = node["role"]["value"].as_str().unwrap_or("none");
    let rich = |node: &Value| {
        let has = |name: &str, value: Value| {
            node["properties"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|property| property["name"] == name && property["value"]["value"] == value)
        };
        has("editable", json!("richtext")) && has("focusable", json!(true))
    };
    match role {
        "DisclosureTriangle" | "DisclosureTriangleGrouped" | "PopUpButton" | "ToggleButton" => {
            "button".to_string()
        }
        "TextField" | "TextFieldWithComboBox" => "textbox".to_string(),
        "Date" | "DateTime" | "InputTime" | "ColorWell" => "textbox".to_string(),
        "img" => "image".to_string(),
        "StaticText" => "text".to_string(),
        "generic" | "none" | "paragraph" if rich(node) => "textbox".to_string(),
        _ => {
            let mut letters = role.chars();
            letters
                .next()
                .map(|first| first.to_ascii_lowercase().to_string() + letters.as_str())
                .unwrap_or_default()
        }
    }
}

/// Lists the nodes of a document with its root first and children after their parents.
fn tree_of(document: &Document) -> Vec<Node<'_>> {
    let place: HashMap<&str, usize> = document
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(at, node)| Some((node["nodeId"].as_str()?, at)))
        .collect();
    let mut nodes: Vec<Node<'_>> = document
        .nodes
        .iter()
        .map(|raw| Node {
            raw,
            role: role_of(raw),
            backend_id: raw["backendDOMNodeId"].as_i64().unwrap_or_default(),
            children: raw["childIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|id| place.get(id.as_str()?).copied())
                .collect(),
            holds_action: false,
        })
        .collect();

    let mut order = Vec::new();
    let mut next = if nodes.is_empty() { vec![] } else { vec![0] };
    while let Some(at) = next.pop() {
        order.push(at);
        // A tree that is not one would never end.
        if order.len() > nodes.len() {
            break;
        }
        next.extend(nodes[at].children.iter().copied());
    }
    for at in order.into_iter().rev() {
        nodes[at].holds_action = nodes[at].children.iter().any(|&child| {
            let child = &nodes[child];
            child.holds_action
                || child.acts()
                || child.role != "text" && document.clickable.contains(&child.backend_id)
        });
    }
    nodes
}

/// The text in a node, up to a length that is enough for a name.
fn text_in(nodes: &[Node<'_>], at: usize) -> String {
    let mut text = String::new();
    let mut next = vec![at];
    while let Some(at) = next.pop() {
        if nodes[at].role == "text" {
            text = one_line(&format!("{text} {}", nodes[at].name()));
            if text.chars().count() > LONGEST_MADE_UP_NAME {
                break;
            }
            continue;
        }
        next.extend(nodes[at].children.iter().rev().copied());
    }
    clip(&text, LONGEST_MADE_UP_NAME)
}

struct Line {
    depth: usize,
    text: String,
    /// The line this one is under.
    parent: Option<usize>,
    /// The passage its text is from.
    passage: (usize, usize),
    /// Text of the page that follows, still to be quoted.
    says: String,
}

impl Line {
    fn write(&self) -> String {
        let mut line = format!("{}- {}", "  ".repeat(self.depth), self.text);
        if !self.says.is_empty() {
            line += &format!(": {}", json!(self.says));
        }
        line.push('\n');
        line
    }

    fn len(&self) -> usize {
        self.write().chars().count()
    }
}

/// Where a node is to go in the outline.
struct Place {
    document: usize,
    node: usize,
    parent: Option<usize>,
    /// The innermost paragraph, or other block, it is in: document and node.
    passage: (usize, usize),
    /// In the list a native drop-down opens, which is not part of the page.
    in_popup: bool,
}

fn outline(
    url: String,
    documents: &[Document],
    refs: &mut ElementRefs,
    options: SnapshotOptions,
) -> Snapshot {
    let trees: Vec<Vec<Node<'_>>> = documents.iter().map(tree_of).collect();
    let title = trees
        .first()
        .and_then(|page| page.first())
        .map(Node::name)
        .unwrap_or_default();

    let mut refs = refs.renew(|node| {
        documents
            .iter()
            .any(|shown| shown.frame_id == node.frame_id && shown.loader_id == node.loader_id)
    });
    let mut lines: Vec<Line> = Vec::new();
    // What each line has said already, so that the text inside is not said again.
    let mut said: Vec<String> = Vec::new();
    let mut elements = Vec::new();
    let mut written = 0;
    let mut truncated = false;

    let start = |document: usize, parent: Option<usize>| Place {
        document,
        node: 0,
        parent,
        passage: (document, 0),
        in_popup: false,
    };
    let mut next: Vec<Place> = Vec::new();
    if trees.first().is_some_and(|page| !page.is_empty()) {
        next.push(start(0, None));
    }
    while let Some(place) = next.pop() {
        let document = &documents[place.document];
        let nodes = &trees[place.document];
        let node = &nodes[place.node];
        let depth = place.parent.map_or(0, |parent| lines[parent].depth + 1);
        let passage = if node.raw["ignored"] == true || INLINE.contains(&node.role.as_str()) {
            place.passage
        } else {
            (place.document, place.node)
        };
        let inside = |parent: Option<usize>, in_popup: bool| {
            node.children.iter().rev().map(move |&child| Place {
                document: place.document,
                node: child,
                parent,
                passage,
                in_popup,
            })
        };

        if node.role == "text" {
            let text = node.name();
            let known = place
                .parent
                .is_some_and(|parent| said[parent].contains(&text));
            if options.interactive_only || text.is_empty() || known {
                continue;
            }
            // Right behind the line it belongs to, or behind other text there.
            let last = lines.len().checked_sub(1);
            let follows = last.filter(|&last| {
                place.parent == Some(last)
                    || lines[last].text == "text"
                        && lines[last].parent == place.parent
                        && lines[last].passage == place.passage
            });
            let at = match follows {
                Some(at) => at,
                None => {
                    lines.push(Line {
                        depth,
                        text: "text".to_string(),
                        parent: place.parent,
                        passage: place.passage,
                        says: String::new(),
                    });
                    said.push(String::new());
                    written += lines[lines.len() - 1].len();
                    lines.len() - 1
                }
            };
            let before = lines[at].len();
            let says = one_line(&format!("{} {text}", lines[at].says));
            let old = std::mem::replace(&mut lines[at].says, says);
            written += lines[at].len() - before;
            if written > options.max_chars {
                lines[at].says = old;
                truncated = true;
                break;
            }
            continue;
        }
        if matches!(
            node.role.as_str(),
            "inlineTextBox" | "listMarker" | "lineBreak"
        ) {
            continue;
        }

        let in_popup = place.in_popup || node.role == "menuListPopup";
        let is_root = place.node == 0;
        let clickable = !is_root
            && node.role != "iframe"
            && document.clickable.contains(&node.backend_id)
            // Of elements inside one another the innermost is the one that is meant.
            && !(node.is_wrapper() && node.holds_action);
        let acts = !is_root && !in_popup && node.backend_id != 0 && (node.acts() || clickable);
        let role = if node.is_wrapper() && clickable {
            "clickable"
        } else {
            node.role.as_str()
        };
        let mut name = node.name();
        if name.is_empty() && clickable {
            name = text_in(nodes, place.node);
        }
        let shown = !is_root
            && (acts
                || role == "iframe"
                || !options.interactive_only
                    && (in_popup && role == "option"
                        || STRUCTURE.contains(&role)
                        || NAMED.contains(&role) && !name.is_empty()));
        if !shown {
            next.extend(inside(place.parent, in_popup));
            continue;
        }

        let states = node.states();
        let value = match &node.raw["value"]["value"] {
            Value::String(value) if !value.is_empty() => Some(value.clone()),
            Value::Number(value) => Some(value.to_string()),
            _ => None,
        };
        let mut text = role.to_string();
        if !name.is_empty() {
            text += &format!(" {}", json!(clip(&name, LONGEST_NAME)));
        }
        let mut element = None;
        if acts {
            let reference = refs.number(NodeKey {
                frame_id: document.frame_id.clone(),
                loader_id: document.loader_id.clone(),
                backend_id: node.backend_id,
            });
            text += &format!(" [ref={reference}]");
            element = Some(SnapshotElement {
                reference,
                role: role.to_string(),
                name: clip(&name, LONGEST_NAME),
                states: states.clone(),
                value: value.clone(),
                url: (role == "link")
                    .then(|| node.property("url").as_str().map(str::to_string))
                    .flatten(),
                frame_id: (place.document != 0).then(|| document.frame_id.clone()),
            });
        }
        let within = document.frames.get(&node.backend_id);
        if role == "iframe"
            && let Some(&frame) = within
        {
            text += &format!(" [frame_id={}]", documents[frame].frame_id);
        }
        for state in &states {
            text += &format!(" [{state}]");
        }
        if let Some(value) = &value {
            text += &format!(" value={}", json!(value));
        }
        let line = Line {
            depth,
            text,
            parent: place.parent,
            passage: place.passage,
            says: String::new(),
        };
        if written + line.len() > options.max_chars {
            truncated = true;
            break;
        }
        written += line.len();
        said.push(one_line(&format!("{name} {}", value.unwrap_or_default())));
        lines.push(line);
        elements.extend(element);
        let own = Some(lines.len() - 1);
        if !node.has_parts() {
            next.extend(inside(own, in_popup));
        }
        if let Some(&frame) = within
            && trees.get(frame).is_some_and(|tree| !tree.is_empty())
        {
            next.push(start(frame, own));
        }
    }

    Snapshot {
        url,
        title,
        outline: lines
            .iter()
            // Text that did not fit any more leaves an empty line.
            .filter(|line| line.text != "text" || !line.says.is_empty())
            .map(Line::write)
            .collect(),
        elements,
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: SnapshotOptions = SnapshotOptions {
        interactive_only: false,
        max_chars: 10_000,
    };

    /// A node as the browser lists it. Its number stands for the element as well.
    fn node(id: i64, role: &str, name: &str, children: &[i64]) -> Value {
        let children: Vec<String> = children.iter().map(i64::to_string).collect();
        json!({
            "nodeId": id.to_string(), "ignored": role == "none", "backendDOMNodeId": id,
            "role": { "value": role }, "name": { "value": name }, "childIds": children,
        })
    }

    fn with(mut node: Value, properties: Value) -> Value {
        node["properties"] = properties
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, value)| json!({ "name": name, "value": { "value": value } }))
            .collect();
        node
    }

    fn holding(mut node: Value, value: &str) -> Value {
        node["value"] = json!({ "value": value });
        node
    }

    fn document(frame: &str, nodes: Vec<Value>) -> Document {
        Document {
            frame_id: frame.to_string(),
            loader_id: format!("{frame}-1"),
            nodes,
            ..Default::default()
        }
    }

    fn told(documents: &[Document], options: SnapshotOptions) -> Snapshot {
        outline(
            "http://a/".to_string(),
            documents,
            &mut ElementRefs::default(),
            options,
        )
    }

    #[test]
    fn a_page_is_told_the_way_it_is_read() {
        let page = document(
            "F",
            vec![
                node(1, "RootWebArea", "Shop", &[2, 5, 9, 12, 14]),
                with(
                    node(2, "heading", "Hello you", &[3, 4]),
                    json!({ "level": 2 }),
                ),
                node(3, "StaticText", "Hello ", &[]),
                node(4, "StaticText", "you", &[]),
                // Words in bold belong to the sentence they are in.
                node(5, "paragraph", "", &[6, 7]),
                node(6, "StaticText", "Take\n  it ", &[]),
                node(7, "strong", "", &[8]),
                node(8, "StaticText", "or \"leave\" it", &[]),
                node(9, "none", "", &[10]),
                with(
                    holding(node(10, "textbox", "Email", &[11]), "a@b.c"),
                    json!({ "required": true, "readonly": false, "invalid": "true" }),
                ),
                node(11, "StaticText", "a@b.c", &[]),
                node(12, "listitem", "", &[13]),
                node(13, "StaticText", "one", &[]),
                with(node(14, "checkbox", "", &[]), json!({ "checked": "mixed" })),
            ],
        );
        let said = told(&[page], ALL);
        assert_eq!(said.title, "Shop");
        assert_eq!(
            said.outline,
            r#"- heading "Hello you" [level=2]
- text: "Take it or \"leave\" it"
- textbox "Email" [ref=e1] [required] [invalid] value="a@b.c"
- listitem: "one"
- checkbox [ref=e2] [partly checked]
"#
        );
        assert_eq!(said.elements.len(), 2);
        assert_eq!(said.elements[0].value.as_deref(), Some("a@b.c"));
        assert_eq!(said.elements[0].states, ["required", "invalid"]);
        assert!(!said.truncated);
    }

    #[test]
    fn what_can_be_clicked_without_saying_so_is_found_once() {
        let mut page = document(
            "F",
            vec![
                node(1, "RootWebArea", "", &[2]),
                node(2, "none", "", &[3, 6]),
                node(3, "generic", "", &[4, 5]),
                node(4, "StaticText", "Open", &[]),
                node(5, "StaticText", "menu", &[]),
                node(6, "generic", "", &[7]),
                node(7, "button", "Buy", &[]),
            ],
        );
        // The wrapper of everything listens too, and so does the one around the button.
        page.clickable = HashSet::from([1, 2, 3, 6, 7]);
        let said = told(&[page], ALL);
        assert_eq!(
            said.outline,
            "- clickable \"Open menu\" [ref=e1]\n- button \"Buy\" [ref=e2]\n"
        );
    }

    #[test]
    fn frames_and_drop_down_lists_are_told_where_they_are() {
        let mut page = document(
            "F",
            vec![
                node(1, "RootWebArea", "", &[2, 3]),
                node(2, "Iframe", "pay", &[]),
                holding(node(3, "combobox", "Size", &[4]), "M"),
                node(4, "MenuListPopup", "", &[5]),
                with(node(5, "option", "M", &[]), json!({ "selected": true })),
            ],
        );
        page.frames.insert(2, 1);
        // Another process numbers its nodes the same way.
        let inner = document(
            "G",
            vec![
                node(1, "RootWebArea", "inner", &[2]),
                with(node(2, "link", "Go", &[]), json!({ "url": "http://b/go" })),
            ],
        );
        let said = told(&[page, inner], ALL);
        assert_eq!(
            said.outline,
            r#"- iframe "pay" [frame_id=G]
  - link "Go" [ref=e1]
- combobox "Size" [ref=e2] value="M"
  - option "M" [selected]
"#
        );
        assert_eq!(said.elements[0].frame_id.as_deref(), Some("G"));
        assert_eq!(said.elements[0].url.as_deref(), Some("http://b/go"));
        assert_eq!(said.elements[1].frame_id, None);
    }

    #[test]
    fn an_outline_is_cut_off_at_a_whole_line() {
        let page = || {
            let mut nodes = vec![node(1, "RootWebArea", "", &(2..60).collect::<Vec<_>>())];
            for id in 2..60 {
                nodes.push(if id % 2 == 0 {
                    node(id, "button", &format!("B{id}"), &[])
                } else {
                    node(id, "StaticText", "some words in between", &[])
                });
            }
            document("F", nodes)
        };
        for max_chars in 0..200 {
            let options = SnapshotOptions { max_chars, ..ALL };
            let said = told(&[page()], options);
            assert!(said.truncated);
            assert!(said.outline.chars().count() <= max_chars, "{max_chars}");
            assert!(said.outline.is_empty() || said.outline.ends_with('\n'));
            assert_eq!(said.outline.matches("[ref=").count(), said.elements.len());
        }
        let only = told(
            &[page()],
            SnapshotOptions {
                interactive_only: true,
                ..ALL
            },
        );
        assert_eq!(only.outline.lines().count(), 29);
        assert!(!only.truncated && !only.outline.contains("text"));
    }

    #[test]
    fn a_tree_that_goes_in_circles_comes_to_an_end() {
        let page = document(
            "F",
            vec![
                node(1, "RootWebArea", "", &[2]),
                node(2, "group", "again", &[1, 2]),
            ],
        );
        let options = SnapshotOptions {
            max_chars: 500,
            ..ALL
        };
        assert!(told(&[page], options).outline.len() < 600);
    }

    #[test]
    fn the_pointer_and_listeners_tell_what_can_be_clicked() {
        // HTML > DIV (hand) > SPAN (hand, inherited) and #text; P with a listener.
        let layout = json!({
            "strings": ["HTML", "DIV", "SPAN", "#text", "P", "auto", "pointer"],
            "documents": [{
                "nodes": {
                    "nodeName": [0, 1, 2, 3, 4], "parentIndex": [-1, 0, 1, 1, 0],
                    "backendNodeId": [10, 11, 12, 13, 14], "isClickable": { "index": [0, 3, 4] },
                },
                "layout": { "nodeIndex": [0, 1, 2, 3, 4], "styles": [[5], [6], [6], [6], [5]] },
            }],
        });
        assert_eq!(clickable_nodes(&layout), HashSet::from([11, 14]));
        assert!(clickable_nodes(&Value::Null).is_empty());
    }
}
