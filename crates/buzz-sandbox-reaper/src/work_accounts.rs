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
    is_account_id, is_alias, is_provider, is_subscription_token, routes_valid, Account, DataTier,
    Entry, ListPolicy, Pool, Status, ACCOUNT_ID_CHARS, ACCOUNT_ID_PREFIX, MAX_ACCOUNTS,
};
use buzz_session_control::{ManagerError, RefusalCode};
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
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }

    pub(crate) fn value(&self) -> &str {
        &self.0
    }

    pub(crate) fn allowed(&self) -> bool {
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

/// One Grok Build CLI `auth.json` sign-in, stored only in the manager's Secret.
/// Never format the value.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct GrokLogin(String);

impl std::fmt::Debug for GrokLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GrokLogin(redacted)")
    }
}

impl Drop for GrokLogin {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl GrokLogin {
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }

    pub(crate) fn value(&self) -> &str {
        &self.0
    }

    pub(crate) fn allowed(&self) -> bool {
        if self.0.is_empty()
            || self.0.len() > 8192
            || self.0.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return false;
        }
        let Ok(raw) = STANDARD.decode(&self.0) else {
            return false;
        };
        let raw = zeroize::Zeroizing::new(raw);
        if raw.is_empty() || raw.len() > 6144 || STANDARD.encode(&*raw) != self.0 {
            return false;
        }
        let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&raw) else {
            return false;
        };
        if map
            .get("access_token")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            return true;
        }
        map.values().any(|entry| {
            entry
                .as_object()
                .and_then(|obj| obj.get("key"))
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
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
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }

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
pub(crate) enum CodexWorker {
    Active(AccountToken),
    Revoked,
}

/// Per-account Codex refresh broker grant (`wa_<26>.<32hex>.seed`). Never
/// holds upstream OpenAI tokens (those stay in `buzz-codex-broker-<key>`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CodexBrokerGrant {
    pub(crate) url: String,
    pub(crate) ca_certificate: String,
    pub(crate) refresh_token: String,
}

impl std::fmt::Debug for CodexBrokerGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CodexBrokerGrant(redacted)")
    }
}

impl Drop for CodexBrokerGrant {
    fn drop(&mut self) {
        self.refresh_token.zeroize();
    }
}

impl CodexBrokerGrant {
    pub(crate) fn allowed(&self, account_id: &str) -> bool {
        let Ok(parsed) = url::Url::parse(&self.url) else {
            return false;
        };
        let url_ok = parsed.scheme() == "https"
            && parsed.host_str().is_some()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.path() == "/oauth/token"
            && parsed.query().is_none()
            && parsed.fragment().is_none();
        let cert_ok = self.ca_certificate.len() <= 8192
            && self
                .ca_certificate
                .starts_with("-----BEGIN CERTIFICATE-----\n")
            && self
                .ca_certificate
                .trim_end()
                .ends_with("-----END CERTIFICATE-----");
        let token_ok = self
            .refresh_token
            .strip_prefix(account_id)
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(|rest| rest.strip_suffix(".seed"))
            .is_some_and(|hex| {
                hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            });
        url_ok && cert_ok && token_ok
    }
}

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
    pub(crate) grok_login: Option<GrokLogin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex_worker: Option<CodexWorker>,
    /// Per-account K8s-CAS Codex broker grant (`wa_<26>.<32hex>.seed`) for
    /// concurrent agent pods and Paseo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex_grant: Option<CodexBrokerGrant>,
    /// The subscription token for the owner's hosted Paseo assistant. A
    /// manager older than this field refuses a store that has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) token: Option<AccountToken>,
    /// Unix seconds when a stored long-lived subscription token expires, if
    /// known (for example 365 days after `claude setup-token`). Selection
    /// skips expired tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) token_expires_at: Option<u64>,
    /// Highest data sensitivity tier this account is cleared for. When absent,
    /// [`DataTier::default_max_for_provider`] applies (`public` for `grok`,
    /// `private` for other providers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_data_tier: Option<DataTier>,
}

impl Stored {
    pub(crate) fn worker_token(&self) -> Option<&AccountToken> {
        match &self.codex_worker {
            Some(CodexWorker::Active(token))
                if crate::routing::Provider::parse(&self.provider)
                    == Some(crate::routing::Provider::Codex)
                    && self.status == Status::Ready =>
            {
                Some(token)
            }
            _ => None,
        }
    }

    /// The per-account K8s-CAS Codex broker grant for a ready Codex account.
    pub(crate) fn codex_grant(&self) -> Option<&CodexBrokerGrant> {
        (crate::routing::Provider::parse(&self.provider) == Some(crate::routing::Provider::Codex)
            && self.status == Status::Ready)
            .then_some(self.codex_grant.as_ref())
            .flatten()
    }

    /// Whether a stored long-lived token has reached its recorded expiry.
    pub(crate) fn is_token_expired(&self, now: u64) -> bool {
        self.token_expires_at.is_some_and(|exp| now >= exp)
    }

    /// The shared subscription setup token (`sk-ant-oat01-...`) for a ready
    /// Claude account. Unlimited concurrent pods share this token via their
    /// launch Secret without a 1-pod EBS PVC or `runner_busy` lock.
    pub(crate) fn claude_token(&self) -> Option<&AccountToken> {
        (crate::routing::Provider::parse(&self.provider) == Some(crate::routing::Provider::Claude)
            && self.status == Status::Ready)
            .then_some(self.token.as_ref())
            .flatten()
    }

    /// Highest data sensitivity tier this account is cleared for.
    pub(crate) fn effective_max_data_tier(&self) -> DataTier {
        self.max_data_tier
            .unwrap_or_else(|| DataTier::default_max_for_provider(&self.provider))
    }

    /// Whether this account is cleared to handle a worker requiring `required`.
    pub(crate) fn allows_data_tier(&self, required: DataTier) -> bool {
        self.effective_max_data_tier().allows(required)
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
            token_expires_at: self.token_expires_at,
            max_data_tier: self.max_data_tier,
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
    /// Optional owner-level cross-provider model and effort policy.
    pub(crate) model_policy: Option<crate::model_policy::ModelPolicy>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_policy: Option<crate::model_policy::ModelPolicy>,
}

pub(crate) fn failed(code: RefusalCode) -> Value {
    let error = match code {
        RefusalCode::WorkAccountsDisabled => {
            "Work account routing is not enabled on this Sandbox manager."
        }
        RefusalCode::WorkAccountsConflict => {
            "Work accounts changed. Refresh and review before retrying."
        }
        RefusalCode::InvalidWorkAccounts => "The work account request is invalid.",
        RefusalCode::WorkAccountLimit => {
            "This owner already has the most work accounts the manager keeps."
        }
        RefusalCode::WorkAccountRevokeIncomplete => {
            "The account is revoked, but a session that could still start on it has not stopped yet. Revoke it again to finish."
        }
        RefusalCode::WorkAccountDeliveryFailed => {
            "The account was saved, but the hosted Paseo daemon was not updated. Retry."
        }
        _ => "Work accounts could not be read or updated. Refresh and retry.",
    };
    ManagerError::new(code, error).to_value()
}

fn unavailable() -> Value {
    failed(RefusalCode::WorkAccountsUnavailable)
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
                        account.provider.as_str(),
                        account.status,
                        &account.grok_login,
                    ) {
                        ("grok", Status::Ready | Status::OnHold, Some(login)) => login.allowed(),
                        ("grok", Status::Ready, None) | (_, _, Some(_)) => false,
                        (_, _, None) => true,
                    }
                    && match (
                        &account.codex_worker,
                        &account.codex_grant,
                        account.provider.as_str(),
                        account.status,
                    ) {
                        (
                            Some(CodexWorker::Active(token)),
                            None,
                            "codex",
                            Status::Ready | Status::OnHold,
                        ) => token.allowed("codex"),
                        (None, Some(grant), "codex", Status::Ready | Status::OnHold) => {
                            grant.allowed(&account.id)
                        }
                        (Some(CodexWorker::Revoked), None, "codex", Status::Revoked) => true,
                        (Some(_), _, _, _)
                        | (_, Some(_), _, _)
                        | (None, None, "codex", Status::Ready) => false,
                        (None, None, _, _) => true,
                    }
                    && account.token.as_ref().is_none_or(|token| {
                        account.status != Status::Revoked && token.allowed(&account.provider)
                    })
                    && (account.token_expires_at.is_none() || account.status != Status::Revoked)
                    && file.accounts[..index].iter().all(|a| a.id != account.id)
            })
            && file.pool.valid()
            && pooled(&file.pool, &file.accounts)
            && file
                .model_policy
                .as_ref()
                .is_none_or(crate::model_policy::ModelPolicy::valid);
        valid.then(|| Self {
            accounts: file.accounts,
            pool: file.pool,
            model_policy: file.model_policy,
            revision: secret.metadata.resource_version.clone().unwrap_or_default(),
        })
    }

    /// The account with this ID, whatever its provider or status.
    pub(crate) fn get(&self, id: &str) -> Option<&Stored> {
        self.accounts.iter().find(|account| account.id == id)
    }

    /// Write `accounts` if the store is still at `revision`. Test-only helper
    /// (production callers must use [`Self::write_with_policy`] so
    /// `model_policy` is never silently dropped).
    #[cfg(test)]
    pub(crate) async fn write(
        client: kube::Client,
        namespace: &str,
        owner: PublicKey,
        revision: &str,
        accounts: Vec<Stored>,
        pool: Pool,
    ) -> Result<Self, Value> {
        Self::write_with_policy(client, namespace, owner, revision, accounts, pool, None).await
    }

    /// Write `accounts`, `pool`, and optional `model_policy` if the store is
    /// still at `revision`.
    pub(crate) async fn write_with_policy(
        client: kube::Client,
        namespace: &str,
        owner: PublicKey,
        revision: &str,
        accounts: Vec<Stored>,
        pool: Pool,
        model_policy: Option<crate::model_policy::ModelPolicy>,
    ) -> Result<Self, Value> {
        fn pool_ref_is_empty(pool: &&Pool) -> bool {
            pool.is_empty()
        }
        #[derive(Serialize)]
        struct FileRef<'a> {
            version: u32,
            owner: PublicKey,
            accounts: &'a [Stored],
            #[serde(skip_serializing_if = "pool_ref_is_empty")]
            pool: &'a Pool,
            #[serde(skip_serializing_if = "Option::is_none")]
            model_policy: Option<&'a crate::model_policy::ModelPolicy>,
        }
        let api: Api<Secret> = Api::namespaced(client, namespace);
        let name = store_name(owner);
        let text = serde_json::to_string(&FileRef {
            version: 1,
            owner,
            accounts: &accounts,
            pool: &pool,
            model_policy: model_policy.as_ref(),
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
                model_policy,
                revision: written.metadata.resource_version.unwrap_or_default(),
            }),
            Err(kube::Error::Api(error)) if error.code == 409 => {
                Err(failed(RefusalCode::WorkAccountsConflict))
            }
            Err(_) => Err(unavailable()),
        }
    }

    fn listed(&self, enabled: bool) -> Value {
        let accounts: Vec<Account> = self.accounts.iter().map(Stored::view).collect();
        let mut reply = json!({"ok": true, "enabled": enabled, "revision": self.revision, "accounts": accounts,
            "pool": self.pool});
        if let Some(policy) = &self.model_policy {
            reply["model_policy"] = json!(policy);
        }
        reply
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
        #[serde(default)]
        max_data_tier: Option<DataTier>,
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
    /// Set or clear an account's highest cleared data sensitivity tier.
    #[serde(rename = "set_account_tier")]
    SetAccountTier {
        revision: String,
        account: String,
        #[serde(default)]
        max_data_tier: Option<DataTier>,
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
    /// Replace or clear the owner's cross-provider model and effort policy.
    #[serde(rename = "set_model_policy")]
    SetModelPolicy {
        revision: String,
        #[serde(default)]
        policy: Option<crate::model_policy::ModelPolicy>,
    },
    /// Set or clear one persona's model-policy complexity level (`standard`,
    /// `deep`, etc.).
    #[serde(rename = "set_level")]
    SetLevel {
        agent: PublicKey,
        relay: String,
        revision: String,
        #[serde(default)]
        level: Option<String>,
    },
    /// Set or clear one worker's required data sensitivity tier (`public`,
    /// `private`, or `confidential`).
    #[serde(rename = "set_data_tier")]
    SetDataTier {
        agent: PublicKey,
        relay: String,
        revision: String,
        #[serde(default)]
        data_tier: Option<DataTier>,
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
    /// Re-sign in an existing Claude, Codex, or Gemini account via the
    /// unified volume-less browser/device flow.
    #[serde(rename = "renew")]
    Renew { account: String },
    /// Remove a never-ready `Pending` account (no credentials stored yet).
    #[serde(rename = "discard")]
    Discard { revision: String, account: String },
    /// Update daemon-only credentials (`github_read_token`, `via_profile`,
    /// `op_token`) in the hosted Paseo daemon Secret without touching the
    /// owner-signed worker profile.
    #[serde(rename = "set_credentials")]
    SetCredentials { credentials: Value },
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
    match crate::routing::Provider::parse(provider) {
        Some(crate::routing::Provider::Claude) => "Claude Code",
        Some(crate::routing::Provider::Codex) => "Codex",
        Some(crate::routing::Provider::Gemini) => "Gemini",
        Some(crate::routing::Provider::Grok) => "Grok",
        None => "Work account",
    }
}

impl Request {
    /// The sign-in action this request is, if any.
    pub(crate) fn signin(&self) -> Option<SignIn<'_>> {
        match self {
            Self::SignIn { account, flow } => Some(SignIn::Start(account, *flow)),
            Self::Renew { account } => {
                Some(SignIn::Start(account, crate::claude_signin::Flow::Browser))
            }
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
    /// (`crate::manager::Work::Gateway`). Revoking an account stays owner-key
    /// only. Pool ordering, model/effort policy, persona levels, unified
    /// sign-in/renew/discard, and daemon-only `set_credentials` are allowed
    /// from the hosted gateway.
    pub(crate) fn gateway_may(&self) -> bool {
        match self {
            Self::List { .. }
            | Self::Read { .. }
            | Self::Connect { .. }
            | Self::SetToken { .. }
            | Self::Rename { .. }
            | Self::SetAccountTier { .. }
            | Self::Assign { .. }
            | Self::SignIn { .. }
            | Self::SignInStatus { .. }
            | Self::SignInCode { .. }
            | Self::SignInCancel { .. }
            | Self::Renew { .. }
            | Self::Discard { .. }
            | Self::Routing { .. }
            | Self::SetDefault { .. }
            | Self::SetMode { .. }
            | Self::Pool { .. }
            | Self::SetModelPolicy { .. }
            | Self::SetLevel { .. }
            | Self::SetDataTier { .. }
            | Self::SetCredentials { .. } => true,
            // A Gemini login is a credential: like `enroll`, owner-key only.
            Self::Revoke { .. } | Self::EnrollGemini { .. } | Self::EnableCodex { .. } => false,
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
    /// ([`hosted_accounts`]): a token, Gemini enrollment, an alias, an account
    /// data-tier clearance change, or a revoke. Connect, Discard, and the pool
    /// never change delivered accounts, so they never report a delivery
    /// failure after their write is saved.
    pub(crate) fn changes_delivery(&self) -> bool {
        matches!(
            self,
            Self::SetToken { .. }
                | Self::EnrollGemini { .. }
                | Self::Rename { .. }
                | Self::SetAccountTier { .. }
                | Self::Revoke { .. }
        )
    }

    /// The account a revoke names.
    pub(crate) fn revokes(&self) -> Option<&str> {
        match self {
            Self::Revoke { account, .. } => Some(account),
            _ => None,
        }
    }

    /// The account a discard names, for best-effort sign-in Pod cleanup.
    pub(crate) fn discards(&self) -> Option<&str> {
        match self {
            Self::Discard { account, .. } => Some(account),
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
                _ => Err(failed(RefusalCode::WorkAccountsDisabled)),
            };
        }
        let store = Store::load(client.clone(), namespace, owner).await?;
        // Handle read-only, registration-only, and manager-dispatched actions
        // before cloning any part of the account store.
        match self {
            Self::List { relay: None } => Ok(store.listed(true)),
            Self::List { relay: Some(relay) } => {
                let relay =
                    relay_endpoint(&relay).map_err(|_| failed(RefusalCode::InvalidWorkAccounts))?;
                detailed(&client, namespace, owner, &store, &relay).await
            }
            // The manager runs these with the Claude runner's settings, and
            // the routing actions with its routing policy.
            Self::SignIn { .. }
            | Self::SignInStatus { .. }
            | Self::SignInCode { .. }
            | Self::SignInCancel { .. }
            | Self::Renew { .. }
            | Self::Routing { .. }
            | Self::SetDefault { .. }
            | Self::SetMode { .. }
            | Self::SetCredentials { .. } => Err(failed(RefusalCode::InvalidWorkAccounts)),
            Self::SetLevel {
                agent,
                relay,
                revision,
                level,
            } => {
                let relay =
                    relay_endpoint(&relay).map_err(|_| failed(RefusalCode::InvalidWorkAccounts))?;
                if revision.is_empty()
                    || revision.len() > 256
                    || !level
                        .as_deref()
                        .is_none_or(crate::model_policy::is_level_name)
                {
                    return Err(failed(RefusalCode::InvalidWorkAccounts));
                }
                let (secret, saved) = rewrite(
                    &client,
                    (namespace, owner, agent, &relay),
                    &revision,
                    |saved| saved.level == level,
                    |saved| saved.level = level.clone(),
                )
                .await?;
                worker(&client, namespace, &secret, &saved).await
            }
            Self::SetDataTier {
                agent,
                relay,
                revision,
                data_tier,
            } => {
                let relay =
                    relay_endpoint(&relay).map_err(|_| failed(RefusalCode::InvalidWorkAccounts))?;
                if revision.is_empty() || revision.len() > 256 {
                    return Err(failed(RefusalCode::InvalidWorkAccounts));
                }
                let (secret, saved) = rewrite(
                    &client,
                    (namespace, owner, agent, &relay),
                    &revision,
                    |saved| saved.data_tier == data_tier,
                    |saved| saved.data_tier = data_tier,
                )
                .await?;
                worker(&client, namespace, &secret, &saved).await
            }
            Self::Read { agent, relay } => {
                let relay =
                    relay_endpoint(&relay).map_err(|_| failed(RefusalCode::InvalidWorkAccounts))?;
                let (secret, saved) =
                    registration(&client, namespace, owner, agent, &relay).await?;
                worker(&client, namespace, &secret, &saved).await
            }
            Self::Assign {
                agent,
                relay,
                revision,
                routes,
                policy,
            } => {
                let relay =
                    relay_endpoint(&relay).map_err(|_| failed(RefusalCode::InvalidWorkAccounts))?;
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
                    return Err(failed(RefusalCode::InvalidWorkAccounts));
                }
                assign(
                    &client,
                    namespace,
                    owner,
                    agent,
                    &relay,
                    &revision,
                    (routes, policy),
                )
                .await
            }
            // Store-mutating operations below share CAS + idempotent-retry commit.
            other => {
                let (revision, accounts, pool, model_policy) = match other {
                    Self::Connect {
                        revision,
                        provider,
                        alias,
                        max_data_tier,
                    } => {
                        let alias = alias.unwrap_or_else(|| default_alias(&provider).to_owned());
                        if !is_provider(&provider) || !is_alias(&alias) {
                            return Err(failed(RefusalCode::InvalidWorkAccounts));
                        }
                        if store.accounts.len() >= MAX_ACCOUNTS {
                            return Err(failed(RefusalCode::WorkAccountLimit));
                        }
                        let mut accounts = store.accounts.clone();
                        accounts.push(Stored {
                            id: new_account_id()?,
                            provider,
                            alias,
                            org: None,
                            status: Status::Pending,
                            created_at: nostr::Timestamp::now().as_secs(),
                            gemini_login: None,
                            grok_login: None,
                            codex_worker: None,
                            codex_grant: None,
                            token: None,
                            token_expires_at: None,
                            max_data_tier,
                        });
                        (
                            revision,
                            accounts,
                            store.pool.clone(),
                            store.model_policy.clone(),
                        )
                    }
                    Self::Discard { revision, account } => {
                        let Some(index) = store.accounts.iter().position(|a| {
                            a.id == account
                                && a.status == Status::Pending
                                && a.token.is_none()
                                && a.gemini_login.is_none()
                                && a.grok_login.is_none()
                                && a.codex_grant.is_none()
                                && a.codex_worker.is_none()
                        }) else {
                            return Err(failed(RefusalCode::InvalidWorkAccounts));
                        };
                        let mut accounts = store.accounts.clone();
                        accounts.remove(index);
                        let mut pool = store.pool.clone();
                        for tier in &mut pool.tiers {
                            tier.retain(|id| id != &account);
                        }
                        pool.tiers.retain(|tier| !tier.is_empty());
                        (revision, accounts, pool, store.model_policy.clone())
                    }
                    Self::EnrollGemini {
                        revision,
                        account,
                        login,
                    } => {
                        let mut accounts = store.accounts.clone();
                        let entry = accounts
                            .iter_mut()
                            .find(|a| {
                                a.id == account
                                    && crate::routing::Provider::parse(&a.provider)
                                        == Some(crate::routing::Provider::Gemini)
                                    && a.status != Status::Revoked
                            })
                            .filter(|_| login.allowed())
                            .ok_or_else(|| failed(RefusalCode::InvalidWorkAccounts))?;
                        entry.status = Status::Ready;
                        entry.org = Some("voltage.cloud".into());
                        entry.gemini_login = Some(login);
                        (
                            revision,
                            accounts,
                            store.pool.clone(),
                            store.model_policy.clone(),
                        )
                    }
                    Self::EnableCodex { revision, account } => {
                        let mut accounts = store.accounts.clone();
                        let entry = accounts
                            .iter_mut()
                            .find(|a| {
                                a.id == account
                                    && crate::routing::Provider::parse(&a.provider)
                                        == Some(crate::routing::Provider::Codex)
                            })
                            .ok_or_else(|| failed(RefusalCode::InvalidWorkAccounts))?;
                        if entry.status == Status::Pending {
                            let token = entry
                                .token
                                .clone()
                                .ok_or_else(|| failed(RefusalCode::InvalidWorkAccounts))?;
                            entry.codex_worker = Some(CodexWorker::Active(token));
                            entry.status = Status::Ready;
                        } else if entry.worker_token().is_none()
                            || entry.worker_token() != entry.token.as_ref()
                        {
                            return Err(failed(RefusalCode::InvalidWorkAccounts));
                        }
                        (
                            revision,
                            accounts,
                            store.pool.clone(),
                            store.model_policy.clone(),
                        )
                    }
                    Self::SetToken {
                        revision,
                        account,
                        token,
                    } => {
                        let mut accounts = store.accounts.clone();
                        let entry = accounts
                            .iter_mut()
                            .find(|a| a.id == account && a.status != Status::Revoked)
                            .filter(|a| {
                                takes_token(&a.provider)
                                    && token
                                        .as_ref()
                                        .is_none_or(|token| token.allowed(&a.provider))
                            })
                            .ok_or_else(|| failed(RefusalCode::InvalidWorkAccounts))?;
                        // A Claude subscription setup token (`sk-ant-oat01-...`) never
                        // refreshes and needs no interactive `claude-signin` Pod or EBS
                        // PVC, so storing one makes a pending Claude account Ready.
                        if crate::routing::Provider::parse(&entry.provider)
                            == Some(crate::routing::Provider::Claude)
                            && token.is_some()
                            && entry.status == Status::Pending
                        {
                            entry.status = Status::Ready;
                        }
                        entry.token = token;
                        (
                            revision,
                            accounts,
                            store.pool.clone(),
                            store.model_policy.clone(),
                        )
                    }
                    Self::Rename {
                        revision,
                        account,
                        alias,
                    } => {
                        let mut accounts = store.accounts.clone();
                        let entry = accounts
                            .iter_mut()
                            .find(|a| a.id == account)
                            .filter(|_| is_alias(&alias))
                            .ok_or_else(|| failed(RefusalCode::InvalidWorkAccounts))?;
                        entry.alias = alias;
                        (
                            revision,
                            accounts,
                            store.pool.clone(),
                            store.model_policy.clone(),
                        )
                    }
                    Self::SetAccountTier {
                        revision,
                        account,
                        max_data_tier,
                    } => {
                        let mut accounts = store.accounts.clone();
                        let entry = accounts
                            .iter_mut()
                            .find(|a| a.id == account && a.status != Status::Revoked)
                            .ok_or_else(|| failed(RefusalCode::InvalidWorkAccounts))?;
                        entry.max_data_tier = max_data_tier;
                        (
                            revision,
                            accounts,
                            store.pool.clone(),
                            store.model_policy.clone(),
                        )
                    }
                    Self::Revoke { revision, account } => {
                        let mut accounts = store.accounts.clone();
                        let entry = accounts
                            .iter_mut()
                            .find(|a| a.id == account)
                            .ok_or_else(|| failed(RefusalCode::InvalidWorkAccounts))?;
                        entry.status = Status::Revoked;
                        entry.gemini_login = None;
                        entry.grok_login = None;
                        if entry.codex_worker.is_some() || entry.codex_grant.is_some() {
                            entry.codex_worker = Some(CodexWorker::Revoked);
                        }
                        entry.codex_grant = None;
                        entry.token = None;
                        entry.token_expires_at = None;
                        (
                            revision,
                            accounts,
                            store.pool.clone(),
                            store.model_policy.clone(),
                        )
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
                            return Err(failed(RefusalCode::InvalidWorkAccounts));
                        }
                        (
                            revision,
                            store.accounts.clone(),
                            pool,
                            store.model_policy.clone(),
                        )
                    }
                    Self::SetModelPolicy { revision, policy } => {
                        if !policy
                            .as_ref()
                            .is_none_or(crate::model_policy::ModelPolicy::valid)
                        {
                            return Err(failed(RefusalCode::InvalidWorkAccounts));
                        }
                        (revision, store.accounts.clone(), store.pool.clone(), policy)
                    }
                    _ => unreachable!("non-mutating actions returned above"),
                };
                // A stale revision whose stored value already equals the request is
                // that write's success, so a lost or failed reply is safe to retry.
                let updated = if revision != store.revision {
                    if accounts == store.accounts
                        && pool == store.pool
                        && model_policy == store.model_policy
                    {
                        store
                    } else {
                        return Err(failed(RefusalCode::WorkAccountsConflict));
                    }
                } else {
                    Store::write_with_policy(
                        client,
                        namespace,
                        owner,
                        &revision,
                        accounts,
                        pool,
                        model_policy,
                    )
                    .await?
                };
                Ok(updated.listed(true))
            }
        }
    }
}

/// Whether `provider` takes a subscription token ([`Request::SetToken`]).
fn takes_token(provider: &str) -> bool {
    matches!(
        crate::routing::Provider::parse(provider),
        Some(crate::routing::Provider::Claude | crate::routing::Provider::Codex)
    )
}

/// Version 1 of [`hosted_accounts`]: token-only Claude/Codex entries, kept
/// whenever no Codex broker grant or Gemini login is present so rolling
/// upgrades never break an older `paseo-daemon`.
const HOSTED_ACCOUNTS_V1: u32 = 1;
/// Version 2 of [`hosted_accounts`]: adds Codex broker `grant` and Gemini
/// `login` entries across all 3 providers.
const HOSTED_ACCOUNTS_V2: u32 = 2;

/// The value of the hosted Paseo daemon's `BUZZ_PASEO_WORK_ACCOUNTS`
/// (`crate::paseo::WORK_ACCOUNTS_KEY`): compact JSON with every ready
/// non-expired account across Claude, Codex, and Gemini (plus legacy
/// non-revoked `SetToken` entries), in connection order (`created_at`, then
/// ID). Emits `version: 1` when every entry is a simple `"token"` and
/// `version: 2` whenever any Codex broker `grant` or Gemini `login` is
/// present. `None` when no account qualifies. Never log or format the value.
pub(crate) fn hosted_accounts(store: &Store) -> Result<Option<Zeroizing<String>>, Value> {
    hosted_accounts_at(store, nostr::Timestamp::now().as_secs())
}

pub(crate) fn hosted_accounts_at(
    store: &Store,
    now: u64,
) -> Result<Option<Zeroizing<String>>, Value> {
    #[derive(Serialize)]
    #[serde(untagged)]
    enum Hosted<'a> {
        Token {
            id: &'a str,
            provider: &'a str,
            alias: &'a str,
            token: &'a str,
        },
        Grant {
            id: &'a str,
            provider: &'a str,
            alias: &'a str,
            grant: &'a CodexBrokerGrant,
        },
        Login {
            id: &'a str,
            provider: &'a str,
            alias: &'a str,
            login: &'a str,
        },
    }
    impl Hosted<'_> {
        fn id(&self) -> &str {
            match self {
                Self::Token { id, .. } | Self::Grant { id, .. } | Self::Login { id, .. } => id,
            }
        }

        fn needs_v2(&self) -> bool {
            !matches!(self, Self::Token { .. })
        }
    }
    #[derive(Serialize)]
    struct File<'a> {
        version: u32,
        accounts: Vec<Hosted<'a>>,
    }
    let mut accounts: Vec<(u64, Hosted<'_>)> = store
        .accounts
        .iter()
        .filter(|account| {
            !matches!(account.status, Status::Revoked | Status::OnHold)
                && !account.is_token_expired(now)
        })
        .filter_map(|account| {
            let hosted = match crate::routing::Provider::parse(&account.provider)? {
                crate::routing::Provider::Claude => Hosted::Token {
                    id: &account.id,
                    provider: &account.provider,
                    alias: &account.alias,
                    token: account.token.as_ref()?.value(),
                },
                crate::routing::Provider::Codex => {
                    if let Some(grant) = account.codex_grant() {
                        Hosted::Grant {
                            id: &account.id,
                            provider: &account.provider,
                            alias: &account.alias,
                            grant,
                        }
                    } else {
                        Hosted::Token {
                            id: &account.id,
                            provider: &account.provider,
                            alias: &account.alias,
                            token: account.token.as_ref()?.value(),
                        }
                    }
                }
                crate::routing::Provider::Gemini => {
                    if account.status != Status::Ready {
                        return None;
                    }
                    Hosted::Login {
                        id: &account.id,
                        provider: &account.provider,
                        alias: &account.alias,
                        login: account.gemini_login.as_ref()?.value(),
                    }
                }
                crate::routing::Provider::Grok => {
                    if account.status != Status::Ready {
                        return None;
                    }
                    Hosted::Login {
                        id: &account.id,
                        provider: &account.provider,
                        alias: &account.alias,
                        login: account.grok_login.as_ref()?.value(),
                    }
                }
            };
            Some((account.created_at, hosted))
        })
        .collect();
    if accounts.is_empty() {
        return Ok(None);
    }
    accounts.sort_by(|(a, x), (b, y)| (a, x.id()).cmp(&(b, y.id())));
    let version = if accounts.iter().any(|(_, hosted)| hosted.needs_v2()) {
        HOSTED_ACCOUNTS_V2
    } else {
        HOSTED_ACCOUNTS_V1
    };
    let accounts = accounts.into_iter().map(|(_, hosted)| hosted).collect();
    serde_json::to_string(&File { version, accounts })
        .map(|text| Some(Zeroizing::new(text)))
        .map_err(|_| unavailable())
}

fn attach_marks(listed: &mut Value, marks: &crate::marks::Marks, now: u64) {
    let Some(accounts) = listed["accounts"].as_array_mut() else {
        return;
    };
    for account in accounts {
        let Some(id) = account["id"].as_str().map(str::to_owned) else {
            continue;
        };
        if marks.status(&id, now) == crate::marks::Status::NeedsSignIn {
            account["needs_signin"] = true.into();
        } else if let Some(until) = marks.exhausted(&id, now).flatten() {
            account["exhausted_until"] = until.into();
        }
    }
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
    if let Ok(marks) = &marks {
        attach_marks(&mut listed, marks, now);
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
    let missing = || failed(RefusalCode::AgentRegistrationUnavailable);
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
        return Err(failed(RefusalCode::WorkAccountsConflict));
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
            Err(failed(RefusalCode::WorkAccountsConflict))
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
    let mut reply = json!({"ok": true, "agent": saved.agent,
        "revision": secret.metadata.resource_version, "routes": saved.routes,
        "policy": saved.policy, "compatible_providers": crate::routing::compatible_providers(saved),
        "pins": pins, "pins_truncated": truncated});
    if let Some(level) = &saved.level {
        reply["level"] = json!(level);
    }
    if let Some(data_tier) = saved.data_tier {
        reply["data_tier"] = json!(data_tier);
    }
    Ok(reply)
}

#[cfg(test)]
#[path = "work_accounts_tests.rs"]
mod tests;
