use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use guise_cdp::{StealthCdpClient, TargetSession};
use guise_profile::{
    CoherenceSeverity, FingerprintProfile, GenerateOptions, Platform, ProfileGenerator,
    to_context_override, validate_coherence,
};
use guise_proxy::{LocalProxyBridge, ProxyPolicy, UpstreamProxy};
use serde::Serialize;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::error::PoolError;
use crate::launcher::{BrowserInstance, LaunchConfig};

/// Configuration for the multi-process, multi-context Chromium pool.
#[derive(Debug, Clone)]
pub struct PoolConfig {
    pub executable_path: Option<PathBuf>,
    /// Maximum number of concurrent Chromium OS process trees.
    pub max_browsers: usize,
    /// Maximum isolated `BrowserContext` sessions hosted inside a single Chromium process.
    pub max_contexts_per_browser: usize,
    /// Recycle a browser worker once it exceeds this age and drains to zero active contexts.
    pub max_browser_age: Duration,
    pub headless: bool,
    pub low_memory_mode: bool,
    pub no_sandbox: bool,
    pub default_proxy_policy: ProxyPolicy,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            executable_path: None,
            max_browsers: 4,
            max_contexts_per_browser: 16,
            max_browser_age: Duration::from_secs(30 * 60),
            headless: true,
            low_memory_mode: true,
            no_sandbox: false,
            default_proxy_policy: ProxyPolicy::default(),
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
}

#[derive(Debug, Clone, Serialize)]
pub struct PoolStats {
    pub active_browsers: usize,
    pub active_contexts: usize,
    pub max_browsers: usize,
    pub max_contexts_per_browser: usize,
    pub max_concurrency: usize,
    pub total_sessions_created: u64,
}

struct ManagedBrowser {
    id: Uuid,
    platform: Platform,
    instance: BrowserInstance,
    active_contexts: usize,
}

struct PoolInner {
    config: PoolConfig,
    browsers: Mutex<HashMap<Uuid, ManagedBrowser>>,
    concurrency_sem: Arc<Semaphore>,
    total_sessions_created: AtomicU64,
}

/// High-concurrency Chromium browser pool that multiplexes isolated `BrowserContext`
/// identities across a bounded set of OS browser processes.
#[derive(Clone)]
pub struct BrowserPool {
    inner: Arc<PoolInner>,
}

impl BrowserPool {
    pub fn new(config: PoolConfig) -> Self {
        let max_browsers = config.max_browsers.max(1);
        let max_contexts = config.max_contexts_per_browser.max(1);
        let max_concurrency = max_browsers.saturating_mul(max_contexts);

        let normalized = PoolConfig {
            max_browsers,
            max_contexts_per_browser: max_contexts,
            ..config
        };

        Self {
            inner: Arc::new(PoolInner {
                config: normalized,
                browsers: Mutex::new(HashMap::new()),
                concurrency_sem: Arc::new(Semaphore::new(max_concurrency)),
                total_sessions_created: AtomicU64::new(0),
            }),
        }
    }

    pub async fn stats(&self) -> PoolStats {
        let browsers = self.inner.browsers.lock().await;
        let active_browsers = browsers.len();
        let active_contexts: usize = browsers.values().map(|b| b.active_contexts).sum();
        PoolStats {
            active_browsers,
            active_contexts,
            max_browsers: self.inner.config.max_browsers,
            max_contexts_per_browser: self.inner.config.max_contexts_per_browser,
            max_concurrency: self.inner.config.max_browsers
                * self.inner.config.max_contexts_per_browser,
            total_sessions_created: self.inner.total_sessions_created.load(Ordering::Relaxed),
        }
    }

    /// Acquires an isolated stealth session (`BrowserContext` + `TargetSession` + optional `LocalProxyBridge`).
    pub async fn acquire(&self, req: SessionRequest) -> Result<SessionHandle, PoolError> {
        let permit = Arc::clone(&self.inner.concurrency_sem)
            .acquire_owned()
            .await
            .map_err(|_| PoolError::PoolClosed)?;

        let profile = req
            .profile
            .unwrap_or_else(|| ProfileGenerator::generate(req.generate_options));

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
            warn!(code = warning.code, "profile coherence warning: {}", warning.message);
        }

        // Start a per-context local proxy bridge whenever an upstream proxy or blocklist is active.
        let policy = req
            .proxy_policy
            .unwrap_or_else(|| self.inner.config.default_proxy_policy.clone());
        let need_bridge = req.upstream_proxy.is_some() || !policy.blocked_domains.is_empty();
        let proxy_bridge = if need_bridge {
            let upstream = req.upstream_proxy.unwrap_or(UpstreamProxy::Direct);
            Some(LocalProxyBridge::start(upstream, policy).await?)
        } else {
            None
        };

        let (browser_id, cdp) = self.pick_or_spawn_browser(&profile).await?;

        let context_proxy = proxy_bridge.as_ref().map(LocalProxyBridge::chromium_proxy_url);
        let setup_res: Result<(String, TargetSession), PoolError> = async {
            let ctx_id = cdp
                .create_browser_context(context_proxy.as_deref())
                .await?;
            let target_id = cdp.create_target("about:blank", Some(&ctx_id)).await?;
            let target = cdp.attach_flat(&target_id, Some(ctx_id.clone())).await?;
            target.enable_page().await?;
            target
                .apply_context_override(&to_context_override(&profile))
                .await?;
            Ok((ctx_id, target))
        }
        .await;

        let (browser_context_id, target) = match setup_res {
            Ok(pair) => pair,
            Err(err) => {
                self.decrement_browser_context(browser_id).await;
                return Err(err);
            }
        };

        self.inner
            .total_sessions_created
            .fetch_add(1, Ordering::Relaxed);

        Ok(SessionHandle {
            id: Uuid::new_v4(),
            browser_id,
            browser_context_id,
            profile,
            cdp,
            target,
            proxy_bridge,
            pool: self.clone(),
            _permit: permit,
            closed: false,
        })
    }

    async fn pick_or_spawn_browser(
        &self,
        profile: &FingerprintProfile,
    ) -> Result<(Uuid, StealthCdpClient), PoolError> {
        let mut stale_to_kill: Vec<BrowserInstance> = Vec::new();
        let mut browsers = self.inner.browsers.lock().await;

        // First prune dead or expired idle browsers.
        let expired_ids: Vec<Uuid> = browsers
            .iter_mut()
            .filter_map(|(id, b)| {
                let dead = !b.instance.is_alive();
                let expired_idle =
                    b.active_contexts == 0 && b.instance.age() >= self.inner.config.max_browser_age;
                if dead || expired_idle {
                    Some(*id)
                } else {
                    None
                }
            })
            .collect();
        for id in expired_ids {
            if let Some(removed) = browsers.remove(&id) {
                stale_to_kill.push(removed.instance);
            }
        }

        // Reuse the least-loaded healthy worker matching the claimed OS.
        let selected_id = browsers
            .iter()
            .filter(|(_, b)| {
                b.platform == profile.platform
                    && b.active_contexts < self.inner.config.max_contexts_per_browser
                    && b.instance.age() < self.inner.config.max_browser_age
            })
            .min_by_key(|(_, b)| b.active_contexts)
            .map(|(id, _)| *id);

        if let Some(id) = selected_id {
            let worker = browsers.get_mut(&id).expect("selected browser exists");
            worker.active_contexts += 1;
            let cdp = worker.instance.cdp().clone();
            drop(browsers);
            for old in stale_to_kill {
                old.shutdown().await;
            }
            return Ok((id, cdp));
        }

        // Evict an idle browser of another platform if we are at `max_browsers`.
        if browsers.len() >= self.inner.config.max_browsers {
            if let Some(idle_id) = browsers
                .iter()
                .find(|(_, b)| b.active_contexts == 0)
                .map(|(id, _)| *id)
            {
                if let Some(removed) = browsers.remove(&idle_id) {
                    stale_to_kill.push(removed.instance);
                }
            } else {
                drop(browsers);
                for old in stale_to_kill {
                    old.shutdown().await;
                }
                return Err(PoolError::Capacity(
                    "all browser workers are busy on incompatible platforms".to_string(),
                ));
            }
        }

        // Release lock while spawning Chromium so concurrent sessions aren't stalled.
        let launch_cfg = LaunchConfig {
            executable_path: self.inner.config.executable_path.clone(),
            headless: self.inner.config.headless,
            low_memory_mode: self.inner.config.low_memory_mode,
            no_sandbox: self.inner.config.no_sandbox,
            ..Default::default()
        };
        drop(browsers);

        for old in stale_to_kill {
            old.shutdown().await;
        }

        let instance = BrowserInstance::launch(profile.clone(), &launch_cfg).await?;
        let cdp = instance.cdp().clone();
        let browser_id = Uuid::new_v4();

        let mut browsers = self.inner.browsers.lock().await;
        browsers.insert(
            browser_id,
            ManagedBrowser {
                id: browser_id,
                platform: profile.platform,
                instance,
                active_contexts: 1,
            },
        );
        info!(%browser_id, total_browsers = browsers.len(), "registered browser worker in pool");

        Ok((browser_id, cdp))
    }

    async fn decrement_browser_context(&self, browser_id: Uuid) {
        let mut to_shutdown = None;
        {
            let mut browsers = self.inner.browsers.lock().await;
            if let Some(worker) = browsers.get_mut(&browser_id) {
                worker.active_contexts = worker.active_contexts.saturating_sub(1);
                if worker.active_contexts == 0
                    && worker.instance.age() >= self.inner.config.max_browser_age
                {
                    if let Some(removed) = browsers.remove(&browser_id) {
                        to_shutdown = Some(removed.instance);
                    }
                }
            }
        }
        if let Some(old) = to_shutdown {
            debug!(%browser_id, "recycling expired idle browser worker");
            old.shutdown().await;
        }
    }

    /// Gracefully terminates every Chromium worker managed by this pool.
    pub async fn shutdown(&self) {
        let drained: Vec<ManagedBrowser> = {
            let mut browsers = self.inner.browsers.lock().await;
            browsers.drain().map(|(_, v)| v).collect()
        };
        for worker in drained {
            info!(browser_id = %worker.id, "shutting down browser worker");
            worker.instance.shutdown().await;
        }
    }
}

/// Owned handle to a single isolated browser session (`BrowserContext` + page target).
pub struct SessionHandle {
    pub id: Uuid,
    browser_id: Uuid,
    browser_context_id: String,
    profile: FingerprintProfile,
    cdp: StealthCdpClient,
    target: TargetSession,
    proxy_bridge: Option<LocalProxyBridge>,
    pool: BrowserPool,
    _permit: OwnedSemaphorePermit,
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

    pub fn proxy_bridge(&self) -> Option<&LocalProxyBridge> {
        self.proxy_bridge.as_ref()
    }

    /// Explicitly disposes the `BrowserContext`, stops its proxy bridge, and returns capacity to the pool.
    pub async fn close(mut self) {
        self.closed = true;
        let _ = self.cdp.close_target(self.target.target_id()).await;
        let _ = self
            .cdp
            .dispose_browser_context(&self.browser_context_id)
            .await;
        if let Some(bridge) = self.proxy_bridge.take() {
            bridge.shutdown().await;
        }
        self.pool.decrement_browser_context(self.browser_id).await;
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
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = cdp.close_target(&target_id).await;
                let _ = cdp.dispose_browser_context(&ctx_id).await;
                pool.decrement_browser_context(browser_id).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pool_stats_reflect_configured_capacity() {
        let pool = BrowserPool::new(PoolConfig {
            max_browsers: 3,
            max_contexts_per_browser: 10,
            ..Default::default()
        });
        let stats = pool.stats().await;
        assert_eq!(stats.max_browsers, 3);
        assert_eq!(stats.max_contexts_per_browser, 10);
        assert_eq!(stats.max_concurrency, 30);
        assert_eq!(stats.active_browsers, 0);
        assert_eq!(stats.active_contexts, 0);
    }

    #[tokio::test]
    async fn rejects_incoherent_profile_before_launching_browser() {
        let pool = BrowserPool::new(PoolConfig::default());
        let mut bad = ProfileGenerator::generate(GenerateOptions {
            seed: Some(123),
            platform: Some(Platform::Windows),
            ..Default::default()
        });
        bad.webgl.unmasked_renderer = "ANGLE (Apple, ANGLE Metal Renderer: Apple M3)".to_string();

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
}
