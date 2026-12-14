mod server;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use guise_pool::{BrowserPool, PoolConfig, discover_chromium_binary};
use guise_profile::{
    GenerateOptions, LaunchArgOptions, Platform, ProfileGenerator, to_chromium_args,
    validate_coherence,
};
use guise_proxy::ProxyPolicy;
use tracing_subscriber::EnvFilter;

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

#[derive(Debug, Subcommand)]
enum Commands {
    /// Inspect host environment and detect Chromium / fingerprint-chromium binaries.
    Doctor,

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
        /// Also print the emitted fingerprint-chromium CLI flags.
        #[arg(long)]
        show_args: bool,
    },

    /// Start the HTTP/JSON control server for AI Agent & scraping clusters.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: SocketAddr,
        #[arg(long, env = "GUISE_BROWSER_PATH")]
        browser_path: Option<PathBuf>,
        #[arg(long, default_value_t = 4)]
        max_browsers: usize,
        #[arg(long, default_value_t = 16)]
        max_contexts_per_browser: usize,
        #[arg(long, default_value_t = 1800)]
        max_browser_age_secs: u64,
        /// Launch Chromium with visible windows instead of `--headless=new`.
        #[arg(long)]
        headed: bool,
        /// Pass `--no-sandbox` (useful in unprivileged Linux containers).
        #[arg(long)]
        no_sandbox: bool,
        /// Comma-separated domain suffixes to block at the local proxy layer.
        #[arg(long, value_delimiter = ',')]
        block_domains: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Doctor => {
            let host = Platform::current_host();
            let detected = discover_chromium_binary();
            let report = serde_json::json!({
                "host_os": host,
                "arch": std::env::consts::ARCH,
                "browser_binary": detected.as_ref().map(|p| p.display().to_string()),
                "ready": detected.is_some(),
                "hint": if detected.is_none() {
                    "Set GUISE_BROWSER_PATH to a fingerprint-chromium or Chromium binary."
                } else {
                    "Chromium binary discovered."
                }
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
        }

        Commands::Profile {
            seed,
            platform,
            timezone,
            locale,
            show_args,
        } => {
            let profile = ProfileGenerator::generate(GenerateOptions {
                seed,
                platform: platform.map(Into::into),
                timezone,
                locale,
                ..Default::default()
            });
            let issues = validate_coherence(&profile, Platform::current_host());
            let mut out = serde_json::json!({
                "profile": profile,
                "coherence_issues": issues,
            });
            if show_args {
                let args = to_chromium_args(
                    &profile,
                    &LaunchArgOptions {
                        headless: true,
                        remote_debugging_port: 9222,
                        user_data_dir: "/tmp/guise-preview".to_string(),
                        proxy_server: Some("http://127.0.0.1:18080".to_string()),
                        low_memory_mode: true,
                        no_sandbox: false,
                    },
                );
                out["chromium_args"] = serde_json::json!(args);
            }
            println!("{}", serde_json::to_string_pretty(&out)?);
        }

        Commands::Serve {
            bind,
            browser_path,
            max_browsers,
            max_contexts_per_browser,
            max_browser_age_secs,
            headed,
            no_sandbox,
            block_domains,
        } => {
            let pool = BrowserPool::new(PoolConfig {
                executable_path: browser_path,
                max_browsers,
                max_contexts_per_browser,
                max_browser_age: Duration::from_secs(max_browser_age_secs),
                headless: !headed,
                low_memory_mode: true,
                no_sandbox,
                default_proxy_policy: ProxyPolicy {
                    blocked_domains: block_domains,
                    ..Default::default()
                },
            });
            server::run_server(bind, pool).await?;
        }
    }

    Ok(())
}
