//! The owner's work account store and the direct-owner `workaccounts`
//! operation (`docs/work-account-routing.md` §Hosted account contract).
//!
//! Each owner has one manager-only Secret in their developer namespace. One
//! object keeps every change a single atomic write, and its
//! `resourceVersion` is the revision each edit names. Gemini enrollment stores
//! its sign-in alongside the ready status in this manager-only Secret.
use std::collections::BTreeMap;

use base64::{engine::general_purpose::STANDARD, Engine};
use zeroize::Zeroize;

use buzz_session_control::work_accounts::{
    is_account_id, is_alias, is_provider, is_subscription_token, routes_valid, Account, Entry,
    ListPolicy, Pool, Status, ACCOUNT_ID_CHARS, ACCOUNT_ID_PREFIX, MAX_ACCOUNTS,
};
use k8s_openapi::{api::core::v1::Secret, ByteString};
use kube::{api::PostParams, Api};
use nostr::PublicKey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::mobile_launch::{label_value, labelled, relay_endpoint, Registration, DATA_KEY, LABEL};

/// Label on the owner's store Secret.
pub(crate) const STORE_LABEL: &str = "buzz.voltage.cloud/work-accounts";
const STORE_KEY: &str = "accounts.json";
/// Thread pins listed by one `read`.
const MAX_LISTED_PINS: usize = 20;

/// One agy sign-in, stored only in the manager's Secret. Never format the value.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct GeminiLogin(String);

impl std::fmt::Debug for GeminiLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GeminiLogin(redacted)")
    }
}

impl Drop for GeminiLogin {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl GeminiLogin {
    pub(crate) fn value(&self) -> &str {
        &self.0
    }

    fn allowed(&self) -> bool {
        if self.0.is_empty() || self.0.len() > 8192 {
            return false;
        }
        let Ok(raw) = STANDARD.decode(&self.0) else {
            return false;
        };
        let raw = zeroize::Zeroizing::new(raw);
        #[derive(Deserialize)]
        struct SignIn<'a> {
            token: serde_json::Map<String, Value>,
            id_token_email: &'a str,
            auth_method: &'a str,
        }
        serde_json::from_slice::<SignIn<'_>>(&raw).is_ok_and(|saved| {
            // agy's native Google sign-in. The cached email is used only to
            // catch accidental account selection by the trusted subscriber.
            saved.auth_method == "consumer"
                && !saved.token.is_empty()
                && saved
                    .id_token_email
                    .rsplit_once('@')
                    .is_some_and(|(user, domain)| {
                        !user.is_empty() && !user.contains('@') && domain == "voltage.cloud"
                    })
        })
    }
}

/// A subscription token for the hosted assistant or a separately enabled
/// Codex worker. Never format the value. Only assistant tokens are included
/// in [`hosted_accounts`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct AccountToken(String);

impl std::fmt::Debug for AccountToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccountToken(redacted)")
    }
}

impl Drop for AccountToken {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl AccountToken {
    pub(crate) fn value(&self) -> &str {
        &self.0
    }

    /// Whether this is a subscription token of `provider`.
    fn allowed(&self, provider: &str) -> bool {
        is_subscription_token(provider, &self.0)
    }
}

/// Only the owner can authorize worker billing. The snapshot stays independent
/// of later changes to Paseo. A revoked enrollment keeps automatic routing
/// from silently falling back to the developer profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkerGrant {
    Active(AccountToken),
    Revoked,
}

pub(crate) type CodexWorker = WorkerGrant;
pub(crate) type ClaudeWorker = WorkerGrant;

/// One stored account. Only enrollment sets `org` and `ready`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Stored {
    pub(crate) id: String,
    pub(crate) provider: String,
    pub(crate) alias: String,
    #[serde(default)]
    pub(crate) org: Option<String>,
    pub(crate) status: Status,
    pub(crate) created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gemini_login: Option<GeminiLogin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex_worker: Option<CodexWorker>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) claude_worker: Option<ClaudeWorker>,
    /// The subscription token for the owner's hosted Paseo assistant. A
    /// manager older than this field refuses a store that has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) token: Option<AccountToken>,
}

impl Stored {
    pub(crate) fn worker_token(&self) -> Option<&AccountToken> {
        match &self.codex_worker {
            Some(CodexWorker::Active(token))
                if self.provider == crate::routing::CODEX && self.status == Status::Ready =>
            {
                Some(token)
            }
            _ => None,
        }
    }

    pub(crate) fn claude_worker_token(&self) -> Option<&AccountToken> {
        match &self.claude_worker {
            Some(ClaudeWorker::Active(token))
                if self.provider == crate::routing::CLAUDE && self.status == Status::Ready =>
            {
                Some(token)
            }
            _ => None,
        }
    }

    fn view(&self) -> Account {
        Account {
            id: self.id.clone(),
            provider: self.provider.clone(),
            alias: self.alias.clone(),
            org: self.org.clone(),
            status: self.status,
            cleanup_pending: false,
            token: self.token.is_some(),
            worker_token: self.provider == crate::routing::CLAUDE
                && matches!(self.claude_worker, Some(ClaudeWorker::Active(_))),
        }
    }
}

/// An owner's accounts and the revision they were read at. An absent store
/// has no accounts and the empty revision.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Store {
    pub(crate) accounts: Vec<Stored>,
    /// The owner's priority tiers. Phase 3 selects from them.
    pub(crate) pool: Pool,
    pub(crate) revision: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    owner: PublicKey,
    accounts: Vec<Stored>,
    #[serde(default, skip_serializing_if = "Pool::is_empty")]
    pool: Pool,
}

pub(crate) fn failed(code: &str) -> Value {
    let error = match code {
        "work_accounts_disabled" => "Work account routing is not enabled on this Sandbox manager.",
        "work_accounts_conflict" => "Work accounts changed. Refresh and review before retrying.",
        "invalid_work_accounts" => "The work account request is invalid.",
        "work_account_limit" => "This owner already has the most work accounts the manager keeps.",
        "work_account_revoke_incomplete" => "The account is revoked, but a session that could still start on it has not stopped yet. Revoke it again to finish.",
        "work_account_delivery_failed" => "The account was saved, but the hosted Paseo daemon was not updated. Retry.",
        _ => "Work accounts could not be read or updated. Refresh and retry.",
    };
    json!({"ok": false, "code": code, "error": error})
}

fn unavailable() -> Value {
    failed("work_accounts_unavailable")
}

/// Whether every pooled ID names one of `accounts`.
fn pooled(pool: &Pool, accounts: &[Stored]) -> bool {
    pool.tiers
        .iter()
        .flatten()
        .all(|id| accounts.iter().any(|account| &account.id == id))
}

/// The store Secret's name for `owner`.
pub(crate) fn store_name(owner: PublicKey) -> String {
    let hash = Sha256::digest(format!("work-accounts\n{owner}").as_bytes());
    format!("buzz-work-accounts-{}", hex(&hash[..20]))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A fresh account ID from OS randomness.
fn new_account_id() -> Result<String, Value> {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut bytes = [0u8; ACCOUNT_ID_CHARS];
    getrandom::fill(&mut bytes).map_err(|_| unavailable())?;
    let rest: String = bytes
        .iter()
        .map(|b| ALPHABET[usize::from(b % 32)] as char)
        .collect();
    Ok(format!("{ACCOUNT_ID_PREFIX}{rest}"))
}

impl Store {
    /// Read `owner`'s store. Anything that does not bind this owner, name
    /// and namespace, or that this manager cannot read, is an error.
    pub(crate) async fn load(
        client: kube::Client,
        namespace: &str,
        owner: PublicKey,
    ) -> Result<Self, Value> {
        let api: Api<Secret> = Api::namespaced(client, namespace);
        let name = store_name(owner);
        let Some(secret) = api.get_opt(&name).await.map_err(|_| unavailable())? else {
            return Ok(Self::default());
        };
        Self::parse(&secret, owner, namespace).ok_or_else(unavailable)
    }

    fn parse(secret: &Secret, owner: PublicKey, namespace: &str) -> Option<Self> {
        let labelled = secret
            .metadata
            .labels
            .as_ref()
            .and_then(|labels| labels.get(STORE_LABEL))
            .map(String::as_str)
            == Some("v1");
        let data = secret.data.as_ref()?.get(STORE_KEY)?;
        let file: File = serde_json::from_slice(&data.0).ok()?;
        let valid = labelled
            && file.version == 1
            && file.owner == owner
            && secret.metadata.namespace.as_deref() == Some(namespace)
            && secret.metadata.name.as_deref() == Some(&store_name(owner))
            && file.accounts.len() <= MAX_ACCOUNTS
            && file.accounts.iter().enumerate().all(|(index, account)| {
                is_account_id(&account.id)
                    && is_alias(&account.alias)
                    && !account.provider.is_empty()
                    && match (
                        account.provider.as_str(),
                        account.status,
                        &account.gemini_login,
                    ) {
                        ("gemini", Status::Ready | Status::OnHold, Some(login)) => login.allowed(),
                        ("gemini", Status::Ready, None) | (_, _, Some(_)) => false,
                        (_, _, None) => true,
                    }
                    && match (
                        &account.codex_worker,
                        account.provider.as_str(),
                        account.status,
                    ) {
                        (
                            Some(CodexWorker::Active(token)),
                            "codex",
                            Status::Ready | Status::OnHold,
                        ) => token.allowed("codex"),
                        (Some(CodexWorker::Revoked), "codex", Status::Revoked) => true,
                        (Some(_), _, _) | (None, "codex", Status::Ready) => false,
                        (None, _, _) => true,
                    }
                    && match (
                        &account.claude_worker,
                        account.provider.as_str(),
                        account.status,
                    ) {
                        (
                            Some(ClaudeWorker::Active(token)),
                            "claude",
                            Status::Ready | Status::OnHold,
                        ) => token.allowed("claude"),
                        (Some(ClaudeWorker::Revoked), "claude", Status::Revoked) => true,
                        (Some(_), _, _) => false,
                        (None, _, _) => true,
                    }
                    && account.token.as_ref().is_none_or(|token| {
                        account.status != Status::Revoked && token.allowed(&account.provider)
                    })
                    && file.accounts[..index].iter().all(|a| a.id != account.id)
            })
            && file.pool.valid()
            && pooled(&file.pool, &file.accounts);
        valid.then(|| Self {
            accounts: file.accounts,
            pool: file.pool,
            revision: secret.metadata.resource_version.clone().unwrap_or_default(),
        })
    }

    /// The account with this ID, whatever its provider or status.
    pub(crate) fn get(&self, id: &str) -> Option<&Stored> {
        self.accounts.iter().find(|account| account.id == id)
    }

    /// Write `accounts` if the store is still at `revision`. The empty
    /// revision creates the store and fails if one already exists.
    pub(crate) async fn write(
        client: kube::Client,
        namespace: &str,
        owner: PublicKey,
        revision: &str,
        accounts: Vec<Stored>,
        pool: Pool,
    ) -> Result<Self, Value> {
        let api: Api<Secret> = Api::namespaced(client, namespace);
        let name = store_name(owner);
        let text = serde_json::to_string(&File {
            version: 1,
            owner,
            accounts: accounts.clone(),
            pool: pool.clone(),
        })
        .map_err(|_| unavailable())?;
        let mut secret = Secret {
            string_data: Some(BTreeMap::from([(STORE_KEY.into(), text)])),
            type_: Some("Opaque".into()),
            ..Default::default()
        };
        secret.metadata.name = Some(name.clone());
        secret.metadata.namespace = Some(namespace.into());
        secret.metadata.labels = Some(BTreeMap::from([(STORE_LABEL.into(), "v1".into())]));
        let written = if revision.is_empty() {
            api.create(&PostParams::default(), &secret).await
        } else {
            secret.metadata.resource_version = Some(revision.into());
            api.replace(&name, &PostParams::default(), &secret).await
        };
        match written {
            Ok(written) => Ok(Self {
                accounts,
                pool,
                revision: written.metadata.resource_version.unwrap_or_default(),
            }),
            Err(kube::Error::Api(error)) if error.code == 409 => {
                Err(failed("work_accounts_conflict"))
            }
            Err(_) => Err(unavailable()),
        }
    }

    fn listed(&self, enabled: bool) -> Value {
        let accounts: Vec<Account> = self.accounts.iter().map(Stored::view).collect();
        json!({"ok": true, "enabled": enabled, "revision": self.revision, "accounts": accounts,
            "pool": self.pool})
    }
}

/// A direct-owner work account request.
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
pub(crate) enum Request {
    /// The owner's accounts and whether routing is enabled. With `relay`,
    /// also each account's usage-limit mark and the owner's workers on that
    /// relay with their account lists.
    List {
        #[serde(default)]
        relay: Option<String>,
    },
    /// Add a pending account. Enrollment makes it ready. Without an alias
    /// the account shows its provider's name until a sign-in reports an
    /// email ([`default_alias`]).
    Connect {
        revision: String,
        provider: String,
        #[serde(default)]
        alias: Option<String>,
    },
    /// Enroll or rotate a named Gemini account using native Google sign-in.
    #[serde(rename = "enroll_gemini")]
    EnrollGemini {
        revision: String,
        account: String,
        login: GeminiLogin,
    },
    /// Authorize the saved workspace token for this owner's Codex workers.
    #[serde(rename = "enable_codex")]
    EnableCodex { revision: String, account: String },
    /// Authorize the saved Claude subscription token for concurrent Claude workers.
    #[serde(rename = "enable_claude")]
    EnableClaude { revision: String, account: String },
    /// Store (`token`) or clear (`null`) the subscription token the owner's
    /// hosted Paseo assistant uses for a Claude or Codex account
    /// ([`hosted_accounts`]). `token` must be present.
    #[serde(rename = "set_token")]
    SetToken {
        revision: String,
        account: String,
        #[serde(deserialize_with = "Option::deserialize")]
        token: Option<AccountToken>,
    },
    /// Change an account's display alias. Its ID and pins are unchanged.
    Rename {
        revision: String,
        account: String,
        alias: String,
    },
    /// Revoke an account. Launches routed to it fail; none falls through.
    /// The account stays in the pool, where selection skips it.
    Revoke { revision: String, account: String },
    /// Replace the owner's pool tiers. Empty tiers clear the pool.
    Pool {
        revision: String,
        tiers: Vec<Vec<String>>,
    },
    /// One worker's account list and the thread pins that differ from its
    /// first entry.
    Read { agent: PublicKey, relay: String },
    /// Replace one worker's account list if its registration is still at
    /// `revision`. An empty list clears routing.
    Assign {
        agent: PublicKey,
        relay: String,
        revision: String,
        routes: Vec<Entry>,
        /// Fallback and review policy. Absent keeps the stored policy, so
        /// an editor that does not know policies never resets one. A
        /// cleared list drops it.
        #[serde(default)]
        policy: Option<ListPolicy>,
    },
    /// Open a sign-in runner for a Claude account. In the terminal flow the
    /// owner completes Anthropic's own sign-in in its terminal; in the
    /// browser flow the runner reports the authorize URL and takes one code
    /// through `signin_code`.
    #[serde(rename = "signin")]
    SignIn {
        account: String,
        #[serde(default)]
        flow: crate::claude_signin::Flow,
    },
    /// The sign-in runner's state; a finished one updates the account.
    #[serde(rename = "signin_status")]
    SignInStatus { account: String },
    /// Every worker's routing on `relay`: the owner's default, each
    /// worker's setting, what its launches use, and why a worker keeps its
    /// developer profile (`crate::auto_routing`).
    Routing { relay: String },
    /// Set the owner's default for workers without their own setting, if
    /// the default is still at `revision` (empty while it was never set).
    #[serde(rename = "set_default")]
    SetDefault {
        revision: String,
        default: crate::auto_routing::Mode,
    },
    /// Set one worker's routing if its registration is still at
    /// `revision`. `auto` and `off` also clear a custom list; `default`
    /// follows the owner's default.
    #[serde(rename = "set_mode")]
    SetMode {
        agent: PublicKey,
        relay: String,
        revision: String,
        mode: crate::auto_routing::Setting,
    },
    /// Close an open sign-in runner. With `attempt`, only that runner.
    #[serde(rename = "signin_cancel")]
    SignInCancel {
        account: String,
        #[serde(default)]
        attempt: Option<String>,
    },
    /// Write one authorization code to the browser-flow sign-in runner
    /// `attempt` names. The code is passed on once and never logged or
    /// stored.
    #[serde(rename = "signin_code")]
    SignInCode {
        account: String,
        attempt: String,
        code: String,
    },
}

/// A sign-in action, for [`crate::claude_signin`].
pub(crate) enum SignIn<'a> {
    Start(&'a str, crate::claude_signin::Flow),
    Status(&'a str),
    /// Account, attempt, code.
    Code(&'a str, &'a str, &'a str),
    /// Account, and the attempt to close if one is named.
    Cancel(&'a str, Option<&'a str>),
}

/// The alias of an account connected without one: its provider's name.
/// A sign-in that reports an email replaces it.
pub(crate) fn default_alias(provider: &str) -> &'static str {
    match provider {
        crate::routing::CLAUDE => "Claude Code",
        "codex" => "Codex",
        _ => "Work account",
    }
}

impl Request {
    /// The Claude sign-in action this request is, if any.
    pub(crate) fn signin(&self) -> Option<SignIn<'_>> {
        match self {
            Self::SignIn { account, flow } => Some(SignIn::Start(account, *flow)),
            Self::SignInStatus { account } => Some(SignIn::Status(account)),
            Self::SignInCode {
                account,
                attempt,
                code,
            } => Some(SignIn::Code(account, attempt, code)),
            Self::SignInCancel { account, attempt } => {
                Some(SignIn::Cancel(account, attempt.as_deref()))
            }
            _ => None,
        }
    }

    /// Whether an owner's enrolled hosted gateway may send this request
    /// (`crate::manager::Work::Gateway`). Revoking an account and replacing
    /// the pool stay owner-key only. A subscription token is for the hosted
    /// assistant itself, which hosted Ghost Kitchen Setup sets as the gateway.
    pub(crate) fn gateway_may(&self) -> bool {
        match self {
            Self::List { .. }
            | Self::Read { .. }
            | Self::Connect { .. }
            | Self::SetToken { .. }
            | Self::Rename { .. }
            | Self::Assign { .. }
            | Self::SignIn { .. }
            | Self::SignInStatus { .. }
            | Self::SignInCode { .. }
            | Self::SignInCancel { .. }
            | Self::Routing { .. }
            | Self::SetDefault { .. }
            | Self::SetMode { .. } => true,
            // A Gemini login is a credential: like `enroll`, owner-key only.
            Self::Revoke { .. }
            | Self::Pool { .. }
            | Self::EnrollGemini { .. }
            | Self::EnableCodex { .. }
            | Self::EnableClaude { .. } => false,
        }
    }

    /// Whether the manager runs this request with its routing policy
    /// ([`crate::auto_routing::run`]).
    pub(crate) fn automatic(&self) -> bool {
        matches!(
            self,
            Self::Routing { .. } | Self::SetDefault { .. } | Self::SetMode { .. }
        )
    }

    /// Whether a success can change what the hosted Paseo daemon receives
    /// ([`hosted_accounts`]): a token, an alias, or a revoke. Connect,
    /// Gemini enrollment, and the pool never change it, so they never
    /// report a delivery failure after their write is saved.
    pub(crate) fn changes_delivery(&self) -> bool {
        matches!(
            self,
            Self::SetToken { .. } | Self::Rename { .. } | Self::Revoke { .. }
        )
    }

    /// The account a revoke names.
    pub(crate) fn revokes(&self) -> Option<&str> {
        match self {
            Self::Revoke { account, .. } => Some(account),
            _ => None,
        }
    }
}

impl Request {
    /// Run as `owner`, the verified direct signer, in their namespace.
    pub(crate) async fn run(
        self,
        client: kube::Client,
        namespace: &str,
        owner: PublicKey,
        enabled: bool,
    ) -> Value {
        match self.execute(client, namespace, owner, enabled).await {
            Ok(value) | Err(value) => value,
        }
    }

    async fn execute(
        self,
        client: kube::Client,
        namespace: &str,
        owner: PublicKey,
        enabled: bool,
    ) -> Result<Value, Value> {
        if !enabled {
            return match self {
                Self::List { .. } => {
                    Ok(json!({"ok": true, "enabled": false, "revision": "", "accounts": []}))
                }
                _ => Err(failed("work_accounts_disabled")),
            };
        }
        let store = Store::load(client.clone(), namespace, owner).await?;
        // A stale revision whose stored value already equals the request is
        // that write's success, so a lost or failed reply is safe to retry.
        let edit = |revision: &str, accounts: Vec<Stored>, pool: Pool| {
            let client = client.clone();
            let revision = revision.to_owned();
            let store = store.clone();
            async move {
                if revision != store.revision {
                    if accounts == store.accounts && pool == store.pool {
                        return Ok(store);
                    }
                    return Err(failed("work_accounts_conflict"));
                }
                Store::write(client, namespace, owner, &revision, accounts, pool).await
            }
        };
        let pool = store.pool.clone();
        let mut accounts = store.accounts.clone();
        let updated = match self {
            Self::List { relay: None } => return Ok(store.listed(true)),
            Self::List { relay: Some(relay) } => {
                let relay = relay_endpoint(&relay).map_err(|_| failed("invalid_work_accounts"))?;
                return detailed(&client, namespace, owner, &store, &relay).await;
            }
            // The manager runs these with the Claude runner's settings, and
            // the routing actions with its routing policy.
            Self::SignIn { .. }
            | Self::SignInStatus { .. }
            | Self::SignInCode { .. }
            | Self::SignInCancel { .. }
            | Self::Routing { .. }
            | Self::SetDefault { .. }
            | Self::SetMode { .. } => return Err(failed("invalid_work_accounts")),
            Self::Connect {
                revision,
                provider,
                alias,
            } => {
                let alias = alias.unwrap_or_else(|| default_alias(&provider).to_owned());
                if !is_provider(&provider) || !is_alias(&alias) {
                    return Err(failed("invalid_work_accounts"));
                }
                if accounts.len() >= MAX_ACCOUNTS {
                    return Err(failed("work_account_limit"));
                }
                accounts.push(Stored {
                    id: new_account_id()?,
                    provider,
                    alias,
                    org: None,
                    status: Status::Pending,
                    created_at: nostr::Timestamp::now().as_secs(),
                    gemini_login: None,
                    codex_worker: None,
                    claude_worker: None,
                    token: None,
                });
                edit(&revision, accounts, pool).await?
            }
            Self::EnrollGemini {
                revision,
                account,
                login,
            } => {
                let entry = accounts
                    .iter_mut()
                    .find(|a| {
                        a.id == account
                            && a.provider == crate::routing::GEMINI
                            && a.status != Status::Revoked
                    })
                    .filter(|_| login.allowed())
                    .ok_or_else(|| failed("invalid_work_accounts"))?;
                entry.status = Status::Ready;
                entry.org = Some("voltage.cloud".into());
                entry.gemini_login = Some(login);
                edit(&revision, accounts, pool).await?
            }
            Self::EnableCodex { revision, account } => {
                let entry = accounts
                    .iter_mut()
                    .find(|a| a.id == account && a.provider == crate::routing::CODEX)
                    .ok_or_else(|| failed("invalid_work_accounts"))?;
                if entry.status == Status::Pending {
                    let token = entry
                        .token
                        .clone()
                        .ok_or_else(|| failed("invalid_work_accounts"))?;
                    entry.codex_worker = Some(CodexWorker::Active(token));
                    entry.status = Status::Ready;
                } else if entry.worker_token().is_none()
                    || entry.worker_token() != entry.token.as_ref()
                {
                    return Err(failed("invalid_work_accounts"));
                }
                edit(&revision, accounts, pool).await?
            }
            Self::EnableClaude { revision, account } => {
                let entry = accounts
                    .iter_mut()
                    .find(|a| a.id == account && a.provider == crate::routing::CLAUDE)
                    .ok_or_else(|| failed("invalid_work_accounts"))?;
                if entry.status == Status::Pending
                    || (entry.status == Status::Ready && entry.claude_worker.is_none())
                {
                    let token = entry
                        .token
                        .clone()
                        .ok_or_else(|| failed("invalid_work_accounts"))?;
                    entry.claude_worker = Some(ClaudeWorker::Active(token));
                    entry.status = Status::Ready;
                } else if entry.claude_worker_token().is_none()
                    || entry.claude_worker_token() != entry.token.as_ref()
                {
                    return Err(failed("invalid_work_accounts"));
                }
                edit(&revision, accounts, pool).await?
            }
            Self::SetToken {
                revision,
                account,
                token,
            } => {
                let entry = accounts
                    .iter_mut()
                    .find(|a| a.id == account && a.status != Status::Revoked)
                    .filter(|a| {
                        takes_token(&a.provider)
                            && token
                                .as_ref()
                                .is_none_or(|token| token.allowed(&a.provider))
                    })
                    .ok_or_else(|| failed("invalid_work_accounts"))?;
                entry.token = token;
                edit(&revision, accounts, pool).await?
            }
            Self::Rename {
                revision,
                account,
                alias,
            } => {
                let entry = accounts
                    .iter_mut()
                    .find(|a| a.id == account)
                    .filter(|_| is_alias(&alias))
                    .ok_or_else(|| failed("invalid_work_accounts"))?;
                entry.alias = alias;
                edit(&revision, accounts, pool).await?
            }
            Self::Revoke { revision, account } => {
                let entry = accounts
                    .iter_mut()
                    .find(|a| a.id == account)
                    .ok_or_else(|| failed("invalid_work_accounts"))?;
                entry.status = Status::Revoked;
                entry.gemini_login = None;
                if entry.codex_worker.is_some() {
                    entry.codex_worker = Some(CodexWorker::Revoked);
                }
                if entry.claude_worker.is_some() {
                    entry.claude_worker = Some(ClaudeWorker::Revoked);
                }
                entry.token = None;
                edit(&revision, accounts, pool).await?
            }
            Self::Pool { revision, tiers } => {
                // Every pooled account is this owner's and not revoked.
                let pool = Pool { tiers };
                let known = pool.tiers.iter().flatten().all(|id| {
                    store
                        .get(id)
                        .is_some_and(|account| account.status != Status::Revoked)
                });
                if !pool.valid() || !known {
                    return Err(failed("invalid_work_accounts"));
                }
                edit(&revision, accounts, pool).await?
            }
            Self::Read { agent, relay } => {
                let relay = relay_endpoint(&relay).map_err(|_| failed("invalid_work_accounts"))?;
                let (secret, saved) =
                    registration(&client, namespace, owner, agent, &relay).await?;
                return worker(&client, namespace, &secret, &saved).await;
            }
            Self::Assign {
                agent,
                relay,
                revision,
                routes,
                policy,
            } => {
                let relay = relay_endpoint(&relay).map_err(|_| failed("invalid_work_accounts"))?;
                // Every account entry names an existing, unrevoked account
                // of this owner with the same provider. Launches check again.
                let known = routes.iter().filter_map(Entry::account).all(|route| {
                    store.get(&route.account).is_some_and(|account| {
                        account.provider == route.provider && account.status != Status::Revoked
                    })
                });
                // A policy needs a list: a cleared worker is version 1.
                let bound = !routes.is_empty() || policy.is_none_or(|p| p.is_default());
                if revision.is_empty()
                    || revision.len() > 256
                    || !routes_valid(&routes)
                    || !known
                    || !bound
                {
                    return Err(failed("invalid_work_accounts"));
                }
                return assign(
                    &client,
                    namespace,
                    owner,
                    agent,
                    &relay,
                    &revision,
                    (routes, policy),
                )
                .await;
            }
        };
        Ok(updated.listed(true))
    }
}

/// Whether `provider` takes a subscription token ([`Request::SetToken`]).
fn takes_token(provider: &str) -> bool {
    provider == crate::routing::CLAUDE || provider == "codex"
}

/// Version of the [`hosted_accounts`] value.
const HOSTED_ACCOUNTS_VERSION: u32 = 1;

/// The value of the hosted Paseo daemon's `BUZZ_PASEO_WORK_ACCOUNTS`
/// (`crate::paseo::WORK_ACCOUNTS_KEY`): compact JSON
/// `{"version":1,"accounts":[{"id","provider","alias","token"}]}` with every
/// account that has a subscription token and is neither revoked nor on hold,
/// in connection order (`created_at`, then ID). `None` when no account
/// qualifies. The value holds tokens: never log or format it.
pub(crate) fn hosted_accounts(store: &Store) -> Result<Option<Zeroizing<String>>, Value> {
    #[derive(Serialize)]
    struct Hosted<'a> {
        id: &'a str,
        provider: &'a str,
        alias: &'a str,
        token: &'a str,
    }
    #[derive(Serialize)]
    struct File<'a> {
        version: u32,
        accounts: Vec<Hosted<'a>>,
    }
    let mut accounts: Vec<(u64, Hosted<'_>)> = store
        .accounts
        .iter()
        .filter(|account| !matches!(account.status, Status::Revoked | Status::OnHold))
        .filter_map(|account| {
            let hosted = Hosted {
                id: &account.id,
                provider: &account.provider,
                alias: &account.alias,
                token: account.token.as_ref()?.value(),
            };
            Some((account.created_at, hosted))
        })
        .collect();
    if accounts.is_empty() {
        return Ok(None);
    }
    accounts.sort_by(|(a, x), (b, y)| (a, x.id).cmp(&(b, y.id)));
    let accounts = accounts.into_iter().map(|(_, hosted)| hosted).collect();
    serde_json::to_string(&File {
        version: HOSTED_ACCOUNTS_VERSION,
        accounts,
    })
    .map(|text| Some(Zeroizing::new(text)))
    .map_err(|_| unavailable())
}

/// The listing with what an owner's Accounts page shows beside it: when a
/// usage-limit mark on each account ends, and every worker of this owner on
/// `relay` with the accounts its list names. An unreadable marks store only
/// sets `marks_unavailable`; selection still fails closed on it.
async fn detailed(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    store: &Store,
    relay: &str,
) -> Result<Value, Value> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let (saved, truncated) =
        crate::agent_config::registrations(&api, owner, relay, namespace).await?;
    let marks = crate::marks::load(client, namespace, owner).await;
    let now = nostr::Timestamp::now().as_secs();
    let mut listed = store.listed(true);
    if let (Ok(marks), Some(accounts)) = (&marks, listed["accounts"].as_array_mut()) {
        for account in accounts {
            let until = account["id"]
                .as_str()
                .and_then(|id| marks.exhausted(id, now))
                .flatten();
            if let Some(until) = until {
                account["exhausted_until"] = until.into();
            }
        }
    }
    let workers: Vec<Value> = saved
        .iter()
        .map(|(saved, _)| {
            let accounts: Vec<&str> = saved
                .routes
                .iter()
                .filter_map(Entry::account)
                .map(|route| route.account.as_str())
                .collect();
            json!({"agent": saved.agent, "name": crate::agent_config::name(saved),
                "accounts": accounts})
        })
        .collect();
    listed["workers"] = workers.into();
    listed["workers_truncated"] = truncated.into();
    if marks.is_err() {
        listed["marks_unavailable"] = true.into();
    }
    Ok(listed)
}

/// The registration Secret and its parsed value, bound to this owner.
pub(crate) async fn registration(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    agent: PublicKey,
    relay: &str,
) -> Result<(Secret, Registration), Value> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let missing = || failed("agent_registration_unavailable");
    let secret = api
        .get_opt(&Registration::name(owner, agent, relay))
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(missing)?;
    let mut saved: Registration = secret
        .data
        .as_ref()
        .and_then(|data| data.get(DATA_KEY))
        .and_then(|data| serde_json::from_slice(&data.0).ok())
        .ok_or_else(missing)?;
    saved.mode = crate::auto_routing::setting_of(&secret, &saved).map_err(|()| missing())?;
    if !labelled(&secret, &saved)
        || !saved.supported()
        || saved.owner != owner
        || saved.agent != agent
        || saved.relay != relay
        || saved.payload["launch"]["owner_pubkey"].as_str() != Some(&owner.to_hex())
    {
        return Err(missing());
    }
    Ok((secret, saved))
}

/// Replace the list with one resourceVersion-checked write of the whole
/// registration. A lost response is safe to retry: a conflict whose stored
/// list already equals the requested one is that write's success.
async fn assign(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    agent: PublicKey,
    relay: &str,
    revision: &str,
    (routes, policy): (Vec<Entry>, Option<ListPolicy>),
) -> Result<Value, Value> {
    let (_, current) = registration(client, namespace, owner, agent, relay).await?;
    // The policy this write stores; an empty list stores the default.
    let policy = match routes.is_empty() {
        true => ListPolicy::default(),
        false => policy.unwrap_or(current.policy),
    };
    // Clearing a list chooses the developer profile, as it did before
    // automatic routing, so an older Setup's clear keeps its meaning. A
    // custom list needs no setting.
    let mode = routes
        .is_empty()
        .then_some(crate::auto_routing::Setting::Off);
    let (secret, saved) = rewrite(
        client,
        (namespace, owner, agent, relay),
        revision,
        |saved| saved.routes == routes && saved.policy == policy && saved.mode == mode,
        |saved| {
            saved.set_routes(routes.clone(), policy);
            saved.set_setting(mode);
        },
    )
    .await?;
    worker(client, namespace, &secret, &saved).await
}

/// Change one worker's registration with one resourceVersion-checked write
/// of the whole Secret, if it is still at `revision`. `done` tells whether a
/// registration already holds the change: a stale revision or a conflict
/// whose stored registration is done is that write's success, so a lost
/// response is safe to retry.
pub(crate) async fn rewrite(
    client: &kube::Client,
    (namespace, owner, agent, relay): (&str, PublicKey, PublicKey, &str),
    revision: &str,
    done: impl Fn(&Registration) -> bool,
    change: impl FnOnce(&mut Registration),
) -> Result<(Secret, Registration), Value> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let (mut secret, mut saved) = registration(client, namespace, owner, agent, relay).await?;
    if secret.metadata.resource_version.as_deref() != Some(revision) {
        if done(&saved) {
            return Ok((secret, saved));
        }
        return Err(failed("work_accounts_conflict"));
    }
    change(&mut saved);
    crate::auto_routing::annotate_off(
        &mut secret,
        saved.mode == Some(crate::auto_routing::Setting::Off),
    );
    let text = serde_json::to_vec(&saved).map_err(|_| unavailable())?;
    secret
        .data
        .get_or_insert_default()
        .insert(DATA_KEY.into(), ByteString(text));
    // The label follows the version, so an older manager refuses a routed
    // worker and a cleared list is readable by it again.
    secret
        .metadata
        .labels
        .get_or_insert_default()
        .insert(LABEL.into(), label_value(saved.version).into());
    let name = Registration::name(owner, agent, relay);
    match api.replace(&name, &PostParams::default(), &secret).await {
        Ok(written) => Ok((written, saved)),
        Err(kube::Error::Api(error)) if error.code == 409 => {
            let (secret, saved) = registration(client, namespace, owner, agent, relay).await?;
            if done(&saved) {
                return Ok((secret, saved));
            }
            Err(failed("work_accounts_conflict"))
        }
        Err(_) => Err(unavailable()),
    }
}

/// A worker's list, its registration revision, and up to
/// [`MAX_LISTED_PINS`] thread pins on another account than entry 1.
async fn worker(
    client: &kube::Client,
    namespace: &str,
    secret: &Secret,
    saved: &Registration,
) -> Result<Value, Value> {
    // Pins that differ from entry 1. A selector first entry has no fixed
    // account, so every pin is listed.
    let first = saved
        .routes
        .first()
        .and_then(Entry::account)
        .map(|route| route.account.as_str());
    let (pins, truncated) = if !saved.routes.is_empty() {
        let pins =
            crate::routing::list_pins(client, namespace, saved.owner, saved.agent, &saved.relay)
                .await?;
        let differing: Vec<_> = pins
            .iter()
            .filter(|pin| Some(pin.account.as_str()) != first)
            .collect();
        let truncated = differing.len() > MAX_LISTED_PINS;
        let shown: Vec<Value> = differing
            .into_iter()
            .take(MAX_LISTED_PINS)
            .map(|pin| {
                json!({"channel_id": pin.channel_id, "thread_root": pin.thread_root,
                    "provider": pin.provider, "account": pin.account})
            })
            .collect();
        (shown, truncated)
    } else {
        (Vec::new(), false)
    };
    Ok(json!({"ok": true, "agent": saved.agent,
        "revision": secret.metadata.resource_version, "routes": saved.routes,
        "policy": saved.policy, "compatible_providers": crate::routing::compatible_providers(saved),
        "pins": pins, "pins_truncated": truncated}))
}

#[cfg(test)]
#[path = "work_accounts_tests.rs"]
mod tests;
