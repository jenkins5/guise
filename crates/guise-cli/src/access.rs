//! Who may use the control API, and what it may reach on the host.
//!
//! A session is a browser running on this machine with this user's rights. Left
//! unchecked, whoever can reach the port could read local files through `file://`
//! pages, open any directory as a browser profile (the user's own Chrome profile
//! included), and create directories anywhere. The rules here close those doors:
//!
//! - requests carry a bearer token, or the server only listens on loopback;
//! - without a token, requests must be addressed to a loopback host name, which stops
//!   a web page from reaching the API through DNS rebinding;
//! - navigation is limited to web content unless local URLs are allowed;
//! - persistent profiles live under one configured root directory;
//! - of this machine's files, pages are given only those under a configured directory.

use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path, PathBuf};

/// Schemes a session may navigate to when local URLs are not allowed. Everything else
/// is refused rather than a list of known-bad schemes: besides `file:` and `chrome:`,
/// any scheme with a handler registered on the host would start that application.
/// `about:` is handled separately: Chromium rewrites most `about:` pages to `chrome://`
/// ones.
const WEB_SCHEMES: [&str; 5] = ["http", "https", "data", "blob", "javascript"];

/// Shortest token that does not draw a warning at startup.
pub const MIN_RECOMMENDED_TOKEN_LEN: usize = 16;

/// The access rules a server runs with. Built once at startup.
#[derive(Debug, Clone)]
pub struct AccessPolicy {
    api_token: Option<String>,
    /// Only answer requests addressed to a loopback host name.
    loopback_hosts_only: bool,
    /// Canonical directory that holds every persistent profile; `None` disables them.
    profile_root: Option<PathBuf>,
    /// Canonical directory whose files may be given to pages; `None` for no files.
    upload_root: Option<PathBuf>,
    allow_local_urls: bool,
}

/// What the operator asked for on the command line.
#[derive(Debug, Default)]
pub struct AccessOptions {
    pub api_token: Option<String>,
    pub allow_unauthenticated: bool,
    pub profile_root: Option<PathBuf>,
    pub upload_root: Option<PathBuf>,
    pub allow_local_urls: bool,
}

/// Why a request was turned away.
#[derive(Debug, PartialEq, Eq)]
pub enum Denied {
    /// No bearer token, or the wrong one.
    Unauthorized,
    /// Addressed to a host name this server does not answer to.
    HostNotAllowed(String),
}

/// Why a navigation URL was refused before reaching the browser.
#[derive(Debug, PartialEq, Eq)]
pub enum UrlRefusal {
    /// Not something Chromium would navigate to at all.
    Invalid,
    /// A scheme other than the web ones: local files, browser-internal pages, or a
    /// protocol that an application installed on the host would be launched for.
    NonWebScheme(String),
}

impl AccessPolicy {
    /// Checks the options against the address the server will listen on.
    ///
    /// Serving beyond loopback without a token is refused unless asked for explicitly,
    /// and the profile root is created and resolved here so that later checks compare
    /// real paths.
    pub fn new(bind: SocketAddr, options: AccessOptions) -> Result<Self, String> {
        let api_token = match options.api_token {
            Some(token) if token.trim().is_empty() => {
                return Err("the API token must not be empty".to_string());
            }
            Some(token) if !token.bytes().all(|b| b.is_ascii_graphic()) => {
                return Err(
                    "the API token must be printable ASCII without spaces, so that it can be \
                     sent in an Authorization header"
                        .to_string(),
                );
            }
            other => other,
        };

        let loopback = bind.ip().is_loopback();
        if api_token.is_none() && !loopback && !options.allow_unauthenticated {
            return Err(format!(
                "refusing to serve on {bind} without authentication: anyone who can reach \
                 that address could drive browsers on this machine. Set --api-token (or \
                 GUISE_API_TOKEN), bind to 127.0.0.1, or pass --allow-unauthenticated to \
                 accept the risk"
            ));
        }

        let profile_root = match options.profile_root {
            Some(root) => Some(prepare_profile_root(&root)?),
            None => None,
        };
        // Not made when it is missing: an empty directory is not what was meant.
        let upload_root = match options.upload_root {
            Some(root) => Some(
                root.canonicalize()
                    .and_then(|dir| std::fs::read_dir(&dir).map(|_| dir))
                    .map_err(|err| {
                        format!("upload root `{}` cannot be used: {err}", root.display())
                    })?,
            ),
            None => None,
        };

        Ok(Self {
            loopback_hosts_only: api_token.is_none() && loopback,
            api_token,
            profile_root,
            upload_root,
            allow_local_urls: options.allow_local_urls,
        })
    }

    pub fn requires_token(&self) -> bool {
        self.api_token.is_some()
    }

    pub fn token_len(&self) -> Option<usize> {
        self.api_token.as_ref().map(String::len)
    }

    pub fn profile_root(&self) -> Option<&Path> {
        self.profile_root.as_deref()
    }

    pub fn upload_root(&self) -> Option<&Path> {
        self.upload_root.as_deref()
    }

    /// Finds a file under the upload root that is to be given to a page.
    ///
    /// The name is a relative path, and the file it leads to has to be inside the root
    /// once symbolic links are followed.
    pub fn resolve_upload(&self, requested: &str) -> Result<PathBuf, String> {
        let Some(root) = &self.upload_root else {
            return Err(format!(
                "the session was handed no file `{requested}`: send it first with PUT \
                 /v1/sessions/{{id}}/files/{{name}} (the `file_put` tool), or start guise \
                 with --upload-root <DIR> to let pages be given files from a directory"
            ));
        };
        let path = Path::new(requested);
        if !is_relative_name(path) {
            return Err(format!(
                "`{requested}` must be a name or relative path inside the upload root (no \
                 absolute path, no `.` or `..`)"
            ));
        }
        match root.join(path).canonicalize() {
            Ok(file) if !file.starts_with(root) => {
                Err(format!("`{requested}` leads outside the upload root"))
            }
            Ok(file) if file.is_file() => Ok(file),
            Ok(_) => Err(format!("`{requested}` is not a file")),
            Err(err) => Err(format!(
                "the session was handed no file `{requested}`, and there is none in the \
                 upload root ({err})"
            )),
        }
    }

    pub fn allows_local_urls(&self) -> bool {
        self.allow_local_urls
    }

    /// Decides whether a request may use the API, from its `Authorization` and `Host`
    /// headers.
    pub fn authorize(&self, authorization: Option<&str>, host: Option<&str>) -> Result<(), Denied> {
        if let Some(expected) = &self.api_token {
            let presented = authorization.and_then(bearer_token);
            return match presented {
                Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => Ok(()),
                _ => Err(Denied::Unauthorized),
            };
        }

        // No token: the only protection is that the server listens on loopback. A web
        // page can still get a browser on this machine to send requests there by
        // pointing its own host name at 127.0.0.1, but it cannot change the Host header.
        if self.loopback_hosts_only
            && let Some(host) = host
            && !is_loopback_host(host)
        {
            return Err(Denied::HostNotAllowed(host.to_string()));
        }
        Ok(())
    }

    /// Checks a URL a client wants a session to navigate to.
    pub fn check_navigation_url(&self, url: &str) -> Result<(), UrlRefusal> {
        if self.allow_local_urls {
            return Ok(());
        }
        let url = normalize_url(url);
        let Some(scheme) = url_scheme(&url) else {
            return Err(UrlRefusal::Invalid);
        };
        if WEB_SCHEMES.contains(&scheme.as_str()) || is_about_blank(&url) {
            Ok(())
        } else {
            Err(UrlRefusal::NonWebScheme(scheme))
        }
    }

    /// Turns the `profile_dir` of a request into a directory under the profile root.
    ///
    /// The name must be a relative path that stays inside the root: no absolute path, no
    /// `..`, and no symbolic link that leads out of it.
    pub fn resolve_profile_dir(&self, requested: &Path) -> Result<PathBuf, String> {
        let Some(root) = &self.profile_root else {
            return Err(
                "persistent profiles are disabled: start the server with --profile-root <DIR> \
                 and pass a name inside it as profile_dir"
                    .to_string(),
            );
        };

        if !is_relative_name(requested) {
            return Err(format!(
                "profile_dir `{}` must be a name or relative path inside the profile root \
                 (no absolute path, no `.` or `..`)",
                requested.display()
            ));
        }

        let dir = root.join(requested);
        // The part of the path that exists already must still be inside the root once
        // symbolic links are followed. Whatever is missing is created as plain
        // directories below it.
        let mut existing = dir.as_path();
        while existing.symlink_metadata().is_err() {
            match existing.parent() {
                Some(parent) => existing = parent,
                None => break,
            }
        }
        let resolved = existing.canonicalize().map_err(|err| {
            format!(
                "profile_dir `{}` cannot be used: {err}",
                requested.display()
            )
        })?;
        if !resolved.starts_with(root) {
            return Err(format!(
                "profile_dir `{}` leads outside the profile root",
                requested.display()
            ));
        }
        Ok(dir)
    }
}

/// Whether a path names something below wherever it is joined to.
fn is_relative_name(path: &Path) -> bool {
    path.components().next().is_some()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn prepare_profile_root(root: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(root)
        .and_then(|()| root.canonicalize())
        .map_err(|err| format!("profile root `{}` cannot be used: {err}", root.display()))
}

/// Extracts the token from an `Authorization: Bearer <token>` header value.
fn bearer_token(header: &str) -> Option<&str> {
    let (scheme, token) = header.trim().split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// Compares two byte strings without stopping at the first difference, so the time
/// taken does not tell how much of a guessed token was right.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a
        .iter()
        .zip(b)
        .fold(0u8, |acc, (x, y)| acc | std::hint::black_box(x ^ y));
    std::hint::black_box(diff) == 0
}

/// Whether a `Host` header value names this machine's loopback interface.
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim();
    // `[::1]:8787`, `[::1]`
    let name = if let Some(rest) = host.strip_prefix('[') {
        match rest.split_once(']') {
            Some((address, _port)) => address,
            None => return false,
        }
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
            _ => host,
        }
    };
    let name = name.strip_suffix('.').unwrap_or(name);
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Prepares a URL the way Chromium's parser does before looking at it: tabs and line
/// breaks are dropped wherever they are, and surrounding spaces and control characters
/// are trimmed. Without this, `fi\tle:///etc/passwd` would slip past a scheme check.
fn normalize_url(url: &str) -> String {
    url.chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect::<String>()
        .trim_matches(|c: char| c <= ' ')
        .to_string()
}

/// The lower-cased scheme of a normalized URL, if it has a well-formed one.
fn url_scheme(url: &str) -> Option<String> {
    let (scheme, _) = url.split_once(':')?;
    let mut chars = scheme.chars();
    let well_formed = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    well_formed.then(|| scheme.to_ascii_lowercase())
}

/// `about:blank`, optionally with a query or fragment. Other `about:` URLs are aliases
/// of `chrome://` pages.
fn is_about_blank(url: &str) -> bool {
    const BLANK: &str = "about:blank";
    url.get(..BLANK.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(BLANK))
        && matches!(url[BLANK.len()..].chars().next(), None | Some('#' | '?'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn policy(bind: &str, options: AccessOptions) -> AccessPolicy {
        AccessPolicy::new(addr(bind), options).expect("valid options")
    }

    fn with_token(token: &str) -> AccessOptions {
        AccessOptions {
            api_token: Some(token.to_string()),
            ..Default::default()
        }
    }

    /// A fresh directory under the system temp dir, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "guise-access-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir.canonicalize().unwrap())
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn refuses_to_serve_beyond_loopback_without_a_token() {
        for bind in ["0.0.0.0:8787", "192.168.1.5:8787", "[::]:8787"] {
            let err = AccessPolicy::new(addr(bind), AccessOptions::default()).unwrap_err();
            assert!(err.contains("without authentication"), "{bind}: {err}");
        }
        // Loopback, a token, or an explicit opt-out are each enough.
        for bind in ["127.0.0.1:8787", "[::1]:8787"] {
            assert!(AccessPolicy::new(addr(bind), AccessOptions::default()).is_ok());
        }
        assert!(AccessPolicy::new(addr("0.0.0.0:8787"), with_token("s3cret-token")).is_ok());
        let opted_out = AccessOptions {
            allow_unauthenticated: true,
            ..Default::default()
        };
        assert!(AccessPolicy::new(addr("0.0.0.0:8787"), opted_out).is_ok());
    }

    #[test]
    fn rejects_tokens_that_cannot_be_sent_in_a_header() {
        for token in ["", "   ", "two words", "tab\there", "naïve-token"] {
            assert!(
                AccessPolicy::new(addr("127.0.0.1:1"), with_token(token)).is_err(),
                "{token:?}"
            );
        }
    }

    #[test]
    fn a_token_is_required_once_configured() {
        let policy = policy("0.0.0.0:8787", with_token("s3cret-token"));
        let host = Some("example.com");
        assert_eq!(policy.authorize(None, host), Err(Denied::Unauthorized));
        for wrong in [
            "Bearer",
            "Bearer ",
            "Bearer s3cret-toke",
            "Bearer s3cret-token2",
            "Bearer S3CRET-TOKEN",
            "Basic s3cret-token",
            "s3cret-token",
        ] {
            assert_eq!(
                policy.authorize(Some(wrong), host),
                Err(Denied::Unauthorized),
                "{wrong:?}"
            );
        }
        for right in [
            "Bearer s3cret-token",
            "bearer s3cret-token",
            " Bearer  s3cret-token ",
        ] {
            assert_eq!(policy.authorize(Some(right), host), Ok(()), "{right:?}");
        }
    }

    #[test]
    fn without_a_token_only_loopback_host_names_are_answered() {
        let policy = policy("127.0.0.1:8787", AccessOptions::default());
        for host in [
            "127.0.0.1:8787",
            "127.0.0.1",
            "localhost:8787",
            "LOCALHOST",
            "localhost.:8787",
            "[::1]:8787",
            "[::1]",
            "127.8.9.1:80",
        ] {
            assert_eq!(policy.authorize(None, Some(host)), Ok(()), "{host}");
        }
        for host in [
            "evil.example:8787",
            "evil.example",
            "127.0.0.1.evil.example",
            "localhost.evil.example:8787",
            "192.168.1.5:8787",
            "[::2]:8787",
            "[::1",
            "",
        ] {
            assert_eq!(
                policy.authorize(None, Some(host)),
                Err(Denied::HostNotAllowed(host.to_string())),
                "{host}"
            );
        }
        // A request without a Host header cannot come from a web page.
        assert_eq!(policy.authorize(None, None), Ok(()));
    }

    #[test]
    fn host_names_are_free_with_a_token_or_an_explicit_opt_out() {
        let tokened = policy("127.0.0.1:8787", with_token("s3cret-token"));
        assert_eq!(
            tokened.authorize(Some("Bearer s3cret-token"), Some("guise.internal")),
            Ok(())
        );
        let open = policy(
            "0.0.0.0:8787",
            AccessOptions {
                allow_unauthenticated: true,
                ..Default::default()
            },
        );
        assert_eq!(open.authorize(None, Some("guise.internal")), Ok(()));
    }

    #[test]
    fn web_urls_are_allowed() {
        let policy = policy("127.0.0.1:1", AccessOptions::default());
        for url in [
            "http://example.com/",
            "HTTPS://Example.com/a?b#c",
            "  https://example.com/  ",
            "about:blank",
            "ABOUT:BLANK#top",
            "about:blank?x=1",
            "data:text/html,<p>hi</p>",
            "blob:https://example.com/0f1e",
            "javascript:void(0)",
        ] {
            assert_eq!(policy.check_navigation_url(url), Ok(()), "{url}");
        }
    }

    #[test]
    fn urls_that_reach_the_host_are_refused() {
        let policy = policy("127.0.0.1:1", AccessOptions::default());
        let refused = |url: &str| match policy.check_navigation_url(url) {
            Err(UrlRefusal::NonWebScheme(scheme)) => scheme,
            other => panic!("{url:?} should be refused as local, got {other:?}"),
        };
        assert_eq!(refused("file:///etc/passwd"), "file");
        assert_eq!(refused("FILE:///etc/passwd"), "file");
        assert_eq!(refused("  file:///etc/passwd"), "file");
        assert_eq!(refused("\u{1}file:///etc/passwd"), "file");
        assert_eq!(refused("fi\tle:///etc/passwd"), "file");
        assert_eq!(refused("f\nile:\r///etc/passwd"), "file");
        assert_eq!(refused("file:\\\\etc\\passwd"), "file");
        assert_eq!(refused("view-source:file:///etc/passwd"), "view-source");
        assert_eq!(refused("chrome://version"), "chrome");
        assert_eq!(refused("chrome-untrusted://x"), "chrome-untrusted");
        assert_eq!(
            refused("devtools://devtools/bundled/inspector.html"),
            "devtools"
        );
        assert_eq!(
            refused("filesystem:http://a.test/temporary/x"),
            "filesystem"
        );
        // Handled by whatever application registered the scheme on the host.
        assert_eq!(refused("mailto:someone@example.com"), "mailto");
        assert_eq!(refused("some-app://open?file=/etc/passwd"), "some-app");
        // Chromium serves these as chrome:// pages.
        assert_eq!(refused("about:version"), "about");
        assert_eq!(refused("about:blankety"), "about");
        assert_eq!(refused("about://blank"), "about");
    }

    #[test]
    fn urls_without_a_scheme_are_invalid() {
        let policy = policy("127.0.0.1:1", AccessOptions::default());
        for url in [
            "",
            "   ",
            "example.com",
            "not a url",
            "/etc/passwd",
            "fi le:///x",
            "1http://x",
            ":x",
        ] {
            assert_eq!(
                policy.check_navigation_url(url),
                Err(UrlRefusal::Invalid),
                "{url:?}"
            );
        }
    }

    #[test]
    fn local_urls_can_be_allowed() {
        let policy = policy(
            "127.0.0.1:1",
            AccessOptions {
                allow_local_urls: true,
                ..Default::default()
            },
        );
        for url in ["file:///etc/hosts", "chrome://gpu", "not a url"] {
            assert_eq!(policy.check_navigation_url(url), Ok(()), "{url}");
        }
    }

    #[test]
    fn persistent_profiles_need_a_root() {
        let policy = policy("127.0.0.1:1", AccessOptions::default());
        let err = policy
            .resolve_profile_dir(Path::new("account-1"))
            .unwrap_err();
        assert!(err.contains("--profile-root"), "{err}");
    }

    #[test]
    fn profile_dirs_resolve_inside_the_root() {
        let root = TempDir::new("inside");
        let policy = policy(
            "127.0.0.1:1",
            AccessOptions {
                profile_root: Some(root.0.join("profiles")),
                ..Default::default()
            },
        );
        let profiles = root.0.join("profiles");
        assert!(profiles.is_dir(), "the root is created at startup");
        assert_eq!(policy.profile_root(), Some(profiles.as_path()));

        assert_eq!(
            policy.resolve_profile_dir(Path::new("account-1")).unwrap(),
            profiles.join("account-1")
        );
        assert_eq!(
            policy
                .resolve_profile_dir(Path::new("team-a/account-1"))
                .unwrap(),
            profiles.join("team-a/account-1")
        );
    }

    #[test]
    fn profile_dirs_cannot_leave_the_root() {
        let root = TempDir::new("escape");
        let policy = policy(
            "127.0.0.1:1",
            AccessOptions {
                profile_root: Some(root.0.join("profiles")),
                ..Default::default()
            },
        );
        for name in [
            "",
            "/etc",
            "/tmp/elsewhere",
            "..",
            "../outside",
            "a/../../outside",
            "a/..",
            ".",
            "./a",
        ] {
            assert!(
                policy.resolve_profile_dir(Path::new(name)).is_err(),
                "{name:?} should be refused"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_the_root_is_refused() {
        let root = TempDir::new("symlink");
        let outside = root.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let policy = policy(
            "127.0.0.1:1",
            AccessOptions {
                profile_root: Some(root.0.join("profiles")),
                ..Default::default()
            },
        );
        let profiles = root.0.join("profiles");
        std::os::unix::fs::symlink(&outside, profiles.join("link")).unwrap();
        std::os::unix::fs::symlink(profiles.join("nowhere-yet"), profiles.join("inner")).unwrap();
        std::os::unix::fs::symlink("/nonexistent-guise-target", profiles.join("dangling")).unwrap();

        for name in ["link", "link/account-1", "dangling", "dangling/x"] {
            let err = policy.resolve_profile_dir(Path::new(name)).unwrap_err();
            assert!(
                err.contains("outside the profile root") || err.contains("cannot be used"),
                "{name}: {err}"
            );
        }
        // A link that stays inside the root is fine once its target exists.
        std::fs::create_dir_all(profiles.join("nowhere-yet")).unwrap();
        assert!(
            policy
                .resolve_profile_dir(Path::new("inner/account-1"))
                .is_ok()
        );
    }

    #[test]
    fn only_files_under_the_upload_root_are_given_out() {
        let root = TempDir::new("uploads");
        let shared = root.0.join("shared");
        let options = || AccessOptions {
            upload_root: Some(shared.clone()),
            ..Default::default()
        };
        // One that is not there is a mistake, not a directory to make.
        let missing = AccessPolicy::new(addr("127.0.0.1:1"), options()).unwrap_err();
        assert!(missing.contains("cannot be used"), "{missing}");
        assert!(!shared.exists());

        std::fs::create_dir_all(shared.join("cv")).unwrap();
        std::fs::write(shared.join("cv/me.pdf"), "x").unwrap();
        std::fs::write(root.0.join("secret"), "x").unwrap();
        let policy = policy("127.0.0.1:1", options());
        assert_eq!(
            policy.resolve_upload("cv/me.pdf").unwrap(),
            shared.join("cv/me.pdf")
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.0.join("secret"), shared.join("link")).unwrap();
        for (name, why) in [
            ("../secret", "inside the upload root"),
            ("cv/../../secret", "inside the upload root"),
            ("", "inside the upload root"),
            ("cv", "is not a file"),
            ("nowhere", "there is none"),
            #[cfg(unix)]
            ("link", "outside the upload root"),
        ] {
            let refused = policy.resolve_upload(name).unwrap_err();
            assert!(refused.contains(why), "{name}: {refused}");
        }
        let absolute = root.0.join("secret");
        assert!(policy.resolve_upload(absolute.to_str().unwrap()).is_err());

        let none = super::AccessPolicy::new(addr("127.0.0.1:1"), AccessOptions::default());
        assert!(
            none.unwrap()
                .resolve_upload("secret")
                .unwrap_err()
                .contains("--upload-root")
        );
    }

    #[test]
    fn constant_time_eq_compares_whole_strings() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq(b"", b""));
    }
}
