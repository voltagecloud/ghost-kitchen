//! Owner-managed work accounts and the ordered account list of a worker
//! (`docs/work-account-routing.md`). These are the values both the manager
//! and the owner's client check. No credential travels in these types.
use std::collections::BTreeMap;
use std::fmt;

use nostr::PublicKey;
use serde::{Deserialize, Serialize};

/// Most entries in one worker's account list.
pub const MAX_ROUTES: usize = 8;
/// Most accounts one owner can keep, revoked accounts included.
pub const MAX_ACCOUNTS: usize = 32;
/// Longest display alias, in characters.
pub const MAX_ALIAS_CHARS: usize = 48;
/// Longest model override, in bytes.
pub const MAX_MODEL_BYTES: usize = 256;
/// Longest Kubernetes resource version accepted as a revision.
pub const MAX_REVISION_BYTES: usize = 256;
/// Prefix of every account ID.
pub const ACCOUNT_ID_PREFIX: &str = "wa_";
/// Random base32 characters after [`ACCOUNT_ID_PREFIX`] (130 bits).
pub const ACCOUNT_ID_CHARS: usize = 26;
/// Schema version of [`ModelPolicy`].
pub const MODEL_POLICY_VERSION: u32 = 1;
/// Default complexity level name in [`ModelPolicy`].
pub const DEFAULT_LEVEL: &str = "standard";
/// Deep-reasoning complexity level name in [`ModelPolicy`].
pub const DEEP_LEVEL: &str = "deep";
/// Most levels one owner [`ModelPolicy`] may define.
pub const MAX_LEVELS: usize = 8;
/// Longest level identifier, in bytes.
pub const MAX_LEVEL_NAME_BYTES: usize = 32;
/// Longest effort value in [`ModelPolicy`], in bytes.
pub const MAX_EFFORT_BYTES: usize = 64;

/// Providers this release can route. Stored values stay plain strings, so a
/// new provider needs a code change but no schema migration.
pub const PROVIDERS: &[&str] = &["codex", "claude", "gemini", "grok"];

/// Whether `provider` is one this release can route.
pub fn is_provider(provider: &str) -> bool {
    PROVIDERS.contains(&provider)
}

/// Ordered data sensitivity / trust tier correlating work-account subscription
/// terms with worker repository sensitivity (`Public < Private < Confidential`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum DataTier {
    /// Public / open-source work only (e.g. consumer plans with broad content rights).
    Public,
    /// Private repositories and internal company work. Fail-closed default for workers.
    #[default]
    Private,
    /// Confidential / TEE / zero-data-retention work only.
    Confidential,
}

impl DataTier {
    /// Every supported tier in ascending sensitivity order.
    pub const ALL: [Self; 3] = [Self::Public, Self::Private, Self::Confidential];

    /// Canonical lowercase wire/storage spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Private => "private",
            Self::Confidential => "confidential",
        }
    }

    /// Parse a lowercase wire/storage tier identifier.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "public" => Some(Self::Public),
            "private" => Some(Self::Private),
            "confidential" => Some(Self::Confidential),
            _ => None,
        }
    }

    /// Whether an account cleared up to `self` may handle a worker at `required`.
    pub const fn allows(self, required: Self) -> bool {
        (self as u8) >= (required as u8)
    }

    /// Default highest data sensitivity tier for `provider` when an account
    /// has no explicit `max_data_tier` override.
    ///
    /// Uses an explicit allowlist: commercial/team providers (`claude`,
    /// `codex`, `gemini`) default to `Private` (keeping existing private
    /// workers working while reserving `Confidential` for explicit opt-in).
    /// Consumer-terms providers (`grok`) and any unknown future provider
    /// default fail-closed to `Public`.
    pub fn default_max_for_provider(provider: &str) -> Self {
        match provider {
            "claude" | "codex" | "gemini" => Self::Private,
            _ => Self::Public,
        }
    }
}

impl fmt::Display for DataTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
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
        "grok" => {
            let parsed = url::Url::parse(url).ok()?;
            let host = parsed.host_str()?;
            let path = parsed.path();
            (parsed.scheme() == "https"
                && matches!(host, "accounts.x.ai" | "auth.x.ai")
                && parsed.port().is_none()
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && (path == "/oauth2/device" || path.starts_with("/oauth2/device/"))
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

fn tiers_valid(tiers: &[Vec<String>]) -> bool {
    if tiers.len() > MAX_TIERS || tiers.iter().any(Vec::is_empty) {
        return false;
    }
    let mut total = 0usize;
    for tier in tiers {
        total = total.saturating_add(tier.len());
        if total > MAX_ACCOUNTS {
            return false;
        }
    }
    let mut seen = std::collections::HashSet::with_capacity(total);
    tiers
        .iter()
        .flatten()
        .all(|id| is_account_id(id) && seen.insert(id.as_str()))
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
        tiers_valid(&self.tiers)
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
    /// Highest data sensitivity tier this account is cleared for (`public`,
    /// `private`, or `confidential`). When absent, the manager applies the
    /// provider default ([`DataTier::default_max_for_provider`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_data_tier: Option<DataTier>,
}

/// Whether `revision` is a bounded Kubernetes resource version.
pub fn is_revision(revision: &str, allow_empty: bool) -> bool {
    (allow_empty || !revision.is_empty()) && revision.len() <= MAX_REVISION_BYTES
}

/// Whether `name` is a valid policy level identifier: 1..=32 lowercase ASCII
/// letters, digits, `-` or `_`, starting with an ASCII letter or digit.
pub fn is_level_name(name: &str) -> bool {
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
pub fn is_effort(effort: &str) -> bool {
    !effort.is_empty()
        && effort.trim() == effort
        && effort.len() <= MAX_EFFORT_BYTES
        && effort
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Target model and reasoning effort for one provider at one complexity level.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderTarget {
    /// Model override for this provider, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Reasoning effort override for this provider, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl ProviderTarget {
    /// Whether both optional fields satisfy model and effort bounds.
    pub fn valid(&self) -> bool {
        self.model.as_deref().is_none_or(is_model) && self.effort.as_deref().is_none_or(is_effort)
    }
}

/// Provider targets for a single complexity level in [`ModelPolicy`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LevelSpec {
    /// Target for `claude`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<ProviderTarget>,
    /// Target for `codex`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<ProviderTarget>,
    /// Target for `gemini`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini: Option<ProviderTarget>,
    /// Target for `grok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok: Option<ProviderTarget>,
}

impl LevelSpec {
    /// Whether every configured provider target is valid.
    pub fn valid(&self) -> bool {
        self.claude.as_ref().is_none_or(ProviderTarget::valid)
            && self.codex.as_ref().is_none_or(ProviderTarget::valid)
            && self.gemini.as_ref().is_none_or(ProviderTarget::valid)
            && self.grok.as_ref().is_none_or(ProviderTarget::valid)
    }

    /// Look up the target for `provider`.
    pub fn for_provider(&self, provider: &str) -> Option<&ProviderTarget> {
        match provider {
            "claude" => self.claude.as_ref(),
            "codex" => self.codex.as_ref(),
            "gemini" => self.gemini.as_ref(),
            "grok" => self.grok.as_ref(),
            _ => None,
        }
    }
}

/// Owner-configured cross-provider model and effort policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPolicy {
    /// Schema version; must equal [`MODEL_POLICY_VERSION`].
    pub version: u32,
    /// Fallback level used when a persona names none or an unknown level.
    pub default_level: String,
    /// Named complexity levels mapping each provider to a [`ProviderTarget`].
    pub levels: BTreeMap<String, LevelSpec>,
}

impl Default for ModelPolicy {
    fn default() -> Self {
        Self::defaults()
    }
}

impl ModelPolicy {
    /// Sensible defaults matching the pinned image binaries
    /// (`claude-code 2.1.325`, `codex 0.177.4`, `agy 1.5.29`).
    pub fn defaults() -> Self {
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
                grok: target("grok-4.6", "medium"),
            },
        );
        levels.insert(
            DEEP_LEVEL.into(),
            LevelSpec {
                claude: target("claude-opus-4-6", "high"),
                codex: target("gpt-5.4", "high"),
                gemini: target("gemini-2.5-pro", "high"),
                grok: target("grok-4.6", "high"),
            },
        );
        Self {
            version: MODEL_POLICY_VERSION,
            default_level: DEFAULT_LEVEL.into(),
            levels,
        }
    }

    /// Whether the policy is structurally valid and references a known default level.
    pub fn valid(&self) -> bool {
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
    pub fn resolve(
        &self,
        persona_level: Option<&str>,
        selected_provider: &str,
    ) -> Option<&ProviderTarget> {
        let level_name = persona_level
            .filter(|name| self.levels.contains_key(*name))
            .unwrap_or(self.default_level.as_str());
        self.levels.get(level_name)?.for_provider(selected_provider)
    }
}

/// How the owner completes a hosted sign-in flow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignInFlow {
    /// Interactive terminal sign-in runner.
    #[default]
    Terminal,
    /// Unattended browser OAuth/device sign-in runner.
    Browser,
}

/// The owner's default automatic routing mode for workers without their own setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingMode {
    /// Select automatically from the owner's ready accounts.
    Auto,
    /// Keep the developer profile.
    Off,
}

/// A worker's own automatic routing setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerRoutingSetting {
    /// Select automatically from the owner's ready accounts.
    Auto,
    /// Keep the developer profile.
    Off,
    /// Follow the owner's default.
    Default,
}

/// Presence flags for daemon-only credentials (never values).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialPresence {
    /// Whether a Paseo GitHub read token is stored.
    pub github_read_token: bool,
    /// Canonical resource owners with separate read tokens.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub github_owners: Vec<String>,
    /// Whether a Paseo via profile is stored.
    pub via_profile: bool,
    /// Whether a Paseo 1Password service account token is stored.
    pub op_token: bool,
}

/// Payload for [`WorkAccountAction::List`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListAccountsRequest {
    /// Optional relay endpoint; when set, requests the roster view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
}

/// Payload for [`WorkAccountAction::Connect`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectAccountRequest {
    /// Store revision; empty string creates a new store.
    pub revision: String,
    /// Provider name (`claude`, `codex`, `gemini`, or `grok`).
    pub provider: String,
    /// Optional display alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Optional initial highest data sensitivity tier override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_data_tier: Option<DataTier>,
}

impl ConnectAccountRequest {
    /// Validate revision, provider, and optional alias.
    pub fn valid(&self) -> bool {
        is_revision(&self.revision, true)
            && is_provider(&self.provider)
            && self.alias.as_deref().is_none_or(is_alias)
    }
}

/// Payload for [`WorkAccountAction::EnrollGemini`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollGeminiRequest {
    /// Store revision (non-empty).
    pub revision: String,
    /// Account ID to enroll.
    pub account: String,
    /// Base64-encoded native Google sign-in payload (redacted in `Debug`).
    pub login: String,
}

impl EnrollGeminiRequest {
    /// Validate non-secret fields and non-empty login.
    pub fn valid(&self) -> bool {
        is_revision(&self.revision, false) && is_account_id(&self.account) && !self.login.is_empty()
    }
}

impl fmt::Debug for EnrollGeminiRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrollGeminiRequest")
            .field("revision", &self.revision)
            .field("account", &self.account)
            .field("login", &"<redacted>")
            .finish()
    }
}

/// Payload shared by `enable_codex`, `revoke`, and `discard`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountRevisionRequest {
    /// Store revision (non-empty).
    pub revision: String,
    /// Target account ID.
    pub account: String,
}

impl AccountRevisionRequest {
    /// Validate revision and account ID.
    pub fn valid(&self) -> bool {
        is_revision(&self.revision, false) && is_account_id(&self.account)
    }
}

/// Payload for [`WorkAccountAction::SetToken`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetTokenRequest {
    /// Store revision (non-empty).
    pub revision: String,
    /// Target account ID.
    pub account: String,
    /// Subscription token to store, or `None` (`null`) to clear. Required on the wire.
    #[serde(deserialize_with = "Option::deserialize")]
    pub token: Option<String>,
}

impl SetTokenRequest {
    /// Validate revision, account ID, and optional subscription token format.
    pub fn valid(&self) -> bool {
        is_revision(&self.revision, false)
            && is_account_id(&self.account)
            && self.token.as_deref().is_none_or(|token| {
                is_subscription_token("claude", token) || is_subscription_token("codex", token)
            })
    }
}

impl fmt::Debug for SetTokenRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetTokenRequest")
            .field("revision", &self.revision)
            .field("account", &self.account)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Payload for [`WorkAccountAction::Rename`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenameAccountRequest {
    /// Store revision (non-empty).
    pub revision: String,
    /// Target account ID.
    pub account: String,
    /// New display alias.
    pub alias: String,
}

impl RenameAccountRequest {
    /// Validate revision, account ID, and alias.
    pub fn valid(&self) -> bool {
        is_revision(&self.revision, false) && is_account_id(&self.account) && is_alias(&self.alias)
    }
}

/// Payload for [`WorkAccountAction::SetAccountTier`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetAccountTierRequest {
    /// Store revision (non-empty).
    pub revision: String,
    /// Target account ID.
    pub account: String,
    /// Highest data sensitivity tier cleared for this account, or `None` (`null`)
    /// to revert to the provider default.
    #[serde(default)]
    pub max_data_tier: Option<DataTier>,
}

impl SetAccountTierRequest {
    /// Validate revision and account ID.
    pub fn valid(&self) -> bool {
        is_revision(&self.revision, false) && is_account_id(&self.account)
    }
}

/// Payload for [`WorkAccountAction::Pool`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetPoolRequest {
    /// Store revision (non-empty).
    pub revision: String,
    /// Replacement priority tiers; empty clears the pool.
    pub tiers: Vec<Vec<String>>,
}

impl SetPoolRequest {
    /// Validate revision and pool tiers.
    pub fn valid(&self) -> bool {
        is_revision(&self.revision, false) && tiers_valid(&self.tiers)
    }
}

/// Payload for [`WorkAccountAction::Read`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadWorkerRequest {
    /// Registered agent public key.
    pub agent: PublicKey,
    /// Relay WebSocket endpoint.
    pub relay: String,
}

/// Payload for [`WorkAccountAction::Assign`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignRoutesRequest {
    /// Registered agent public key.
    pub agent: PublicKey,
    /// Relay WebSocket endpoint.
    pub relay: String,
    /// Registration revision (non-empty).
    pub revision: String,
    /// Ordered route/selector entries; empty clears routing.
    pub routes: Vec<Entry>,
    /// Optional fallback/review policy; absent keeps the stored policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<ListPolicy>,
}

impl AssignRoutesRequest {
    /// Validate revision, routes, and policy coupling.
    pub fn valid(&self) -> bool {
        let policy_ok = !self.routes.is_empty() || self.policy.is_none_or(|p| p.is_default());
        !self.relay.is_empty()
            && is_revision(&self.revision, false)
            && routes_valid(&self.routes)
            && policy_ok
    }
}

/// Payload for [`WorkAccountAction::SignIn`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignInRequest {
    /// Target account ID.
    pub account: String,
    /// Optional sign-in flow (`terminal` or `browser`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow: Option<SignInFlow>,
}

impl SignInRequest {
    /// Validate account ID.
    pub fn valid(&self) -> bool {
        is_account_id(&self.account)
    }
}

/// Payload shared by [`WorkAccountAction::SignInStatus`] and [`WorkAccountAction::Renew`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignInAccountRequest {
    /// Target account ID.
    pub account: String,
}

impl SignInAccountRequest {
    /// Validate account ID.
    pub fn valid(&self) -> bool {
        is_account_id(&self.account)
    }
}

/// Payload for [`WorkAccountAction::SignInCode`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignInCodeRequest {
    /// Target account ID.
    pub account: String,
    /// Runner Pod UID identifying the sign-in attempt.
    pub attempt: String,
    /// Authorization code from the provider callback (redacted in `Debug`).
    pub code: String,
}

impl SignInCodeRequest {
    /// Validate account ID, attempt ID, and code syntax.
    pub fn valid(&self) -> bool {
        is_account_id(&self.account)
            && is_attempt(&self.attempt)
            && (is_signin_code(&self.code) || is_signin_code_for("gemini", &self.code))
    }
}

impl fmt::Debug for SignInCodeRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignInCodeRequest")
            .field("account", &self.account)
            .field("attempt", &self.attempt)
            .field("code", &"<redacted>")
            .finish()
    }
}

/// Payload for [`WorkAccountAction::SignInCancel`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignInCancelRequest {
    /// Target account ID.
    pub account: String,
    /// Optional specific attempt Pod UID to close.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<String>,
}

impl SignInCancelRequest {
    /// Validate account ID and optional attempt ID.
    pub fn valid(&self) -> bool {
        is_account_id(&self.account) && self.attempt.as_deref().is_none_or(is_attempt)
    }
}

/// Payload for [`WorkAccountAction::Routing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingPreviewRequest {
    /// Relay WebSocket endpoint.
    pub relay: String,
}

/// Payload for [`WorkAccountAction::SetDefault`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetDefaultRoutingRequest {
    /// Default-setting revision; empty when never set before.
    pub revision: String,
    /// Desired owner default (`auto` or `off`).
    pub default: RoutingMode,
}

impl SetDefaultRoutingRequest {
    /// Validate revision.
    pub fn valid(&self) -> bool {
        is_revision(&self.revision, true)
    }
}

/// Payload for [`WorkAccountAction::SetMode`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetWorkerModeRequest {
    /// Registered agent public key.
    pub agent: PublicKey,
    /// Relay WebSocket endpoint.
    pub relay: String,
    /// Registration revision (non-empty).
    pub revision: String,
    /// Desired worker routing mode (`auto`, `off`, or `default`).
    pub mode: WorkerRoutingSetting,
}

impl SetWorkerModeRequest {
    /// Validate relay and revision.
    pub fn valid(&self) -> bool {
        !self.relay.is_empty() && is_revision(&self.revision, false)
    }
}

/// Payload for [`WorkAccountAction::SetModelPolicy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetModelPolicyRequest {
    /// Store revision; empty allowed when creating the store.
    pub revision: String,
    /// Replacement model policy, or `None` (`null`) to clear.
    #[serde(default)]
    pub policy: Option<ModelPolicy>,
}

impl SetModelPolicyRequest {
    /// Validate revision and optional policy.
    pub fn valid(&self) -> bool {
        is_revision(&self.revision, true) && self.policy.as_ref().is_none_or(ModelPolicy::valid)
    }
}

/// Payload for [`WorkAccountAction::SetLevel`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetLevelRequest {
    /// Registered agent public key.
    pub agent: PublicKey,
    /// Relay WebSocket endpoint.
    pub relay: String,
    /// Registration revision (non-empty).
    pub revision: String,
    /// Desired complexity level name, or `None` (`null`) to clear.
    #[serde(default)]
    pub level: Option<String>,
}

impl SetLevelRequest {
    /// Validate relay, revision, and optional level name.
    pub fn valid(&self) -> bool {
        !self.relay.is_empty()
            && is_revision(&self.revision, false)
            && self.level.as_deref().is_none_or(is_level_name)
    }
}

/// Payload for [`WorkAccountAction::SetDataTier`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetDataTierRequest {
    /// Registered agent public key.
    pub agent: PublicKey,
    /// Relay WebSocket endpoint.
    pub relay: String,
    /// Registration revision (non-empty).
    pub revision: String,
    /// Required data sensitivity tier, or `None` (`null`) to revert to the
    /// fail-closed default (`private`).
    #[serde(default)]
    pub data_tier: Option<DataTier>,
}

impl SetDataTierRequest {
    /// Validate relay and revision.
    pub fn valid(&self) -> bool {
        !self.relay.is_empty() && is_revision(&self.revision, false)
    }
}

/// Payload for [`WorkAccountAction::SetCredentials`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetCredentialsRequest {
    /// Daemon-only credentials JSON object (redacted in `Debug`).
    pub credentials: serde_json::Value,
}

impl fmt::Debug for SetCredentialsRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetCredentialsRequest")
            .field("credentials", &"<redacted>")
            .finish()
    }
}

/// Direct-owner [`crate::Op::WorkAccounts`] control action.
///
/// Each variant wraps a named concrete struct with strict `deny_unknown_fields`
/// validation while preserving the exact wire JSON `{"action": "...", ...}`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
#[allow(clippy::large_enum_variant)]
pub enum WorkAccountAction {
    /// List accounts (and optionally worker roster when `relay` is set).
    List(ListAccountsRequest),
    /// Add a pending work account.
    Connect(ConnectAccountRequest),
    /// Enroll or rotate a Gemini account via native Google sign-in.
    EnrollGemini(EnrollGeminiRequest),
    /// Authorize the saved workspace token for Codex workers.
    EnableCodex(AccountRevisionRequest),
    /// Store or clear a hosted assistant subscription token.
    SetToken(SetTokenRequest),
    /// Change an account's display alias.
    Rename(RenameAccountRequest),
    /// Set or clear an account's highest cleared data sensitivity tier.
    SetAccountTier(SetAccountTierRequest),
    /// Revoke an account.
    Revoke(AccountRevisionRequest),
    /// Discard a never-ready pending account.
    Discard(AccountRevisionRequest),
    /// Replace or clear the owner's priority pool tiers.
    Pool(SetPoolRequest),
    /// Read one worker's ordered account list and differing thread pins.
    Read(ReadWorkerRequest),
    /// Replace or clear one worker's ordered account list.
    Assign(AssignRoutesRequest),
    /// Start a sign-in runner for an account.
    #[serde(rename = "signin")]
    SignIn(SignInRequest),
    /// Poll a sign-in runner's state.
    #[serde(rename = "signin_status")]
    SignInStatus(SignInAccountRequest),
    /// Submit a browser OAuth authorization code to a sign-in runner.
    #[serde(rename = "signin_code")]
    SignInCode(SignInCodeRequest),
    /// Cancel an open sign-in runner.
    #[serde(rename = "signin_cancel")]
    SignInCancel(SignInCancelRequest),
    /// Re-sign in an existing account.
    Renew(SignInAccountRequest),
    /// Read automatic routing preview across workers on a relay.
    Routing(RoutingPreviewRequest),
    /// Set the owner's automatic routing default.
    SetDefault(SetDefaultRoutingRequest),
    /// Set one worker's automatic routing mode.
    SetMode(SetWorkerModeRequest),
    /// Replace or clear the owner's cross-provider model policy.
    SetModelPolicy(SetModelPolicyRequest),
    /// Set or clear one persona's model-policy complexity level.
    SetLevel(SetLevelRequest),
    /// Set or clear one worker's required data sensitivity tier.
    SetDataTier(SetDataTierRequest),
    /// Update daemon-only credentials in the hosted Paseo Secret.
    SetCredentials(SetCredentialsRequest),
}

impl WorkAccountAction {
    /// Validate the wrapped action payload structurally.
    pub fn valid(&self) -> bool {
        match self {
            Self::List(r) => r.relay.as_deref().is_none_or(|s| !s.is_empty()),
            Self::Connect(r) => r.valid(),
            Self::EnrollGemini(r) => r.valid(),
            Self::EnableCodex(r) | Self::Revoke(r) | Self::Discard(r) => r.valid(),
            Self::SetToken(r) => r.valid(),
            Self::Rename(r) => r.valid(),
            Self::SetAccountTier(r) => r.valid(),
            Self::Pool(r) => r.valid(),
            Self::Read(r) => !r.relay.is_empty(),
            Self::Assign(r) => r.valid(),
            Self::SignIn(r) => r.valid(),
            Self::SignInStatus(r) | Self::Renew(r) => r.valid(),
            Self::SignInCode(r) => r.valid(),
            Self::SignInCancel(r) => r.valid(),
            Self::Routing(r) => !r.relay.is_empty(),
            Self::SetDefault(r) => r.valid(),
            Self::SetMode(r) => r.valid(),
            Self::SetModelPolicy(r) => r.valid(),
            Self::SetLevel(r) => r.valid(),
            Self::SetDataTier(r) => r.valid(),
            Self::SetCredentials(r) => r.credentials.is_object(),
        }
    }
}

impl fmt::Debug for WorkAccountAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::List(r) => f.debug_tuple("List").field(r).finish(),
            Self::Connect(r) => f.debug_tuple("Connect").field(r).finish(),
            Self::EnrollGemini(r) => f.debug_tuple("EnrollGemini").field(r).finish(),
            Self::EnableCodex(r) => f.debug_tuple("EnableCodex").field(r).finish(),
            Self::SetToken(r) => f.debug_tuple("SetToken").field(r).finish(),
            Self::Rename(r) => f.debug_tuple("Rename").field(r).finish(),
            Self::SetAccountTier(r) => f.debug_tuple("SetAccountTier").field(r).finish(),
            Self::Revoke(r) => f.debug_tuple("Revoke").field(r).finish(),
            Self::Discard(r) => f.debug_tuple("Discard").field(r).finish(),
            Self::Pool(r) => f.debug_tuple("Pool").field(r).finish(),
            Self::Read(r) => f.debug_tuple("Read").field(r).finish(),
            Self::Assign(r) => f.debug_tuple("Assign").field(r).finish(),
            Self::SignIn(r) => f.debug_tuple("SignIn").field(r).finish(),
            Self::SignInStatus(r) => f.debug_tuple("SignInStatus").field(r).finish(),
            Self::SignInCode(r) => f.debug_tuple("SignInCode").field(r).finish(),
            Self::SignInCancel(r) => f.debug_tuple("SignInCancel").field(r).finish(),
            Self::Renew(r) => f.debug_tuple("Renew").field(r).finish(),
            Self::Routing(r) => f.debug_tuple("Routing").field(r).finish(),
            Self::SetDefault(r) => f.debug_tuple("SetDefault").field(r).finish(),
            Self::SetMode(r) => f.debug_tuple("SetMode").field(r).finish(),
            Self::SetModelPolicy(r) => f.debug_tuple("SetModelPolicy").field(r).finish(),
            Self::SetLevel(r) => f.debug_tuple("SetLevel").field(r).finish(),
            Self::SetDataTier(r) => f.debug_tuple("SetDataTier").field(r).finish(),
            Self::SetCredentials(r) => f.debug_tuple("SetCredentials").field(r).finish(),
        }
    }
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
        assert!(authorize_url_for("grok", "https://accounts.x.ai/oauth2/device").is_some());
        assert!(authorize_url_for(
            "grok",
            "https://accounts.x.ai/oauth2/device?user_code=WQZ8-GWWQ"
        )
        .is_some());
        assert!(authorize_url_for("grok", "https://auth.x.ai/oauth2/device").is_some());
        assert!(authorize_url_for("grok", "https://grok.com/supergrok").is_none());
        assert!(authorize_url_for("grok", "https://accounts.x.ai/other").is_none());
        assert!(authorize_url_for("grok", "https://evil.example/oauth2/device").is_none());
        assert!(is_signin_code_for("claude", "fixture-code#state"));
        assert!(!is_signin_code_for("claude", "4/0AeanS0_code"));
        assert!(is_signin_code_for("gemini", "4/0AeanS0_code"));
        assert!(!is_signin_code_for("codex", "fixture-code#state"));
        assert!(!is_signin_code_for("grok", "fixture-code#state"));
        assert!(is_user_code("ABCD-12345"));
        assert!(is_user_code("WXYZ-9876"));
        assert!(!is_user_code("abcd-12345"));
        assert!(!is_user_code("ABCD12345"));
        let account: Account = serde_json::from_str(
            r#"{"id":"wa_x","provider":"claude","alias":"A","org":null,"status":"ready","token":true,"token_expires_at":1900000000}"#,
        )
        .unwrap();
        assert_eq!(account.token_expires_at, Some(1_900_000_000));
        assert_eq!(account.max_data_tier, None);
    }

    #[test]
    fn data_tier_ordering_defaults_and_action_wire_format() {
        assert!(DataTier::Public < DataTier::Private);
        assert!(DataTier::Private < DataTier::Confidential);
        assert_eq!(DataTier::default(), DataTier::Private);

        assert!(DataTier::Public.allows(DataTier::Public));
        assert!(!DataTier::Public.allows(DataTier::Private));
        assert!(!DataTier::Public.allows(DataTier::Confidential));
        assert!(DataTier::Private.allows(DataTier::Public));
        assert!(DataTier::Private.allows(DataTier::Private));
        assert!(!DataTier::Private.allows(DataTier::Confidential));
        assert!(DataTier::Confidential.allows(DataTier::Confidential));

        assert_eq!(DataTier::default_max_for_provider("grok"), DataTier::Public);
        assert_eq!(
            DataTier::default_max_for_provider("codex"),
            DataTier::Private
        );
        assert_eq!(
            DataTier::default_max_for_provider("claude"),
            DataTier::Private
        );
        assert_eq!(
            DataTier::default_max_for_provider("gemini"),
            DataTier::Private
        );
        assert_eq!(
            DataTier::default_max_for_provider("future-consumer-provider"),
            DataTier::Public
        );

        let id = format!("wa_{}", "a".repeat(26));
        let set_tier: WorkAccountAction = serde_json::from_str(&format!(
            r#"{{"action":"set_account_tier","revision":"1","account":"{id}","max_data_tier":"private"}}"#
        ))
        .unwrap();
        assert!(set_tier.valid());
        let clear_tier: WorkAccountAction = serde_json::from_str(&format!(
            r#"{{"action":"set_account_tier","revision":"1","account":"{id}","max_data_tier":null}}"#
        ))
        .unwrap();
        assert!(clear_tier.valid());

        let agent = nostr::Keys::generate().public_key();
        let set_worker_tier: WorkAccountAction = serde_json::from_str(&format!(
            r#"{{"action":"set_data_tier","agent":"{agent}","relay":"wss://r.example","revision":"2","data_tier":"public"}}"#
        ))
        .unwrap();
        assert!(set_worker_tier.valid());
    }
}
