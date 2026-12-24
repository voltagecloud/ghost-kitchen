//! Private dispatch commands. Only immutable event watermarks persist.
//! Never pass a decision through normal message insertion or publication.
use super::{denied, lock_grant, members::active_role};
use crate::{
    channel_members::{get_channel_tx, lock_channel_for_member_put},
    replaceable::lock_parameterized_coordinate,
    AdmittedTx, Db, Result,
};
use buzz_core::{
    channel::{ChannelType, MemberRole},
    coordinate::{DispatchCoordinate, DispatchVerb},
    dispatch::{
        lific_reference, DispatchAction::*, DispatchRequest, DispatchResult, DispatchTask,
        TaskOperation,
    },
    kind::KIND_DISPATCH_CONTROL,
    CommunityId,
};
use buzz_sdk::gateway::Permission;
use nostr::{Event, EventId, PublicKey, Timestamp};
use serde::Deserialize;
use uuid::Uuid;

const KIND: i32 = KIND_DISPATCH_CONTROL as i32;
const TTL: u64 = 3600;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LificEnrollment {
    scope: buzz_core::dispatch::DispatchScope,
    origin: String,
    project: i64,
}

impl LificEnrollment {
    fn allows(&self, req: &DispatchRequest, origin: &str, project: i64) -> bool {
        self.scope == req.scope
            && self.scope.target == "ghost-kitchen"
            && self.scope.repository == "voltagecloud/ghost-kitchen"
            && self.origin == origin
            && self.project == project
    }
}

fn unavailable() -> crate::DbError {
    denied("reservation unavailable")
}

// Withdrawal is possible even when membership or a delegation has expired.
// The handoff ID already commits to the signed intent including its thread.
fn withdrawal_scope(req: &DispatchRequest) -> Result<String> {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(&req.scope).map_err(|_| unavailable())?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

async fn mark(tx: &mut AdmittedTx, event: &Event, coordinate: &str) -> Result<bool> {
    let result = sqlx::query(
        "INSERT INTO parameterized_event_watermarks
        (community_id,kind,pubkey,d_tag,created_at,event_id)
        VALUES ($1,$2,$3,$4,to_timestamp($5),$6) ON CONFLICT DO NOTHING",
    )
    .bind(tx.community().as_uuid())
    .bind(KIND)
    .bind(event.pubkey.to_bytes().as_slice())
    .bind(coordinate)
    .bind(event.created_at.as_secs() as f64)
    .bind(event.id.as_bytes().as_slice())
    .execute(tx.conn())
    .await?;
    Ok(result.rows_affected() == 1)
}

async fn head(
    tx: &mut AdmittedTx,
    key: PublicKey,
    coordinate: &str,
) -> Result<Option<(i64, Vec<u8>)>> {
    Ok(sqlx::query_as("SELECT extract(epoch from created_at)::bigint,event_id
        FROM parameterized_event_watermarks WHERE community_id=$1 AND kind=$2 AND pubkey=$3 AND d_tag=$4")
        .bind(tx.community().as_uuid()).bind(KIND).bind(key.to_bytes().as_slice())
        .bind(coordinate).fetch_optional(tx.conn()).await?)
}

// Reconstruct the signed commitment from the current policy. The only
// unknown bit is whether the owner also authorized reading the result.
fn approved(
    req: &DispatchRequest,
    grant: buzz_sdk::gateway::Live,
    at: i64,
    stored: &[u8],
) -> Option<bool> {
    let mut approval = req.clone();
    approval.delivery_id = None;
    approval.nonce = Uuid::nil();
    [true, false].into_iter().find(|&result_read| {
        approval.action = Reserve {
            grant_created: grant.created_at(),
            grant_id: grant.event_id(),
            result_read,
        };
        approval
            .commitment(req.scope.owner_key, Timestamp::from(at as u64))
            .is_some_and(|id| id.as_bytes().as_slice() == stored)
    })
}

// Keep a stable cutoff and seek beyond the last key even when earlier
// approvals are withdrawn or taken between pages.
pub(super) async fn pending_page(
    tx: &mut AdmittedTx,
    req: &DispatchRequest,
    after: (i64, &str),
    limit: i64,
) -> Result<Vec<(String, i64, Vec<u8>, String, String)>> {
    let s = &req.scope;
    Ok(sqlx::query_as::<_,(String,i64,Vec<u8>,String,String)>(
       "SELECT substr(a.d_tag,9,64),extract(epoch from a.created_at)::bigint,a.event_id,substr(a.d_tag,74),e.content
        FROM parameterized_event_watermarks a
        JOIN events e ON e.community_id=a.community_id AND e.pubkey=a.pubkey
          AND e.id=decode(CASE WHEN a.kind=$2 AND a.d_tag LIKE 'approve:%' AND length(a.d_tag)=137 THEN substr(a.d_tag,9,64) END,'hex') AND e.kind=9 AND e.channel_id=$4 AND e.deleted_at IS NULL
        WHERE a.community_id=$1 AND a.kind=$2 AND a.pubkey=$3 AND a.d_tag LIKE 'approve:%' AND length(a.d_tag)=137
          AND a.created_at > transaction_timestamp()-interval '1 hour'
          AND (a.created_at,a.d_tag) > (to_timestamp($7),$8)
          AND NOT EXISTS (SELECT 1 FROM parameterized_event_watermarks m
            WHERE m.community_id=a.community_id AND m.kind=a.kind
            AND ((m.pubkey=$5 AND m.d_tag='take:'||substr(a.d_tag,9,64))
              OR (m.pubkey=$3 AND m.d_tag=$6||':stop:'||substr(a.d_tag,9))))
        ORDER BY a.created_at,a.d_tag LIMIT $9")
        .bind(s.community).bind(KIND).bind(s.owner_key.to_bytes().to_vec()).bind(s.channel)
        .bind(s.gateway.to_bytes().to_vec()).bind(withdrawal_scope(req)?).bind(after.0 as f64).bind(after.1).bind(limit).fetch_all(tx.conn()).await?)
}

// Return a pointer only. No history scan may claim or create work.
// The take transaction below rechecks the pointer under its approval lock.
async fn pending(
    tx: &mut AdmittedTx,
    req: &DispatchRequest,
    grant: buzz_sdk::gateway::Live,
    fixture: bool,
    pin: Option<&LificEnrollment>,
) -> Result<DispatchResult> {
    let s = &req.scope;
    let mut cursor = (0, String::new());
    loop {
        let rows = pending_page(tx, req, (cursor.0, &cursor.1), 32).await?;
        if rows.is_empty() {
            return Ok(DispatchResult::Empty);
        }

        for (id, at, digest, root, content) in rows {
            let mut candidate = req.clone();
            candidate.handoff_id = EventId::from_hex(&id).map_err(|_| unavailable())?;
            candidate.root = EventId::from_hex(&root).map_err(|_| unavailable())?;
            cursor = (
                at,
                DispatchCoordinate::approval_from_parts(id, root).render(),
            );
            if approved(&candidate, grant, at, &digest).is_some() {
                let Ok(task) = serde_json::from_str::<DispatchTask>(&content) else {
                    continue;
                };
                if task.operation == TaskOperation::Lific {
                    let Some((origin, project, issue, _)) = lific_reference(&task.instructions)
                    else {
                        continue;
                    };
                    if !fixture && !pin.is_some_and(|p| p.allows(req, origin, project)) {
                        continue;
                    }
                    let claimed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM parameterized_event_watermarks WHERE community_id=$1 AND kind=$2 AND pubkey=''::bytea AND d_tag=$3)")
                    .bind(s.community).bind(KIND).bind(format!("lific:v1:{issue}")).fetch_one(tx.conn()).await?;
                    if claimed {
                        continue;
                    }
                }
                return Ok(DispatchResult::Pending {
                    handoff_id: candidate.handoff_id,
                    root: candidate.root,
                });
            }
        }
    }
}
impl Db {
    async fn dispatch_access(
        tx: &mut AdmittedTx,
        owner: PublicKey,
        gateway: PublicKey,
        channel: Uuid,
    ) -> Result<buzz_sdk::gateway::Live> {
        let community = tx.community();
        let live = lock_grant(tx, owner, gateway).await?;
        let permissions = live.permissions();
        if owner == gateway
            || !(permissions.contains(Permission::ChannelMembers)
                || permissions.contains(Permission::ChannelAdmins))
        {
            return Err(denied("dispatch unavailable"));
        }
        lock_channel_for_member_put(tx, channel).await?;
        let record = get_channel_tx(tx.conn(), community, channel).await?;
        if record.archived_at.is_some()
            || !matches!(record.channel_type, ChannelType::Stream | ChannelType::Forum)
            || !active_role(tx, channel, &owner).await?.is_some_and(|role| role.can_post() && role != MemberRole::Bot)
            || !active_role(tx, channel, &gateway).await?.is_some_and(|role| role.can_post())
            // Time can advance while waiting for the membership lock.
            || live.expires_at() <= Timestamp::now().as_secs()
        {
            return Err(denied("dispatch unavailable"));
        }
        Ok(live)
    }

    /// Apply a private signed command from the authenticated event path.
    pub async fn dispatch_control(
        &self,
        community: CommunityId,
        event: &Event,
        req: &DispatchRequest,
    ) -> Result<DispatchResult> {
        let pin = std::env::var("BUZZ_LIFIC_RESERVATION")
            .ok()
            .and_then(|v| serde_json::from_str::<LificEnrollment>(&v).ok());
        self.dispatch_scoped(community, event, req, false, pin.as_ref())
            .await
    }

    #[cfg(test)]
    pub(super) async fn fixture_dispatch(
        &self,
        community: CommunityId,
        event: &Event,
        req: &DispatchRequest,
    ) -> Result<DispatchResult> {
        self.dispatch_scoped(community, event, req, true, None)
            .await
    }

    pub(super) async fn dispatch_scoped(
        &self,
        community: CommunityId,
        event: &Event,
        req: &DispatchRequest,
        fixture: bool,
        pin: Option<&LificEnrollment>,
    ) -> Result<DispatchResult> {
        let s = &req.scope;
        let fixture = cfg!(test) && fixture;
        event.verify().map_err(|_| unavailable())?;
        let owner_action = matches!(req.action, Reserve { .. } | RevokeDispatch | RevokeRead);
        if community.as_uuid() != &s.community
            || s.gateway == s.owner_key
            || s.destination.is_nil()
            || req.nonce.is_nil() != matches!(req.action, Reserve { .. })
            || event.pubkey != if owner_action { s.owner_key } else { s.gateway }
            || event
                .created_at
                .as_secs()
                .abs_diff(Timestamp::now().as_secs())
                > 60
            || req.commitment(event.pubkey, event.created_at) != Some(event.id)
        {
            return Err(unavailable());
        }
        let mut tx = self.begin_event_write_transaction(community).await?;
        let scope = withdrawal_scope(req)?;
        let approval = DispatchCoordinate::approval(&req.handoff_id, &req.root).render();
        lock_parameterized_coordinate(&mut tx, KIND, &s.owner_key.to_bytes(), &approval).await?;
        // Withdrawal is terminal, even if it wins a race with approval.
        let withdrawal = match req.action {
            RevokeDispatch => Some(DispatchVerb::Stop),
            RevokeRead => Some(DispatchVerb::Hide),
            _ => None,
        };
        if let Some(verb) = withdrawal {
            let coordinate =
                DispatchCoordinate::withdrawal(&scope, verb, &req.handoff_id, &req.root).render();
            mark(&mut tx, event, &coordinate).await?;
            tx.commit().await?;
            return Ok(DispatchResult::Empty);
        }
        for key in [s.owner_key, s.gateway] {
            if !crate::relay_members::lock_active_relay_member(&mut tx, &key.to_hex()).await? {
                return Err(unavailable());
            }
        }
        let grant = Self::dispatch_access(&mut tx, s.owner_key, s.gateway, s.channel).await?;

        if matches!(req.action, Channel) {
            return Ok(DispatchResult::Channel { allowed: true });
        }
        if matches!(req.action, Pending) {
            return pending(&mut tx, req, grant, fixture, pin).await;
        }
        let row = sqlx::query(
            "SELECT id,pubkey,created_at,kind,tags,content,sig,received_at,channel_id FROM events WHERE community_id=$1 AND id=$2 AND kind=9
            AND channel_id=$3 AND pubkey=$4 AND deleted_at IS NULL FOR SHARE",
        )
        .bind(s.community)
        .bind(req.handoff_id.as_bytes().as_slice())
        .bind(s.channel)
        .bind(s.owner_key.to_bytes().as_slice())
        .fetch_optional(tx.conn())
        .await?
        .ok_or_else(unavailable)?;
        let intent = crate::event::row_to_stored_event(row)?
            .ok_or_else(unavailable)?
            .event;
        intent.verify().map_err(|_| unavailable())?;
        let task: DispatchTask =
            serde_json::from_str(&intent.content).map_err(|_| unavailable())?;
        let mut tags = intent.tags.iter().map(|t| t.as_slice());
        let mut channels = tags.clone().filter(|t| t[0] == "h");
        for marker in ["root", "reply"] {
            if tags
                .clone()
                .filter(|t| t[0] == "e" && t.get(3).is_some_and(|m| m == marker))
                .nth(1)
                .is_some()
            {
                return Err(unavailable());
            }
        }
        let (root, _) = buzz_core::nip10::parse_thread_markers(&intent.tags)
            .resolve()
            .ok_or_else(unavailable)?;
        if channels.next().and_then(|t| t.get(1)) != Some(&s.channel.to_string())
            || channels.next().is_some()
            || root != req.root.to_hex()
            || tags.any(|t| t[0] == "auth" || t[0] == "expiration")
            || task.channel != s.channel
            || task.root != req.root
            || task.owner != s.owner
            || task.target != s.target
            || task.repository != s.repository
            || task.title.trim().is_empty()
            || task.instructions.trim().is_empty()
        {
            return Err(unavailable());
        }

        let issue = match task.operation {
            TaskOperation::Lific => {
                let (origin, project, id, _) =
                    lific_reference(&task.instructions).ok_or_else(unavailable)?;
                if !fixture && !pin.is_some_and(|p| p.allows(req, origin, project)) {
                    return Err(unavailable());
                }
                Some(id)
            }
            TaskOperation::Enqueue
                if !fixture || !task.instructions.trim_start().starts_with("Lific issue:") =>
            {
                None
            }
            TaskOperation::Enqueue => return Err(unavailable()),
        };

        if matches!(req.action, Reserve { .. }) {
            mark(&mut tx, event, &approval).await?;
        }
        let (at, digest) = head(&mut tx, s.owner_key, &approval)
            .await?
            .ok_or_else(unavailable)?;
        let readable = approved(req, grant, at, &digest).ok_or_else(unavailable)?;
        let receipt = Uuid::from_slice(digest.get(..16).ok_or_else(unavailable)?)
            .map_err(|_| unavailable())?;
        let stop =
            DispatchCoordinate::withdrawal(&scope, DispatchVerb::Stop, &req.handoff_id, &req.root)
                .render();
        let dispatch = head(&mut tx, s.owner_key, &stop).await?.is_none();
        let hide =
            DispatchCoordinate::withdrawal(&scope, DispatchVerb::Hide, &req.handoff_id, &req.root)
                .render();
        let read = readable && head(&mut tx, s.owner_key, &hide).await?.is_none();
        let take = DispatchCoordinate::request(DispatchVerb::Take, &req.handoff_id).render();
        let taken = head(&mut tx, s.gateway, &take).await?.is_some();
        let allowed = match req.action {
            Reserve { .. } => event.id.as_bytes().as_slice() == digest && dispatch,
            Take => {
                dispatch
                    && !taken
                    && req.delivery_id.is_none()
                    && mark(&mut tx, event, &req.coordinate()).await?
            }
            Original => taken && req.delivery_id.is_none() && (dispatch || read),
            Dispatch => taken && dispatch && req.delivery_id == Some(receipt),
            Lookup | ReadRun(_) => taken && read && req.delivery_id == Some(receipt),
            _ => false,
        };
        let now = Timestamp::now().as_secs();
        let expiry = (at as u64 + TTL).min(grant.expires_at());
        if !allowed || now >= expiry {
            return Err(unavailable());
        }
        if let Some(issue) = issue {
            // One shared instance per community. Deliberately collide aliases and
            // project moves. The winner is the exact signed approval digest, which
            // also commits to the instance, project, revision, work and controller.
            // An empty signer namespace is disjoint from all 32-byte event keys.
            // Insert and take commit together. Never recycle on lease expiry.
            if !matches!(req.action, Reserve { .. }) {
                let coordinate = format!("lific:v1:{issue}");
                if matches!(req.action, Take) {
                    sqlx::query(
                        "INSERT INTO parameterized_event_watermarks
                        (community_id,kind,pubkey,d_tag,created_at,event_id)
                        VALUES ($1,$2,''::bytea,$3,to_timestamp($4),$5) ON CONFLICT DO NOTHING",
                    )
                    .bind(s.community)
                    .bind(KIND)
                    .bind(&coordinate)
                    .bind(at as f64)
                    .bind(&digest)
                    .execute(tx.conn())
                    .await?;
                }
                let winner: Option<Vec<u8>> = sqlx::query_scalar(
                    "SELECT event_id FROM parameterized_event_watermarks
                     WHERE community_id=$1 AND kind=$2 AND pubkey=''::bytea AND d_tag=$3",
                )
                .bind(s.community)
                .bind(KIND)
                .bind(&coordinate)
                .fetch_optional(tx.conn())
                .await?;
                if winner.as_ref() != Some(&digest) || Timestamp::now().as_secs() >= expiry {
                    return Err(unavailable());
                }
            }
        }
        tx.commit().await?;
        Ok(DispatchResult::Receipt {
            delivery_id: receipt,
            expires: expiry.min(now + 10),
        })
    }
}
