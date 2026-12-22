//! Shared fixture for tests that drive the real queue-disposition handlers.
use super::*;
use nostr::{EventBuilder, Keys, Kind};

/// A signed exchange. The result can serve as the parent of another delegation.
pub(super) fn exchange(
    root: &Event,
    sender: &Keys,
    worker: &Keys,
    now: u64,
    expired_parent: bool,
) -> (Event, Event) {
    let handoff = task::handoff(
        root,
        sender.public_key(),
        worker.public_key(),
        "private-task",
        now,
    )
    .unwrap();
    let handoff = if expired_parent {
        let old = handoff
            .custom_created_at(Timestamp::from(now - 360))
            .sign_with_keys(sender)
            .unwrap();
        task::bind_session(old, sender, &Keys::generate()).unwrap()
    } else {
        handoff.sign_with_keys(sender).unwrap()
    };
    let result = task::complete(
        &handoff,
        worker.public_key(),
        "done",
        task::Completion::Reported,
        false,
        now,
    )
    .unwrap()
    .sign_with_keys(worker)
    .unwrap();
    (handoff, result)
}

pub(crate) struct Handoff {
    pub batch: crate::queue::FlushBatch,
    pub tasks: TaskTracker,
    client: Arc<Client>,
    lookup_server: tokio::task::JoinHandle<()>,
}

impl Drop for Handoff {
    fn drop(&mut self) {
        self.lookup_server.abort();
    }
}

impl Handoff {
    pub async fn prepare(acp: &mut crate::acp::AcpClient, directory: &std::path::Path) -> Self {
        let owner = Keys::generate();
        let sender = Keys::generate();
        let worker = Keys::generate();
        let channel = uuid::Uuid::new_v4();
        let root = EventBuilder::new(Kind::Custom(9), "task")
            .tags([
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::public_key(sender.public_key()),
            ])
            .sign_with_keys(&owner)
            .unwrap();
        let event = task::handoff(
            &root,
            sender.public_key(),
            worker.public_key(),
            "work",
            Timestamp::now().as_secs(),
        )
        .unwrap()
        .sign_with_keys(&sender)
        .unwrap();
        // Keep the return status unknown without making the queue tests wait
        // through the HTTP transport's jittered connection retries.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/query",
            axum::routing::post(|| async { axum::http::StatusCode::NOT_FOUND }),
        );
        let lookup_server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Arc::new(Client {
            keys: worker.clone(),
            auth: String::new(),
            relay: "ws://127.0.0.1:1".into(),
            manager: owner.public_key(),
            handoff_owner: None,
            scope: task::Scope {
                channel,
                root: root.id,
            },
            rest: crate::relay::RestClient {
                http: reqwest::Client::new(),
                base_url: format!("http://{address}"),
                keys: worker,
                auth_tag_json: None,
            },
            outbox: Arc::new(std::sync::Mutex::new(super::super::notices::Outbox::new(
                directory.to_owned(),
            ))),
            wake_receipt_path: super::super::notices::wake_receipt_path_for(directory),
            wake_state: Arc::default(),
            attributions: Arc::default(),
            turn_running: Arc::default(),
        });
        let batch = crate::queue::FlushBatch {
            channel_id: channel,
            scope: crate::scope::SessionScope::Thread {
                channel_id: channel,
                root_event_id: root.id.to_hex(),
            },
            events: vec![crate::queue::BatchEvent {
                event,
                prompt_tag: String::new(),
                received_at: std::time::Instant::now(),
                edit: None,
            }],
            cancelled_events: Vec::new(),
            cancel_reason: None,
        };
        let tasks = TaskTracker::new();
        let guard = Guard::begin(acp, Some(client.clone()), Some(&batch), tasks.clone()).unwrap();
        guard.reserve().await.unwrap();
        Self {
            batch,
            tasks,
            client,
            lookup_server,
        }
    }

    pub async fn resume_with_late_queue_marker(&self, acp: &mut crate::acp::AcpClient) {
        let guard = Guard::begin(
            acp,
            Some(self.client.clone()),
            Some(&self.batch),
            self.tasks.clone(),
        )
        .unwrap();
        guard.reserve().await.unwrap();
        // The prior result's async transition may run after the next dispatch.
        self.client
            .outbox
            .lock()
            .unwrap()
            .mark_queued(&[self.batch.events[0].event.id]);
    }

    pub async fn recover_abandoned(
        &self,
        queue: &crate::queue::EventQueue,
        pool: &crate::pool::AgentPool,
    ) {
        self.client.recover_abandoned(queue, pool).await;
    }

    pub async fn assert_terminal(&self, terminal: bool) {
        self.tasks.close();
        tokio::time::timeout(std::time::Duration::from_secs(5), self.tasks.wait())
            .await
            .unwrap();
        let mut outbox = self.client.outbox.lock().unwrap();
        let next = outbox.next(u64::MAX).unwrap();
        assert_eq!(
            next.is_some(),
            terminal,
            "only terminal batches release their live journal owner"
        );
        if let Some(due) = next {
            let record = due.record();
            assert!(record.phase == super::super::notices::Phase::Ready);
            assert_eq!(record.trigger, self.batch.events[0].event.id);
            assert_eq!(
                record.attempts, 0,
                "unavailable status lookup cannot spend publication eligibility"
            );
        }
    }
}
