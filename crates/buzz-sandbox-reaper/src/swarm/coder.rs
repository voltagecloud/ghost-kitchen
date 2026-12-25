//! A persona's NIP-OA key identifies its owner, but is shared across sessions.
//! Require a second signature from the specific live, full parent Pod.
use super::{handler, scheduler, store};
use crate::{
    manager::{Developer, Manager},
    mobile_launch::{relay_endpoint, Authority},
};
use buzz_backend_kubernetes::{
    lifecycle::{self as life, annotation},
    provider::Target,
    wire,
};
use buzz_session_control::swarm::{is_canonical_uuid, is_hex_id, Delegation, Request};
use buzz_session_control::{ManagerError, RefusalCode};
use k8s_openapi::api::core::v1::{Pod, Secret};
use kube::{core::DynamicObject, Api};
use nostr::{Event, Keys, PublicKey};
use serde_json::{json, Value};

pub(crate) fn enable(
    manager: &Manager,
    request: &wire::Request,
    target: &mut Target,
    authority: Authority,
) {
    let wire::Request::Deploy(deploy) = request else {
        return;
    };
    let scope = &deploy.provider_config["sandbox"];
    if scope["thread_root"].as_str().is_none() || scope.get("swarm").is_some() {
        return;
    }
    let Some(managed) = target.as_managed_mut() else {
        return;
    };
    let agent = managed.agent;
    let namespace = managed.namespace;
    let env = managed.env;
    if manager.private_worker(agent).is_some()
        || env.contains_key(crate::deny_only::ENV)
        || !(env.contains_key("BUZZ_JOB_EVENT_SCOPE") || authority.full())
    {
        return;
    }
    if authority.full()
        && manager.routing().connectors.enabled(namespace)
        && !env.contains_key("BUZZ_JOB_EVENT_SCOPE")
    {
        let mut help = crate::connectors::HANDOFF.to_owned();
        if authority == Authority::Interactive {
            env.insert("BUZZ_CODER_CONNECTOR_ACCESS".into(), "1".into());
            help.push_str("\n\n");
            help.push_str(crate::connectors::DISCOVERY);
        }
        env.insert("BUZZ_CODER_CONNECTOR_HELP".into(), help);
    }
    // The immutable launch Secret retains the original key on a repeated bind.
    env.insert(
        "BUZZ_CODER_MANAGER".into(),
        manager.keys().public_key().to_hex(),
    );
    env.insert(
        "BUZZ_CODER_SECRET".into(),
        Keys::generate().secret_key().to_secret_hex(),
    );
}

pub(crate) fn configure_worker(
    target: &mut Target,
    key: PublicKey,
    agent: PublicKey,
) -> Result<(), Value> {
    let Some(mut managed) = target.as_managed_mut() else {
        return Err(denied());
    };
    // A delegated task may neither bypass the sharing gate nor take over
    // another job's result stream.
    if managed.env.contains_key(crate::deny_only::ENV)
        || managed.env.contains_key("BUZZ_JOB_EVENT_SCOPE")
    {
        return Err(denied());
    }
    let (defaults, env) = managed.defaults_and_env_mut();
    let options = defaults.entry("pod_options").or_insert_with(|| json!({}));
    options["tool_isolation"] = true.into();
    options["enable_subagents"] = false.into();
    env.insert("BUZZ_CODER_PARENT".into(), agent.to_hex());
    env.insert("BUZZ_CODER_VERIFY".into(), key.to_hex());
    Ok(())
}

fn denied() -> Value {
    ManagerError::new(
        RefusalCode::DelegationDenied,
        "a live parent and its own worker scope are required",
    )
    .to_value()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParentUse {
    Swarm,
    Handoff,
    ConnectorAccess,
}

pub(crate) async fn parent_relay(
    manager: &Manager,
    dev: &Developer,
    agent: PublicKey,
    key: PublicKey,
    channel: &str,
    root: &str,
    purpose: ParentUse,
) -> Result<String, Value> {
    if !is_canonical_uuid(channel) || !is_hex_id(root) {
        return Err(denied());
    }
    let name = scheduler::deterministic_sandbox_name(channel, root, agent);
    let sandboxes: Api<DynamicObject> =
        Api::namespaced_with(manager.cluster(), &dev.namespace, &life::sandbox_resource());
    let pods: Api<Pod> = Api::namespaced(manager.cluster(), &dev.namespace);
    let secrets: Api<Secret> = Api::namespaced(manager.cluster(), &dev.namespace);
    let unavailable = |_| {
        ManagerError::new(
            RefusalCode::DelegationUnavailable,
            "could not verify parent binding",
        )
        .to_value()
    };
    let sb = sandboxes.get(&name).await.map_err(unavailable)?;
    let pod = pods.get(&name).await.map_err(unavailable)?;
    let obs = life::Observation::from_objects(&sb, Some(&pod), chrono::Utc::now(), None);
    if life::classify(&obs, &dev.owner.to_hex()) != life::State::Active
        || annotation(&sb, life::ANNOTATION_PUBKEY_FULL) != Some(agent.to_hex().as_str())
        || annotation(&sb, life::CHANNEL) != Some(channel)
        || annotation(&sb, life::THREAD) != Some(root)
        || annotation(&sb, life::SWARM_ID).is_some()
    {
        return Err(denied());
    }
    let secret_name = pod
        .spec
        .as_ref()
        .and_then(|spec| {
            spec.containers
                .iter()
                .find(|c| c.name == life::AGENT_CONTAINER)
        })
        .and_then(|c| c.env_from.as_ref())
        .and_then(|sources| sources.iter().find_map(|s| s.secret_ref.as_ref()))
        .map(|s| &s.name)
        .ok_or_else(denied)?;
    let secret = secrets.get(secret_name).await.map_err(unavailable)?;
    let uid = annotation(&sb, life::INITIAL_POD).ok_or_else(denied)?;
    if secret.immutable != Some(true)
        || secret
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(life::ANNOTATION_PUBKEY_FULL))
            != Some(&agent.to_hex())
        || !secret
            .metadata
            .owner_references
            .iter()
            .flatten()
            .any(|r| r.kind == "Pod" && r.uid == uid && r.name == name)
    {
        return Err(denied());
    }
    let data = secret.data.ok_or_else(denied)?;
    let value = |name: &str| data.get(name).and_then(|b| std::str::from_utf8(&b.0).ok());
    if (purpose != ParentUse::Swarm && data.contains_key("BUZZ_JOB_EVENT_SCOPE"))
        || (purpose == ParentUse::ConnectorAccess
            && value("BUZZ_CODER_CONNECTOR_ACCESS") != Some("1"))
        || data.contains_key(crate::deny_only::ENV)
        || value("BUZZ_CODER_SECRET")
            .and_then(|s| Keys::parse(s).ok())
            .map(|k| k.public_key())
            != Some(key)
        || value("BUZZ_CODER_MANAGER") != Some(manager.keys().public_key().to_hex().as_str())
    {
        return Err(denied());
    }
    relay_endpoint(value("BUZZ_RELAY_URL").ok_or_else(denied)?)
}

pub(crate) async fn handle(
    manager: &Manager,
    dev: &Developer,
    agent: PublicKey,
    proof: Event,
) -> Value {
    let Ok(scope) = serde_json::from_str::<Delegation>(&proof.content) else {
        return denied();
    };
    if scope.request.validate_shape().is_err() {
        return denied();
    }
    let purpose = if matches!(scope.request, Request::ConnectorAccess {}) {
        ParentUse::ConnectorAccess
    } else {
        ParentUse::Swarm
    };
    let verify_parent = || {
        parent_relay(
            manager,
            dev,
            agent,
            proof.pubkey,
            &scope.channel_id,
            &scope.thread_root,
            purpose,
        )
    };
    let relay = match verify_parent().await {
        Ok(url) => url,
        Err(err) => return err,
    };
    let workers = match &scope.request {
        Request::ConnectorAccess {} => {
            let answer = crate::connectors::access::report(manager, dev, agent, &relay).await;
            // A lookup can span a Pod restart. Never release the result to a stale parent.
            if verify_parent().await.as_ref().ok() != Some(&relay) {
                return denied();
            }
            return answer;
        }
        Request::Create(create)
            if create.channel_id == scope.channel_id
                && create.parent_thread_root.as_ref() == Some(&scope.thread_root)
                && relay_endpoint(&create.relay_url).ok().as_ref() == Some(&relay) =>
        {
            &create.workers[..]
        }
        Request::Create(_) | Request::List { .. } => return denied(),
        other => {
            let (id, workers) = match other {
                Request::AddWorkers(add) => (&add.swarm_id, &add.workers[..]),
                Request::Status { swarm_id } | Request::Cancel { swarm_id, .. } => {
                    (swarm_id, &[][..])
                }
                _ => return denied(),
            };
            let Ok(Some(saved)) = store::get(&manager.cluster(), &dev.namespace, id).await else {
                return denied();
            };
            let s = saved.record;
            if s.coder != Some(proof.pubkey)
                || s.owner != dev.owner
                || s.requester != agent
                || s.channel_id != scope.channel_id
                || s.parent_thread_root.as_ref() != Some(&scope.thread_root)
                || s.relay_url != relay
            {
                return denied();
            }
            workers
        }
    };
    if workers.iter().any(|w| w.trigger.pubkey != agent) {
        return denied();
    }
    handler::serialize_outcome(
        handler::dispatch(
            manager,
            dev.owner,
            agent,
            dev,
            scope.request,
            Some(proof.pubkey),
        )
        .await,
    )
}
