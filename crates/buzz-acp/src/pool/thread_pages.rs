//! Paged thread-context read that leaves progress summaries and thread
//! controls out before the reply limit applies.
//!
//! A Nostr filter cannot exclude a tag, so summaries would otherwise fill the
//! newest-replies window and push people's messages out of an agent's
//! context. The read takes replies newest first in pages, drops tagged events
//! before counting, and stops at the limit, at the oldest reply, or after
//! [`MAX_PAGES`]. Dropped summaries come back as one line per agent. See
//! `voltage/paseo-public-workspaces.md`, "Reads with summaries".

use std::collections::{BTreeMap, HashSet};

use buzz_sdk::progress;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::queue::ContextMessage;

/// Most pages one thread-context read takes.
pub(super) const MAX_PAGES: usize = 8;

/// What to do after a page.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Next {
    /// Read the next page: replies at or before this second.
    Page(u64),
    /// The read is complete or bounded.
    Done,
}

/// Events collected across the pages of one read.
pub(super) struct ThreadPages<'a> {
    root_event_id: &'a str,
    /// Replies per page, and the untagged replies the read collects: the
    /// limit plus a sentinel that proves truncation.
    page_size: usize,
    pages: usize,
    seen: HashSet<String>,
    /// The root and untagged replies.
    pub(super) kept: Vec<Value>,
    /// Tagged replies left out of the context.
    pub(super) marked: Vec<Value>,
    /// The read stopped before it reached the limit or the oldest reply.
    pub(super) cut_short: bool,
}

fn created_at(event: &Value) -> u64 {
    event.get("created_at").and_then(Value::as_u64).unwrap_or(0)
}

fn event_id(event: &Value) -> &str {
    event.get("id").and_then(Value::as_str).unwrap_or("")
}

/// Whether a JSON event carries a progress or thread-control tag.
fn is_marked(event: &Value) -> bool {
    event
        .get("tags")
        .and_then(Value::as_array)
        .is_some_and(|tags| {
            tags.iter()
                .filter_map(|tag| tag.get(0).and_then(Value::as_str))
                .any(progress::is_marker_tag)
        })
}

impl<'a> ThreadPages<'a> {
    /// A read in pages of `page_size` replies that stops once it holds
    /// `page_size` untagged replies (the limit plus its sentinel).
    pub(super) fn new(root_event_id: &'a str, page_size: usize) -> Self {
        Self {
            root_event_id,
            page_size,
            pages: 0,
            seen: HashSet::new(),
            kept: Vec::new(),
            marked: Vec::new(),
            cut_short: false,
        }
    }

    /// Add one page of the query response. The first page may also hold the
    /// root and the agent's newest reply; both are deduplicated by id.
    pub(super) fn add(&mut self, events: Vec<Value>) -> Next {
        self.pages += 1;
        // The page's replies, newest first. The page-full check and the
        // cursor use the `page_size` newest only: an extra agent reply from
        // the first page's pin filter is older and must not move the cursor.
        let mut replies: Vec<u64> = events
            .iter()
            .filter(|event| event_id(event) != self.root_event_id)
            .map(created_at)
            .collect();
        replies.sort_unstable_by(|a, b| b.cmp(a));
        let full = replies.len() >= self.page_size;
        let mut added = false;
        for event in events {
            if !self.seen.insert(event_id(&event).to_string()) {
                continue;
            }
            added = true;
            if event_id(&event) != self.root_event_id && is_marked(&event) {
                self.marked.push(event);
            } else {
                self.kept.push(event);
            }
        }
        let untagged = self
            .kept
            .iter()
            .filter(|event| event_id(event) != self.root_event_id)
            .count();
        if untagged >= self.page_size || !full {
            return Next::Done;
        }
        // A page with no new event means one second holds more events than
        // a page; stop instead of looping.
        if !added || self.pages >= MAX_PAGES {
            self.cut_short = true;
            return Next::Done;
        }
        match replies.get(self.page_size - 1) {
            Some(oldest) => Next::Page(*oldest),
            None => Next::Done,
        }
    }
}

/// One context line per agent for the summaries left out of a thread's
/// context: the agent's newest state and text, and how many were left out.
/// Only valid, attested summaries in `channel`'s thread `root` count.
pub(super) fn summary_lines(marked: &[Value], channel: Uuid, root: &str) -> Vec<ContextMessage> {
    let mut agents: BTreeMap<String, (progress::Summary, usize)> = BTreeMap::new();
    for value in marked {
        let Ok(event) = nostr::Event::deserialize(value) else {
            continue;
        };
        let Ok(Some(summary)) = progress::parse(&event) else {
            continue;
        };
        if summary.channel != channel || !summary.root.to_hex().eq_ignore_ascii_case(root) {
            continue;
        }
        let entry = agents
            .entry(summary.agent.to_hex())
            .or_insert_with(|| (summary.clone(), 0));
        entry.1 += 1;
        if (summary.created_at, summary.id) > (entry.0.created_at, entry.0.id) {
            entry.0 = summary;
        }
    }
    let mut lines: Vec<(u64, ContextMessage)> = agents
        .into_iter()
        .map(|(agent, (newest, count))| {
            let noun = if count == 1 { "summary" } else { "summaries" };
            (
                newest.created_at,
                ContextMessage {
                    // No id: the line is not an event and is never treated
                    // as delivered.
                    event_id: String::new(),
                    pubkey: agent,
                    timestamp: chrono::DateTime::from_timestamp(newest.created_at as i64, 0)
                        .map(|at| at.to_rfc3339())
                        .unwrap_or_else(|| newest.created_at.to_string()),
                    content: format!(
                        "[progress, {count} {noun} left out] {}: {}",
                        newest.state, newest.text
                    ),
                },
            )
        })
        .collect();
    lines.sort_by_key(|(at, _)| *at);
    lines.into_iter().map(|(_, line)| line).collect()
}
