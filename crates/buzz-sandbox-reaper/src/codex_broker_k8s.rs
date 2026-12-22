//! K8s-Secret-CAS per-account Codex refresh broker (zero DynamoDB, zero AWS
//! Secrets Manager).
//!
//! Each broker-backed Codex work account keeps its upstream ChatGPT OAuth
//! bundle in a manager-only Secret `buzz-codex-broker-<account_key>` in its
//! owner's developer namespace (`buzz.voltage.cloud/codex-broker: v1`).
//! Native Kubernetes `metadata.resourceVersion` CAS transitions `ready` ->
//! `refreshing` BEFORE contacting OpenAI's rotating-token endpoint, and
//! `refreshing` -> `ready` with the rotated bundle and a new `token_version`
//! UUID. Any uncertain upstream exchange leaves the Secret in `refreshing`
//! (fail closed, requiring Reconnect; never reusing a single-use refresh
//! token).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock, Weak};

use buzz_session_control::work_accounts::is_account_id;
use k8s_openapi::api::core::v1::Secret;
use kube::api::{DeleteParams, PostParams, Preconditions};
use kube::Api;
use serde::{Deserialize, Serialize};
use serde_json::{from_slice, json, to_string, Value};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::timeout;
use url::Url;
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

use crate::codex_login::{same_credential_base, Error, OAuth, Tokens, LOCK_TIMEOUT};
use crate::routing::claude_key;
use crate::work_accounts::CodexBrokerGrant;

/// Delete `buzz-codex-broker-<key>` in `namespace` with UID/RV preconditions
/// (idempotent if already absent).
pub(crate) async fn delete_secret(
    client: &kube::Client,
    namespace: &str,
    account_id: &str,
) -> Result<(), Error> {
    let Some(name) = secret_name(account_id) else {
        return Ok(());
    };
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    for _ in 0..3 {
        let Some(existing) = api.get_opt(&name).await.map_err(|_| Error::Storage)? else {
            return Ok(());
        };
        let params = DeleteParams {
            preconditions: Some(Preconditions {
                uid: existing.metadata.uid,
                resource_version: existing.metadata.resource_version,
            }),
            ..DeleteParams::default()
        };
        match api.delete(&name, &params).await {
            Ok(_) => return Ok(()),
            Err(kube::Error::Api(error)) if error.code == 404 => return Ok(()),
            Err(kube::Error::Api(error)) if error.code == 409 => continue,
            Err(_) => return Err(Error::Storage),
        }
    }
    Err(Error::Busy)
}

/// Label on every per-account Codex broker Secret.
pub(crate) const BROKER_SECRET_LABEL: &str = "buzz.voltage.cloud/codex-broker";
const STATE_KEY: &str = "state.json";

/// Secret name for a Codex work account (`wa_<26>` -> `buzz-codex-broker-<26>`).
pub(crate) fn secret_name(account_id: &str) -> Option<String> {
    let key = claude_key(account_id)?;
    Some(format!("buzz-codex-broker-{key}"))
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BrokerState {
    Ready,
    Refreshing,
}

/// Secret-bearing broker state. Deliberately does not implement `Debug`.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BrokerRecord {
    version: u32,
    account_id: String,
    credential: String,
    token_version: String,
    state: BrokerState,
    tokens: Tokens,
}

impl Drop for BrokerRecord {
    fn drop(&mut self) {
        self.credential.zeroize();
    }
}

const MAX_NAMESPACE_CACHE_ENTRIES: usize = 4096;

/// Wraps a `Secret` containing serialized broker tokens and zeroizes its
/// payload strings/bytes on drop without making a second heap copy.
struct ZeroizingSecret(Secret);

impl std::ops::Deref for ZeroizingSecret {
    type Target = Secret;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for ZeroizingSecret {
    fn drop(&mut self) {
        if let Some(string_data) = &mut self.0.string_data {
            for value in string_data.values_mut() {
                value.zeroize();
            }
        }
        if let Some(data) = &mut self.0.data {
            for value in data.values_mut() {
                value.0.zeroize();
            }
        }
    }
}

/// Per-account K8s-Secret-CAS Codex refresh broker.
pub struct WorkAccountCodexBroker {
    client: kube::Client,
    oauth: OAuth,
    namespaces: Vec<String>,
    namespace_cache: StdRwLock<HashMap<String, String>>,
    locks: StdMutex<HashMap<String, Weak<Mutex<()>>>>,
    url: String,
    ca_certificate: String,
}

impl WorkAccountCodexBroker {
    /// Construct a K8s-backed broker serving the configured developer
    /// namespaces over `url` with PEM `ca_certificate`.
    pub fn new(
        client: kube::Client,
        oauth: OAuth,
        namespaces: impl IntoIterator<Item = String>,
        url: String,
        ca_certificate: String,
    ) -> Result<Self, Error> {
        let parsed = Url::parse(&url).map_err(|_| Error::NotConfigured)?;
        if parsed.scheme() != "https"
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || !ca_certificate.starts_with("-----BEGIN CERTIFICATE-----\n")
        {
            return Err(Error::NotConfigured);
        }
        let mut unique = Vec::new();
        for ns in namespaces {
            if !unique.contains(&ns) {
                unique.push(ns);
            }
        }
        Ok(Self {
            client,
            oauth,
            namespaces: unique,
            namespace_cache: StdRwLock::new(HashMap::new()),
            locks: StdMutex::new(HashMap::new()),
            url,
            ca_certificate,
        })
    }

    async fn lock_account(&self, account_id: &str) -> Result<OwnedMutexGuard<()>, Error> {
        let mutex = {
            let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = locks.get(account_id).and_then(Weak::upgrade) {
                existing
            } else {
                locks.retain(|_, weak| weak.strong_count() > 0);
                let fresh = Arc::new(Mutex::new(()));
                locks.insert(account_id.to_owned(), Arc::downgrade(&fresh));
                fresh
            }
        };
        timeout(LOCK_TIMEOUT, mutex.lock_owned())
            .await
            .map_err(|_| Error::Busy)
    }

    fn cache_namespace(&self, account_id: &str, namespace: &str) {
        let mut cache = self
            .namespace_cache
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if cache.len() >= MAX_NAMESPACE_CACHE_ENTRIES && !cache.contains_key(account_id) {
            let mut to_evict = cache.len().saturating_sub(MAX_NAMESPACE_CACHE_ENTRIES / 2);
            cache.retain(|_, _| {
                if to_evict > 0 {
                    to_evict -= 1;
                    false
                } else {
                    true
                }
            });
        }
        cache.insert(account_id.to_owned(), namespace.to_owned());
    }

    fn parse_secret(
        secret: &Secret,
        namespace: &str,
        account_id: &str,
    ) -> Result<(BrokerRecord, String), Error> {
        let expected_name = secret_name(account_id).ok_or(Error::Unauthorized)?;
        let labelled = secret
            .metadata
            .labels
            .as_ref()
            .and_then(|labels| labels.get(BROKER_SECRET_LABEL))
            .map(String::as_str)
            == Some("v1");
        if !labelled
            || secret.metadata.namespace.as_deref() != Some(namespace)
            || secret.metadata.name.as_deref() != Some(expected_name.as_str())
        {
            return Err(Error::Storage);
        }
        let data = secret
            .data
            .as_ref()
            .and_then(|map| map.get(STATE_KEY))
            .ok_or(Error::Storage)?;
        let record: BrokerRecord = from_slice(&data.0).map_err(|_| Error::Storage)?;
        if record.version != 1 || record.account_id != account_id {
            return Err(Error::Storage);
        }
        let rv = secret
            .metadata
            .resource_version
            .clone()
            .filter(|v| !v.is_empty())
            .ok_or(Error::Storage)?;
        Ok((record, rv))
    }

    async fn read_secret(
        &self,
        namespace: &str,
        account_id: &str,
    ) -> Result<Option<(BrokerRecord, String)>, Error> {
        let name = secret_name(account_id).ok_or(Error::Unauthorized)?;
        let api: Api<Secret> = Api::namespaced(self.client.clone(), namespace);
        let Some(secret) = api.get_opt(&name).await.map_err(|_| Error::Storage)? else {
            return Ok(None);
        };
        Self::parse_secret(&secret, namespace, account_id).map(Some)
    }

    fn build_secret(
        namespace: &str,
        account_id: &str,
        record: &BrokerRecord,
        resource_version: Option<String>,
    ) -> Result<(String, ZeroizingSecret), Error> {
        let name = secret_name(account_id).ok_or(Error::InvalidLogin)?;
        let text = to_string(record).map_err(|_| Error::Storage)?;
        let mut secret = Secret {
            string_data: Some(BTreeMap::from([(STATE_KEY.into(), text)])),
            type_: Some("Opaque".into()),
            ..Default::default()
        };
        secret.metadata.name = Some(name.clone());
        secret.metadata.namespace = Some(namespace.to_owned());
        secret.metadata.labels = Some(BTreeMap::from([(BROKER_SECRET_LABEL.into(), "v1".into())]));
        secret.metadata.resource_version = resource_version;
        Ok((name, ZeroizingSecret(secret)))
    }

    async fn cas_replace(
        &self,
        namespace: &str,
        account_id: &str,
        record: &BrokerRecord,
        rv: String,
    ) -> Result<String, Error> {
        let (name, secret) = Self::build_secret(namespace, account_id, record, Some(rv))?;
        let api: Api<Secret> = Api::namespaced(self.client.clone(), namespace);
        match api.replace(&name, &PostParams::default(), &secret).await {
            Ok(written) => written
                .metadata
                .resource_version
                .filter(|v| !v.is_empty())
                .ok_or(Error::Storage),
            Err(kube::Error::Api(error)) if error.code == 409 => Err(Error::Busy),
            Err(_) => Err(Error::Storage),
        }
    }

    /// Resolve which configured developer namespace holds `account_id`'s
    /// broker Secret and return the parsed `(namespace, BrokerRecord, rv)` in
    /// one read (avoiding a second Secret GET on cold cache).
    async fn locate_and_read(
        &self,
        account_id: &str,
    ) -> Result<Option<(String, BrokerRecord, String)>, Error> {
        let cached = self
            .namespace_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(account_id)
            .cloned();
        if let Some(ns) = cached {
            return match self.read_secret(&ns, account_id).await? {
                Some((record, rv)) => Ok(Some((ns, record, rv))),
                None => {
                    self.namespace_cache
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(account_id);
                    Ok(None)
                }
            };
        }
        let name = secret_name(account_id).ok_or(Error::Unauthorized)?;
        for ns in &self.namespaces {
            let api: Api<Secret> = Api::namespaced(self.client.clone(), ns);
            if let Some(secret) = api.get_opt(&name).await.map_err(|_| Error::Storage)? {
                let (record, rv) = Self::parse_secret(&secret, ns, account_id)?;
                self.cache_namespace(account_id, ns);
                return Ok(Some((ns.clone(), record, rv)));
            }
        }
        Ok(None)
    }

    /// Enroll or renew a Codex work account in `namespace`. Creates or
    /// replaces `buzz-codex-broker-<key>` and returns the non-upstream broker
    /// grant (`wa_<26>.<32hex>.seed`) for the owner's account store.
    pub(crate) async fn enroll(
        &self,
        namespace: &str,
        account_id: &str,
        tokens: Tokens,
    ) -> Result<CodexBrokerGrant, Error> {
        if !is_account_id(account_id) {
            return Err(Error::InvalidLogin);
        }
        tokens.validate()?;
        let _guard = self.lock_account(account_id).await?;
        let credential = format!("{account_id}.{}", Uuid::new_v4().simple());
        let record = BrokerRecord {
            version: 1,
            account_id: account_id.to_owned(),
            credential: credential.clone(),
            token_version: Uuid::new_v4().to_string(),
            state: BrokerState::Ready,
            tokens,
        };
        let api: Api<Secret> = Api::namespaced(self.client.clone(), namespace);
        let name = secret_name(account_id).ok_or(Error::InvalidLogin)?;
        let existing_rv = api
            .get_opt(&name)
            .await
            .map_err(|_| Error::Storage)?
            .and_then(|s| s.metadata.resource_version);
        let (_, secret) = Self::build_secret(namespace, account_id, &record, existing_rv.clone())?;
        let written = match existing_rv {
            None => api.create(&PostParams::default(), &secret).await,
            Some(_) => api.replace(&name, &PostParams::default(), &secret).await,
        };
        match written {
            Ok(_) => {}
            Err(kube::Error::Api(error)) if error.code == 409 => return Err(Error::Busy),
            Err(_) => return Err(Error::Storage),
        }
        self.cache_namespace(account_id, namespace);
        Ok(CodexBrokerGrant {
            url: self.url.clone(),
            ca_certificate: self.ca_certificate.clone(),
            refresh_token: format!("{credential}.seed"),
        })
    }

    /// Immediately delete `buzz-codex-broker-<key>` on revoke (idempotent).
    pub(crate) async fn revoke(&self, namespace: &str, account_id: &str) -> Result<(), Error> {
        if secret_name(account_id).is_none() {
            return Ok(());
        }
        let guard = self.lock_account(account_id).await?;
        let deleted = delete_secret(&self.client, namespace, account_id).await;
        self.namespace_cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account_id);
        drop(guard);
        if deleted.is_ok() {
            let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            if locks
                .get(account_id)
                .is_some_and(|weak| weak.strong_count() == 0)
            {
                locks.remove(account_id);
            }
        }
        deleted
    }

    /// Shared `Ready -> CAS Refreshing -> OAuth -> CAS Ready` rotation under
    /// the caller's per-account lock.
    async fn rotate(
        &self,
        namespace: &str,
        account_id: &str,
        record: &mut BrokerRecord,
        rv: String,
    ) -> Result<(), Error> {
        record.state = BrokerState::Refreshing;
        let rv_refreshing = self.cas_replace(namespace, account_id, record, rv).await?;
        let refreshed = self.oauth.refresh(&record.tokens).await?;
        record.tokens = refreshed;
        record.token_version = Uuid::new_v4().to_string();
        record.state = BrokerState::Ready;
        self.cas_replace(namespace, account_id, record, rv_refreshing)
            .await?;
        Ok(())
    }

    /// Handle a `POST /oauth/token` refresh for a work-account broker grant
    /// (`wa_<26>.<32hex>.<seed|uuid>`). Coalesces concurrent stale refreshes.
    pub async fn refresh(&self, credential: &str, now: i64) -> Result<Value, Error> {
        if credential.len() > 256 {
            return Err(Error::Unauthorized);
        }
        let mut parts = credential.split('.');
        let (Some(account_id), Some(secret_hex), Some(requested_version), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(Error::Unauthorized);
        };
        if !is_account_id(account_id)
            || secret_hex.len() != 32
            || !secret_hex
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(Error::Unauthorized);
        }
        let _guard = self.lock_account(account_id).await?;
        let Some((namespace, mut record, rv)) = self.locate_and_read(account_id).await? else {
            return Err(Error::Unauthorized);
        };
        if !same_credential_base(&record.credential, credential) {
            return Err(Error::Unauthorized);
        }
        if record.state != BrokerState::Ready {
            return Err(Error::Interrupted);
        }
        if requested_version == record.token_version || record.tokens.expiring(now)? {
            self.rotate(&namespace, account_id, &mut record, rv).await?;
        }
        Ok(json!({
            "access_token": record.tokens.access_token,
            "id_token": record.tokens.id_token,
            "refresh_token": format!("{}.{}", record.credential, record.token_version),
            "account_id": record.tokens.account_id,
        }))
    }

    /// A fresh, short-lived login for the manager's read-only app inventory.
    /// Check the exact grant and namespace. Never give this process refresh
    /// authority or interrupt a rotating-token exchange on a probe timeout.
    pub(crate) async fn inventory_login(
        &self,
        namespace: &str,
        account_id: &str,
        grant: &CodexBrokerGrant,
        now: i64,
    ) -> Result<Tokens, Error> {
        if !grant.allowed(account_id) {
            return Err(Error::Unauthorized);
        }
        let _guard = self.lock_account(account_id).await?;
        let (record, _) = self
            .read_secret(namespace, account_id)
            .await?
            .ok_or(Error::Unauthorized)?;
        if record.state != BrokerState::Ready
            || !same_credential_base(&record.credential, &grant.refresh_token)
            || record.tokens.expiring(now)?
        {
            return Err(Error::Unauthorized);
        }
        Ok(Tokens {
            id_token: record.tokens.id_token.clone(),
            access_token: record.tokens.access_token.clone(),
            account_id: record.tokens.account_id.clone(),
            refresh_token: String::new(),
        })
    }

    /// Obtain a valid `(access_token, chatgpt_account_id)` for manager-side
    /// usage probes (`crate::codex_usage`), rotating via K8s CAS if expiring.
    pub(crate) async fn valid_access_token(
        &self,
        namespace: &str,
        account_id: &str,
        now: i64,
    ) -> Result<(Zeroizing<String>, String), Error> {
        if !is_account_id(account_id) {
            return Err(Error::Unauthorized);
        }
        let _guard = self.lock_account(account_id).await?;
        let Some((mut record, rv)) = self.read_secret(namespace, account_id).await? else {
            return Err(Error::Unauthorized);
        };
        if record.state != BrokerState::Ready {
            return Err(Error::Interrupted);
        }
        if record.tokens.expiring(now)? {
            self.rotate(namespace, account_id, &mut record, rv).await?;
        }
        Ok((
            Zeroizing::new(record.tokens.access_token.clone()),
            record.tokens.account_id.clone(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Json, Router};
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use buzz_backend_kubernetes::sandbox_fake;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    const NS: &str = "buzz-agent-staging-alice";
    const NOW: i64 = 1_800_000_000;
    const CA: &str = "-----BEGIN CERTIFICATE-----\nfixture\n-----END CERTIFICATE-----\n";
    const URL: &str =
        "https://codex-refresh.buzz-sandbox-manager.svc.cluster.local:8443/oauth/token";

    fn account_id() -> String {
        format!("wa_{}", "d".repeat(26))
    }

    fn jwt(claims: Value) -> String {
        format!(
            "e30.{}.signature",
            URL_SAFE_NO_PAD.encode(claims.to_string())
        )
    }

    fn tokens(account: &str, expires: i64, refresh: &str) -> Tokens {
        Tokens {
            id_token: jwt(json!({"https://api.openai.com/auth": {"chatgpt_account_id": account}})),
            access_token: jwt(json!({"exp": expires})),
            refresh_token: refresh.into(),
            account_id: account.into(),
        }
    }

    struct OAuthStub {
        calls: Arc<AtomicUsize>,
        status: Arc<StdMutex<StatusCode>>,
        next_exp: i64,
    }

    async fn start_oauth(status: StatusCode, next_exp: i64) -> (String, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let stub = Arc::new(OAuthStub {
            calls: Arc::clone(&calls),
            status: Arc::new(StdMutex::new(status)),
            next_exp,
        });
        let app = Router::new()
            .route(
                "/oauth/token",
                post(
                    |State(stub): State<Arc<OAuthStub>>, Json(body): Json<Value>| async move {
                        let count = stub.calls.fetch_add(1, Ordering::SeqCst) + 1;
                        let code = *stub.status.lock().unwrap();
                        if code != StatusCode::OK {
                            return (code, Json(json!({"error": "invalid_grant"})));
                        }
                        let next = tokens(
                            "acct-1",
                            stub.next_exp,
                            &format!(
                                "rt-rotated-{count}-from-{}",
                                body["refresh_token"].as_str().unwrap_or("")
                            ),
                        );
                        (
                            StatusCode::OK,
                            Json(json!({
                                "access_token": next.access_token,
                                "id_token": next.id_token,
                                "refresh_token": next.refresh_token,
                            })),
                        )
                    },
                ),
            )
            .with_state(stub);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/oauth/token"), calls)
    }

    #[tokio::test]
    async fn enroll_refresh_coalesce_and_revoke_use_k8s_secret_cas() {
        let (endpoint, calls) = start_oauth(StatusCode::OK, NOW + 3600).await;
        let state = sandbox_fake::Shared::default();
        let client = sandbox_fake::client(&state);
        let broker = WorkAccountCodexBroker::new(
            client,
            OAuth::local(&endpoint).unwrap(),
            [NS.to_owned()],
            URL.to_owned(),
            CA.to_owned(),
        )
        .unwrap();

        let id = account_id();
        let grant = broker
            .enroll(NS, &id, tokens("acct-1", NOW + 1000, "rt-initial"))
            .await
            .unwrap();
        assert!(grant.refresh_token.starts_with(&format!("{id}.")));
        assert!(grant.refresh_token.ends_with(".seed"));
        assert!(state
            .lock()
            .unwrap()
            .secrets
            .contains_key(&secret_name(&id).unwrap()));

        let inventory = broker.inventory_login(NS, &id, &grant, NOW).await.unwrap();
        assert_eq!(inventory.account_id, "acct-1");
        assert!(inventory.refresh_token.is_empty());
        assert!(broker
            .inventory_login(NS, &id, &grant, NOW + 1000)
            .await
            .is_err());
        let mut changed = grant.clone();
        changed.refresh_token = format!("{id}.{}.seed", "1".repeat(32));
        assert!(broker
            .inventory_login(NS, &id, &changed, NOW)
            .await
            .is_err());

        // Seed refresh when token is fresh does not hit OpenAI OAuth.
        let first = broker.refresh(&grant.refresh_token, NOW).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let versioned = first["refresh_token"].as_str().unwrap().to_owned();
        assert_ne!(versioned, grant.refresh_token);

        // Requesting current version triggers K8s CAS Ready -> Refreshing -> OAuth -> Ready.
        let rotated = broker.refresh(&versioned, NOW).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let next_version = rotated["refresh_token"].as_str().unwrap().to_owned();
        assert_ne!(next_version, versioned);

        // Stale caller presenting the old version coalesces without a second upstream call.
        let coalesced = broker.refresh(&versioned, NOW).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(coalesced["refresh_token"], next_version);

        // valid_access_token returns fresh token directly.
        let (access, acct) = broker.valid_access_token(NS, &id, NOW).await.unwrap();
        assert_eq!(acct, "acct-1");
        assert_eq!(access.as_str(), rotated["access_token"].as_str().unwrap());

        // Revoke deletes the Secret immediately and invalidates the grant.
        broker.revoke(NS, &id).await.unwrap();
        assert!(!state
            .lock()
            .unwrap()
            .secrets
            .contains_key(&secret_name(&id).unwrap()));
        assert_eq!(
            broker.refresh(&next_version, NOW).await.unwrap_err(),
            Error::Unauthorized
        );
    }

    #[tokio::test]
    async fn failed_oauth_leaves_secret_refreshing_fail_closed_until_reconnect() {
        let (endpoint, calls) = start_oauth(StatusCode::INTERNAL_SERVER_ERROR, NOW + 3600).await;
        let state = sandbox_fake::Shared::default();
        let client = sandbox_fake::client(&state);
        let broker = WorkAccountCodexBroker::new(
            client,
            OAuth::local(&endpoint).unwrap(),
            [NS.to_owned()],
            URL.to_owned(),
            CA.to_owned(),
        )
        .unwrap();

        let id = account_id();
        let grant = broker
            .enroll(NS, &id, tokens("acct-1", NOW + 60, "rt-single-use"))
            .await
            .unwrap();
        // Token is expiring (<= NOW + 300): CAS Refreshing then OAuth fails.
        assert_eq!(
            broker.refresh(&grant.refresh_token, NOW).await.unwrap_err(),
            Error::Upstream
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Subsequent refresh fails closed as Interrupted without ever reusing rt-single-use!
        assert_eq!(
            broker.refresh(&grant.refresh_token, NOW).await.unwrap_err(),
            Error::Interrupted
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            broker.valid_access_token(NS, &id, NOW).await.unwrap_err(),
            Error::Interrupted
        );
        // Reconnect (`enroll`) restores Ready with a new grant.
        let renewed = broker
            .enroll(NS, &id, tokens("acct-1", NOW + 3600, "rt-fresh"))
            .await
            .unwrap();
        assert!(broker.refresh(&renewed.refresh_token, NOW).await.is_ok());
        // Old grant is rejected after Reconnect.
        assert_eq!(
            broker.refresh(&grant.refresh_token, NOW).await.unwrap_err(),
            Error::Unauthorized
        );
    }

    #[tokio::test]
    async fn weak_account_locks_are_evicted_on_revoke_and_pruned_on_insert() {
        let (endpoint, _) = start_oauth(StatusCode::OK, NOW + 3600).await;
        let state = sandbox_fake::Shared::default();
        let client = sandbox_fake::client(&state);
        let broker = WorkAccountCodexBroker::new(
            client,
            OAuth::local(&endpoint).unwrap(),
            [NS.to_owned()],
            URL.to_owned(),
            CA.to_owned(),
        )
        .unwrap();

        let id1 = format!("wa_{}", "a".repeat(26));
        let id2 = format!("wa_{}", "b".repeat(26));
        let id3 = format!("wa_{}", "c".repeat(26));
        broker
            .enroll(NS, &id1, tokens("acct-1", NOW + 3600, "rt-1"))
            .await
            .unwrap();
        broker
            .enroll(NS, &id2, tokens("acct-2", NOW + 3600, "rt-2"))
            .await
            .unwrap();
        // After enroll finishes and drops its guard, `id1`'s weak entry is dead and
        // pruned when `id2` inserts, leaving only `id2`.
        assert_eq!(broker.locks.lock().unwrap().len(), 1);
        assert!(broker.locks.lock().unwrap().contains_key(&id2));

        // Revoking `id2` evicts its lock entry immediately.
        broker.revoke(NS, &id2).await.unwrap();
        assert!(broker.locks.lock().unwrap().is_empty());

        // An active guard prevents pruning while held.
        let held = broker.lock_account(&id1).await.unwrap();
        let _other = broker.lock_account(&id3).await.unwrap();
        assert_eq!(broker.locks.lock().unwrap().len(), 2);
        drop(held);
        drop(_other);
        let _guard = broker.lock_account(&id2).await.unwrap();
        assert_eq!(broker.locks.lock().unwrap().len(), 1);
    }
}
