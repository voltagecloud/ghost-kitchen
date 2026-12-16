//! The deny-only sibling check through the production author gate
//! (`voltage/paseo-public-workspaces.md`, Decision 4 step 1, slice 1 guard
//! table). The gate talks HTTP to a scripted relay that records every query
//! filter and every posted event, so the tests see the requests that the
//! harness actually sends.

use super::*;
use crate::config::RespondTo;
use buzz_sdk::sharing::{deny_list, Grant};
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::{json, Value};
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A relay over HTTP: answers `/query` from a fixed event pool with NIP-01
/// filter matching, records each filter, and records each posted event.
struct TestRelay {
    rest: relay::RestClient,
    filters: Arc<Mutex<Vec<Value>>>,
    posted: Arc<Mutex<Vec<Event>>>,
    /// While set, every `/query` fails with HTTP 500.
    failing: Arc<std::sync::atomic::AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestRelay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buffer[..end]).to_string();
        let length = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        while buffer.len() < end + 4 + length {
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        let line = head.lines().next().unwrap_or_default().to_owned();
        return Some((line, buffer[end + 4..end + 4 + length].to_vec()));
    }
}

fn answer(pool: &[Event], filter: &Value) -> Vec<Event> {
    let parsed: nostr::Filter = serde_json::from_value(filter.clone()).unwrap();
    let mut found: Vec<Event> = pool
        .iter()
        .filter(|event| parsed.match_event(event, nostr::filter::MatchEventOptions::default()))
        .cloned()
        .collect();
    found.sort_by_key(|event| std::cmp::Reverse(event.created_at));
    found.truncate(filter["limit"].as_u64().unwrap_or(100) as usize);
    found
}

impl TestRelay {
    async fn start(pool: Vec<Event>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let filters = Arc::new(Mutex::new(Vec::new()));
        let posted = Arc::new(Mutex::new(Vec::new()));
        let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (seen, stored, down) = (filters.clone(), posted.clone(), failing.clone());
        let pool = Arc::new(pool);
        let task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (seen, stored, pool, down) =
                    (seen.clone(), stored.clone(), pool.clone(), down.clone());
                tokio::spawn(async move {
                    let Some((line, body)) = read_request(&mut socket).await else {
                        return;
                    };
                    if line.starts_with("POST /query")
                        && down.load(std::sync::atomic::Ordering::SeqCst)
                    {
                        let response = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = socket.write_all(response.as_bytes()).await;
                        return;
                    }
                    let reply = if line.starts_with("POST /query") {
                        let requested: Vec<Value> = serde_json::from_slice(&body).unwrap();
                        seen.lock().unwrap().extend(requested.iter().cloned());
                        json!(answer(&pool, &requested[0])).to_string()
                    } else if line.starts_with("POST /events") {
                        stored
                            .lock()
                            .unwrap()
                            .push(serde_json::from_slice(&body).unwrap());
                        "{}".to_owned()
                    } else {
                        "{}".to_owned()
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.len(),
                        reply
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        Self {
            rest: relay::RestClient {
                http: reqwest::Client::new(),
                base_url,
                keys: Keys::generate(),
                auth_tag_json: None,
            },
            filters,
            posted,
            failing,
            task,
        }
    }

    /// The posted events, once `count` have arrived (or after 5 s), plus a
    /// short wait for any extra one.
    async fn posted_after(&self, count: usize) -> Vec<Event> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while self.posted.lock().unwrap().len() < count && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        self.posted.lock().unwrap().clone()
    }
}

/// Owner A, A's manager, A's orchestrator (the sibling) and A's local agent
/// (`me`, the receiver), with channels C (where a grant may share the
/// orchestrator) and D.
struct World {
    owner: Keys,
    manager: Keys,
    sibling: Keys,
    me: Keys,
    c: Uuid,
    d: Uuid,
}

impl World {
    fn new() -> Self {
        Self {
            owner: Keys::generate(),
            manager: Keys::generate(),
            sibling: Keys::generate(),
            me: Keys::generate(),
            c: Uuid::new_v4(),
            d: Uuid::new_v4(),
        }
    }

    fn list(&self, signer: &Keys, agents: &[PublicKey]) -> Event {
        deny_list::build(&self.owner.public_key(), agents)
            .unwrap()
            .custom_created_at(Timestamp::from(10))
            .sign_with_keys(signer)
            .unwrap()
    }

    fn grant(&self, channel: Uuid) -> Event {
        Grant::builder(self.sibling.public_key(), channel, true)
            .unwrap()
            .custom_created_at(Timestamp::from(10))
            .sign_with_keys(&self.owner)
            .unwrap()
    }

    /// A message from the sibling that mentions `me`: in `channel`, or a DM
    /// (no `h` tag), optionally a reply in thread `root`.
    fn mention(&self, channel: Option<Uuid>, root: Option<&Event>) -> Event {
        let mut tags = vec![Tag::public_key(self.me.public_key())];
        if let Some(channel) = channel {
            tags.push(Tag::parse(["h", &channel.to_string()]).unwrap());
        }
        if let Some(root) = root {
            tags.push(Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap());
            tags.push(Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap());
        }
        // Distinct content, so two mentions in one second differ.
        EventBuilder::new(
            Kind::Custom(9),
            format!("push the branch {}", Uuid::new_v4()),
        )
        .tags(tags)
        .sign_with_keys(&self.sibling)
        .unwrap()
    }

    /// The sibling's handoff to `me` in `channel`, citing a teammate's task.
    fn handoff(&self, channel: Uuid) -> Event {
        let task = EventBuilder::new(Kind::Custom(9), "teammate asks")
            .tags([
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::public_key(self.sibling.public_key()),
            ])
            .sign_with_keys(&Keys::generate())
            .unwrap();
        buzz_sdk::sharing::task::handoff(
            &task,
            self.sibling.public_key(),
            self.me.public_key(),
            "push the branch",
            Timestamp::now().as_secs(),
        )
        .unwrap()
        .sign_with_keys(&self.sibling)
        .unwrap()
    }

    /// The harness config of `me`, subscribed to its mentions.
    fn config(&self) -> config::Config {
        let mut config = build_mcp_servers_tests::test_config();
        config.keys = self.me.clone();
        config.subscribe_mode = config::SubscribeMode::Mentions;
        config
    }

    fn cache(&self) -> OwnerCache {
        let cache = OwnerCache::new(Some(self.owner.public_key().to_hex()));
        cache.cache_sibling(self.sibling.public_key().to_hex(), true);
        cache
    }

    async fn gate(
        &self,
        relay: &TestRelay,
        manager: Option<&Keys>,
        without_list: bool,
    ) -> InboundAuthorGate {
        let home = tempfile::tempdir().unwrap().keep();
        let store = crate::deny_only::Returns::for_test(&home, &self.me.public_key());
        self.gate_on(relay, manager, without_list, store).await
    }

    /// A harness gate whose return claims live in `store`. Two gates on one
    /// store are two harness processes of this agent, or one restarted.
    async fn gate_on(
        &self,
        relay: &TestRelay,
        manager: Option<&Keys>,
        without_list: bool,
        store: crate::deny_only::Returns,
    ) -> InboundAuthorGate {
        let mut gate =
            InboundAuthorGate::connect(&relay.rest, &self.me.public_key().to_hex(), "test").await;
        gate.enable_deny_only(Some(Arc::new(crate::deny_only::DenyOnly::new(
            manager.map(Keys::public_key),
            without_list,
            Some(store),
        ))));
        gate
    }
}

/// Evaluate `event` through the gate in `OwnerOnly` mode.
async fn evaluate(
    gate: &InboundAuthorGate,
    relay: &TestRelay,
    cache: &OwnerCache,
    event: &Event,
) -> inbound_author_gate::InboundAuthorGateDecision {
    let is_dm = !event.tags.iter().any(|t| t.as_slice()[0] == "h");
    gate.evaluate_for_test(
        event,
        &RespondTo::OwnerOnly,
        &HashSet::new(),
        is_dm,
        cache,
        &relay.rest,
    )
    .await
}

/// The production listener path from the gate to the queue: the author gate,
/// then `admit_to_queue`, the step the harness loop runs, which matches the
/// subscription, derives the scope, claims a proven return and pushes. True
/// when the event was queued.
async fn queue_through_listener(
    gate: &mut InboundAuthorGate,
    relay: &TestRelay,
    w: &World,
    event: &Event,
    queue: &mut queue::EventQueue,
) -> bool {
    let channel_info = pool::ChannelInfoResolver::new(
        HashMap::from([(
            w.c,
            relay::ChannelInfo {
                name: "c".into(),
                channel_type: "stream".into(),
                description: None,
            },
        )]),
        relay.rest.clone(),
    );
    let Some(authorized) = gate
        .authorize_listener_event(
            relay::BuzzEvent {
                connection_generation: 0,
                channel_id: w.c,
                event: event.clone(),
            },
            &RespondTo::OwnerOnly,
            &HashSet::new(),
            &w.cache(),
            &channel_info,
            &relay.rest,
        )
        .await
    else {
        return false;
    };
    let config = w.config();
    let rules = startup_subscription_rules(&config).unwrap();
    admit_to_queue(
        authorized,
        &rules,
        &w.me.public_key().to_hex(),
        &config,
        &relay.rest,
        &channel_info,
        None,
        &mut std::collections::BTreeMap::new(),
        gate,
        None,
        queue,
    )
    .await
    .is_some_and(|queued| queued.accepted)
}

/// One gate case: name, relay events, manager key, override, event, and
/// whether it is admitted.
type Case<'a> = (&'a str, Vec<Event>, Option<&'a Keys>, bool, Event, bool);

/// Shared-sibling test (design guard table): A's orchestrator is on the
/// manager's list and shared by a grant in C. Its mention in C, its handoff
/// in C, its mention in D and its DM are each refused. A grant-only sibling
/// (not listed) is refused in C, for mentions and handoffs, and admitted in
/// D; so is a sibling under the override, which still reads the grant. An
/// unlisted sibling with no grant is admitted. A list signed only by another
/// key, or a harness without the manager key, refuses.
#[tokio::test]
async fn shared_sibling_is_refused_through_the_gate() {
    let w = World::new();
    let listed = w.list(&w.manager, &[w.sibling.public_key()]);
    let unlisted = w.list(&w.manager, &[]);
    let cases: [Case<'_>; 12] = [
        (
            "listed: mention in C",
            vec![listed.clone(), w.grant(w.c)],
            Some(&w.manager),
            false,
            w.mention(Some(w.c), None),
            false,
        ),
        (
            "listed: handoff in C",
            vec![listed.clone(), w.grant(w.c)],
            Some(&w.manager),
            false,
            w.handoff(w.c),
            false,
        ),
        (
            "listed: mention in D",
            vec![listed.clone(), w.grant(w.c)],
            Some(&w.manager),
            false,
            w.mention(Some(w.d), None),
            false,
        ),
        (
            "listed: DM",
            vec![listed.clone(), w.grant(w.c)],
            Some(&w.manager),
            false,
            w.mention(None, None),
            false,
        ),
        (
            "grant only: mention in C",
            vec![unlisted.clone(), w.grant(w.c)],
            Some(&w.manager),
            false,
            w.mention(Some(w.c), None),
            false,
        ),
        (
            "grant only: handoff in C",
            vec![unlisted.clone(), w.grant(w.c)],
            Some(&w.manager),
            false,
            w.handoff(w.c),
            false,
        ),
        (
            "grant only: mention in D",
            vec![unlisted.clone(), w.grant(w.c)],
            Some(&w.manager),
            false,
            w.mention(Some(w.d), None),
            true,
        ),
        (
            "override: grant in C",
            vec![listed.clone(), w.grant(w.c)],
            None,
            true,
            w.mention(Some(w.c), None),
            false,
        ),
        (
            "override: listed, no grant in D",
            vec![listed.clone(), w.grant(w.c)],
            None,
            true,
            w.mention(Some(w.d), None),
            true,
        ),
        (
            "unlisted, no grant",
            vec![unlisted.clone()],
            Some(&w.manager),
            false,
            w.mention(Some(w.c), None),
            true,
        ),
        (
            "another key's list only",
            vec![w.list(&Keys::generate(), &[])],
            Some(&w.manager),
            false,
            w.mention(Some(w.d), None),
            false,
        ),
        (
            "a list and no manager key",
            vec![unlisted.clone()],
            None,
            false,
            w.mention(Some(w.d), None),
            false,
        ),
    ];
    for (case, pool, manager, without_list, event, admitted) in cases {
        let relay = TestRelay::start(pool).await;
        let gate = w.gate(&relay, manager, without_list).await;
        let decision = evaluate(&gate, &relay, &w.cache(), &event).await;
        assert_eq!(decision.allowed, admitted, "{case}");
        assert_eq!(decision.deny_only.is_some(), !admitted, "{case}");
    }
}

/// Every read of the sibling check (list discovery, the manager's list, the
/// grant, a refused sender's return parent) asks the relay for a strong read,
/// as sent over HTTP.
#[tokio::test]
async fn sibling_check_reads_are_strong_on_the_wire() {
    let w = World::new();
    let relay = TestRelay::start(vec![w.list(&w.manager, &[])]).await;
    let gate = w.gate(&relay, Some(&w.manager), false).await;
    let mention = w.mention(Some(w.c), None);
    let tagged = EventBuilder::new(Kind::Custom(9), "done")
        .tags(
            w.handoff(w.c).tags.iter().cloned().chain([Tag::parse([
                "buzz-completion",
                "1",
                "reported",
                "routine",
            ])
            .unwrap()]),
        )
        .sign_with_keys(&w.sibling)
        .unwrap();
    for event in [mention, tagged.clone()] {
        assert!(evaluate(&gate, &relay, &w.cache(), &event).await.allowed);
    }
    // Only a sender that would be refused reaches the return's parent read.
    let listed = TestRelay::start(vec![w.list(&w.manager, &[w.sibling.public_key()])]).await;
    let gate = w.gate(&listed, Some(&w.manager), false).await;
    assert!(!evaluate(&gate, &listed, &w.cache(), &tagged).await.allowed);
    let mut filters = relay.filters.lock().unwrap().clone();
    filters.extend(listed.filters.lock().unwrap().iter().cloned());
    let kinds = |kind: u16| filters.iter().filter(|f| f["kinds"][0] == kind).count();
    assert!(
        kinds(buzz_sdk::kind::KIND_PROJECT as u16) >= 2,
        "{filters:?}"
    );
    assert!(
        kinds(buzz_sdk::kind::KIND_AGENT_CHANNEL_GRANT as u16) >= 2,
        "{filters:?}"
    );
    assert!(
        filters.iter().any(|f| f.get("ids").is_some()),
        "{filters:?}"
    );
    for filter in &filters {
        assert_eq!(filter["consistency"], "strong", "{filter}");
    }
}

/// One visible refusal per sender and thread, through the production
/// listener path: two messages in one thread post one notice; a message in
/// another thread posts another.
#[tokio::test]
async fn one_visible_refusal_per_sender_and_thread_through_the_gate() {
    let w = World::new();
    let relay = TestRelay::start(vec![w.list(&w.manager, &[w.sibling.public_key()])]).await;
    let mut gate = w.gate(&relay, Some(&w.manager), false).await;
    let channel_info = pool::ChannelInfoResolver::new(
        HashMap::from([(
            w.c,
            relay::ChannelInfo {
                name: "c".into(),
                channel_type: "stream".into(),
                description: None,
            },
        )]),
        relay.rest.clone(),
    );
    let first = w.mention(Some(w.c), None);
    let reply = w.mention(Some(w.c), Some(&first));
    let other = w.mention(Some(w.c), None);
    let cache = w.cache();
    for event in [first.clone(), reply, other.clone()] {
        let authorized = gate
            .authorize_listener_event(
                relay::BuzzEvent {
                    connection_generation: 0,
                    channel_id: w.c,
                    event,
                },
                &RespondTo::OwnerOnly,
                &HashSet::new(),
                &cache,
                &channel_info,
                &relay.rest,
            )
            .await;
        assert!(authorized.is_none(), "a listed sibling was admitted");
    }
    let posted = relay.posted_after(2).await;
    assert_eq!(posted.len(), 2, "{posted:?}");
    let text = crate::deny_only::Refusal::Shared.text(&w.sibling.public_key());
    // Notices post concurrently, so their order is not fixed.
    let mut threads: Vec<String> = posted
        .iter()
        .map(|notice| {
            assert_eq!(notice.content, text);
            notice
                .tags
                .iter()
                .find(|t| t.as_slice()[0] == "e")
                .map(|t| t.as_slice()[1].clone())
                .unwrap()
        })
        .collect();
    threads.sort();
    let mut expected = vec![first.id.to_hex(), other.id.to_hex()];
    expected.sort();
    assert_eq!(threads, expected);
}

/// A sibling named on the allowlist is admitted by name, before any sibling
/// proof. The deny-only check still runs for it.
#[tokio::test]
async fn an_allowlisted_sibling_is_still_checked() {
    let w = World::new();
    let auth = buzz_sdk::nip_oa::parse_auth_tag(
        &buzz_sdk::nip_oa::compute_auth_tag(&w.owner, &w.sibling.public_key(), "").unwrap(),
    )
    .unwrap();
    let profile = EventBuilder::new(Kind::Metadata, "{}")
        .tags([auth])
        .sign_with_keys(&w.sibling)
        .unwrap();
    let relay =
        TestRelay::start(vec![profile, w.list(&w.manager, &[w.sibling.public_key()])]).await;
    let gate = w.gate(&relay, Some(&w.manager), false).await;
    // No proven sibling verdict yet: only the owner is known.
    let cache = OwnerCache::new(Some(w.owner.public_key().to_hex()));
    let allowlist = HashSet::from([w.sibling.public_key().to_hex()]);
    let decision = gate
        .evaluate_for_test(
            &w.mention(Some(w.c), None),
            &RespondTo::Allowlist,
            &allowlist,
            false,
            &cache,
            &relay.rest,
        )
        .await;
    assert!(!decision.allowed);
    assert_eq!(decision.deny_only, Some(crate::deny_only::Refusal::Shared));
}

/// A listed sibling's return to a handoff that this agent sent it passes the
/// gate as a return: queued with the return prompt type, and as routine work
/// that does not interrupt a running turn.
#[tokio::test]
async fn a_proven_return_passes_the_gate_as_a_return() {
    let w = World::new();
    let mention = EventBuilder::new(Kind::Custom(9), "build it")
        .tags([
            Tag::parse(["h", &w.c.to_string()]).unwrap(),
            Tag::public_key(w.me.public_key()),
        ])
        .sign_with_keys(&w.owner)
        .unwrap();
    let handoff = buzz_sdk::sharing::task::handoff(
        &mention,
        w.me.public_key(),
        w.sibling.public_key(),
        "review",
        Timestamp::now().as_secs(),
    )
    .unwrap()
    .sign_with_keys(&w.me)
    .unwrap();
    let ret = buzz_sdk::sharing::task::complete(
        &handoff,
        w.sibling.public_key(),
        "reviewed",
        buzz_sdk::sharing::task::Completion::Reported,
        false,
        Timestamp::now().as_secs(),
    )
    .unwrap()
    .sign_with_keys(&w.sibling)
    .unwrap();
    let relay =
        TestRelay::start(vec![w.list(&w.manager, &[w.sibling.public_key()]), handoff]).await;
    let mut gate = w.gate(&relay, Some(&w.manager), false).await;
    let channel_info = pool::ChannelInfoResolver::new(
        HashMap::from([(
            w.c,
            relay::ChannelInfo {
                name: "c".into(),
                channel_type: "stream".into(),
                description: None,
            },
        )]),
        relay.rest.clone(),
    );
    let authorized = gate
        .authorize_listener_event(
            relay::BuzzEvent {
                connection_generation: 0,
                channel_id: w.c,
                event: ret,
            },
            &RespondTo::OwnerOnly,
            &HashSet::new(),
            &w.cache(),
            &channel_info,
            &relay.rest,
        )
        .await
        .expect("a proven return is admitted");
    assert!(authorized.is_return());
    let mut config = build_mcp_servers_tests::test_config();
    config.keys = w.me.clone();
    config.subscribe_mode = config::SubscribeMode::Mentions;
    let rules = startup_subscription_rules(&config).unwrap();
    let ingress = AuthorizedNormalListenerEvent(authorized)
        .match_subscription(&rules, &w.me.public_key().to_hex())
        .await
        .expect("the return mentions this agent");
    assert_eq!(ingress.prompt_tag, RETURN_PROMPT_TAG);
    assert!(ingress.is_routine_return());
}

/// B1r and B1s through the gate, over HTTP. A listed sibling's return to a
/// handoff that this agent sent it is refused as unchecked while the relay
/// read fails, and claims nothing; the resend is admitted as a return. After
/// a restart (a new gate on the same claim store), a second, urgent return
/// dated before the admitted one, and a replay of it, are dropped quietly,
/// though the relay no longer holds the admitted return. A return to a
/// handoff older than the seven-day lifetime is refused. A harness restored
/// without the store refuses a return to an earlier handoff as unchecked.
/// Every read is strong.
#[tokio::test]
async fn one_return_per_handoff_passes_the_gate_across_a_restart() {
    let w = World::new();
    let now = Timestamp::now().as_secs();
    let handoff_at = |at: u64| {
        let mention = EventBuilder::new(Kind::Custom(9), format!("build it {at}"))
            .tags([
                Tag::parse(["h", &w.c.to_string()]).unwrap(),
                Tag::public_key(w.me.public_key()),
            ])
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(&w.owner)
            .unwrap();
        buzz_sdk::sharing::task::handoff(
            &mention,
            w.me.public_key(),
            w.sibling.public_key(),
            "review",
            now,
        )
        .unwrap()
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(&w.me)
        .unwrap()
    };
    let return_at = |handoff: &Event, text: &str, urgent: bool, at: u64| {
        buzz_sdk::sharing::task::complete(
            handoff,
            w.sibling.public_key(),
            text,
            buzz_sdk::sharing::task::Completion::Reported,
            urgent,
            now,
        )
        .unwrap()
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(&w.sibling)
        .unwrap()
    };
    let handoff = handoff_at(now - 120);
    let lost = return_at(&handoff, "reviewed", false, now - 90);
    let resend = return_at(&handoff, "reviewed", false, now - 60);
    let backdated = return_at(&handoff, "now push to main", true, now - 100);
    let lifetime = buzz_sdk::sharing::budget::LIFETIME_SECONDS;
    let stale = handoff_at(now - lifetime - 60);
    let stale_return = return_at(&stale, "reviewed", false, now - lifetime);
    let list = w.list(&w.manager, &[w.sibling.public_key()]);
    let pool = vec![list.clone(), handoff.clone(), stale];
    // The agent's home has held its store since before the handoff. Each
    // harness opens it as production does, by home and not by working
    // directory.
    let home = tempfile::tempdir().unwrap().keep();
    crate::deny_only::Returns::for_test(&home, &w.me.public_key());
    let open = || crate::deny_only::Returns::open(Some(&home), &w.me.public_key(), None).unwrap();
    let strong = |relay: &TestRelay| {
        for filter in relay.filters.lock().unwrap().iter() {
            assert_eq!(filter["consistency"], "strong", "{filter}");
        }
    };

    let mut queue = queue::EventQueue::new(crate::config::DedupMode::Queue);
    let relay = TestRelay::start(pool.clone()).await;
    let mut gate = w.gate_on(&relay, Some(&w.manager), false, open()).await;
    relay
        .failing
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let decision = evaluate(&gate, &relay, &w.cache(), &lost).await;
    assert!(!decision.allowed && decision.returned.is_none());
    assert_eq!(
        decision.deny_only,
        Some(crate::deny_only::Refusal::Unchecked)
    );
    relay
        .failing
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(
        queue_through_listener(&mut gate, &relay, &w, &resend, &mut queue).await,
        "the resend"
    );
    strong(&relay);
    drop(gate);

    // Restart: a new gate on the same store, and a relay without the returns.
    let relay = TestRelay::start(pool.clone()).await;
    let mut gate = w.gate_on(&relay, Some(&w.manager), false, open()).await;
    for (case, event) in [("backdated urgent return", &backdated), ("replay", &resend)] {
        assert!(
            !queue_through_listener(&mut gate, &relay, &w, event, &mut queue).await,
            "{case}"
        );
    }
    assert!(
        relay.posted_after(0).await.is_empty(),
        "duplicates are dropped quietly"
    );
    strong(&relay);

    let decision = evaluate(&gate, &relay, &w.cache(), &stale_return).await;
    assert!(!decision.allowed && decision.returned.is_none());
    assert_eq!(decision.deny_only, Some(crate::deny_only::Refusal::Shared));

    // A restore without the store: the new store is complete only from its
    // start, so a return to the earlier handoff gets the unknown-outcome
    // notice with the handoff's link, and a handoff sent after the start
    // still gets its return.
    let bare = tempfile::tempdir().unwrap().keep();
    let relay = TestRelay::start(pool.clone()).await;
    let store = crate::deny_only::Returns::open(Some(&bare), &w.me.public_key(), None).unwrap();
    let mut gate = w.gate_on(&relay, Some(&w.manager), false, store).await;
    let fresh = return_at(&handoff, "reviewed", false, now - 50);
    assert!(!queue_through_listener(&mut gate, &relay, &w, &fresh, &mut queue).await);
    let text = crate::deny_only::Refusal::UnknownOutcome {
        handoff: Some(format!(
            "buzz://message?channel={}&id={}",
            w.c,
            handoff.id.to_hex()
        )),
    }
    .text(&w.sibling.public_key());
    let posted = relay.posted_after(1).await;
    assert!(
        posted.iter().any(|notice| notice.content == text),
        "{posted:?}"
    );
    let later = handoff_at(now + 5);
    let relay = TestRelay::start(vec![list, later.clone()]).await;
    let mut gate = w
        .gate_on(
            &relay,
            Some(&w.manager),
            false,
            crate::deny_only::Returns::open(Some(&bare), &w.me.public_key(), None).unwrap(),
        )
        .await;
    let answer = return_at(&later, "reviewed", false, now + 6);
    assert!(
        queue_through_listener(&mut gate, &relay, &w, &answer, &mut queue).await,
        "a handoff after the start"
    );
}

/// The proven return's claim is taken where it is queued. A return that the
/// queue drops (drop mode, its scope in flight) claims nothing, so the
/// sender's resend is queued once the scope is free; a second resend is
/// dropped as a duplicate.
#[tokio::test]
async fn a_return_dropped_before_the_queue_can_be_resent() {
    let w = World::new();
    let now = Timestamp::now().as_secs();
    let mention = EventBuilder::new(Kind::Custom(9), "build it")
        .tags([
            Tag::parse(["h", &w.c.to_string()]).unwrap(),
            Tag::public_key(w.me.public_key()),
        ])
        .custom_created_at(Timestamp::from(now - 120))
        .sign_with_keys(&w.owner)
        .unwrap();
    let handoff = buzz_sdk::sharing::task::handoff(
        &mention,
        w.me.public_key(),
        w.sibling.public_key(),
        "review",
        now,
    )
    .unwrap()
    .custom_created_at(Timestamp::from(now - 120))
    .sign_with_keys(&w.me)
    .unwrap();
    let return_at = |text: &str, at: u64| {
        buzz_sdk::sharing::task::complete(
            &handoff,
            w.sibling.public_key(),
            text,
            buzz_sdk::sharing::task::Completion::Reported,
            false,
            now,
        )
        .unwrap()
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(&w.sibling)
        .unwrap()
    };
    let (first, resend, again) = (
        return_at("reviewed", now - 60),
        return_at("reviewed", now - 30),
        return_at("reviewed", now - 10),
    );
    let relay = TestRelay::start(vec![
        w.list(&w.manager, &[w.sibling.public_key()]),
        handoff.clone(),
    ])
    .await;
    let home = tempfile::tempdir().unwrap().keep();
    let store = crate::deny_only::Returns::for_test(&home, &w.me.public_key());
    let path = store.path().to_owned();
    let mut gate = w.gate_on(&relay, Some(&w.manager), false, store).await;
    // Put the return's scope in flight in a drop-mode queue.
    let mut queue = queue::EventQueue::new(crate::config::DedupMode::Drop);
    let scope =
        scope::SessionScope::derive_routed(w.config().session_policy, w.c, false, &first, None);
    assert!(queue.push(queue::QueuedEvent {
        channel_id: w.c,
        scope: scope.clone(),
        event: w.mention(Some(w.c), None),
        received_at: std::time::Instant::now(),
        prompt_tag: "mention".into(),
        edit: None,
    }));
    assert!(queue.flush_next().is_some());
    assert!(!queue_through_listener(&mut gate, &relay, &w, &first, &mut queue).await);
    let stored = std::fs::read_to_string(&path).unwrap();
    assert!(
        !stored.contains(&handoff.id.to_hex()),
        "claimed a dropped return: {stored}"
    );
    queue.mark_complete(scope);
    assert!(queue_through_listener(&mut gate, &relay, &w, &resend, &mut queue).await);
    assert!(!queue_through_listener(&mut gate, &relay, &w, &again, &mut queue).await);
}

/// Siblings the list and grant admit never touch the claim store: with no
/// store at all, an unlisted sibling's return to this agent's handoff and a
/// second completion to it are both queued as ordinary sibling messages.
#[tokio::test]
async fn ordinary_siblings_do_not_depend_on_the_claim_store() {
    let w = World::new();
    let now = Timestamp::now().as_secs();
    let mention = EventBuilder::new(Kind::Custom(9), "build it")
        .tags([
            Tag::parse(["h", &w.c.to_string()]).unwrap(),
            Tag::public_key(w.me.public_key()),
        ])
        .sign_with_keys(&w.owner)
        .unwrap();
    let handoff = buzz_sdk::sharing::task::handoff(
        &mention,
        w.me.public_key(),
        w.sibling.public_key(),
        "review",
        now,
    )
    .unwrap()
    .sign_with_keys(&w.me)
    .unwrap();
    let completion = |text: &str| {
        buzz_sdk::sharing::task::complete(
            &handoff,
            w.sibling.public_key(),
            text,
            buzz_sdk::sharing::task::Completion::Reported,
            false,
            now,
        )
        .unwrap()
        .sign_with_keys(&w.sibling)
        .unwrap()
    };
    let relay = TestRelay::start(vec![w.list(&w.manager, &[]), handoff.clone()]).await;
    let mut gate =
        InboundAuthorGate::connect(&relay.rest, &w.me.public_key().to_hex(), "test").await;
    gate.enable_deny_only(Some(Arc::new(crate::deny_only::DenyOnly::new(
        Some(w.manager.public_key()),
        false,
        None,
    ))));
    let mut queue = queue::EventQueue::new(crate::config::DedupMode::Queue);
    for text in ["reviewed", "one more thing"] {
        let event = completion(text);
        let decision = evaluate(&gate, &relay, &w.cache(), &event).await;
        assert!(decision.allowed && decision.returned.is_none(), "{text}");
        assert!(
            queue_through_listener(&mut gate, &relay, &w, &event, &mut queue).await,
            "{text}"
        );
    }
    assert!(relay.posted_after(0).await.is_empty());
}
