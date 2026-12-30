//! Private NIP-JE delivery for a dedicated, bound job harness. The local
//! protocol only accepts observations. Keys, routing and scope stay in ACP.
//! This is agent-reported timing, never a trusted verification receipt.
use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::Read,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use crate::{config::Config, job_env};
use anyhow::{bail, ensure, Context, Result};
use buzz_sdk::job_events::{
    open_ack,
    outbox::{Outbox, PendingObservation},
    Body, ScopeGrant, ScopeIds, KIND, MAX_GRANT_LIFETIME_SECS,
};
use buzz_ws_client::{NostrWsConnection, RelayMessage};
use nostr::{Keys, PublicKey, Tag, Timestamp};
use reqwest::header::{HeaderValue, AUTHORIZATION};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{Notify, Semaphore},
    task::{spawn_blocking, JoinSet},
    time::{sleep, timeout},
};
use url::Url;
use zeroize::Zeroizing;

mod isolated;
mod usage;
pub(super) use usage::UsageSink;

const FRAME_LIMIT: u64 = 512;
const ACK_WINDOW: Duration = Duration::from_secs(10);
const MIN_DELIVERY_BACKOFF: Duration = Duration::from_secs(1);
const MAX_DELIVERY_BACKOFF: Duration = Duration::from_secs(30);
const MAX_INGEST_URL_BYTES: usize = 2048;
const MAX_INGEST_TOKEN_BYTES: u64 = 4096;
// Match the controller's per-request limit even when a journal reopens full.
const MAX_HTTP_EVENTS: usize = 256;
const MAX_HTTP_REPLY_BYTES: usize = 64 * 1024;

fn max_concurrent_accepts() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .saturating_mul(4)
        .max(64)
}

pub(super) struct JobEventsHandle {
    producer: Arc<Producer>,
    tasks: JoinSet<()>,
}

impl JobEventsHandle {
    /// Give pending outbox observations a bounded window to flush and receive
    /// owner receipts before tearing down the harness.
    pub(super) async fn drain(mut self, budget: Duration) -> Result<()> {
        self.producer.wake.notify_one();
        let deadline = tokio::time::Instant::now() + budget;
        while tokio::time::Instant::now() < deadline {
            let pending = match tokio::time::timeout_at(
                deadline,
                self.producer.journal(|_, outbox| Ok(outbox.pending())),
            )
            .await
            {
                Ok(Ok(count)) => count,
                Ok(Err(_)) | Err(_) => break,
            };
            if pending == 0 {
                break;
            }
            if tokio::time::timeout_at(deadline, self.producer.drained.notified())
                .await
                .is_err()
            {
                break;
            }
        }
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
        ensure!(
            self.producer.usage_failure.get().is_none(),
            "job turn usage was not journaled"
        );
        Ok(())
    }
}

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
) -> Result<Option<JobEventsHandle>> {
    let Some((producer, listener)) =
        Producer::from_launch(config, chat_owner, |key| env::var_os(key))?
    else {
        return Ok(None);
    };
    let mut tasks = JoinSet::new();
    if let Some((reports, isolated_path)) = isolated::bind(&producer)? {
        let _ = producer.isolated_socket.set(isolated_path);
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
    tasks.spawn(producer.clone().deliver(config.relay_url.clone(), auth));
    Ok(Some(JobEventsHandle { producer, tasks }))
}

enum HttpAuth {
    TokenFile(PathBuf),
    InlineToken(Zeroizing<String>),
}

impl HttpAuth {
    async fn load_token(&self) -> Result<Zeroizing<String>> {
        match self {
            HttpAuth::TokenFile(path) => {
                let path = path.clone();
                spawn_blocking(move || read_private_token(&path))
                    .await
                    .context("reading job ingest token file")?
            }
            HttpAuth::InlineToken(token) => Ok(token.clone()),
        }
    }
}

struct HttpIngest {
    url: String,
    auth: HttpAuth,
    repository: Option<String>,
    client: reqwest::Client,
}

#[derive(Serialize)]
struct HttpIngestBatch {
    events: Vec<HttpIngestEvent>,
}

#[derive(Serialize)]
struct HttpIngestEvent {
    scope: HttpIngestScope,
    seq: u64,
    kind: &'static str,
    payload: Body,
    observed_at: String,
}

#[derive(Serialize)]
struct HttpIngestScope {
    kitchen: String,
    run: String,
    session: String,
    attempt: String,
    project: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository: Option<String>,
}

#[derive(Deserialize)]
struct HttpIngestReply {
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    acked_seqs: Option<Vec<u64>>,
}

fn parse_ingest_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= MAX_INGEST_URL_BYTES
            && !trimmed
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control()),
        "invalid job event ingest URL"
    );
    let parsed = Url::parse(trimmed).context("invalid job event ingest URL")?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.fragment().is_none(),
        "job event ingest URL must be http(s) without credentials or fragment"
    );
    Ok(trimmed.to_owned())
}

/// Read an owner- or group-private token file (`0400`, `0440`, or `0600`).
/// Allows same-directory relative symlinks (such as kubelet's `..data/token`
/// Secret projection) while refusing world-readable, group-writable, or
/// directory-escaping paths.
fn read_private_token(path: &Path) -> Result<Zeroizing<String>> {
    let lmeta = path
        .symlink_metadata()
        .with_context(|| format!("inspecting job ingest token file {}", path.display()))?;
    if lmeta.file_type().is_symlink() {
        let target = fs::read_link(path)
            .with_context(|| format!("reading job ingest token symlink {}", path.display()))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .context("job ingest token symlink has no parent directory")?;
        let canon_parent = fs::canonicalize(parent)
            .with_context(|| format!("resolving parent dir {}", parent.display()))?;
        let canon_target = fs::canonicalize(path)
            .with_context(|| format!("resolving job ingest token symlink {}", path.display()))?;
        ensure!(
            target.is_relative() && canon_target.starts_with(&canon_parent),
            "job ingest token symlink must stay within its mount directory"
        );
    } else {
        ensure!(
            lmeta.is_file() && matches!(lmeta.mode() & 0o7777, 0o400 | 0o440 | 0o600),
            "job ingest token file must be a regular 0400/0440/0600 file"
        );
    }
    let file = File::open(path)
        .with_context(|| format!("opening job ingest token file {}", path.display()))?;
    let fmeta = file
        .metadata()
        .with_context(|| format!("inspecting opened job ingest token file {}", path.display()))?;
    let identity_ok = if lmeta.file_type().is_symlink() {
        true
    } else {
        fmeta.dev() == lmeta.dev() && fmeta.ino() == lmeta.ino() && fmeta.uid() == lmeta.uid()
    };
    ensure!(
        fmeta.is_file() && identity_ok && matches!(fmeta.mode() & 0o7777, 0o400 | 0o440 | 0o600),
        "job ingest token file changed or has unsafe permissions"
    );
    let mut raw = Zeroizing::new(String::new());
    file.take(MAX_INGEST_TOKEN_BYTES + 1)
        .read_to_string(&mut raw)
        .with_context(|| format!("reading job ingest token file {}", path.display()))?;
    ensure!(
        raw.len() as u64 <= MAX_INGEST_TOKEN_BYTES,
        "job ingest token file exceeds maximum size"
    );
    let trimmed = Zeroizing::new(raw.trim().to_owned());
    ensure!(!trimmed.is_empty(), "job ingest token file is empty");
    Ok(trimmed)
}

struct Producer {
    keys: Keys,
    grant: Option<ScopeGrant>,
    scope: ScopeIds,
    http_ingest: Option<HttpIngest>,
    expires_at: u64,
    outbox: Mutex<Outbox>,
    usage_failure: std::sync::OnceLock<()>,
    wake: Notify,
    drained: Notify,
    socket: PathBuf,
    isolated_socket: OnceLock<PathBuf>,
    // Keep the directory locked through the last in-flight blocking write.
    _lock: File,
}

impl Drop for Producer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
        if let Some(path) = self.isolated_socket.get() {
            let _ = fs::remove_file(path);
        }
    }
}

impl Producer {
    fn check_live(&self, now: u64) -> Result<()> {
        if let Some(grant) = &self.grant {
            grant.check_live(now)?;
        } else {
            ensure!(now < self.expires_at, "job ingest session expired");
        }
        Ok(())
    }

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

        let raw_ingest_url = lookup(job_env::INGEST_URL);
        let raw_token_file = lookup(job_env::INGEST_TOKEN_FILE);
        let raw_token = lookup(job_env::INGEST_TOKEN);
        let http_ingest = match raw_ingest_url {
            Some(url_os) => {
                let url_str = url_os.to_str().context("invalid job event ingest URL")?;
                let url = parse_ingest_url(url_str)?;
                let auth = if let Some(file_os) = raw_token_file {
                    ensure!(
                        !file_os.is_empty(),
                        "empty job event ingest token file path"
                    );
                    let token_path = PathBuf::from(file_os);
                    // Fail closed at startup if the mounted token file is unreadable or empty.
                    let _ = read_private_token(&token_path)?;
                    HttpAuth::TokenFile(token_path)
                } else if let Some(tok_os) = raw_token {
                    let tok_str = tok_os
                        .to_str()
                        .context("invalid job event ingest token")?
                        .trim();
                    ensure!(
                        !tok_str.is_empty() && (tok_str.len() as u64) <= MAX_INGEST_TOKEN_BYTES,
                        "invalid job event ingest token"
                    );
                    HttpAuth::InlineToken(Zeroizing::new(tok_str.to_owned()))
                } else {
                    bail!(
                        "BUZZ_JOB_EVENT_INGEST_URL requires BUZZ_JOB_EVENT_INGEST_TOKEN_FILE or BUZZ_JOB_EVENT_INGEST_TOKEN"
                    );
                };
                let repository = match lookup(job_env::REPOSITORY) {
                    Some(repo_os) => {
                        let repo = repo_os
                            .to_str()
                            .context("invalid job event repository")?
                            .trim();
                        ensure!(!repo.is_empty(), "empty job event repository");
                        Some(repo.to_owned())
                    }
                    None => None,
                };
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(ACK_WINDOW)
                    .build()
                    .context("building job event HTTP ingest client")?;
                Some(HttpIngest {
                    url,
                    auth,
                    repository,
                    client,
                })
            }
            None => {
                ensure!(
                    raw_token_file.is_none() && raw_token.is_none(),
                    "job event ingest token requires BUZZ_JOB_EVENT_INGEST_URL"
                );
                None
            }
        };

        let scope = lookup(job_env::SCOPE).context("missing job event scope")?;
        let scope: ScopeIds = serde_json::from_slice(scope.as_encoded_bytes())
            .map_err(|_| anyhow::anyhow!("invalid job event scope"))?;
        scope
            .validate()
            .map_err(|_| anyhow::anyhow!("invalid job event scope"))?;

        let raw_owner = lookup(job_env::OWNER);
        let raw_grant = lookup(job_env::GRANT);
        match (http_ingest, raw_owner, raw_grant) {
            (Some(http_ingest), None, None) => {
                Self::open_http(Path::new(&path), &config.keys, scope, http_ingest).map(Some)
            }
            (http_ingest, raw_owner, raw_grant) => {
                let controller = match raw_owner {
                    Some(value) => {
                        PublicKey::from_hex(value.to_str().context("invalid job event owner")?)
                            .context("invalid job event owner")?
                    }
                    None => chat_owner,
                };
                let grant = raw_grant.context("missing job event grant")?;
                let tag: Vec<String> = serde_json::from_slice(grant.as_encoded_bytes())
                    .map_err(|_| anyhow::anyhow!("invalid job event grant"))?;
                Self::open_with_transport(
                    Path::new(&path),
                    &config.keys,
                    controller,
                    scope,
                    &tag,
                    http_ingest,
                )
                .map(Some)
            }
        }
    }

    #[cfg(test)]
    fn open(
        socket: &Path,
        keys: &Keys,
        owner: PublicKey,
        scope: ScopeIds,
        tag: &[String],
    ) -> Result<(Arc<Self>, UnixListener)> {
        Self::open_with_transport(socket, keys, owner, scope, tag, None)
    }

    fn open_with_transport(
        socket: &Path,
        keys: &Keys,
        owner: PublicKey,
        scope: ScopeIds,
        tag: &[String],
        http_ingest: Option<HttpIngest>,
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
        let expires_at = grant.expires_at;
        // The SDK journal only contains project and sequence. Partition it by
        // the entire launch identity, stable across renewals of the same grant.
        let identity = serde_json::to_vec(&(owner, grant.producer, &scope))?;
        Self::open_journal(
            socket,
            keys,
            Some(grant),
            scope,
            http_ingest,
            expires_at,
            &identity,
        )
    }

    fn open_http(
        socket: &Path,
        keys: &Keys,
        scope: ScopeIds,
        http_ingest: HttpIngest,
    ) -> Result<(Arc<Self>, UnixListener)> {
        scope.validate()?;
        let expires_at = Timestamp::now()
            .as_secs()
            .saturating_add(MAX_GRANT_LIFETIME_SECS);
        let identity = serde_json::to_vec(&(
            "http-ingest-v1",
            keys.public_key(),
            &scope,
            &http_ingest.url,
        ))?;
        Self::open_journal(
            socket,
            keys,
            None,
            scope,
            Some(http_ingest),
            expires_at,
            &identity,
        )
    }

    fn open_journal(
        socket: &Path,
        keys: &Keys,
        grant: Option<ScopeGrant>,
        scope: ScopeIds,
        http_ingest: Option<HttpIngest>,
        expires_at: u64,
        identity: &[u8],
    ) -> Result<(Arc<Self>, UnixListener)> {
        let dir = socket.parent().context("missing job directory")?;
        ensure!(
            socket.is_absolute() && socket.extension().is_some_and(|ext| ext == "sock"),
            "expected an absolute .sock path in a private job directory"
        );
        // On a fresh Pod-local emptyDir (e.g. /run/buzz-job), create the private
        // subdirectory with mode 0700 (never grants group/other bits regardless of
        // umask, avoiding any process-wide umask mutation) and clear any setgid bit.
        if !dir.try_exists()? {
            let parent = dir.parent().context("missing job parent directory")?;
            ensure!(
                parent.canonicalize()? == parent,
                "expected an absolute .sock path in a private job directory"
            );
            match fs::DirBuilder::new().mode(0o700).create(dir) {
                Ok(()) => {
                    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        ensure!(
            dir.canonicalize()? == dir,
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

        let name = hex::encode(Sha256::digest(identity));
        let path = dir.join(format!("{name}.json"));
        for file in [&path, &path.with_extension("tmp")] {
            if let Ok(m) = file.symlink_metadata() {
                ensure!(
                    m.is_file() && m.nlink() == 1 && m.uid() == meta.uid() && m.mode() & 0o077 == 0,
                    "unsafe job journal"
                );
            }
        }
        let outbox = Outbox::open(path)?;
        if let Ok(m) = socket.symlink_metadata() {
            ensure!(m.file_type().is_socket(), "unexpected file at job socket");
            fs::remove_file(socket)?;
        }
        // `dir` is verified above to be owned by our effective UID with mode 0700,
        // so no other user can traverse into it before chmod 0600 completes.
        let listener = UnixListener::bind(socket)?;
        fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
        Ok((
            Arc::new(Self {
                keys: keys.clone(),
                grant,
                scope,
                http_ingest,
                expires_at,
                outbox: Mutex::new(outbox),
                usage_failure: std::sync::OnceLock::new(),
                wake: Notify::new(),
                drained: Notify::new(),
                socket: socket.into(),
                isolated_socket: OnceLock::new(),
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
            let pending = outbox.pending();
            let result = f(&producer, &mut outbox);
            if pending > 0 && outbox.pending() == 0 {
                // One drain waiter. notify_one retains the permit if the last
                // receipt arrives between the pending check and the await.
                producer.drained.notify_one();
            }
            result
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
                self.check_live(Timestamp::now().as_secs())?;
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
            ensure!(!matches!(body, Body::TurnUsage(_)), "usage is harness-only");
            if let Body::RunnerResult(result) = body {
                ensure!(
                    matches!(result.runner.as_str(), "cargo" | "go" | "heavy" | "worker"),
                    "unknown runner"
                );
            }
        }
        self.enqueue(bodies).await?;
        stream.write_all(b"OK\n").await?;
        stream.shutdown().await?;
        Ok(())
    }

    async fn enqueue(self: &Arc<Self>, bodies: Vec<Body>) -> Result<()> {
        self.journal(move |p, outbox| {
            p.check_live(Timestamp::now().as_secs())?;
            if let Some(grant) = &p.grant {
                outbox.enqueue_batch(grant, &p.scope.project, bodies)?;
            } else {
                outbox.enqueue_batch_for_scope(&p.scope, bodies)?;
            }
            Ok(())
        })
        .await?;
        self.wake.notify_one();
        Ok(())
    }

    async fn listen(self: Arc<Self>, listener: UnixListener) {
        self.listen_from(listener, None).await;
    }

    async fn listen_from(self: Arc<Self>, listener: UnixListener, tools_uid: Option<u32>) {
        let limit = Arc::new(Semaphore::new(max_concurrent_accepts()));
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let Ok(permit) = limit.clone().try_acquire_owned() else {
                        tracing::warn!("job observation listener saturated; dropping connection");
                        drop(stream);
                        continue;
                    };
                    let producer = self.clone();
                    tokio::spawn(async move {
                        // One bounded frame per connection. Never log client bytes.
                        if producer.accept(stream, tools_uid).await.is_err() {
                            tracing::warn!("job observation not confirmed");
                        }
                        drop(permit);
                    });
                }
                Err(_) => sleep(Duration::from_secs(1)).await,
            }
        }
    }

    async fn deliver(self: Arc<Self>, url: String, auth: Option<Tag>) {
        if self.http_ingest.is_some() {
            self.deliver_http(MIN_DELIVERY_BACKOFF, MAX_DELIVERY_BACKOFF)
                .await;
            return;
        }
        let mut backoff = MIN_DELIVERY_BACKOFF;
        while self.check_live(Timestamp::now().as_secs()).is_ok() {
            match self
                .journal(|p, outbox| {
                    if outbox.pending() == 0 {
                        return Ok(None);
                    }
                    let grant = p.grant.as_ref().context("missing job event grant")?;
                    let due = outbox.due_events(&p.keys, grant, Timestamp::now().as_secs())?;
                    ensure!(due.unbuildable.is_empty(), "unbuildable job event");
                    Ok(Some(due.events))
                })
                .await
            {
                Ok(None) => {
                    backoff = MIN_DELIVERY_BACKOFF;
                    self.wake.notified().await;
                }
                Ok(Some(events)) if !events.is_empty() => {
                    if matches!(
                        timeout(ACK_WINDOW, self.publish(&url, auth.as_ref(), events)).await,
                        Ok(Ok(()))
                    ) {
                        backoff = MIN_DELIVERY_BACKOFF;
                    } else {
                        tracing::warn!(
                            backoff_secs = backoff.as_secs(),
                            "job delivery incomplete, retaining unacknowledged observations"
                        );
                        tokio::select! {
                            _ = self.wake.notified() => (),
                            _ = sleep(backoff) => (),
                        }
                        backoff = (backoff * 2).min(MAX_DELIVERY_BACKOFF);
                    }
                }
                Ok(Some(_)) | Err(_) => {
                    tokio::select! {
                        _ = self.wake.notified() => (),
                        _ = sleep(backoff) => (),
                    }
                    backoff = (backoff * 2).min(MAX_DELIVERY_BACKOFF);
                }
            }
        }
    }

    async fn deliver_http(self: Arc<Self>, min_backoff: Duration, max_backoff: Duration) {
        let mut backoff = min_backoff;
        while self.check_live(Timestamp::now().as_secs()).is_ok() {
            match self
                .journal(|p, outbox| {
                    if outbox.pending() == 0 {
                        return Ok(None);
                    }
                    let mut batch = outbox.pending_observations(&p.scope)?;
                    batch.truncate(MAX_HTTP_EVENTS);
                    Ok(Some(batch))
                })
                .await
            {
                Ok(None) => {
                    backoff = min_backoff;
                    self.wake.notified().await;
                }
                Ok(Some(pending)) if !pending.is_empty() => {
                    if matches!(
                        timeout(ACK_WINDOW, self.post_http_batch(pending)).await,
                        Ok(Ok(()))
                    ) {
                        backoff = min_backoff;
                    } else {
                        tracing::warn!(
                            backoff_secs = backoff.as_secs(),
                            "HTTP job event ingest failed, retaining unacknowledged observations"
                        );
                        tokio::select! {
                            _ = self.wake.notified() => (),
                            _ = sleep(backoff) => (),
                        }
                        backoff = (backoff * 2).min(max_backoff);
                    }
                }
                Ok(Some(_)) | Err(_) => {
                    tokio::select! {
                        _ = self.wake.notified() => (),
                        _ = sleep(backoff) => (),
                    }
                    backoff = (backoff * 2).min(max_backoff);
                }
            }
        }
    }

    async fn post_http_batch(self: &Arc<Self>, pending: Vec<PendingObservation>) -> Result<()> {
        let http = self
            .http_ingest
            .as_ref()
            .context("HTTP job ingest not configured")?;
        self.check_live(Timestamp::now().as_secs())?;
        let token = http.auth.load_token().await?;
        let observed_at = chrono::Utc::now().to_rfc3339();
        let has_usage = pending
            .iter()
            .any(|obs| matches!(obs.body, Body::TurnUsage(_)));
        let sent_seqs: Vec<u64> = pending.iter().map(|obs| obs.seq).collect();
        let batch = HttpIngestBatch {
            events: pending
                .into_iter()
                .map(|obs| HttpIngestEvent {
                    scope: HttpIngestScope {
                        kitchen: obs.scope.kitchen,
                        run: obs.scope.run,
                        session: obs.scope.session,
                        attempt: obs.scope.attempt,
                        project: obs.scope.project,
                        repository: http.repository.clone(),
                    },
                    seq: obs.seq,
                    kind: obs.body.kind(),
                    payload: obs.body,
                    observed_at: observed_at.clone(),
                })
                .collect(),
        };
        let bearer = Zeroizing::new(format!("Bearer {}", token.as_str()));
        let mut header =
            HeaderValue::from_str(bearer.as_str()).context("invalid bearer token header")?;
        header.set_sensitive(true);
        let mut response = http
            .client
            .post(&http.url)
            .header(AUTHORIZATION, header)
            .json(&batch)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("HTTP job event ingest request failed"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("HTTP job event ingest returned status {}", status.as_u16());
        }
        if let Some(len) = response.content_length() {
            ensure!(
                len <= MAX_HTTP_REPLY_BYTES as u64,
                "HTTP job event ingest response too large"
            );
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("reading HTTP job event ingest response failed"))?
        {
            ensure!(
                body.len().saturating_add(chunk.len()) <= MAX_HTTP_REPLY_BYTES,
                "HTTP job event ingest response too large"
            );
            body.extend_from_slice(&chunk);
        }
        let acked = if body.iter().all(|b| b.is_ascii_whitespace()) {
            ensure!(!has_usage, "usage requires explicit HTTP acknowledgements");
            sent_seqs
        } else {
            let reply: HttpIngestReply =
                serde_json::from_slice(&body).context("decoding HTTP job event ingest response")?;
            ensure!(
                reply.ok != Some(false),
                "HTTP job event ingest reported ok=false"
            );
            match reply.acked_seqs {
                Some(seqs) => {
                    let filtered: Vec<u64> =
                        seqs.into_iter().filter(|s| sent_seqs.contains(s)).collect();
                    ensure!(
                        !filtered.is_empty(),
                        "HTTP job event ingest acknowledged no sent sequence numbers"
                    );
                    filtered
                }
                None if has_usage => bail!("usage requires explicit HTTP acknowledgements"),
                None => sent_seqs,
            }
        };
        let removed = self
            .journal(move |p, outbox| Ok(outbox.acknowledge_seqs(&p.scope.project, &acked)?))
            .await?;
        for _ in 0..removed {
            crate::observer::pod_event_counters().record_job_event_published();
        }
        Ok(())
    }

    async fn publish(
        self: &Arc<Self>,
        url: &str,
        auth: Option<&Tag>,
        events: Vec<(u64, nostr::Event)>,
    ) -> Result<()> {
        let grant = self.grant.as_ref().context("missing job event grant")?;
        let mut relay = NostrWsConnection::connect_authenticated(url, &self.keys, auth).await?;
        relay
            .send_raw(&json!(["REQ", "jobs", {"kinds":[KIND],"#p":[grant.producer.to_hex()]}]))
            .await?;
        ensure!(
            matches!(relay.next_event(ACK_WINDOW).await?, RelayMessage::Eose{subscription_id} if subscription_id == "jobs"),
            "missing job subscription"
        );
        let mut pending = std::collections::HashMap::new();
        for (seq, event) in events {
            self.check_live(Timestamp::now().as_secs())?;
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
                    let Ok((proof, ack)) =
                        open_ack(&self.keys, &grant.owner, &event, Timestamp::now().as_secs())
                    else {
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
