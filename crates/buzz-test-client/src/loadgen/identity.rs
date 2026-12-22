//! Deterministic identities and fixture ids derived from the run id.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use nostr::secp256k1::Message;
use nostr::{EventBuilder, JsonUtil, Keys, Kind, SecretKey, Tag};
use sha2::{Digest, Sha256};

/// Role of a derived identity; part of the derivation so roles never collide.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    Owner,
    Human,
    Agent,
    HotAuthor,
    /// Posts only hot-thread roots, so `run` finds them among its newest
    /// posts however many other roots a channel has.
    HotRoot,
}

impl Role {
    fn label(self) -> &'static str {
        match self {
            Role::Owner => "owner",
            Role::Human => "human",
            Role::Agent => "agent",
            Role::HotAuthor => "hot-author",
            Role::HotRoot => "hot-root",
        }
    }
}

fn digest(parts: &[&str]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0u8]);
    }
    hasher.finalize().into()
}

/// Keys for identity `index` of `role` in run `run_id`.
pub fn keys(run_id: &str, role: Role, index: usize) -> Keys {
    let mut counter = 0u32;
    loop {
        let seed = digest(&[
            "buzz-loadgen",
            run_id,
            role.label(),
            &index.to_string(),
            &counter.to_string(),
        ]);
        // A digest outside the curve order is astronomically unlikely; retry anyway.
        if let Ok(secret) = SecretKey::from_slice(&seed) {
            return Keys::new(secret);
        }
        counter += 1;
    }
}

fn uuid(parts: &[&str]) -> uuid::Uuid {
    let seed = digest(parts);
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&seed[..16]);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// Channel UUID for channel `index` of community `community`.
pub fn channel_id(run_id: &str, community: usize, index: usize) -> String {
    uuid(&[
        "buzz-loadgen-channel",
        run_id,
        &community.to_string(),
        &index.to_string(),
    ])
    .to_string()
}

/// Deletion request id for `host` in run `run_id`, so a re-run of `teardown`
/// replays the same request instead of conflicting with it. Keyed by host,
/// so a changed host template never reuses another host's request id.
pub fn teardown_request_id(run_id: &str, host: &str) -> uuid::Uuid {
    uuid(&["buzz-loadgen-teardown", run_id, host])
}

/// NIP-OA `auth` tag in which `owner` authorizes `agent`.
pub fn nip_oa_tag(owner: &Keys, agent: &Keys) -> Tag {
    let preimage = format!("nostr:agent-auth:{}:", agent.public_key().to_hex());
    let digest: [u8; 32] = Sha256::digest(preimage.as_bytes()).into();
    let signature = owner.sign_schnorr(&Message::from_digest(digest));
    Tag::parse([
        "auth".to_string(),
        owner.public_key().to_hex(),
        String::new(),
        signature.to_string(),
    ])
    .expect("auth tag is well-formed")
}

/// SHA-256 hex digest of an empty payload (`&[]`), reused for every GET request.
const EMPTY_SHA256_HEX: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// NIP-98 `Authorization` header value for one request.
pub fn nip98_header(keys: &Keys, method: &str, url: &str, body: &[u8]) -> String {
    let mut nonce_buf = uuid::Uuid::encode_buffer();
    let nonce = uuid::Uuid::new_v4()
        .hyphenated()
        .encode_lower(&mut nonce_buf);
    let mut payload_buf = [0u8; 64];
    let payload: &str = if body.is_empty() {
        EMPTY_SHA256_HEX
    } else {
        hex::encode_to_slice(Sha256::digest(body), &mut payload_buf)
            .expect("sha256 digest is 32 bytes");
        std::str::from_utf8(&payload_buf).expect("hex is valid ascii")
    };
    let tags = [
        Tag::parse(["u", url]).expect("u tag"),
        Tag::parse(["method", method]).expect("method tag"),
        Tag::parse(["nonce", nonce]).expect("nonce tag"),
        Tag::parse(["payload", payload]).expect("payload tag"),
    ];
    let event = EventBuilder::new(Kind::Custom(27235), "")
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign NIP-98 event");
    let json = event.as_json();
    let mut out = String::with_capacity(6 + json.len().div_ceil(3) * 4);
    out.push_str("Nostr ");
    B64.encode_string(json.as_bytes(), &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derivation_is_deterministic_and_role_scoped() {
        let a = keys("run", Role::Human, 7);
        assert_eq!(a.public_key(), keys("run", Role::Human, 7).public_key());
        assert_ne!(a.public_key(), keys("run", Role::Agent, 7).public_key());
        assert_ne!(a.public_key(), keys("other", Role::Human, 7).public_key());
        assert_eq!(channel_id("run", 0, 3), channel_id("run", 0, 3));
        assert_ne!(channel_id("run", 0, 3), channel_id("run", 1, 3));
        assert!(uuid::Uuid::parse_str(&channel_id("run", 0, 0)).is_ok());
    }

    #[test]
    fn nip98_header_encodes_valid_signed_event_for_empty_and_nonempty_body() {
        let k = keys("run", Role::Human, 0);
        for (method, body) in [
            ("GET", b"".as_slice()),
            ("POST", b"{\"ok\":true}".as_slice()),
        ] {
            let header = nip98_header(&k, method, "https://relay.example/query", body);
            let b64 = header.strip_prefix("Nostr ").expect("Nostr prefix");
            let raw = B64.decode(b64).expect("valid base64");
            let ev = nostr::Event::from_json(raw).expect("valid nostr event");
            ev.verify().expect("valid signature");
            let expected_hash = hex::encode(Sha256::digest(body));
            assert!(ev
                .tags
                .iter()
                .any(|t| t.as_slice() == ["payload", expected_hash.as_str()]));
        }
    }
}
