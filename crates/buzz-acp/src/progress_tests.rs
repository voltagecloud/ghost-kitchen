use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex as StdMutex;

use super::*;

/// A relay with a scripted marker answer that records reads and publishes.
struct FakeRelay {
    marker: StdMutex<Result<bool, String>>,
    reads: AtomicUsize,
    published: StdMutex<Vec<Event>>,
    /// Refuse every publish.
    fail: AtomicBool,
    /// Hold each publish until this is notified.
    stall: StdMutex<Option<Arc<tokio::sync::Notify>>>,
}

impl Relay for FakeRelay {
    fn public_owner(&self, _: PublicKey, _: Uuid) -> BoxFuture<'_, Result<bool, String>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let answer = self.marker.lock().unwrap().clone();
        Box::pin(async move { answer })
    }

    fn publish(&self, event: Event) -> BoxFuture<'_, Result<(), String>> {
        let stall = self.stall.lock().unwrap().clone();
        Box::pin(async move {
            if let Some(stall) = stall {
                stall.notified().await;
            }
            if self.fail.load(Ordering::SeqCst) {
                return Err("relay refused".into());
            }
            self.published.lock().unwrap().push(event);
            Ok(())
        })
    }
}

/// A reporter on a [`FakeRelay`] for one channel thread.
pub(crate) struct Fixture {
    relay: Arc<FakeRelay>,
    pub(crate) reporter: Arc<Reporter>,
    owner: PublicKey,
    pub(crate) channel: Uuid,
    pub(crate) root: EventId,
}

impl Fixture {
    pub(crate) fn new(marker: Result<bool, String>) -> Self {
        let relay = Arc::new(FakeRelay {
            marker: StdMutex::new(marker),
            reads: AtomicUsize::new(0),
            published: StdMutex::default(),
            fail: AtomicBool::new(false),
            stall: StdMutex::default(),
        });
        let owner = Keys::generate();
        let agent = Keys::generate();
        let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
        let auth = buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap();
        // Unix time that follows tokio's (paused) clock.
        let start = Instant::now();
        let base = Timestamp::now().as_secs();
        let reporter = Arc::new(Reporter::new(
            relay.clone(),
            agent,
            auth,
            owner.public_key(),
            Box::new(move || base + start.elapsed().as_secs()),
        ));
        Self {
            relay,
            reporter,
            owner: owner.public_key(),
            channel: Uuid::new_v4(),
            root: EventId::all_zeros(),
        }
    }

    fn set_marker(&self, marker: Result<bool, String>) {
        *self.relay.marker.lock().unwrap() = marker;
    }

    fn reads(&self) -> usize {
        self.relay.reads.load(Ordering::SeqCst)
    }

    /// Posted summaries as (state, text), each checked by the SDK reader.
    pub(crate) fn posted(&self) -> Vec<(State, String)> {
        self.relay
            .published
            .lock()
            .unwrap()
            .iter()
            .map(|event| {
                let summary = progress::parse(event)
                    .expect("a valid, attested summary")
                    .expect("a summary");
                assert_eq!(summary.owner, self.owner);
                assert_eq!(summary.channel, self.channel);
                assert_eq!(summary.root, self.root);
                (summary.state, summary.text)
            })
            .collect()
    }

    async fn report(&self, state: State, text: &str) {
        self.reporter
            .report(self.channel, self.root, state, text)
            .await;
    }
}

/// Let background tasks run; with paused time this also advances the clock
/// by `secs`.
async fn wait(secs: u64) {
    tokio::time::sleep(Duration::from_secs(secs)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn public_owner_posts_signed_summaries() {
    let f = Fixture::new(Ok(true));
    f.report(State::Working, "on it").await;
    assert_eq!(f.posted(), vec![(State::Working, "on it".into())]);
}

#[tokio::test(start_paused = true)]
async fn private_owner_posts_no_summary() {
    let f = Fixture::new(Ok(false));
    f.report(State::Working, "on it").await;
    f.report(State::Stopped, "done").await;
    assert!(f.posted().is_empty());
}

#[tokio::test(start_paused = true)]
async fn failed_marker_read_posts_nothing_and_retries() {
    let f = Fixture::new(Err("relay down".into()));
    f.report(State::Working, "on it").await;
    f.report(State::Stopped, "done").await;
    assert!(f.posted().is_empty(), "a failed read is private");
    assert_eq!(f.reads(), 2, "a failed read is not cached");
    f.set_marker(Ok(true));
    f.report(State::Working, "on it").await;
    assert_eq!(f.posted(), vec![(State::Working, "on it".into())]);
}

#[tokio::test(start_paused = true)]
async fn marker_is_cached_per_channel_for_a_minute() {
    let f = Fixture::new(Ok(true));
    f.report(State::Working, "a").await;
    f.report(State::Stopped, "b").await;
    assert_eq!(f.reads(), 1, "second read within the TTL hits the cache");
    f.set_marker(Ok(false));
    wait(MARKER_TTL.as_secs() + 1).await;
    f.report(State::Working, "c").await;
    assert_eq!(f.reads(), 2, "the cache expires after the TTL");
    assert_eq!(
        f.posted().len(),
        2,
        "the expired read found the owner private"
    );
}

#[tokio::test(start_paused = true)]
async fn rate_rule_holds_repeats_and_posts_the_newest_in_the_next_slot() {
    let f = Fixture::new(Ok(true));
    f.report(State::Working, "first").await;
    wait(10).await;
    f.report(State::Working, "second").await;
    wait(10).await;
    f.report(State::Working, "third").await;
    assert_eq!(f.posted().len(), 1, "repeats inside the rate window wait");
    wait(progress::RATE_SECS).await;
    assert_eq!(
        f.posted(),
        vec![
            (State::Working, "first".into()),
            (State::Working, "third".into()),
        ],
        "only the newest held summary posts, once, when its slot opens"
    );
    f.report(State::Stopped, "done").await;
    assert_eq!(
        f.posted().last(),
        Some(&(State::Stopped, "done".into())),
        "a state change posts at once"
    );
}

#[tokio::test(start_paused = true)]
async fn state_change_drops_a_held_summary() {
    let f = Fixture::new(Ok(true));
    f.report(State::Working, "first").await;
    f.report(State::Working, "held").await;
    f.report(State::Stopped, "done").await;
    wait(progress::RATE_SECS + 1).await;
    assert_eq!(
        f.posted(),
        vec![
            (State::Working, "first".into()),
            (State::Stopped, "done".into()),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn flip_to_private_posts_one_final_stopped() {
    let f = Fixture::new(Ok(true));
    f.report(State::Working, "on it").await;
    f.set_marker(Ok(false));
    wait(MARKER_TTL.as_secs() + 1).await;
    f.report(State::Working, "still").await;
    f.report(State::Working, "still").await;
    f.report(State::Stopped, "done").await;
    assert_eq!(
        f.posted(),
        vec![
            (State::Working, "on it".into()),
            (State::Stopped, PRIVATE_TEXT.into()),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn flip_to_private_after_stopped_posts_nothing() {
    let f = Fixture::new(Ok(true));
    f.report(State::Stopped, "done").await;
    f.set_marker(Ok(false));
    wait(MARKER_TTL.as_secs() + 1).await;
    f.reporter.recheck(f.channel, f.root).await;
    assert_eq!(f.posted(), vec![(State::Stopped, "done".into())]);
}

#[tokio::test(start_paused = true)]
async fn turn_posts_start_heartbeat_and_needs_you() {
    let f = Fixture::new(Ok(true));
    let turn = f.reporter.begin_turn(f.channel, f.root);
    wait(1).await;
    assert_eq!(f.posted(), vec![(State::Working, START_TEXT.into())]);
    wait(HEARTBEAT.as_secs()).await;
    assert_eq!(
        f.posted().last(),
        Some(&(State::Working, HEARTBEAT_TEXT.into()))
    );
    turn.finish("Needs you: pick region A or B\nmore text");
    wait(1).await;
    assert_eq!(
        f.posted().last(),
        Some(&(State::NeedsYou, "pick region A or B".into()))
    );
}

#[tokio::test(start_paused = true)]
async fn dropped_turn_reports_stopped() {
    let f = Fixture::new(Ok(true));
    let turn = f.reporter.begin_turn(f.channel, f.root);
    wait(1).await;
    drop(turn);
    wait(1).await;
    assert_eq!(
        f.posted(),
        vec![
            (State::Working, START_TEXT.into()),
            (State::Stopped, STOPPED_TEXT.into()),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn running_turn_ends_working_within_a_minute_of_a_flip() {
    let f = Fixture::new(Ok(true));
    let _turn = f.reporter.begin_turn(f.channel, f.root);
    wait(1).await;
    f.set_marker(Ok(false));
    wait(2 * MARKER_TTL.as_secs()).await;
    assert_eq!(
        f.posted(),
        vec![
            (State::Working, START_TEXT.into()),
            (State::Stopped, PRIVATE_TEXT.into()),
        ]
    );
}

#[test]
fn needs_you_text_obeys_the_content_rules() {
    assert_eq!(summary_text("merge?"), "merge?");
    assert_eq!(summary_text(&"x".repeat(400)).chars().count(), 280);
    assert_eq!(summary_text("ask @alice"), NEEDS_YOU_FALLBACK);
}

#[tokio::test(start_paused = true)]
async fn finished_threads_are_forgotten() {
    let f = Fixture::new(Ok(true));
    f.report(State::Stopped, "done").await;
    let other = EventId::from_hex(&"ab".repeat(32)).unwrap();
    f.reporter
        .report(f.channel, other, State::Working, "on it")
        .await;
    assert_eq!(f.reporter.threads.lock().unwrap().len(), 2);
    wait(progress::RATE_SECS).await;
    f.reporter
        .report(f.channel, other, State::Working, "still")
        .await;
    let threads = f.reporter.threads.lock().unwrap();
    assert_eq!(threads.len(), 1, "the stopped thread is forgotten");
    assert!(threads.contains_key(&(f.channel, other)));
}

/// A failed publish gives back the rate slot it reserved, so the next
/// summary in the same state posts at once instead of being held.
#[tokio::test(start_paused = true)]
async fn failed_publish_keeps_the_rate_slot_open() {
    let f = Fixture::new(Ok(true));
    f.relay.fail.store(true, Ordering::SeqCst);
    f.report(State::Working, "on it").await;
    f.relay.fail.store(false, Ordering::SeqCst);
    f.report(State::Working, "still on it").await;
    assert_eq!(f.posted(), vec![(State::Working, "still on it".into())]);
}

/// A slow publish in one thread does not hold up a summary in another:
/// the reporter publishes after it releases its lock.
#[tokio::test(start_paused = true)]
async fn slow_publish_does_not_block_other_threads() {
    let f = Fixture::new(Ok(true));
    // Read the marker once, so the stalled report below holds no read.
    f.report(State::Working, "first").await;
    let stall = Arc::new(tokio::sync::Notify::new());
    *f.relay.stall.lock().unwrap() = Some(stall.clone());
    let reporter = Arc::clone(&f.reporter);
    let (channel, root) = (f.channel, f.root);
    let stalled = tokio::spawn(async move {
        reporter.report(channel, root, State::Stopped, "done").await;
    });
    wait(0).await;
    // Another thread's report reaches its own publish while the first stalls.
    *f.relay.stall.lock().unwrap() = None;
    let other = EventId::from_byte_array([1; 32]);
    tokio::time::timeout(
        Duration::from_secs(5),
        f.reporter.report(f.channel, other, State::Working, "other"),
    )
    .await
    .expect("the other thread's summary was not held by the stalled publish");
    assert_eq!(f.relay.published.lock().unwrap().len(), 2);
    stall.notify_one();
    stalled.await.unwrap();
    assert_eq!(f.relay.published.lock().unwrap().len(), 3);
}

/// Decision 5: a pause ends a running turn with `stopped: paused by <name>`,
/// not the plain turn end; with no turn running it posts that at once.
#[tokio::test(start_paused = true)]
async fn a_pause_reports_stopped_paused_by_the_person() {
    let f = Fixture::new(Ok(true));
    let turn = f.reporter.begin_turn(f.channel, f.root);
    wait(0).await;
    f.reporter.paused(f.channel, f.root, "Sam", true).await;
    drop(turn);
    wait(0).await;
    assert_eq!(
        f.posted(),
        [
            (State::Working, START_TEXT.to_string()),
            (State::Stopped, "paused by Sam".to_string())
        ]
    );

    let idle = Fixture::new(Ok(true));
    idle.reporter
        .paused(idle.channel, idle.root, "@Avery", false)
        .await;
    assert_eq!(
        idle.posted(),
        [(State::Stopped, PAUSED_FALLBACK.to_string())]
    );
}
