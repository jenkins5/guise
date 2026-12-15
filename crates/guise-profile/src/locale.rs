//! Language, locale and timezone values in the forms a browser expects them.
//!
//! A profile stores `accept_language` the way a server sees it (`en-US,en;q=0.9`). Chromium
//! is configured with the bare, ordered language list instead (`en-US,en`): it derives both
//! `navigator.languages` and the `Accept-Language` header, including the `q` weights, from
//! that list. Handing it a value that already carries weights yields a doubled
//! `en;q=0.9;q=0.9` header and a `navigator.languages` entry of `"en;q=0.9"`.

/// Extracts the language tags, most preferred first, from an `Accept-Language` header
/// value or a plain comma-separated list. Weights, blanks, `*` and repeats are dropped.
pub fn language_tags(value: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for part in value.split(',') {
        let tag = part.split(';').next().unwrap_or_default().trim();
        if tag.is_empty() || tag == "*" {
            continue;
        }
        if !tags.iter().any(|seen| seen.eq_ignore_ascii_case(tag)) {
            tags.push(tag.to_string());
        }
    }
    tags
}

/// The comma-separated language list Chromium takes for `--accept-lang` and for
/// `Emulation.setUserAgentOverride.acceptLanguage`.
pub fn language_list(value: &str) -> String {
    language_tags(value).join(",")
}

/// Formats language tags as the `Accept-Language` header Chromium sends for them: the first
/// tag unweighted, then `q=0.9`, `q=0.8`, ... down to a floor of `q=0.1`.
pub fn accept_language_header<S: AsRef<str>>(tags: &[S]) -> String {
    let mut header = String::new();
    for (i, tag) in tags.iter().enumerate() {
        if i == 0 {
            header.push_str(tag.as_ref());
            continue;
        }
        let tenths = 10usize.saturating_sub(i).max(1);
        header.push_str(&format!(",{};q=0.{tenths}", tag.as_ref()));
    }
    header
}

/// The language list a browser installed in `locale` typically has: the locale itself, its
/// bare language, and for non-English locales English as a fallback.
pub fn default_language_tags(locale: &str) -> Vec<String> {
    let language = primary_language(locale);
    let mut tags = vec![locale.to_string()];
    let mut add = |tag: &str| {
        if !tags.iter().any(|seen| seen.eq_ignore_ascii_case(tag)) {
            tags.push(tag.to_string());
        }
    };
    add(language);
    if !language.eq_ignore_ascii_case("en") {
        add("en-US");
        add("en");
    }
    tags
}

/// The language subtag of a locale (`en` for `en-US`).
pub fn primary_language(locale: &str) -> &str {
    locale.split('-').next().unwrap_or(locale)
}

/// Checks that `tag` has the shape of a BCP 47 language tag such as `en`, `en-US` or
/// `zh-Hant-TW`. It does not check that the language exists.
pub fn is_valid_language_tag(tag: &str) -> bool {
    let mut subtags = tag.split('-');
    let Some(language) = subtags.next() else {
        return false;
    };
    if !(2..=8).contains(&language.len()) || !language.chars().all(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    let mut count = 1;
    for subtag in subtags {
        count += 1;
        if !(1..=8).contains(&subtag.len()) || !subtag.chars().all(|c| c.is_ascii_alphanumeric()) {
            return false;
        }
    }
    count <= 6
}

/// Checks that `timezone` has the shape of an IANA zone name such as `Europe/Berlin`, `UTC`
/// or `America/Argentina/Buenos_Aires`. Whether the zone exists is decided by the browser.
pub fn is_plausible_timezone(timezone: &str) -> bool {
    if timezone.is_empty() || timezone.len() > 64 {
        return false;
    }
    let segments: Vec<&str> = timezone.split('/').collect();
    segments.len() <= 3
        && segments.iter().all(|segment| {
            segment
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
                && segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_weights_from_an_accept_language_header() {
        assert_eq!(language_tags("en-US,en;q=0.9"), ["en-US", "en"]);
        assert_eq!(
            language_tags(" ja-JP , ja;q=0.9, en-US;q=0.8,en;q=0.7 "),
            ["ja-JP", "ja", "en-US", "en"]
        );
        assert_eq!(language_tags("en-US,en"), ["en-US", "en"]);
        assert_eq!(language_tags("de,*;q=0.5,,DE"), ["de"]);
        assert!(language_tags("").is_empty());
        assert_eq!(language_list("fr-FR,fr;q=0.9,en;q=0.8"), "fr-FR,fr,en");
    }

    #[test]
    fn formats_the_header_the_way_chromium_does() {
        assert_eq!(accept_language_header(&["en-US", "en"]), "en-US,en;q=0.9");
        assert_eq!(
            accept_language_header(&["ja-JP", "ja", "en-US", "en"]),
            "ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7"
        );
        assert_eq!(accept_language_header(&["de"]), "de");
        let many: Vec<String> = (0..12).map(|i| format!("l{i}")).collect();
        assert!(accept_language_header(&many).ends_with("l9;q=0.1,l10;q=0.1,l11;q=0.1"));
    }

    #[test]
    fn default_languages_follow_the_locale() {
        assert_eq!(default_language_tags("en-US"), ["en-US", "en"]);
        assert_eq!(default_language_tags("en-GB"), ["en-GB", "en"]);
        assert_eq!(
            default_language_tags("ja-JP"),
            ["ja-JP", "ja", "en-US", "en"]
        );
        assert_eq!(default_language_tags("de"), ["de", "en-US", "en"]);
    }

    #[test]
    fn validates_language_tags_and_timezones_by_shape() {
        for ok in ["en", "en-US", "zh-Hant-TW", "es-419", "fil"] {
            assert!(is_valid_language_tag(ok), "{ok}");
        }
        for bad in ["", "!!!", "e", "en_US", "en-", "en;q=0.9", "1234"] {
            assert!(!is_valid_language_tag(bad), "{bad}");
        }
        for ok in [
            "UTC",
            "Europe/Berlin",
            "America/Argentina/Buenos_Aires",
            "Etc/GMT+5",
        ] {
            assert!(is_plausible_timezone(ok), "{ok}");
        }
        for bad in [
            "",
            "!!!",
            "Europe/",
            "/Berlin",
            "Europe Berlin",
            "+0800",
            "a/b/c/d",
        ] {
            assert!(!is_plausible_timezone(bad), "{bad}");
        }
    }
}
