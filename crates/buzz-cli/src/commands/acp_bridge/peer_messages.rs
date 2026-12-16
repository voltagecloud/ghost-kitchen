//! Ordered, bounded presentation lookups for shared-thread messages.
use super::*;

const QUEUE_CAP: usize = 32;
const QUEUE_BYTES: usize = 256 * 1024;
const LOOKUP_CAP: usize = 16;

pub(super) struct Queued {
    pub(super) id: EventId,
    pub(super) author: nostr::PublicKey,
    pub(super) created_at: nostr::Timestamp,
    pub(super) content: String,
    pub(super) label: Option<String>,
    /// Structured sessions: the event, for its tags.
    pub(super) event: Option<Box<Event>>,
    /// Structured sessions: the looked-up facts, once known.
    pub(super) facts: Option<thread_items::Facts>,
}

impl<R: BridgeRelay> Bridge<R> {
    pub(super) async fn flush_peer_messages_on_shutdown(&mut self) -> Result<(), CliError> {
        let sessions: Vec<String> = self.sessions.keys().cloned().collect();
        for session in sessions {
            self.flush_peer_messages(&session, true).await?;
        }
        Ok(())
    }

    pub(super) async fn queue_peer_message(
        &mut self,
        session: &str,
        event: &Event,
    ) -> Result<(), CliError> {
        let Some(state) = self.sessions.get(session) else {
            return Ok(());
        };
        // Pressure degrades labels, never message delivery or actor responsiveness.
        if state.peer_messages.len() >= QUEUE_CAP
            || state
                .peer_messages
                .iter()
                .map(|item| item.content.len())
                .sum::<usize>()
                .saturating_add(event.content.len())
                > QUEUE_BYTES
        {
            self.flush_peer_messages(session, true).await?;
        }
        let structured = self
            .sessions
            .get(session)
            .and_then(|state| state.channel.filter(|_| state.items));
        if let Some(channel) = structured {
            let facts = self.lookup_facts(session, event, channel);
            let Some(state) = self.sessions.get_mut(session) else {
                return Ok(());
            };
            state.peer_messages.push_back(Queued {
                id: event.id,
                author: event.pubkey,
                created_at: event.created_at,
                content: event.content.clone(),
                label: None,
                event: Some(Box::new(event.clone())),
                facts,
            });
            return self.flush_peer_messages(session, false).await;
        }
        let label =
            if event.pubkey == self.scope.owner || event.pubkey == self.scope.signer.public_key() {
                Some("you, from another client".to_owned())
            } else {
                self.names.cached(event.pubkey)
            };
        let lookup =
            label.is_none() && self.peer_names < LOOKUP_CAP && event.content.len() <= QUEUE_BYTES;
        let label = label.or_else(|| (!lookup).then(|| names::fallback(event.pubkey)));
        let Some(state) = self.sessions.get_mut(session) else {
            return Ok(());
        };
        let epoch = state.replay_epoch;
        let root = state.root.clone().unwrap_or_default();
        state.peer_messages.push_back(Queued {
            id: event.id,
            author: event.pubkey,
            created_at: event.created_at,
            content: event.content.clone(),
            label,
            event: None,
            facts: None,
        });
        if lookup {
            self.peer_names += 1;
            let (relay, names, ops, session, author, event) = (
                Arc::clone(&self.relay),
                Arc::clone(&self.names),
                self.ops.clone(),
                session.to_owned(),
                event.pubkey,
                event.id,
            );
            tokio::spawn(async move {
                let labels = names.resolve(relay.as_ref(), [author]).await;
                let label = labels
                    .get(&author)
                    .cloned()
                    .unwrap_or_else(|| names::fallback(author));
                let _ = ops
                    .send(Op::PeerNamed {
                        session,
                        epoch,
                        root,
                        event,
                        label,
                    })
                    .await;
            });
        }
        self.flush_peer_messages(session, false).await
    }

    pub(super) async fn finish_peer_name(
        &mut self,
        session: &str,
        epoch: u64,
        root: &str,
        event: EventId,
        label: String,
    ) -> Result<(), CliError> {
        let Some(state) = self
            .sessions
            .get_mut(session)
            .filter(|state| state.replay_epoch == epoch && state.root.as_deref() == Some(root))
        else {
            return Ok(());
        };
        if let Some(item) = state.peer_messages.iter_mut().find(|item| item.id == event) {
            item.label = Some(label);
        }
        self.flush_peer_messages(session, false).await
    }

    pub(super) async fn finish_peer_facts(
        &mut self,
        session: &str,
        epoch: u64,
        root: &str,
        event: EventId,
        facts: thread_items::Facts,
    ) -> Result<(), CliError> {
        let Some(state) = self
            .sessions
            .get_mut(session)
            .filter(|state| state.replay_epoch == epoch && state.root.as_deref() == Some(root))
        else {
            return Ok(());
        };
        if let Some(item) = state.peer_messages.iter_mut().find(|item| item.id == event) {
            item.facts = Some(facts);
        }
        self.flush_peer_messages(session, false).await
    }

    pub(super) async fn flush_peer_messages(
        &mut self,
        session: &str,
        fallback: bool,
    ) -> Result<(), CliError> {
        loop {
            let Some(state) = self.sessions.get_mut(session) else {
                return Ok(());
            };
            let Some(front) = state.peer_messages.front() else {
                return Ok(());
            };
            if front.label.is_none() && front.facts.is_none() && !fallback {
                return Ok(());
            }
            let Some(item) = state.peer_messages.pop_front() else {
                return Ok(());
            };
            if let Some(event) = item.event {
                // A structured item. Without its facts (queue pressure or
                // shutdown) it shows with the closed defaults: no gateway
                // binding, and an agent's owner as private.
                let Some(route) = self.item_route(session) else {
                    continue;
                };
                let facts = item.facts.unwrap_or_default();
                let items = thread_items::items_for(&self.scope, &route, &event, &facts);
                self.send_items(session, items).await?;
                continue;
            }
            let label = item.label.unwrap_or_else(|| names::fallback(item.author));
            let text = format!("\n\n[{label}] {}\n\n", item.content);
            self.send(wire::session_update(
                session,
                wire::peer_text_chunk(&self.scope, &text, &item.id),
            ))
            .await?;
        }
    }
}
