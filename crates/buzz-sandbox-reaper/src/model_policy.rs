//! Cross-provider model and reasoning-effort policy for routed work accounts.
//!
//! Each owner may define named complexity levels (`standard`, `deep`, etc.)
//! mapping each subscription provider (`claude`, `codex`, `gemini`) to a
//! `{model, effort}` target. Personas optionally select a `level` (defaulting
//! to `default_level`). At launch time `routing.rs` resolves:
//!   explicit route/selector override -> owner `model_policy[level][provider]`
//!   -> provider default
//! and injects `BUZZ_ACP_MODEL` and `BUZZ_ACP_EFFORT_LEVEL`.
use std::collections::BTreeMap;

use buzz_session_control::work_accounts::is_model;
use serde::{Deserialize, Serialize};

use crate::routing::Provider;

/// Schema version of [`ModelPolicy`].
pub(crate) const MODEL_POLICY_VERSION: u32 = 1;
/// Default complexity level name.
pub(crate) const DEFAULT_LEVEL: &str = "standard";
/// Deep-reasoning complexity level name.
pub(crate) const DEEP_LEVEL: &str = "deep";
/// Most levels one owner policy may define.
pub(crate) const MAX_LEVELS: usize = 8;
/// Longest level identifier, in bytes.
const MAX_LEVEL_NAME_BYTES: usize = 32;
/// Longest effort value, in bytes.
const MAX_EFFORT_BYTES: usize = 64;

/// Whether `name` is a valid policy level identifier: 1..=32 lowercase ASCII
/// letters, digits, `-` or `_`, starting with an ASCII letter or digit.
pub(crate) fn is_level_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_LEVEL_NAME_BYTES
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Whether `effort` is a valid ACP `thought_level` value (e.g. `"low"`,
/// `"medium"`, `"high"`, `"xhigh"`).
pub(crate) fn is_effort(effort: &str) -> bool {
    !effort.is_empty()
        && effort.trim() == effort
        && effort.len() <= MAX_EFFORT_BYTES
        && effort
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Target model and reasoning effort for one provider at one level.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProviderTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) effort: Option<String>,
}

impl ProviderTarget {
    pub(crate) fn valid(&self) -> bool {
        self.model.as_deref().is_none_or(is_model) && self.effort.as_deref().is_none_or(is_effort)
    }
}

/// Provider targets for a single complexity level.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LevelSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) claude: Option<ProviderTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex: Option<ProviderTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gemini: Option<ProviderTarget>,
}

impl LevelSpec {
    pub(crate) fn valid(&self) -> bool {
        self.claude.as_ref().is_none_or(ProviderTarget::valid)
            && self.codex.as_ref().is_none_or(ProviderTarget::valid)
            && self.gemini.as_ref().is_none_or(ProviderTarget::valid)
    }

    pub(crate) fn for_provider(&self, provider: Provider) -> Option<&ProviderTarget> {
        match provider {
            Provider::Claude => self.claude.as_ref(),
            Provider::Codex => self.codex.as_ref(),
            Provider::Gemini => self.gemini.as_ref(),
        }
    }
}

/// Owner-configured cross-provider model and effort policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelPolicy {
    pub(crate) version: u32,
    pub(crate) default_level: String,
    pub(crate) levels: BTreeMap<String, LevelSpec>,
}

impl Default for ModelPolicy {
    fn default() -> Self {
        Self::defaults()
    }
}

impl ModelPolicy {
    /// Sensible defaults matching the pinned image binaries
    /// (`claude-code 2.1.325`, `codex 0.177.4`, `agy 1.5.29`).
    pub(crate) fn defaults() -> Self {
        let target = |model: &str, effort: &str| {
            Some(ProviderTarget {
                model: Some(model.into()),
                effort: Some(effort.into()),
            })
        };
        let mut levels = BTreeMap::new();
        levels.insert(
            DEFAULT_LEVEL.into(),
            LevelSpec {
                claude: target("claude-sonnet-4-6", "medium"),
                codex: target("gpt-5.4", "medium"),
                gemini: target("gemini-2.5-pro", "medium"),
            },
        );
        levels.insert(
            DEEP_LEVEL.into(),
            LevelSpec {
                claude: target("claude-opus-4-6", "high"),
                codex: target("gpt-5.4", "high"),
                gemini: target("gemini-2.5-pro", "high"),
            },
        );
        Self {
            version: MODEL_POLICY_VERSION,
            default_level: DEFAULT_LEVEL.into(),
            levels,
        }
    }

    /// Whether the policy is structurally valid and references a known default level.
    pub(crate) fn valid(&self) -> bool {
        self.version == MODEL_POLICY_VERSION
            && is_level_name(&self.default_level)
            && !self.levels.is_empty()
            && self.levels.len() <= MAX_LEVELS
            && self.levels.contains_key(&self.default_level)
            && self
                .levels
                .iter()
                .all(|(name, spec)| is_level_name(name) && spec.valid())
    }

    /// Resolve the `(model, effort)` target for `persona_level` (defaulting to
    /// `self.default_level`) and `selected_provider`. Unknown persona levels
    /// fall back to `self.default_level`.
    pub(crate) fn resolve(
        &self,
        persona_level: Option<&str>,
        selected_provider: Provider,
    ) -> Option<&ProviderTarget> {
        let level_name = persona_level
            .filter(|name| self.levels.contains_key(*name))
            .unwrap_or(self.default_level.as_str());
        self.levels.get(level_name)?.for_provider(selected_provider)
    }
}

/// Resolved `(model, effort)` for one routed launch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ResolvedTarget {
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
}

/// Resolve `(model, effort)` with exact precedence:
/// explicit route/selector override -> owner `model_policy[level][provider]` -> provider default.
///
/// When neither an owner `model_policy` nor a persona `level` is set, returns
/// only the explicit route override so unconfigured owners keep their existing
/// worker model/effort behavior.
pub(crate) fn resolve_target(
    explicit_model: Option<&str>,
    owner_policy: Option<&ModelPolicy>,
    persona_level: Option<&str>,
    selected_provider: Provider,
) -> ResolvedTarget {
    let policy_target = if let Some(policy) = owner_policy {
        policy.resolve(persona_level, selected_provider).cloned()
    } else if let Some(level) = persona_level {
        ModelPolicy::defaults()
            .resolve(Some(level), selected_provider)
            .cloned()
    } else {
        None
    };
    ResolvedTarget {
        model: explicit_model
            .map(str::to_owned)
            .or_else(|| policy_target.as_ref().and_then(|t| t.model.clone())),
        effort: policy_target.and_then(|t| t.effort),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid_and_cover_all_three_providers() {
        let policy = ModelPolicy::defaults();
        assert!(policy.valid());
        assert_eq!(policy.version, 1);
        assert_eq!(policy.default_level, "standard");
        for level in [DEFAULT_LEVEL, DEEP_LEVEL] {
            for provider in Provider::ALL {
                let target = policy
                    .resolve(Some(level), provider)
                    .expect("default target");
                assert!(target.model.is_some());
                assert!(target.effort.is_some());
            }
        }
        assert_eq!(
            policy
                .resolve(Some("deep"), Provider::Claude)
                .and_then(|t| t.effort.as_deref()),
            Some("high")
        );
        assert_eq!(
            policy
                .resolve(Some("standard"), Provider::Claude)
                .and_then(|t| t.effort.as_deref()),
            Some("medium")
        );
    }

    #[test]
    fn resolve_target_follows_explicit_then_policy_then_default_precedence() {
        let policy = ModelPolicy::defaults();

        // Explicit route model wins over policy model, while policy effort still applies.
        let explicit = resolve_target(
            Some("claude-opus-4-7"),
            Some(&policy),
            Some("standard"),
            Provider::Claude,
        );
        assert_eq!(explicit.model.as_deref(), Some("claude-opus-4-7"));
        assert_eq!(explicit.effort.as_deref(), Some("medium"));

        // Persona level selects the matching tier from owner policy.
        let deep = resolve_target(None, Some(&policy), Some("deep"), Provider::Codex);
        assert_eq!(deep.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(deep.effort.as_deref(), Some("high"));

        // Persona level without owner policy uses built-in defaults.
        let persona_only = resolve_target(None, None, Some("deep"), Provider::Gemini);
        assert_eq!(persona_only.model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(persona_only.effort.as_deref(), Some("high"));

        // Neither owner policy nor persona level leaves model/effort unset unless explicit.
        assert_eq!(
            resolve_target(None, None, None, Provider::Claude),
            ResolvedTarget::default()
        );
        assert_eq!(
            resolve_target(Some("claude-opus-4-6"), None, None, Provider::Claude),
            ResolvedTarget {
                model: Some("claude-opus-4-6".into()),
                effort: None,
            }
        );

        // Unknown persona level falls back to policy default_level.
        let fallback = resolve_target(None, Some(&policy), Some("unknown-level"), Provider::Claude);
        assert_eq!(fallback.model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(fallback.effort.as_deref(), Some("medium"));
    }

    #[test]
    fn validation_rejects_bad_versions_names_efforts_and_missing_default() {
        let mut policy = ModelPolicy::defaults();
        policy.version = 2;
        assert!(!policy.valid());

        let mut policy = ModelPolicy::defaults();
        policy.default_level = "missing".into();
        assert!(!policy.valid());

        let mut policy = ModelPolicy::defaults();
        policy.levels.insert("UPPER".into(), LevelSpec::default());
        assert!(!policy.valid());

        let mut policy = ModelPolicy::defaults();
        policy.levels.get_mut("standard").unwrap().codex = Some(ProviderTarget {
            model: Some("gpt-5.4".into()),
            effort: Some("bad effort!".into()),
        });
        assert!(!policy.valid());
    }
}
