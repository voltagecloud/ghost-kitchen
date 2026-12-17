//! Private NIP-JE delivery for a dedicated, bound job harness. The local
//! protocol only accepts observations. Keys, routing and scope stay in ACP.
//! This is agent-reported timing, never a trusted verification receipt.
use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{config::Config, job_env};
use anyhow::{ensure, Context, Result};
use buzz_sdk::job_events::{
    open_ack, outbox::Outbox, Body, ScopeGrant, ScopeIds, KIND, MAX_GRANT_LIFETIME_SECS,
};
use buzz_ws_client::{NostrWsConnection, RelayMessage};
use nostr::{Keys, PublicKey, Tag, Timestamp};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::Notify,
    task::{spawn_blocking, JoinSet},
    time::{sleep, timeout},
};

mod isolated;

const FRAME_LIMIT: u64 = 512;
const ACK_WINDOW: Duration = Duration::from_secs(10);

pub(super) fn launch_socket(
    config: &Config,
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<OsString>> {
    let socket = lookup(job_env::SOCKET);
    ensure!(
        socket.is_none() || (config.bound_session.is_some() && !config.deny_only),
        "job events require a bound developer session"
    );
    Ok(socket)
}

pub(super) fn start(
    config: &Config,
    chat_owner: Option<&str>,
    auth: Option<Tag>,
) -> Result<Option<JoinSet<()>>> {
    let Some((producer, listener)) =
        Producer::from_launch(config, chat_owner, |key| env::var_os(key))?
    else {
        return Ok(None);
    };
    let mut tasks = JoinSet::new();
    if let Some(reports) = isolated::bind(&producer)? {
        // An isolated launch accepts only the restricted, tools-side protocol.
        drop(listener);
        tasks.spawn(
            producer
                .clone()
                .listen_from(reports, Some(isolated::TOOLS_UID)),
        );
    } else {
        tasks.spawn(producer.clone().listen(listener));
    }
    tasks.spawn(producer.deliver(config.relay_url.clone(), auth));
    Ok(Some(tasks))
}

struct Producer {
    keys: Keys,
    grant: ScopeGrant,
    scope: ScopeIds,
    outbox: Mutex<Outbox>,
    wake: Notify,
    socket: PathBuf,
    // Keep the directory locked through the last in-flight blocking write.
    _lock: File,
}

impl Drop for Producer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}

impl Producer {
    fn from_launch(
        config: &Config,
        chat_owner: Option<&str>,
        lookup: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Option<(Arc<Self>, UnixListener)>> {
        let Some(path) = launch_socket(config, &lookup)? else {
            return Ok(None);
        };
        // A controller pin only changes the expected NIP-JE signer. The
        // launch still needs its own valid chat identity, independent of the grant.
        let chat_owner =
            PublicKey::from_hex(chat_owner.context("job events require a launch owner")?)?;
        chat_owner.xonly().context("invalid launch owner")?;
        let controller = match lookup(job_env::OWNER) {
            Some(value) => PublicKey::from_hex(value.to_str().context("invalid job event owner")?)
                .context("invalid job event owner")?,
            None => chat_owner,
        };
        let scope = lookup(job_env::SCOPE).context("missing job event scope")?;
        let scope = serde_json::from_slice(scope.as_encoded_bytes())
            .map_err(|_| anyhow::anyhow!("invalid job event scope"))?;
        let grant = lookup(job_env::GRANT).context("missing job event grant")?;
        let tag: Vec<String> = serde_json::from_slice(grant.as_encoded_bytes())
            .map_err(|_| anyhow::anyhow!("invalid job event grant"))?;
        Self::open(Path::new(&path), &config.keys, controller, scope, &tag).map(Some)
    }

    fn open(
        socket: &Path,
        keys: &Keys,
        owner: PublicKey,
        scope: ScopeIds,
        tag: &[String],
    ) -> Result<(Arc<Self>, UnixListener)> {
        let grant = ScopeGrant::from_tag(tag, &keys.public_key())?;
        let now = Timestamp::now().as_secs();
        grant.check_live(now)?;
        ensure!(
            grant.expires_at - now <= MAX_GRANT_LIFETIME_SECS,
            "job grant too long"
        );
        ensure!(
            grant.owner == owner && grant.ids_for(&scope.project).as_ref() == Some(&scope),
            "job grant does not match launch"
        );

        let dir = socket.parent().context("missing job directory")?;
        ensure!(
            socket.is_absolute()
                && dir.canonicalize()? == dir
                && socket.extension().is_some_and(|ext| ext == "sock"),
            "expected an absolute .sock path in a private job directory"
        );
        let lock = File::open(dir)?;
        let meta = lock.metadata()?;
        ensure!(
            meta.is_dir()
                && meta.uid() == nix::unistd::Uid::effective().as_raw()
                && meta.mode() & 0o077 == 0,
            "job directory must be private"
        );
        fs2::FileExt::try_lock_exclusive(&lock).context("job directory in use")?;

        // The SDK journal only contains project and sequence. Partition it by
        // the entire launch identity, stable across renewals of the same grant.
        let identity = serde_json::to_vec(&(owner, grant.producer, &scope))?;
        let name = hex::encode(Sha256::digest(identity));
        let path = dir.join(format!("{name}.json"));
        for file in [&path, &path.with_extension("tmp")] {
            if let Ok(m) = file.symlink_metadata() {
                ensure!(
                    m.is_file() && m.nlink() == 1 && m.uid() == meta.uid(),
                    "unsafe job journal"
                );
            }
        }
        let outbox = Outbox::open(path)?;
        if let Ok(m) = socket.symlink_metadata() {
            ensure!(m.file_type().is_socket(), "unexpected file at job socket");
            fs::remove_file(socket)?;
        }
        let listener = UnixListener::bind(socket)?;
        fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
        Ok((
            Arc::new(Self {
                keys: keys.clone(),
                grant,
                scope,
                outbox: Mutex::new(outbox),
                wake: Notify::new(),
                socket: socket.into(),
                _lock: lock,
            }),
            listener,
        ))
    }

    // Keep fsync and batch signing off the harness executor.
    async fn journal<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&Self, &mut Outbox) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let producer = self.clone();
        spawn_blocking(move || {
            let mut outbox = producer
                .outbox
                .lock()
                .map_err(|_| anyhow::anyhow!("job journal poisoned"))?;
            f(&producer, &mut outbox)
        })
        .await?
    }

    async fn accept(
        self: &Arc<Self>,
        mut stream: UnixStream,
        tools_uid: Option<u32>,
    ) -> Result<()> {
        let bodies = timeout(Duration::from_millis(250), async {
            let challenge = if let Some(uid) = tools_uid {
                ensure!(stream.peer_cred()?.uid() == uid, "wrong sender");
                self.grant.check_live(Timestamp::now().as_secs())?;
                let nonce = uuid::Uuid::new_v4().simple().to_string();
                stream.write_all(nonce.as_bytes()).await?;
                Some(nonce)
            } else {
                None
            };
            let mut frame = Vec::new();
            (&mut stream)
                .take(FRAME_LIMIT + 1)
                .read_to_end(&mut frame)
                .await?;
            ensure!(
                frame.len() <= FRAME_LIMIT as usize
                    && frame.pop() == Some(b'\n')
                    && !frame.contains(&b'\n'),
                "invalid frame"
            );
            if let Some(nonce) = challenge {
                let report = frame
                    .strip_prefix(nonce.as_bytes())
                    .context("stale frame")?;
                isolated::parse(report)
            } else {
                Ok(vec![serde_json::from_slice(&frame)?])
            }
        })
        .await??;
        for body in &bodies {
            if let Body::RunnerResult(result) = body {
                ensure!(
                    matches!(result.runner.as_str(), "cargo" | "go" | "heavy" | "worker"),
                    "unknown runner"
                );
            }
        }
        self.journal(move |p, outbox| {
            p.grant.check_live(Timestamp::now().as_secs())?;
            outbox.enqueue_batch(&p.grant, &p.scope.project, bodies)?;
            Ok(())
        })
        .await?;
        self.wake.notify_one();
        stream.write_all(b"OK\n").await?;
        stream.shutdown().await?;
        Ok(())
    }

    async fn listen(self: Arc<Self>, listener: UnixListener) {
        self.listen_from(listener, None).await;
    }

    async fn listen_from(self: Arc<Self>, listener: UnixListener, tools_uid: Option<u32>) {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    // One bounded frame per connection. Never log client bytes.
                    if self.accept(stream, tools_uid).await.is_err() {
                        tracing::warn!("job observation not confirmed");
                    }
                }
                Err(_) => sleep(Duration::from_secs(1)).await,
            }
        }
    }

    async fn deliver(self: Arc<Self>, url: String, auth: Option<Tag>) {
        while self.grant.check_live(Timestamp::now().as_secs()).is_ok() {
            match self
                .journal(|p, outbox| {
                    if outbox.pending() == 0 {
                        return Ok(None);
                    }
                    let due = outbox.due_events(&p.keys, &p.grant, Timestamp::now().as_secs())?;
                    ensure!(due.unbuildable.is_empty(), "unbuildable job event");
                    Ok(Some(due.events))
                })
                .await
            {
                Ok(None) => self.wake.notified().await,
                Ok(Some(events)) if !events.is_empty() => {
                    if !matches!(
                        timeout(ACK_WINDOW, self.publish(&url, auth.as_ref(), events)).await,
                        Ok(Ok(()))
                    ) {
                        tracing::warn!(
                            "job delivery incomplete, retaining unacknowledged observations"
                        );
                    }
                }
                Ok(Some(_)) | Err(_) => {
                    tokio::select! {
                        _ = self.wake.notified() => (),
                        _ = sleep(Duration::from_secs(1)) => (),
                    }
                }
            }
        }
    }

    async fn publish(
        self: &Arc<Self>,
        url: &str,
        auth: Option<&Tag>,
        events: Vec<(u64, nostr::Event)>,
    ) -> Result<()> {
        let mut relay = NostrWsConnection::connect_authenticated(url, &self.keys, auth).await?;
        relay
            .send_raw(&json!(["REQ", "jobs", {"kinds":[KIND],"#p":[self.grant.producer.to_hex()]}]))
            .await?;
        ensure!(
            matches!(relay.next_event(ACK_WINDOW).await?, RelayMessage::Eose{subscription_id} if subscription_id == "jobs"),
            "missing job subscription"
        );
        let mut pending = std::collections::HashMap::new();
        for (seq, event) in events {
            self.grant.check_live(Timestamp::now().as_secs())?;
            pending.insert(seq, event.id);
            relay.send_raw(&json!(["EVENT", event])).await?;
            crate::observer::pod_event_counters().record_job_event_published();
        }
        while !pending.is_empty() {
            match relay.next_event(ACK_WINDOW).await? {
                RelayMessage::Event {
                    subscription_id,
                    event,
                } if subscription_id == "jobs" => {
                    let Ok((proof, ack)) = open_ack(
                        &self.keys,
                        &self.grant.owner,
                        &event,
                        Timestamp::now().as_secs(),
                    ) else {
                        continue;
                    };
                    // A relay OK and an owner's receipt for a different
                    // attempt with the same sequence are both insufficient.
                    if ack.scope == self.scope
                        && pending
                            .get(&ack.seq)
                            .is_some_and(|id| Some(*id) == proof.ack_of)
                    {
                        pending.remove(&ack.seq);
                        self.journal(move |_, outbox| Ok(outbox.acknowledge(&proof, &ack)?))
                            .await?;
                    }
                }
                RelayMessage::Closed { .. } => anyhow::bail!("job subscription closed"),
                _ => (),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
