//! Trusted operator configuration and explicit owner-authorized launch binding
//! for the opt-in Staging Tester sandbox (`LDEV-169`).
//!
//! Design invariants:
//! - Disabled by default (`enabled: false` or omitted in `sandbox-manager-config`).
//! - Bound strictly to a configured developer's `(owner_pubkey, namespace)` and
//!   explicitly allowlisted registered worker `PublicKey`s (never display names,
//!   prompts, agent-provided config, branches, or self-applied labels).
//! - Reachable ONLY from direct owner-signed `Op::Start` (`Work::Start`), never
//!   from mention-launch, delegated gateways, agent-signed `Op::Deploy`, Order Up
//!   direct jobs, swarms, continuations, shared tasks, or deny-only sessions.
//! - Uses a validator-issued linear proof (`AuthorizedLaunch`) consumed once by
//!   `apply(self, ...)` so an unvalidated launch cannot inject the profile.

use std::collections::{BTreeMap, BTreeSet};

use buzz_backend_kubernetes::provider::Target;
use buzz_backend_kubernetes::staging_test::{
    is_forbidden_staging_test_env_key, validate_gateway_cluster_ip, StagingTestProfile,
    PRIORITY_CLASS_NAME, PROFILE_CHECKOUT_ADMIN_WALKTHROUGH, SERVICE_ACCOUNT,
};
use buzz_backend_kubernetes::wire::Request;
use nostr::PublicKey;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::config::is_owner;
use crate::manager::{Developer, Manager};

/// Raw operator config under `developers.<id>.staging_test` in
/// `sandbox-manager-config`. Disabled by default.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileEntry>,
}

/// One operator-configured staging test profile entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileEntry {
    pub service_account: String,
    pub priority_class_name: String,
    pub gateway_cluster_ip: String,
    /// Registered worker pubkeys (64 lowercase hex). Display names are rejected.
    #[serde(default)]
    pub allowed_agents: Vec<String>,
}

/// Validated operator staging-test policy for one developer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    enabled: bool,
    profiles: BTreeMap<String, ValidatedProfile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ValidatedProfile {
    profile: StagingTestProfile,
    allowed_agents: BTreeSet<PublicKey>,
}

impl Policy {
    /// Validate a developer's `staging_test` config block at manager startup.
    pub fn validate(
        config: Config,
        owner: PublicKey,
        job_controller: Option<PublicKey>,
    ) -> Result<Self, &'static str> {
        let mut profiles = BTreeMap::new();
        for (name, entry) in config.profiles {
            if name != PROFILE_CHECKOUT_ADMIN_WALKTHROUGH {
                return Err("staging_test.profiles");
            }
            if entry.service_account != SERVICE_ACCOUNT {
                return Err("staging_test.service_account");
            }
            if entry.priority_class_name != PRIORITY_CLASS_NAME {
                return Err("staging_test.priority_class_name");
            }
            if validate_gateway_cluster_ip(&entry.gateway_cluster_ip).is_err() {
                return Err("staging_test.gateway_cluster_ip");
            }
            let mut allowed_agents = BTreeSet::new();
            for raw in entry.allowed_agents {
                let key = is_owner(&raw)
                    .then(|| PublicKey::from_hex(&raw).ok())
                    .flatten()
                    .filter(|k| *k != owner && Some(*k) != job_controller)
                    .ok_or("staging_test.allowed_agents")?;
                if !allowed_agents.insert(key) {
                    return Err("staging_test.allowed_agents");
                }
            }
            if config.enabled && allowed_agents.is_empty() {
                return Err("staging_test.allowed_agents");
            }
            let profile = StagingTestProfile::checkout_admin_walkthrough(entry.gateway_cluster_ip);
            profiles.insert(
                name,
                ValidatedProfile {
                    profile,
                    allowed_agents,
                },
            );
        }
        if config.enabled && profiles.is_empty() {
            return Err("staging_test.profiles");
        }
        Ok(Self {
            enabled: config.enabled,
            profiles,
        })
    }

    #[cfg(test)]
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }
}

/// Validator-issued proof authorizing a single fresh staging-test Sandbox launch.
///
/// Consumed once by [`AuthorizedLaunch::apply`]. Private fields prevent any
/// caller outside [`authorize`] from forging a proof.
#[must_use]
pub(crate) struct AuthorizedLaunch {
    profile: StagingTestProfile,
}

fn denied(reason: &str) -> Value {
    json!({
        "ok": false,
        "code": "staging_test_denied",
        "error": reason,
    })
}

/// Verify operator policy, owner binding, registered worker allowlist, and
/// deny-only / private-worker exclusions before returning a single-use launch
/// proof. Fails closed on any missing or unreadable binding.
pub(crate) async fn authorize(
    manager: &Manager,
    developer: &Developer,
    owner: PublicKey,
    agent: PublicKey,
    profile_name: &str,
    channel: &str,
    thread_root: &str,
) -> Result<AuthorizedLaunch, Value> {
    if developer.owner != owner {
        return Err(denied(
            "staging test profile is not authorized for this owner",
        ));
    }
    let Some(policy) = &developer.staging_test else {
        return Err(denied(
            "staging test profile is not configured for this developer",
        ));
    };
    if !policy.enabled {
        return Err(denied(
            "staging test profile is disabled in operator configuration",
        ));
    }
    let Some(entry) = policy.profiles.get(profile_name) else {
        return Err(denied("requested staging test profile is not configured"));
    };
    if !entry.allowed_agents.contains(&agent) {
        return Err(denied(
            "worker identity is not allowlisted for this staging test profile",
        ));
    }
    if manager.private_worker(agent).is_some() {
        return Err(denied(
            "private pilot workers cannot launch a staging test profile",
        ));
    }
    let channel_uuid = Uuid::parse_str(channel)
        .ok()
        .filter(|uuid| uuid.hyphenated().to_string() == channel)
        .ok_or_else(|| denied("staging test profile requires a valid channel UUID"))?;

    // Deny-only and shared sessions must never select or mix with this profile.
    if manager.shared_tasks_enabled() {
        if crate::deny_only::any_deny_only(&manager.kube(), developer, agent).await {
            return Err(denied(
                "deny-only workers cannot launch a staging test profile",
            ));
        }
        match crate::deny_only::thread_ran_deny_only(
            &manager.kube(),
            developer,
            agent,
            channel_uuid,
            thread_root,
        )
        .await
        {
            Ok(false) => {}
            Ok(true) | Err(()) => {
                return Err(denied(
                    "thread is deny-only or its session state could not be verified",
                ));
            }
        }
        if let Some(signer) = manager.list_signer() {
            match crate::deny_only::listed_anywhere(manager.deny_relay(), &signer, &[owner], agent)
                .await
            {
                Ok(false) => {}
                Ok(true) | Err(()) => {
                    return Err(denied(
                        "deny-only status could not be cleared for staging test launch",
                    ));
                }
            }
        }
    }

    Ok(AuthorizedLaunch {
        profile: entry.profile.clone(),
    })
}

impl AuthorizedLaunch {
    /// Consume this proof once to confine `request` and `target` to the
    /// isolated, credential-free staging-test recording contract.
    pub(crate) fn apply(self, request: &mut Request, target: &mut Target) -> Result<(), Value> {
        let Request::Deploy(deploy) = request else {
            return Err(denied(
                "staging test profile applies only to deploy requests",
            ));
        };
        let Some(mut managed) = target.as_managed_mut() else {
            return Err(denied("staging test profile requires a managed target"));
        };
        let profile_value = serde_json::to_value(&self.profile)
            .map_err(|_| denied("staging test profile serialization failed"))?;

        // Strip any AWS/staff/profile/checkpoint/TLS-bypass env from every tier.
        let strip_forbidden = |map: &mut BTreeMap<String, String>| {
            map.retain(|key, _| !is_forbidden_staging_test_env_key(key));
        };
        strip_forbidden(&mut deploy.agent.env_vars);
        if let Some(launch) = deploy.agent.launch.as_mut() {
            strip_forbidden(&mut launch.env);
            strip_forbidden(&mut launch.policy_env);
        }

        let (defaults, env) = managed.defaults_and_env_mut();
        strip_forbidden(env);
        env.insert("BUZZ_SANDBOX_CHECKPOINT".into(), "disabled".into());

        defaults.insert(
            "service_account".into(),
            self.profile.service_account().into(),
        );
        defaults.remove("claude_account");
        defaults.remove("claude_account_volume");
        defaults.remove("gemini_account");
        defaults.remove("codex_account");

        let options = defaults
            .entry("pod_options".to_string())
            .or_insert_with(|| json!({}));
        let Some(options) = options.as_object_mut() else {
            return Err(denied("manager pod_options defaults must be a JSON object"));
        };
        options.insert(
            "priority_class_name".into(),
            self.profile.priority_class_name().into(),
        );
        options.insert("enable_subagents".into(), false.into());
        options.remove("eks_irsa");
        options.remove("profile_secret_name");
        options.remove("git_mirror_claim");
        options.remove("brain_reader_accounts");
        options.insert("staging_test_profile".into(), profile_value);

        *managed.gate = None;
        Ok(())
    }
}
