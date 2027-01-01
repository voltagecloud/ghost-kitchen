//! The Claude account runner's volume and its sign-in runner
//! (`docs/work-account-routing.md` §Claude Code subscription).
//!
//! The credential never moves. Each Claude account has one volume that only
//! its runner mounts. The owner signs in with Anthropic's own flow, in a
//! terminal on the sign-in runner, which runs only the unmodified
//! `claude auth login` and `claude auth status`. The manager never reads the
//! volume, the terminal, or the OAuth exchange: it creates the volume and the
//! Pod, and reads back only the Pod's fixed-shape result
//! (`{logged_in, auth_method, subscription_type}`).
//!
//! Two flows start the runner. The terminal flow returns a one-time connect
//! token for `buzz-claude-signin connect` in the owner's terminal. The
//! browser flow ([`Flow::Browser`]) runs `claude auth login` unattended; the
//! manager reads its authorize URL and progress from the runner's control
//! port and forwards one authorization code to it. PKCE keeps the URL safe
//! to relay: the verifier stays in the claude process. The code is passed on
//! once and never logged or stored. Only the runner's own
//! `claude auth status` makes an account ready, in either flow.
use std::collections::BTreeMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;

use buzz_backend_kubernetes::{
    CLAUDE_ACCOUNT_CLAIM_PREFIX, CLAUDE_ACCOUNT_LABEL, CLAUDE_ACCOUNT_PATH,
};
use buzz_session_control::work_accounts::{
    authorize_url_for, is_alias, is_attempt, is_signin_code_for, is_subscription_token,
    is_user_code, Status,
};
use buzz_session_control::{ManagerError, RefusalCode};
use hmac::{Hmac, KeyInit, Mac};
use k8s_openapi::api::core::v1::{
    Capabilities, Container, ContainerPort, EmptyDirVolumeSource, EnvVar, PersistentVolumeClaim,
    PersistentVolumeClaimSpec, PersistentVolumeClaimVolumeSource, Pod, PodSecurityContext, PodSpec,
    ResourceRequirements, SeccompProfile, Secret, SecurityContext, Volume, VolumeMount,
    VolumeResourceRequirements,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use kube::api::{DeleteParams, ListParams, PostParams, Preconditions};
use kube::Api;
use nostr::PublicKey;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

use crate::codex_broker_k8s::{self, WorkAccountCodexBroker};
use crate::routing::{claude_key, ClaudeRunner, Provider};
use crate::work_accounts::{
    default_alias, hex, AccountToken, CodexBrokerGrant, GeminiLogin, GrokLogin, Store,
};

/// Label on a sign-in runner. NetworkPolicy lets only the owner's Paseo
/// daemon reach its terminal port.
pub(crate) const SIGNIN_LABEL: &str = "buzz.voltage.cloud/claude-signin";
/// The sign-in runner's terminal port.
pub(crate) const SIGNIN_PORT: i32 = 7681;
/// A browser-flow runner's control port. Only the manager may reach it.
pub(crate) const CONTROL_PORT: u16 = 7682;
/// The environment variable that selects the runner's flow.
const FLOW_ENV: &str = "BUZZ_CLAUDE_SIGNIN_FLOW";
/// The environment variable that selects volume-less setup-token mode.
const MODE_ENV: &str = "BUZZ_CLAUDE_SIGNIN_MODE";
/// The environment variable that selects the sign-in provider (`claude` | `codex` | `gemini`).
const PROVIDER_ENV: &str = "BUZZ_SIGNIN_PROVIDER";
/// The per-runner nonce the control token is derived from.
const NONCE_ENV: &str = "BUZZ_CLAUDE_SIGNIN_NONCE";
/// Where a browser-flow runner stages its ephemeral scratch directory.
const STAGING_ENV: &str = "BUZZ_CLAUDE_SIGNIN_STAGING";
const STAGING_PATH: &str = "/var/lib/buzz/claude-signin-staging";
/// Lifetime of a `claude setup-token` (`sk-ant-oat01-...`): 365 days.
pub(crate) const CLAUDE_SETUP_TOKEN_TTL_SECS: u64 = 365 * 24 * 60 * 60;
/// Largest credential claim response read from `POST /result`.
const MAX_CLAIM_BYTES: usize = 32_768;

/// How the owner completes a sign-in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Flow {
    /// A connect token for `buzz-claude-signin connect` in a terminal.
    #[default]
    Terminal,
    /// An authorize link for a browser, then at most one pasted code.
    Browser,
}

/// The manager's key for browser-flow control tokens, derived from its
/// relay key so it survives restarts without being stored.
pub(crate) fn control_key(keys: &nostr::Keys) -> [u8; 32] {
    keyed(
        keys.secret_key().as_secret_bytes(),
        b"buzz-claude-signin-control/v1",
    )
}

fn keyed(key: &[u8], message: &[u8]) -> [u8; 32] {
    // HMAC accepts a key of any length; this cannot fail.
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key)
        .unwrap_or_else(|_| unreachable!("HMAC takes any key length"));
    mac.update(message);
    mac.finalize().into_bytes().into()
}

/// The control token of one runner: its Pod name and nonce under the
/// manager's control key. The runner holds only its hash.
fn control_token(control: &[u8; 32], pod: &str, nonce: &str) -> String {
    hex(&keyed(control, format!("{pod}\n{nonce}").as_bytes()))
}

/// Lifecycle state reported by a sign-in runner or emitted in a sign-in reply.
///
/// Serializes as a snake_case string; unknown non-empty states from newer
/// runners deserialize into [`SigninState::Unknown`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SigninState {
    Starting,
    Waiting,
    WaitingForBrowser,
    WaitingForCode,
    Verifying,
    ReadyToClaim,
    Ready,
    NeedsSignIn,
    Failed,
    Expired,
    Cancelled,
    Unknown(String),
}

impl SigninState {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        Some(match raw {
            "starting" => Self::Starting,
            "waiting" => Self::Waiting,
            "waiting_for_browser" => Self::WaitingForBrowser,
            "waiting_for_code" => Self::WaitingForCode,
            "verifying" => Self::Verifying,
            "ready_to_claim" => Self::ReadyToClaim,
            "ready" => Self::Ready,
            "needs_signin" => Self::NeedsSignIn,
            "failed" => Self::Failed,
            "expired" => Self::Expired,
            "cancelled" => Self::Cancelled,
            other => Self::Unknown(other.to_owned()),
        })
    }

    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Starting => "starting",
            Self::Waiting => "waiting",
            Self::WaitingForBrowser => "waiting_for_browser",
            Self::WaitingForCode => "waiting_for_code",
            Self::Verifying => "verifying",
            Self::ReadyToClaim => "ready_to_claim",
            Self::Ready => "ready",
            Self::NeedsSignIn => "needs_signin",
            Self::Failed => "failed",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
            Self::Unknown(raw) => raw.as_str(),
        }
    }

    /// Whether the browser sign-in flow is paused waiting for the owner to
    /// authorize in a browser or paste a code.
    pub(crate) fn is_waiting_for_user(&self) -> bool {
        matches!(self, Self::WaitingForBrowser | Self::WaitingForCode)
    }
}

impl Serialize for SigninState {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SigninState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = SigninState;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a non-empty sign-in state string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                SigninState::parse(value)
                    .ok_or_else(|| E::custom("sign-in state must not be empty"))
            }
        }

        deserializer.deserialize_str(Visitor)
    }
}

/// What a browser-flow runner reports on its control port.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Progress {
    pub(crate) state: SigninState,
    pub(crate) url: Option<String>,
    pub(crate) needs_code: bool,
    /// Short device-auth code for Codex (`ABCD-12345`). Absent on older runners.
    #[serde(default)]
    pub(crate) user_code: Option<String>,
}

/// One-time credential payload returned by `POST /result` on a unified
/// volume-less sign-in runner. Zeroized on drop; never formatted.
#[derive(Deserialize)]
#[serde(tag = "provider", rename_all = "lowercase", deny_unknown_fields)]
pub(crate) enum ClaimedCredential {
    Claude {
        token: String,
        #[serde(default)]
        email: Option<String>,
    },
    Codex {
        tokens: crate::codex_login::Tokens,
        #[serde(default)]
        email: Option<String>,
    },
    Gemini {
        login: String,
        #[serde(default)]
        email: Option<String>,
    },
    Grok {
        login: String,
        #[serde(default)]
        email: Option<String>,
    },
}

impl std::fmt::Debug for ClaimedCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Claude { .. } => f.write_str("ClaimedCredential::Claude(redacted)"),
            Self::Codex { .. } => f.write_str("ClaimedCredential::Codex(redacted)"),
            Self::Gemini { .. } => f.write_str("ClaimedCredential::Gemini(redacted)"),
            Self::Grok { .. } => f.write_str("ClaimedCredential::Grok(redacted)"),
        }
    }
}

impl Drop for ClaimedCredential {
    fn drop(&mut self) {
        match self {
            Self::Claude { token, .. } => token.zeroize(),
            Self::Codex { .. } => {}
            Self::Gemini { login, .. } => login.zeroize(),
            Self::Grok { login, .. } => login.zeroize(),
        }
    }
}

/// A failed control request.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LinkError {
    /// Unreachable, refused, or an unreadable reply.
    Unavailable,
    /// The runner is not waiting for a code (already written, or no prompt),
    /// or, for a cancel, its login already reached the account volume, or,
    /// for a claim, no result is ready.
    NotWaiting,
    /// The runner has no such endpoint: a runner from an earlier image.
    Unsupported,
}

type Pending<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The manager's side of a browser-flow runner's control port.
pub(crate) trait RunnerLink: Send + Sync {
    /// The runner's progress.
    fn status<'a>(
        &'a self,
        address: SocketAddr,
        token: &'a str,
    ) -> Pending<'a, Result<Progress, LinkError>>;
    /// Write one code to the runner's login.
    fn code<'a>(
        &'a self,
        address: SocketAddr,
        token: &'a str,
        code: &'a str,
    ) -> Pending<'a, Result<Progress, LinkError>>;
    /// Cancel the runner's sign-in. [`LinkError::NotWaiting`] when its
    /// login already reached the account volume or was already claimed.
    fn cancel<'a>(
        &'a self,
        address: SocketAddr,
        token: &'a str,
    ) -> Pending<'a, Result<Progress, LinkError>>;
    /// One-shot claim of the verified credential from `POST /result`.
    fn claim_result<'a>(
        &'a self,
        address: SocketAddr,
        token: &'a str,
    ) -> Pending<'a, Result<ClaimedCredential, LinkError>>;
}

/// [`RunnerLink`] over in-cluster HTTP. Redirects are refused and replies
/// are bounded.
pub(crate) struct HttpLink;

/// The largest control reply read.
const MAX_CONTROL_BYTES: usize = 8192;

impl HttpLink {
    async fn send_bytes(
        request: reqwest::RequestBuilder,
        token: &str,
        limit: usize,
    ) -> Result<Zeroizing<Vec<u8>>, LinkError> {
        let response = request
            .bearer_auth(token)
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .map_err(|_| LinkError::Unavailable)?;
        let status = response.status();
        if status == reqwest::StatusCode::CONFLICT {
            return Err(LinkError::NotWaiting);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(LinkError::Unsupported);
        }
        if !status.is_success()
            || response
                .content_length()
                .is_some_and(|length| length > limit as u64)
        {
            return Err(LinkError::Unavailable);
        }
        // Read in chunks and stop past the bound, whatever Content-Length said.
        let mut response = response;
        let mut body = Zeroizing::new(Vec::new());
        while let Some(chunk) = response.chunk().await.map_err(|_| LinkError::Unavailable)? {
            if body.len() + chunk.len() > limit {
                return Err(LinkError::Unavailable);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    async fn send(request: reqwest::RequestBuilder, token: &str) -> Result<Progress, LinkError> {
        let body = Self::send_bytes(request, token, MAX_CONTROL_BYTES).await?;
        serde_json::from_slice(&body).map_err(|_| LinkError::Unavailable)
    }

    fn client() -> Result<&'static reqwest::Client, LinkError> {
        static RUNNER_HTTP: std::sync::LazyLock<Option<reqwest::Client>> =
            std::sync::LazyLock::new(|| {
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .no_proxy()
                    .build()
                    .ok()
            });
        RUNNER_HTTP.as_ref().ok_or(LinkError::Unavailable)
    }
}

impl RunnerLink for HttpLink {
    fn status<'a>(
        &'a self,
        address: SocketAddr,
        token: &'a str,
    ) -> Pending<'a, Result<Progress, LinkError>> {
        Box::pin(async move {
            let client = Self::client()?;
            Self::send(client.get(format!("http://{address}/status")), token).await
        })
    }

    fn code<'a>(
        &'a self,
        address: SocketAddr,
        token: &'a str,
        code: &'a str,
    ) -> Pending<'a, Result<Progress, LinkError>> {
        Box::pin(async move {
            let client = Self::client()?;
            let body = Zeroizing::new(json!({"code": code}).to_string());
            Self::send(
                client
                    .post(format!("http://{address}/code"))
                    .header("Content-Type", "application/json")
                    .body(body.as_bytes().to_vec()),
                token,
            )
            .await
        })
    }

    fn cancel<'a>(
        &'a self,
        address: SocketAddr,
        token: &'a str,
    ) -> Pending<'a, Result<Progress, LinkError>> {
        Box::pin(async move {
            let client = Self::client()?;
            Self::send(
                client
                    .post(format!("http://{address}/cancel"))
                    .header("Content-Type", "application/json")
                    .body("{}"),
                token,
            )
            .await
        })
    }

    fn claim_result<'a>(
        &'a self,
        address: SocketAddr,
        token: &'a str,
    ) -> Pending<'a, Result<ClaimedCredential, LinkError>> {
        Box::pin(async move {
            let client = Self::client()?;
            let body = Self::send_bytes(
                client
                    .post(format!("http://{address}/result"))
                    .header("Content-Type", "application/json")
                    .body("{}"),
                token,
                MAX_CLAIM_BYTES,
            )
            .await?;
            serde_json::from_slice(&body).map_err(|_| LinkError::Unavailable)
        })
    }
}
/// How long a sign-in runner waits for the owner.
const SIGNIN_SECONDS: i64 = 900;
/// The program the sign-in runner runs. It has no shell.
const SIGNIN_COMMAND: &str = "/usr/local/bin/buzz-claude-signin";
/// The largest result a sign-in runner may report.
const MAX_RESULT_BYTES: usize = 512;

/// The sign-in runner's Pod name for an account key.
pub(crate) fn signin_pod(key: &str) -> String {
    format!("claude-signin-{key}")
}

/// The account volume's claim name for an account key.
pub(crate) fn claim(key: &str) -> String {
    format!("{CLAUDE_ACCOUNT_CLAIM_PREFIX}{key}")
}

fn failed(code: RefusalCode) -> Value {
    let error = match code {
        RefusalCode::WorkAccountClaudeDisabled => {
            "Claude subscription routing is not enabled on this Sandbox manager."
        }
        RefusalCode::WorkAccountCodexDisabled => {
            "ChatGPT subscription sign-in is not enabled on this Sandbox manager."
        }
        RefusalCode::WorkAccountBusy => {
            "This Claude account's runner is in use. Sign in again when its thread ends."
        }
        RefusalCode::WorkAccountSigninRunning => {
            "A sign-in for this account is already open. Finish or cancel it first."
        }
        RefusalCode::WorkAccountSigninQuota => {
            "Every session slot is in use. End a session, then sign in again."
        }
        RefusalCode::WorkAccountSigninClosed => "This sign-in has ended. Start it again.",
        RefusalCode::WorkAccountSigninBrowser => {
            "A browser sign-in is open for this account. Cancel it from the browser sign-in."
        }
        RefusalCode::WorkAccountSigninNoCode => {
            "This sign-in is not waiting for a code. Check its status, or start it again."
        }
        RefusalCode::InvalidWorkAccounts => "The work account request is invalid.",
        _ => "The account sign-in runner could not be read or updated. Retry.",
    };
    ManagerError::new(code, error).to_value()
}

fn unavailable() -> Value {
    failed(RefusalCode::WorkAccountRunnerFailed)
}

/// What the manager needs to start a sign-in runner.
pub(crate) struct Context<'a> {
    pub(crate) client: kube::Client,
    pub(crate) namespace: &'a str,
    pub(crate) owner: PublicKey,
    pub(crate) runner: Option<&'a ClaudeRunner>,
    /// The manager's Sandbox defaults: the image and Pod placement.
    pub(crate) defaults: &'a serde_json::Map<String, Value>,
    /// The key browser-flow control tokens derive from ([`control_key`]).
    pub(crate) control: &'a [u8; 32],
    /// How the manager reaches a browser-flow runner.
    pub(crate) link: &'a dyn RunnerLink,
    /// Per-account K8s-CAS Codex broker, required to enroll Codex accounts.
    pub(crate) codex_broker: Option<&'a WorkAccountCodexBroker>,
}

fn browser_provider(provider: &str) -> bool {
    Provider::parse(provider).is_some()
}

/// The owner's unrevoked account, by ID, as `(key, provider, store)`.
/// Terminal flow accepts only Claude; unified browser/device flow accepts
/// Claude, Codex, and Gemini.
async fn account_key(
    context: &Context<'_>,
    account: &str,
    allow_all_providers: bool,
) -> Result<(String, String, Store), Value> {
    let store = Store::load(context.client.clone(), context.namespace, context.owner).await?;
    let stored = store
        .get(account)
        .filter(|stored| {
            stored.status != Status::Revoked
                && if allow_all_providers {
                    browser_provider(&stored.provider)
                } else {
                    Provider::parse(&stored.provider) == Some(Provider::Claude)
                }
        })
        .ok_or_else(|| failed(RefusalCode::InvalidWorkAccounts))?;
    let key = claude_key(&stored.id)
        .ok_or_else(|| failed(RefusalCode::InvalidWorkAccounts))?
        .to_owned();
    let provider = stored.provider.clone();
    Ok((key, provider, store))
}

/// Start a sign-in runner for `account`. The terminal flow (Claude only)
/// returns a one-time connect token and mounts the account PVC. The browser
/// flow runs volume-less for all 3 providers (`claude`, `codex`, `gemini`)
/// with zero PVCs and returns nothing secret.
pub(crate) async fn start(
    context: &Context<'_>,
    account: &str,
    flow: Flow,
) -> Result<Value, Value> {
    let runner = context
        .runner
        .ok_or_else(|| failed(RefusalCode::WorkAccountClaudeDisabled))?;
    let (key, provider, _) = account_key(context, account, flow == Flow::Browser).await?;
    if flow == Flow::Browser
        && Provider::parse(&provider) == Some(Provider::Codex)
        && context.codex_broker.is_none()
    {
        return Err(failed(RefusalCode::WorkAccountCodexDisabled));
    }
    let pods: Api<Pod> = Api::namespaced(context.client.clone(), context.namespace);
    if pods
        .get_opt(&signin_pod(&key))
        .await
        .map_err(|_| unavailable())?
        .is_some()
    {
        return Err(failed(RefusalCode::WorkAccountSigninRunning));
    }
    if flow == Flow::Terminal {
        if crate::routing::runner_busy(&context.client, context.namespace, &key, None)
            .await
            .map_err(|_| unavailable())?
        {
            return Err(failed(RefusalCode::WorkAccountBusy));
        }
        ensure_claim(context, runner, &key).await?;
    }
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|_| unavailable())?;
    let token = match flow {
        Flow::Terminal => hex(&secret),
        Flow::Browser => control_token(context.control, &signin_pod(&key), &hex(&secret)),
    };
    let digest = hex(&Sha256::digest(token.as_bytes()));
    let pod = signin_spec(
        context,
        runner,
        &key,
        &provider,
        &digest,
        flow,
        &hex(&secret),
    )?;
    let created = match pods.create(&PostParams::default(), &pod).await {
        Ok(created) => created,
        Err(kube::Error::Api(error)) if error.code == 409 => {
            return Err(failed(RefusalCode::WorkAccountSigninRunning))
        }
        // The sign-in runner takes a session slot under the namespace quota.
        Err(kube::Error::Api(error))
            if error.code == 403 && error.message.contains("exceeded quota") =>
        {
            return Err(failed(RefusalCode::WorkAccountSigninQuota))
        }
        Err(_) => return Err(unavailable()),
    };
    Ok(match flow {
        Flow::Terminal => json!({"ok": true, "account": account, "state": SigninState::Starting,
            "token": token, "port": SIGNIN_PORT}),
        Flow::Browser => json!({"ok": true, "account": account, "state": SigninState::Starting,
            "attempt": attempt_of(&created).ok_or_else(unavailable)?,
            "needs_code": false}),
    })
}

/// Create the account's volume once. An existing claim must be this
/// account's.
async fn ensure_claim(
    context: &Context<'_>,
    runner: &ClaudeRunner,
    key: &str,
) -> Result<(), Value> {
    let api: Api<PersistentVolumeClaim> =
        Api::namespaced(context.client.clone(), context.namespace);
    let name = claim(key);
    let mut volume = PersistentVolumeClaim {
        spec: Some(PersistentVolumeClaimSpec {
            access_modes: Some(vec!["ReadWriteOncePod".into()]),
            storage_class_name: Some(runner.storage_class.clone()),
            resources: Some(VolumeResourceRequirements {
                requests: Some(BTreeMap::from([(
                    "storage".into(),
                    Quantity(runner.storage_size.clone()),
                )])),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    volume.metadata.name = Some(name.clone());
    volume.metadata.namespace = Some(context.namespace.into());
    volume.metadata.labels = Some(BTreeMap::from([(
        CLAUDE_ACCOUNT_LABEL.into(),
        key.to_owned(),
    )]));
    match api.create(&PostParams::default(), &volume).await {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(error)) if error.code == 409 => {
            let existing = api
                .get_opt(&name)
                .await
                .map_err(|_| unavailable())?
                .ok_or_else(unavailable)?;
            let labelled = existing
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(CLAUDE_ACCOUNT_LABEL))
                .is_some_and(|value| value == key);
            let deleting = existing.metadata.deletion_timestamp.is_some();
            if labelled && !deleting {
                Ok(())
            } else {
                Err(unavailable())
            }
        }
        Err(_) => Err(unavailable()),
    }
}

/// The sign-in runner: the agent image's sign-in program, no agent key, no
/// profile, no AWS role, no ServiceAccount token. Terminal flow mounts the
/// legacy Claude PVC; unified browser flow mounts only an ephemeral emptyDir.
fn signin_spec(
    context: &Context<'_>,
    runner: &ClaudeRunner,
    key: &str,
    provider: &str,
    digest: &str,
    flow: Flow,
    nonce: &str,
) -> Result<Pod, Value> {
    let image = context
        .defaults
        .get("image")
        .and_then(Value::as_str)
        .ok_or_else(unavailable)?;
    let options = context.defaults.get("pod_options");
    let placement = |field: &str| options.and_then(|o| o.get(field)).cloned();
    let env = |name: &str, value: &str| EnvVar {
        name: name.into(),
        value: Some(value.into()),
        ..Default::default()
    };
    let quantities = |cpu: &str, memory: &str, scratch: &str| {
        Some(BTreeMap::from([
            ("cpu".to_string(), Quantity(cpu.into())),
            ("memory".to_string(), Quantity(memory.into())),
            ("ephemeral-storage".to_string(), Quantity(scratch.into())),
        ]))
    };
    let mut pod = Pod {
        spec: Some(PodSpec {
            containers: vec![Container {
                name: "signin".into(),
                image: Some(image.into()),
                command: Some(vec![SIGNIN_COMMAND.into(), "serve".into()]),
                env: Some(match flow {
                    Flow::Terminal => vec![
                        env("CLAUDE_CONFIG_DIR", CLAUDE_ACCOUNT_PATH),
                        env("BUZZ_CLAUDE_SIGNIN_TOKEN_SHA256", digest),
                        env("BUZZ_CLAUDE_SIGNIN_PORT", &SIGNIN_PORT.to_string()),
                    ],
                    // Volume-less unified sign-in across Claude, Codex, and
                    // Gemini. The nonce is not secret: the control token also
                    // needs the manager's control key.
                    Flow::Browser => vec![
                        env(FLOW_ENV, "browser"),
                        env(MODE_ENV, "setup_token"),
                        env(PROVIDER_ENV, provider),
                        env("BUZZ_CLAUDE_SIGNIN_CONTROL_SHA256", digest),
                        env("BUZZ_CLAUDE_SIGNIN_CONTROL_PORT", &CONTROL_PORT.to_string()),
                        env(NONCE_ENV, nonce),
                        env(STAGING_ENV, STAGING_PATH),
                    ],
                }),
                ports: Some(vec![match flow {
                    Flow::Terminal => ContainerPort {
                        container_port: SIGNIN_PORT,
                        name: Some("terminal".into()),
                        protocol: Some("TCP".into()),
                        ..Default::default()
                    },
                    Flow::Browser => ContainerPort {
                        container_port: i32::from(CONTROL_PORT),
                        name: Some("control".into()),
                        protocol: Some("TCP".into()),
                        ..Default::default()
                    },
                }]),
                resources: Some(ResourceRequirements {
                    requests: quantities("100m", "256Mi", "64Mi"),
                    limits: quantities("1", "1Gi", "256Mi"),
                    ..Default::default()
                }),
                volume_mounts: Some(match flow {
                    Flow::Terminal => vec![VolumeMount {
                        name: "claude-account".into(),
                        mount_path: CLAUDE_ACCOUNT_PATH.into(),
                        ..Default::default()
                    }],
                    Flow::Browser => vec![VolumeMount {
                        name: "staging".into(),
                        mount_path: STAGING_PATH.into(),
                        ..Default::default()
                    }],
                }),
                security_context: Some(SecurityContext {
                    allow_privilege_escalation: Some(false),
                    capabilities: Some(Capabilities {
                        drop: Some(vec!["ALL".into()]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                termination_message_policy: Some("File".into()),
                ..Default::default()
            }],
            active_deadline_seconds: Some(SIGNIN_SECONDS),
            // Cancel deletes the Pod: the browser runner stops at SIGTERM
            // without touching any persistent state, so a short grace is enough.
            termination_grace_period_seconds: (flow == Flow::Browser).then_some(5),
            automount_service_account_token: Some(false),
            service_account_name: Some(runner.signin_service_account.clone()),
            restart_policy: Some("Never".into()),
            node_selector: placement("node_selector")
                .and_then(|value| serde_json::from_value(value).ok()),
            tolerations: placement("tolerations")
                .and_then(|value| serde_json::from_value(value).ok()),
            priority_class_name: placement("priority_class_name")
                .and_then(|value| value.as_str().map(str::to_owned)),
            security_context: Some(PodSecurityContext {
                run_as_non_root: Some(true),
                run_as_user: Some(10001),
                run_as_group: Some(10001),
                fs_group: Some(10001),
                seccomp_profile: Some(SeccompProfile {
                    type_: "RuntimeDefault".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            volumes: Some(match flow {
                Flow::Terminal => vec![Volume {
                    name: "claude-account".into(),
                    persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                        claim_name: claim(key),
                        read_only: Some(false),
                    }),
                    ..Default::default()
                }],
                // Volume-less: scratch emptyDir only, zero PVCs.
                Flow::Browser => vec![Volume {
                    name: "staging".into(),
                    empty_dir: Some(EmptyDirVolumeSource {
                        size_limit: Some(Quantity("64Mi".into())),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    pod.metadata.name = Some(signin_pod(key));
    pod.metadata.namespace = Some(context.namespace.into());
    pod.metadata.labels = Some(BTreeMap::from([
        (CLAUDE_ACCOUNT_LABEL.into(), key.to_owned()),
        (SIGNIN_LABEL.into(), "v1".into()),
    ]));
    Ok(pod)
}

/// The sign-in runner's fixed-shape result. Nothing else is read. Only a
/// browser-flow runner reports `email`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Outcome {
    logged_in: bool,
    auth_method: Option<String>,
    subscription_type: Option<String>,
    #[serde(default)]
    email: Option<String>,
    /// A browser-flow check that produced no status. It says nothing about
    /// the login, so the account keeps its status.
    #[serde(default)]
    inconclusive: bool,
}

/// Whether `outcome` is a Claude subscription login. API keys never pass.
fn subscribed(outcome: &Outcome) -> bool {
    outcome.logged_in && outcome.auth_method.as_deref() == Some("claude.ai")
}

/// A display-safe subscription type, if any.
fn plan(outcome: &Outcome) -> Option<String> {
    outcome
        .subscription_type
        .as_deref()
        .filter(|plan| {
            !plan.is_empty()
                && plan.len() <= 32
                && plan
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        .map(str::to_owned)
}

/// A browser-flow runner's control token, derived again from its Pod.
/// `None` for a terminal-flow runner.
fn browser_token(context: &Context<'_>, pod: &Pod) -> Option<String> {
    let env = pod.spec.as_ref()?.containers.first()?.env.as_ref()?;
    let value = |name: &str| {
        env.iter()
            .find(|var| var.name == name)
            .and_then(|var| var.value.as_deref())
    };
    if value(FLOW_ENV) != Some("browser") {
        return None;
    }
    let nonce = value(NONCE_ENV).filter(|nonce| !nonce.is_empty())?;
    Some(control_token(
        context.control,
        pod.metadata.name.as_deref()?,
        nonce,
    ))
}

/// A running Pod's control address.
fn control_address(pod: &Pod) -> Option<SocketAddr> {
    let ip: IpAddr = pod.status.as_ref()?.pod_ip.as_deref()?.parse().ok()?;
    Some(SocketAddr::new(ip, CONTROL_PORT))
}

/// A sign-in runner's attempt ID: its Pod UID. It is not secret; it lets a
/// code or a cancel name the runner it was meant for.
fn attempt_of(pod: &Pod) -> Option<String> {
    pod.metadata.uid.clone().filter(|uid| is_attempt(uid))
}

/// A browser-flow reply from the runner's progress. A waiting state
/// without a safe URL (or for Codex, without a valid `user_code`) is reported
/// as still starting.
#[cfg(test)]
pub(crate) fn progress_reply(account: &str, attempt: &str, progress: Progress) -> Value {
    progress_reply_for(Provider::Claude.as_str(), account, attempt, progress)
}

pub(crate) fn progress_reply_for(
    provider: &str,
    account: &str,
    attempt: &str,
    progress: Progress,
) -> Value {
    let url = progress
        .url
        .as_deref()
        .and_then(|url| authorize_url_for(provider, url));
    let is_device_flow = matches!(
        Provider::parse(provider),
        Some(Provider::Codex | Provider::Grok)
    );
    let user_code = is_device_flow
        .then(|| {
            progress
                .user_code
                .as_deref()
                .filter(|code| is_user_code(code))
                .map(str::to_owned)
        })
        .flatten();
    let state = match (is_device_flow, &progress.state, &url, &user_code) {
        (true, SigninState::WaitingForBrowser, Some(_), Some(_)) => SigninState::WaitingForBrowser,
        (true, SigninState::Verifying | SigninState::ReadyToClaim, _, _) => SigninState::Verifying,
        (true, _, _, _) => SigninState::Starting,
        (false, SigninState::WaitingForBrowser, Some(_), _) => SigninState::WaitingForBrowser,
        (false, SigninState::WaitingForCode, Some(_), _) => SigninState::WaitingForCode,
        (false, SigninState::Verifying | SigninState::ReadyToClaim, _, _) => SigninState::Verifying,
        _ => SigninState::Starting,
    };
    let mut reply = json!({"ok": true, "account": account, "attempt": attempt, "state": state,
        "needs_code": !is_device_flow && state == SigninState::WaitingForCode && progress.needs_code});
    if let (Some(url), true) = (url, state.is_waiting_for_user()) {
        reply["url"] = url.into();
    }
    if let (Some(user_code), SigninState::WaitingForBrowser) = (user_code, state) {
        reply["user_code"] = user_code.into();
    }
    reply
}

fn browser_starting(account: &str, attempt: &str) -> Value {
    json!({"ok": true, "account": account, "attempt": attempt, "state": SigninState::Starting,
        "needs_code": false})
}

/// Termination JSON written by the unified volume-less runner (never holds
/// credentials).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnifiedTermination {
    #[serde(default)]
    claimed: bool,
    #[serde(default)]
    failed: bool,
    #[allow(dead_code)]
    provider: String,
    #[allow(dead_code)]
    #[serde(default)]
    reason: Option<String>,
}

/// One-shot claim of a verified credential from a running unified runner,
/// followed by validating, persisting to K8s Secrets, cleaning up any legacy
/// Claude PVC, and deleting the runner Pod.
async fn claim_and_persist(
    context: &Context<'_>,
    account: &str,
    key: &str,
    provider: &str,
    attempt: &str,
    address: SocketAddr,
    token: &str,
) -> Result<Value, Value> {
    let claimed = match context.link.claim_result(address, token).await {
        Ok(claimed) => claimed,
        Err(LinkError::NotWaiting) => {
            // Either already claimed concurrently or cancelled; report current store state.
            let (_, _, store) = account_key(context, account, true).await?;
            let state = if store
                .get(account)
                .is_some_and(|stored| stored.status == Status::Ready)
            {
                SigninState::Ready
            } else {
                SigninState::Verifying
            };
            return Ok(
                json!({"ok": true, "account": account, "attempt": attempt, "state": state,
                "needs_code": false}),
            );
        }
        Err(LinkError::Unavailable | LinkError::Unsupported) => {
            return Ok(json!({"ok": true, "account": account, "attempt": attempt,
                "state": SigninState::Verifying, "needs_code": false}));
        }
    };
    let persisted = match (Provider::parse(provider), &claimed) {
        (Some(Provider::Claude), ClaimedCredential::Claude { token, email }) => {
            if !is_subscription_token(Provider::Claude.as_str(), token) {
                false
            } else {
                let expires_at = nostr::Timestamp::now()
                    .as_secs()
                    .saturating_add(CLAUDE_SETUP_TOKEN_TTL_SECS);
                let saved = save_claude_token(
                    context,
                    account,
                    AccountToken::new(token.clone()),
                    expires_at,
                    email.as_deref(),
                )
                .await?;
                if saved {
                    // Clean Renew migration for legacy volume-backed Claude accounts.
                    delete_legacy_claim(&context.client, context.namespace, key).await;
                }
                saved
            }
        }
        (Some(Provider::Codex), ClaimedCredential::Codex { tokens, email }) => {
            let broker = context
                .codex_broker
                .ok_or_else(|| failed(RefusalCode::WorkAccountCodexDisabled))?;
            if tokens.validate().is_err() {
                false
            } else {
                let grant = broker
                    .enroll(context.namespace, account, tokens.clone())
                    .await
                    .map_err(|_| unavailable())?;
                match save_codex_grant(context, account, grant, email.as_deref()).await {
                    Ok(true) => true,
                    Ok(false) => {
                        let _ = broker.revoke(context.namespace, account).await;
                        false
                    }
                    Err(error) => {
                        let _ = broker.revoke(context.namespace, account).await;
                        return Err(error);
                    }
                }
            }
        }
        (Some(Provider::Gemini), ClaimedCredential::Gemini { login, email }) => {
            let login = GeminiLogin::new(login.clone());
            if !login.allowed() {
                false
            } else {
                save_gemini_login(context, account, login, email.as_deref()).await?
            }
        }
        (Some(Provider::Grok), ClaimedCredential::Grok { login, email }) => {
            let login = GrokLogin::new(login.clone());
            if !login.allowed() {
                false
            } else {
                save_grok_login(context, account, login, email.as_deref()).await?
            }
        }
        _ => false,
    };
    if persisted {
        crate::marks::clear_needs_signin(
            &context.client,
            context.namespace,
            context.owner,
            account,
        )
        .await;
    }
    let pods: Api<Pod> = Api::namespaced(context.client.clone(), context.namespace);
    let remove = DeleteParams {
        preconditions: Some(Preconditions {
            uid: Some(attempt.to_owned()),
            resource_version: None,
        }),
        ..DeleteParams::default()
    };
    match pods.delete(&signin_pod(key), &remove).await {
        Ok(_) => {}
        Err(kube::Error::Api(error)) if error.code == 404 || error.code == 409 => {}
        Err(_) => {}
    }
    let state = if persisted {
        SigninState::Ready
    } else {
        SigninState::Failed
    };
    Ok(
        json!({"ok": true, "account": account, "attempt": attempt, "state": state,
        "needs_code": false}),
    )
}

async fn delete_legacy_claim(client: &kube::Client, namespace: &str, key: &str) {
    let claims: Api<PersistentVolumeClaim> = Api::namespaced(client.clone(), namespace);
    match claims.delete(&claim(key), &DeleteParams::default()).await {
        Ok(_) => {}
        Err(kube::Error::Api(error)) if error.code == 404 => {}
        Err(_) => {
            tracing::warn!(claim = %claim(key), "could not delete legacy Claude PVC after setup-token sign-in");
        }
    }
}

/// Update `account` in the owner's store. Returns `Ok(false)` when the account
/// was concurrently revoked (no write performed).
async fn update_account(
    context: &Context<'_>,
    account: &str,
    email: Option<&str>,
    mut apply: impl FnMut(&mut crate::work_accounts::Stored),
) -> Result<bool, Value> {
    for _ in 0..3 {
        let store = Store::load(context.client.clone(), context.namespace, context.owner).await?;
        let mut accounts = store.accounts.clone();
        let Some(entry) = accounts.iter_mut().find(|a| a.id == account) else {
            return Err(failed(RefusalCode::InvalidWorkAccounts));
        };
        if entry.status == Status::Revoked {
            return Ok(false);
        }
        apply(entry);
        if let Some(alias) = email.filter(|email| {
            entry.status == Status::Ready
                && entry.alias == default_alias(&entry.provider)
                && is_alias(email)
        }) {
            entry.alias = alias.to_owned();
        }
        match Store::write_with_policy(
            context.client.clone(),
            context.namespace,
            context.owner,
            &store.revision,
            accounts,
            store.pool.clone(),
            store.model_policy.clone(),
        )
        .await
        {
            Ok(_) => return Ok(true),
            Err(error)
                if ManagerError::reply_code(&error) == Some(RefusalCode::WorkAccountsConflict) =>
            {
                continue
            }
            Err(error) => return Err(error),
        }
    }
    Err(unavailable())
}

async fn save_claude_token(
    context: &Context<'_>,
    account: &str,
    token: AccountToken,
    expires_at: u64,
    email: Option<&str>,
) -> Result<bool, Value> {
    update_account(context, account, email, |entry| {
        entry.status = Status::Ready;
        entry.token = Some(token.clone());
        entry.token_expires_at = Some(expires_at);
    })
    .await
}

async fn save_codex_grant(
    context: &Context<'_>,
    account: &str,
    grant: CodexBrokerGrant,
    email: Option<&str>,
) -> Result<bool, Value> {
    update_account(context, account, email, |entry| {
        entry.status = Status::Ready;
        entry.codex_worker = None;
        entry.token = None;
        entry.codex_grant = Some(grant.clone());
    })
    .await
}

async fn save_gemini_login(
    context: &Context<'_>,
    account: &str,
    login: GeminiLogin,
    email: Option<&str>,
) -> Result<bool, Value> {
    update_account(context, account, email, |entry| {
        entry.status = Status::Ready;
        entry.org = Some("voltage.cloud".into());
        entry.gemini_login = Some(login.clone());
    })
    .await
}

async fn save_grok_login(
    context: &Context<'_>,
    account: &str,
    login: GrokLogin,
    email: Option<&str>,
) -> Result<bool, Value> {
    update_account(context, account, email, |entry| {
        entry.status = Status::Ready;
        entry.grok_login = Some(login.clone());
    })
    .await
}

/// The sign-in runner's state. A finished runner's result updates the
/// account, and the runner is then removed.
///
/// A terminal-flow runner's result decides the account: a Claude
/// subscription login makes it ready, anything else makes it need sign-in.
///
/// A browser-flow runner reports `starting`, `waiting_for_browser`,
/// `waiting_for_code`, or `verifying` while it runs, with its `attempt`.
/// When a unified runner reaches `ready_to_claim`, the manager claims its
/// one-shot credential over `POST /result`, saves it to Kubernetes Secrets,
/// and deletes the Pod. A login that fails validation is `failed`; a runner
/// that ended without a result is `expired`. Neither changes the account.
/// Without a runner the account's own state is reported: `ready` or
/// `needs_signin`.
pub(crate) async fn status(context: &Context<'_>, account: &str) -> Result<Value, Value> {
    let (key, provider, store) = account_key(context, account, true).await?;
    let pods: Api<Pod> = Api::namespaced(context.client.clone(), context.namespace);
    let name = signin_pod(&key);
    let stored_ready = |store: &Store| {
        store
            .get(account)
            .is_some_and(|stored| stored.status == Status::Ready)
    };
    let Some(pod) = pods.get_opt(&name).await.map_err(|_| unavailable())? else {
        let state = if stored_ready(&store) {
            SigninState::Ready
        } else {
            SigninState::NeedsSignIn
        };
        return Ok(json!({"ok": true, "account": account, "state": state}));
    };
    let browser = browser_token(context, &pod);
    let attempt = attempt_of(&pod).ok_or_else(unavailable)?;
    let status = pod.status.as_ref();
    let phase = status.and_then(|s| s.phase.as_deref()).unwrap_or("Pending");
    match (phase, &browser) {
        ("Running", Some(token)) => {
            let Some(address) = control_address(&pod) else {
                return Ok(browser_starting(account, &attempt));
            };
            // An unreachable runner is still starting, or finishing.
            return match context.link.status(address, token).await {
                Ok(progress) if progress.state == SigninState::ReadyToClaim => {
                    claim_and_persist(context, account, &key, &provider, &attempt, address, token)
                        .await
                }
                Ok(progress) => Ok(progress_reply_for(&provider, account, &attempt, progress)),
                Err(error) => {
                    // A runner that stays unreachable ends as expired; this
                    // names the usual cause (no route to its control port).
                    tracing::warn!(?error, pod = %name, port = CONTROL_PORT,
                        "a running browser sign-in runner did not answer on its control port");
                    Ok(browser_starting(account, &attempt))
                }
            };
        }
        ("Succeeded" | "Failed", _) => {}
        (_, Some(_)) => return Ok(browser_starting(account, &attempt)),
        ("Running", None) => {
            let address = status.and_then(|s| s.pod_ip.clone());
            return Ok(match address {
                Some(address) => json!({
                    "ok": true,
                    "account": account,
                    "state": SigninState::Waiting,
                    "address": address,
                    "port": SIGNIN_PORT
                }),
                None => json!({"ok": true, "account": account, "state": SigninState::Starting}),
            });
        }
        _ => return Ok(json!({"ok": true, "account": account, "state": SigninState::Starting})),
    }
    let message = status
        .and_then(|s| s.container_statuses.as_ref())
        .and_then(|containers| containers.first())
        .and_then(|container| container.state.as_ref())
        .and_then(|state| state.terminated.as_ref())
        .and_then(|terminated| terminated.message.clone())
        .unwrap_or_default();
    let unified: Option<UnifiedTermination> = (browser.is_some()
        && message.len() <= MAX_RESULT_BYTES)
        .then(|| serde_json::from_str(message.trim()).ok())
        .flatten();
    let outcome: Option<Outcome> = (unified.is_none() && message.len() <= MAX_RESULT_BYTES)
        .then(|| serde_json::from_str(message.trim()).ok())
        .flatten();
    // Another read may have finished this runner, and a new one started:
    // then that read recorded the result, and this one reports the account.
    let current = pods.get_opt(&name).await.map_err(|_| unavailable())?;
    if current.as_ref().and_then(attempt_of).as_deref() != Some(attempt.as_str()) {
        let (_, _, store) = account_key(context, account, true).await?;
        let state = if stored_ready(&store) {
            SigninState::Ready
        } else {
            SigninState::NeedsSignIn
        };
        return Ok(json!({"ok": true, "account": account, "state": state}));
    }
    // A runner that ended without a result (abandoned, stopped by its
    // deadline, or a refused token) changes nothing: the login on the
    // volume, if any, still decides. Only a completed check sets the status.
    let verified = outcome
        .as_ref()
        .filter(|outcome| !outcome.inconclusive && subscribed(outcome));
    match (&outcome, browser.is_some()) {
        (Some(outcome), false) => {
            mark(context, account, subscribed(outcome), None).await?;
        }
        (Some(outcome), true) if verified.is_some() => {
            mark(context, account, true, outcome.email.as_deref()).await?;
        }
        _ => {}
    }
    let remove = DeleteParams {
        preconditions: Some(Preconditions {
            uid: Some(attempt.clone()),
            resource_version: None,
        }),
        ..DeleteParams::default()
    };
    match pods.delete(&name, &remove).await {
        Ok(_) => {}
        // Gone, or already replaced: someone else finished this runner.
        Err(kube::Error::Api(error)) if error.code == 404 || error.code == 409 => {}
        Err(_) => return Err(unavailable()),
    }
    let state = match (browser.is_some(), &unified, &outcome) {
        (true, Some(term), _) if term.claimed && stored_ready(&store) => SigninState::Ready,
        (true, Some(term), _) if term.failed || term.claimed => SigninState::Failed,
        (true, Some(_), _) => SigninState::Expired,
        (false, _, Some(outcome)) if subscribed(outcome) => SigninState::Ready,
        (false, _, Some(_)) => SigninState::NeedsSignIn,
        (false, _, None) if stored_ready(&store) => SigninState::Ready,
        (false, _, None) => SigninState::NeedsSignIn,
        (true, None, Some(_)) if verified.is_some() => SigninState::Ready,
        (true, None, Some(_)) => SigninState::Failed,
        (true, None, None) => SigninState::Expired,
    };
    let mut reply = json!({"ok": true, "account": account, "state": state});
    if browser.is_some() {
        reply["attempt"] = attempt.into();
        reply["needs_code"] = false.into();
    }
    let ready_outcome = match browser {
        Some(_) => verified,
        None => outcome.as_ref().filter(|outcome| subscribed(outcome)),
    };
    if let Some(plan) = ready_outcome.and_then(plan) {
        reply["subscription_type"] = plan.into();
    }
    Ok(reply)
}

/// Write one authorization code to the browser-flow runner `attempt`
/// names. A code meant for an earlier runner is refused, so it never uses
/// up a replacement's single code. The code is passed on once and never
/// logged or stored.
pub(crate) async fn code(
    context: &Context<'_>,
    account: &str,
    attempt: &str,
    code: &str,
) -> Result<Value, Value> {
    if !is_attempt(attempt) {
        return Err(failed(RefusalCode::InvalidWorkAccounts));
    }
    let (key, provider, _) = account_key(context, account, true).await?;
    if !is_signin_code_for(&provider, code) {
        return Err(failed(RefusalCode::InvalidWorkAccounts));
    }
    let pods: Api<Pod> = Api::namespaced(context.client.clone(), context.namespace);
    let Some(pod) = pods
        .get_opt(&signin_pod(&key))
        .await
        .map_err(|_| unavailable())?
    else {
        return Err(failed(RefusalCode::WorkAccountSigninClosed));
    };
    let phase = pod.status.as_ref().and_then(|s| s.phase.as_deref());
    if attempt_of(&pod).as_deref() != Some(attempt)
        || pod.metadata.deletion_timestamp.is_some()
        || phase != Some("Running")
    {
        return Err(failed(RefusalCode::WorkAccountSigninClosed));
    }
    let (Some(token), Some(address)) = (browser_token(context, &pod), control_address(&pod)) else {
        return Err(failed(RefusalCode::WorkAccountSigninNoCode));
    };
    match context.link.code(address, &token, code).await {
        Ok(progress) => Ok(progress_reply_for(&provider, account, attempt, progress)),
        Err(LinkError::NotWaiting) => Err(failed(RefusalCode::WorkAccountSigninNoCode)),
        Err(LinkError::Unavailable | LinkError::Unsupported) => Err(unavailable()),
    }
}

/// Set the account's status from a sign-in result. A revoked account stays
/// revoked; a conflicting edit is retried against the new revision. A ready
/// account still named after its provider takes the reported email as its
/// name, in the same write.
async fn mark(
    context: &Context<'_>,
    account: &str,
    ready: bool,
    email: Option<&str>,
) -> Result<(), Value> {
    for _ in 0..3 {
        let store = Store::load(context.client.clone(), context.namespace, context.owner).await?;
        let mut accounts = store.accounts.clone();
        let Some(entry) = accounts.iter_mut().find(|a| a.id == account) else {
            return Err(failed(RefusalCode::InvalidWorkAccounts));
        };
        let status = if ready {
            Status::Ready
        } else {
            Status::Pending
        };
        let alias = email
            .filter(|email| {
                ready && entry.alias == default_alias(&entry.provider) && is_alias(email)
            })
            .map(str::to_owned);
        if entry.status == Status::Revoked || (entry.status == status && alias.is_none()) {
            return Ok(());
        }
        entry.status = status;
        if let Some(alias) = alias {
            entry.alias = alias;
        }
        match Store::write_with_policy(
            context.client.clone(),
            context.namespace,
            context.owner,
            &store.revision,
            accounts,
            store.pool.clone(),
            store.model_policy.clone(),
        )
        .await
        {
            Ok(_) => return Ok(()),
            Err(error)
                if ManagerError::reply_code(&error) == Some(RefusalCode::WorkAccountsConflict) =>
            {
                continue
            }
            Err(error) => return Err(error),
        }
    }
    Err(unavailable())
}

/// Close an open sign-in runner without changing the account. With
/// `attempt`, only that runner: a cancel meant for an earlier runner leaves
/// its replacement open. Without one (the terminal flow), only a terminal
/// runner closes; a browser sign-in names its attempt, which a status read
/// or a refused start reports.
///
/// A browser runner is never deleted once its login may have reached the
/// account volume or been claimed. A finished runner is finalized as
/// [`status`] does, and its reply returned. A running one is asked to cancel
/// on its control port first: only a runner that confirms is deleted; one
/// that already promoted/claimed keeps running, and its status is returned.
/// An unreachable running runner is not deleted.
pub(crate) async fn cancel(
    context: &Context<'_>,
    account: &str,
    attempt: Option<&str>,
) -> Result<Value, Value> {
    if attempt.is_some_and(|attempt| !is_attempt(attempt)) {
        return Err(failed(RefusalCode::InvalidWorkAccounts));
    }
    let (key, _, _) = account_key(context, account, true).await?;
    let pods: Api<Pod> = Api::namespaced(context.client.clone(), context.namespace);
    let attempt = match attempt {
        Some(attempt) => attempt.to_owned(),
        None => {
            let Some(pod) = pods
                .get_opt(&signin_pod(&key))
                .await
                .map_err(|_| unavailable())?
            else {
                return Ok(
                    json!({"ok": true, "account": account, "state": SigninState::Cancelled}),
                );
            };
            if browser_token(context, &pod).is_some() {
                return Err(failed(RefusalCode::WorkAccountSigninBrowser));
            }
            attempt_of(&pod).ok_or_else(unavailable)?
        }
    };
    let named = pods
        .get_opt(&signin_pod(&key))
        .await
        .map_err(|_| unavailable())?
        .filter(|pod| attempt_of(pod).as_deref() == Some(attempt.as_str()));
    // The named attempt is gone: a status read already finished it (and
    // recorded any saved login), or a cancel already removed it. Report the
    // account as stored, never a bare "cancelled" that could hide a save.
    let Some(pod) = named else {
        let (_, _, store) = account_key(context, account, true).await?;
        let ready = store
            .get(account)
            .is_some_and(|stored| stored.status == Status::Ready);
        let state = if ready {
            SigninState::Ready
        } else {
            SigninState::NeedsSignIn
        };
        return Ok(json!({"ok": true, "account": account, "state": state}));
    };
    {
        if let Some(token) = browser_token(context, &pod) {
            match pod.status.as_ref().and_then(|s| s.phase.as_deref()) {
                Some("Succeeded" | "Failed") => return status(context, account).await,
                // Running without an address has no login yet.
                Some("Running") => {
                    if let Some(address) = control_address(&pod) {
                        match context.link.cancel(address, &token).await {
                            Ok(_) => {}
                            Err(LinkError::NotWaiting) => return status(context, account).await,
                            // A runner from the previous image has no
                            // /cancel: it is deleted, as it was then.
                            Err(LinkError::Unsupported) => {}
                            Err(LinkError::Unavailable) => return Err(unavailable()),
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let remove = DeleteParams {
        preconditions: Some(Preconditions {
            uid: Some(attempt),
            resource_version: None,
        }),
        ..DeleteParams::default()
    };
    match pods.delete(&signin_pod(&key), &remove).await {
        Ok(_) => {}
        // Already gone, or a different runner than the one named.
        Err(kube::Error::Api(error)) if error.code == 404 || error.code == 409 => {}
        Err(_) => return Err(unavailable()),
    }
    Ok(json!({"ok": true, "account": account, "state": SigninState::Cancelled}))
}

/// Best-effort deletion of any open sign-in Pod for `key` (for example on
/// `Discard` of a pending account or `Revoke` of a Codex/Gemini account).
pub(crate) async fn delete_signin_pod_if_any(client: &kube::Client, namespace: &str, key: &str) {
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let _ = pods
        .delete(&signin_pod(key), &DeleteParams::default())
        .await;
}

/// After a Claude account is revoked: delete its volume, which destroys the
/// login, and every session that holds it ([`crate::routing::revoked_sessions`]). A Pod the Sandbox controller
/// recreates cannot mount a deleted claim, so nothing makes another model
/// request on the account. Failures are reported so the owner can retry the
/// revoke, which repeats this cleanup.
pub(crate) async fn revoked(
    client: &kube::Client,
    namespace: &str,
    key: &str,
) -> Result<(), Value> {
    let claims: Api<PersistentVolumeClaim> = Api::namespaced(client.clone(), namespace);
    match claims.delete(&claim(key), &DeleteParams::default()).await {
        Ok(_) => {}
        Err(kube::Error::Api(error)) if error.code == 404 => {}
        Err(_) => return Err(unavailable()),
    }
    // Every work runner's Sandbox and Pod and every sign-in Pod carries the
    // account label; each is deleted by its own UID, so a same-name session
    // of another account or the developer profile is never touched. A work
    // runner's uncheckpointed work ends with the revoke.
    crate::routing::revoked_sessions(client, namespace, CLAUDE_ACCOUNT_LABEL, key)
        .await
        .map_err(|()| unavailable())
}

/// Mark each revoked account in an account listing whose cleanup is not
/// finished, so Setup keeps **Finish revoking**: a Claude account whose
/// volume still exists, a Codex account whose broker Secret still exists, and
/// a routed account with a Sandbox or Pod that still carries its label (a
/// revoke that timed out, or a manager that restarted mid-cleanup). A failed
/// read marks every revoked account: a retry is harmless.
pub(crate) async fn mark_cleanup(client: &kube::Client, namespace: &str, reply: &mut Value) {
    let Some(accounts) = reply.get_mut("accounts").and_then(Value::as_array_mut) else {
        return;
    };
    let label = |provider: &Value| {
        provider
            .as_str()
            .and_then(Provider::parse)
            .map(Provider::account_label)
    };
    let revoked = |account: &Value| {
        account["status"] == json!(Status::Revoked) && label(&account["provider"]).is_some()
    };
    if !accounts.iter().any(revoked) {
        return;
    }
    // (label, key) of every object that still carries an account label.
    let mut held = std::collections::BTreeSet::new();
    let mut complete = true;
    let claims: Api<PersistentVolumeClaim> = Api::namespaced(client.clone(), namespace);
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let secrets: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let sandboxes: Api<kube::core::DynamicObject> = Api::namespaced_with(
        client.clone(),
        namespace,
        &buzz_backend_kubernetes::lifecycle::sandbox_resource(),
    );
    for name in crate::routing::Provider::ALL
        .into_iter()
        .map(crate::routing::Provider::account_label)
    {
        let selector = ListParams::default().labels(name);
        let labels: Option<Vec<Option<BTreeMap<String, String>>>> = async {
            let mut labels: Vec<_> = sandboxes
                .list(&selector)
                .await
                .ok()?
                .items
                .into_iter()
                .map(|item| item.metadata.labels)
                .collect();
            labels.extend(
                pods.list(&selector)
                    .await
                    .ok()?
                    .items
                    .into_iter()
                    .map(|item| item.metadata.labels),
            );
            if name == CLAUDE_ACCOUNT_LABEL {
                labels.extend(
                    claims
                        .list(&selector)
                        .await
                        .ok()?
                        .items
                        .into_iter()
                        .map(|item| item.metadata.labels),
                );
            }
            Some(labels)
        }
        .await;
        match labels {
            Some(labels) => held.extend(
                labels
                    .into_iter()
                    .flatten()
                    .filter_map(|labels| labels.get(name).map(|key| (name, key.clone()))),
            ),
            None => complete = false,
        }
    }
    let broker_selector = ListParams::default().labels(codex_broker_k8s::BROKER_SECRET_LABEL);
    match secrets.list(&broker_selector).await {
        Ok(list) => {
            for secret in list.items {
                if let Some(key) = secret
                    .metadata
                    .name
                    .as_deref()
                    .and_then(|n| n.strip_prefix("buzz-codex-broker-"))
                {
                    held.insert((buzz_backend_kubernetes::CODEX_ACCOUNT_LABEL, key.to_owned()));
                }
            }
        }
        Err(_) => complete = false,
    }
    for account in accounts.iter_mut().filter(|account| revoked(account)) {
        let Some(name) = label(&account["provider"]) else {
            continue;
        };
        let pending = match account["id"].as_str().and_then(crate::routing::claude_key) {
            Some(key) => !complete || held.contains(&(name, key.to_owned())),
            None => false,
        };
        if pending {
            account["cleanup_pending"] = true.into();
        }
    }
}

#[cfg(test)]
#[path = "claude_signin_tests.rs"]
mod tests;
