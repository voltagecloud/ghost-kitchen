//! Provider-side swarm tools and the corresponding worker-only ingress.
use crate::{
    acp::{EnvVar, McpServer},
    config::{BoundSession, Config, SwarmContext},
};
use buzz_session_control::swarm::{swarm_root_tag, verified_message};
use nostr::{Event, PublicKey, ToBech32};

pub(super) fn server(
    config: &Config,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Option<McpServer> {
    if config.deny_only {
        return None;
    }
    let BoundSession::Thread {
        channel_id,
        thread_root,
    } = config.bound_session.as_ref()?
    else {
        return None;
    };
    let mut vars = vec![
        ("BUZZ_CODER_CHANNEL", channel_id.to_string()),
        ("BUZZ_CODER_THREAD", thread_root.clone()),
        ("BUZZ_RELAY_URL", config.relay_url.clone()),
        (
            "BUZZ_PRIVATE_KEY",
            config.keys.secret_key().to_bech32().ok()?,
        ),
        ("BUZZ_AUTH_TAG", lookup("BUZZ_AUTH_TAG")?),
    ];
    let mode = if config.swarm_context.is_some() {
        vars.push(("BUZZ_CODER_VERIFY", lookup("BUZZ_CODER_VERIFY")?));
        "--swarm-reply"
    } else {
        vars.push(("BUZZ_CODER_MANAGER", lookup("BUZZ_CODER_MANAGER")?));
        vars.push(("BUZZ_CODER_SECRET", lookup("BUZZ_CODER_SECRET")?));
        if lookup("BUZZ_CODER_CONNECTOR_ACCESS").as_deref() == Some("1") {
            vars.push(("BUZZ_CODER_CONNECTOR_ACCESS", "1".into()));
        }
        "--swarm"
    };
    let env = vars
        .into_iter()
        .map(|(name, value)| EnvVar {
            name: name.into(),
            value,
        })
        .collect();
    Some(McpServer {
        name: "buzz-swarm".into(),
        command: "/usr/local/bin/buzz-dev-mcp".into(),
        args: vec![mode.into()],
        env,
    })
}

pub(super) struct Parent {
    persona: PublicKey,
    key: PublicKey,
    agent: PublicKey,
    channel: String,
    root: String,
    swarm: SwarmContext,
}

impl Parent {
    pub(super) fn from_config(config: &Config) -> Option<Self> {
        if config.deny_only || !matches!(config.respond_to, crate::config::RespondTo::Owner) {
            return None;
        }
        let BoundSession::Thread {
            channel_id,
            thread_root,
        } = config.bound_session.as_ref()?
        else {
            return None;
        };
        let swarm = config.swarm_context.clone()?;
        let parse = |name| PublicKey::from_hex(&std::env::var(name).ok()?).ok();
        Some(Self {
            persona: parse("BUZZ_CODER_PARENT")?,
            key: parse("BUZZ_CODER_VERIFY")?,
            agent: config.keys.public_key(),
            channel: channel_id.to_string(),
            root: thread_root.clone(),
            swarm,
        })
    }

    pub(super) fn accepts(&self, event: &Event) -> bool {
        if event.pubkey != self.persona || event.verify().is_err() {
            return false;
        }
        // Only the exact manager-approved root may wake a duplicate of self.
        if event.id.to_hex() == self.root {
            return swarm_root_tag(event) == Some((&self.swarm.swarm_id, &self.swarm.worker))
                && event
                    .tags
                    .iter()
                    .any(|t| t.as_slice() == ["h", self.channel.as_str()])
                && event
                    .tags
                    .iter()
                    .any(|t| t.as_slice() == ["p", self.agent.to_hex().as_str()]);
        }
        verified_message(event, self.key, &self.channel, &self.root, self.agent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_session_control::swarm::{worker_message, SWARM_TAG};
    use nostr::{EventBuilder, Keys, Kind, Tag};

    #[test]
    fn swarm_duplicate_accepts_only_its_own_root_and_bound_followups() {
        let persona = Keys::generate();
        let signer = Keys::generate();
        let agent = persona.public_key();
        let channel = uuid::Uuid::new_v4().to_string();
        let id = uuid::Uuid::new_v4().to_string();
        let trigger = EventBuilder::new(Kind::Custom(9), "task")
            .allow_self_tagging()
            .tag(Tag::parse(["h", &channel]).unwrap())
            .tag(Tag::public_key(agent))
            .tag(Tag::parse([SWARM_TAG, &id, "worker-1"]).unwrap())
            .sign_with_keys(&persona)
            .unwrap();
        let root = trigger.id.to_hex();
        let parent = Parent {
            persona: agent,
            key: signer.public_key(),
            agent,
            channel: channel.clone(),
            root: root.clone(),
            swarm: SwarmContext {
                swarm_id: id,
                worker: "worker-1".into(),
                parent_thread_root: None,
                role: None,
                owned_paths: Vec::new(),
            },
        };
        assert!(parent.accepts(&trigger));
        let send = |key: &Keys, root: &str| {
            worker_message(key, &channel, root, agent, "help")
                .unwrap()
                .sign_with_keys(&persona)
                .unwrap()
        };
        let channel_id = channel.parse().unwrap();
        let incoming = crate::relay::BuzzEvent {
            connection_generation: 0,
            channel_id,
            event: send(&signer, &root),
        };
        assert!(parent.accepts(&incoming.event));
        let binding = BoundSession::Thread {
            channel_id,
            thread_root: root.clone(),
        };
        assert!(crate::bound_session_admits(Some(&binding), &incoming, None));
        assert!(!parent.accepts(&send(&Keys::generate(), &root)));
        assert!(!parent.accepts(&send(&signer, &"b".repeat(64))));
        let event = send(&signer, &root);
        let edited = EventBuilder::new(Kind::Custom(9), "changed")
            .allow_self_tagging()
            .tags(event.tags)
            .custom_created_at(event.created_at)
            .sign_with_keys(&persona)
            .unwrap();
        assert!(!parent.accepts(&edited));
    }

    #[tokio::test]
    async fn queued_worker_rechecks_the_parent_without_granting_owner_identity() {
        use crate::pool::{dispatch_refusal_with_requester, tests::make_prompt_context_no_owner};
        use crate::queue::{BatchEvent, FlushBatch};

        let mut ctx = make_prompt_context_no_owner();
        ctx.agent_owner_pubkey = Some(Keys::generate().public_key());
        let agent = ctx.agent_keys.public_key();
        let persona = Keys::generate();
        let signer = Keys::generate();
        let channel_id = uuid::Uuid::new_v4();
        let channel = channel_id.to_string();
        let id = uuid::Uuid::new_v4().to_string();
        let trigger = EventBuilder::new(Kind::Custom(9), "task")
            .tag(Tag::parse(["h", &channel]).unwrap())
            .tag(Tag::public_key(agent))
            .tag(Tag::parse([SWARM_TAG, &id, "worker-1"]).unwrap())
            .sign_with_keys(&persona)
            .unwrap();
        let root = trigger.id.to_hex();
        let send = |key: &Keys, thread: &str| {
            worker_message(key, &channel, thread, agent, "help")
                .unwrap()
                .sign_with_keys(&persona)
                .unwrap()
        };
        let followup = send(&signer, &root);
        let queued = |event| BatchEvent {
            event,
            prompt_tag: "@mention".into(),
            received_at: std::time::Instant::now(),
            edit: None,
        };
        let mut batch = FlushBatch {
            channel_id,
            scope: crate::scope::SessionScope::Thread {
                channel_id,
                root_event_id: root.clone(),
            },
            events: vec![
                queued(trigger.clone()),
                queued(send(&Keys::generate(), &root)),
            ],
            cancelled_events: vec![
                queued(send(&signer, &"b".repeat(64))),
                queued(followup.clone()),
            ],
            cancel_reason: None,
        };
        ctx.coder_parent = Some(std::sync::Arc::new(Parent {
            persona: persona.public_key(),
            key: signer.public_key(),
            agent,
            channel,
            root,
            swarm: SwarmContext {
                swarm_id: id,
                worker: "worker-1".into(),
                parent_thread_root: None,
                role: None,
                owned_paths: Vec::new(),
            },
        }));
        let (denial, humans) = dispatch_refusal_with_requester(&ctx, &mut batch).await;
        assert_eq!(denial, None);
        assert!(humans.is_empty());
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.events[0].event.id, trigger.id);
        assert_eq!(batch.cancelled_events.len(), 1);
        assert_eq!(batch.cancelled_events[0].event.id, followup.id);

        ctx.coder_parent = None;
        assert!(crate::pool::dispatch_refusal(&ctx, &mut batch)
            .await
            .is_some());
    }

    #[test]
    fn swarm_mcp_only_in_authorized_parent_and_secret_is_sealed() {
        let mut config = crate::build_mcp_servers_tests::test_config();
        config.bound_session = Some(BoundSession::Thread {
            channel_id: uuid::Uuid::new_v4(),
            thread_root: "1".repeat(64),
        });
        let lookup = |name: &str| match name {
            "BUZZ_CODER_SECRET" => Some("pod-private".into()),
            "BUZZ_CODER_MANAGER" | "BUZZ_AUTH_TAG" => Some("value".into()),
            _ => None,
        };
        assert!(server(&config, &|_| None).is_none());
        let servers = crate::mcp_servers_with_env(&config, lookup);
        let swarm = servers.iter().find(|s| s.name == "buzz-swarm").unwrap();
        assert_eq!(swarm.args, ["--swarm"]);
        assert!(!swarm
            .env
            .iter()
            .any(|v| v.name == "BUZZ_CODER_CONNECTOR_ACCESS"));
        let enabled = server(&config, &|name| match name {
            "BUZZ_CODER_CONNECTOR_ACCESS" => Some("1".into()),
            _ => lookup(name),
        })
        .unwrap();
        assert!(enabled
            .env
            .iter()
            .any(|v| v.name == "BUZZ_CODER_CONNECTOR_ACCESS" && v.value == "1"));
        assert!(servers
            .iter()
            .filter(|s| s.name != "buzz-swarm")
            .all(|s| s.env.iter().all(|e| e.name != "BUZZ_CODER_SECRET")));
        let sealed = crate::mcp_env::McpEnvironment::seal(servers).unwrap();
        assert!(!serde_json::to_string(&sealed.servers)
            .unwrap()
            .contains("pod-private"));
        config.deny_only = true;
        assert!(server(&config, &lookup).is_none());
        config.deny_only = false;
        config.swarm_context = Some(SwarmContext {
            swarm_id: uuid::Uuid::new_v4().to_string(),
            worker: "a".into(),
            parent_thread_root: None,
            role: None,
            owned_paths: Vec::new(),
        });
        assert!(server(&config, &lookup).is_none());
        let servers = crate::mcp_servers_with_env(&config, |key| match key {
            "BUZZ_CODER_VERIFY" => Some("public".into()),
            other => lookup(other),
        });
        let worker = servers.iter().find(|s| s.name == "buzz-swarm").unwrap();
        assert_eq!(worker.args, ["--swarm-reply"]);
        assert!(!worker.env.iter().any(|v| v.name == "BUZZ_CODER_SECRET"));
        assert!(worker.env.iter().any(|v| v.name == "BUZZ_PRIVATE_KEY"));
        assert!(servers
            .iter()
            .filter(|s| s.name != "buzz-swarm")
            .all(|s| s.env.iter().all(|v| !matches!(
                v.name.as_str(),
                "BUZZ_PRIVATE_KEY" | "BUZZ_AUTH_TAG" | "BUZZ_CODER_SECRET"
            ))));
    }
}
