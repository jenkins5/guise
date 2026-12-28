use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use guise_cdp::{
    CdpError, DialogLog, DialogPolicy, DownloadDir, DownloadPolicy, OverrideScope, PageInfo,
    PageReport, PageRules, ResourceType, StealthCdpClient, TargetSession, override_commands,
};
use guise_profile::locale::{browser_speaks, is_plausible_timezone, locale_for_country};
use guise_profile::{
    CoherenceSeverity, FingerprintProfile, GenerateOptions, Platform, ProfileGenerator,
    to_context_override, validate_coherence,
};
use guise_proxy::{
    ExitLocation, ExitLocator, LocalProxyBridge, ProxyPolicy, TlsTrust, UpstreamProxy,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify, OnceCell, OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::Instant;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::error::PoolError;
use crate::files::SessionFiles;
use crate::launcher::{
    BrowserInstance, BrowserKind, LaunchConfig, detect_browser_version,
    resolve_browser_binary_off_thread,
};

/// How long a page that was told to close is given to be gone.
const PAGE_CLOSE_WAIT: Duration = Duration::from_secs(5);

/// Controls how sessions map onto underlying Chromium OS processes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationMode {
    /// One dedicated Chromium process per session (default for Phase 1 `fingerprint-chromium`,
    /// guaranteeing distinct process-level Canvas/Audio/Font/WebGL fingerprints).
    #[default]
    Dedicated,
    /// Multiplexes up to `max_contexts_per_browser` isolated `BrowserContext`s inside each
    /// Chromium process for lower RAM usage (cookies/storage/proxy/UA/viewport/timezone are
    /// isolated per context; process-level Canvas/Audio/Font/GPU share the worker's seed).
    Shared,
}

/// Configuration for the multi-process, multi-context Chromium pool.
#[derive(Debug, Clone)]
pub struct PoolConfig {
    pub executable_path: Option<PathBuf>,
    pub allow_stock_chromium: bool,
    pub isolation_mode: IsolationMode,
    /// Maximum number of concurrent Chromium OS process trees.
    pub max_browsers: usize,
    /// Maximum isolated `BrowserContext` sessions hosted inside a single Chromium process
    /// (effective when `isolation_mode == IsolationMode::Shared`).
    pub max_contexts_per_browser: usize,
    /// Recycle an idle browser worker once it exceeds this age.
    pub max_browser_age: Duration,
    /// How long `acquire` waits for capacity before failing with `PoolError::Capacity`.
    /// Zero means fail immediately when the pool is full.
    pub acquire_timeout: Duration,
    pub headless: bool,
    pub low_memory_mode: bool,
    pub no_sandbox: bool,
    pub default_proxy_policy: ProxyPolicy,
    /// The kinds of requests refused in sessions that do not say themselves.
    pub default_blocked_resources: Vec<ResourceType>,
    /// How many bytes the files a session was handed may take on disk together, and its
    /// downloads as many again.
    pub max_session_file_bytes: u64,
    /// Where to ask for the place a session's traffic leaves, so that generated profiles
    /// get its time zone and language. `None` asks nobody: profiles get the defaults.
    pub exit_locator: Option<Arc<ExitLocator>>,
    /// Whose word is taken for the certificate of an `https://` proxy: the public
    /// authorities, and any that were added to them.
    pub proxy_trust: TlsTrust,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            executable_path: None,
            allow_stock_chromium: false,
            isolation_mode: IsolationMode::Dedicated,
            max_browsers: 4,
            max_contexts_per_browser: 16,
            max_browser_age: Duration::from_secs(30 * 60),
            acquire_timeout: Duration::from_secs(30),
            headless: true,
            low_memory_mode: true,
            no_sandbox: false,
            default_proxy_policy: ProxyPolicy::default(),
            default_blocked_resources: Vec::new(),
            max_session_file_bytes: 1024 * 1024 * 1024,
            exit_locator: None,
            proxy_trust: TlsTrust::public(),
        }
    }
}

/// Request parameters for acquiring an isolated stealth browser session.
#[derive(Debug, Clone, Default)]
pub struct SessionRequest {
    /// Explicit profile; generated automatically if `None`.
    pub profile: Option<FingerprintProfile>,
    /// Generation options used when `profile` is `None`.
    pub generate_options: GenerateOptions,
    /// Per-context upstream proxy (direct, HTTP with auth, or SOCKS5 with auth).
    pub upstream_proxy: Option<UpstreamProxy>,
    /// Optional per-session domain blocking / timeout policy.
    pub proxy_policy: Option<ProxyPolicy>,
    /// Optional persistent `--user-data-dir` for long-lived cookie/storage retention.
    ///
    /// When set, the session gets a Chromium process of its own and runs in that browser's
    /// default context, so cookies and site storage are written to the directory and are
    /// there again the next time it is used. The directory is created if missing, is never
    /// deleted, and can back only one session at a time (`PoolError::ProfileDirInUse`).
    pub profile_dir: Option<PathBuf>,
    /// What to answer when the page opens a dialog (`alert`, `confirm`, `prompt`). The
    /// default presses OK.
    pub dialog_policy: DialogPolicy,
    /// Whether files the session's pages download are kept, until the session is closed.
    pub downloads: DownloadPolicy,
    /// The kinds of requests the session's pages are not to make (images, fonts, media,
    /// ...), to save memory and traffic. `None` takes the pool's default; an empty list
    /// blocks nothing.
    pub blocked_resources: Option<Vec<ResourceType>>,
}

/// A session request once its profile is settled: what is left to set up.
struct SessionSetup {
    profile: FingerprintProfile,
    exit: Option<ExitLocation>,
    upstream_proxy: Option<UpstreamProxy>,
    proxy_policy: Option<ProxyPolicy>,
    profile_dir: Option<PathBuf>,
    downloads: DownloadPolicy,
    page_rules: PageRules,
}

#[derive(Debug, Clone, Serialize)]
pub struct PoolStats {
    pub isolation_mode: IsolationMode,
    pub active_browsers: usize,
    pub spawning_browsers: usize,
    pub active_contexts: usize,
    /// Requests currently queued for a free session slot.
    pub waiting_requests: usize,
    pub max_browsers: usize,
    pub max_contexts_per_browser: usize,
    pub max_concurrency: usize,
    pub total_sessions_created: u64,
}

/// Profile directories that currently back a browser, shared with the leases on them.
type ProfileDirSet = Arc<std::sync::Mutex<HashSet<PathBuf>>>;

/// Exclusive claim on a persistent profile directory. Chromium allows one browser process
/// per directory, so the claim is held from before the launch until that process is gone.
struct ProfileDirLease {
    dirs: ProfileDirSet,
    path: PathBuf,
}

impl ProfileDirLease {
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ProfileDirLease {
    fn drop(&mut self) {
        self.dirs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.path);
    }
}

/// Whether a path is spelled the way Windows spells the ones it has no other spelling
/// for: `\\?\…`. Never so on other systems.
fn is_verbatim(path: &Path) -> bool {
    matches!(path.components().next(), Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim())
}

struct ManagedBrowser {
    id: Uuid,
    platform: Platform,
    dedicated: bool,
    // Declared before `dir_lease`: if this is ever dropped without `shutdown`, the browser
    // is killed before its profile directory is offered to someone else.
    instance: BrowserInstance,
    dir_lease: Option<ProfileDirLease>,
    active_contexts: usize,
    /// Takes no further sessions and goes when the ones it has are closed: the session
    /// it was started for could not be set up in it (see
    /// [`BrowserPool::retire_when_idle`]).
    retiring: bool,
}

impl ManagedBrowser {
    /// Stops the browser, and only then gives up its profile directory.
    async fn shutdown(self) {
        let Self {
            instance,
            dir_lease,
            ..
        } = self;
        instance.shutdown().await;
        drop(dir_lease);
    }
}

struct PoolState {
    browsers: HashMap<Uuid, ManagedBrowser>,
    /// Tracks in-flight Chromium spawns so concurrent cold starts never overshoot `max_browsers`.
    spawning_browsers: usize,
    /// Claimed OS of each shared worker being launched right now. A request that could use
    /// one of them waits for it instead of launching a browser of its own.
    spawning_shared: Vec<Platform>,
    /// Set by `shutdown`; no browser may be registered afterwards.
    closed: bool,
}

struct PoolInner {
    config: PoolConfig,
    state: Mutex<PoolState>,
    concurrency_sem: Arc<Semaphore>,
    /// Signalled whenever capacity may have changed: a worker was registered or removed,
    /// a context slot was released, or a launch finished.
    changed: Notify,
    /// Turns `true` when the pool is shut down. A browser that is just being started is
    /// given up at that point.
    stopping: watch::Sender<bool>,
    waiting_requests: AtomicUsize,
    total_sessions_created: AtomicU64,
    profile_dirs: ProfileDirSet,
    /// Full version of the configured browser binary, looked up once on first use.
    browser_version: OnceCell<Option<String>>,
}

/// A browser worker chosen for a new session, with one context slot already counted on it.
struct PickedBrowser {
    id: Uuid,
    cdp: StealthCdpClient,
    kind: BrowserKind,
    worker_seed: u32,
    persistent: bool,
    /// Started just now, for the session that asked: as that session's, in its language
    /// and time zone.
    fresh: bool,
}

enum Placement {
    Reuse(PickedBrowser),
    Spawn,
    Wait,
}

/// Counts a request as queued for as long as it is alive, including when it is cancelled.
struct WaitingGuard<'a>(&'a AtomicUsize);

impl<'a> WaitingGuard<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for WaitingGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// High-concurrency Chromium browser pool supporting both dedicated per-identity processes
/// and shared multi-context workers.
#[derive(Clone)]
pub struct BrowserPool {
    inner: Arc<PoolInner>,
}

impl BrowserPool {
    pub fn new(config: PoolConfig) -> Self {
        let max_browsers = config.max_browsers.max(1);
        let max_contexts = match config.isolation_mode {
            IsolationMode::Dedicated => 1,
            IsolationMode::Shared => config.max_contexts_per_browser.max(1),
        };
        let max_concurrency = max_browsers.saturating_mul(max_contexts);

        let normalized = PoolConfig {
            max_browsers,
            max_contexts_per_browser: max_contexts,
            ..config
        };

        Self {
            inner: Arc::new(PoolInner {
                config: normalized,
                state: Mutex::new(PoolState {
                    browsers: HashMap::new(),
                    spawning_browsers: 0,
                    spawning_shared: Vec::new(),
                    closed: false,
                }),
                concurrency_sem: Arc::new(Semaphore::new(max_concurrency)),
                changed: Notify::new(),
                stopping: watch::Sender::new(false),
                waiting_requests: AtomicUsize::new(0),
                total_sessions_created: AtomicU64::new(0),
                profile_dirs: ProfileDirSet::default(),
                browser_version: OnceCell::new(),
            }),
        }
    }

    pub async fn stats(&self) -> PoolStats {
        let mut stale = Vec::new();
        let stats = {
            let mut state = self.inner.state.lock().await;
            self.prune_locked(&mut state, &mut stale);
            PoolStats {
                isolation_mode: self.inner.config.isolation_mode,
                active_browsers: state.browsers.len(),
                spawning_browsers: state.spawning_browsers,
                active_contexts: state.browsers.values().map(|b| b.active_contexts).sum(),
                waiting_requests: self.inner.waiting_requests.load(Ordering::Relaxed),
                max_browsers: self.inner.config.max_browsers,
                max_contexts_per_browser: self.inner.config.max_contexts_per_browser,
                max_concurrency: self.inner.config.max_browsers
                    * self.inner.config.max_contexts_per_browser,
                total_sessions_created: self.inner.total_sessions_created.load(Ordering::Relaxed),
            }
        };
        self.retire(stale).await;
        stats
    }

    /// Acquires an isolated stealth session (`BrowserContext` + `TargetSession` + optional `LocalProxyBridge`).
    ///
    /// Waits up to `PoolConfig::acquire_timeout` for capacity, then fails with
    /// `PoolError::Capacity`. Dropping the returned future is safe at any point: a session
    /// that is already being set up is finished in the background and then torn down, so
    /// no browser process or pool slot is leaked.
    pub async fn acquire(&self, req: SessionRequest) -> Result<SessionHandle, PoolError> {
        let SessionRequest {
            profile,
            generate_options,
            upstream_proxy,
            proxy_policy,
            profile_dir,
            dialog_policy,
            downloads,
            blocked_resources,
        } = req;

        let claimed_explicitly = profile.is_some();
        let mut exit = None;
        let profile = match profile {
            Some(profile) => profile,
            None => {
                let mut options = generate_options;
                options
                    .validate()
                    .map_err(PoolError::InvalidGenerateOptions)?;
                self.complete_generate_options(&mut options).await;
                exit = self
                    .follow_exit(&mut options, upstream_proxy.as_ref())
                    .await?;
                ProfileGenerator::generate(options)
            }
        };

        let issues = validate_coherence(&profile, Platform::current_host());
        let errors: Vec<_> = issues
            .iter()
            .filter(|i| i.severity == CoherenceSeverity::Error)
            .cloned()
            .collect();
        if !errors.is_empty() {
            return Err(PoolError::IncoherentProfile(errors));
        }
        for warning in issues
            .iter()
            .filter(|i| i.severity == CoherenceSeverity::Warning)
        {
            warn!(
                code = warning.code,
                "profile coherence warning: {}", warning.message
            );
        }

        if claimed_explicitly
            && let Some(running) = self.browser_version().await
            && let Some((major, _)) = guise_profile::parse_chromium_version(&running)
            && major != profile.chromium_major
        {
            warn!(
                claimed = profile.chromium_major,
                running = %running,
                "profile claims a different Chromium version than the browser that runs it"
            );
        }

        let deadline = Instant::now() + self.inner.config.acquire_timeout;
        let permit = self.wait_for_permit(deadline).await?;

        // Everything past this point owns OS resources (a browser process, a context, a
        // proxy listener). It runs as its own task so that a caller that goes away, such as
        // an HTTP client disconnecting, cannot abandon it half-way.
        let pool = self.clone();
        let setup = tokio::spawn(async move {
            // Each kind once, in the order given.
            let mut blocked = Vec::new();
            for kind in blocked_resources
                .unwrap_or_else(|| pool.inner.config.default_blocked_resources.clone())
            {
                if !blocked.contains(&kind) {
                    blocked.push(kind);
                }
            }
            let session = SessionSetup {
                profile,
                exit,
                upstream_proxy,
                proxy_policy,
                profile_dir,
                downloads,
                page_rules: PageRules {
                    dialogs: dialog_policy,
                    blocked_resources: blocked,
                    // Known once there is a directory for them.
                    downloads: None,
                    // Known once the browser is: what it cannot be told at launch.
                    setup: Vec::new(),
                },
            };
            let files = SessionFiles::new(pool.inner.config.max_session_file_bytes);
            let opened = pool.open_session(session, files.clone(), deadline).await;
            match opened {
                Ok(mut handle) => {
                    handle.permit = Some(permit);
                    Ok(handle)
                }
                Err(err) => {
                    files.discard().await;
                    // Last, as when a session is closed: this is what `settled` waits for.
                    drop(permit);
                    Err(err)
                }
            }
        });
        match setup.await {
            Ok(result) => result,
            Err(err) => Err(PoolError::SetupAborted(err.to_string())),
        }
    }

    /// Full version (`148.0.7778.215`) of the browser this pool launches, if it can be
    /// determined. The binary is asked once; the answer is kept for the pool's lifetime.
    pub async fn browser_version(&self) -> Option<String> {
        self.inner
            .browser_version
            .get_or_init(|| async {
                // An unusable path is reported when a browser is launched; here it only
                // means there is no version to read.
                let explicit = self.inner.config.executable_path.clone();
                let path = resolve_browser_binary_off_thread(explicit).await.ok()?.path;
                let version = detect_browser_version(&path).await;
                match &version {
                    Some(version) => info!(%version, "detected browser version"),
                    None => warn!(
                        path = %path.display(),
                        "could not read the browser version; profiles will claim the default one"
                    ),
                }
                version
            })
            .await
            .clone()
    }

    /// Fills in what a caller left open with facts about this pool's browser, so that a
    /// generated profile claims the version of the engine that will actually run it.
    pub async fn complete_generate_options(&self, options: &mut GenerateOptions) {
        if options.chromium_version.is_none() {
            options.chromium_version = self.browser_version().await;
        }
    }

    /// Gives a profile that is about to be generated the time zone and language of the
    /// place its session's traffic leaves, where the request did not name its own.
    ///
    /// Asks the pool's lookup service along the session's route, and returns what it
    /// said. Nothing is asked when no service is configured or nothing is left open. A
    /// request that names its languages (`accept_language`) has chosen them: its locale
    /// is left alone too.
    async fn follow_exit(
        &self,
        options: &mut GenerateOptions,
        upstream: Option<&UpstreamProxy>,
    ) -> Result<Option<ExitLocation>, PoolError> {
        let Some(locator) = &self.inner.config.exit_locator else {
            return Ok(None);
        };
        let wants_timezone = options.timezone.is_none();
        let wants_locale = options.locale.is_none() && options.accept_language.is_none();
        if !wants_timezone && !wants_locale {
            return Ok(None);
        }
        let exit = locator
            .locate(upstream.unwrap_or(&UpstreamProxy::Direct))
            .await?;
        let unknown = |missing, option| PoolError::ExitUnknown {
            service: locator.service().to_string(),
            missing,
            option,
        };
        if wants_timezone {
            // A name the browser cannot be given is as good as none.
            let timezone = exit
                .timezone
                .as_deref()
                .filter(|timezone| is_plausible_timezone(timezone))
                .ok_or_else(|| unknown("time zone", "timezone"))?;
            options.timezone = Some(timezone.to_string());
        }
        if wants_locale {
            let country = exit
                .country
                .as_deref()
                .ok_or_else(|| unknown("country", "locale"))?;
            // Where no one language is the usual one, English is the common fallback.
            let locale = locale_for_country(country).unwrap_or("en-US");
            options.locale = Some(locale.to_string());
        }
        info!(
            ip = exit.ip.as_deref().unwrap_or("unknown"),
            country = exit.country.as_deref().unwrap_or("unknown"),
            timezone = options.timezone.as_deref().unwrap_or_default(),
            locale = options.locale.as_deref().unwrap_or_default(),
            "profile follows where the session's traffic leaves"
        );
        Ok(Some(exit))
    }

    async fn wait_for_permit(&self, deadline: Instant) -> Result<OwnedSemaphorePermit, PoolError> {
        let _waiting = WaitingGuard::new(&self.inner.waiting_requests);
        let acquire = Arc::clone(&self.inner.concurrency_sem).acquire_owned();
        match tokio::time::timeout_at(deadline, acquire).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) => Err(PoolError::PoolClosed),
            Err(_) => Err(self.capacity_timeout()),
        }
    }

    fn capacity_timeout(&self) -> PoolError {
        PoolError::Capacity(format!(
            "no free session slot within {:?} (max_browsers={}, max_contexts_per_browser={})",
            self.inner.config.acquire_timeout,
            self.inner.config.max_browsers,
            self.inner.config.max_contexts_per_browser
        ))
    }

    async fn open_session(
        &self,
        session: SessionSetup,
        files: SessionFiles,
        deadline: Instant,
    ) -> Result<SessionHandle, PoolError> {
        let SessionSetup {
            profile,
            exit,
            upstream_proxy,
            proxy_policy,
            profile_dir,
            downloads,
            mut page_rules,
        } = session;
        let blocked_resources = page_rules.blocked_resources.clone();
        // Claimed first, before anything is started, so a second session on the same
        // directory is refused instead of launching a browser that cannot open it.
        let dir_lease = match &profile_dir {
            Some(dir) => Some(self.lease_profile_dir(dir)?),
            None => None,
        };
        let persistent = dir_lease.is_some();
        if downloads == DownloadPolicy::Save {
            page_rules.downloads = Some(DownloadDir {
                path: files.downloads()?,
                max_bytes: files.max_bytes(),
            });
        }
        let dedicated = self.inner.config.isolation_mode == IsolationMode::Dedicated || persistent;

        let policy = proxy_policy.unwrap_or_else(|| self.inner.config.default_proxy_policy.clone());
        let need_bridge = upstream_proxy.is_some() || !policy.blocked_domains.is_empty();
        let proxy_bridge = if need_bridge {
            let upstream = upstream_proxy.unwrap_or(UpstreamProxy::Direct);
            let trust = self.inner.config.proxy_trust.clone();
            Some(LocalProxyBridge::start_trusting(upstream, policy, trust).await?)
        } else {
            None
        };
        let bridge_url = proxy_bridge
            .as_ref()
            .map(LocalProxyBridge::chromium_proxy_url);

        // A dedicated session has a browser process and profile directory to itself, so it
        // runs in that browser's own default context like an ordinary browser window.
        // An extra context would be an incognito one, which pages can tell apart (it
        // exposes a single language, for one). The default context takes its proxy from
        // the command line. In a shared worker each session gets a context, and proxy, of
        // its own.
        let (launch_proxy, context_proxy) = if dedicated {
            (bridge_url, None)
        } else {
            (None, bridge_url)
        };

        let picked = self
            .pick_or_spawn_browser(&profile, dedicated, dir_lease, launch_proxy, deadline)
            .await?;
        let cdp = picked.cdp;

        // What still has to be overridden per page. A dedicated fingerprint-chromium
        // process already has its user agent and screen from the command line, for every
        // page, popup and worker alike. Stock Chromium has no switch for the claimed
        // platform, and a shared worker hosts several identities at once.
        let mut scope = OverrideScope {
            user_agent: !(dedicated && picked.kind == BrowserKind::FingerprintChromium),
            device_metrics: !dedicated,
            locale: true,
        };

        // A pointer is on a pixel of the display. Windows and Linux position it by
        // physical pixels, macOS by points, which are whole CSS pixels.
        let mut pointer_grid = match profile.platform {
            Platform::MacOs => 1.0,
            Platform::Windows | Platform::Linux => profile.screen.device_scale_factor,
        };
        let overrides = to_context_override(&profile);

        // Set as soon as an isolated context exists, so a failure later in the setup can
        // still dispose it.
        let mut created_context: Option<String> = None;
        let setup_res: Result<(String, TargetSession, PageReport, PageSetup), PoolError> = async {
            // Said before any page can start one: downloads would be written to the
            // downloads folder of whoever runs this process.
            let downloads_to = page_rules.downloads.as_ref().map(|dir| dir.path.clone());
            let downloads_to = downloads_to.as_deref();
            let (target_id, ctx_id) = if dedicated {
                cdp.direct_downloads(None, downloads_to).await?;
                if overrides.geolocation.is_some() {
                    cdp.allow_geolocation(None).await?;
                }
                default_context_page(&cdp).await?
            } else {
                let ctx_id = cdp.create_browser_context(context_proxy.as_deref()).await?;
                created_context = Some(ctx_id.clone());
                cdp.direct_downloads(Some(&ctx_id), downloads_to).await?;
                if overrides.geolocation.is_some() {
                    cdp.allow_geolocation(Some(&ctx_id)).await?;
                }
                let target_id = cdp.create_target("about:blank", Some(&ctx_id)).await?;
                (target_id, ctx_id)
            };
            // A browser that serves this profile alone was started in its language, and
            // is asked whether it came up in it. The page is still the blank one the
            // browser opened by itself.
            let mut first_page = None;
            if dedicated {
                let page = cdp.attach_flat(&target_id, Some(ctx_id.clone())).await?;
                scope.locale = !started_in_language_of(&page, &profile).await;
                // With a window the scale may be that of the display it is on, whatever
                // the profile says (see `to_chromium_args`).
                if !self.inner.config.headless
                    && profile.platform != Platform::MacOs
                    && let Some(scale) = page.eval_isolated("devicePixelRatio").await?.as_f64()
                {
                    pointer_grid = scale;
                }
                first_page = Some(page);
            }
            // The pages that come later (tabs that are opened, windows a page opens) are
            // given the same as this one before they run anything.
            page_rules.setup = override_commands(&overrides, scope)?;
            let page_setup = page_rules.setup.clone();
            // Settled before the page loads anything: how dialogs are answered and what
            // is not loaded, in the page, the popups it opens and the frames it embeds.
            let pages = cdp.set_page_rules(&ctx_id, page_rules).await?;
            let target = match first_page {
                Some(page) => page,
                None => cdp.attach_flat(&target_id, Some(ctx_id.clone())).await?,
            }
            .with_pointer_grid(pointer_grid)
            .with_setup(page_setup.clone());
            target.enable_page().await?;
            target.apply_context_override(&overrides, scope).await?;
            in_a_time_zone(&target, &profile).await?;
            if dedicated {
                // The tab a browser opens at launch is not focused, unlike the pages a
                // shared worker creates. It still shows its blank start document, so no
                // site sees the focus arrive.
                target.bring_to_front().await?;
            }
            Ok((ctx_id, target, pages, page_setup))
        }
        .await;

        let (browser_context_id, target, pages, page_setup) = match setup_res {
            Ok(done) => done,
            Err(err) => {
                if let Some(ctx_id) = created_context {
                    let _ = cdp.dispose_browser_context(&ctx_id).await;
                }
                if picked.fresh {
                    self.retire_when_idle(picked.id).await;
                }
                self.release_browser_slot(picked.id).await;
                return Err(err);
            }
        };

        self.inner
            .total_sessions_created
            .fetch_add(1, Ordering::Relaxed);

        Ok(SessionHandle {
            id: Uuid::new_v4(),
            browser_id: picked.id,
            browser_context_id,
            browser_kind: picked.kind,
            isolation_mode: if dedicated {
                IsolationMode::Dedicated
            } else {
                IsolationMode::Shared
            },
            worker_seed: picked.worker_seed,
            persistent,
            owns_context: !dedicated,
            profile,
            exit,
            cdp,
            target,
            pointer_grid,
            page_setup,
            other_pages: std::sync::Mutex::new(HashMap::new()),
            pages,
            files,
            downloads,
            blocked_resources,
            proxy_bridge,
            pool: self.clone(),
            permit: None,
            closed: false,
        })
    }

    /// Claims `dir` for one browser, creating it if needed.
    fn lease_profile_dir(&self, dir: &Path) -> Result<ProfileDirLease, PoolError> {
        let unusable = |err: std::io::Error| PoolError::ProfileDirUnusable {
            path: dir.to_path_buf(),
            reason: err.to_string(),
        };
        std::fs::create_dir_all(dir).map_err(unusable)?;
        // Resolved so that two spellings of one directory count as the same directory.
        // Windows spells a resolved path `\\?\C:\…`, and in a profile directory given to
        // it like that Chromium makes no cookie database: the session has its cookies,
        // and they are gone with it. It gets `C:\…`.
        let path = dunce::canonicalize(dir).map_err(unusable)?;
        if is_verbatim(&path) {
            return Err(PoolError::ProfileDirUnusable {
                path,
                reason: "a browser keeps no cookies there. The directory has to be on a \
                         drive (`C:\\…`, not a network share), with a path of at most 256 \
                         characters and without a name Windows reserves, such as `aux`"
                    .to_string(),
            });
        }
        let mut dirs = self
            .inner
            .profile_dirs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !dirs.insert(path.clone()) {
            return Err(PoolError::ProfileDirInUse(path));
        }
        Ok(ProfileDirLease {
            dirs: Arc::clone(&self.inner.profile_dirs),
            path,
        })
    }

    /// Moves dead browsers and idle browsers past `max_browser_age` out of the pool.
    /// The caller shuts the returned instances down after releasing the state lock.
    fn prune_locked(&self, state: &mut PoolState, stale: &mut Vec<ManagedBrowser>) {
        let max_age = self.inner.config.max_browser_age;
        let expired_ids: Vec<Uuid> = state
            .browsers
            .iter_mut()
            .filter_map(|(id, b)| {
                let dead = !b.instance.is_alive();
                let expired_idle = b.active_contexts == 0 && b.instance.age() >= max_age;
                (dead || expired_idle).then_some(*id)
            })
            .collect();
        for id in expired_ids {
            if let Some(removed) = state.browsers.remove(&id) {
                stale.push(removed);
            }
        }
    }

    /// Shuts down browsers that were removed from the pool and wakes queued requests.
    async fn retire(&self, stale: Vec<ManagedBrowser>) {
        if stale.is_empty() {
            return;
        }
        self.inner.changed.notify_waiters();
        for old in stale {
            old.shutdown().await;
        }
    }

    /// Finds a worker for a new session, launching one if needed, and counts one context on it.
    ///
    /// When no worker can take the session right now, this waits for capacity to change
    /// (a slot released, a launch finished) until `deadline`.
    async fn pick_or_spawn_browser(
        &self,
        profile: &FingerprintProfile,
        dedicated: bool,
        dir_lease: Option<ProfileDirLease>,
        launch_proxy: Option<String>,
        deadline: Instant,
    ) -> Result<PickedBrowser, PoolError> {
        loop {
            // Registered before the state is inspected, so a change that happens between
            // the check below and the wait is not missed.
            let changed = self.inner.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();

            let mut stale: Vec<ManagedBrowser> = Vec::new();
            let placement = {
                let mut state = self.inner.state.lock().await;
                if state.closed {
                    return Err(PoolError::PoolClosed);
                }
                self.prune_locked(&mut state, &mut stale);
                self.place_locked(&mut state, profile, dedicated, &mut stale)
            };
            self.retire(stale).await;

            match placement {
                Placement::Reuse(picked) => return Ok(picked),
                Placement::Spawn => break,
                Placement::Wait => {
                    let _waiting = WaitingGuard::new(&self.inner.waiting_requests);
                    if tokio::time::timeout_at(deadline, changed).await.is_err() {
                        return Err(self.capacity_timeout());
                    }
                }
            }
        }

        // A spawn slot is reserved in `state.spawning_browsers` (and `spawning_shared`).
        let launch_cfg = LaunchConfig {
            executable_path: self.inner.config.executable_path.clone(),
            allow_stock_chromium: self.inner.config.allow_stock_chromium,
            headless: self.inner.config.headless,
            low_memory_mode: self.inner.config.low_memory_mode,
            no_sandbox: self.inner.config.no_sandbox,
            persistent_profile_dir: dir_lease.as_ref().map(|lease| lease.path().to_path_buf()),
            proxy_server: launch_proxy,
            single_identity: dedicated,
            ..Default::default()
        };
        let mut stopping = self.inner.stopping.subscribe();
        let stop = async {
            // The sender lives as long as the pool, so this cannot fail.
            let _ = stopping.wait_for(|stopping| *stopping).await;
        };
        let launch_res = BrowserInstance::launch_unless(profile.clone(), &launch_cfg, stop).await;

        let mut state = self.inner.state.lock().await;
        let launch_res = match launch_res {
            // It came up just as the pool was shut down, which waits for it to be gone.
            Ok(instance) if state.closed => {
                drop(state);
                instance.shutdown().await;
                state = self.inner.state.lock().await;
                Err(PoolError::PoolClosed)
            }
            launch_res => launch_res,
        };
        state.spawning_browsers = state.spawning_browsers.saturating_sub(1);
        if !dedicated
            && let Some(pos) = state
                .spawning_shared
                .iter()
                .position(|p| *p == profile.platform)
        {
            state.spawning_shared.swap_remove(pos);
        }

        let instance = match launch_res {
            Ok(instance) => instance,
            Err(err) => {
                drop(state);
                self.inner.changed.notify_waiters();
                return Err(err);
            }
        };

        let picked = PickedBrowser {
            id: Uuid::new_v4(),
            cdp: instance.cdp().clone(),
            kind: instance.capabilities().kind,
            worker_seed: instance.base_profile().seed,
            persistent: instance.is_persistent(),
            fresh: true,
        };
        state.browsers.insert(
            picked.id,
            ManagedBrowser {
                id: picked.id,
                platform: profile.platform,
                dedicated,
                instance,
                dir_lease,
                active_contexts: 1,
                retiring: false,
            },
        );
        info!(
            browser_id = %picked.id,
            dedicated,
            persistent = picked.persistent,
            total_browsers = state.browsers.len(),
            "registered browser worker in pool"
        );
        drop(state);
        self.inner.changed.notify_waiters();

        Ok(picked)
    }

    /// Decides where a new session goes. On `Placement::Spawn` a spawn slot has been reserved.
    fn place_locked(
        &self,
        state: &mut PoolState,
        profile: &FingerprintProfile,
        dedicated: bool,
        stale: &mut Vec<ManagedBrowser>,
    ) -> Placement {
        let config = &self.inner.config;

        if !dedicated {
            // Reuse the least-loaded healthy shared worker claiming the same OS.
            let selected_id = state
                .browsers
                .iter()
                .filter(|(_, b)| {
                    !b.dedicated
                        && !b.retiring
                        && b.platform == profile.platform
                        && b.active_contexts < config.max_contexts_per_browser
                        && b.instance.age() < config.max_browser_age
                })
                .min_by_key(|(_, b)| b.active_contexts)
                .map(|(id, _)| *id);

            if let Some(id) = selected_id {
                let worker = state
                    .browsers
                    .get_mut(&id)
                    .expect("selected browser exists");
                worker.active_contexts += 1;
                return Placement::Reuse(PickedBrowser {
                    id,
                    cdp: worker.instance.cdp().clone(),
                    kind: worker.instance.capabilities().kind,
                    worker_seed: worker.instance.base_profile().seed,
                    persistent: false,
                    fresh: false,
                });
            }

            // A matching worker is already starting: wait for it rather than launching
            // another browser (or failing because `max_browsers` is reserved by it).
            if state.spawning_shared.contains(&profile.platform) {
                return Placement::Wait;
            }
        }

        if state.browsers.len() + state.spawning_browsers >= config.max_browsers {
            // Make room by evicting an idle worker, otherwise wait for one to free up.
            let idle_id = state
                .browsers
                .iter()
                .find(|(_, b)| b.active_contexts == 0)
                .map(|(id, _)| *id);
            match idle_id.and_then(|id| state.browsers.remove(&id)) {
                Some(removed) => stale.push(removed),
                None => return Placement::Wait,
            }
        }

        state.spawning_browsers += 1;
        if !dedicated {
            state.spawning_shared.push(profile.platform);
        }
        Placement::Spawn
    }

    async fn release_browser_slot(&self, browser_id: Uuid) {
        let mut to_shutdown = None;
        {
            let mut state = self.inner.state.lock().await;
            if let Some(worker) = state.browsers.get_mut(&browser_id) {
                worker.active_contexts = worker.active_contexts.saturating_sub(1);
                // A dead browser is removed at once, even if other sessions still point at
                // it: their own release finds nothing and is a no-op.
                let dead = !worker.instance.is_alive();
                let idle = worker.active_contexts == 0;
                let expired = worker.instance.age() >= self.inner.config.max_browser_age;
                if (dead || (idle && (worker.dedicated || expired || worker.retiring)))
                    && let Some(removed) = state.browsers.remove(&browser_id)
                {
                    to_shutdown = Some(removed);
                }
            }
        }
        self.inner.changed.notify_waiters();
        if let Some(old) = to_shutdown {
            debug!(%browser_id, "shutting down dead, dedicated, expired or retiring idle browser worker");
            old.shutdown().await;
        }
    }

    /// Keeps a browser from being given to further sessions, after the session it was
    /// started for could not be set up in it.
    ///
    /// The browser was started as that session's own: in its language and, through
    /// the environment, in its time zone. Whatever the session asked for that could not
    /// be done may be in the browser too. Started in a time zone it does not know, a
    /// browser has none, and every frame from another site would say so for as long as
    /// the browser is kept.
    async fn retire_when_idle(&self, browser_id: Uuid) {
        let mut state = self.inner.state.lock().await;
        if let Some(worker) = state.browsers.get_mut(&browser_id) {
            worker.retiring = true;
        }
    }

    /// Stops the pool: queued and future `acquire` calls fail with `PoolError::PoolClosed`,
    /// and every Chromium worker is terminated, also one that is still starting.
    ///
    /// Sessions that were open keep what they hold besides their browser until they are
    /// closed; [`settled`](Self::settled) tells when that is done.
    pub async fn shutdown(&self) {
        let drained: Vec<ManagedBrowser> = {
            let mut state = self.inner.state.lock().await;
            state.closed = true;
            state.browsers.drain().map(|(_, v)| v).collect()
        };
        self.inner.stopping.send_replace(true);
        self.inner.concurrency_sem.close();
        self.inner.changed.notify_waiters();
        // Side by side: a browser with a persistent profile takes a moment to exit cleanly,
        // and that should not add up across workers.
        let stops: Vec<_> = drained
            .into_iter()
            .map(|worker| {
                info!(browser_id = %worker.id, "shutting down browser worker");
                tokio::spawn(worker.shutdown())
            })
            .collect();
        for stop in stops {
            let _ = stop.await;
        }
        loop {
            let changed = self.inner.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.inner.state.lock().await.spawning_browsers == 0 {
                return;
            }
            changed.await;
        }
    }

    /// Waits until nothing is left of any session: neither one that is open nor one that
    /// is being set up or taken down, with its files and its proxy listener. Returns
    /// `false` if that is not so within `timeout`.
    ///
    /// For a process that is about to exit, after [`shutdown`](Self::shutdown): what is
    /// done in the background ends with the process, wherever it has got to.
    pub async fn settled(&self, timeout: Duration) -> bool {
        let config = &self.inner.config;
        let slots = config.max_browsers * config.max_contexts_per_browser;
        // Each of them holds a permit until its last trace is gone.
        let deadline = Instant::now() + timeout;
        while self.inner.concurrency_sem.available_permits() < slots {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        true
    }
}

/// Finds the page to drive in the browser's default context, opening one if there is none.
/// Returns its target id and the id of the default context.
async fn default_context_page(cdp: &StealthCdpClient) -> Result<(String, String), PoolError> {
    // A freshly launched browser has not always opened its first tab yet.
    let mut pages = cdp.page_targets().await?;
    if pages.is_empty() {
        let created = cdp.create_target("about:blank", None).await?;
        pages = cdp.page_targets().await?;
        pages.retain(|page| page.target_id == created);
    }
    let page = pages.into_iter().next().ok_or_else(|| {
        PoolError::Cdp(guise_cdp::CdpError::UnexpectedResponse(
            "browser reported no page in its default context".to_string(),
        ))
    })?;
    let context_id = page.browser_context_id.unwrap_or_default();
    Ok((page.target_id, context_id))
}

/// What every page of a session is told about who it is: the commands, in their order.
type PageSetup = Vec<(&'static str, serde_json::Value)>;

/// Asks a browser that was started for `profile` alone whether it came up in the
/// profile's language (see [`browser_speaks`]).
///
/// It then has the locale by itself in every page, frame from another site, worker and
/// window, and in what it says in its own words, such as the messages of form controls.
/// Setting the locale on its pages would only give them another name for it than the
/// rest of the browser uses. A browser that did not come up in the language (on Linux
/// its language pack may not be installed, and no browser has an interface in every
/// language) has its pages told the locale one by one, which is all that can be done.
async fn started_in_language_of(page: &TargetSession, profile: &FingerprintProfile) -> bool {
    /// Whether the log has said once what it means that a browser did not.
    static EXPLAINED: AtomicBool = AtomicBool::new(false);

    let locale = &profile.locale_tz.locale;
    // Asked more than once if need be. Its page may just be changing over to the one it
    // starts with, and taking that for the wrong language would have the pages say
    // another locale than their workers.
    let mut turns = 5;
    let own = loop {
        turns -= 1;
        match page
            .eval_isolated("Intl.DateTimeFormat().resolvedOptions().locale")
            .await
        {
            Ok(serde_json::Value::String(own)) => break own,
            Err(CdpError::Protocol { .. }) if turns > 0 => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            other => {
                warn!(?other, "the browser did not say what locale it started in");
                return false;
            }
        }
    };
    if browser_speaks(&own, locale) {
        debug!(%own, %locale, "the browser started in the language of its profile");
        return true;
    }
    if EXPLAINED.swap(true, Ordering::Relaxed) {
        debug!(%own, %locale, "the browser did not start in the language of its profile");
    } else {
        warn!(
            %own,
            %locale,
            "the browser did not start in the language of its profile (it may have no language pack for it); pages are given the locale one by one, which leaves frames from other sites, service workers and the browser's own messages in the browser's language"
        );
    }
    false
}

/// Checks that a page that was told its time zone is in one.
///
/// A browser turns down a zone it does not know when the zone is set on a page, with one
/// exception. A browser that was itself started in that zone (see `launch_environment`)
/// has no time zone at all, and then takes the same name on its pages without a word:
/// they would say that they are in no zone, at the time of UTC. So the page is asked,
/// and a session that asks for such a zone is turned away as it is by any other browser.
async fn in_a_time_zone(
    page: &TargetSession,
    profile: &FingerprintProfile,
) -> Result<(), PoolError> {
    let zone = page
        .eval_isolated("Intl.DateTimeFormat().resolvedOptions().timeZone")
        .await?;
    if names_a_time_zone(&zone) {
        return Ok(());
    }
    Err(CdpError::InvalidOverride {
        field: "timezone",
        value: profile.locale_tz.timezone.clone(),
        reason: "it knows no such time zone".to_string(),
    }
    .into())
}

/// Whether what a page gave as the name of its time zone is one. A browser without a
/// zone gives none (Chrome 159 and `fingerprint-chromium` 148 on macOS) or the name
/// that stands for not knowing (Chromium 156 on Linux).
fn names_a_time_zone(said: &serde_json::Value) -> bool {
    said.as_str()
        .is_some_and(|name| !name.is_empty() && name != "Etc/Unknown")
}

/// Owned handle to a single isolated browser session (`BrowserContext` + page target).
pub struct SessionHandle {
    pub id: Uuid,
    browser_id: Uuid,
    browser_context_id: String,
    browser_kind: BrowserKind,
    isolation_mode: IsolationMode,
    worker_seed: u32,
    /// Backed by a caller-supplied profile directory that outlives the session.
    persistent: bool,
    /// The session created its own browser context (shared worker) and disposes it on
    /// close. A dedicated session uses its browser's default context instead.
    owns_context: bool,
    profile: FingerprintProfile,
    /// Where the session's traffic leaves, if that was looked up for its profile.
    exit: Option<ExitLocation>,
    cdp: StealthCdpClient,
    /// The page the session started with.
    target: TargetSession,
    pointer_grid: f64,
    /// What every page of the session is told about who it is.
    page_setup: Vec<(&'static str, serde_json::Value)>,
    /// The session's other pages that have been used so far, by page id.
    other_pages: std::sync::Mutex<HashMap<String, TargetSession>>,
    pages: PageReport,
    files: SessionFiles,
    downloads: DownloadPolicy,
    blocked_resources: Vec<ResourceType>,
    proxy_bridge: Option<LocalProxyBridge>,
    pool: BrowserPool,
    /// Held until the browser slot has been given back, so a freed permit always has a
    /// free slot behind it.
    permit: Option<OwnedSemaphorePermit>,
    closed: bool,
}

impl SessionHandle {
    pub fn profile(&self) -> &FingerprintProfile {
        &self.profile
    }

    pub fn target(&self) -> &TargetSession {
        &self.target
    }

    pub fn browser_id(&self) -> Uuid {
        self.browser_id
    }

    pub fn browser_context_id(&self) -> &str {
        &self.browser_context_id
    }

    pub fn browser_kind(&self) -> BrowserKind {
        self.browser_kind
    }

    pub fn isolation_mode(&self) -> IsolationMode {
        self.isolation_mode
    }

    /// The process-level `--fingerprint` seed of the host Chromium worker.
    /// In `Dedicated` mode this equals `profile.seed`; in `Shared` mode it reflects the shared worker seed.
    pub fn worker_seed(&self) -> u32 {
        self.worker_seed
    }

    /// `true` when cookies and site storage of this session are kept in its `profile_dir`.
    pub fn is_persistent(&self) -> bool {
        self.persistent
    }

    /// The dialogs the session's pages have opened, each with the answer it was given.
    pub fn dialog_log(&self) -> DialogLog {
        self.pages.dialogs.clone()
    }

    /// What is noted about the session's pages: their dialogs and how many of their
    /// requests were refused. It stays readable while an operation runs on the session.
    pub fn page_report(&self) -> PageReport {
        self.pages.clone()
    }

    /// The files the session was handed to give to pages. New ones can be handed over
    /// while an operation runs on it.
    pub fn files(&self) -> SessionFiles {
        self.files.clone()
    }

    /// Whether what the session's pages download is kept.
    pub fn downloads(&self) -> DownloadPolicy {
        self.downloads
    }

    /// Stops a download, or removes the file of one that is complete. `false` if there is
    /// none under that number.
    pub async fn delete_download(&self, seq: u64) -> Result<bool, CdpError> {
        self.cdp
            .delete_download(&self.browser_context_id, &self.pages.downloads, seq)
            .await
    }

    /// Where the session's traffic leaves, as the lookup service said when the profile was
    /// generated. `None` when nothing was looked up: no service is configured, the
    /// profile was given, or it named its own time zone and language.
    pub fn exit(&self) -> Option<&ExitLocation> {
        self.exit.as_ref()
    }

    /// The session's pages: the one it started with, the tabs opened with
    /// [`open_page`](Self::open_page) and the windows its pages opened themselves.
    ///
    /// The page it started with comes first; the others are in the browser's order,
    /// which is not the order they were opened in.
    pub async fn page_list(&self) -> Result<Vec<PageInfo>, CdpError> {
        let mut pages = self.cdp.pages_of(&self.browser_context_id).await?;
        pages.sort_by_key(|page| page.page_id != self.main_page_id());
        Ok(pages)
    }

    /// The id of the page the session started with, which the session's operations
    /// act on unless they name another.
    pub fn main_page_id(&self) -> &str {
        self.target.target_id()
    }

    /// Opens a blank tab next to the session's pages and returns its id. Like a tab a
    /// person opens, it is the one in front from then on.
    pub async fn open_page(&self) -> Result<String, CdpError> {
        let context = self
            .owns_context
            .then_some(self.browser_context_id.as_str());
        self.cdp.create_target("about:blank", context).await
    }

    /// One of the session's pages to act on; `None` is the one it started with.
    ///
    /// Fails with [`CdpError::UnknownPage`] for a page that is not the session's or is
    /// closed by now.
    pub async fn page(&self, page_id: Option<&str>) -> Result<TargetSession, CdpError> {
        let Some(page_id) = page_id.filter(|id| *id != self.main_page_id()) else {
            return Ok(self.target.clone());
        };
        let open = self.page_list().await?;
        if !open.iter().any(|page| page.page_id == page_id) {
            self.forget_page(page_id);
            return Err(CdpError::UnknownPage(page_id.to_string()));
        }
        let known = self.other_pages().get(page_id).cloned();
        if let Some(page) = known {
            return Ok(page);
        }
        let page = self
            .cdp
            .attach_flat(page_id, Some(self.browser_context_id.clone()))
            .await?
            .with_pointer_grid(self.pointer_grid)
            .with_setup(self.page_setup.clone());
        page.enable_page().await?;
        // Said again by whoever joins a page, for two reasons. A tab that was asked for
        // is not held back while it is set up, and may be used only once that is done.
        // And after its next navigation a page is what the one who joined it last has
        // said, which for the platform is the browser's own where nothing was said.
        page.repeat_setup().await;
        self.other_pages().insert(page_id.to_string(), page.clone());
        Ok(page)
    }

    /// Closes one of the session's pages, and returns when it is gone. The page the
    /// session started with stays for as long as the session: closing it is closing the
    /// session.
    pub async fn close_page(&self, page_id: &str) -> Result<(), CdpError> {
        let open = self.page_list().await?;
        if page_id == self.main_page_id() || !open.iter().any(|page| page.page_id == page_id) {
            return Err(CdpError::UnknownPage(page_id.to_string()));
        }
        self.forget_page(page_id);
        self.cdp.close_target(page_id).await?;
        // The browser says yes before the page has left its list, and before the page
        // behind it has come to the front.
        let deadline = Instant::now() + PAGE_CLOSE_WAIT;
        loop {
            let open = self.page_list().await?;
            if !open.iter().any(|page| page.page_id == page_id) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(CdpError::Timeout(format!("closing page `{page_id}`")));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn other_pages(&self) -> std::sync::MutexGuard<'_, HashMap<String, TargetSession>> {
        self.other_pages.lock().expect("pages of a session")
    }

    fn forget_page(&self, page_id: &str) {
        self.other_pages().remove(page_id);
    }

    /// The kinds of resources the session's pages do not load.
    pub fn blocked_resources(&self) -> &[ResourceType] {
        &self.blocked_resources
    }

    /// The browser context whose cookies are the session's: its own in a shared browser,
    /// the browser's default one (`None`) in a dedicated one.
    fn cookie_context(&self) -> Option<&str> {
        self.owns_context
            .then_some(self.browser_context_id.as_str())
    }

    /// All cookies of the session, as the browser describes them, including those no
    /// script can read (`httpOnly`).
    pub async fn cookies(&self) -> Result<Vec<serde_json::Value>, CdpError> {
        self.cdp.cookies(self.cookie_context()).await
    }

    /// Adds cookies to the session, replacing those with the same name, domain and path.
    pub async fn set_cookies(&self, cookies: Vec<serde_json::Value>) -> Result<(), CdpError> {
        self.cdp.set_cookies(self.cookie_context(), cookies).await
    }

    /// Removes every cookie of the session.
    pub async fn clear_cookies(&self) -> Result<(), CdpError> {
        self.cdp.clear_cookies(self.cookie_context()).await
    }

    pub fn proxy_bridge(&self) -> Option<&LocalProxyBridge> {
        self.proxy_bridge.as_ref()
    }

    /// Returns `false` once the browser behind this session is gone (it exited, crashed,
    /// or its CDP connection dropped). Such a session cannot recover and should be closed.
    pub fn is_alive(&self) -> bool {
        !self.cdp.is_closed()
    }

    /// Explicitly disposes the `BrowserContext`, stops its proxy bridge, and returns capacity to the pool.
    pub async fn close(mut self) {
        self.closed = true;
        // A dedicated session owns neither its page nor its context: both belong to its
        // browser, which exits just below (saving them first if the profile is
        // persistent). Its proxy bridge has to stay up until then.
        if self.owns_context {
            let _ = self.cdp.close_target(self.target.target_id()).await;
            let _ = self
                .cdp
                .dispose_browser_context(&self.browser_context_id)
                .await;
        }
        self.pool.release_browser_slot(self.browser_id).await;
        self.files.discard().await;
        if let Some(bridge) = self.proxy_bridge.take() {
            bridge.shutdown().await;
        }
        drop(self.permit.take());
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        let pool = self.pool.clone();
        let browser_id = self.browser_id;
        let ctx_id = self.browser_context_id.clone();
        let cdp = self.cdp.clone();
        let target_id = self.target.target_id().to_string();
        let proxy_bridge = self.proxy_bridge.take();
        let permit = self.permit.take();
        let owns_context = self.owns_context;
        let files = self.files.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if owns_context {
                    let _ = cdp.close_target(&target_id).await;
                    let _ = cdp.dispose_browser_context(&ctx_id).await;
                }
                pool.release_browser_slot(browser_id).await;
                files.discard().await;
                if let Some(bridge) = proxy_bridge {
                    bridge.shutdown().await;
                }
                drop(permit);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_without_a_time_zone_is_told_from_one_with() {
        use serde_json::json;
        for said in [json!("Europe/Berlin"), json!("UTC"), json!("Etc/GMT+5")] {
            assert!(names_a_time_zone(&said), "{said}");
        }
        // What a browser says that was started in a zone it does not know.
        for said in [json!(null), json!("Etc/Unknown"), json!(""), json!(0)] {
            assert!(!names_a_time_zone(&said), "{said}");
        }
    }
    use guise_profile::WebGlMode;

    #[test]
    fn profile_dir_can_back_only_one_browser_at_a_time() {
        let pool = BrowserPool::new(PoolConfig::default());
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("nested").join("profile");

        let lease = pool.lease_profile_dir(&dir).expect("first claim succeeds");
        assert!(dir.is_dir(), "missing directories are created");

        // The same directory under another spelling is still the same directory.
        let other_spelling = root.path().join("nested").join(".").join("profile");
        for taken in [&dir, &other_spelling] {
            assert!(matches!(
                pool.lease_profile_dir(taken),
                Err(PoolError::ProfileDirInUse(_))
            ));
        }

        // A different directory is unaffected.
        let _other = pool
            .lease_profile_dir(&root.path().join("other"))
            .expect("another directory is free");

        drop(lease);
        let _again = pool
            .lease_profile_dir(&dir)
            .expect("free again once the claim is dropped");
        assert!(
            dir.is_dir(),
            "releasing a claim never deletes the directory"
        );
    }

    /// Given `\\?\C:\…`, which is how Windows spells a resolved path, Chromium keeps no
    /// cookies.
    #[cfg(windows)]
    #[test]
    fn a_browser_gets_its_profile_dir_in_the_ordinary_spelling() {
        let pool = BrowserPool::new(PoolConfig::default());
        let root = tempfile::tempdir().unwrap();
        let resolved = root.path().canonicalize().unwrap();
        assert!(is_verbatim(&resolved), "{}", resolved.display());

        let dir = resolved.join("team").join("account-1");
        let lease = pool.lease_profile_dir(&dir).unwrap();
        assert!(!is_verbatim(lease.path()), "{}", lease.path().display());
        assert_eq!(lease.path().canonicalize().unwrap(), dir);

        // `aux` is a device, unless it is spelled like that.
        let refused = pool.lease_profile_dir(&resolved.join("aux"));
        let Err(PoolError::ProfileDirUnusable { reason, .. }) = refused else {
            panic!("a directory without an ordinary spelling was taken");
        };
        assert!(reason.contains("no cookies"), "{reason}");
    }

    #[test]
    fn unusable_profile_dir_is_reported_as_such() {
        let pool = BrowserPool::new(PoolConfig::default());
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();

        assert!(matches!(
            pool.lease_profile_dir(&file),
            Err(PoolError::ProfileDirUnusable { .. })
        ));
        // A failed claim must not leave the path reserved.
        std::fs::remove_file(&file).unwrap();
        assert!(pool.lease_profile_dir(&file).is_ok());
    }

    #[tokio::test]
    async fn dedicated_mode_caps_contexts_per_browser_to_one() {
        let pool = BrowserPool::new(PoolConfig {
            isolation_mode: IsolationMode::Dedicated,
            max_browsers: 3,
            max_contexts_per_browser: 16,
            ..Default::default()
        });
        let stats = pool.stats().await;
        assert_eq!(stats.max_browsers, 3);
        assert_eq!(stats.max_contexts_per_browser, 1);
        assert_eq!(stats.max_concurrency, 3);
    }

    #[tokio::test]
    async fn shared_mode_multiplies_concurrency_by_contexts_per_browser() {
        let pool = BrowserPool::new(PoolConfig {
            isolation_mode: IsolationMode::Shared,
            max_browsers: 3,
            max_contexts_per_browser: 10,
            ..Default::default()
        });
        let stats = pool.stats().await;
        assert_eq!(stats.max_browsers, 3);
        assert_eq!(stats.max_contexts_per_browser, 10);
        assert_eq!(stats.max_concurrency, 30);
    }

    #[tokio::test]
    async fn rejects_incoherent_profile_before_launching_browser() {
        let pool = BrowserPool::new(PoolConfig::default());
        let mut bad = ProfileGenerator::generate(GenerateOptions {
            seed: Some(123),
            platform: Some(Platform::Linux),
            ..Default::default()
        });
        bad.webgl_mode = WebGlMode::BrowserSeedDerived;

        let err = pool
            .acquire(SessionRequest {
                profile: Some(bad),
                ..Default::default()
            })
            .await
            .err()
            .expect("should reject incoherent profile");

        assert!(matches!(err, PoolError::IncoherentProfile(_)));
    }

    /// A request with nothing left open that the pool would first look for a browser on
    /// this machine for, to ask it.
    fn without_asking_the_browser() -> SessionRequest {
        SessionRequest {
            generate_options: GenerateOptions {
                chromium_version: Some("148.0.7778.215".to_string()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn acquire_times_out_with_capacity_error_when_pool_is_full() {
        let pool = BrowserPool::new(PoolConfig {
            max_browsers: 1,
            acquire_timeout: Duration::from_millis(50),
            ..Default::default()
        });
        // Occupy the only session slot without launching a browser.
        let _held = Arc::clone(&pool.inner.concurrency_sem)
            .acquire_owned()
            .await
            .unwrap();

        let started = std::time::Instant::now();
        let err = pool
            .acquire(without_asking_the_browser())
            .await
            .err()
            .expect("a full pool must not hand out a session");

        assert!(matches!(err, PoolError::Capacity(_)), "got {err:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(pool.stats().await.waiting_requests, 0);
    }

    #[tokio::test]
    async fn shutdown_fails_queued_and_later_acquires_with_pool_closed() {
        let pool = BrowserPool::new(PoolConfig {
            max_browsers: 1,
            acquire_timeout: Duration::from_secs(30),
            ..Default::default()
        });
        let held = Arc::clone(&pool.inner.concurrency_sem)
            .acquire_owned()
            .await
            .unwrap();

        let queued = {
            let pool = pool.clone();
            tokio::spawn(async move { pool.acquire(without_asking_the_browser()).await })
        };
        while pool.stats().await.waiting_requests == 0 {
            tokio::task::yield_now().await;
        }

        pool.shutdown().await;
        let queued_err = queued.await.unwrap().err().expect("queued acquire fails");
        assert!(
            matches!(queued_err, PoolError::PoolClosed),
            "got {queued_err:?}"
        );

        drop(held);
        let later_err = pool
            .acquire(without_asking_the_browser())
            .await
            .err()
            .expect("acquire after shutdown fails");
        assert!(
            matches!(later_err, PoolError::PoolClosed),
            "got {later_err:?}"
        );
    }
}
