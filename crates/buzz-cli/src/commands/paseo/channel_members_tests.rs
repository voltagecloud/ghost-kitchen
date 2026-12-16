//! Planning tables, parsers, and `show`/`set` against a fixture relay.
use super::*;
use axum::{
    extract::State as Axum,
    routing::{get, post},
    Json, Router,
};
use buzz_sdk::sharing::Grant;
use nostr::{EventBuilder, Keys, Kind, Tag};
use std::sync::{Arc, Mutex};

use MemberRole::{Admin, Bot, Guest, Member, Owner};

pub(in crate::commands::paseo) fn key() -> PublicKey {
    Keys::generate().public_key()
}

fn person(name: &str) -> Identity {
    Identity {
        class: Class::Person,
        name: Some(name.into()),
        owner: None,
        live: false,
        bound: false,
    }
}

fn channel(id: Uuid) -> Channel {
    Channel {
        id,
        name: "team".into(),
        channel_type: "stream".into(),
        private: true,
        archived: false,
    }
}

/// A snapshot of one channel with `members`, where every key in
/// `community` and in the roster is a person unless `identities` says
/// otherwise.
fn snapshot(
    owner: PublicKey,
    id: Uuid,
    members: Option<Vec<(PublicKey, MemberRole)>>,
    community: Option<Vec<PublicKey>>,
) -> Snapshot {
    let mut identities = HashMap::new();
    for key in members
        .iter()
        .flatten()
        .map(|(key, _)| *key)
        .chain(community.iter().flatten().copied())
    {
        identities.insert(key, person("Someone"));
    }
    identities.insert(
        owner,
        Identity {
            class: Class::Owner,
            name: None,
            owner: None,
            live: false,
            bound: false,
        },
    );
    Snapshot {
        owner,
        acting: Acting::Owner,
        channels: vec![ChannelView {
            channel: channel(id),
            role: Owner,
            members,
        }],
        community,
        identities,
        shared: None,
        allowlists: None,
        guest_assignment: true,
        warnings: vec![],
    }
}

#[test]
fn plan_moves_people_between_roles_and_refuses_the_rest() {
    let (owner, id) = (key(), Uuid::new_v4());
    let (alice, bea, cy, dee, eve) = (key(), key(), key(), key(), key());
    let outsider = key();
    let members = vec![
        (owner, Owner),
        (alice, Member),
        (bea, Admin),
        (cy, Guest),
        (dee, Owner),
    ];
    let s = snapshot(owner, id, Some(members), Some(vec![owner, eve, alice]));
    use Desired::{Absent as A, Admin as Ad, Guest as G, Member as M};
    #[rustfmt::skip]
    let table: Vec<(PublicKey, Desired, Result<Option<Write>, Reason>)> = vec![
        (alice, M, Ok(None)),
        (alice, Ad, Ok(Some(Write::Put(Admin)))),
        (alice, A, Ok(Some(Write::Remove))),
        (bea, M, Ok(Some(Write::Put(Member)))),
        (bea, Ad, Ok(None)),
        (bea, A, Ok(Some(Write::Remove))),
        // A guest is raised by the same write as any role change.
        (cy, M, Ok(Some(Write::Put(Member)))),
        (cy, A, Ok(Some(Write::Remove))),
        // Another owner may be removed, never demoted or promoted here.
        (dee, A, Ok(Some(Write::Remove))),
        (dee, M, Err(Reason::OwnerRole)),
        (dee, Ad, Err(Reason::OwnerRole)),
        // New people come only from the community list.
        (eve, M, Ok(Some(Write::Put(Member)))),
        // A new person joins as a member; promotion is a separate change.
        (eve, Ad, Err(Reason::AddAsMember)),
        // The owner's key adds a person directly as a guest, in one write
        // that never grants posting first, and changes a member to guest.
        (eve, G, Ok(Some(Write::Put(Guest)))),
        (outsider, G, Err(Reason::NotCommunityMember)),
        (alice, G, Ok(Some(Write::Put(Guest)))),
        (bea, G, Ok(Some(Write::Put(Guest)))),
        (cy, G, Ok(None)),
        (dee, G, Err(Reason::OwnerRole)),
        (eve, A, Ok(None)),
        (outsider, M, Err(Reason::NotCommunityMember)),
        (outsider, A, Ok(None)),
        // Nobody removes, demotes or promotes themselves.
        (owner, A, Err(Reason::OwnKey)),
        (owner, M, Err(Reason::OwnKey)),
    ];
    for (who, desired, expected) in table {
        assert_eq!(plan(&s, id, &who, desired), expected, "{desired:?}");
    }
}

#[test]
fn plan_never_writes_agents_gateways_or_bots() {
    let (owner, id) = (key(), Uuid::new_v4());
    let (agent, gateway, theirs, their_gateway, bot) = (key(), key(), key(), key(), key());
    let members = vec![
        (owner, Owner),
        (agent, Member),
        (bot, Bot),
        (theirs, Member),
    ];
    let mut s = snapshot(
        owner,
        id,
        Some(members),
        Some(vec![agent, gateway, theirs, their_gateway, bot]),
    );
    for (who, class) in [
        (agent, Class::OwnAgent),
        (gateway, Class::OwnGateway),
        (theirs, Class::Agent),
        (their_gateway, Class::Gateway),
    ] {
        s.identities.insert(
            who,
            Identity {
                class,
                name: None,
                owner: None,
                live: false,
                bound: false,
            },
        );
    }
    for who in [agent, gateway, theirs, their_gateway, bot] {
        for desired in [
            Desired::Absent,
            Desired::Member,
            Desired::Admin,
            Desired::Guest,
        ] {
            assert_eq!(plan(&s, id, &who, desired), Err(Reason::NotAPerson));
        }
    }
}

#[test]
fn plan_refuses_unknown_archived_ineligible_and_last_owner() {
    let (owner, id) = (key(), Uuid::new_v4());
    let (alice, sole) = (key(), key());
    // Unknown roster: nothing is decided, not even for the owner.
    let s = snapshot(owner, id, None, Some(vec![alice]));
    assert_eq!(
        plan(&s, id, &alice, Desired::Member),
        Err(Reason::StateUnknown)
    );
    // Unknown community: nobody new can be added; existing people can change.
    let s = snapshot(owner, id, Some(vec![(owner, Admin), (alice, Member)]), None);
    assert_eq!(
        plan(&s, id, &key(), Desired::Member),
        Err(Reason::CommunityUnknown)
    );
    assert_eq!(
        plan(&s, id, &alice, Desired::Admin),
        Ok(Some(Write::Put(Admin)))
    );
    // The only owner is never removed; a co-owner may be.
    let mut s = snapshot(
        owner,
        id,
        Some(vec![(owner, Admin), (sole, Owner)]),
        Some(vec![]),
    );
    assert_eq!(plan(&s, id, &sole, Desired::Absent), Err(Reason::LastOwner));
    s.channels[0].members.as_mut().unwrap().push((alice, Owner));
    s.identities.insert(alice, person("Alice"));
    assert_eq!(
        plan(&s, id, &sole, Desired::Absent),
        Ok(Some(Write::Remove))
    );
    // Archived and unlisted channels.
    let mut s = snapshot(owner, id, Some(vec![(owner, Owner)]), Some(vec![alice]));
    s.channels[0].channel.archived = true;
    assert_eq!(
        plan(&s, id, &alice, Desired::Member),
        Err(Reason::ChannelArchived)
    );
    assert_eq!(
        plan(&s, Uuid::new_v4(), &alice, Desired::Member),
        Err(Reason::IneligibleChannel)
    );
}

pub(in crate::commands::paseo) fn signed(keys: &Keys, kind: u16, tags: Vec<Vec<String>>) -> Event {
    EventBuilder::new(Kind::Custom(kind), "")
        .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
        .sign_with_keys(keys)
        .unwrap()
}

pub(in crate::commands::paseo) fn p(key: &PublicKey, role: &str) -> Vec<String> {
    vec!["p".into(), key.to_hex(), String::new(), role.into()]
}

#[test]
fn rosters_with_duplicate_or_unknown_entries_are_unknown() {
    let relay = Keys::generate();
    let (a, b) = (key(), key());
    let roster = |tags| signed(&relay, 39002, tags);
    let d = vec!["d".to_string(), Uuid::new_v4().to_string()];
    assert_eq!(
        roster_members(&roster(vec![d.clone(), p(&a, "owner"), p(&b, "guest")])),
        Some(vec![(a, Owner), (b, Guest)])
    );
    assert_eq!(roster_members(&roster(vec![d.clone()])), Some(vec![]));
    for bad in [
        vec![d.clone(), p(&a, "owner"), p(&a, "member")],
        vec![d.clone(), p(&a, "overlord")],
        vec![d.clone(), vec!["p".into(), a.to_hex()]],
        vec![
            d.clone(),
            vec!["p".into(), "zz".into(), String::new(), "member".into()],
        ],
    ] {
        assert_eq!(roster_members(&roster(bad.clone())), None, "{bad:?}");
    }
}

#[test]
fn community_list_must_be_the_relays_own() {
    let relay = Keys::generate();
    let (a, b) = (key(), key());
    let tags = vec![
        vec!["-".to_string()],
        vec!["member".into(), a.to_hex()],
        vec!["member".into(), b.to_hex()],
        vec!["member".into(), a.to_hex()],
    ];
    let list = signed(&relay, KIND_NIP43_MEMBERSHIP_LIST as u16, tags.clone());
    assert_eq!(
        community_members(&list, relay.public_key()),
        Some(vec![a, b])
    );
    let forged = signed(&Keys::generate(), KIND_NIP43_MEMBERSHIP_LIST as u16, tags);
    assert_eq!(community_members(&forged, relay.public_key()), None);
    let bad = signed(
        &relay,
        KIND_NIP43_MEMBERSHIP_LIST as u16,
        vec![vec!["member".into(), "not-a-key".into()]],
    );
    assert_eq!(community_members(&bad, relay.public_key()), None);
}

pub(in crate::commands::paseo) fn profile(
    keys: &Keys,
    name: &str,
    attester: Option<&Keys>,
    broken: bool,
) -> Event {
    let mut builder = EventBuilder::new(Kind::Metadata, json!({ "name": name }).to_string());
    if let Some(attester) = attester {
        let auth = buzz_sdk::nip_oa::compute_auth_tag(attester, &keys.public_key(), "").unwrap();
        let mut tag: Vec<String> = serde_json::from_str(&auth).unwrap();
        if broken {
            tag[3] = "0".repeat(128);
        }
        builder = builder.tag(Tag::parse(tag).unwrap());
    }
    builder.sign_with_keys(keys).unwrap()
}

#[test]
fn classify_never_calls_an_unclear_key_a_person() {
    let owner = Keys::generate();
    let other = Keys::generate();
    let [person_k, own_agent, listed, their_agent, broken, own_gw, their_gw, attested_gw] =
        std::array::from_fn(|_| Keys::generate());
    let now = Timestamp::now().as_secs();
    let profiles = newest_profiles(vec![
        profile(&person_k, "Alice", None, false),
        profile(&own_agent, "Mine", Some(&owner), false),
        profile(&listed, "Listed", None, false),
        profile(&their_agent, "Theirs", Some(&other), false),
        profile(&broken, "Broken", Some(&other), true),
        // A gateway whose profile also attests an owner is still a gateway.
        profile(&attested_gw, "Gateway", Some(&owner), false),
    ]);
    let delegations = HashMap::from([
        (own_gw.public_key(), owner.public_key()),
        (their_gw.public_key(), other.public_key()),
        (attested_gw.public_key(), other.public_key()),
    ]);
    let listed_keys = HashSet::from([listed.public_key()]);
    let keys: Vec<PublicKey> = [
        &owner,
        &person_k,
        &own_agent,
        &listed,
        &their_agent,
        &broken,
        &own_gw,
        &their_gw,
        &attested_gw,
    ]
    .iter()
    .map(|k| k.public_key())
    .collect();
    let classes = classify(
        owner.public_key(),
        &keys,
        &profiles,
        &delegations,
        &HashMap::new(),
        &listed_keys,
        now,
    );
    let class = |k: &Keys| {
        let identity = &classes[&k.public_key()];
        (identity.class, identity.owner)
    };
    let (me, them) = (Some(owner.public_key()), Some(other.public_key()));
    assert_eq!(class(&owner), (Class::Owner, None));
    assert_eq!(class(&person_k), (Class::Person, None));
    assert_eq!(
        classes[&person_k.public_key()].name.as_deref(),
        Some("Alice")
    );
    assert_eq!(class(&own_agent), (Class::OwnAgent, me));
    assert_eq!(class(&listed), (Class::OwnAgent, me));
    assert_eq!(class(&their_agent), (Class::Agent, them));
    // An attestation that does not verify still makes an agent, with no owner.
    assert_eq!(class(&broken), (Class::Agent, None));
    assert_eq!(class(&own_gw), (Class::OwnGateway, me));
    assert_eq!(class(&their_gw), (Class::Gateway, them));
    assert_eq!(class(&attested_gw), (Class::Gateway, them));
}

#[test]
fn refusal_maps_relay_text_to_fixed_reasons() {
    let relay = |text: &str| CliError::Relay {
        status: 400,
        body: text.into(),
    };
    for (text, reason) in [
        ("invalid: actor not authorized", Reason::NotAllowed),
        (
            "invalid: only owners/admins may change an active member's role",
            Reason::NotAllowed,
        ),
        (
            "invalid: only owners/admins may grant elevated roles",
            Reason::NotAllowed,
        ),
        (
            "invalid: only members can add people in this channel",
            Reason::NotAllowed,
        ),
        ("invalid: actor is not an active member", Reason::NotAllowed),
        (
            "invalid: policy:nobody — this agent has disabled external channel additions",
            Reason::PersonRefusesAdditions,
        ),
        ("invalid: channel is archived", Reason::ChannelArchived),
        (
            "invalid: cannot demote the last owner — transfer ownership first",
            Reason::LastOwner,
        ),
        ("invalid: something new", Reason::RelayRefused),
    ] {
        assert_eq!(refusal(&relay(text)), reason, "{text}");
    }
    assert_eq!(
        refusal(&CliError::Other(
            "relay rejected event: invalid: channel is archived".into()
        )),
        Reason::ChannelArchived
    );
    assert_eq!(
        refusal(&CliError::Auth("expired".into())),
        Reason::RelayRefused
    );
    assert_eq!(
        refusal(&CliError::Other("network error: connection refused".into())),
        Reason::RelayRefused
    );
}

#[test]
fn parse_changes_rejects_malformed_input() {
    let channel = Uuid::new_v4();
    let hex = key().to_hex();
    let one =
        |pubkey: &str, role: &str| json!({"channel_id": channel, "pubkey": pubkey, "role": role});
    let input = |changes: Vec<Value>| json!({ "changes": changes }).to_string();
    assert_eq!(
        parse_changes(&input(vec![one(&hex, "admin")])).unwrap(),
        vec![(channel, PublicKey::from_hex(&hex).unwrap(), Desired::Admin)]
    );
    // The owner's key may ask for a guest; the plan decides who may.
    assert_eq!(
        parse_changes(&input(vec![one(&hex, "guest")])).unwrap(),
        vec![(channel, PublicKey::from_hex(&hex).unwrap(), Desired::Guest)]
    );
    for bad in [
        input(vec![]),
        input(vec![one(&hex, "member"); 2]),
        input(vec![one(&hex.to_uppercase(), "member")]),
        input(vec![one(&hex, "owner")]),
        input(vec![one(&hex, "bot")]),
        json!({"changes": [one(&hex, "member")], "extra": true}).to_string(),
        input((0..=MAX_CHANGES).map(|_| one(&hex, "member")).collect()),
    ] {
        assert!(
            matches!(parse_changes(&bad), Err(CliError::Usage(_))),
            "{bad}"
        );
    }
}

/// A fixture relay: rosters are tag lists signed on read; membership writes
/// apply to them unless `refusal` is set.
#[derive(Default)]
pub(in crate::commands::paseo) struct Relay {
    keys: Option<Keys>,
    pub(in crate::commands::paseo) rosters: Vec<(Uuid, Vec<Vec<String>>)>,
    pub(in crate::commands::paseo) metadata: Vec<Value>,
    pub(in crate::commands::paseo) community: Option<Vec<PublicKey>>,
    pub(in crate::commands::paseo) events: Vec<Event>,
    pub(in crate::commands::paseo) writes: Vec<Event>,
    pub(in crate::commands::paseo) refusal: Option<String>,
    /// NIP-11 `supported_extensions`.
    pub(in crate::commands::paseo) extensions: Vec<String>,
    /// The NIP-11 document cannot be read.
    pub(in crate::commands::paseo) info_fails: bool,
    /// Reads of this person's gateway delegation heads (kind 30181) fail.
    pub(in crate::commands::paseo) heads_fail: Option<PublicKey>,
}

fn tag_matches(event: &Value, filter: &Value) -> bool {
    ["#d", "#p", "#h"].iter().all(|key| {
        filter[key].as_array().is_none_or(|wanted| {
            event["tags"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t[0] == key[1..] && wanted.contains(&t[1]))
        })
    })
}

async fn query(
    Axum(state): Axum<Arc<Mutex<Relay>>>,
    Json(filters): Json<Value>,
) -> Result<Json<Value>, axum::http::StatusCode> {
    let state = state.lock().unwrap();
    let f = &filters[0];
    assert_eq!(f["consistency"], "strong", "{f}");
    // Only after a write, so the snapshot read before it still succeeds.
    if state.heads_fail.is_some_and(|key| {
        !state.writes.is_empty()
            && f["kinds"][0].as_u64() == Some(30181)
            && f["authors"] == json!([key])
    }) {
        return Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    }
    let relay = state.keys.clone().unwrap();
    let candidates: Vec<Value> = match f["kinds"][0].as_u64().unwrap() {
        39002 => state
            .rosters
            .iter()
            .map(|(channel, entries)| {
                let mut tags = vec![vec!["d".to_string(), channel.to_string()]];
                tags.extend(entries.iter().cloned());
                json!(signed(&relay, 39002, tags))
            })
            .collect(),
        39000 => state.metadata.clone(),
        13534 => state
            .community
            .iter()
            .map(|keys| {
                let tags = keys
                    .iter()
                    .map(|k| vec!["member".to_string(), k.to_hex()])
                    .collect();
                json!(signed(&relay, 13534, tags))
            })
            .collect(),
        _ => state.events.iter().map(|e| json!(e)).collect(),
    };
    let values: Vec<Value> = candidates
        .into_iter()
        .filter(|e| f["kinds"].as_array().unwrap().contains(&e["kind"]))
        .filter(|e| {
            f["authors"]
                .as_array()
                .is_none_or(|authors| e["pubkey"].is_null() || authors.contains(&e["pubkey"]))
        })
        .filter(|e| tag_matches(e, f))
        .collect();
    Ok(Json(json!(values)))
}

async fn publish(Axum(state): Axum<Arc<Mutex<Relay>>>, Json(event): Json<Event>) -> Json<Value> {
    event.verify().unwrap();
    let mut state = state.lock().unwrap();
    let tag = |key: &str| {
        event.tags.iter().find_map(|t| match t.as_slice() {
            [k, v, ..] if k == key => Some(v.clone()),
            _ => None,
        })
    };
    assert!(tag("nonce").is_some(), "membership writes carry a nonce");
    // A duplicate is accepted without being applied, as the relay answers a
    // resent event.
    let message = state.refusal.clone().unwrap_or_default();
    let accepted = message.is_empty() || message.starts_with("duplicate");
    if message.is_empty() {
        let channel = Uuid::parse_str(&tag("h").unwrap()).unwrap();
        let key = tag("p").unwrap();
        let entries = &mut state
            .rosters
            .iter_mut()
            .find(|(id, _)| *id == channel)
            .unwrap()
            .1;
        entries.retain(|t| !(t[0] == "p" && t[1] == key));
        match event.kind.as_u16() {
            9000 => entries.push(vec!["p".into(), key, String::new(), tag("role").unwrap()]),
            9001 => {}
            other => panic!("unexpected write kind {other}"),
        }
    }
    let id = event.id;
    state.writes.push(event);
    Json(json!({"accepted": accepted, "event_id": id, "message": message}))
}

pub(in crate::commands::paseo) struct Fixture {
    pub(in crate::commands::paseo) client: BuzzClient,
    pub(in crate::commands::paseo) owner: Keys,
    pub(in crate::commands::paseo) relay: Arc<Mutex<Relay>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    pub(in crate::commands::paseo) async fn new() -> Self {
        let owner = Keys::generate();
        let relay = Arc::new(Mutex::new(Relay {
            keys: Some(Keys::generate()),
            community: Some(vec![]),
            extensions: vec![GATEWAY_OWNER_ROLE.into()],
            ..Relay::default()
        }));
        let app = Router::new()
            .route(
                "/",
                get(|Axum(state): Axum<Arc<Mutex<Relay>>>| async move {
                    let state = state.lock().unwrap();
                    if state.info_fails {
                        return Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
                    }
                    Ok(Json(json!({
                        "self": state.keys.as_ref().unwrap().public_key(),
                        "supported_extensions": state.extensions,
                    })))
                }),
            )
            .route("/query", post(query))
            .route("/events", post(publish))
            .with_state(relay.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            client: BuzzClient::new(url, owner.clone(), None, None).unwrap(),
            owner,
            relay,
            server,
        }
    }

    pub(in crate::commands::paseo) fn channel(
        &self,
        name: &str,
        kind: &str,
        archived: bool,
        owner_role: &str,
    ) -> Uuid {
        let channel = Uuid::new_v4();
        let mut tags = vec![
            json!(["d", channel]),
            json!(["name", name]),
            json!(["t", kind]),
        ];
        if archived {
            tags.push(json!(["archived", "true"]));
        }
        let mut relay = self.relay.lock().unwrap();
        relay.metadata.push(json!({"kind": 39000, "tags": tags}));
        relay
            .rosters
            .push((channel, vec![p(&self.owner.public_key(), owner_role)]));
        channel
    }

    pub(in crate::commands::paseo) fn list(&self, channel: Uuid, key: PublicKey, role: &str) {
        let mut relay = self.relay.lock().unwrap();
        relay
            .rosters
            .iter_mut()
            .find(|(id, _)| *id == channel)
            .unwrap()
            .1
            .push(p(&key, role));
    }

    /// A person with a profile, on the community list.
    pub(in crate::commands::paseo) fn person(&self, name: &str) -> PublicKey {
        let keys = Keys::generate();
        let mut relay = self.relay.lock().unwrap();
        relay.events.push(profile(&keys, name, None, false));
        relay
            .community
            .get_or_insert_default()
            .push(keys.public_key());
        keys.public_key()
    }

    pub(in crate::commands::paseo) fn roles(&self, channel: Uuid) -> Vec<(String, String)> {
        let relay = self.relay.lock().unwrap();
        let entries = &relay
            .rosters
            .iter()
            .find(|(id, _)| *id == channel)
            .unwrap()
            .1;
        entries
            .iter()
            .map(|t| (t[1].clone(), t[3].clone()))
            .collect()
    }

    pub(in crate::commands::paseo) fn write_count(&self) -> usize {
        self.relay.lock().unwrap().writes.len()
    }

    async fn set(&self, changes: &[(Uuid, PublicKey, &str)]) -> Value {
        let changes: Vec<Value> = changes
            .iter()
            .map(|(channel, key, role)| json!({"channel_id": channel, "pubkey": key, "role": role}))
            .collect();
        set(
            &self.client,
            self.owner.public_key(),
            Acting::Owner,
            &json!({ "changes": changes }).to_string(),
        )
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn show_lists_posting_channels_members_and_community() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "admin");
    let old = f.channel("old", "stream", true, "owner");
    f.channel("dm", "dm", false, "member");
    f.channel("guest", "forum", false, "guest");
    let alice = f.person("Alice");
    let gateway = Keys::generate();
    let now = Timestamp::now().as_secs();
    let delegation = Delegation::grant(gateway.public_key(), now + 3600, now)
        .unwrap()
        .sign_with_keys(&f.owner)
        .unwrap();
    f.relay.lock().unwrap().events.push(delegation);
    f.list(team, alice, "member");
    f.list(team, gateway.public_key(), "member");

    let show = load(&f.client, f.owner.public_key(), Acting::Owner)
        .await
        .unwrap()
        .to_json();
    let channels = show["channels"].as_array().unwrap();
    assert_eq!(channels.len(), 2, "{show}");
    // An archived channel stays listed, marked, with its members.
    assert_eq!(channels[0]["name"], "old");
    assert_eq!(channels[0]["channel_id"], json!(old));
    assert_eq!(channels[0]["archived"], true);
    assert_eq!(channels[0]["members"].as_array().unwrap().len(), 1);
    assert_eq!(channels[1]["name"], "team");
    assert_eq!(channels[1]["archived"], false);
    assert_eq!(channels[1]["role"], "admin");
    assert_eq!(channels[1]["members"].as_array().unwrap().len(), 3);
    assert_eq!(show["community_known"], true);
    let community: Vec<_> = show["identities"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["community"] == true)
        .map(|i| i["pubkey"].clone())
        .collect();
    assert_eq!(community, vec![json!(alice)]);
    let class = |key: &PublicKey| {
        show["identities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["pubkey"] == json!(key))
            .map(|i| i["class"].clone())
    };
    assert_eq!(class(&alice), Some(json!("person")));
    assert_eq!(class(&gateway.public_key()), Some(json!("own_gateway")));
    assert_eq!(class(&f.owner.public_key()), Some(json!("self")));

    // No community list: nobody is marked, so nobody can be added.
    f.relay.lock().unwrap().community = None;
    let show = load(&f.client, f.owner.public_key(), Acting::Owner)
        .await
        .unwrap()
        .to_json();
    assert_eq!(show["community_known"], false);
    assert!(!show.to_string().contains("\"community\":true"));
}

#[tokio::test]
async fn set_applies_each_change_and_confirms_it_by_re_reading() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let (alice, bea) = (f.person("Brokkr"), f.person("Brokkr"));
    f.list(team, bea, "admin");

    let report = f
        .set(&[(team, alice, "member"), (team, bea, "member")])
        .await;
    let results = report["results"].as_array().unwrap();
    for (result, write) in results.iter().zip(["member", "member"]) {
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["confirmed"], "member", "{result}");
        assert_eq!(result["write"], write, "{result}");
    }
    let roles = f.roles(team);
    assert!(roles.contains(&(alice.to_hex(), "member".into())));
    assert!(roles.contains(&(bea.to_hex(), "member".into())));
    assert_eq!(f.write_count(), 2);
    assert!(
        report.get("snapshot").is_none(),
        "callers re-read with show"
    );

    // Already there: nothing is sent.
    let report = f.set(&[(team, alice, "member")]).await;
    assert_eq!(report["results"][0]["ok"], true);
    assert_eq!(report["results"][0]["write"], Value::Null);
    assert_eq!(f.write_count(), 2);

    let report = f.set(&[(team, alice, "absent")]).await;
    assert_eq!(report["results"][0]["confirmed"], "absent");
    assert_eq!(report["results"][0]["write"], "remove");
}

#[tokio::test]
async fn set_reports_relay_refusals_and_local_refusals_without_writing() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "member");
    let alice = f.person("Alice");
    f.list(team, alice, "member");
    f.relay.lock().unwrap().refusal = Some("invalid: actor not authorized".into());
    let report = f.set(&[(team, alice, "absent")]).await;
    let result = &report["results"][0];
    assert_eq!(result["ok"], false);
    assert_eq!(result["reason"], "not_allowed");
    assert_eq!(result["confirmed"], "member");
    assert!(result["detail"]
        .as_str()
        .unwrap()
        .contains("actor not authorized"));
    assert_eq!(f.write_count(), 1);

    // Local refusals send nothing: an agent, the owner, a non-community key.
    let agent = Keys::generate();
    f.relay
        .lock()
        .unwrap()
        .events
        .push(profile(&agent, "Agent", Some(&f.owner), false));
    f.list(team, agent.public_key(), "member");
    let report = f
        .set(&[
            (team, agent.public_key(), "absent"),
            (team, f.owner.public_key(), "member"),
            (team, key(), "member"),
        ])
        .await;
    let reasons: Vec<_> = report["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["reason"].clone())
        .collect();
    assert_eq!(
        reasons,
        vec![
            json!("not_a_person"),
            json!("own_key"),
            json!("not_community_member")
        ]
    );
    assert_eq!(f.write_count(), 1, "no write for a local refusal");
}

#[tokio::test]
async fn an_accepted_write_the_re_read_does_not_show_is_unconfirmed() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let alice = f.person("Alice");
    f.list(team, alice, "member");
    // Accepted as an already-stored event, so the roster does not change.
    f.relay.lock().unwrap().refusal = Some("duplicate: already have this event".into());
    let report = f.set(&[(team, alice, "admin")]).await;
    let result = &report["results"][0];
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["reason"], "unconfirmed", "{result}");
    assert_eq!(result["confirmed"], "member");
}

#[tokio::test]
async fn delegated_keys_cannot_use_channel_members() {
    let f = Fixture::new().await;
    let agent = Keys::generate();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&f.owner, &agent.public_key(), "").unwrap();
    let tag = buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap();
    let delegated = BuzzClient::new(
        f.client.relay_url().to_owned(),
        agent,
        Some(tag),
        Some(auth),
    )
    .unwrap();
    for command in [
        ChannelMembersCmd::Show { owner: None },
        ChannelMembersCmd::Set { owner: None },
    ] {
        let error = dispatch(command, &delegated).await.unwrap_err();
        assert!(matches!(error, CliError::Auth(_)), "{error}");
    }
    assert_eq!(f.write_count(), 0);
}

#[tokio::test]
async fn removing_two_co_owners_in_one_set_keeps_the_last() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "admin");
    let (one, two) = (f.person("One"), f.person("Two"));
    f.list(team, one, "owner");
    f.list(team, two, "owner");
    let report = f.set(&[(team, one, "absent"), (team, two, "absent")]).await;
    let results = report["results"].as_array().unwrap();
    assert_eq!(results[0]["ok"], true, "{report}");
    assert_eq!(results[1]["reason"], "last_owner", "{report}");
    assert_eq!(results[1]["write"], Value::Null, "{report}");
    assert_eq!(f.write_count(), 1);
    assert!(f.roles(team).contains(&(two.to_hex(), "owner".into())));
}

#[test]
fn show_output_larger_than_the_plugin_reads_fails_visibly() {
    let (owner, id) = (key(), Uuid::new_v4());
    let members: Vec<(PublicKey, MemberRole)> = (0..900).map(|_| (key(), Member)).collect();
    let mut s = snapshot(owner, id, Some(members), Some(vec![]));
    assert!(bounded(&s).is_ok(), "one channel of 900 fits");
    let view = s.channels[0].clone();
    for _ in 0..3 {
        let mut copy = view.clone();
        copy.channel.id = Uuid::new_v4();
        s.channels.push(copy);
    }
    let error = bounded(&s).unwrap_err();
    assert!(
        error.to_string().contains("exceeded the exhaustive"),
        "{error}"
    );
}

fn identity(class: Class, owner: Option<PublicKey>) -> Identity {
    Identity {
        class,
        name: None,
        owner,
        live: false,
        bound: false,
    }
}

#[test]
fn solo_means_private_with_only_you_your_agents_and_your_gateways() {
    let (owner, mine, gateway, alice, theirs, unknown) = (key(), key(), key(), key(), key(), key());
    let identities: HashMap<PublicKey, Identity> = [
        (owner, identity(Class::Owner, None)),
        (mine, identity(Class::OwnAgent, Some(owner))),
        (gateway, identity(Class::OwnGateway, Some(owner))),
        (alice, person("Alice")),
        (theirs, identity(Class::Agent, Some(alice))),
    ]
    .into();
    let yours = vec![(owner, Owner), (mine, Bot), (gateway, Member)];
    assert!(solo(owner, true, &yours, &identities));
    assert!(solo(owner, true, &vec![(owner, Owner)], &identities));
    // Anyone in the community may join an open channel.
    assert!(!solo(owner, false, &yours, &identities));
    for extra in [alice, theirs, unknown] {
        let mut members = yours.clone();
        members.push((extra, Member));
        assert!(!solo(owner, true, &members, &identities), "{extra}");
    }
    // A channel you are not in is not yours alone.
    assert!(!solo(owner, true, &vec![(mine, Owner)], &identities));
}

#[test]
fn shared_agents_need_a_current_grant_from_an_owner_in_the_channel() {
    let (owner, alice) = (Keys::generate(), Keys::generate());
    let (mine, private, theirs, absent_owner) = (key(), key(), key(), key());
    let outsider = Keys::generate();
    let id = Uuid::new_v4();
    let mut s = snapshot(
        owner.public_key(),
        id,
        Some(vec![
            (owner.public_key(), Owner),
            (alice.public_key(), Member),
            (mine, Bot),
            (private, Bot),
            (theirs, Bot),
            (absent_owner, Bot),
        ]),
        None,
    );
    s.identities.extend([
        (mine, identity(Class::OwnAgent, Some(owner.public_key()))),
        (private, identity(Class::OwnAgent, Some(owner.public_key()))),
        (theirs, identity(Class::Agent, Some(alice.public_key()))),
        (
            absent_owner,
            identity(Class::Agent, Some(outsider.public_key())),
        ),
    ]);
    let grant = |signer: &Keys, agent: PublicKey, enabled: bool| {
        Grant::builder(agent, id, enabled)
            .unwrap()
            .sign_with_keys(signer)
            .unwrap()
    };
    let grants = vec![
        grant(&owner, mine, true),
        grant(&owner, private, false),
        grant(&alice, theirs, true),
        // An owner who is not in the channel cannot share there.
        grant(&outsider, absent_owner, true),
        // Only the agent's own owner shares it.
        grant(&alice, private, true),
    ];
    let shared = shared_in(&s, grants, Timestamp::now().as_secs());
    let mut found = shared[&id].clone();
    found.sort_by_key(PublicKey::to_hex);
    let mut expected = vec![mine, theirs];
    expected.sort_by_key(PublicKey::to_hex);
    assert_eq!(found, expected);
    // `show` names them per channel; unknown stays null.
    assert_eq!(s.to_json()["channels"][0]["shared_agents"], Value::Null);
    s.shared = Some(shared);
    assert_eq!(
        s.to_json()["channels"][0]["shared_agents"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn audiences_mark_solo_channels_count_people_and_show_names_shared_agents() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let agent = Keys::generate();
    {
        let mut relay = f.relay.lock().unwrap();
        // Make the channel private, as solo requires.
        let metadata = relay
            .metadata
            .iter_mut()
            .find(|m| m["tags"][0][1] == json!(team))
            .unwrap();
        metadata["tags"]
            .as_array_mut()
            .unwrap()
            .push(json!(["private"]));
        relay
            .events
            .push(profile(&agent, "Builder", Some(&f.owner), false));
        relay.events.push(
            Grant::builder(agent.public_key(), team, true)
                .unwrap()
                .sign_with_keys(&f.owner)
                .unwrap(),
        );
    }
    f.list(team, agent.public_key(), "bot");
    let channel = Channel {
        id: team,
        name: "team".into(),
        channel_type: "stream".into(),
        private: true,
        archived: false,
    };
    assert_eq!(
        audiences(&f.client, std::slice::from_ref(&channel))
            .await
            .unwrap(),
        HashMap::from([(
            team,
            Audience {
                solo: true,
                people: 0
            }
        )])
    );
    let mut snapshot = load(&f.client, f.owner.public_key(), Acting::Owner)
        .await
        .unwrap();
    read_shared(&f.client, &mut snapshot).await;
    assert_eq!(
        snapshot.to_json()["channels"][0]["shared_agents"],
        json!([agent.public_key()])
    );
    // A person joins: the channel is no longer solo. A person in the bot
    // role is not counted among the people, as People in channels lists them.
    let alice = f.person("Alice");
    f.list(team, alice, "member");
    let huddle = f.person("Huddle");
    f.list(team, huddle, "bot");
    assert_eq!(
        audiences(&f.client, std::slice::from_ref(&channel))
            .await
            .unwrap(),
        HashMap::from([(
            team,
            Audience {
                solo: false,
                people: 1
            }
        )])
    );
}

#[tokio::test]
async fn open_channels_are_never_solo_and_need_no_read() {
    // Nothing listens here: any relay read would fail the call.
    let client =
        BuzzClient::new("http://127.0.0.1:9".into(), Keys::generate(), None, None).unwrap();
    let open = Channel {
        private: false,
        ..channel(Uuid::new_v4())
    };
    assert_eq!(
        solo_channels(&client, std::slice::from_ref(&open))
            .await
            .unwrap(),
        HashMap::from([(open.id, false)])
    );
    assert!(solo_channels(&client, &[channel(Uuid::new_v4())])
        .await
        .is_err());
}

#[tokio::test]
async fn an_open_channel_counts_its_people_and_is_never_solo() {
    let f = Fixture::new().await;
    let lobby = f.channel("lobby", "stream", false, "owner");
    let alice = f.person("Alice");
    f.list(lobby, alice, "member");
    let open = Channel {
        id: lobby,
        name: "lobby".into(),
        channel_type: "stream".into(),
        private: false,
        archived: false,
    };
    assert_eq!(
        audiences(&f.client, std::slice::from_ref(&open))
            .await
            .unwrap(),
        HashMap::from([(
            lobby,
            Audience {
                solo: false,
                people: 1
            }
        )])
    );
}

/// The [`snapshot`] seen by the owner's gateway holding `permissions`, with
/// the owner in `owner_role`.
fn delegated(
    owner: PublicKey,
    id: Uuid,
    members: Vec<(PublicKey, MemberRole)>,
    community: Vec<PublicKey>,
    permissions: Permissions,
    owner_role: MemberRole,
) -> Snapshot {
    let mut snapshot = snapshot(owner, id, Some(members), Some(community));
    snapshot.acting = Acting::Gateway(permissions);
    snapshot.channels[0].role = owner_role;
    snapshot
}

/// A delegated snapshot for other test modules.
pub(in crate::commands::paseo) fn delegated_snapshot(
    owner: PublicKey,
    id: Uuid,
    members: Vec<(PublicKey, MemberRole)>,
    community: Vec<PublicKey>,
    permissions: Permissions,
) -> Snapshot {
    delegated(owner, id, members, community, permissions, Owner)
}

#[test]
fn nobody_removes_demotes_or_transfers_ownership_from_themselves_or_others() {
    use Desired::{Absent, Admin as ToAdmin, Guest as ToGuest, Member as ToMember};
    let (owner, id) = (key(), Uuid::new_v4());
    let (admin, co_owner, member) = (key(), key(), key());
    let members = vec![
        (owner, Owner),
        (admin, Admin),
        (co_owner, Owner),
        (member, Member),
    ];
    let community = vec![admin, co_owner, member];
    let all: Permissions = Permission::ALL.into_iter().collect();
    let snapshots = [
        snapshot(owner, id, Some(members.clone()), Some(community.clone())),
        delegated(owner, id, members.clone(), community.clone(), all, Owner),
        // The acting key holds only admin in the channel.
        {
            let mut s = snapshot(owner, id, Some(members.clone()), Some(community.clone()));
            s.channels[0].role = Admin;
            s
        },
    ];
    for s in &snapshots {
        // Never yourself, whatever the role asked for, even a no-op.
        for desired in [Absent, ToMember, ToAdmin, ToGuest] {
            assert_eq!(
                plan(s, id, &owner, desired),
                Err(Reason::OwnKey),
                "{desired:?}"
            );
        }
        // Ownership of others never changes here.
        for desired in [ToMember, ToAdmin, ToGuest] {
            assert!(plan(s, id, &co_owner, desired).is_err(), "{desired:?}");
        }
    }
}

#[test]
fn delegated_plans_only_the_four_granted_transitions() {
    let (owner, id) = (key(), Uuid::new_v4());
    let (member, admin, guest, co_owner, newcomer) = (key(), key(), key(), key(), key());
    let members = vec![
        (owner, Owner),
        (member, Member),
        (admin, Admin),
        (guest, Guest),
        (co_owner, Owner),
    ];
    let community = vec![member, admin, guest, co_owner, newcomer];
    let all: Permissions = Permission::ALL.into_iter().collect();
    let s = delegated(owner, id, members.clone(), community.clone(), all, Owner);
    use Desired::{Absent, Admin as ToAdmin, Member as ToMember};
    assert_eq!(
        plan(&s, id, &newcomer, ToMember),
        Ok(Some(Write::Put(Member)))
    );
    assert_eq!(plan(&s, id, &newcomer, ToAdmin), Err(Reason::AddAsMember));
    // The delegated membership API has no guest path: assign from Setup.
    for who in [newcomer, member, admin] {
        assert_eq!(
            plan(&s, id, &who, Desired::Guest),
            Err(Reason::GuestFromSetup)
        );
    }
    assert_eq!(plan(&s, id, &guest, Desired::Guest), Ok(None));
    assert_eq!(plan(&s, id, &member, Absent), Ok(Some(Write::Remove)));
    assert_eq!(plan(&s, id, &member, ToAdmin), Ok(Some(Write::Put(Admin))));
    assert_eq!(plan(&s, id, &admin, ToMember), Ok(Some(Write::Put(Member))));
    assert_eq!(plan(&s, id, &admin, Absent), Err(Reason::DemoteFirst));
    assert_eq!(plan(&s, id, &co_owner, Absent), Err(Reason::OwnerRole));
    assert_eq!(plan(&s, id, &co_owner, ToMember), Err(Reason::OwnerRole));
    assert_eq!(plan(&s, id, &guest, ToMember), Err(Reason::NotAllowed));
    assert_eq!(plan(&s, id, &guest, Absent), Err(Reason::NotAllowed));
    assert_eq!(plan(&s, id, &owner, Absent), Err(Reason::OwnKey));

    // Each transition needs its own permission.
    let members_only = Permissions::NONE.with(Permission::ChannelMembers);
    let s = delegated(
        owner,
        id,
        members.clone(),
        community.clone(),
        members_only,
        Owner,
    );
    assert_eq!(
        plan(&s, id, &newcomer, ToMember),
        Ok(Some(Write::Put(Member)))
    );
    assert_eq!(
        plan(&s, id, &member, ToAdmin),
        Err(Reason::PermissionMissing)
    );
    assert_eq!(
        plan(&s, id, &admin, ToMember),
        Err(Reason::PermissionMissing)
    );
    let admins_only = Permissions::NONE.with(Permission::ChannelAdmins);
    let s = delegated(
        owner,
        id,
        members.clone(),
        community.clone(),
        admins_only,
        Owner,
    );
    assert_eq!(
        plan(&s, id, &newcomer, ToMember),
        Err(Reason::PermissionMissing)
    );
    assert_eq!(
        plan(&s, id, &member, Absent),
        Err(Reason::PermissionMissing)
    );
    assert_eq!(plan(&s, id, &member, ToAdmin), Ok(Some(Write::Put(Admin))));

    // Within the owner's current role: a member owner may only add.
    let s = delegated(owner, id, members, community, all, Member);
    assert_eq!(
        plan(&s, id, &newcomer, ToMember),
        Ok(Some(Write::Put(Member)))
    );
    assert_eq!(plan(&s, id, &member, Absent), Err(Reason::NotAllowed));
    assert_eq!(plan(&s, id, &member, ToAdmin), Err(Reason::NotAllowed));
}

#[test]
fn delegated_writes_name_the_transition_and_relay_refusals_map_to_reasons() {
    use super::super::delegated::Change;
    assert_eq!(delegated_change(None, Write::Put(Member)), Change::Add);
    assert_eq!(
        delegated_change(Some(Member), Write::Remove),
        Change::Remove
    );
    assert_eq!(
        delegated_change(Some(Member), Write::Put(Admin)),
        Change::Promote
    );
    assert_eq!(
        delegated_change(Some(Admin), Write::Put(Member)),
        Change::Demote
    );
    let relay = |text: &str| {
        refusal(&CliError::Relay {
            status: 400,
            body: text.into(),
        })
    };
    assert_eq!(
        relay("restricted: the gateway grant does not include the channel-admins permission"),
        Reason::PermissionMissing
    );
    assert_eq!(
        relay("restricted: the gateway has no active delegation"),
        Reason::NoDelegation
    );
    assert_eq!(
        relay("restricted: demote the admin to a member before removing them"),
        Reason::DemoteFirst
    );
    assert_eq!(
        relay("restricted: the owner's current channel role does not allow this change"),
        Reason::NotAllowed
    );
}

pub(in crate::commands::paseo) fn grant(
    owner: &Keys,
    gateway: PublicKey,
    created_at: u64,
    expires_at: u64,
) -> Event {
    Delegation::grant(gateway, expires_at, created_at)
        .unwrap()
        .sign_with_keys(owner)
        .unwrap()
}

pub(in crate::commands::paseo) fn revoke(
    owner: &Keys,
    gateway: PublicKey,
    created_at: u64,
) -> Event {
    Delegation::revoke(gateway, created_at)
        .unwrap()
        .sign_with_keys(owner)
        .unwrap()
}

/// A gateway's own profile naming its owner (the gateway's half of the
/// two-sided binding).
pub(in crate::commands::paseo) fn gateway_profile(
    keys: &Keys,
    name: &str,
    owner: PublicKey,
) -> Event {
    EventBuilder::new(Kind::Metadata, json!({ "name": name }).to_string())
        .tag(
            Tag::parse([
                buzz_sdk::gateway::GATEWAY_PROFILE_TAG,
                owner.to_hex().as_str(),
            ])
            .unwrap(),
        )
        .sign_with_keys(keys)
        .unwrap()
}

#[test]
fn a_gateway_classes_alike_from_its_own_daemon_and_from_anyone_elses() {
    let [owner, gateway, bea, mallory] = std::array::from_fn(|_| Keys::generate());
    let (a, ga, b, m) = (
        owner.public_key(),
        gateway.public_key(),
        bea.public_key(),
        mallory.public_key(),
    );
    let now = Timestamp::now().as_secs();
    let keys = [a, ga, b];
    let profiles = newest_profiles(vec![gateway_profile(&gateway, "Avery (Paseo)", a)]);
    let none = HashSet::new();
    for live in [HashMap::from([(ga, a)]), HashMap::new()] {
        // The owner's hosted daemon reads with the gateway key; Bea's with hers.
        let hosted = classify(ga, &keys, &profiles, &HashMap::new(), &live, &none, now);
        let beas = classify(b, &keys, &profiles, &HashMap::new(), &live, &none, now);
        let expected = Identity {
            class: Class::Gateway,
            name: Some("Avery (Paseo)".into()),
            owner: Some(a),
            live: !live.is_empty(),
            bound: true,
        };
        assert_eq!(hosted[&ga], expected, "the reading gateway is never self");
        assert_eq!(beas[&ga], expected);
        assert_eq!(hosted[&a].class, Class::Person);
        assert_eq!(beas[&b].class, Class::Owner);
        assert_eq!(hosted[&b].class, Class::Person);
    }
    // Review B1 on #412: a head that Mallory signs about Bea's own key never
    // makes Bea `self`-less on her daemon, and elsewhere she is an unbound
    // gateway, which readers judge as herself.
    let heads = HashMap::from([(b, m)]);
    let beas = classify(b, &keys, &profiles, &heads, &HashMap::new(), &none, now);
    assert_eq!(beas[&b].class, Class::Owner);
    let hosted = classify(ga, &keys, &profiles, &heads, &HashMap::new(), &none, now);
    assert_eq!(
        (hosted[&b].class, hosted[&b].bound),
        (Class::Gateway, false)
    );
}

/// A relay of `events` answering `lookup` filters by kind and author.
fn answer(events: &[Event], filter: &Value) -> Vec<Event> {
    events
        .iter()
        .filter(|e| {
            filter["kinds"]
                .as_array()
                .unwrap()
                .contains(&json!(e.kind.as_u16()))
                && filter["authors"]
                    .as_array()
                    .is_none_or(|authors| authors.contains(&json!(e.pubkey.to_hex())))
        })
        .cloned()
        .collect()
}

#[tokio::test]
async fn only_a_two_sided_live_binding_makes_a_gateway_live() {
    let [a, c, d, e1, e2, f, bot, ga, gc, gd, gx, stranger, sam] =
        std::array::from_fn(|_| Keys::generate());
    let now = Timestamp::now().as_secs();
    let profiles = vec![
        gateway_profile(&ga, "A", a.public_key()),
        gateway_profile(&gc, "C", c.public_key()),
        gateway_profile(&gd, "D", d.public_key()),
        gateway_profile(&gx, "X", e1.public_key()),
        gateway_profile(&stranger, "S", a.public_key()),
        // An agent profile names no owner, whatever its tags.
        profile(&bot, "Bot", Some(&f), false),
        profile(&sam, "Sam", None, false),
    ];
    let mut events = vec![
        grant(&a, ga.public_key(), now - 60, now + 3600),
        // Revoked by a newer head.
        grant(&c, gc.public_key(), now - 120, now + 3600),
        revoke(&c, gc.public_key(), now - 60),
        // Expired: a stale delegation.
        grant(&d, gd.public_key(), now - 7200, now - 3600),
        // Another key's head does not move a bound gateway.
        grant(&e1, gx.public_key(), now - 60, now + 3600),
        grant(&e2, gx.public_key(), now - 60, now + 3600),
        grant(&f, bot.public_key(), now - 60, now + 3600),
        // A head naming a person's own key binds nothing.
        grant(&e2, sam.public_key(), now - 60, now + 3600),
    ];
    events.extend(profiles.iter().cloned());
    let keys: Vec<PublicKey> = [&ga, &gc, &gd, &gx, &stranger, &bot, &sam]
        .iter()
        .map(|k| k.public_key())
        .collect();
    let live = live_delegators(
        |filter| {
            let found = answer(&events, &filter);
            async move { Ok(found) }
        },
        &keys,
        &profiles,
        now,
    )
    .await
    .unwrap();
    assert_eq!(
        live,
        HashMap::from([
            (ga.public_key(), a.public_key()),
            (gx.public_key(), e1.public_key())
        ])
    );

    let error = live_delegators(
        |_| async { Err::<Vec<Event>, _>(CliError::Other("down".into())) },
        &keys,
        &profiles,
        now,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("down"), "{error}");
}

#[tokio::test]
async fn show_reports_a_gateway_and_its_liveness_alike_on_every_daemon() {
    let f = Fixture::new().await;
    let (gateway, bea) = (Keys::generate(), Keys::generate());
    let now = Timestamp::now().as_secs();
    {
        let mut relay = f.relay.lock().unwrap();
        for (keys, name) in [
            (&f.owner, "Avery"),
            (&gateway, "Avery (hosted)"),
            (&bea, "Bea"),
        ] {
            relay
                .events
                .push(if keys.public_key() == gateway.public_key() {
                    gateway_profile(keys, name, f.owner.public_key())
                } else {
                    profile(keys, name, None, false)
                });
            relay
                .community
                .get_or_insert_default()
                .push(keys.public_key());
        }
        relay
            .events
            .push(grant(&f.owner, gateway.public_key(), now - 60, now + 3600));
    }
    let client = |keys: &Keys| {
        BuzzClient::new(f.client.relay_url().to_owned(), keys.clone(), None, None).unwrap()
    };
    let entry = |show: &Value, key: PublicKey| {
        show["identities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["pubkey"] == json!(key))
            .cloned()
            .unwrap()
    };
    let read = |live: bool| {
        let (hosted, beas) = (client(&gateway), client(&bea));
        let (ga, b, a) = (gateway.public_key(), bea.public_key(), f.owner.public_key());
        async move {
            let hosted = load(&hosted, ga, Acting::Owner).await.unwrap().to_json();
            let beas = load(&beas, b, Acting::Owner).await.unwrap().to_json();
            let expected = json!({
                "pubkey": ga, "class": "gateway", "name": "Avery (hosted)",
                "owner": a, "live": live, "bound": true, "community": true,
            });
            assert_eq!(entry(&hosted, ga), expected, "{hosted}");
            assert_eq!(entry(&beas, ga), expected, "{beas}");
            assert_eq!(entry(&hosted, a)["class"], "person");
            assert!(entry(&hosted, a).get("live").is_none());
            assert_eq!(entry(&beas, b)["class"], "self");
        }
    };
    read(true).await;
    f.relay
        .lock()
        .unwrap()
        .events
        .push(revoke(&f.owner, gateway.public_key(), now));
    read(false).await;
}

/// A relay without the extension, or whose document cannot be read, refuses
/// guest assignment and writes nothing; members, promotion and removal of an
/// existing guest are unaffected.
#[tokio::test]
async fn guest_assignment_needs_the_relay_extension_and_fails_closed() {
    for (extensions, info_fails) in [
        (vec![], false),
        (vec!["buzz-gif".to_string()], false),
        (vec![], true),
    ] {
        let f = Fixture::new().await;
        let team = f.channel("team", "stream", false, "owner");
        let (alice, bea, cy) = (f.person("Alice"), f.person("Bea"), f.person("Cy"));
        f.list(team, bea, "member");
        f.list(team, cy, "guest");
        {
            let mut relay = f.relay.lock().unwrap();
            relay.extensions = extensions;
            relay.info_fails = info_fails;
        }
        let snapshot = load(&f.client, f.owner.public_key(), Acting::Owner).await;
        // A failed document read also fails `load`'s relay key read, so the
        // fixture serves the key there and fails only the guest probe.
        if info_fails {
            assert!(snapshot.is_err());
            assert!(!guest_assignment(&f.client).await);
            continue;
        }
        assert_eq!(snapshot.unwrap().to_json()["guest_assignment"], false);
        let report = f.set(&[(team, alice, "guest"), (team, bea, "guest")]).await;
        for result in report["results"].as_array().unwrap() {
            assert_eq!(result["ok"], false, "{result}");
            assert_eq!(result["reason"], "guest_needs_relay_support", "{result}");
        }
        assert_eq!(f.write_count(), 0);
        let report = f
            .set(&[(team, alice, "member"), (team, cy, "member")])
            .await;
        for result in report["results"].as_array().unwrap() {
            assert_eq!(result["ok"], true, "{result}");
        }
        let report = f.set(&[(team, cy, "absent")]).await;
        assert_eq!(report["results"][0]["ok"], true);
    }
}

#[tokio::test]
async fn guest_assignment_is_advertised_and_allowed_with_the_extension() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let alice = f.person("Alice");
    let snapshot = load(&f.client, f.owner.public_key(), Acting::Owner)
        .await
        .unwrap();
    assert_eq!(snapshot.to_json()["guest_assignment"], true);
    let report = f.set(&[(team, alice, "guest")]).await;
    assert_eq!(report["results"][0]["ok"], true, "{report}");
    assert_eq!(f.write_count(), 1);
}

#[test]
fn shared_agent_allowlists_are_read_only_from_the_agents_own_owner() {
    use crate::commands::grant_v2;
    let (owner, alice, id) = (Keys::generate(), Keys::generate(), Uuid::new_v4());
    let (mine, other) = (key(), key());
    let person = key();
    let mut s = snapshot(
        owner.public_key(),
        id,
        Some(vec![
            (owner.public_key(), Owner),
            (alice.public_key(), Member),
            (mine, Bot),
            (other, Bot),
        ]),
        None,
    );
    s.identities
        .insert(mine, identity(Class::Agent, Some(owner.public_key())));
    s.identities
        .insert(other, identity(Class::Agent, Some(owner.public_key())));
    let v2 = |signer: &Keys, agent: PublicKey, people: Option<Vec<PublicKey>>| {
        grant_v2::build_v2(agent, id, true, people)
            .unwrap()
            .sign_with_keys(signer)
            .unwrap()
    };
    let grants = vec![
        v2(&owner, mine, Some(vec![person])),
        v2(&owner, other, None),
        // A forged restriction by someone who is not the owner is ignored.
        v2(&alice, other, Some(vec![person])),
    ];
    let shared = shared_in(&s, grants.clone(), Timestamp::now().as_secs());
    assert_eq!(shared[&id].len(), 2, "v2 heads count as shared");
    let lists = allowlists_in(&s, &grants, &shared);
    assert_eq!(lists[&id], vec![(mine, vec![person])]);
    assert_eq!(s.to_json()["channels"][0]["agent_allowlists"], Value::Null);
    s.allowlists = Some(lists);
    assert_eq!(
        s.to_json()["channels"][0]["agent_allowlists"],
        json!([{"agent": mine, "people": [person]}])
    );
}
