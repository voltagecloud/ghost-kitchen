//! NIP-11 relay information document and capability descriptors.
//!
//! Shared by `buzz-relay` (which builds and serves the document at `/` and
//! `/info`) and every Buzz client (`buzz-cli`, `buzz-acp`,
//! `buzz-sandbox-reaper`) so consumers never probe raw `serde_json::Value`
//! fields.
//!
//! All fields use `#[serde(default)]` during deserialization because NIP-11
//! fields are optional and relays or test fixtures may return partial
//! documents. Serialization preserves exact wire compatibility with existing
//! Ghost Kitchen relay documents.

use std::collections::BTreeMap;

use nostr::PublicKey;
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

/// Deserialize an optional independent capability descriptor leniently so a
/// partial or forward-incompatible sub-object (e.g., `push: {}` missing a
/// required field) degrades to `None` instead of failing the entire NIP-11
/// document and disabling unrelated capabilities such as `supported_extensions`.
fn deserialize_lenient_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|v| serde_json::from_value::<T>(v).ok()))
}

/// Relay information document served at `GET /` (with
/// `Accept: application/nostr+json`) and `GET /info`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayInfo {
    /// Human-readable relay name.
    #[serde(default)]
    pub name: String,
    /// Human-readable relay description.
    #[serde(default)]
    pub description: String,
    /// Workspace icon URL (NIP-11 `icon`), per-community, set by relay
    /// admins/owners via the kind:9033 command. Omitted when no icon is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Host-bound atomic read-state snapshot capability; absent on unresolved hosts.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_option"
    )]
    pub read_state_snapshot: Option<ReadStateSnapshotDescriptor>,
    /// Opt-in, host-bound private accessory API; separate from legacy NIP-RS.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_option"
    )]
    pub buzz_v1: Option<BuzzV1Descriptor>,
    /// NIP-AR artifact query transport and enforced resource limits.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_option"
    )]
    pub artifacts: Option<ArtifactCapabilityDescriptor>,
    /// Relay operator's public key (hex), if published.
    #[serde(default)]
    pub pubkey: Option<String>,
    /// Contact address for the relay operator.
    #[serde(default)]
    pub contact: Option<String>,
    /// NIPs supported by this relay.
    #[serde(default)]
    pub supported_nips: Vec<u32>,
    /// Draft/extension protocol identifiers supported by this relay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_extensions: Option<Vec<String>>,
    /// NIP-PL executor descriptor. Present only when push delivery is configured.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_option"
    )]
    pub push: Option<PushDescriptor>,
    /// URL of the relay software repository.
    #[serde(default)]
    pub software: String,
    /// Relay software version string.
    #[serde(default)]
    pub version: String,
    /// Protocol and resource limits advertised to clients.
    #[serde(default, deserialize_with = "deserialize_lenient_option")]
    pub limitation: Option<RelayLimitation>,
    /// Public WebSocket URL of the dedicated NIP-AB device-pairing relay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_relay_url: Option<String>,
    /// Hex public key of the Sandbox manager for this relay's owners, so an
    /// owner client can send it encrypted work-account operations. Present
    /// only when `BUZZ_SANDBOX_MANAGER_PUBKEY` is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_manager: Option<String>,
    /// Canonical origin (`scheme://host[:port]`, no path) of the deployment
    /// admin API, advertised only when the admin surface is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_api: Option<String>,
    /// Relay-owned GIF search integration. The descriptor is public and
    /// provider-agnostic; provider credentials remain server-side.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_option"
    )]
    pub gif: Option<GifDescriptor>,
    /// Relay's own signing pubkey (NIP-11 `self` field, NIP-29 / NIP-43).
    #[serde(rename = "self", default, skip_serializing_if = "Option::is_none")]
    pub relay_self: Option<String>,
    /// NIP-FI federated identity capability descriptor.
    /// Absent when the relay is in `Off` mode.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_option"
    )]
    pub federated_identity: Option<FederatedIdentityDescriptor>,
}

impl RelayInfo {
    /// Return the relay's raw NIP-11 `self` pubkey string, if advertised.
    pub fn relay_self(&self) -> Option<&str> {
        self.relay_self.as_deref()
    }

    /// Parse the relay's NIP-11 `self` field as a hex [`PublicKey`].
    ///
    /// Returns `Ok(None)` if the `self` field is absent, `Ok(Some(pk))` if
    /// present and valid hex, or `Err` if present and malformed.
    pub fn relay_self_pubkey(&self) -> Result<Option<PublicKey>, nostr::key::Error> {
        self.relay_self
            .as_deref()
            .map(PublicKey::from_hex)
            .transpose()
    }

    /// Return whether `extension` appears in `supported_extensions`.
    pub fn supports_extension(&self, extension: &str) -> bool {
        self.supported_extensions
            .as_deref()
            .is_some_and(|exts| exts.iter().any(|ext| ext == extension))
    }

    /// Return whether `nip` appears in `supported_nips`.
    pub fn supports_nip(&self, nip: u32) -> bool {
        self.supported_nips.contains(&nip)
    }

    /// Return the advertised Sandbox manager public key string, if present.
    pub fn sandbox_manager(&self) -> Option<&str> {
        self.sandbox_manager.as_deref()
    }

    /// Parse the advertised Sandbox manager public key as a hex [`PublicKey`].
    pub fn sandbox_manager_pubkey(&self) -> Result<Option<PublicKey>, nostr::key::Error> {
        self.sandbox_manager
            .as_deref()
            .map(PublicKey::from_hex)
            .transpose()
    }

    /// Return the advertised GIF search descriptor, if present.
    pub fn gif(&self) -> Option<&GifDescriptor> {
        self.gif.as_ref()
    }

    /// Append a protocol extension identifier to `supported_extensions`.
    pub fn add_extension(&mut self, extension: impl Into<String>) {
        self.supported_extensions
            .get_or_insert_with(Vec::new)
            .push(extension.into());
    }

    /// Append multiple protocol extension identifiers to `supported_extensions`.
    pub fn extend_extensions<I, S>(&mut self, extensions: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.supported_extensions
            .get_or_insert_with(Vec::new)
            .extend(extensions.into_iter().map(Into::into));
    }
}

/// Host-bound atomic read-state snapshot capability descriptor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadStateSnapshotDescriptor {
    /// Snapshot contract version.
    pub version: u32,
    /// Bound community UUID for the requesting host.
    pub community_id: Uuid,
    /// Maximum number of events allowed per snapshot request.
    pub max_events: usize,
    /// Maximum encoded byte size of the snapshot event array.
    pub max_event_array_bytes: usize,
}

/// Private read-state accessory contract and enforced client request limits.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuzzV1Descriptor {
    /// Accessory contract version, not a Nostr protocol number.
    pub version: u32,
    /// Relay-relative API prefix; callers retain the requesting origin.
    pub base_path: String,
    /// Author-time unread horizon; does not expire messages or frontiers.
    pub retention_seconds: u32,
    /// Maximum joined channels per sidebar page.
    pub max_channels: usize,
    /// Maximum independent write intents per request.
    pub max_intents: usize,
    /// Message kinds that count as unread and as latest activity. Clients
    /// classify live arrivals with this set instead of keeping a copy.
    pub eligible_kinds: [i32; 4],
}

/// NIP-AR artifact query capability and resource limits.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactCapabilityDescriptor {
    /// Artifact query contract version.
    pub version: u32,
    /// Event kind for artifact revisions.
    pub revision_kind: u32,
    /// Event kind for artifact removals.
    pub removal_kind: u32,
    /// Relay-relative query endpoint path.
    pub query: String,
    /// Relay-relative count endpoint path.
    pub count: String,
    /// Supported query modes (e.g. `current`, `history`, `head`).
    pub modes: Vec<String>,
    /// Sync sub-capability descriptor.
    pub sync: ArtifactSyncDescriptor,
    /// Whether WebSocket query extensions are supported.
    pub websocket_query_extensions: bool,
    /// Maximum custom tags per artifact event.
    pub max_tags: usize,
    /// Maximum tag name byte length.
    pub max_tag_name_bytes: usize,
    /// Maximum tag value byte length.
    pub max_tag_value_bytes: usize,
    /// Maximum total tag byte length.
    pub max_tag_bytes: usize,
    /// Maximum query predicates.
    pub max_predicates: usize,
    /// Maximum values per query predicate.
    pub max_values: usize,
    /// Maximum page size for artifact queries.
    pub max_page_size: usize,
    /// Maximum query offset.
    pub max_offset: u64,
    /// Maximum concurrent artifact filters.
    pub max_filters: usize,
    /// Query timeout in milliseconds.
    pub query_timeout_ms: u64,
    /// Optional incremental artifact sync capability bounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incremental: Option<ArtifactIncrementalDescriptor>,
}

/// NIP-AR bulk sync sub-capability descriptor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactSyncDescriptor {
    /// Sync contract version.
    pub version: u32,
    /// Maximum events returned per sync call.
    pub max_events: usize,
}

/// NIP-AR incremental sync capability bounds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactIncrementalDescriptor {
    /// Incremental sync protocol version.
    pub version: u32,
    /// Overlap window in seconds between pages.
    pub overlap_seconds: i64,
    /// Maximum rows per incremental page.
    pub page_rows: usize,
    /// Maximum rows for current-state snapshot reads.
    pub current_rows: usize,
    /// Maximum response payload size in bytes.
    pub response_bytes: usize,
    /// Whether incremental sync is limited to permanent channels.
    pub permanent_channels_only: bool,
    /// Checkpoint validity lifetime in seconds.
    pub checkpoint_lifetime_seconds: i64,
}

/// Public capability descriptor for relay-proxied GIF search.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GifDescriptor {
    /// Provider identifier understood by Buzz clients.
    #[serde(default)]
    pub provider: String,
    /// Relay-relative authenticated metadata search endpoint.
    #[serde(default)]
    pub search: String,
    /// Relay-relative authenticated share-reporting endpoint.
    #[serde(default)]
    pub share: String,
}

/// NIP-PL push notification executor descriptor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PushDescriptor {
    /// WebSocket origin (`ws://` or `wss://`) of the tenant relay.
    pub origin: String,
    /// Active push executor public keys.
    pub keys: Vec<PushExecutorKey>,
    /// Event kinds eligible for push notification leases.
    pub push_kinds: Vec<u64>,
    /// Channel `h` tag grammar identifier.
    pub h_grammar: String,
    /// Supported notification classes grouped by push provider.
    pub class_support: BTreeMap<String, Vec<String>>,
    /// Enforced push lease resource limits.
    pub limitation: PushLimitation,
}

/// One advertised key in [`PushDescriptor::keys`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PushExecutorKey {
    /// Key identifier.
    pub id: String,
    /// Hex-encoded public key.
    pub pubkey: String,
    /// Whether this key is the current active executor key.
    pub current: bool,
}

/// Enforced resource limits for NIP-PL push leases.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PushLimitation {
    /// Maximum lease TTL in seconds.
    pub max_lease_ttl: u64,
    /// Maximum active leases per pubkey.
    pub max_leases_per_pubkey: u32,
    /// Maximum subscriptions per lease.
    pub max_subscriptions_per_lease: u32,
    /// Maximum event kinds per subscription.
    pub max_kinds: u32,
    /// Maximum author filters per subscription.
    pub max_authors: u32,
    /// Maximum channel `h` filters per subscription.
    pub max_h: u32,
    /// Maximum tag values per filter.
    pub max_tag_values: u32,
    /// Maximum ignored entries per lease.
    pub max_ignore: u32,
    /// Maximum encrypted content length in bytes.
    pub max_content_len: u32,
    /// Maximum plaintext payload length in bytes.
    pub max_plaintext_len: u32,
    /// Maximum push endpoint URL length in bytes.
    pub max_endpoint_len: u32,
    /// Maximum generic string length in bytes.
    pub max_string_len: u32,
}

/// NIP-FI federated identity capability descriptor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FederatedIdentityDescriptor {
    /// Core transport profile identifier (e.g. `"client-attached"`).
    pub core: String,
    /// Assertion freshness policy class.
    pub assertion_freshness: AssertionFreshnessDescriptor,
    /// Optional community-authorized verified public profile discovery descriptor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_profile: Option<VerifiedProfileDiscovery>,
}

/// NIP-FI assertion freshness metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssertionFreshnessDescriptor {
    /// Freshness class identifier (e.g. `"offline-jwt"`).
    pub class: String,
    /// Maximum residual upstream revocation window in seconds, or `null` when
    /// offline assertions do not carry an upstream revocation bound.
    #[serde(default)]
    pub maximum_residual_upstream_revocation_seconds: Option<u64>,
}

/// NIP-FI verified public profile discovery descriptor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifiedProfileDiscovery {
    /// Nostr event kind carrying verified profiles (e.g. `30382`).
    pub kind: u32,
    /// Whether multiple issuers are authorized for this community.
    pub multiple_issuers: bool,
    /// Whether `POST /profiles/search` matches and returns verified profiles.
    pub searchable: bool,
}

/// Protocol and resource limits advertised in the NIP-11 document.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayLimitation {
    /// Maximum WebSocket frame size in bytes.
    #[serde(default)]
    pub max_message_length: Option<u64>,
    /// Maximum number of concurrent subscriptions per connection.
    #[serde(default)]
    pub max_subscriptions: Option<u32>,
    /// Maximum number of filters per subscription.
    #[serde(default)]
    pub max_filters: Option<u32>,
    /// Maximum value of the `limit` field in a filter.
    #[serde(default)]
    pub max_limit: Option<u32>,
    /// Maximum length of a subscription ID string.
    #[serde(default)]
    pub max_subid_length: Option<u32>,
    /// Minimum proof-of-work difficulty required for events.
    #[serde(default)]
    pub min_pow_difficulty: Option<u32>,
    /// Whether NIP-42 authentication is required before subscribing or
    /// publishing events.
    #[serde(default)]
    pub auth_required: bool,
    /// Whether payment is required to use the relay.
    #[serde(default)]
    pub payment_required: bool,
    /// Whether writes are restricted to authorized pubkeys.
    #[serde(default)]
    pub restricted_writes: bool,
    /// Whether the relay supports NIP-FI federated identity assertions.
    /// Advertised `true` in `Enforce` and `Shadow` mode, so clients attach
    /// evidence; in `Shadow` the relay evaluates it without requiring it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub federated_identity: bool,
    /// NIP-ER: how the relay delivers due reminders ("push" or "lazy").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_delivery_mode: Option<String>,
    /// NIP-ER: maximum allowed `not_before` horizon in seconds from now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_not_before_delta: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::Keys;
    use serde_json::json;

    #[test]
    fn partial_nip11_documents_deserialize_with_defaults() {
        let pk = Keys::generate().public_key();
        let hex = pk.to_hex();
        let raw = json!({
            "self": hex,
            "supported_extensions": ["grant-v2", "buzz-gif"],
            "sandbox_manager": hex,
            "unknown_future_field": {"nested": true},
        })
        .to_string();

        let info: RelayInfo = serde_json::from_str(&raw).expect("deserialize partial NIP-11");
        assert_eq!(info.relay_self(), Some(hex.as_str()));
        assert_eq!(info.relay_self_pubkey().expect("valid hex"), Some(pk));
        assert_eq!(info.sandbox_manager(), Some(hex.as_str()));
        assert_eq!(info.sandbox_manager_pubkey().expect("valid hex"), Some(pk));
        assert!(info.supports_extension("grant-v2"));
        assert!(info.supports_extension("buzz-gif"));
        assert!(!info.supports_extension("sharing-choice"));
        assert!(!info.supports_nip(43));
        assert!(info.gif().is_none());
    }

    #[test]
    fn empty_nip11_document_deserializes_cleanly() {
        let info: RelayInfo = serde_json::from_str("{}").expect("deserialize empty NIP-11");
        assert_eq!(info.relay_self(), None);
        assert_eq!(info.relay_self_pubkey().expect("absent"), None);
        assert_eq!(info.sandbox_manager(), None);
        assert!(!info.supports_extension("grant-v2"));
    }

    #[test]
    fn non_string_self_or_invalid_hex_is_rejected() {
        assert!(serde_json::from_str::<RelayInfo>(r#"{"self": 42}"#).is_err());

        let info: RelayInfo =
            serde_json::from_str(r#"{"self": "not-a-pubkey"}"#).expect("string self parses");
        assert_eq!(info.relay_self(), Some("not-a-pubkey"));
        assert!(info.relay_self_pubkey().is_err());
    }

    #[test]
    fn full_relay_info_round_trips_with_exact_wire_keys() {
        let community_id = Uuid::new_v4();
        let self_hex = Keys::generate().public_key().to_hex();
        let manager_hex = Keys::generate().public_key().to_hex();

        let mut class_support = BTreeMap::new();
        class_support.insert("apns".to_string(), vec!["default".to_string()]);

        let info = RelayInfo {
            name: "Ghost Kitchen Relay".into(),
            description: "Relay".into(),
            icon: Some("https://example.test/icon.png".into()),
            read_state_snapshot: Some(ReadStateSnapshotDescriptor {
                version: 1,
                community_id,
                max_events: 4096,
                max_event_array_bytes: 8_388_608,
            }),
            buzz_v1: Some(BuzzV1Descriptor {
                version: 1,
                base_path: "/buzz/v1".into(),
                retention_seconds: 86_400,
                max_channels: 100,
                max_intents: 50,
                eligible_kinds: [9, 40002, 45001, 45003],
            }),
            artifacts: Some(ArtifactCapabilityDescriptor {
                version: 1,
                revision_kind: 45010,
                removal_kind: 45011,
                query: "/query".into(),
                count: "/count".into(),
                modes: vec!["current".into(), "history".into(), "head".into()],
                sync: ArtifactSyncDescriptor {
                    version: 1,
                    max_events: 500,
                },
                websocket_query_extensions: true,
                max_tags: 16,
                max_tag_name_bytes: 32,
                max_tag_value_bytes: 128,
                max_tag_bytes: 1024,
                max_predicates: 8,
                max_values: 16,
                max_page_size: 100,
                max_offset: 1000,
                max_filters: 1,
                query_timeout_ms: 2000,
                incremental: Some(ArtifactIncrementalDescriptor {
                    version: 1,
                    overlap_seconds: 120,
                    page_rows: 100,
                    current_rows: 100,
                    response_bytes: 8_388_608,
                    permanent_channels_only: true,
                    checkpoint_lifetime_seconds: 2_592_000,
                }),
            }),
            pubkey: None,
            contact: None,
            supported_nips: vec![1, 11, 43],
            supported_extensions: Some(vec!["buzz-gif".into(), "grant-v2".into()]),
            push: Some(PushDescriptor {
                origin: "wss://relay.example".into(),
                keys: vec![PushExecutorKey {
                    id: "k1".into(),
                    pubkey: self_hex.clone(),
                    current: true,
                }],
                push_kinds: vec![9, 40002],
                h_grammar: "uuid-v4-lowercase".into(),
                class_support,
                limitation: PushLimitation {
                    max_lease_ttl: 2_592_000,
                    max_leases_per_pubkey: 16,
                    max_subscriptions_per_lease: 16,
                    max_kinds: 16,
                    max_authors: 20,
                    max_h: 50,
                    max_tag_values: 20,
                    max_ignore: 8,
                    max_content_len: 65_536,
                    max_plaintext_len: 32_768,
                    max_endpoint_len: 4096,
                    max_string_len: 512,
                },
            }),
            software: "https://github.com/voltagecloud/ghost-kitchen".into(),
            version: "0.2.1".into(),
            limitation: Some(RelayLimitation {
                max_message_length: Some(65_536),
                max_subscriptions: Some(1024),
                max_filters: Some(10),
                max_limit: Some(500),
                max_subid_length: Some(256),
                min_pow_difficulty: None,
                auth_required: true,
                payment_required: false,
                restricted_writes: true,
                federated_identity: true,
                due_delivery_mode: Some("push".into()),
                max_not_before_delta: Some(31_536_000),
            }),
            pairing_relay_url: Some("wss://pair.example".into()),
            sandbox_manager: Some(manager_hex),
            admin_api: Some("https://admin.example".into()),
            gif: Some(GifDescriptor {
                provider: "klipy".into(),
                search: "/gifs/search".into(),
                share: "/gifs/share".into(),
            }),
            relay_self: Some(self_hex),
            federated_identity: Some(FederatedIdentityDescriptor {
                core: "client-attached".into(),
                assertion_freshness: AssertionFreshnessDescriptor {
                    class: "offline-jwt".into(),
                    maximum_residual_upstream_revocation_seconds: None,
                },
                public_profile: Some(VerifiedProfileDiscovery {
                    kind: 30382,
                    multiple_issuers: false,
                    searchable: true,
                }),
            }),
        };

        let value = serde_json::to_value(&info).expect("serialize");
        assert!(value.get("self").is_some(), "relay_self serializes as self");
        assert!(value.get("relay_self").is_none());
        assert_eq!(
            value["artifacts"]["incremental"]["overlapSeconds"],
            json!(120)
        );
        assert_eq!(
            value["artifacts"]["incremental"]["checkpointLifetimeSeconds"],
            json!(2_592_000)
        );
        assert!(
            value["federated_identity"]["assertion_freshness"]
                .as_object()
                .expect("object")
                .contains_key("maximum_residual_upstream_revocation_seconds"),
            "null revocation window must be preserved on wire"
        );
        assert!(value["federated_identity"]["assertion_freshness"]
            ["maximum_residual_upstream_revocation_seconds"]
            .is_null());

        let decoded: RelayInfo = serde_json::from_value(value).expect("deserialize");
        assert_eq!(decoded, info);
    }

    #[test]
    fn limitation_omits_false_federated_identity() {
        let lim = RelayLimitation {
            auth_required: true,
            federated_identity: false,
            ..Default::default()
        };
        let value = serde_json::to_value(&lim).expect("serialize");
        assert!(value.get("federated_identity").is_none());
        assert!(value.get("due_delivery_mode").is_none());
        assert!(value.get("max_not_before_delta").is_none());
    }

    #[test]
    fn partial_unrelated_capability_does_not_disable_supported_extensions() {
        let raw = json!({
            "supported_extensions": ["grant-v2"],
            "push": {},
            "self": "aa".repeat(32)
        });
        let info: RelayInfo = serde_json::from_value(raw).expect("decode partial NIP-11");
        assert!(info.supports_extension("grant-v2"));
        assert!(info.push.is_none());
        assert_eq!(info.relay_self(), Some("aa".repeat(32).as_str()));
    }
}
