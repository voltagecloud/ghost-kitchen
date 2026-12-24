//! Kind 24210 "Sandbox session control": the request and reply events a
//! remote-agent provider and its session manager exchange through a Buzz
//! relay (`docs/remote-agents.md` §Relay transport).
//!
//! Confidentiality is structural. `content` is always NIP-44 v2 ciphertext:
//! the builders take typed envelopes and never content, and the openers
//! refuse anything that does not decrypt, plain JSON included. The only
//! clear-text tags are `p`, `e` (replies), `auth` (requests) and
//! `expiration`; the operation, request id, namespace and every payload
//! field stay inside the ciphertext.
//!
//! Decrypted plaintext is zeroized after parsing. The parsed
//! [`serde_json::Value`] payload is not, and its `Debug` output is redacted.

#![deny(unsafe_code)]
#![warn(missing_docs)]

pub mod agent_settings;
pub mod swarm;
pub mod work_accounts;

use std::fmt;

use buzz_core::kind::KIND_SANDBOX_SESSION_CONTROL;
use nostr::nips::nip44;
use nostr::{Event, EventBuilder, EventId, Keys, Kind, PublicKey, Tag, Timestamp};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

pub use agent_settings::{AgentConfigRequest, AgentConfigResponse};
pub use work_accounts::WorkAccountAction;

/// The event kind, as the `u16` that `nostr` uses.
pub const KIND: u16 = KIND_SANDBOX_SESSION_CONTROL as u16;
const _: () = assert!(KIND as u32 == KIND_SANDBOX_SESSION_CONTROL);

/// The only envelope version this crate reads and writes.
pub const VERSION: u32 = 1;
/// Largest accepted distance between an event's `created_at` and now.
pub const MAX_CREATED_AT_SKEW_SECS: u64 = 60;
/// Lifetime written into every event's NIP-40 `expiration` tag.
pub const EXPIRATION_SECS: u64 = 120;
/// Largest envelope plaintext: the NIP-44 v2 limit.
pub const MAX_PLAINTEXT_BYTES: usize = 65_535;
/// Longest accepted `request_id`.
pub const MAX_REQUEST_ID_BYTES: usize = 128;

/// A session operation. `info`, `deploy` and `stop` carry provider protocol
/// requests; recovery is a `deploy` with `provider_config.sandbox.recovery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    /// Describe the provider.
    Info,
    /// Start, resume or recover a Sandbox session.
    Deploy,
    /// End a Sandbox session.
    Stop,
    /// Store a developer's agent profile. Signed by the owner key itself.
    Enroll,
    /// Describe the developer's stored profile, naming no value. Signed by
    /// the owner key itself.
    Profile,
    /// Start an already registered agent for an owner-signed channel mention.
    Start,
    /// Admit one shared task. Signed by the addressed agent; never authorizes
    /// provider lifecycle operations or exposes registered launch credentials.
    Admit,
    /// Read or conditionally edit an existing registration as its direct owner.
    AgentConfig,
    /// List, connect, revoke, or assign work accounts as the direct owner.
    WorkAccounts,
    /// Bind a controller-signed scoped job grant and private journal PVC to one
    /// bound thread launch. Signed by the developer's configured job controller key.
    JobBind,
    /// Manage routing-layer multi-worker swarms (create, append workers, status,
    /// list, cancel). Signed by the owner or the owner's live delegated gateway.
    Swarm,
    /// A live managed coder controls its own child workers only.
    Delegate,
}

impl Op {
    /// The wire spelling, which is also the provider protocol `op`.
    pub fn as_str(self) -> &'static str {
        match self {
            Op::Info => "info",
            Op::Deploy => "deploy",
            Op::Stop => "stop",
            Op::Enroll => "enroll",
            Op::Profile => "profile",
            Op::Start => "start",
            Op::Admit => "admit",
            Op::AgentConfig => "agentconfig",
            Op::WorkAccounts => "workaccounts",
            Op::JobBind => "jobbind",
            Op::Swarm => "swarm",
            Op::Delegate => "delegate",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        [
            Op::Info,
            Op::Deploy,
            Op::Stop,
            Op::Enroll,
            Op::Profile,
            Op::Start,
            Op::Admit,
            Op::AgentConfig,
            Op::WorkAccounts,
            Op::JobBind,
            Op::Swarm,
            Op::Delegate,
        ]
        .into_iter()
        .find(|op| op.as_str() == value)
    }
}

/// Where a request stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// The manager authorized the request and started it.
    Accepted,
    /// A long operation is still running.
    Progress,
    /// Terminal: `response` holds the provider protocol response.
    Done,
}

/// The decrypted request envelope `{v, op, request_id, payload}`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// Envelope version; always [`VERSION`] when built here.
    pub v: u32,
    /// The operation.
    pub op: Op,
    /// Caller-chosen idempotency key, stable across retries.
    pub request_id: String,
    /// The provider protocol request (today's stdin JSON), including secrets.
    pub payload: serde_json::Value,
}

impl Request {
    /// A current-version request.
    pub fn new(op: Op, request_id: impl Into<String>, payload: serde_json::Value) -> Self {
        Self {
            v: VERSION,
            op,
            request_id: request_id.into(),
            payload,
        }
    }

    /// Build a current-version wire request from a [`TypedPayload`].
    pub fn from_typed(
        request_id: impl Into<String>,
        payload: &TypedPayload,
    ) -> Result<Self, WireError> {
        let value = payload.to_value()?;
        Ok(Self::new(payload.op(), request_id, value))
    }

    /// Decode this wire request into a [`TypedRequest`], rejecting unknown
    /// fields or malformed payloads for strongly typed operations.
    pub fn decode_typed(&self) -> Result<TypedRequest, WireError> {
        TypedRequest::from_wire(self)
    }
}

/// Manager refusal body carried inside a terminal reply (`{"ok": false, "code": ..., "error": ...}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagerError {
    /// Stable machine-readable snake_case error code.
    pub code: String,
    /// Safe human-readable refusal message.
    pub error: String,
    /// True when a profile write could not be confirmed on the manager side.
    pub write_indeterminate: bool,
}

impl ManagerError {
    /// Construct a standard refusal (`ok: false`, `code`, `error`).
    pub fn new(code: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            error: error.into(),
            write_indeterminate: false,
        }
    }

    /// Construct an indeterminate-write refusal (`{"ok": false, "write_indeterminate": true}`).
    pub fn indeterminate() -> Self {
        Self {
            code: String::new(),
            error: String::new(),
            write_indeterminate: true,
        }
    }

    /// Serialize to a [`serde_json::Value`] matching the wire refusal shape.
    pub fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("ManagerError serialization is infallible")
    }
}

impl Serialize for ManagerError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let has_code_and_error =
            !self.write_indeterminate || !self.code.is_empty() || !self.error.is_empty();
        let len = 1 + usize::from(has_code_and_error) * 2 + usize::from(self.write_indeterminate);
        let mut map = serializer.serialize_map(Some(len))?;
        map.serialize_entry("ok", &false)?;
        if has_code_and_error {
            map.serialize_entry("code", &self.code)?;
            map.serialize_entry("error", &self.error)?;
        }
        if self.write_indeterminate {
            map.serialize_entry("write_indeterminate", &true)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for ManagerError {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            ok: bool,
            #[serde(default)]
            code: String,
            #[serde(default)]
            error: String,
            #[serde(default)]
            write_indeterminate: bool,
        }
        let wire = Wire::deserialize(deserializer)?;
        if wire.ok {
            return Err(serde::de::Error::custom(
                "expected ok: false for ManagerError",
            ));
        }
        Ok(Self {
            code: wire.code,
            error: wire.error,
            write_indeterminate: wire.write_indeterminate,
        })
    }
}

/// Terminal manager reply body: either `{"ok": true, ...}` or a [`ManagerError`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagerResponse<T> {
    /// Operation succeeded with a typed payload.
    Ok(T),
    /// Operation was refused by the manager.
    Err(ManagerError),
}

impl<T: for<'de> Deserialize<'de>> ManagerResponse<T> {
    /// Decode a wire reply body into `Ok(T)` when `ok == true` or `Err(ManagerError)`
    /// when `ok == false`.
    pub fn from_value(value: serde_json::Value) -> Result<Self, WireError> {
        match value.get("ok").and_then(serde_json::Value::as_bool) {
            Some(true) => serde_json::from_value::<T>(value)
                .map(Self::Ok)
                .map_err(|_| WireError::MalformedEnvelope),
            Some(false) => serde_json::from_value::<ManagerError>(value)
                .map(Self::Err)
                .map_err(|_| WireError::MalformedEnvelope),
            None => Err(WireError::MalformedEnvelope),
        }
    }

    /// Decode a wire reply body by reference without cloning the JSON value.
    pub fn from_value_ref(value: &serde_json::Value) -> Result<Self, WireError> {
        match value.get("ok").and_then(serde_json::Value::as_bool) {
            Some(true) => T::deserialize(value)
                .map(Self::Ok)
                .map_err(|_| WireError::MalformedEnvelope),
            Some(false) => ManagerError::deserialize(value)
                .map(Self::Err)
                .map_err(|_| WireError::MalformedEnvelope),
            None => Err(WireError::MalformedEnvelope),
        }
    }
}

/// Helper to distinguish an omitted optional field (`None`) from explicit `null` (`Some(None)`).
fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

/// Payload for [`Op::Info`].
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InfoRequest {
    /// Provider info request body (typically `{}`).
    pub body: serde_json::Value,
}

impl fmt::Debug for InfoRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InfoRequest")
            .field("body", &"<redacted>")
            .finish()
    }
}

/// Payload for [`Op::Deploy`].
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeployRequest {
    /// Provider protocol deploy body (may contain secrets; redacted in `Debug`).
    pub body: serde_json::Value,
}

impl fmt::Debug for DeployRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeployRequest")
            .field("body", &"<redacted>")
            .finish()
    }
}

/// Payload for [`Op::Stop`].
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StopRequest {
    /// Provider protocol stop body (redacted in `Debug`).
    pub body: serde_json::Value,
}

impl fmt::Debug for StopRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StopRequest")
            .field("body", &"<redacted>")
            .finish()
    }
}

/// Payload for [`Op::Enroll`]: store or update a developer profile, optional
/// ChatGPT login change, and optional daemon credentials.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollRequest {
    /// Developer profile JSON object (contains secrets; redacted in `Debug`).
    pub profile: serde_json::Map<String, serde_json::Value>,
    /// Optional ChatGPT login update: `None` keeps existing, `Some(None)` disconnects (`null`),
    /// `Some(Some(v))` enrolls a dedicated token cache.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub codex_login: Option<Option<serde_json::Value>>,
    /// Optional daemon-only credentials object (`github_owner`, `github_read_token`, `via_profile`, `op_token`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paseo: Option<serde_json::Value>,
}

impl fmt::Debug for EnrollRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrollRequest")
            .field("profile", &"<redacted>")
            .field(
                "codex_login",
                &self.codex_login.as_ref().map(|_| "<redacted>"),
            )
            .field("paseo", &self.paseo.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Payload for [`Op::Profile`]: strictly the empty JSON object `{}`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileRequest {}

/// Non-secret GitHub presence summary inside [`ProfileSummary`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubProfileSummary {
    /// GitHub username, if stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    /// Resource owners with separate worker credentials.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owners: Vec<String>,
    /// Whether a default GitHub token is stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<bool>,
}

/// Non-secret Git identity summary inside [`ProfileSummary`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitProfileSummary {
    /// Git author name, if stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Git author email, if stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Whether an SSH signing key is stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_key: Option<bool>,
}

/// Non-secret `via` configuration summary inside [`ProfileSummary`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViaProfileSummary {
    /// Whether a `via` TOML profile is stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<bool>,
    /// Whether a 1Password service account token is stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_token: Option<bool>,
}

/// Non-secret summary of a developer's stored profile.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileSummary {
    /// Developer ID, if reported inside the profile summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer: Option<String>,
    /// GitHub credential presence and login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<GitHubProfileSummary>,
    /// Git identity and signing-key presence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitProfileSummary>,
    /// `via` profile and 1Password token presence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<ViaProfileSummary>,
    /// Whether a shared ChatGPT login is enrolled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_login: Option<bool>,
    /// Model credential keys present (names only, never values).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
}

/// Paseo daemon pairing block returned inside [`ProfileResponse`].
/// `Debug` redacts `password` and `offer_url`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaseoPairing {
    /// Secret pairing password (redacted in `Debug`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Paseo daemon server ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    /// Paseo offer URL (redacted in `Debug`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer_url: Option<String>,
    /// Enrolled gateway public key hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_pubkey: Option<String>,
    /// Daemon-only credential presence flags, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_presence: Option<work_accounts::CredentialPresence>,
}

impl fmt::Debug for PaseoPairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PaseoPairing")
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("server_id", &self.server_id)
            .field("offer_url", &self.offer_url.as_ref().map(|_| "<redacted>"))
            .field("gateway_pubkey", &self.gateway_pubkey)
            .field("credential_presence", &self.credential_presence)
            .finish()
    }
}

/// Manager success response for [`Op::Profile`] (and [`Op::Enroll`]).
/// `Debug` delegates to [`PaseoPairing`]'s redacted formatter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileResponse {
    /// Developer ID from the manager's configuration, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer: Option<String>,
    /// Profile secret version ID, if stored or just written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    /// Whether hosted Paseo is enabled on this manager.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paseo_enabled: Option<bool>,
    /// Whether this owner's hosted Paseo gateway is reserved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paseo_gateway_reserved: Option<bool>,
    /// Whether a ChatGPT login enrollment is still pending activation.
    #[serde(default)]
    pub codex_login_pending: bool,
    /// Whether the ChatGPT login requires re-authentication.
    #[serde(default)]
    pub codex_login_reauth: bool,
    /// Stored profile summary (`None` when absent or `null`).
    #[serde(default)]
    pub profile: Option<ProfileSummary>,
    /// Paseo pairing credentials and gateway identity, if a daemon exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paseo: Option<PaseoPairing>,
    /// Fallback top-level daemon credential presence flags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_credential_presence: Option<work_accounts::CredentialPresence>,
}

/// Payload for [`Op::Start`].
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StartRequest {
    /// Owner-signed start body (redacted in `Debug`).
    pub body: serde_json::Value,
}

impl fmt::Debug for StartRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StartRequest")
            .field("body", &"<redacted>")
            .finish()
    }
}

/// Payload for [`Op::Admit`].
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AdmitRequest {
    /// Shared task admission body (redacted in `Debug`).
    pub body: serde_json::Value,
}

impl fmt::Debug for AdmitRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdmitRequest")
            .field("body", &"<redacted>")
            .finish()
    }
}

/// Payload for [`Op::JobBind`].
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobBindRequest {
    /// Controller-signed job bind body (redacted in `Debug`).
    pub body: serde_json::Value,
}

impl fmt::Debug for JobBindRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobBindRequest")
            .field("body", &"<redacted>")
            .finish()
    }
}

/// Payload for [`Op::Delegate`].
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DelegateRequest {
    /// Managed coder delegation body (redacted in `Debug`).
    pub body: serde_json::Value,
}

impl fmt::Debug for DelegateRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DelegateRequest")
            .field("body", &"<redacted>")
            .finish()
    }
}

/// A strongly typed request payload paired with its [`Op`].
///
/// Each variant wraps a named concrete struct while mapping 1:1 onto the wire
/// `{v, op, request_id, payload}` envelope.
#[derive(Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum TypedPayload {
    /// Provider description (`op = "info"`).
    Info(InfoRequest),
    /// Start, resume, or recover a Sandbox session (`op = "deploy"`).
    Deploy(DeployRequest),
    /// End a Sandbox session (`op = "stop"`).
    Stop(StopRequest),
    /// Store or update a developer profile (`op = "enroll"`).
    Enroll(EnrollRequest),
    /// Describe the stored profile (`op = "profile"`).
    Profile(ProfileRequest),
    /// Owner-signed agent start (`op = "start"`).
    Start(StartRequest),
    /// Shared task admission (`op = "admit"`).
    Admit(AdmitRequest),
    /// Direct-owner agent configuration (`op = "agentconfig"`).
    AgentConfig(AgentConfigRequest),
    /// Direct-owner work account control (`op = "workaccounts"`).
    WorkAccounts(WorkAccountAction),
    /// Controller-signed job grant binding (`op = "jobbind"`).
    JobBind(JobBindRequest),
    /// Multi-worker swarm control (`op = "swarm"`).
    Swarm(swarm::Request),
    /// Managed coder child-worker control (`op = "delegate"`).
    Delegate(DelegateRequest),
}

impl TypedPayload {
    /// The wire [`Op`] corresponding to this payload variant.
    pub fn op(&self) -> Op {
        match self {
            Self::Info(_) => Op::Info,
            Self::Deploy(_) => Op::Deploy,
            Self::Stop(_) => Op::Stop,
            Self::Enroll(_) => Op::Enroll,
            Self::Profile(_) => Op::Profile,
            Self::Start(_) => Op::Start,
            Self::Admit(_) => Op::Admit,
            Self::AgentConfig(_) => Op::AgentConfig,
            Self::WorkAccounts(_) => Op::WorkAccounts,
            Self::JobBind(_) => Op::JobBind,
            Self::Swarm(_) => Op::Swarm,
            Self::Delegate(_) => Op::Delegate,
        }
    }

    /// Serialize this payload into the wire `payload` JSON value.
    pub fn to_value(&self) -> Result<serde_json::Value, WireError> {
        let encoded = match self {
            Self::Info(req) => serde_json::to_value(req),
            Self::Deploy(req) => serde_json::to_value(req),
            Self::Stop(req) => serde_json::to_value(req),
            Self::Enroll(req) => serde_json::to_value(req),
            Self::Profile(req) => serde_json::to_value(req),
            Self::Start(req) => serde_json::to_value(req),
            Self::Admit(req) => serde_json::to_value(req),
            Self::AgentConfig(req) => serde_json::to_value(req),
            Self::WorkAccounts(req) => serde_json::to_value(req),
            Self::JobBind(req) => serde_json::to_value(req),
            Self::Swarm(req) => serde_json::to_value(req),
            Self::Delegate(req) => serde_json::to_value(req),
        };
        encoded.map_err(|_| WireError::Encrypt)
    }

    /// Decode a raw wire `(op, payload)` pair into a strongly typed variant.
    pub fn from_op_and_value(op: Op, payload: serde_json::Value) -> Result<Self, WireError> {
        let bad = |_| WireError::MalformedEnvelope;
        Ok(match op {
            Op::Info => Self::Info(serde_json::from_value(payload).map_err(bad)?),
            Op::Deploy => Self::Deploy(serde_json::from_value(payload).map_err(bad)?),
            Op::Stop => Self::Stop(serde_json::from_value(payload).map_err(bad)?),
            Op::Enroll => Self::Enroll(serde_json::from_value(payload).map_err(bad)?),
            Op::Profile => Self::Profile(serde_json::from_value(payload).map_err(bad)?),
            Op::Start => Self::Start(serde_json::from_value(payload).map_err(bad)?),
            Op::Admit => Self::Admit(serde_json::from_value(payload).map_err(bad)?),
            Op::AgentConfig => Self::AgentConfig(serde_json::from_value(payload).map_err(bad)?),
            Op::WorkAccounts => Self::WorkAccounts(serde_json::from_value(payload).map_err(bad)?),
            Op::JobBind => Self::JobBind(serde_json::from_value(payload).map_err(bad)?),
            Op::Swarm => Self::Swarm(serde_json::from_value(payload).map_err(bad)?),
            Op::Delegate => Self::Delegate(serde_json::from_value(payload).map_err(bad)?),
        })
    }

    fn from_op_and_value_ref(op: Op, payload: &serde_json::Value) -> Result<Self, WireError> {
        let bad = |_| WireError::MalformedEnvelope;
        Ok(match op {
            Op::Info => Self::Info(InfoRequest::deserialize(payload).map_err(bad)?),
            Op::Deploy => Self::Deploy(DeployRequest::deserialize(payload).map_err(bad)?),
            Op::Stop => Self::Stop(StopRequest::deserialize(payload).map_err(bad)?),
            Op::Enroll => Self::Enroll(EnrollRequest::deserialize(payload).map_err(bad)?),
            Op::Profile => Self::Profile(ProfileRequest::deserialize(payload).map_err(bad)?),
            Op::Start => Self::Start(StartRequest::deserialize(payload).map_err(bad)?),
            Op::Admit => Self::Admit(AdmitRequest::deserialize(payload).map_err(bad)?),
            Op::AgentConfig => {
                Self::AgentConfig(AgentConfigRequest::deserialize(payload).map_err(bad)?)
            }
            Op::WorkAccounts => {
                Self::WorkAccounts(WorkAccountAction::deserialize(payload).map_err(bad)?)
            }
            Op::JobBind => Self::JobBind(JobBindRequest::deserialize(payload).map_err(bad)?),
            Op::Swarm => Self::Swarm(swarm::Request::deserialize(payload).map_err(bad)?),
            Op::Delegate => Self::Delegate(DelegateRequest::deserialize(payload).map_err(bad)?),
        })
    }
}

struct BorrowedTypedPayload<'a>(&'a TypedPayload);

impl Serialize for BorrowedTypedPayload<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            TypedPayload::Info(req) => req.serialize(serializer),
            TypedPayload::Deploy(req) => req.serialize(serializer),
            TypedPayload::Stop(req) => req.serialize(serializer),
            TypedPayload::Enroll(req) => req.serialize(serializer),
            TypedPayload::Profile(req) => req.serialize(serializer),
            TypedPayload::Start(req) => req.serialize(serializer),
            TypedPayload::Admit(req) => req.serialize(serializer),
            TypedPayload::AgentConfig(req) => req.serialize(serializer),
            TypedPayload::WorkAccounts(req) => req.serialize(serializer),
            TypedPayload::JobBind(req) => req.serialize(serializer),
            TypedPayload::Swarm(req) => req.serialize(serializer),
            TypedPayload::Delegate(req) => req.serialize(serializer),
        }
    }
}

#[derive(Serialize)]
struct WireTypedRequest<'a> {
    v: u32,
    op: Op,
    request_id: &'a str,
    payload: BorrowedTypedPayload<'a>,
}

impl fmt::Debug for TypedPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypedPayload")
            .field("op", &self.op())
            .field("payload", &"<redacted>")
            .finish()
    }
}

/// Strongly typed decrypted request envelope matching wire `{v, op, request_id, payload}`.
#[derive(Clone, PartialEq)]
pub struct TypedRequest {
    /// Envelope version; always [`VERSION`] when constructed here.
    pub v: u32,
    /// Caller-chosen idempotency key, stable across retries.
    pub request_id: String,
    /// Strongly typed operation payload.
    pub payload: TypedPayload,
}

impl TypedRequest {
    /// Build a current-version typed request.
    pub fn new(request_id: impl Into<String>, payload: TypedPayload) -> Self {
        Self {
            v: VERSION,
            request_id: request_id.into(),
            payload,
        }
    }

    /// The wire [`Op`] of this request.
    pub fn op(&self) -> Op {
        self.payload.op()
    }

    /// Convert into the low-level wire [`Request`] envelope.
    pub fn to_wire(&self) -> Result<Request, WireError> {
        Ok(Request {
            v: self.v,
            op: self.payload.op(),
            request_id: self.request_id.clone(),
            payload: self.payload.to_value()?,
        })
    }

    /// Decode a low-level wire [`Request`] into a [`TypedRequest`].
    pub fn from_wire(request: &Request) -> Result<Self, WireError> {
        let payload = TypedPayload::from_op_and_value_ref(request.op, &request.payload)?;
        Ok(Self {
            v: request.v,
            request_id: request.request_id.clone(),
            payload,
        })
    }

    fn from_wire_owned(request: Request) -> Result<Self, WireError> {
        let payload = TypedPayload::from_op_and_value(request.op, request.payload)?;
        Ok(Self {
            v: request.v,
            request_id: request.request_id,
            payload,
        })
    }
}

impl fmt::Debug for TypedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypedRequest")
            .field("v", &self.v)
            .field("op", &self.op())
            .field("request_id", &self.request_id)
            .field("payload", &"<redacted>")
            .finish()
    }
}

impl Serialize for TypedRequest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        WireTypedRequest {
            v: self.v,
            op: self.payload.op(),
            request_id: &self.request_id,
            payload: BorrowedTypedPayload(&self.payload),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for TypedRequest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = Request::deserialize(deserializer)?;
        Self::from_wire_owned(wire)
            .map_err(|_| serde::de::Error::custom("malformed typed request payload"))
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("v", &self.v)
            .field("op", &self.op)
            .field("request_id", &self.request_id)
            .field("payload", &"<redacted>")
            .finish()
    }
}

/// The decrypted reply envelope `{v, request_id, status, response}`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    /// Envelope version; always [`VERSION`] when built here.
    pub v: u32,
    /// The request this answers.
    pub request_id: String,
    /// Where the request stands.
    pub status: Status,
    /// The provider protocol response; present when `status` is `done`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<serde_json::Value>,
}

impl Reply {
    /// The request was authorized and started.
    pub fn accepted(request_id: impl Into<String>) -> Self {
        Self::new(request_id, Status::Accepted, None)
    }

    /// The request is still running.
    pub fn progress(request_id: impl Into<String>) -> Self {
        Self::new(request_id, Status::Progress, None)
    }

    /// The terminal reply, carrying a provider protocol response or refusal.
    pub fn done(request_id: impl Into<String>, response: serde_json::Value) -> Self {
        Self::new(request_id, Status::Done, Some(response))
    }

    /// The terminal reply, serializing a typed success response with `"ok": true`.
    pub fn done_typed<T: Serialize>(
        request_id: impl Into<String>,
        response: &T,
    ) -> Result<Self, WireError> {
        let mut value = serde_json::to_value(response).map_err(|_| WireError::Encrypt)?;
        let Some(map) = value.as_object_mut() else {
            return Err(WireError::MalformedEnvelope);
        };
        match map.get("ok") {
            None => {
                map.insert("ok".to_string(), serde_json::Value::Bool(true));
            }
            Some(serde_json::Value::Bool(true)) => {}
            Some(_) => return Err(WireError::MalformedEnvelope),
        }
        Ok(Self::done(request_id, value))
    }

    /// The terminal reply carrying a typed [`ManagerError`] refusal.
    pub fn refusal(request_id: impl Into<String>, error: &ManagerError) -> Self {
        Self::done(request_id, error.to_value())
    }

    /// Decode a `Status::Done` reply body into `Ok(T)` or `Err(ManagerError)`.
    pub fn decode_response<T: for<'de> Deserialize<'de>>(
        &self,
    ) -> Result<ManagerResponse<T>, WireError> {
        if self.status != Status::Done {
            return Err(WireError::MalformedEnvelope);
        }
        let body = self.response.as_ref().ok_or(WireError::MalformedEnvelope)?;
        ManagerResponse::from_value_ref(body)
    }

    fn new(
        request_id: impl Into<String>,
        status: Status,
        response: Option<serde_json::Value>,
    ) -> Self {
        Self {
            v: VERSION,
            request_id: request_id.into(),
            status,
            response,
        }
    }
}

impl fmt::Debug for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reply")
            .field("v", &self.v)
            .field("request_id", &self.request_id)
            .field("status", &self.status)
            .field("response", &self.response.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// A request event that verified, was addressed to the opening key, and
/// decrypted to a current-version envelope.
#[derive(Debug, Clone)]
pub struct OpenedRequest {
    /// The request event id; replies carry it in their `e` tag.
    pub event_id: EventId,
    /// The event author: the agent key, or the owner key for `enroll`.
    pub signer: PublicKey,
    /// The event's `created_at`.
    pub created_at: Timestamp,
    /// The event's NIP-40 `expiration`, if any.
    pub expiration: Option<Timestamp>,
    /// The NIP-OA `auth` tag as the JSON array `buzz_sdk::nip_oa` verifies.
    /// Structurally valid; its signature is the caller's to verify.
    pub auth_tag: Option<String>,
    /// The decrypted envelope.
    pub request: Request,
}

impl OpenedRequest {
    /// Refuse a request outside [`MAX_CREATED_AT_SKEW_SECS`] of `now`, or one
    /// whose `expiration` has passed.
    pub fn check_fresh(&self, now: Timestamp) -> Result<(), WireError> {
        check_created_at(self.created_at, now)?;
        match self.expiration {
            Some(expiration) if expiration <= now => Err(WireError::Stale),
            _ => Ok(()),
        }
    }

    /// Decode the inner [`Request`] into a [`TypedRequest`].
    pub fn decode_typed(&self) -> Result<TypedRequest, WireError> {
        self.request.decode_typed()
    }
}

/// Why an event could not be built or opened. `Display` never includes
/// content, payload fields or tag values.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    /// The event is not kind 24210.
    #[error("event is not a session control event")]
    WrongKind,
    /// The event id or signature does not verify.
    #[error("event id or signature is invalid")]
    BadSignature,
    /// The `p` tag does not name the opening key.
    #[error("event is not addressed to this key")]
    WrongRecipient,
    /// A reply was not signed by the expected manager.
    #[error("reply is not from the session manager")]
    WrongSender,
    /// A reply's `e` tag names a different request event.
    #[error("reply answers a different request")]
    WrongRequest,
    /// A tag outside the allowed set, a duplicate, or a malformed allowed tag.
    #[error("event carries a tag outside the allowed set")]
    UnexpectedTag,
    /// The `auth` tag is not a structurally valid NIP-OA attestation.
    #[error("auth tag is not a valid owner attestation")]
    MalformedAuthTag,
    /// `content` is not NIP-44 v2 ciphertext (for example, plain JSON).
    #[error("content is not NIP-44 v2 ciphertext")]
    NotCiphertext,
    /// `content` is NIP-44 v2 ciphertext for a different key, or tampered.
    #[error("content does not decrypt with this key")]
    Undecryptable,
    /// The plaintext is not a valid envelope.
    #[error("envelope is malformed")]
    MalformedEnvelope,
    /// The envelope version is not [`VERSION`].
    #[error("unsupported envelope version {version}")]
    UnsupportedVersion {
        /// The version the sender used.
        version: u32,
        /// The envelope's request id, so a refusal can answer it.
        request_id: String,
    },
    /// The request's `op` is not an [`Op`].
    #[error("unsupported operation")]
    UnsupportedOp {
        /// The envelope's request id, so a refusal can answer it.
        request_id: String,
    },
    /// The envelope exceeds [`MAX_PLAINTEXT_BYTES`].
    #[error("envelope exceeds the NIP-44 plaintext limit")]
    TooLarge,
    /// `created_at` is outside the allowed skew, or `expiration` has passed.
    #[error("event is stale or from the future")]
    Stale,
    /// Encryption failed.
    #[error("could not encrypt the envelope")]
    Encrypt,
    /// Signing failed.
    #[error("could not sign the event")]
    Sign,
}

impl WireError {
    /// Stable snake_case label, safe to log.
    pub fn label(&self) -> &'static str {
        match self {
            WireError::WrongKind => "wrong_kind",
            WireError::BadSignature => "bad_signature",
            WireError::WrongRecipient => "wrong_recipient",
            WireError::WrongSender => "wrong_sender",
            WireError::WrongRequest => "wrong_request",
            WireError::UnexpectedTag => "unexpected_tag",
            WireError::MalformedAuthTag => "malformed_auth_tag",
            WireError::NotCiphertext => "not_ciphertext",
            WireError::Undecryptable => "undecryptable",
            WireError::MalformedEnvelope => "malformed_envelope",
            WireError::UnsupportedVersion { .. } => "unsupported_version",
            WireError::UnsupportedOp { .. } => "unsupported_op",
            WireError::TooLarge => "too_large",
            WireError::Stale => "stale",
            WireError::Encrypt => "encrypt",
            WireError::Sign => "sign",
        }
    }
}

/// Refuse a `created_at` more than [`MAX_CREATED_AT_SKEW_SECS`] from `now`.
pub fn check_created_at(created_at: Timestamp, now: Timestamp) -> Result<(), WireError> {
    if created_at.as_secs().abs_diff(now.as_secs()) > MAX_CREATED_AT_SKEW_SECS {
        return Err(WireError::Stale);
    }
    Ok(())
}

/// Encrypt `request` to `manager` and sign it with `signer`.
///
/// `auth_tag` is the owner's NIP-OA attestation JSON for the signing agent
/// key (`BUZZ_AUTH_TAG`); `enroll`, `profile`, and `start` are signed by the
/// owner and pass `None`.
pub fn build_request(
    signer: &Keys,
    manager: &PublicKey,
    auth_tag: Option<&str>,
    request: &Request,
    created_at: Timestamp,
) -> Result<Event, WireError> {
    build_request_envelope(signer, manager, auth_tag, request, created_at)
}

/// Encrypt a [`TypedRequest`] to `manager` and sign it with `signer`.
pub fn build_typed_request(
    signer: &Keys,
    manager: &PublicKey,
    auth_tag: Option<&str>,
    request: &TypedRequest,
    created_at: Timestamp,
) -> Result<Event, WireError> {
    build_request_envelope(signer, manager, auth_tag, request, created_at)
}

fn build_request_envelope<T: Serialize>(
    signer: &Keys,
    manager: &PublicKey,
    auth_tag: Option<&str>,
    envelope: &T,
    created_at: Timestamp,
) -> Result<Event, WireError> {
    let mut tags = vec![Tag::public_key(*manager)];
    if let Some(auth_tag) = auth_tag {
        tags.push(
            buzz_sdk::nip_oa::parse_auth_tag(auth_tag).map_err(|_| WireError::MalformedAuthTag)?,
        );
    }
    seal(signer, manager, envelope, tags, created_at)
}

/// Encrypt `reply` to `requester` and sign it with the manager key.
pub fn build_reply(
    manager: &Keys,
    requester: &PublicKey,
    request_event: &EventId,
    reply: &Reply,
    created_at: Timestamp,
) -> Result<Event, WireError> {
    let tags = vec![Tag::public_key(*requester), Tag::event(*request_event)];
    seal(manager, requester, reply, tags, created_at)
}

/// Verify, check addressing and tags, and decrypt a request for `manager`.
pub fn open_request(event: &Event, manager: &Keys) -> Result<OpenedRequest, WireError> {
    let tags = Tags::of(event)?;
    if tags.p != Some(manager.public_key()) {
        return Err(WireError::WrongRecipient);
    }
    if tags.e.is_some() {
        return Err(WireError::UnexpectedTag);
    }
    let value = unseal(event, manager)?;
    header_ref(&value)?;
    let mut fields = match value {
        serde_json::Value::Object(fields) => fields,
        _ => return Err(WireError::MalformedEnvelope),
    };
    let request_id = match fields.remove("request_id") {
        Some(serde_json::Value::String(id)) => id,
        _ => return Err(WireError::MalformedEnvelope),
    };
    let op = match fields.get("op") {
        Some(serde_json::Value::String(op)) => match Op::parse(op) {
            Some(op) => op,
            None => return Err(WireError::UnsupportedOp { request_id }),
        },
        _ => return Err(WireError::MalformedEnvelope),
    };
    let payload = fields
        .remove("payload")
        .ok_or(WireError::MalformedEnvelope)?;
    Ok(OpenedRequest {
        event_id: event.id,
        signer: event.pubkey,
        created_at: event.created_at,
        expiration: tags.expiration,
        auth_tag: tags.auth,
        request: Request {
            v: VERSION,
            op,
            request_id,
            payload,
        },
    })
}

/// Verify, check addressing and tags, and decrypt a reply from `manager` to
/// the request event `request_event`.
pub fn open_reply(
    event: &Event,
    requester: &Keys,
    manager: &PublicKey,
    request_event: &EventId,
) -> Result<Reply, WireError> {
    let tags = Tags::of(event)?;
    if event.pubkey != *manager {
        return Err(WireError::WrongSender);
    }
    if tags.p != Some(requester.public_key()) {
        return Err(WireError::WrongRecipient);
    }
    if tags.auth.is_some() {
        return Err(WireError::UnexpectedTag);
    }
    if tags.e != Some(*request_event) {
        return Err(WireError::WrongRequest);
    }
    let value = unseal(event, requester)?;
    header_ref(&value)?;
    serde_json::from_value(value).map_err(|_| WireError::MalformedEnvelope)
}

/// The one encrypt-and-sign path. Private, so no caller can supply content.
fn seal<T: Serialize>(
    signer: &Keys,
    recipient: &PublicKey,
    envelope: &T,
    mut tags: Vec<Tag>,
    created_at: Timestamp,
) -> Result<Event, WireError> {
    let mut plaintext = serde_json::to_string(envelope).map_err(|_| WireError::Encrypt)?;
    if plaintext.len() > MAX_PLAINTEXT_BYTES {
        plaintext.zeroize();
        return Err(WireError::TooLarge);
    }
    let ciphertext = nip44::encrypt(
        signer.secret_key(),
        recipient,
        &plaintext,
        nip44::Version::V2,
    );
    plaintext.zeroize();
    let ciphertext = ciphertext.map_err(|_| WireError::Encrypt)?;
    tags.push(Tag::expiration(Timestamp::from(
        created_at.as_secs().saturating_add(EXPIRATION_SECS),
    )));
    EventBuilder::new(Kind::Custom(KIND), ciphertext)
        .tags(tags)
        .custom_created_at(created_at)
        .sign_with_keys(signer)
        .map_err(|_| WireError::Sign)
}

/// Decrypt a verified event's content with `recipient`'s key.
fn unseal(event: &Event, recipient: &Keys) -> Result<serde_json::Value, WireError> {
    if !buzz_core::observer::content_looks_like_nip44(&event.content) {
        return Err(WireError::NotCiphertext);
    }
    let mut plaintext = nip44::decrypt(recipient.secret_key(), &event.pubkey, &event.content)
        .map_err(|error| match error {
            nip44::Error::Base64Decode(_)
            | nip44::Error::UnknownVersion(_)
            | nip44::Error::VersionNotFound => WireError::NotCiphertext,
            _ => WireError::Undecryptable,
        })?;
    let parsed = if plaintext.len() > MAX_PLAINTEXT_BYTES {
        Err(WireError::TooLarge)
    } else {
        serde_json::from_str(&plaintext).map_err(|_| WireError::MalformedEnvelope)
    };
    plaintext.zeroize();
    parsed
}

/// Check the envelope version and return its request id. Read before the
/// rest of the envelope so a refusal can answer an unknown version.
fn header_ref(value: &serde_json::Value) -> Result<&str, WireError> {
    let request_id = match value.get("request_id") {
        Some(serde_json::Value::String(id))
            if !id.is_empty()
                && id.len() <= MAX_REQUEST_ID_BYTES
                && id.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            id.as_str()
        }
        _ => return Err(WireError::MalformedEnvelope),
    };
    match value.get("v").and_then(serde_json::Value::as_u64) {
        Some(v) if v == u64::from(VERSION) => Ok(request_id),
        Some(v) => Err(WireError::UnsupportedVersion {
            version: u32::try_from(v).unwrap_or(u32::MAX),
            request_id: request_id.to_owned(),
        }),
        None => Err(WireError::MalformedEnvelope),
    }
}

/// The clear-text tags of a session control event. Anything else, and any
/// duplicate, is refused: descriptive data belongs inside the ciphertext.
#[derive(Default)]
struct Tags {
    p: Option<PublicKey>,
    e: Option<EventId>,
    auth: Option<String>,
    expiration: Option<Timestamp>,
}

impl Tags {
    /// Check the kind and the signature, then read the tags.
    fn of(event: &Event) -> Result<Self, WireError> {
        if event.kind != Kind::Custom(KIND) {
            return Err(WireError::WrongKind);
        }
        if event.verify().is_err() {
            return Err(WireError::BadSignature);
        }
        let mut tags = Tags::default();
        for tag in event.tags.iter() {
            match tag.as_slice() {
                [name, value] if name == "p" && tags.p.is_none() => {
                    tags.p =
                        Some(PublicKey::from_hex(value).map_err(|_| WireError::UnexpectedTag)?);
                }
                [name, value] if name == "e" && tags.e.is_none() => {
                    tags.e = Some(EventId::from_hex(value).map_err(|_| WireError::UnexpectedTag)?);
                }
                [name, value] if name == "expiration" && tags.expiration.is_none() => {
                    let seconds = value.parse::<u64>().map_err(|_| WireError::UnexpectedTag)?;
                    tags.expiration = Some(Timestamp::from(seconds));
                }
                [name, ..] if name == "auth" && tags.auth.is_none() => {
                    let json = serde_json::to_string(tag.as_slice())
                        .map_err(|_| WireError::MalformedAuthTag)?;
                    buzz_sdk::nip_oa::parse_auth_tag(&json)
                        .map_err(|_| WireError::MalformedAuthTag)?;
                    tags.auth = Some(json);
                }
                _ => return Err(WireError::UnexpectedTag),
            }
        }
        Ok(tags)
    }
}

#[cfg(test)]
mod tests;
