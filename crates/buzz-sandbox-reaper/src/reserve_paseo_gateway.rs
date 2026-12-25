//! Operator-only entry point. It has no relay request or workload launch path.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use buzz_session_control::RefusalCode;
use nostr::PublicKey;

use crate::manager::{Developer, ManagerConfig};
use crate::paseo::{DaemonSecrets, Failed};

#[derive(clap::Args)]
pub struct Args {
    /// The same JSON configuration used by the target session manager.
    #[arg(
        long,
        env = "BUZZ_SANDBOX_MANAGER_CONFIG",
        default_value = "/etc/buzz-sandbox-manager/config.json"
    )]
    config: PathBuf,
    /// The developer ID from the manager configuration.
    #[arg(long)]
    developer: String,
    /// The developer's configured owner public key (64 lowercase hex).
    #[arg(long)]
    owner_pubkey: String,
    /// Validate an existing bound reservation or daemon without writing a Secret.
    #[arg(long, conflicts_with = "adopt_legacy_gateway")]
    check: bool,
    /// Adopt only the legacy key independently verified for this developer and owner.
    #[arg(long)]
    adopt_legacy_gateway: Option<PublicKey>,
    /// The target manager's Buzz relay URL.
    #[arg(long, env = "BUZZ_RELAY_URL")]
    relay_url: String,
}

fn configured_developer<'a>(
    config: &'a ManagerConfig,
    id: &str,
    owner: &str,
) -> Result<&'a Developer> {
    anyhow::ensure!(config.paseo_daemons(), "hosted Paseo daemons are disabled");
    let key = PublicKey::from_hex(owner)
        .ok()
        .filter(|key| key.to_hex() == owner)
        .context("expected an owner public key in lowercase hex")?;
    let developer = config
        .developer(&key)
        .filter(|developer| developer.id == id)
        .context("developer and owner do not match the manager configuration")?;
    Ok(developer)
}

/// Reserve the identity in Kubernetes and print only its public key.
pub async fn run(args: Args) -> Result<()> {
    let text = std::fs::read_to_string(&args.config)
        .with_context(|| format!("read config {}", args.config.display()))?;
    let config = ManagerConfig::parse(&text)?;
    let developer = configured_developer(&config, &args.developer, &args.owner_pubkey)?;
    let key = tokio::time::timeout(Duration::from_secs(45), async {
        let client = kube::Client::try_default()
            .await
            .context("build Kubernetes client")?;
        let secrets = DaemonSecrets::new(client, config.paseo_relay_endpoint(), &args.relay_url)
            .map_err(|failure| anyhow::anyhow!("Paseo daemons: {failure}"))?;
        let key = if args.check {
            secrets
                .enrollment_gateway(developer)
                .await
                .and_then(|key| key.ok_or(Failed(RefusalCode::GatewayNotReserved)))
        } else {
            secrets
                .reserve_gateway(developer, args.adopt_legacy_gateway)
                .await
        };
        key.map_err(|failure| {
            anyhow::anyhow!("could not validate or reserve the Paseo gateway ({failure})")
        })
    })
    .await
    .context("Paseo gateway reservation timed out")??;
    println!("{}", key.to_hex());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reservation_requires_hosted_paseo_and_a_matching_configured_pair() {
        let key = nostr::Keys::generate().public_key().to_hex();
        let mut config = json!({
            "version": 1,
            "checkpoint_bucket": "fixture-checkpoints",
            "developers": {
                "dev": {
                    "namespace": "buzz-agent-staging-dev",
                    "owner_pubkey": key,
                    "profile_secret_arn": "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf"
                }
            }
        });
        let parse = |value: &serde_json::Value| ManagerConfig::parse(&value.to_string()).unwrap();
        assert!(configured_developer(&parse(&config), "dev", &key).is_err());
        config["paseo_daemons"] = json!(true);
        let enabled = parse(&config);
        assert!(configured_developer(&enabled, "other", &key).is_err());
        let other = nostr::Keys::generate().public_key().to_hex();
        assert!(configured_developer(&enabled, "dev", &other).is_err());
        assert_eq!(
            configured_developer(&enabled, "dev", &key).unwrap().id,
            "dev"
        );
    }
}
