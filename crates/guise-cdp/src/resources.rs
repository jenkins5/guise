//! The kinds of requests a session can be told not to make.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// What a request is for, as the browser classifies it where requests can be refused.
///
/// That is coarser than what its developer tools show: a `fetch()` and a subtitle track
/// have no kind of their own there, and what is listed here is what was seen to arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResourceType {
    /// Pictures in the page and in its stylesheets.
    Image,
    /// Audio and video, and the subtitle tracks that go with them.
    Media,
    Font,
    Stylesheet,
    /// Scripts a page fetches, modules and what a worker imports included. A script
    /// written into the page is no request.
    Script,
    /// What scripts ask for themselves: `fetch()`, `XMLHttpRequest` and `EventSource`,
    /// from the page and from its workers.
    Xhr,
    /// `navigator.sendBeacon()`.
    Ping,
    /// The rest: favicons, web app manifests, the scripts workers are started from and
    /// pages fetched ahead of a visit (`<link rel="prefetch">`).
    Other,
}

impl ResourceType {
    pub const ALL: [Self; 8] = [
        Self::Image,
        Self::Media,
        Self::Font,
        Self::Stylesheet,
        Self::Script,
        Self::Xhr,
        Self::Ping,
        Self::Other,
    ];

    /// The name in requests and on the command line.
    pub fn name(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Media => "media",
            Self::Font => "font",
            Self::Stylesheet => "stylesheet",
            Self::Script => "script",
            Self::Xhr => "xhr",
            Self::Ping => "ping",
            Self::Other => "other",
        }
    }

    /// The names the DevTools protocol gives such requests when it holds them back
    /// (`Fetch.requestPaused`).
    pub(crate) fn cdp_names(self) -> &'static [&'static str] {
        match self {
            Self::Image => &["Image"],
            Self::Media => &["Media"],
            Self::Font => &["Font"],
            Self::Stylesheet => &["Stylesheet"],
            Self::Script => &["Script"],
            Self::Xhr => &["XHR"],
            Self::Ping => &["Ping"],
            // `Fetch` is not `fetch()` here, which arrives as `XHR`, but a prefetch.
            Self::Other => &["Other", "Fetch"],
        }
    }

    pub(crate) fn from_cdp_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.cdp_names().contains(&name))
    }
}

impl fmt::Display for ResourceType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for ResourceType {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.name() == name)
            .ok_or_else(|| {
                let known: Vec<&str> = Self::ALL.iter().map(|kind| kind.name()).collect();
                format!(
                    "unknown resource type `{name}` (expected one of {})",
                    known.join(", ")
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_type_has_one_name_and_its_own_protocol_names() {
        for kind in ResourceType::ALL {
            assert_eq!(kind.name().parse::<ResourceType>(), Ok(kind));
            assert!(!kind.cdp_names().is_empty());
            for name in kind.cdp_names() {
                assert_eq!(ResourceType::from_cdp_name(name), Some(kind));
            }
            // The name in a request body is the name on the command line.
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{}\"", kind.name()));
            assert_eq!(serde_json::from_str::<ResourceType>(&json).unwrap(), kind);
        }
    }

    #[test]
    fn documents_and_unknown_types_cannot_be_named() {
        // A session that loads no documents loads nothing at all.
        // Nor is there a kind for `fetch()` alone: the browser files it under `xhr`.
        for name in ["document", "Image", "images", "fetch", ""] {
            let err = name.parse::<ResourceType>().unwrap_err();
            assert!(err.contains("expected one of image, media"), "{err}");
        }
        assert_eq!(ResourceType::from_cdp_name("Document"), None);
    }
}
