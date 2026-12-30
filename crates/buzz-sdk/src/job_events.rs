//! Kind 24211 "scoped job events" (`docs/nips/NIP-JE.md`): private, versioned
//! job telemetry from a producer inside a Sandbox to the controller owner,
//! and the owner's acknowledgement back.
//!
//! The wire contract and every guard live here so the relay (which calls
//! [`validate_event`]) and the producer and owner (which call the builders and
//! openers) cannot drift apart.
//!
//! Binding. The controller owner signs a [`ScopeGrant`] that names one
//! producer key, one kitchen, run, session, attempt, an allowlist of projects
//! and a wall-clock expiry. Every event carries that grant, plus cleartext
//! claim tags for the scope it is about. [`validate_event`] refuses an event
//! whose signer, recipient, claim tags or time do not match the grant. The
//! telemetry itself is NIP-44 ciphertext that repeats the scope, so the owner
//! refuses a payload that disagrees with its tags too.
//!
//! Privacy. The kind is ephemeral and p-gated (never stored, never indexed),
//! and [`validate_event`] refuses every tag outside a fixed allowlist, so an
//! `h` tag, which would route an event into a channel, cannot be carried.

use std::collections::HashSet;

use buzz_core::kind::KIND_SCOPED_JOB_EVENT;
use nostr::hashes::sha256::Hash as Sha256Hash;
use nostr::hashes::Hash;
use nostr::nips::nip44;
use nostr::secp256k1::schnorr::Signature;
use nostr::secp256k1::Message;
use nostr::{Event, EventBuilder, EventId, Keys, Kind, PublicKey, Tag, Timestamp, SECP256K1};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

#[cfg(unix)]
pub mod issuance;
pub mod outbox;
pub mod owner;

/// The event kind, as the `u16` that `nostr` uses.
pub const KIND: u16 = KIND_SCOPED_JOB_EVENT as u16;
const _: () = assert!(KIND as u32 == KIND_SCOPED_JOB_EVENT);

/// Name of the grant tag: `["scope", <owner>, <fields>, <sig>]`.
pub const SCOPE_TAG: &str = "scope";
/// Highest payload version this crate reads; also the one it writes.
pub const PAYLOAD_VERSION: u64 = 1;
/// Longest remaining lifetime the relay accepts on a grant, in seconds. It
/// bounds the exposure window of a compromised producer key; the operator's
/// immediate cut-off is the existing relay ban on the producer key.
pub const MAX_GRANT_LIFETIME_SECS: u64 = 4 * 60 * 60;
/// Largest accepted distance between an event's `created_at` and now.
pub const MAX_CREATED_AT_SKEW_SECS: u64 = 60;
/// Lifetime written into every event's NIP-40 `expiration` tag.
pub const EXPIRATION_SECS: u64 = 120;
/// Longest accepted scope identifier.
pub const MAX_ID_BYTES: usize = 64;
/// Most projects one grant may allow.
pub const MAX_PROJECTS: usize = 16;
/// Largest payload plaintext this crate reads or writes.
pub const MAX_PLAINTEXT_BYTES: usize = 8 * 1024;

const GRANT_DOMAIN: &str = "buzz:job-scope:v1:";
const CLAIM_TAGS: [&str; 4] = ["kitchen", "run", "session", "attempt"];
const PROJECT_TAG: &str = "project";

/// Why a scoped job event was refused. Messages are fixed strings: the relay
/// forwards them to the sender and they never echo scope identifiers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JobEventError {
    /// The event is not kind 24211.
    #[error("invalid: not a scoped job event")]
    WrongKind,
    /// The content is not NIP-44 v2 ciphertext.
    #[error("invalid: content must be NIP-44 ciphertext")]
    NotCiphertext,
    /// A tag outside the allowlist, or a repeated or malformed allowed tag.
    #[error("invalid: unexpected or malformed tag")]
    BadTag,
    /// The scope grant is missing, malformed, or its signature fails.
    #[error("restricted: invalid scope grant")]
    BadGrant,
    /// The grant's wall-clock expiry has passed, or the event post-dates it.
    #[error("restricted: scope grant expired")]
    Expired,
    /// `created_at` is too far from the relay clock.
    #[error("invalid: created_at outside allowed skew")]
    Stale,
    /// The signer or recipient is not the producer/owner the grant names.
    #[error("restricted: sender or recipient not bound by the scope grant")]
    NotBound,
    /// A claim tag disagrees with the grant: a misplaced message.
    #[error("restricted: event scope does not match the scope grant")]
    Misplaced,
    /// The payload could not be decrypted.
    #[error("undecryptable payload")]
    Undecryptable,
    /// The payload is not an allowlisted shape.
    #[error("malformed or unlisted payload")]
    MalformedPayload,
    /// The payload version is not supported.
    #[error("unsupported payload version")]
    UnsupportedVersion,
    /// Encryption, signing or serialization failed.
    #[error("could not build the event")]
    Build,
    /// An identifier or field failed validation.
    #[error("invalid scope field")]
    InvalidField,
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ID_BYTES
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// The scope identifiers a message is about. Identifiers are opaque,
/// controller-minted strings of `[A-Za-z0-9_.-]`, at most [`MAX_ID_BYTES`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeIds {
    /// Controller-owned kitchen.
    pub kitchen: String,
    /// Run within the kitchen.
    pub run: String,
    /// Agent session.
    pub session: String,
    /// Attempt number or id within the session.
    pub attempt: String,
    /// The project this message is about; must be in the grant's allowlist.
    pub project: String,
}

impl ScopeIds {
    /// Validate that every identifier is non-empty, within [`MAX_ID_BYTES`],
    /// and contains only `[A-Za-z0-9_.-]`.
    pub fn validate(&self) -> Result<(), JobEventError> {
        [
            &self.kitchen,
            &self.run,
            &self.session,
            &self.attempt,
            &self.project,
        ]
        .iter()
        .all(|v| valid_id(v))
        .then_some(())
        .ok_or(JobEventError::InvalidField)
    }
}

/// An owner-signed capability for one producer key over one scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeGrant {
    /// The controller owner that signed the grant and receives telemetry.
    pub owner: PublicKey,
    /// The producer key the grant binds.
    pub producer: PublicKey,
    /// Controller-owned kitchen.
    pub kitchen: String,
    /// Run within the kitchen.
    pub run: String,
    /// Agent session.
    pub session: String,
    /// Attempt within the session.
    pub attempt: String,
    /// Projects the producer may report on.
    pub projects: Vec<String>,
    /// Wall-clock expiry, unix seconds; the grant is dead at and after it.
    pub expires_at: u64,
    fields: String,
    sig: String,
}

impl ScopeGrant {
    /// Sign a grant as `owner` for `producer`.
    pub fn sign(
        owner: &Keys,
        producer: &PublicKey,
        ids: (&str, &str, &str, &str),
        projects: &[&str],
        expires_at: u64,
    ) -> Result<Self, JobEventError> {
        let (kitchen, run, session, attempt) = ids;
        let all_ok = [kitchen, run, session, attempt]
            .iter()
            .chain(projects.iter())
            .all(|v| valid_id(v));
        let unique = projects.iter().collect::<HashSet<_>>().len() == projects.len();
        if !all_ok
            || projects.is_empty()
            || projects.len() > MAX_PROJECTS
            || !unique
            || owner.public_key() == *producer
        {
            return Err(JobEventError::InvalidField);
        }
        let fields = format!(
            "v=1&kitchen={kitchen}&run={run}&session={session}&attempt={attempt}&projects={}&exp={expires_at}",
            projects.join(",")
        );
        let sig = owner
            .sign_schnorr(&grant_message(producer, &fields))
            .to_string();
        Ok(Self {
            owner: owner.public_key(),
            producer: *producer,
            kitchen: kitchen.into(),
            run: run.into(),
            session: session.into(),
            attempt: attempt.into(),
            projects: projects.iter().map(|p| (*p).to_owned()).collect(),
            expires_at,
            fields,
            sig,
        })
    }

    /// The grant as the event tag `["scope", owner, fields, sig]`.
    pub fn to_tag(&self) -> Result<Tag, JobEventError> {
        Tag::parse([SCOPE_TAG, &self.owner.to_hex(), &self.fields, &self.sig])
            .map_err(|_| JobEventError::Build)
    }

    /// Parse and signature-check a grant tag for `producer`.
    pub fn from_tag(tag: &[String], producer: &PublicKey) -> Result<Self, JobEventError> {
        let [name, owner, fields, sig] = tag else {
            return Err(JobEventError::BadGrant);
        };
        if name != SCOPE_TAG {
            return Err(JobEventError::BadGrant);
        }
        let owner = PublicKey::from_hex(owner).map_err(|_| JobEventError::BadGrant)?;
        if owner == *producer {
            return Err(JobEventError::BadGrant);
        }
        let signature =
            Signature::from_slice(&hex_bytes(sig)?).map_err(|_| JobEventError::BadGrant)?;
        let xonly = owner.xonly().map_err(|_| JobEventError::BadGrant)?;
        SECP256K1
            .verify_schnorr(&signature, &grant_message(producer, fields), &xonly)
            .map_err(|_| JobEventError::BadGrant)?;
        Self::parse_fields(owner, *producer, fields, sig)
    }

    /// Strict, order-fixed parse of `v=1&kitchen=..&run=..&session=..&attempt=..&projects=..&exp=..`.
    fn parse_fields(
        owner: PublicKey,
        producer: PublicKey,
        fields: &str,
        sig: &str,
    ) -> Result<Self, JobEventError> {
        let parts: Vec<&str> = fields.split('&').collect();
        let [v, kitchen, run, session, attempt, projects, exp] = parts.as_slice() else {
            return Err(JobEventError::BadGrant);
        };
        let value = |part: &str, key: &str| -> Result<String, JobEventError> {
            part.strip_prefix(key)
                .and_then(|rest| rest.strip_prefix('='))
                .map(str::to_owned)
                .ok_or(JobEventError::BadGrant)
        };
        if *v != "v=1" {
            return Err(JobEventError::BadGrant);
        }
        let projects: Vec<String> = value(projects, "projects")?
            .split(',')
            .map(str::to_owned)
            .collect();
        let exp = value(exp, "exp")?;
        let canonical = exp == "0" || (!exp.starts_with('0') && !exp.starts_with('+'));
        let expires_at = exp
            .parse::<u64>()
            .ok()
            .filter(|_| canonical)
            .ok_or(JobEventError::BadGrant)?;
        let grant = Self {
            owner,
            producer,
            kitchen: value(kitchen, "kitchen")?,
            run: value(run, "run")?,
            session: value(session, "session")?,
            attempt: value(attempt, "attempt")?,
            projects,
            expires_at,
            fields: fields.to_owned(),
            sig: sig.to_owned(),
        };
        let ids_ok = [&grant.kitchen, &grant.run, &grant.session, &grant.attempt]
            .into_iter()
            .chain(grant.projects.iter())
            .all(|v| valid_id(v));
        let unique = grant.projects.iter().collect::<HashSet<_>>().len() == grant.projects.len();
        if !ids_ok || grant.projects.len() > MAX_PROJECTS || !unique {
            return Err(JobEventError::BadGrant);
        }
        Ok(grant)
    }

    /// The scope this grant allows for `project`, if `project` is allowlisted.
    pub fn ids_for(&self, project: &str) -> Option<ScopeIds> {
        self.projects
            .iter()
            .any(|p| p == project)
            .then(|| ScopeIds {
                kitchen: self.kitchen.clone(),
                run: self.run.clone(),
                session: self.session.clone(),
                attempt: self.attempt.clone(),
                project: project.to_owned(),
            })
    }

    /// Refuse use at or after the grant's wall-clock expiry.
    pub fn check_live(&self, now: u64) -> Result<(), JobEventError> {
        if now >= self.expires_at {
            return Err(JobEventError::Expired);
        }
        Ok(())
    }
}

fn hex_bytes(hex: &str) -> Result<Vec<u8>, JobEventError> {
    if !hex.len().is_multiple_of(2)
        || !hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(JobEventError::BadGrant);
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|_| JobEventError::BadGrant))
        .collect()
}

fn grant_message(producer: &PublicKey, fields: &str) -> Message {
    let preimage = format!("{GRANT_DOMAIN}{}:{fields}", producer.to_hex());
    Message::from_digest(Sha256Hash::hash(preimage.as_bytes()).to_byte_array())
}

/// Who signed a validated event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The producer, sending telemetry to the owner.
    Producer,
    /// The owner, acknowledging a producer's event.
    Owner,
}

/// A cleartext-validated event: what the relay learns without decrypting.
///
/// Its fields are public so a relay can read them, which also means a caller
/// can build one by hand. Only a `Validated` returned by [`validate_event`] or
/// one of the openers describes an event that was actually verified; anything
/// that takes one as proof — [`Outbox::acknowledge`](outbox::Outbox::acknowledge)
/// — is only as sound as the value it is handed.
#[derive(Debug, Clone)]
pub struct Validated {
    /// The verified grant carried by the event.
    pub grant: ScopeGrant,
    /// Whether the producer or the owner signed it.
    pub role: Role,
    /// The project the event claims to be about (in the grant's allowlist).
    pub project: String,
    /// For an owner acknowledgement, the producer event it answers.
    pub ack_of: Option<EventId>,
}

/// The relay guard and the first step of every opener: check an event's
/// cleartext against its grant and the wall clock `now` (unix seconds).
///
/// Refuses, without decrypting: a wrong kind, non-ciphertext content, any tag
/// outside `p`, `scope`, `kitchen`, `run`, `session`, `attempt`, `project`,
/// `e` (acknowledgements only) and `expiration`, an invalid or expired grant,
/// a stale `created_at`, a signer or recipient the grant does not bind, and
/// claim tags that differ from the grant.
pub fn validate_event(event: &Event, now: u64) -> Result<Validated, JobEventError> {
    if event.kind != Kind::Custom(KIND) {
        return Err(JobEventError::WrongKind);
    }
    if !buzz_core::observer::content_looks_like_nip44(&event.content) {
        return Err(JobEventError::NotCiphertext);
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut p: Option<PublicKey> = None;
    let mut grant_tag: Option<&[String]> = None;
    let mut e: Option<EventId> = None;
    let mut claims: [Option<&str>; 4] = [None; 4];
    let mut project: Option<&str> = None;
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        let name = parts.first().map(String::as_str).unwrap_or_default();
        if !seen.insert(name) {
            return Err(JobEventError::BadTag);
        }
        match (name, parts) {
            ("p", [_, v]) => p = Some(PublicKey::from_hex(v).map_err(|_| JobEventError::BadTag)?),
            ("e", [_, v]) => e = Some(EventId::from_hex(v).map_err(|_| JobEventError::BadTag)?),
            ("expiration", [_, v]) if v.parse::<u64>().is_ok() => {}
            (SCOPE_TAG, _) => grant_tag = Some(parts),
            (PROJECT_TAG, [_, v]) => project = Some(v),
            (other, [_, v]) if CLAIM_TAGS.contains(&other) => {
                if let Some(i) = CLAIM_TAGS.iter().position(|c| *c == other) {
                    claims[i] = Some(v);
                }
            }
            _ => return Err(JobEventError::BadTag),
        }
    }
    let (Some(p), Some(grant_tag), Some(project)) = (p, grant_tag, project) else {
        return Err(JobEventError::BadTag);
    };
    let owner_hex = grant_tag.get(1).ok_or(JobEventError::BadGrant)?;
    let owner = PublicKey::from_hex(owner_hex).map_err(|_| JobEventError::BadGrant)?;

    // The signer decides the role; the grant is verified against the producer
    // it names, which is the signer or the recipient accordingly.
    let (role, producer) = if event.pubkey == owner {
        (Role::Owner, p)
    } else {
        (Role::Producer, event.pubkey)
    };
    let grant = ScopeGrant::from_tag(grant_tag, &producer)?;
    let bound = match role {
        Role::Producer => p == grant.owner,
        Role::Owner => p == grant.producer,
    };
    if !bound {
        return Err(JobEventError::NotBound);
    }
    if event.created_at.as_secs().abs_diff(now) > MAX_CREATED_AT_SKEW_SECS {
        return Err(JobEventError::Stale);
    }
    if now >= grant.expires_at || event.created_at.as_secs() >= grant.expires_at {
        return Err(JobEventError::Expired);
    }
    if grant.expires_at.saturating_sub(now) > MAX_GRANT_LIFETIME_SECS {
        return Err(JobEventError::BadGrant);
    }
    let want = [&grant.kitchen, &grant.run, &grant.session, &grant.attempt];
    let matches_grant = claims
        .iter()
        .zip(want)
        .all(|(claim, want)| *claim == Some(want.as_str()));
    if !matches_grant || grant.ids_for(project).is_none() {
        return Err(JobEventError::Misplaced);
    }
    match (role, e) {
        (Role::Producer, None) => {}
        (Role::Owner, Some(_)) => {}
        _ => return Err(JobEventError::BadTag),
    }
    Ok(Validated {
        grant,
        role,
        project: project.to_owned(),
        ack_of: e,
    })
}

/// How a heavy-gate admission ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionOutcome {
    /// Admitted to run.
    Admitted,
    /// Gave up waiting.
    TimedOut,
    /// Refused.
    Denied,
}

/// How a named runner ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerOutcome {
    /// The runner passed.
    Passed,
    /// The runner failed.
    Failed,
    /// The runner was skipped.
    Skipped,
    /// The runner could not run.
    Errored,
}

/// Heavy-gate admission timing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeavyGateAdmission {
    /// Milliseconds spent waiting for admission.
    pub wait_ms: u64,
    /// How the wait ended.
    pub outcome: AdmissionOutcome,
}

/// One named runner's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerResult {
    /// Runner name, an identifier of `[A-Za-z0-9_.-]`.
    pub runner: String,
    /// How the runner ended.
    pub outcome: RunnerOutcome,
    /// Wall time in milliseconds.
    pub duration_ms: u64,
}

/// Observed, managed and idle work for the attempt, in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkSplit {
    /// Work observed outside gate management.
    pub observed_ms: u64,
    /// Work managed through the gate.
    pub managed_ms: u64,
    /// Idle time.
    pub idle_ms: u64,
}

/// Controller-assigned job role. The receiver must check this against its launch record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JobRole {
    /// Implementation.
    Implement,
    /// Primary review.
    Review,
    /// Additional review.
    SecondReview,
    /// Advisory pass.
    Advisor,
    /// Read-only investigation.
    Recon,
}

/// Per-turn provider deltas only. Missing measurements stay unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnUsage {
    /// Opaque harness turn UUID, independent of the delivery sequence.
    pub turn_id: uuid::Uuid,
    /// A separate standing-context prompt for the same harness turn.
    pub initial: bool,
    /// Role selected by the job launcher.
    pub role: JobRole,
    /// Includes cache reads and writes.
    pub input_tokens: Option<u64>,
    /// Provider output tokens.
    pub output_tokens: Option<u64>,
    /// Exact provider total, when available.
    pub total_tokens: Option<u64>,
    /// Cached subset of input tokens read.
    pub cache_read_tokens: Option<u64>,
    /// Cached subset of input tokens written.
    pub cache_write_tokens: Option<u64>,
    /// Reported cost rounded to millionths of a US dollar.
    pub cost_microusd: Option<u64>,
}

impl TurnUsage {
    /// Maximum per-turn charge accepted by Order Up, in millionths of a dollar.
    pub const MAX_COST_MICROUSD: u64 = 1_000_000_000_000;

    /// Check the entire delta before either transport journals it.
    pub fn is_valid(&self) -> bool {
        let tokens = [
            self.input_tokens,
            self.output_tokens,
            self.total_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
        ];
        !self.turn_id.is_nil()
            && (tokens.iter().any(Option::is_some) || self.cost_microusd.is_some())
            && tokens
                .into_iter()
                .flatten()
                .all(|v| i32::try_from(v).is_ok())
            && self
                .cost_microusd
                .is_none_or(|v| v <= Self::MAX_COST_MICROUSD)
    }
}

/// The allowlist of v1 telemetry shapes. Anything else is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Body {
    /// Heavy-gate admission timing.
    HeavyGateAdmission(HeavyGateAdmission),
    /// A named runner's result.
    RunnerResult(RunnerResult),
    /// Observed vs managed vs idle work.
    WorkSplit(WorkSplit),
    /// Optional harness-only inference accounting.
    TurnUsage(TurnUsage),
}

impl Body {
    /// Wire `kind` discriminant for this telemetry body.
    pub fn kind(&self) -> &'static str {
        match self {
            Body::HeavyGateAdmission(_) => "heavy_gate_admission",
            Body::RunnerResult(_) => "runner_result",
            Body::WorkSplit(_) => "work_split",
            Body::TurnUsage(_) => "turn_usage",
        }
    }

    fn validate(&self) -> Result<(), JobEventError> {
        match self {
            Body::TurnUsage(u) if !u.is_valid() => Err(JobEventError::InvalidField),
            Body::RunnerResult(r) if !valid_id(&r.runner) => Err(JobEventError::InvalidField),
            _ => Ok(()),
        }
    }
}

/// A decrypted producer message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobMessage {
    /// Payload version.
    pub v: u64,
    /// Payload type; always `message`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Producer-chosen sequence number, stable across retries; the owner
    /// deduplicates and acknowledges by it.
    pub seq: u64,
    /// The scope the message is about; must equal the event's claim tags.
    pub scope: ScopeIds,
    /// The telemetry.
    pub body: Body,
}

/// A decrypted owner acknowledgement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobAck {
    /// Payload version.
    pub v: u64,
    /// Payload type; always `ack`.
    #[serde(rename = "type")]
    pub kind: String,
    /// The acknowledged sequence number.
    pub seq: u64,
    /// The scope acknowledged.
    pub scope: ScopeIds,
}

fn seal<T: Serialize>(
    signer: &Keys,
    recipient: &PublicKey,
    grant: &ScopeGrant,
    ids: &ScopeIds,
    ack_of: Option<&EventId>,
    payload: &T,
    created_at: Timestamp,
) -> Result<Event, JobEventError> {
    let mut plaintext = serde_json::to_string(payload).map_err(|_| JobEventError::Build)?;
    if plaintext.len() > MAX_PLAINTEXT_BYTES {
        plaintext.zeroize();
        return Err(JobEventError::Build);
    }
    let ciphertext = nip44::encrypt(
        signer.secret_key(),
        recipient,
        &plaintext,
        nip44::Version::V2,
    );
    plaintext.zeroize();
    let ciphertext = ciphertext.map_err(|_| JobEventError::Build)?;
    let tag = |parts: [&str; 2]| Tag::parse(parts).map_err(|_| JobEventError::Build);
    let mut tags = vec![
        Tag::public_key(*recipient),
        grant.to_tag()?,
        tag(["kitchen", &ids.kitchen])?,
        tag(["run", &ids.run])?,
        tag(["session", &ids.session])?,
        tag(["attempt", &ids.attempt])?,
        tag([PROJECT_TAG, &ids.project])?,
        Tag::expiration(Timestamp::from(
            created_at.as_secs().saturating_add(EXPIRATION_SECS),
        )),
    ];
    if let Some(id) = ack_of {
        tags.push(tag(["e", &id.to_hex()])?);
    }
    EventBuilder::new(Kind::Custom(KIND), ciphertext)
        .tags(tags)
        .custom_created_at(created_at)
        .sign_with_keys(signer)
        .map_err(|_| JobEventError::Build)
}

/// Build a producer event carrying `body` for `project`, encrypted to the
/// grant's owner. Refuses an expired grant or a project the grant does not
/// allow, before anything is signed.
pub fn build_message(
    producer: &Keys,
    grant: &ScopeGrant,
    project: &str,
    seq: u64,
    body: Body,
    created_at: Timestamp,
) -> Result<Event, JobEventError> {
    if producer.public_key() != grant.producer {
        return Err(JobEventError::NotBound);
    }
    grant.check_live(created_at.as_secs())?;
    body.validate()?;
    let ids = grant.ids_for(project).ok_or(JobEventError::Misplaced)?;
    let message = JobMessage {
        v: PAYLOAD_VERSION,
        kind: "message".into(),
        seq,
        scope: ids.clone(),
        body,
    };
    seal(
        producer,
        &grant.owner,
        grant,
        &ids,
        None,
        &message,
        created_at,
    )
}

/// Build the owner's acknowledgement of `acked`, a producer event it opened.
pub fn build_ack(
    owner: &Keys,
    grant: &ScopeGrant,
    acked: &Event,
    message: &JobMessage,
    created_at: Timestamp,
) -> Result<Event, JobEventError> {
    if owner.public_key() != grant.owner {
        return Err(JobEventError::NotBound);
    }
    grant.check_live(created_at.as_secs())?;
    message.scope.validate()?;
    let ack = JobAck {
        v: PAYLOAD_VERSION,
        kind: "ack".into(),
        seq: message.seq,
        scope: message.scope.clone(),
    };
    seal(
        owner,
        &grant.producer,
        grant,
        &message.scope,
        Some(&acked.id),
        &ack,
        created_at,
    )
}

fn unseal(
    reader: &Keys,
    event: &Event,
    expect: Role,
    now: u64,
) -> Result<(Validated, serde_json::Value), JobEventError> {
    nostr::Event::verify(event).map_err(|_| JobEventError::BadTag)?;
    let validated = validate_event(event, now)?;
    let reads_as = match expect {
        Role::Producer => validated.grant.owner,
        Role::Owner => validated.grant.producer,
    };
    if validated.role != expect || reader.public_key() != reads_as {
        return Err(JobEventError::NotBound);
    }
    let mut plaintext = nip44::decrypt(reader.secret_key(), &event.pubkey, &event.content)
        .map_err(|_| JobEventError::Undecryptable)?;
    let parsed = if plaintext.len() > MAX_PLAINTEXT_BYTES {
        Err(JobEventError::MalformedPayload)
    } else {
        serde_json::from_str::<serde_json::Value>(&plaintext)
            .map_err(|_| JobEventError::MalformedPayload)
    };
    plaintext.zeroize();
    let value = parsed?;
    match value.get("v").and_then(serde_json::Value::as_u64) {
        Some(PAYLOAD_VERSION) => Ok((validated, value)),
        Some(_) => Err(JobEventError::UnsupportedVersion),
        None => Err(JobEventError::MalformedPayload),
    }
}

fn check_scope(validated: &Validated, scope: &ScopeIds) -> Result<(), JobEventError> {
    scope.validate()?;
    if validated.grant.ids_for(&validated.project).as_ref() != Some(scope) {
        return Err(JobEventError::Misplaced);
    }
    Ok(())
}

/// Owner side: verify, decrypt and strictly parse a producer event. Refuses
/// anything [`validate_event`] refuses, a payload whose scope differs from
/// the event's tags, an unsupported version and any unlisted shape.
pub fn open_message(
    owner: &Keys,
    event: &Event,
    now: u64,
) -> Result<(Validated, JobMessage), JobEventError> {
    let (validated, value) = unseal(owner, event, Role::Producer, now)?;
    if value.get("type").and_then(serde_json::Value::as_str) != Some("message") {
        return Err(JobEventError::MalformedPayload);
    }
    let message: JobMessage =
        serde_json::from_value(value).map_err(|_| JobEventError::MalformedPayload)?;
    message.body.validate()?;
    check_scope(&validated, &message.scope)?;
    Ok((validated, message))
}

/// Producer side: verify, decrypt and strictly parse an owner acknowledgement
/// from `owner`, the key that granted this producer's scope.
///
/// `owner` is required because a grant authenticates its *producer*, not its
/// owner: the owner signs the grant, so the owner side of [`open_message`]
/// validates a grant it signed itself, but anyone may mint a grant naming
/// someone else's public key as the producer. Without this check a stranger
/// could self-mint `grant(owner = stranger, producer = this producer)`, seal
/// an acknowledgement under it, and have it accepted here — then
/// [`Outbox::acknowledge`](outbox::Outbox::acknowledge) would drop a pending
/// message the real owner never received.
pub fn open_ack(
    producer: &Keys,
    owner: &PublicKey,
    event: &Event,
    now: u64,
) -> Result<(Validated, JobAck), JobEventError> {
    let (validated, value) = unseal(producer, event, Role::Owner, now)?;
    if validated.grant.owner != *owner {
        return Err(JobEventError::NotBound);
    }
    if value.get("type").and_then(serde_json::Value::as_str) != Some("ack") {
        return Err(JobEventError::MalformedPayload);
    }
    let ack: JobAck = serde_json::from_value(value).map_err(|_| JobEventError::MalformedPayload)?;
    check_scope(&validated, &ack.scope)?;
    Ok((validated, ack))
}

#[cfg(test)]
mod tests;
