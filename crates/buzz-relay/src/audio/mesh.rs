//! Cross-pod huddle audio: owner fan-out over the relay mesh.
//!
//! Today a huddle's audio only fans out within a single pod
//! ([`super::room::Room::broadcast_frame`]). Under horizontal scaling, two
//! participants can land on different pods and never hear each other — which is
//! why [`super::handler`] rejects joins with `huddle_audio_unavailable` when the
//! deployment sets `huddle_audio_available = false`. This module removes that
//! wall by routing audio across the mesh to the pod that *owns* the huddle.
//!
//! ## Owner-authoritative model
//!
//! One pod owns a huddle: the holder of the Redis fenced CAS lease for
//! `session_id == channel_id` (the session directory, Perci's lane, exposed to
//! us through [`HuddleOwnerDirectory`]). That pod hosts the single
//! [`Room`](super::room::Room) —
//! the sole allocator of the 0..=254 `peer_index` space, so indices can never
//! collide across pods. Non-owner pods are thin: they register their local
//! clients as *remote peers* in the owner's room over a reliable
//! [`Profile::HuddleControl`] stream, forward those clients' Opus frames to the
//! owner as datagrams, and deliver the owner's fan-out back verbatim.
//!
//! ## The payload invariant (why this needs no wire change)
//!
//! Protocol v1/v2 clients send an opaque client frame and receive the released
//! one-byte `[peer_index]` routing prefix. Protocol v3 adds a per-index `epoch`,
//! so its relay-added prefix is `[peer_index][epoch]`. The relay parses v2/v3
//! frame headers for telemetry only and otherwise forwards client bytes opaquely.
//! Both prefix shapes are routing metadata — they never touch ciphertext — and
//! map directly onto [`MeshDatagram::payload`]. **peer_index is always the first
//! byte of a media datagram payload, both directions**; the remainder is the
//! versioned opaque wire frame and rides unchanged through the split-and-reprefix
//! below. The client's WebSocket wire format stays byte-identical to single-pod
//! fan-out.
//!
//! ## Room stays pure
//!
//! `Room` never learns about the mesh. A remote participant is an ordinary
//! [`AudioPeer`] whose `audio_tx` receiver is drained by a task that wraps each
//! frame in a [`MeshDatagram`] and calls [`RelayPeerTransport::send_datagram`].
//! The in-pod fan-out is reused unchanged; only a peer's *sink* differs.
//!
//! ## Fencing (law, not exempt for media)
//!
//! Every datagram carries a [`FencedHeader`]. Both ends reject frames whose
//! generation is stale for the session — a late datagram from a dead generation
//! is dropped, which for lossy audio is indistinguishable from packet loss and
//! is therefore exactly correct. Monotonicity of `generation` across owner death
//! is guaranteed by the directory's companion INCR counter (session-directory
//! lane); this module trusts that and only enforces "reject < known".

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use bytes::Bytes;
use dashmap::DashMap;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use uuid::Uuid;

use buzz_relay_mesh::{FencedHeader, MeshDatagram, RelayPeerTransport, RuntimeId};

use super::room::AudioRoomManager;

/// The slice of the session directory that huddle audio needs.
///
/// Implemented by the session-directory lane (Perci) over the Redis fenced CAS
/// lease. Kept narrow on purpose: audio only asks "who owns this huddle, and at
/// what generation?" — it never acquires, renews, or releases leases (that is
/// the owning pod's session layer). Returning [`None`] means "no live owner"
/// (the caller may then acquire, on the owner path).
pub trait HuddleOwnerDirectory: Send + Sync + 'static {
    /// Current `{owner_runtime_id, generation}` for a huddle session, or `None`
    /// if no live lease exists. Cheap/cached; called on the join path, not per
    /// frame.
    fn owner_of(&self, session_id: Uuid) -> Option<Ownership>;
}

/// A resolved huddle ownership snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ownership {
    /// Boot-unique mesh endpoint key of the pod currently holding the lease.
    pub owner_runtime_id: RuntimeId,
    /// Fenced generation of this ownership epoch; monotonic per session.
    pub generation: u64,
}

/// Tracks the highest generation this pod has observed per live session, so
/// stale frames are rejected at every hop (fencing law). Monotonic-only: a
/// frame is accepted iff its generation is `>=` the highest seen; observing a
/// higher generation advances the floor (and signals a takeover the caller may
/// act on).
///
/// When bound to an [`AudioRoomManager`] via [`MeshAudioRouter`], each live
/// [`super::room::Room`] owns its generation floor directly, so ordinary room
/// teardown (`cleanup_if_empty`) frees the floor automatically and a
/// replacement room for the same channel starts with an independent floor
/// without accumulating entries in a process-wide map.
pub struct GenerationFloor {
    rooms: OnceLock<Weak<AudioRoomManager>>,
    seen: DashMap<Uuid, AtomicU64>,
}

impl Default for GenerationFloor {
    fn default() -> Self {
        Self::new()
    }
}

impl GenerationFloor {
    /// Create an empty floor (no sessions observed yet).
    pub fn new() -> Self {
        Self {
            rooms: OnceLock::new(),
            seen: DashMap::new(),
        }
    }

    pub(crate) fn bind_rooms(&self, rooms: Weak<AudioRoomManager>) {
        let _ = self.rooms.set(rooms);
    }

    pub(crate) fn check_atomic(floor: &AtomicU64, generation: u64) -> FenceVerdict {
        loop {
            let known = floor.load(Ordering::Acquire);
            if generation < known {
                return FenceVerdict::RejectStale { known };
            }
            if generation == known {
                return FenceVerdict::Accept { advanced: false };
            }
            if floor
                .compare_exchange_weak(known, generation, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return FenceVerdict::Accept { advanced: true };
            }
        }
    }

    /// Check a frame's generation against the floor for its session.
    ///
    /// - `Accept` — generation is current (`== floor`) or advances it (`>
    ///   floor`, a takeover we now pin).
    /// - `RejectStale { known }` — generation is below the floor; drop the
    ///   frame. This is the fence.
    pub fn check(&self, session_id: Uuid, generation: u64) -> FenceVerdict {
        if let Some(rooms_weak) = self.rooms.get() {
            if let Some(rooms) = rooms_weak.upgrade() {
                if let Some(room) = rooms.get_unambiguous_by_channel(session_id) {
                    return room.check_mesh_generation(generation);
                }
            }
            return FenceVerdict::Accept { advanced: false };
        }
        if let Some(floor) = self.seen.get(&session_id) {
            return Self::check_atomic(floor.value(), generation);
        }
        match self.seen.entry(session_id) {
            dashmap::mapref::entry::Entry::Occupied(occ) => {
                Self::check_atomic(occ.get(), generation)
            }
            dashmap::mapref::entry::Entry::Vacant(vac) => {
                vac.insert(AtomicU64::new(generation));
                FenceVerdict::Accept { advanced: false }
            }
        }
    }

    /// Drop state for a specific live [`super::room::Room`] instance (and any
    /// standalone fallback entry), without relying on channel-only lookup so
    /// two communities sharing a channel UUID remain isolated.
    pub(crate) fn forget_room(&self, room: &Weak<super::room::Room>, session_id: Uuid) {
        if let Some(room) = room.upgrade() {
            room.forget_mesh_generation();
        }
        self.seen.remove(&session_id);
    }

    /// Drop all state for a session (room ended / owner teardown).
    pub fn forget(&self, session_id: Uuid) {
        if let Some(rooms) = self.rooms.get().and_then(Weak::upgrade) {
            rooms.forget_mesh_generation(session_id);
        }
        self.seen.remove(&session_id);
    }
}

/// Outcome of a fence check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceVerdict {
    /// Frame is live. `advanced` is true when it bumped the floor (takeover).
    Accept {
        /// True when this frame's generation exceeded the prior floor,
        /// signalling an ownership takeover the caller may act on.
        advanced: bool,
    },
    /// Frame is from a superseded generation; drop it.
    RejectStale {
        /// The highest generation observed for this session — the fence floor.
        known: u64,
    },
}

/// Handles inbound mesh media for huddles on this pod.
///
/// Registered as (part of) the relay's [`buzz_relay_mesh::InboundHandler`].
/// Datagrams are delivered to local room peers; the fence is enforced here so
/// no stale media reaches a client. The `HuddleControl` stream path (remote
/// peer registration) is driven from [`super::handler`] on join/leave and is
/// wired in a following change — this type owns the datagram half and the
/// shared fence state both halves consult.
pub struct MeshAudioRouter {
    rooms: Arc<AudioRoomManager>,
    fence: Arc<GenerationFloor>,
    local_runtime_id: RuntimeId,
}

impl MeshAudioRouter {
    /// Construct a router over this pod's rooms, tagged with the local runtime
    /// identity (used to distinguish owner vs non-owner delivery paths).
    pub fn new(rooms: Arc<AudioRoomManager>, local_runtime_id: RuntimeId) -> Self {
        Self::with_fence(rooms, local_runtime_id, Arc::new(GenerationFloor::new()))
    }

    /// Construct a router that enforces an externally owned generation floor.
    ///
    /// Used by the boot wiring (`mesh_boot::wire_mesh_consumers`) so the
    /// datagram hot path and session teardown (`GenerationFloor::forget`,
    /// reached via `MeshHandle::audio_fence`) consult exactly one floor.
    pub fn with_fence(
        rooms: Arc<AudioRoomManager>,
        local_runtime_id: RuntimeId,
        fence: Arc<GenerationFloor>,
    ) -> Self {
        fence.bind_rooms(Arc::downgrade(&rooms));
        Self {
            rooms,
            fence,
            local_runtime_id,
        }
    }

    /// Shared fence state, so the `HuddleControl` stream path (join/leave) and
    /// the datagram path enforce one generation floor per session.
    pub fn fence(&self) -> Arc<GenerationFloor> {
        Arc::clone(&self.fence)
    }

    /// This pod's mesh runtime identity.
    pub fn local_runtime_id(&self) -> RuntimeId {
        self.local_runtime_id
    }

    /// Deliver an inbound media datagram to the addressed local huddle.
    ///
    /// The payload is `[peer_index][client frame]` for protocol v1/v2, or
    /// `[peer_index][epoch][client frame]` for v3 — already prefixed by the
    /// sender (the owner, when fanning out to us; or a non-owner client's pod,
    /// when we are the owner). We fence, then push the payload into every
    /// *local* peer's audio sink **except** the peer whose index authored it,
    /// mirroring `broadcast_frame`'s "everyone but the sender" rule so a speaker
    /// never hears themselves.
    ///
    /// Returns the fence verdict for observability/tests. Does not itself
    /// re-fan across the mesh: if we are the owner, cross-pod fan-out happens
    /// through the remote peers' mesh sinks during `broadcast_frame`, so an
    /// owner-side inbound datagram only needs local delivery here.
    pub fn on_media_datagram(&self, dgram: &MeshDatagram) -> FenceVerdict {
        let session_id = dgram.fenced.session_id;
        // Check local room existence BEFORE inserting into `fence`: unknown or
        // remote session UUIDs must not pollute or evict live floors.
        let Some(room) = self.rooms.get_unambiguous_by_channel(session_id) else {
            // No local room for this session: nothing to deliver to. Not an
            // error — membership can race a datagram in flight. An ambiguous
            // same-UUID room collision is also dropped because the current
            // media envelope has no community label.
            return FenceVerdict::Accept { advanced: false };
        };

        // Check the generation floor directly on the resolved Room instance so
        // ordinary room teardown frees it automatically and an in-flight
        // datagram holding an old `Arc<Room>` can never pollute a replacement
        // room for the same channel UUID.
        let verdict = room.check_mesh_generation(dgram.fenced.generation);
        if let FenceVerdict::RejectStale { known } = verdict {
            debug!(
                %session_id,
                frame_generation = dgram.fenced.generation,
                known_generation = known,
                "dropping stale-generation media datagram (fence)"
            );
            return verdict;
        }

        let Some((&author_index, rest)) = dgram.payload.split_first() else {
            warn!(%session_id, "empty media datagram payload — dropping");
            return verdict;
        };
        // Reconstruct the exact versioned on-wire frame the local fan-out uses.
        // `rest` is the opaque client frame for v1/v2, or `[epoch][client frame]`
        // for v3; only `peer_index` (the author's routing index) is split off for
        // the skip-self check. Hand peers the already-prefixed bytes without
        // interpreting the negotiated payload shape.
        let mut prefixed = bytes::BytesMut::with_capacity(dgram.payload.len());
        prefixed.extend_from_slice(&[author_index]);
        prefixed.extend_from_slice(rest);
        let prefixed = prefixed.freeze();

        room.deliver_prefixed(author_index, prefixed);
        verdict
    }
}

/// A sink that forwards a remote peer's fanned-out frames onto the mesh.
///
/// Constructed on the owner pod for each *remote* participant: the owner's
/// `Room` sees the remote peer as an ordinary [`AudioPeer`] whose `audio_tx`
/// feeds this task, which wraps each frame as a [`MeshDatagram`] and sends it to
/// the pod that hosts that participant. Drops on a disconnected/oversize peer —
/// realtime audio never blocks fan-out on one slow remote link.
pub fn spawn_remote_peer_sink(
    transport: Arc<dyn RelayPeerTransport>,
    to: RuntimeId,
    fenced: FencedHeader,
    mut frames: mpsc::Receiver<Bytes>,
) {
    tokio::spawn(async move {
        let mut seq: u64 = 0;
        while let Some(frame) = frames.recv().await {
            let dgram = MeshDatagram {
                fenced,
                seq,
                payload: frame.to_vec(),
            };
            seq = seq.wrapping_add(1);
            if let Err(e) = transport.send_datagram(to, dgram) {
                // Disconnected peer or oversize frame: drop and keep going.
                // The MTU case is the ship-gate's job to prevent; here we just
                // never let one bad link stall the room.
                debug!(%to, "remote peer datagram send failed: {e}");
            }
        }
        debug!(%to, "remote peer sink closed");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt(b: u8) -> RuntimeId {
        RuntimeId([b; 32])
    }

    fn fenced(session: Uuid, generation: u64) -> FencedHeader {
        FencedHeader {
            session_id: session,
            generation,
            owner_runtime_id: rt(0xAA),
        }
    }

    #[test]
    fn fence_accepts_first_and_equal_and_higher() {
        let f = GenerationFloor::new();
        let s = Uuid::new_v4();
        assert_eq!(f.check(s, 5), FenceVerdict::Accept { advanced: false });
        assert_eq!(f.check(s, 5), FenceVerdict::Accept { advanced: false });
        assert_eq!(f.check(s, 6), FenceVerdict::Accept { advanced: true });
    }

    #[test]
    fn fence_rejects_stale_after_advance() {
        let f = GenerationFloor::new();
        let s = Uuid::new_v4();
        assert_eq!(f.check(s, 10), FenceVerdict::Accept { advanced: false });
        // A late frame from the superseded generation is rejected.
        assert_eq!(f.check(s, 9), FenceVerdict::RejectStale { known: 10 });
        // The floor is unchanged by a rejected frame.
        assert_eq!(f.check(s, 10), FenceVerdict::Accept { advanced: false });
    }

    #[test]
    fn fence_is_per_session() {
        let f = GenerationFloor::new();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        assert_eq!(f.check(a, 7), FenceVerdict::Accept { advanced: false });
        // A different session starts its own floor.
        assert_eq!(f.check(b, 1), FenceVerdict::Accept { advanced: false });
        assert_eq!(f.check(a, 6), FenceVerdict::RejectStale { known: 7 });
    }

    #[test]
    fn fence_forget_resets_floor() {
        let f = GenerationFloor::new();
        let s = Uuid::new_v4();
        f.check(s, 20);
        f.forget(s);
        // After forget, a lower generation is accepted as a fresh floor —
        // used on room-end/teardown so a rejoin isn't fenced by a dead session.
        assert_eq!(f.check(s, 3), FenceVerdict::Accept { advanced: false });
    }

    #[test]
    fn router_drops_stale_datagram_without_delivering() {
        let rooms = Arc::new(AudioRoomManager::new());
        let router = MeshAudioRouter::new(Arc::clone(&rooms), rt(1));
        let s = Uuid::new_v4();
        let community = buzz_core::CommunityId::from_uuid(Uuid::from_u128(1));
        let _room = rooms.get_or_create(community, s);
        // Establish a floor at generation 5.
        assert!(matches!(
            router.on_media_datagram(&MeshDatagram {
                fenced: fenced(s, 5),
                seq: 0,
                payload: vec![0, 1, 2],
            }),
            FenceVerdict::Accept { .. }
        ));
        // A stale frame is rejected.
        assert_eq!(
            router.on_media_datagram(&MeshDatagram {
                fenced: fenced(s, 4),
                seq: 1,
                payload: vec![0, 1, 2],
            }),
            FenceVerdict::RejectStale { known: 5 }
        );
    }

    #[test]
    fn router_does_not_insert_fence_entry_when_no_local_room() {
        let rooms = Arc::new(AudioRoomManager::new());
        let router = MeshAudioRouter::new(Arc::clone(&rooms), rt(1));
        let unknown = Uuid::new_v4();
        assert_eq!(
            router.on_media_datagram(&MeshDatagram {
                fenced: fenced(unknown, 99),
                seq: 0,
                payload: vec![0, 1, 2],
            }),
            FenceVerdict::Accept { advanced: false }
        );
        // Because no local room existed, `unknown` must not have been inserted
        // into the floor cache: a subsequent check at generation 1 starts fresh.
        assert_eq!(
            router.fence().check(unknown, 1),
            FenceVerdict::Accept { advanced: false }
        );
    }

    #[test]
    fn generation_floor_retains_live_room_until_forget() {
        let floor = Arc::new(GenerationFloor::new());
        let live = Uuid::new_v4();
        assert_eq!(
            floor.check(live, 10),
            FenceVerdict::Accept { advanced: false }
        );
        // Other rooms must never evict a live room's generation floor.
        for _ in 0..64 {
            let other = Uuid::new_v4();
            assert_eq!(
                floor.check(other, 1),
                FenceVerdict::Accept { advanced: false }
            );
            floor.forget(other);
        }
        assert_eq!(
            floor.check(live, 9),
            FenceVerdict::RejectStale { known: 10 },
            "live room must retain its floor until explicit forget"
        );
        floor.forget(live);
        assert_eq!(
            floor.check(live, 9),
            FenceVerdict::Accept { advanced: false },
            "forgotten room starts a fresh floor on next join"
        );
    }

    #[test]
    fn room_teardown_frees_floor_and_isolates_replacement_room() {
        let rooms = Arc::new(AudioRoomManager::new());
        let router = MeshAudioRouter::new(Arc::clone(&rooms), rt(1));
        let community = buzz_core::CommunityId::from_uuid(Uuid::from_u128(2));
        let session = Uuid::new_v4();

        let room_v1 = rooms.get_or_create(community, session);
        assert_eq!(
            router.on_media_datagram(&MeshDatagram {
                fenced: fenced(session, 10),
                seq: 0,
                payload: vec![0, 1, 2],
            }),
            FenceVerdict::Accept { advanced: false }
        );
        assert_eq!(
            router.on_media_datagram(&MeshDatagram {
                fenced: fenced(session, 9),
                seq: 1,
                payload: vec![0, 1, 2],
            }),
            FenceVerdict::RejectStale { known: 10 }
        );
        assert!(
            router.fence().seen.is_empty(),
            "room-bound router must not insert entries into process-wide map"
        );

        // Ordinary teardown via cleanup_if_empty (without calling fence.forget)
        // removes the room and its floor.
        assert!(rooms.cleanup_if_empty(community, session));

        // Even if an in-flight datagram still holds the old Arc<Room> and
        // advances its floor after removal, a replacement room for the same
        // channel UUID starts with an independent floor.
        assert_eq!(
            room_v1.check_mesh_generation(99),
            FenceVerdict::Accept { advanced: true }
        );
        drop(room_v1);

        let _room_v2 = rooms.get_or_create(community, session);
        assert_eq!(
            router.on_media_datagram(&MeshDatagram {
                fenced: fenced(session, 1),
                seq: 2,
                payload: vec![0, 1, 2],
            }),
            FenceVerdict::Accept { advanced: false },
            "replacement room must start with a fresh generation floor"
        );
        assert!(router.fence().seen.is_empty());
    }

    #[test]
    fn forget_room_resets_only_target_community_when_channel_uuid_collides() {
        let rooms = Arc::new(AudioRoomManager::new());
        let router = MeshAudioRouter::new(Arc::clone(&rooms), rt(1));
        let community_a = buzz_core::CommunityId::from_uuid(Uuid::from_u128(0xA));
        let community_b = buzz_core::CommunityId::from_uuid(Uuid::from_u128(0xB));
        let shared_channel = Uuid::new_v4();

        let room_a = rooms.get_or_create(community_a, shared_channel);
        let room_b = rooms.get_or_create(community_b, shared_channel);
        assert_eq!(
            room_a.check_mesh_generation(10),
            FenceVerdict::Accept { advanced: false }
        );
        assert_eq!(
            room_b.check_mesh_generation(20),
            FenceVerdict::Accept { advanced: false }
        );
        // Channel-only lookup is ambiguous while both communities hold the UUID.
        assert!(rooms.get_unambiguous_by_channel(shared_channel).is_none());

        // Resetting A's room directly clears A's floor and leaves B's intact.
        router
            .fence()
            .forget_room(&Arc::downgrade(&room_a), shared_channel);
        assert_eq!(
            room_b.check_mesh_generation(19),
            FenceVerdict::RejectStale { known: 20 },
            "other community's floor must remain untouched"
        );

        // Once B closes and A becomes unambiguous on the same Room instance,
        // A accepts a lower post-teardown generation.
        assert!(rooms.cleanup_if_empty(community_b, shared_channel));
        drop(room_b);
        assert_eq!(
            router.on_media_datagram(&MeshDatagram {
                fenced: fenced(shared_channel, 1),
                seq: 0,
                payload: vec![0, 1, 2],
            }),
            FenceVerdict::Accept { advanced: false },
            "target community's floor must have been reset despite UUID collision"
        );
        drop(room_a);
    }

    #[test]
    fn router_tolerates_missing_room_and_empty_payload() {
        let rooms = Arc::new(AudioRoomManager::new());
        let router = MeshAudioRouter::new(Arc::clone(&rooms), rt(1));
        let s = Uuid::new_v4();
        // No local room for this session: accepted by fence, no panic.
        assert!(matches!(
            router.on_media_datagram(&MeshDatagram {
                fenced: fenced(s, 1),
                seq: 0,
                payload: vec![7, 8],
            }),
            FenceVerdict::Accept { .. }
        ));
        // Empty payload after a valid fence: dropped, no panic.
        let s2 = Uuid::new_v4();
        assert!(matches!(
            router.on_media_datagram(&MeshDatagram {
                fenced: fenced(s2, 1),
                seq: 0,
                payload: vec![],
            }),
            FenceVerdict::Accept { .. }
        ));
    }
}
