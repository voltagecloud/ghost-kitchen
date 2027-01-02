//! Per-developer Paseo daemons (`voltage/remote-agents.md` §Paseo): the
//! pairing fields kept only in the narrow Kubernetes Secret that the
//! developer's daemon reads its environment from, and
//! the pairing offer the Paseo apps open.
//!
//! The daemon has less access than the developer's Sandboxes: it reads only
//! this Secret, never the profile, and the Secret holds only the pairing, the
//! developer's registered agents, native assistant tokens, the owner's hosted
//! work account subscription tokens and the reserved gateway key. Nothing
//! here logs a value, and no failure label quotes one.

use std::collections::{BTreeMap, BTreeSet};

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use curve25519_dalek::montgomery::MontgomeryPoint;
use k8s_openapi::api::core::v1::Secret;
use kube::{
    api::{ListParams, PostParams},
    Api,
};
use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::manager::Developer;
use crate::mobile_launch::{self, Registration, CHANNEL_ANNOTATION, DATA_KEY};
use buzz_sdk::sharing::policy::ManagedGateway;
use buzz_session_control::RefusalCode;
use futures_util::{stream, StreamExt, TryStreamExt};

/// The namespace every developer's daemon runs in (Terraform `buzz-paseo`).
pub const NAMESPACE: &str = "buzz-paseo";
/// The default Paseo relay endpoint: served next to the Buzz relay, always
/// over TLS. `paseo_relay_endpoint` in the manager config overrides it.
pub const RELAY_ENDPOINT: &str = "relay.example.invalid:443";
/// The Paseo web app that opens a pairing offer.
const APP_BASE_URL: &str = "https://app.paseo.sh";
/// Writes before a concurrent writer's conflict is reported.
const WRITE_ATTEMPTS: usize = 3;
/// Registrations one developer's daemon lists, as the mention listener caps
/// them.
const MAX_AGENTS: usize = 64;
/// Registrations read to build that list. Some are left out (another relay,
/// invalid data), so the read is wider than the list, and still bounded.
const MAX_LISTED: usize = 4 * MAX_AGENTS;
/// Maximum configured daemon identities read during one shared admission.
pub(crate) const MAX_DAEMON_IDENTITIES: usize = 64;
/// Number of developer identity lookups in flight per shared admission.
const DAEMON_READ_CONCURRENCY: usize = 8;
/// The daemon's provider list; only legacy entries include `channel`.
pub const AGENTS_KEY: &str = "BUZZ_PASEO_AGENTS";
/// The owner's work accounts the daemon's assistant may use, with their
/// subscription tokens ([`crate::work_accounts::hosted_accounts`]). Absent
/// while no account has one.
pub const WORK_ACCOUNTS_KEY: &str = "BUZZ_PASEO_WORK_ACCOUNTS";
/// Developer-supplied fine-grained, selected-repository read-only Git token.
/// This narrow Secret key is explicitly mapped to GITHUB_READ_TOKEN by the pod.
pub const GIT_READ_TOKEN_KEY: &str = "github_read_token";
/// Daemon-only via profile Secret key.
pub const VIA_PROFILE_KEY: &str = "via_profile";
/// Dedicated daemon vault service-account token Secret key.
pub const OP_TOKEN_KEY: &str = "op_token";

/// Separately encrypted daemon credentials. Never part of the worker profile.
pub struct DaemonCredentials {
    pub(crate) git: Option<GitReadToken>,
    github_owner: String,
    via: Option<Option<(Zeroizing<String>, Zeroizing<String>)>>,
}

impl DaemonCredentials {
    /// Omission preserves credentials; two nulls clear via; partial pairs fail closed.
    pub fn parse(value: Option<&Value>) -> Result<Option<Self>, Failed> {
        let Some(value) = value else { return Ok(None) };
        let object = value
            .as_object()
            .filter(|object| {
                !object.is_empty()
                    && object.keys().all(|key| {
                        [
                            "github_owner",
                            GIT_READ_TOKEN_KEY,
                            VIA_PROFILE_KEY,
                            OP_TOKEN_KEY,
                        ]
                        .contains(&key.as_str())
                    })
            })
            .ok_or(Failed(RefusalCode::InvalidDaemonCredentials))?;
        let git = object
            .get(GIT_READ_TOKEN_KEY)
            .map(GitReadToken::parse_value)
            .transpose()?;
        let via = match (object.get(VIA_PROFILE_KEY), object.get(OP_TOKEN_KEY)) {
            (None, None) => None,
            (Some(Value::Null), Some(Value::Null)) => Some(None),
            (Some(Value::String(profile)), Some(Value::String(token)))
                if valid_via_pair(profile, token) =>
            {
                Some(Some((
                    Zeroizing::new(profile.clone()),
                    Zeroizing::new(token.clone()),
                )))
            }
            _ => return Err(Failed(RefusalCode::InvalidDaemonViaPair)),
        };
        let github_owner = match object.get("github_owner") {
            None => String::new(),
            Some(Value::String(owner))
                if git.is_some() && crate::profile::is_github_login(owner) =>
            {
                owner.to_ascii_lowercase()
            }
            _ => return Err(Failed(RefusalCode::InvalidDaemonCredentials)),
        };
        Ok(Some(Self {
            git,
            via,
            github_owner,
        }))
    }
}

fn valid_via_pair(profile: &str, token: &str) -> bool {
    !profile.trim().is_empty()
        && profile.len() <= 64 * 1024
        && !profile.contains('\0')
        && toml::from_str::<toml::Value>(profile).is_ok()
        && !token.is_empty()
        && token.len() <= 8192
        && token.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Owner-encrypted daemon-only token change; never part of the Sandbox profile.
pub enum GitReadToken {
    /// Replace the daemon-only token.
    Set(Zeroizing<String>),
    /// Remove the daemon-only token.
    Remove,
}

impl GitReadToken {
    fn parse_value(token: &Value) -> Result<Self, Failed> {
        if token.is_null() {
            return Ok(Self::Remove);
        }
        let token = token
            .as_str()
            .filter(|token| valid_git_read_token(token))
            .ok_or(Failed(RefusalCode::InvalidGitReadToken))?;
        Ok(Self::Set(Zeroizing::new(token.to_owned())))
    }
}

// The existing Secret projection carries a single PAT until an owner is
// added. The empty key is reserved for the optional legacy default.
fn read_tokens(env: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>, Failed> {
    let Some(raw) = env.get(GIT_READ_TOKEN_KEY) else {
        return Ok(BTreeMap::new());
    };
    if valid_git_read_token(raw) {
        return Ok(BTreeMap::from([(String::new(), raw.clone())]));
    }
    let tokens: BTreeMap<String, String> =
        serde_json::from_str(raw).map_err(|_| Failed(RefusalCode::InvalidGitReadToken))?;
    if raw.len() > 16384
        || tokens.is_empty()
        || tokens.iter().any(|(owner, token)| {
            (!owner.is_empty()
                && (!crate::profile::is_github_login(owner)
                    || owner != &owner.to_ascii_lowercase()))
                || !valid_git_read_token(token)
        })
    {
        return Err(Failed(RefusalCode::InvalidGitReadToken));
    }
    Ok(tokens)
}

fn update_git(
    env: &mut BTreeMap<String, String>,
    credentials: &DaemonCredentials,
) -> Result<(), Failed> {
    let Some(change) = &credentials.git else {
        return Ok(());
    };
    let mut tokens = read_tokens(env)?;
    match change {
        GitReadToken::Set(token) if valid_git_read_token(token) => {
            tokens.insert(credentials.github_owner.clone(), token.to_string());
        }
        GitReadToken::Set(_) => return Err(Failed(RefusalCode::InvalidGitReadToken)),
        GitReadToken::Remove => {
            tokens.remove(&credentials.github_owner);
        }
    }
    if tokens.is_empty() {
        env.remove(GIT_READ_TOKEN_KEY);
    } else {
        let raw = if tokens.len() == 1 && tokens.contains_key("") {
            tokens[""].clone()
        } else {
            json!(tokens).to_string()
        };
        if raw.len() > 16384 {
            return Err(Failed(RefusalCode::InvalidGitReadToken));
        }
        env.insert(GIT_READ_TOKEN_KEY.into(), raw);
    }
    Ok(())
}

fn add_owners(presence: &mut Value, env: &BTreeMap<String, String>) -> Result<(), Failed> {
    // Status treats an empty legacy field as absent. Writes still require valid credentials.
    if env.get(GIT_READ_TOKEN_KEY).is_some_and(String::is_empty) {
        return Ok(());
    }
    let mut tokens = read_tokens(env)?;
    presence["github_read_token"] = json!(tokens.remove("").is_some());
    if !tokens.is_empty() {
        presence["github_owners"] = json!(tokens.keys().collect::<Vec<_>>());
    }
    Ok(())
}

fn valid_git_read_token(token: &str) -> bool {
    token.starts_with("github_pat_")
        && (12..=4096).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// The profile's model tokens the daemon's own agent may use, by the
/// variable it reads. No other profile credential reaches the daemon.
const MODEL_TOKENS: &[(&str, &str)] = &[
    ("claude_oauth_token", "CLAUDE_CODE_OAUTH_TOKEN"),
    ("codex_access_token", "CODEX_ACCESS_TOKEN"),
];
/// Provider IDs the daemon image defines itself; an agent never takes one.
const RESERVED_IDS: &[&str] = &[
    "acp",
    "antigravity",
    "claude",
    "codex",
    "copilot",
    "cursor",
    "hoplite",
    "mistral-vibe",
    "muse",
    "omp",
    "opencode",
    "pi",
];
/// Longest agent ID and label the manager derives.
const MAX_ID: usize = 32;
const MAX_LABEL: usize = 64;

/// Why generating the pairing or writing the daemon Secret failed: a stable
/// [`RefusalCode`], safe to log and to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failed(pub RefusalCode);

impl Failed {
    /// Bounded metric/logging label for this failure.
    pub fn label(&self) -> &'static str {
        self.0.metric_label()
    }
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.as_str())
    }
}

/// A Paseo relay endpoint as the daemon and the apps take it: `host:port`,
/// with no scheme, path or credentials.
pub fn is_relay_endpoint(endpoint: &str) -> bool {
    endpoint.rsplit_once(':').is_some_and(|(host, port)| {
        !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
            && port.parse::<u16>().is_ok_and(|port| port != 0)
    })
}

/// New pairing fields: a password of 32 random bytes, a server ID as Paseo's
/// own generator makes it (`srv_` and 9 random bytes, base64url), and a NaCl
/// box keypair.
pub fn generate() -> Result<Value, Failed> {
    let mut password = Zeroizing::new([0u8; 32]);
    let mut server_id = [0u8; 9];
    let mut secret = Zeroizing::new([0u8; 32]);
    for bytes in [&mut password[..], &mut server_id[..], &mut secret[..]] {
        getrandom::fill(bytes).map_err(|_| Failed(RefusalCode::NoRandomness))?;
    }
    Ok(json!({
        "password": URL_SAFE_NO_PAD.encode(*password),
        "server_id": format!("srv_{}", URL_SAFE_NO_PAD.encode(server_id)),
        "daemon_keypair": keypair(&secret),
    }))
}

/// tweetnacl's `box.keyPair.fromSecretKey`, in the daemon's
/// `daemon-keypair.json` shape: the public key is X25519 of the clamped
/// secret and the base point, and the secret is kept unclamped.
fn keypair(secret: &[u8; 32]) -> Value {
    let public = MontgomeryPoint::mul_base_clamped(*secret);
    json!({
        "v": 2,
        "publicKeyB64": STANDARD.encode(public.as_bytes()),
        "secretKeyB64": STANDARD.encode(secret),
    })
}

/// The URL the daemon's `encodeOfferToFragmentUrl` builds for its
/// `ConnectionOfferV2`: the offer JSON, keys in the schema's order, as
/// unpadded base64url after `#offer=`. The relay is always TLS.
pub fn offer_url(server_id: &str, daemon_public_key: &str, relay_endpoint: &str) -> String {
    let offer = format!(
        r#"{{"v":2,"serverId":{},"daemonPublicKeyB64":{},"relay":{{"endpoint":{},"useTls":true}}}}"#,
        Value::from(server_id),
        Value::from(daemon_public_key),
        Value::from(relay_endpoint),
    );
    format!("{APP_BASE_URL}/#offer={}", URL_SAFE_NO_PAD.encode(offer))
}

#[path = "paseo_env.rs"]
mod environment;
use environment::{daemon_env, pairing, read_env};
#[path = "paseo_identity.rs"]
mod identity;

fn label_from_tiers(tiers: [Option<&str>; 3], agent: &str) -> String {
    let named = tiers
        .into_iter()
        .flatten()
        .map(str::trim)
        .rfind(|name| !name.is_empty() && !name.chars().any(char::is_control));
    match named {
        Some(name) => name.chars().take(MAX_LABEL).collect(),
        None => format!("Agent {}", &agent[..8]),
    }
}

/// The agent's display name from its desktop launch, the last tier winning
/// as in the launch precedence, or a name from its key.
pub(crate) fn label(payload: &Value, agent: &str) -> String {
    label_from_tiers(
        [
            payload
                .pointer("/env_vars/BUZZ_ACP_DISPLAY_NAME")
                .and_then(Value::as_str),
            payload
                .pointer("/launch/policy_env/BUZZ_ACP_DISPLAY_NAME")
                .and_then(Value::as_str),
            payload
                .pointer("/launch/env/BUZZ_ACP_DISPLAY_NAME")
                .and_then(Value::as_str),
        ],
        agent,
    )
}

struct BorrowedKey<'de>(std::borrow::Cow<'de, str>);

impl<'de> serde::Deserialize<'de> for BorrowedKey<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = BorrowedKey<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object key")
            }
            fn visit_borrowed_str<E: serde::de::Error>(
                self,
                v: &'de str,
            ) -> Result<Self::Value, E> {
                Ok(BorrowedKey(std::borrow::Cow::Borrowed(v)))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(BorrowedKey(std::borrow::Cow::Owned(v.to_owned())))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(BorrowedKey(std::borrow::Cow::Owned(v)))
            }
        }
        deserializer.deserialize_str(Visitor)
    }
}

#[derive(Default)]
struct OptString(Option<String>);

impl<'de> serde::Deserialize<'de> for OptString {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = OptString;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OptString(Some(v.to_owned())))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(OptString(Some(v)))
            }
            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptString(None))
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptString(None))
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptString(None))
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptString(None))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptString(None))
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptString(None))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(OptString(None))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(OptString(None))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Default)]
struct DisplayNameEnv(Option<String>);

impl<'de> serde::Deserialize<'de> for DisplayNameEnv {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = DisplayNameEnv;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut name = None;
                while let Some(key) = map.next_key::<BorrowedKey<'de>>()? {
                    if key.0 == "BUZZ_ACP_DISPLAY_NAME" {
                        name = map.next_value::<OptString>()?.0;
                    } else {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(DisplayNameEnv(name))
            }
            fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(DisplayNameEnv(None))
            }
            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(DisplayNameEnv(None))
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(DisplayNameEnv(None))
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(DisplayNameEnv(None))
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(DisplayNameEnv(None))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(DisplayNameEnv(None))
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(DisplayNameEnv(None))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(DisplayNameEnv(None))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Default)]
struct PaseoLaunch {
    policy_env: Option<String>,
    env: Option<String>,
}

impl<'de> serde::Deserialize<'de> for PaseoLaunch {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = PaseoLaunch;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = PaseoLaunch::default();
                while let Some(key) = map.next_key::<BorrowedKey<'de>>()? {
                    match key.0.as_ref() {
                        "policy_env" => out.policy_env = map.next_value::<DisplayNameEnv>()?.0,
                        "env" => out.env = map.next_value::<DisplayNameEnv>()?.0,
                        _ => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(out)
            }
            fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(PaseoLaunch::default())
            }
            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(PaseoLaunch::default())
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(PaseoLaunch::default())
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(PaseoLaunch::default())
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(PaseoLaunch::default())
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(PaseoLaunch::default())
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(PaseoLaunch::default())
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(PaseoLaunch::default())
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Default)]
struct PaseoPayload {
    relay_url: Option<String>,
    env_vars_name: Option<String>,
    policy_env_name: Option<String>,
    launch_env_name: Option<String>,
}

impl<'de> serde::Deserialize<'de> for PaseoPayload {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = PaseoPayload;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = PaseoPayload::default();
                while let Some(key) = map.next_key::<BorrowedKey<'de>>()? {
                    match key.0.as_ref() {
                        "relay_url" => out.relay_url = map.next_value::<OptString>()?.0,
                        "env_vars" => out.env_vars_name = map.next_value::<DisplayNameEnv>()?.0,
                        "launch" => {
                            let launch = map.next_value::<PaseoLaunch>()?;
                            out.policy_env_name = launch.policy_env;
                            out.launch_env_name = launch.env;
                        }
                        _ => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(out)
            }
            fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(PaseoPayload::default())
            }
            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(PaseoPayload::default())
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(PaseoPayload::default())
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(PaseoPayload::default())
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(PaseoPayload::default())
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(PaseoPayload::default())
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(PaseoPayload::default())
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(PaseoPayload::default())
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PaseoRegistration {
    version: u32,
    owner: nostr::PublicKey,
    agent: nostr::PublicKey,
    relay: String,
    payload: PaseoPayload,
    #[serde(default)]
    routes: Vec<buzz_session_control::work_accounts::Entry>,
    #[serde(default)]
    policy: buzz_session_control::work_accounts::ListPolicy,
    #[serde(default)]
    automatic: Option<crate::auto_routing::Setting>,
    #[serde(default)]
    cross_provider: bool,
    #[serde(default)]
    level: Option<String>,
    #[serde(default)]
    data_tier: Option<buzz_session_control::work_accounts::DataTier>,
}

/// `label` as an ID the daemon accepts, `^[a-z][a-z0-9-]*$`.
fn slug(label: &str) -> String {
    let mut slug = String::new();
    for c in label.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(MAX_ID);
    let slug = slug.trim_end_matches('-');
    match slug.chars().next() {
        Some(c) if c.is_ascii_lowercase() => slug.to_owned(),
        Some(_) => format!("agent-{slug}"),
        None => "agent".to_owned(),
    }
}

/// A validated registration. The optional channel is frozen legacy metadata.
#[derive(Clone)]
struct AgentEntry {
    label: String,
    agent: String,
    legacy_channel: Option<String>,
    created_at: Option<k8s_openapi::apimachinery::pkg::apis::meta::v1::Time>,
}

/// Keep legacy IDs computed only among legacy registrations. New IDs depend
/// on their own key, except that a short-key collision expands both keys.
fn agent_list(mut entries: Vec<AgentEntry>) -> Value {
    entries.sort_by(|a, b| match (&a.legacy_channel, &b.legacy_channel) {
        (Some(_), Some(_)) => {
            (&a.label, &a.agent, &a.legacy_channel).cmp(&(&b.label, &b.agent, &b.legacy_channel))
        }
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => {
            (&a.created_at, &a.agent, &a.label).cmp(&(&b.created_at, &b.agent, &b.label))
        }
    });
    // Shared namespaces can contain registrations by several owners for one
    // agent. Choose one deterministically before assigning IDs or applying
    // the cap: prefer legacy metadata, then the ordering above.
    let mut agents = BTreeSet::new();
    entries.retain(|entry| agents.insert(entry.agent.clone()));
    let mut used: BTreeSet<String> = RESERVED_IDS.iter().map(|id| (*id).to_owned()).collect();
    let mut legacy_ids = BTreeMap::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.legacy_channel.is_some())
    {
        let mut id = slug(&entry.label);
        if used.contains(&id) {
            id = format!("{id}-{}", &entry.agent[..8]);
        }
        if used.contains(&id) {
            id = format!("{}-{}", slug(&entry.label), entry.agent);
        }
        used.insert(id.clone());
        legacy_ids.insert(entry.agent.clone(), id);
    }
    // Count before truncation: even a collision beyond the cap must expand
    // both keys, independently of timestamp and input ordering.
    let mut short_ids = BTreeMap::<String, usize>::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.legacy_channel.is_none())
    {
        let id = format!("{}-{}", slug(&entry.label), &entry.agent[..8]);
        *short_ids.entry(id).or_default() += 1;
    }
    Value::Array(
        entries
            .into_iter()
            .take(MAX_AGENTS)
            .map(|entry| {
                let id = match legacy_ids.get(&entry.agent) {
                    Some(id) => id.clone(),
                    None => {
                        let short = format!("{}-{}", slug(&entry.label), &entry.agent[..8]);
                        if used.contains(&short) || short_ids[&short] > 1 {
                            format!("{}-{}", slug(&entry.label), entry.agent)
                        } else {
                            short
                        }
                    }
                };
                let mut value = json!({"id": id, "label": entry.label, "agent": entry.agent});
                if let Some(channel) = entry.legacy_channel {
                    value["channel"] = channel.into();
                }
                value
            })
            .collect(),
    )
}

/// A label for a Kubernetes error. The error itself is never logged.
fn error_label(error: &kube::Error) -> RefusalCode {
    match error {
        kube::Error::Api(status) if status.code == 403 => RefusalCode::Forbidden,
        kube::Error::Api(status) if status.code == 404 => RefusalCode::NamespaceNotFound,
        kube::Error::Api(_) => RefusalCode::Rejected,
        _ => RefusalCode::Unavailable,
    }
}

/// Custody for each developer's reservation and active daemon in one Secret.
pub struct DaemonSecrets {
    client: kube::Client,
    namespace: String,
    relay_endpoint: String,
    /// The manager's Buzz relay, normalized: the daemon lists only agents
    /// registered on it.
    buzz_relay: String,
    /// Serializes listing the registrations with writing the Secret, so a
    /// slower writer never replaces a newer agent list.
    lock: tokio::sync::Mutex<()>,
}

impl DaemonSecrets {
    /// Secrets in [`NAMESPACE`], through the manager's Kubernetes client.
    /// Offers name `relay_endpoint`; the agent list names only agents
    /// registered on `buzz_relay`, the manager's own relay.
    pub fn new(
        client: kube::Client,
        relay_endpoint: &str,
        buzz_relay: &str,
    ) -> Result<Self, Failed> {
        if !is_relay_endpoint(relay_endpoint) {
            return Err(Failed(RefusalCode::InvalidRelayEndpoint));
        }
        let buzz_relay = mobile_launch::relay_endpoint(buzz_relay)
            .map_err(|_| Failed(RefusalCode::InvalidRelayUrl))?;
        Ok(Self {
            client,
            namespace: NAMESPACE.to_owned(),
            relay_endpoint: relay_endpoint.to_owned(),
            buzz_relay,
            lock: tokio::sync::Mutex::new(()),
        })
    }

    /// The manager's Buzz relay, normalized.
    pub fn buzz_relay(&self) -> &str {
        &self.buzz_relay
    }

    /// Compare the projected grant without exposing it in profile status.
    pub async fn login_published(&self, developer: &Developer, expected: &Value) -> bool {
        let api: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let Ok(identity) = self.identity(&api, developer).await else {
            return false;
        };
        identity
            .active
            .as_ref()
            .and_then(|secret| read_env(secret).ok())
            .and_then(|env| serde_json::from_str::<Value>(env.get("codex_login")?).ok())
            .as_ref()
            == Some(expected)
    }

    /// Report whether a gateway exists and return pairing for an active daemon.
    pub async fn status(&self, developer: &Developer) -> Result<(bool, Option<Value>), Failed> {
        let api: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let identity = self.identity(&api, developer).await?;
        Ok((
            identity.gateway.is_some(),
            identity.pairing(&self.relay_endpoint)?,
        ))
    }

    /// The developer's daemon Secret, as the Terraform Deployment names it.
    pub fn name(developer: &str) -> String {
        format!("paseo-daemon-{developer}")
    }

    /// Valid registrations on the manager's relay, including agents that
    /// have never launched in a channel. Legacy entries come first; others
    /// are capped by registration creation time, then key.
    async fn agents(&self, developer: &Developer) -> Result<Value, Failed> {
        let api: Api<Secret> = Api::namespaced(self.client.clone(), &developer.namespace);
        let list = api
            .list(
                &ListParams::default()
                    .labels(mobile_launch::SELECTOR)
                    .limit(MAX_LISTED as u32),
            )
            .await
            .map_err(|_| Failed(RefusalCode::RegistrationsUnavailable))?;
        let unread = list.items.len() > MAX_LISTED
            || list
                .metadata
                .continue_
                .as_ref()
                .is_some_and(|c| !c.is_empty());
        let entries: Vec<_> = list
            .items
            .iter()
            .take(MAX_LISTED)
            .filter_map(|secret| self.entry(secret, &developer.namespace))
            .collect();
        if unread || entries.len() > MAX_AGENTS {
            tracing::warn!(
                developer = %developer.id,
                listed = entries.len(),
                unread,
                limit = MAX_AGENTS,
                "Paseo agent list shortened: the developer has too many launch registrations"
            );
        }
        Ok(agent_list(entries))
    }

    /// One valid registration, with its optional frozen legacy channel.
    fn entry(&self, secret: &Secret, namespace: &str) -> Option<AgentEntry> {
        if secret.metadata.namespace.as_deref() != Some(namespace) {
            return None;
        }
        let raw = secret.data.as_ref()?.get(DATA_KEY)?;
        let parsed: PaseoRegistration = serde_json::from_slice(&raw.0).ok()?;
        let relay = parsed
            .payload
            .relay_url
            .as_deref()
            .and_then(|url| mobile_launch::relay_endpoint(url).ok())?;
        let saved = Registration {
            version: parsed.version,
            owner: parsed.owner,
            agent: parsed.agent,
            relay: parsed.relay,
            payload: Value::Null,
            routes: parsed.routes,
            policy: parsed.policy,
            automatic: parsed.automatic,
            cross_provider: parsed.cross_provider,
            level: parsed.level,
            data_tier: parsed.data_tier,
            mode: None,
        };
        let valid = saved.supported()
            && mobile_launch::labelled(secret, &saved)
            && saved.relay == self.buzz_relay
            && relay == self.buzz_relay
            && secret.metadata.name.as_deref()
                == Some(Registration::name(saved.owner, saved.agent, &saved.relay).as_str());
        if !valid {
            return None;
        }
        let legacy_channel = secret
            .metadata
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.get(CHANNEL_ANNOTATION))
            .filter(|channel| mobile_launch::is_channel_id(channel))
            .cloned();
        let agent = saved.agent.to_hex();
        Some(AgentEntry {
            label: label_from_tiers(
                [
                    parsed.payload.env_vars_name.as_deref(),
                    parsed.payload.policy_env_name.as_deref(),
                    parsed.payload.launch_env_name.as_deref(),
                ],
                &agent,
            ),
            agent,
            legacy_channel,
            created_at: secret.metadata.creation_timestamp.clone(),
        })
    }

    /// Save `secret`, created or replacing `prior` at its resourceVersion.
    async fn save(
        &self,
        api: &Api<Secret>,
        prior: Option<&Secret>,
        mut secret: Secret,
        name: &str,
        developer: &Developer,
    ) -> Result<bool, Failed> {
        secret.type_ = Some("Opaque".into());
        secret.metadata.name = Some(name.into());
        secret.metadata.namespace = Some(self.namespace.clone());
        let mut labels = prior
            .and_then(|prior| prior.metadata.labels.clone())
            .unwrap_or_default();
        labels.extend(BTreeMap::from([
            (
                "app.kubernetes.io/managed-by".to_owned(),
                "buzz-sandbox-manager".to_owned(),
            ),
            (identity::DEVELOPER_LABEL.to_owned(), developer.id.clone()),
        ]));
        secret.metadata.labels = Some(labels);
        let mut annotations = prior
            .and_then(|prior| prior.metadata.annotations.clone())
            .unwrap_or_default();
        annotations.extend(secret.metadata.annotations.take().unwrap_or_default());
        annotations.insert(identity::OWNER_ANNOTATION.into(), developer.owner.to_hex());
        // Kubernetes may retain resourceVersion for an identical PUT. Every
        // successful write must fence older in-flight writes, including an
        // explicit clearance of a credential that is already absent.
        let revision = prior
            .and_then(|prior| prior.metadata.annotations.as_ref())
            .and_then(|annotations| annotations.get("buzz.voltage.cloud/write-revision"))
            .map(|value| value.parse::<u64>())
            .transpose()
            .map_err(|_| Failed(RefusalCode::InvalidWriteRevision))?
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(Failed(RefusalCode::InvalidWriteRevision))?;
        annotations.insert(
            "buzz.voltage.cloud/write-revision".into(),
            revision.to_string(),
        );
        secret.metadata.annotations = Some(annotations);
        let saved = match prior {
            Some(prior) => {
                let version = prior
                    .metadata
                    .resource_version
                    .clone()
                    .ok_or(Failed(RefusalCode::MissingResourceVersion))?;
                secret.metadata.resource_version = Some(version);
                api.replace(name, &PostParams::default(), &secret).await
            }
            None => api.create(&PostParams::default(), &secret).await,
        };
        match saved {
            Ok(_) => Ok(true),
            Err(kube::Error::Api(status)) if status.code == 409 => Ok(false),
            Err(error) => Err(Failed(error_label(&error))),
        }
    }

    /// Create the developer's Secret, or replace it at the resourceVersion
    /// just read, preserving pairing and gateway identity while updating model
    /// tokens and current registrations. A conflict with a concurrent writer is
    /// retried a bounded number of times.
    #[cfg(test)]
    pub async fn write(&self, developer: &Developer, profile: &Value) -> Result<Value, Failed> {
        let gateway = self
            .enrollment_gateway(developer)
            .await?
            .ok_or(Failed(RefusalCode::GatewayNotReserved))?;
        self.write_with_credentials(developer, profile, None, gateway)
            .await
    }

    /// Write the dedicated Git token only into the daemon Secret.
    pub async fn write_with_credentials(
        &self,
        developer: &Developer,
        profile: &Value,
        credentials: Option<&DaemonCredentials>,
        expected_gateway: nostr::PublicKey,
    ) -> Result<Value, Failed> {
        self.write_profile(developer, profile, credentials, expected_gateway, false)
            .await
    }

    /// Called only after broker activation, still under the enrollment lock.
    pub async fn publish_login(
        &self,
        developer: &Developer,
        profile: &Value,
        gateway: nostr::PublicKey,
    ) -> Result<(), Failed> {
        self.write_profile(developer, profile, None, gateway, true)
            .await
            .map(|_| ())
    }

    async fn write_profile(
        &self,
        developer: &Developer,
        profile: &Value,
        credentials: Option<&DaemonCredentials>,
        expected_gateway: nostr::PublicKey,
        activated: bool,
    ) -> Result<Value, Failed> {
        let _serialized = self.lock.lock().await;
        let api: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let name = Self::name(&developer.id);
        if !crate::enroll::profile_matches(developer, profile) {
            return Err(Failed(RefusalCode::ProfileBindingMismatch));
        }
        for _ in 0..WRITE_ATTEMPTS {
            let identity = self.identity(&api, developer).await?;
            let gateway = identity
                .gateway
                .ok_or(Failed(RefusalCode::GatewayNotReserved))?;
            let public = nostr::Keys::new(gateway.clone()).public_key();
            if expected_gateway != public {
                return Err(Failed(RefusalCode::GatewayReservationChanged));
            }
            let existing = identity.active.as_ref().map(read_env).transpose()?;
            let work_accounts = self.work_accounts(developer).await?;
            let mut env = daemon_env(
                profile,
                &self.agents(developer).await?,
                work_accounts.as_deref().map(String::as_str),
                existing,
                &gateway,
            )?;
            if activated {
                // Only the validated, revocable broker metadata belongs in
                // the file projection. Never serialize the enrollment input.
                crate::profile::validate(profile)
                    .map_err(|_| Failed(RefusalCode::InvalidProfile))?;
                let grant = profile
                    .get("codex_login")
                    .ok_or(Failed(RefusalCode::MissingLogin))?;
                env.insert("codex_login".into(), grant.to_string());
            }
            if let Some(credentials) = credentials {
                update_git(&mut env, credentials)?;
            }
            if let Some(via) = credentials.and_then(|credentials| credentials.via.as_ref()) {
                match via {
                    Some((profile, token)) => {
                        env.insert(VIA_PROFILE_KEY.into(), profile.to_string());
                        env.insert(OP_TOKEN_KEY.into(), token.to_string());
                    }
                    None => {
                        env.remove(VIA_PROFILE_KEY);
                        env.remove(OP_TOKEN_KEY);
                    }
                }
            }
            let pairing = pairing(&env, &self.relay_endpoint)?;
            let secret = Secret {
                metadata: kube::core::ObjectMeta {
                    annotations: Some(BTreeMap::from([(
                        identity::STATE_ANNOTATION.into(),
                        identity::ACTIVE.into(),
                    )])),
                    ..Default::default()
                },
                string_data: Some(env),
                ..Default::default()
            };
            // One resourceVersion fences reservation, activation and rotation.
            if self
                .save(
                    &api,
                    identity.active.as_ref().or(identity.reservation.as_ref()),
                    secret,
                    &name,
                    developer,
                )
                .await?
            {
                return Ok(pairing);
            }
        }
        Err(Failed(RefusalCode::Conflict))
    }

    /// Read reserved and active daemon identities from Kubernetes and verify
    /// each against its configured developer and owner.
    /// This classification survives delegation expiry and bounded relay lookups.
    /// It does not classify generic gateway keys or retired/deleted Secrets.
    pub async fn gateway_keys(
        &self,
        developers: &[(nostr::PublicKey, Developer)],
    ) -> Result<Vec<ManagedGateway>, Failed> {
        if developers.len() > MAX_DAEMON_IDENTITIES {
            return Err(Failed(RefusalCode::TooManyDaemons));
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let api: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
            let keys: Vec<Option<ManagedGateway>> = stream::iter(0..developers.len())
                .map(|index| {
                    let (owner, developer) = &developers[index];
                    let owner = *owner;
                    let api = api.clone();
                    async move {
                        if owner != developer.owner {
                            return Err(Failed(RefusalCode::GatewayBindingMismatch));
                        }
                        let identity = self.identity(&api, developer).await?;
                        Ok(identity.gateway.map(|gateway| ManagedGateway {
                            owner,
                            key: nostr::Keys::new(gateway).public_key(),
                        }))
                    }
                })
                .buffered(DAEMON_READ_CONCURRENCY)
                .try_collect()
                .await?;
            Ok(keys.into_iter().flatten().collect())
        })
        .await
        .map_err(|_| Failed(RefusalCode::IdentityTimeout))?
    }

    /// The owner's hosted work accounts, as [`WORK_ACCOUNTS_KEY`] holds them.
    async fn work_accounts(
        &self,
        developer: &Developer,
    ) -> Result<Option<Zeroizing<String>>, Failed> {
        let store = crate::work_accounts::Store::load(
            self.client.clone(),
            &developer.namespace,
            developer.owner,
        )
        .await
        .map_err(|_| Failed(RefusalCode::WorkAccountsUnavailable))?;
        crate::work_accounts::hosted_accounts(&store)
            .map_err(|_| Failed(RefusalCode::WorkAccountsUnavailable))
    }

    /// Update ONLY the daemon-only credentials (`github_read_token`,
    /// `via_profile`, `op_token`) in the developer's active daemon Secret,
    /// leaving pairing, gateway identity, agents, work accounts, and model
    /// tokens untouched. Never writes to the worker profile.
    pub async fn update_credentials(
        &self,
        developer: &Developer,
        credentials: &DaemonCredentials,
    ) -> Result<Value, Failed> {
        let _serialized = self.lock.lock().await;
        let api: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let name = Self::name(&developer.id);
        for _ in 0..WRITE_ATTEMPTS {
            let identity = self.identity(&api, developer).await?;
            let Some(prior) = identity.active else {
                return Err(Failed(RefusalCode::DaemonNotEnrolled));
            };
            let mut env = read_env(&prior)?;
            // Never write through an incomplete or corrupt daemon identity.
            pairing(&env, &self.relay_endpoint)?;
            update_git(&mut env, credentials)?;
            if let Some(via) = credentials.via.as_ref() {
                match via {
                    Some((profile, token)) => {
                        env.insert(VIA_PROFILE_KEY.into(), profile.to_string());
                        env.insert(OP_TOKEN_KEY.into(), token.to_string());
                    }
                    None => {
                        env.remove(VIA_PROFILE_KEY);
                        env.remove(OP_TOKEN_KEY);
                    }
                }
            }
            let mut presence = json!({
                "github_read_token": env.get(GIT_READ_TOKEN_KEY).is_some_and(|v| !v.is_empty()),
                "via_profile": env.get(VIA_PROFILE_KEY).is_some_and(|v| !v.is_empty()),
                "op_token": env.get(OP_TOKEN_KEY).is_some_and(|v| !v.is_empty()),
            });
            add_owners(&mut presence, &env)?;
            let secret = Secret {
                metadata: kube::core::ObjectMeta {
                    annotations: Some(BTreeMap::from([(
                        identity::STATE_ANNOTATION.into(),
                        identity::ACTIVE.into(),
                    )])),
                    ..Default::default()
                },
                string_data: Some(env),
                ..Default::default()
            };
            if self
                .save(&api, Some(&prior), secret, &name, developer)
                .await?
            {
                return Ok(presence);
            }
        }
        Err(Failed(RefusalCode::Conflict))
    }

    /// Replace only [`WORK_ACCOUNTS_KEY`] in the developer's existing Secret
    /// with the owner's current hosted work accounts, after their account
    /// store changed. It removes the key when no account qualifies, and
    /// writes nothing when the key already holds that value. Without a
    /// Secret there is nothing to update, and enrollment writes the key with
    /// the whole Secret.
    pub async fn refresh_work_accounts(&self, developer: &Developer) -> Result<(), Failed> {
        let _serialized = self.lock.lock().await;
        let api: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let name = Self::name(&developer.id);
        for _ in 0..WRITE_ATTEMPTS {
            let identity = self.identity(&api, developer).await?;
            if let Some(prior) = identity.reservation {
                // As in `refresh_agents`: fence an activation that read the
                // store before this change, so it reads it anew.
                if self
                    .save(&api, Some(&prior), prior.clone(), &name, developer)
                    .await?
                {
                    return Ok(());
                }
                continue;
            }
            let Some(prior) = identity.active else {
                return Ok(());
            };
            pairing(&read_env(&prior)?, &self.relay_endpoint)?;
            let accounts = self.work_accounts(developer).await?;
            let current = prior
                .data
                .as_ref()
                .and_then(|data| data.get(WORK_ACCOUNTS_KEY))
                .map(|value| value.0.as_slice());
            if current == accounts.as_ref().map(|text| text.as_bytes()) {
                return Ok(());
            }
            let mut data = prior.data.clone().unwrap_or_default();
            data.remove(WORK_ACCOUNTS_KEY);
            let secret = Secret {
                data: Some(data),
                string_data: accounts
                    .as_ref()
                    .map(|text| BTreeMap::from([(WORK_ACCOUNTS_KEY.to_owned(), text.to_string())])),
                ..Default::default()
            };
            if self
                .save(&api, Some(&prior), secret, &name, developer)
                .await?
            {
                return Ok(());
            }
        }
        Err(Failed(RefusalCode::Conflict))
    }

    /// Replace only [`AGENTS_KEY`] in the developer's existing Secret, after
    /// a registration changed. Without a Secret there is nothing to update:
    /// the developer has not enrolled since Paseo daemons were enabled, and
    /// that enroll writes the whole Secret.
    pub async fn refresh_agents(&self, developer: &Developer) -> Result<(), Failed> {
        let _serialized = self.lock.lock().await;
        let api: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let name = Self::name(&developer.id);
        for _ in 0..WRITE_ATTEMPTS {
            let identity = self.identity(&api, developer).await?;
            if let Some(prior) = identity.reservation {
                // Fence an activation PUT that can still commit after its caller
                // was cancelled. A later activation must list registrations anew.
                if self
                    .save(&api, Some(&prior), prior.clone(), &name, developer)
                    .await?
                {
                    return Ok(());
                }
                continue;
            }
            let Some(mut prior) = identity.active else {
                return Ok(());
            };
            // A list refresh must not write through an incomplete saved identity.
            pairing(&read_env(&prior)?, &self.relay_endpoint)?;
            let agents = self.agents(developer).await?;
            let current = prior
                .data
                .as_ref()
                .and_then(|data| data.get(AGENTS_KEY))
                .and_then(|value| std::str::from_utf8(&value.0).ok())
                .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
            if current.as_ref() == Some(&agents) {
                return Ok(());
            }
            let mut data = prior.data.take().unwrap_or_default();
            data.remove(AGENTS_KEY);
            let secret = Secret {
                data: Some(data),
                string_data: Some(BTreeMap::from([(
                    AGENTS_KEY.to_owned(),
                    agents.to_string(),
                )])),
                ..Default::default()
            };
            if self
                .save(&api, Some(&prior), secret, &name, developer)
                .await?
            {
                return Ok(());
            }
        }
        Err(Failed(RefusalCode::Conflict))
    }
}

#[cfg(test)]
#[path = "paseo_tests.rs"]
mod tests;
