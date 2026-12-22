//! Merge validated transcript turns with durable conversation messages.
use super::*;
use crate::commands::acp_bridge::{views::BranchViews, workspace_paths};

/// Text retained from an already validated message; signatures and tags are not
/// needed to render it or merge it with transcript timestamps.
pub(super) struct Message {
    pub id: EventId,
    pub pubkey: PublicKey,
    pub created_at: nostr::Timestamp,
    pub content: String,
    /// The signed event, kept for structured sessions (its tags decide the item).
    pub event: Option<Box<Event>>,
}

impl From<Event> for Message {
    fn from(event: Event) -> Self {
        Self {
            id: event.id,
            pubkey: event.pubkey,
            created_at: event.created_at,
            content: event.content.clone(),
            event: Some(Box::new(event)),
        }
    }
}

/// A structured replay: the session's thread and each event's facts.
pub(super) struct Structured {
    pub route: thread_items::ThreadRoute,
    pub facts: HashMap<EventId, thread_items::Facts>,
}

/// One replay output: an ACP `session/update`, or structured items.
pub(super) enum Out {
    Update(Value),
    Items(Vec<Value>),
}

/// Preserve durable posts unless the transcript contains that exact answer.
/// A tool may publish a message that differs from its ACP assistant text.
pub(super) fn updates(
    scope: &Scope,
    events: Vec<Event>,
    peers: Vec<Message>,
    labels: HashMap<PublicKey, String>,
    turns: Vec<transcripts::ReplayTurn>,
    views: &Arc<BranchViews>,
    structured: Option<&Structured>,
) -> Vec<Out> {
    let mut events: Vec<Message> = events.into_iter().map(Message::from).chain(peers).collect();
    events.sort_by_key(|event| (event.created_at, event.id));
    events.dedup_by_key(|event| event.id);
    let answers: Vec<String> = turns
        .iter()
        .map(|turn| {
            turn.payload
                .updates
                .iter()
                .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
                .filter_map(|update| update["content"]["text"].as_str())
                .collect()
        })
        .collect();
    let mut pending = turns.iter().peekable();
    let mut output = Vec::new();
    let mut agent_side = false;
    for event in events {
        while pending.peek().is_some_and(|turn| {
            turn.started < event.created_at.as_secs()
                || (turn.started == event.created_at.as_secs() && Some(event.pubkey) == scope.agent)
        }) {
            if let Some(turn) = pending.next() {
                append_turn(turn, scope, views, &mut output, &mut agent_side);
            }
        }
        if Some(event.pubkey) == scope.agent
            && turns.iter().zip(&answers).any(|(turn, answer)| {
                turn.covers(event.created_at.as_secs())
                    && !answer.is_empty()
                    && answer == &event.content
            })
        {
            continue;
        }
        let own = event.pubkey == scope.owner || event.pubkey == scope.signer.public_key();
        // Structured sessions show every other post, and the owner's own
        // controls, as items; the owner's own messages stay native user
        // messages, as live prompts are.
        if let (Some(structured), Some(signed)) = (structured, event.event.as_deref()) {
            if !own || thread_items::is_tagged(signed) {
                let facts = structured.facts.get(&event.id).cloned().unwrap_or_default();
                output.push(Out::Items(thread_items::items_for(
                    scope,
                    &structured.route,
                    signed,
                    &facts,
                )));
                agent_side = !own;
                continue;
            }
        }
        let update = if own {
            let mut update = wire::agent_text_chunk(&event.content);
            update["sessionUpdate"] = json!("user_message_chunk");
            // Paseo buffers adjacent user chunks until their message IDs differ.
            update["messageId"] = json!(event.id.to_hex());
            update
        } else if Some(event.pubkey) != scope.agent {
            wire::peer_text_chunk(
                scope,
                &format!(
                    "\n\n[{}] {}\n\n",
                    labels
                        .get(&event.pubkey)
                        .cloned()
                        .unwrap_or_else(|| names::fallback(event.pubkey)),
                    event.content
                ),
                &event.id,
            )
        } else if agent_side {
            wire::agent_text_chunk(&format!("\n\n{}", event.content))
        } else {
            wire::agent_text_chunk(&event.content)
        };
        agent_side = !own;
        output.push(Out::Update(update));
    }
    for turn in pending {
        append_turn(turn, scope, views, &mut output, &mut agent_side);
    }
    output
}

fn append_turn(
    turn: &transcripts::ReplayTurn,
    scope: &Scope,
    views: &Arc<BranchViews>,
    output: &mut Vec<Out>,
    agent_side: &mut bool,
) {
    for mut update in turn.payload.updates.clone() {
        // The transcript is the driven agent's record; only the bridge
        // reports thread links (see `frames::reserved_update`).
        if frames::reserved_update(&update) {
            continue;
        }
        // Only the signed multipart header can identify a job turn. Never
        // trust a provider's claim in the tool's own metadata.
        if let Some(meta) = update.get_mut("_meta").and_then(Value::as_object_mut) {
            meta.remove("buzzEvidenceId");
        }
        if matches!(
            update["sessionUpdate"].as_str(),
            Some("tool_call" | "tool_call_update")
        ) && (update["_meta"].is_null() || update["_meta"].is_object())
        {
            if let Some(id) = &turn.payload.job_evidence_id {
                update["_meta"]["buzzEvidenceId"] = json!(id);
            }
        }
        if update["sessionUpdate"] == "agent_message_chunk" && *agent_side {
            output.push(Out::Update(wire::agent_text_chunk("\n\n")));
            *agent_side = false;
        }
        for view in
            workspace_paths::prepare_update(&mut update, &turn.payload.workspace, &scope.home)
        {
            views.request(view);
        }
        output.push(Out::Update(update));
    }
    if turn.payload.omitted > 0 {
        output.push(Out::Update(wire::agent_text_chunk(&format!(
            "\n[Transcript omitted {} updates to fit its storage limit.]\n",
            turn.payload.omitted
        ))));
    }
    if let Some(usage) = turn.usage_update() {
        output.push(Out::Update(usage));
    }
    *agent_side = true;
}
