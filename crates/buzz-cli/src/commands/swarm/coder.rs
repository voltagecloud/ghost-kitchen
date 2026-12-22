//! Restricted client for the provider-side swarm tools. No caller-selected
//! owner, channel, thread, relay, manager or generic sign/publish operation.
use super::*;
pub use buzz_session_control::swarm::WorkerRole;
use buzz_session_control::swarm::{is_valid_title, Delegation};
use nostr::Keys;

/// One task submitted by a managed parent coder through `buzz-swarm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoderTask {
    /// Registered persona name or public key.
    pub persona: String,
    /// Self-contained task and expected result, at most 8192 bytes.
    pub brief: String,
    /// Optional explicit worker role (`builder`, `verifier`, or `research`).
    pub role: Option<WorkerRole>,
    /// Optional repository-relative paths owned/focused by this worker.
    pub owned_paths: Vec<String>,
}

/// A session-bound client. Constructed from the harness's sealed environment.
pub struct CoderSwarm {
    client: BuzzClient,
    auth: String,
    owner: PublicKey,
    manager: PublicKey,
    signer: Keys,
    channel: String,
    root: String,
}

/// A worker can send its result only to its assigned thread.
pub struct WorkerReply {
    client: BuzzClient,
    channel: String,
    root: String,
}

fn bound_client() -> Option<(WorkerReply, PublicKey, String)> {
    let get = |key| std::env::var(key).ok();
    let auth = get("BUZZ_AUTH_TAG")?;
    let keys = Keys::parse(&get("BUZZ_PRIVATE_KEY")?).ok()?;
    let owner = buzz_sdk::nip_oa::verify_auth_tag(&auth, &keys.public_key()).ok()?;
    let tag = buzz_sdk::nip_oa::parse_auth_tag(&auth).ok()?;
    let client = BuzzClient::new(
        crate::client::normalize_relay_url(&get("BUZZ_RELAY_URL")?),
        keys,
        Some(tag),
        Some(auth.clone()),
    )
    .ok()?;
    let channel = get("BUZZ_CODER_CHANNEL")?;
    let root = get("BUZZ_CODER_THREAD")?;
    if !is_canonical_uuid(&channel) || !is_hex_id(&root) {
        return None;
    }
    Some((
        WorkerReply {
            client,
            channel,
            root,
        },
        owner,
        auth,
    ))
}

impl WorkerReply {
    /// Load the worker binding supplied by the provider.
    pub fn from_env() -> Option<Self> {
        if std::env::var_os("BUZZ_CODER_SECRET").is_some() {
            return None;
        }
        PublicKey::from_hex(&std::env::var("BUZZ_CODER_VERIFY").ok()?).ok()?;
        Some(bound_client()?.0)
    }

    /// Post a signed result without exposing a general relay client.
    pub async fn reply(&self, text: String) -> Result<Value, String> {
        if text.trim().is_empty() || text.len() > 8192 {
            return Err("Send a nonempty reply of at most 8192 bytes.".into());
        }
        let builder = buzz_session_control::swarm::thread_reply(&self.channel, &self.root, &text)
            .map_err(|_| "Invalid worker reply".to_owned())?;
        let event = self.client.sign_event(builder).map_err(report)?;
        publish(&self.client, &event, "worker reply")
            .await
            .map_err(report)?;
        Ok(json!({"sent":event.id}))
    }
}

impl CoderSwarm {
    /// Read only trusted bootstrap values, never model-supplied tool inputs.
    pub fn from_env() -> Option<Self> {
        let get = |key| std::env::var(key).ok();
        let (
            WorkerReply {
                client,
                channel,
                root,
            },
            owner,
            auth,
        ) = bound_client()?;
        Some(Self {
            client,
            auth,
            owner,
            manager: PublicKey::from_hex(&get("BUZZ_CODER_MANAGER")?).ok()?,
            signer: Keys::parse(&get("BUZZ_CODER_SECRET")?).ok()?,
            channel,
            root,
        })
    }

    async fn control(&self, request: SwarmRequest) -> Result<Value, CliError> {
        request
            .validate_shape()
            .map_err(|e| CliError::Usage(e.to_string()))?;
        let body = Delegation {
            channel_id: self.channel.clone(),
            thread_root: self.root.clone(),
            request,
        };
        let content = serde_json::to_string(&body).map_err(|_| invalid())?;
        // Include a unique per-call nonce tag so rapid back-to-back calls
        // (such as polling multiple workers' status within the same second)
        // produce distinct event IDs and never collide on request_id.
        let nonce = uuid::Uuid::new_v4().to_string();
        let proof = EventBuilder::new(Kind::Custom(KIND), content)
            .tag(Tag::parse(["nonce", &nonce]).map_err(|_| invalid())?)
            .sign_with_keys(&self.signer)
            .map_err(|_| invalid())?;
        let now = proof.created_at;
        let envelope = Envelope::new(Op::Delegate, proof.id.to_hex(), json!(proof));
        // Nested signed JSON may expand considerably when escaped. Refuse
        // over-size batches before posting any of their roots to the channel.
        let batch_workers = match &body.request {
            SwarmRequest::Create(create) => Some(&create.workers[..]),
            SwarmRequest::AddWorkers(add) => Some(&add.workers[..]),
            _ => None,
        };
        if let Some(workers) = batch_workers {
            if serde_json::to_vec(&envelope).map_err(|_| invalid())?.len()
                > buzz_session_control::MAX_PLAINTEXT_BYTES
            {
                return Err(CliError::Usage(
                    "Worker batch too large. Split the tasks into smaller batches.".into(),
                ));
            }
            for worker in workers {
                publish(&self.client, &worker.trigger, &worker.roster_name).await?;
            }
        }
        // Allow the manager's bounded app inventory to finish on a cold
        // start. Keep the existing timeout for all other swarm operations.
        let budget = if matches!(body.request, SwarmRequest::ConnectorAccess {}) {
            Duration::from_secs(70)
        } else {
            MANAGER_CALL_BUDGET
        };
        send_control(
            &self.client,
            &ws_relay_url(self.client.relay_url())?,
            self.manager,
            envelope,
            Some(&self.auth),
            now,
            budget,
        )
        .await
    }

    /// Delegate within this exact conversation without exporting the Pod key.
    pub async fn handoff(
        &self,
        agent: String,
        from: String,
        message: String,
    ) -> Result<Value, String> {
        use crate::commands::agents::{incoming_task, submit_handoff};
        use buzz_sdk::sharing::task;
        let target = PublicKey::from_hex(&agent).map_err(|_| report(invalid()))?;
        let source = incoming_task(&self.client, &from).await.map_err(report)?;
        let now = Timestamp::now().as_secs();
        let sender = self.client.keys().public_key();
        let scope = task::scope(&source, sender, now).map_err(|_| report(invalid()))?;
        if scope.channel.to_string() != self.channel || scope.root.to_hex() != self.root {
            return Err(report(invalid()));
        }
        let builder =
            task::handoff(&source, sender, target, &message, now).map_err(|_| report(invalid()))?;
        let event = self.client.sign_event(builder).map_err(report)?;
        let signed = task::bind_session(event, self.client.keys(), &self.signer)
            .map_err(|_| report(invalid()))?;
        submit_handoff(&self.client, signed, target)
            .await
            .map_err(report)
    }

    /// Ask about this persona's automatic routes without starting a worker.
    pub async fn connector_access(&self) -> Result<Value, String> {
        self.control(SwarmRequest::ConnectorAccess {})
            .await
            .map_err(report)
    }

    /// List the same remote personas the owner CLI resolves by name.
    pub async fn personas(&self) -> Result<Value, String> {
        let catalog = load_owner_persona_catalog(&self.client, self.owner)
            .await
            .map_err(report)?;
        Ok(json!({"personas":catalog, "self":self.client.keys().public_key()}))
    }

    /// Start one batch of individually addressed workers on the parent thread
    /// using legacy `(persona, brief)` tuples with no explicit role or path scope.
    pub async fn spawn(
        &self,
        title: String,
        tasks: Vec<(String, String)>,
    ) -> Result<Value, String> {
        let scoped = tasks
            .into_iter()
            .map(|(persona, brief)| CoderTask {
                persona,
                brief,
                role: None,
                owned_paths: Vec::new(),
            })
            .collect();
        self.start(title, scoped).await.map_err(report)
    }

    /// Start one batch of individually addressed workers with optional explicit
    /// roles and disjoint `owned_paths`.
    pub async fn spawn_tasks(&self, title: String, tasks: Vec<CoderTask>) -> Result<Value, String> {
        self.start(title, tasks).await.map_err(report)
    }

    /// Append additional workers to one of this parent's active swarms.
    pub async fn add(&self, swarm_id: String, tasks: Vec<CoderTask>) -> Result<Value, String> {
        self.append(swarm_id, tasks).await.map_err(report)
    }

    fn validate_coder_tasks(tasks: &[CoderTask]) -> Result<Vec<ManifestWorker>, CliError> {
        if !(1..=8).contains(&tasks.len())
            || tasks.iter().any(|t| {
                t.persona.trim().is_empty()
                    || t.persona.len() > 128
                    || t.brief.trim().is_empty()
                    || t.brief.len() > 8192
            })
            || tasks.iter().map(|t| t.brief.len()).sum::<usize>() > 24000
        {
            return Err(invalid());
        }
        let mut manifest = Vec::with_capacity(tasks.len());
        let mut seen_writer_paths: Vec<Vec<String>> = Vec::new();
        for task in tasks {
            let owned_paths = normalize_owned_paths(&task.owned_paths)
                .map_err(|e| CliError::Usage(e.to_string()))?;
            let is_writer = task.role.is_none_or(WorkerRole::is_writer);
            if is_writer && !owned_paths.is_empty() {
                if seen_writer_paths
                    .iter()
                    .any(|prev| owned_paths_overlap(prev, &owned_paths))
                {
                    return Err(CliError::Usage(
                        "builder workers in the same swarm cannot claim overlapping owned_paths"
                            .into(),
                    ));
                }
                seen_writer_paths.push(owned_paths.clone());
            }
            manifest.push(ManifestWorker {
                persona: task.persona.clone(),
                brief: task.brief.clone(),
                roster_name: None,
                role: task.role,
                owned_paths,
            });
        }
        Ok(manifest)
    }

    async fn start(&self, title: String, tasks: Vec<CoderTask>) -> Result<Value, CliError> {
        if !is_valid_title(&title) {
            return Err(invalid());
        }
        let manifest = Self::validate_coder_tasks(&tasks)?;
        let resolved =
            resolve_and_assign_workers(&self.client, self.owner, &manifest, &BTreeSet::new())
                .await?;
        check_resolved_ownership(&resolved, &[])?;
        let swarm_id = uuid::Uuid::new_v4().to_string();
        let mut workers = Vec::with_capacity(resolved.len());
        for worker in resolved {
            let trigger = worker_trigger(
                &self.client,
                &self.channel,
                &swarm_id,
                &title,
                &worker.roster_name,
                worker.agent_pubkey,
                &worker.brief,
            )?;
            workers.push(WorkerSpec {
                roster_name: worker.roster_name,
                agent_pubkey: worker.agent_pubkey,
                trigger,
                role: worker.role,
                owned_paths: worker.owned_paths,
            });
        }
        let result = self
            .control(SwarmRequest::Create(CreateRequest {
                swarm_id: swarm_id.clone(),
                relay_url: ws_relay_url(self.client.relay_url())?,
                channel_id: self.channel.clone(),
                parent_thread_root: Some(self.root.clone()),
                title,
                max_concurrency: buzz_session_control::swarm::DEFAULT_MAX_CONCURRENCY,
                notify_mode: NotifyMode::Each,
                worker_inactivity_seconds: None,
                workers,
            }))
            .await;
        result.map_err(|err| {
            CliError::Other(format!(
                "swarm {swarm_id}: {}. Check status before retrying.",
                report(err)
            ))
        })
    }

    async fn append(&self, swarm_id: String, tasks: Vec<CoderTask>) -> Result<Value, CliError> {
        if !is_canonical_uuid(&swarm_id) {
            return Err(invalid());
        }
        let manifest = Self::validate_coder_tasks(&tasks)?;
        let current = self
            .control(SwarmRequest::Status {
                swarm_id: swarm_id.clone(),
            })
            .await?;
        let state = current["swarm"]["state"].as_str().unwrap_or("");
        let cancelling = current["swarm"]["cancel_requested"]
            .as_bool()
            .unwrap_or(false);
        if state != "active" || cancelling {
            return Err(CliError::Usage(
                "cannot add workers to a finished swarm; start a new swarm instead".into(),
            ));
        }
        let title = current["swarm"]["title"]
            .as_str()
            .unwrap_or("swarm")
            .to_owned();
        let existing_workers = current["swarm"]["workers"].as_array().map_or(0, Vec::len);
        if existing_workers + manifest.len() > buzz_session_control::swarm::MAX_WORKERS_HARD_CAP {
            return Err(CliError::Usage(format!(
                "adding these workers exceeds the maximum of {} workers per swarm",
                buzz_session_control::swarm::MAX_WORKERS_HARD_CAP
            )));
        }
        let existing_rosters: BTreeSet<String> = current["swarm"]["workers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| w["roster_name"].as_str().map(str::to_owned))
            .collect();
        let existing_writer_paths = active_writer_paths_from_status(&current);
        let resolved =
            resolve_and_assign_workers(&self.client, self.owner, &manifest, &existing_rosters)
                .await?;
        check_resolved_ownership(&resolved, &existing_writer_paths)?;
        let mut workers = Vec::with_capacity(resolved.len());
        for worker in resolved {
            let trigger = worker_trigger(
                &self.client,
                &self.channel,
                &swarm_id,
                &title,
                &worker.roster_name,
                worker.agent_pubkey,
                &worker.brief,
            )?;
            workers.push(WorkerSpec {
                roster_name: worker.roster_name,
                agent_pubkey: worker.agent_pubkey,
                trigger,
                role: worker.role,
                owned_paths: worker.owned_paths,
            });
        }
        let result = self
            .control(SwarmRequest::AddWorkers(AddWorkersRequest {
                swarm_id: swarm_id.clone(),
                workers,
            }))
            .await;
        result.map_err(|err| {
            CliError::Other(format!(
                "swarm {swarm_id}: {}. Check status before retrying.",
                report(err)
            ))
        })
    }

    /// Fetch coordinator state. With a roster name, read signed worker replies
    /// or send a follow-up to that specific running worker.
    pub async fn worker(
        &self,
        swarm_id: String,
        worker: Option<String>,
        message: Option<String>,
    ) -> Result<Value, String> {
        self.contact(swarm_id, worker, message)
            .await
            .map_err(report)
    }

    async fn contact(
        &self,
        swarm_id: String,
        worker: Option<String>,
        message: Option<String>,
    ) -> Result<Value, CliError> {
        let status = self.control(SwarmRequest::Status { swarm_id }).await?;
        let Some(name) = worker else {
            return if message.is_none() {
                Ok(status)
            } else {
                Err(invalid())
            };
        };
        let entry = status["swarm"]["workers"]
            .as_array()
            .and_then(|ws| ws.iter().find(|w| w["roster_name"] == name))
            .ok_or_else(invalid)?;
        let agent = PublicKey::from_hex(entry["agent_pubkey"].as_str().ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        let root = entry["thread_root"]
            .as_str()
            .filter(|s| is_hex_id(s))
            .ok_or_else(invalid)?;
        if let Some(text) = message {
            if entry["state"] != "running"
                || entry["stop_requested"] != false
                || text.trim().is_empty()
                || text.len() > 8192
            {
                return Err(invalid());
            }
            let builder = buzz_session_control::swarm::worker_message(
                &self.signer,
                &self.channel,
                root,
                agent,
                &text,
            )
            .map_err(|_| invalid())?;
            let event = self.client.sign_event(builder)?;
            publish(&self.client, &event, &name).await?;
            return Ok(json!({"sent":event.id}));
        }
        let raw = self.client.query(&json!({"kinds":[9,40002],"#h":[self.channel],"#e":[root],"authors":[agent],"limit":32})).await?;
        let events: Vec<Event> = serde_json::from_str(&raw).map_err(|_| invalid())?;
        let mut replies = Vec::new();
        for e in events
            .into_iter()
            .filter(|e| buzz_session_control::swarm::is_worker_reply(e, agent, &self.channel, root))
            .take(8)
        {
            replies.push(
                json!({"id":e.id,"content":e.content.chars().take(8192).collect::<String>()}),
            );
        }
        Ok(json!({"worker":entry,"replies":replies}))
    }

    /// Cancel this parent's worker or swarm, with manager-side scope checks.
    pub async fn cancel(&self, swarm_id: String, worker: Option<String>) -> Result<Value, String> {
        self.control(SwarmRequest::Cancel { swarm_id, worker })
            .await
            .map_err(report)
    }
}

fn invalid() -> CliError {
    CliError::Usage("Invalid worker, task size, or worker state".into())
}
fn report(err: CliError) -> String {
    match err {
        CliError::Usage(s) => s,
        CliError::Other(s)
            if s.starts_with("the Sandbox manager refused")
                || s.starts_with("swarm ")
                || s.starts_with("handoff ") =>
        {
            s
        }
        _ => "Could not confirm the swarm operation".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{ws::Message, State, WebSocketUpgrade},
        routing::{get, post},
        Json, Router,
    };
    use buzz_session_control::{build_reply, open_request, swarm::verified_message, Reply};
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct Relay {
        manager: Keys,
        parent: PublicKey,
        persona: PublicKey,
        owner: PublicKey,
        channel: String,
        events: Arc<Mutex<Vec<Event>>>,
        request_ids: Arc<Mutex<std::collections::BTreeSet<String>>>,
    }

    async fn control(State(relay): State<Relay>, ws: WebSocketUpgrade) -> axum::response::Response {
        ws.on_upgrade(move |mut ws| async move {
            let msg = |v: Value| Message::Text(v.to_string().into());
            ws.send(msg(json!(["AUTH", "local"]))).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.recv().await {
                let frame: Value = serde_json::from_str(&text).unwrap();
                let reply = match frame[0].as_str().unwrap() {
                    "AUTH" => json!(["OK", frame[1]["id"], true, ""]),
                    "REQ" => json!(["EOSE", frame[1]]),
                    "EVENT" => {
                        let event: Event = serde_json::from_value(frame[1].clone()).unwrap();
                        let opened = open_request(&event, &relay.manager).unwrap();
                        assert_eq!(opened.signer, relay.persona);
                        assert_eq!(opened.request.op, Op::Delegate);
                        assert_eq!(
                            buzz_sdk::nip_oa::verify_auth_tag(
                                &opened.auth_tag.unwrap(),
                                &opened.signer
                            )
                            .unwrap(),
                            relay.owner
                        );
                        let proof: Event = serde_json::from_value(opened.request.payload).unwrap();
                        proof.verify().unwrap();
                        assert_eq!(proof.pubkey, relay.parent);
                        assert_eq!(proof.id.to_hex(), opened.request.request_id);
                        assert!(
                            relay
                                .request_ids
                                .lock()
                                .unwrap()
                                .insert(opened.request.request_id.clone()),
                            "duplicate Op::Delegate request_id within the same second"
                        );
                        let scope: Delegation = serde_json::from_str(&proof.content).unwrap();
                        assert_eq!(scope.channel_id, relay.channel);
                        assert_eq!(scope.thread_root, "a".repeat(64));
                        scope.request.validate_shape().unwrap();
                        let status = if matches!(scope.request, SwarmRequest::ConnectorAccess {}) {
                            assert!(relay.events.lock().unwrap().is_empty());
                            json!({"ok":true,"status":"complete","verified_groups":[["HubSpot"]]})
                        } else {
                            let root = relay.events.lock().unwrap()[0].clone();
                            let (id, name) =
                                buzz_session_control::swarm::swarm_root_tag(&root).unwrap();
                            let mut workers_json = vec![json!({
                                "roster_name": name,
                                "agent_pubkey": relay.persona,
                                "thread_root": root.id,
                                "role": "builder",
                                "owned_paths": ["crates/a"],
                                "state": "running",
                                "stop_requested": false,
                            })];
                            match scope.request {
                                SwarmRequest::Create(c) => assert_eq!(c.workers[0].trigger, root),
                                SwarmRequest::Status { swarm_id } => assert_eq!(swarm_id, id),
                                SwarmRequest::AddWorkers(a) => {
                                    assert_eq!(a.swarm_id, id);
                                    for w in &a.workers {
                                        workers_json.push(json!({
                                            "roster_name": w.roster_name,
                                            "agent_pubkey": w.agent_pubkey,
                                            "thread_root": w.trigger.id,
                                            "role": w.role,
                                            "owned_paths": w.owned_paths,
                                            "state": "queued",
                                            "stop_requested": false,
                                        }));
                                    }
                                }
                                _ => panic!("unexpected operation"),
                            }
                            json!({"ok":true,"swarm":{"swarm_id":id, "title":"Review", "state":"active", "cancel_requested":false, "workers":workers_json}})
                        };
                        let reply = build_reply(
                            &relay.manager,
                            &relay.persona,
                            &event.id,
                            &Reply::done(opened.request.request_id, status),
                            Timestamp::now(),
                        )
                        .unwrap();
                        ws.send(msg(json!(["OK", event.id, true, ""])))
                            .await
                            .unwrap();
                        json!(["EVENT", "swarm-control", reply])
                    }
                    _ => panic!("unexpected frame"),
                };
                ws.send(msg(reply)).await.unwrap();
            }
        })
    }

    #[tokio::test]
    async fn provider_handoff_preserves_receiver_refusal_after_relay_acceptance() {
        let failure = signed_handoff_receipt("refused").await.unwrap_err();
        assert!(failure.contains("refused, see receipt"), "{failure}");
    }

    #[tokio::test]
    async fn provider_handoff_confirms_signed_pickup() {
        let response = signed_handoff_receipt("picked_up").await.unwrap();
        assert_eq!(response["status"], "picked_up");
        assert!(response["receipt"].is_string());
    }

    async fn signed_handoff_receipt(status: &'static str) -> Result<Value, String> {
        let owner = Keys::generate();
        let persona = Keys::generate();
        let receiver = Keys::generate();
        let target = receiver.public_key();
        let signer = Keys::generate();
        let key = signer.public_key();
        let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &persona.public_key(), "").unwrap();
        let channel = uuid::Uuid::new_v4().to_string();
        let root = EventBuilder::new(Kind::Custom(9), "delegate")
            .tag(Tag::parse(["h", &channel]).unwrap())
            .tag(Tag::public_key(persona.public_key()))
            .sign_with_keys(&owner)
            .unwrap();
        let from = root.id.to_hex();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = CoderSwarm {
            client: BuzzClient::new(
                format!("http://{}", listener.local_addr().unwrap()),
                persona,
                Some(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap()),
                Some(auth.clone()),
            )
            .unwrap(),
            auth,
            owner: owner.public_key(),
            manager: Keys::generate().public_key(),
            signer,
            channel: channel.clone(),
            root: from.clone(),
        };
        let app = Router::new()
            .route(
                "/events",
                post(move |Json(event): Json<Event>| async move {
                    assert_eq!(
                        buzz_sdk::sharing::task::session_key(&event, Timestamp::now().as_secs())
                            .unwrap(),
                        Some(key)
                    );
                    Json(json!({"accepted":true,"event_id":event.id}))
                }),
            )
            .route(
                "/query",
                post(move |Json(filters): Json<Vec<Value>>| {
                    let root = root.clone();
                    let receiver = receiver.clone();
                    let channel = channel.clone();
                    async move {
                        let Some(id) = filters[0]["#e"][0].as_str() else {
                            return Json(vec![root]);
                        };
                        Json(vec![EventBuilder::new(Kind::Custom(9), status)
                            .tag(Tag::parse(["h", &channel]).unwrap())
                            .tag(Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap())
                            .tag(Tag::parse(["e", id, "", "reply"]).unwrap())
                            .tag(Tag::parse(["buzz-handoff-status", status]).unwrap())
                            .sign_with_keys(&receiver)
                            .unwrap()])
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let result = client.handoff(target.to_hex(), from, "review".into()).await;
        server.abort();
        result
    }

    #[tokio::test]
    async fn swarm_coder_contacts_duplicate_and_reads_only_its_signed_replies() {
        let keys = Keys::generate();
        let owner = Keys::generate();
        let signer = Keys::generate();
        let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &keys.public_key(), "").unwrap();
        let tag = buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap();
        let relay = Relay {
            manager: Keys::generate(),
            parent: signer.public_key(),
            owner: owner.public_key(),
            persona: keys.public_key(),
            channel: uuid::Uuid::new_v4().to_string(),
            events: Arc::default(),
            request_ids: Arc::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = CoderSwarm {
            client: BuzzClient::new(
                format!("http://{}", listener.local_addr().unwrap()),
                keys.clone(),
                Some(tag),
                Some(auth.clone()),
            )
            .unwrap(),
            auth,
            owner: relay.owner,
            manager: relay.manager.public_key(),
            signer,
            channel: relay.channel.clone(),
            root: "a".repeat(64),
        };
        let app = Router::new()
            .route("/", get(control))
            .route(
                "/events",
                post(|State(r): State<Relay>, Json(e): Json<Event>| async move {
                    e.verify().unwrap();
                    r.events.lock().unwrap().push(e);
                    Json(json!({"accepted":true}))
                }),
            )
            .route(
                "/query",
                post(
                    |State(r): State<Relay>| async move { Json(r.events.lock().unwrap().clone()) },
                ),
            )
            .with_state(relay.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let task = |brief: String| (relay.persona.to_hex(), brief);
        assert!(client
            .spawn("Huge".into(), vec![task("\\".repeat(8000)); 3])
            .await
            .is_err());
        assert!(relay.events.lock().unwrap().is_empty());
        // Overlapping builder owned_paths fail locally before publishing anything.
        assert!(client
            .spawn_tasks(
                "Overlap".into(),
                vec![
                    CoderTask {
                        persona: relay.persona.to_hex(),
                        brief: "part 1".into(),
                        role: Some(WorkerRole::Builder),
                        owned_paths: vec!["crates/a".into()],
                    },
                    CoderTask {
                        persona: relay.persona.to_hex(),
                        brief: "part 2".into(),
                        role: Some(WorkerRole::Builder),
                        owned_paths: vec!["crates/a/src/lib.rs".into()],
                    },
                ],
            )
            .await
            .is_err());
        assert!(relay.events.lock().unwrap().is_empty());
        let access = client.connector_access().await.unwrap();
        assert_eq!(access["verified_groups"], json!([["HubSpot"]]));
        assert!(relay.events.lock().unwrap().is_empty());
        let status = client
            .spawn_tasks(
                "Review".into(),
                vec![CoderTask {
                    persona: relay.persona.to_hex(),
                    brief: "check".into(),
                    role: Some(WorkerRole::Builder),
                    owned_paths: vec!["crates/a".into()],
                }],
            )
            .await
            .unwrap();
        let id = status["swarm"]["swarm_id"].as_str().unwrap().to_owned();
        let name = status["swarm"]["workers"][0]["roster_name"]
            .as_str()
            .unwrap()
            .to_owned();
        let events_before_add = relay.events.lock().unwrap().len();
        // Adding a builder overlapping active `crates/a` fails before publishing a trigger.
        let overlap_add = client
            .add(
                id.clone(),
                vec![CoderTask {
                    persona: relay.persona.to_hex(),
                    brief: "duplicate edit".into(),
                    role: Some(WorkerRole::Builder),
                    owned_paths: vec!["crates/a/src/main.rs".into()],
                }],
            )
            .await
            .unwrap_err();
        assert!(
            overlap_add.contains("overlapping owned_paths"),
            "{overlap_add}"
        );
        assert_eq!(relay.events.lock().unwrap().len(), events_before_add);
        // Adding an independent verifier on `crates/a` plus a disjoint builder on `crates/b` succeeds.
        let added = client
            .add(
                id.clone(),
                vec![
                    CoderTask {
                        persona: relay.persona.to_hex(),
                        brief: "verify crates/a independently".into(),
                        role: Some(WorkerRole::Verifier),
                        owned_paths: vec!["crates/a".into()],
                    },
                    CoderTask {
                        persona: relay.persona.to_hex(),
                        brief: "build crates/b".into(),
                        role: Some(WorkerRole::Builder),
                        owned_paths: vec!["crates/b".into()],
                    },
                ],
            )
            .await
            .unwrap();
        assert_eq!(added["swarm"]["workers"].as_array().unwrap().len(), 3);
        assert_eq!(relay.events.lock().unwrap().len(), events_before_add + 2);
        let root = relay.events.lock().unwrap()[0].id.to_hex();
        let worker = WorkerReply {
            client: BuzzClient::new(
                client.client.relay_url().to_owned(),
                keys.clone(),
                Some(buzz_sdk::nip_oa::parse_auth_tag(&client.auth).unwrap()),
                Some(client.auth.clone()),
            )
            .unwrap(),
            channel: relay.channel.clone(),
            root: root.clone(),
        };
        let receipt = worker.reply("done".into()).await.unwrap();
        client
            .worker(id.clone(), Some(name.clone()), Some("more".into()))
            .await
            .unwrap();
        {
            let mut events = relay.events.lock().unwrap();
            let followup = events.last().unwrap().clone();
            assert_eq!(
                buzz_core::nip10::parse_thread_markers(&followup.tags).resolve(),
                Some((root.clone(), root.clone()))
            );
            assert!(verified_message(
                &followup,
                relay.parent,
                &relay.channel,
                &root,
                relay.persona
            ));
            let reply = |k: &Keys, thread: &str| {
                buzz_session_control::swarm::thread_reply(&relay.channel, thread, "unrelated")
                    .unwrap()
                    .sign_with_keys(k)
                    .unwrap()
            };
            events.push(reply(&keys, &"b".repeat(64)));
            events.push(reply(&Keys::generate(), &root));
            events.push(
                buzz_session_control::swarm::thread_reply(&relay.channel, &root, "Turn ended.")
                    .unwrap()
                    .tag(Tag::parse(["buzz-progress", "1"]).unwrap())
                    .sign_with_keys(&keys)
                    .unwrap(),
            );
        }
        let status = client.worker(id, Some(name), None).await.unwrap();
        assert_eq!(status["replies"].as_array().unwrap().len(), 1);
        assert_eq!(status["replies"][0]["content"], "done");
        assert_eq!(status["replies"][0]["id"], receipt["sent"]);
        server.abort();
    }

    #[tokio::test]
    async fn coder_add_refuses_hard_cap_before_publishing_triggers() {
        let keys = Keys::generate();
        let owner = Keys::generate();
        let signer = Keys::generate();
        let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &keys.public_key(), "").unwrap();
        let tag = buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap();
        let channel = uuid::Uuid::new_v4().to_string();
        let swarm_id = uuid::Uuid::new_v4().to_string();
        let manager = Keys::generate();
        let events: Arc<Mutex<Vec<Event>>> = Arc::default();
        let persona = keys.public_key();

        let status_workers: Vec<Value> = (1..=buzz_session_control::swarm::MAX_WORKERS_HARD_CAP)
            .map(|i| {
                json!({
                    "roster_name": format!("brokkr-{i}"),
                    "agent_pubkey": persona,
                    "thread_root": format!("{i:064x}"),
                    "state": "running",
                    "stop_requested": false,
                })
            })
            .collect();
        let ws_handler = {
            let manager = manager.clone();
            let swarm_id = swarm_id.clone();
            move |ws: WebSocketUpgrade| {
                let manager = manager.clone();
                let swarm_id = swarm_id.clone();
                let status_workers = status_workers.clone();
                async move {
                    ws.on_upgrade(move |mut ws| async move {
                        let msg = |v: Value| Message::Text(v.to_string().into());
                        ws.send(msg(json!(["AUTH", "local"]))).await.unwrap();
                        while let Some(Ok(Message::Text(text))) = ws.recv().await {
                            let frame: Value = serde_json::from_str(&text).unwrap();
                            let reply = match frame[0].as_str().unwrap() {
                                "AUTH" => json!(["OK", frame[1]["id"], true, ""]),
                                "REQ" => json!(["EOSE", frame[1]]),
                                "EVENT" => {
                                    let event: Event =
                                        serde_json::from_value(frame[1].clone()).unwrap();
                                    let opened = open_request(&event, &manager).unwrap();
                                    let proof: Event =
                                        serde_json::from_value(opened.request.payload).unwrap();
                                    let scope: Delegation =
                                        serde_json::from_str(&proof.content).unwrap();
                                    assert!(
                                        matches!(scope.request, SwarmRequest::Status { .. }),
                                        "expected Status only; AddWorkers must be rejected before control"
                                    );
                                    let status = json!({
                                        "ok": true,
                                        "swarm": {
                                            "swarm_id": swarm_id,
                                            "title": "Full",
                                            "state": "active",
                                            "cancel_requested": false,
                                            "workers": status_workers,
                                        }
                                    });
                                    let reply = build_reply(
                                        &manager,
                                        &persona,
                                        &event.id,
                                        &Reply::done(opened.request.request_id, status),
                                        Timestamp::now(),
                                    )
                                    .unwrap();
                                    ws.send(msg(json!(["OK", event.id, true, ""])))
                                        .await
                                        .unwrap();
                                    json!(["EVENT", "swarm-control", reply])
                                }
                                _ => panic!("unexpected frame"),
                            };
                            ws.send(msg(reply)).await.unwrap();
                        }
                    })
                }
            }
        };
        let events_post = events.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = CoderSwarm {
            client: BuzzClient::new(
                format!("http://{}", listener.local_addr().unwrap()),
                keys,
                Some(tag),
                Some(auth.clone()),
            )
            .unwrap(),
            auth,
            owner: owner.public_key(),
            manager: manager.public_key(),
            signer,
            channel,
            root: "a".repeat(64),
        };
        let app = Router::new().route("/", get(ws_handler)).route(
            "/events",
            post(move |Json(e): Json<Event>| {
                let events_post = events_post.clone();
                async move {
                    events_post.lock().unwrap().push(e);
                    Json(json!({"accepted": true}))
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let err = client
            .add(
                swarm_id,
                vec![CoderTask {
                    persona: persona.to_hex(),
                    brief: "33rd worker".into(),
                    role: Some(WorkerRole::Verifier),
                    owned_paths: Vec::new(),
                }],
            )
            .await
            .unwrap_err();
        assert!(err.contains("maximum of 32 workers"), "{err}");
        assert!(
            events.lock().unwrap().is_empty(),
            "hard-cap refusal must publish zero channel triggers"
        );
        server.abort();
    }

    #[test]
    fn active_writer_paths_retained_while_stop_requested_is_true() {
        let status = json!({
            "swarm": {
                "workers": [
                    {
                        "roster_name": "brokkr-1",
                        "role": "builder",
                        "owned_paths": ["crates/a"],
                        "state": "cancelled",
                        "stop_requested": true
                    },
                    {
                        "roster_name": "brokkr-2",
                        "role": "builder",
                        "owned_paths": ["crates/b"],
                        "state": "cancelled",
                        "stop_requested": false
                    }
                ]
            }
        });
        assert_eq!(
            active_writer_paths_from_status(&status),
            vec![vec!["crates/a".to_owned()]]
        );
    }
}
