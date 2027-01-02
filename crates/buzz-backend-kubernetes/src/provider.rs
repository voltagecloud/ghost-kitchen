//! The provider protocol operations (spec §Provider Protocol), shared by the
//! stdin/stdout binary and the in-cluster session manager
//! (`buzz-sandbox-reaper serve`, §Relay transport).

use crate::wire::{self, Request, Response};
use crate::{client, cluster, config, env, identity, naming, reconcile, sandbox};

pub use crate::sandbox::{
    stop_named, stop_named_generation, DeployedSandbox, Options as SandboxOptions, StopState,
    SwarmMeta, RECOVERY_BUDGET_SECS,
};

/// The provider a shared-compute agent resolves to. Refused here as the
/// spec's backstop: a mesh agent runs on the relay's compute, so deploying it
/// as a pod would create a second, contending consumer of the same agent
/// identity (`:214-219`).
const RELAY_MESH_PROVIDER: &str = "relay-mesh";

type Admit =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), wire::ProviderError>> + Send>>;

/// A check the managed target runs at credential admission: after the new
/// generation's Sandbox exists, and before its launch Secret is written. A
/// launch whose routed credential can be revoked carries one, so revocation
/// and a new generation's admission cannot both succeed unobserved: the
/// gate reads the account store after the Sandbox is visible, and revocation
/// lists Sandboxes after its store write (`docs/work-account-routing.md`
/// §Revocation and new generations). An error refuses the launch before any credential is stored.
#[derive(Clone)]
pub struct CredentialGate(std::sync::Arc<dyn Fn() -> Admit + Send + Sync>);

impl CredentialGate {
    pub fn new<F, Fut>(check: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), wire::ProviderError>> + Send + 'static,
    {
        Self(std::sync::Arc::new(move || Box::pin(check())))
    }

    pub(crate) async fn admit(&self) -> Result<(), wire::ProviderError> {
        (self.0)().await
    }
}

impl std::fmt::Debug for CredentialGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CredentialGate")
    }
}

/// Where an operation gets its cluster client and namespace.
// One `Target` exists per request, so boxing `Managed` would save nothing.
#[allow(clippy::large_enum_variant)]
pub enum Target {
    /// The caller's kubeconfig (`provider_config.context`) and
    /// `provider_config.namespace`, as the desktop runs this provider.
    Kubeconfig,
    /// The in-cluster session manager (§Relay transport): its own client, the
    /// namespace it derived from the verified owner, and the agent and owner
    /// it verified. These replace `provider_config.namespace` and
    /// `identity_policy`, so a request cannot choose them, and only Sandbox
    /// sessions are allowed.
    Managed {
        client: kube::Client,
        namespace: String,
        agent: nostr::PublicKey,
        owner: nostr::PublicKey,
        /// `provider_config` fields the manager sets on every request, such
        /// as `image` and `pod_options`. They replace the request's own.
        defaults: serde_json::Map<String, serde_json::Value>,
        /// Launch environment the manager sets for the owner's developer, such
        /// as the profile and checkpoint location. It replaces the request's
        /// own values for these keys.
        env: std::collections::BTreeMap<String, String>,
        /// Run at credential admission of every generation this operation
        /// binds. Set by the manager's routed delivery.
        gate: Option<CredentialGate>,
    },
    /// Same as [`Target::Managed`], sharing immutable defaults via `Arc`
    /// (copy-on-write on mutation) to avoid cloning the manager's defaults map
    /// on every launch.
    ManagedShared {
        client: kube::Client,
        namespace: String,
        agent: nostr::PublicKey,
        owner: nostr::PublicKey,
        defaults: std::sync::Arc<serde_json::Map<String, serde_json::Value>>,
        env: std::collections::BTreeMap<String, String>,
        gate: Option<CredentialGate>,
    },
}

/// Read-only view over either managed [`Target`] variant.
pub struct ManagedRef<'a> {
    pub client: &'a kube::Client,
    pub namespace: &'a str,
    pub agent: nostr::PublicKey,
    pub owner: nostr::PublicKey,
    pub defaults: &'a serde_json::Map<String, serde_json::Value>,
    pub env: &'a std::collections::BTreeMap<String, String>,
    pub gate: Option<&'a CredentialGate>,
}

enum DefaultsMut<'a> {
    Owned(&'a mut serde_json::Map<String, serde_json::Value>),
    Shared(&'a mut std::sync::Arc<serde_json::Map<String, serde_json::Value>>),
}

/// Mutable view over either managed [`Target`] variant; defaults mutate
/// copy-on-write when backed by [`Target::ManagedShared`].
pub struct ManagedMut<'a> {
    pub client: &'a kube::Client,
    pub namespace: &'a str,
    pub agent: nostr::PublicKey,
    pub owner: nostr::PublicKey,
    defaults: DefaultsMut<'a>,
    pub env: &'a mut std::collections::BTreeMap<String, String>,
    pub gate: &'a mut Option<CredentialGate>,
}

impl ManagedMut<'_> {
    pub fn defaults(&self) -> &serde_json::Map<String, serde_json::Value> {
        match &self.defaults {
            DefaultsMut::Owned(map) => map,
            DefaultsMut::Shared(arc) => arc,
        }
    }

    pub fn defaults_mut(&mut self) -> &mut serde_json::Map<String, serde_json::Value> {
        match &mut self.defaults {
            DefaultsMut::Owned(map) => map,
            DefaultsMut::Shared(arc) => std::sync::Arc::make_mut(arc),
        }
    }

    pub fn defaults_and_env_mut(
        &mut self,
    ) -> (
        &mut serde_json::Map<String, serde_json::Value>,
        &mut std::collections::BTreeMap<String, String>,
    ) {
        let defaults = match &mut self.defaults {
            DefaultsMut::Owned(map) => &mut **map,
            DefaultsMut::Shared(arc) => std::sync::Arc::make_mut(arc),
        };
        (defaults, self.env)
    }
}

struct Confined {
    sandbox: Option<sandbox::Options>,
    journal_env: Option<crate::job_journal::TrustedJournalEnv>,
}

impl std::fmt::Debug for Confined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Confined")
            .field("has_sandbox", &self.sandbox.is_some())
            .field("has_journal_env", &self.journal_env.is_some())
            .finish()
    }
}

/// Fields a managed target decides itself, so its defaults cannot set them.
const MANAGED_FIELDS: &[&str] = &[
    "context",
    "namespace",
    "identity_policy",
    "sandbox",
    "claude_account",
    "claude_account_volume",
    "gemini_account",
    "codex_account",
    "grok_account",
];

/// Validate a managed target's `provider_config` defaults: no field the
/// manager derives per request, and a complete configuration once those are
/// added, including a digest-pinned `image`.
pub fn check_managed_defaults(
    defaults: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    if let Some(field) = MANAGED_FIELDS.iter().find(|f| defaults.contains_key(**f)) {
        return Err(format!(
            "the session manager derives provider_config.{field} itself"
        ));
    }
    let mut config = defaults.clone();
    config.insert("namespace".into(), "defaults-check".into());
    config::parse(&serde_json::Value::Object(config)).map(|_| ())
}

/// The refusals a Sandbox `deploy` or `stop` makes before any cluster
/// contact: the `sandbox` scope's shape and the approved `identity_policy`.
/// A provider that forwards the request (`buzz-backend-relay`) runs them
/// first, so a request that would be refused never leaves the machine.
pub fn check_sandbox_request(request: &wire::DeployRequest) -> Result<(), wire::ProviderError> {
    check_sandbox_scope(&request.provider_config)?;
    identity::check(request, true)?;
    Ok(())
}

/// Validate a concrete channel and thread scope before accepting a managed start.
pub fn check_sandbox_scope(config: &serde_json::Value) -> Result<(), String> {
    sandbox::Options::parse(config)?.ok_or("the session manager starts Sandbox sessions only")?;
    Ok(())
}

impl Target {
    /// Borrow the managed target fields, whether owned or `Arc`-shared.
    pub fn as_managed(&self) -> Option<ManagedRef<'_>> {
        match self {
            Target::Kubeconfig => None,
            Target::Managed {
                client,
                namespace,
                agent,
                owner,
                defaults,
                env,
                gate,
            } => Some(ManagedRef {
                client,
                namespace,
                agent: *agent,
                owner: *owner,
                defaults,
                env,
                gate: gate.as_ref(),
            }),
            Target::ManagedShared {
                client,
                namespace,
                agent,
                owner,
                defaults,
                env,
                gate,
            } => Some(ManagedRef {
                client,
                namespace,
                agent: *agent,
                owner: *owner,
                defaults,
                env,
                gate: gate.as_ref(),
            }),
        }
    }

    /// Mutably borrow the managed target fields, whether owned or `Arc`-shared.
    pub fn as_managed_mut(&mut self) -> Option<ManagedMut<'_>> {
        match self {
            Target::Kubeconfig => None,
            Target::Managed {
                client,
                namespace,
                agent,
                owner,
                defaults,
                env,
                gate,
            } => Some(ManagedMut {
                client,
                namespace,
                agent: *agent,
                owner: *owner,
                defaults: DefaultsMut::Owned(defaults),
                env,
                gate,
            }),
            Target::ManagedShared {
                client,
                namespace,
                agent,
                owner,
                defaults,
                env,
                gate,
            } => Some(ManagedMut {
                client,
                namespace,
                agent: *agent,
                owner: *owner,
                defaults: DefaultsMut::Shared(defaults),
                env,
                gate,
            }),
        }
    }

    pub(crate) fn strip_enrolled_logins(request: &mut wire::DeployRequest) {
        // Only a managed target can supply an enrolled login or a verified
        // workflow draft scope.
        for name in [
            crate::GEMINI_LAUNCH_LOGIN,
            crate::GROK_LAUNCH_LOGIN,
            crate::CODEX_LAUNCH_TOKEN,
            crate::CODEX_LAUNCH_GRANT,
            crate::CODEX_RUNNER,
            crate::CLAUDE_LAUNCH_TOKEN,
            crate::CLAUDE_RUNNER,
            buzz_sdk::isolation::JOB_WORKFLOW_DRAFT_ENV,
            buzz_sdk::isolation::JOB_WORKFLOW_PROPOSAL_ENV,
        ] {
            if let Some(launch) = &mut request.agent.launch {
                launch.env.remove(name);
                launch.policy_env.remove(name);
            }
            request.agent.env_vars.remove(name);
        }
    }

    fn apply_managed_confine(
        namespace: &str,
        agent: nostr::PublicKey,
        owner: nostr::PublicKey,
        defaults: &serde_json::Map<String, serde_json::Value>,
        request: &mut wire::DeployRequest,
        extend_user_env: impl FnOnce(&mut std::collections::BTreeMap<String, String>),
    ) -> Result<sandbox::Options, wire::ProviderError> {
        // The harness starts job reporting when it sees a socket setting.
        // Clear every request tier so reporting stays off unless the manager opts in.
        let keep = |key: &String, _: &mut String| {
            !key.starts_with(sandbox::JOB_EVENT_PREFIX) && !key.starts_with("BUZZ_CODER_")
        };
        request.agent.env_vars.retain(keep);
        let user_env = if let Some(launch) = &mut request.agent.launch {
            launch.env.retain(keep);
            launch.policy_env.retain(keep);
            &mut launch.env
        } else {
            &mut request.agent.env_vars
        };
        extend_user_env(user_env);
        // Manager-only metadata and raw ingest token material must never enter
        // the Pod's `envFrom` Secret.
        user_env.remove(crate::job_journal::PIN);
        user_env.remove(crate::job_journal::ISOLATED);
        user_env.remove(crate::job_journal::INGEST_TOKEN_DATA);
        user_env.remove(crate::job_journal::INGEST_TOKEN);
        user_env.remove(crate::job_journal::PRIOR_PIN);
        user_env.remove(crate::job_journal::PRIOR_SESSION);
        user_env.remove(crate::job_journal::PRIOR_ATTEMPT);
        user_env.remove(crate::job_journal::PRIOR_CHECKPOINT_KEY);
        let config = request
            .provider_config
            .as_object_mut()
            .ok_or("provider_config must be an object")?;
        // Only managed defaults (or manager routing / deny-only) may select a
        // ServiceAccount or EKS IRSA projection; never the wire request.
        config.remove("service_account");
        if let Some(options) = config
            .get_mut("pod_options")
            .and_then(serde_json::Value::as_object_mut)
        {
            options.remove("eks_irsa");
            options.remove("brain_reader_accounts");
            options.remove("host_users");
            options.remove("seccomp_localhost_profile");
            options.remove("proc_mount");
            options.remove("shm_size_limit");
        }
        // Only the manager's routing selects an enrolled account volume.
        config.remove("claude_account");
        config.remove("claude_account_volume");
        config.remove("gemini_account");
        config.remove("codex_account");
        config.remove("grok_account");
        for (key, value) in defaults {
            config.insert(key.clone(), value.clone());
        }
        config.remove("context");
        config.insert("namespace".into(), namespace.into());
        config.insert(
            "identity_policy".into(),
            serde_json::json!({"agent_pubkey": agent.to_hex(), "owner_pubkey": owner.to_hex()}),
        );
        let scope = sandbox::Options::parse(&request.provider_config)?
            .ok_or("the session manager starts Sandbox sessions only")?;
        Ok(scope)
    }

    /// Strip enrolled logins and apply the managed target's launch policy
    /// (borrowing `self`, cloning `env`).
    fn confine(&self, request: &mut wire::DeployRequest) -> Result<Confined, wire::ProviderError> {
        Self::strip_enrolled_logins(request);
        let Some(managed) = self.as_managed() else {
            return Ok(Confined {
                sandbox: None,
                journal_env: None,
            });
        };
        let journal_env = crate::job_journal::TrustedJournalEnv::from_env_ref(managed.env);
        let scope = Self::apply_managed_confine(
            managed.namespace,
            managed.agent,
            managed.owner,
            managed.defaults,
            request,
            |user_env| {
                for (k, v) in managed.env {
                    user_env.insert(k.clone(), v.clone());
                }
            },
        )?;
        Ok(Confined {
            sandbox: Some(scope),
            journal_env: Some(journal_env),
        })
    }

    /// Strip enrolled logins and apply the managed target's launch policy,
    /// moving `env` entries out of `self` without cloning them.
    fn confine_owned(
        &mut self,
        request: &mut wire::DeployRequest,
    ) -> Result<Confined, wire::ProviderError> {
        Self::strip_enrolled_logins(request);
        let Some(managed) = self.as_managed_mut() else {
            return Ok(Confined {
                sandbox: None,
                journal_env: None,
            });
        };
        let journal_env = crate::job_journal::TrustedJournalEnv::extract_from_env(managed.env);
        let env = std::mem::take(managed.env);
        let scope = Self::apply_managed_confine(
            managed.namespace,
            managed.agent,
            managed.owner,
            managed.defaults(),
            request,
            |user_env| {
                user_env.extend(env);
            },
        )?;
        Ok(Confined {
            sandbox: Some(scope),
            journal_env: Some(journal_env),
        })
    }

    async fn client(&self, cfg: &config::ProviderConfig) -> Result<kube::Client, String> {
        match self {
            Target::Kubeconfig => client::connect(cfg.context.as_deref()).await,
            Target::Managed { client, .. } | Target::ManagedShared { client, .. } => {
                Ok(client.clone())
            }
        }
    }
}

/// Local identity preflight; never connects to Kubernetes or forwards secrets.
pub fn check_identity(input: &str) -> Response {
    let request: Request = match serde_json::from_str(input) {
        Ok(request) => request,
        Err(_) => return Response::error("invalid identity preflight request"),
    };
    let Request::Deploy(request) = request else {
        return Response::error("identity preflight requires a deploy request");
    };
    match identity::check(&request, true) {
        Ok(identity) => Response::identity_checked(identity.pod_name()),
        Err(error) => Response::error(error),
    }
}

/// Produce the single response for one stdin request, against the caller's
/// kubeconfig. Separated from `main` so the whole dispatch is testable
/// without a process.
pub fn respond(input: &str) -> Response {
    // Parsed as raw JSON first: the relay-mesh refusal MUST see the wire
    // value, and `AgentPayload` deliberately does not carry `provider`.
    let raw: serde_json::Value = match serde_json::from_str(input) {
        Ok(value) => value,
        Err(e) => return Response::error(format!("request is not valid JSON: {e}")),
    };
    match parse(&raw) {
        Ok(Request::Info) => Response::info(),
        Ok(request) => match runtime() {
            Ok(runtime) => runtime.block_on(run(request, &Target::Kubeconfig)),
            Err(e) => Response::error(e),
        },
        Err(refusal) => refusal,
    }
}

/// Parse a request from its raw JSON, refusing a relay-mesh agent first.
/// Accepts either an owned `Value` or `&Value` to avoid cloning the DOM.
pub fn parse(raw: impl std::borrow::Borrow<serde_json::Value>) -> Result<Request, Response> {
    let raw = raw.borrow();
    if let Some(refusal) = refuse_relay_mesh(raw) {
        return Err(Response::error(refusal));
    }
    <Request as serde::Deserialize>::deserialize(raw)
        .map_err(|e| Response::error(format!("could not understand the request: {e}")))
}

/// Run one request to its single response.
pub async fn run(request: Request, target: &Target) -> Response {
    match request {
        Request::Info => Response::info(),
        Request::Deploy(mut deploy) => match target.confine(&mut deploy) {
            Ok(confined) => {
                match deploy_agent(&deploy, target, confined, None::<&mut NoObserver>).await {
                    Ok((agent_id, _)) => Response::deployed(agent_id),
                    Err(e) => Response::failed(e),
                }
            }
            Err(e) => Response::failed(e),
        },
        Request::Stop(mut stop) => match target.confine(&mut stop) {
            Ok(confined) => match stop_session(&stop, target, confined.sandbox).await {
                Ok((agent_id, state)) => Response::stopped(agent_id, state),
                Err(e) => Response::failed(e),
            },
            Err(e) => Response::failed(e),
        },
    }
}

/// Run one request consuming `target` so its managed `env` moves without cloning.
pub async fn run_owned(request: Request, target: Target) -> Response {
    run_observed_detailed(request, target, None::<&mut NoObserver>)
        .await
        .0
}

/// A managed mention can journal its exact launch before the cancellable Pod wait.
/// This hook is local to the manager, never supplied through the wire request.
pub trait BindObserver: Send {
    fn record<'a>(
        &'a mut self,
        sandbox: &'a kube::core::DynamicObject,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), wire::ProviderError>> + Send + 'a>,
    >;
}

/// Zero-sized no-op [`BindObserver`] for unobserved launches.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoObserver;

impl BindObserver for NoObserver {
    fn record<'a>(
        &'a mut self,
        _sandbox: &'a kube::core::DynamicObject,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), wire::ProviderError>> + Send + 'a>,
    > {
        Box::pin(std::future::ready(Ok(())))
    }
}

pub async fn run_observed<O: BindObserver>(
    request: Request,
    target: Target,
    observer: Option<&mut O>,
) -> Response {
    run_observed_detailed(request, target, observer).await.0
}

/// Like [`run_observed`], additionally returning the bound Sandbox's exact
/// generation and Pod UID when a Sandbox deploy succeeded.
pub async fn run_observed_detailed<O: BindObserver>(
    request: Request,
    mut target: Target,
    observer: Option<&mut O>,
) -> (Response, Option<DeployedSandbox>) {
    match request {
        Request::Info => (Response::info(), None),
        Request::Deploy(mut deploy) => match target.confine_owned(&mut deploy) {
            Ok(confined) => match deploy_agent(&deploy, &target, confined, observer).await {
                Ok((agent_id, deployed)) => (Response::deployed(agent_id), deployed),
                Err(e) => (Response::failed(e), None),
            },
            Err(e) => (Response::failed(e), None),
        },
        Request::Stop(mut stop) => match target.confine_owned(&mut stop) {
            Ok(confined) => match stop_session(&stop, &target, confined.sandbox).await {
                Ok((agent_id, state)) => (Response::stopped(agent_id, state), None),
                Err(e) => (Response::failed(e), None),
            },
            Err(e) => (Response::failed(e), None),
        },
    }
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("could not start the runtime: {e}"))
}

/// End one Sandbox session. Refusals (identity, scope) precede any cluster
/// contact, exactly as for `deploy`.
async fn stop_session(
    request: &wire::DeployRequest,
    target: &Target,
    confined_scope: Option<sandbox::Options>,
) -> Result<(String, sandbox::StopState), wire::ProviderError> {
    let cfg = config::parse(&request.provider_config)?;
    let scope = match confined_scope {
        Some(scope) => scope,
        None => sandbox::Options::parse(&request.provider_config)?
            .ok_or("stop requires provider_config.sandbox")?,
    };
    let identity = identity::check(request, true)?;
    let owner = request
        .agent
        .launch
        .as_ref()
        .and_then(|launch| launch.owner_pubkey.as_deref())
        .ok_or("Sandbox requires a verified launch owner")?;
    let client = target.client(&cfg).await?;
    sandbox::stop(client, &identity, &cfg.namespace, &scope, owner).await
}

/// Refuse a shared-compute agent, reading the **raw wire value**.
///
/// Trimmed before comparing: the desktop's own layers disagree about padding
/// (`relay_mesh.rs:17` and `effective_config/mod.rs:46` trim; the deploy guard
/// at `agents_deploy.rs:116` did not), and `non_blank` preserves surrounding
/// whitespace on a non-blank value. A backstop that shares its bypass with the
/// layer it backs is not a backstop.
fn refuse_relay_mesh(raw: &serde_json::Value) -> Option<String> {
    let provider = raw.get("agent")?.get("provider")?.as_str()?;
    (provider.trim() == RELAY_MESH_PROVIDER).then(|| {
        "deploy refused: this agent is configured for shared compute \
         (relay-mesh), which runs on the relay rather than in a pod. \
         Switch the agent to a local runtime before deploying it to \
         Kubernetes."
            .to_string()
    })
}

/// Run one deploy to a terminal outcome.
async fn deploy_agent<O: BindObserver>(
    request: &wire::DeployRequest,
    target: &Target,
    confined: Confined,
    observer: Option<&mut O>,
) -> Result<(String, Option<DeployedSandbox>), wire::ProviderError> {
    let cfg = config::parse(&request.provider_config)?;
    let sandbox = match confined.sandbox {
        Some(scope) => Some(scope),
        None => sandbox::Options::parse(&request.provider_config)?,
    };
    // Identity before any cluster contact: a malformed nsec is a refusal, not
    // a failed connection (§Deploy State Machine step 0).
    let identity = identity::check(request, sandbox.is_some())?;

    // One generation for this operation's first attempt; the reconciler mints
    // its own per attempt and restamps the correlator to match.
    let env = env::build_env(
        &request.agent,
        env::AuthoritativeInputs {
            generation: &naming::new_generation(),
            inactivity_seconds: cfg.inactivity_seconds,
        },
    )?;

    let client = target.client(&cfg).await?;
    if let Some(scope) = sandbox {
        let owner = request
            .agent
            .launch
            .as_ref()
            .and_then(|launch| launch.owner_pubkey.as_deref())
            .ok_or("Sandbox requires a verified launch owner")?;
        let gate = target.as_managed().and_then(|managed| managed.gate);
        let journal = crate::job_journal::Journal::resolve(
            target,
            confined.journal_env.as_ref(),
            &cfg,
            &scope,
            &env,
        )?;
        let deployed = sandbox::deploy_gated(
            client,
            &identity,
            &cfg,
            &scope,
            owner,
            env,
            sandbox::Admission {
                gate,
                observer,
                journal,
            },
        )
        .await?;
        let name = deployed.name.clone();
        return Ok((name, Some(deployed)));
    }
    let substrate = cluster::Cluster::new(client, &cfg.namespace);
    Ok((
        reconcile::deploy(&substrate, &identity, &cfg, env).await?,
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error_of(response: &Response) -> String {
        let json = serde_json::to_value(response).unwrap();
        assert_eq!(json["ok"], false, "expected a refusal: {json}");
        json["error"].as_str().unwrap().to_string()
    }

    /// The spec's backstop for the relay-mesh MUST. The desktop refuses first
    /// (`agents_deploy.rs:116`); this is the layer that owes the obligation.
    #[test]
    fn refuses_a_relay_mesh_agent() {
        let request = r#"{"op":"deploy","agent":{
            "relay_url":"wss://r","private_key_nsec":"nsec1x","provider":"relay-mesh"},
            "provider_config":{"namespace":"ns"}}"#;
        assert!(error_of(&respond(request)).contains("relay-mesh"));
    }

    /// Padding must not bypass the backstop. Reachable by construction:
    /// `GlobalConfig.provider` is a bare `Option<String>` with no trim on
    /// write, and `non_blank` rejects whitespace-only while preserving
    /// surrounding whitespace on everything else.
    #[test]
    fn refuses_a_padded_relay_mesh_agent() {
        let request = r#"{"op":"deploy","agent":{
            "relay_url":"wss://r","private_key_nsec":"nsec1x","provider":"  relay-mesh  "},
            "provider_config":{"namespace":"ns"}}"#;
        assert!(error_of(&respond(request)).contains("relay-mesh"));
    }

    /// The refusal must not fire on a normal agent — a guard that refuses
    /// everything passes its own test and ships a provider that deploys
    /// nothing.
    #[test]
    fn does_not_refuse_a_normal_provider() {
        let raw: serde_json::Value =
            serde_json::from_str(r#"{"agent":{"provider":"openai"}}"#).unwrap();
        assert!(refuse_relay_mesh(&raw).is_none());
        // …nor when the field is absent entirely, which is the common case:
        // `AgentPayload` does not carry `provider`.
        let bare: serde_json::Value = serde_json::from_str(r#"{"agent":{}}"#).unwrap();
        assert!(refuse_relay_mesh(&bare).is_none());
    }

    /// Malformed input still produces exactly one conforming response.
    #[test]
    fn malformed_input_is_an_in_band_error() {
        assert!(error_of(&respond("not json")).contains("valid JSON"));
        assert!(error_of(&respond(r#"{"op":"undeploy"}"#)).contains("understand"));
    }

    /// `info` answers without touching a cluster — it is what the desktop
    /// calls to render the config form, before any kubeconfig exists.
    #[test]
    fn info_answers_with_the_protocol_version_and_schema() {
        let json = serde_json::to_value(respond(r#"{"op":"info"}"#)).unwrap();
        assert_eq!(json["ok"], true);
        assert_eq!(json["protocol_version"], wire::PROTOCOL_VERSION);
        assert!(json["config_schema"]["properties"]["namespace"].is_object());
        assert_eq!(
            json["ops"],
            serde_json::json!(["info", "deploy", "stop", "recover"])
        );
    }

    /// `stop` is gated like a preflight: no approved identity policy, no
    /// cluster contact.
    #[test]
    fn stop_requires_sandbox_scope_and_identity_policy_before_cluster_contact() {
        use nostr::nips::nip19::ToBech32;
        let agent = nostr::Keys::generate();
        let mut request = serde_json::json!({
            "op": "stop",
            "agent": {"relay_url": "wss://example.invalid",
                "private_key_nsec": agent.secret_key().to_bech32().unwrap()},
            "provider_config": {"namespace": "test",
                "image": format!("example.invalid/pilot@sha256:{}", "a".repeat(64))}
        });
        assert!(error_of(&respond(&request.to_string())).contains("provider_config.sandbox"));
        request["provider_config"]["sandbox"] = serde_json::json!({
            "channel_id": uuid::Uuid::new_v4().to_string(), "thread_root": "a".repeat(64)
        });
        assert!(error_of(&respond(&request.to_string())).contains("identity_policy"));
    }

    #[test]
    fn identity_policy_refusal_precedes_cluster_connection_and_hides_secrets() {
        use nostr::nips::nip19::ToBech32;
        let agent = nostr::Keys::generate();
        let owner = nostr::Keys::generate();
        let request = serde_json::json!({
            "op": "deploy",
            "agent": {
                "relay_url": "wss://example.invalid",
                "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
                "auth_tag": "synthetic-secret-not-an-attestation",
                "launch": {"owner_pubkey": owner.public_key().to_hex()}
            },
            "provider_config": {
                "namespace": "test",
                "image": format!("example.invalid/pilot@sha256:{}", "a".repeat(64)),
                "identity_policy": {"agent_pubkey": agent.public_key().to_hex(),
                                    "owner_pubkey": owner.public_key().to_hex()}
            }
        })
        .to_string();
        let error = error_of(&respond(&request));
        assert_eq!(error, "owner attestation verification failed");
        assert!(!error.contains("synthetic-secret"));
        assert_eq!(error_of(&check_identity(&request)), error);
    }

    #[test]
    fn local_identity_preflight_returns_only_public_pod_identity() {
        use nostr::nips::nip19::ToBech32;
        let agent = nostr::Keys::generate();
        let owner = nostr::Keys::generate();
        let request = serde_json::json!({
            "op": "deploy", "agent": {
                "relay_url": "wss://example.invalid",
                "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
                "auth_tag": buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap(),
                "launch": {"owner_pubkey": owner.public_key().to_hex()}
            },
            "provider_config": {"identity_policy": {
                "agent_pubkey": agent.public_key().to_hex(), "owner_pubkey": owner.public_key().to_hex()
            }}
        }).to_string();
        let response = serde_json::to_value(check_identity(&request)).unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(
            response["agent_id"],
            format!("buzz-agent-{}", &agent.public_key().to_hex()[..12])
        );
        // A deploy response has no `preflight`; callers rely on its presence
        // to detect a provider that ignored the flag and deployed.
        assert_eq!(response["preflight"], "identity");
        assert_eq!(response.as_object().unwrap().len(), 3);
        assert!(error_of(&check_identity(r#"{"op":"info"}"#)).contains("deploy request"));
    }

    fn managed(agent: &nostr::Keys, owner: &nostr::Keys) -> Target {
        Target::Managed {
            client: crate::sandbox_fake::client(&Default::default()),
            namespace: "buzz-agent-staging-dev".into(),
            agent: agent.public_key(),
            owner: owner.public_key(),
            defaults: serde_json::Map::new(),
            env: Default::default(),
            gate: None,
        }
    }

    /// The managed target, not the request, decides the namespace and the
    /// approved identity, and allows only Sandbox sessions.
    #[tokio::test]
    async fn managed_target_replaces_namespace_and_identity_policy() {
        let (agent, owner) = (nostr::Keys::generate(), nostr::Keys::generate());
        let stranger = nostr::Keys::generate().public_key().to_hex();
        let mut request: wire::DeployRequest = serde_json::from_value(serde_json::json!({
            "agent": {"relay_url": "wss://r", "private_key_nsec": "nsec1x"},
            "provider_config": {"namespace": "someone-else", "context": "admin",
                "identity_policy": {"agent_pubkey": stranger, "owner_pubkey": stranger},
                "sandbox": {"channel_id": uuid::Uuid::new_v4().to_string(),
                    "thread_root": "a".repeat(64)}}
        }))
        .unwrap();
        let mut unchanged = request.provider_config.clone();
        Target::Kubeconfig.confine(&mut request).unwrap();
        assert_eq!(request.provider_config, unchanged);

        managed(&agent, &owner).confine(&mut request).unwrap();
        let config = &request.provider_config;
        assert_eq!(config["namespace"], "buzz-agent-staging-dev");
        assert!(config.get("context").is_none());
        assert_eq!(
            config["identity_policy"],
            serde_json::json!({"agent_pubkey": agent.public_key().to_hex(),
                "owner_pubkey": owner.public_key().to_hex()})
        );

        unchanged["sandbox"] = serde_json::json!(false);
        request.provider_config = unchanged;
        let error = managed(&agent, &owner).confine(&mut request).unwrap_err();
        assert_eq!(
            error.message,
            "the session manager starts Sandbox sessions only"
        );
    }

    /// The manager's launch environment replaces the request's values for its
    /// keys, in either user tier, and leaves the developer's other choices,
    /// such as the model, effort, and fast mode, as the request sent them.
    #[tokio::test]
    async fn managed_env_replaces_its_keys_and_keeps_the_rest() {
        let (agent, owner) = (nostr::Keys::generate(), nostr::Keys::generate());
        let mut target = managed(&agent, &owner);
        if let Target::Managed { env, .. } = &mut target {
            env.insert("BUZZ_CHECKPOINT_PREFIX".into(), "dev/".into());
            env.insert("BUZZ_DEVELOPER_ID".into(), "dev".into());
        }
        let sandbox = serde_json::json!({"sandbox": {"channel_id": uuid::Uuid::new_v4().to_string(),
            "thread_root": "a".repeat(64)}});
        let mut launched: wire::DeployRequest = serde_json::from_value(serde_json::json!({
            "agent": {"relay_url": "wss://r", "private_key_nsec": "nsec1x",
                "launch": {"command": "claude-agent-acp",
                    "env": {"BUZZ_CHECKPOINT_PREFIX": "someone-else/", "KEEP": "1"},
                    "policy_env": {"ANTHROPIC_MODEL": "claude-opus-5-5",
                        "BUZZ_ACP_EFFORT_LEVEL": "xhigh", "BUZZ_ACP_FAST_MODE": "on"}}},
            "provider_config": sandbox,
        }))
        .unwrap();
        target.confine(&mut launched).unwrap();
        let launch = launched.agent.launch.as_ref().unwrap();
        assert_eq!(launch.env["BUZZ_CHECKPOINT_PREFIX"], "dev/");
        assert_eq!(launch.env["BUZZ_DEVELOPER_ID"], "dev");
        assert_eq!(launch.env["KEEP"], "1");
        assert_eq!(launch.policy_env["ANTHROPIC_MODEL"], "claude-opus-5-5");
        assert_eq!(launch.policy_env["BUZZ_ACP_EFFORT_LEVEL"], "xhigh");
        assert_eq!(launch.policy_env["BUZZ_ACP_FAST_MODE"], "on");
        assert!(launched.agent.env_vars.is_empty());
        // Without a launch block, the legacy user tier carries them.
        let mut plain: wire::DeployRequest = serde_json::from_value(serde_json::json!({
            "agent": {"relay_url": "wss://r", "private_key_nsec": "nsec1x",
                "env_vars": {"BUZZ_DEVELOPER_ID": "someone-else"}},
            "provider_config": sandbox,
        }))
        .unwrap();
        target.confine(&mut plain).unwrap();
        assert_eq!(plain.agent.env_vars["BUZZ_DEVELOPER_ID"], "dev");
    }

    #[tokio::test]
    async fn only_the_manager_can_set_job_event_env_on_managed_launches() {
        let (agent, owner) = (nostr::Keys::generate(), nostr::Keys::generate());
        let mut configured = managed(&agent, &owner);
        let keys = [
            crate::job_journal::PIN,
            crate::job_journal::ISOLATED,
            crate::job_journal::INGEST_TOKEN_DATA,
            crate::job_journal::INGEST_TOKEN,
            crate::job_journal::INGEST_URL,
            crate::job_journal::INGEST_TOKEN_FILE,
            "BUZZ_JOB_EVENT_SOCKET",
            "BUZZ_JOB_EVENT_GRANT",
            "BUZZ_JOB_EVENT_SCOPE",
            "BUZZ_JOB_EVENT_OWNER",
            "BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION",
            "BUZZ_JOB_EVENT_REVISION",
            "BUZZ_JOB_EVENT_PARENT_PR",
            "BUZZ_JOB_EVENT_READ_ONLY",
            "BUZZ_JOB_EVENT_REVIEW_PR",
            "BUZZ_JOB_EVENT_REPOSITORY",
            crate::job_journal::WORKFLOW_DRAFT,
            crate::job_journal::WORKFLOW_PROPOSAL,
        ];
        if let Target::Managed { env, .. } = &mut configured {
            for key in keys {
                env.insert(key.into(), "manager".into());
            }
        }

        for (target, expected) in [
            (managed(&agent, &owner), None),
            (configured, Some("manager")),
            (Target::Kubeconfig, Some("caller")),
        ] {
            for launch in [true, false] {
                let mut request: wire::DeployRequest = serde_json::from_value(serde_json::json!({
                    "agent": {"relay_url": "wss://r", "private_key_nsec": "nsec1x",
                        "auth_tag": "tag", "env_vars": {"BUZZ_JOB_WAKE_INBOX": "legacy"},
                        "launch": {"env": {"BUZZ_JOB_WAKE_INBOX": "user"},
                            "policy_env": {"MODEL": "default"}}},
                    "provider_config": {"sandbox": {"channel_id": uuid::Uuid::new_v4().to_string(),
                        "thread_root": "a".repeat(64)}}
                }))
                .unwrap();
                if !launch {
                    request.agent.launch = None;
                }
                for key in keys {
                    request.agent.env_vars.insert(key.into(), "caller".into());
                    if let Some(block) = &mut request.agent.launch {
                        block.env.insert(key.into(), "caller".into());
                        block.policy_env.insert(key.into(), "policy".into());
                    }
                }
                target.confine(&mut request).unwrap();
                let rendered = env::build_env(
                    &request.agent,
                    env::AuthoritativeInputs {
                        generation: "gen0001",
                        inactivity_seconds: Some(7200),
                    },
                )
                .unwrap();
                for key in keys {
                    let withheld = match target {
                        Target::Managed { .. } | Target::ManagedShared { .. } => matches!(
                            key,
                            crate::job_journal::PIN
                                | crate::job_journal::ISOLATED
                                | crate::job_journal::INGEST_TOKEN_DATA
                                | crate::job_journal::INGEST_TOKEN
                        ),
                        Target::Kubeconfig => matches!(
                            key,
                            crate::job_journal::WORKFLOW_DRAFT
                                | crate::job_journal::WORKFLOW_PROPOSAL
                        ),
                    };
                    let forwarded = if withheld { None } else { expected };
                    assert_eq!(rendered.get(key).map(String::as_str), forwarded, "{key}");
                }
                if launch {
                    assert_eq!(rendered["BUZZ_JOB_WAKE_INBOX"], "user");
                    assert_eq!(rendered["MODEL"], "default");
                } else {
                    assert_eq!(rendered["BUZZ_JOB_WAKE_INBOX"], "legacy");
                }
            }
        }
    }

    /// The manager's defaults replace the request's fields and may not set a
    /// field the manager derives per request. (The forwarding checks in
    /// `check_sandbox_request` are tested through `buzz-backend-relay`.)
    #[tokio::test]
    async fn managed_defaults_replace_request_fields() {
        let (agent, owner) = (nostr::Keys::generate(), nostr::Keys::generate());
        let image = format!("example.invalid/manager@sha256:{}", "b".repeat(64));
        let defaults = serde_json::json!({"image": image});
        let defaults = defaults.as_object().unwrap().clone();
        check_managed_defaults(&defaults).unwrap();
        let mut target = managed(&agent, &owner);
        if let Target::Managed { defaults: d, .. } = &mut target {
            *d = defaults.clone();
        }
        let mut request: wire::DeployRequest = serde_json::from_value(serde_json::json!({
            "agent": {"relay_url": "wss://r", "private_key_nsec": "nsec1x"},
            "provider_config": {"image": "attacker.invalid/x@sha256:00",
                "pod_options":{
                    "eks_irsa":{"region":"other","roles":{}},
                    "brain_reader_accounts":["dev/runner"],
                    "host_users":false,
                    "seccomp_localhost_profile":"buzz-worker-bwrap.json",
                    "proc_mount":"Unmasked",
                    "shm_size_limit":"512Mi"
                },
                "sandbox": {"channel_id": uuid::Uuid::new_v4().to_string(),
                    "thread_root": "a".repeat(64)}}
        }))
        .unwrap();
        target.confine(&mut request).unwrap();
        assert_eq!(request.provider_config["image"], image);
        for managed_only in [
            "eks_irsa",
            "brain_reader_accounts",
            "host_users",
            "seccomp_localhost_profile",
            "proc_mount",
            "shm_size_limit",
        ] {
            assert!(
                request.provider_config["pod_options"]
                    .get(managed_only)
                    .is_none(),
                "untrusted request retained managed-only pod_options.{managed_only}"
            );
        }
        for field in MANAGED_FIELDS {
            let mut bad = defaults.clone();
            bad.insert(field.to_string(), serde_json::json!("x"));
            assert!(check_managed_defaults(&bad).unwrap_err().contains(field));
        }
    }

    #[tokio::test]
    async fn managed_irsa_requires_a_manager_selected_service_account() {
        let mut target = managed(&nostr::Keys::generate(), &nostr::Keys::generate());
        let make_request = || -> wire::DeployRequest {
            serde_json::from_value(serde_json::json!({
                "agent": {"relay_url":"wss://r", "private_key_nsec":"nsec1x"},
                "provider_config": {"service_account":"other", "sandbox": {
                    "channel_id":uuid::Uuid::new_v4().to_string(), "thread_root":"a".repeat(64)}}
            }))
            .unwrap()
        };
        if let Target::Managed { defaults, .. } = &mut target {
            defaults.insert(
                "image".into(),
                format!("example.invalid/agent@sha256:{}", "b".repeat(64)).into(),
            );
            defaults.insert("pod_options".into(), serde_json::json!({"eks_irsa":{
                "region":"us-west-2", "roles":{"buzz-agent-staging-dev/other":"other-role", "buzz-agent-staging-dev/worker":"worker-role"}
            }}));
            assert!(check_managed_defaults(defaults)
                .unwrap_err()
                .contains("service_account"));
        }
        let mut missing = make_request();
        target.confine(&mut missing).unwrap();
        assert!(missing.provider_config.get("service_account").is_none());
        assert!(config::parse(&missing.provider_config)
            .unwrap_err()
            .contains("service_account"));
        if let Target::Managed { defaults, .. } = &mut target {
            defaults.insert("service_account".into(), "worker".into());
            check_managed_defaults(defaults).unwrap();
        }
        let mut routed = make_request();
        target.confine(&mut routed).unwrap();
        assert_eq!(routed.provider_config["service_account"], "worker");
    }

    /// A request never selects a Claude account volume: a managed target
    /// drops the request's `claude_account` and keeps only the manager's
    /// per-launch value. Mutation: remove the `remove("claude_account")` in
    /// `confine` → the request's key survives.
    #[tokio::test]
    async fn only_the_manager_selects_a_claude_account_volume() {
        let (agent, owner) = (nostr::Keys::generate(), nostr::Keys::generate());
        let request = || -> wire::DeployRequest {
            serde_json::from_value(serde_json::json!({
                "agent": {"relay_url": "wss://r", "private_key_nsec": "nsec1x"},
                "provider_config": {"claude_account": "b".repeat(26),
                    "sandbox": {"channel_id": uuid::Uuid::new_v4().to_string(),
                        "thread_root": "a".repeat(64)}}
            }))
            .unwrap()
        };
        let mut target = managed(&agent, &owner);
        let mut plain = request();
        target.confine(&mut plain).unwrap();
        assert!(plain.provider_config.get("claude_account").is_none());

        if let Target::Managed { defaults, .. } = &mut target {
            defaults.insert("claude_account".into(), "c".repeat(26).into());
        }
        let mut routed = request();
        target.confine(&mut routed).unwrap();
        assert_eq!(routed.provider_config["claude_account"], "c".repeat(26));
    }

    #[tokio::test]
    async fn routed_logins_can_only_come_from_the_managed_target() {
        let (agent, owner) = (nostr::Keys::generate(), nostr::Keys::generate());
        let request = || -> wire::DeployRequest {
            serde_json::from_value(serde_json::json!({
                "agent": {"relay_url": "wss://r", "private_key_nsec": "nsec1x",
                    "launch": {"env": {crate::GEMINI_LAUNCH_LOGIN: "user-tier", crate::CODEX_LAUNCH_TOKEN:"x", crate::CODEX_LAUNCH_GRANT:"g", crate::CODEX_RUNNER:"1"},
                        "policy_env": {crate::GEMINI_LAUNCH_LOGIN: "default-tier", crate::CODEX_LAUNCH_TOKEN:"y", crate::CODEX_LAUNCH_GRANT:"h", crate::CODEX_RUNNER:"1"}}},
                "provider_config": {"gemini_account": "b".repeat(26), "codex_account": "a".repeat(26),
                    "sandbox": {"channel_id": uuid::Uuid::new_v4().to_string(),
                        "thread_root": "a".repeat(64)}}
            }))
            .unwrap()
        };
        let mut target = managed(&agent, &owner);
        let mut plain = request();
        target.confine(&mut plain).unwrap();
        assert!(plain.provider_config.get("gemini_account").is_none());
        assert!(plain.provider_config.get("codex_account").is_none());
        let launch = plain.agent.launch.unwrap();
        for key in [
            crate::CODEX_LAUNCH_TOKEN,
            crate::CODEX_LAUNCH_GRANT,
            crate::CODEX_RUNNER,
        ] {
            assert!(!launch.env.contains_key(key));
            assert!(!launch.policy_env.contains_key(key));
        }
        assert!(!launch.env.contains_key(crate::GEMINI_LAUNCH_LOGIN));
        assert!(!launch.policy_env.contains_key(crate::GEMINI_LAUNCH_LOGIN));

        let Target::Managed { defaults, env, .. } = &mut target else {
            unreachable!()
        };
        defaults.insert("gemini_account".into(), "c".repeat(26).into());
        env.insert(crate::GEMINI_LAUNCH_LOGIN.into(), "manager-tier".into());
        let mut routed = request();
        target.confine(&mut routed).unwrap();
        assert_eq!(routed.provider_config["gemini_account"], "c".repeat(26));
        assert_eq!(
            routed.agent.launch.unwrap().env[crate::GEMINI_LAUNCH_LOGIN],
            "manager-tier"
        );
    }

    /// A managed deploy still runs the identity check against the verified
    /// agent, before any cluster contact.
    #[tokio::test]
    async fn managed_run_refuses_an_agent_key_other_than_the_verified_one() {
        use nostr::nips::nip19::ToBech32;
        let (agent, owner) = (nostr::Keys::generate(), nostr::Keys::generate());
        let other = nostr::Keys::generate();
        let request = parse(serde_json::json!({
            "op": "stop",
            "agent": {"relay_url": "wss://r",
                "private_key_nsec": other.secret_key().to_bech32().unwrap()},
            "provider_config": {"image": format!("example.invalid/p@sha256:{}", "a".repeat(64)),
                "sandbox": {"channel_id": uuid::Uuid::new_v4().to_string(),
                    "thread_root": "a".repeat(64)}}
        }))
        .unwrap();
        let response = run(request, &managed(&agent, &owner)).await;
        assert!(error_of(&response).contains("approved agent identity"));
    }

    #[test]
    fn parse_borrows_value_without_cloning_and_matches_owned() {
        let raw = serde_json::json!({
            "op": "deploy",
            "agent": {"relay_url": "wss://r", "private_key_nsec": "nsec1x"},
            "provider_config": {"namespace": "test"}
        });
        let from_ref = parse(&raw).unwrap();
        let from_owned = parse(raw.clone()).unwrap();
        match (from_ref, from_owned) {
            (Request::Deploy(a), Request::Deploy(b)) => {
                assert_eq!(a.agent.relay_url, b.agent.relay_url);
                assert_eq!(a.provider_config, b.provider_config);
            }
            _ => panic!("expected deploy requests"),
        }
        let mesh = serde_json::json!({
            "op": "deploy",
            "agent": {"relay_url": "wss://r", "private_key_nsec": "nsec1x", "provider": "relay-mesh"},
            "provider_config": {"namespace": "test"}
        });
        assert!(error_of(&parse(&mesh).unwrap_err()).contains("relay-mesh"));
    }

    #[tokio::test]
    async fn strip_enrolled_logins_clears_untrusted_grok_login_and_account() {
        use nostr::ToBech32;
        let (agent, owner) = (nostr::Keys::generate(), nostr::Keys::generate());
        let mut request: wire::DeployRequest = serde_json::from_value(serde_json::json!({
            "agent": {
                "relay_url": "wss://relay.example.invalid",
                "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
                "env_vars": {
                    crate::GROK_LAUNCH_LOGIN: "untrusted-b64",
                    "KEEP": "ok"
                },
                "launch": {
                    "env": {crate::GROK_LAUNCH_LOGIN: "untrusted-b64"},
                    "policy_env": {crate::GROK_LAUNCH_LOGIN: "untrusted-b64"}
                }
            },
            "provider_config": {
                "grok_account": "g".repeat(26),
                "sandbox": {
                    "channel_id": uuid::Uuid::new_v4().to_string(),
                    "thread_root": "a".repeat(64)
                }
            }
        }))
        .unwrap();
        let target = managed(&agent, &owner);
        target.confine(&mut request).unwrap();
        assert!(!request
            .agent
            .env_vars
            .contains_key(crate::GROK_LAUNCH_LOGIN));
        assert_eq!(
            request.agent.env_vars.get("KEEP").map(String::as_str),
            Some("ok")
        );
        let launch = request.agent.launch.as_ref().unwrap();
        assert!(!launch.env.contains_key(crate::GROK_LAUNCH_LOGIN));
        assert!(!launch.policy_env.contains_key(crate::GROK_LAUNCH_LOGIN));
        assert!(request.provider_config.get("grok_account").is_none());
    }
}
