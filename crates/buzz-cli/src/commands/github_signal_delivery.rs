//! Durable local outbox for opt-in PR snapshot notifications.

use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use buzz_sdk::{builders::build_message, ThreadRef};
use nostr::{Event, EventId, PublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{client::BuzzClient, error::CliError};

const MAX_STATE_BYTES: u64 = 64 * 1024;
/// The relay rejects events more than 900 seconds from its clock. A pending
/// event that is absent from the relay and older than this window plus clock
/// skew can never be stored, so it is re-signed instead of resent.
const STALE_PENDING_SECS: u64 = 900 + 60;
const FORUM_POST_KIND: u16 = 45001;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct State {
    binding: String,
    previous: Option<String>,
    pending: Option<Pending>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    key: String,
    event: Event,
}

pub(in crate::commands) struct Delivery<'a> {
    client: &'a BuzzClient,
    path: PathBuf,
    _lock: File,
    channel: Uuid,
    root: EventId,
    agent: PublicKey,
    state: State,
}

fn storage_error() -> CliError {
    CliError::Other("PR signal state is unavailable or invalid".into())
}

fn directory(path: &Path) -> &Path {
    path.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

impl<'a> Delivery<'a> {
    pub(in crate::commands) fn open(
        client: &'a BuzzClient,
        path: &Path,
        scope: &str,
        channel: Uuid,
        root: EventId,
        agent: PublicKey,
    ) -> Result<Self, CliError> {
        if agent == client.keys().public_key() {
            return Err(CliError::Usage(
                "PR signal sender and target must differ".into(),
            ));
        }
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_path)
            .map_err(|_| storage_error())?;
        fs2::FileExt::try_lock_exclusive(&lock)
            .map_err(|_| CliError::Conflict("PR signal state is in use".into()))?;
        let binding = hex::encode(Sha256::digest(
            json!([
                1,
                client.relay_url(),
                client.keys().public_key(),
                scope,
                channel,
                root,
                agent
            ])
            .to_string(),
        ));
        if path.metadata().is_ok_and(|metadata| !metadata.is_file()) {
            return Err(storage_error());
        }
        let state = match File::open(path) {
            Ok(file) if file.metadata().map_err(|_| storage_error())?.is_file() => {
                let mut bytes = Vec::new();
                file.take(MAX_STATE_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| storage_error())?;
                if bytes.len() as u64 > MAX_STATE_BYTES {
                    return Err(storage_error());
                }
                let state: State = serde_json::from_slice(&bytes).map_err(|_| storage_error())?;
                if state.binding != binding {
                    return Err(CliError::Usage(
                        "signal state belongs to another destination".into(),
                    ));
                }
                state
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => State {
                binding,
                previous: None,
                pending: None,
            },
            _ => return Err(storage_error()),
        };
        Ok(Self {
            client,
            path: path.to_owned(),
            _lock: lock,
            channel,
            root,
            agent,
            state,
        })
    }

    fn save(&self) -> Result<(), CliError> {
        let directory = directory(&self.path);
        let mut temporary =
            tempfile::NamedTempFile::new_in(directory).map_err(|_| storage_error())?;
        serde_json::to_writer(&mut temporary, &self.state).map_err(|_| storage_error())?;
        temporary.flush().map_err(|_| storage_error())?;
        temporary
            .as_file()
            .sync_all()
            .map_err(|_| storage_error())?;
        temporary.persist(&self.path).map_err(|_| storage_error())?;
        File::open(directory)
            .and_then(|directory| directory.sync_all())
            .map_err(|_| storage_error())
    }

    pub(in crate::commands) fn previous(&self) -> Option<&str> {
        self.state.previous.as_deref()
    }

    pub(in crate::commands) const THREAD_MESSAGE_KINDS: [u16; 3] = [9, 40002, 40008];

    async fn read_event(&self, id: EventId) -> Result<Option<Event>, CliError> {
        let raw = self
            .client
            .query(&json!({
                "kinds": Self::THREAD_MESSAGE_KINDS, "ids": [id], "#h": [self.channel],
                "limit": 1, "consistency": "strong",
            }))
            .await?;
        let events: Vec<Event> = serde_json::from_str(&raw).map_err(|_| storage_error())?;
        match events.as_slice() {
            [] => Ok(None),
            [event]
                if event.id == id
                    && Self::THREAD_MESSAGE_KINDS.contains(&event.kind.as_u16())
                    && event.verify().is_ok()
                    && buzz_sdk::extract_channel_id(event) == Some(self.channel) =>
            {
                Ok(Some(event.clone()))
            }
            _ => Err(CliError::Other("invalid PR signal relay readback".into())),
        }
    }

    /// Check the destination before signing and before every resend: a
    /// stream thread root in the bound channel, and an agent that can read and
    /// answer the mention there. Unreadable evidence fails closed.
    async fn validate_destination(&self) -> Result<(), CliError> {
        let Some(root) = self.read_event(self.root).await? else {
            if self.is_forum_post(self.root).await? {
                return Err(CliError::Usage(
                    "signal notifications require a stream thread; forum posts do not wake agents"
                        .into(),
                ));
            }
            return Err(CliError::NotFound("signal thread is unavailable".into()));
        };
        if buzz_core::nip10::parse_thread_markers(&root.tags)
            .resolve()
            .is_some()
        {
            return Err(CliError::Usage(
                "signal notification requires a thread root".into(),
            ));
        }
        if !crate::commands::paseo::posting_member(self.client, self.channel, self.agent).await? {
            return Err(CliError::Usage(
                "signal agent is not a posting member of the notification channel".into(),
            ));
        }
        Ok(())
    }

    async fn is_forum_post(&self, id: EventId) -> Result<bool, CliError> {
        let raw = self
            .client
            .query(&json!({
                "kinds": [FORUM_POST_KIND], "ids": [id], "#h": [self.channel],
                "limit": 1, "consistency": "strong",
            }))
            .await?;
        let events: Vec<Event> = serde_json::from_str(&raw).map_err(|_| storage_error())?;
        Ok(events.iter().any(|event| {
            event.id == id && event.kind.as_u16() == FORUM_POST_KIND && event.verify().is_ok()
        }))
    }

    /// Replace a pending event that the relay can no longer accept with a
    /// freshly signed copy of the same notification.
    fn refresh_pending(&mut self, pending: &Pending) -> Result<Event, CliError> {
        let tags = pending
            .event
            .tags
            .iter()
            .filter(|tag| tag.as_slice().first().map(String::as_str) != Some("auth"))
            .cloned();
        let event = self.client.sign_event(
            nostr::EventBuilder::new(pending.event.kind, &pending.event.content)
                .tags(tags)
                .allow_self_tagging(),
        )?;
        self.state.pending = Some(Pending {
            key: pending.key.clone(),
            event: event.clone(),
        });
        self.save()?;
        Ok(event)
    }

    pub(in crate::commands) async fn resume(
        &mut self,
        current: &str,
    ) -> Result<Option<EventId>, CliError> {
        let Some(pending) = self.state.pending.clone() else {
            return Ok(None);
        };
        let now = nostr::Timestamp::now().as_secs();
        if pending.event.pubkey != self.client.keys().public_key()
            || buzz_sdk::sharing::task::scope(&pending.event, self.agent, now).ok()
                != Some(buzz_sdk::sharing::task::Scope {
                    channel: self.channel,
                    root: self.root,
                })
        {
            return Err(storage_error());
        }
        let mut id = pending.event.id;
        if self.read_event(id).await?.is_none() {
            if pending.key != current {
                self.state.pending = None;
                self.save()?;
                return Ok(None);
            }
            self.validate_destination().await?;
            let event =
                if now.saturating_sub(pending.event.created_at.as_secs()) > STALE_PENDING_SECS {
                    self.refresh_pending(&pending)?
                } else {
                    pending.event.clone()
                };
            id = event.id;
            let raw = self.client.submit_event(event).await?;
            let response: Value = serde_json::from_str(&raw).map_err(|_| storage_error())?;
            if response["accepted"] != true || response["event_id"] != id.to_hex() {
                return Err(CliError::Other(format!(
                    "PR signal publish was not acknowledged: {}",
                    response["message"].as_str().unwrap_or("no relay message")
                )));
            }
        }
        self.state.previous = Some(pending.key);
        self.state.pending = None;
        self.save()?;
        Ok(Some(id))
    }

    pub(in crate::commands) async fn observe(
        &mut self,
        key: &str,
        snapshot: &Value,
    ) -> Result<Option<EventId>, CliError> {
        let content = format!(
            "PR or CI state changed. Review the current evidence.\n{}",
            json!({"repo":snapshot["repo"], "prs":snapshot["prs"]})
        );
        self.observe_message(key, &content).await
    }

    pub(in crate::commands) async fn observe_message(
        &mut self,
        key: &str,
        content: &str,
    ) -> Result<Option<EventId>, CliError> {
        self.validate_destination().await?;
        match self.previous() {
            Some(prior) if prior == key => return Ok(None),
            None => {
                self.state.previous = Some(key.into());
                self.save()?;
                return Ok(None);
            }
            Some(_) => {}
        }
        let builder = build_message(
            self.channel,
            content,
            Some(&ThreadRef {
                root_event_id: self.root,
                parent_event_id: self.root,
            }),
            &[&self.agent.to_hex()],
            false,
            &[],
            &[],
        )
        .map_err(|_| CliError::Usage("invalid PR signal thread destination".into()))?
        .tag(
            nostr::Tag::parse(["buzz-signal-id", &Uuid::new_v4().to_string()])
                .map_err(|_| storage_error())?,
        );
        self.state.pending = Some(Pending {
            key: key.into(),
            event: self.client.sign_event(builder)?,
        });
        self.save()?;
        self.resume(key).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    };

    use axum::{
        routing::{get, post},
        Json, Router,
    };
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

    /// A relay fixture that serves the destination root, a relay-signed
    /// roster, and records accepted writes. Toggles model lost writes,
    /// revoked membership, and an unreadable root.
    struct Relay {
        address: std::net::SocketAddr,
        writes: Arc<Mutex<Vec<Event>>>,
        root_visible: Arc<AtomicBool>,
        retain: Arc<AtomicBool>,
        member: Arc<AtomicBool>,
        posts: Arc<AtomicUsize>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Drop for Relay {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    async fn relay(channel: Uuid, root: Event, agent: PublicKey) -> Relay {
        let relay_keys = Keys::generate();
        let writes = Arc::new(Mutex::new(Vec::<Event>::new()));
        let root_visible = Arc::new(AtomicBool::new(true));
        let retain = Arc::new(AtomicBool::new(true));
        let member = Arc::new(AtomicBool::new(true));
        let (recorded, visible, is_member) = (writes.clone(), root_visible.clone(), member.clone());
        let posts = Arc::new(AtomicUsize::new(0));
        let (received, keep, posted) = (writes.clone(), retain.clone(), posts.clone());
        let relay_pubkey = relay_keys.public_key();
        let router = Router::new()
            .route(
                "/",
                get(move || async move { Json(json!({"self": relay_pubkey.to_hex()})) }),
            )
            .route(
                "/query",
                post(move |Json(filters): Json<Vec<Value>>| {
                    let (root, recorded) = (root.clone(), recorded.clone());
                    let (visible, is_member) = (visible.clone(), is_member.clone());
                    let relay_keys = relay_keys.clone();
                    async move {
                        let filter = &filters[0];
                        assert_eq!(filter["consistency"], "strong");
                        if filter["kinds"] == json!([39002]) {
                            assert_eq!(filter["#d"][0], channel.to_string());
                            let mut roster = EventBuilder::new(Kind::Custom(39002), "")
                                .tag(Tag::parse(["d", &channel.to_string()]).unwrap());
                            if is_member.load(Ordering::SeqCst) {
                                roster = roster.tag(
                                    Tag::parse(["p", &agent.to_hex(), "", "member"]).unwrap(),
                                );
                            }
                            return Json(vec![roster.sign_with_keys(&relay_keys).unwrap()]);
                        }
                        assert_eq!(filter["#h"][0], channel.to_string());
                        let kinds: Vec<u16> = serde_json::from_value(filter["kinds"].clone())
                            .unwrap();
                        let id = filter["ids"][0].as_str().unwrap();
                        let found = if id == root.id.to_hex() {
                            visible
                                .load(Ordering::SeqCst)
                                .then(|| root.clone())
                                .into_iter()
                                .collect::<Vec<_>>()
                        } else {
                            recorded
                                .lock()
                                .unwrap()
                                .iter()
                                .find(|event| id == event.id.to_hex())
                                .cloned()
                                .into_iter()
                                .collect()
                        };
                        Json(
                            found
                                .into_iter()
                                .filter(|event| kinds.contains(&event.kind.as_u16()))
                                .collect(),
                        )
                    }
                }),
            )
            .route(
                "/events",
                post(
                    move |headers: axum::http::HeaderMap, Json(event): Json<Event>| {
                        let (received, keep) = (received.clone(), keep.clone());
                        posted.fetch_add(1, Ordering::SeqCst);
                        async move {
                            assert!(headers.contains_key("authorization"));
                            assert!(event.verify().is_ok());
                            let id = event.id;
                            let stale = Timestamp::now()
                                .as_secs()
                                .saturating_sub(event.created_at.as_secs())
                                > 900;
                            if stale {
                                return Json(json!({"accepted":false, "event_id":id,
                                    "message":"invalid: event timestamp too far from server time"}));
                            }
                            if keep.load(Ordering::SeqCst) {
                                received.lock().unwrap().push(event);
                            }
                            Json(json!({"accepted":false, "event_id":id}))
                        }
                    },
                ),
            );
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
        Relay {
            address,
            writes,
            root_visible,
            retain,
            member,
            posts,
            server,
        }
    }

    fn root_event(signer: &Keys, channel: Uuid, kind: u16) -> Event {
        EventBuilder::new(Kind::Custom(kind), "Fixture PR thread")
            .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
            .sign_with_keys(signer)
            .unwrap()
    }

    #[tokio::test]
    async fn preserves_baseline_and_recovers_an_ambiguous_publish_without_resending() {
        let signer = Keys::generate();
        let agent = Keys::generate().public_key();
        let channel = Uuid::new_v4();
        let root = root_event(&signer, channel, 9);
        let root_id = root.id;
        let relay = relay(channel, root, agent).await;
        let writes = relay.writes.clone();
        let client = BuzzClient::new(
            format!("http://{}", relay.address),
            signer.clone(),
            None,
            None,
        )
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.json");
        let open = || Delivery::open(&client, &path, "fixture", channel, root_id, agent).unwrap();
        let mut state = open();
        let snapshot = json!({"repo":"example/fixture", "prs":[{"number":1}]});
        assert_eq!(state.observe("baseline", &snapshot).await.unwrap(), None);
        assert_eq!(state.observe("baseline", &snapshot).await.unwrap(), None);
        assert!(writes.lock().unwrap().is_empty());
        assert!(state.observe("changed", &snapshot).await.is_err());
        let event = writes.lock().unwrap()[0].clone();
        assert_eq!(event.pubkey, signer.public_key());
        assert_eq!(
            buzz_sdk::sharing::task::scope(&event, agent, Timestamp::now().as_secs()).unwrap(),
            buzz_sdk::sharing::task::Scope {
                channel,
                root: root_id
            }
        );
        drop(state);
        let mut state = open();
        assert_eq!(state.previous(), Some("baseline"));
        assert_eq!(state.resume("changed").await.unwrap(), Some(event.id));
        assert_eq!(state.previous(), Some("changed"));
        assert_eq!(state.observe("changed", &snapshot).await.unwrap(), None);
        assert_eq!(writes.lock().unwrap().len(), 1);
        assert!(state.observe("baseline", &snapshot).await.is_err());
        assert!(state.resume("baseline").await.unwrap().is_some());
        assert!(state.observe("changed", &snapshot).await.is_err());
        assert!(state.resume("changed").await.unwrap().is_some());
        {
            let writes = writes.lock().unwrap();
            assert_eq!(writes.len(), 3);
            assert_ne!(writes[0].id, writes[2].id);
        }

        relay.retain.store(false, Ordering::SeqCst);
        assert!(state.observe("pending", &snapshot).await.is_err());
        drop(state);
        let mut state = open();
        relay.root_visible.store(false, Ordering::SeqCst);
        assert!(state.resume("pending").await.is_err());
        assert!(state.state.pending.is_some());
        relay.root_visible.store(true, Ordering::SeqCst);
        relay.retain.store(true, Ordering::SeqCst);
        assert_eq!(state.resume("changed").await.unwrap(), None);
        assert!(state.state.pending.is_none());
        assert_eq!(writes.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_pending_event_past_the_relay_timestamp_window_is_resigned_once() {
        let signer = Keys::generate();
        let agent = Keys::generate().public_key();
        let channel = Uuid::new_v4();
        let root = root_event(&signer, channel, 9);
        let root_id = root.id;
        let relay = relay(channel, root, agent).await;
        let client = BuzzClient::new(
            format!("http://{}", relay.address),
            signer.clone(),
            None,
            None,
        )
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.json");
        let mut state = Delivery::open(&client, &path, "fixture", channel, root_id, agent).unwrap();
        let old = Timestamp::from(Timestamp::now().as_secs() - STALE_PENDING_SECS - 1);
        let stale = build_message(
            channel,
            "PR or CI state changed.",
            Some(&ThreadRef {
                root_event_id: root_id,
                parent_event_id: root_id,
            }),
            &[&agent.to_hex()],
            false,
            &[],
            &[],
        )
        .unwrap()
        .tag(Tag::parse(["buzz-signal-id", "fixture-signal"]).unwrap())
        .custom_created_at(old)
        .sign_with_keys(&signer)
        .unwrap();
        state.state.previous = Some("baseline".into());
        state.state.pending = Some(Pending {
            key: "changed".into(),
            event: stale.clone(),
        });
        state.save().unwrap();
        drop(state);

        let mut state = Delivery::open(&client, &path, "fixture", channel, root_id, agent).unwrap();
        // The fixture withholds the acknowledgement, so the first resend is
        // ambiguous; the refreshed event must already be durable.
        assert!(state.resume("changed").await.is_err());
        assert_eq!(relay.posts.load(Ordering::SeqCst), 1);
        let writes = relay.writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 1);
        let fresh = &writes[0];
        drop(state);
        let mut state = Delivery::open(&client, &path, "fixture", channel, root_id, agent).unwrap();
        assert_eq!(state.resume("changed").await.unwrap(), Some(fresh.id));
        assert_eq!(relay.posts.load(Ordering::SeqCst), 1);
        assert_ne!(fresh.id, stale.id);
        assert_eq!(fresh.content, stale.content);
        assert_eq!(fresh.tags, stale.tags);
        assert!(Timestamp::now().as_secs() - fresh.created_at.as_secs() < 60);
        assert_eq!(state.previous(), Some("changed"));
        assert!(state.state.pending.is_none());
        assert_eq!(state.resume("changed").await.unwrap(), None);
        assert_eq!(relay.writes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_non_member_agent_is_rejected_before_signing_or_resending() {
        let signer = Keys::generate();
        let agent = Keys::generate().public_key();
        let channel = Uuid::new_v4();
        let root = root_event(&signer, channel, 9);
        let root_id = root.id;
        let relay = relay(channel, root, agent).await;
        let client = BuzzClient::new(
            format!("http://{}", relay.address),
            signer.clone(),
            None,
            None,
        )
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.json");
        let mut state = Delivery::open(&client, &path, "fixture", channel, root_id, agent).unwrap();
        assert_eq!(state.observe_message("baseline", "x").await.unwrap(), None);

        relay.member.store(false, Ordering::SeqCst);
        let error = state.observe_message("changed", "x").await.unwrap_err();
        assert!(
            matches!(error, CliError::Usage(ref message) if message.contains("posting member"))
        );
        assert!(state.state.pending.is_none());
        assert!(relay.writes.lock().unwrap().is_empty());

        relay.member.store(true, Ordering::SeqCst);
        relay.retain.store(false, Ordering::SeqCst);
        assert!(state.observe_message("changed", "x").await.is_err());
        assert!(state.state.pending.is_some());
        relay.member.store(false, Ordering::SeqCst);
        relay.retain.store(true, Ordering::SeqCst);
        assert!(matches!(
            state.resume("changed").await.unwrap_err(),
            CliError::Usage(_)
        ));
        assert!(state.state.pending.is_some());
        assert!(relay.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_forum_post_destination_is_rejected_as_unsupported() {
        let signer = Keys::generate();
        let agent = Keys::generate().public_key();
        let channel = Uuid::new_v4();
        let root = root_event(&signer, channel, FORUM_POST_KIND);
        let root_id = root.id;
        let relay = relay(channel, root, agent).await;
        let client = BuzzClient::new(
            format!("http://{}", relay.address),
            signer.clone(),
            None,
            None,
        )
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.json");
        let mut state = Delivery::open(&client, &path, "fixture", channel, root_id, agent).unwrap();
        let error = state.observe_message("baseline", "x").await.unwrap_err();
        assert!(matches!(error, CliError::Usage(ref message) if message.contains("forum")));
        assert!(state.previous().is_none());

        relay.root_visible.store(false, Ordering::SeqCst);
        let error = state.observe_message("baseline", "x").await.unwrap_err();
        assert!(matches!(error, CliError::NotFound(_)));
        assert!(relay.writes.lock().unwrap().is_empty());
    }
}
