//! `buzz agents turn` against a relay `/query` endpoint that holds real
//! signed events and real NIP-AT transcripts.

use std::sync::{Arc, Mutex};

use axum::{routing::post, Json, Router};
use buzz_sdk::transcript::{
    build_agent_session_transcript, encrypt_part, TranscriptEnvelope, TranscriptPayload,
    WorkspaceEntry, PAYLOAD_VERSION,
};
use buzz_sdk::ThreadRef;
use nostr::{Event, EventId, Keys, Timestamp};

use super::*;

type Store = Arc<Mutex<Vec<Event>>>;

/// This relay over-returns on purpose: it applies only `kinds` and `ids`,
/// and ignores authors, tags, and `since`. The command's own checks are
/// therefore what keeps foreign events out.
fn matches(event: &Event, filter: &Value) -> bool {
    let listed = |field: &str, value: Value| {
        filter[field]
            .as_array()
            .is_none_or(|values| values.contains(&value))
    };
    listed("kinds", json!(event.kind.as_u16())) && listed("ids", json!(event.id.to_hex()))
}

async fn relay(store: Store) -> BuzzClientFixture {
    let app = Router::new().route(
        "/query",
        post(move |Json(filters): Json<Vec<Value>>| {
            let store = store.clone();
            async move {
                // Every read must name its kinds, as the relay requires.
                assert!(filters.iter().all(|filter| filter["kinds"].is_array()));
                let events = store.lock().unwrap();
                let found: Vec<Event> = events
                    .iter()
                    .filter(|event| filters.iter().any(|filter| matches(event, filter)))
                    .cloned()
                    .collect();
                Json(found)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    BuzzClientFixture { url, task }
}

struct BuzzClientFixture {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for BuzzClientFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn message(
    author: &Keys,
    channel: uuid::Uuid,
    root: Option<EventId>,
    text: &str,
    at: u64,
) -> Event {
    let thread = root.map(|root| ThreadRef {
        root_event_id: root,
        parent_event_id: root,
    });
    buzz_sdk::build_message(channel, text, thread.as_ref(), &[], false, &[], &[])
        .unwrap()
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(author)
        .unwrap()
}

fn rfc3339(at: u64) -> String {
    chrono::DateTime::from_timestamp(at as i64, 0)
        .unwrap()
        .to_rfc3339()
}

struct Turn<'a> {
    agent: &'a Keys,
    reader: PublicKey,
    channel: uuid::Uuid,
    thread: EventId,
    id: &'a str,
    ended: u64,
    head: &'a str,
    pushed: bool,
}

/// The transcript parts of one turn, as the agent harness publishes them.
fn transcript(turn: &Turn<'_>, parts: usize) -> Vec<Event> {
    let payload = TranscriptPayload {
        job_evidence_id: None,
        triggering_event_ids: vec![if turn.id == "turn-answer" { "a" } else { "b" }.repeat(64)],
        v: PAYLOAD_VERSION,
        turn_id: turn.id.to_owned(),
        turn_seq: 1,
        thread_root: turn.thread.to_hex(),
        started_at: rfc3339(turn.ended - 30),
        ended_at: rfc3339(turn.ended),
        stop_reason: "end_turn".into(),
        usage: None,
        context: None,
        workspace: vec![WorkspaceEntry {
            path: "/workspace/buzz".into(),
            repo: "voltagecloud/ghost-kitchen".into(),
            branch: Some("factory/dev-1".into()),
            head: turn.head.to_owned(),
            pushed: turn.pushed,
        }],
        omitted: 0,
        updates: Vec::new(),
    };
    (0..parts)
        .map(|index| {
            let envelope = TranscriptEnvelope {
                recipient: turn.reader,
                thread_root: turn.thread,
                channel: turn.channel,
                turn_id: turn.id.to_owned(),
                part_index: index,
                part_count: parts,
            };
            let content = encrypt_part(turn.agent, &turn.reader, &payload).unwrap();
            build_agent_session_transcript(&envelope, &content)
                .unwrap()
                .custom_created_at(Timestamp::from(turn.ended))
                .sign_with_keys(turn.agent)
                .unwrap()
        })
        .collect()
}

const FAST: turn::Poll = turn::Poll {
    start: Duration::from_millis(20),
    max: Duration::from_millis(40),
};

/// A coordinator asks an agent in a thread, then reads the outcome: nothing
/// yet, a reply, and at last the turn with the commit it pushed. Turns that
/// ended before the ask, belong to another thread, or are addressed to
/// another reader never count.
#[tokio::test]
async fn a_coordinator_reads_the_turn_that_answered_its_message() {
    let (owner, agent, teammate_agent, stranger) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let channel = uuid::Uuid::new_v4();
    let now = Timestamp::now().as_secs();
    let asked = now - 1000;
    let root = message(&owner, channel, None, "build DEV-1", asked - 500);
    let other_root = message(&owner, channel, None, "another thread", asked - 400);
    let ask = message(&owner, channel, Some(root.id), "please implement it", asked);
    let elsewhere = message(&owner, channel, Some(other_root.id), "unrelated", asked);
    let store: Store = Arc::new(Mutex::new(vec![
        root.clone(),
        other_root.clone(),
        ask.clone(),
        elsewhere.clone(),
    ]));
    let fixture = relay(store.clone()).await;
    let client = BuzzClient::new(fixture.url.clone(), owner.clone(), None, None).unwrap();
    let request = |agent: &Keys, after: Option<&Event>, wait_ms: u64, until| turn::Request {
        agent: agent.public_key().to_hex(),
        channel,
        thread: root.id.to_hex(),
        trigger: None,
        after: after.map(|event| event.id.to_hex()),
        wait: Duration::from_millis(wait_ms),
        until,
    };
    let read = |request: turn::Request| {
        let client = &client;
        async move { turn::read(client, &request, FAST).await }
    };
    let turn_of = |id: &'static str, ended: u64, head: &'static str| Turn {
        agent: &agent,
        reader: owner.public_key(),
        channel,
        thread: root.id,
        id,
        ended,
        head,
        pushed: true,
    };
    let (old_head, new_head, later_head) = (
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "cccccccccccccccccccccccccccccccccccccccc",
    );

    // `--after` must be a message of this thread.
    for wrong in [
        &elsewhere,
        &message(&owner, channel, None, "never stored", asked),
    ] {
        let error = read(request(&agent, Some(wrong), 0, turn::Until::Completed))
            .await
            .unwrap_err();
        assert!(matches!(error, CliError::Usage(_)), "{error}");
    }

    // A turn that ended before the ask does not answer it. It is still the
    // latest turn when no message is named.
    store
        .lock()
        .unwrap()
        .extend(transcript(&turn_of("turn-old", asked - 100, old_head), 1));
    let before = read(request(&agent, Some(&ask), 0, turn::Until::Completed))
        .await
        .unwrap();
    assert_eq!(before["status"], "pending");
    assert_eq!(before["turn"], Value::Null);
    let latest = read(request(&agent, None, 0, turn::Until::Completed))
        .await
        .unwrap();
    assert_eq!(latest["status"], "completed");
    assert_eq!(latest["turn"]["workspace"][0]["head"], json!(old_head));

    // Nothing answers within the wait: the wait runs its full length, then
    // ends without an error.
    let started = std::time::Instant::now();
    let waited = read(request(&agent, Some(&ask), 150, turn::Until::Completed))
        .await
        .unwrap();
    assert_eq!(waited["status"], "pending");
    assert!(started.elapsed() >= Duration::from_millis(150));

    // The agent replies while its turn is still running. Its messages in
    // another thread or another channel are not replies here.
    let reply = message(&agent, channel, Some(root.id), "on it", asked + 5);
    store.lock().unwrap().extend([
        reply.clone(),
        message(
            &agent,
            channel,
            Some(other_root.id),
            "other thread",
            asked + 6,
        ),
        message(
            &agent,
            uuid::Uuid::new_v4(),
            Some(root.id),
            "other channel",
            asked + 7,
        ),
    ]);
    let replied = read(request(&agent, Some(&ask), 0, turn::Until::Completed))
        .await
        .unwrap();
    assert_eq!(replied["status"], "replied");
    assert_eq!(replied["replies"][0]["event_id"], json!(reply.id.to_hex()));
    assert_eq!(replied["replies"][0]["content"], "on it");
    assert_eq!(replied["replies"].as_array().unwrap().len(), 1);

    // Transcripts that must not count: another reader's, another thread's,
    // and one a stranger signed for this reader.
    let mut foreign = Vec::new();
    foreign.extend(transcript(
        &Turn {
            reader: stranger.public_key(),
            ..turn_of("turn-foreign-reader", asked + 10, later_head)
        },
        1,
    ));
    foreign.extend(transcript(
        &Turn {
            thread: other_root.id,
            ..turn_of("turn-other-thread", asked + 10, later_head)
        },
        1,
    ));
    foreign.extend(transcript(
        &Turn {
            agent: &stranger,
            ..turn_of("turn-forged", asked + 10, later_head)
        },
        1,
    ));
    store.lock().unwrap().extend(foreign);
    let still = read(request(&agent, Some(&ask), 0, turn::Until::Completed))
        .await
        .unwrap();
    assert_eq!(still["status"], "replied");

    // The answering turn ends while the coordinator waits. A later turn
    // exists too; the first one after the ask is the answer.
    let answer = transcript(&turn_of("turn-answer", asked + 60, new_head), 2);
    let later = transcript(&turn_of("turn-later", asked + 600, later_head), 1);
    let publish = {
        let store = store.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            store
                .lock()
                .unwrap()
                .extend(answer.into_iter().chain(later));
        })
    };
    let done = read(request(&agent, Some(&ask), 5000, turn::Until::Completed))
        .await
        .unwrap();
    publish.await.unwrap();
    assert_eq!(done["status"], "completed");
    assert_eq!(done["turn"]["turn_id"], "turn-answer");
    assert_eq!(done["turn"]["triggering_event_ids"][0], "a".repeat(64));
    assert_eq!(done["turn"]["stop_reason"], "end_turn");
    assert_eq!(
        done["turn"]["workspace"],
        json!([{
            "path": "/workspace/buzz",
            "repo": "voltagecloud/ghost-kitchen",
            "branch": "factory/dev-1",
            "head": new_head,
            "pushed": true,
        }])
    );
    assert_eq!(done["replies"][0]["content"], "on it");
    let latest = read(request(&agent, None, 0, turn::Until::Completed))
        .await
        .unwrap();
    assert_eq!(latest["turn"]["turn_id"], "turn-later");
    let mut matching = request(&agent, None, 0, turn::Until::Completed);
    matching.trigger = Some("a".repeat(64));
    assert_eq!(
        read(matching).await.unwrap()["turn"]["turn_id"],
        "turn-answer"
    );

    // A teammate's agent has no transcript this signer can read. Its reply
    // is the signal: waiting for a reply returns at once, and waiting for a
    // completed turn ends with what is known.
    let theirs = message(
        &teammate_agent,
        channel,
        Some(root.id),
        "reviewed: pass",
        asked + 20,
    );
    store.lock().unwrap().push(theirs.clone());
    for (until, wait_ms) in [(turn::Until::Replied, 5000), (turn::Until::Completed, 100)] {
        let started = std::time::Instant::now();
        let outcome = read(request(&teammate_agent, Some(&ask), wait_ms, until))
            .await
            .unwrap();
        assert_eq!(outcome["status"], "replied");
        assert_eq!(outcome["replies"][0]["content"], "reviewed: pass");
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
