use super::outbox::{Outbox, OutboxError};
use super::*;
use nostr::{EventBuilder, Kind, Tag};

mod receipts;

const NOW: u64 = 1_800_000_000;
const EXP: u64 = NOW + 600;

struct Fixture {
    owner: Keys,
    producer: Keys,
    grant: ScopeGrant,
}

fn fixture() -> Fixture {
    let (owner, producer) = (Keys::generate(), Keys::generate());
    let grant = ScopeGrant::sign(
        &owner,
        &producer.public_key(),
        ("k1", "run1", "s1", "a1"),
        &["proj-a", "proj-b"],
        EXP,
    )
    .unwrap();
    Fixture {
        owner,
        producer,
        grant,
    }
}

fn body() -> Body {
    Body::RunnerResult(RunnerResult {
        runner: "unit".into(),
        outcome: RunnerOutcome::Passed,
        duration_ms: 12,
    })
}

fn msg(f: &Fixture, project: &str, at: u64) -> Result<Event, JobEventError> {
    build_message(
        &f.producer,
        &f.grant,
        project,
        0,
        body(),
        Timestamp::from(at),
    )
}

/// Re-sign `event`'s tags with `edit` applied, keeping the ciphertext.
fn retag(f: &Fixture, event: &Event, edit: impl Fn(Vec<Vec<String>>) -> Vec<Vec<String>>) -> Event {
    let tags: Vec<Vec<String>> = event.tags.iter().map(|t| t.as_slice().to_vec()).collect();
    let tags = edit(tags)
        .into_iter()
        .map(|t| Tag::parse(t).unwrap())
        .collect::<Vec<_>>();
    EventBuilder::new(Kind::Custom(KIND), event.content.clone())
        .tags(tags)
        .custom_created_at(event.created_at)
        .sign_with_keys(&f.producer)
        .unwrap()
}

fn set(tags: Vec<Vec<String>>, name: &str, value: &str) -> Vec<Vec<String>> {
    tags.into_iter()
        .map(|mut t| {
            if t[0] == name {
                t[1] = value.into();
            }
            t
        })
        .collect()
}

#[test]
fn valid_message_round_trips_and_is_acknowledged() {
    let f = fixture();
    let event = msg(&f, "proj-a", NOW).unwrap();
    let v = validate_event(&event, NOW).unwrap();
    assert_eq!(v.role, Role::Producer);
    let (v, m) = open_message(&f.owner, &event, NOW).unwrap();
    assert_eq!(m.body, body());
    let ack = build_ack(&f.owner, &f.grant, &event, &m, Timestamp::from(NOW)).unwrap();
    assert_eq!(validate_event(&ack, NOW).unwrap().role, Role::Owner);
    let (_, a) = open_ack(&f.producer, &f.grant.owner, &ack, NOW).unwrap();
    assert_eq!(a.seq, m.seq);
    assert_eq!(v.project, "proj-a");
}

#[test]
fn expired_scope_cannot_publish() {
    let f = fixture();
    // Producer side refuses to build.
    assert_eq!(msg(&f, "proj-a", EXP).unwrap_err(), JobEventError::Expired);
    // Relay side refuses an event built while live once the grant has expired.
    let event = msg(&f, "proj-a", EXP - 1).unwrap();
    assert!(validate_event(&event, EXP - 1).is_ok());
    assert_eq!(
        validate_event(&event, EXP).unwrap_err(),
        JobEventError::Expired
    );
    // A backdated created_at cannot revive an expired grant: wall clock rules.
    assert_eq!(
        validate_event(&event, EXP + 3600).unwrap_err(),
        JobEventError::Stale
    );
}

#[test]
fn misplaced_messages_are_refused() {
    let f = fixture();
    let event = msg(&f, "proj-a", NOW).unwrap();
    for (name, value) in [
        ("kitchen", "other"),
        ("run", "other"),
        ("session", "other"),
        ("attempt", "other"),
        ("project", "proj-z"),
    ] {
        let bad = retag(&f, &event, |t| set(t, name, value));
        assert_eq!(
            validate_event(&bad, NOW).unwrap_err(),
            JobEventError::Misplaced,
            "{name}"
        );
    }
    // Project not in the allowlist cannot even be built.
    assert_eq!(
        msg(&f, "proj-z", NOW).unwrap_err(),
        JobEventError::Misplaced
    );
}

#[test]
fn grant_binds_producer_and_recipient() {
    let f = fixture();
    let event = msg(&f, "proj-a", NOW).unwrap();
    // A different key replaying the same grant is not the producer it names.
    let thief = Keys::generate();
    let stolen = EventBuilder::new(Kind::Custom(KIND), event.content.clone())
        .tags(event.tags.iter().cloned())
        .custom_created_at(event.created_at)
        .sign_with_keys(&thief)
        .unwrap();
    assert_eq!(
        validate_event(&stolen, NOW).unwrap_err(),
        JobEventError::BadGrant
    );
    // Producer addressing someone other than the grant's owner.
    let other = Keys::generate().public_key().to_hex();
    let bad = retag(&f, &event, |t| set(t, "p", &other));
    assert_eq!(
        validate_event(&bad, NOW).unwrap_err(),
        JobEventError::NotBound
    );
    // Grant signed by a key other than the one it names.
    let forger = Keys::generate();
    let forged = ScopeGrant::sign(
        &forger,
        &f.producer.public_key(),
        ("k1", "run1", "s1", "a1"),
        &["proj-a"],
        EXP,
    )
    .unwrap();
    let mut tags: Vec<Tag> = event.tags.iter().cloned().collect();
    tags.retain(|t| t.as_slice()[0] != SCOPE_TAG);
    tags.push(forged.to_tag().unwrap());
    let bad = EventBuilder::new(Kind::Custom(KIND), event.content.clone())
        .tags(tags)
        .custom_created_at(event.created_at)
        .sign_with_keys(&f.producer)
        .unwrap();
    assert_eq!(
        validate_event(&bad, NOW).unwrap_err(),
        JobEventError::NotBound
    );
}

#[test]
fn channel_and_foreign_tags_are_refused() {
    let f = fixture();
    let event = msg(&f, "proj-a", NOW).unwrap();
    for extra in [
        vec![
            "h".to_string(),
            "0b4c2b3e-0000-4000-8000-000000000000".into(),
        ],
        vec!["d".to_string(), "x".into()],
        vec!["t".to_string(), "x".into()],
    ] {
        let bad = retag(&f, &event, |mut t| {
            t.push(extra.clone());
            t
        });
        assert_eq!(
            validate_event(&bad, NOW).unwrap_err(),
            JobEventError::BadTag
        );
    }
    // A producer event may not carry an `e` tag (acknowledgements only).
    let bad = retag(&f, &event, |mut t| {
        t.push(vec!["e".into(), event.id.to_hex()]);
        t
    });
    assert_eq!(
        validate_event(&bad, NOW).unwrap_err(),
        JobEventError::BadTag
    );
}

#[test]
fn plaintext_content_is_refused() {
    let f = fixture();
    let event = msg(&f, "proj-a", NOW).unwrap();
    let plain = EventBuilder::new(Kind::Custom(KIND), "{\"v\":1}")
        .tags(event.tags.iter().cloned())
        .custom_created_at(event.created_at)
        .sign_with_keys(&f.producer)
        .unwrap();
    assert_eq!(
        validate_event(&plain, NOW).unwrap_err(),
        JobEventError::NotCiphertext
    );
}

fn seal_raw(f: &Fixture, payload: serde_json::Value) -> Event {
    let ids = f.grant.ids_for("proj-a").unwrap();
    super::seal(
        &f.producer,
        &f.grant.owner,
        &f.grant,
        &ids,
        None,
        &payload,
        Timestamp::from(NOW),
    )
    .unwrap()
}

#[test]
fn unknown_and_unversioned_payloads_are_refused() {
    let f = fixture();
    let scope = serde_json::to_value(f.grant.ids_for("proj-a").unwrap()).unwrap();
    let ok_body =
        serde_json::json!({"kind":"work_split","observed_ms":1,"managed_ms":2,"idle_ms":3});
    let cases = [
        (
            serde_json::json!({"type":"message","seq":0,"scope":scope,"body":ok_body}),
            JobEventError::MalformedPayload,
        ),
        (
            serde_json::json!({"v":2,"type":"message","seq":0,"scope":scope,"body":ok_body}),
            JobEventError::UnsupportedVersion,
        ),
        (
            serde_json::json!({"v":1,"type":"message","seq":0,"scope":scope,"body":{"kind":"shell","cmd":"id"}}),
            JobEventError::MalformedPayload,
        ),
        (
            serde_json::json!({"v":1,"type":"message","seq":0,"scope":scope,"body":ok_body,"extra":1}),
            JobEventError::MalformedPayload,
        ),
        (
            serde_json::json!({"v":1,"type":"message","seq":0,"scope":scope,"body":{"kind":"work_split","observed_ms":1,"managed_ms":2,"idle_ms":3,"path":"/x"}}),
            JobEventError::MalformedPayload,
        ),
        (
            serde_json::json!({"v":1,"type":"ack","seq":0,"scope":scope}),
            JobEventError::MalformedPayload,
        ),
    ];
    for (payload, want) in cases {
        let event = seal_raw(&f, payload.clone());
        assert_eq!(
            open_message(&f.owner, &event, NOW).unwrap_err(),
            want,
            "{payload}"
        );
    }
    // The valid shape passes, so the refusals above are about the shape.
    let good = serde_json::json!({"v":1,"type":"message","seq":0,"scope":scope,"body":ok_body});
    assert!(open_message(&f.owner, &seal_raw(&f, good), NOW).is_ok());
}

#[test]
fn payload_scope_must_match_event_tags() {
    let f = fixture();
    let mut scope = serde_json::to_value(f.grant.ids_for("proj-a").unwrap()).unwrap();
    scope["run"] = "other".into();
    let payload = serde_json::json!({"v":1,"type":"message","seq":0,"scope":scope,
        "body":{"kind":"work_split","observed_ms":1,"managed_ms":2,"idle_ms":3}});
    assert_eq!(
        open_message(&f.owner, &seal_raw(&f, payload), NOW).unwrap_err(),
        JobEventError::Misplaced
    );
}

#[test]
fn a_grant_naming_the_owner_as_its_own_producer_is_refused() {
    let owner = Keys::generate();
    // The minter refuses to issue one. An owner that is also its own producer
    // collapses the role derivation in `validate_event`, which decides the role
    // by comparing the signer against the grant's owner.
    assert_eq!(
        ScopeGrant::sign(
            &owner,
            &owner.public_key(),
            ("k1", "run1", "s1", "a1"),
            &["proj-a"],
            EXP,
        )
        .unwrap_err(),
        JobEventError::InvalidField
    );
    // The parser refuses one too, even hand-rolled with a signature that
    // verifies. `from_tag` is public, so it must not lean on the minter's
    // check: the grant tag arrives from the wire, not from `sign`.
    let fields = format!("v=1&kitchen=k1&run=run1&session=s1&attempt=a1&projects=proj-a&exp={EXP}");
    let sig = owner
        .sign_schnorr(&super::grant_message(&owner.public_key(), &fields))
        .to_string();
    let tag = [
        SCOPE_TAG.to_string(),
        owner.public_key().to_hex(),
        fields,
        sig,
    ];
    assert_eq!(
        ScopeGrant::from_tag(&tag, &owner.public_key()).unwrap_err(),
        JobEventError::BadGrant
    );
}

#[test]
fn producer_cannot_forge_an_acknowledgement() {
    let f = fixture();
    let event = msg(&f, "proj-a", NOW).unwrap();
    let (_, m) = open_message(&f.owner, &event, NOW).unwrap();
    let ack = JobAck {
        v: 1,
        kind: "ack".into(),
        seq: m.seq,
        scope: m.scope.clone(),
    };
    // Addressed to the owner, this forgery is otherwise impeccable: the grant
    // verifies against the producer that signed it, and the `p` tag names the
    // owner, so the binding check passes. What stops it is that the role is
    // taken from the signer and never from the payload, and a producer-signed
    // event may not carry the `e` tag that makes an event an acknowledgement.
    // Removing that arm of the role/`e` match is what this case catches.
    let to_owner = super::seal(
        &f.producer,
        &f.grant.owner,
        &f.grant,
        &m.scope,
        Some(&event.id),
        &ack,
        Timestamp::from(NOW),
    )
    .unwrap();
    assert_eq!(
        validate_event(&to_owner, NOW).unwrap_err(),
        JobEventError::BadTag
    );

    // Addressed to itself, it never even reaches that check: `EventBuilder`
    // discards a `p` tag matching the author unless `allow_self_tagging` is
    // set, which we never set, so the event is signed without the recipient
    // tag and is refused for the missing tag. Worth pinning because the
    // mechanism lives in nostr, not here: were self-tagging ever allowed, the
    // binding check in `validate_event` would have to be what refuses it.
    let to_self = super::seal(
        &f.producer,
        &f.producer.public_key(),
        &f.grant,
        &m.scope,
        Some(&event.id),
        &ack,
        Timestamp::from(NOW),
    )
    .unwrap();
    assert!(!to_self
        .tags
        .iter()
        .any(|t| t.as_slice().first().is_some_and(|k| k.as_str() == "p")));
    assert_eq!(
        validate_event(&to_self, NOW).unwrap_err(),
        JobEventError::BadTag
    );
}

fn temp_journal() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("job-outbox-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("outbox.json")
}

#[test]
fn outbox_retries_until_acknowledged_and_survives_restart() {
    let f = fixture();
    let path = temp_journal();
    let mut outbox = Outbox::open(&path).unwrap();
    let seq = outbox.enqueue(&f.grant, "proj-a", body()).unwrap();

    // Crash before any attempt: the record is durable.
    let mut outbox = Outbox::open(&path).unwrap();
    assert_eq!(outbox.pending(), 1);
    let first = outbox.due_events(&f.producer, &f.grant, NOW).unwrap();
    assert_eq!(first.events.len(), 1);
    assert!(first.unbuildable.is_empty());
    // Backoff: not due again immediately, due after the delay, same seq.
    assert!(outbox
        .due_events(&f.producer, &f.grant, NOW)
        .unwrap()
        .events
        .is_empty());
    let replay = outbox.due_events(&f.producer, &f.grant, NOW + 10).unwrap();
    let replay = replay.events;
    assert_eq!(replay[0].0, seq);
    assert_ne!(
        replay[0].1.id, first.events[0].1.id,
        "replay is rebuilt, not reused"
    );

    // Owner receives it, acknowledges; producer clears it durably.
    let (_, m) = open_message(&f.owner, &replay[0].1, NOW + 10).unwrap();
    let ack = build_ack(
        &f.owner,
        &f.grant,
        &replay[0].1,
        &m,
        Timestamp::from(NOW + 10),
    )
    .unwrap();
    let (av, a) = open_ack(&f.producer, &f.grant.owner, &ack, NOW + 10).unwrap();
    assert!(outbox.acknowledge(&av, &a).unwrap());
    assert!(
        !outbox.acknowledge(&av, &a).unwrap(),
        "duplicate ack is harmless"
    );
    assert_eq!(Outbox::open(&path).unwrap().pending(), 0);
}

#[test]
fn outbox_never_silently_drops_on_failure() {
    let f = fixture();
    let path = temp_journal();
    let mut outbox = Outbox::open(&path).unwrap();
    outbox.enqueue(&f.grant, "proj-a", body()).unwrap();
    // Expired grant: replay errors and the message stays pending.
    let err = outbox
        .due_events(&f.producer, &f.grant, EXP + 1)
        .unwrap_err();
    assert!(matches!(err, OutboxError::Event(JobEventError::Expired)));
    assert_eq!(Outbox::open(&path).unwrap().pending(), 1);
    // A corrupt journal is an error, not an empty outbox.
    std::fs::write(&path, b"{not json").unwrap();
    assert!(matches!(Outbox::open(&path), Err(OutboxError::Corrupt(_))));
}

#[test]
fn a_stranger_cannot_acknowledge_away_a_pending_message() {
    // A grant authenticates its producer, never its owner: anyone may mint a
    // grant naming a public key they do not control as the producer. Without
    // the owner check in `open_ack`, this acknowledgement is impeccable —
    // `validate_event` accepts it (the grant verifies against the signer, the
    // `p` tag binds the two parties, only the owner-signed event carries the
    // `e` tag), `unseal` accepts it (the reader is the grant's producer), and
    // the scope matches — so the real producer would drop a pending message
    // its real owner never received. Deleting the `validated.grant.owner`
    // comparison is what this case catches.
    let f = fixture();
    let stranger = Keys::generate();
    let forged = ScopeGrant::sign(
        &stranger,
        &f.producer.public_key(),
        ("k1", "run1", "s1", "a1"),
        &["proj-a"],
        EXP,
    )
    .unwrap();

    let path = temp_journal();
    let mut outbox = Outbox::open(&path).unwrap();
    outbox.enqueue(&f.grant, "proj-a", body()).unwrap();
    let due = outbox.due_events(&f.producer, &f.grant, NOW).unwrap();
    let (_, m) = open_message(&f.owner, &due.events[0].1, NOW).unwrap();

    // The stranger answers the producer's real message under its own grant.
    let ack = build_ack(
        &stranger,
        &forged,
        &due.events[0].1,
        &m,
        Timestamp::from(NOW),
    )
    .unwrap();
    assert_eq!(
        validate_event(&ack, NOW).unwrap().role,
        Role::Owner,
        "the relay cannot tell the difference: the forgery is well formed"
    );
    assert_eq!(
        open_ack(&f.producer, &f.grant.owner, &ack, NOW).unwrap_err(),
        JobEventError::NotBound
    );
    assert_eq!(
        Outbox::open(&path).unwrap().pending(),
        1,
        "the message the real owner never acknowledged is still pending"
    );
}

#[test]
fn an_entry_the_grant_no_longer_covers_cannot_wedge_the_outbox() {
    // `enqueue` refuses a project the grant does not cover, so a poison entry
    // can only arrive by the grant changing under a durable journal. When it
    // does, that entry must not take the rest of the outbox with it: aborting
    // the pass on the first unbuildable entry leaves every later message
    // unsendable forever, with no way back (rules 4 and 6).
    let f = fixture();
    let path = temp_journal();
    let mut outbox = Outbox::open(&path).unwrap();
    assert!(matches!(
        outbox.enqueue(&f.grant, "proj-unknown", body()),
        Err(OutboxError::Event(JobEventError::Misplaced))
    ));
    assert_eq!(outbox.pending(), 0, "nothing was persisted");

    let stale = outbox.enqueue(&f.grant, "proj-b", body()).unwrap();
    let live = outbox.enqueue(&f.grant, "proj-a", body()).unwrap();

    // The owner reissues a grant that no longer covers proj-b.
    let narrowed = ScopeGrant::sign(
        &f.owner,
        &f.producer.public_key(),
        ("k1", "run1", "s1", "a1"),
        &["proj-a"],
        EXP,
    )
    .unwrap();
    let due = outbox.due_events(&f.producer, &narrowed, NOW).unwrap();
    assert_eq!(
        due.events.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
        vec![live],
        "the covered message is still sent"
    );
    assert_eq!(
        due.unbuildable.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
        vec![stale],
        "and the uncovered one is reported, not silently dropped"
    );
    assert_eq!(
        Outbox::open(&path).unwrap().pending(),
        2,
        "both stay pending: a corrected grant can still send the stale one"
    );
}

#[test]
fn acknowledging_needs_proof_that_the_ack_was_authenticated() {
    // `acknowledge` takes the `Validated` from `open_ack` so that a JobAck
    // alone — which anyone can deserialize from JSON — cannot delete a
    // pending message. A `Validated` describing a producer message is not
    // proof of an owner acknowledgement.
    let f = fixture();
    let path = temp_journal();
    let mut outbox = Outbox::open(&path).unwrap();
    outbox.enqueue(&f.grant, "proj-a", body()).unwrap();
    let due = outbox.due_events(&f.producer, &f.grant, NOW).unwrap();
    let (message_validated, m) = open_message(&f.owner, &due.events[0].1, NOW).unwrap();
    let ack = build_ack(
        &f.owner,
        &f.grant,
        &due.events[0].1,
        &m,
        Timestamp::from(NOW),
    )
    .unwrap();
    let (_, a) = open_ack(&f.producer, &f.grant.owner, &ack, NOW).unwrap();

    assert!(matches!(
        outbox.acknowledge(&message_validated, &a),
        Err(OutboxError::Event(JobEventError::NotBound))
    ));
    assert_eq!(outbox.pending(), 1, "still pending");
}

#[test]
fn each_acknowledge_guard_stands_alone() {
    // `Validated` has public fields, so a caller that never went through
    // `open_ack` can still hand `acknowledge` one. Each conjunct of the guard
    // is therefore load-bearing on its own; a case per conjunct keeps any one
    // of them from being deleted unnoticed (rule 3). The genuine proof is
    // mutated in exactly one field at a time, so no two cases fail for the
    // same reason.
    let f = fixture();
    let path = temp_journal();
    let mut outbox = Outbox::open(&path).unwrap();
    outbox.enqueue(&f.grant, "proj-a", body()).unwrap();
    let due = outbox.due_events(&f.producer, &f.grant, NOW).unwrap();
    let (_, m) = open_message(&f.owner, &due.events[0].1, NOW).unwrap();
    let ack = build_ack(
        &f.owner,
        &f.grant,
        &due.events[0].1,
        &m,
        Timestamp::from(NOW),
    )
    .unwrap();
    let (genuine, a) = open_ack(&f.producer, &f.grant.owner, &ack, NOW).unwrap();

    // Not an owner: a producer message is not an acknowledgement.
    let wrong_role = Validated {
        role: Role::Producer,
        ..genuine.clone()
    };
    // An owner event with no `e` tag answers nothing.
    let no_ack_of = Validated {
        ack_of: None,
        ..genuine.clone()
    };
    // Authenticated for another project than the one the ack names, so it is
    // no proof about this `seq`.
    let wrong_project = Validated {
        project: "proj-b".to_owned(),
        ..genuine.clone()
    };
    for (what, validated) in [
        ("role", wrong_role),
        ("ack_of", no_ack_of),
        ("project", wrong_project),
    ] {
        assert!(
            matches!(
                outbox.acknowledge(&validated, &a),
                Err(OutboxError::Event(JobEventError::NotBound))
            ),
            "a proof with the wrong {what} must not delete a pending message"
        );
    }
    assert_eq!(outbox.pending(), 1, "still pending after every attempt");

    // The genuine proof, unmutated, does delete it: the guard refuses forgeries
    // without also refusing the only way to clear the outbox (rule 6).
    assert!(outbox.acknowledge(&genuine, &a).unwrap());
    assert_eq!(Outbox::open(&path).unwrap().pending(), 0);
}

#[test]
fn a_grant_for_another_producer_sends_nothing() {
    // A grant names the producer it authorizes. Replaying under someone else's
    // grant would sign events that `validate_event` then rejects as NotBound,
    // so the pass refuses up front and leaves every entry pending for the
    // right grant.
    let f = fixture();
    let other = Keys::generate();
    let theirs = ScopeGrant::sign(
        &f.owner,
        &other.public_key(),
        ("k1", "run1", "s1", "a1"),
        &["proj-a"],
        EXP,
    )
    .unwrap();
    let path = temp_journal();
    let mut outbox = Outbox::open(&path).unwrap();
    outbox.enqueue(&f.grant, "proj-a", body()).unwrap();
    assert!(matches!(
        outbox.due_events(&f.producer, &theirs, NOW),
        Err(OutboxError::Event(JobEventError::NotBound))
    ));
    assert_eq!(
        Outbox::open(&path).unwrap().pending(),
        1,
        "nothing was consumed, and no attempt was charged"
    );
    let due = outbox.due_events(&f.producer, &f.grant, NOW).unwrap();
    assert_eq!(
        due.events.len(),
        1,
        "the producer's own grant still sends it"
    );
}

#[test]
fn an_unbuildable_entry_backs_off_like_any_other() {
    // An entry the grant cannot build stays pending, so without the same
    // backoff a caller that polls `due_events` would be handed it again on
    // every pass: a hot loop with no terminal state (rule 4).
    let f = fixture();
    let path = temp_journal();
    let mut outbox = Outbox::open(&path).unwrap();
    let stale = outbox.enqueue(&f.grant, "proj-b", body()).unwrap();
    let narrowed = ScopeGrant::sign(
        &f.owner,
        &f.producer.public_key(),
        ("k1", "run1", "s1", "a1"),
        &["proj-a"],
        EXP,
    )
    .unwrap();

    let first = outbox.due_events(&f.producer, &narrowed, NOW).unwrap();
    assert_eq!(
        first
            .unbuildable
            .iter()
            .map(|(s, _)| *s)
            .collect::<Vec<_>>(),
        vec![stale]
    );
    let again = outbox.due_events(&f.producer, &narrowed, NOW).unwrap();
    assert!(
        again.unbuildable.is_empty() && again.events.is_empty(),
        "the attempt was charged, so the entry is not due again at the same instant"
    );
    assert_eq!(
        Outbox::open(&path).unwrap().pending(),
        1,
        "and it is still there for a grant that covers it again"
    );
}

#[test]
fn outbox_is_bounded() {
    let f = fixture();
    let path = temp_journal();
    let mut outbox = Outbox::open(&path).unwrap();
    for _ in 0..super::outbox::MAX_PENDING {
        outbox.enqueue(&f.grant, "proj-a", body()).unwrap();
    }
    assert!(matches!(
        outbox.enqueue(&f.grant, "proj-a", body()),
        Err(OutboxError::Full)
    ));
}

#[test]
fn over_long_grants_are_refused_to_bound_compromise() {
    let f = fixture();
    let long = ScopeGrant::sign(
        &f.owner,
        &f.producer.public_key(),
        ("k1", "run1", "s1", "a1"),
        &["proj-a"],
        NOW + MAX_GRANT_LIFETIME_SECS + 1,
    )
    .unwrap();
    let event = build_message(
        &f.producer,
        &long,
        "proj-a",
        0,
        body(),
        Timestamp::from(NOW),
    )
    .unwrap();
    assert_eq!(
        validate_event(&event, NOW).unwrap_err(),
        JobEventError::BadGrant
    );
}

#[test]
fn invalid_batch_never_persists_a_partial_observation() {
    let f = fixture();
    let path = temp_journal();
    let mut outbox = Outbox::open(&path).unwrap();
    let bad = Body::RunnerResult(RunnerResult {
        runner: "invalid runner".into(),
        outcome: RunnerOutcome::Failed,
        duration_ms: 2,
    });
    for batch in [
        vec![],
        vec![body(), bad],
        vec![body(); outbox::MAX_PENDING + 1],
    ] {
        assert!(outbox.enqueue_batch(&f.grant, "proj-a", batch).is_err());
        assert_eq!(outbox.pending(), 0);
        assert!(!path.exists());
    }
    assert_eq!(
        outbox
            .enqueue_batch(&f.grant, "proj-a", vec![body(), body()])
            .unwrap(),
        0
    );
    let mut reopened = Outbox::open(&path).unwrap();
    assert_eq!(reopened.pending(), 2);
    assert_eq!(reopened.enqueue(&f.grant, "proj-a", body()).unwrap(), 2);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn pending_transmission_binds_exact_receipt_and_preserves_recovery_and_grant_rotation() {
    let f = fixture();
    let path = temp_journal();
    let mut outbox = Outbox::open(&path).unwrap();
    let seq_a = outbox.enqueue(&f.grant, "proj-a", body()).unwrap();
    let seq_b = outbox.enqueue(&f.grant, "proj-b", body()).unwrap();

    // First transmission pass: simulate lost reply (drop tx_a without retiring)
    // and reopen journal from disk.
    let first = outbox
        .due_transmissions(&f.producer, &f.grant, NOW)
        .unwrap();
    assert_eq!(first.transmissions.len(), 2);
    assert!(first.unbuildable.is_empty());
    let attempt1_a_event = first.transmissions[0].event().clone();
    let attempt1_b_tx = first.transmissions.into_iter().nth(1).unwrap();
    assert_eq!(attempt1_b_tx.seq(), seq_b);
    assert_eq!(attempt1_b_tx.project(), "proj-b");
    assert_eq!(attempt1_b_tx.owner(), f.owner.public_key());

    // Build an owner ack for attempt 1 of seq_a (simulating a late/stale receipt).
    let (_, m1_a) = open_message(&f.owner, &attempt1_a_event, NOW).unwrap();
    let stale_ack_a = build_ack(
        &f.owner,
        &f.grant,
        &attempt1_a_event,
        &m1_a,
        Timestamp::from(NOW),
    )
    .unwrap();

    // A receipt for seq_a/proj-a cannot confirm seq_b/proj-b's PendingTransmission;
    // returning `(tx, NotBound)` leaves `tx` usable for its own matching receipt.
    let (attempt1_b_tx, err) = *attempt1_b_tx
        .confirm(&f.producer, &stale_ack_a, NOW)
        .unwrap_err();
    assert_eq!(err, JobEventError::NotBound);

    // Stranger-forged ack cannot confirm attempt1_b_tx either.
    let stranger = Keys::generate();
    let forged = ScopeGrant::sign(
        &stranger,
        &f.producer.public_key(),
        ("k1", "run1", "s1", "a1"),
        &["proj-b"],
        EXP,
    )
    .unwrap();
    let (_, m1_b) = open_message(&f.owner, attempt1_b_tx.event(), NOW).unwrap();
    let forged_ack_b = build_ack(
        &stranger,
        &forged,
        attempt1_b_tx.event(),
        &m1_b,
        Timestamp::from(NOW),
    )
    .unwrap();
    let (attempt1_b_tx, err) = *attempt1_b_tx
        .confirm(&f.producer, &forged_ack_b, NOW)
        .unwrap_err();
    assert_eq!(err, JobEventError::NotBound);

    // Genuine owner ack for attempt1_b_tx confirms and retires seq_b cleanly.
    let genuine_ack_b = build_ack(
        &f.owner,
        &f.grant,
        attempt1_b_tx.event(),
        &m1_b,
        Timestamp::from(NOW),
    )
    .unwrap();
    let confirmed_b = attempt1_b_tx
        .confirm(&f.producer, &genuine_ack_b, NOW)
        .unwrap();
    assert_eq!(confirmed_b.seq(), seq_b);
    assert_eq!(confirmed_b.project(), "proj-b");
    assert_eq!(confirmed_b.ack().seq, seq_b);
    assert!(outbox.retire(confirmed_b).unwrap());

    // Reopen journal after lost reply on seq_a: seq_a is still durably pending.
    let mut reopened = Outbox::open(&path).unwrap();
    assert_eq!(reopened.pending(), 1);

    // Expired grant fails the pass without losing seq_a.
    let expired_at = EXP + 1;
    assert!(matches!(
        reopened.due_transmissions(&f.producer, &f.grant, expired_at),
        Err(OutboxError::Event(JobEventError::Expired))
    ));
    assert_eq!(Outbox::open(&path).unwrap().pending(), 1);

    // Rotate to a renewed grant from the same owner and retry seq_a.
    let renewed = ScopeGrant::sign(
        &f.owner,
        &f.producer.public_key(),
        ("k1", "run1", "s1", "a1"),
        &["proj-a", "proj-b"],
        expired_at + 600,
    )
    .unwrap();
    let retry = reopened
        .due_transmissions(&f.producer, &renewed, expired_at)
        .unwrap();
    assert_eq!(retry.transmissions.len(), 1);
    let attempt2_a_tx = retry.transmissions.into_iter().next().unwrap();
    assert_eq!(attempt2_a_tx.seq(), seq_a);
    assert_ne!(attempt2_a_tx.transmission_id(), attempt1_a_event.id);

    // Old ack from attempt 1 (timestamp outside skew / expired grant) is rejected.
    let (attempt2_a_tx, err) = *attempt2_a_tx
        .confirm(&f.producer, &stale_ack_a, expired_at)
        .unwrap_err();
    assert!(
        matches!(err, JobEventError::Stale | JobEventError::Expired),
        "unexpected error: {err:?}"
    );

    // Even a fresh, live, owner-signed ack under the renewed grant that answers
    // attempt 1's event ID instead of attempt 2's cannot confirm attempt 2.
    let wrong_attempt_ack = build_ack(
        &f.owner,
        &renewed,
        &attempt1_a_event,
        &m1_a,
        Timestamp::from(expired_at),
    )
    .unwrap();
    let (attempt2_a_tx, err) = *attempt2_a_tx
        .confirm(&f.producer, &wrong_attempt_ack, expired_at)
        .unwrap_err();
    assert_eq!(err, JobEventError::NotBound);

    // Fresh ack answering attempt 2 under the renewed grant confirms and retires seq_a.
    let (_, m2_a) = open_message(&f.owner, attempt2_a_tx.event(), expired_at).unwrap();
    let fresh_ack_a = build_ack(
        &f.owner,
        &renewed,
        attempt2_a_tx.event(),
        &m2_a,
        Timestamp::from(expired_at),
    )
    .unwrap();
    let expected_id = attempt2_a_tx.transmission_id();
    let confirmed_a = attempt2_a_tx
        .confirm(&f.producer, &fresh_ack_a, expired_at)
        .unwrap();
    assert_eq!(confirmed_a.transmission_id(), expected_id);
    assert!(reopened.retire(confirmed_a).unwrap());
    assert_eq!(Outbox::open(&path).unwrap().pending(), 0);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn confirmed_retirement_rejects_independent_journal_and_reopened_handle() {
    let f = fixture();
    let path_a = temp_journal();
    let path_b = temp_journal();

    // Two independent journals enqueue identical `(project, seq = 0, body)`.
    let mut outbox_a = Outbox::open(&path_a).unwrap();
    let mut outbox_b = Outbox::open(&path_b).unwrap();
    assert_eq!(outbox_a.enqueue(&f.grant, "proj-a", body()).unwrap(), 0);
    assert_eq!(outbox_b.enqueue(&f.grant, "proj-a", body()).unwrap(), 0);

    let tx_a = outbox_a
        .due_transmissions(&f.producer, &f.grant, NOW)
        .unwrap()
        .transmissions
        .into_iter()
        .next()
        .unwrap();
    let (_, msg_a) = open_message(&f.owner, tx_a.event(), NOW).unwrap();
    let ack_a = build_ack(
        &f.owner,
        &f.grant,
        tx_a.event(),
        &msg_a,
        Timestamp::from(NOW),
    )
    .unwrap();
    let confirmed_for_b = tx_a.confirm(&f.producer, &ack_a, NOW).unwrap();

    // Journal A's valid confirmation MUST NOT retire Journal B's unacknowledged entry.
    assert!(matches!(
        outbox_b.retire(confirmed_for_b),
        Err(OutboxError::Event(JobEventError::NotBound))
    ));
    assert_eq!(
        Outbox::open(&path_b).unwrap().pending(),
        1,
        "journal B must keep its unacknowledged message"
    );

    // Receipts are bound to the issuing Outbox handle: reopening a new handle on
    // `path_a` rejects the prior handle's receipt and recovers by replaying via
    // `due_transmissions` on the reopened handle.
    let tx_a2 = outbox_a
        .due_transmissions(&f.producer, &f.grant, NOW + 10)
        .unwrap()
        .transmissions
        .into_iter()
        .next()
        .unwrap();
    let (_, msg_a2) = open_message(&f.owner, tx_a2.event(), NOW + 10).unwrap();
    let ack_a2 = build_ack(
        &f.owner,
        &f.grant,
        tx_a2.event(),
        &msg_a2,
        Timestamp::from(NOW + 10),
    )
    .unwrap();
    let confirmed_from_old_handle = tx_a2.confirm(&f.producer, &ack_a2, NOW + 10).unwrap();
    drop(outbox_a);

    let mut reopened_a = Outbox::open(&path_a).unwrap();
    assert!(matches!(
        reopened_a.retire(confirmed_from_old_handle),
        Err(OutboxError::Event(JobEventError::NotBound))
    ));
    assert_eq!(reopened_a.pending(), 1);

    let tx_reopened = reopened_a
        .due_transmissions(&f.producer, &f.grant, NOW + 30)
        .unwrap()
        .transmissions
        .into_iter()
        .next()
        .unwrap();
    let (_, msg_reopened) = open_message(&f.owner, tx_reopened.event(), NOW + 30).unwrap();
    let ack_reopened = build_ack(
        &f.owner,
        &f.grant,
        tx_reopened.event(),
        &msg_reopened,
        Timestamp::from(NOW + 30),
    )
    .unwrap();
    let confirmed_reopened = tx_reopened
        .confirm(&f.producer, &ack_reopened, NOW + 30)
        .unwrap();
    assert!(reopened_a.retire(confirmed_reopened).unwrap());
    assert_eq!(Outbox::open(&path_a).unwrap().pending(), 0);

    std::fs::remove_dir_all(path_a.parent().unwrap()).unwrap();
    std::fs::remove_dir_all(path_b.parent().unwrap()).unwrap();
}

#[test]
fn outbox_journal_json_remains_compatible_with_previous_deny_unknown_fields_schema() {
    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PreviousBinaryEntry {
        seq: u64,
        project: String,
        #[allow(dead_code)]
        body: Body,
        attempts: u32,
        #[allow(dead_code)]
        next_attempt_at: u64,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PreviousBinaryJournal {
        next_seq: u64,
        pending: Vec<PreviousBinaryEntry>,
    }

    let f = fixture();
    let path = temp_journal();
    let mut outbox = Outbox::open(&path).unwrap();
    let seq0 = outbox.enqueue(&f.grant, "proj-a", body()).unwrap();
    let seq1 = outbox.enqueue(&f.grant, "proj-a", body()).unwrap();
    assert_eq!((seq0, seq1), (0, 1));

    let due = outbox
        .due_transmissions(&f.producer, &f.grant, NOW)
        .unwrap();
    assert_eq!(due.transmissions.len(), 2);

    // Retire seq 0 so journal on disk reflects enqueue + replay + retire.
    let tx0 = due.transmissions.into_iter().next().unwrap();
    let (_, msg0) = open_message(&f.owner, tx0.event(), NOW).unwrap();
    let ack0 = build_ack(&f.owner, &f.grant, tx0.event(), &msg0, Timestamp::from(NOW)).unwrap();
    let confirmed0 = tx0.confirm(&f.producer, &ack0, NOW).unwrap();
    assert!(outbox.retire(confirmed0).unwrap());

    // The previous binary's strict `#[serde(deny_unknown_fields)]` reader must
    // still deserialize the populated journal file without error.
    let bytes = std::fs::read(&path).unwrap();
    let prev: PreviousBinaryJournal =
        serde_json::from_slice(&bytes).expect("journal JSON must remain rollback-compatible");
    assert_eq!(prev.next_seq, 2);
    assert_eq!(prev.pending.len(), 1);
    assert_eq!(prev.pending[0].seq, 1);
    assert_eq!(prev.pending[0].project, "proj-a");
    assert_eq!(prev.pending[0].attempts, 1);

    // No sidecar files are created: removing only the journal file leaves the directory empty.
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_dir(path.parent().unwrap()).unwrap();
}

#[test]
fn path_reuse_and_atomic_replace_reject_prior_handle_receipt() {
    let f = fixture();
    let path_a = temp_journal();
    let path_b = temp_journal();

    // Journal A enqueues and confirms seq 0 at `path_a`.
    let mut outbox_a = Outbox::open(&path_a).unwrap();
    assert_eq!(outbox_a.enqueue(&f.grant, "proj-a", body()).unwrap(), 0);
    let tx_a = outbox_a
        .due_transmissions(&f.producer, &f.grant, NOW)
        .unwrap()
        .transmissions
        .into_iter()
        .next()
        .unwrap();
    let (_, msg_a) = open_message(&f.owner, tx_a.event(), NOW).unwrap();
    let ack_a = build_ack(
        &f.owner,
        &f.grant,
        tx_a.event(),
        &msg_a,
        Timestamp::from(NOW),
    )
    .unwrap();
    let confirmed_a_reuse = tx_a.confirm(&f.producer, &ack_a, NOW).unwrap();

    let tx_a2 = outbox_a
        .due_transmissions(&f.producer, &f.grant, NOW + 10)
        .unwrap()
        .transmissions
        .into_iter()
        .next()
        .unwrap();
    let (_, msg_a2) = open_message(&f.owner, tx_a2.event(), NOW + 10).unwrap();
    let ack_a2 = build_ack(
        &f.owner,
        &f.grant,
        tx_a2.event(),
        &msg_a2,
        Timestamp::from(NOW + 10),
    )
    .unwrap();
    let confirmed_a_replace = tx_a2.confirm(&f.producer, &ack_a2, NOW + 10).unwrap();
    drop(outbox_a);

    // Case 1: Delete and recreate fresh journal at the same path with identical entry.
    std::fs::remove_file(&path_a).unwrap();
    let mut reused = Outbox::open(&path_a).unwrap();
    assert_eq!(reused.enqueue(&f.grant, "proj-a", body()).unwrap(), 0);
    assert!(matches!(
        reused.retire(confirmed_a_reuse),
        Err(OutboxError::Event(JobEventError::NotBound))
    ));
    assert_eq!(reused.pending(), 1);
    drop(reused);

    // Case 2: Atomically replace `path_a` with byte-identical journal B.
    let mut outbox_b = Outbox::open(&path_b).unwrap();
    assert_eq!(outbox_b.enqueue(&f.grant, "proj-a", body()).unwrap(), 0);
    let _ = outbox_b
        .due_transmissions(&f.producer, &f.grant, NOW)
        .unwrap();
    drop(outbox_b);
    std::fs::rename(&path_b, &path_a).unwrap();

    let mut replaced = Outbox::open(&path_a).unwrap();
    assert!(matches!(
        replaced.retire(confirmed_a_replace),
        Err(OutboxError::Event(JobEventError::NotBound))
    ));
    assert_eq!(replaced.pending(), 1);

    std::fs::remove_dir_all(path_a.parent().unwrap()).unwrap();
    std::fs::remove_dir_all(path_b.parent().unwrap()).unwrap();
}

#[cfg(unix)]
#[test]
fn symlink_alias_preserves_symlink_across_atomic_writes() {
    use std::os::unix::fs::symlink;

    let f = fixture();
    let real_path = temp_journal();
    let alias_path = real_path.parent().unwrap().join("outbox-alias.json");
    symlink(&real_path, &alias_path).unwrap();

    let mut outbox = Outbox::open(&alias_path).unwrap();
    assert_eq!(outbox.enqueue(&f.grant, "proj-a", body()).unwrap(), 0);
    let tx = outbox
        .due_transmissions(&f.producer, &f.grant, NOW)
        .unwrap()
        .transmissions
        .into_iter()
        .next()
        .unwrap();
    let (_, msg) = open_message(&f.owner, tx.event(), NOW).unwrap();
    let ack = build_ack(&f.owner, &f.grant, tx.event(), &msg, Timestamp::from(NOW)).unwrap();
    let confirmed = tx.confirm(&f.producer, &ack, NOW).unwrap();
    assert!(outbox.retire(confirmed).unwrap());
    assert_eq!(Outbox::open(&real_path).unwrap().pending(), 0);
    assert!(
        std::fs::symlink_metadata(&alias_path)
            .unwrap()
            .file_type()
            .is_symlink(),
        "journal writes must preserve the symlink alias"
    );

    std::fs::remove_file(&alias_path).unwrap();
    std::fs::remove_file(&real_path).unwrap();
    std::fs::remove_dir(real_path.parent().unwrap()).unwrap();
}
