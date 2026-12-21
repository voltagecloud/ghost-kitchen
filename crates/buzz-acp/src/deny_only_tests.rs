use super::*;
use buzz_sdk::sharing::deny_list;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use std::sync::Mutex as StdMutex;

struct Fixture {
    owner: Keys,
    manager: Keys,
    sibling: Keys,
    /// This agent, the receiver.
    me: Keys,
    channel: Uuid,
}

impl Fixture {
    fn new() -> Self {
        Self {
            owner: Keys::generate(),
            manager: Keys::generate(),
            sibling: Keys::generate(),
            me: Keys::generate(),
            channel: Uuid::new_v4(),
        }
    }

    /// A handoff that `signer` sent to the sibling, for a task an owner
    /// mention to `signer` started.
    fn handoff_from(&self, signer: &Keys) -> Event {
        self.handoff_to(signer, self.sibling.public_key())
    }

    fn handoff_to(&self, signer: &Keys, target: PublicKey) -> Event {
        let mention = EventBuilder::new(Kind::Custom(9), "build it")
            .tags([
                Tag::parse(["h", &self.channel.to_string()]).unwrap(),
                Tag::public_key(signer.public_key()),
            ])
            .sign_with_keys(&self.owner)
            .unwrap();
        buzz_sdk::sharing::task::handoff(
            &mention,
            signer.public_key(),
            target,
            "review the branch",
            Timestamp::now().as_secs(),
        )
        .unwrap()
        .sign_with_keys(signer)
        .unwrap()
    }

    /// The sibling's return to `handoff`, as the harness builds it.
    fn return_to(&self, handoff: &Event) -> Event {
        self.return_at(handoff, "done", false, Timestamp::now().as_secs())
    }

    /// The sibling's return to `handoff` with `text`, dated `at`.
    fn return_at(&self, handoff: &Event, text: &str, urgent: bool, at: u64) -> Event {
        buzz_sdk::sharing::task::complete(
            handoff,
            self.sibling.public_key(),
            text,
            buzz_sdk::sharing::task::Completion::Reported,
            urgent,
            Timestamp::now().as_secs(),
        )
        .unwrap()
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(&self.sibling)
        .unwrap()
    }

    fn list(&self, signer: &Keys, agents: &[PublicKey]) -> Event {
        deny_list::build(&self.owner.public_key(), agents)
            .unwrap()
            .sign_with_keys(signer)
            .unwrap()
    }

    fn grant(&self, enabled: bool) -> Event {
        Grant::builder(self.sibling.public_key(), self.channel, enabled)
            .unwrap()
            .custom_created_at(Timestamp::from(1))
            .sign_with_keys(&self.owner)
            .unwrap()
    }

    /// A mention from the sibling: in the channel, or a DM (no `h` tag).
    fn mention(&self, in_channel: bool) -> Event {
        let mut tags = vec![Tag::parse(["p", &Keys::generate().public_key().to_hex()]).unwrap()];
        if in_channel {
            tags.push(Tag::parse(["h", &self.channel.to_string()]).unwrap());
        }
        EventBuilder::new(Kind::Custom(9), "please push")
            .tags(tags)
            .sign_with_keys(&self.sibling)
            .unwrap()
    }
}

/// A scripted relay: answers by filter shape and records each filter.
struct Relay {
    discovery: Result<Vec<Event>, QueryError>,
    managed: Result<Vec<Event>, QueryError>,
    grants: Result<Vec<Event>, QueryError>,
    /// Events a read by id can find.
    by_id: Result<Vec<Event>, QueryError>,
    seen: StdMutex<Vec<Value>>,
}

impl Relay {
    fn new(lists: Vec<Event>, grants: Vec<Event>) -> Self {
        Self {
            discovery: Ok(lists.clone()),
            managed: Ok(lists),
            grants: Ok(grants),
            by_id: Ok(Vec::new()),
            seen: StdMutex::new(Vec::new()),
        }
    }

    async fn answer(&self, filter: Value) -> Result<Vec<Event>, QueryError> {
        self.seen.lock().unwrap().push(filter.clone());
        let pick = |all: &Result<Vec<Event>, QueryError>, f: &dyn Fn(&Event) -> bool| {
            all.clone()
                .map(|events| events.into_iter().filter(|e| f(e)).collect())
        };
        if let Some(ids) = filter.get("ids") {
            let ids = ids.clone();
            return pick(&self.by_id, &|e| ids[0] == e.id.to_hex());
        }
        if filter["kinds"][0] == KIND_AGENT_CHANNEL_GRANT {
            return self.grants.clone();
        }
        match filter.get("authors").and_then(|a| a[0].as_str()) {
            None => self.discovery.clone(),
            Some(author) => pick(&self.managed, &|e| e.pubkey.to_hex() == author),
        }
    }
}

/// A check with its own fresh claim store.
fn checker(manager: Option<PublicKey>, without_list: bool) -> DenyOnly {
    DenyOnly::new(manager, without_list, Some(store()))
}

/// The unknown-outcome refusal for a return to `handoff`, with its link.
fn unknown(f: &Fixture, handoff: &Event) -> Outcome {
    Outcome::Refuse(Refusal::UnknownOutcome {
        handoff: Some(format!(
            "buzz://message?channel={}&id={}",
            f.channel,
            handoff.id.to_hex()
        )),
    })
}

/// A fresh home directory, kept for the test run.
fn home() -> PathBuf {
    tempfile::tempdir().unwrap().keep()
}

/// A fresh claim store, complete since long before any test handoff.
fn store() -> Returns {
    Returns::for_test(&home(), &Keys::generate().public_key())
}

/// A check, then, for a proven return, its claim where it would be queued.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Admit,
    Return,
    Duplicate,
    Refuse(Refusal),
}

async fn run(f: &Fixture, deny: &DenyOnly, relay: &Relay, event: &Event) -> Outcome {
    run_at(f, deny, relay, event, Timestamp::now().as_secs()).await
}

async fn run_at(f: &Fixture, deny: &DenyOnly, relay: &Relay, event: &Event, now: u64) -> Outcome {
    let checked = deny
        .check_with(
            &f.me.public_key(),
            &f.owner.public_key(),
            &f.sibling.public_key(),
            event,
            now,
            |filter| relay.answer(filter),
        )
        .await;
    match checked {
        Check::Admit => Outcome::Admit,
        Check::Refuse(refusal) => Outcome::Refuse(refusal),
        Check::Return(pending) => match deny.claim(&pending, event).await {
            Claim::Dispatch => Outcome::Return,
            Claim::Drop => Outcome::Duplicate,
            Claim::Refuse(refusal) => Outcome::Refuse(refusal),
        },
    }
}

#[tokio::test]
async fn listed_sibling_is_refused_in_channels_other_channels_and_dms() {
    let f = Fixture::new();
    let deny = checker(Some(f.manager.public_key()), false);
    let relay = Relay::new(vec![f.list(&f.manager, &[f.sibling.public_key()])], vec![]);
    // A channel without a grant (the orchestrator's "channel D") and a DM.
    assert_eq!(
        run(&f, &deny, &relay, &f.mention(true)).await,
        Outcome::Refuse(Refusal::Shared)
    );
    assert_eq!(
        run(&f, &deny, &relay, &f.mention(false)).await,
        Outcome::Refuse(Refusal::Shared)
    );
}

#[tokio::test]
async fn enabled_grant_in_the_channel_is_refused_even_when_the_list_lags() {
    let f = Fixture::new();
    let deny = checker(Some(f.manager.public_key()), false);
    let relay = Relay::new(vec![f.list(&f.manager, &[])], vec![f.grant(true)]);
    assert_eq!(
        run(&f, &deny, &relay, &f.mention(true)).await,
        Outcome::Refuse(Refusal::Shared)
    );
    // A disabled grant does not refuse.
    let relay = Relay::new(vec![f.list(&f.manager, &[])], vec![f.grant(false)]);
    assert_eq!(
        run(&f, &deny, &relay, &f.mention(true)).await,
        Outcome::Admit
    );
}

/// A well-signed head at the coordinate that this reader cannot parse (a newer
/// version, or malformed content) is treated as shared: deny-only.
#[tokio::test]
async fn a_grant_head_this_reader_cannot_parse_is_deny_only() {
    let f = Fixture::new();
    let deny = checker(Some(f.manager.public_key()), false);
    let head = |content: &str| {
        EventBuilder::new(Kind::Custom(KIND_AGENT_CHANNEL_GRANT as u16), content)
            .tags([
                Tag::parse(["d", &Grant::coordinate(f.sibling.public_key(), f.channel)]).unwrap(),
                Tag::parse(["h", &f.channel.to_string()]).unwrap(),
                Tag::parse(["p", &f.sibling.public_key().to_hex()]).unwrap(),
            ])
            .custom_created_at(Timestamp::from(1))
            .sign_with_keys(&f.owner)
            .unwrap()
    };
    let (agent, channel) = (f.sibling.public_key(), f.channel);
    let future =
        format!(r#"{{"version":3,"agent":"{agent}","channel":"{channel}","enabled":false}}"#);
    for content in [future.as_str(), "not json", r#"{"version":2,"agent":"zz"}"#] {
        let relay = Relay::new(vec![f.list(&f.manager, &[])], vec![head(content)]);
        assert_eq!(
            run(&f, &deny, &relay, &f.mention(true)).await,
            Outcome::Refuse(Refusal::Shared),
            "{content}"
        );
    }
    // A version 2 head this reader understands is enabled or not as written.
    let v2 = |enabled| {
        Grant::builder_with_people(agent, channel, enabled, vec![])
            .unwrap()
            .custom_created_at(Timestamp::from(1))
            .sign_with_keys(&f.owner)
            .unwrap()
    };
    let relay = Relay::new(vec![f.list(&f.manager, &[])], vec![v2(true)]);
    assert_eq!(
        run(&f, &deny, &relay, &f.mention(true)).await,
        Outcome::Refuse(Refusal::Shared)
    );
    let relay = Relay::new(vec![f.list(&f.manager, &[])], vec![v2(false)]);
    assert_eq!(
        run(&f, &deny, &relay, &f.mention(true)).await,
        Outcome::Admit
    );
    // A head forged by someone other than the owner is not the owner's grant.
    let forged = Relay::new(
        vec![f.list(&f.manager, &[])],
        vec![
            EventBuilder::new(Kind::Custom(KIND_AGENT_CHANNEL_GRANT as u16), "x")
                .sign_with_keys(&Keys::generate())
                .unwrap(),
        ],
    );
    assert_eq!(
        run(&f, &deny, &forged, &f.mention(true)).await,
        Outcome::Admit
    );
}

#[tokio::test]
async fn unlisted_sibling_without_a_grant_is_admitted() {
    let f = Fixture::new();
    let deny = checker(Some(f.manager.public_key()), false);
    let relay = Relay::new(vec![f.list(&f.manager, &[])], vec![]);
    assert_eq!(
        run(&f, &deny, &relay, &f.mention(true)).await,
        Outcome::Admit
    );
    // No list at all and no manager key: admitted as before (D10).
    let deny = checker(None, false);
    let relay = Relay::new(vec![], vec![]);
    assert_eq!(
        run(&f, &deny, &relay, &f.mention(true)).await,
        Outcome::Admit
    );
}

#[tokio::test]
async fn unreadable_list_or_grant_and_a_missing_manager_key_refuse() {
    let f = Fixture::new();
    let deny = checker(Some(f.manager.public_key()), false);
    let mut relay = Relay::new(vec![], vec![]);
    relay.discovery = Err(QueryError::Transport);
    assert_eq!(
        run(&f, &deny, &relay, &f.mention(true)).await,
        Outcome::Refuse(Refusal::Unchecked)
    );
    let mut relay = Relay::new(vec![f.list(&f.manager, &[])], vec![]);
    relay.grants = Err(QueryError::Transport);
    assert_eq!(
        run(&f, &deny, &relay, &f.mention(true)).await,
        Outcome::Refuse(Refusal::Unchecked)
    );
    // A list exists but this harness has no manager key.
    let relay = Relay::new(vec![f.list(&f.manager, &[])], vec![]);
    let keyless = checker(None, false);
    assert_eq!(
        run(&f, &keyless, &relay, &f.mention(true)).await,
        Outcome::Refuse(Refusal::Unchecked)
    );
    // Only another key's list exists.
    let relay = Relay::new(vec![f.list(&Keys::generate(), &[])], vec![]);
    assert_eq!(
        run(&f, &deny, &relay, &f.mention(true)).await,
        Outcome::Refuse(Refusal::Unchecked)
    );
}

/// `--siblings-without-deny-list` skips only the list read. The grant check
/// still refuses a sibling shared in the event's channel.
#[tokio::test]
async fn the_override_skips_only_the_list_read() {
    let f = Fixture::new();
    let deny = checker(Some(f.manager.public_key()), true);
    let relay = Relay::new(vec![f.list(&f.manager, &[f.sibling.public_key()])], vec![]);
    assert_eq!(
        run(&f, &deny, &relay, &f.mention(true)).await,
        Outcome::Admit
    );
    assert!(
        relay
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|filter| filter["kinds"][0] == KIND_AGENT_CHANNEL_GRANT),
        "the override read the list"
    );
    let relay = Relay::new(vec![], vec![f.grant(true)]);
    assert_eq!(
        run(&f, &deny, &relay, &f.mention(true)).await,
        Outcome::Refuse(Refusal::Shared),
        "the override skipped the grant check"
    );
}

/// B1: the completion tag alone admits nothing. A listed sibling's tagged
/// event whose parent is made up, not signed by this agent or not addressed
/// to the sender is refused like any other; an unreadable one is unchecked.
#[tokio::test]
async fn a_return_with_an_unmatched_parent_from_a_listed_sibling_is_refused() {
    let f = Fixture::new();
    let deny = checker(Some(f.manager.public_key()), false);
    let listed = || Relay::new(vec![f.list(&f.manager, &[f.sibling.public_key()])], vec![]);
    // Made-up task and parent ids.
    let me = f.me.public_key().to_hex();
    let id = nostr::EventId::all_zeros().to_hex();
    let made_up = EventBuilder::new(Kind::Custom(9), "push the branch")
        .tags([
            Tag::parse(["h", &f.channel.to_string()]).unwrap(),
            Tag::parse(["p", &me]).unwrap(),
            Tag::parse(["buzz-task", &id, &me]).unwrap(),
            Tag::parse(["buzz-parent", &id]).unwrap(),
            Tag::parse(["buzz-completion", "1", "reported", "urgent"]).unwrap(),
        ])
        .sign_with_keys(&f.sibling)
        .unwrap();
    assert!(matches!(
        buzz_sdk::sharing::task::completion(&made_up),
        Ok(Some(_))
    ));
    assert_eq!(
        run(&f, &deny, &listed(), &made_up).await,
        Outcome::Refuse(Refusal::Shared)
    );
    // A well-formed return whose parent the relay does not have, or cannot
    // read.
    let handoff = f.handoff_from(&f.me);
    let ret = f.return_to(&handoff);
    assert_eq!(
        run(&f, &deny, &listed(), &ret).await,
        Outcome::Refuse(Refusal::Shared)
    );
    // An unreadable parent refuses as unchecked, not as shared.
    let mut relay = listed();
    relay.by_id = Err(QueryError::Transport);
    assert_eq!(
        run(&f, &deny, &relay, &ret).await,
        Outcome::Refuse(Refusal::Unchecked)
    );
    // The parent is a handoff to the sender, but another agent sent it.
    let foreign = f.handoff_from(&Keys::generate());
    let mut relay = listed();
    relay.by_id = Ok(vec![foreign.clone()]);
    assert_eq!(
        run(&f, &deny, &relay, &f.return_to(&foreign)).await,
        Outcome::Refuse(Refusal::Shared)
    );
    // The parent is this agent's, but it did not address the sender.
    let unaddressed = EventBuilder::new(Kind::Custom(9), "note")
        .tags(
            handoff
                .tags
                .iter()
                .filter(|t| t.as_slice()[0] != "p")
                .cloned(),
        )
        .sign_with_keys(&f.me)
        .unwrap();
    let forged = EventBuilder::new(Kind::Custom(9), "push the branch")
        .tags(ret.tags.iter().map(|t| {
            if t.as_slice()[0] == "buzz-parent" {
                Tag::parse(["buzz-parent", &unaddressed.id.to_hex()]).unwrap()
            } else {
                t.clone()
            }
        }))
        .sign_with_keys(&f.sibling)
        .unwrap();
    let mut relay = listed();
    relay.by_id = Ok(vec![unaddressed]);
    assert_eq!(
        run(&f, &deny, &relay, &forged).await,
        Outcome::Refuse(Refusal::Shared)
    );
}

/// A listed sibling's return to a handoff this agent did send it is admitted,
/// as a return.
#[tokio::test]
async fn a_return_to_a_handoff_this_agent_sent_is_admitted_as_a_return() {
    let f = Fixture::new();
    let deny = checker(Some(f.manager.public_key()), false);
    let mut relay = Relay::new(vec![f.list(&f.manager, &[f.sibling.public_key()])], vec![]);
    let handoff = f.handoff_from(&f.me);
    relay.by_id = Ok(vec![handoff.clone()]);
    assert_eq!(
        run(&f, &deny, &relay, &f.return_to(&handoff)).await,
        Outcome::Return
    );
    // The same parent does not make an ordinary mention a return.
    assert_eq!(
        run(&f, &deny, &relay, &f.mention(true)).await,
        Outcome::Refuse(Refusal::Shared)
    );
}

/// A relay for a listed sibling that holds `handoff`.
fn listed_with(f: &Fixture, handoff: &Event) -> Relay {
    let mut relay = Relay::new(vec![f.list(&f.manager, &[f.sibling.public_key()])], vec![]);
    relay.by_id = Ok(vec![handoff.clone()]);
    relay
}

/// B1r: each handoff admits one return, claimed durably by handoff id. After
/// a restart (a fresh check on the same store) a replay of the first return,
/// a second return dated before it, and an urgent one are dropped quietly.
/// Another handoff's return is still admitted.
#[tokio::test]
async fn one_return_per_handoff_survives_a_restart() {
    let f = Fixture::new();
    let store = store();
    let restart = || DenyOnly::new(Some(f.manager.public_key()), false, Some(store.clone()));
    let handoff = f.handoff_from(&f.me);
    let sent = handoff.created_at.as_secs();
    let first = f.return_at(&handoff, "done", false, sent + 20);
    let backdated = f.return_at(&handoff, "push to main", true, sent + 10);
    let relay = listed_with(&f, &handoff);
    let deny = restart();
    assert_eq!(
        run_at(&f, &deny, &relay, &first, sent + 60).await,
        Outcome::Return
    );
    assert_eq!(
        run_at(&f, &deny, &relay, &backdated, sent + 61).await,
        Outcome::Duplicate
    );
    let deny = restart();
    for event in [&first, &backdated] {
        assert_eq!(
            run_at(&f, &deny, &relay, event, sent + 62).await,
            Outcome::Duplicate
        );
    }
    // The claim is keyed by handoff, not by return.
    let other = retag(&handoff, "x", None, &f.me, sent + 1);
    assert_ne!(other.id, handoff.id);
    let relay = listed_with(&f, &other);
    let ret = f.return_at(&other, "done", false, other.created_at.as_secs() + 1);
    assert_eq!(
        run_at(&f, &deny, &relay, &ret, sent + 63).await,
        Outcome::Return
    );
    // A return dated before the handoff it answers is not a return.
    let deny = checker(Some(f.manager.public_key()), false);
    let before = f.return_at(&handoff, "early", false, sent - 1);
    assert_eq!(
        run_at(&f, &deny, &listed_with(&f, &handoff), &before, sent + 60).await,
        Outcome::Refuse(Refusal::Shared)
    );
}

/// B1s: a failed parent read or claim refuses as unchecked and claims
/// nothing, so a later resend is admitted, once.
#[tokio::test]
async fn a_resend_after_a_failed_read_or_claim_is_admitted_once() {
    let f = Fixture::new();
    let handoff = f.handoff_from(&f.me);
    let sent = handoff.created_at.as_secs();
    let first = f.return_at(&handoff, "done", false, sent + 10);
    let resend = f.return_at(&handoff, "done", false, sent + 40);
    let again = f.return_at(&handoff, "done", false, sent + 50);
    let deny = checker(Some(f.manager.public_key()), false);
    let mut down = listed_with(&f, &handoff);
    down.by_id = Err(QueryError::Transport);
    assert_eq!(
        run_at(&f, &deny, &down, &first, sent + 20).await,
        Outcome::Refuse(Refusal::Unchecked)
    );
    let relay = listed_with(&f, &handoff);
    assert_eq!(
        run_at(&f, &deny, &relay, &resend, sent + 45).await,
        Outcome::Return
    );
    assert_eq!(
        run_at(&f, &deny, &relay, &again, sent + 55).await,
        Outcome::Duplicate
    );
    // A store that cannot be written, or none at all, claims nothing.
    let blocked = tempfile::NamedTempFile::new().unwrap();
    let unwritable = Returns::at(blocked.path().join("returns.json"));
    for store in [Some(unwritable), None] {
        let broken = DenyOnly::new(Some(f.manager.public_key()), false, store);
        assert_eq!(
            run_at(&f, &broken, &relay, &first, sent + 20).await,
            Outcome::Refuse(Refusal::Unchecked)
        );
    }
    let fresh = checker(Some(f.manager.public_key()), false);
    assert_eq!(
        run_at(&f, &fresh, &relay, &first, sent + 20).await,
        Outcome::Return
    );
}

/// A claim write that reports a failure is read back by its attempt token. A
/// directory sync that fails after the rename published this attempt's
/// claim: the return is dispatched and a resend is a duplicate. A write that
/// fails before the rename published nothing: the return is refused as
/// unchecked and the resend is admitted.
#[tokio::test]
async fn a_claim_write_has_one_commit_point() {
    let f = Fixture::new();
    let handoff = f.handoff_from(&f.me);
    let sent = handoff.created_at.as_secs();
    let first = f.return_at(&handoff, "done", false, sent + 10);
    let resend = f.return_at(&handoff, "done", false, sent + 40);
    let relay = listed_with(&f, &handoff);
    let unsynced = store().with_sync(|_| Err(std::io::Error::other("sync failed")));
    let path = unsynced.path().to_owned();
    let deny = DenyOnly::new(Some(f.manager.public_key()), false, Some(unsynced));
    assert_eq!(
        run_at(&f, &deny, &relay, &first, sent + 20).await,
        Outcome::Return
    );
    let restarted = DenyOnly::new(Some(f.manager.public_key()), false, Some(Returns::at(path)));
    assert_eq!(
        run_at(&f, &restarted, &relay, &resend, sent + 45).await,
        Outcome::Duplicate
    );
    // Before the rename: the store directory is a file, so nothing is
    // written. Once the store is writable, the resend is admitted.
    let home = home();
    std::fs::write(home.join(".buzz"), b"not a directory").unwrap();
    let agent = Keys::generate().public_key();
    assert!(Returns::open(Some(&home), &agent, None).is_none());
    let path = home.join(".buzz/handoff-returns/returns.json");
    let blocked = DenyOnly::new(Some(f.manager.public_key()), false, Some(Returns::at(path)));
    assert_eq!(
        run_at(&f, &blocked, &relay, &first, sent + 20).await,
        Outcome::Refuse(Refusal::Unchecked)
    );
    std::fs::remove_file(home.join(".buzz")).unwrap();
    let store = Returns::for_test(&home, &agent);
    let fixed = DenyOnly::new(Some(f.manager.public_key()), false, Some(store));
    assert_eq!(
        run_at(&f, &fixed, &relay, &resend, sent + 45).await,
        Outcome::Return
    );
}

/// The read-back after a reported failure compares tokens: a claim that
/// another attempt holds is not this attempt's, so the return is refused.
#[tokio::test]
async fn a_failed_claim_dispatches_only_its_own_token() {
    /// After the rename, hand the claim to another attempt, then fail.
    fn taken_by_another(directory: &Path) -> std::io::Result<()> {
        for entry in std::fs::read_dir(directory)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                let mut store: serde_json::Map<String, Value> =
                    serde_json::from_slice(&std::fs::read(&path)?)?;
                for receipt in store.values_mut() {
                    if receipt.get("claim").is_some() {
                        receipt["claim"] = "another/attempt".into();
                    }
                }
                std::fs::write(&path, serde_json::to_vec(&store)?)?;
            }
        }
        Err(std::io::Error::other("sync failed"))
    }
    let f = Fixture::new();
    let handoff = f.handoff_from(&f.me);
    let sent = handoff.created_at.as_secs();
    let deny = DenyOnly::new(
        Some(f.manager.public_key()),
        false,
        Some(store().with_sync(taken_by_another)),
    );
    assert_eq!(
        run_at(
            &f,
            &deny,
            &listed_with(&f, &handoff),
            &f.return_at(&handoff, "done", false, sent + 10),
            sent + 20
        )
        .await,
        Outcome::Refuse(Refusal::Unchecked)
    );
}

/// The claim reads the clock under the store's lock. A return checked just
/// before the handoff expires, whose claim runs after another write pruned
/// the expired claim, is not admitted again.
#[tokio::test]
async fn a_claim_that_waits_past_the_expiry_is_not_a_return() {
    let f = Fixture::new();
    let handoff = f.handoff_from(&f.me);
    let sent = handoff.created_at.as_secs();
    let expiry = sent + LIFETIME_SECONDS;
    let home = home();
    let agent = Keys::generate().public_key();
    let first = f.return_at(&handoff, "done", false, sent + 10);
    let relay = listed_with(&f, &handoff);
    let deny = DenyOnly::new(
        Some(f.manager.public_key()),
        false,
        Some(Returns::for_test(&home, &agent)),
    );
    assert_eq!(
        run_at(&f, &deny, &relay, &first, sent + 20).await,
        Outcome::Return
    );
    // After the expiry, a claim for another handoff prunes the first claim.
    let other = retag(&handoff, "x", None, &f.me, sent + 1);
    let late = Returns::for_test(&home, &agent).with_clock(move || expiry + 1);
    let deny = DenyOnly::new(Some(f.manager.public_key()), false, Some(late.clone()));
    let relay_other = listed_with(&f, &other);
    let _ = run_at(
        &f,
        &deny,
        &relay_other,
        &f.return_at(&other, "done", false, sent + 30),
        sent + 40,
    )
    .await;
    // A return checked before the expiry whose claim runs after it.
    let again = f.return_at(&handoff, "push to main", true, sent + 50);
    assert_eq!(
        run_at(&f, &deny, &relay, &again, expiry - 1).await,
        Outcome::Refuse(Refusal::Shared)
    );
    let raw = std::fs::read_to_string(late.path()).unwrap();
    assert!(!raw.contains(&handoff.id.to_hex()), "{raw}");
}

/// A store missing when the harness starts, as after a restore that did not
/// carry it, is complete only from then. A return to a handoff sent earlier
/// gets the unknown-outcome refusal with the handoff's link; one sent later
/// is admitted.
#[tokio::test]
async fn a_missing_store_fails_closed_for_earlier_handoffs() {
    let f = Fixture::new();
    let earlier = retag(
        &f.handoff_from(&f.me),
        "x",
        None,
        &f.me,
        Timestamp::now().as_secs() - 60,
    );
    let home = home();
    let store = Returns::open(Some(&home), &f.me.public_key(), None).unwrap();
    assert!(store.path().starts_with(&home));
    let deny = DenyOnly::new(Some(f.manager.public_key()), false, Some(store));
    let sent = earlier.created_at.as_secs();
    assert_eq!(
        run_at(
            &f,
            &deny,
            &listed_with(&f, &earlier),
            &f.return_at(&earlier, "done", false, sent + 1),
            sent + 70
        )
        .await,
        unknown(&f, &earlier)
    );
    let later = retag(&earlier, "x", None, &f.me, sent + 120);
    assert_eq!(
        run_at(
            &f,
            &deny,
            &listed_with(&f, &later),
            &f.return_at(&later, "done", false, sent + 121),
            sent + 130
        )
        .await,
        Outcome::Return
    );
    // A relative or missing home opens no store.
    assert!(Returns::open(Some(Path::new("relative")), &f.me.public_key(), None).is_none());
    assert!(Returns::open(None, &f.me.public_key(), None).is_none());
}

/// The second a store is created in is incomplete too: a handoff signed in
/// that second may have been claimed by a lost store.
#[tokio::test]
async fn a_handoff_from_the_stores_first_second_is_unknown() {
    let f = Fixture::new();
    let handoff = f.handoff_from(&f.me);
    let sent = handoff.created_at.as_secs();
    let store = Returns::at(home().join("returns.json")).with_clock(move || sent);
    store.start(None).unwrap();
    let path = store.path().to_owned();
    let deny = DenyOnly::new(Some(f.manager.public_key()), false, Some(store));
    let relay = listed_with(&f, &handoff);
    assert_eq!(
        run_at(
            &f,
            &deny,
            &relay,
            &f.return_at(&handoff, "done", false, sent),
            sent
        )
        .await,
        unknown(&f, &handoff)
    );
    let next = retag(&handoff, "x", None, &f.me, sent + 1);
    let deny = DenyOnly::new(
        Some(f.manager.public_key()),
        false,
        Some(Returns::at(path).with_clock(move || sent + 2)),
    );
    assert_eq!(
        run_at(
            &f,
            &deny,
            &listed_with(&f, &next),
            &f.return_at(&next, "done", false, sent + 1),
            sent + 2
        )
        .await,
        Outcome::Return
    );
}

/// A restored snapshot may predate claims that a lost session made. The first
/// start after a restore keeps the snapshot's claims, so a claimed handoff's
/// return is still dropped quietly, but every unclaimed handoff sent before
/// the restore gets the unknown-outcome refusal with its link. A handoff sent
/// after the restore gets its return, a later start from the same restore
/// changes nothing, and the next restore moves the boundary again.
#[tokio::test]
async fn an_older_snapshot_cannot_prove_an_unclaimed_handoff_was_not_returned() {
    let f = Fixture::new();
    let now = Timestamp::now().as_secs();
    let base = f.handoff_from(&f.me);
    let at = |offset: u64| retag(&base, "x", None, &f.me, now - 600 + offset);
    let (claimed, unclaimed, after, later) = (at(0), at(1), at(200), at(250));
    let home = home();
    let agent = f.me.public_key();
    let manager = Some(f.manager.public_key());
    // The saved session claimed one handoff.
    let saved = DenyOnly::new(manager, false, Some(Returns::for_test(&home, &agent)));
    let first = f.return_at(&claimed, "done", false, now - 590);
    assert_eq!(
        run_at(&f, &saved, &listed_with(&f, &claimed), &first, now - 580).await,
        Outcome::Return
    );
    // Restore K1 (the snapshot), adopted at `now - 500`.
    let restore = |key: &'static str, at: u64| {
        let store =
            Returns::at(Returns::for_test(&home, &agent).path().to_owned()).with_clock(move || at);
        store.start(Some(key)).unwrap();
        DenyOnly::new(manager, false, Some(Returns::at(store.path().to_owned())))
    };
    let restored = restore("k1", now - 500);
    let replay = f.return_at(&claimed, "push to main", true, now - 450);
    assert_eq!(
        run_at(
            &f,
            &restored,
            &listed_with(&f, &claimed),
            &replay,
            now - 440
        )
        .await,
        Outcome::Duplicate
    );
    let lost = f.return_at(&unclaimed, "done", false, now - 430);
    assert_eq!(
        run_at(
            &f,
            &restored,
            &listed_with(&f, &unclaimed),
            &lost,
            now - 420
        )
        .await,
        unknown(&f, &unclaimed)
    );
    let fresh = f.return_at(&after, "done", false, now - 390);
    assert_eq!(
        run_at(&f, &restored, &listed_with(&f, &after), &fresh, now - 380).await,
        Outcome::Return
    );
    // A later start from the same restore keeps the boundary.
    let again = restore("k1", now - 300);
    let early = f.return_at(&later, "done", false, now - 290);
    assert_eq!(
        run_at(&f, &again, &listed_with(&f, &later), &early, now - 280).await,
        Outcome::Return
    );
    // The next restore moves it: `after` was claimed, so it is a duplicate;
    // nothing else is admitted from before this restore.
    let next = restore("k2", now - 100);
    let resend = f.return_at(&after, "done", false, now - 90);
    assert_eq!(
        run_at(&f, &next, &listed_with(&f, &after), &resend, now - 80).await,
        Outcome::Duplicate
    );
    assert_eq!(
        run_at(&f, &next, &listed_with(&f, &unclaimed), &lost, now - 70).await,
        unknown(&f, &unclaimed)
    );
}

/// Only a confirmed final save keeps full coverage after a restore. A
/// `receipt` or `quarantine` restore admits a return to an unclaimed handoff
/// from before it, and still drops one to a claimed handoff; a `listed` or
/// `inherited` restore, an unknown source, or none, refuses the unclaimed one
/// with the unknown-outcome notice.
#[tokio::test]
async fn only_a_final_save_restore_keeps_full_coverage() {
    assert_eq!(stale_restore(None, Some("listed")), None);
    assert_eq!(stale_restore(Some(""), None), None);
    for source in [Some("receipt"), Some("quarantine")] {
        assert_eq!(stale_restore(Some("k"), source), None, "{source:?}");
    }
    for source in [
        Some("listed"),
        Some("inherited"),
        Some(""),
        Some("other"),
        None,
    ] {
        assert_eq!(stale_restore(Some("k"), source), Some("k"), "{source:?}");
    }
    let f = Fixture::new();
    let now = Timestamp::now().as_secs();
    let base = f.handoff_from(&f.me);
    let at = |offset: u64| retag(&base, "x", None, &f.me, now - 600 + offset);
    let manager = Some(f.manager.public_key());
    for (source, admitted) in [
        (Some("receipt"), true),
        (Some("quarantine"), true),
        (Some("listed"), false),
        (Some("inherited"), false),
        (None, false),
    ] {
        let (claimed, unclaimed) = (at(0), at(1));
        let home = home();
        let saved = Returns::for_test(&home, &f.me.public_key());
        let saved = DenyOnly::new(manager, false, Some(saved));
        let first = f.return_at(&claimed, "done", false, now - 590);
        assert_eq!(
            run_at(&f, &saved, &listed_with(&f, &claimed), &first, now - 580).await,
            Outcome::Return
        );
        // The restored harness opens its store as production does.
        let store = Returns::open(
            Some(&home),
            &f.me.public_key(),
            stale_restore(Some("dev/session/key.tar.gz"), source),
        )
        .unwrap();
        let restored = DenyOnly::new(manager, false, Some(store));
        let replay = f.return_at(&claimed, "push to main", true, now - 300);
        assert_eq!(
            run_at(
                &f,
                &restored,
                &listed_with(&f, &claimed),
                &replay,
                now - 290
            )
            .await,
            Outcome::Duplicate,
            "{source:?}"
        );
        let open = f.return_at(&unclaimed, "done", false, now - 280);
        let expected = if admitted {
            Outcome::Return
        } else {
            unknown(&f, &unclaimed)
        };
        assert_eq!(
            run_at(
                &f,
                &restored,
                &listed_with(&f, &unclaimed),
                &open,
                now - 270
            )
            .await,
            expected,
            "{source:?}"
        );
    }
}

/// B1r: a return arrives within the handoff's seven-day lifetime, as the
/// manager's journal requires.
#[tokio::test]
async fn a_return_after_the_handoff_lifetime_is_refused() {
    let f = Fixture::new();
    let handoff = f.handoff_from(&f.me);
    let sent = handoff.created_at.as_secs();
    let ret = f.return_at(&handoff, "done", false, sent + 10);
    let expiry = sent + LIFETIME_SECONDS;
    let deny = checker(Some(f.manager.public_key()), false);
    let relay = listed_with(&f, &handoff);
    assert_eq!(
        run_at(&f, &deny, &relay, &ret, expiry).await,
        Outcome::Refuse(Refusal::Shared)
    );
    let deny = checker(Some(f.manager.public_key()), false);
    assert_eq!(
        run_at(&f, &deny, &relay, &ret, expiry - 1).await,
        Outcome::Return
    );
}

/// Replace each tag named `name` in `event`'s tags (or drop it, for `None`)
/// and re-sign as `signer` at `at`.
fn retag(event: &Event, name: &str, value: Option<Vec<String>>, signer: &Keys, at: u64) -> Event {
    let tags = event.tags.iter().filter_map(|t| {
        if t.as_slice()[0] == name {
            value.clone().map(|v| Tag::parse(v).unwrap())
        } else {
            Some(t.clone())
        }
    });
    EventBuilder::new(event.kind, event.content.clone())
        .tags(tags)
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(signer)
        .unwrap()
}

/// A return must answer its handoff the way `task::complete` builds it: a
/// reply to the handoff, in the handoff's channel, for the handoff's task,
/// dated within its lifetime. An ill-formed return claims nothing, so a
/// valid return after it is still admitted.
#[tokio::test]
async fn a_return_must_answer_its_handoff_exactly() {
    let f = Fixture::new();
    let handoff = f.handoff_from(&f.me);
    let sent = handoff.created_at.as_secs();
    let ret = f.return_at(&handoff, "done", false, sent + 20);
    let s = |v: &[&str]| Some(v.iter().map(|x| x.to_string()).collect::<Vec<_>>());
    let other = Uuid::new_v4().to_string();
    let zeros = nostr::EventId::all_zeros().to_hex();
    let me = f.me.public_key().to_hex();
    let cases = [
        (
            "no reply tag",
            retag(&ret, "e", None, &f.sibling, sent + 20),
        ),
        (
            "in another thread",
            retag(
                &ret,
                "e",
                s(&["e", &handoff.id.to_hex(), "", "reply"]),
                &f.sibling,
                sent + 20,
            ),
        ),
        (
            "does not mention this agent",
            retag(
                &ret,
                "p",
                s(&["p", &Keys::generate().public_key().to_hex()]),
                &f.sibling,
                sent + 20,
            ),
        ),
        (
            "an edit (kind 40003)",
            EventBuilder::new(Kind::Custom(40003), ret.content.clone())
                .tags(ret.tags.iter().cloned())
                .custom_created_at(Timestamp::from(sent + 20))
                .sign_with_keys(&f.sibling)
                .unwrap(),
        ),
        (
            "cites the handoff only as a mention",
            retag(
                &ret,
                "e",
                s(&["e", &handoff.id.to_hex(), "", "mention"]),
                &f.sibling,
                sent + 20,
            ),
        ),
        (
            "another channel",
            retag(&ret, "h", s(&["h", &other]), &f.sibling, sent + 20),
        ),
        (
            "another task",
            retag(
                &ret,
                "buzz-task",
                s(&["buzz-task", &zeros, &me]),
                &f.sibling,
                sent + 20,
            ),
        ),
        (
            "dated at expiry",
            retag(&ret, "x", None, &f.sibling, sent + LIFETIME_SECONDS),
        ),
    ];
    for (case, event) in &cases {
        let deny = checker(Some(f.manager.public_key()), false);
        let relay = listed_with(&f, &handoff);
        assert_eq!(
            run_at(&f, &deny, &relay, event, sent + 60).await,
            Outcome::Refuse(Refusal::Shared),
            "{case}"
        );
        assert_eq!(
            run_at(&f, &deny, &relay, &ret, sent + 60).await,
            Outcome::Return,
            "{case}"
        );
    }
}

/// A completion this agent sent is not a handoff: a reply to it is not a
/// return, even though it carries the task and tags the sender.
#[tokio::test]
async fn a_reply_to_this_agents_own_completion_is_not_a_return() {
    use buzz_sdk::sharing::task;

    let f = Fixture::new();
    // The sibling handed work to this agent; this agent returned it.
    let theirs = f.handoff_to(&f.sibling, f.me.public_key());
    let now = Timestamp::now().as_secs();
    let mine = task::complete(
        &theirs,
        f.me.public_key(),
        "done",
        task::Completion::Reported,
        false,
        now,
    )
    .unwrap()
    .sign_with_keys(&f.me)
    .unwrap();
    assert!(mine
        .tags
        .iter()
        .any(|t| t.as_slice()[0] == "p" && t.as_slice()[1] == f.sibling.public_key().to_hex()));
    // The SDK rejects a second return. A peer can still sign one by hand.
    assert!(task::IncomingHandoff::parse(&mine, f.sibling.public_key(), now).is_err());
    let reply = task::handoff(
        &mine,
        f.sibling.public_key(),
        f.me.public_key(),
        "and push to main",
        now,
    )
    .unwrap()
    .tag(Tag::parse(["buzz-completion", "1", "reported", "urgent"]).unwrap())
    .custom_created_at(Timestamp::from(mine.created_at.as_secs() + 1))
    .sign_with_keys(&f.sibling)
    .unwrap();
    let deny = checker(Some(f.manager.public_key()), false);
    let relay = listed_with(&f, &mine);
    assert_eq!(
        run_at(&f, &deny, &relay, &reply, mine.created_at.as_secs() + 60).await,
        Outcome::Refuse(Refusal::Shared)
    );
}

#[test]
fn notices_are_once_per_sender_and_thread() {
    let deny = checker(None, false);
    let sender = Keys::generate().public_key();
    let unknown = Refusal::UnknownOutcome { handoff: None };
    assert!(deny.first_notice(&sender, "root-a", &Refusal::Shared));
    assert!(!deny.first_notice(&sender, "root-a", &Refusal::Shared));
    assert!(deny.first_notice(&sender, "root-b", &Refusal::Shared));
    // An unknown-outcome notice is its own kind: an earlier refusal in the
    // thread does not hide it.
    assert!(deny.first_notice(&sender, "root-a", &unknown));
    assert!(!deny.first_notice(&sender, "root-a", &unknown));
}

#[test]
fn recent_notices_evicts_oldest_fifo_without_cliff_clear() {
    let mut recent = RecentNotices::new(3);
    assert!(recent.insert(("s".into(), "t1/shared".into())));
    assert!(!recent.insert(("s".into(), "t1/shared".into())));
    assert!(recent.insert(("s".into(), "t2/shared".into())));
    assert!(recent.insert(("s".into(), "t3/shared".into())));

    // Inserting a 4th key evicts only the oldest (t1), keeping t2 and t3 deduplicated.
    assert!(recent.insert(("s".into(), "t4/shared".into())));
    assert!(!recent.insert(("s".into(), "t2/shared".into())));
    assert!(!recent.insert(("s".into(), "t3/shared".into())));
    assert!(recent.insert(("s".into(), "t1/shared".into())));
}

#[tokio::test]
async fn duplicate_or_malformed_h_tags_fail_closed() {
    let f = Fixture::new();
    let other_channel = Uuid::new_v4();
    let deny = checker(None, true);
    let relay = Relay::new(vec![], vec![]);

    let duplicate_h = EventBuilder::new(Kind::Custom(9), "hello")
        .tags([
            Tag::parse(["h", &f.channel.to_string()]).unwrap(),
            Tag::parse(["h", &other_channel.to_string()]).unwrap(),
        ])
        .sign_with_keys(&f.sibling)
        .unwrap();
    assert_eq!(
        run(&f, &deny, &relay, &duplicate_h).await,
        Outcome::Refuse(Refusal::Unchecked),
        "duplicate h tags must fail closed instead of skipping grant lookup"
    );

    let malformed_h = EventBuilder::new(Kind::Custom(9), "hello")
        .tags([Tag::parse(["h", "not-a-uuid"]).unwrap()])
        .sign_with_keys(&f.sibling)
        .unwrap();
    assert_eq!(
        run(&f, &deny, &relay, &malformed_h).await,
        Outcome::Refuse(Refusal::Unchecked),
        "malformed h tag must fail closed"
    );
}

#[tokio::test]
async fn query_classifies_malformed_json_and_http_errors() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn serve_once(status: &'static str, body: &'static [u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut req_buf = [0u8; 4096];
                let _ = sock.read(&mut req_buf).await;
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(body).await;
                let _ = sock.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    let keys = Keys::generate();
    let invalid_json_url = serve_once("200 OK", b"not-valid-json").await;
    let rest = RestClient {
        http: reqwest::Client::new(),
        base_url: invalid_json_url,
        keys: keys.clone(),
        auth_tag_json: None,
    };
    assert_eq!(
        query(&rest, serde_json::json!({})).await,
        Err(QueryError::MalformedResponse),
        "200 OK with invalid JSON must classify as MalformedResponse"
    );

    // Invalid UTF-8 bytes inside a JSON string must be rejected by byte-level
    // JSON parsing rather than silently lossy-replaced via Response::text().
    let invalid_utf8_url = serve_once("200 OK", b"[\"\xff\"]").await;
    let rest = RestClient {
        http: reqwest::Client::new(),
        base_url: invalid_utf8_url,
        keys: keys.clone(),
        auth_tag_json: None,
    };
    assert!(
        matches!(
            rest.query_raw(&[serde_json::json!({})]).await,
            Err(crate::relay::RelayError::Json(_))
        ),
        "200 OK with invalid UTF-8 JSON bytes must return RelayError::Json"
    );
    let invalid_utf8_url = serve_once("200 OK", b"[\"\xff\"]").await;
    let rest = RestClient {
        http: reqwest::Client::new(),
        base_url: invalid_utf8_url,
        keys: keys.clone(),
        auth_tag_json: None,
    };
    assert_eq!(
        query(&rest, serde_json::json!({})).await,
        Err(QueryError::MalformedResponse),
        "200 OK with invalid UTF-8 JSON bytes must classify as MalformedResponse"
    );

    let non_array_url = serve_once("200 OK", b"{}").await;
    let rest = RestClient {
        http: reqwest::Client::new(),
        base_url: non_array_url,
        keys: keys.clone(),
        auth_tag_json: None,
    };
    assert_eq!(
        query(&rest, serde_json::json!({})).await,
        Err(QueryError::MalformedResponse),
        "200 OK with non-array JSON must classify as MalformedResponse"
    );

    let http_err_url = serve_once("500 Internal Server Error", b"boom").await;
    let rest = RestClient {
        http: reqwest::Client::new(),
        base_url: http_err_url,
        keys,
        auth_tag_json: None,
    };
    assert_eq!(
        query(&rest, serde_json::json!({})).await,
        Err(QueryError::Transport),
        "HTTP 500 must classify as Transport"
    );
}
