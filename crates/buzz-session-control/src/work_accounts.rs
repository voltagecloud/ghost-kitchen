//! Owner-managed work accounts and the ordered account list of a worker
//! (`docs/work-account-routing.md`). These are the values both the manager
//! and the owner's client check. No credential travels in these types.
use serde::{Deserialize, Serialize};

/// Most entries in one worker's account list.
pub const MAX_ROUTES: usize = 8;
/// Most accounts one owner can keep, revoked accounts included.
pub const MAX_ACCOUNTS: usize = 32;
/// Longest display alias, in characters.
pub const MAX_ALIAS_CHARS: usize = 48;
/// Longest model override, in bytes.
pub const MAX_MODEL_BYTES: usize = 256;
/// Prefix of every account ID.
pub const ACCOUNT_ID_PREFIX: &str = "wa_";
/// Random base32 characters after [`ACCOUNT_ID_PREFIX`] (130 bits).
pub const ACCOUNT_ID_CHARS: usize = 26;

/// Providers this release can route. Stored values stay plain strings, so a
/// new provider needs a code change but no schema migration.
pub const PROVIDERS: &[&str] = &["codex", "claude", "gemini"];

/// Whether `provider` is one this release can route.
pub fn is_provider(provider: &str) -> bool {
    PROVIDERS.contains(&provider)
}

/// An immutable account ID: `wa_` and 26 lowercase RFC 4648 base32 characters.
pub fn is_account_id(id: &str) -> bool {
    id.strip_prefix(ACCOUNT_ID_PREFIX).is_some_and(|rest| {
        rest.len() == ACCOUNT_ID_CHARS
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
    })
}

/// A display alias: 1 to [`MAX_ALIAS_CHARS`] characters, trimmed, with no
/// control or invisible format characters. An alias never selects an account.
pub fn is_alias(alias: &str) -> bool {
    let count = alias.chars().count();
    (1..=MAX_ALIAS_CHARS).contains(&count)
        && alias.trim() == alias
        && !alias.chars().any(|ch| ch.is_control() || is_format(ch))
}

/// Hosts whose authorize page a browser sign-in may report.
pub const AUTHORIZE_HOSTS: &[&str] = &[
    "claude.com",
    "claude.ai",
    "platform.claude.com",
    "console.anthropic.com",
];
/// The longest authorize URL relayed.
pub const MAX_AUTHORIZE_URL_BYTES: usize = 4096;
/// The longest authorization code accepted.
pub const MAX_SIGNIN_CODE_BYTES: usize = 1024;

/// An authorize URL that is safe to show the owner: HTTPS on a provider
/// sign-in host, no port or credentials, an `/oauth/authorize` path, bounded.
/// Returns the URL as parsed.
pub fn authorize_url(url: &str) -> Option<String> {
    if url.len() > MAX_AUTHORIZE_URL_BYTES || url.chars().any(char::is_control) {
        return None;
    }
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    (parsed.scheme() == "https"
        && AUTHORIZE_HOSTS.contains(&host)
        && parsed.port().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.path().ends_with("/oauth/authorize"))
    .then(|| parsed.to_string())
}

/// An authorize or device-verification URL that is safe to show the owner for
/// `provider`: Anthropic OAuth for `claude`, Google OAuth for `gemini`, and
/// OpenAI's device page for `codex`.
pub fn authorize_url_for(provider: &str, url: &str) -> Option<String> {
    if url.len() > MAX_AUTHORIZE_URL_BYTES || url.chars().any(char::is_control) {
        return None;
    }
    match provider {
        "claude" => authorize_url(url),
        "gemini" => {
            let parsed = url::Url::parse(url).ok()?;
            (parsed.scheme() == "https"
                && parsed.host_str() == Some("accounts.google.com")
                && parsed.port().is_none()
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.path().starts_with("/o/oauth2/")
                && parsed.query().is_some_and(|q| !q.is_empty()))
            .then(|| parsed.to_string())
        }
        "codex" => {
            let parsed = url::Url::parse(url).ok()?;
            (parsed.scheme() == "https"
                && parsed.host_str() == Some("auth.openai.com")
                && parsed.port().is_none()
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.path() == "/codex/device"
                && parsed.query().is_none()
                && parsed.fragment().is_none())
            .then(|| parsed.to_string())
        }
        _ => None,
    }
}

/// A plausible authorization code as a provider's callback page shows it
/// (Claude's is `code#state`): URL-safe characters and `#`, bounded.
pub fn is_signin_code(code: &str) -> bool {
    (8..=MAX_SIGNIN_CODE_BYTES).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~#-".contains(&b))
}

/// A plausible authorization code for `provider`. Google OAuth codes include
/// `/` (for example `4/0A...`); Codex uses device auth and takes no code.
pub fn is_signin_code_for(provider: &str, code: &str) -> bool {
    match provider {
        "claude" => is_signin_code(code),
        "gemini" => {
            (8..=MAX_SIGNIN_CODE_BYTES).contains(&code.len())
                && code
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._~#/%+=-".contains(&b))
        }
        _ => false,
    }
}

/// A short device-auth user code (for example `ABCD-12345`), display-safe.
pub fn is_user_code(code: &str) -> bool {
    let Some((left, right)) = code.split_once('-') else {
        return false;
    };
    (4..=5).contains(&left.len())
        && (4..=6).contains(&right.len())
        && left
            .bytes()
            .chain(right.bytes())
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// A sign-in attempt: the sign-in runner's Pod UID, which is not secret.
pub fn is_attempt(attempt: &str) -> bool {
    (1..=64).contains(&attempt.len())
        && attempt
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Longest subscription token accepted, in bytes.
pub const MAX_SUBSCRIPTION_TOKEN_BYTES: usize = 8192;

/// A subscription token an owner may store on an account for the hosted
/// Paseo assistant: for `claude` a `claude setup-token` token
/// (`sk-ant-oat01-` and `[A-Za-z0-9_-]`), for `codex` a ChatGPT workspace
/// access token (`at-` and `[A-Za-z0-9._-]`). 1 to
/// [`MAX_SUBSCRIPTION_TOKEN_BYTES`] bytes. Any other provider has none.
pub fn is_subscription_token(provider: &str, token: &str) -> bool {
    let (prefix, extra): (&str, &[u8]) = match provider {
        "claude" => ("sk-ant-oat01-", b"_-"),
        "codex" => ("at-", b"._-"),
        _ => return false,
    };
    token.len() <= MAX_SUBSCRIPTION_TOKEN_BYTES
        && token.strip_prefix(prefix).is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
        })
}

/// Unicode format characters that can make one alias read as another.
fn is_format(ch: char) -> bool {
    matches!(ch,
        '\u{00ad}' | '\u{061c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}')
}

/// A model override, with the same bounds as the agent settings editor.
pub fn is_model(model: &str) -> bool {
    !model.is_empty()
        && model.trim() == model
        && model.len() <= MAX_MODEL_BYTES
        && !model.chars().any(char::is_control)
}

/// One entry of a worker's ordered account list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    /// The provider the owner expects; a launch fails when the account's
    /// provider differs.
    pub provider: String,
    /// The account ID, never an alias.
    pub account: String,
    /// The model for this entry, or the provider's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl Route {
    /// A well-formed entry. Whether the account exists is checked later.
    pub fn valid(&self) -> bool {
        is_provider(&self.provider)
            && is_account_id(&self.account)
            && self.model.as_deref().is_none_or(is_model)
    }
}

/// A worker list entry that selects from the owner's [`Pool`] instead of
/// naming an account. Each set field narrows the pool. Phase 3 resolves
/// selectors; until then a launch that reaches one is refused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selector {
    /// Only pool accounts of this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The model for the selected account, or the provider's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl Selector {
    /// A well-formed selector. A model needs a provider, because a model
    /// name belongs to one provider.
    pub fn valid(&self) -> bool {
        self.provider.as_deref().is_none_or(is_provider)
            && self.model.as_deref().is_none_or(is_model)
            && (self.model.is_none() || self.provider.is_some())
    }
}

/// One entry of a worker's ordered list: an account ID, or a selector over
/// the owner's pool (`{"select": {...}}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Entry {
    /// One account, by ID.
    Account(Route),
    /// Any matching account of the owner's pool.
    Select(PoolEntry),
}

/// The `{"select": {...}}` form of an [`Entry`]. No other field is accepted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolEntry {
    /// What to select.
    pub select: Selector,
}

impl Entry {
    /// The account this entry names, if it names one.
    pub fn account(&self) -> Option<&Route> {
        match self {
            Self::Account(route) => Some(route),
            Self::Select(_) => None,
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::Account(route) => route.valid(),
            Self::Select(entry) => entry.select.valid(),
        }
    }
}

impl From<Route> for Entry {
    fn from(route: Route) -> Self {
        Self::Account(route)
    }
}

/// A list an owner may assign: at most [`MAX_ROUTES`] well-formed entries,
/// each account and each selector at most once. An empty list clears
/// routing.
pub fn routes_valid(routes: &[Entry]) -> bool {
    routes.len() <= MAX_ROUTES
        && routes.iter().all(Entry::valid)
        && routes.iter().enumerate().all(|(index, route)| {
            routes[..index]
                .iter()
                .all(|earlier| match (earlier, route) {
                    (Entry::Account(a), Entry::Account(b)) => a.account != b.account,
                    (a, b) => a != b,
                })
        })
}

/// Most priority tiers in an owner's pool.
pub const MAX_TIERS: usize = 4;

/// The owner's account pool, in priority tiers. Phase 3 spreads launches
/// across the accounts of the first tier and moves to the next tier only
/// when every account of a tier is exhausted. Providers can mix in a tier.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    /// Account IDs, highest priority first.
    pub tiers: Vec<Vec<String>>,
}

impl Pool {
    /// A pool with no tiers.
    pub fn is_empty(&self) -> bool {
        self.tiers.is_empty()
    }

    /// At most [`MAX_TIERS`] non-empty tiers of account IDs, each account at
    /// most once in the whole pool. An empty pool clears it. Whether each
    /// account exists is checked by the manager.
    pub fn valid(&self) -> bool {
        let ids: Vec<&String> = self.tiers.iter().flatten().collect();
        self.tiers.len() <= MAX_TIERS
            && self.tiers.iter().all(|tier| !tier.is_empty())
            && ids.len() <= MAX_ACCOUNTS
            && ids.iter().all(|id| is_account_id(id))
            && ids
                .iter()
                .enumerate()
                .all(|(index, id)| !ids[..index].contains(id))
    }
}

/// What happens when every entry of a worker's list is exhausted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fallback {
    /// Refuse the launch and show the earliest reset.
    #[default]
    None,
    /// Select from the owner's pool (phase 3). Never the developer's default
    /// profile or API billing.
    Pool,
}

/// Whether a delegated review must run on another provider than the
/// delegating author's session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewIndependence {
    /// No preference.
    #[default]
    Off,
    /// Prefer another provider. When none has quota, run on the same one
    /// and post one notice in the thread.
    Soft,
    /// Require another provider, or refuse. Suggested for a security role.
    Strict,
}

/// A worker's routing policy. Stored with its list; phase 3 applies it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListPolicy {
    /// What follows an exhausted list.
    #[serde(default)]
    pub fallback: Fallback,
    /// Provider independence for delegated reviews.
    #[serde(default)]
    pub review_independence: ReviewIndependence,
}

impl ListPolicy {
    /// The policy of a worker with no stated policy.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Where an account stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Connected but no credential is enrolled yet.
    Pending,
    /// Enrolled with a subscription login. Any org is accepted.
    Ready,
    /// Revoked by the owner. Terminal.
    Revoked,
    /// The provider put the account on hold.
    OnHold,
}

/// An account as the owner's client sees it. It names no credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    /// Immutable account ID.
    pub id: String,
    /// The provider name.
    pub provider: String,
    /// The owner's display name for the account.
    pub alias: String,
    /// The organization or workspace the provider reported, if any. Display only.
    #[serde(deserialize_with = "Option::deserialize")]
    pub org: Option<String>,
    /// Where the account stands.
    pub status: Status,
    /// A revoked Claude account whose sign-in volume still exists: revoking
    /// again finishes deleting it. Absent from older managers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cleanup_pending: bool,
    /// A subscription token is stored for the hosted Paseo assistant.
    /// Absent from older managers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub token: bool,
    /// Unix seconds when a stored long-lived subscription token expires (for
    /// example a 1-year `claude setup-token`), if known. Absent from older
    /// managers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_expires_at: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(account: &str) -> Route {
        Route {
            provider: "codex".into(),
            account: account.into(),
            model: None,
        }
    }

    #[test]
    fn account_ids_are_prefixed_base32() {
        let id = format!("wa_{}", "a2".repeat(13));
        assert!(is_account_id(&id));
        for bad in [
            "wa_".to_string(),
            format!("wa_{}", "a".repeat(25)),
            format!("wa_{}", "A".repeat(26)),
            format!("wa_{}", "1".repeat(26)),
            format!("xx_{}", "a".repeat(26)),
            "voltage".into(),
        ] {
            assert!(!is_account_id(&bad), "{bad}");
        }
    }

    #[test]
    fn aliases_reject_spoofing_characters() {
        assert!(is_alias("Voltage A"));
        for bad in ["", " lead", "trail ", "a\u{200b}b", "a\nb", &"x".repeat(49)] {
            assert!(!is_alias(bad), "{bad:?}");
        }
    }

    #[test]
    fn lists_are_bounded_and_unique() {
        let a = format!("wa_{}", "a".repeat(26));
        let b = format!("wa_{}", "b".repeat(26));
        let entry = |id: &str| Entry::from(route(id));
        assert!(routes_valid(&[]));
        assert!(routes_valid(&[entry(&a), entry(&b)]));
        assert!(!routes_valid(&[entry(&a), entry(&a)]));
        assert!(!routes_valid(&vec![entry(&a); MAX_ROUTES + 1]));
        // Gemini routes since #402; a provider this release cannot route is refused.
        let mut gemini = route(&a);
        gemini.provider = "gemini".into();
        assert!(routes_valid(&[gemini.into()]));
        let mut unsupported = route(&a);
        unsupported.provider = "copilot".into();
        assert!(!routes_valid(&[unsupported.into()]));
        let mut model = route(&a);
        model.model = Some(" spaced".into());
        assert!(!routes_valid(&[model.into()]));
        assert!(serde_json::from_str::<Route>(&format!(
            r#"{{"provider":"codex","account":"{a}","alias":"x"}}"#
        ))
        .is_err());
    }

    #[test]
    fn selectors_parse_beside_account_entries() {
        let a = format!("wa_{}", "a".repeat(26));
        let list: Vec<Entry> = serde_json::from_str(&format!(
            r#"[{{"provider":"codex","account":"{a}"}},{{"select":{{"provider":"claude","model":"opus"}}}},{{"select":{{}}}}]"#
        ))
        .unwrap();
        assert_eq!(list[0].account().unwrap().account, a);
        assert!(list[1].account().is_none());
        assert!(routes_valid(&list));
        let any = Entry::Select(PoolEntry::default());
        assert!(!routes_valid(&[any.clone(), any]));
        for bad in [
            r#"{"select":{"model":"opus"}}"#,
            r#"{"select":{"provider":"copilot"}}"#,
            r#"{"select":{"account":"x"}}"#,
            r#"{"select":{},"account":"x"}"#,
        ] {
            let parsed = serde_json::from_str::<Entry>(bad);
            assert!(
                parsed.is_err() || !routes_valid(&[parsed.unwrap()]),
                "{bad}"
            );
        }
        // A provider stays an extensible string in the stored schema.
        assert!(serde_json::from_str::<Entry>(r#"{"select":{"provider":"copilot"}}"#).is_ok());
        let gemini = serde_json::from_str::<Entry>(r#"{"select":{"provider":"gemini"}}"#).unwrap();
        assert!(routes_valid(&[gemini]));
    }

    #[test]
    fn pools_are_tiered_bounded_and_unique() {
        let a = format!("wa_{}", "a".repeat(26));
        let b = format!("wa_{}", "b".repeat(26));
        let pool = |tiers: Vec<Vec<&str>>| Pool {
            tiers: tiers
                .into_iter()
                .map(|tier| tier.into_iter().map(String::from).collect())
                .collect(),
        };
        assert!(Pool::default().valid());
        assert!(pool(vec![vec![&a, &b]]).valid());
        assert!(pool(vec![vec![&a], vec![&b]]).valid());
        assert!(!pool(vec![vec![&a], vec![&a]]).valid());
        assert!(!pool(vec![vec![&a], vec![]]).valid());
        assert!(!pool(vec![vec!["voltage"]]).valid());
        assert!(!pool(vec![vec![&a]; MAX_TIERS + 1]).valid());
    }

    #[test]
    fn subscription_tokens_match_their_provider() {
        assert!(is_subscription_token("claude", "sk-ant-oat01-Ab_9-z"));
        assert!(is_subscription_token("codex", "at-eyJ.a_b-9"));
        let long = format!("at-{}", "a".repeat(MAX_SUBSCRIPTION_TOKEN_BYTES - 3));
        assert!(is_subscription_token("codex", &long));
        let too_long = format!("{long}a");
        for (provider, token) in [
            // Each provider's prefix, and only its own.
            ("claude", "sk-ant-oat01-"),
            ("claude", "sk-ant-api03-abc"),
            ("claude", "at-abc"),
            ("codex", "sk-ant-oat01-abc"),
            ("codex", "at-"),
            ("codex", "AT-abc"),
            // No whitespace, control or other characters.
            ("claude", "sk-ant-oat01-a.b"),
            ("claude", "sk-ant-oat01-a b"),
            ("codex", "at-a\nb"),
            ("codex", "at-a/b"),
            ("codex", " at-abc"),
            ("codex", too_long.as_str()),
            ("codex", ""),
            // Gemini and unknown providers have no subscription token.
            ("gemini", "at-abc"),
            ("gemini", "sk-ant-oat01-abc"),
            ("unknown", "at-abc"),
        ] {
            assert!(
                !is_subscription_token(provider, token),
                "{provider} {token:?}"
            );
        }
    }

    #[test]
    fn accounts_report_a_stored_token_only_when_set() {
        let mut account: Account = serde_json::from_str(
            r#"{"id":"wa_x","provider":"codex","alias":"A","org":null,"status":"ready"}"#,
        )
        .unwrap();
        assert!(!account.token);
        assert!(!serde_json::to_string(&account).unwrap().contains("token"));
        account.token = true;
        let text = serde_json::to_string(&account).unwrap();
        assert!(text.contains(r#""token":true"#), "{text}");
        assert_eq!(serde_json::from_str::<Account>(&text).unwrap(), account);
        assert!(serde_json::from_str::<Account>(
            r#"{"id":"wa_x","provider":"codex","alias":"A","org":null,"status":"ready","token":"at-x"}"#
        )
        .is_err());
    }

    #[test]
    fn policy_defaults_to_no_fallback_and_no_independence() {
        let policy: ListPolicy = serde_json::from_str("{}").unwrap();
        assert!(policy.is_default());
        assert_eq!(policy.fallback, Fallback::None);
        let strict: ListPolicy =
            serde_json::from_str(r#"{"fallback":"pool","review_independence":"strict"}"#).unwrap();
        assert_eq!(strict.review_independence, ReviewIndependence::Strict);
        assert!(serde_json::from_str::<ListPolicy>(r#"{"fallback":"default_profile"}"#).is_err());
        assert!(serde_json::from_str::<ListPolicy>(r#"{"fallback":"api"}"#).is_err());
    }

    #[test]
    fn provider_authorize_urls_codes_and_expiry_are_validated() {
        assert!(
            authorize_url_for("claude", "https://claude.com/cai/oauth/authorize?code=true")
                .is_some()
        );
        assert!(
            authorize_url_for("claude", "https://accounts.google.com/o/oauth2/v2/auth?a=1")
                .is_none()
        );
        assert!(
            authorize_url_for("gemini", "https://accounts.google.com/o/oauth2/v2/auth?a=1")
                .is_some()
        );
        assert!(
            authorize_url_for("gemini", "https://accounts.google.com/o/oauth2/v2/auth").is_none()
        );
        assert!(authorize_url_for("gemini", "https://evil.example/o/oauth2/v2/auth?a=1").is_none());
        assert!(authorize_url_for("codex", "https://auth.openai.com/codex/device").is_some());
        assert!(authorize_url_for("codex", "https://auth.openai.com/codex/device?x=1").is_none());
        assert!(authorize_url_for("codex", "https://claude.ai/oauth/authorize?a=1").is_none());
        assert!(is_signin_code_for("claude", "fixture-code#state"));
        assert!(!is_signin_code_for("claude", "4/0AeanS0_code"));
        assert!(is_signin_code_for("gemini", "4/0AeanS0_code"));
        assert!(!is_signin_code_for("codex", "fixture-code#state"));
        assert!(is_user_code("ABCD-12345"));
        assert!(is_user_code("WXYZ-9876"));
        assert!(!is_user_code("abcd-12345"));
        assert!(!is_user_code("ABCD12345"));
        let account: Account = serde_json::from_str(
            r#"{"id":"wa_x","provider":"claude","alias":"A","org":null,"status":"ready","token":true,"token_expires_at":1900000000}"#,
        )
        .unwrap();
        assert_eq!(account.token_expires_at, Some(1_900_000_000));
    }
}
