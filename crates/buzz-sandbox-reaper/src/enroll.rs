//! `enroll` (`docs/remote-agents.md` §Relay transport): store a developer's
//! agent profile in their Secrets Manager secret, on a request signed by
//! that developer's owner key.
//!
//! The checks that need nothing external run at admission
//! ([`admit_profile`]); the GitHub login check and the write run as the
//! request's job ([`Enrollment::run`]). Nothing here logs, and no refusal
//! quotes a profile value.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use aws_config::timeout::TimeoutConfig;
use aws_config::{BehaviorVersion, SdkConfig};
use aws_sdk_secretsmanager::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_secretsmanager::operation::get_secret_value::GetSecretValueOutput;
use aws_sdk_secretsmanager::{
    config::{Builder, Region},
    primitives::DateTimeFormat,
    Client,
};
use buzz_backend_kubernetes::wire::ErrorCode;
use buzz_sdk::sharing::policy::ManagedGateway;
use buzz_session_control::{ManagerError, RefusalCode};
use nostr::PublicKey;
use serde_json::Value;
use zeroize::Zeroizing;

use crate::codex_login::{Broker, Change};
use crate::manager::{refusal, Developer};
use crate::paseo::{self, DaemonSecrets};
use crate::profile;

pub const DEFAULT_GITHUB_API_URL: &str = "https://api.github.com";
const GITHUB_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest `GET /user` body read; GitHub's is a few KB.
const MAX_GITHUB_BODY: usize = 256 * 1024;

/// Enrollment steps 2 to 4, in order: the profile names the signing owner
/// and that owner's developer, and has a partial profile's shape
/// ([`profile::check_partial`]). The merged profile is validated when the
/// job runs. A profile without a developer ID gets the signing owner's, so a
/// developer never needs to know the Terraform key they are listed under.
/// Returns the profile to merge, or the refusal.
pub fn admit_profile(
    payload: &Value,
    owner: &PublicKey,
    developer: &Developer,
) -> Result<Value, (ErrorCode, &'static str)> {
    let mut profile = payload
        .as_object()
        .filter(|payload| {
            payload.contains_key("profile")
                && payload
                    .keys()
                    .all(|key| key == "profile" || key == "codex_login" || key == "paseo")
        })
        .and_then(|payload| payload.get("profile"))
        .filter(|profile| profile.is_object())
        .cloned()
        .ok_or((
            ErrorCode::InvalidProfile,
            "the enroll payload must be {\"profile\": <object>}",
        ))?;
    let named = profile.get("developer").and_then(Value::as_str);
    if named.is_none_or(str::is_empty) {
        profile["developer"] = Value::String(developer.id.clone());
    }
    if profile.get("owner_pubkey").and_then(Value::as_str) != Some(owner.to_hex().as_str()) {
        return Err((
            ErrorCode::ProfileOwnerMismatch,
            "the profile's owner_pubkey is not the key that signed the request",
        ));
    }
    if profile.get("developer").and_then(Value::as_str) != Some(developer.id.as_str()) {
        return Err((
            ErrorCode::ProfileDeveloperMismatch,
            "the profile's developer is not the signing owner's developer ID",
        ));
    }
    profile::check_partial(&profile)
        .map_err(|profile::Invalid(message)| (ErrorCode::InvalidProfile, message))?;
    Ok(profile)
}

/// A profile belongs to the configured developer and owner together.
pub(crate) fn profile_matches(developer: &Developer, profile: &Value) -> bool {
    profile["developer"].as_str() == Some(&developer.id)
        && profile["owner_pubkey"].as_str() == Some(developer.owner.to_hex().as_str())
}

/// Why a profile write failed: a stable label, safe to log and to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreFailed(pub &'static str);

/// The current version of a developer's profile secret.
pub struct Stored {
    pub text: Zeroizing<String>,
    pub version_id: String,
    /// When the version was written, as RFC 3339.
    pub created: Option<String>,
}

/// Where profiles are read and written. A trait because Secrets Manager is a
/// real external boundary: production uses [`SecretsManagerStore`], tests an
/// in-memory store.
pub trait ProfileStore: Send + Sync {
    /// The current version of the secret `arn` in `region`, or `None` when
    /// it has no value yet.
    fn get<'a>(
        &'a self,
        arn: &'a str,
        region: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Stored>, StoreFailed>> + Send + 'a>>;

    /// Read an immutable version. Failure must never fall back to AWSCURRENT.
    fn get_version<'a>(
        &'a self,
        _arn: &'a str,
        _region: &'a str,
        _version: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Stored>, StoreFailed>> + Send + 'a>> {
        Box::pin(async { Err(StoreFailed("version_reads_not_supported")) })
    }

    /// Write `profile` as the new current version of the secret `arn` in
    /// `region`, and return the version id.
    fn put<'a>(
        &'a self,
        arn: &'a str,
        region: &'a str,
        profile: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, StoreFailed>> + Send + 'a>>;

    /// Use a caller-supplied immutable version for enrollment recovery.
    fn put_versioned<'a>(
        &'a self,
        arn: &'a str,
        region: &'a str,
        _version: &'a str,
        profile: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, StoreFailed>> + Send + 'a>> {
        self.put(arn, region, profile)
    }
}

/// Secrets Manager `GetSecretValue` and `PutSecretValue` with the ambient
/// credentials (IRSA in-cluster). It writes no files.
pub struct SecretsManagerStore {
    shared: SdkConfig,
    clients: std::sync::RwLock<std::collections::HashMap<String, Client>>,
}

impl SecretsManagerStore {
    pub async fn new() -> Self {
        let timeouts = TimeoutConfig::builder()
            .connect_timeout(Duration::from_secs(5))
            .operation_attempt_timeout(Duration::from_secs(10))
            .operation_timeout(Duration::from_secs(25))
            .build();
        let shared = aws_config::defaults(BehaviorVersion::latest())
            .timeout_config(timeouts)
            .load()
            .await;
        Self {
            shared,
            clients: std::sync::RwLock::new(std::collections::HashMap::new()),
        }
    }
}

impl SecretsManagerStore {
    fn client(&self, region: &str) -> Client {
        if let Some(client) = self
            .clients
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(region)
        {
            return client.clone();
        }
        let mut clients = self.clients.write().unwrap_or_else(|e| e.into_inner());
        if let Some(client) = clients.get(region) {
            return client.clone();
        }
        let config = Builder::from(&self.shared)
            .region(Region::new(region.to_string()))
            .build();
        let client = Client::from_conf(config);
        clients.insert(region.to_owned(), client.clone());
        client
    }
}

impl ProfileStore for SecretsManagerStore {
    fn get<'a>(
        &'a self,
        arn: &'a str,
        region: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Stored>, StoreFailed>> + Send + 'a>> {
        Box::pin(async move {
            let output = match self
                .client(region)
                .get_secret_value()
                .secret_id(arn)
                .send()
                .await
            {
                Ok(output) => output,
                // The secret exists but holds no version until the first enroll.
                Err(SdkError::ServiceError(service))
                    if service.err().code() == Some("ResourceNotFoundException") =>
                {
                    return Ok(None)
                }
                Err(error) => return Err(store_error(error)),
            };
            Ok(stored_value(output))
        })
    }

    fn get_version<'a>(
        &'a self,
        arn: &'a str,
        region: &'a str,
        version: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Stored>, StoreFailed>> + Send + 'a>> {
        Box::pin(async move {
            let output = self
                .client(region)
                .get_secret_value()
                .secret_id(arn)
                .version_id(version)
                .send()
                .await
                .map_err(store_error)?;
            Ok(stored_value(output))
        })
    }

    fn put<'a>(
        &'a self,
        arn: &'a str,
        region: &'a str,
        profile: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, StoreFailed>> + Send + 'a>> {
        Box::pin(async move {
            self.put_versioned(arn, region, &uuid::Uuid::new_v4().to_string(), profile)
                .await
        })
    }

    fn put_versioned<'a>(
        &'a self,
        arn: &'a str,
        region: &'a str,
        version: &'a str,
        profile: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, StoreFailed>> + Send + 'a>> {
        Box::pin(async move {
            let output = self
                .client(region)
                .put_secret_value()
                .client_request_token(version)
                .secret_id(arn)
                .secret_string(profile)
                .send()
                .await
                .map_err(store_error)?;
            output
                .version_id()
                .map(str::to_string)
                .ok_or(StoreFailed("no_version_id"))
        })
    }
}

fn stored_value(output: GetSecretValueOutput) -> Option<Stored> {
    let created = output
        .created_date()
        .and_then(|at| at.fmt(DateTimeFormat::DateTime).ok());
    Some(Stored {
        text: Zeroizing::new(output.secret_string()?.to_owned()),
        version_id: output.version_id()?.to_owned(),
        created,
    })
}

/// A label for an SDK error. The error itself is never logged or returned.
fn store_error<E: ProvideErrorMetadata, R>(error: SdkError<E, R>) -> StoreFailed {
    StoreFailed(match &error {
        SdkError::TimeoutError(_) => "timeout",
        SdkError::DispatchFailure(failure) if failure.is_timeout() => "timeout",
        SdkError::ServiceError(service) => match service.err().code() {
            Some("AccessDeniedException") => "access_denied",
            Some("ResourceNotFoundException") => "not_found",
            _ => "service_error",
        },
        _ => "unavailable",
    })
}

/// The GitHub login check: `GET <api>/user` with the profile's token.
pub struct GitHub {
    client: reqwest::Client,
    user_url: String,
}

impl GitHub {
    /// `api_url` is `https://`, or `http://` to a loopback host for tests.
    pub fn new(api_url: &str) -> Result<Self, String> {
        let url = reqwest::Url::parse(api_url).map_err(|_| "not a URL".to_string())?;
        let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
            return Err("must be an https:// URL".into());
        }
        let client = reqwest::Client::builder()
            .timeout(GITHUB_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("buzz-sandbox-manager")
            .build()
            .map_err(|_| "could not build the HTTP client".to_string())?;
        Ok(Self {
            client,
            user_url: format!("{}/user", api_url.trim_end_matches('/')),
        })
    }

    /// The login GitHub reports for `token`. The refusal says which step
    /// failed and nothing GitHub sent.
    async fn login(&self, token: &str) -> Result<String, &'static str> {
        let mut response = self
            .client
            .get(&self.user_url)
            .bearer_auth(token)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .map_err(|_| "could not reach GitHub to check the profile's token; retry")?;
        if !response.status().is_success() {
            return Err("GitHub refused the profile's token");
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "could not read GitHub's reply; retry")?
        {
            if body.len() + chunk.len() > MAX_GITHUB_BODY {
                return Err("GitHub's reply is too large");
            }
            body.extend_from_slice(&chunk);
        }
        #[derive(serde::Deserialize)]
        struct GithubUser {
            login: String,
        }
        serde_json::from_slice::<GithubUser>(&body)
            .ok()
            .map(|user| user.login)
            .ok_or("GitHub did not report a login for the profile's token")
    }
}

/// Verifies which GitHub login owns a token. Injectable for unit tests;
/// production uses [`GitHub`].
pub trait GitHubVerifier: Send + Sync {
    fn login<'a>(
        &'a self,
        token: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, &'static str>> + Send + 'a>>;
}

impl GitHubVerifier for GitHub {
    fn login<'a>(
        &'a self,
        token: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, &'static str>> + Send + 'a>> {
        Box::pin(async move { GitHub::login(self, token).await })
    }
}

/// Longest one developer's work account delivery may take in a
/// reconcile pass ([`Enrollment::reconcile_work_accounts`]).
pub const WORK_ACCOUNT_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Enrollment steps 5 and 6.
pub struct Enrollment {
    github: Arc<dyn GitHubVerifier>,
    store: Arc<dyn ProfileStore>,
    broker: Option<Arc<Broker>>,
    paseo: Option<DaemonSecrets>,
    /// Serialize profile and daemon Secret updates, including without a broker.
    lock: tokio::sync::Mutex<()>,
}

impl Enrollment {
    pub fn new(github: GitHub, store: Arc<dyn ProfileStore>) -> Self {
        Self {
            github: Arc::new(github),
            store,
            broker: None,
            paseo: None,
            lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Replace the GitHub token verifier (for unit tests).
    #[cfg(test)]
    pub fn with_github_verifier(mut self, github: Arc<dyn GitHubVerifier>) -> Self {
        self.github = github;
        self
    }

    pub fn with_broker(mut self, broker: Arc<Broker>) -> Self {
        self.broker = Some(broker);
        self
    }

    /// Whether this manager hosts Paseo daemons, and so gateway keys.
    pub fn hosts_daemons(&self) -> bool {
        self.paseo.is_some()
    }

    /// The manager's own Buzz relay, where its gateways' grants live. Only
    /// a manager that hosts daemons has gateways.
    pub fn buzz_relay(&self) -> Option<&str> {
        self.paseo.as_ref().map(DaemonSecrets::buzz_relay)
    }

    /// Provision pairing and a gateway key only in the daemon Secret.
    pub fn with_paseo(mut self, secrets: DaemonSecrets) -> Self {
        self.paseo = Some(secrets);
        self
    }

    fn daemon(&self, _developer: &Developer) -> Option<&DaemonSecrets> {
        self.paseo.as_ref()
    }

    /// A launch registration of `developer` changed: list it in their Paseo
    /// daemon's Secret. The saved registration survives a failed refresh;
    /// enrollment rebuilds the list without repeating the successful deploy.
    pub async fn agents_changed(&self, developer: &Developer) -> Result<(), Value> {
        let Some(secrets) = self.daemon(developer) else {
            return Ok(());
        };
        secrets
            .refresh_agents(developer)
            .await
            .map_err(|failure| {
                let label = failure.label();
                tracing::warn!(developer = %developer.id, label,
                    "Paseo agent list refresh failed after successful Sandbox registration");
                refusal(
                    ErrorCode::PaseoStoreFailed,
                    &format!(
                        "the Sandbox started and is registered, but the Paseo agent list was not refreshed ({label}); enroll again to refresh the list without redeploying"
                    ),
                )
            })
    }

    /// The owner's work account store changed: update the hosted work
    /// accounts in their Paseo daemon's Secret. The store change is already
    /// saved, so a failure, or no answer within
    /// [`WORK_ACCOUNT_REFRESH_TIMEOUT`], is the retryable
    /// `work_account_delivery_failed`: the client repeats its request, which
    /// the store finds already done, and that repeat refreshes again. The
    /// periodic pass also delivers it.
    pub async fn work_accounts_changed(&self, developer: &Developer) -> Result<(), Value> {
        let Some(secrets) = self.daemon(developer) else {
            return Ok(());
        };
        let label = match tokio::time::timeout(
            WORK_ACCOUNT_REFRESH_TIMEOUT,
            secrets.refresh_work_accounts(developer),
        )
        .await
        {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(failure)) => failure.label(),
            Err(_) => "timeout",
        };
        tracing::warn!(developer = %developer.id, label,
            "Paseo work account refresh failed after a saved account change; the next pass retries");
        Err(crate::work_accounts::failed(
            RefusalCode::WorkAccountDeliveryFailed,
        ))
    }

    /// Bring each developer's daemon work accounts to their store, one
    /// developer at a time (refreshes share the daemon Secrets' lock), each
    /// within [`WORK_ACCOUNT_REFRESH_TIMEOUT`]. A failure is logged by label
    /// and skipped: the store stays the record and the next pass retries.
    /// Returns how many developers failed.
    pub async fn reconcile_work_accounts(
        &self,
        developers: impl IntoIterator<Item = impl std::borrow::Borrow<Developer>>,
    ) -> usize {
        let Some(secrets) = &self.paseo else {
            return 0;
        };
        let mut failed = 0;
        for developer in developers {
            let developer = developer.borrow();
            let refreshed = tokio::time::timeout(
                WORK_ACCOUNT_REFRESH_TIMEOUT,
                secrets.refresh_work_accounts(developer),
            )
            .await;
            let label = match refreshed {
                Ok(Ok(())) => continue,
                Ok(Err(failure)) => failure.label(),
                Err(_) => "timeout",
            };
            failed += 1;
            tracing::warn!(developer = %developer.id, label,
                "Paseo work account delivery is behind the account store; the next pass retries");
        }
        failed
    }

    /// Capture daemon identities before reading shared authority. Retirement
    /// must precede Secret removal: either this captures the old identity or
    /// the later writer reads observe its retired community membership.
    pub async fn shared_daemon_keys(
        &self,
        developers: &[(PublicKey, Developer)],
    ) -> Result<Vec<ManagedGateway>, Value> {
        let Some(secrets) = &self.paseo else {
            return Ok(Vec::new());
        };
        secrets.gateway_keys(developers).await.map_err(|_| {
            serde_json::json!({"ok":false,"code":"shared_task_retry","error":"current daemon identities are unavailable; retry this task"})
        })
    }

    /// Check verified task identities against this admission's fresh snapshot.
    ///
    /// A managed daemon key may appear only as the task's gateway, with the
    /// task's `human` set to the owner whose developer Secret holds that key.
    /// A managed key in any other human or requester role is no longer
    /// delegated (revoked, expired or displaced) or is bound to another owner,
    /// and is refused: it never falls back to sharing permissions of its own.
    pub fn check_shared_human(
        bindings: &[ManagedGateway],
        task: &buzz_sdk::sharing::policy::Task,
    ) -> Result<(), Value> {
        if bindings.iter().any(|binding| {
            [task.human, task.requester, task.origin_requester].contains(&binding.key)
                && (task.gateway != Some(binding.key) || task.human != binding.owner)
        }) {
            Err(
                serde_json::json!({"ok":false,"code":"shared_task_denied","error":"this managed Paseo gateway is not currently delegated by its owner; renew the gateway grant"}),
            )
        } else {
            Ok(())
        }
    }

    /// The developer's stored profile, parsed. An unreadable stored value
    /// counts as none, so the next enroll must send a complete profile.
    async fn stored(&self, developer: &Developer) -> Result<Option<(Value, Stored)>, Value> {
        match self
            .store
            .get(&developer.profile_secret_arn, &developer.region)
            .await
        {
            Ok(Some(stored)) => {
                let Ok(profile) = serde_json::from_str::<Value>(&stored.text) else {
                    return Ok(None);
                };
                if profile == Value::Null
                    || profile.as_object().is_some_and(serde_json::Map::is_empty)
                {
                    return Ok(None);
                }
                if !profile_matches(developer, &profile) {
                    return Err(refusal(
                        ErrorCode::ProfileOwnerMismatch,
                        "the stored profile is not bound to the configured developer and owner",
                    ));
                }
                Ok(Some((profile, stored)))
            }
            Ok(None) => Ok(None),
            Err(StoreFailed(label)) => Err(refusal(
                ErrorCode::ProfileStoreFailed,
                &format!("could not read the stored profile ({label}); retry"),
            )),
        }
    }

    /// Merge `partial` into the stored profile, validate the result, check a
    /// new GitHub token's login, then write it and answer with the new
    /// version id and its [`profile::summary`]. Every profile copy is
    /// dropped, and the serialized one zeroized, before this returns.
    pub async fn run(&self, developer: &Developer, partial: Value) -> Value {
        self.run_with_login(developer, partial, None).await
    }

    /// Enroll or revoke a dedicated login under the same lock as token refresh.
    pub async fn run_with_login(
        &self,
        developer: &Developer,
        partial: Value,
        login: Option<Change>,
    ) -> Value {
        self.run_with_daemon(developer, partial, login, None).await
    }

    /// Apply separately encrypted daemon credentials without adding them to the profile.
    pub async fn run_with_daemon(
        &self,
        developer: &Developer,
        partial: Value,
        login: Option<Change>,
        git: Option<paseo::DaemonCredentials>,
    ) -> Value {
        // Leave time for the saved-profile reply within the CLI's 90s wait.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(75);
        let prepare = async {
            let _serialized = self.lock.lock().await;
            let daemon = self.daemon(developer);
            if git.is_some() && daemon.is_none() {
                return Err(refusal(
                    ErrorCode::PaseoStoreFailed,
                    "Paseo daemons are not configured",
                ));
            }
            let daemon = match daemon {
                Some(secrets) => match secrets.enrollment_gateway(developer).await {
                    Ok(Some(gateway)) => Some((secrets, gateway)),
                    Ok(None) if git.is_some() => {
                        let failure = paseo::Failed(RefusalCode::GatewayNotReserved);
                        return Err(paseo_write_refusal(failure));
                    }
                    Ok(None) => None,
                    Err(failure) => return Err(paseo_write_refusal(failure)),
                },
                None => None,
            };
            let _guard = match &self.broker {
                Some(broker) => match broker.lock(developer).await {
                    Ok(guard) => Some(guard),
                    Err(error) => {
                        return Err(refusal(ErrorCode::ProfileStoreFailed, &error.to_string()))
                    }
                },
                None if matches!(login, Some(Change::Connect(_))) => {
                    return Err(refusal(
                        ErrorCode::InvalidProfile,
                        "ChatGPT login is not configured on this manager",
                    ));
                }
                None => None,
            };
            let stored = match self.stored(developer).await {
                Ok(stored) => stored.map(|(profile, _)| profile),
                Err(refused) => return Err(refused),
            };
            if stored.is_none()
                && ["git", "github", "via"]
                    .iter()
                    .any(|f| partial.get(f).is_none())
            {
                return Err(refusal(
                    ErrorCode::InvalidProfile,
                    "no profile is on file yet; send the complete profile",
                ));
            }
            let github_change = partial["github"].clone();
            let login_changed = stored.is_none()
                || stored.as_ref().is_some_and(|old| {
                    github_change.get("login").is_some()
                        && old["github"]["login"] != github_change["login"]
                });
            let connects_codex = matches!(login, Some(Change::Connect(_)));
            let disconnects_codex = matches!(login, Some(Change::Disconnect));
            let replaces_codex = partial
                .pointer("/models/openai_api_key")
                .is_some_and(Value::is_string)
                || partial
                    .pointer("/models/codex_access_token")
                    .is_some_and(Value::is_string)
                || partial.get("codex_login").is_some_and(Value::is_null);
            if self.broker.is_none()
                && (replaces_codex || disconnects_codex)
                && stored
                    .as_ref()
                    .is_some_and(|p| p.get("codex_login").is_some())
            {
                return Err(refusal(
                    ErrorCode::ProfileStoreFailed,
                    "ChatGPT broker is unavailable; enable it before disconnecting this login",
                ));
            }
            let mut profile = profile::merge(stored, partial);
            if replaces_codex || login.is_some() {
                if let Some(profile) = profile.as_object_mut() {
                    profile.remove("codex_login");
                }
            }
            if matches!(login, Some(Change::Connect(_))) {
                if let Some(models) = profile["models"].as_object_mut() {
                    models.remove("openai_api_key");
                    models.remove("codex_access_token");
                }
            }
            if let Err(profile::Invalid(message)) = profile::validate(&profile) {
                return Err(refusal(ErrorCode::InvalidProfile, message));
            }
            let github = &profile["github"];
            if login_changed
                && github["token"].is_null()
                && github["tokens"]
                    .as_object()
                    .is_none_or(|tokens| tokens.is_empty())
            {
                return Err(refusal(
                    ErrorCode::InvalidProfile,
                    "A new GitHub login requires a token",
                ));
            }
            let changed = if login_changed {
                github
            } else {
                &github_change
            };
            for token in changed["token"].as_str().into_iter().chain(
                changed["tokens"]
                    .as_object()
                    .into_iter()
                    .flat_map(|map| map.values())
                    .filter_map(Value::as_str),
            ) {
                let login = github["login"].as_str().unwrap_or_default();
                match self.github.login(token).await {
                    Ok(actual) if actual.eq_ignore_ascii_case(login) => {}
                    Ok(_) => {
                        return Err(refusal(
                            ErrorCode::GithubLoginMismatch,
                            "the profile's GitHub token belongs to a different login",
                        ))
                    }
                    Err(message) => return Err(refusal(ErrorCode::GithubLoginMismatch, message)),
                }
            }
            if let Some(Change::Connect(tokens)) = login {
                let Some(broker) = &self.broker else {
                    return Err(refusal(
                        ErrorCode::InvalidProfile,
                        "ChatGPT login is not configured on this manager",
                    ));
                };
                match broker.stage(developer, tokens).await {
                    Ok(metadata) => profile["codex_login"] = metadata,
                    Err(error) => {
                        return Err(refusal(ErrorCode::ProfileStoreFailed, &error.to_string()))
                    }
                }
            }
            if let Err(profile::Invalid(message)) = profile::validate(&profile) {
                return Err(refusal(ErrorCode::InvalidProfile, message));
            }
            // Before the profile write, so a refusal always means the profile is
            // unchanged: a client that sees one keeps what it sent (a new signing
            // key) to send again. A Secret written for a profile that then fails
            // to store holds only what this request carries, and its retry
            // rewrites the Secret.
            let pairing = if let Some((secrets, gateway)) = daemon {
                match secrets
                    .write_with_credentials(developer, &profile, git.as_ref(), gateway)
                    .await
                {
                    Ok(pairing) => Some(pairing),
                    Err(failure) => return Err(paseo_write_refusal(failure)),
                }
            } else {
                None
            };
            // Revoke before changing the profile: stale Secrets Manager replicas
            // may still serve its old broker credential, which must no longer work.
            if !connects_codex && (disconnects_codex || replaces_codex) {
                if let Some(broker) = &self.broker {
                    if let Err(error) = broker.disconnect(developer).await {
                        return Err(refusal(ErrorCode::ProfileStoreFailed, &error.to_string()));
                    }
                }
            }

            Ok((_serialized, _guard, daemon, profile, pairing))
        };
        // Reserve 25s for the store operation and 10s for a read-back
        // if its response is lost. Keep both locks until publication ends.
        let (_serialized, _guard, daemon, profile, pairing) =
            match tokio::time::timeout_at(deadline - Duration::from_secs(35), prepare).await {
                Ok(Ok(prepared)) => prepared,
                Ok(Err(refused)) => return refused,
                Err(_) => {
                    return refusal(
                        ErrorCode::ProfileStoreFailed,
                        "setup timed out before the profile write; retry",
                    )
                }
            };
        let text = Zeroizing::new(profile.to_string());
        let version = uuid::Uuid::new_v4().to_string();
        let arn = &developer.profile_secret_arn;
        let region = &developer.region;
        let write = self.store.put_versioned(arn, region, &version, &text);
        let committed = match tokio::time::timeout_at(deadline - Duration::from_secs(10), write)
            .await
        {
            Ok(Ok(id)) => Ok(id),
            Ok(Err(error @ StoreFailed("access_denied" | "not_found"))) => Err(error),
            _ => {
                // AWSCURRENT may still refer to the previous profile. Only the
                // version assigned to this request can confirm a lost reply.
                let reconcile = async {
                    loop {
                        if let Ok(Some(saved)) = self.store.get_version(arn, region, &version).await
                        {
                            if saved.version_id == version && *saved.text == *text {
                                return Ok(version.clone());
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                };
                let until = deadline.min(tokio::time::Instant::now() + Duration::from_secs(10));
                match tokio::time::timeout_at(until, reconcile).await {
                    Ok(result) => result,
                    Err(_) => {
                        return ManagerError::indeterminate_with(
                            RefusalCode::ProfileStoreFailed,
                            "profile write could not be confirmed",
                        )
                        .to_value();
                    }
                }
            }
        };
        match committed {
            Ok(version_id) => {
                // A restarted manager may have no broker. A stored login alone
                // cannot establish readiness until activation and publication succeed.
                let mut reauthenticate = false;
                let mut login_pending = profile.get("codex_login").is_some();
                if let Some(broker) = &self.broker {
                    if let Some(credential) = profile
                        .pointer("/codex_login/refresh_token")
                        .and_then(Value::as_str)
                    {
                        // Setup must clear the submitted login and finish signing-key handoff
                        // once stored. Retry from the saved profile, never the original tokens.
                        login_pending = tokio::time::timeout_at(deadline, async {
                            match broker.activate(developer, credential).await {
                                Err(
                                    crate::codex_login::Error::Unauthorized
                                    | crate::codex_login::Error::Interrupted,
                                ) => {
                                    reauthenticate = true;
                                    true
                                }
                                Err(_) => true,
                                Ok(()) => match daemon {
                                    Some((secrets, gateway)) => secrets
                                        .publish_login(developer, &profile, gateway)
                                        .await
                                        .is_err(),
                                    None => false,
                                },
                            }
                        })
                        .await
                        .unwrap_or(true);
                    }
                }
                let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                let summary = profile::summary(&profile, &version_id, Some(now));
                let mut reply = serde_json::json!({"ok": true, "developer": developer.id, "version_id": version_id, "profile": summary});
                if reauthenticate {
                    reply["codex_login_reauth"] = Value::Bool(true);
                }
                if login_pending {
                    reply["codex_login_pending"] = Value::Bool(true);
                }
                if let Some(pairing) = pairing {
                    reply["paseo"] = pairing;
                }
                reply
            }
            Err(StoreFailed(label)) => refusal(
                ErrorCode::ProfileStoreFailed,
                &format!("could not confirm profile storage ({label}); check profile status before retrying"),
            ),
        }
    }

    /// The `profile` operation: the developer ID, the stored profile's
    /// [`profile::summary`] or `null` when none is stored, and its Paseo
    /// pairing details.
    pub async fn describe(&self, developer: &Developer) -> Value {
        let stored = match self.stored(developer).await {
            Ok(stored) => stored,
            Err(refused) => return refused,
        };
        let (paseo_enabled, gateway_reserved, pairing) = match self.daemon(developer) {
            Some(secrets) => match secrets.status(developer).await {
                Ok((available, pairing)) => (true, available, pairing),
                Err(failure) => {
                    let label = failure.label();
                    return refusal(
                        ErrorCode::PaseoStoreFailed,
                        &format!("could not read the Paseo daemon secret ({label}); retry"),
                    );
                }
            },
            None => (false, false, None),
        };
        let login_pending = match stored
            .as_ref()
            .and_then(|(profile, _)| profile.get("codex_login"))
        {
            None => false,
            Some(login) => match (&self.broker, login["refresh_token"].as_str()) {
                (Some(broker), Some(token)) if broker.ready(developer, token).await => {
                    match self.daemon(developer) {
                        Some(secrets) => !secrets.login_published(developer, login).await,
                        None => false,
                    }
                }
                _ => true,
            },
        };
        let summary = stored.map(|(profile, stored)| {
            profile::summary(&profile, &stored.version_id, stored.created)
        });
        let pairing = pairing.filter(|_| summary.is_some());
        let mut reply = serde_json::json!({
            "ok": true,
            "developer": developer.id,
            "profile": summary,
            "paseo_enabled": paseo_enabled,
        });
        if login_pending {
            reply["codex_login_pending"] = Value::Bool(true);
        }
        if paseo_enabled {
            reply["paseo_gateway_reserved"] = Value::Bool(gateway_reserved);
        }
        if let Some(pairing) = pairing {
            if let Some(presence) = pairing.get("credential_presence").cloned() {
                reply["daemon_credential_presence"] = presence;
            }
            reply["paseo"] = pairing;
        }
        reply
    }

    /// Update ONLY the hosted Paseo daemon's `buzz-paseo` Secret keys
    /// (`github_read_token`, `via_profile`, `op_token`) without touching the
    /// owner-signed worker profile. When saving a `github_read_token`, checks
    /// via GitHub API that the token belongs to the developer's enrolled
    /// GitHub login, failing closed on mismatch or error.
    pub async fn update_daemon_credentials(
        &self,
        developer: &Developer,
        credentials: &paseo::DaemonCredentials,
    ) -> Value {
        let Some(secrets) = self.daemon(developer) else {
            return refusal(
                ErrorCode::PaseoStoreFailed,
                "Paseo daemons are not configured",
            );
        };
        if let Some(paseo::GitReadToken::Set(token)) = credentials.git.as_ref() {
            let stored = match self.stored(developer).await {
                Ok(Some((profile, _))) => profile,
                Ok(None) => {
                    return refusal(
                        ErrorCode::GithubLoginMismatch,
                        "no enrolled profile is on file; enroll on your personal host first",
                    );
                }
                Err(refused) => return refused,
            };
            let Some(expected_login) = stored["github"]["login"]
                .as_str()
                .filter(|login| !login.is_empty())
            else {
                return refusal(
                    ErrorCode::GithubLoginMismatch,
                    "the enrolled profile has no GitHub login on file",
                );
            };
            match self.github.login(token).await {
                Ok(actual) if actual.eq_ignore_ascii_case(expected_login) => {}
                Ok(_) => {
                    return refusal(
                        ErrorCode::GithubLoginMismatch,
                        "the daemon GitHub read token belongs to a different login",
                    );
                }
                Err(message) => {
                    return refusal(ErrorCode::GithubLoginMismatch, message);
                }
            }
        }
        let _serialized = self.lock.lock().await;
        match secrets.update_credentials(developer, credentials).await {
            Ok(presence) => serde_json::json!({
                "ok": true,
                "credential_presence": presence,
            }),
            Err(paseo::Failed(RefusalCode::DaemonNotEnrolled)) => refusal(
                ErrorCode::PaseoStoreFailed,
                "no hosted Paseo daemon is enrolled yet; enroll on your personal host first",
            ),
            Err(failure) => paseo_write_refusal(failure),
        }
    }
}

fn paseo_write_refusal(failure: paseo::Failed) -> Value {
    let message = match failure.0 {
        RefusalCode::GatewayNotReserved => {
            "ask an operator to reserve and admit the hosted Paseo gateway before enrolling".into()
        }
        RefusalCode::LegacyGatewayAdoptionRequired => {
            "ask an operator to verify and adopt the legacy Paseo gateway before enrolling".into()
        }
        code => format!(
            "could not prepare the Paseo daemon secret ({code}); the profile is unchanged, retry"
        ),
    };
    refusal(ErrorCode::PaseoStoreFailed, &message)
}

#[cfg(test)]
#[path = "enroll_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[path = "enroll_test_store.rs"]
pub(crate) mod test_store;
