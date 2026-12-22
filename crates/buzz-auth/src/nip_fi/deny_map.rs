//! In-memory NIP-FI deny set.
//!
//! Holds `(iss, pubkey) → until` entries.  No persistence — a relay restart
//! forgets active entries (Option B, as decided).  The issuer re-push path is
//! documented as the mitigation but is not implemented here.
//!
//! ## Invariants
//!
//! * **Merge rule**: inserting a new `until` for an existing key retains
//!   `max(existing_until, new_until)` — an accepted disconnect MUST NOT shorten
//!   an active deny. [FI-TRACE-DENY-SET]
//! * **Past-`until` commands**: close sessions but MUST NOT create or shorten
//!   entries.  Concretely, when `new_until < now` the merge still applies the
//!   `max` rule, which preserves any active entry and lets a "no active entry"
//!   case insert with an already-expired value (immediately inactive). [FI-TRACE-DENY-SET]
//! * **Per-issuer capacity cap**: each issuer has a hard ceiling on live entries.
//!   A capacity failure returns `Err(DenySetFull)` without inserting anything —
//!   the spec requires `503` here and neither the jti nor the deny entry is
//!   recorded. [FI-TRACE-DENY-SET]
//! * **Cross-issuer isolation**: capacity of issuer A MUST NOT affect issuer B.
//! * **Cross-pod capacity miss**: `merge_cross_pod_deny` returning `CapacityExceeded`
//!   preserves the existing shard contents; the caller closes the delivered
//!   target's sessions and reports/metrics the outcome.  No issuer-wide denial
//!   is synthesized.  Async propagation loss with issuer re-push is the
//!   sanctioned recovery. [NIP-FI.md:306-336]
//! * **jti reservation** and **deny-entry insertion** are both-or-neither.
//!   [`NipFiDenyMap::reserve`] runs every fallible check and holds a pending
//!   slot against both budgets; [`Reservation::commit`] then cannot fail, and
//!   dropping an uncommitted [`Reservation`] frees the slot.  The command
//!   verifier takes the cross-pod claim between the two. [VerifyCommandJwt step 7]
//! * **Issuer-global scope**: the deny applies across all communities served
//!   under that issuer. [FI-TRACE-DENY-SET]
//! * **Self-eviction**: expired entries and jtis are pruned on write, only when
//!   the shard is at capacity, so the map stays bounded without putting an
//!   O(n) sweep on every write.  Reads compare against `now`, so a lingering
//!   expired entry or jti is never treated as active.

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use nostr::PublicKey;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

// ── Error type ────────────────────────────────────────────────────────────────

/// Returned when the per-issuer deny-set capacity is exhausted.
///
/// The caller MUST respond `503` and MUST NOT record the jti; the same signed
/// command remains replayable (the command identity was not consumed).
/// [VerifyCommandJwt step 7]
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("deny set full for issuer")]
pub struct DenySetFull;

// ── Per-issuer shard ──────────────────────────────────────────────────────────

/// Marks an issuer shard poisoned if a shard mutation unwinds via panic,
/// preserving the fail-closed poison semantics of the former per-shard `Mutex`
/// without imposing an exclusive lock on `is_denied` readers.
struct PoisonOnUnwind<'a> {
    poisoned: &'a AtomicBool,
    armed: bool,
}

impl<'a> PoisonOnUnwind<'a> {
    fn new(poisoned: &'a AtomicBool) -> Self {
        Self {
            poisoned,
            armed: true,
        }
    }

    fn defuse(mut self) {
        self.armed = false;
    }
}

impl Drop for PoisonOnUnwind<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.poisoned.store(true, Ordering::Release);
        }
    }
}

/// One issuer's worth of deny entries and jti deduplication state, protected by
/// DashMap's bucket RwLock (shared reads for `is_denied`, exclusive writes for
/// mutations) and a per-shard poison flag for fail-closed panic handling.
struct IssuerShard {
    poisoned: AtomicBool,
    state: IssuerShardState,
}

impl IssuerShard {
    fn new(capacity: usize) -> Self {
        Self {
            poisoned: AtomicBool::new(false),
            state: IssuerShardState::new(capacity),
        }
    }

    fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    fn mutate<R>(&mut self, f: impl FnOnce(&mut IssuerShardState) -> R) -> R {
        let guard = PoisonOnUnwind::new(&self.poisoned);
        let out = f(&mut self.state);
        guard.defuse();
        out
    }
}

/// Mutable state owned by an [`IssuerShard`].
///
/// Reserve and commit each take the shard write lock separately; the pending
/// slot held between them keeps the jti and deny entry both-or-neither.
struct IssuerShardState {
    /// Active deny entries: 32-byte x-only pubkey → until.
    entries: HashMap<[u8; 32], DateTime<Utc>>,
    /// Reserved jtis: jti string → effective_expiry.  Expired jtis are evicted
    /// when the jti budget is full so the map never grows to replay-corpus size.
    jtis: HashMap<String, DateTime<Utc>>,
    /// Maximum number of deny entries for this issuer.
    capacity: usize,
    /// Maximum number of jti reservations for this issuer.
    /// Bounded separately so an issuer cannot exhaust memory by replaying
    /// distinct jtis faster than they expire, even for already-denied keys.
    /// Set to `capacity * 2` at construction; with each jti capped at
    /// `MAX_JTI_BYTES` this keeps jti memory O(capacity × MAX_JTI_BYTES), with
    /// headroom for in-flight update commands on already-denied keys.
    max_jti_count: usize,
    /// jtis of uncommitted reservations.  Each counts against the jti budget
    /// and is treated as already reserved.
    pending_jtis: HashSet<String>,
    /// Target keys of uncommitted reservations, with their count.  A key not
    /// in `entries` occupies one entry slot however many reservations name it.
    /// Eviction keeps entries for these keys so commit never needs a new slot.
    pending_keys: HashMap<[u8; 32], usize>,
}

impl IssuerShardState {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            jtis: HashMap::new(),
            capacity,
            // JTI resource bound: allow up to 2× capacity JTI reservations.
            // This gives one active command per entry slot plus headroom for
            // one in-flight update command per already-denied key without
            // blocking normal operation.  Still O(capacity) memory.
            max_jti_count: capacity.saturating_mul(2).max(1),
            pending_jtis: HashSet::new(),
            pending_keys: HashMap::new(),
        }
    }

    /// Entry slots in use: live-or-expired entries plus pending new keys.
    fn entry_slots(&self) -> usize {
        let pending_new = self
            .pending_keys
            .keys()
            .filter(|k| !self.entries.contains_key(*k))
            .count();
        self.entries.len() + pending_new
    }

    /// Evict expired entries and jtis.  O(n); called only from
    /// [`Self::full_after_eviction`] so the common write path never stalls
    /// `is_denied` readers behind a sweep.
    ///
    /// State named by a pending reservation is kept: its slot is already
    /// counted, so dropping it would let another reservation take the slot
    /// the commit relies on.
    fn evict_expired(&mut self, now: DateTime<Utc>) {
        let (pending_keys, pending_jtis) = (&self.pending_keys, &self.pending_jtis);
        self.entries
            .retain(|k, until| *until > now || pending_keys.contains_key(k));
        self.jtis
            .retain(|j, exp| *exp > now || pending_jtis.contains(j));
    }

    /// True if `full` holds even after evicting expired state.  The sweep runs
    /// only when `full` already holds.
    fn full_after_eviction(&mut self, now: DateTime<Utc>, full: impl Fn(&Self) -> bool) -> bool {
        if !full(self) {
            return false;
        }
        self.evict_expired(now);
        full(self)
    }

    /// True if `(iss, pubkey)` has an active deny entry (`now < until`).
    fn is_denied(&self, pubkey: &[u8; 32], now: DateTime<Utc>) -> bool {
        self.entries
            .get(pubkey)
            .map(|until| now < *until)
            .unwrap_or(false)
    }

    /// Run every fallible check and hold a pending slot for `(jti, key)`.
    ///
    /// Eviction may run first, but it only drops expired state that no
    /// pending reservation names, which is always safe.
    fn reserve(
        &mut self,
        jti: &str,
        pubkey: [u8; 32],
        now: DateTime<Utc>,
    ) -> Result<(), ReserveError> {
        // Replay check: a live or pending jti → AuthorizationDenied.  An
        // expired, not-yet-evicted reservation is treated as absent.
        if self.pending_jtis.contains(jti) || self.jtis.get(jti).is_some_and(|exp| *exp > now) {
            return Err(ReserveError::JtiAlreadyReserved);
        }

        // JTI resource bound: cap jti reservations at max_jti_count so an
        // issuer cannot exhaust memory by sending distinct jtis for already-denied
        // keys faster than they expire.  Uses CapacityExceeded so the caller
        // responds 503 and the command remains replayable (jti not burned).
        // Overwriting an expired reservation of the same jti does not grow the map.
        if !self.jtis.contains_key(jti)
            && self.full_after_eviction(now, |s| {
                s.jtis.len() + s.pending_jtis.len() >= s.max_jti_count
            })
        {
            return Err(ReserveError::CapacityExceeded);
        }

        // Entry capacity: an existing or already-pending key needs no new slot.
        if !self.entries.contains_key(&pubkey)
            && !self.pending_keys.contains_key(&pubkey)
            && self.full_after_eviction(now, |s| s.entry_slots() >= s.capacity)
        {
            return Err(ReserveError::CapacityExceeded);
        }

        self.pending_jtis.insert(jti.to_owned());
        *self.pending_keys.entry(pubkey).or_default() += 1;
        Ok(())
    }

    /// Drop a pending reservation's hold on its jti and key.
    fn release(&mut self, jti: &str, pubkey: &[u8; 32]) {
        self.pending_jtis.remove(jti);
        if let Some(count) = self.pending_keys.get_mut(pubkey) {
            *count -= 1;
            if *count == 0 {
                self.pending_keys.remove(pubkey);
            }
        }
    }

    /// Turn a pending reservation into the jti reservation plus deny entry.
    /// Infallible: [`Self::reserve`] already holds both slots.
    fn commit(
        &mut self,
        jti: &str,
        jti_effective_expiry: DateTime<Utc>,
        pubkey: [u8; 32],
        until: DateTime<Utc>,
    ) {
        self.release(jti, &pubkey);
        let effective_until = match self.entries.get(&pubkey) {
            Some(&existing) => existing.max(until),
            None => until,
        };
        self.entries.insert(pubkey, effective_until);
        self.jtis.insert(jti.to_owned(), jti_effective_expiry);
    }

    /// Insert or `max(existing_until, until)`-merge a deny entry.
    ///
    /// Used directly for cross-pod propagation, where replay idempotency is
    /// achieved by the merge rule alone — no jti tracking needed.
    /// Returns `Err(CapacityExceeded)` without mutating the entry map if the
    /// key is new and the shard is full even after eviction.
    fn merge_entry(
        &mut self,
        pubkey: [u8; 32],
        until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), CapacityExceeded> {
        // Overwriting an existing (active or expired) entry never grows the
        // map, and a pending key already holds the slot this entry fills.
        if !self.entries.contains_key(&pubkey)
            && !self.pending_keys.contains_key(&pubkey)
            && self.full_after_eviction(now, |s| s.entry_slots() >= s.capacity)
        {
            return Err(CapacityExceeded);
        }

        let effective_until = match self.entries.get(&pubkey) {
            Some(&existing) => existing.max(until),
            None => until,
        };
        self.entries.insert(pubkey, effective_until);
        Ok(())
    }
}

/// A pending slot in one issuer shard for a command's jti and deny entry.
///
/// [`Self::commit`] turns it into the jti reservation plus deny entry;
/// dropping it uncommitted (any error, or a cancelled future) frees the slot.
#[must_use = "dropping a reservation releases it"]
pub(crate) struct Reservation {
    shards: Arc<DashMap<String, IssuerShard>>,
    issuer: String,
    jti: String,
    /// `None` once committed.
    pubkey: Option<[u8; 32]>,
}

impl Reservation {
    /// Record the jti and max-merge the deny entry.  Cannot fail on capacity.
    pub(crate) fn commit(mut self, jti_effective_expiry: DateTime<Utc>, until: DateTime<Utc>) {
        let pubkey = self.pubkey.take().expect("reservation not yet committed");
        self.with_shard(|state| state.commit(&self.jti, jti_effective_expiry, pubkey, until));
    }

    /// Shards are never removed, so the reserved shard exists.  A poisoned
    /// shard is still entered for cleanup: `is_denied` already fails closed
    /// for it, and release must not panic in `Drop`.
    fn with_shard(&self, f: impl FnOnce(&mut IssuerShardState)) {
        if let Some(mut shard) = self.shards.get_mut(&self.issuer) {
            shard.mutate(f);
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(pubkey) = self.pubkey.take() {
            self.with_shard(|state| state.release(&self.jti, &pubkey));
        }
    }
}

/// The shard has no room for a new deny entry, even after eviction.
struct CapacityExceeded;

impl From<CapacityExceeded> for ReserveError {
    fn from(_: CapacityExceeded) -> Self {
        Self::CapacityExceeded
    }
}

/// Reasons an atomic reserve can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReserveError {
    /// The jti was already reserved — replay attempt.
    JtiAlreadyReserved,
    /// Per-issuer capacity ceiling reached.
    CapacityExceeded,
}

/// Outcome of a cross-pod deny merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrossPodMergeResult {
    /// Entry was inserted or updated (max-merge applied).
    Merged,
    /// Issuer is not locally configured; message rejected.
    UnknownIssuer,
    /// Per-issuer capacity ceiling reached; the missed entry was not recorded.
    /// The caller should close any sessions matching the delivered target despite
    /// the capacity miss, and report/metric the outcome.
    CapacityExceeded,
    /// Shard mutex is poisoned; issuer is fail-closed.
    ShardPoisoned,
}

// ── Public map ────────────────────────────────────────────────────────────────

/// Relay-wide in-memory NIP-FI deny set.
///
/// One `Arc<NipFiDenyMap>` is held in `AppState`; the HTTP disconnect endpoint
/// and the WS admission check share it.
///
/// The deny-check interface is intentionally transport-agnostic — S5 (HTTP
/// enforcement) calls `is_denied` from HTTP admission without any WS coupling.
#[derive(Clone)]
pub struct NipFiDenyMap {
    /// Per-issuer shards.  DashMap's bucket RwLock allows concurrent `is_denied`
    /// readers without a nested per-shard Mutex; cross-issuer capacity stays
    /// strictly isolated per `IssuerShard`.
    shards: Arc<DashMap<String, IssuerShard>>,
    /// Default per-issuer capacity, used when no issuer-specific override exists.
    default_capacity: usize,
}

/// A per-issuer capacity override supplied at construction time.
#[derive(Debug, Clone)]
pub struct IssuerCapacity {
    /// The exact issuer URI this capacity applies to.
    pub issuer: String,
    /// Maximum number of live deny entries for this issuer.
    pub capacity: usize,
}

impl NipFiDenyMap {
    /// Construct a new deny map.
    ///
    /// `default_capacity` is the per-issuer entry ceiling used for any issuer
    /// not listed in `issuer_capacities`.  Must be > 0.
    ///
    /// A zero capacity would make every command a 503; callers must validate
    /// before construction.
    pub fn new(default_capacity: usize, issuer_capacities: Vec<IssuerCapacity>) -> Self {
        let shards: DashMap<String, IssuerShard> = DashMap::new();
        for ic in issuer_capacities {
            shards.insert(ic.issuer, IssuerShard::new(ic.capacity));
        }
        Self {
            shards: Arc::new(shards),
            default_capacity,
        }
    }

    /// Returns `true` when `(iss, pubkey)` has an active deny entry at `now`.
    ///
    /// Used by S4 (WS admission step 6) and S5 (HTTP admission step 5).
    /// [FI-TRACE-DENY-SET]
    ///
    /// Uses a shared `DashMap::get` read lock and 32-byte key lookup with zero
    /// heap allocation.  Fails **closed**: a poisoned shard returns `true`
    /// (deny) so that a damaged shard cannot silently admit a denied pubkey.
    pub fn is_denied(&self, issuer: &str, pubkey: &PublicKey, now: DateTime<Utc>) -> bool {
        match self.shards.get(issuer) {
            Some(shard) => {
                if shard.is_poisoned() {
                    true // poisoned shard → fail closed (deny)
                } else {
                    shard.state.is_denied(pubkey.as_bytes(), now)
                }
            }
            None => false,
        }
    }

    /// Hold a pending slot for `(iss, jti)` and the deny entry for `pubkey`.
    ///
    /// * `Ok(reservation)` — both budgets hold a slot until the reservation is
    ///   committed or dropped.
    /// * `Err(ReserveError::JtiAlreadyReserved)` — replay (live or pending
    ///   jti); map is unchanged, caller responds `AuthorizationDenied`.
    /// * `Err(ReserveError::CapacityExceeded)` — full or poisoned; map is
    ///   unchanged, caller responds `503 deny set full`.
    ///
    /// [VerifyCommandJwt step 7]
    pub(crate) fn reserve(
        &self,
        issuer: &str,
        jti: &str,
        pubkey: &PublicKey,
        now: DateTime<Utc>,
    ) -> Result<Reservation, ReserveError> {
        let pubkey_bytes = pubkey.to_bytes();
        if let Some(mut shard) = self.shards.get_mut(issuer) {
            if shard.is_poisoned() {
                return Err(ReserveError::CapacityExceeded); // poisoned = fail closed
            }
            shard.mutate(|state| state.reserve(jti, pubkey_bytes, now))?;
        } else {
            let mut shard = self
                .shards
                .entry(issuer.to_owned())
                .or_insert_with(|| IssuerShard::new(self.default_capacity));
            if shard.is_poisoned() {
                return Err(ReserveError::CapacityExceeded); // poisoned = fail closed
            }
            shard.mutate(|state| state.reserve(jti, pubkey_bytes, now))?;
        }
        Ok(Reservation {
            shards: Arc::clone(&self.shards),
            issuer: issuer.to_owned(),
            jti: jti.to_owned(),
            pubkey: Some(pubkey_bytes),
        })
    }

    /// Reserve and immediately commit, for tests of the local map alone.
    #[cfg(test)]
    pub(crate) fn atomic_reserve_and_insert(
        &self,
        issuer: &str,
        jti: &str,
        jti_effective_expiry: DateTime<Utc>,
        pubkey: &PublicKey,
        until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), ReserveError> {
        self.reserve(issuer, jti, pubkey, now)?
            .commit(jti_effective_expiry, until);
        Ok(())
    }

    /// Merge a cross-pod deny entry (e.g. from Redis propagation).
    ///
    /// Idempotent: repeated delivery of the same `(issuer, pubkey, until)` is
    /// a no-op due to the `max(until)` merge rule.  No synthetic jti is
    /// allocated — replay idempotency is structural, not tracked.
    ///
    /// Only merges into **locally-configured** issuer shards.  An unknown
    /// issuer returns [`CrossPodMergeResult::UnknownIssuer`] so the consumer
    /// can reject without allocating state.
    ///
    /// On capacity exhaustion, returns [`CrossPodMergeResult::CapacityExceeded`]
    /// without altering the shard.  The caller is responsible for closing the
    /// delivered target's sessions and reporting/metricing the outcome; no
    /// issuer-wide denial is synthesized.  [NIP-FI.md:306-336]
    pub fn merge_cross_pod_deny(
        &self,
        issuer: &str,
        pubkey: &PublicKey,
        until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> CrossPodMergeResult {
        // Only operate on pre-configured shards — never allocate for unknown issuers.
        match self.shards.get_mut(issuer) {
            None => CrossPodMergeResult::UnknownIssuer,
            Some(mut shard) => {
                if shard.is_poisoned() {
                    // Shard is poisoned — `is_denied` already returns `true`,
                    // so the issuer is implicitly fail-closed without any
                    // explicit write.
                    CrossPodMergeResult::ShardPoisoned
                } else {
                    match shard.mutate(|state| state.merge_entry(pubkey.to_bytes(), until, now)) {
                        Ok(()) => CrossPodMergeResult::Merged,
                        Err(CapacityExceeded) => {
                            // Cannot record the deny entry — return the outcome so
                            // the caller can close the delivered target's sessions
                            // and report/metric the capacity miss.  No issuer-wide
                            // denial is synthesized; active entries are preserved.
                            // [NIP-FI.md:306-336]
                            CrossPodMergeResult::CapacityExceeded
                        }
                    }
                }
            }
        }
    }

    /// Hex encoding of `pubkey`, for downstream logging and wire use.
    pub fn pubkey_hex(pubkey: &PublicKey) -> String {
        pubkey.to_hex()
    }

    /// Poisons `iss`'s shard via a real unwind panic so tests outside this
    /// crate can drive the fail-closed `ShardPoisoned` paths.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn poison_shard_for_test(&self, iss: &str) {
        let shards = Arc::clone(&self.shards);
        let iss = iss.to_owned();
        let _ = std::thread::spawn(move || {
            let mut shard = shards.get_mut(&iss).expect("shard must exist");
            shard.mutate(|_| panic!("intentional shard poison (test)"));
        })
        .join();
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};
    use nostr::Keys;

    fn key() -> PublicKey {
        Keys::generate().public_key()
    }

    fn map() -> NipFiDenyMap {
        NipFiDenyMap::new(100, vec![])
    }

    fn iss() -> &'static str {
        "https://issuer.example.com"
    }

    // ── FI-TRACE-DENY-SET: basic admit/deny ──────────────────────────────────

    #[test]
    fn not_denied_when_no_entry() {
        let m = map();
        assert!(
            !m.is_denied(iss(), &key(), Utc::now()),
            "no entry → admitted"
        );
    }

    #[test]
    fn denied_when_active_entry() {
        let m = map();
        let k = key();
        let until = Utc::now() + Duration::seconds(300);
        m.atomic_reserve_and_insert(iss(), "jti-1", until, &k, until, Utc::now())
            .expect("first insert");
        assert!(m.is_denied(iss(), &k, Utc::now()), "active entry → denied");
    }

    #[test]
    fn admitted_after_until_expires() {
        let m = map();
        let k = key();
        let until = Utc::now() - Duration::seconds(1); // already expired
        m.atomic_reserve_and_insert(iss(), "jti-exp", until, &k, until, Utc::now())
            .expect("insert with past-until");
        // is_denied with `now` past `until` → not denied
        assert!(
            !m.is_denied(iss(), &k, Utc::now()),
            "expired entry → admitted"
        );
    }

    // ── FI-TRACE-DENY-SET: merge rule ────────────────────────────────────────

    #[test]
    fn merge_rule_longer_command_wins() {
        let m = map();
        let k = key();
        let now = Utc::now();
        let longer = now + Duration::seconds(600);
        let shorter = now + Duration::seconds(300);

        // Insert longer first.
        m.atomic_reserve_and_insert(iss(), "jti-A", longer, &k, longer, now)
            .expect("insert longer");
        // Insert shorter — must not shorten.
        m.atomic_reserve_and_insert(iss(), "jti-B", shorter, &k, shorter, now)
            .expect("insert shorter");

        // Check just before shorter would expire (still in longer window).
        let check_time = now + Duration::seconds(400);
        assert!(
            m.is_denied(iss(), &k, check_time),
            "merge rule: longer deny survives shorter command"
        );
    }

    #[test]
    fn merge_rule_longer_command_second_wins() {
        let m = map();
        let k = key();
        let now = Utc::now();
        let shorter = now + Duration::seconds(300);
        let longer = now + Duration::seconds(600);

        // Insert shorter first, then longer.
        m.atomic_reserve_and_insert(iss(), "jti-A", shorter, &k, shorter, now)
            .expect("insert shorter");
        m.atomic_reserve_and_insert(iss(), "jti-B", longer, &k, longer, now)
            .expect("insert longer");

        let check_time = now + Duration::seconds(400);
        assert!(
            m.is_denied(iss(), &k, check_time),
            "delivery order does not matter — longer wins regardless"
        );
    }

    #[test]
    fn past_until_command_over_active_entry_leaves_active_unchanged() {
        let m = map();
        let k = key();
        let now = Utc::now();
        let active_until = now + Duration::seconds(600);
        let past_until = now - Duration::seconds(60);

        // Active entry first.
        m.atomic_reserve_and_insert(iss(), "jti-A", active_until, &k, active_until, now)
            .expect("insert active");

        // Past-until command: max(active_until, past_until) = active_until.
        m.atomic_reserve_and_insert(iss(), "jti-B", past_until, &k, past_until, now)
            .expect("past-until insert");

        // Active entry unchanged.
        let check_time = now + Duration::seconds(400);
        assert!(
            m.is_denied(iss(), &k, check_time),
            "past-until command must not shorten active deny"
        );
    }

    #[test]
    fn past_until_command_absent_entry_inserts_expired() {
        let m = map();
        let k = key();
        let now = Utc::now();
        let past_until = now - Duration::seconds(60);

        // Past-until, no existing entry → insert with expired value → immediately inactive.
        m.atomic_reserve_and_insert(iss(), "jti-A", past_until, &k, past_until, now)
            .expect("past-until on absent entry");

        // Not denied (entry is immediately expired).
        assert!(
            !m.is_denied(iss(), &k, now),
            "past-until with no prior entry creates no future denial"
        );
    }

    // ── Replay prevention ────────────────────────────────────────────────────

    #[test]
    fn jti_replay_is_rejected() {
        let m = map();
        let k = key();
        let until = Utc::now() + Duration::seconds(300);

        m.atomic_reserve_and_insert(iss(), "jti-same", until, &k, until, Utc::now())
            .expect("first use");
        let result = m.atomic_reserve_and_insert(iss(), "jti-same", until, &k, until, Utc::now());
        assert_eq!(
            result,
            Err(ReserveError::JtiAlreadyReserved),
            "replayed jti must be rejected"
        );
    }

    // ── Capacity ─────────────────────────────────────────────────────────────

    #[test]
    fn jti_resource_bound_limits_replay_state_for_already_denied_keys() {
        // max_jti_count = capacity * 2 = 4 (for capacity=2).
        // Fill all 4 JTI slots across 2 keys, then verify a fifth jti is rejected.
        // This proves the bound is enforced even though entry capacity is not
        // exhausted (only 2 entries for 2 keys, entry capacity is 2 — no new
        // entries would be inserted).
        //
        // Mutation anchor: removing the JTI resource-bound check would let
        // the jtis map grow without limit even though no new deny entries are
        // added (because the update path bypasses the entry-capacity check).
        let m = NipFiDenyMap::new(
            2,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 2,
            }],
        );
        let now = Utc::now();
        let until = now + Duration::seconds(300);
        let k1 = key();
        let k2 = key();

        // 4 commands across 2 keys: fills all 4 JTI slots (2 per key, 2*2=4).
        m.atomic_reserve_and_insert(iss(), "jti-k1-a", until, &k1, until, now)
            .expect("k1 first command");
        m.atomic_reserve_and_insert(
            iss(),
            "jti-k1-b",
            until + Duration::seconds(1),
            &k1,
            until + Duration::seconds(1),
            now,
        )
        .expect("k1 second command (update, within jti bound)");
        m.atomic_reserve_and_insert(iss(), "jti-k2-a", until, &k2, until, now)
            .expect("k2 first command");
        m.atomic_reserve_and_insert(
            iss(),
            "jti-k2-b",
            until + Duration::seconds(1),
            &k2,
            until + Duration::seconds(1),
            now,
        )
        .expect("k2 second command (update, within jti bound)");

        // 5th JTI: max_jti_count=4 exhausted → CapacityExceeded.
        let result = m.atomic_reserve_and_insert(
            iss(),
            "jti-k1-c",
            until + Duration::seconds(2),
            &k1,
            until + Duration::seconds(2),
            now,
        );
        assert_eq!(
            result,
            Err(ReserveError::CapacityExceeded),
            "jti resource bound must reject the fifth jti (max_jti_count=4 exhausted)"
        );
    }

    #[test]
    fn capacity_exceeded_returns_error_without_inserting() {
        // Capacity = 2, three distinct pubkeys.
        let m = NipFiDenyMap::new(2, vec![]);
        let now = Utc::now();
        let until = now + Duration::seconds(300);

        let k1 = key();
        let k2 = key();
        let k3 = key();

        m.atomic_reserve_and_insert(iss(), "jti-1", until, &k1, until, now)
            .expect("k1");
        m.atomic_reserve_and_insert(iss(), "jti-2", until, &k2, until, now)
            .expect("k2");
        let result = m.atomic_reserve_and_insert(iss(), "jti-3", until, &k3, until, now);
        assert_eq!(
            result,
            Err(ReserveError::CapacityExceeded),
            "third distinct key must be rejected when cap=2"
        );
        // k3 is NOT denied (entry was not inserted).
        assert!(!m.is_denied(iss(), &k3, now), "k3 must not be denied");
    }

    #[test]
    fn update_to_existing_key_does_not_count_against_entry_capacity() {
        // capacity=2: two entry slots, but only one is used.
        // An update to the existing key uses the second JTI slot but does NOT
        // add a second entry — verifies the entry-capacity check allows updates.
        // (JTI capacity is a separate bound: capacity=2 gives max_jti_count=2,
        // so the second JTI fits without hitting the JTI resource bound either.)
        let m = NipFiDenyMap::new(2, vec![]);
        let now = Utc::now();
        let k = key();
        let until_a = now + Duration::seconds(300);
        let until_b = now + Duration::seconds(600);

        m.atomic_reserve_and_insert(iss(), "jti-a", until_a, &k, until_a, now)
            .expect("first insert");
        // Same key, longer until — entry count stays at 1 (update), jti count goes to 2.
        m.atomic_reserve_and_insert(iss(), "jti-b", until_b, &k, until_b, now)
            .expect("update same key must succeed: only one entry used, entry-capacity is 2");

        assert!(
            m.is_denied(iss(), &k, now + Duration::seconds(400)),
            "updated entry is active"
        );
    }

    #[test]
    fn cross_issuer_capacity_is_independent() {
        let iss_a = "https://a.example.com";
        let iss_b = "https://b.example.com";
        // issuer A has capacity 1
        let m = NipFiDenyMap::new(
            100,
            vec![IssuerCapacity {
                issuer: iss_a.to_owned(),
                capacity: 1,
            }],
        );

        let now = Utc::now();
        let until = now + Duration::seconds(300);
        let k1 = key();
        let k2 = key();
        let k3 = key();

        // Fill issuer A.
        m.atomic_reserve_and_insert(iss_a, "jti-a1", until, &k1, until, now)
            .expect("iss_a k1");
        // Issuer B is at default capacity (100) → must accept.
        m.atomic_reserve_and_insert(iss_b, "jti-b1", until, &k2, until, now)
            .expect("iss_b k2 must succeed independent of iss_a capacity");
        // Issuer A is at capacity 1 → must reject.
        let result = m.atomic_reserve_and_insert(iss_a, "jti-a2", until, &k3, until, now);
        assert_eq!(
            result,
            Err(ReserveError::CapacityExceeded),
            "iss_a capacity exhaustion must not affect iss_b, and vice versa"
        );
    }

    // ── Poison-path: is_denied must fail closed ───────────────────────────────

    #[test]
    fn poisoned_shard_is_denied_fails_closed() {
        let iss = "https://poison.example.com";
        // Construct the map with a pre-registered shard for this issuer.
        let m = std::sync::Arc::new(NipFiDenyMap::new(
            10,
            vec![IssuerCapacity {
                issuer: iss.to_owned(),
                capacity: 10,
            }],
        ));
        let m_clone = std::sync::Arc::clone(&m);
        let k = key();

        // Poison the real IssuerShard by spawning a thread that mutates the
        // shard and panics mid-mutation.
        let _ = std::thread::spawn(move || {
            let mut shard_ref = m_clone.shards.get_mut(iss).expect("shard must exist");
            shard_ref.mutate(|_| panic!("intentional poison"));
        })
        .join(); // Err(_) expected — that's the proof the thread panicked.

        // The shard is now poisoned.  is_denied must return true (fail closed).
        // Mutation anchor: reverting unwrap_or(true) → unwrap_or(false) makes
        // this assertion fail — that is the defect Thufir identified in pass 1.
        assert!(
            m.is_denied(iss, &k, Utc::now()),
            "poisoned shard must return true from is_denied (fail closed)"
        );

        // Confirm the normal path still works on a clean map.
        let clean = std::sync::Arc::new(NipFiDenyMap::new(
            10,
            vec![IssuerCapacity {
                issuer: iss.to_owned(),
                capacity: 10,
            }],
        ));
        let k2 = key();
        let until2 = Utc::now() + Duration::seconds(300);
        clean
            .atomic_reserve_and_insert(iss, "jti-clean", until2, &k2, until2, Utc::now())
            .expect("insert on clean map");
        assert!(
            clean.is_denied(iss, &k2, Utc::now()),
            "active entry on clean map must return true"
        );
    }

    // ── remote_merge: idempotent cross-pod semantics ─────────────────────────

    #[test]
    fn remote_merge_shorter_after_longer_does_not_shorten() {
        // Map with iss() pre-registered so merge_cross_pod_deny can operate on it.
        let m = NipFiDenyMap::new(
            100,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 100,
            }],
        );
        let k = key();
        let now = Utc::now();
        let longer = now + Duration::seconds(600);
        let shorter = now + Duration::seconds(300);

        // First merge: longer.
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k, longer, now),
            CrossPodMergeResult::Merged
        );
        // Second merge: shorter — must not shorten.
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k, shorter, now),
            CrossPodMergeResult::Merged
        );
        // At 400s: still denied (longer wins).
        assert!(
            m.is_denied(iss(), &k, now + Duration::seconds(400)),
            "shorter-after-longer remote merge must not shorten the deny"
        );
    }

    #[test]
    fn remote_merge_replay_is_idempotent() {
        // Map with iss() pre-registered so merge_cross_pod_deny can operate on it.
        let m = NipFiDenyMap::new(
            100,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 100,
            }],
        );
        let k = key();
        let now = Utc::now();
        let until = now + Duration::seconds(300);

        // Deliver twice.
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k, until, now),
            CrossPodMergeResult::Merged
        );
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k, until, now),
            CrossPodMergeResult::Merged
        );
        // Still denied at 200s (no spurious second-insert count growth).
        assert!(
            m.is_denied(iss(), &k, now + Duration::seconds(200)),
            "replay must be idempotent"
        );
    }

    #[test]
    fn remote_merge_unknown_issuer_rejected() {
        let m = map(); // default issuer is "https://issuer.example.com", not "unknown"
        let k = key();
        let until = Utc::now() + Duration::seconds(300);
        assert_eq!(
            m.merge_cross_pod_deny("https://unknown.example.com", &k, until, Utc::now()),
            CrossPodMergeResult::UnknownIssuer,
            "unknown issuer must be rejected without allocating state"
        );
        // No shard was created for the unknown issuer.
        assert!(
            m.shards.get("https://unknown.example.com").is_none(),
            "no shard must be allocated for unknown issuer"
        );
    }

    // ── remote_merge: capacity oracle (two-pod divergent model) ──────────────
    //
    // Verifies that ordinary remote capacity exhaustion leaves active entries
    // intact, returns the capacity outcome, and does NOT synthesize issuer-wide
    // denial or unrelated-key denial.  Uses two capacity-1 maps modeling
    // divergent pods with the same issuer.
    //
    // Mandatory reds:
    //  (a) guard/evict the active entry on capacity → original k1 entry gone;
    //      entry-retention assertion fails
    //  (b) synthesize issuer-wide denial (set blocked) → missed-target and
    //      unrelated-key is_denied assertions fail
    //  (c) admit at exact equality (use <= instead of <) → equality assertion fails

    #[test]
    fn remote_merge_of_pending_key_uses_its_reserved_slot() {
        // Another pod wins the shared claim for k while this pod's reservation
        // for k is pending; the propagated deny must land and survive the
        // local reservation being dropped, without exceeding capacity.
        let now = Utc::now();
        let until = now + Duration::seconds(300);
        let (k, other) = (key(), key());
        let m = NipFiDenyMap::new(
            1,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 1,
            }],
        );
        let pending = m.reserve(iss(), "jti-local", &k, now).expect("slot free");

        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k, until, now),
            CrossPodMergeResult::Merged
        );
        drop(pending);

        assert!(m.is_denied(iss(), &k, now), "the remote deny must survive");
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &other, until, now),
            CrossPodMergeResult::CapacityExceeded,
            "k still holds the only slot"
        );
    }

    #[test]
    fn commit_after_remote_merge_of_pending_key_max_merges_into_one_entry() {
        let now = Utc::now();
        let (remote_until, local_until) =
            (now + Duration::seconds(600), now + Duration::seconds(300));
        let (k, other) = (key(), key());
        let m = NipFiDenyMap::new(
            1,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 1,
            }],
        );
        let pending = m.reserve(iss(), "jti-local", &k, now).expect("slot free");
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k, remote_until, now),
            CrossPodMergeResult::Merged
        );
        pending.commit(local_until, local_until);

        assert!(
            m.is_denied(iss(), &k, local_until + Duration::seconds(1)),
            "the later until wins"
        );
        assert!(!m.is_denied(iss(), &k, remote_until));
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &other, remote_until, now),
            CrossPodMergeResult::CapacityExceeded,
            "still one entry"
        );
    }

    #[test]
    fn remote_merge_capacity_exceeded_preserves_active_entry_and_does_not_deny_missed_or_unrelated()
    {
        // Two capacity-1 maps modeling divergent pods (pod A, pod B).
        // Pod A locally contains target k_a; pod B locally contains target k_b.
        // Both have the same finite TTL.
        let now = Utc::now();
        let until = now + Duration::seconds(300);
        let k_a = key();
        let k_b = key();
        let k_unrelated = key();

        let make_map = |local_key: &PublicKey| {
            let m = NipFiDenyMap::new(
                1,
                vec![IssuerCapacity {
                    issuer: iss().to_owned(),
                    capacity: 1,
                }],
            );
            // Pre-fill with the local target.
            m.atomic_reserve_and_insert(iss(), "jti-local", until, local_key, until, now)
                .expect("local pre-fill must succeed");
            m
        };

        // Pod A map: has k_a, receives k_b cross-pod.
        let map_a = make_map(&k_a);
        let result_a = map_a.merge_cross_pod_deny(iss(), &k_b, until, now);
        assert_eq!(
            result_a,
            CrossPodMergeResult::CapacityExceeded,
            "cross-delivery of k_b to pod A (capacity=1, already holds k_a) must return CapacityExceeded"
        );
        // Pod A still has its original k_a entry — capacity miss must not evict.
        assert!(
            map_a.is_denied(iss(), &k_a, now),
            "pod A must still deny k_a after capacity miss"
        );
        // Pod A must NOT deny the missed k_b via issuer-wide block.
        assert!(
            !map_a.is_denied(iss(), &k_b, now),
            "pod A must NOT deny missed target k_b — no issuer-wide denial on capacity miss"
        );
        // Pod A must NOT deny an unrelated key.
        assert!(
            !map_a.is_denied(iss(), &k_unrelated, now),
            "pod A must NOT deny unrelated key after capacity miss"
        );

        // Pod B map: has k_b, receives k_a cross-pod.
        let map_b = make_map(&k_b);
        let result_b = map_b.merge_cross_pod_deny(iss(), &k_a, until, now);
        assert_eq!(
            result_b,
            CrossPodMergeResult::CapacityExceeded,
            "cross-delivery of k_a to pod B (capacity=1, already holds k_b) must return CapacityExceeded"
        );
        assert!(
            map_b.is_denied(iss(), &k_b, now),
            "pod B must still deny k_b after capacity miss"
        );
        assert!(
            !map_b.is_denied(iss(), &k_a, now),
            "pod B must NOT deny missed target k_a"
        );

        // At exact equality with the TTL both entries are admitted (now < until fails).
        assert!(
            !map_a.is_denied(iss(), &k_a, until),
            "k_a must be admitted at exact equality with TTL"
        );
        assert!(
            !map_b.is_denied(iss(), &k_b, until),
            "k_b must be admitted at exact equality with TTL"
        );

        // Delayed already-expired remote entry: may return capacity outcome but
        // must not alter the live entry or deny the expired target / unrelated key.
        let expired_until = now - Duration::seconds(1);
        let map_c = make_map(&k_a); // pre-filled with k_a active
        let result_c = map_c.merge_cross_pod_deny(iss(), &k_b, expired_until, now);
        // Expired remote entry is treated as a new (already-expired) entry; since
        // the shard is at capacity merge_cross_pod_deny returns CapacityExceeded.
        // The live k_a entry must remain; k_b and k_unrelated must not be denied.
        assert!(
            map_c.is_denied(iss(), &k_a, now),
            "live k_a must survive a capacity-miss with expired remote target"
        );
        assert!(
            !map_c.is_denied(iss(), &k_b, now),
            "expired k_b must not be map-denied after capacity miss"
        );
        assert!(
            !map_c.is_denied(iss(), &k_unrelated, now),
            "unrelated key must not be denied after capacity miss with expired remote"
        );
        // Confirm the result is CapacityExceeded (expired entry still counts as
        // new against a full shard — it has no active existing entry).
        assert_eq!(
            result_c,
            CrossPodMergeResult::CapacityExceeded,
            "expired remote against full shard must return CapacityExceeded"
        );
    }

    #[test]
    fn remote_merge_poisoned_shard_returns_shard_poisoned() {
        let iss = "https://poison-remote.example.com";
        let m = std::sync::Arc::new(NipFiDenyMap::new(
            10,
            vec![IssuerCapacity {
                issuer: iss.to_owned(),
                capacity: 10,
            }],
        ));
        let m_clone = std::sync::Arc::clone(&m);
        let k = key();
        let until = Utc::now() + Duration::seconds(300);

        // Poison the shard.
        let _ = std::thread::spawn(move || {
            let mut shard_ref = m_clone.shards.get_mut(iss).expect("shard must exist");
            shard_ref.mutate(|_| panic!("intentional poison for remote_merge test"));
        })
        .join();

        assert_eq!(
            m.merge_cross_pod_deny(iss, &k, until, Utc::now()),
            CrossPodMergeResult::ShardPoisoned,
            "poisoned shard must return ShardPoisoned"
        );
    }

    // ── Blocker 2: JTI replay-bound boundary tests ────────────────────────────

    #[test]
    fn concurrent_same_issuer_reservations_do_not_exceed_jti_budget() {
        use std::sync::Barrier;

        // capacity=2 → JTI ceiling = 4.  One pre-denied target key so the
        // deny-entry capacity cannot become the limiting factor.
        let m = Arc::new(NipFiDenyMap::new(
            2,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 2,
            }],
        ));
        let now = Utc::now();
        let until = now + Duration::seconds(300);

        // Pre-deny one key so all subsequent threads are updates (bypass entry cap).
        let pre_key = key();
        m.atomic_reserve_and_insert(iss(), "jti-pre", until, &pre_key, until, now)
            .expect("pre-insert");

        let n_threads: usize = 8;
        let barrier = Arc::new(Barrier::new(n_threads));
        let mut handles = Vec::with_capacity(n_threads);

        for i in 0..n_threads {
            let m_clone = Arc::clone(&m);
            let b = Arc::clone(&barrier);
            let k_clone = pre_key;
            let jti = format!("concurrent-jti-{i}");
            handles.push(std::thread::spawn(move || {
                b.wait(); // release all threads simultaneously
                m_clone.atomic_reserve_and_insert(iss(), &jti, until, &k_clone, until, now)
            }));
        }

        let results: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("thread must not panic"))
            .collect();

        let successes = results.iter().filter(|r| r.is_ok()).count();
        let capacity_exceeded = results
            .iter()
            .filter(|r| matches!(r, Err(ReserveError::CapacityExceeded)))
            .count();

        // The pre-insert consumes 1 JTI slot; ceiling is 4; so exactly 3 of the
        // concurrent threads succeed (4 - 1 = 3 remaining slots).
        assert_eq!(
            successes,
            3,
            "exactly 3 concurrent successes allowed (4 JTI ceiling - 1 pre-used = 3), got {successes}"
        );
        assert_eq!(
            successes + capacity_exceeded,
            n_threads,
            "every result must be Ok or CapacityExceeded"
        );

        // Confirm the shard's JTI count is exactly at the ceiling.
        let live_jtis = m.shards.get(iss()).unwrap().state.jtis.len();
        assert_eq!(
            live_jtis, 4,
            "shard must have exactly 4 live JTIs (ceiling), found {live_jtis}"
        );
    }

    #[test]
    fn jti_budget_rejection_is_unapplied_and_exact_jti_retries_after_expiry() {
        use chrono::TimeZone;

        let cap = 2usize;
        // capacity=2 → JTI ceiling=4.  Use fixed synthetic timestamps.
        let m = NipFiDenyMap::new(
            cap,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: cap,
            }],
        );
        let t0 = Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap();
        let k = key();
        let deny_deadline = t0 + Duration::seconds(10); // existing deny until t0+10s

        // Fill all 4 JTI slots:
        //  jti-0: expiry t0+2s (the short one — will expire first)
        //  jti-1..3: expiry t0+20s
        m.atomic_reserve_and_insert(
            iss(),
            "jti-0",
            t0 + Duration::seconds(2),
            &k,
            deny_deadline,
            t0,
        )
        .expect("slot 0");
        m.atomic_reserve_and_insert(
            iss(),
            "jti-1",
            t0 + Duration::seconds(20),
            &k,
            deny_deadline,
            t0,
        )
        .expect("slot 1");
        m.atomic_reserve_and_insert(
            iss(),
            "jti-2",
            t0 + Duration::seconds(20),
            &k,
            deny_deadline,
            t0,
        )
        .expect("slot 2");
        m.atomic_reserve_and_insert(
            iss(),
            "jti-3",
            t0 + Duration::seconds(20),
            &k,
            deny_deadline,
            t0,
        )
        .expect("slot 3");

        // Attempt candidate JTI X with a long deny deadline (t0+30s).
        // JTI budget is full (4/4) → must fail with CapacityExceeded.
        let x_jti_expiry = t0 + Duration::seconds(25);
        let x_deny_deadline = t0 + Duration::seconds(30);
        let result =
            m.atomic_reserve_and_insert(iss(), "jti-X", x_jti_expiry, &k, x_deny_deadline, t0);
        assert_eq!(
            result,
            Err(ReserveError::CapacityExceeded),
            "JTI budget full → CapacityExceeded"
        );

        // jti-X must NOT be recorded in the JTI set.
        {
            let shard = m.shards.get(iss()).unwrap();
            assert!(
                !shard.state.jtis.contains_key("jti-X"),
                "jti-X must be absent from JTI set after budget rejection"
            );
            // The deny deadline must NOT have been extended (still t0+10s from
            // the last successful insert — the max-merge should not have applied X).
            let stored_until = *shard.state.entries.get(k.as_bytes()).unwrap();
            assert_eq!(
                stored_until, deny_deadline,
                "deny deadline must not be extended by a rejected JTI-budget command"
            );
        }

        // At t0+15s: the deny deadline (t0+10s) has passed → key should be admitted.
        let t_after_deny = t0 + Duration::seconds(15);
        assert!(
            !m.is_denied(iss(), &k, t_after_deny),
            "key must be admitted at t0+15s (deny deadline t0+10s expired)"
        );

        // Now retry jti-X at t0+3s: jti-0 (expiry t0+2s) has expired, freeing a slot.
        // jti-X itself is still valid (expiry t0+25s > t0+3s).
        // Retry uses the same deny_deadline=t0+30s.
        let t_retry = t0 + Duration::seconds(3);
        let result_retry =
            m.atomic_reserve_and_insert(iss(), "jti-X", x_jti_expiry, &k, x_deny_deadline, t_retry);
        assert!(
            result_retry.is_ok(),
            "retry of jti-X after jti-0 expired must succeed, got: {result_retry:?}"
        );

        // jti-X is now in the JTI set.
        {
            let shard = m.shards.get(iss()).unwrap();
            assert!(
                shard.state.jtis.contains_key("jti-X"),
                "jti-X must be present after successful retry"
            );
        }

        // At t0+15s: deny deadline is now t0+30s (max of t0+10s and t0+30s) → denied.
        assert!(
            m.is_denied(iss(), &k, t_after_deny),
            "key must be denied at t0+15s after successful retry (deadline now t0+30s)"
        );
    }

    // ── Eviction only at capacity ─────────────────────────────────────────────

    #[test]
    fn insert_into_shard_full_of_expired_entries_succeeds() {
        use chrono::TimeZone;

        // Mutation anchor: dropping the evict-and-recheck on the entry-capacity
        // path returns a false CapacityExceeded here.
        let m = NipFiDenyMap::new(2, vec![]);
        let t0 = Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap();
        let until = t0 + Duration::seconds(10);
        let (k1, k2, k3) = (key(), key(), key());
        m.atomic_reserve_and_insert(iss(), "jti-1", until, &k1, until, t0)
            .expect("k1");
        m.atomic_reserve_and_insert(iss(), "jti-2", until, &k2, until, t0)
            .expect("k2");

        let later = t0 + Duration::seconds(20);
        let later_until = later + Duration::seconds(10);
        m.atomic_reserve_and_insert(iss(), "jti-3", later_until, &k3, later_until, later)
            .expect("expired entries must not hold capacity against a new insert");
        assert!(m.is_denied(iss(), &k3, later), "k3 must be denied");
        assert!(!m.is_denied(iss(), &k1, later), "expired k1 stays admitted");
    }

    #[test]
    fn write_below_capacity_does_not_sweep_expired_state() {
        use chrono::TimeZone;

        // Mutation anchor: restoring an unconditional sweep on every write
        // evicts k1's expired entry and jti here.
        let m = map();
        let t0 = Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap();
        let until = t0 + Duration::seconds(10);
        let (k1, k2) = (key(), key());
        m.atomic_reserve_and_insert(iss(), "jti-1", until, &k1, until, t0)
            .expect("k1");

        let later = t0 + Duration::seconds(20);
        let later_until = later + Duration::seconds(10);
        m.atomic_reserve_and_insert(iss(), "jti-2", later_until, &k2, later_until, later)
            .expect("k2");

        let shard = m.shards.get(iss()).unwrap();
        assert_eq!(
            shard.state.entries.len(),
            2,
            "below capacity: no entry sweep"
        );
        assert_eq!(shard.state.jtis.len(), 2, "below capacity: no jti sweep");
    }

    #[test]
    fn expired_unevicted_jti_is_not_a_replay() {
        use chrono::TimeZone;

        // Mutation anchor: reverting the replay check to `contains_key` rejects
        // the post-expiry reuse; not overwriting the stored expiry admits the
        // final replay.
        let m = map();
        let t0 = Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap();
        let k = key();
        let until = t0 + Duration::seconds(60);
        m.atomic_reserve_and_insert(iss(), "jti-A", t0 + Duration::seconds(2), &k, until, t0)
            .expect("first reservation");

        // jti-A expired at t0+2 but lingers (shard is far below capacity).
        let t1 = t0 + Duration::seconds(3);
        m.atomic_reserve_and_insert(iss(), "jti-A", t0 + Duration::seconds(30), &k, until, t1)
            .expect("expired reservation must not count as a replay");

        // The re-reservation overwrote the expiry, so jti-A is live again.
        assert_eq!(
            m.atomic_reserve_and_insert(
                iss(),
                "jti-A",
                t0 + Duration::seconds(30),
                &k,
                until,
                t0 + Duration::seconds(5)
            ),
            Err(ReserveError::JtiAlreadyReserved),
            "re-reserved jti must be live until its new expiry"
        );
    }

    #[test]
    fn cross_pod_merge_into_full_shard_evicts_only_expired_entries() {
        use chrono::TimeZone;

        // Mutation anchor: dropping the evict-and-recheck makes the second
        // merge return CapacityExceeded; evicting live entries makes the first
        // merge succeed.
        let m = NipFiDenyMap::new(
            1,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 1,
            }],
        );
        let t0 = Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap();
        let until = t0 + Duration::seconds(10);
        let (k_a, k_b) = (key(), key());
        m.atomic_reserve_and_insert(iss(), "jti-a", until, &k_a, until, t0)
            .expect("fill the single slot");

        let t_live = t0 + Duration::seconds(5);
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k_b, t_live + Duration::seconds(60), t_live),
            CrossPodMergeResult::CapacityExceeded,
            "full shard with a live entry must still reject a new key"
        );
        assert!(m.is_denied(iss(), &k_a, t_live), "live k_a is preserved");

        let t_expired = t0 + Duration::seconds(20);
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k_b, t_expired + Duration::seconds(60), t_expired),
            CrossPodMergeResult::Merged,
            "an expired entry must not hold the slot"
        );
        assert!(m.is_denied(iss(), &k_b, t_expired), "k_b must be denied");
    }

    #[test]
    fn concurrent_is_denied_readers_observe_consistent_state() {
        use std::sync::Barrier;

        let m = Arc::new(NipFiDenyMap::new(
            64,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 64,
            }],
        ));
        let now = Utc::now();
        let until = now + Duration::seconds(300);
        let denied_keys: Vec<PublicKey> = (0..16).map(|_| key()).collect();
        let clean_keys: Vec<PublicKey> = (0..16).map(|_| key()).collect();

        for (i, k) in denied_keys.iter().enumerate() {
            m.atomic_reserve_and_insert(iss(), &format!("jti-r-{i}"), until, k, until, now)
                .expect("seed denied key");
        }

        let n_readers = 8usize;
        let barrier = Arc::new(Barrier::new(n_readers + 1));
        std::thread::scope(|s| {
            for _ in 0..n_readers {
                let m = Arc::clone(&m);
                let b = Arc::clone(&barrier);
                let denied = &denied_keys;
                let clean = &clean_keys;
                s.spawn(move || {
                    b.wait();
                    for _ in 0..200 {
                        for k in denied {
                            assert!(m.is_denied(iss(), k, now));
                        }
                        for k in clean {
                            assert!(!m.is_denied(iss(), k, now));
                        }
                    }
                });
            }

            // Concurrent writer adding unrelated keys while readers hammer `is_denied`.
            let extra_keys: Vec<PublicKey> = (0..16).map(|_| key()).collect();
            barrier.wait();
            for (i, k) in extra_keys.iter().enumerate() {
                assert_eq!(
                    m.merge_cross_pod_deny(iss(), k, until, now),
                    CrossPodMergeResult::Merged,
                    "concurrent merge {i} must succeed"
                );
            }
        });
    }

    #[test]
    fn dropping_reservation_during_external_unwind_releases_slot_without_poisoning() {
        let m = Arc::new(NipFiDenyMap::new(
            1,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 1,
            }],
        ));
        let now = Utc::now();
        let until = now + Duration::seconds(300);
        let (k1, k2) = (key(), key());

        let m_clone = Arc::clone(&m);
        let _ = std::thread::spawn(move || {
            let _pending = m_clone
                .reserve(iss(), "jti-unwind", &k1, now)
                .expect("reserve slot");
            panic!("external panic unrelated to shard mutation");
        })
        .join();

        assert!(
            !m.is_denied(iss(), &k1, now),
            "external panic dropping Reservation must not poison the shard"
        );
        m.atomic_reserve_and_insert(iss(), "jti-after", until, &k2, until, now)
            .expect("released slot must be reusable after external unwind");
        assert!(m.is_denied(iss(), &k2, now));
    }
}
