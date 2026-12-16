use std::cell::RefCell;

use buzz_sdk::gateway::Delegation;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

use super::*;

struct World {
    relay: Keys,
    reader: Keys,
    events: Vec<Event>,
    /// Kind to fail the read of, when set.
    fail: Option<u16>,
    reads: RefCell<Vec<Value>>,
}

fn sign(keys: &Keys, kind: u16, tags: Vec<Vec<String>>, at: u64) -> Event {
    EventBuilder::new(Kind::Custom(kind), "")
        .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
        .allow_self_tagging()
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(keys)
        .unwrap()
}

fn tags(rows: &[&[&str]]) -> Vec<Vec<String>> {
    rows.iter()
        .map(|row| row.iter().map(|s| s.to_string()).collect())
        .collect()
}

impl World {
    fn new() -> Self {
        Self {
            relay: Keys::generate(),
            reader: Keys::generate(),
            events: Vec::new(),
            fail: None,
            reads: RefCell::default(),
        }
    }

    fn reader(&self) -> PublicKey {
        self.reader.public_key()
    }

    /// A stream channel with these `(member, role)` entries.
    fn channel(&mut self, channel: Uuid, kind: &str, members: &[(PublicKey, &str)]) {
        let id = channel.to_string();
        self.events.push(sign(
            &self.relay,
            39000,
            tags(&[&["d", &id], &["t", kind], &["name", "engineering"]]),
            1,
        ));
        let mut rows = vec![vec!["d".to_owned(), id]];
        for (key, role) in members {
            rows.push(vec![
                "p".into(),
                key.to_hex(),
                String::new(),
                (*role).into(),
            ]);
        }
        self.events.push(sign(&self.relay, 39002, rows, 1));
    }

    fn stream(&mut self, channel: Uuid, members: &[PublicKey]) {
        let members: Vec<_> = members.iter().map(|key| (*key, "member")).collect();
        self.channel(channel, "stream", &members);
    }

    /// A marked record by `signer` binding `channel`, with extra tags.
    fn record(&mut self, signer: &Keys, slug: &str, channel: Uuid, at: u64, extra: &[&[&str]]) {
        let id = channel.to_string();
        let mut rows = tags(&[
            &["d", slug],
            &["buzz-paseo", "workspace"],
            &["buzz-channel", &id],
            &["name", "Teammate's secret name"],
        ]);
        rows.extend(tags(extra));
        self.events.push(sign(signer, 30621, rows, at));
    }

    fn grant(&mut self, owner: &Keys, gateway: &Keys, at: u64) {
        let head = Delegation::grant(gateway.public_key(), at + 3_600, at)
            .unwrap()
            .sign_with_keys(owner)
            .unwrap();
        self.events.push(head);
    }

    fn revoke(&mut self, owner: &Keys, gateway: &Keys, at: u64) {
        let head = Delegation::revoke(gateway.public_key(), at)
            .unwrap()
            .sign_with_keys(owner)
            .unwrap();
        self.events.push(head);
    }

    fn matches(event: &Event, filter: &Value) -> bool {
        let has = |field: &str, tag: &str| {
            filter.get(field).and_then(Value::as_array).is_none_or(|v| {
                event.tags.iter().any(|t| {
                    let t = t.as_slice();
                    t.first().map(String::as_str) == Some(tag)
                        && t.get(1).is_some_and(|x| v.contains(&json!(x)))
                })
            })
        };
        filter["kinds"]
            .as_array()
            .is_none_or(|k| k.contains(&json!(event.kind.as_u16())))
            && filter["authors"]
                .as_array()
                .is_none_or(|a| a.contains(&json!(event.pubkey.to_hex())))
            && has("#p", "p")
            && has("#d", "d")
    }

    async fn load(&self, owned: &[Uuid]) -> Result<SharedSelection, CliError> {
        let owned: HashSet<Uuid> = owned.iter().copied().collect();
        load_shared_with(
            self.reader(),
            self.relay.public_key(),
            &owned,
            |filter| async move {
                self.reads.borrow_mut().push(filter.clone());
                if self.fail.is_some_and(|k| filter["kinds"] == json!([k])) {
                    return Err(CliError::Other("fixture read failed".into()));
                }
                Ok(self
                    .events
                    .iter()
                    .filter(|e| Self::matches(e, &filter))
                    .cloned()
                    .collect())
            },
        )
        .await
    }

    fn authors_read(&self, kind: u16) -> Vec<Vec<String>> {
        self.reads
            .borrow()
            .iter()
            .filter(|f| f["kinds"] == json!([kind]))
            .filter_map(|f| {
                f["authors"]
                    .as_array()
                    .map(|a| a.iter().map(|k| k.as_str().unwrap().to_owned()).collect())
            })
            .collect()
    }
}

fn channels(selection: &SharedSelection) -> Vec<Uuid> {
    selection.shared.iter().map(|s| s.channel).collect()
}

#[tokio::test]
async fn a_member_record_shares_the_channel_under_its_relay_name() {
    let mut w = World::new();
    let (mate, channel) = (Keys::generate(), Uuid::new_v4());
    w.stream(channel, &[w.reader(), mate.public_key()]);
    // Their name, slug, sources, activity marker and routing tag are ignored.
    w.record(
        &mate,
        "payments",
        channel,
        5,
        &[
            &[
                "buzz-source",
                "https://github.com/voltagecloud/ghost-kitchen",
            ],
            &["buzz-activity", "channel"],
            &["paseo-workspace", "payments"],
        ],
    );
    let selection = w.load(&[]).await.unwrap();
    assert_eq!(
        selection.shared,
        [SharedChannel {
            channel,
            name: "engineering".into(),
            can_post: true,
            created_at: 5
        }]
    );
    assert_eq!(
        selection.shared[0].to_json(),
        json!({"channel": channel, "name": "engineering",
               "directory": format!("@{channel}"), "can_post": true})
    );
}

#[tokio::test]
async fn an_outsider_never_confers_access_and_is_never_requested() {
    let mut w = World::new();
    let (outsider, channel) = (Keys::generate(), Uuid::new_v4());
    w.stream(channel, &[w.reader()]);
    w.record(&outsider, "evil", channel, 5, &[]);
    w.grant(&outsider, &Keys::generate(), 1);
    assert!(channels(&w.load(&[]).await.unwrap()).is_empty());
    let outsider_hex = outsider.public_key().to_hex();
    assert!(w
        .authors_read(30621)
        .iter()
        .chain(&w.authors_read(30181))
        .all(|authors| !authors.contains(&outsider_hex)));
}

#[tokio::test]
async fn the_readers_own_record_and_a_non_marked_record_do_not_qualify() {
    let mut w = World::new();
    let (mate, channel) = (Keys::generate(), Uuid::new_v4());
    w.stream(channel, &[w.reader(), mate.public_key()]);
    let reader = w.reader.clone();
    w.record(&reader, "mine", channel, 5, &[]);
    let id = channel.to_string();
    let unmarked = sign(
        &mate,
        30621,
        tags(&[&["d", "x"], &["buzz-channel", &id]]),
        6,
    );
    w.events.push(unmarked);
    assert!(channels(&w.load(&[]).await.unwrap()).is_empty());
}

#[tokio::test]
async fn a_teammate_who_leaves_stops_conferring_the_channel() {
    let mut w = World::new();
    let (mate, other, channel) = (Keys::generate(), Keys::generate(), Uuid::new_v4());
    w.stream(channel, &[w.reader(), other.public_key()]);
    w.record(&mate, "gone", channel, 5, &[]);
    assert!(channels(&w.load(&[]).await.unwrap()).is_empty());
    // A member's record, by contrast, does confer it.
    w.record(&other, "here", channel, 6, &[]);
    assert_eq!(channels(&w.load(&[]).await.unwrap()), [channel]);
}

#[tokio::test]
async fn a_replaced_record_head_decides_not_an_older_one() {
    let mut w = World::new();
    let (mate, channel) = (Keys::generate(), Uuid::new_v4());
    w.stream(channel, &[w.reader(), mate.public_key()]);
    w.record(&mate, "p", channel, 5, &[]);
    // The newer head drops the marker, so the older binding is not revived.
    let id = channel.to_string();
    let head = sign(
        &mate,
        30621,
        tags(&[&["d", "p"], &["buzz-channel", &id]]),
        6,
    );
    w.events.push(head);
    assert!(channels(&w.load(&[]).await.unwrap()).is_empty());
}

#[tokio::test]
async fn membership_roster_must_be_the_relays_and_unambiguous() {
    let mut w = World::new();
    let (mate, channel) = (Keys::generate(), Uuid::new_v4());
    w.stream(channel, &[w.reader(), mate.public_key()]);
    w.record(&mate, "p", channel, 5, &[]);
    // A roster the relay did not sign grants nothing.
    let forged = Uuid::new_v4();
    w.stream(forged, &[]);
    w.events
        .retain(|e| !World::matches(e, &json!({"#d":[forged.to_string()],"kinds":[39002]})));
    let fake = sign(
        &mate,
        39002,
        vec![
            vec!["d".into(), forged.to_string()],
            vec![
                "p".into(),
                w.reader().to_hex(),
                String::new(),
                "member".into(),
            ],
        ],
        2,
    );
    w.events.push(fake);
    w.record(&mate, "q", forged, 6, &[]);
    assert_eq!(channels(&w.load(&[]).await.unwrap()), [channel]);
}

#[tokio::test]
async fn only_unarchived_stream_or_forum_channels_qualify() {
    let mut w = World::new();
    let mate = Keys::generate();
    let (stream, forum, dm, archived) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let members = [(w.reader(), "member"), (mate.public_key(), "member")];
    w.channel(stream, "stream", &members);
    w.channel(forum, "forum", &members);
    w.channel(dm, "dm", &members);
    w.channel(archived, "stream", &members);
    let id = archived.to_string();
    w.events
        .retain(|e| !World::matches(e, &json!({"#d":[id],"kinds":[39000]})));
    w.events.push(sign(
        &w.relay,
        39000,
        tags(&[&["d", &id], &["t", "stream"], &["archived", "true"]]),
        2,
    ));
    for (i, c) in [stream, forum, dm, archived].into_iter().enumerate() {
        w.record(&mate, &format!("w{i}"), c, 5, &[]);
    }
    let mut want = vec![stream, forum];
    want.sort();
    let mut got = channels(&w.load(&[]).await.unwrap());
    got.sort();
    assert_eq!(got, want);
}

#[tokio::test]
async fn a_guest_reader_sees_the_channel_without_posting() {
    let mut w = World::new();
    let (mate, channel) = (Keys::generate(), Uuid::new_v4());
    w.channel(
        channel,
        "stream",
        &[(w.reader(), "guest"), (mate.public_key(), "owner")],
    );
    w.record(&mate, "p", channel, 5, &[]);
    let selection = w.load(&[]).await.unwrap();
    assert_eq!(channels(&selection), [channel]);
    assert!(!selection.shared[0].can_post);
    assert_eq!(selection.shared[0].to_json()["can_post"], json!(false));
}

#[tokio::test]
async fn a_revoked_gateways_record_still_qualifies_while_its_owner_is_a_member() {
    let mut w = World::new();
    let (mate, gateway, channel) = (Keys::generate(), Keys::generate(), Uuid::new_v4());
    w.stream(channel, &[w.reader(), mate.public_key()]);
    w.grant(&mate, &gateway, 1);
    w.revoke(&mate, &gateway, 100);
    // The gateway has left the channel; only its owner remains a member.
    w.record(
        &gateway,
        "p",
        channel,
        5,
        &[&["buzz-owner", &mate.public_key().to_hex()]],
    );
    let selection = w.load(&[]).await.unwrap();
    assert_eq!(channels(&selection), [channel]);
    // The gateway's records were requested through the owner's grant head.
    assert!(w
        .authors_read(30621)
        .iter()
        .any(|a| a.contains(&gateway.public_key().to_hex())));
}

#[tokio::test]
async fn the_readers_own_gateways_untagged_record_confers_nothing() {
    // The reader's own gateway is a roster member. Its untagged record is the
    // reader's, not a teammate's binding.
    let mut w = World::new();
    let gateway = Keys::generate();
    let reader = w.reader.clone();
    let channel = Uuid::new_v4();
    w.stream(channel, &[w.reader(), gateway.public_key()]);
    w.grant(&reader, &gateway, 1);
    w.record(&gateway, "untagged", channel, 5, &[]);
    assert!(channels(&w.load(&[]).await.unwrap()).is_empty());
}

#[tokio::test]
async fn another_members_grant_cannot_suppress_a_members_record() {
    // A teammate names a second member's key in their own grant. That member's
    // own untagged record still makes the channel shared.
    let mut w = World::new();
    let (mate, other) = (Keys::generate(), Keys::generate());
    let channel = Uuid::new_v4();
    w.stream(
        channel,
        &[w.reader(), mate.public_key(), other.public_key()],
    );
    w.grant(&mate, &other, 1);
    w.record(&other, "own", channel, 5, &[]);
    assert_eq!(channels(&w.load(&[]).await.unwrap()), vec![channel]);
}

#[tokio::test]
async fn gateway_records_count_only_through_a_granting_member_owner() {
    let mut w = World::new();
    let (mate, outsider, gateway, ungranted) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let reader = w.reader.clone();
    let hex = |key: &Keys| key.public_key().to_hex();
    let one = |key: &Keys| vec![vec!["buzz-owner".to_owned(), hex(key)]];
    let cases: Vec<(&str, Keys, Vec<Vec<String>>)> = vec![
        // Named owner is not a member.
        ("outsider-owner", gateway.clone(), one(&outsider)),
        // Gateway is not among the named member's grants.
        ("ungranted", ungranted.clone(), one(&mate)),
        // Two owner tags are ambiguous.
        (
            "two-owners",
            gateway.clone(),
            [one(&mate), one(&outsider)].concat(),
        ),
        // The reader is never the conferring member.
        ("reader-owner", gateway.clone(), one(&reader)),
        // A member's own record may not carry an owner tag it cannot back.
        ("member-with-owner-tag", mate.clone(), one(&mate)),
    ];
    for (i, (name, signer, extra)) in cases.into_iter().enumerate() {
        let mut w2 = World::new();
        w2.relay = w.relay.clone();
        w2.reader = w.reader.clone();
        let channel = Uuid::new_v4();
        w2.stream(channel, &[w2.reader(), mate.public_key()]);
        w2.grant(&mate, &gateway, 1);
        w2.grant(&outsider, &gateway, 1);
        w2.grant(&reader, &gateway, 1);
        let rows: Vec<Vec<&str>> = extra
            .iter()
            .map(|row| row.iter().map(String::as_str).collect())
            .collect();
        let rows: Vec<&[&str]> = rows.iter().map(Vec::as_slice).collect();
        w2.record(&signer, &format!("s{i}"), channel, 5, &rows);
        assert!(channels(&w2.load(&[]).await.unwrap()).is_empty(), "{name}");
    }
    w.stream(Uuid::new_v4(), &[]);
}

#[tokio::test]
async fn owned_bindings_win() {
    let mut w = World::new();
    let (mate, channel) = (Keys::generate(), Uuid::new_v4());
    w.stream(channel, &[w.reader(), mate.public_key()]);
    w.record(&mate, "p", channel, 5, &[]);
    assert_eq!(channels(&w.load(&[]).await.unwrap()), [channel]);
    assert!(channels(&w.load(&[channel]).await.unwrap()).is_empty());
}

#[tokio::test]
async fn shared_are_ordered_newest_record_first_then_by_uuid_and_capped() {
    let mut w = World::new();
    let mate = Keys::generate();
    let mut made = Vec::new();
    for i in 0..(MAX_SHARED + 3) {
        let channel = Uuid::from_u128(i as u128 + 1);
        w.stream(channel, &[w.reader(), mate.public_key()]);
        // Two share the newest timestamp; the rest ascend with i.
        let at = if i < 2 { 1_000 } else { 10 + i as u64 };
        w.record(&mate, &format!("w{i}"), channel, at, &[]);
        made.push((channel, at));
    }
    let selection = w.load(&[]).await.unwrap();
    made.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let want: Vec<Uuid> = made.iter().map(|m| m.0).collect();
    assert_eq!(channels(&selection), want[..MAX_SHARED]);
    assert_eq!(selection.over_cap, want[MAX_SHARED..]);
}

#[tokio::test]
async fn reads_are_chunked_by_256_authors_and_channels() {
    let mut w = World::new();
    let channel = Uuid::new_v4();
    let mut members = vec![w.reader()];
    members.extend((0..299).map(|_| Keys::generate().public_key()));
    w.stream(channel, &members);
    let last = Keys::generate();
    members.push(last.public_key());
    w.stream(channel, &members);
    let mut seen_metadata = false;
    w.events.retain(|e| {
        if e.kind.as_u16() == 39000 {
            return !std::mem::replace(&mut seen_metadata, true);
        }
        e.kind.as_u16() != 39002 || e.tags.iter().filter(|t| t.as_slice()[0] == "p").count() == 301
    });
    w.record(&last, "p", channel, 5, &[]);
    assert_eq!(channels(&w.load(&[]).await.unwrap()), [channel]);
    for kind in [30181, 30621] {
        let reads = w.authors_read(kind);
        assert!(reads.len() >= 2, "{kind}");
        assert!(reads.iter().all(|authors| authors.len() <= CHUNK), "{kind}");
    }
}

#[tokio::test]
async fn any_failed_read_fails_the_whole_load() {
    for kind in [39002, 39000, 30181, 30621] {
        let mut w = World::new();
        let (mate, channel) = (Keys::generate(), Uuid::new_v4());
        w.stream(channel, &[w.reader(), mate.public_key()]);
        w.record(&mate, "p", channel, 5, &[]);
        assert!(w.load(&[]).await.is_ok(), "{kind} baseline");
        w.fail = Some(kind);
        let error = w.load(&[]).await.unwrap_err();
        assert!(error.to_string().contains("fixture read failed"), "{kind}");
    }
}

#[test]
fn shared_directories_are_reserved_and_canonical() {
    let channel = Uuid::new_v4();
    let directory = directory_of(channel);
    assert_eq!(channel_of_directory(&directory), Some(channel));
    assert_eq!(channel_of_directory(&directory.to_uppercase()), None);
    assert_eq!(channel_of_directory(&channel.to_string()), None);
    assert_eq!(channel_of_directory("@payments"), None);
    assert!(workspaces::directory_name("@x").starts_with('_'));
}
