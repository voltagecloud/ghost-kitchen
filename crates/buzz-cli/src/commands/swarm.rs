//! `buzz swarm`: dispatch, expand, inspect, and cancel routing-layer swarms
//! (`docs/swarm-routing.md`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::time::Duration;

use buzz_session_control::swarm::{
    is_canonical_uuid, is_hex_id, is_roster_name, normalize_owned_paths, owned_paths_overlap,
    parse_list_cursor, AddWorkersRequest, CreateRequest, NotifyMode, Request as SwarmRequest,
    WorkerRole, WorkerSpec, MAX_LIST_LIMIT, SWARM_TAG,
};
use buzz_session_control::{
    build_request, open_reply, Op, ReplyStatus, Request as Envelope, Status, KIND,
};
use buzz_ws_client::{NostrWsConnection, RelayMessage};
use clap::Subcommand;
use nostr::{Event, EventBuilder, FromBech32, Kind, PublicKey, Tag, Timestamp};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::client::BuzzClient;
use crate::error::CliError;

pub mod coder;

const MANAGER_CALL_BUDGET: Duration = Duration::from_secs(30);
const MAX_MANIFEST_BYTES: usize = 256 * 1024;

#[derive(Subcommand)]
pub(crate) enum SwarmCmd {
    /// Start a new routing-layer swarm across one or more (optionally duplicate) personas
    Run {
        /// Sandbox manager 64-hex pubkey (defaults to BUZZ_SANDBOX_MANAGER_PUBKEY or relay NIP-11)
        #[arg(long, env = "BUZZ_SANDBOX_MANAGER_PUBKEY", hide_env_values = true)]
        manager: Option<String>,
        /// Owner 64-hex pubkey when invoked from a delegated gateway (defaults to BUZZ_PASEO_OWNER or signer)
        #[arg(long, env = "BUZZ_PASEO_OWNER")]
        owner: Option<String>,
        /// JSON manifest path, or `-` to read from stdin
        #[arg(long)]
        manifest: Option<String>,
        /// Channel UUID where worker threads live (when not using --manifest)
        #[arg(long)]
        channel: Option<String>,
        /// Optional parent thread root 64-hex event ID for fan-in summaries
        #[arg(long)]
        parent: Option<String>,
        /// Short human-readable title for the swarm
        #[arg(long)]
        title: Option<String>,
        /// Maximum concurrent worker Sandboxes for this swarm
        #[arg(long, default_value_t = buzz_session_control::swarm::DEFAULT_MAX_CONCURRENCY)]
        concurrency: u8,
        /// Parent thread notification mode: all, each, or none
        #[arg(long, default_value = "all", value_parser = ["all", "each", "none"])]
        notify: String,
        /// Optional worker inactivity timeout in seconds (120..=3600)
        #[arg(long)]
        inactivity_seconds: Option<u64>,
        /// Persona name or pubkey (repeat alongside --task to spawn duplicate personas)
        #[arg(long = "persona")]
        personas: Vec<String>,
        /// Task brief paired 1:1 with --persona
        #[arg(long = "task")]
        tasks: Vec<String>,
    },
    /// Dynamically append more workers (including duplicate personas) to an active swarm
    Add {
        /// Sandbox manager 64-hex pubkey (defaults to BUZZ_SANDBOX_MANAGER_PUBKEY or relay NIP-11)
        #[arg(long, env = "BUZZ_SANDBOX_MANAGER_PUBKEY", hide_env_values = true)]
        manager: Option<String>,
        /// Owner 64-hex pubkey when invoked from a delegated gateway
        #[arg(long, env = "BUZZ_PASEO_OWNER")]
        owner: Option<String>,
        /// Active swarm UUID (optional when provided in --manifest)
        #[arg(long = "swarm-id")]
        swarm_id: Option<String>,
        /// JSON manifest path, or `-` to read from stdin
        #[arg(long)]
        manifest: Option<String>,
        /// Persona name or pubkey (repeat alongside --task)
        #[arg(long = "persona")]
        personas: Vec<String>,
        /// Task brief paired 1:1 with --persona
        #[arg(long = "task")]
        tasks: Vec<String>,
    },
    /// Inspect status of a swarm and all of its workers
    Status {
        /// Sandbox manager 64-hex pubkey
        #[arg(long, env = "BUZZ_SANDBOX_MANAGER_PUBKEY", hide_env_values = true)]
        manager: Option<String>,
        /// Swarm UUID
        #[arg(long = "swarm-id")]
        swarm_id: String,
    },
    /// List swarms owned by this developer
    List {
        /// Sandbox manager 64-hex pubkey
        #[arg(long, env = "BUZZ_SANDBOX_MANAGER_PUBKEY", hide_env_values = true)]
        manager: Option<String>,
        /// Filter by channel UUID
        #[arg(long)]
        channel: Option<String>,
        /// Filter by parent thread root 64-hex event ID
        #[arg(long)]
        parent: Option<String>,
        /// Return only active (non-terminal) swarms
        #[arg(long, default_value_t = false)]
        active: bool,
        /// Optional pagination cursor (`<created_at>:<swarm_id>`) from the prior page
        #[arg(long)]
        cursor: Option<String>,
        /// Optional page size (`1..=50`, default 20)
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Cancel an active swarm or one named worker inside it
    Cancel {
        /// Sandbox manager 64-hex pubkey
        #[arg(long, env = "BUZZ_SANDBOX_MANAGER_PUBKEY", hide_env_values = true)]
        manager: Option<String>,
        /// Swarm UUID
        #[arg(long = "swarm-id")]
        swarm_id: String,
        /// Optional worker roster handle (e.g. brokkr-2) to cancel individually
        #[arg(long)]
        worker: Option<String>,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestWorker {
    persona: String,
    #[serde(default)]
    roster_name: Option<String>,
    brief: String,
    #[serde(default)]
    role: Option<WorkerRole>,
    #[serde(default)]
    owned_paths: Vec<String>,
}

struct ResolvedWorker {
    roster_name: String,
    agent_pubkey: PublicKey,
    brief: String,
    role: Option<WorkerRole>,
    owned_paths: Vec<String>,
}

impl ResolvedWorker {
    fn is_writer(&self) -> bool {
        self.role.is_none_or(WorkerRole::is_writer)
    }
}

fn check_resolved_ownership(
    resolved: &[ResolvedWorker],
    existing_writer_paths: &[Vec<String>],
) -> Result<(), CliError> {
    let mut seen: Vec<&[String]> = existing_writer_paths.iter().map(Vec::as_slice).collect();
    for worker in resolved {
        if worker.is_writer() && !worker.owned_paths.is_empty() {
            if seen
                .iter()
                .any(|prev| owned_paths_overlap(prev, &worker.owned_paths))
            {
                return Err(CliError::Usage(
                    "builder workers in the same swarm cannot claim overlapping owned_paths".into(),
                ));
            }
            seen.push(&worker.owned_paths);
        }
    }
    Ok(())
}

fn active_writer_paths_from_status(status: &Value) -> Vec<Vec<String>> {
    status["swarm"]["workers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|w| {
            let state = w["state"].as_str().unwrap_or("");
            let stopping = w["stop_requested"].as_bool().unwrap_or(false);
            let active = !matches!(state, "completed" | "failed" | "cancelled") || stopping;
            let is_writer = !matches!(w["role"].as_str(), Some("verifier" | "research"));
            active && is_writer
        })
        .filter_map(|w| {
            let raw: Vec<String> = w["owned_paths"]
                .as_array()?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            let norm = normalize_owned_paths(&raw).ok()?;
            (!norm.is_empty()).then_some(norm)
        })
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunManifest {
    #[serde(default)]
    swarm_id: Option<String>,
    channel_id: String,
    #[serde(default)]
    parent_thread_root: Option<String>,
    title: String,
    #[serde(default)]
    max_concurrency: Option<u8>,
    #[serde(default)]
    notify_mode: Option<NotifyMode>,
    #[serde(default)]
    worker_inactivity_seconds: Option<u64>,
    workers: Vec<ManifestWorker>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct AddManifest {
    swarm_id: String,
    workers: Vec<ManifestWorker>,
}

pub(crate) async fn dispatch(cmd: SwarmCmd, client: &BuzzClient) -> Result<(), CliError> {
    match cmd {
        SwarmCmd::Run {
            manager,
            owner,
            manifest,
            channel,
            parent,
            title,
            concurrency,
            notify,
            inactivity_seconds,
            personas,
            tasks,
        } => {
            let run_spec = if let Some(path) = manifest {
                let raw = read_manifest(&path)?;
                serde_json::from_str::<RunManifest>(&raw)
                    .map_err(|e| CliError::Usage(format!("invalid swarm manifest JSON: {e}")))?
            } else {
                let channel_id = channel
                    .ok_or_else(|| CliError::Usage("provide --channel or --manifest".into()))?;
                let title =
                    title.ok_or_else(|| CliError::Usage("provide --title or --manifest".into()))?;
                if personas.is_empty() || personas.len() != tasks.len() {
                    return Err(CliError::Usage(
                        "provide matching --persona and --task pairs (or --manifest)".into(),
                    ));
                }
                let workers = personas
                    .into_iter()
                    .zip(tasks)
                    .map(|(persona, brief)| ManifestWorker {
                        persona,
                        roster_name: None,
                        brief,
                        role: None,
                        owned_paths: Vec::new(),
                    })
                    .collect();
                RunManifest {
                    swarm_id: None,
                    channel_id,
                    parent_thread_root: parent,
                    title,
                    max_concurrency: Some(concurrency),
                    notify_mode: Some(parse_notify_mode(&notify)?),
                    worker_inactivity_seconds: inactivity_seconds,
                    workers,
                }
            };
            let manager_pk = resolve_manager_pubkey(client, manager.as_deref()).await?;
            let owner_pk = resolve_owner_pubkey(client, owner.as_deref())?;
            let swarm_id = run_spec
                .swarm_id
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            if !is_canonical_uuid(&swarm_id) {
                return Err(CliError::Usage("swarm_id must be a canonical UUID".into()));
            }
            if !is_canonical_uuid(&run_spec.channel_id) {
                return Err(CliError::Usage(
                    "channel_id must be a canonical UUID".into(),
                ));
            }
            if let Some(ref p) = run_spec.parent_thread_root {
                if !is_hex_id(p) {
                    return Err(CliError::Usage(
                        "parent_thread_root must be a 64-character lowercase hex event ID".into(),
                    ));
                }
            }
            let resolved =
                resolve_and_assign_workers(client, owner_pk, &run_spec.workers, &BTreeSet::new())
                    .await?;
            check_resolved_ownership(&resolved, &[])?;
            let mut specs = Vec::with_capacity(resolved.len());
            for worker in resolved {
                let trigger = worker_trigger(
                    client,
                    &run_spec.channel_id,
                    &swarm_id,
                    &run_spec.title,
                    &worker.roster_name,
                    worker.agent_pubkey,
                    &worker.brief,
                )?;
                publish(client, &trigger, &worker.roster_name).await?;
                specs.push(WorkerSpec {
                    roster_name: worker.roster_name,
                    agent_pubkey: worker.agent_pubkey,
                    trigger,
                    role: worker.role,
                    owned_paths: worker.owned_paths,
                });
            }
            let relay_ws = ws_relay_url(client.relay_url())?;
            let req = SwarmRequest::Create(CreateRequest {
                swarm_id,
                relay_url: relay_ws.clone(),
                channel_id: run_spec.channel_id,
                parent_thread_root: run_spec.parent_thread_root,
                title: run_spec.title,
                max_concurrency: run_spec
                    .max_concurrency
                    .unwrap_or(buzz_session_control::swarm::DEFAULT_MAX_CONCURRENCY),
                notify_mode: run_spec.notify_mode.unwrap_or_default(),
                worker_inactivity_seconds: run_spec.worker_inactivity_seconds,
                workers: specs,
            });
            let response = send_manager_swarm(client, &relay_ws, manager_pk, req).await?;
            println!("{response}");
            Ok(())
        }
        SwarmCmd::Add {
            manager,
            owner,
            swarm_id,
            manifest,
            personas,
            tasks,
        } => {
            let add_spec = if let Some(path) = manifest {
                let raw = read_manifest(&path)?;
                serde_json::from_str::<AddManifest>(&raw)
                    .map_err(|e| CliError::Usage(format!("invalid swarm add manifest JSON: {e}")))?
            } else {
                let swarm_id = swarm_id
                    .ok_or_else(|| CliError::Usage("provide --swarm-id or --manifest".into()))?;
                if personas.is_empty() || personas.len() != tasks.len() {
                    return Err(CliError::Usage(
                        "provide matching --persona and --task pairs (or --manifest)".into(),
                    ));
                }
                let workers = personas
                    .into_iter()
                    .zip(tasks)
                    .map(|(persona, brief)| ManifestWorker {
                        persona,
                        roster_name: None,
                        brief,
                        role: None,
                        owned_paths: Vec::new(),
                    })
                    .collect();
                AddManifest { swarm_id, workers }
            };
            if !is_canonical_uuid(&add_spec.swarm_id) {
                return Err(CliError::Usage("swarm_id must be a canonical UUID".into()));
            }
            let manager_pk = resolve_manager_pubkey(client, manager.as_deref()).await?;
            let owner_pk = resolve_owner_pubkey(client, owner.as_deref())?;
            let relay_ws = ws_relay_url(client.relay_url())?;

            // Read active swarm status first to discover channel_id, title, and
            // existing roster names so duplicate personas continue numbering.
            let current = send_manager_swarm(
                client,
                &relay_ws,
                manager_pk,
                SwarmRequest::Status {
                    swarm_id: add_spec.swarm_id.clone(),
                },
            )
            .await?;
            let channel_id = current["swarm"]["channel_id"]
                .as_str()
                .ok_or_else(|| CliError::Other("swarm status missing channel_id".into()))?
                .to_owned();
            let title = current["swarm"]["title"]
                .as_str()
                .unwrap_or("swarm")
                .to_owned();
            let existing_workers = current["swarm"]["workers"].as_array().map_or(0, Vec::len);
            if existing_workers + add_spec.workers.len()
                > buzz_session_control::swarm::MAX_WORKERS_HARD_CAP
            {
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
                resolve_and_assign_workers(client, owner_pk, &add_spec.workers, &existing_rosters)
                    .await?;
            check_resolved_ownership(&resolved, &existing_writer_paths)?;
            let mut specs = Vec::with_capacity(resolved.len());
            for worker in resolved {
                let trigger = worker_trigger(
                    client,
                    &channel_id,
                    &add_spec.swarm_id,
                    &title,
                    &worker.roster_name,
                    worker.agent_pubkey,
                    &worker.brief,
                )?;
                publish(client, &trigger, &worker.roster_name).await?;
                specs.push(WorkerSpec {
                    roster_name: worker.roster_name,
                    agent_pubkey: worker.agent_pubkey,
                    trigger,
                    role: worker.role,
                    owned_paths: worker.owned_paths,
                });
            }
            let req = SwarmRequest::AddWorkers(AddWorkersRequest {
                swarm_id: add_spec.swarm_id,
                workers: specs,
            });
            let response = send_manager_swarm(client, &relay_ws, manager_pk, req).await?;
            println!("{response}");
            Ok(())
        }
        SwarmCmd::Status { manager, swarm_id } => {
            if !is_canonical_uuid(&swarm_id) {
                return Err(CliError::Usage("swarm_id must be a canonical UUID".into()));
            }
            let manager_pk = resolve_manager_pubkey(client, manager.as_deref()).await?;
            let relay_ws = ws_relay_url(client.relay_url())?;
            let response = send_manager_swarm(
                client,
                &relay_ws,
                manager_pk,
                SwarmRequest::Status { swarm_id },
            )
            .await?;
            println!("{response}");
            Ok(())
        }
        SwarmCmd::List {
            manager,
            channel,
            parent,
            active,
            cursor,
            limit,
        } => {
            if let Some(ref ch) = channel {
                if !is_canonical_uuid(ch) {
                    return Err(CliError::Usage("channel must be a canonical UUID".into()));
                }
            }
            if let Some(ref p) = parent {
                if !is_hex_id(p) {
                    return Err(CliError::Usage(
                        "parent must be a 64-character lowercase hex event ID".into(),
                    ));
                }
            }
            if let Some(ref cur) = cursor {
                if parse_list_cursor(cur).is_none() {
                    return Err(CliError::Usage(
                        "cursor must have the form <unix_seconds>:<canonical_swarm_uuid>".into(),
                    ));
                }
            }
            if let Some(lim) = limit {
                if lim == 0 || lim > MAX_LIST_LIMIT {
                    return Err(CliError::Usage(format!(
                        "limit must be between 1 and {MAX_LIST_LIMIT}"
                    )));
                }
            }
            let manager_pk = resolve_manager_pubkey(client, manager.as_deref()).await?;
            let relay_ws = ws_relay_url(client.relay_url())?;
            let response = send_manager_swarm(
                client,
                &relay_ws,
                manager_pk,
                SwarmRequest::List {
                    channel_id: channel,
                    parent_thread_root: parent,
                    active_only: active,
                    cursor,
                    limit,
                },
            )
            .await?;
            println!("{response}");
            Ok(())
        }
        SwarmCmd::Cancel {
            manager,
            swarm_id,
            worker,
        } => {
            if !is_canonical_uuid(&swarm_id) {
                return Err(CliError::Usage("swarm_id must be a canonical UUID".into()));
            }
            if let Some(ref w) = worker {
                if !is_roster_name(w) {
                    return Err(CliError::Usage("invalid worker roster name".into()));
                }
            }
            let manager_pk = resolve_manager_pubkey(client, manager.as_deref()).await?;
            let relay_ws = ws_relay_url(client.relay_url())?;
            let response = send_manager_swarm(
                client,
                &relay_ws,
                manager_pk,
                SwarmRequest::Cancel { swarm_id, worker },
            )
            .await?;
            println!("{response}");
            Ok(())
        }
    }
}

fn parse_notify_mode(raw: &str) -> Result<NotifyMode, CliError> {
    match raw {
        "all" => Ok(NotifyMode::All),
        "each" => Ok(NotifyMode::Each),
        "none" => Ok(NotifyMode::None),
        other => Err(CliError::Usage(format!("unsupported notify mode: {other}"))),
    }
}

fn read_manifest(path: &str) -> Result<String, CliError> {
    let mut buf = String::new();
    if path == "-" {
        std::io::stdin()
            .take((MAX_MANIFEST_BYTES + 1) as u64)
            .read_to_string(&mut buf)
            .map_err(|e| CliError::Other(format!("failed to read manifest from stdin: {e}")))?;
    } else {
        let file = std::fs::File::open(path)
            .map_err(|e| CliError::Usage(format!("could not open manifest {path}: {e}")))?;
        file.take((MAX_MANIFEST_BYTES + 1) as u64)
            .read_to_string(&mut buf)
            .map_err(|e| CliError::Other(format!("failed to read manifest {path}: {e}")))?;
    }
    if buf.len() > MAX_MANIFEST_BYTES {
        return Err(CliError::Usage(
            "swarm manifest exceeds 256 KiB limit".into(),
        ));
    }
    Ok(buf)
}

fn ws_relay_url(base: &str) -> Result<String, CliError> {
    let ws = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if base.starts_with("wss://") || base.starts_with("ws://") {
        base.to_owned()
    } else {
        return Err(CliError::Usage(format!("unsupported relay URL: {base}")));
    };
    Ok(ws.trim_end_matches('/').to_owned())
}

fn resolve_owner_pubkey(client: &BuzzClient, flag: Option<&str>) -> Result<PublicKey, CliError> {
    match flag.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => PublicKey::from_hex(raw)
            .or_else(|_| PublicKey::from_bech32(raw))
            .map_err(|_| CliError::Usage("invalid --owner / BUZZ_PASEO_OWNER pubkey".into())),
        None => Ok(client.keys().public_key()),
    }
}

/// Resolve the Sandbox Manager pubkey: explicit `--manager` /
/// `BUZZ_SANDBOX_MANAGER_PUBKEY`, falling back to the relay's NIP-11
/// `sandbox_manager` field. Deliberately never reads `BUZZ_MANAGER_PUBKEY`,
/// which on hosted Paseo daemons names the optional manager agent persona.
async fn resolve_manager_pubkey(
    client: &BuzzClient,
    explicit: Option<&str>,
) -> Result<PublicKey, CliError> {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return PublicKey::from_hex(raw)
            .or_else(|_| PublicKey::from_bech32(raw))
            .map_err(|_| {
                CliError::Usage("invalid --manager / BUZZ_SANDBOX_MANAGER_PUBKEY public key".into())
            });
    }
    let http_url = client
        .relay_url()
        .replacen("wss://", "https://", 1)
        .replacen("ws://", "http://", 1);
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| CliError::Other(format!("HTTP client failed: {e}")))?;
    let resp = http
        .get(&http_url)
        .header("accept", "application/nostr+json")
        .send()
        .await
        .map_err(|e| CliError::Other(format!("NIP-11 manager discovery failed: {e}")))?;
    let info: buzz_core::nip11::RelayInfo = resp
        .json()
        .await
        .map_err(|e| CliError::Other(format!("invalid NIP-11 JSON: {e}")))?;
    info.sandbox_manager_pubkey()
        .map_err(|_| CliError::Other("relay NIP-11 sandbox_manager is not a valid pubkey".into()))?
        .ok_or_else(|| {
            CliError::Usage(
                "set --manager / BUZZ_SANDBOX_MANAGER_PUBKEY (relay NIP-11 has no sandbox_manager)"
                    .into(),
            )
        })
}

pub(crate) fn slugify_persona(name: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in name.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 24 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "worker".into()
    } else {
        out
    }
}

/// Assign deterministic, unique roster names for a batch of workers,
/// continuing sequence numbers past any `existing_rosters`.
pub(crate) fn assign_roster_names(
    items: &[(String, Option<String>)],
    existing_rosters: &BTreeSet<String>,
) -> Result<Vec<String>, CliError> {
    let mut used = existing_rosters.clone();
    let mut assigned = Vec::with_capacity(items.len());
    for (slug, explicit) in items {
        let name = if let Some(explicit) = explicit {
            if !is_roster_name(explicit) {
                return Err(CliError::Usage(format!(
                    "invalid roster_name {explicit:?}: use 1..=32 lowercase [a-z0-9_-] starting with [a-z0-9]"
                )));
            }
            if !used.insert(explicit.clone()) {
                return Err(CliError::Usage(format!(
                    "duplicate roster_name {explicit:?} in swarm"
                )));
            }
            explicit.clone()
        } else {
            let base = slugify_persona(slug);
            let mut n = 1usize;
            loop {
                let candidate = format!("{base}-{n}");
                if used.insert(candidate.clone()) {
                    break candidate;
                }
                n += 1;
            }
        };
        assigned.push(name);
    }
    Ok(assigned)
}

async fn resolve_and_assign_workers(
    client: &BuzzClient,
    owner: PublicKey,
    workers: &[ManifestWorker],
    existing_rosters: &BTreeSet<String>,
) -> Result<Vec<ResolvedWorker>, CliError> {
    if workers.is_empty() {
        return Err(CliError::Usage("swarm requires at least one worker".into()));
    }
    let needs_name_lookup = workers.iter().any(|w| {
        PublicKey::from_hex(w.persona.trim()).is_err()
            && PublicKey::from_bech32(w.persona.trim()).is_err()
    });
    let catalog = if needs_name_lookup {
        load_owner_persona_catalog(client, owner).await?
    } else {
        BTreeMap::new()
    };

    let mut pairs = Vec::with_capacity(workers.len());
    let mut resolved_pks = Vec::with_capacity(workers.len());
    for worker in workers {
        let trimmed = worker.persona.trim();
        let brief = worker.brief.trim();
        if brief.is_empty() {
            return Err(CliError::Usage("worker brief cannot be empty".into()));
        }
        let (pk, label) = if let Ok(pk) =
            PublicKey::from_hex(trimmed).or_else(|_| PublicKey::from_bech32(trimmed))
        {
            let label = catalog
                .iter()
                .find_map(|(name, p)| (*p == pk).then(|| name.clone()))
                .unwrap_or_else(|| format!("agent-{}", &pk.to_hex()[..8]));
            (pk, label)
        } else {
            let needle = trimmed.to_ascii_lowercase();
            let exact: Vec<(&String, &PublicKey)> = catalog
                .iter()
                .filter(|(name, _)| name.to_ascii_lowercase() == needle)
                .collect();
            if exact.len() == 1 {
                (*exact[0].1, exact[0].0.clone())
            } else if exact.len() > 1 {
                return Err(CliError::Usage(format!(
                    "persona name {trimmed:?} is ambiguous; pass its 64-hex pubkey"
                )));
            } else {
                let suffix: Vec<(&String, &PublicKey)> = catalog
                    .iter()
                    .filter(|(name, _)| name.to_ascii_lowercase().ends_with(&format!("-{needle}")))
                    .collect();
                if suffix.len() == 1 {
                    (*suffix[0].1, suffix[0].0.clone())
                } else {
                    let known: Vec<&str> = catalog.keys().map(String::as_str).collect();
                    return Err(CliError::Usage(format!(
                        "persona {trimmed:?} not found among owner's remote agents (available: {})",
                        known.join(", ")
                    )));
                }
            }
        };
        let owned_paths = normalize_owned_paths(&worker.owned_paths)
            .map_err(|e| CliError::Usage(e.to_string()))?;
        pairs.push((label, worker.roster_name.clone()));
        resolved_pks.push((pk, brief.to_owned(), worker.role, owned_paths));
    }

    let rosters = assign_roster_names(&pairs, existing_rosters)?;
    Ok(rosters
        .into_iter()
        .zip(resolved_pks)
        .map(
            |(roster_name, (agent_pubkey, brief, role, owned_paths))| ResolvedWorker {
                roster_name,
                agent_pubkey,
                brief,
                role,
                owned_paths,
            },
        )
        .collect())
}

async fn load_owner_persona_catalog(
    client: &BuzzClient,
    owner: PublicKey,
) -> Result<BTreeMap<String, PublicKey>, CliError> {
    let raw = client
        .query(&json!({
            "kinds": [30177],
            "authors": [owner.to_hex()],
            "limit": 128
        }))
        .await?;
    let events: Vec<Value> = serde_json::from_str(&raw)
        .map_err(|e| CliError::Other(format!("invalid persona listing response: {e}")))?;
    let mut agent_pks = BTreeSet::new();
    let mut catalog = BTreeMap::new();
    for event in &events {
        let Some(tags) = event.get("tags").and_then(Value::as_array) else {
            continue;
        };
        let is_sandbox = tags.iter().any(|t| {
            t.as_array().is_some_and(|a| {
                a.first().and_then(Value::as_str) == Some("runtime")
                    && a.get(1).and_then(Value::as_str) == Some("voltage.remote-workspace/sandbox")
            })
        });
        if !is_sandbox {
            continue;
        }
        let d_tag = tags.iter().find_map(|t| {
            let a = t.as_array()?;
            (a.first()?.as_str() == Some("d")).then(|| a.get(1)?.as_str())?
        });
        let Some(pk) = d_tag.and_then(|hex| PublicKey::from_hex(hex).ok()) else {
            continue;
        };
        agent_pks.insert(pk.to_hex());
        if let Some(name) = event
            .get("content")
            .and_then(Value::as_str)
            .and_then(|c| serde_json::from_str::<Value>(c).ok())
            .and_then(|v| {
                v.get("displayName")
                    .or_else(|| v.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
        {
            catalog.insert(name, pk);
        }
    }
    if !agent_pks.is_empty() {
        let authors: Vec<String> = agent_pks.into_iter().collect();
        if let Ok(profile_raw) = client
            .query(&json!({"kinds": [0], "authors": authors, "limit": 128}))
            .await
        {
            if let Ok(profiles) = serde_json::from_str::<Vec<Value>>(&profile_raw) {
                for ev in profiles {
                    let Some(pk) = ev
                        .get("pubkey")
                        .and_then(Value::as_str)
                        .and_then(|h| PublicKey::from_hex(h).ok())
                    else {
                        continue;
                    };
                    if let Some(name) = ev
                        .get("content")
                        .and_then(Value::as_str)
                        .and_then(|c| serde_json::from_str::<Value>(c).ok())
                        .and_then(|v| {
                            v.get("display_name")
                                .or_else(|| v.get("name"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        })
                    {
                        catalog.insert(name, pk);
                    }
                }
            }
        }
    }
    Ok(catalog)
}

fn worker_trigger(
    client: &BuzzClient,
    channel_id: &str,
    swarm_id: &str,
    title: &str,
    roster_name: &str,
    agent_pubkey: PublicKey,
    brief: &str,
) -> Result<Event, CliError> {
    let content = format!("[swarm: {title}] [{roster_name}]\n\n{brief}");
    let builder = EventBuilder::new(Kind::Custom(9), content)
        .allow_self_tagging()
        .tag(Tag::parse(["h", channel_id]).map_err(|e| CliError::Other(e.to_string()))?)
        .tag(Tag::public_key(agent_pubkey))
        .tag(
            Tag::parse([SWARM_TAG, swarm_id, roster_name])
                .map_err(|e| CliError::Other(e.to_string()))?,
        );
    client.sign_event(builder)
}

async fn publish(client: &BuzzClient, event: &Event, roster_name: &str) -> Result<(), CliError> {
    let raw = client.submit_event(event.clone()).await?;
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|e| CliError::Other(format!("invalid relay write response: {e}")))?;
    if parsed.get("accepted").and_then(Value::as_bool) != Some(true) {
        let msg = parsed
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("rejected");
        return Err(CliError::Other(format!(
            "relay rejected worker trigger for {roster_name}: {msg}"
        )));
    }
    Ok(())
}

async fn send_manager_swarm(
    client: &BuzzClient,
    relay_ws: &str,
    manager: PublicKey,
    payload: SwarmRequest,
) -> Result<Value, CliError> {
    let payload_value =
        serde_json::to_value(payload).map_err(|e| CliError::Other(format!("encode swarm: {e}")))?;
    let request = Envelope::new(Op::Swarm, uuid::Uuid::new_v4().to_string(), payload_value);
    send_control(
        client,
        relay_ws,
        manager,
        request,
        None,
        Timestamp::now(),
        MANAGER_CALL_BUDGET,
    )
    .await
}

async fn send_control(
    client: &BuzzClient,
    relay_ws: &str,
    manager: PublicKey,
    request: Envelope,
    auth: Option<&str>,
    now: Timestamp,
    budget: Duration,
) -> Result<Value, CliError> {
    let event = build_request(client.keys(), &manager, auth, &request, now)
        .map_err(|e| CliError::Other(format!("failed to encrypt swarm request: {e}")))?;

    let response = tokio::time::timeout(budget, async {
        let mut ws =
            NostrWsConnection::connect_authenticated(relay_ws, client.keys(), client.auth_tag())
                .await
                .map_err(|e| CliError::Other(format!("relay connection failed: {e}")))?;
        ws.send_raw(&json!([
            "REQ",
            "swarm-control",
            {
                "kinds": [KIND],
                "authors": [manager],
                "#p": [client.keys().public_key()],
                "#e": [event.id],
                "limit": 0
            }
        ]))
        .await
        .map_err(|e| CliError::Other(format!("swarm subscription failed: {e}")))?;

        let (mut sent, mut accepted, mut done) = (false, false, None);
        for _ in 0..64 {
            match ws
                .next_event(budget)
                .await
                .map_err(|e| CliError::Other(format!("swarm reply timeout: {e}")))?
            {
                RelayMessage::Eose { subscription_id }
                    if subscription_id == "swarm-control" && !sent =>
                {
                    ws.send_raw(&json!(["EVENT", event]))
                        .await
                        .map_err(|e| CliError::Other(format!("swarm send failed: {e}")))?;
                    sent = true;
                }
                RelayMessage::Ok(ok) if sent && ok.event_id == event.id.to_hex() => {
                    if !ok.accepted {
                        return Err(CliError::Other(format!(
                            "relay rejected swarm control event: {}",
                            ok.message
                        )));
                    }
                    accepted = true;
                }
                RelayMessage::Event {
                    subscription_id,
                    event: reply,
                } if sent && subscription_id == "swarm-control" => {
                    if reply.content.len() > 100_000 {
                        continue;
                    }
                    let Ok(opened) = open_reply(&reply, client.keys(), &manager, &event.id) else {
                        continue;
                    };
                    if opened.request_id != request.request_id {
                        continue;
                    }
                    if opened.status == Status::Done {
                        done = Some(opened.response.ok_or_else(|| {
                            CliError::Other("manager reply missing response body".into())
                        })?);
                    }
                }
                RelayMessage::Closed { .. } | RelayMessage::Auth { .. } => {
                    return Err(CliError::Other(
                        "swarm control subscription closed before reply".into(),
                    ));
                }
                _ => {}
            }
            if accepted && done.is_some() {
                return done.ok_or_else(|| CliError::Other("missing manager reply".into()));
            }
        }
        Err(CliError::Other(
            "swarm control timed out waiting for Sandbox manager reply".into(),
        ))
    })
    .await
    .map_err(|_| CliError::Other("timed out waiting for Sandbox manager".into()))??;

    match ReplyStatus::from_value(&response) {
        Some(ReplyStatus::Ok) => Ok(response),
        Some(ReplyStatus::Refused(error)) => {
            let code = error.code().map_or("unknown", |c| c.as_str());
            let msg = error.error_message().unwrap_or("request refused");
            Err(CliError::Other(format!(
                "the Sandbox manager refused the swarm request ({code}): {msg}"
            )))
        }
        Some(ReplyStatus::UncodedError { error }) => {
            let msg = if error.is_empty() {
                "request refused"
            } else {
                &error
            };
            Err(CliError::Other(format!(
                "the Sandbox manager refused the swarm request (unknown): {msg}"
            )))
        }
        None => Err(CliError::Other(
            "the Sandbox manager refused the swarm request (unknown): request refused".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assign_roster_names_auto_numbers_duplicates_and_continues_on_add() {
        let existing = BTreeSet::new();
        let initial = assign_roster_names(
            &[
                ("Brokkr".into(), None),
                ("Brokkr".into(), None),
                ("Tyr".into(), None),
                ("Brokkr".into(), Some("brokkr-custom".into())),
            ],
            &existing,
        )
        .unwrap();
        assert_eq!(
            initial,
            vec!["brokkr-1", "brokkr-2", "tyr-1", "brokkr-custom"]
        );

        let existing_after: BTreeSet<String> = initial.into_iter().collect();
        let added = assign_roster_names(
            &[("Brokkr".into(), None), ("Brokkr".into(), None)],
            &existing_after,
        )
        .unwrap();
        assert_eq!(added, vec!["brokkr-3", "brokkr-4"]);
    }

    #[test]
    fn slugify_normalizes_persona_display_names() {
        assert_eq!(slugify_persona("Dev Brokkr"), "dev-brokkr");
        assert_eq!(slugify_persona("!!!"), "worker");
        assert_eq!(slugify_persona("Tyr_Reviewer"), "tyr-reviewer");
    }

    #[test]
    fn rejects_duplicate_or_invalid_explicit_roster() {
        let existing = BTreeSet::from(["brokkr-1".to_owned()]);
        assert!(
            assign_roster_names(&[("Brokkr".into(), Some("brokkr-1".into()))], &existing).is_err()
        );
        assert!(
            assign_roster_names(&[("Brokkr".into(), Some("BadUpper".into()))], &existing).is_err()
        );
    }
}
