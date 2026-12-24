//! `buzz paseo setup`: onboard a developer to their Paseo daemon from the CLI.
//!
//! 1. Ask the manager for the stored profile (`profile`).
//! 2. Collect only what is missing: a complete profile for a new developer, a
//!    Claude subscription token if the assistant has none, replacements with
//!    `--update`, and the optional Paseo GitHub read token when the daemon is
//!    first created.
//! 3. Enroll when anything changed or no daemon exists yet. The manager keeps
//!    stored values that the request leaves out, and creates the daemon.
//! 4. Grant the daemon's gateway key for 90 days, with the hosted channel
//!    permissions the owner chose (or those of the current grant).
//! 5. Show a pairing link and QR code carrying the password on stderr only.

use buzz_session_control::Op;
use nostr::PublicKey;
use serde_json::{json, Map, Value};
use zeroize::Zeroizing;

use super::profile::{self, Collected, Local, Prompt};
use super::{pairing, Manager, ENROLL_BUDGET, PROFILE_BUDGET, REFUSED};
use crate::client::BuzzClient;
use crate::error::CliError;

pub(super) struct Options {
    pub developer: Option<String>,
    pub local: Local,
    pub update: bool,
    /// Replace the agents' signing key (implies an update).
    pub replace_signing_key: bool,
    pub github_api: String,
    /// Create the agents' signing key (`ssh-keygen` in production).
    pub keygen: profile::Keygen,
    /// Add its public half to GitHub (`gh` in production).
    pub add_key: fn(&mut dyn Prompt, &str) -> bool,
    /// Channels to keep the gateway out of.
    pub exclude: Vec<String>,
    pub skip_channel_sharing: bool,
    /// The team channel a later import creates, which an exclusion may name
    /// before it exists.
    pub pending_channel: Option<String>,
    /// Hold the journal lock through enrollment and record the exact signed grant.
    pub renewal_journal: Option<super::renewal::Journal>,
    pub expected_gateway: Option<PublicKey>,
    /// Owner actions the grant delegates; `None` keeps the current grant's.
    pub gateway_permissions: Option<buzz_sdk::gateway::Permissions>,
}

pub(super) struct Outcome {
    /// Public JSON for stdout: no credential or password.
    pub report: Value,
    pub offer_url: String,
    pub password: Zeroizing<String>,
}

/// Parse the daemon-only update independently of the worker profile.
fn collect_via_pair(
    profile: Option<String>,
    token: Option<String>,
    inline: bool,
) -> Result<Option<(Value, Value)>, CliError> {
    use std::io::Read;
    let pair = match (profile, token) {
        (None, None) => None,
        (Some(profile), Some(token)) if profile == "CLEAR" && token == "CLEAR" => {
            Some((Value::Null, Value::Null))
        }
        (Some(profile), Some(token)) if profile == "CLEAR" || token == "CLEAR" => {
            return Err(CliError::Usage(
                "enter CLEAR in both Paseo via fields".into(),
            ));
        }
        (Some(profile), Some(token)) if inline => {
            profile::validate_via(&profile)?;
            Some((json!(profile), json!(token)))
        }
        (Some(path), Some(token)) => {
            let mut profile = String::new();
            std::fs::File::open(path)
                .and_then(|file| file.take(65_537).read_to_string(&mut profile))
                .map_err(|_| CliError::Usage("could not read the Paseo via TOML file".into()))?;
            if profile.len() > 65_536 {
                return Err(CliError::Usage(
                    "the Paseo via TOML file exceeds 64 KiB".into(),
                ));
            }
            Some((json!(profile), json!(token)))
        }
        _ => {
            return Err(CliError::Usage(
                "provide both Paseo via profile and vault token".into(),
            ))
        }
    };
    Ok(pair)
}

/// Read manager capability and reservation state before handling credentials.
pub(super) async fn preflight(manager: &Manager) -> Result<Value, CliError> {
    let described = manager.call(Op::Profile, json!({}), PROFILE_BUDGET).await?;
    if described["paseo_enabled"] == false {
        return Err(CliError::Other(
            "Paseo is not enabled on this Sandbox manager; ask an operator to enable it".into(),
        ));
    }
    if described["paseo_gateway_reserved"] == false {
        return Err(CliError::Other(
            "Ask an operator to reserve and admit your hosted Paseo gateway, then run setup again"
                .into(),
        ));
    }
    Ok(described)
}

/// The command's consumed preparation boundary: syntax is already parsed,
/// but credential/configuration semantics must wait for reservation preflight.
pub(super) async fn prepare(
    manager: &Manager,
    inputs: Option<&mut profile::Inputs>,
    inline: bool,
) -> Result<Value, CliError> {
    let described = preflight(manager).await?;
    if let Some(inputs) = inputs {
        inputs.validate_mode(inline)?;
    }
    Ok(described)
}

#[cfg(test)]
pub(super) async fn run(
    client: &BuzzClient,
    manager: &Manager,
    prompt: &mut dyn Prompt,
    options: Options,
) -> Result<Outcome, CliError> {
    let described = preflight(manager).await?;
    run_with_profile(client, manager, prompt, options, described).await
}

pub(super) async fn run_with_profile(
    client: &BuzzClient,
    manager: &Manager,
    prompt: &mut dyn Prompt,
    options: Options,
    described: Value,
) -> Result<Outcome, CliError> {
    let disconnect_chatgpt = prompt.disconnect_chatgpt();
    let chatgpt_login = prompt.chatgpt_login(
        &client.keys().public_key().to_hex(),
        client.relay_url(),
        &manager.manager.to_hex(),
    )?;
    if disconnect_chatgpt && chatgpt_login.is_some() {
        return Err(CliError::Usage(
            "choose either ChatGPT sign-in or disconnect".into(),
        ));
    }
    let developer = described["developer"]
        .as_str()
        .map(str::to_owned)
        .or(options.developer)
        .ok_or_else(|| {
            CliError::Usage(
                "this Sandbox manager does not report your developer ID; rerun with \
                 --developer <id> (your key in the Terraform `developers` map)"
                    .into(),
            )
        })?;
    let mut base = Map::new();
    base.insert("version".into(), json!(1));
    base.insert(
        "owner_pubkey".into(),
        json!(client.keys().public_key().to_hex()),
    );
    base.insert("developer".into(), json!(developer));

    let stored = &described["profile"];
    let shared_login = stored["codex_login"] == true;
    let collected = if stored.is_null() {
        Some(
            profile::new_profile(
                prompt,
                base.clone(),
                &options.local,
                &options.github_api,
                options.keygen,
            )
            .await?,
        )
    } else if options.update || options.replace_signing_key {
        let keygen = options.replace_signing_key.then_some(options.keygen);
        Some(
            profile::updated_profile(
                prompt,
                base.clone(),
                &options.github_api,
                &options.local,
                keygen,
            )
            .await?,
        )
    } else if !shared_login
        && !has_model(stored, "claude_oauth_token")
        && !has_model(stored, "codex_access_token")
    {
        // A saved ChatGPT login needs no additional assistant token.
        profile::assistant_token(prompt, base.clone(), has_model(stored, "anthropic_api_key"))?
    } else {
        None
    };
    let has_daemon = described.get("paseo").is_some_and(Value::is_object);
    let mut git_owner = String::new();
    let git_token = if !has_daemon || options.update {
        prompt.note(profile::PASEO_GIT_HELP);
        git_owner = profile::resource_owner(prompt, "paseo_github_owner")?;
        let token = prompt.secret(
            "paseo_github_read_token",
            "Paseo GitHub read token (Enter to skip)",
        )?;
        if token
            .as_deref()
            .is_some_and(|token| token != "CLEAR" && !token.starts_with("github_pat_"))
        {
            return Err(CliError::Usage(
                "the Paseo GitHub read token must be a fine-grained token (github_pat_...)".into(),
            ));
        }
        if token.is_none() && !git_owner.is_empty() {
            return Err(CliError::Usage(
                "Enter a daemon token or CLEAR for this owner".into(),
            ));
        }
        token
    } else {
        None
    };

    let mut daemon_via = None;
    if !has_daemon || options.update {
        prompt.note("Paseo via uses a dedicated read-only vault. Never reuse the Sandbox profile or token. Enter both values; leave both blank to preserve them. Enter CLEAR for both to remove them.");
        let profile = prompt.secret(
            "paseo_via_profile",
            "Paseo via TOML file path (Enter to skip; CLEAR to remove)",
        )?;
        let token = prompt.secret(
            "paseo_op_token",
            "Paseo vault service account token (Enter to skip)",
        )?;
        daemon_via = collect_via_pair(profile, token, prompt.inline_via())?;
    }
    let mut enrolled = false;
    let mut signing_key_to_add = None;
    let response = if collected.is_some()
        || git_token.is_some()
        || daemon_via.is_some()
        || disconnect_chatgpt
        || chatgpt_login.is_some()
        // Profile presence alone cannot confirm activation or publication.
        // Retry from the stored grant before pairing or starting a team.
        || shared_login
        || !has_daemon
    {
        let Collected {
            profile,
            signing_public,
        } = collected.unwrap_or(Collected {
            profile: Value::Object(base),
            signing_public: None,
        });
        let mut payload = json!({ "profile": profile });
        if let Some(login) = chatgpt_login {
            payload["codex_login"] = login;
        }
        if disconnect_chatgpt {
            payload["codex_login"] = Value::Null;
        }
        if let Some(token) = git_token {
            payload["paseo"] = json!({ "github_read_token": if token == "CLEAR" { Value::Null } else { json!(token) } });
            if !git_owner.is_empty() {
                payload["paseo"]["github_owner"] = json!(git_owner);
            }
        }
        if let Some((profile, token)) = daemon_via {
            if payload.get("paseo").is_none() {
                payload["paseo"] = json!({});
            }
            payload["paseo"]["via_profile"] = profile;
            payload["paseo"]["op_token"] = token;
        }
        let response = manager
            .call(Op::Enroll, payload, ENROLL_BUDGET)
            .await
            .map_err(|error| match (&error, &signing_public) {
                // A lost reply may hide a stored profile whose new key never
                // reached GitHub; a replacement key recovers either way.
                (CliError::Other(text), Some(_)) if !text.starts_with(REFUSED) => {
                    CliError::Other(format!(
                        "{text}. If the manager stored your profile anyway, run \
                     `buzz paseo setup --replace-signing-key`"
                    ))
                }
                _ => error,
            })?;
        enrolled = true;
        if let Some(public) = signing_public {
            if !(options.add_key)(prompt, &public) {
                signing_key_to_add = Some(public);
            }
        }
        response
    } else {
        described
    };
    let (public, secret) = pairing(&response).map_err(|_| {
        CliError::Other(
            "the Sandbox manager returned no Paseo pairing; rerun setup, or ask an operator \
             to check the daemon Secret"
                .into(),
        )
    })?;
    let gateway = public["gateway_pubkey"]
        .as_str()
        .and_then(|key| PublicKey::from_hex(key).ok())
        .ok_or_else(super::unavailable)?;
    // Setup must retire submitted credentials even if the later relay step fails.
    let gateway_changed = options
        .expected_gateway
        .is_some_and(|expected| expected != gateway);
    let published = async {
        if gateway_changed {
            return Err(CliError::Other(
                "Gateway changed. Review its permissions before retrying setup.".into(),
            ));
        }
        let event = super::super::gateway::prepare_grant(
            client,
            gateway,
            buzz_sdk::gateway::MAX_DELEGATION_SECS,
            options.gateway_permissions,
        )
        .await?;
        // This explicit setup approves only this signed anchor. Record it before
        // sending so a committed grant with a lost reply remains recoverable.
        if let Some(journal) = &options.renewal_journal {
            journal.enroll(client, manager, &event)?;
        }
        let grant = super::super::gateway::publish_signed(client, event).await?;
        if let Some(journal) = &options.renewal_journal {
            journal.confirm_enrollment()?;
        }
        let channels = if options.skip_channel_sharing {
            super::channels::admission(client, gateway).await?
        } else {
            super::channels::share(
                client,
                gateway,
                &options.exclude,
                options.pending_channel.as_deref(),
            )
            .await?
        };
        Ok::<_, CliError>((grant, channels))
    }
    .await;
    let (grant, channels, gateway_pending) = match published {
        Ok((grant, channels)) => (
            serde_json::from_str::<Value>(&grant).unwrap_or(Value::String(grant)),
            channels,
            false,
        ),
        Err(_) if enrolled => (Value::Null, json!({"admitted": false}), true),
        Err(error) => return Err(error),
    };
    let offer_url = public["offer_url"].as_str().unwrap_or_default().to_owned();
    Ok(Outcome {
        report: json!({
            "developer": developer,
            "enrolled": enrolled,
            "codex_login_reauth": response["codex_login_reauth"] == true,
            "codex_login_pending": response["codex_login_pending"] == true,
            "gateway_pubkey": public["gateway_pubkey"],
            "server_id": public["server_id"],
            "offer_url": offer_url,
            "grant": grant,
            "gateway_pending": gateway_pending,
            "gateway_changed": gateway_changed,
            "channels": channels,
            "signing_key_to_add": signing_key_to_add,
        }),
        offer_url,
        password: secret.password,
    })
}

fn has_model(summary: &Value, key: &str) -> bool {
    summary["models"]
        .as_array()
        .is_some_and(|models| models.iter().any(|model| model == key))
}

/// Show the pairing on the interactive terminal: QR code, link, password.
pub(super) fn show_pairing(outcome: &Outcome) {
    eprintln!("\nYour Paseo daemon is ready. In the Paseo app, scan this code or open the link:");
    // Pairing was validated before setup returned this outcome.
    if let Some(link) = super::connect_link(&outcome.offer_url, &outcome.password) {
        if let Some(code) = super::qr(&link) {
            eprintln!("{}", code.as_str());
        }
        eprintln!("Link: {}", link.as_str());
    }
    super::print_password(&outcome.password);
    let channels = &outcome.report["channels"];
    if channels["admitted"] == false {
        eprintln!(
            "Your daemon is not a community member yet, so it has no channels. Ask a relay admin to run:\n  {}\nthen rerun `buzz paseo setup`.",
            channels["admin_command"].as_str().unwrap_or_default()
        );
    } else {
        let count = |key: &str| channels[key].as_array().map_or(0, Vec::len);
        eprintln!(
            "Shared {} new workspace channel(s) with your daemon ({} already shared, {} excluded).",
            count("added"),
            count("already_present"),
            count("excluded")
        );
    }
    eprintln!("Renew the daemon's access within 90 days. Choose Run setup in Ghost Kitchen Setup on your personal Paseo host, or rerun `buzz paseo setup` with your owner key.\n");
}

/// Fail after reporting when any channel refused the gateway, so a rerun is
/// visibly needed.
pub(super) fn outcome(report: &Value) -> Result<(), CliError> {
    if report["codex_login_reauth"] == true {
        return Err(CliError::Other(
            "Profile saved. Sign in to ChatGPT again before retrying setup.".into(),
        ));
    }
    if report["codex_login_pending"] == true {
        return Err(CliError::Other("Profile saved. ChatGPT setup incomplete. Retry `buzz paseo setup --update` with blank fields. No new sign-in needed.".into()));
    }
    if report["gateway_changed"] == true {
        return Err(CliError::Other(
            "Profile saved. Gateway changed. Review its permissions before retrying setup.".into(),
        ));
    }
    if report["gateway_pending"] == true {
        return Err(CliError::Other("Profile saved. Gateway setup incomplete. Retry setup without resubmitting credentials.".into()));
    }
    let failed = report["channels"]["failed"].as_array().map_or(0, Vec::len);
    if failed == 0 {
        return Ok(());
    }
    Err(CliError::Other(format!(
        "{failed} channel(s) could not be shared with your daemon; fix the cause and rerun `buzz paseo setup`"
    )))
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;
