//! Thread context leaves progress summaries out before its limit applies
//! ("Reads with summaries" in `voltage/paseo-public-workspaces.md`).
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use buzz_sdk::progress::State;
use nostr::{EventBuilder, EventId, Keys, Kind, Tag, Timestamp};
use serde_json::{json, Value};

struct Thread {
    channel: Uuid,
    root: nostr::Event,
    replies: Vec<nostr::Event>,
}

impl Thread {
    fn new() -> Self {
        let channel = Uuid::new_v4();
        let root = EventBuilder::new(Kind::Custom(9), "plan the release")
            .tags([Tag::parse(["h", &channel.to_string()]).unwrap()])
            .custom_created_at(Timestamp::from(100))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        Self {
            channel,
            root,
            replies: Vec::new(),
        }
    }

    fn human(&mut self, text: &str, at: u64) {
        let event = EventBuilder::new(Kind::Custom(9), text)
            .tags([
                Tag::parse(["h", &self.channel.to_string()]).unwrap(),
                Tag::parse(["e", &self.root.id.to_hex(), "", "reply"]).unwrap(),
            ])
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        self.replies.push(event);
    }

    fn summary(&mut self, agent: &(Keys, Tag), text: &str, at: u64) {
        let event =
            buzz_sdk::progress::build(self.channel, self.root.id, State::Working, None, text)
                .unwrap()
                .tag(agent.1.clone())
                .custom_created_at(Timestamp::from(at))
                .sign_with_keys(&agent.0)
                .unwrap();
        self.replies.push(event);
    }

    /// Answer a query as the relay does: each filter newest first, `until`
    /// inclusive, then `limit`.
    fn answer(&self, filters: &[nostr::Filter]) -> Value {
        let mut out = Vec::new();
        for filter in filters {
            let filter = serde_json::to_value(filter).unwrap();
            if filter.get("ids").is_some() {
                out.push(serde_json::to_value(&self.root).unwrap());
                continue;
            }
            let until = filter["until"].as_u64().unwrap_or(u64::MAX);
            let author = filter["authors"][0].as_str();
            let mut matches: Vec<&nostr::Event> = self
                .replies
                .iter()
                .filter(|e| e.created_at.as_secs() <= until)
                .filter(|e| author.is_none_or(|a| e.pubkey.to_hex() == a))
                .collect();
            matches.sort_by_key(|e| std::cmp::Reverse((e.created_at, e.id)));
            let limit = filter["limit"].as_u64().unwrap() as usize;
            out.extend(
                matches
                    .into_iter()
                    .take(limit)
                    .map(|e| serde_json::to_value(e).unwrap()),
            );
        }
        Value::Array(out)
    }

    async fn context(&self, limit: u32, queries: &AtomicUsize) -> ConversationContext {
        let agent = Keys::generate().public_key();
        fetch_thread_context_with(
            self.channel,
            &self.root.id.to_hex(),
            limit,
            agent,
            |filters| {
                queries.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(self.answer(&filters)))
            },
            |_| std::future::ready(Ok(json!({ "count": 999 }))),
            ThreadContextSessionDelta {
                overfetch: false,
                delivered_ids: &HashSet::new(),
            },
        )
        .await
        .expect("thread context")
    }
}

fn agent() -> (Keys, Tag) {
    let (owner, agent) = (Keys::generate(), Keys::generate());
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
    (agent, buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap())
}

fn parts(context: ConversationContext) -> (Vec<ContextMessage>, usize, bool, bool) {
    match context {
        ConversationContext::Thread {
            messages,
            total,
            root_present,
            truncated,
        } => (messages, total, root_present, truncated),
        ConversationContext::Dm { .. } => panic!("expected thread context"),
    }
}

/// 3 human messages, then 60 summaries from 4 agents: the wake gets all 3
/// human messages and one summary line per agent. Fails when the filter runs
/// after the limit (the newest 13 replies are all summaries).
#[tokio::test]
async fn busy_thread_keeps_human_messages_and_one_line_per_agent() {
    let mut thread = Thread::new();
    for (i, text) in ["first ask", "second ask", "third ask"].iter().enumerate() {
        thread.human(text, 1000 + i as u64);
    }
    let agents: Vec<_> = (0..4).map(|_| agent()).collect();
    for i in 0..60u64 {
        thread.summary(&agents[(i % 4) as usize], &format!("step {i}"), 2000 + i);
    }
    let queries = AtomicUsize::new(0);
    let (messages, total, root_present, truncated) = parts(thread.context(12, &queries).await);

    assert!(root_present);
    assert!(!truncated, "the read reached the root");
    let contents: Vec<&str> = messages.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(
        &contents[..4],
        ["plan the release", "first ask", "second ask", "third ask"]
    );
    let lines = &messages[4..];
    assert_eq!(lines.len(), 4, "one line per agent: {contents:?}");
    for (index, (keys, _)) in agents.iter().enumerate() {
        let line = lines
            .iter()
            .find(|m| m.pubkey == keys.public_key().to_hex())
            .expect("a line for each agent");
        assert_eq!(
            line.content,
            format!(
                "[progress, 15 summaries left out] working: step {}",
                56 + index
            )
        );
        assert!(line.event_id.is_empty());
    }
    assert_eq!(total, 8);
    assert!(queries.load(Ordering::SeqCst) <= thread_pages::MAX_PAGES);
}

/// When the page bound stops the read first, the context says it is
/// truncated instead of claiming a complete thread.
#[tokio::test]
async fn page_bound_marks_the_context_truncated() {
    let mut thread = Thread::new();
    thread.human("old ask", 1000);
    let agent = agent();
    for i in 0..200u64 {
        thread.summary(&agent, &format!("step {i}"), 2000 + i);
    }
    let queries = AtomicUsize::new(0);
    let (messages, _, _, truncated) = parts(thread.context(12, &queries).await);
    assert_eq!(queries.load(Ordering::SeqCst), thread_pages::MAX_PAGES);
    assert!(truncated);
    assert!(messages.iter().all(|m| m.content != "old ask"));
    assert!(messages
        .iter()
        .any(|m| m.content.starts_with("[progress, ") && m.content.ends_with("step 199")));
}

/// A page boundary inside one second: events are read once, and a second
/// that holds more events than a page ends the read as truncated.
#[tokio::test]
async fn page_boundary_inside_one_second() {
    let mut thread = Thread::new();
    let agent = agent();
    // Page size 5 (limit 4). Two summaries are newer; five humans share
    // second 1500, so the first page ends inside that second.
    for i in 0..5 {
        thread.human(&format!("same second {i}"), 1500);
    }
    thread.summary(&agent, "a", 2000);
    thread.summary(&agent, "b", 2001);
    let queries = AtomicUsize::new(0);
    let (messages, _, _, truncated) = parts(thread.context(4, &queries).await);
    let humans: Vec<_> = messages
        .iter()
        .filter(|m| m.content.starts_with("same second"))
        .collect();
    assert_eq!(humans.len(), 4, "the limit of untagged replies, each once");
    assert!(truncated, "a fifth human reply proves truncation");

    let mut crowded = Thread::new();
    for i in 0..8 {
        crowded.summary(&agent, &format!("s{i}"), 3000);
    }
    let queries = AtomicUsize::new(0);
    let (_, _, _, truncated) = parts(crowded.context(4, &queries).await);
    assert!(truncated, "a second fuller than a page stops the read");
    assert_eq!(
        queries.load(Ordering::SeqCst),
        2,
        "no loop on the same page"
    );
}

#[test]
fn summary_lines_ignore_other_threads_and_unattested_summaries() {
    let thread = Thread::new();
    let (keys, _) = agent();
    let unattested =
        buzz_sdk::progress::build(thread.channel, thread.root.id, State::Working, None, "x")
            .unwrap()
            .sign_with_keys(&keys)
            .unwrap();
    let elsewhere = {
        let (keys, auth) = agent();
        buzz_sdk::progress::build(
            thread.channel,
            EventId::all_zeros(),
            State::Working,
            None,
            "y",
        )
        .unwrap()
        .tag(auth)
        .sign_with_keys(&keys)
        .unwrap()
    };
    let marked = [unattested, elsewhere].map(|e| serde_json::to_value(e).unwrap());
    assert!(
        thread_pages::summary_lines(&marked, thread.channel, &thread.root.id.to_hex()).is_empty()
    );
}
