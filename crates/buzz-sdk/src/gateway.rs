//! Owner-delegated gateway keys for driving the owner's own remote agents.
//!
//! A gateway is a separate key, for example an always-on orchestrator, that
//! the owner explicitly delegates with a signed, expiring, revocable kind
//! [`KIND_AGENT_GATEWAY_DELEGATION`] head. A live delegation lets the gateway
//! do exactly what [`Scope::RemoteAgents`] names: mention-launch the owner's
//! remote agents, prompt them in their channel threads, cancel their turns,
//! and read their observer telemetry. Shared-task admission
//! ([`crate::sharing::policy`]) judges a live gateway as its owner only when
//! the caller binds that gateway key to that owner (the session manager's own
//! Paseo daemon keys). The gateway then gets exactly the owner's sharing
//! permissions there, including teammates' agents that are shared in the
//! channel. A delegation never confers ownership, agent identity, or channel
//! or relay membership.
//!
//! Gateway authority and agent authority are disjoint by construction:
//!
//! - A gateway is named only by an owner-signed delegation head. A NIP-OA
//!   `auth` attestation, which every owned agent carries, is never gateway
//!   authority, and a delegation head is never agent authority.
//! - A key whose kind:0 profile carries any `auth` tag claims to be an agent,
//!   so [`resolve`] refuses it as a gateway even when a delegation names it.
//!   Consumers additionally refuse the owner and the consuming agent itself,
//!   and the relay refuses any key it has recorded as an agent.
//!
//! Every verdict fails closed: a malformed, expired, revoked, future-dated, or
//! over-long head is "not delegated", and callers treat a lookup failure the
//! same way. Only [`live`] and [`resolve`] construct a [`Live`] value, so code
//! holding one holds proof of a verified owner signature.

use std::collections::BTreeMap;

use nostr::{Event, EventBuilder, Keys, Kind, PublicKey, Tag, Timestamp};
use serde::{Deserialize, Serialize};

use crate::{kind::KIND_AGENT_GATEWAY_DELEGATION, SdkError};

/// Longest delegation lifetime, measured from the head's `created_at`.
pub const MAX_DELEGATION_SECS: u64 = 90 * 24 * 60 * 60;

/// Acknowledgement emitted after a guarded write commits.
pub const RENEWED_ACK: &str = "gateway-renewed";

/// Acknowledgement for an exact enabled candidate confirmed under the coordinate lock.
pub const CONFIRMED_ACK: &str = "gateway-confirmed";

/// An ordinary revocation lost a race and must be re-signed after a fresh read.
pub const REVOKE_CONFLICT: &str = "conflict: gateway revocation was superseded";

/// Refusal when the canonical revision cannot be renewed as requested.
pub const RENEWAL_CONFLICT: &str = "conflict: gateway renewal precondition failed";

/// Most live gateways one owner may have. Consumers act on at most this many,
/// newest first, and the harness encrypts each telemetry frame once per live
/// gateway, so the cap also bounds telemetry fan-out.
pub const MAX_LIVE_GATEWAYS: usize = 2;

/// Largest accepted clock skew for a head's `created_at` in the future.
pub const MAX_FUTURE_SKEW_SECS: u64 = 60;

/// Most heads a consumer reads per owner in one lookup. Live heads beyond this
/// window are not seen, which fails closed.
pub const LOOKUP_LIMIT: usize = 32;

/// What a delegation permits. Unknown scopes do not deserialize, so a future
/// scope can never widen an older consumer's acceptance.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub enum Scope {
    /// Drive the signer's own remote agents: thread prompts, mention launch,
    /// `cancel_turn` control frames, and observer telemetry.
    #[serde(rename = "remote-agents")]
    RemoteAgents,
}

/// An owner action a live grant may additionally delegate. Each one is an
/// explicit `["permission", <name>]` tag on an enabled head. Tags outside the
/// signed content keep older consumers, which deny unknown content fields,
/// accepting the same remote-agent grant. An unknown or malformed permission
/// tag grants nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Permission {
    /// Create a new private stream channel and its Paseo workspace for the owner.
    ChannelCreate,
    /// Read the owner's channel rosters, add eligible people as regular
    /// members, and remove regular members.
    ChannelMembers,
    /// Promote regular members to admin and demote admins to regular members.
    ChannelAdmins,
}

impl Permission {
    /// Every permission, in wire order.
    pub const ALL: [Self; 3] = [
        Self::ChannelCreate,
        Self::ChannelMembers,
        Self::ChannelAdmins,
    ];

    /// The tag value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChannelCreate => "channel-create",
            Self::ChannelMembers => "channel-members",
            Self::ChannelAdmins => "channel-admins",
        }
    }

    /// Parse a tag value; unknown values are `None`.
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|permission| permission.as_str() == value)
    }

    fn bit(self) -> u8 {
        match self {
            Self::ChannelCreate => 1,
            Self::ChannelMembers => 2,
            Self::ChannelAdmins => 4,
        }
    }
}

/// A set of [`Permission`]s. The empty set is the default: a grant delegates
/// only [`Scope::RemoteAgents`] unless the owner opted in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Permissions(u8);

impl Permissions {
    /// The empty set.
    pub const NONE: Self = Self(0);

    /// Whether the set holds `permission`.
    pub fn contains(self, permission: Permission) -> bool {
        self.0 & permission.bit() != 0
    }

    /// The set with `permission` added.
    #[must_use]
    pub fn with(self, permission: Permission) -> Self {
        Self(self.0 | permission.bit())
    }

    /// The members, in wire order.
    pub fn iter(self) -> impl Iterator<Item = Permission> {
        Permission::ALL
            .into_iter()
            .filter(move |permission| self.contains(*permission))
    }

    /// The permissions an event's well-formed `["permission", <known>]` tags name.
    pub fn from_tags(event: &Event) -> Self {
        event
            .tags
            .iter()
            .filter_map(|tag| match tag.as_slice() {
                [name, value] if name == "permission" => Permission::parse(value),
                _ => None,
            })
            .fold(Self::NONE, Self::with)
    }
}

impl FromIterator<Permission> for Permissions {
    fn from_iter<I: IntoIterator<Item = Permission>>(iter: I) -> Self {
        iter.into_iter().fold(Self::NONE, Self::with)
    }
}

/// The signed content of one delegation head.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Delegation {
    /// Wire version; currently one.
    pub version: u32,
    /// The delegated gateway key.
    pub gateway: PublicKey,
    /// The only permitted scope.
    pub scope: Scope,
    /// `false` is a durable revocation head.
    pub enabled: bool,
}

/// A verified, unexpired delegation from `owner` to `gateway`.
///
/// Fields are private: the only constructors are [`live`] and [`resolve`],
/// which verify the owner's signature and the head's lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Live {
    event_id: nostr::EventId,
    owner: PublicKey,
    gateway: PublicKey,
    expires_at: u64,
    created_at: u64,
    permissions: Permissions,
}

impl Live {
    /// Exact verified delegation head, including same-second replacements.
    pub fn event_id(&self) -> nostr::EventId {
        self.event_id
    }
    /// The delegating owner (the head's signer).
    pub fn owner(&self) -> PublicKey {
        self.owner
    }

    /// The delegated gateway key.
    pub fn gateway(&self) -> PublicKey {
        self.gateway
    }

    /// NIP-40 expiration, unix seconds.
    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }

    /// The head's `created_at`, unix seconds.
    pub fn created_at(&self) -> u64 {
        self.created_at
    }

    /// The owner actions this head delegates beyond [`Scope::RemoteAgents`].
    pub fn permissions(&self) -> Permissions {
        self.permissions
    }

    /// Whether this delegation is still unexpired at `now`.
    pub fn is_live_at(&self, now: u64) -> bool {
        self.expires_at > now
    }
}

impl Delegation {
    /// Build a grant head for `gateway` that expires at `expires_at`.
    /// The caller signs with the owner's key and must set `created_at` newer
    /// than any existing head for the same gateway.
    pub fn grant(
        gateway: PublicKey,
        expires_at: u64,
        created_at: u64,
    ) -> Result<EventBuilder, SdkError> {
        Self::grant_with(gateway, expires_at, created_at, Permissions::NONE)
    }

    /// [`Self::grant`] that also delegates `permissions`.
    pub fn grant_with(
        gateway: PublicKey,
        expires_at: u64,
        created_at: u64,
        permissions: Permissions,
    ) -> Result<EventBuilder, SdkError> {
        if !lifetime_ok(created_at, expires_at) {
            return Err(SdkError::InvalidInput(format!(
                "gateway delegation must expire within {} days",
                MAX_DELEGATION_SECS / 86_400
            )));
        }
        let tags = permissions
            .iter()
            .map(|permission| Tag::parse(["permission", permission.as_str()]))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SdkError::InvalidTag(e.to_string()))?;
        Ok(Self::build(gateway, true, Some(expires_at), created_at)?.tags(tags))
    }

    /// Build a revocation head for `gateway`. The caller signs with the owner's
    /// key and must set `created_at` newer than the current head.
    pub fn revoke(gateway: PublicKey, created_at: u64) -> Result<EventBuilder, SdkError> {
        Self::build(gateway, false, None, created_at)
    }

    fn build(
        gateway: PublicKey,
        enabled: bool,
        expires_at: Option<u64>,
        created_at: u64,
    ) -> Result<EventBuilder, SdkError> {
        let content = serde_json::to_string(&Self {
            version: 1,
            gateway,
            scope: Scope::RemoteAgents,
            enabled,
        })
        .map_err(|e| SdkError::InvalidInput(e.to_string()))?;
        let mut tags = vec![
            vec!["d".to_string(), gateway.to_hex()],
            vec!["p".to_string(), gateway.to_hex()],
        ];
        if let Some(expires_at) = expires_at {
            tags.push(vec!["expiration".to_string(), expires_at.to_string()]);
        }
        let tags = tags
            .into_iter()
            .map(Tag::parse)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SdkError::InvalidTag(e.to_string()))?;
        Ok(
            EventBuilder::new(Kind::Custom(KIND_AGENT_GATEWAY_DELEGATION as u16), content)
                .tags(tags)
                .custom_created_at(Timestamp::from(created_at)),
        )
    }

    /// Verify the signature, kind, version, unambiguous signed scope, and
    /// lifetime shape of a head. Returns the content and its expiration.
    ///
    /// An enabled head must carry exactly one canonical `expiration` after its
    /// `created_at` and within [`MAX_DELEGATION_SECS`]; a revocation head must
    /// carry none, so no NIP-40 purge can ever remove a revocation. Liveness at
    /// a given time is checked separately by [`live`].
    pub fn parse(event: &Event) -> Result<(Self, Option<u64>), SdkError> {
        if u32::from(event.kind.as_u16()) != KIND_AGENT_GATEWAY_DELEGATION
            || event.verify().is_err()
        {
            return Err(invalid("invalid delegation signature or kind"));
        }
        Self::parse_verified(event)
    }

    fn parse_verified(event: &Event) -> Result<(Self, Option<u64>), SdkError> {
        let delegation: Self = serde_json::from_str(&event.content)
            .map_err(|_| invalid("invalid delegation content"))?;
        if delegation.version != 1 || delegation.gateway == event.pubkey {
            return Err(invalid("invalid delegation version or gateway"));
        }
        let gateway = delegation.gateway.to_hex();
        for name in ["d", "p"] {
            match single(event, name)? {
                Some(value) if value == gateway => {}
                _ => return Err(invalid("ambiguous delegation scope")),
            }
        }
        let expiration = match single(event, "expiration")? {
            Some(text) => Some(canonical_u64(text)?),
            None => None,
        };
        match (delegation.enabled, expiration) {
            (true, Some(expires_at)) if lifetime_ok(event.created_at.as_secs(), expires_at) => {}
            (true, _) => {
                return Err(invalid(
                    "an enabled delegation requires a bounded expiration",
                ))
            }
            (false, None) => {}
            (false, Some(_)) => {
                return Err(invalid("a revocation must not carry an expiration"));
            }
        }
        Ok((delegation, expiration))
    }
}

/// Sign a renewal of an exact retained 90-day gateway grant. Expired grants
/// are eligible while the relay retains them as the canonical revision.
pub fn sign_renewal(
    owner: &Keys,
    gateway: PublicKey,
    previous: &Event,
    now: u64,
) -> Result<Event, SdkError> {
    let previous_expiry = retained_expiry(owner.public_key(), gateway, previous)?;
    let previous_timestamp = previous.created_at.as_secs();
    let created_at = now.max(previous_timestamp.saturating_add(1));
    if created_at > now.saturating_add(MAX_FUTURE_SKEW_SECS) {
        return Err(invalid("gateway revision is too far in the future"));
    }
    let expires_at = created_at
        .checked_add(previous_expiry - previous_timestamp)
        .ok_or_else(|| invalid("gateway renewal timestamp is out of range"))?;
    // Renewal extends the owner's decision; it never widens or drops a permission.
    Delegation::grant_with(
        gateway,
        expires_at,
        created_at,
        Permissions::from_tags(previous),
    )?
    .sign_with_keys(owner)
    .map_err(|error| invalid(&error.to_string()))
}

/// Verify the signer, coordinate, and original lifetime of a retained grant.
pub fn retained_expiry(
    owner: PublicKey,
    gateway: PublicKey,
    head: &Event,
) -> Result<u64, SdkError> {
    let (delegation, expiry) = Delegation::parse(head)?;
    let expiry = expiry.ok_or_else(|| invalid("retained gateway delegation is disabled"))?;
    if head.pubkey != owner
        || delegation.gateway != gateway
        || profile_claims_agent(head)
        || expiry - head.created_at.as_secs() != MAX_DELEGATION_SECS
    {
        return Err(invalid(
            "retained gateway delegation does not match the enrollment",
        ));
    }
    Ok(expiry)
}

/// Outcome of a guarded renewal without a verified commit acknowledgement.
#[derive(Debug, thiserror::Error)]
pub enum RenewalError {
    /// The request is invalid or the relay refused the operation.
    #[error("guarded gateway renewal was refused")]
    Refused,
    /// The atomic precondition failed, including when a previous submission committed.
    #[error("gateway renewal precondition failed")]
    RevisionConflict,
    /// The request may have committed. Reconcile only the signed candidate.
    #[error("guarded gateway renewal was not confirmed")]
    Unconfirmed,
}

/// Submit a previously signed renewal with an exact revision precondition.
pub async fn submit_renewal(
    relay_url: &str,
    owner: &Keys,
    gateway: PublicKey,
    previous: &Event,
    candidate: &Event,
) -> Result<(), RenewalError> {
    use buzz_ws_client::WsClientError;

    for head in [previous, candidate] {
        retained_expiry(owner.public_key(), gateway, head).map_err(|_| RenewalError::Refused)?;
    }
    if candidate.created_at <= previous.created_at {
        return Err(RenewalError::Refused);
    }
    match buzz_ws_client::publish_gateway_renewal(relay_url, owner, previous.id, candidate, 30)
        .await
    {
        Ok(reply) if reply.accepted && reply.message == RENEWED_ACK => Ok(()),
        Ok(reply) if !reply.accepted && reply.message == RENEWAL_CONFLICT => {
            Err(RenewalError::RevisionConflict)
        }
        Ok(reply) if !reply.accepted && reply.message.starts_with("error:") => {
            Err(RenewalError::Unconfirmed)
        }
        Err(WsClientError::EventRejected(_) | WsClientError::AuthFailed(_)) | Ok(_) => {
            Err(RenewalError::Refused)
        }
        Err(_) => Err(RenewalError::Unconfirmed),
    }
}

/// Confirm only this exact pending candidate against all undeleted coordinate rows.
/// The same guarded operation with its own ID as precondition performs no write.
/// An expired canonical candidate can be confirmed; confirmation does not restore access.
pub async fn confirm_renewal(
    relay_url: &str,
    owner: &Keys,
    gateway: PublicKey,
    candidate: &Event,
) -> Result<(), RenewalError> {
    retained_expiry(owner.public_key(), gateway, candidate).map_err(|_| RenewalError::Refused)?;
    match buzz_ws_client::publish_gateway_renewal(relay_url, owner, candidate.id, candidate, 15)
        .await
    {
        Ok(reply) if reply.accepted && reply.message == CONFIRMED_ACK => Ok(()),
        Ok(reply) if !reply.accepted && reply.message == RENEWAL_CONFLICT => {
            Err(RenewalError::RevisionConflict)
        }
        Ok(reply) if !reply.accepted && reply.message.starts_with("error:") => {
            Err(RenewalError::Unconfirmed)
        }
        Err(
            buzz_ws_client::WsClientError::EventRejected(_)
            | buzz_ws_client::WsClientError::AuthFailed(_),
        )
        | Ok(_) => Err(RenewalError::Refused),
        Err(_) => Err(RenewalError::Unconfirmed),
    }
}

/// The live delegation `event` carries from `owner` to `gateway` at `now`, or
/// `None`. Expired, revoked, future-dated, and over-long heads are not live.
///
/// This judges one head in isolation. Use [`resolve`] over relay results so a
/// newer revocation for the same coordinate always wins.
pub fn live(event: &Event, owner: PublicKey, gateway: PublicKey, now: u64) -> Option<Live> {
    if event.pubkey != owner {
        return None;
    }
    let (delegation, expiration) = Delegation::parse(event).ok()?;
    if delegation.gateway != gateway {
        return None;
    }
    live_verified(event, delegation, expiration?, now)
}

fn live_verified(event: &Event, delegation: Delegation, expires_at: u64, now: u64) -> Option<Live> {
    let created_at = event.created_at.as_secs();
    let live = delegation.enabled
        && created_at <= now.saturating_add(MAX_FUTURE_SKEW_SECS)
        && expires_at > now;
    live.then_some(Live {
        event_id: event.id,
        owner: event.pubkey,
        gateway: delegation.gateway,
        expires_at,
        created_at,
        permissions: Permissions::from_tags(event),
    })
}

/// Whether a kind:0 profile claims agent identity: any `auth` tag at all.
/// Such a key is never accepted as a gateway, whoever the claimed owner is.
pub fn profile_claims_agent(profile: &Event) -> bool {
    profile
        .tags
        .iter()
        .any(|tag| tag.as_slice().first().map(String::as_str) == Some("auth"))
}

/// `owner`'s live delegations in `delegations`, before the agent-identity and
/// exclusion checks of [`resolve`]: newest first, at most
/// [`MAX_LIVE_GATEWAYS`]. Callers use the gateway keys to fetch the kind:0
/// profiles [`resolve`] needs.
///
/// For each coordinate (the first `d` tag, as NIP-33 addresses it) only the
/// newest correctly signed head counts. At equal timestamps a revocation
/// outranks an enabled grant, then the lowest event ID wins within each
/// category. A signed but malformed head at the newest timestamp also fails
/// closed.
pub fn live_heads(owner: PublicKey, delegations: &[Event], now: u64) -> Vec<Live> {
    let mut heads: BTreeMap<&str, (_, Option<Live>)> = BTreeMap::new();
    for event in delegations {
        if event.pubkey != owner
            || u32::from(event.kind.as_u16()) != KIND_AGENT_GATEWAY_DELEGATION
            || event.verify().is_err()
        {
            continue;
        }
        let Some(coordinate) = first_d_tag(event) else {
            continue;
        };
        let parsed = Delegation::parse_verified(event);
        let rank = verified_head_order(event, &parsed);
        if heads
            .get(coordinate)
            .is_none_or(|(current, _)| rank > *current)
        {
            let live = parsed
                .ok()
                .and_then(|(head, expiry)| live_verified(event, head, expiry?, now));
            heads.insert(coordinate, (rank, live));
        }
    }
    let mut live: Vec<Live> = heads.into_values().filter_map(|(_, live)| live).collect();
    live.sort_by_key(|live| (std::cmp::Reverse(live.created_at), live.gateway.to_hex()));
    live.truncate(MAX_LIVE_GATEWAYS);
    live
}

/// Canonical ordering for a correctly signed gateway head. Malformed signed
/// heads fail closed at equal timestamps, as do valid revocations.
pub fn head_order(event: &Event) -> Option<(Timestamp, bool, std::cmp::Reverse<nostr::EventId>)> {
    if u32::from(event.kind.as_u16()) != KIND_AGENT_GATEWAY_DELEGATION
        || event.verify().is_err()
        || first_d_tag(event).is_none()
    {
        return None;
    }
    Some(verified_head_order(
        event,
        &Delegation::parse_verified(event),
    ))
}

fn verified_head_order(
    event: &Event,
    parsed: &Result<(Delegation, Option<u64>), SdkError>,
) -> (Timestamp, bool, std::cmp::Reverse<nostr::EventId>) {
    let blocks_grant = parsed.as_ref().map_or(true, |(head, _)| !head.enabled);
    (event.created_at, blocks_grant, std::cmp::Reverse(event.id))
}

/// Resolve `owner`'s live gateways from relay results.
///
/// Starts from [`live_heads`], then refuses gateways in `excluded` (the owner,
/// the consuming agent) and any key whose correctly signed kind:0 in
/// `profiles` claims agent identity. Refused keys still occupy their slot in
/// the [`MAX_LIVE_GATEWAYS`] window, so every consumer acts on the same set.
pub fn resolve(
    owner: PublicKey,
    delegations: &[Event],
    profiles: &[Event],
    excluded: &[PublicKey],
    now: u64,
) -> Vec<Live> {
    let claims_agent = |gateway: &PublicKey| {
        profiles.iter().any(|profile| {
            profile.pubkey == *gateway
                && profile.kind == Kind::Metadata
                && profile.verify().is_ok()
                && profile_claims_agent(profile)
        })
    };
    live_heads(owner, delegations, now)
        .into_iter()
        .filter(|live| !excluded.contains(&live.gateway) && !claims_agent(&live.gateway))
        .collect()
}

/// Read `owner`'s live gateways from the relay through `query`, then
/// [`resolve`] them with `excluded`.
///
/// This is the one delegation lookup every relay-reading consumer shares: up to
/// [`LOOKUP_LIMIT`] of the owner's heads, then the kind:0 profiles of the live
/// candidates so agent keys are refused. `query` receives NIP-01 filters that
/// carry a `limit`; it must read the relay's writer (`"consistency":"strong"`)
/// so a lagging replica cannot hide a revocation. Membership is not checked.
pub async fn lookup<F, Fut, E>(
    mut query: F,
    owner: PublicKey,
    excluded: &[PublicKey],
    now: u64,
) -> Result<Vec<Live>, E>
where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<Event>, E>>,
{
    let heads = query(serde_json::json!({
        "kinds": [KIND_AGENT_GATEWAY_DELEGATION],
        "authors": [owner.to_hex()],
        "limit": LOOKUP_LIMIT,
    }))
    .await?;
    let candidates: Vec<String> = live_heads(owner, &heads, now)
        .iter()
        .map(|live| live.gateway.to_hex())
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let profiles = query(serde_json::json!({
        "kinds": [0],
        "authors": candidates,
        "limit": candidates.len(),
    }))
    .await?;
    Ok(resolve(owner, &heads, &profiles, excluded, now))
}

/// Tag on a gateway's own kind 0 that names the owner it acts for:
/// `["buzz-gateway", <owner hex>]`. With the owner's live delegation of the
/// key it makes the two-sided binding of Decision 9
/// (`voltage/paseo-public-workspaces.md`). Neither side alone binds: anyone
/// can sign a delegation head naming any key, and any key can name any owner.
pub const GATEWAY_PROFILE_TAG: &str = "buzz-gateway";

/// The owner a kind 0 profile claims to be a gateway for: a verified kind 0
/// with exactly one well-formed [`GATEWAY_PROFILE_TAG`] tag and no `auth` tag
/// (an agent is never a gateway). Anything else claims no owner.
pub fn profile_gateway_owner(profile: &Event) -> Option<PublicKey> {
    if profile.kind != Kind::Metadata || profile.verify().is_err() || profile_claims_agent(profile)
    {
        return None;
    }
    let mut tags = profile
        .tags
        .iter()
        .map(Tag::as_slice)
        .filter(|tag| tag.first().map(String::as_str) == Some(GATEWAY_PROFILE_TAG));
    let tag = tags.next()?;
    if tags.next().is_some() || tag.len() != 2 {
        return None;
    }
    PublicKey::from_hex(&tag[1])
        .ok()
        .filter(|owner| *owner != profile.pubkey && owner.to_hex() == tag[1])
}

/// Whether a key acts for an owner as a gateway, from the relay alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayOf {
    /// The key's newest profile names no owner. It speaks for itself.
    NotGateway,
    /// The key's newest profile names this owner, and the owner's own newest
    /// heads delegate the key live, by [`lookup`]. It speaks for that owner.
    Live(PublicKey),
    /// The key's newest profile names an owner who does not delegate it live
    /// now: revoked, expired, displaced or never granted. It speaks for
    /// nobody, so a revoked gateway cannot fall back to counting as itself.
    NotLive,
}

/// Judge `key` as a gateway without a caller's own binding, by the two-sided
/// rule: its newest kind 0 names an owner ([`profile_gateway_owner`]) and
/// that owner's own heads delegate it live ([`lookup`]). Heads that other
/// keys sign about it are never read, so no third party can change how a key
/// is judged. Readers that see a key from many daemons (thread controls, the
/// channel member list) use this, so every reader resolves a gateway to the
/// same owner.
///
/// `query` must read the relay's writer (`"consistency":"strong"`), as for
/// [`lookup`]. Membership is not checked.
pub async fn gateway_of<F, Fut, E>(mut query: F, key: PublicKey, now: u64) -> Result<GatewayOf, E>
where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<Event>, E>>,
{
    let profiles = query(serde_json::json!({
        "kinds": [0],
        "authors": [key.to_hex()],
        "limit": 1,
    }))
    .await?;
    let judged = gateways_of(query, &[key], &profiles, now).await?;
    Ok(judged.get(&key).copied().unwrap_or(GatewayOf::NotGateway))
}

/// [`gateway_of`] for many keys at once, from their newest kind 0 profiles
/// that the caller already read with strong consistency. Each claimed owner
/// is looked up once, so a member list costs one [`lookup`] per owner.
pub async fn gateways_of<F, Fut, E>(
    mut query: F,
    keys: &[PublicKey],
    profiles: &[Event],
    now: u64,
) -> Result<std::collections::HashMap<PublicKey, GatewayOf>, E>
where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<Event>, E>>,
{
    let newest = |key: &PublicKey| {
        profiles
            .iter()
            .filter(|p| p.pubkey == *key && p.kind == Kind::Metadata && p.verify().is_ok())
            .max_by(|a, b| {
                a.created_at
                    .cmp(&b.created_at)
                    .then_with(|| b.id.cmp(&a.id))
            })
    };
    let claims: BTreeMap<PublicKey, PublicKey> = keys
        .iter()
        .filter_map(|key| Some((*key, profile_gateway_owner(newest(key)?)?)))
        .collect();
    let mut owners: Vec<PublicKey> = claims.values().copied().collect();
    owners.sort();
    owners.dedup();
    let mut delegated: BTreeMap<PublicKey, Vec<PublicKey>> = BTreeMap::new();
    for owner in owners {
        let live = lookup(&mut query, owner, &[owner], now).await?;
        delegated.insert(owner, live.iter().map(|g| g.gateway).collect());
    }
    Ok(keys
        .iter()
        .map(|key| {
            let verdict = match claims.get(key) {
                None => GatewayOf::NotGateway,
                Some(owner) if delegated.get(owner).is_some_and(|g| g.contains(key)) => {
                    GatewayOf::Live(*owner)
                }
                Some(_) => GatewayOf::NotLive,
            };
            (*key, verdict)
        })
        .collect())
}

/// Build and sign an owner delegation with the current timestamp.
///
/// `expires_at` is a Unix timestamp, at most 90 days from now. The caller
/// submits this event to its community relay with the owner's identity.
pub fn build_gateway_grant(
    owner_keys: &nostr::Keys,
    gateway: PublicKey,
    expires_at: u64,
) -> Result<Event, SdkError> {
    if owner_keys.public_key() == gateway {
        return Err(invalid("the gateway must be a separate key"));
    }
    Delegation::grant(gateway, expires_at, Timestamp::now().as_secs())?
        .sign_with_keys(owner_keys)
        .map_err(|_| invalid("could not sign gateway delegation"))
}

/// Whether a signer has a live verified owner delegation in these relay
/// results. Supply current gateway profiles so agent identities are excluded.
/// Consumers must also enforce community and channel membership separately.
pub fn is_live_delegate(
    owner: PublicKey,
    signer: PublicKey,
    grants: &[Event],
    profiles: &[Event],
    now: u64,
) -> bool {
    resolve(owner, grants, profiles, &[owner], now)
        .iter()
        .any(|grant| grant.gateway() == signer)
}

/// The role of `key` in a relay-signed channel roster (kind39002), or `None`
/// when the roster is untrusted, foreign, or has no single entry for `key`.
/// Callers must fetch the newest roster from the writer. A role the parser
/// does not know is `None`.
pub fn channel_role(
    roster: &Event,
    relay: PublicKey,
    channel: uuid::Uuid,
    key: PublicKey,
) -> Option<buzz_core::channel::MemberRole> {
    if u32::from(roster.kind.as_u16()) != crate::kind::KIND_NIP29_GROUP_MEMBERS
        || roster.pubkey != relay
        || roster.verify().is_err()
        || single(roster, "d").ok().flatten() != Some(channel.to_string().as_str())
    {
        return None;
    }
    let key = key.to_hex();
    let entries: Vec<_> = roster
        .tags
        .iter()
        .map(Tag::as_slice)
        .filter(|tag| tag.first().map(String::as_str) == Some("p") && tag.get(1) == Some(&key))
        .collect();
    match entries.as_slice() {
        [entry] => entry.get(3).and_then(|role| role.parse().ok()),
        _ => None,
    }
}

/// Whether `key` has current posting membership in a relay-signed channel
/// roster (kind39002). Callers must fetch the newest roster from the writer.
/// Missing, malformed, duplicated, guest, or foreign-channel entries deny.
/// Use for posts only; reads use [`channel_reader`].
pub fn channel_member(
    roster: &Event,
    relay: PublicKey,
    channel: uuid::Uuid,
    key: PublicKey,
) -> bool {
    channel_role(roster, relay, channel, key).is_some_and(|role| role.can_post())
}

/// Whether `key` is a verified member of the channel in any role, guest
/// included. Use for read checks, so a read-only guest can list and read.
pub fn channel_reader(
    roster: &Event,
    relay: PublicKey,
    channel: uuid::Uuid,
    key: PublicKey,
) -> bool {
    channel_role(roster, relay, channel, key).is_some()
}

fn lifetime_ok(created_at: u64, expires_at: u64) -> bool {
    expires_at > created_at && expires_at - created_at <= MAX_DELEGATION_SECS
}

fn first_d_tag(event: &Event) -> Option<&str> {
    event.tags.iter().find_map(|tag| match tag.as_slice() {
        [name, value, ..] if name == "d" => Some(value.as_str()),
        _ => None,
    })
}

fn single<'a>(event: &'a Event, name: &str) -> Result<Option<&'a str>, SdkError> {
    let mut tags = event
        .tags
        .iter()
        .map(Tag::as_slice)
        .filter(|tag| tag.first().map(String::as_str) == Some(name));
    let first = tags.next();
    if tags.next().is_some() || first.is_some_and(|tag| tag.len() != 2) {
        return Err(invalid("ambiguous delegation tag"));
    }
    Ok(first.map(|tag| tag[1].as_str()))
}

fn canonical_u64(text: &str) -> Result<u64, SdkError> {
    let value: u64 = text
        .parse()
        .map_err(|_| invalid("invalid delegation expiration"))?;
    if value.to_string() != text {
        return Err(invalid("invalid delegation expiration"));
    }
    Ok(value)
}

fn invalid(message: &str) -> SdkError {
    SdkError::InvalidInput(message.into())
}

#[cfg(test)]
mod tests;
