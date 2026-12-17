#![deny(unsafe_code)]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use buzz_job_receiver::bind::{bind_job, BindConfig};
use buzz_job_receiver::load_controller_keys;
use buzz_job_receiver::order_up::{OrderUpAuth, OrderUpClient};
use buzz_job_receiver::relay::{serve, RelayConfig};
use buzz_job_receiver::store::GrantStore;
use buzz_sdk::job_events::{issuance, MAX_GRANT_LIFETIME_SECS};
use clap::{Parser, Subcommand};
use nostr::{PublicKey, Timestamp};
use serde_json::json;
use tokio::sync::watch;

#[derive(Debug, Parser)]
#[command(
    name = "buzz-job-receiver",
    about = "Hosted NIP-JE kind-24211 job-event issuer and durable Order Up receiver"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print the hex public key of the controller key file.
    Pubkey {
        #[arg(long, env = "BUZZ_JOB_CONTROLLER_KEY_FILE")]
        key_file: PathBuf,
    },
    /// Issue or recover one durable single-project job grant before launch.
    Issue {
        #[arg(long, env = "BUZZ_JOB_ISSUANCE_DIR")]
        state_dir: PathBuf,
        #[arg(long, env = "BUZZ_JOB_CONTROLLER_KEY_FILE")]
        key_file: PathBuf,
        /// Path to a JSON file encoding `buzz_sdk::job_events::issuance::Binding`, or `-` for stdin.
        #[arg(long)]
        binding_file: PathBuf,
        /// Grant lifetime in seconds (must be 1..=MAX_GRANT_LIFETIME_SECS).
        #[arg(long, default_value_t = MAX_GRANT_LIFETIME_SECS)]
        lifetime_secs: u64,
    },
    /// Issue a durable grant and register it with buzz-sandbox-manager via Op::JobBind.
    Bind {
        #[arg(long, env = "BUZZ_JOB_ISSUANCE_DIR")]
        state_dir: PathBuf,
        #[arg(long, env = "BUZZ_JOB_CONTROLLER_KEY_FILE")]
        key_file: PathBuf,
        #[arg(long, env = "BUZZ_RELAY_URL")]
        relay_url: String,
        #[arg(long, env = "BUZZ_RELAY_ADDR")]
        relay_addr: Option<String>,
        /// 64-hex (or npub) public key of the sandbox manager.
        #[arg(long, env = "BUZZ_SANDBOX_MANAGER_PUBKEY")]
        manager_pubkey: String,
        /// Path to a JSON file encoding `buzz_sdk::job_events::issuance::Binding`, or `-` for stdin.
        #[arg(long)]
        binding_file: PathBuf,
        /// Grant lifetime in seconds (must be 1..=MAX_GRANT_LIFETIME_SECS).
        #[arg(long, default_value_t = MAX_GRANT_LIFETIME_SECS)]
        lifetime_secs: u64,
        /// Seconds to wait for the sandbox manager's terminal Done reply.
        #[arg(long, default_value_t = 60)]
        timeout_secs: u64,
        /// Disable per-launch tool isolation on the bound sandbox (isolated by default).
        #[arg(long, default_value_t = false)]
        no_isolated: bool,
    },
    /// Subscribe to kind-24211 observations, commit durably to Order Up, and publish signed acks.
    Serve {
        #[arg(long, env = "BUZZ_JOB_ISSUANCE_DIR")]
        state_dir: PathBuf,
        #[arg(long, env = "BUZZ_JOB_CONTROLLER_KEY_FILE")]
        key_file: PathBuf,
        #[arg(long, env = "BUZZ_RELAY_URL")]
        relay_url: String,
        #[arg(long, env = "BUZZ_RELAY_ADDR")]
        relay_addr: Option<String>,
        #[arg(
            long,
            env = "ORDER_UP_SERVER_API",
            default_value = "http://127.0.0.1:8741"
        )]
        order_up_url: String,
        /// Scoped observer=gate bearer token file (0600/0400). Mutually exclusive with --loopback-local.
        #[arg(long, env = "ORDER_UP_OBSERVER_TOKEN_FILE")]
        token_file: Option<PathBuf>,
        /// Use loopback X-Order-Up-Local header when running without a scoped observer token file.
        #[arg(long, default_value_t = false)]
        loopback_local: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::Pubkey { key_file } => {
            let keys = load_controller_keys(&key_file)?;
            println!("{}", keys.public_key().to_hex());
            Ok(())
        }
        Command::Issue {
            state_dir,
            key_file,
            binding_file,
            lifetime_secs,
        } => {
            let keys = load_controller_keys(&key_file)?;
            let binding = read_binding_json(&binding_file)?;
            let store = GrantStore::open_or_create(&state_dir)?;
            let now = Timestamp::now().as_secs();
            let (slot, issued) = store.issue(&keys, &binding, now, lifetime_secs)?;
            let tag = issued
                .grant
                .to_tag()
                .context("encoding signed scope grant tag")?
                .to_vec();
            let out = json!({
                "owner": keys.public_key().to_hex(),
                "producer": issued.binding.producer.to_hex(),
                "scope": issued.binding.scope,
                "grant_tag": tag,
                "issued_at": issued.issued_at,
                "expires_at": issued.grant.expires_at,
                "slot": slot,
            });
            println!("{}", serde_json::to_string(&out)?);
            Ok(())
        }
        Command::Bind {
            state_dir,
            key_file,
            relay_url,
            relay_addr,
            manager_pubkey,
            binding_file,
            lifetime_secs,
            timeout_secs,
            no_isolated,
        } => {
            let keys = load_controller_keys(&key_file)?;
            let manager =
                PublicKey::parse(manager_pubkey.trim()).context("parsing --manager-pubkey")?;
            let binding = read_binding_json(&binding_file)?;
            let store = GrantStore::open_or_create(&state_dir)?;
            let res = bind_job(
                &keys,
                &store,
                &binding,
                &BindConfig {
                    relay: RelayConfig {
                        relay_url,
                        relay_addr,
                    },
                    manager,
                    lifetime_secs,
                    isolated: !no_isolated,
                    timeout: Duration::from_secs(timeout_secs),
                },
            )
            .await?;
            let out = json!({
                "ok": true,
                "slot": res.slot,
                "issued_at": res.issued_at,
                "expires_at": res.expires_at,
            });
            println!("{}", serde_json::to_string(&out)?);
            Ok(())
        }
        Command::Serve {
            state_dir,
            key_file,
            relay_url,
            relay_addr,
            order_up_url,
            token_file,
            loopback_local,
        } => {
            ensure!(
                token_file.is_some() ^ loopback_local,
                "specify exactly one of --token-file or --loopback-local"
            );
            let auth = match token_file {
                Some(path) => OrderUpAuth::BearerTokenFile(path),
                None => OrderUpAuth::LoopbackLocal,
            };
            let keys = load_controller_keys(&key_file)?;
            let store = GrantStore::open_or_create(&state_dir)?;
            let order_up = OrderUpClient::new(&order_up_url, auth)?;
            let (tx, rx) = watch::channel(false);
            #[cfg(unix)]
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .context("installing SIGTERM handler")?;
            tokio::spawn(async move {
                let ctrl_c = tokio::signal::ctrl_c();
                #[cfg(unix)]
                {
                    tokio::select! {
                        _ = ctrl_c => {}
                        _ = sigterm.recv() => {}
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = ctrl_c.await;
                }
                let _ = tx.send(true);
            });
            serve(
                keys,
                store,
                order_up,
                RelayConfig {
                    relay_url,
                    relay_addr,
                },
                rx,
            )
            .await
        }
    }
}

fn read_binding_json(binding_file: &Path) -> Result<issuance::Binding> {
    const MAX_BINDING_INPUT: u64 = 16 * 1024;
    let raw = if binding_file.as_os_str() == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .take(MAX_BINDING_INPUT + 1)
            .read_to_string(&mut buf)
            .context("reading binding from stdin")?;
        ensure!(
            buf.len() as u64 <= MAX_BINDING_INPUT,
            "binding input exceeds maximum size"
        );
        buf
    } else {
        let mut buf = String::new();
        fs::File::open(binding_file)
            .with_context(|| format!("opening binding file {}", binding_file.display()))?
            .take(MAX_BINDING_INPUT + 1)
            .read_to_string(&mut buf)
            .with_context(|| format!("reading binding file {}", binding_file.display()))?;
        ensure!(
            buf.len() as u64 <= MAX_BINDING_INPUT,
            "binding file {} exceeds maximum size",
            binding_file.display()
        );
        buf
    };
    serde_json::from_str(&raw).context("parsing issuance::Binding JSON")
}
