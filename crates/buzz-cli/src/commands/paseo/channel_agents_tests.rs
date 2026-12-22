//! Planning tables and `show`/`set` against a fixture relay.
use super::*;
use axum::{
    extract::State as Axum,
    routing::{get, post},
    Json, Router,
};
use nostr::{EventBuilder, Keys, Kind, Tag, ToBech32};
use std::sync::{Arc, Mutex};

use Presence as P;
use Sharing as S;
use State::{Absent, Private, Shared};
use Step::{Add, Remove, Share, Unshare};

/// `(presence, sharing, desired, expected plan)`.
type PlanCase = (Presence, Sharing, State, Result<Vec<Step>, Reason>);

fn pair(presence: Presence, sharing: Sharing) -> Pair {
    Pair {
        presence,
        sharing,
        grant_at: None,
        sole_owner: false,
    }
}

#[test]
fn plan_covers_every_state_with_safe_order() {
    let unknown = Err(Reason::StateUnknown);
    #[rustfmt::skip]
    let table: [PlanCase; 36] = [
        (P::Absent, S::Off, Absent, Ok(vec![])),
        // A private choice with no grant is recorded as a disabled grant.
        (P::Absent, S::Off, Private, Ok(vec![Add, Unshare])),
        (P::Absent, S::Off, Shared, Ok(vec![Add, Share])),
        // A stale enabled grant is disabled before the agent is added back.
        (P::Absent, S::On, Absent, Ok(vec![Unshare])),
        (P::Absent, S::On, Private, Ok(vec![Unshare, Add])),
        (P::Absent, S::On, Shared, Ok(vec![Add])),
        (P::Absent, S::Unknown, Absent, Ok(vec![Unshare])),
        (P::Absent, S::Unknown, Private, Ok(vec![Unshare, Add])),
        (P::Absent, S::Unknown, Shared, Ok(vec![Add, Share])),
        (P::NonPosting, S::Off, Absent, Ok(vec![Remove])),
        (P::NonPosting, S::Off, Private, Ok(vec![Add, Unshare])),
        (P::NonPosting, S::Off, Shared, Ok(vec![Add, Share])),
        (P::NonPosting, S::On, Absent, Ok(vec![Unshare, Remove])),
        (P::NonPosting, S::On, Private, Ok(vec![Unshare, Add])),
        (P::NonPosting, S::On, Shared, Ok(vec![Add])),
        (P::NonPosting, S::Unknown, Absent, Ok(vec![Unshare, Remove])),
        (P::NonPosting, S::Unknown, Private, Ok(vec![Unshare, Add])),
        (P::NonPosting, S::Unknown, Shared, Ok(vec![Add, Share])),
        (P::Posting, S::Off, Absent, Ok(vec![Remove])),
        (P::Posting, S::Off, Private, Ok(vec![Unshare])),
        (P::Posting, S::Off, Shared, Ok(vec![Share])),
        (P::Posting, S::On, Absent, Ok(vec![Unshare, Remove])),
        (P::Posting, S::On, Private, Ok(vec![Unshare])),
        (P::Posting, S::On, Shared, Ok(vec![])),
        (P::Posting, S::Unknown, Absent, Ok(vec![Unshare, Remove])),
        (P::Posting, S::Unknown, Private, Ok(vec![Unshare])),
        (P::Posting, S::Unknown, Shared, Ok(vec![Share])),
        (P::Unknown, S::Off, Absent, unknown.clone()),
        (P::Unknown, S::Off, Private, unknown.clone()),
        (P::Unknown, S::Off, Shared, unknown.clone()),
        (P::Unknown, S::On, Absent, unknown.clone()),
        (P::Unknown, S::On, Private, unknown.clone()),
        (P::Unknown, S::On, Shared, unknown.clone()),
        (P::Unknown, S::Unknown, Absent, unknown.clone()),
        (P::Unknown, S::Unknown, Private, unknown.clone()),
        (P::Unknown, S::Unknown, Shared, unknown),
    ];
    for (presence, sharing, desired, expected) in table {
        assert_eq!(
            plan(pair(presence, sharing), desired),
            expected,
            "{presence:?} {sharing:?} -> {desired:?}"
        );
    }
}

#[test]
fn a_recorded_private_choice_is_not_written_again() {
    let recorded = |presence| Pair {
        grant_at: Some(1),
        ..pair(presence, S::Off)
    };
    assert_eq!(plan(recorded(P::Posting), Private), Ok(vec![]));
    assert_eq!(plan(recorded(P::Absent), Private), Ok(vec![Add]));
    assert_eq!(plan(recorded(P::Posting), Shared), Ok(vec![Share]));
}

#[test]
fn classify_separates_explicit_choices_from_the_old_default() {
    use Class as C;
    let with = |presence, sharing, grant_at| Pair {
        grant_at,
        ..pair(presence, sharing)
    };
    #[rustfmt::skip]
    let table = [
        (with(P::Posting, S::Off, None), Some(1), false, Some(C::Indistinguishable)),
        (with(P::Posting, S::Off, Some(1)), Some(1), false, Some(C::ExplicitPrivate)),
        (with(P::Posting, S::On, Some(1)), Some(1), false, Some(C::Shared)),
        (with(P::Posting, S::Unknown, Some(1)), Some(1), false, Some(C::Unknown)),
        // Solo channel, unread roster, guest role, archived agent.
        (with(P::Posting, S::Off, None), Some(0), false, Some(C::OutOfScope)),
        (with(P::Posting, S::Off, None), None, false, Some(C::Unknown)),
        (with(P::NonPosting, S::Off, None), Some(1), false, Some(C::OutOfScope)),
        (with(P::Posting, S::Off, None), Some(1), true, Some(C::OutOfScope)),
        (with(P::Unknown, S::Off, None), Some(1), false, Some(C::Unknown)),
        (with(P::Absent, S::Off, None), Some(1), false, None),
    ];
    for (pair, people, archived, expected) in table {
        assert_eq!(
            classify(pair, people, archived),
            expected,
            "{pair:?} {people:?} {archived}"
        );
    }
}

#[test]
fn state_never_reports_an_unread_pair_as_absent() {
    #[rustfmt::skip]
    let table = [
        (P::Absent, S::Off, Some(Absent)), (P::Absent, S::On, Some(Absent)),
        (P::Absent, S::Unknown, Some(Absent)), (P::NonPosting, S::On, Some(Absent)),
        (P::Posting, S::Off, Some(Private)), (P::Posting, S::On, Some(Shared)),
        (P::Posting, S::Unknown, None), (P::Unknown, S::Off, None),
        (P::Unknown, S::On, None), (P::Unknown, S::Unknown, None),
    ];
    for (presence, sharing, expected) in table {
        assert_eq!(
            pair(presence, sharing).state(),
            expected,
            "{presence:?} {sharing:?}"
        );
    }
}

#[test]
fn refusals_map_relay_text_to_codes() {
    let relay = |body: &str| CliError::Relay {
        status: 400,
        body: body.into(),
    };
    let rejected = |message: &str| CliError::Other(format!("relay rejected event: {message}"));
    // Bodies as a real relay returns them; `e2e_channel_agents` checks the
    // same phrases against one.
    let body = |error: &str| relay(&json!({ "error": error }).to_string());
    #[rustfmt::skip]
    let table = [
        (Remove, body("invalid: actor not authorized"), Reason::NotChannelAdmin),
        (Add, body("invalid: actor not authorized"), Reason::OwnerCannotAdd),
        (Add, body("invalid: only members can add people in this channel"), Reason::OwnerCannotAdd),
        (Add, body("invalid: policy:nobody — this agent has disabled external channel additions"), Reason::AgentRefusesAdditions),
        (Add, body("invalid: policy:owner_only — agent has no owner set"), Reason::AgentRefusesAdditions),
        (Add, body("invalid: policy:owner_only — only the agent owner can add this agent"), Reason::AgentRefusesAdditions),
        (Remove, body("invalid: channel is archived"), Reason::ChannelArchived),
        (Add, body("invalid: channel is archived"), Reason::ChannelArchived),
        (Share, body("invalid agent grant: owner and agent must be channel members"), Reason::GrantNeedsMembership),
        (Share, body("invalid agent grant: only the agent's verified owner may change sharing"), Reason::IneligibleAgent),
        (Unshare, body("invalid agent grant: only the agent's verified owner may change sharing"), Reason::IneligibleAgent),
        (Unshare, body("invalid agent grant: agent has no current profile"), Reason::IneligibleAgent),
        (Remove, rejected("invalid: actor not authorized"), Reason::NotChannelAdmin),
        (Unshare, rejected("blocked: something else"), Reason::RelayRefused),
        (Add, CliError::Auth("x".into()), Reason::Unavailable),
    ];
    for (step, error, expected) in table {
        assert_eq!(refusal(step, &error), expected, "{error}");
    }
}

#[test]
fn rosters_must_be_relay_signed_and_unambiguous() {
    let relay = Keys::generate();
    let agent = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    let roster = |signer: &Keys, entries: &[&[&str]]| {
        let mut tags = vec![Tag::parse(["d", &channel.to_string()]).unwrap()];
        tags.extend(
            entries
                .iter()
                .map(|t| Tag::parse(t.iter().copied()).unwrap()),
        );
        EventBuilder::new(Kind::Custom(39002), "")
            .tags(tags)
            .sign_with_keys(signer)
            .unwrap()
    };
    let hex = agent.to_hex();
    let forged = roster(&Keys::generate(), &[]);
    assert!(index_rosters(vec![forged], relay.public_key()).is_err());
    let one = roster(&relay, &[&["p", &hex, "", "member"]]);
    let index = index_rosters(vec![one.clone()], relay.public_key()).unwrap();
    assert_eq!(presence(index[&channel].as_ref(), &agent), P::Posting);
    let index = index_rosters(vec![one.clone(), one], relay.public_key()).unwrap();
    assert_eq!(presence(index[&channel].as_ref(), &agent), P::Unknown);
    #[rustfmt::skip]
    let table: [(&[&[&str]], Presence); 6] = [
        (&[], P::Absent),
        (&[&["p", &hex, "", "guest"]], P::NonPosting),
        (&[&["p", &hex, "", "bot"]], P::Posting),
        (&[&["p", &hex, "", "emperor"]], P::Unknown),
        (&[&["p", &hex]], P::Unknown),
        (&[&["p", &hex, "", "member"], &["p", &hex, "", "member"]], P::Unknown),
    ];
    for (entries, expected) in table {
        assert_eq!(
            presence(Some(&roster(&relay, entries)), &agent),
            expected,
            "{entries:?}"
        );
    }
    assert_eq!(presence(None, &agent), P::Unknown);
}

#[test]
fn grant_heads_are_indexed_conservatively() {
    let owner = Keys::generate();
    let agent = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    let now = Timestamp::now().as_secs();
    let grant = |signer: &Keys, enabled: bool, at: u64| {
        Grant::builder(agent, channel, enabled)
            .unwrap()
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(signer)
            .unwrap()
    };
    let index = |events| index_grants(events, owner.public_key(), now);
    let key = (channel, agent);
    assert_eq!(index(vec![grant(&owner, true, now)])[&key], (S::On, now));
    assert_eq!(index(vec![grant(&owner, false, now)])[&key], (S::Off, now));
    // Future-dated heads, enabled or disabled, have an unknown effect.
    assert_eq!(
        index(vec![grant(&owner, true, now + 600)])[&key].0,
        S::Unknown
    );
    assert_eq!(
        index(vec![grant(&owner, false, now + 600)])[&key].0,
        S::Unknown
    );
    // Two heads for one coordinate are ambiguous; the newer time is kept.
    let both = index(vec![
        grant(&owner, false, now - 5),
        grant(&owner, true, now),
    ]);
    assert_eq!(both[&key], (S::Unknown, now));
    // Another author's grant is never the owner's.
    assert!(index(vec![grant(&Keys::generate(), true, now)]).is_empty());
    // Content that disagrees with its coordinate denies tasks: off.
    let other = Keys::generate().public_key();
    let mismatched = EventBuilder::new(
        Kind::Custom(KIND_AGENT_CHANNEL_GRANT as u16),
        serde_json::to_string(&Grant {
            version: 1,
            agent: other,
            channel,
            enabled: true,
            people: None,
        })
        .unwrap(),
    )
    .tags([
        Tag::parse(["d", &Grant::coordinate(agent, channel)]).unwrap(),
        Tag::parse(["h", &channel.to_string()]).unwrap(),
        Tag::parse(["p", &agent.to_hex()]).unwrap(),
    ])
    .sign_with_keys(&owner)
    .unwrap();
    assert_eq!(index(vec![mismatched])[&key].0, S::Off);
}

#[test]
fn changes_are_strict_bounded_and_unique() {
    let channel = Uuid::new_v4();
    let agent = "a".repeat(64);
    let one =
        |agent: &str, state: &str| json!({"channel_id": channel, "agent": agent, "state": state});
    let input = |changes: Vec<Value>| json!({ "changes": changes }).to_string();
    let parsed = parse_changes(&input(vec![one(&agent, "shared")])).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].2, Shared);
    for bad in [
        input(vec![]),
        input(vec![one(&agent, "shared"); 2]),
        input(vec![one(&agent.to_uppercase(), "private")]),
        input(vec![one(&"a".repeat(63), "private")]),
        input(vec![one(&agent, "hidden")]),
        json!({"changes": [one(&agent, "absent")], "extra": true}).to_string(),
        json!({"changes": [{"channel_id": channel, "agent": agent, "state": "absent", "role": "admin"}]}).to_string(),
        input((0..=MAX_CHANGES).map(|_| one(&agent, "absent")).collect()),
    ] {
        assert!(matches!(parse_changes(&bad), Err(CliError::Usage(_))), "{bad}");
    }
}

/// A fixture relay: rosters are stored as tag lists and signed on read.
#[derive(Default)]
struct Relay {
    keys: Option<Keys>,
    rosters: Vec<(Uuid, Vec<Vec<String>>)>,
    metadata: Vec<Value>,
    events: Vec<Event>,
    writes: Vec<Event>,
    refuse_remove: bool,
    refuse_add: Option<String>,
    lost_ack: Option<String>,
    lost_ack_requests: usize,
    /// Answer membership writes as an already-stored event, without applying them.
    duplicate: bool,
    reads: usize,
    /// Whether each archive read asked for strong consistency.
    archive_strong: Vec<bool>,
    /// NIP-11 `supported_extensions`.
    features: Vec<&'static str>,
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

async fn query(Axum(state): Axum<Arc<Mutex<Relay>>>, Json(filters): Json<Value>) -> Json<Value> {
    let mut state = state.lock().unwrap();
    state.reads += 1;
    let f = &filters[0];
    if f["kinds"][0] == 13535 {
        state.archive_strong.push(f["consistency"] == "strong");
    }
    // The NIP-IA archive is a single relay-signed snapshot read as
    // `buzz agents archived` reads it; every other read is strong.
    if f["kinds"][0] != 13535 {
        assert_eq!(f["consistency"], "strong", "{f}");
    }
    let relay = state.keys.clone().unwrap();
    let candidates: Vec<Value> = match f["kinds"][0].as_u64().unwrap() {
        39002 => state
            .rosters
            .iter()
            .map(|(channel, entries)| {
                let mut tags = vec![Tag::parse(["d", &channel.to_string()]).unwrap()];
                tags.extend(entries.iter().map(|t| Tag::parse(t.clone()).unwrap()));
                json!(EventBuilder::new(Kind::Custom(39002), "")
                    .tags(tags)
                    .sign_with_keys(&relay)
                    .unwrap())
            })
            .collect(),
        39000 => state.metadata.clone(),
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
    Json(json!(values))
}

async fn publish(
    Axum(state): Axum<Arc<Mutex<Relay>>>,
    Json(event): Json<Event>,
) -> axum::response::Response {
    use axum::{http::StatusCode, response::IntoResponse};
    event.verify().unwrap();
    let mut state = state.lock().unwrap();
    let tag = |key: &str| {
        event.tags.iter().find_map(|t| match t.as_slice() {
            [k, v, ..] if k == key => Some(v.clone()),
            _ => None,
        })
    };
    let mut message = String::new();
    match event.kind.as_u16() {
        9000 | 9001 => {
            let channel = Uuid::parse_str(&tag("h").unwrap()).unwrap();
            let key = tag("p").unwrap();
            if state.refuse_add.as_ref() == Some(&key) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":"add refused"})),
                )
                    .into_response();
            }
            if state.lost_ack.as_ref() == Some(&key) {
                state.lost_ack_requests += 1;
                let lost = futures_util::stream::once(async {
                    Err::<Vec<u8>, _>(std::io::Error::other("lost response body"))
                });
                return axum::response::Response::new(axum::body::Body::from_stream(lost));
            }
            if event.kind.as_u16() == 9001 && state.refuse_remove {
                message = "invalid: actor not authorized".into();
            } else if state.duplicate {
                message = "duplicate: already have this event".into();
            } else {
                let entries = &mut state
                    .rosters
                    .iter_mut()
                    .find(|(id, _)| *id == channel)
                    .unwrap()
                    .1;
                entries.retain(|t| !(t[0] == "p" && t[1] == key));
                if event.kind.as_u16() == 9000 {
                    entries.push(vec!["p".into(), key, String::new(), "member".into()]);
                }
            }
        }
        k if k as u32 == KIND_AGENT_CHANNEL_GRANT => {
            let d = event.tags.identifier().map(str::to_owned);
            let stale = state.events.iter().any(|head| {
                head.kind == event.kind
                    && head.pubkey == event.pubkey
                    && head.tags.identifier().map(str::to_owned) == d
                    && head.created_at >= event.created_at
            });
            assert!(!stale, "grant head must replace the current one");
            state.events.retain(|head| {
                !(head.kind == event.kind
                    && head.pubkey == event.pubkey
                    && head.tags.identifier().map(str::to_owned) == d)
            });
            state.events.push(event.clone());
        }
        other => panic!("unexpected write kind {other}"),
    }
    let accepted = message.is_empty() || message.starts_with("duplicate");
    let id = event.id;
    state.writes.push(event);
    Json(json!({"accepted": accepted, "event_id": id, "message": message})).into_response()
}

struct Fixture {
    client: BuzzClient,
    owner: Keys,
    relay: Arc<Mutex<Relay>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn metadata(channel: Uuid, name: &str, kind: &str, archived: bool) -> Value {
    let mut tags = vec![
        json!(["d", channel]),
        json!(["name", name]),
        json!(["t", kind]),
    ];
    if archived {
        tags.push(json!(["archived", "true"]));
    }
    json!({"kind": 39000, "tags": tags})
}

impl Fixture {
    async fn new() -> Self {
        let owner = Keys::generate();
        let relay = Arc::new(Mutex::new(Relay {
            keys: Some(Keys::generate()),
            ..Relay::default()
        }));
        let app = Router::new()
            .route(
                "/",
                get(|Axum(state): Axum<Arc<Mutex<Relay>>>| async move {
                    let state = state.lock().unwrap();
                    Json(json!({
                        "self": state.keys.as_ref().unwrap().public_key(),
                        "supported_extensions": state.features,
                    }))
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

    /// A channel whose roster lists the owner with `owner_role`.
    fn channel(&self, name: &str, kind: &str, archived: bool, owner_role: &str) -> Uuid {
        let channel = Uuid::new_v4();
        let mut relay = self.relay.lock().unwrap();
        relay.metadata.push(metadata(channel, name, kind, archived));
        relay.rosters.push((
            channel,
            vec![vec![
                "p".into(),
                self.owner.public_key().to_hex(),
                String::new(),
                owner_role.into(),
            ]],
        ));
        channel
    }

    fn list(&self, channel: Uuid, key: PublicKey, role: &str) {
        let mut relay = self.relay.lock().unwrap();
        let entries = &mut relay
            .rosters
            .iter_mut()
            .find(|(id, _)| *id == channel)
            .unwrap()
            .1;
        entries.push(vec!["p".into(), key.to_hex(), String::new(), role.into()]);
    }

    /// An owner-signed agent listing (kind:30177) for `key`.
    fn listing(&self, key: PublicKey) {
        let listing = EventBuilder::new(Kind::Custom(KIND_MANAGED_AGENT as u16), "{}")
            .tags([Tag::parse(["d", &key.to_hex()]).unwrap()])
            .sign_with_keys(&self.owner)
            .unwrap();
        self.relay.lock().unwrap().events.push(listing);
    }

    /// An owner listing for `agent` and its kind:0 attested by `attester`.
    fn agent(&self, agent: &Keys, name: &str, attester: Option<&Keys>) {
        self.listing(agent.public_key());
        let mut profile = EventBuilder::new(Kind::Metadata, json!({"name": name}).to_string());
        if let Some(attester) = attester {
            let auth =
                buzz_sdk::nip_oa::compute_auth_tag(attester, &agent.public_key(), "").unwrap();
            profile = profile.tag(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap());
        }
        self.relay
            .lock()
            .unwrap()
            .events
            .push(profile.sign_with_keys(agent).unwrap());
    }

    fn grant(&self, agent: PublicKey, channel: Uuid, enabled: bool) {
        let head = Grant::builder(agent, channel, enabled)
            .unwrap()
            .custom_created_at(Timestamp::from(Timestamp::now().as_secs() - 30))
            .sign_with_keys(&self.owner)
            .unwrap();
        self.relay.lock().unwrap().events.push(head);
    }

    fn writes(&self) -> Vec<(u16, bool)> {
        self.relay
            .lock()
            .unwrap()
            .writes
            .iter()
            .map(|event| {
                let enabled = event.kind.as_u16() as u32 == KIND_AGENT_CHANNEL_GRANT
                    && grant_v2::parse_head(event).unwrap().enabled;
                (event.kind.as_u16(), enabled)
            })
            .collect()
    }

    async fn set(&self, changes: &[(Uuid, PublicKey, &str)]) -> Value {
        let changes: Vec<Value> = changes
            .iter()
            .map(|(channel, agent, state)| json!({"channel_id": channel, "agent": agent, "state": state}))
            .collect();
        set(&self.client, &json!({ "changes": changes }).to_string())
            .await
            .unwrap()
    }
}

fn find(show: &Value, channel: Uuid, agent: PublicKey) -> &Value {
    show["pairs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["channel_id"] == json!(channel) && p["agent"] == json!(agent))
        .unwrap()
}

#[tokio::test]
async fn show_lists_only_eligible_channels_and_attested_agents() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "member");
    let forum = f.channel("forum", "forum", false, "admin");
    let old = f.channel("old", "stream", true, "owner");
    f.channel("dm", "dm", false, "member");
    f.channel("guest", "stream", false, "guest");
    let (ada, bea, stranger, gateway) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    f.agent(&ada, "Ada", Some(&f.owner));
    f.agent(&bea, "Bea", Some(&f.owner));
    f.agent(&stranger, "Stranger", Some(&Keys::generate()));
    // The owner's own key, and a gateway that also claims to be an agent.
    f.listing(f.owner.public_key());
    f.agent(&gateway, "Gateway", Some(&f.owner));
    let now = Timestamp::now().as_secs();
    let delegation = buzz_sdk::gateway::Delegation::grant(gateway.public_key(), now + 3600, now)
        .unwrap()
        .sign_with_keys(&f.owner)
        .unwrap();
    f.relay.lock().unwrap().events.push(delegation);
    let unprofiled = Keys::generate().public_key();
    f.listing(unprofiled);
    f.list(team, ada.public_key(), "member");
    f.list(forum, ada.public_key(), "guest");
    f.grant(ada.public_key(), team, true);
    f.grant(bea.public_key(), team, true);

    let show = load(&f.client).await.unwrap().to_json();
    let names: Vec<_> = show["channels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].clone())
        .collect();
    assert_eq!(names, vec![json!("forum"), json!("team")]);
    // An archived channel is named, never offered for changes.
    assert_eq!(
        show["archived_channels"],
        json!([{"channel_id": old, "name": "old"}])
    );
    let agents: Vec<_> = show["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].clone())
        .collect();
    assert_eq!(agents, vec![json!("Ada"), json!("Bea")]);
    let mut excluded: Vec<_> = show["excluded_agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["pubkey"].clone(), e["reason"].clone()))
        .collect();
    excluded.sort_by_key(|(key, _)| key.to_string());
    let mut expected = vec![
        (json!(stranger.public_key()), json!("not_attested")),
        (json!(unprofiled), json!("no_profile")),
    ];
    expected.sort_by_key(|(key, _)| key.to_string());
    assert_eq!(excluded, expected);
    let ada_team = find(&show, team, ada.public_key());
    assert_eq!(
        (&ada_team["member"], &ada_team["shared"], &ada_team["state"]),
        (&json!(true), &json!(true), &json!("shared"))
    );
    let ada_forum = find(&show, forum, ada.public_key());
    assert_eq!(
        (
            &ada_forum["member"],
            &ada_forum["listed"],
            &ada_forum["state"]
        ),
        (&json!(false), &json!(true), &json!("absent"))
    );
    // A stale enabled grant outside the roster is visible, but the agent is absent.
    let bea_team = find(&show, team, bea.public_key());
    assert_eq!(
        (&bea_team["member"], &bea_team["shared"], &bea_team["state"]),
        (&json!(false), &json!(true), &json!("absent"))
    );
    assert_eq!(show["agents"][0]["channels"], 2);
}

/// `show` puts registered agents first by giving each one a `registered`
/// flag, and lists archived agents only as excluded. A read that fails or
/// is incomplete never marks an agent unregistered and never hides one.
#[tokio::test]
async fn show_flags_registered_agents_and_leaves_archived_ones_out() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let (ada, bea, cy) = (Keys::generate(), Keys::generate(), Keys::generate());
    for (agent, name) in [(&ada, "Ada"), (&bea, "Bea"), (&cy, "Cy")] {
        f.agent(agent, name, Some(&f.owner));
    }
    f.list(team, bea.public_key(), "member");
    let relay = f.relay.lock().unwrap().keys.clone().unwrap();
    let archive = EventBuilder::new(Kind::Custom(13535), "")
        .tags([
            Tag::parse(["-"]).unwrap(),
            Tag::parse(["p", &bea.public_key().to_hex()]).unwrap(),
        ])
        .sign_with_keys(&relay)
        .unwrap();
    f.relay.lock().unwrap().events.push(archive);
    let archived = crate::commands::agents::fetch_archived_snapshot(&f.client).await;
    assert_eq!(archived.as_ref().unwrap(), &vec![bea.public_key().to_hex()]);

    let registered = |show: &Value| -> Vec<(Value, Value)> {
        show["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| (a["name"].clone(), a["registered"].clone()))
            .collect()
    };
    let mut snapshot = load(&f.client).await.unwrap();
    annotate(
        &mut snapshot,
        Some(Ok((vec![ada.public_key(), bea.public_key()], false))),
        archived,
    );
    let show = snapshot.to_json();
    assert_eq!(
        registered(&show),
        vec![(json!("Ada"), json!(true)), (json!("Cy"), json!(false))]
    );
    assert_eq!(
        show["excluded_agents"],
        json!([{"pubkey": bea.public_key(), "reason": "archived", "name": "Bea", "channels": 1}])
    );
    assert!(show["pairs"]
        .as_array()
        .unwrap()
        .iter()
        .all(|p| p["agent"] != json!(bea.public_key())));
    assert_eq!(show["warnings"], json!([]));
    // `set` still reaches an archived agent, so it can leave its channels.
    let report = f.set(&[(team, bea.public_key(), "absent")]).await;
    assert_eq!(report["results"][0]["ok"], true, "{report}");

    // An incomplete list leaves unlisted agents unknown, not unregistered.
    let mut snapshot = load(&f.client).await.unwrap();
    annotate(
        &mut snapshot,
        Some(Ok((vec![ada.public_key()], true))),
        Ok(vec![]),
    );
    let show = snapshot.to_json();
    assert_eq!(
        registered(&show),
        vec![
            (json!("Ada"), json!(true)),
            (json!("Bea"), Value::Null),
            (json!("Cy"), Value::Null)
        ]
    );
    assert_eq!(show["warnings"].as_array().unwrap().len(), 1);

    // Failed reads list every agent together and say so.
    let mut snapshot = load(&f.client).await.unwrap();
    annotate(
        &mut snapshot,
        Some(Err(CliError::Other("manager unreachable".into()))),
        Err(CliError::Other("archive unreadable".into())),
    );
    let show = snapshot.to_json();
    assert!(registered(&show).iter().all(|(_, r)| r.is_null()));
    assert_eq!(show["agents"].as_array().unwrap().len(), 3);
    assert_eq!(show["warnings"].as_array().unwrap().len(), 2, "{show}");
    // Without a manager nothing is claimed and nothing is warned.
    let mut snapshot = load(&f.client).await.unwrap();
    annotate(&mut snapshot, None, Ok(vec![]));
    let show_json = snapshot.to_json();
    assert!(registered(&show_json).iter().all(|(_, r)| r.is_null()));
    assert_eq!(show_json["warnings"], json!([]));

    // The command itself reads the archive and asks the manager. This
    // fixture relay is not wss, so the manager read fails and says so.
    let manager = Keys::generate().public_key().to_hex();
    let shown = super::show(&f.client, Some(&manager)).await.unwrap();
    assert_eq!(shown["excluded_agents"][0]["reason"], "archived", "{shown}");
    assert_eq!(
        shown["excluded_agents"][0]["pubkey"],
        json!(bea.public_key())
    );
    assert_eq!(
        shown["warnings"],
        json!(["which agents your Sandbox manager has registered could not be read, so all agents are listed together; refresh to retry"])
    );
    assert!(registered(&shown).iter().all(|(_, r)| r.is_null()));
    let shown = super::show(&f.client, None).await.unwrap();
    assert_eq!(shown["warnings"], json!([]));
    assert_eq!(shown["excluded_agents"][0]["reason"], "archived");
}

#[tokio::test]
async fn ambiguous_rosters_are_unknown_and_many_channels_warn() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "member");
    let ada = Keys::generate();
    f.agent(&ada, "Ada", Some(&f.owner));
    f.list(team, ada.public_key(), "member");
    for _ in 0..=LAUNCHER_CHANNELS {
        f.relay.lock().unwrap().rosters.push((
            Uuid::new_v4(),
            vec![vec![
                "p".into(),
                ada.public_key().to_hex(),
                String::new(),
                "member".into(),
            ]],
        ));
    }
    let duplicate = f.relay.lock().unwrap().rosters[0].clone();
    f.relay.lock().unwrap().rosters.push(duplicate);
    let show = load(&f.client).await.unwrap().to_json();
    assert_eq!(
        show["channels"].as_array().unwrap().len(),
        0,
        "an ambiguous owner roster is not a posting membership"
    );
    let warnings: Vec<&str> = show["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect();
    assert!(
        warnings[0].contains(&format!("membership of channel {team} could not be read")),
        "an unreadable channel is reported, not silently dropped: {warnings:?}"
    );
    assert!(
        warnings[1].starts_with(&format!(
            "Ada ({}) belongs to 66 channels",
            &ada.public_key().to_hex()[..8]
        )),
        "{warnings:?}"
    );
    assert!(warnings[1].contains("watches at most 64"), "{warnings:?}");

    // A roster entry with a role this build does not know is unknown, not absent.
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "member");
    f.agent(&ada, "Ada", Some(&f.owner));
    f.list(team, ada.public_key(), "emperor");
    let show = load(&f.client).await.unwrap().to_json();
    let ada_team = find(&show, team, ada.public_key());
    assert_eq!(
        (&ada_team["member"], &ada_team["listed"], &ada_team["state"]),
        (&Value::Null, &Value::Null, &Value::Null)
    );
}

#[tokio::test]
async fn set_orders_writes_confirms_and_is_idempotent() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "member");
    let (ada, bea) = (Keys::generate(), Keys::generate());
    f.agent(&ada, "Ada", Some(&f.owner));
    f.agent(&bea, "Bea", Some(&f.owner));
    f.list(team, ada.public_key(), "member");
    f.grant(ada.public_key(), team, true);
    // Bea keeps a stale enabled grant from an earlier removal.
    f.grant(bea.public_key(), team, true);

    let report = f
        .set(&[
            (team, ada.public_key(), "absent"),
            (team, bea.public_key(), "private"),
        ])
        .await;
    let (ada_result, bea_result) = (&report["results"][0], &report["results"][1]);
    assert_eq!(ada_result["steps"], json!(["unshare", "remove"]));
    assert_eq!(bea_result["steps"], json!(["unshare", "add"]));
    for result in [ada_result, bea_result] {
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["reason"], Value::Null);
    }
    assert_eq!(ada_result["confirmed"], "absent");
    assert_eq!(bea_result["confirmed"], "private");
    // Disable before remove, and disable the stale grant before adding.
    assert_eq!(
        f.writes(),
        vec![(30180, false), (9001, false), (30180, false), (9000, false)]
    );
    // Ada is now known absent and unshared, so only Bea's pair is listed.
    let pairs = report["snapshot"]["pairs"].as_array().unwrap();
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0]["agent"], json!(bea.public_key()));

    let before = f.writes().len();
    let again = f
        .set(&[
            (team, ada.public_key(), "absent"),
            (team, bea.public_key(), "private"),
        ])
        .await;
    assert!(again["results"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["ok"] == true && r["steps"] == json!([])));
    assert_eq!(f.writes().len(), before, "a repeated set writes nothing");

    let shared = f.set(&[(team, ada.public_key(), "shared")]).await;
    assert_eq!(shared["results"][0]["steps"], json!(["add", "share"]));
    assert_eq!(shared["results"][0]["confirmed"], "shared");
    assert_eq!(&f.writes()[before..], &[(9000, false), (30180, true)]);
}

#[tokio::test]
async fn refused_removal_stops_after_unshare_and_reports_a_code() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "member");
    let ada = Keys::generate();
    f.agent(&ada, "Ada", Some(&f.owner));
    f.list(team, ada.public_key(), "member");
    f.grant(ada.public_key(), team, true);
    f.relay.lock().unwrap().refuse_remove = true;
    let report = f.set(&[(team, ada.public_key(), "absent")]).await;
    let result = &report["results"][0];
    assert_eq!(result["ok"], false);
    assert_eq!(result["reason"], "not_channel_admin");
    assert_eq!(result["completed"], json!(["unshare"]));
    assert_eq!(
        result["confirmed"], "private",
        "the re-read shows what actually holds"
    );
}

/// The relay accepts the removal of a channel's only owner but keeps it, so
/// `set` does not send one; a co-owner is removed normally.
#[tokio::test]
async fn the_only_owner_is_not_removed_and_says_why() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "admin");
    let (ada, bea) = (Keys::generate(), Keys::generate());
    f.agent(&ada, "Ada", Some(&f.owner));
    f.agent(&bea, "Bea", Some(&f.owner));
    f.list(team, ada.public_key(), "owner");
    f.grant(ada.public_key(), team, true);
    let roster = |team: Uuid| {
        let state = f.relay.lock().unwrap();
        let entries = &state.rosters.iter().find(|(id, _)| *id == team).unwrap().1;
        let mut tags = vec![Tag::parse(["d", &team.to_string()]).unwrap()];
        tags.extend(entries.iter().map(|t| Tag::parse(t.clone()).unwrap()));
        Some(
            EventBuilder::new(Kind::Custom(39002), "")
                .tags(tags)
                .sign_with_keys(state.keys.as_ref().unwrap())
                .unwrap(),
        )
    };
    assert!(sole_owner(roster(team).as_ref(), &ada.public_key()));
    assert!(!sole_owner(roster(team).as_ref(), &bea.public_key()));
    assert!(!sole_owner(None, &ada.public_key()));

    let report = f.set(&[(team, ada.public_key(), "absent")]).await;
    let result = &report["results"][0];
    assert_eq!(result["reason"], "last_owner", "{report}");
    assert_eq!(result["steps"], json!(["unshare", "remove"]));
    assert_eq!(result["completed"], json!(["unshare"]));
    assert_eq!(result["confirmed"], "private");
    assert_eq!(f.writes(), [(30180, false)], "no removal is sent");

    // With a second owner, the agent is removed.
    f.list(team, bea.public_key(), "owner");
    assert!(!sole_owner(roster(team).as_ref(), &ada.public_key()));
    let report = f.set(&[(team, ada.public_key(), "absent")]).await;
    assert_eq!(report["results"][0]["ok"], true, "{report}");
    assert_eq!(report["results"][0]["completed"], json!(["remove"]));
}

/// Each membership write is a new event, so a repeat within one second is
/// not dropped as a duplicate of the last one; a duplicate reply means this
/// event was already stored, and the re-read decides the outcome.
#[tokio::test]
async fn membership_writes_are_unique_and_a_duplicate_reply_is_not_a_refusal() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = Keys::generate();
    f.agent(&ada, "Ada", Some(&f.owner));
    for state in ["private", "absent", "private", "absent"] {
        let report = f.set(&[(team, ada.public_key(), state)]).await;
        assert_eq!(report["results"][0]["ok"], true, "{report}");
    }
    let writes: Vec<Event> = f
        .relay
        .lock()
        .unwrap()
        .writes
        .iter()
        .filter(|event| matches!(event.kind.as_u16(), 9000 | 9001))
        .cloned()
        .collect();
    // The first private choice also records a disabled grant, once.
    assert_eq!(
        f.writes().iter().filter(|(kind, _)| *kind == 30180).count(),
        1
    );
    assert_eq!(writes.len(), 4);
    let ids: HashSet<_> = writes.iter().map(|event| event.id).collect();
    assert_eq!(ids.len(), 4, "identical changes sign distinct events");
    assert!(writes.iter().all(|event| event
        .tags
        .iter()
        .any(|tag| tag.as_slice().first().is_some_and(|name| name == "nonce"))));

    f.relay.lock().unwrap().duplicate = true;
    let report = f.set(&[(team, ada.public_key(), "shared")]).await;
    let result = &report["results"][0];
    assert_eq!(result["completed"], json!(["add", "share"]), "{report}");
    // The fixture did not apply the add, so the re-read refuses to confirm it.
    assert_eq!(result["ok"], false);
    assert_eq!(result["reason"], "unconfirmed");
    assert_eq!(result["confirmed"], "absent");
}

#[tokio::test]
async fn set_refuses_ineligible_or_unread_pairs_without_writing() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "member");
    let archived = f.channel("old", "stream", true, "owner");
    let (ada, stranger) = (Keys::generate(), Keys::generate());
    f.agent(&ada, "Ada", Some(&f.owner));
    f.agent(&stranger, "Stranger", Some(&Keys::generate()));
    let human = Keys::generate().public_key();
    f.list(team, human, "member");
    let report = f
        .set(&[
            (team, stranger.public_key(), "shared"),
            (team, f.owner.public_key(), "absent"),
            (team, human, "absent"),
            (archived, ada.public_key(), "private"),
            (Uuid::new_v4(), ada.public_key(), "private"),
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
            json!("ineligible_agent"),
            json!("ineligible_agent"),
            json!("ineligible_agent"),
            json!("ineligible_channel"),
            json!("ineligible_channel"),
        ]
    );
    assert!(f.writes().is_empty());

    // An ambiguous roster for a listed channel leaves the pair unknown.
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "member");
    f.agent(&ada, "Ada", Some(&f.owner));
    let snapshot_pair = Pair {
        presence: P::Unknown,
        sharing: S::Off,
        grant_at: None,
        sole_owner: false,
    };
    let mut before = load(&f.client).await.unwrap();
    before.pairs.insert((team, ada.public_key()), snapshot_pair);
    let (steps, done, failure) = apply(&f.client, &before, team, ada.public_key(), Private).await;
    assert!(steps.is_empty() && done.is_empty());
    assert_eq!(failure.unwrap().0, Reason::StateUnknown);
    assert!(f.writes().is_empty());
}

#[tokio::test]
async fn owner_attestation_is_refused_through_an_auth_tag() {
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
        ChannelAgentsCmd::Show { manager: None },
        ChannelAgentsCmd::Set,
    ] {
        let error = dispatch(command, &delegated).await.unwrap_err();
        assert!(matches!(error, CliError::Auth(_)), "{error}");
    }
    assert_eq!(f.relay.lock().unwrap().reads, 0);
}

/// Mark a fixture channel private, as a solo channel must be.
fn make_private(f: &Fixture, channel: Uuid) {
    let mut relay = f.relay.lock().unwrap();
    let metadata = relay
        .metadata
        .iter_mut()
        .find(|m| m["tags"][0][1] == json!(channel))
        .unwrap();
    metadata["tags"]
        .as_array_mut()
        .unwrap()
        .push(json!(["private"]));
}

#[tokio::test]
async fn default_sharing_preserves_a_revoked_grant_on_retry() {
    let f = Fixture::new().await;
    let open = f.channel("open", "stream", false, "owner");
    let ada = Keys::generate();
    let bea = Keys::generate();
    for (agent, name) in [(&ada, "Ada"), (&bea, "Bea")] {
        f.agent(agent, name, Some(&f.owner));
        f.list(open, agent.public_key(), "bot");
    }
    f.features(&ALL);
    f.grant(ada.public_key(), open, false);

    assert!(!share_new_worker(&f.client, open, ada.public_key())
        .await
        .unwrap());
    assert!(share_new_worker(&f.client, open, bea.public_key())
        .await
        .unwrap());
    assert!(share_new_worker(&f.client, open, bea.public_key())
        .await
        .unwrap());
    assert_eq!(f.writes(), vec![(30180, true)]);
}

#[tokio::test]
async fn share_solo_shares_only_while_you_and_your_agents_are_alone() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    make_private(&f, team);
    let (ada, bea) = (Keys::generate(), Keys::generate());
    f.agent(&ada, "Ada", Some(&f.owner));
    f.agent(&bea, "Bea", Some(&f.owner));
    f.list(team, ada.public_key(), "bot");
    f.list(team, bea.public_key(), "bot");

    let show = show(&f.client, None).await.unwrap();
    assert_eq!(show["channels"][0]["solo"], true, "{show}");

    let agents = [ada.public_key(), bea.public_key()];
    let report = share_solo(&f.client, team, &agents).await.unwrap();
    assert_eq!(report["solo"], true, "{report}");
    assert_eq!(report["channel_id"], json!(team));
    assert!(
        report.get("snapshot").is_none(),
        "callers re-read with show"
    );
    let results = report["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert!(results
        .iter()
        .all(|r| r["ok"] == true && r["confirmed"] == "shared" && r["steps"] == json!(["share"])));
    assert_eq!(f.writes(), vec![(30180, true), (30180, true)]);

    // A retry writes nothing more and still confirms both.
    let again = share_solo(&f.client, team, &agents).await.unwrap();
    assert!(again["results"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["ok"] == true && r["steps"] == json!([])));
    assert_eq!(f.writes().len(), 2, "a repeated share writes nothing");

    // Once another person is in the channel, nothing is shared.
    let carl = Keys::generate();
    f.agent(&carl, "Carl", Some(&f.owner));
    f.list(team, carl.public_key(), "bot");
    let alice = Keys::generate();
    f.list(team, alice.public_key(), "member");
    let refused = share_solo(&f.client, team, &[carl.public_key()])
        .await
        .unwrap();
    assert_eq!(refused["solo"], false, "{refused}");
    assert_eq!(refused["results"], json!([]));
    assert_eq!(
        f.writes().len(),
        2,
        "a channel with other people gets no grant"
    );
    let show = super::show(&f.client, None).await.unwrap();
    assert_eq!(show["channels"][0]["solo"], false);
}

#[tokio::test]
async fn share_solo_refuses_open_or_unread_channels_without_writing() {
    let f = Fixture::new().await;
    let open = f.channel("open", "stream", false, "owner");
    let ada = Keys::generate();
    f.agent(&ada, "Ada", Some(&f.owner));
    f.list(open, ada.public_key(), "bot");
    // Anyone in the community may join an open channel: it is never solo.
    let report = share_solo(&f.client, open, &[ada.public_key()])
        .await
        .unwrap();
    assert_eq!(report["solo"], false);
    let missing = share_solo(&f.client, Uuid::new_v4(), &[ada.public_key()]).await;
    assert!(
        matches!(&missing, Err(CliError::Other(message)) if message.starts_with("solo_unknown")),
        "{missing:?}"
    );
    let archived = f.channel("old", "stream", true, "owner");
    make_private(&f, archived);
    let refused = share_solo(&f.client, archived, &[ada.public_key()]).await;
    assert!(
        matches!(&refused, Err(CliError::Usage(message)) if message.starts_with("ineligible_channel")),
        "{refused:?}"
    );
    assert!(f.writes().is_empty());
}

fn class_of(report: &Value, channel: Uuid, agent: PublicKey) -> Value {
    report["pairs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["channel_id"] == json!(channel) && p["agent"] == json!(agent))
        .map_or(Value::Null, |p| p["class"].clone())
}

#[tokio::test]
async fn migrate_sharing_shares_only_the_old_default_and_keeps_owner_choices() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    make_private(&f, team);
    let solo = f.channel("solo", "stream", false, "owner");
    make_private(&f, solo);
    let alice = Keys::generate();
    f.list(team, alice.public_key(), "member");
    let (ada, bea, cid, dee) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    for (agent, name) in [(&ada, "Ada"), (&bea, "Bea"), (&cid, "Cid"), (&dee, "Dee")] {
        f.agent(agent, name, Some(&f.owner));
        f.list(team, agent.public_key(), "bot");
    }
    f.list(solo, ada.public_key(), "bot");
    // Bea was unshared, Cid is shared, Dee is a guest. Ada has no grant.
    f.grant(bea.public_key(), team, false);
    f.grant(cid.public_key(), team, true);
    {
        let mut relay = f.relay.lock().unwrap();
        let roster = &mut relay
            .rosters
            .iter_mut()
            .find(|(id, _)| *id == team)
            .unwrap()
            .1;
        roster
            .iter_mut()
            .find(|e| e[1] == dee.public_key().to_hex())
            .unwrap()[3] = "guest".into();
    }
    // Another author's enabled grant for Ada is ignored.
    let other = Grant::builder(ada.public_key(), team, false)
        .unwrap()
        .sign_with_keys(&alice)
        .unwrap();
    f.relay.lock().unwrap().events.push(other);

    let dry = migrate_sharing(&f.client).await.unwrap();
    assert_eq!(
        class_of(&dry, team, ada.public_key()),
        "indistinguishable",
        "{dry}"
    );
    assert_eq!(class_of(&dry, team, bea.public_key()), "explicit_private");
    assert_eq!(class_of(&dry, team, cid.public_key()), "shared");
    assert_eq!(class_of(&dry, team, dee.public_key()), "out_of_scope");
    assert_eq!(class_of(&dry, solo, ada.public_key()), "out_of_scope");
    assert!(f.writes().is_empty(), "a dry run writes nothing");

    // A later explicit private choice is recorded, so it is no longer
    // indistinguishable from the old default.
    let private = f.set(&[(team, ada.public_key(), "private")]).await;
    assert_eq!(
        private["results"][0]["steps"],
        json!(["unshare"]),
        "{private}"
    );
    let again = migrate_sharing(&f.client).await.unwrap();
    assert_eq!(class_of(&again, team, ada.public_key()), "explicit_private");
    assert_eq!(
        f.writes(),
        vec![(30180, false)],
        "migration itself writes nothing"
    );
}

#[tokio::test]
async fn migrate_sharing_fails_closed_when_a_roster_cannot_be_read() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    make_private(&f, team);
    let ada = Keys::generate();
    f.agent(&ada, "Ada", Some(&f.owner));
    f.list(team, ada.public_key(), "bot");
    f.list(team, Keys::generate().public_key(), "member");
    // A second, conflicting roster makes the channel's membership unknown.
    let copy = f
        .relay
        .lock()
        .unwrap()
        .rosters
        .iter()
        .find(|(id, _)| *id == team)
        .unwrap()
        .clone();
    f.relay.lock().unwrap().rosters.push(copy);
    let report = migrate_sharing(&f.client).await;
    assert!(
        matches!(&report, Err(CliError::Other(m)) if m.starts_with("migration_unknown")),
        "{report:?}"
    );
    assert!(f.writes().is_empty());
}

#[tokio::test]
async fn migrate_sharing_reports_archived_channels_and_reads_the_archive_strongly() {
    let f = Fixture::new().await;
    let old = f.channel("old", "stream", true, "owner");
    let ada = Keys::generate();
    f.agent(&ada, "Ada", Some(&f.owner));
    f.list(old, ada.public_key(), "bot");
    let report = migrate_sharing(&f.client).await.unwrap();
    assert_eq!(
        class_of(&report, old, ada.public_key()),
        "out_of_scope",
        "{report}"
    );
    let strong = f.relay.lock().unwrap().archive_strong.clone();
    assert!(
        !strong.is_empty() && strong.iter().all(|s| *s),
        "{strong:?}"
    );
}

#[tokio::test]
async fn migrate_sharing_fails_closed_when_metadata_is_missing() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    f.relay.lock().unwrap().metadata.clear();
    let ada = Keys::generate();
    f.agent(&ada, "Ada", Some(&f.owner));
    f.list(team, ada.public_key(), "bot");
    let report = migrate_sharing(&f.client).await;
    assert!(
        matches!(&report, Err(CliError::Other(m)) if m.starts_with("migration_unknown")),
        "{report:?}"
    );
}

const ALL: [&str; 3] = ["grant-v2", "grant-create-only", "sharing-choice"];

impl Fixture {
    fn features(&self, features: &[&'static str]) {
        self.relay.lock().unwrap().features = features.to_vec();
    }

    /// An owner-signed version 2 head with `people`.
    fn grant_v2(
        &self,
        agent: PublicKey,
        channel: Uuid,
        enabled: bool,
        people: Option<Vec<PublicKey>>,
    ) {
        let head = grant_v2::build_v2(agent, channel, enabled, people)
            .unwrap()
            .custom_created_at(Timestamp::from(Timestamp::now().as_secs() - 30))
            .sign_with_keys(&self.owner)
            .unwrap();
        self.relay.lock().unwrap().events.push(head);
    }

    fn head(&self, agent: PublicKey, channel: Uuid) -> Head {
        let relay = self.relay.lock().unwrap();
        relay
            .events
            .iter()
            .filter(|e| e.kind.as_u16() as u32 == KIND_AGENT_CHANNEL_GRANT)
            .filter_map(grant_v2::parse_head)
            .find(|h| h.agent == agent && h.channel == channel)
            .unwrap()
    }

    async fn people(
        &self,
        channel: Uuid,
        agent: PublicKey,
        action: &str,
        people: &[PublicKey],
    ) -> Value {
        people_cmd(
            &self.client,
            &json!({"channel_id": channel, "agent": agent, "action": action, "people": people})
                .to_string(),
        )
        .await
        .unwrap()
    }
}

use super::people as people_cmd;

/// A shared agent in a fresh channel.
fn shared_agent(f: &Fixture) -> (Uuid, PublicKey) {
    let channel = f.channel("team", "stream", false, "owner");
    let agent = Keys::generate();
    f.agent(&agent, "Ada", Some(&f.owner));
    f.list(channel, agent.public_key(), "member");
    (channel, agent.public_key())
}

#[tokio::test]
async fn people_edits_write_v2_and_show_reports_them() {
    let f = Fixture::new().await;
    f.features(&ALL);
    let (channel, agent) = shared_agent(&f);
    f.grant(agent, channel, true);
    let (a, b) = (Keys::generate().public_key(), Keys::generate().public_key());

    let report = f.people(channel, agent, "set", &[b, a]).await;
    assert_eq!(report["ok"], true, "{report}");
    let mut sorted = vec![a, b];
    sorted.sort_by_key(PublicKey::to_hex);
    assert_eq!(f.head(agent, channel).people, Some(sorted.clone()));
    assert!(f.head(agent, channel).enabled);
    let show = load(&f.client).await.unwrap().to_json();
    assert_eq!(find(&show, channel, agent)["people"], json!(sorted));
    assert_eq!(show["features"]["grant_v2"], true);

    let c = Keys::generate().public_key();
    f.people(channel, agent, "add", &[c]).await;
    assert_eq!(f.head(agent, channel).people.unwrap().len(), 3);
    f.people(channel, agent, "remove", &[a, b, c]).await;
    // An empty list admits only the owner; it is not "no allowlist".
    assert_eq!(f.head(agent, channel).people, Some(vec![]));
    let report = f.people(channel, agent, "clear", &[]).await;
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(f.head(agent, channel).people, None);
    assert!(f.head(agent, channel).v2);
    // Clearing again is a no-op.
    let writes = f.relay.lock().unwrap().writes.len();
    f.people(channel, agent, "clear", &[]).await;
    assert_eq!(f.relay.lock().unwrap().writes.len(), writes);
}

#[tokio::test]
async fn people_writes_nothing_without_grant_v2() {
    for features in [&[][..], &["grant-create-only", "sharing-choice"][..]] {
        let f = Fixture::new().await;
        f.features(features);
        let (channel, agent) = shared_agent(&f);
        f.grant(agent, channel, true);
        let report = f
            .people(channel, agent, "set", &[Keys::generate().public_key()])
            .await;
        assert_eq!(report["ok"], false);
        assert_eq!(report["reason"], "feature_unavailable");
        assert!(f.relay.lock().unwrap().writes.is_empty());
    }
}

#[tokio::test]
async fn people_refuses_bad_input_and_unshared_pairs() {
    let f = Fixture::new().await;
    f.features(&ALL);
    let (channel, agent) = shared_agent(&f);
    // No head: nothing to restrict.
    let someone = Keys::generate().public_key();
    let report = f.people(channel, agent, "set", &[someone]).await;
    assert_eq!(report["reason"], "not_shared");
    f.grant(agent, channel, true);
    for bad in [f.owner.public_key(), agent] {
        let report = f.people(channel, agent, "set", &[bad]).await;
        assert_eq!(report["reason"], "invalid_people", "{report}");
    }
    assert!(f.relay.lock().unwrap().writes.is_empty());
    assert!(people_cmd(&f.client, r#"{"action":"clear"}"#)
        .await
        .is_err());
}

#[tokio::test]
async fn share_and_unshare_preserve_an_allowlist() {
    let f = Fixture::new().await;
    f.features(&ALL);
    let (channel, agent) = shared_agent(&f);
    let person = Keys::generate().public_key();
    f.grant_v2(agent, channel, true, Some(vec![person]));
    f.set(&[(channel, agent, "private")]).await;
    let head = f.head(agent, channel);
    assert!(head.v2 && !head.enabled);
    assert_eq!(head.people, Some(vec![person]));
    f.set(&[(channel, agent, "shared")]).await;
    let head = f.head(agent, channel);
    assert!(head.enabled);
    assert_eq!(head.people, Some(vec![person]));
}

#[tokio::test]
async fn old_paths_never_drop_an_allowlist_without_grant_v2() {
    let f = Fixture::new().await;
    f.features(&[]);
    let (channel, agent) = shared_agent(&f);
    let person = Keys::generate().public_key();
    f.grant_v2(agent, channel, false, Some(vec![person]));
    // Share would write a version 1 head over the allowlist: refused.
    let report = f.set(&[(channel, agent, "shared")]).await;
    assert_eq!(
        report["results"][0]["reason"], "feature_unavailable",
        "{report}"
    );
    assert!(f.relay.lock().unwrap().writes.is_empty());
    assert_eq!(f.head(agent, channel).people, Some(vec![person]));
    // A revocation must always work.
    f.grant_v2(agent, channel, true, Some(vec![person]));
    let report = f.set(&[(channel, agent, "private")]).await;
    assert_eq!(report["results"][0]["ok"], true, "{report}");
}

#[tokio::test]
async fn default_grants_are_guarded_and_gated() {
    let f = Fixture::new().await;
    let (channel, agent) = shared_agent(&f);
    // Without grant-create-only nothing is written and nothing is shared.
    f.features(&["grant-v2", "sharing-choice"]);
    assert!(!share_new_worker(&f.client, channel, agent).await.unwrap());
    assert!(f.relay.lock().unwrap().writes.is_empty());
    f.features(&ALL);
    assert!(share_new_worker(&f.client, channel, agent).await.unwrap());
    let relay = f.relay.lock().unwrap();
    let [write] = relay.writes.as_slice() else {
        panic!()
    };
    assert!(write
        .tags
        .iter()
        .any(|t| t.as_slice() == ["precondition", "absent"]));
}

#[test]
fn v2_heads_parse_with_allowlist_and_reject_malformed_people() {
    let owner = Keys::generate();
    let agent = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    let person = Keys::generate().public_key();
    let sign = |people: Vec<PublicKey>| {
        let mut builder_people = people;
        builder_people.reverse();
        // Bypass normalization to build an unsorted list.
        let content = json!({"version":2,"agent":agent,"channel":channel,"enabled":true,"people":builder_people}).to_string();
        EventBuilder::new(Kind::Custom(KIND_AGENT_CHANNEL_GRANT as u16), content)
            .tags([
                Tag::parse(["d", &Grant::coordinate(agent, channel)]).unwrap(),
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::parse(["p", &agent.to_hex()]).unwrap(),
            ])
            .sign_with_keys(&owner)
            .unwrap()
    };
    let head = grant_v2::parse_head(&sign(vec![person])).unwrap();
    assert_eq!(head.people, Some(vec![person]));
    let two = vec![person, Keys::generate().public_key()];
    // Reverse of a sorted pair is unsorted or sorted; sort first to know.
    let mut sorted = two.clone();
    sorted.sort_by_key(PublicKey::to_hex);
    assert!(
        grant_v2::parse_head(&sign(sorted)).is_none(),
        "unsorted is malformed"
    );
    assert!(grant_v2::parse_head(&sign(vec![owner.public_key()])).is_none());
    assert!(grant_v2::parse_head(&sign(vec![agent])).is_none());
    // Only lowercase hex is a valid person, as in the SDK and the relay.
    let sign_raw = |person: String| {
        let content =
            json!({"version":2,"agent":agent,"channel":channel,"enabled":true,"people":[person]})
                .to_string();
        EventBuilder::new(Kind::Custom(KIND_AGENT_CHANNEL_GRANT as u16), content)
            .tags([
                Tag::parse(["d", &Grant::coordinate(agent, channel)]).unwrap(),
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::parse(["p", &agent.to_hex()]).unwrap(),
            ])
            .sign_with_keys(&owner)
            .unwrap()
    };
    assert!(grant_v2::parse_head(&sign_raw(person.to_hex())).is_some());
    assert!(grant_v2::parse_head(&sign_raw(person.to_hex().to_uppercase())).is_none());
    assert!(grant_v2::parse_head(&sign_raw(person.to_bech32().unwrap())).is_none());
    // A repeated key is malformed even when the last copy says version 2.
    let repeated = format!(
        r#"{{"version":1,"version":2,"agent":"{}","channel":"{channel}","enabled":true}}"#,
        agent.to_hex()
    );
    let repeated = EventBuilder::new(Kind::Custom(KIND_AGENT_CHANNEL_GRANT as u16), repeated)
        .tags([
            Tag::parse(["d", &Grant::coordinate(agent, channel)]).unwrap(),
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::parse(["p", &agent.to_hex()]).unwrap(),
        ])
        .sign_with_keys(&owner)
        .unwrap();
    assert!(grant_v2::parse_head(&repeated).is_none());
    let info = |raw: Value| -> buzz_core::nip11::RelayInfo {
        serde_json::from_value(raw).expect("parse NIP-11 fixture")
    };
    assert_eq!(
        grant_v2::Features::from_info(&info(json!({"supported_extensions": ["grant-v2"]}))),
        grant_v2::Features {
            grant_v2: true,
            ..Default::default()
        }
    );
    assert_eq!(
        grant_v2::Features::from_info(&info(json!({}))),
        grant_v2::Features::default()
    );
    // The relay lists these in NIP-11 `supported_extensions` (buzz-relay
    // nip11.rs GRANT_FEATURES); any other field is not an advertisement.
    assert_eq!(
        grant_v2::Features::from_info(&info(json!({"supported_features": ["grant-v2"]}))),
        grant_v2::Features::default()
    );
}

#[test]
fn replacement_preserves_the_shape_of_the_head_it_replaces() {
    let owner = Keys::generate();
    let agent = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    let person = Keys::generate().public_key();
    let head = |v2, people: Option<Vec<PublicKey>>| Head {
        agent,
        channel,
        enabled: true,
        v2,
        people,
    };
    let on = Features {
        grant_v2: true,
        ..Features::default()
    };
    let content = |b: nostr::EventBuilder| {
        let event = b.sign_with_keys(&owner).unwrap();
        grant_v2::parse_head(&event).unwrap()
    };
    // (features, current head, enabled) -> expected
    let restricted = head(true, Some(vec![person]));
    for enabled in [true, false] {
        let got = content(
            grant_v2::replacement(on, Some(&restricted), agent, channel, enabled, None).unwrap(),
        );
        assert!(got.v2 && got.enabled == enabled);
        assert_eq!(got.people, Some(vec![person]));
    }
    // A v2 head without people stays v2.
    let open = head(true, None);
    assert!(
        content(grant_v2::replacement(on, Some(&open), agent, channel, true, None).unwrap()).v2
    );
    // v1 and absent heads stay v1.
    for current in [None, Some(head(false, None))] {
        let got = content(
            grant_v2::replacement(on, current.as_ref(), agent, channel, true, None).unwrap(),
        );
        assert!(!got.v2);
    }
    // Without grant-v2: no enable over a v2 head; a disable is v1.
    let off = Features::default();
    assert!(grant_v2::replacement(off, Some(&restricted), agent, channel, true, None).is_err());
    let got = content(
        grant_v2::replacement(off, Some(&restricted), agent, channel, false, None).unwrap(),
    );
    assert!(!got.v2 && !got.enabled);
}

#[test]
fn joining_only_considers_absent_unshared_pairs() {
    for presence in [
        Presence::Absent,
        Presence::Posting,
        Presence::NonPosting,
        Presence::Unknown,
    ] {
        for sharing in [Sharing::Off, Sharing::On, Sharing::Unknown] {
            assert_eq!(
                super::missing_private(pair(presence, sharing)),
                presence == Presence::Absent && sharing == Sharing::Off
            );
        }
    }
}

#[tokio::test]
async fn joining_adds_only_owned_missing_agents_and_never_writes_grants() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "member");
    let guest = f.channel("view", "stream", false, "guest");
    let ada = Keys::generate();
    let shared = Keys::generate();
    f.agent(&ada, "Ada", Some(&f.owner));
    f.agent(&shared, "Already shared", Some(&f.owner));
    f.grant(shared.public_key(), team, true);
    let input = |channel: Uuid| {
        json!({"changes": ([ada.public_key(), shared.public_key(), Keys::generate().public_key()].map(|agent|
        json!({"channel_id":channel,"agent":agent,"state":"private"})))}).to_string()
    };
    assert!(join_private(&f.client, &input(guest)).await.is_err());
    assert!(f.writes().is_empty());
    let result = join_private(&f.client, &input(team)).await.unwrap();
    assert_eq!(result["confirmed"], 1);
    join_private(&f.client, &input(team)).await.unwrap();
    assert_eq!(f.writes().len(), 1);
    assert_eq!(f.writes()[0].0, 9000);
}

#[test]
fn retry_requires_an_explicit_refusal() {
    for raw in [
        "{}",
        "invalid",
        r#"{"accepted":true}"#,
        r#"{"accepted":"false"}"#,
    ] {
        assert!(!explicitly_rejected(raw));
    }
    assert!(explicitly_rejected(r#"{"accepted":false}"#));
}

#[tokio::test]
async fn joining_separates_relay_refusal_from_success_and_unknown_delivery() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "member");
    let agents = ["Added", "Refused", "Unknown"].map(|name| {
        let key = Keys::generate();
        f.agent(&key, name, Some(&f.owner));
        key.public_key()
    });
    {
        let mut relay = f.relay.lock().unwrap();
        relay.refuse_add = Some(agents[1].to_hex());
        relay.lost_ack = Some(agents[2].to_hex());
    }
    let input = json!({"changes":agents.map(|agent|json!({"channel_id":team,"agent":agent,"state":"private"}))});
    let report = join_private(&f.client, &input.to_string()).await.unwrap();
    assert_eq!(f.relay.lock().unwrap().lost_ack_requests, 1);
    assert_eq!(
        report,
        json!({"confirmed":1,"retry":[agents[1]],"unconfirmed":[agents[2]]})
    );
}
