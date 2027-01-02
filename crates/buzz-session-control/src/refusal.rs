//! Shared refusal codes and typed manager error envelopes for kind 24210 replies.
//!
//! Refusal codes produced and consumed by Ghost Kitchen travel as typed
//! [`RefusalCode`] variants end to end. Unknown non-empty codes from newer
//! peers decode into [`RefusalCode::Unknown`] rather than failing or using an
//! empty-string sentinel.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

// Keep both directions of the wire mapping and bounded metric labels in sync.
macro_rules! refusal_codes {
    ($($(#[$doc:meta])* $variant:ident => $wire:literal,)+) => {
        /// Stable refusal codes shared by the manager, reaper and clients.
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub enum RefusalCode {
            $($(#[$doc])* $variant,)+
            /// An unrecognized non-empty code from another version.
            Unknown(String),
        }

        impl RefusalCode {
            /// Decode a wire code. An empty field carries no code.
            pub fn parse(raw: &str) -> Option<Self> {
                match raw {
                    "" => None,
                    $($wire => Some(Self::$variant),)+
                    other => Some(Self::Unknown(other.to_owned())),
                }
            }

            /// Bounded label for metrics, even when the peer supplies an unknown code.
            pub fn metric_label(&self) -> &'static str {
                match self {
                    $(Self::$variant => $wire,)+
                    Self::Unknown(_) => "unknown",
                }
            }
        }

        #[cfg(test)]
        #[test]
        fn every_known_refusal_code_round_trips() {
            for (code, wire) in [$( (RefusalCode::$variant, $wire), )+] {
                assert_eq!(code.as_str(), wire);
                assert_eq!(RefusalCode::parse(wire), Some(code));
            }
        }
    };
}

refusal_codes! {
    // Sandbox & provider lifecycle refusals (`buzz-backend-kubernetes`).
    /// A desktop launch cannot register its relay endpoint for mobile starts.
    InvalidLaunchRegistration => "invalid_launch_registration",
    /// The session is a tombstone; only an explicit recovery starts another.
    SessionEnded => "session_ended",
    /// A stop is draining; the session ends once its Pod is gone.
    SessionEnding => "session_ending",
    /// The lifecycle annotation has a value this provider does not know.
    LifecycleUnknown => "lifecycle_unknown",
    /// The Sandbox is being deleted.
    SessionDeleting => "session_deleting",
    /// The Sandbox is not Running and has no lifecycle record.
    SessionNotRunning => "session_not_running",
    /// The live session was launched with a different configuration.
    ConfigDiffers => "config_differs",
    /// The Sandbox belongs to a different agent, owner, or thread.
    IdentityMismatch => "identity_mismatch",
    /// The session's credentials were bound to a different Pod or agent.
    CredentialsMismatch => "credentials_mismatch",
    /// The session was launched against a different relay.
    RelayDiffers => "relay_differs",
    /// The session is bound to its first Pod, but credentials were not written yet.
    BindingIncomplete => "binding_incomplete",
    /// The session is bound to its first Pod without credentials and expired.
    BindingExpired => "binding_expired",
    /// The bound container started without its credentials.
    CredentialsMissing => "credentials_missing",
    /// The Pod the session is bound to is gone.
    PodLost => "pod_lost",
    /// The controller replaced the Pod the session is bound to.
    PodReplaced => "pod_replaced",
    /// The bound Pod finished, is deleting, or its process exited.
    PodEnded => "pod_ended",
    /// The Pod with the Sandbox's name is not controlled by it.
    ForeignPod => "foreign_pod",
    /// A different session replaced this Sandbox during the deploy.
    SessionReplaced => "session_replaced",
    /// The agent already has a Pod outside a Sandbox session.
    AgentPodExists => "agent_pod_exists",
    /// Recovery was requested for a session that has not ended.
    SessionActive => "session_active",
    /// Checkpoint recovery was requested, but the thread has no session.
    NoEndedSession => "no_ended_session",
    /// Checkpoint recovery was requested, but the tombstone has no verified checkpoint.
    NoCheckpoint => "no_checkpoint",
    /// A recovery deleted the tombstone but did not finish.
    RecoveryInterrupted => "recovery_interrupted",
    /// A recovery in the other mode created this session's replacement.
    RecoveryModeConflict => "recovery_mode_conflict",

    // Session manager admission & enrollment refusals.
    /// The request has no valid owner attestation or its owner is not configured.
    UnauthorizedOwner => "unauthorized_owner",
    /// The request is not signed by the key it acts for.
    SignerMismatch => "signer_mismatch",
    /// The request's `created_at` is skewed or the request has expired.
    StaleRequest => "stale_request",
    /// The manager has already received this request event.
    ReplayedRequest => "replayed_request",
    /// The `request_id` is already in use for a different request.
    RequestIdReused => "request_id_reused",
    /// The manager is at its limit of tracked or running requests.
    ManagerBusy => "manager_busy",
    /// The manager does not support the requested operation.
    UnsupportedOp => "unsupported_op",
    /// The manager does not support the request's envelope version.
    UnsupportedVersion => "unsupported_version",
    /// The profile's `owner_pubkey` does not match the request signer.
    ProfileOwnerMismatch => "profile_owner_mismatch",
    /// The profile's `developer` does not match the signing owner's developer ID.
    ProfileDeveloperMismatch => "profile_developer_mismatch",
    /// The profile failed validation.
    InvalidProfile => "invalid_profile",
    /// GitHub does not report the profile's `github.login` for its token.
    GithubLoginMismatch => "github_login_mismatch",
    /// The profile could not be read or written to the developer's secret.
    ProfileStoreFailed => "profile_store_failed",
    /// The developer's Paseo daemon Secret could not be read or written.
    PaseoStoreFailed => "paseo_store_failed",
    /// No saved launch exists for this owner, community, and agent.
    LaunchNotRegistered => "launch_not_registered",
    /// A saved launch could not be read or durably updated.
    LaunchStoreFailed => "launch_store_failed",
    /// An owner-start payload is not a signed mention of the requested agent.
    InvalidStart => "invalid_start",
    /// Client-side: the manager did not accept the request in time.
    ManagerUnavailable => "manager_unavailable",
    /// Client-side: the manager accepted the request but timed out before finishing.
    ManagerTimeout => "manager_timeout",
    /// Client-side: the provider could not connect or stay connected to the relay.
    RelayUnavailable => "relay_unavailable",

    // Work account & routing refusals.
    /// Work account routing is disabled on this Sandbox manager.
    WorkAccountRoutingDisabled => "work_account_routing_disabled",
    /// A routed worker starts only in a Buzz thread.
    WorkAccountNeedsThread => "work_account_needs_thread",
    /// A work account in the worker's list no longer exists.
    WorkAccountUnavailable => "work_account_unavailable",
    /// A work account in the worker's list belongs to another provider.
    WorkAccountProviderMismatch => "work_account_provider_mismatch",
    /// A work account in the worker's list was revoked.
    WorkAccountRevoked => "work_account_revoked",
    /// A work account in the worker's list is on hold or expired.
    WorkAccountOnHold => "work_account_on_hold",
    /// A work account in the worker's list has no enrolled sign-in.
    WorkAccountNotEnrolled => "work_account_not_enrolled",
    /// Every work account in the worker's list is at its usage limit.
    WorkAccountsExhausted => "work_accounts_exhausted",
    /// This manager cannot start this provider's work account yet.
    WorkAccountUnsupported => "work_account_unsupported",
    /// An agent-signed deploy names another relay spelling than the routed registration.
    WorkAccountRelayMismatch => "work_account_relay_mismatch",
    /// No ready pool account matches the worker's pool selection.
    WorkAccountsPoolUnavailable => "work_accounts_pool_unavailable",
    /// A subscription serves only its owner's requests.
    WorkAccountOwnerOnly => "work_account_owner_only",
    /// The work account is not cleared for the worker's data sensitivity tier.
    WorkAccountDataTierDenied => "work_account_data_tier_denied",
    /// Claude subscription routing is disabled on this manager.
    WorkAccountClaudeDisabled => "work_account_claude_disabled",
    /// ChatGPT subscription sign-in is disabled on this manager.
    WorkAccountCodexDisabled => "work_account_codex_disabled",
    /// Another thread has reserved the work account's runner.
    WorkAccountBusy => "work_account_busy",
    /// Work account routing changed while the thread was waiting.
    WorkAccountContinuationChanged => "work_account_continuation_changed",
    /// Connector access could not be verified on available Codex accounts.
    WorkAccountAppsUnknown => "work_account_apps_unknown",
    /// No available Codex account has all requested apps enabled and accessible.
    WorkAccountAppsMissing => "work_account_apps_missing",
    /// None of the owner's automatically routed accounts is ready.
    WorkAccountsAutoUnavailable => "work_accounts_auto_unavailable",
    /// Work account routing state could not be read or updated.
    WorkAccountStoreFailed => "work_account_store_failed",
    /// Work accounts feature is disabled on this manager.
    WorkAccountsDisabled => "work_accounts_disabled",
    /// Work accounts store could not be read or updated.
    WorkAccountsUnavailable => "work_accounts_unavailable",
    /// Work accounts store revision conflicted with a concurrent write.
    WorkAccountsConflict => "work_accounts_conflict",
    /// The work accounts request is invalid.
    InvalidWorkAccounts => "invalid_work_accounts",
    /// Owner already has the maximum number of work accounts.
    WorkAccountLimit => "work_account_limit",
    /// Account revoked, but an existing session has not stopped yet.
    WorkAccountRevokeIncomplete => "work_account_revoke_incomplete",
    /// Account saved, but hosted Paseo daemon refresh failed.
    WorkAccountDeliveryFailed => "work_account_delivery_failed",
    /// Work account sign-in runner could not be read or updated.
    WorkAccountRunnerFailed => "work_account_runner_failed",
    /// A sign-in runner for this account is already open.
    WorkAccountSigninRunning => "work_account_signin_running",
    /// Namespace quota prevented starting a sign-in runner.
    WorkAccountSigninQuota => "work_account_signin_quota",
    /// The sign-in attempt has ended.
    WorkAccountSigninClosed => "work_account_signin_closed",
    /// The sign-in runner is not waiting for an authorization code.
    WorkAccountSigninNoCode => "work_account_signin_no_code",
    /// A browser sign-in is open; cancel it from the browser flow.
    WorkAccountSigninBrowser => "work_account_signin_browser",
    /// Launch owner does not match the registered agent owner.
    LaunchOwnerMismatch => "launch_owner_mismatch",
    /// Connector access could not be verified.
    ConnectorAccessUnverified => "connector_access_unverified",

    // Gateway, mentions, shared tasks, deny-only, job-bind, and agent settings refusals.
    /// Hosted gateway enrollment or delegation could not be read; retry.
    GatewayUnavailable => "gateway_unavailable",
    /// Hosted gateway delegation cannot be verified until an agent is registered.
    GatewayUnverified => "gateway_unverified",
    /// Hosted gateway admission check requires a retry.
    GatewayRetry => "gateway_retry",
    /// Gateway key is not a posting member of the channel.
    GatewayNotMember => "gateway_not_member",
    /// Gateway key is not currently delegated by the owner.
    GatewayNotDelegated => "gateway_not_delegated",
    /// Shared task was refused by sharing policy or handoff budget.
    SharedTaskDenied => "shared_task_denied",
    /// Shared task authorization lookup failed temporarily; retry.
    SharedTaskRetry => "shared_task_retry",
    /// Shared task attempted to escalate after the session started.
    SharedAfterStart => "shared_after_start",
    /// Shared task handoff was already admitted.
    SharedHandoffDuplicate => "shared_handoff_duplicate",
    /// Deny-only execution is not configured on this manager.
    DenyOnlyUnconfigured => "deny_only_unconfigured",
    /// Deny-only profile could not be loaded.
    DenyOnlyProfile => "deny_only_profile",
    /// Deny-only allowlist could not be verified.
    DenyOnlyList => "deny_only_list",
    /// Job bind payload failed validation.
    JobBindInvalid => "job_bind_invalid",
    /// Launch attempt exceeded its turn timeout.
    LaunchTimeout => "launch_timeout",
    /// Launch failed without a more specific refusal code.
    LaunchFailed => "launch_failed",
    /// Mention retries were exhausted.
    RetryExhausted => "retry_exhausted",
    /// Automatic remote startup requires a channel thread.
    UnsupportedConversation => "unsupported_conversation",
    /// Launch delivery could not be confirmed.
    DeliveryUnconfirmed => "delivery_unconfirmed",
    /// Pilot private worker cannot participate in this operation.
    PrivateWorkerDenied => "private_worker_denied",
    /// Registered agent settings are not supported for editing.
    UnsupportedAgentSettings => "unsupported_agent_settings",
    /// Agent settings request payload is invalid.
    InvalidAgentSettings => "invalid_agent_settings",
    /// Agent registration could not be read or updated.
    AgentRegistrationUnavailable => "agent_registration_unavailable",
    /// Agent settings revision conflicted with a concurrent edit.
    AgentSettingsConflict => "agent_settings_conflict",
    /// Stored instructions exceed transport limits and could not be sent.
    StoredInstructionsUnavailable => "stored_instructions_unavailable",
    /// Agent instructions exceed the allowed byte size.
    InstructionsTooLarge => "instructions_too_large",

    // Swarm & delegation refusals.
    /// Swarm request payload or arguments are invalid.
    SwarmInvalid => "swarm_invalid",
    /// Swarm was not found.
    SwarmNotFound => "swarm_not_found",
    /// Swarm state changed concurrently; retry.
    SwarmConflict => "swarm_conflict",
    /// Owner reached maximum active swarms.
    SwarmCapacityExceeded => "swarm_capacity_exceeded",
    /// Swarm state or detail response exceeds storage/wire limits.
    SwarmTooLarge => "swarm_too_large",
    /// Swarm ID already exists with a different specification.
    SwarmExists => "swarm_exists",
    /// Swarm store could not be read or updated; retry.
    SwarmStoreFailed => "swarm_store_failed",
    /// Swarm worker trigger was not signed by the owner or delegated gateway.
    SwarmSignerMismatch => "swarm_signer_mismatch",
    /// Worker count exceeds manager limit per swarm.
    SwarmWorkerLimit => "swarm_worker_limit",
    /// Named worker roster was not found in the swarm.
    SwarmWorkerNotFound => "swarm_worker_not_found",
    /// Cannot add workers to a finished swarm.
    SwarmAlreadyFinished => "swarm_already_finished",
    /// Worker roster name already exists in this swarm.
    SwarmDuplicateRoster => "swarm_duplicate_roster",
    /// Worker trigger event ID already exists in this swarm.
    SwarmDuplicateTrigger => "swarm_duplicate_trigger",
    /// Builder workers claimed overlapping owned paths.
    SwarmOverlappingPaths => "swarm_overlapping_paths",
    /// Delegation request denied for this caller or scope.
    DelegationDenied => "delegation_denied",
    /// Delegation state could not be verified; retry.
    DelegationUnavailable => "delegation_unavailable",
    /// Sandbox is not ready yet.
    SandboxNotReady => "sandbox_not_ready",
    /// Pod has not been created yet.
    PodNotCreated => "pod_not_created",
    /// Namespace quota exceeded.
    QuotaExceeded => "quota_exceeded",

    // Paseo daemon secret & gateway custody failures.
    /// Daemon Secret contains non-UTF-8 data.
    InvalidSecret => "invalid_secret",
    /// Daemon Secret contains an unallowlisted key.
    UnsupportedSecretKey => "unsupported_secret_key",
    /// Daemon Secret pairing fields are missing or invalid.
    InvalidPairing => "invalid_pairing",
    /// Daemon GitHub read token format is invalid.
    InvalidGitReadToken => "invalid_git_read_token",
    /// Daemon via profile and vault token must be provided or cleared together.
    InvalidDaemonViaPair => "invalid_daemon_via_pair",
    /// Daemon credentials payload is invalid.
    InvalidDaemonCredentials => "invalid_daemon_credentials",
    /// OS randomness source failed.
    NoRandomness => "no_randomness",
    /// Paseo relay endpoint is invalid.
    InvalidRelayEndpoint => "invalid_relay_endpoint",
    /// Buzz relay URL is invalid.
    InvalidRelayUrl => "invalid_relay_url",
    /// Agent registrations could not be listed.
    RegistrationsUnavailable => "registrations_unavailable",
    /// Daemon Secret write revision is invalid.
    InvalidWriteRevision => "invalid_write_revision",
    /// Daemon Secret metadata lacked a resource version.
    MissingResourceVersion => "missing_resource_version",
    /// Hosted Paseo gateway has not been reserved yet.
    GatewayNotReserved => "gateway_not_reserved",
    /// Stored profile is not bound to the configured developer and owner.
    ProfileBindingMismatch => "profile_binding_mismatch",
    /// Reserved gateway changed concurrently during enrollment.
    GatewayReservationChanged => "gateway_reservation_changed",
    /// Profile is missing the expected login field.
    MissingLogin => "missing_login",
    /// Concurrent Kubernetes write conflict after retries.
    Conflict => "conflict",
    /// Too many Paseo daemons exist in the namespace.
    TooManyDaemons => "too_many_daemons",
    /// Daemon Secret metadata does not match the configured developer or owner.
    GatewayBindingMismatch => "gateway_binding_mismatch",
    /// Reading daemon gateway identities timed out.
    IdentityTimeout => "identity_timeout",
    /// No hosted Paseo daemon is enrolled yet.
    DaemonNotEnrolled => "daemon_not_enrolled",
    /// Gateway private key in the Secret is malformed.
    InvalidGatewayKey => "invalid_gateway_key",
    /// Adopted legacy gateway public key did not match the stored key.
    LegacyGatewayKeyMismatch => "legacy_gateway_key_mismatch",
    /// Gateway reservation Secret has unexpected keys or immutability.
    InvalidGatewayReservation => "invalid_gateway_reservation",
    /// Gateway Secret state annotation has an unknown value.
    InvalidGatewayState => "invalid_gateway_state",
    /// Legacy daemon Secret requires explicit operator adoption.
    LegacyGatewayAdoptionRequired => "legacy_gateway_adoption_required",
    /// Kubernetes API refused access (403).
    Forbidden => "forbidden",
    /// Target Kubernetes namespace was not found (404).
    NamespaceNotFound => "namespace_not_found",
    /// Kubernetes API rejected the request.
    Rejected => "rejected",
    /// Backend store or API is temporarily unavailable.
    Unavailable => "unavailable",
}

impl RefusalCode {
    /// Exact wire string spelling, preserving the peer's spelling for [`Self::Unknown`].
    pub fn as_str(&self) -> &str {
        match self {
            Self::Unknown(raw) => raw.as_str(),
            known => known.metric_label(),
        }
    }
}

impl fmt::Display for RefusalCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for RefusalCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for RefusalCode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = RefusalCode;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a non-empty snake_case refusal code string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                RefusalCode::parse(value).ok_or_else(|| E::custom("refusal code must not be empty"))
            }
        }

        deserializer.deserialize_str(Visitor)
    }
}

/// Definite manager refusal (`{"ok": false, "code": "...", "error": "..."}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedError {
    /// Stable machine-readable snake_case refusal code.
    pub code: RefusalCode,
    /// Safe human-readable refusal message.
    pub error: String,
    /// Optional retryability flag carried by routing and admission refusals.
    pub retryable: Option<bool>,
    /// Optional earliest reset timestamp (Unix seconds) for exhausted accounts.
    pub resets_at: Option<u64>,
    /// Optional flag indicating the session is still ending while restore waits.
    pub restoring: Option<bool>,
}

/// Indeterminate-write refusal (`{"ok": false, "write_indeterminate": true}`,
/// optionally accompanied by `code` and `error` when classified).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndeterminateError {
    /// Optional refusal code when the write failure was also classified.
    pub code: Option<RefusalCode>,
    /// Optional safe human-readable message.
    pub error: Option<String>,
}

/// Manager refusal body carried inside a terminal reply (`ok: false`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagerError {
    /// Definite refusal with a typed [`RefusalCode`].
    Refused(RefusedError),
    /// A write whose commit outcome could not be confirmed on the manager side.
    Indeterminate(IndeterminateError),
}

impl ManagerError {
    /// Construct a standard refusal (`{"ok": false, "code": ..., "error": ...}`).
    pub fn new(code: RefusalCode, error: impl Into<String>) -> Self {
        Self::Refused(RefusedError {
            code,
            error: error.into(),
            retryable: None,
            resets_at: None,
            restoring: None,
        })
    }

    /// Construct a bare indeterminate-write refusal
    /// (`{"ok": false, "write_indeterminate": true}`).
    pub fn indeterminate() -> Self {
        Self::Indeterminate(IndeterminateError::default())
    }

    /// Construct an indeterminate-write refusal carrying a code and message
    /// (`{"ok": false, "code": ..., "error": ..., "write_indeterminate": true}`).
    pub fn indeterminate_with(code: RefusalCode, error: impl Into<String>) -> Self {
        Self::Indeterminate(IndeterminateError {
            code: Some(code),
            error: Some(error.into()),
        })
    }

    /// Decode a wire reply value into a [`ManagerError`] when it carries a
    /// structured refusal (`ok: false` with a code or `write_indeterminate: true`).
    pub fn from_reply_value(value: &serde_json::Value) -> Option<Self> {
        Self::deserialize(value).ok()
    }

    /// Decode the refusal code a wire reply value carries, if any.
    pub fn reply_code(value: &serde_json::Value) -> Option<RefusalCode> {
        Self::from_reply_value(value).and_then(Self::into_code)
    }

    /// Borrow the refusal code, if present.
    pub fn code(&self) -> Option<&RefusalCode> {
        match self {
            Self::Refused(refused) => Some(&refused.code),
            Self::Indeterminate(indet) => indet.code.as_ref(),
        }
    }

    /// Consume this error and return its refusal code, if present.
    pub fn into_code(self) -> Option<RefusalCode> {
        match self {
            Self::Refused(refused) => Some(refused.code),
            Self::Indeterminate(indet) => indet.code,
        }
    }

    /// Borrow the refusal message text, if present and non-empty.
    pub fn error_message(&self) -> Option<&str> {
        match self {
            Self::Refused(refused) => (!refused.error.is_empty()).then_some(refused.error.as_str()),
            Self::Indeterminate(indet) => {
                indet.error.as_deref().filter(|message| !message.is_empty())
            }
        }
    }

    /// Optional retryability flag on a definite refusal.
    pub fn is_retryable(&self) -> Option<bool> {
        match self {
            Self::Refused(refused) => refused.retryable,
            Self::Indeterminate(_) => None,
        }
    }

    /// Optional earliest reset timestamp on a definite refusal.
    pub fn resets_at(&self) -> Option<u64> {
        match self {
            Self::Refused(refused) => refused.resets_at,
            Self::Indeterminate(_) => None,
        }
    }

    /// Whether the reply flagged `restoring: true`.
    pub fn is_restoring(&self) -> bool {
        matches!(
            self,
            Self::Refused(RefusedError {
                restoring: Some(true),
                ..
            })
        )
    }

    /// Serialize to a [`serde_json::Value`] matching the exact wire refusal shape.
    pub fn to_value(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert("ok".to_owned(), serde_json::Value::Bool(false));
        match self {
            Self::Refused(refused) => {
                map.insert(
                    "code".to_owned(),
                    serde_json::Value::String(refused.code.as_str().to_owned()),
                );
                map.insert(
                    "error".to_owned(),
                    serde_json::Value::String(refused.error.clone()),
                );
                if let Some(retryable) = refused.retryable {
                    map.insert("retryable".to_owned(), serde_json::Value::Bool(retryable));
                }
                if let Some(resets_at) = refused.resets_at {
                    map.insert("resets_at".to_owned(), serde_json::Value::from(resets_at));
                }
                if let Some(restoring) = refused.restoring {
                    map.insert("restoring".to_owned(), serde_json::Value::Bool(restoring));
                }
            }
            Self::Indeterminate(indet) => {
                if let Some(code) = &indet.code {
                    map.insert(
                        "code".to_owned(),
                        serde_json::Value::String(code.as_str().to_owned()),
                    );
                }
                if let Some(error) = &indet.error {
                    map.insert("error".to_owned(), serde_json::Value::String(error.clone()));
                }
                map.insert(
                    "write_indeterminate".to_owned(),
                    serde_json::Value::Bool(true),
                );
            }
        }
        serde_json::Value::Object(map)
    }
}

impl Serialize for ManagerError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self {
            Self::Refused(refused) => {
                let len = 3
                    + usize::from(refused.retryable.is_some())
                    + usize::from(refused.resets_at.is_some())
                    + usize::from(refused.restoring.is_some());
                let mut map = serializer.serialize_map(Some(len))?;
                map.serialize_entry("ok", &false)?;
                map.serialize_entry("code", &refused.code)?;
                map.serialize_entry("error", &refused.error)?;
                if let Some(retryable) = refused.retryable {
                    map.serialize_entry("retryable", &retryable)?;
                }
                if let Some(resets_at) = refused.resets_at {
                    map.serialize_entry("resets_at", &resets_at)?;
                }
                if let Some(restoring) = refused.restoring {
                    map.serialize_entry("restoring", &restoring)?;
                }
                map.end()
            }
            Self::Indeterminate(indet) => {
                let len =
                    2 + usize::from(indet.code.is_some()) + usize::from(indet.error.is_some());
                let mut map = serializer.serialize_map(Some(len))?;
                map.serialize_entry("ok", &false)?;
                if let Some(code) = &indet.code {
                    map.serialize_entry("code", code)?;
                }
                if let Some(error) = &indet.error {
                    map.serialize_entry("error", error)?;
                }
                map.serialize_entry("write_indeterminate", &true)?;
                map.end()
            }
        }
    }
}

#[derive(Deserialize)]
struct WireReplyHeader {
    ok: bool,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    write_indeterminate: bool,
    #[serde(default)]
    retryable: Option<bool>,
    #[serde(default)]
    resets_at: Option<u64>,
    #[serde(default)]
    restoring: Option<bool>,
}

impl<'de> Deserialize<'de> for ManagerError {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match WireReplyHeader::deserialize(deserializer)?.into_status() {
            ReplyStatus::Refused(error) => Ok(error),
            ReplyStatus::Ok => Err(serde::de::Error::custom(
                "expected ok: false for ManagerError",
            )),
            ReplyStatus::UncodedError { .. } => {
                Err(serde::de::Error::custom("missing or empty refusal code"))
            }
        }
    }
}

/// Typed envelope header for any manager reply (`ok: true` or a refusal),
/// parsed once at the boundary without probing untyped JSON keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyStatus {
    /// Reply reported `"ok": true`.
    Ok,
    /// Reply reported `"ok": false` with a typed [`ManagerError`].
    Refused(ManagerError),
    /// Reply reported `"ok": false` without a refusal code (legacy/uncoded error).
    UncodedError {
        /// Human-readable error message, if present.
        error: String,
    },
}

impl ReplyStatus {
    /// Parse a reply JSON value into a typed [`ReplyStatus`].
    pub fn from_value(value: &serde_json::Value) -> Option<Self> {
        WireReplyHeader::deserialize(value)
            .ok()
            .map(WireReplyHeader::into_status)
    }
}

impl WireReplyHeader {
    fn into_status(self) -> ReplyStatus {
        if self.ok {
            return ReplyStatus::Ok;
        }
        let code = self.code.as_deref().and_then(RefusalCode::parse);
        if self.write_indeterminate {
            return ReplyStatus::Refused(ManagerError::Indeterminate(IndeterminateError {
                code,
                error: self.error.filter(|msg| !msg.is_empty()),
            }));
        }
        let error = self.error.unwrap_or_default();
        match code {
            Some(code) => ReplyStatus::Refused(ManagerError::Refused(RefusedError {
                code,
                error,
                retryable: self.retryable,
                resets_at: self.resets_at,
                restoring: self.restoring,
            })),
            None => ReplyStatus::UncodedError { error },
        }
    }
}
