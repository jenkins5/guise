//! What a page says, to be read from beginning to end.
//!
//! A [snapshot](crate::snapshot) is for finding what to act on. This is the text itself,
//! with as much of its form as Markdown can carry, or the document as HTML.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::CdpError;
use crate::session::TargetSession;

/// Writes a document down; see the file for how.
const SCRIPT: &str = include_str!("content.js");

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContentFormat {
    /// Headings, links, lists, tables and code as Markdown.
    #[default]
    Markdown,
    /// The words alone.
    Text,
    /// The document as it is now, scripts and styles included.
    Html,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContentOptions {
    pub format: ContentFormat,
    /// Only the element this CSS selector finds: the first visible match, or the first
    /// when none is visible.
    pub selector: Option<String>,
    /// The frame to read, instead of the page's own document.
    pub frame: Option<String>,
    /// Leave out what is around the page's subject, such as menus and the footer.
    pub main_only: bool,
    /// How many characters to skip.
    pub offset: usize,
    /// How many characters to return at most.
    pub max_chars: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PageContent {
    pub url: String,
    pub title: String,
    /// What the document was sent as: `text/html` for a page.
    pub content_type: String,
    pub content: String,
    /// How long the content is as a whole.
    pub total_chars: usize,
    /// Where to go on reading. Absent once there is nothing left.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

impl TargetSession {
    /// Reads the page, or one of its frames. Frames within what is read are named but not
    /// read. The page cannot tell that it was read.
    pub async fn content(&self, options: &ContentOptions) -> Result<PageContent, CdpError> {
        let args = json!({
            "format": options.format,
            "selector": options.selector,
            "mainOnly": options.main_only,
        });
        let answer = self
            .eval_in_frame(options.frame.as_deref(), &format!("{SCRIPT}({args})"))
            .await?;
        let selector = || options.selector.clone().unwrap_or_default();
        match answer["not"].as_str() {
            Some("selector") => return Err(CdpError::InvalidSelector(selector())),
            Some(_) => return Err(CdpError::NoMatch(selector())),
            None => {}
        }
        let text = |name: &str| answer[name].as_str().map(str::to_string);
        let content = answer
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| CdpError::UnexpectedResponse("no content from the page".to_string()))?;
        let part = part(content, options.offset, options.max_chars);
        Ok(PageContent {
            url: text("url").unwrap_or_default(),
            title: text("title").unwrap_or_default(),
            content_type: text("content_type").unwrap_or_default(),
            content: part.text.to_string(),
            total_chars: part.total,
            next_offset: part.next,
        })
    }
}

struct Part<'a> {
    text: &'a str,
    total: usize,
    next: Option<usize>,
}

/// `most` characters of `whole`, after the first `skip`.
fn part(whole: &str, skip: usize, most: Option<usize>) -> Part<'_> {
    let total = whole.chars().count();
    let from = skip.min(total);
    let to = most.map_or(total, |most| from.saturating_add(most).min(total));
    let byte = |at: usize| {
        whole
            .char_indices()
            .nth(at)
            .map_or(whole.len(), |(byte, _)| byte)
    };
    Part {
        text: &whole[byte(from)..byte(to)],
        total,
        next: (to < total).then_some(to),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_is_read_in_parts_of_whole_characters() {
        let whole = "añ中😀z";
        let read = |skip, most| {
            let part = part(whole, skip, most);
            assert_eq!(part.total, 5);
            (part.text, part.next)
        };
        assert_eq!(read(0, None), (whole, None));
        assert_eq!(read(0, Some(2)), ("añ", Some(2)));
        assert_eq!(read(2, Some(2)), ("中😀", Some(4)));
        assert_eq!(read(4, Some(2)), ("z", None));
        assert_eq!(read(0, Some(5)), (whole, None));
        assert_eq!(read(5, Some(2)), ("", None));
        assert_eq!(read(usize::MAX, Some(usize::MAX)), ("", None));
    }
}
