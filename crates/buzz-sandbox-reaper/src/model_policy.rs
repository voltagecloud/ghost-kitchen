//! Cross-provider model and reasoning-effort policy for routed work accounts.
//!
//! Each owner may define named complexity levels (`standard`, `deep`, etc.)
//! mapping each subscription provider (`claude`, `codex`, `gemini`) to a
//! `{model, effort}` target. Personas optionally select a `level` (defaulting
//! to `default_level`). At launch time `routing.rs` resolves:
//!   explicit route/selector override -> owner `model_policy[level][provider]`
//!   -> provider default
//! and injects `BUZZ_ACP_MODEL` and `BUZZ_ACP_EFFORT_LEVEL`.

#[allow(unused_imports)]
pub(crate) use buzz_session_control::work_accounts::{
    is_effort, is_level_name, LevelSpec, ModelPolicy, ProviderTarget, DEEP_LEVEL, DEFAULT_LEVEL,
    MAX_LEVELS, MODEL_POLICY_VERSION,
};

use crate::routing::Provider;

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
        policy
            .resolve(persona_level, selected_provider.as_str())
            .cloned()
    } else if let Some(level) = persona_level {
        ModelPolicy::defaults()
            .resolve(Some(level), selected_provider.as_str())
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
                    .resolve(Some(level), provider.as_str())
                    .expect("default target");
                assert!(target.model.is_some());
                assert!(target.effort.is_some());
            }
        }
        assert_eq!(
            policy
                .resolve(Some("deep"), Provider::Claude.as_str())
                .and_then(|t| t.effort.as_deref()),
            Some("high")
        );
        assert_eq!(
            policy
                .resolve(Some("standard"), Provider::Claude.as_str())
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
