//! What one thread event shows in a structured session, and the facts the
//! bridge looks up for it. The lookups run through [`Speakers::resolve`]
//! over an in-memory relay; the items through [`items_for`].

use std::sync::Mutex as StdMutex;

use buzz_sdk::ThreadRef;
use nostr::{EventBuilder, EventId, Keys, Kind, Tag, Timestamp};

use super::*;
use crate::error::CliError;

/// Stored events, queried by `kinds`, `authors`, `#d` and `#p` as the relay
/// does, newest first; `relay` signs the membership lists.
struct Store {
    events: StdMutex<Vec<Event>>,
    relay: Keys,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            events: StdMutex::default(),
            relay: Keys::generate(),
        }
    }
}

impl BridgeRelay for Store {
    async fn relay_identity(&self) -> Result<PublicKey, CliError> {
        Ok(self.relay.public_key())
    }

    async fn query(&self, filter: Value) -> Result<Vec<Event>, CliError> {
        let listed = |field: &str, value: Value| {
            filter[field]
                .as_array()
                .is_none_or(|values| values.contains(&value))
        };
        let tagged = |event: &Event, name: &str| {
            filter[format!("#{name}")].as_array().is_none_or(|values| {
                tags_named(event, name)
                    .any(|tag| tag.get(1).is_some_and(|v| values.contains(&json!(v))))
            })
        };
        let mut found: Vec<Event> = self
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| {
                listed("kinds", json!(event.kind.as_u16()))
                    && listed("authors", json!(event.pubkey.to_hex()))
                    && tagged(event, "d")
                    && tagged(event, "p")
            })
            .cloned()
            .collect();
        found.sort_by_key(|event| std::cmp::Reverse(event.created_at));
        Ok(found)
    }

    async fn prepare_prompt(
        &self,
        _: Uuid,
        _: String,
        _: Option<String>,
    ) -> Result<Event, CliError> {
        Err(CliError::Other("unused".into()))
    }

    async fn submit(&self, _: Event) -> Result<(), CliError> {
        Err(CliError::Other("unused".into()))
    }

    async fn publish_ephemeral(&self, _: Event) -> Result<(), CliError> {
        Err(CliError::Other("unused".into()))
    }
}

struct World {
    /// The viewer (the bridge owner) and their gateway, the bridge signer.
    owner: Keys,
    scope: Scope,
    route: ThreadRoute,
    root: EventId,
    store: Store,
}

fn now() -> u64 {
    Timestamp::now().as_secs()
}

impl World {
    fn new() -> Self {
        let owner = Keys::generate();
        let gateway = Keys::generate();
        let root = EventId::all_zeros();
        let channel = Uuid::new_v4();
        let home = std::env::temp_dir();
        Self {
            scope: Scope {
                signer: gateway,
                owner: owner.public_key(),
                agent: None,
                channel: None,
                paseo_code: home.join("paseo-code"),
                home,
            },
            owner,
            route: ThreadRoute {
                channel,
                root: root.to_hex(),
            },
            root,
            store: Store::default(),
        }
    }

    fn add(&self, event: Event) {
        self.store.events.lock().unwrap().push(event);
    }

    /// A kind 9 reply in the thread, with `extra` tags and an optional NIP-OA
    /// attestation by `owner`.
    fn post(&self, author: &Keys, text: &str, owner: Option<&Keys>, extra: &[&[&str]]) -> Event {
        let thread = ThreadRef {
            root_event_id: self.root,
            parent_event_id: self.root,
        };
        let mut tags: Vec<Tag> = extra
            .iter()
            .map(|tag| Tag::parse(tag.to_vec()).unwrap())
            .collect();
        if let Some(owner) = owner {
            let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &author.public_key(), "").unwrap();
            tags.push(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap());
        }
        buzz_sdk::build_message(
            self.route.channel,
            text,
            Some(&thread),
            &[],
            false,
            &[],
            &[],
        )
        .unwrap()
        .tags(tags)
        .sign_with_keys(author)
        .unwrap()
    }

    /// A direct reply to the root (one `reply`-marked `e` tag), as summaries
    /// and controls are posted.
    fn direct(&self, author: &Keys, text: &str, owner: Option<&Keys>, extra: &[&str]) -> Event {
        let mut tags = vec![
            Tag::parse(["h", &self.route.channel.to_string()]).unwrap(),
            Tag::parse(["e", &self.root.to_hex(), "", "reply"]).unwrap(),
            Tag::parse(extra.to_vec()).unwrap(),
        ];
        if let Some(owner) = owner {
            let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &author.public_key(), "").unwrap();
            tags.push(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap());
        }
        EventBuilder::new(Kind::Custom(9), text)
            .tags(tags)
            .sign_with_keys(author)
            .unwrap()
    }

    async fn facts(&self, event: &Event) -> Facts {
        Speakers::default()
            .resolve(
                &self.store,
                &Names::default(),
                &self.scope,
                event,
                self.route.channel,
            )
            .await
    }

    /// The items `event` shows, with the facts looked up for it.
    async fn items(&self, event: &Event) -> Vec<Value> {
        items_for(&self.scope, &self.route, event, &self.facts(event).await)
    }
}

/// The relay's NIP-43 member list and the channel roster: `people` as
/// members, `bots` with the `bot` role.
fn memberships(world: &World, people: &[&Keys], bots: &[&Keys]) {
    let relay = &world.store.relay;
    let mut list = Vec::new();
    for keys in people {
        list.push(Tag::parse(["member", &keys.public_key().to_hex(), "member"]).unwrap());
    }
    world.add(
        EventBuilder::new(
            Kind::Custom(buzz_sdk::kind::KIND_NIP43_MEMBERSHIP_LIST as u16),
            "",
        )
        .tags(list)
        .sign_with_keys(relay)
        .unwrap(),
    );
    let mut roster = vec![Tag::parse(["d", &world.route.channel.to_string()]).unwrap()];
    for (keys, role) in people
        .iter()
        .map(|k| (k, "member"))
        .chain(bots.iter().map(|k| (k, "bot")))
    {
        roster.push(Tag::parse(["p", &keys.public_key().to_hex(), "", role]).unwrap());
    }
    world.add(
        EventBuilder::new(
            Kind::Custom(buzz_sdk::kind::KIND_NIP29_GROUP_MEMBERS as u16),
            "",
        )
        .tags(roster)
        .sign_with_keys(relay)
        .unwrap(),
    );
}

/// A kind 0 for `author`; `gateway_for` adds the `buzz-gateway` tag that
/// names the owner the key is a gateway for, as `buzz users set-profile
/// --gateway-for` writes it.
fn profile(author: &Keys, name: &str, gateway_for: Option<&Keys>) -> Event {
    let tags = gateway_for.map(|owner| {
        Tag::parse([
            buzz_sdk::gateway::GATEWAY_PROFILE_TAG,
            &owner.public_key().to_hex(),
        ])
        .unwrap()
    });
    EventBuilder::new(Kind::Custom(0), json!({"display_name": name}).to_string())
        .tags(tags)
        .sign_with_keys(author)
        .unwrap()
}

/// `owner`'s live kind 30181 grant to `gateway`.
fn grant(owner: &Keys, gateway: &Keys) -> Event {
    let at = now() - 10;
    buzz_sdk::gateway::Delegation::grant(gateway.public_key(), at + 86_400, at)
        .unwrap()
        .sign_with_keys(owner)
        .unwrap()
}

/// `owner`'s workspace record for `channel`; `public` adds the marker.
fn workspace(owner: &Keys, channel: Uuid, public: bool) -> Event {
    let mut tags = vec![
        vec!["d".to_owned(), "team".to_owned()],
        vec!["buzz-channel".to_owned(), channel.to_string()],
        vec!["buzz-paseo".to_owned(), "workspace".to_owned()],
        vec![
            "buzz-source".to_owned(),
            "https://github.com/voltagecloud/ghost-kitchen".to_owned(),
        ],
    ];
    if public {
        tags.push(vec!["buzz-activity".to_owned(), "channel".to_owned()]);
    }
    EventBuilder::new(Kind::Custom(30621), "")
        .tags(tags.into_iter().map(|tag| Tag::parse(tag).unwrap()))
        .sign_with_keys(owner)
        .unwrap()
}

/// Guard "Two-sided gateway color": a gateway takes its owner's color only
/// when its own kind 0 names the owner in a `buzz-gateway` tag and the
/// owner's own live 30181 head names it. Each one-sided claim, a claim of
/// another owner, and the old `about` prose show the gateway as its own
/// Person in its own color.
#[tokio::test]
async fn a_gateway_takes_its_owners_color_only_when_both_sides_name_each_other() {
    let (sam, ann) = (Keys::generate(), Keys::generate());
    // (case, the owner the gateway profile's tag names, whether Sam's head names it, bound)
    let cases = [
        ("both sides", Some(&sam), true, true),
        ("profile only", Some(&sam), false, false),
        ("head only", None, true, false),
        ("another owner", Some(&ann), true, false),
    ];
    for (case, claim, head, bound) in cases {
        let world = World::new();
        let gateway = Keys::generate();
        world.add(profile(&gateway, "Sam (Paseo)", claim));
        if head {
            world.add(grant(&sam, &gateway));
        }
        let post = world.post(&gateway, "ship it", None, &[]);
        let items = world.items(&post).await;
        assert_eq!(items.len(), 1, "{case}: {items:?}");
        let item = &items[0];
        assert_eq!(item["type"], "message", "{case}");
        assert_eq!(item["role"], "person", "{case}");
        assert_eq!(item["name"], "Sam (Paseo)", "{case}");
        let (owner, color) = if bound {
            (json!(sam.public_key().to_hex()), sam.public_key().to_hex())
        } else {
            (Value::Null, gateway.public_key().to_hex())
        };
        assert_eq!(item["owner"], owner, "{case}");
        assert_eq!(item["colorKey"], color, "{case}");
    }
    // The old `about` prose is not a claim, even with the owner's live head.
    let world = World::new();
    let gateway = Keys::generate();
    let prose = format!("Paseo gateway for {}.", sam.public_key().to_hex());
    world.add(
        EventBuilder::new(
            Kind::Custom(0),
            json!({"display_name": "Sam (Paseo)", "about": prose}).to_string(),
        )
        .sign_with_keys(&gateway)
        .unwrap(),
    );
    world.add(grant(&sam, &gateway));
    let items = world
        .items(&world.post(&gateway, "ship it", None, &[]))
        .await;
    assert_eq!(items[0]["owner"], Value::Null, "about prose");
}

/// An agent of a private owner gets a Private placeholder before its reply;
/// a public owner's agent and the viewer's own agent do not. Each item names
/// the owner and takes the owner's color.
#[tokio::test]
async fn private_owners_agents_get_a_placeholder_before_each_reply() {
    let world = World::new();
    let (sam, avery) = (Keys::generate(), Keys::generate());
    let (scout, atlas, mine) = (Keys::generate(), Keys::generate(), Keys::generate());
    world.add(workspace(&sam, world.route.channel, true));
    world.add(workspace(&avery, world.route.channel, false));
    world.add(profile(&avery, "Avery", None));
    world.add(profile(&atlas, "Atlas", None));

    let private = world
        .items(&world.post(&atlas, "**done**", Some(&avery), &[]))
        .await;
    let kinds: Vec<_> = private.iter().map(|item| item["type"].clone()).collect();
    assert_eq!(kinds, [json!("private"), json!("message")], "{private:?}");
    assert_eq!(private[0]["reason"], PRIVATE_REASON);
    assert_eq!(private[1]["role"], "agent");
    assert_eq!(private[1]["name"], "Atlas");
    assert_eq!(private[1]["ownerName"], "Avery");
    assert_eq!(private[1]["colorKey"], avery.public_key().to_hex());
    assert_eq!(private[1]["body"], "**done**");
    assert_eq!(
        private[0]["id"],
        format!("private:{}", private[1]["id"].as_str().unwrap())
    );

    let public = world
        .items(&world.post(&scout, "on it", Some(&sam), &[]))
        .await;
    assert_eq!(public.len(), 1, "{public:?}");
    assert_eq!(public[0]["colorKey"], sam.public_key().to_hex());

    let own = world
        .items(&world.post(&mine, "tests pass", Some(&world.owner), &[]))
        .await;
    assert_eq!(own.len(), 1, "{own:?}");
    assert_eq!(own[0]["ownerName"], "You");
    assert_eq!(own[0]["colorKey"], world.owner.public_key().to_hex());
}

/// Summaries show their state only for a verified agent of the viewer or of
/// a public owner; a private owner's shows private without its text, and an
/// unattested one shows Unknown.
#[tokio::test]
async fn summaries_follow_the_reader_rule() {
    let world = World::new();
    let (sam, avery, scout, atlas) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    world.add(workspace(&sam, world.route.channel, true));
    let progress = ["buzz-progress", "1", "working", ""];
    let summary = |author: &Keys, owner: Option<&Keys>| {
        world.direct(author, "Reproduced the flaky test", owner, &progress)
    };

    let public = world.items(&summary(&scout, Some(&sam))).await;
    assert_eq!(
        (
            public[0]["type"].clone(),
            public[0]["state"].clone(),
            public[0]["text"].clone()
        ),
        (
            json!("progress"),
            json!("working"),
            json!("Reproduced the flaky test")
        )
    );
    let private = world.items(&summary(&atlas, Some(&avery))).await;
    assert_eq!(
        (private[0]["state"].clone(), private[0]["text"].clone()),
        (json!("private"), json!(""))
    );
    let unverified = world.items(&summary(&atlas, None)).await;
    assert_eq!(
        (
            unverified[0]["state"].clone(),
            unverified[0]["reason"].clone()
        ),
        (json!("unknown"), json!(UNVERIFIED_REASON))
    );
    // A malformed summary shows nothing.
    let bad = world.direct(
        &scout,
        "x",
        Some(&sam),
        &["buzz-progress", "1", "dancing", ""],
    );
    assert!(world.items(&bad).await.is_empty());
}

/// A control shows only when the harness honors it: its signer passes the
/// human test, and it shows as the human the signer counts as, so the
/// bridge's own gateway shows as its owner while its delegation is live.
/// An agent's control, with or without its `auth` tag, a bot-role key, a
/// key off the member list, a gateway that is not live, a control outside
/// the thread, and a failed membership read each show nothing.
#[tokio::test]
async fn controls_are_shown_only_from_humans_in_this_thread() {
    let world = World::new();
    let (sam, scout, probe, mallory, stale) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let stop = ["buzz-thread-control", "1", "stop"];
    let resume = ["buzz-thread-control", "1", "resume"];
    // Before the relay lists anyone, no read can show a human: nothing shows.
    assert!(world
        .items(&world.direct(&sam, "Paused all agents.", None, &stop))
        .await
        .is_empty());
    let gateway = world.scope.signer.clone();
    memberships(
        &world,
        &[&world.owner, &sam, &scout, &mallory, &gateway, &stale],
        &[&probe],
    );
    world.add(profile(&world.owner, "Taylor", None));
    world.add(profile(&sam, "Sam", None));
    world.add(profile(&probe, "Probe", None));
    world.add(profile(&gateway, "Taylor (Paseo)", Some(&world.owner)));
    world.add(grant(&world.owner, &gateway));
    let scout_auth = buzz_sdk::nip_oa::compute_auth_tag(&sam, &scout.public_key(), "").unwrap();
    world.add(
        EventBuilder::new(Kind::Metadata, json!({"display_name": "Scout"}).to_string())
            .tag(buzz_sdk::nip_oa::parse_auth_tag(&scout_auth).unwrap())
            .sign_with_keys(&scout)
            .unwrap(),
    );
    // `stale` was Taylor's gateway: its grant names it, but it is revoked.
    world.add(
        buzz_sdk::gateway::Delegation::revoke(stale.public_key(), now() - 5)
            .unwrap()
            .sign_with_keys(&world.owner)
            .unwrap(),
    );
    world.add(profile(&stale, "Old Paseo", Some(&world.owner)));

    let row = |items: &[Value]| {
        items.first().map(|item| {
            (
                item["type"].clone(),
                item["role"].clone(),
                item["name"].clone(),
                item["colorKey"].clone(),
                item["action"].clone(),
            )
        })
    };
    let items = world
        .items(&world.direct(&sam, "Paused all agents.", None, &stop))
        .await;
    assert_eq!(
        row(&items),
        Some((
            json!("control"),
            json!("person"),
            json!("Sam"),
            json!(sam.public_key().to_hex()),
            json!("stop")
        ))
    );
    let own = world
        .items(&world.direct(&gateway, "Resumed.", None, &resume))
        .await;
    assert_eq!(
        row(&own),
        Some((
            json!("control"),
            json!("you"),
            json!("Taylor"),
            json!(world.owner.public_key().to_hex()),
            json!("resume")
        )),
        "the daemon's gateway shows as its owner"
    );
    for (why, event) in [
        (
            "an attested agent",
            world.direct(&scout, "Paused.", Some(&sam), &stop),
        ),
        (
            "an agent without its auth tag",
            world.direct(&scout, "Paused.", None, &stop),
        ),
        (
            "a bot-role key",
            world.direct(&probe, "Paused.", None, &stop),
        ),
        (
            "a key without a profile",
            world.direct(&mallory, "Paused.", None, &stop),
        ),
        (
            "a gateway that is not live",
            world.direct(&stale, "Paused.", None, &stop),
        ),
        (
            "a key off the member list",
            world.direct(&Keys::generate(), "Paused.", None, &stop),
        ),
    ] {
        assert!(world.items(&event).await.is_empty(), "{why}");
    }
    let other = World::new();
    let sam_stop = world.direct(&sam, "x", None, &stop);
    let facts = world.facts(&sam_stop).await;
    assert!(facts.human.is_some());
    assert!(items_for(&other.scope, &other.route, &sam_stop, &facts).is_empty());
    // A human's control without its facts shows nothing.
    assert!(items_for(&world.scope, &world.route, &sam_stop, &Facts::default()).is_empty());
}

/// An event of another channel or thread shows nothing in this session.
#[test]
fn items_stay_on_their_route() {
    let world = World::new();
    let sam = Keys::generate();
    let post = world.post(&sam, "hi", None, &[]);
    assert_eq!(
        items_for(&world.scope, &world.route, &post, &Facts::default()).len(),
        1
    );
    let other_channel = ThreadRoute {
        channel: Uuid::new_v4(),
        ..world.route.clone()
    };
    assert!(items_for(&world.scope, &other_channel, &post, &Facts::default()).is_empty());
    let other_root = ThreadRoute {
        root: "1".repeat(64),
        ..world.route.clone()
    };
    assert!(items_for(&world.scope, &other_root, &post, &Facts::default()).is_empty());
}

#[test]
fn structured_items_are_opt_in_and_tool_updates_merge() {
    assert!(wants_items(
        &json!({"_meta": {"buzz": {"threadItems": true}}})
    ));
    assert!(!wants_items(
        &json!({"_meta": {"buzz": {"threadItems": "yes"}}})
    ));
    assert!(!wants_items(&json!({"cwd": "/"})));
    let mut snapshot = json!({});
    merge_tool(
        &mut snapshot,
        &json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "title": "Run tests", "status": "pending", "rawInput": {"cmd": "just test"}}),
    );
    merge_tool(
        &mut snapshot,
        &json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed", "title": null}),
    );
    assert_eq!(
        snapshot,
        json!({"toolCallId": "c1", "title": "Run tests", "status": "completed", "rawInput": {"cmd": "just test"}})
    );
}
