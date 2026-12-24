//! The daemon Secret's allowlisted environment and public pairing reply.

use super::*;

const PAIRING_FIELDS: &[(&str, &str)] = &[
    ("password", "PASEO_PASSWORD"),
    ("server_id", "PASEO_SERVER_ID"),
    ("daemon_keypair", "PASEO_DAEMON_KEYPAIR"),
];
pub(super) const GATEWAY_KEY: &str = "BUZZ_PRIVATE_KEY";

pub(super) fn read_env(secret: &Secret) -> Result<BTreeMap<String, String>, Failed> {
    secret.data.as_ref().map_or_else(
        || Ok(BTreeMap::new()),
        |data| {
            data.iter()
                .map(|(key, value)| {
                    String::from_utf8(value.0.clone())
                        .map(|value| (key.clone(), value))
                        .map_err(|_| Failed(RefusalCode::InvalidSecret))
                })
                .collect()
        },
    )
}

/// Generate pairing only for a new runtime Secret and use its reserved gateway.
/// Malformed existing fields fail closed. `work_accounts` replaces
/// [`WORK_ACCOUNTS_KEY`], and `None` removes it.
pub(super) fn daemon_env(
    profile: &Value,
    agents: &Value,
    work_accounts: Option<&str>,
    prior: Option<BTreeMap<String, String>>,
    gateway: &nostr::SecretKey,
) -> Result<BTreeMap<String, String>, Failed> {
    let existing = prior.is_some();
    let mut env = prior.unwrap_or_default();
    if env.keys().any(|key| {
        !PAIRING_FIELDS.iter().any(|(_, name)| name == key)
            && !MODEL_TOKENS.iter().any(|(_, name)| name == key)
            && key != "codex_login"
            && key != AGENTS_KEY
            && key != WORK_ACCOUNTS_KEY
            && key != GATEWAY_KEY
            && key != GIT_READ_TOKEN_KEY
            && key != VIA_PROFILE_KEY
            && key != OP_TOKEN_KEY
    }) {
        return Err(Failed(RefusalCode::UnsupportedSecretKey));
    }
    if existing {
        // A partial Secret cannot identify which generated identity the owner
        // paired or delegated. Repair must never silently replace any part.
        if PAIRING_FIELDS
            .iter()
            .any(|(_, key)| !env.contains_key(*key))
            || !env.contains_key(GATEWAY_KEY)
        {
            return Err(Failed(RefusalCode::InvalidPairing));
        }
    } else {
        let generated = generate()?;
        for (field, key) in PAIRING_FIELDS {
            let value = if *field == "daemon_keypair" {
                generated[field].to_string()
            } else {
                generated[field].as_str().unwrap_or_default().to_owned()
            };
            env.insert((*key).to_owned(), value);
        }
        env.insert(GATEWAY_KEY.to_owned(), gateway.to_secret_hex());
    }
    read_tokens(&env)?;
    match (env.get(VIA_PROFILE_KEY), env.get(OP_TOKEN_KEY)) {
        (None, None) => {}
        (Some(profile), Some(token)) if valid_via_pair(profile, token) => {}
        _ => return Err(Failed(RefusalCode::InvalidDaemonViaPair)),
    }
    // Validate the saved values, including public/secret key consistency.
    pairing(&env, RELAY_ENDPOINT)?;
    env.insert(AGENTS_KEY.to_owned(), agents.to_string());
    match work_accounts {
        Some(accounts) => env.insert(WORK_ACCOUNTS_KEY.to_owned(), accounts.to_owned()),
        None => env.remove(WORK_ACCOUNTS_KEY),
    };
    // Never publish a staged grant. Preserve the last activated grant across
    // profile-write and activation retries, including ordinary profile edits.
    if profile.get("codex_login").is_none() {
        env.remove("codex_login");
    }
    for (field, variable) in MODEL_TOKENS {
        env.remove(*variable);
        if let Some(token) = profile["models"][field].as_str() {
            env.insert((*variable).to_owned(), token.to_owned());
        }
    }
    Ok(env)
}

/// Whether a daemon credential is set. Reports presence only, never the value.
fn present(env: &BTreeMap<String, String>, key: &str) -> bool {
    env.get(key).is_some_and(|value| !value.is_empty())
}

pub(super) fn pairing(env: &BTreeMap<String, String>, endpoint: &str) -> Result<Value, Failed> {
    let text = |key: &str| {
        env.get(key)
            .map(String::as_str)
            .ok_or(Failed(RefusalCode::InvalidPairing))
    };
    let password = text("PASEO_PASSWORD")?;
    let server_id = text("PASEO_SERVER_ID")?;
    if !URL_SAFE_NO_PAD
        .decode(password)
        .is_ok_and(|raw| raw.len() == 32)
        || server_id
            .strip_prefix("srv_")
            .is_none_or(|id| !URL_SAFE_NO_PAD.decode(id).is_ok_and(|raw| raw.len() == 9))
    {
        return Err(Failed(RefusalCode::InvalidPairing));
    }
    let pair: Value = serde_json::from_str(text("PASEO_DAEMON_KEYPAIR")?)
        .map_err(|_| Failed(RefusalCode::InvalidPairing))?;
    let secret: [u8; 32] = pair["secretKeyB64"]
        .as_str()
        .and_then(|secret| STANDARD.decode(secret).ok())
        .and_then(|raw| raw.try_into().ok())
        .ok_or(Failed(RefusalCode::InvalidPairing))?;
    if pair != keypair(&secret) {
        return Err(Failed(RefusalCode::InvalidPairing));
    }
    let key = super::identity::parse_gateway(text(GATEWAY_KEY)?)?;
    let mut reply = json!({
        "password": password,
        "server_id": server_id,
        "offer_url": offer_url(server_id, pair["publicKeyB64"].as_str().unwrap_or_default(), endpoint),
        "gateway_pubkey": nostr::Keys::new(key).public_key().to_hex(),
        "credential_presence": {
            "github_read_token": present(env, GIT_READ_TOKEN_KEY),
            "via_profile": present(env, VIA_PROFILE_KEY),
            "op_token": present(env, OP_TOKEN_KEY),
        },
    });
    add_owners(&mut reply["credential_presence"], env)?;
    Ok(reply)
}
