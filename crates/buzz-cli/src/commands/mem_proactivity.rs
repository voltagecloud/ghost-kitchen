//! `buzz mem proactivity` — fail-closed proactivity policy and offer ledger (`mem/proactivity`).
//!
//! Stores a version-1 JSON [`buzz_core::proactivity::ProactivityState`] inside
//! the encrypted NIP-AE engram `mem/proactivity`. All checks and recordings are
//! strictly fail-closed: missing, unconfigured, invalid, or corrupt state denies
//! proactive offers and exits non-zero.

use clap::{Subcommand, ValueEnum};
use serde::Serialize;

use buzz_core::engram::{self, Body};
use buzz_core::proactivity::{
    parse_working_days_csv, validate_summary, validate_topic, DenyReason, OfferDecision,
    OfferResolution, ProactivityError, ProactivityOffer, ProactivityState, WorkingHours,
    DEFAULT_WORKING_DAYS, PROACTIVITY_SLUG,
};

use crate::client::BuzzClient;
use crate::commands::mem::{fetch_head, now_secs, resolve_owner, submit_engram};
use crate::error::CliError;

/// Resolution status for `buzz mem proactivity resolve --status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ResolutionArg {
    /// User accepted or engaged positively with the offer.
    Accepted,
    /// User declined the offer; suppress future offers for this topic until reopened.
    Declined,
}

impl From<ResolutionArg> for OfferResolution {
    fn from(value: ResolutionArg) -> Self {
        match value {
            ResolutionArg::Accepted => Self::Accepted,
            ResolutionArg::Declined => Self::Declined,
        }
    }
}

/// Subcommands for `buzz mem proactivity`.
#[derive(Debug, Subcommand)]
pub enum ProactivityCmd {
    /// Inspect current proactivity configuration, cooldowns, and recent offers
    Status {
        /// Owner pubkey (hex). Overrides BUZZ_AUTH_TAG.
        #[arg(long)]
        owner: Option<String>,
        /// Emit structured JSON
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Fail-closed check whether a proactive offer on `--topic` is allowed right now
    Check {
        /// Topic slug (`^[a-z0-9][a-z0-9_-]{0,63}$`)
        #[arg(long)]
        topic: String,
        /// Owner pubkey (hex). Overrides BUZZ_AUTH_TAG.
        #[arg(long)]
        owner: Option<String>,
        /// Emit structured JSON decision to stdout (still exits non-zero when denied)
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Configure local working hours and optional rate-limit/cooldown intervals
    Configure {
        /// IANA timezone name (e.g. `America/New_York`, `UTC`)
        #[arg(long)]
        tz: String,
        /// Inclusive local start hour (`0..=23`)
        #[arg(long)]
        start: u8,
        /// Exclusive local end hour (`1..=24`, must be greater than `--start`)
        #[arg(long)]
        end: u8,
        /// Comma-separated ISO-8601 weekdays (`1`=Mon .. `7`=Sun; default `1,2,3,4,5`)
        #[arg(long)]
        days: Option<String>,
        /// Minimum hours between any two proactive offers (default 24, range 1..=720)
        #[arg(long)]
        min_interval_hours: Option<u64>,
        /// Cooldown days while the latest offer is still pending (default 7, range 1..=365)
        #[arg(long)]
        unanswered_cooldown_days: Option<u64>,
        /// Owner pubkey (hex). Overrides BUZZ_AUTH_TAG.
        #[arg(long)]
        owner: Option<String>,
    },
    /// Atomically gate (`can_offer`), append a `Pending` offer, and persist via CAS
    Record {
        /// Topic slug (`^[a-z0-9][a-z0-9_-]{0,63}$`)
        #[arg(long)]
        topic: String,
        /// Short description of the proactive offer (1..=280 chars, no control chars)
        #[arg(long)]
        summary: String,
        /// Owner pubkey (hex). Overrides BUZZ_AUTH_TAG.
        #[arg(long)]
        owner: Option<String>,
        /// Emit structured JSON to stdout
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Resolve pending offers for `--topic` as accepted or declined
    Resolve {
        /// Topic slug (`^[a-z0-9][a-z0-9_-]{0,63}$`)
        #[arg(long)]
        topic: String,
        /// Resolution outcome (`accepted` or `declined`)
        #[arg(long, value_enum)]
        status: ResolutionArg,
        /// Owner pubkey (hex). Overrides BUZZ_AUTH_TAG.
        #[arg(long)]
        owner: Option<String>,
    },
    /// Reopen a previously declined topic so future offers may be considered
    Reopen {
        /// Topic slug (`^[a-z0-9][a-z0-9_-]{0,63}$`)
        #[arg(long)]
        topic: String,
        /// Owner pubkey (hex). Overrides BUZZ_AUTH_TAG.
        #[arg(long)]
        owner: Option<String>,
    },
}

#[derive(Debug, Serialize)]
struct StatusReport {
    configured: bool,
    in_working_hours: bool,
    now_unix: u64,
    state: ProactivityState,
}

#[derive(Debug, Serialize)]
struct RecordReport {
    recorded: bool,
    offer: ProactivityOffer,
    event_id: String,
    created_at: u64,
}

const PROACTIVITY_CAS_RETRIES: usize = 3;

enum LoadedProactivity {
    Missing {
        prior_head_id: Option<nostr::EventId>,
        prior_created_at: Option<u64>,
    },
    Valid {
        state: ProactivityState,
        prior_head_id: nostr::EventId,
        prior_created_at: u64,
    },
    Corrupt {
        detail: String,
    },
}

fn map_proactivity_err(err: ProactivityError) -> CliError {
    match err {
        ProactivityError::InvalidTopic(_)
        | ProactivityError::InvalidSummary(_)
        | ProactivityError::InvalidWorkingHours(_)
        | ProactivityError::InvalidInterval(_) => CliError::Usage(err.to_string()),
        ProactivityError::CorruptState(_) | ProactivityError::OfferDenied { .. } => {
            CliError::Other(err.to_string())
        }
    }
}

async fn load_proactivity_state(
    client: &BuzzClient,
    owner: &nostr::PublicKey,
) -> Result<LoadedProactivity, CliError> {
    let agent = client.keys().public_key();
    let (head, body) = fetch_head(client, &agent, owner, PROACTIVITY_SLUG).await?;
    let prior_head_id = head.as_ref().map(|e| e.id);
    let prior_created_at = head.as_ref().map(|e| e.created_at.as_secs());
    match (prior_head_id, prior_created_at, body) {
        (None, _, _)
        | (_, None, _)
        | (_, _, None)
        | (_, _, Some(Body::Memory { value: None, .. })) => Ok(LoadedProactivity::Missing {
            prior_head_id,
            prior_created_at,
        }),
        (
            Some(head_id),
            Some(ts),
            Some(Body::Memory {
                value: Some(raw), ..
            }),
        ) => match ProactivityState::from_json(&raw) {
            Ok(state) => Ok(LoadedProactivity::Valid {
                state,
                prior_head_id: head_id,
                prior_created_at: ts,
            }),
            Err(e) => Ok(LoadedProactivity::Corrupt {
                detail: e.to_string(),
            }),
        },
        (_, _, Some(Body::Core { .. })) => Ok(LoadedProactivity::Corrupt {
            detail: "unexpected core body stored at mem/proactivity".into(),
        }),
    }
}

async fn save_proactivity_state(
    client: &BuzzClient,
    owner: &nostr::PublicKey,
    state: &ProactivityState,
    prior_head_id: Option<&nostr::EventId>,
    prior_created_at: Option<u64>,
    now_unix: u64,
) -> Result<(String, u64), CliError> {
    let payload = state.to_json().map_err(map_proactivity_err)?;
    let body = Body::Memory {
        slug: PROACTIVITY_SLUG.to_string(),
        value: Some(payload),
    };
    let created_at = engram::monotonic_created_at(now_unix, prior_created_at);
    let event = engram::build_event_with_expected_revision(
        client.keys(),
        owner,
        &body,
        created_at,
        Some(prior_head_id),
    )
    .map_err(|e| CliError::Other(format!("build event failed: {e}")))?;
    let event_id = event.id.to_hex();
    submit_engram(client, event).await?;
    Ok((event_id, created_at))
}

/// `buzz mem proactivity status`
pub async fn cmd_status(
    client: &BuzzClient,
    owner_flag: Option<&str>,
    json: bool,
) -> Result<(), CliError> {
    cmd_status_at(client, owner_flag, json, now_secs()).await
}

async fn cmd_status_at(
    client: &BuzzClient,
    owner_flag: Option<&str>,
    json: bool,
    now_unix: u64,
) -> Result<(), CliError> {
    let owner = resolve_owner(client, owner_flag)?;
    let state = match load_proactivity_state(client, &owner).await? {
        LoadedProactivity::Missing { .. } => ProactivityState::new(),
        LoadedProactivity::Valid { state, .. } => state,
        LoadedProactivity::Corrupt { detail } => {
            return Err(CliError::Other(format!(
                "corrupt `{PROACTIVITY_SLUG}` state: {detail}"
            )));
        }
    };

    let configured = state.working_hours.is_some();
    let in_working_hours = state
        .working_hours
        .as_ref()
        .is_some_and(|wh| wh.is_active(now_unix).unwrap_or(false));

    if json {
        let report = StatusReport {
            configured,
            in_working_hours,
            now_unix,
            state,
        };
        println!("{}", serde_json::to_string(&report).unwrap_or_default());
    } else if let Some(wh) = &state.working_hours {
        println!(
            "configured: true\nworking_hours: {} {:02}:00-{:02}:00 days={:?} (active_now={})\nmin_offer_interval_secs: {}\nunanswered_cooldown_secs: {}\ndeclined_topics: {}\nrecorded_offers: {}",
            wh.tz,
            wh.start_hour,
            wh.end_hour,
            wh.days,
            in_working_hours,
            state.min_offer_interval_secs,
            state.unanswered_cooldown_secs,
            state.declined_topics.len(),
            state.offers.len(),
        );
    } else {
        println!(
            "configured: false (proactive offers denied until `buzz mem proactivity configure` is run)\ndeclined_topics: {}\nrecorded_offers: {}",
            state.declined_topics.len(),
            state.offers.len(),
        );
    }
    Ok(())
}

/// `buzz mem proactivity check`
pub async fn cmd_check(
    client: &BuzzClient,
    topic: &str,
    owner_flag: Option<&str>,
    json: bool,
) -> Result<(), CliError> {
    cmd_check_at(client, topic, owner_flag, json, now_secs()).await
}

async fn cmd_check_at(
    client: &BuzzClient,
    topic: &str,
    owner_flag: Option<&str>,
    json: bool,
    now_unix: u64,
) -> Result<(), CliError> {
    validate_topic(topic).map_err(map_proactivity_err)?;
    let owner = resolve_owner(client, owner_flag)?;
    let decision = match load_proactivity_state(client, &owner).await? {
        LoadedProactivity::Missing { .. } => OfferDecision::deny(
            topic,
            DenyReason::NotConfigured,
            format!("`{PROACTIVITY_SLUG}` is missing; proactive offers are denied fail-closed"),
            None,
        ),
        LoadedProactivity::Corrupt { detail } => OfferDecision::deny(
            topic,
            DenyReason::CorruptState,
            format!("`{PROACTIVITY_SLUG}` is corrupt: {detail}"),
            None,
        ),
        LoadedProactivity::Valid { state, .. } => state.can_offer(topic, now_unix),
    };

    if json {
        println!("{}", serde_json::to_string(&decision).unwrap_or_default());
    } else if decision.allowed {
        println!("allowed: {}", decision.message);
    } else {
        let reason = decision
            .reason
            .map(|r| r.to_string())
            .unwrap_or_else(|| "denied".into());
        println!("denied ({reason}): {}", decision.message);
    }

    if decision.allowed {
        Ok(())
    } else {
        let reason = decision
            .reason
            .map(|r| r.to_string())
            .unwrap_or_else(|| "denied".into());
        Err(CliError::Other(format!(
            "proactive offer denied ({reason}): {}",
            decision.message
        )))
    }
}

/// `buzz mem proactivity configure`
#[allow(clippy::too_many_arguments)]
pub async fn cmd_configure(
    client: &BuzzClient,
    tz: &str,
    start: u8,
    end: u8,
    days_csv: Option<&str>,
    min_interval_hours: Option<u64>,
    unanswered_cooldown_days: Option<u64>,
    owner_flag: Option<&str>,
) -> Result<(), CliError> {
    cmd_configure_at(
        client,
        tz,
        start,
        end,
        days_csv,
        min_interval_hours,
        unanswered_cooldown_days,
        owner_flag,
        now_secs(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn cmd_configure_at(
    client: &BuzzClient,
    tz: &str,
    start: u8,
    end: u8,
    days_csv: Option<&str>,
    min_interval_hours: Option<u64>,
    unanswered_cooldown_days: Option<u64>,
    owner_flag: Option<&str>,
    now_unix: u64,
) -> Result<(), CliError> {
    let days = match days_csv {
        Some(csv) => parse_working_days_csv(csv).map_err(map_proactivity_err)?,
        None => DEFAULT_WORKING_DAYS.to_vec(),
    };
    let working_hours = WorkingHours::new(tz, start, end, days).map_err(map_proactivity_err)?;

    let owner = resolve_owner(client, owner_flag)?;
    for attempt in 0..=PROACTIVITY_CAS_RETRIES {
        let (mut state, prior_head_id, prior_created_at) =
            match load_proactivity_state(client, &owner).await? {
                LoadedProactivity::Missing {
                    prior_head_id,
                    prior_created_at,
                } => (ProactivityState::new(), prior_head_id, prior_created_at),
                LoadedProactivity::Valid {
                    state,
                    prior_head_id,
                    prior_created_at,
                } => (state, Some(prior_head_id), Some(prior_created_at)),
                LoadedProactivity::Corrupt { detail } => {
                    return Err(CliError::Other(format!(
                        "refusing to overwrite corrupt `{PROACTIVITY_SLUG}` state: {detail}"
                    )));
                }
            };

        state
            .configure(
                working_hours.clone(),
                min_interval_hours,
                unanswered_cooldown_days,
            )
            .map_err(map_proactivity_err)?;

        match save_proactivity_state(
            client,
            &owner,
            &state,
            prior_head_id.as_ref(),
            prior_created_at,
            now_unix,
        )
        .await
        {
            Ok((event_id, created_at)) => {
                eprintln!(
                    "configured {PROACTIVITY_SLUG} (event {event_id}, created_at {created_at})"
                );
                return Ok(());
            }
            Err(CliError::Conflict(_)) if attempt < PROACTIVITY_CAS_RETRIES => continue,
            Err(err) => return Err(err),
        }
    }
    Err(CliError::Conflict(format!(
        "failed to configure `{PROACTIVITY_SLUG}` after {PROACTIVITY_CAS_RETRIES} conflict retries"
    )))
}

/// `buzz mem proactivity record`
pub async fn cmd_record(
    client: &BuzzClient,
    topic: &str,
    summary: &str,
    owner_flag: Option<&str>,
    json: bool,
) -> Result<(), CliError> {
    cmd_record_at(client, topic, summary, owner_flag, json, now_secs()).await
}

async fn cmd_record_at(
    client: &BuzzClient,
    topic: &str,
    summary: &str,
    owner_flag: Option<&str>,
    json: bool,
    now_unix: u64,
) -> Result<(), CliError> {
    validate_topic(topic).map_err(map_proactivity_err)?;
    let clean_summary = validate_summary(summary).map_err(map_proactivity_err)?;
    let owner = resolve_owner(client, owner_flag)?;

    let (mut state, prior_head_id, prior_created_at) =
        match load_proactivity_state(client, &owner).await? {
            LoadedProactivity::Missing { .. } => {
                let decision = OfferDecision::deny(
                    topic,
                    DenyReason::NotConfigured,
                    format!("`{PROACTIVITY_SLUG}` is missing; refusing to record proactive offer"),
                    None,
                );
                if json {
                    println!("{}", serde_json::to_string(&decision).unwrap_or_default());
                }
                return Err(CliError::Other(format!(
                    "proactive offer denied (not_configured): {}",
                    decision.message
                )));
            }
            LoadedProactivity::Corrupt { detail } => {
                let decision = OfferDecision::deny(
                    topic,
                    DenyReason::CorruptState,
                    format!("`{PROACTIVITY_SLUG}` is corrupt: {detail}"),
                    None,
                );
                if json {
                    println!("{}", serde_json::to_string(&decision).unwrap_or_default());
                }
                return Err(CliError::Other(format!(
                    "proactive offer denied (corrupt_state): {}",
                    decision.message
                )));
            }
            LoadedProactivity::Valid {
                state,
                prior_head_id,
                prior_created_at,
            } => (state, prior_head_id, Some(prior_created_at)),
        };

    let decision = state.can_offer(topic, now_unix);
    if !decision.allowed {
        if json {
            println!("{}", serde_json::to_string(&decision).unwrap_or_default());
        }
        let reason = decision
            .reason
            .map(|r| r.to_string())
            .unwrap_or_else(|| "denied".into());
        return Err(CliError::Other(format!(
            "proactive offer denied ({reason}): {}",
            decision.message
        )));
    }

    let offer = state
        .record_offer(topic, &clean_summary, now_unix)
        .map_err(map_proactivity_err)?;

    // Fail-closed: persist via relay-enforced CAS BEFORE reporting success to
    // caller so a concurrent writer causes an abort instead of duplicate offers.
    let (event_id, created_at) = save_proactivity_state(
        client,
        &owner,
        &state,
        Some(&prior_head_id),
        prior_created_at,
        now_unix,
    )
    .await?;

    if json {
        let report = RecordReport {
            recorded: true,
            offer,
            event_id,
            created_at,
        };
        println!("{}", serde_json::to_string(&report).unwrap_or_default());
    } else {
        eprintln!(
            "recorded proactive offer on `{topic}` (event {event_id}, created_at {created_at})"
        );
    }
    Ok(())
}

/// `buzz mem proactivity resolve`
pub async fn cmd_resolve(
    client: &BuzzClient,
    topic: &str,
    status: ResolutionArg,
    owner_flag: Option<&str>,
) -> Result<(), CliError> {
    cmd_resolve_at(client, topic, status, owner_flag, now_secs()).await
}

async fn cmd_resolve_at(
    client: &BuzzClient,
    topic: &str,
    status: ResolutionArg,
    owner_flag: Option<&str>,
    now_unix: u64,
) -> Result<(), CliError> {
    validate_topic(topic).map_err(map_proactivity_err)?;
    let owner = resolve_owner(client, owner_flag)?;
    let resolution: OfferResolution = status.into();
    for attempt in 0..=PROACTIVITY_CAS_RETRIES {
        let (mut state, prior_head_id, prior_created_at) =
            match load_proactivity_state(client, &owner).await? {
                LoadedProactivity::Missing {
                    prior_head_id,
                    prior_created_at,
                } => (ProactivityState::new(), prior_head_id, prior_created_at),
                LoadedProactivity::Valid {
                    state,
                    prior_head_id,
                    prior_created_at,
                } => (state, Some(prior_head_id), Some(prior_created_at)),
                LoadedProactivity::Corrupt { detail } => {
                    return Err(CliError::Other(format!(
                        "refusing to update corrupt `{PROACTIVITY_SLUG}` state: {detail}"
                    )));
                }
            };

        let updated = state
            .resolve_topic(topic, resolution, now_unix)
            .map_err(map_proactivity_err)?;

        match save_proactivity_state(
            client,
            &owner,
            &state,
            prior_head_id.as_ref(),
            prior_created_at,
            now_unix,
        )
        .await
        {
            Ok((event_id, created_at)) => {
                eprintln!(
                    "resolved `{topic}` as {:?} ({updated} pending offer(s) updated, event {event_id}, created_at {created_at})",
                    resolution
                );
                return Ok(());
            }
            Err(CliError::Conflict(_)) if attempt < PROACTIVITY_CAS_RETRIES => continue,
            Err(err) => return Err(err),
        }
    }
    Err(CliError::Conflict(format!(
        "failed to resolve `{topic}` in `{PROACTIVITY_SLUG}` after {PROACTIVITY_CAS_RETRIES} conflict retries"
    )))
}

/// `buzz mem proactivity reopen`
pub async fn cmd_reopen(
    client: &BuzzClient,
    topic: &str,
    owner_flag: Option<&str>,
) -> Result<(), CliError> {
    cmd_reopen_at(client, topic, owner_flag, now_secs()).await
}

async fn cmd_reopen_at(
    client: &BuzzClient,
    topic: &str,
    owner_flag: Option<&str>,
    now_unix: u64,
) -> Result<(), CliError> {
    validate_topic(topic).map_err(map_proactivity_err)?;
    let owner = resolve_owner(client, owner_flag)?;
    for attempt in 0..=PROACTIVITY_CAS_RETRIES {
        let (mut state, prior_head_id, prior_created_at) =
            match load_proactivity_state(client, &owner).await? {
                LoadedProactivity::Missing { .. } => {
                    return Err(CliError::NotFound(format!(
                        "`{PROACTIVITY_SLUG}` is not configured"
                    )));
                }
                LoadedProactivity::Valid {
                    state,
                    prior_head_id,
                    prior_created_at,
                } => (state, prior_head_id, Some(prior_created_at)),
                LoadedProactivity::Corrupt { detail } => {
                    return Err(CliError::Other(format!(
                        "refusing to update corrupt `{PROACTIVITY_SLUG}` state: {detail}"
                    )));
                }
            };

        let was_declined = state.reopen_topic(topic).map_err(map_proactivity_err)?;
        match save_proactivity_state(
            client,
            &owner,
            &state,
            Some(&prior_head_id),
            prior_created_at,
            now_unix,
        )
        .await
        {
            Ok((event_id, created_at)) => {
                eprintln!(
                    "reopened `{topic}` (was_declined={was_declined}, event {event_id}, created_at {created_at})"
                );
                return Ok(());
            }
            Err(CliError::Conflict(_)) if attempt < PROACTIVITY_CAS_RETRIES => continue,
            Err(err) => return Err(err),
        }
    }
    Err(CliError::Conflict(format!(
        "failed to reopen `{topic}` in `{PROACTIVITY_SLUG}` after {PROACTIVITY_CAS_RETRIES} conflict retries"
    )))
}

pub async fn dispatch(cmd: ProactivityCmd, client: &BuzzClient) -> Result<(), CliError> {
    match cmd {
        ProactivityCmd::Status { owner, json } => cmd_status(client, owner.as_deref(), json).await,
        ProactivityCmd::Check { topic, owner, json } => {
            cmd_check(client, &topic, owner.as_deref(), json).await
        }
        ProactivityCmd::Configure {
            tz,
            start,
            end,
            days,
            min_interval_hours,
            unanswered_cooldown_days,
            owner,
        } => {
            cmd_configure(
                client,
                &tz,
                start,
                end,
                days.as_deref(),
                min_interval_hours,
                unanswered_cooldown_days,
                owner.as_deref(),
            )
            .await
        }
        ProactivityCmd::Record {
            topic,
            summary,
            owner,
            json,
        } => cmd_record(client, &topic, &summary, owner.as_deref(), json).await,
        ProactivityCmd::Resolve {
            topic,
            status,
            owner,
        } => cmd_resolve(client, &topic, status, owner.as_deref()).await,
        ProactivityCmd::Reopen { topic, owner } => {
            cmd_reopen(client, &topic, owner.as_deref()).await
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{routing::post, Json, Router};
    use chrono::DateTime;
    use nostr::{Event, Keys};

    use super::*;

    fn unix(rfc3339: &str) -> u64 {
        DateTime::parse_from_rfc3339(rfc3339).unwrap().timestamp() as u64
    }

    struct MockRelayState {
        events: Vec<Event>,
        next_submit_conflict: bool,
    }

    async fn spawn_engram_relay() -> (
        String,
        Arc<Mutex<MockRelayState>>,
        tokio::task::JoinHandle<()>,
    ) {
        let state = Arc::new(Mutex::new(MockRelayState {
            events: Vec::new(),
            next_submit_conflict: false,
        }));
        let app = Router::new()
            .route(
                "/query",
                post({
                    let state = Arc::clone(&state);
                    move |Json(_filter): Json<serde_json::Value>| {
                        let state = Arc::clone(&state);
                        async move {
                            let guard = state.lock().unwrap();
                            Json(serde_json::json!(guard.events))
                        }
                    }
                }),
            )
            .route(
                "/events",
                post({
                    let state = Arc::clone(&state);
                    move |Json(ev): Json<Event>| {
                        let state = Arc::clone(&state);
                        async move {
                            let mut guard = state.lock().unwrap();
                            if guard.next_submit_conflict {
                                guard.next_submit_conflict = false;
                                return Json(serde_json::json!({
                                    "accepted": true,
                                    "message": "duplicate: dominated by newer head"
                                }));
                            }
                            guard.events.push(ev);
                            Json(serde_json::json!({"accepted": true, "message": ""}))
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), state, handle)
    }

    #[tokio::test]
    async fn proactivity_cli_full_lifecycle_and_fail_closed_gates() {
        let (url, relay_state, server) = spawn_engram_relay().await;
        let agent = Keys::generate();
        let owner = Keys::generate();
        let owner_hex = owner.public_key().to_hex();
        let client = BuzzClient::new(url, agent.clone(), None, None).unwrap();

        let wed_11am_edt = unix("2026-06-10T15:00:00Z");

        // 1. Missing state fails closed on check & record, succeeds on status
        cmd_status_at(&client, Some(&owner_hex), true, wed_11am_edt)
            .await
            .unwrap();
        assert!(
            cmd_check_at(&client, "goal-a", Some(&owner_hex), true, wed_11am_edt)
                .await
                .is_err()
        );
        assert!(cmd_record_at(
            &client,
            "goal-a",
            "Should be denied before configure",
            Some(&owner_hex),
            true,
            wed_11am_edt
        )
        .await
        .is_err());
        assert!(relay_state.lock().unwrap().events.is_empty());

        // 2. Configure NY working hours 09..17 Mon-Fri
        cmd_configure_at(
            &client,
            "America/New_York",
            9,
            17,
            Some("1,2,3,4,5"),
            None,
            None,
            Some(&owner_hex),
            wed_11am_edt,
        )
        .await
        .unwrap();
        assert_eq!(relay_state.lock().unwrap().events.len(), 1);

        // 3. Check succeeds during working hours, fails outside working hours
        cmd_check_at(&client, "goal-a", Some(&owner_hex), true, wed_11am_edt)
            .await
            .unwrap();
        let wed_10pm_edt = unix("2026-06-11T02:00:00Z");
        assert!(
            cmd_check_at(&client, "goal-a", Some(&owner_hex), true, wed_10pm_edt)
                .await
                .is_err()
        );

        // 4. Relay CAS conflict on record MUST fail non-zero and NOT store offer
        relay_state.lock().unwrap().next_submit_conflict = true;
        let err = cmd_record_at(
            &client,
            "goal-a",
            "Offer that raced",
            Some(&owner_hex),
            true,
            wed_11am_edt + 10,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CliError::Conflict(_)));

        // 5. Successful record commits Pending offer, blocking follow-ups for 7d
        cmd_record_at(
            &client,
            "goal-a",
            "Check in on goal A",
            Some(&owner_hex),
            true,
            wed_11am_edt + 20,
        )
        .await
        .unwrap();
        assert!(cmd_check_at(
            &client,
            "goal-b",
            Some(&owner_hex),
            true,
            wed_11am_edt + 2 * 24 * 3600
        )
        .await
        .is_err());

        // 6. Resolve as declined blocks `goal-a`, unblocks `goal-b` after 24h
        cmd_resolve_at(
            &client,
            "goal-a",
            ResolutionArg::Declined,
            Some(&owner_hex),
            wed_11am_edt + 120,
        )
        .await
        .unwrap();
        let thu_11am_edt = wed_11am_edt + 24 * 3600 + 60;
        assert!(
            cmd_check_at(&client, "goal-a", Some(&owner_hex), true, thu_11am_edt)
                .await
                .is_err()
        );
        cmd_check_at(&client, "goal-b", Some(&owner_hex), true, thu_11am_edt)
            .await
            .unwrap();

        // 7. Reopen restores `goal-a`
        cmd_reopen_at(&client, "goal-a", Some(&owner_hex), thu_11am_edt + 10)
            .await
            .unwrap();
        cmd_check_at(&client, "goal-a", Some(&owner_hex), true, thu_11am_edt + 20)
            .await
            .unwrap();

        // 8. Corrupt stored JSON fails closed on status, check, record, configure, resolve, reopen
        let bad_body = Body::Memory {
            slug: PROACTIVITY_SLUG.to_string(),
            value: Some("{corrupt-json".into()),
        };
        let bad_ev =
            engram::build_event(&agent, &owner.public_key(), &bad_body, thu_11am_edt + 100)
                .unwrap();
        relay_state.lock().unwrap().events.push(bad_ev);

        assert!(
            cmd_status_at(&client, Some(&owner_hex), true, thu_11am_edt + 200)
                .await
                .is_err()
        );
        assert!(cmd_check_at(
            &client,
            "goal-a",
            Some(&owner_hex),
            true,
            thu_11am_edt + 200
        )
        .await
        .is_err());
        assert!(cmd_record_at(
            &client,
            "goal-a",
            "Should fail closed",
            Some(&owner_hex),
            true,
            thu_11am_edt + 200
        )
        .await
        .is_err());

        server.abort();
    }
}
