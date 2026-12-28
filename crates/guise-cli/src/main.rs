mod access;
mod mcp;
mod server;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use guise_cdp::ResourceType;
use guise_pool::{
    BrowserKind, BrowserPool, IsolationMode, PoolConfig, PoolError, requested_browser_path,
    resolve_browser_binary,
};
use guise_profile::{
    GenerateOptions, HostOs, LaunchArgOptions, Platform, ProfileGenerator, launch_environment,
    to_chromium_args, validate_coherence,
};
use guise_proxy::{ExitLocator, ProxyPolicy, TlsTrust};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::writer::BoxMakeWriter;

use crate::access::{AccessOptions, AccessPolicy};

#[derive(Debug, Parser)]
#[command(
    name = "guise",
    version,
    about = "High-concurrency, low-memory stealth Chromium runtime in Rust"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliPlatform {
    Windows,
    Macos,
    Linux,
}

impl From<CliPlatform> for Platform {
    fn from(value: CliPlatform) -> Self {
        match value {
            CliPlatform::Windows => Platform::Windows,
            CliPlatform::Macos => Platform::MacOs,
            CliPlatform::Linux => Platform::Linux,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliIsolation {
    /// One Chromium process per session (full Canvas/Audio/Font/WebGL isolation on fingerprint-chromium 148).
    Dedicated,
    /// Multiplex multiple isolated BrowserContexts per Chromium process for lowest RAM usage.
    Shared,
}

impl From<CliIsolation> for IsolationMode {
    fn from(value: CliIsolation) -> Self {
        match value {
            CliIsolation::Dedicated => IsolationMode::Dedicated,
            CliIsolation::Shared => IsolationMode::Shared,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Inspect host environment and verify whether a patched `fingerprint-chromium` binary is installed.
    Doctor {
        /// Browser binary to inspect. A path that cannot be used is reported as such;
        /// no other browser is looked for.
        #[arg(long, env = "GUISE_BROWSER_PATH", value_parser = path_arg())]
        browser_path: Option<PathBuf>,
    },

    /// Generate a coherent fingerprint profile and preview Chromium launch flags.
    Profile {
        #[arg(long)]
        seed: Option<u32>,
        #[arg(long, value_enum)]
        platform: Option<CliPlatform>,
        #[arg(long)]
        timezone: Option<String>,
        #[arg(long)]
        locale: Option<String>,
        /// Largest display to generate, in physical pixels: 8294400 allows up to
        /// 3840x2160, 3686400 up to 2560x1440. Smaller displays take less memory.
        #[arg(long, value_name = "PIXELS")]
        max_display_pixels: Option<u64>,
        /// Also print the emitted fingerprint-chromium CLI flags.
        #[arg(long)]
        show_args: bool,
    },

    /// Start the HTTP/JSON control server for AI Agent & scraping clusters.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: SocketAddr,
        /// Require `Authorization: Bearer <TOKEN>` on every `/v1` and `/mcp` request.
        /// Needed to serve on anything but loopback.
        #[arg(long, env = "GUISE_API_TOKEN", hide_env_values = true)]
        api_token: Option<String>,
        /// Serve on a non-loopback address without a token. Anyone who can reach the
        /// port can then drive browsers on this machine.
        #[arg(long)]
        allow_unauthenticated: bool,
        /// Automatically close idle HTTP sessions after this many seconds (0 disables reaping).
        #[arg(long, default_value_t = 300)]
        session_idle_ttl_secs: u64,
        #[command(flatten)]
        runtime: RuntimeArgs,
    },

    /// Serve one MCP client over standard input and output, so that an AI agent can
    /// drive browser sessions as tools. The client starts this command itself.
    Mcp {
        /// Close sessions that no tool has used for this many seconds (0 keeps them
        /// until they are closed or the client goes away).
        #[arg(long, default_value_t = 1800)]
        session_idle_ttl_secs: u64,
        #[command(flatten)]
        runtime: RuntimeArgs,
    },
}

/// What `serve` and `mcp` are both told: which browser to run, how many, and what
/// sessions may reach.
#[derive(Debug, clap::Args)]
struct RuntimeArgs {
    /// Directory that holds persistent profiles. A session's `profile_dir` is a name
    /// inside it; without this option persistent profiles are disabled.
    #[arg(long, env = "GUISE_PROFILE_ROOT")]
    profile_root: Option<PathBuf>,
    /// Directory whose files may be given to pages (`upload`), by their name in it.
    /// Without this option pages get only files that were handed to their session.
    /// Whoever uses the API can send anything in it to any site.
    #[arg(long, env = "GUISE_UPLOAD_ROOT", value_name = "DIR", value_parser = path_arg())]
    upload_root: Option<PathBuf>,
    /// How many MiB of disk the files handed to a session may take, and its downloads as
    /// much again. A download that would take more is stopped.
    #[arg(long, default_value_t = 1024, value_name = "MIB",
          value_parser = clap::value_parser!(u64).range(1..=1_048_576))]
    max_session_files_mb: u64,
    /// Let sessions navigate to URLs that reach this machine (`file://`, `chrome://`,
    /// `view-source:`). API clients can then read local files.
    #[arg(long)]
    allow_local_urls: bool,
    /// Browser binary to launch. The server refuses to start if it cannot be used;
    /// without this option the usual install locations are searched.
    #[arg(long, env = "GUISE_BROWSER_PATH", value_parser = path_arg())]
    browser_path: Option<PathBuf>,
    /// Allow launching stock Chrome/Chromium when fingerprint-chromium is unavailable (spoofing will NOT take effect).
    #[arg(long)]
    allow_stock_chromium: bool,
    /// Session isolation strategy (`dedicated` = 1 browser/session; `shared` = N contexts/browser).
    #[arg(long, value_enum, default_value_t = CliIsolation::Dedicated)]
    isolation: CliIsolation,
    #[arg(long, default_value_t = 4)]
    max_browsers: usize,
    #[arg(long, default_value_t = 16)]
    max_contexts_per_browser: usize,
    #[arg(long, default_value_t = 1800)]
    max_browser_age_secs: u64,
    /// How long a request for a session waits for a free slot before it fails (with 503
    /// over HTTP; 0 fails immediately when the pool is full).
    #[arg(long, default_value_t = 30)]
    acquire_timeout_secs: u64,
    /// Launch Chromium with visible windows instead of `--headless=new`.
    #[arg(long)]
    headed: bool,
    /// Pass `--no-sandbox` (useful in unprivileged Linux containers).
    #[arg(long)]
    no_sandbox: bool,
    /// Comma-separated domain suffixes to block at the local proxy layer.
    #[arg(long, value_delimiter = ',')]
    block_domains: Vec<String>,
    /// Comma-separated kinds of requests no page is to make, to save traffic: image,
    /// media, font, stylesheet, script, xhr (which includes `fetch()`), ping, other.
    /// A session's own `blocked_resource_types` replaces this list.
    #[arg(long, value_delimiter = ',', value_name = "TYPES")]
    block_resource_types: Vec<ResourceType>,
    /// A service to ask where each session's traffic leaves (through its proxy, or
    /// directly without one), so that generated profiles get the time zone and
    /// language of that place instead of New York's. It is sent a GET and has to
    /// answer with JSON that names a `timezone` and a `country_code`. Without this
    /// option nothing is asked of anyone.
    #[arg(long, env = "GUISE_EXIT_LOOKUP_URL", value_name = "URL")]
    exit_lookup_url: Option<String>,
    /// A PEM file of certificate authorities to trust, besides the public ones, for
    /// the certificate an `https://` proxy presents: the authority a proxy of your own
    /// was issued its certificate by. It says nothing about the sites pages visit.
    #[arg(long, env = "GUISE_PROXY_CA_FILE", value_name = "FILE", value_parser = path_arg())]
    proxy_ca_file: Option<PathBuf>,
}

/// Stops with a message about something the command line asked for that cannot be done.
fn refuse(reason: impl std::fmt::Display) -> ! {
    eprintln!("error: {reason}");
    std::process::exit(2);
}

impl RuntimeArgs {
    /// Checks everything that can be checked before a browser is started, and builds the
    /// pool that will start them. An unsafe or impossible setup should not run at all.
    fn into_pool(self, bind: SocketAddr, access: AccessOptions) -> (BrowserPool, AccessPolicy) {
        let access = AccessPolicy::new(
            bind,
            AccessOptions {
                profile_root: self.profile_root,
                // An environment variable that is set but empty names no directory.
                upload_root: self.upload_root.filter(|dir| !dir.as_os_str().is_empty()),
                allow_local_urls: self.allow_local_urls,
                ..access
            },
        )
        .unwrap_or_else(|reason| refuse(reason));

        if let Some(root) = access.upload_root() {
            tracing::info!(root = %root.display(), "pages can be given the files in this directory");
        }

        // A browser that was named has to be there. Finding that out only when the
        // first session is created, or quietly running some other browser, would be
        // worse than not starting.
        let browser_path =
            requested_browser_path(self.browser_path.as_deref()).unwrap_or_else(|err| refuse(err));

        // An environment variable that is set but empty names no file.
        let proxy_ca_file = self
            .proxy_ca_file
            .filter(|file| !file.as_os_str().is_empty());
        let proxy_trust = match &proxy_ca_file {
            Some(file) => match TlsTrust::with_authorities_in(file) {
                Ok(trust) => {
                    tracing::info!(
                        file = %file.display(),
                        authorities = trust.added(),
                        "https:// proxies may also present certificates from the authorities in this file"
                    );
                    trust
                }
                Err(reason) => refuse(format!(
                    "--proxy-ca-file {} cannot be used: {reason}",
                    file.display()
                )),
            },
            None => TlsTrust::public(),
        };

        let exit_locator = match self.exit_lookup_url.as_deref().map(ExitLocator::new) {
            Some(Ok(locator)) => {
                let locator = locator.trusting_proxies_of(proxy_trust.clone());
                tracing::info!(
                    service = locator.service(),
                    "generated profiles take their time zone and language from where each session's traffic leaves"
                );
                Some(Arc::new(locator))
            }
            Some(Err(reason)) => refuse(format!("--exit-lookup-url cannot be used: {reason}")),
            None => None,
        };

        let pool = BrowserPool::new(PoolConfig {
            executable_path: browser_path,
            allow_stock_chromium: self.allow_stock_chromium,
            isolation_mode: self.isolation.into(),
            max_browsers: self.max_browsers,
            max_contexts_per_browser: self.max_contexts_per_browser,
            max_browser_age: Duration::from_secs(self.max_browser_age_secs),
            acquire_timeout: Duration::from_secs(self.acquire_timeout_secs),
            headless: !self.headed,
            low_memory_mode: true,
            no_sandbox: self.no_sandbox,
            default_proxy_policy: ProxyPolicy {
                blocked_domains: self.block_domains,
                ..Default::default()
            },
            default_blocked_resources: self.block_resource_types,
            max_session_file_bytes: self.max_session_files_mb * 1024 * 1024,
            exit_locator,
            proxy_trust,
        });
        (pool, access)
    }
}

/// Accepts any path, the empty one included: an environment variable that is set but
/// empty means "not given", which the default path parser would reject as a missing
/// value.
fn path_arg() -> impl clap::builder::TypedValueParser<Value = PathBuf> {
    use clap::builder::TypedValueParser;
    clap::builder::OsStringValueParser::new().map(PathBuf::from)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    // An MCP client reads every line of standard output as a protocol message, so
    // under `mcp` the log goes to standard error, without the colours a terminal would
    // get unless it is one.
    let over_stdio = matches!(cli.command, Commands::Mcp { .. });
    let (log, colours) = if over_stdio {
        use std::io::IsTerminal;
        let stderr = std::io::stderr;
        (BoxMakeWriter::new(stderr), stderr().is_terminal())
    } else {
        (BoxMakeWriter::new(std::io::stdout), true)
    };
    let logging = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(log);
    if colours {
        logging.init();
    } else {
        logging.with_ansi(false).init();
    }

    match cli.command {
        Commands::Doctor { browser_path } => {
            let host = Platform::current_host();
            // The same choice `serve` makes: a browser that was named is the one reported
            // on, and a path that cannot be used is the finding, not a reason to go and
            // look for another browser.
            let resolved = resolve_browser_binary(browser_path.as_deref());
            let hint = match &resolved {
                Err(PoolError::BrowserNotFound) => "No Chromium binary found. Install fingerprint-chromium and set GUISE_BROWSER_PATH.".to_string(),
                Err(err) => err.to_string(),
                Ok(c) if c.kind == BrowserKind::StockChromium => {
                    "Stock Chrome/Chromium detected: `--fingerprint` switches will be ignored! Install fingerprint-chromium (recommended) or pass `--allow-stock-chromium` for non-stealth testing.".to_string()
                }
                Ok(_) => "Patched fingerprint-chromium binary verified and ready.".to_string(),
            };
            let detected = resolved.ok();
            let ready = detected
                .as_ref()
                .is_some_and(|c| c.supports_fingerprint_switches);

            let report = serde_json::json!({
                "host_os": host,
                "arch": std::env::consts::ARCH,
                "browser": detected,
                "ready": ready,
                "hint": hint,
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
        }

        Commands::Profile {
            seed,
            platform,
            timezone,
            locale,
            max_display_pixels,
            show_args,
        } => {
            let options = GenerateOptions {
                seed,
                platform: platform.map(Into::into),
                timezone,
                locale,
                max_display_pixels,
                ..Default::default()
            };
            if let Err(reason) = options.validate() {
                eprintln!("error: {reason}");
                std::process::exit(2);
            }
            let profile = ProfileGenerator::generate(options);
            let issues = validate_coherence(&profile, Platform::current_host());
            let mut out = serde_json::json!({
                "profile": profile,
                "coherence_issues": issues,
            });
            if show_args {
                // As this machine would start it: each system is told the language of
                // the browser in its own way.
                let host = HostOs::current();
                let args = to_chromium_args(
                    &profile,
                    &LaunchArgOptions {
                        host,
                        headless: true,
                        remote_debugging_port: 0,
                        user_data_dir: "/tmp/guise-preview".to_string(),
                        proxy_server: Some("http://127.0.0.1:18080".to_string()),
                        low_memory_mode: true,
                        no_sandbox: false,
                        // The flags a dedicated browser gets, which is the default mode.
                        single_identity: true,
                        // Previewed for fingerprint-chromium, which needs no such flag.
                        automation_flag: false,
                    },
                );
                out["chromium_args"] = serde_json::json!(args);
                // On Linux the language is in the environment and not among the arguments.
                let environment: serde_json::Map<String, serde_json::Value> =
                    launch_environment(&profile, host)
                        .into_iter()
                        .map(|(name, value)| (name, value.into()))
                        .collect();
                if !environment.is_empty() {
                    out["chromium_env"] = environment.into();
                }
            }
            println!("{}", serde_json::to_string_pretty(&out)?);
        }

        Commands::Serve {
            bind,
            api_token,
            allow_unauthenticated,
            session_idle_ttl_secs,
            runtime,
        } => {
            let (pool, access) = runtime.into_pool(
                bind,
                AccessOptions {
                    api_token,
                    allow_unauthenticated,
                    ..Default::default()
                },
            );
            server::run_server(
                bind,
                pool,
                Duration::from_secs(session_idle_ttl_secs),
                access,
            )
            .await?;
        }

        Commands::Mcp {
            session_idle_ttl_secs,
            runtime,
        } => {
            // Nothing listens on the network here; the address only says so to the
            // access rules, which are left with what a session may reach on this machine.
            let nowhere = SocketAddr::from(([127, 0, 0, 1], 0));
            let (pool, access) = runtime.into_pool(nowhere, AccessOptions::default());
            server::run_mcp_stdio(pool, Duration::from_secs(session_idle_ttl_secs), access).await;
            // Reading standard input occupies a thread that cannot be interrupted, and
            // returning would wait for it: for a line the client is never going to send.
            std::process::exit(0);
        }
    }

    Ok(())
}
