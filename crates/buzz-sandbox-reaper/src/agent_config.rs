//! Direct-owner projection and conditional edits of existing registrations.
//! The strict stored registration schema stays v1; credentials never leave it.
use crate::mobile_launch::{labelled, relay_endpoint, Registration, DATA_KEY, SELECTOR};
use buzz_session_control::agent_settings::{Recovery, Settings, Stored};
use k8s_openapi::{api::core::v1::Secret, ByteString};
use kube::{
    api::{ListParams, PostParams},
    Api,
};
use nostr::{Keys, PublicKey};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(crate) const EDIT_MARKER: &str = "buzz.voltage.cloud/owner-edit";
const MODEL_KEYS: &[&str] = &["BUZZ_ACP_MODEL", "ANTHROPIC_MODEL", "BUZZ_AGENT_MODEL"];
const PROMPT_FILE: &str = "BUZZ_ACP_SYSTEM_PROMPT_FILE";
/// The buzz-agent harness default every stock launch sets (`team.rs` `BUZZ_AGENT`).
const HOOKS: (&str, &str) = ("MCP_HOOK_SERVERS", "*");
/// Registrations returned by one `list`; `truncated` reports any beyond it.
const MAX_AGENTS: usize = 64;
/// Registrations read by one `list`, before the owner and relay filter.
const MAX_LISTED: usize = 4 * MAX_AGENTS;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
pub(crate) enum Request {
    /// This owner's registrations on `relay`, found without a local journal.
    List {
        relay: String,
    },
    Read {
        agent: PublicKey,
        relay: String,
    },
    Apply {
        agent: PublicKey,
        relay: String,
        revision: String,
        settings: Settings,
    },
}
fn failed(code: &str) -> Value {
    json!({"ok":false,"code":code,"error":"Registered agent settings could not be read or applied. Refresh and review before retrying."})
}
/// The editable settings of a supported launch. Stored instructions that
/// cannot travel are withheld with a recovery state, never truncated.
fn projection(payload: &Value) -> Result<(Stored, Option<Recovery>), Value> {
    let launch = &payload["launch"];
    if launch
        .get("args")
        .is_some_and(|args| args.as_array().is_none_or(|a| !a.is_empty()))
    {
        return Err(failed("unsupported_agent_settings"));
    }
    let runtime = match launch["command"].as_str() {
        Some("codex-acp" | "codex") => "codex",
        Some("claude-agent-acp" | "claude") => "claude",
        Some("agy") => "gemini",
        Some("grok") => "grok",
        Some("buzz-agent") => "buzz-agent",
        _ => return Err(failed("unsupported_agent_settings")),
    };
    let get = |key: &str| {
        launch["env"][key]
            .as_str()
            .or_else(|| launch["policy_env"][key].as_str())
            .map(str::to_owned)
    };
    // A prompt file would override, and conflict with, the edited prompt.
    if ["env", "policy_env"]
        .iter()
        .any(|tier| launch[tier].get(PROMPT_FILE).is_some())
    {
        return Err(failed("unsupported_agent_settings"));
    }
    let model_key = match runtime {
        "claude" => "ANTHROPIC_MODEL",
        "buzz-agent" => "BUZZ_AGENT_MODEL",
        _ => "BUZZ_ACP_MODEL",
    };
    let (stored, recovery) = Stored::new(
        runtime.into(),
        // The ACP session override wins over a runtime-native model default.
        get("BUZZ_ACP_MODEL").or_else(|| get(model_key)),
        get("BUZZ_ACP_EFFORT_LEVEL"),
        get("BUZZ_ACP_SYSTEM_PROMPT").unwrap_or_default(),
    );
    if !stored.valid(recovery.as_ref()) {
        return Err(failed("unsupported_agent_settings"));
    }
    Ok((stored, recovery))
}
fn update(payload: &mut Value, settings: &Settings) -> Result<(), Value> {
    if !settings.valid() {
        return Err(failed("invalid_agent_settings"));
    }
    let previous = projection(payload)?.0.runtime;
    let launch = payload
        .get_mut("launch")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| failed("unsupported_agent_settings"))?;
    let hooks_set = ["env", "policy_env"]
        .iter()
        .any(|tier| launch.get(*tier).and_then(|env| env.get(HOOKS.0)).is_some());
    // Clear only fields owned by this editor, at both precedence tiers.
    // Other environment, policy, launch and payload fields remain byte values unchanged.
    for tier in ["env", "policy_env"] {
        let env = launch
            .entry(tier)
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| failed("unsupported_agent_settings"))?;
        for key in MODEL_KEYS
            .iter()
            .copied()
            .chain(["BUZZ_ACP_EFFORT_LEVEL", "BUZZ_ACP_SYSTEM_PROMPT"])
        {
            env.remove(key);
        }
    }
    let (command, model_key) = match settings.runtime.as_str() {
        "codex" => ("codex-acp", "BUZZ_ACP_MODEL"),
        "claude" => ("claude-agent-acp", "ANTHROPIC_MODEL"),
        "gemini" => ("agy", "BUZZ_ACP_MODEL"),
        "grok" => ("grok", "BUZZ_ACP_MODEL"),
        _ => ("buzz-agent", "BUZZ_AGENT_MODEL"),
    };
    launch.insert("command".into(), command.into());
    let env = launch
        .get_mut("policy_env")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| failed("unsupported_agent_settings"))?;
    // A runtime switch brings the harness default with it, as a stock launch
    // would, and drops it when leaving; an explicit value is left alone.
    if settings.runtime != previous {
        if settings.runtime == "buzz-agent" && !hooks_set {
            env.insert(HOOKS.0.into(), HOOKS.1.into());
        } else if previous == "buzz-agent" && env.get(HOOKS.0) == Some(&json!(HOOKS.1)) {
            env.remove(HOOKS.0);
        }
    }
    if let Some(model) = &settings.model {
        env.insert(model_key.into(), model.clone().into());
    }
    if let Some(effort) = &settings.effort {
        env.insert("BUZZ_ACP_EFFORT_LEVEL".into(), effort.clone().into());
    }
    if !settings.instructions.is_empty() {
        env.insert(
            "BUZZ_ACP_SYSTEM_PROMPT".into(),
            settings.instructions.clone().into(),
        );
    }
    Ok(())
}
/// The registration in `secret`, if it binds this owner, relay and namespace
/// to the agent key it holds. List and Read share this check.
fn read(
    secret: &Secret,
    owner: PublicKey,
    relay: &str,
    namespace: &str,
) -> Result<Registration, Value> {
    let invalid = || failed("agent_registration_unavailable");
    let data = secret
        .data
        .as_ref()
        .and_then(|d| d.get(DATA_KEY))
        .ok_or_else(invalid)?;
    let mut saved: Registration = serde_json::from_slice(&data.0).map_err(|_| invalid())?;
    saved.mode = crate::auto_routing::setting_of(secret, &saved).map_err(|()| invalid())?;
    let agent = saved.agent;
    if !saved.supported()
        || saved.owner != owner
        || saved.relay != relay
        || secret.metadata.namespace.as_deref() != Some(namespace)
        || secret.metadata.name.as_deref() != Some(&Registration::name(owner, agent, relay))
        || !labelled(secret, &saved)
        || saved.payload["relay_url"]
            .as_str()
            .and_then(|s| relay_endpoint(s).ok())
            .as_deref()
            != Some(relay)
        || saved.payload["private_key_nsec"]
            .as_str()
            .and_then(|s| Keys::parse(s).ok())
            .map(|k| k.public_key())
            != Some(agent)
        || saved.payload["launch"]["owner_pubkey"].as_str() != Some(&owner.to_hex())
    {
        return Err(invalid());
    }
    Ok(saved)
}
impl Request {
    pub async fn run(self, client: kube::Client, namespace: &str, owner: PublicKey) -> Value {
        match self.execute(client, namespace, owner).await {
            Ok(v) | Err(v) => v,
        }
    }
    async fn execute(
        self,
        client: kube::Client,
        namespace: &str,
        owner: PublicKey,
    ) -> Result<Value, Value> {
        let api: Api<Secret> = Api::namespaced(client, namespace);
        let (agent, relay) = match &self {
            Self::List { relay } => {
                let relay = relay_endpoint(relay).map_err(|_| failed("invalid_agent_settings"))?;
                return list(&api, owner, &relay, namespace).await;
            }
            Self::Read { agent, relay } | Self::Apply { agent, relay, .. } => (
                *agent,
                relay_endpoint(relay).map_err(|_| failed("invalid_agent_settings"))?,
            ),
        };
        let name = Registration::name(owner, agent, &relay);
        let mut secret = api
            .get_opt(&name)
            .await
            .map_err(|_| failed("agent_registration_unavailable"))?
            .ok_or_else(|| failed("agent_registration_unavailable"))?;
        let mut saved = read(&secret, owner, &relay, namespace)?;
        if saved.agent != agent {
            return Err(failed("agent_registration_unavailable"));
        }
        if let Self::Apply {
            revision, settings, ..
        } = self
        {
            if revision.is_empty() || revision.len() > 256 || !settings.valid() {
                return Err(failed("invalid_agent_settings"));
            }
            // A durable receipt makes a lost response retry safe across manager restarts.
            // Agent-signed redeploy removes it. The content check fences other writers.
            let digest = Sha256::digest(
                serde_json::to_vec(&json!([revision, settings]))
                    .map_err(|_| failed("invalid_agent_settings"))?,
            );
            let receipt: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
            // This exact apply already landed: the receipt names it and nothing changed since.
            let landed = |secret: &Secret, saved: &Registration| {
                secret
                    .metadata
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get(EDIT_MARKER))
                    == Some(&receipt)
                    && projection(&saved.payload)
                        .is_ok_and(|(stored, _)| stored.settings().as_ref() == Some(&settings))
            };
            if !landed(&secret, &saved) {
                if secret.metadata.resource_version.as_deref() != Some(&revision) {
                    return Err(failed("agent_settings_conflict"));
                }
                update(&mut saved.payload, &settings)?;
                secret
                    .data
                    .as_mut()
                    .ok_or_else(|| failed("agent_registration_unavailable"))?
                    .insert(
                        DATA_KEY.into(),
                        ByteString(
                            serde_json::to_vec(&saved)
                                .map_err(|_| failed("invalid_agent_settings"))?,
                        ),
                    );
                secret
                    .metadata
                    .annotations
                    .get_or_insert_default()
                    .insert(EDIT_MARKER.into(), receipt.clone());
                match api.replace(&name, &PostParams::default(), &secret).await {
                    Ok(written) => secret = written,
                    // A concurrent copy of this apply (a retry racing a lost
                    // response) may have won. Only its exact receipt and
                    // settings turn the conflict into that apply's success.
                    Err(kube::Error::Api(error)) if error.code == 409 => {
                        secret = api
                            .get_opt(&name)
                            .await
                            .map_err(|_| failed("agent_registration_unavailable"))?
                            .ok_or_else(|| failed("agent_registration_unavailable"))?;
                        saved = read(&secret, owner, &relay, namespace)?;
                        if saved.agent != agent || !landed(&secret, &saved) {
                            return Err(failed("agent_settings_conflict"));
                        }
                    }
                    Err(_) => return Err(failed("agent_registration_unavailable")),
                }
            }
        }
        let (settings, recovery) = projection(&saved.payload)?;
        Ok(
            json!({"ok": true, "agent": agent, "revision": secret.metadata.resource_version,
            "settings": settings, "recovery": recovery}),
        )
    }
}

/// Every registration this owner can read on `relay`, sorted by display
/// name, up to [`MAX_AGENTS`], and whether more exist. It needs no local journal, so it finds agents
/// created in Buzz Desktop.
pub(crate) async fn registrations(
    api: &Api<Secret>,
    owner: PublicKey,
    relay: &str,
    namespace: &str,
) -> Result<(Vec<(Registration, Option<String>)>, bool), Value> {
    let page = api
        .list(
            &ListParams::default()
                .labels(SELECTOR)
                .limit(MAX_LISTED as u32),
        )
        .await
        .map_err(|_| failed("agent_registration_unavailable"))?;
    let unread = page.items.len() > MAX_LISTED
        || page
            .metadata
            .continue_
            .as_ref()
            .is_some_and(|token| !token.is_empty());
    let mut saved: Vec<(Registration, Option<String>)> = page
        .items
        .iter()
        .take(MAX_LISTED)
        .filter_map(|secret| {
            let saved = read(secret, owner, relay, namespace).ok()?;
            Some((saved, secret.metadata.resource_version.clone()))
        })
        .collect();
    saved.sort_by_cached_key(|(saved, _)| (name(saved), saved.agent.to_hex()));
    let truncated = unread || saved.len() > MAX_AGENTS;
    saved.truncate(MAX_AGENTS);
    Ok((saved, truncated))
}

/// A registration's display name.
pub(crate) fn name(saved: &Registration) -> String {
    crate::paseo::label(&saved.payload, &saved.agent.to_hex())
}

/// Every registration this owner can read on `relay`, by key and display
/// name, sorted by name. Unsupported launches stay listed: Read explains
/// them instead of hiding them.
async fn list(
    api: &Api<Secret>,
    owner: PublicKey,
    relay: &str,
    namespace: &str,
) -> Result<Value, Value> {
    let (saved, truncated) = registrations(api, owner, relay, namespace).await?;
    let agents: Vec<Value> = saved
        .iter()
        .map(|(saved, _)| json!({"agent": saved.agent.to_hex(), "name": name(saved)}))
        .collect();
    Ok(json!({"ok": true, "agents": agents, "truncated": truncated}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_backend_kubernetes::{sandbox_fake, wire};
    use nostr::{nips::nip19::ToBech32, EventBuilder, Kind, Tag, Timestamp};
    use std::sync::{Arc, Mutex};
    const RELAY: &str = "wss://relay.example.invalid";
    const NS: &str = "buzz-agent-staging-dev";
    fn owner() -> Keys {
        Keys::parse(&"33".repeat(32)).unwrap()
    }
    fn agent() -> Keys {
        Keys::parse(&"22".repeat(32)).unwrap()
    }
    fn payload() -> Value {
        json!({"relay_url": RELAY, "private_key_nsec":agent().secret_key().to_bech32().unwrap(),
          "auth_tag":buzz_sdk::nip_oa::compute_auth_tag(&owner(), &agent().public_key(), "").unwrap(),
          "model":"ignored-display-value","extra":"keep", "env_vars":{"LEGACY":"keep"},
          "launch":{"command":"codex-acp","args":[],"owner_pubkey":owner().public_key(),
            "env":{"TZ":"UTC", "SECRET_TOKEN":"never-return", "BUZZ_ACP_MODEL":"old"},
            "policy_env":{"BUZZ_ACP_SESSION_POLICY":"thread","BUZZ_ACP_TEAM_INSTRUCTIONS":"keep team", "BUZZ_ACP_MODEL":"older"}}})
    }
    fn settings() -> Settings {
        Settings {
            runtime: "claude".into(),
            model: Some("claude-test".into()),
            effort: Some("high".into()),
            instructions: "New instructions".into(),
        }
    }
    async fn fixture() -> sandbox_fake::Shared {
        let state = Arc::new(Mutex::new(Default::default()));
        Registration::new(owner().public_key(), agent().public_key(), payload())
            .unwrap()
            .save(sandbox_fake::client(&state), NS)
            .await
            .unwrap();
        state
    }
    async fn show(state: &sandbox_fake::Shared) -> Value {
        Request::Read {
            agent: agent().public_key(),
            relay: RELAY.into(),
        }
        .run(sandbox_fake::client(state), NS, owner().public_key())
        .await
    }
    async fn apply(state: &sandbox_fake::Shared, revision: &str, settings: Settings) -> Value {
        Request::Apply {
            agent: agent().public_key(),
            relay: RELAY.into(),
            revision: revision.into(),
            settings,
        }
        .run(sandbox_fake::client(state), NS, owner().public_key())
        .await
    }
    #[tokio::test]
    async fn read_projects_only_settings_and_checks_exact_owner_relay() {
        let state = fixture().await;
        let read = show(&state).await;
        assert_eq!(read["ok"], true);
        assert_eq!(read["settings"]["model"], "old");
        for forbidden in ["never-return", "nsec", "keep team", "LEGACY", "auth_tag"] {
            assert!(!read.to_string().contains(forbidden));
        }
        for (who, relay) in [
            (agent().public_key(), RELAY),
            (owner().public_key(), "wss://other.invalid"),
        ] {
            let result = Request::Read {
                agent: agent().public_key(),
                relay: relay.into(),
            }
            .run(sandbox_fake::client(&state), NS, who)
            .await;
            assert_eq!(result["ok"], false);
        }
    }
    #[tokio::test]
    async fn conditional_apply_retry_redeploy_and_next_thread_preserve_contract() {
        let state = fixture().await;
        let before = show(&state).await;
        let revision = before["revision"].as_str().unwrap();
        let changed = apply(&state, revision, settings()).await;
        assert_eq!(changed["ok"], true, "{changed}");
        let retried = apply(&state, revision, settings()).await;
        assert_eq!(retried, changed);
        let mut different = settings();
        different.instructions = "Different".into();
        assert_eq!(
            apply(&state, revision, different).await["code"],
            "agent_settings_conflict"
        );
        // The unchanged v1 reader and real next-thread request consume this registration.
        let trigger = EventBuilder::new(Kind::Custom(9), "synthetic task")
            .tags([
                Tag::parse(["h", "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10"]).unwrap(),
                Tag::public_key(agent().public_key()),
            ])
            .custom_created_at(Timestamp::from(1_800_000_000))
            .sign_with_keys(&owner())
            .unwrap();
        let start = crate::mobile_launch::Start::admit(
            json!({"agent_pubkey":agent().public_key(),"relay_url":RELAY,"trigger":trigger}),
            owner().public_key(),
            1_800_000_000,
        )
        .unwrap();
        let wire::Request::Deploy(request) = start
            .request(sandbox_fake::client(&state), NS, &Default::default())
            .await
            .unwrap()
            .request
        else {
            panic!()
        };
        let launch = request.agent.launch.unwrap();
        assert_eq!(launch.command.as_deref(), Some("claude-agent-acp"));
        assert_eq!(launch.policy_env["ANTHROPIC_MODEL"], "claude-test");
        assert!(!launch.env.contains_key("BUZZ_ACP_MODEL"));
        assert!(!launch.policy_env.contains_key("BUZZ_ACP_MODEL"));
        assert_eq!(launch.env["SECRET_TOKEN"], "never-return");
        assert_eq!(launch.env["TZ"], "UTC");
        assert_eq!(launch.policy_env["BUZZ_ACP_TEAM_INSTRUCTIONS"], "keep team");
        assert_eq!(request.agent.env_vars["LEGACY"], "keep");
        let mut clear = settings();
        clear.model = None;
        clear.effort = None;
        clear.instructions.clear();
        let cleared = apply(&state, changed["revision"].as_str().unwrap(), clear).await;
        assert_eq!(cleared["ok"], true);
        assert!(cleared["settings"]["model"].is_null());
        // A later agent-signed deploy is authoritative and invalidates the old receipt.
        Registration::new(owner().public_key(), agent().public_key(), payload())
            .unwrap()
            .save(sandbox_fake::client(&state), NS)
            .await
            .unwrap();
        assert_eq!(show(&state).await["settings"]["model"], "old");
        assert_eq!(
            apply(&state, revision, settings()).await["code"],
            "agent_settings_conflict"
        );
    }
    #[test]
    fn refuses_custom_launches_and_extra_wire_fields() {
        let mut launch = payload();
        launch["launch"]["args"] = json!(["--model=other"]);
        assert!(projection(&launch).is_err());
        assert!(update(&mut launch, &settings()).is_err());
        assert!(serde_json::from_value::<Request>(
            json!({"action":"read","agent":agent().public_key(),"relay":RELAY,"namespace":"other"})
        )
        .is_err());
        let mut invalid = settings();
        invalid.runtime = "sh".into();
        assert!(!invalid.valid());
    }
    /// Make the next replace lose to `winner`, written as another client would.
    fn race(state: &sandbox_fake::Shared, winner: Value) {
        let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
        state.lock().unwrap().before_secret_update = Some(Box::new(move |state| {
            state.rv += 1;
            let mut winner = winner;
            winner["metadata"]["resourceVersion"] = state.rv.to_string().into();
            state.secrets.insert(name, winner);
        }));
    }
    #[tokio::test]
    async fn a_conflict_is_this_applys_success_only_when_its_exact_receipt_won() {
        let state = fixture().await;
        let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
        let secret = |state: &sandbox_fake::Shared| state.lock().unwrap().secrets[&name].clone();
        let before = secret(&state);
        let revision = show(&state).await["revision"].as_str().unwrap().to_owned();
        assert_eq!(apply(&state, &revision, settings()).await["ok"], true);
        let landed = secret(&state);
        // A retry read the old revision; the first copy then lands before its replace.
        state
            .lock()
            .unwrap()
            .secrets
            .insert(name.clone(), before.clone());
        race(&state, landed.clone());
        let retried = apply(&state, &revision, settings()).await;
        assert_eq!(retried["ok"], true, "{retried}");
        assert_eq!(retried["settings"]["instructions"], "New instructions");
        assert_eq!(retried["revision"], show(&state).await["revision"]);
        // The same receipt over different stored settings is not this apply.
        state
            .lock()
            .unwrap()
            .secrets
            .insert(name.clone(), before.clone());
        race(
            &state,
            rewritten(&landed, |saved| {
                saved["payload"]["launch"]["policy_env"]["BUZZ_ACP_SYSTEM_PROMPT"] =
                    "Changed".into();
            }),
        );
        assert_eq!(
            apply(&state, &revision, settings()).await["code"],
            "agent_settings_conflict"
        );
        // Any other winning write, here an agent-signed redeploy, stays a conflict.
        let mut redeployed = before.clone();
        redeployed["metadata"]["annotations"] = json!({});
        state.lock().unwrap().secrets.insert(name.clone(), before);
        race(&state, redeployed);
        assert_eq!(
            apply(&state, &revision, settings()).await["code"],
            "agent_settings_conflict"
        );
        assert_eq!(show(&state).await["settings"]["model"], "old");
    }
    #[test]
    fn apply_requires_every_settings_field_and_bounds_its_wire_size() {
        let mut request = json!({"action":"apply","agent":agent().public_key(),"relay":RELAY,
            "revision":"1","settings":{"runtime":"codex","model":null,"effort":null,"instructions":""}});
        assert!(serde_json::from_value::<Request>(request.clone()).is_ok());
        request["settings"].as_object_mut().unwrap().remove("model");
        assert!(serde_json::from_value::<Request>(request).is_err());
        let mut escaped = settings();
        escaped.instructions = "\u{1}".repeat(8_000);
        let mut launch = payload();
        let original = launch.clone();
        assert!(update(&mut launch, &escaped).is_err());
        assert_eq!(launch, original);
    }
    fn stored_prompt(state: &sandbox_fake::Shared) -> Option<String> {
        let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
        let secret: Secret =
            serde_json::from_value(state.lock().unwrap().secrets[&name].clone()).unwrap();
        let saved: Registration =
            serde_json::from_slice(&secret.data.unwrap()[DATA_KEY].0).unwrap();
        saved.payload["launch"]["policy_env"]["BUZZ_ACP_SYSTEM_PROMPT"]
            .as_str()
            .map(str::to_owned)
    }
    #[tokio::test]
    async fn a_stored_prompt_that_cannot_travel_stays_listed_readable_and_kept_until_replaced() {
        for (label, oversized) in [
            ("long", "a".repeat(20_000)),
            ("escaped", "\u{1}".repeat(6_000)),
        ] {
            let state = Arc::new(Mutex::new(Default::default()));
            let mut desktop = payload();
            desktop["launch"]["policy_env"]["BUZZ_ACP_SYSTEM_PROMPT"] = oversized.clone().into();
            Registration::new(owner().public_key(), agent().public_key(), desktop)
                .unwrap()
                .save(sandbox_fake::client(&state), NS)
                .await
                .unwrap();
            let found = listed(&state, owner().public_key(), RELAY).await;
            assert_eq!(found["agents"].as_array().unwrap().len(), 1, "{label}");
            let read = show(&state).await;
            assert_eq!(read["ok"], true, "{label}: {read}");
            assert!(read["settings"]["instructions"].is_null());
            assert_eq!(read["settings"]["model"], "old");
            assert_eq!(
                read["recovery"],
                json!({"code":"stored_instructions_unavailable","stored_bytes":oversized.len()})
            );
            assert!(
                read.to_string().len() < 2_048,
                "{label}: the reply stays bounded"
            );
            let revision = read["revision"].as_str().unwrap().to_owned();
            // New saves keep the wire bound; a refused save leaves the prompt intact.
            let mut too_large = settings();
            too_large.instructions = oversized.clone();
            assert_eq!(
                apply(&state, &revision, too_large).await["code"],
                "invalid_agent_settings"
            );
            assert_eq!(stored_prompt(&state).as_deref(), Some(oversized.as_str()));
            assert_eq!(show(&state).await["revision"], revision.as_str());
            // Only an explicit replacement (or an explicit clear) changes it.
            let replaced = apply(&state, &revision, settings()).await;
            assert_eq!(replaced["ok"], true, "{label}: {replaced}");
            assert_eq!(replaced["settings"]["instructions"], "New instructions");
            assert!(replaced["recovery"].is_null());
            assert_eq!(stored_prompt(&state).as_deref(), Some("New instructions"));
            let mut clear = settings();
            clear.instructions.clear();
            let cleared = apply(&state, replaced["revision"].as_str().unwrap(), clear).await;
            assert_eq!(cleared["settings"]["instructions"], "");
            assert_eq!(stored_prompt(&state), None);
        }
    }
    fn registration_name() -> String {
        Registration::name(owner().public_key(), agent().public_key(), RELAY)
    }
    /// The stored registration JSON (version, owner, agent, relay, payload).
    fn stored(state: &sandbox_fake::Shared) -> Value {
        let secret: Secret =
            serde_json::from_value(state.lock().unwrap().secrets[&registration_name()].clone())
                .unwrap();
        serde_json::from_slice(&secret.data.unwrap()[DATA_KEY].0).unwrap()
    }
    /// `secret` with its stored registration changed, keeping its annotations.
    fn rewritten(secret: &Value, change: impl FnOnce(&mut Value)) -> Value {
        let mut secret: Secret = serde_json::from_value(secret.clone()).unwrap();
        let data = secret.data.as_mut().unwrap();
        let mut saved: Value = serde_json::from_slice(&data[DATA_KEY].0).unwrap();
        change(&mut saved);
        data.insert(
            DATA_KEY.into(),
            ByteString(serde_json::to_vec(&saved).unwrap()),
        );
        serde_json::to_value(secret).unwrap()
    }
    /// Another writer changes the stored registration in place.
    fn tamper(state: &sandbox_fake::Shared, change: impl FnOnce(&mut Value)) {
        let mut state = state.lock().unwrap();
        let mut secret = rewritten(&state.secrets[&registration_name()], change);
        state.rv += 1;
        secret["metadata"]["resourceVersion"] = state.rv.to_string().into();
        state.secrets.insert(registration_name(), secret);
    }
    #[tokio::test]
    async fn every_registration_binding_is_checked_on_its_own() {
        let other = Keys::generate();
        let cases: Vec<(&str, Value)> = vec![
            ("/version", json!(2)),
            ("/owner", json!(other.public_key().to_hex())),
            ("/agent", json!(other.public_key().to_hex())),
            ("/relay", json!("wss://other.invalid")),
            ("/payload/relay_url", json!("wss://other.invalid")),
            (
                "/payload/private_key_nsec",
                json!(other.secret_key().to_bech32().unwrap()),
            ),
            (
                "/payload/launch/owner_pubkey",
                json!(other.public_key().to_hex()),
            ),
        ];
        for (pointer, value) in cases {
            let state = fixture().await;
            tamper(&state, |saved| *saved.pointer_mut(pointer).unwrap() = value);
            assert_eq!(
                show(&state).await["code"],
                "agent_registration_unavailable",
                "{pointer}"
            );
            assert_eq!(
                listed(&state, owner().public_key(), RELAY).await["agents"],
                json!([]),
                "{pointer}"
            );
        }
        for (pointer, value) in [
            ("/metadata/namespace", json!("buzz-agent-staging-other")),
            (
                "/metadata/labels/buzz.voltage.cloud~1mobile-launch",
                json!("v0"),
            ),
        ] {
            let state = fixture().await;
            *state
                .lock()
                .unwrap()
                .secrets
                .get_mut(&registration_name())
                .unwrap()
                .pointer_mut(pointer)
                .unwrap() = value;
            assert_eq!(
                show(&state).await["code"],
                "agent_registration_unavailable",
                "{pointer}"
            );
            assert_eq!(
                listed(&state, owner().public_key(), RELAY).await["agents"],
                json!([]),
                "{pointer}"
            );
        }
    }
    #[tokio::test]
    async fn a_redeploy_with_the_same_settings_still_invalidates_the_old_receipt() {
        let state = fixture().await;
        let revision = show(&state).await["revision"].as_str().unwrap().to_owned();
        assert_eq!(apply(&state, &revision, settings()).await["ok"], true);
        let mut same = payload();
        same["launch"]["command"] = "claude-agent-acp".into();
        same["launch"]["env"] = json!({"TZ": "UTC", "SECRET_TOKEN": "never-return"});
        same["launch"]["policy_env"] = json!({"ANTHROPIC_MODEL": "claude-test",
            "BUZZ_ACP_EFFORT_LEVEL": "high", "BUZZ_ACP_SYSTEM_PROMPT": "New instructions"});
        Registration::new(owner().public_key(), agent().public_key(), same)
            .unwrap()
            .save(sandbox_fake::client(&state), NS)
            .await
            .unwrap();
        assert_eq!(
            show(&state).await["settings"]["instructions"],
            "New instructions"
        );
        assert_eq!(
            apply(&state, &revision, settings()).await["code"],
            "agent_settings_conflict"
        );
    }
    #[tokio::test]
    async fn a_runtime_switch_brings_and_drops_only_the_stock_buzz_agent_hook_default() {
        let state = fixture().await;
        let mut buzz = settings();
        buzz.runtime = "buzz-agent".into();
        buzz.model = Some("qwen/qwen3-coder".into());
        let revision = show(&state).await["revision"].as_str().unwrap().to_owned();
        let switched = apply(&state, &revision, buzz.clone()).await;
        assert_eq!(switched["ok"], true, "{switched}");
        let launch = stored(&state)["payload"]["launch"].clone();
        assert_eq!(launch["command"], "buzz-agent");
        assert_eq!(launch["policy_env"]["MCP_HOOK_SERVERS"], "*");
        let back = apply(&state, switched["revision"].as_str().unwrap(), settings()).await;
        assert_eq!(back["ok"], true, "{back}");
        assert!(stored(&state)["payload"]["launch"]["policy_env"]
            .get("MCP_HOOK_SERVERS")
            .is_none());
        // An explicit value at either tier is the owner's, and stays.
        tamper(&state, |saved| {
            saved["payload"]["launch"]["env"]["MCP_HOOK_SERVERS"] = "fake".into();
        });
        let revision = show(&state).await["revision"].as_str().unwrap().to_owned();
        assert_eq!(apply(&state, &revision, buzz).await["ok"], true);
        let launch = stored(&state)["payload"]["launch"].clone();
        assert_eq!(launch["env"]["MCP_HOOK_SERVERS"], "fake");
        assert!(launch["policy_env"].get("MCP_HOOK_SERVERS").is_none());
    }
    #[tokio::test]
    async fn a_gemini_switch_launches_agy_and_reads_back_as_gemini() {
        let state = fixture().await;
        let mut gemini = settings();
        gemini.runtime = "gemini".into();
        gemini.model = Some("gemini-4-neon".into());
        let revision = show(&state).await["revision"].as_str().unwrap().to_owned();
        let switched = apply(&state, &revision, gemini).await;
        assert_eq!(switched["ok"], true, "{switched}");
        let launch = stored(&state)["payload"]["launch"].clone();
        assert_eq!(launch["command"], "agy");
        // buzz-acp supplies `acp --disable-telemetry`; the launch keeps no args.
        assert!(launch.get("args").is_none_or(|args| args == &json!([])));
        assert_eq!(launch["policy_env"]["BUZZ_ACP_MODEL"], "gemini-4-neon");
        let read = show(&state).await;
        assert_eq!(read["settings"]["runtime"], "gemini", "{read}");
        assert_eq!(read["settings"]["model"], "gemini-4-neon");
    }
    #[tokio::test]
    async fn a_buzz_agent_without_a_model_reads_and_a_prompt_file_launch_is_unsupported() {
        let state = fixture().await;
        tamper(&state, |saved| {
            let launch = &mut saved["payload"]["launch"];
            launch["command"] = "buzz-agent".into();
            launch["env"]
                .as_object_mut()
                .unwrap()
                .remove("BUZZ_ACP_MODEL");
            launch["policy_env"]
                .as_object_mut()
                .unwrap()
                .remove("BUZZ_ACP_MODEL");
        });
        let read = show(&state).await;
        assert_eq!(read["ok"], true, "{read}");
        assert!(read["settings"]["model"].is_null());
        let revision = read["revision"].as_str().unwrap().to_owned();
        let mut unnamed = settings();
        unnamed.runtime = "buzz-agent".into();
        unnamed.model = None;
        assert_eq!(
            apply(&state, &revision, unnamed.clone()).await["code"],
            "invalid_agent_settings"
        );
        unnamed.model = Some("qwen/qwen3-coder".into());
        assert_eq!(apply(&state, &revision, unnamed).await["ok"], true);
        tamper(&state, |saved| {
            saved["payload"]["launch"]["policy_env"]["BUZZ_ACP_SYSTEM_PROMPT_FILE"] =
                "/prompt.md".into();
        });
        assert_eq!(show(&state).await["code"], "unsupported_agent_settings");
        assert_eq!(
            listed(&state, owner().public_key(), RELAY).await["agents"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
    async fn listed(state: &sandbox_fake::Shared, signer: PublicKey, relay: &str) -> Value {
        Request::List {
            relay: relay.into(),
        }
        .run(sandbox_fake::client(state), NS, signer)
        .await
    }
    async fn register(state: &sandbox_fake::Shared, owner: &Keys, agent: &Keys, relay: &str) {
        let mut desktop = payload();
        desktop["relay_url"] = relay.into();
        desktop["private_key_nsec"] = agent.secret_key().to_bech32().unwrap().into();
        desktop["launch"]["owner_pubkey"] = owner.public_key().to_hex().into();
        Registration::new(owner.public_key(), agent.public_key(), desktop)
            .unwrap()
            .save(sandbox_fake::client(state), NS)
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn list_finds_desktop_registrations_with_no_journal_for_this_owner_and_relay_only() {
        let state = Arc::new(Mutex::new(Default::default()));
        let mut desktop = payload();
        desktop["launch"]["env"]["BUZZ_ACP_DISPLAY_NAME"] = "Desktop Scout".into();
        // A custom launch is still discoverable; Read explains why it cannot be edited.
        desktop["launch"]["command"] = "custom-harness".into();
        Registration::new(owner().public_key(), agent().public_key(), desktop)
            .unwrap()
            .save(sandbox_fake::client(&state), NS)
            .await
            .unwrap();
        let other_owner = Keys::generate();
        register(&state, &other_owner, &Keys::generate(), RELAY).await;
        register(&state, &owner(), &Keys::generate(), "wss://other.invalid").await;
        let found = listed(&state, owner().public_key(), RELAY).await;
        assert_eq!(
            found,
            json!({"ok":true,"truncated":false,"agents":[{"agent":agent().public_key().to_hex(),"name":"Desktop Scout"}]})
        );
        assert!(!found.to_string().contains("never-return"));
        assert_eq!(show(&state).await["code"], "unsupported_agent_settings");
        let theirs = listed(&state, other_owner.public_key(), RELAY).await;
        assert_eq!(theirs["agents"].as_array().unwrap().len(), 1);
        assert_ne!(theirs["agents"][0]["agent"], found["agents"][0]["agent"]);
        assert_eq!(
            listed(&state, agent().public_key(), RELAY).await["agents"],
            json!([])
        );
    }
    #[tokio::test]
    async fn list_reports_registrations_beyond_its_bound() {
        let state = Arc::new(Mutex::new(Default::default()));
        for _ in 0..=MAX_AGENTS {
            register(&state, &owner(), &Keys::generate(), RELAY).await;
        }
        let found = listed(&state, owner().public_key(), RELAY).await;
        assert_eq!(found["truncated"], true);
        assert_eq!(found["agents"].as_array().unwrap().len(), MAX_AGENTS);
        let names: Vec<&str> = found["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect();
        assert!(names.windows(2).all(|pair| pair[0] <= pair[1]));
        assert!(names.iter().all(|name| name.starts_with("Agent ")));
    }
}
