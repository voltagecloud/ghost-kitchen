//! A webhook-triggered workflow prompt: relay-signed, naming the agent, with no
//! scheduled-literal marker. Sharing admits it for its workflow owner; the
//! gateway path never does.

use std::cell::RefCell;
use std::io::Write;
use std::sync::Once;

use super::gateway::roster;
use super::*;
use crate::mentions::trace::correlation;

const PROMPT: &str = "@agent release the plan marker-content";

thread_local! {
    static LINES: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

struct ThreadLines;

impl Write for ThreadLines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        LINES.with_borrow_mut(|lines| lines.extend_from_slice(bytes));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// INFO output, as the manager formats it, from this test's thread. Each test
/// runs its whole manager there. One global subscriber avoids the callsite
/// interest races that scoped subscribers have across parallel tests.
struct Log;

impl Log {
    fn capture() -> Self {
        static SUBSCRIBER: Once = Once::new();
        SUBSCRIBER.call_once(|| {
            tracing_subscriber::fmt()
                .json()
                .with_max_level(tracing::Level::INFO)
                .with_writer(|| ThreadLines)
                .init();
        });
        LINES.with_borrow_mut(Vec::clear);
        Self
    }

    /// The diagnostic lines for one prompt as `stage reason next`.
    fn steps(&self, event: &Event) -> Vec<String> {
        let wanted = correlation(keys("22").public_key(), event);
        self.traces()
            .iter()
            .filter(|line| line["fields"]["correlation"] == wanted.as_str())
            .map(|line| {
                let field = |name: &str| line["fields"][name].as_str().unwrap().to_owned();
                [field("stage"), field("reason"), field("next")]
                    .join(" ")
                    .trim()
                    .to_owned()
            })
            .collect()
    }

    fn traces(&self) -> Vec<Value> {
        String::from_utf8(LINES.with_borrow(Vec::clone))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|line| line["fields"]["message"] == "workflow mention trace")
            .collect()
    }
}

/// The tags a webhook run posts: no scheduled-literal marker.
fn webhook(content: &str, workflow_owner: &Keys, signer: &Keys, mention: bool) -> Event {
    let agent = keys("22").public_key();
    let mut tags = vec![
        Tag::public_key(workflow_owner.public_key()),
        Tag::parse(["h", CHANNEL]).unwrap(),
        Tag::parse(["buzz:workflow", "true"]).unwrap(),
        Tag::parse(["buzz:workflow-owner", &workflow_owner.public_key().to_hex()]).unwrap(),
        Tag::public_key(agent),
    ];
    if mention {
        tags.push(Tag::parse(["buzz:workflow-mention", &agent.to_hex()]).unwrap());
    }
    EventBuilder::new(Kind::Custom(9), content)
        .tags(tags)
        .sign_with_keys(signer)
        .unwrap()
}

/// Channel, profiles and workspace membership for owner 33, teammate 44 and
/// agent 22, with no sharing grant.
fn seed(relay: &relay::Relay, identity: &Identity) {
    let mut events = relay.events.lock().unwrap();
    events.retain(|event| event.kind.as_u16() != 39002);
    events.push(roster(true));
    let profile = |keys: &Keys, auth: Option<Tag>| {
        EventBuilder::new(Kind::Metadata, "{}")
            .tags(auth)
            .sign_with_keys(keys)
            .unwrap()
    };
    events.push(profile(&identity.keys, Some(identity.auth.clone())));
    events.push(profile(&keys("33"), None));
    events.push(profile(&keys("44"), None));
    events.push(
        EventBuilder::new(Kind::Custom(13534), "")
            .tags(["33", "44"].map(|key| {
                Tag::parse(["member", &keys(key).public_key().to_hex(), "member"]).unwrap()
            }))
            .sign_with_keys(&keys("11"))
            .unwrap(),
    );
}

fn sharing_manager(cluster: &sandbox_fake::Shared) -> Arc<Manager> {
    let config = ManagerConfig::parse(&json!({"version":1,"shared_tasks":true,
        "checkpoint_bucket":"fixture-checkpoints","developers":{"dev":{
        "owner_pubkey":keys("33").public_key(),"namespace":NS,
        "profile_secret_arn":"arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf"
    }}}).to_string()).unwrap();
    Arc::new(
        Manager::new(
            keys("11"),
            config,
            sandbox_fake::client(cluster),
            crate::enroll::tests::offline(Default::default()),
        )
        .with_sandbox_defaults(
            json!({"image":format!("example.invalid/agent@sha256:{}", "a".repeat(64)),
            "pod_options":{"active_deadline_seconds":3600}})
            .as_object()
            .unwrap()
            .clone(),
        ),
    )
}

struct Fixture {
    relay: relay::Relay,
    cluster: sandbox_fake::Shared,
    stop: CancellationToken,
    server: tokio::task::JoinHandle<()>,
    sender: NostrWsConnection,
}

impl Fixture {
    async fn start() -> Self {
        let relay = relay::Relay::start().await;
        let cluster = sandbox_fake::Shared::default();
        let identity = register(&cluster, &relay.url).await;
        seed(&relay, &identity);
        let stop = CancellationToken::new();
        let server = {
            let manager = sharing_manager(&cluster);
            let stop = stop.clone();
            let url = relay.url.clone();
            tokio::spawn(async move {
                crate::serve::run_services(manager, &url, None, true, stop.cancelled()).await
            })
        };
        relay.wait_subscription("mentions-history").await;
        // The fixture relay accepts events only from the connected author.
        let sender = NostrWsConnection::connect_authenticated(&relay.url, &keys("11"), None)
            .await
            .unwrap();
        Self {
            relay,
            cluster,
            stop,
            server,
            sender,
        }
    }

    async fn publish(&mut self, event: &Event) {
        assert!(
            self.sender
                .send_event(event.clone())
                .await
                .unwrap()
                .accepted
        );
    }

    fn refused(&self, trigger: &Event, reason: &str) -> bool {
        self.relay.events.lock().unwrap().iter().any(|event| {
            event.pubkey == keys("22").public_key()
                && event.content.contains(reason)
                && event
                    .tags
                    .iter()
                    .any(|tag| tag.as_slice() == ["e", &trigger.id.to_hex(), "", "reply"])
        })
    }

    fn sandboxes(&self) -> usize {
        self.cluster.lock().unwrap().sandboxes.len()
    }

    async fn finish(self) {
        self.stop.cancel();
        tokio::time::timeout(BOUND, self.server)
            .await
            .unwrap()
            .unwrap();
        self.relay.stop().await;
    }
}

#[tokio::test]
async fn owners_webhook_prompt_launches_once_and_each_step_is_traced() {
    let log = Log::capture();
    let mut fixture = Fixture::start().await;
    let prompt = webhook(PROMPT, &keys("33"), &keys("11"), true);
    fixture.publish(&prompt).await;
    wait_for(|| completed(&fixture.cluster, &prompt)).await;
    assert_eq!(fixture.sandboxes(), 1);
    assert_eq!(
        fixture
            .cluster
            .lock()
            .unwrap()
            .sandboxes
            .values()
            .next()
            .unwrap()["metadata"]["annotations"][buzz_backend_kubernetes::lifecycle::THREAD],
        prompt.id.to_hex()
    );

    fixture.publish(&prompt).await;
    wait_for(|| {
        log.steps(&prompt)
            .contains(&"deduplicated already_completed".into())
    })
    .await;
    assert_eq!(fixture.sandboxes(), 1);
    assert_eq!(
        log.steps(&prompt),
        [
            "received live",
            "enqueued",
            "launch_attempt",
            "outcome accepted",
            "received live",
            "deduplicated already_completed",
        ]
    );

    // Lines carry only fixed fields: no identifiers, content or URL.
    let traces = log.traces();
    for line in &traces {
        let mut fields: Vec<_> = line["fields"].as_object().unwrap().keys().collect();
        fields.sort();
        assert_eq!(
            fields,
            [
                "attempt",
                "correlation",
                "message",
                "next",
                "reason",
                "stage"
            ]
        );
    }
    let text = serde_json::to_string(&traces).unwrap();
    for private in [
        "marker-content".to_owned(),
        CHANNEL.to_owned(),
        prompt.id.to_hex(),
        keys("11").public_key().to_hex(),
        keys("22").public_key().to_hex(),
        keys("33").public_key().to_hex(),
        fixture.relay.url.clone(),
    ] {
        assert!(!text.contains(&private), "diagnostics leaked {private}");
    }
    fixture.finish().await;
}

#[tokio::test]
async fn unauthorized_webhook_shapes_are_refused_without_a_launch() {
    let log = Log::capture();
    let mut fixture = Fixture::start().await;
    // A teammate's workflow still needs a grant.
    let teammate = webhook("@agent teammate", &keys("44"), &keys("11"), true);
    fixture.publish(&teammate).await;
    wait_for(|| fixture.refused(&teammate, "agent is private in this channel")).await;
    // A routing `p` tag alone conveys no workflow authority.
    let unmentioned = webhook("@agent p tag only", &keys("33"), &keys("11"), false);
    fixture.publish(&unmentioned).await;
    wait_for(|| completed(&fixture.cluster, &unmentioned)).await;
    wait_for(|| fixture.refused(&unmentioned, "Shared task refused")).await;
    // Workflow tags signed by anyone but the relay convey none either.
    let forged = webhook("@agent forged", &keys("33"), &keys("55"), true);
    fixture.sender =
        NostrWsConnection::connect_authenticated(&fixture.relay.url, &keys("55"), None)
            .await
            .unwrap();
    fixture.publish(&forged).await;
    wait_for(|| fixture.refused(&forged, "Shared task refused")).await;
    assert_eq!(fixture.sandboxes(), 0);
    assert_eq!(
        log.steps(&teammate),
        [
            "received live",
            "enqueued",
            "launch_attempt",
            "outcome shared_task_denied give_up",
        ]
    );
    assert!(log.steps(&unmentioned).is_empty(), "untargeted was traced");
    fixture.finish().await;
}

#[tokio::test]
async fn a_listing_that_is_no_longer_remote_is_traced_not_silent() {
    let log = Log::capture();
    let mut fixture = Fixture::start().await;
    fixture
        .relay
        .events
        .lock()
        .unwrap()
        .retain(|event| event.kind.as_u16() != 30177);
    let prompt = webhook("@agent unlisted", &keys("33"), &keys("11"), true);
    fixture.publish(&prompt).await;
    wait_for(|| completed(&fixture.cluster, &prompt)).await;
    assert_eq!(fixture.sandboxes(), 0);
    assert_eq!(
        log.steps(&prompt),
        ["received live", "enqueued", "outcome no_longer_remote"]
    );
    fixture.finish().await;
}

/// Without sharing, a webhook prompt has no authority, however it is delivered.
/// The live filter also excludes the relay as an author, so the listener never
/// receives it and logs nothing.
#[tokio::test]
async fn without_sharing_a_webhook_prompt_is_never_received() {
    let log = Log::capture();
    let relay = relay::Relay::start().await;
    let cluster = sandbox_fake::Shared::default();
    register(&cluster, &relay.url).await;
    let stop = CancellationToken::new();
    let server = {
        let manager = manager(&cluster);
        let stop = stop.clone();
        let url = relay.url.clone();
        tokio::spawn(async move {
            crate::serve::run_services(manager, &url, None, true, stop.cancelled()).await
        })
    };
    relay.wait_subscription("mentions-history").await;
    let mut sender = NostrWsConnection::connect_authenticated(&relay.url, &keys("11"), None)
        .await
        .unwrap();
    let prompt = webhook(PROMPT, &keys("33"), &keys("11"), true);
    assert!(sender.send_event(prompt.clone()).await.unwrap().accepted);
    // A later owner mention completing shows the listener has moved past it.
    let mut owner = NostrWsConnection::connect_authenticated(&relay.url, &keys("33"), None)
        .await
        .unwrap();
    let marker = message("@agent marker", None);
    assert!(owner.send_event(marker.clone()).await.unwrap().accepted);
    wait_for(|| completed(&cluster, &marker)).await;
    assert!(!completed(&cluster, &prompt));
    assert!(log.traces().is_empty());
    stop.cancel();
    tokio::time::timeout(BOUND, server).await.unwrap().unwrap();
    relay.stop().await;
}
