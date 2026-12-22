//! Operator-enrolled pilot workers are confined to one current private conversation.
use crate::{manager::Manager, mentions::Identity};
use buzz_backend_kubernetes::{provider::Target, wire::Request};
use nostr::{Keys, PublicKey};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrivateWorker {
    pub channel_id: uuid::Uuid,
    pub relay_url: String,
    pub profile_secret_arn: String,
    pub service_account: String,
}

pub(crate) fn validate(workers: &BTreeMap<String, PrivateWorker>) -> bool {
    workers.iter().all(|(agent, worker)| {
        agent.len() == 64
            && agent
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            && PublicKey::from_hex(agent).is_ok()
            && worker.relay_url.starts_with("wss://")
            && crate::mobile_launch::relay_endpoint(&worker.relay_url)
                .is_ok_and(|relay| relay == worker.relay_url)
            && worker
                .profile_secret_arn
                .starts_with("arn:aws:secretsmanager:")
            && worker.profile_secret_arn.contains(&format!(
                ":secret:voltage/staging/silverbullet/agent/{agent}-"
            ))
            && !worker.profile_secret_arn.chars().any(char::is_whitespace)
            && worker.service_account == format!("silverbullet-{}", &agent[..12])
    })
}

fn refused() -> Value {
    json!({"ok":false,"code":"private_worker_denied","error":"pilot worker requires its current owner-only private conversation"})
}

pub(crate) async fn enforce(
    manager: &Manager,
    request: &Request,
    target: &mut Target,
) -> Result<(), Value> {
    let Some((agent, owner, namespace)) = target
        .as_managed()
        .map(|managed| (managed.agent, managed.owner, managed.namespace.to_owned()))
    else {
        return Ok(());
    };
    let Some(worker) = manager.private_worker(agent) else {
        return Ok(());
    };
    let Request::Deploy(deploy) = request else {
        return Ok(());
    };
    let channel = deploy.provider_config["sandbox"]["channel_id"]
        .as_str()
        .ok_or_else(refused)?;
    if channel != worker.channel_id.to_string() {
        return Err(refused());
    }
    if crate::mobile_launch::relay_endpoint(&deploy.agent.relay_url).map_err(|_| refused())?
        != worker.relay_url
    {
        return Err(refused());
    }
    let keys = Keys::parse(&deploy.agent.private_key_nsec).map_err(|_| refused())?;
    if keys.public_key() != agent {
        return Err(refused());
    }
    let auth = deploy.agent.auth_tag.as_deref().ok_or_else(refused)?;
    if buzz_sdk::nip_oa::verify_auth_tag_for_auth_event(
        auth,
        &agent,
        nostr::Timestamp::now().as_secs(),
    )
    .map_err(|_| refused())?
        != owner
    {
        return Err(refused());
    }
    let identity = Identity {
        name: String::new(),
        namespace,
        revision: String::new(),
        registered_at: 0,
        owner,
        keys,
        auth: buzz_sdk::nip_oa::parse_auth_tag(auth).map_err(|_| refused())?,
        relay: crate::mobile_launch::relay_endpoint(&deploy.agent.relay_url)
            .map_err(|_| refused())?,
    };
    let relay = crate::shared_tasks::relay_key(&identity.relay)
        .await
        .map_err(|_| refused())?;
    let mut snapshots = Vec::new();
    for kind in [39000, 39002] {
        let events = crate::shared_tasks::query(
            &identity,
            json!({"kinds":[kind],"authors":[relay],"#d":[channel],"limit":1}),
        )
        .await
        .map_err(|_| refused())?;
        if events.len() != 1 {
            return Err(refused());
        }
        let event = events.into_iter().next().ok_or_else(refused)?;
        if event.pubkey != relay
            || event.kind.as_u16() != kind
            || event.verify().is_err()
            || buzz_sdk::sharing::task::single_tag(&event, "d", 2)
                .map_err(|_| refused())?
                .is_none_or(|tag| tag[1] != channel)
        {
            return Err(refused());
        }
        snapshots.push(event);
    }
    // Daemon keys come from manager-owned enrollment, never model input.
    let gateways = manager
        .private_gateways(owner)
        .await
        .map_err(|_| refused())?;
    validate_snapshots(&snapshots[0], &snapshots[1], owner, agent, &gateways)?;
    let Some(mut managed) = target.as_managed_mut() else {
        return Ok(());
    };
    let (defaults, env) = managed.defaults_and_env_mut();
    defaults.insert(
        "service_account".into(),
        worker.service_account.clone().into(),
    );
    env.insert(
        "BUZZ_DEVELOPER_PROFILE_ARN".into(),
        worker.profile_secret_arn.clone(),
    );
    env.remove("BUZZ_ACP_SHARING_MANAGER");
    Ok(())
}

fn validate_snapshots(
    metadata: &nostr::Event,
    roster: &nostr::Event,
    owner: PublicKey,
    agent: PublicKey,
    gateways: &[PublicKey],
) -> Result<(), Value> {
    if !metadata
        .tags
        .iter()
        .any(|tag| tag.as_slice() == ["t", "dm"])
        || metadata
            .tags
            .iter()
            .any(|tag| tag.as_slice() == ["archived", "true"])
    {
        return Err(refused());
    }
    let mut members = Vec::new();
    for tag in roster
        .tags
        .iter()
        .filter(|tag| tag.as_slice().first().map(String::as_str) == Some("p"))
    {
        let member = tag
            .as_slice()
            .get(1)
            .and_then(|key| PublicKey::from_hex(key).ok())
            .ok_or_else(refused)?;
        if member != owner && member != agent && !gateways.contains(&member) {
            return Err(refused());
        }
        members.push(member);
    }
    if !members.contains(&owner) || !members.contains(&agent) {
        return Err(refused());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Kind, Tag};

    fn snapshots(channel_type: &str, members: &[PublicKey]) -> (nostr::Event, nostr::Event) {
        let relay = Keys::generate();
        let metadata = EventBuilder::new(Kind::Custom(39000), "")
            .tag(Tag::parse(["t", channel_type]).unwrap())
            .sign_with_keys(&relay)
            .unwrap();
        let roster = EventBuilder::new(Kind::Custom(39002), "")
            .tags(members.iter().copied().map(Tag::public_key))
            .sign_with_keys(&relay)
            .unwrap();
        (metadata, roster)
    }

    #[test]
    fn rejects_streams_strangers_missing_members_and_unenrolled_gateways() {
        let owner = Keys::generate().public_key();
        let agent = Keys::generate().public_key();
        let gateway = Keys::generate().public_key();
        for (kind, members, gateways, expected) in [
            ("dm", vec![owner, agent], vec![], true),
            ("dm", vec![owner, agent, gateway], vec![gateway], true),
            ("stream", vec![owner, agent], vec![], false),
            ("dm", vec![owner, agent, gateway], vec![], false),
            ("dm", vec![agent], vec![], false),
            ("dm", vec![owner], vec![], false),
        ] {
            let (metadata, roster) = snapshots(kind, &members);
            assert_eq!(
                validate_snapshots(&metadata, &roster, owner, agent, &gateways).is_ok(),
                expected
            );
        }
    }

    #[test]
    fn private_policy_cannot_select_general_profile_or_service_account() {
        let agent = Keys::generate().public_key().to_hex();
        let mut worker = PrivateWorker {
            channel_id: uuid::Uuid::new_v4(),
            relay_url: "wss://relay.example.invalid".into(),
            profile_secret_arn: format!("arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/silverbullet/agent/{agent}-AbCdEf"),
            service_account: format!("silverbullet-{}", &agent[..12]),
        };
        assert!(validate(&BTreeMap::from([(agent.clone(), worker.clone())])));
        worker.service_account = "agent-workspace".into();
        assert!(!validate(&BTreeMap::from([(
            agent.clone(),
            worker.clone()
        )])));
        worker.service_account = format!("silverbullet-{}", &agent[..12]);
        worker.profile_secret_arn = "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf".into();
        assert!(!validate(&BTreeMap::from([(agent, worker)])));
    }
}
