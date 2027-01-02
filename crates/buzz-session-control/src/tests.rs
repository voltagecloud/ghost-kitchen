use super::*;
use buzz_core::kind::{EPHEMERAL_KIND_MAX, EPHEMERAL_KIND_MIN};
use nostr::nips::nip19::ToBech32;
use serde_json::{json, Value};

/// Fixture secrets. None may appear anywhere in a serialized event.
const API_KEY: &str = "sk-ant-fixture-api-key-do-not-leak-0001";
const OAUTH_TOKEN: &str = "oauth-fixture-token-do-not-leak-0002";

/// Payload field names and values that must stay inside the ciphertext.
/// Six or more characters, so a chance match in base64 is negligible.
const PAYLOAD_WORDS: &[&str] = &[
    "request_id",
    "payload",
    "deploy",
    "private_key_nsec",
    "auth_tag",
    "relay_url",
    "launch",
    "owner_pubkey",
    "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "provider_config",
    "sandbox",
    "channel_id",
    "thread_root",
    "status",
    "accepted",
    "response",
    "agent_id",
    "session_ended",
];

fn keys(byte: &str) -> Keys {
    Keys::parse(&byte.repeat(32)).unwrap()
}

fn manager() -> Keys {
    keys("11")
}

fn agent() -> Keys {
    keys("22")
}

fn owner() -> Keys {
    keys("33")
}

fn now() -> Timestamp {
    Timestamp::from(1_800_000_000)
}

fn auth_tag() -> String {
    buzz_sdk::nip_oa::compute_auth_tag(&owner(), &agent().public_key(), "").unwrap()
}

fn fixture(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// A deploy request carrying an nsec, an API key and an OAuth token.
fn secret_request() -> Request {
    serde_json::from_str(&fixture("deploy.request.envelope.json")).unwrap()
}

fn request_event(request: &Request) -> Event {
    build_request(
        &agent(),
        &manager().public_key(),
        Some(&auth_tag()),
        request,
        now(),
    )
    .unwrap()
}

fn reply_event(request: &EventId, reply: &Reply) -> Event {
    build_reply(&manager(), &agent().public_key(), request, reply, now()).unwrap()
}

fn refusal() -> Reply {
    serde_json::from_str(&fixture("refusal.reply.envelope.json")).unwrap()
}

/// Sign an event with arbitrary content and tags, as a hostile or broken
/// sender would, bypassing the builders.
fn forged(signer: &Keys, content: &str, tags: Vec<Tag>) -> Event {
    EventBuilder::new(Kind::Custom(KIND), content)
        .tags(tags)
        .custom_created_at(now())
        .sign_with_keys(signer)
        .unwrap()
}

fn tag_names(event: &Event) -> Vec<String> {
    event
        .tags
        .iter()
        .map(|tag| tag.as_slice()[0].clone())
        .collect()
}

/// Assert that none of the secrets or payload words appear anywhere in the
/// full serialized event, and that nothing but the NIP-01 fields is present.
fn assert_opaque(event: &Event, secrets: &[&str]) {
    let json = serde_json::to_string(event).unwrap();
    for needle in secrets.iter().chain(PAYLOAD_WORDS) {
        assert!(!json.contains(needle), "{needle:?} is visible in {json}");
    }
    let value: Value = serde_json::from_str(&json).unwrap();
    let mut fields: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "content",
            "created_at",
            "id",
            "kind",
            "pubkey",
            "sig",
            "tags"
        ]
    );
    assert!(buzz_core::observer::content_looks_like_nip44(
        &event.content
    ));
}

#[test]
fn kind_is_24210_and_ephemeral() {
    assert_eq!(KIND_SANDBOX_SESSION_CONTROL, 24210);
    assert!((EPHEMERAL_KIND_MIN..=EPHEMERAL_KIND_MAX).contains(&KIND_SANDBOX_SESSION_CONTROL));
    assert_eq!(request_event(&secret_request()).kind, Kind::Custom(24210));
}

/// Historical bytes: events recorded by this crate's first version must keep
/// opening to the same envelopes.
#[test]
fn golden_events_open_to_their_envelopes() {
    let event: Event = serde_json::from_str(&fixture("deploy.request.event.json")).unwrap();
    let opened = open_request(&event, &manager()).unwrap();
    assert_eq!(opened.request, secret_request());
    assert_eq!(opened.signer, agent().public_key());
    assert_eq!(opened.created_at, now());
    assert_eq!(opened.expiration, Some(Timestamp::from(1_800_000_120)));
    let tag = opened.auth_tag.unwrap();
    assert_eq!(
        buzz_sdk::nip_oa::verify_auth_tag(&tag, &opened.signer).unwrap(),
        owner().public_key()
    );
    for name in ["accepted", "done", "refusal"] {
        let reply: Event =
            serde_json::from_str(&fixture(&format!("{name}.reply.event.json"))).unwrap();
        let expected: Reply =
            serde_json::from_str(&fixture(&format!("{name}.reply.envelope.json"))).unwrap();
        let opened = open_reply(&reply, &agent(), &manager().public_key(), &event.id).unwrap();
        assert_eq!(opened, expected, "{name}");
    }
}

#[test]
fn envelopes_round_trip_for_every_op_and_status() {
    for op in [
        Op::Info,
        Op::Deploy,
        Op::Stop,
        Op::Enroll,
        Op::Profile,
        Op::Start,
        Op::Admit,
        Op::JobBind,
        Op::Swarm,
    ] {
        let request = Request::new(op, "r-1", json!({"op": op.as_str()}));
        let owner_signed = matches!(
            op,
            Op::Enroll | Op::Profile | Op::Start | Op::JobBind | Op::Swarm
        );
        let auth = (!owner_signed).then(auth_tag);
        let event = build_request(
            &agent(),
            &manager().public_key(),
            auth.as_deref(),
            &request,
            now(),
        )
        .unwrap();
        let opened = open_request(&event, &manager()).unwrap();
        assert_eq!(opened.request, request);
        assert_eq!(opened.event_id, event.id);
        assert_eq!(opened.auth_tag.is_some(), !owner_signed);
        assert_eq!(opened.expiration, Some(now() + EXPIRATION_SECS));
    }
    let request = request_event(&secret_request());
    for reply in [
        Reply::accepted("r-1"),
        Reply::progress("r-1"),
        Reply::done("r-1", json!({"ok": true, "agent_id": "a"})),
    ] {
        let event = reply_event(&request.id, &reply);
        let opened = open_reply(&event, &agent(), &manager().public_key(), &request.id).unwrap();
        assert_eq!(opened, reply);
    }
}

/// Confidentiality rules 1 and 2: the full serialized request and reply,
/// built with real secrets, show none of them and no payload field name.
#[test]
fn serialized_events_reveal_no_secret_and_no_payload_field() {
    let request = secret_request();
    let nsec = agent().secret_key().to_bech32().unwrap();
    let secrets = [nsec.as_str(), API_KEY, OAUTH_TOKEN, &request.request_id];
    let event = request_event(&request);
    assert_opaque(&event, &secrets);
    assert_eq!(tag_names(&event), ["p", "auth", "expiration"]);

    let done = Reply::done(
        request.request_id.clone(),
        json!({"ok": true, "agent_id": "buzz-agent-466d7fcae563", "echo": [nsec, API_KEY, OAUTH_TOKEN]}),
    );
    let reply = reply_event(&event.id, &done);
    assert_opaque(&reply, &secrets);
    assert_eq!(tag_names(&reply), ["p", "e", "expiration"]);
}

/// An `enroll` or `profile` reply may carry the owner's Paseo pairing: the
/// password and offer URL stay inside the encrypted envelope, and the
/// optional field opens unchanged next to the fields clients already read.
#[test]
fn paseo_pairing_replies_are_opaque_and_open_intact() {
    const PASSWORD: &str = "paseo-fixture-password-do-not-leak-0003";
    const OFFER: &str = "https://app.paseo.sh/#offer=eyJ2IjoyfQ";
    let request = request_event(&secret_request());
    let done = Reply::done(
        "enroll-1",
        json!({"ok": true, "version_id": "v-1", "profile": {"developer": "dev"},
            "paseo": {"password": PASSWORD, "server_id": "srv_AAECAwQFBgcI", "offer_url": OFFER}}),
    );
    let event = reply_event(&request.id, &done);
    assert_opaque(&event, &[PASSWORD, OFFER, "srv_AAECAwQFBgcI", "paseo"]);
    let opened = open_reply(&event, &agent(), &manager().public_key(), &request.id).unwrap();
    assert_eq!(opened, done);
    let response = opened.response.unwrap();
    assert_eq!(response["version_id"], "v-1");
    assert_eq!(response["paseo"]["password"], PASSWORD);
}

/// Confidentiality rule 4c: a refusal is as opaque as any other reply.
#[test]
fn refusal_replies_are_encrypted() {
    let reply = refusal();
    let request = request_event(&secret_request());
    let event = reply_event(&request.id, &reply);
    assert_opaque(&event, &["session ended", "stopped"]);
    let opened = open_reply(&event, &agent(), &manager().public_key(), &request.id).unwrap();
    assert_eq!(opened.response.unwrap()["code"], "session_ended");
}

/// Confidentiality rule 4b: plain JSON, NIP-04 and unknown NIP-44 versions
/// are refused before any parsing, at every length.
#[test]
fn opener_refuses_content_that_is_not_nip44_v2() {
    let p = || vec![Tag::public_key(manager().public_key())];
    let envelope = serde_json::to_string(&secret_request()).unwrap();
    assert!(envelope.len() > buzz_core::observer::NIP44_MIN_CONTENT_LEN);
    let nip04 = format!("{}?iv=AAAAAAAAAAAAAAAAAAAAAA==", "A".repeat(200));
    let v1 = format!("AQ{}", "A".repeat(200));
    for content in [
        r#"{"v":1,"op":"info","request_id":"r","payload":{}}"#,
        envelope.as_str(),
        nip04.as_str(),
        v1.as_str(),
        "",
    ] {
        let event = forged(&agent(), content, p());
        assert_eq!(
            open_request(&event, &manager()).unwrap_err(),
            WireError::NotCiphertext,
            "{content:.40}"
        );
    }
    let request = request_event(&secret_request()).id;
    let reply = forged(
        &manager(),
        &serde_json::to_string(&refusal()).unwrap(),
        vec![Tag::public_key(agent().public_key()), Tag::event(request)],
    );
    assert_eq!(
        open_reply(&reply, &agent(), &manager().public_key(), &request).unwrap_err(),
        WireError::NotCiphertext
    );
}

/// Confidentiality rule 4b: ciphertext addressed to the manager in the `p`
/// tag but encrypted to another key does not open.
#[test]
fn opener_refuses_content_encrypted_to_another_key() {
    let other = keys("44");
    let plaintext = serde_json::to_string(&secret_request()).unwrap();
    let ciphertext = nip44::encrypt(
        agent().secret_key(),
        &other.public_key(),
        &plaintext,
        nip44::Version::V2,
    )
    .unwrap();
    let event = forged(
        &agent(),
        &ciphertext,
        vec![Tag::public_key(manager().public_key())],
    );
    assert_eq!(
        open_request(&event, &manager()).unwrap_err(),
        WireError::Undecryptable
    );
}

#[test]
fn opener_refuses_events_for_someone_else() {
    let event = request_event(&secret_request());
    assert_eq!(
        open_request(&event, &keys("44")).unwrap_err(),
        WireError::WrongRecipient
    );
    let reply = reply_event(&event.id, &Reply::accepted("r"));
    let manager_pk = manager().public_key();
    assert_eq!(
        open_reply(&reply, &keys("44"), &manager_pk, &event.id).unwrap_err(),
        WireError::WrongRecipient
    );
    assert_eq!(
        open_reply(&reply, &agent(), &keys("44").public_key(), &event.id).unwrap_err(),
        WireError::WrongSender
    );
    let other_request = request_event(&Request::new(Op::Info, "r-2", json!({})));
    assert_eq!(
        open_reply(&reply, &agent(), &manager_pk, &other_request.id).unwrap_err(),
        WireError::WrongRequest
    );
}

#[test]
fn opener_refuses_tampered_events() {
    let event = request_event(&secret_request());
    let other = request_event(&Request::new(Op::Info, "r-2", json!({})));
    let mut json: Value = serde_json::to_value(&event).unwrap();
    let tampers: [(&str, Value); 4] = [
        ("content", json!(other.content)),
        ("created_at", json!(event.created_at.as_secs() + 1)),
        ("tags", json!([["p", manager().public_key().to_hex()]])),
        ("sig", json!(other.sig.to_string())),
    ];
    for (field, value) in tampers {
        let original = json[field].clone();
        json[field] = value;
        let tampered: Event = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(
            open_request(&tampered, &manager()).unwrap_err(),
            WireError::BadSignature,
            "{field}"
        );
        json[field] = original;
    }
    let wrong_kind = EventBuilder::new(Kind::Custom(1059), event.content.clone())
        .tags(event.tags.clone())
        .sign_with_keys(&agent())
        .unwrap();
    assert_eq!(
        open_request(&wrong_kind, &manager()).unwrap_err(),
        WireError::WrongKind
    );
}

/// Confidentiality rule 2: anything outside `p`, `e`, `auth` and
/// `expiration`, or a repeated tag, is refused even when the content is fine.
#[test]
fn opener_refuses_tags_outside_the_allowed_set() {
    let event = request_event(&secret_request());
    let manager_p = Tag::public_key(manager().public_key());
    let extra = [
        Tag::parse(["op", "deploy"]).unwrap(),
        Tag::parse(["h", "channel"]).unwrap(),
        manager_p.clone(),
        Tag::event(event.id),
        Tag::parse(["p", "not-hex"]).unwrap(),
        Tag::parse(["expiration", "soon"]).unwrap(),
    ];
    for tag in extra {
        let mut tags: Vec<Tag> = event.tags.iter().cloned().collect();
        tags.push(tag.clone());
        let forged = forged(&agent(), &event.content, tags);
        assert_eq!(
            open_request(&forged, &manager()).unwrap_err(),
            WireError::UnexpectedTag,
            "{:?}",
            tag.as_slice()
        );
    }
    let reply = reply_event(&event.id, &Reply::accepted("r"));
    let mut tags: Vec<Tag> = reply.tags.iter().cloned().collect();
    tags.push(buzz_sdk::nip_oa::parse_auth_tag(&auth_tag()).unwrap());
    let forged = forged(&manager(), &reply.content, tags);
    assert_eq!(
        open_reply(&forged, &agent(), &manager().public_key(), &event.id).unwrap_err(),
        WireError::UnexpectedTag
    );
}

#[test]
fn malformed_auth_tags_are_refused_when_building_and_opening() {
    let request = Request::new(Op::Info, "r", json!({}));
    assert_eq!(
        build_request(
            &agent(),
            &manager().public_key(),
            Some("synthetic-secret"),
            &request,
            now()
        )
        .unwrap_err(),
        WireError::MalformedAuthTag
    );
    let event = request_event(&request);
    let mut tags: Vec<Tag> = event
        .tags
        .iter()
        .filter(|tag| tag.as_slice()[0] != "auth")
        .cloned()
        .collect();
    tags.push(Tag::parse(["auth", "zz", "", "zz"]).unwrap());
    assert_eq!(
        open_request(&forged(&agent(), &event.content, tags), &manager()).unwrap_err(),
        WireError::MalformedAuthTag
    );
}

/// An unknown version or op still yields the request id, so the manager can
/// answer with a typed refusal instead of leaving the client to time out.
#[test]
fn unknown_version_and_op_are_refused_with_their_request_id() {
    let mut request = Request::new(Op::Info, "r-v2", json!({}));
    request.v = 2;
    assert_eq!(
        open_request(&request_event(&request), &manager()).unwrap_err(),
        WireError::UnsupportedVersion {
            version: 2,
            request_id: "r-v2".into()
        }
    );
    let sealed = |envelope: Value| {
        seal(
            &agent(),
            &manager().public_key(),
            &envelope,
            vec![Tag::public_key(manager().public_key())],
            now(),
        )
        .unwrap()
    };
    let unknown_op = sealed(json!({"v": 1, "op": "undeploy", "request_id": "r-op", "payload": {}}));
    assert_eq!(
        open_request(&unknown_op, &manager()).unwrap_err(),
        WireError::UnsupportedOp {
            request_id: "r-op".into()
        }
    );
    for malformed in [
        json!({"op": "info", "request_id": "r", "payload": {}}),
        json!({"v": 1, "op": "info", "payload": {}}),
        json!({"v": 1, "op": "info", "request_id": "", "payload": {}}),
        json!({"v": 1, "op": "info", "request_id": "has space", "payload": {}}),
        json!({"v": 1, "op": "info", "request_id": "r".repeat(MAX_REQUEST_ID_BYTES + 1), "payload": {}}),
        json!({"v": 1, "request_id": "r", "payload": {}}),
        json!({"v": 1, "op": "info", "request_id": "r"}),
        json!(["not", "an", "object"]),
    ] {
        assert_eq!(
            open_request(&sealed(malformed.clone()), &manager()).unwrap_err(),
            WireError::MalformedEnvelope,
            "{malformed}"
        );
    }
}

#[test]
fn freshness_allows_sixty_seconds_of_skew_and_honours_expiration() {
    let opened = open_request(&request_event(&secret_request()), &manager()).unwrap();
    let at = |offset: i64| Timestamp::from(now().as_secs().checked_add_signed(offset).unwrap());
    for (offset, fresh) in [
        (0, true),
        (60, true),
        (-60, true),
        (61, false),
        (-61, false),
    ] {
        assert_eq!(
            opened.check_fresh(at(offset)).is_ok(),
            fresh,
            "now {offset:+}s"
        );
        assert_eq!(
            check_created_at(now(), at(offset)).is_ok(),
            fresh,
            "{offset:+}s"
        );
    }
    let mut expired = opened.clone();
    expired.expiration = Some(at(-1));
    assert_eq!(expired.check_fresh(now()), Err(WireError::Stale));
    expired.expiration = Some(now());
    assert_eq!(expired.check_fresh(now()), Err(WireError::Stale));
}

#[test]
fn oversized_envelopes_are_refused_before_encryption() {
    let request = Request::new(
        Op::Deploy,
        "r",
        json!({"blob": "x".repeat(MAX_PLAINTEXT_BYTES)}),
    );
    assert_eq!(
        build_request(&agent(), &manager().public_key(), None, &request, now()).unwrap_err(),
        WireError::TooLarge
    );
}

/// Confidentiality rule 5: neither the envelopes' `Debug` nor any error's
/// `Display` carries payload content.
#[test]
fn debug_and_errors_never_show_payload_content() {
    let request = secret_request();
    let opened = open_request(&request_event(&request), &manager()).unwrap();
    let nsec = agent().secret_key().to_bech32().unwrap();
    for text in [
        format!("{request:?}"),
        format!("{opened:?}"),
        format!("{:?}", refusal()),
    ] {
        for needle in [nsec.as_str(), API_KEY, OAUTH_TOKEN, "session ended"] {
            assert!(!text.contains(needle), "{needle} in {text}");
        }
    }
    let error = WireError::UnsupportedOp {
        request_id: "secret-request-id".into(),
    };
    assert!(!error.to_string().contains("secret-request-id"));
    assert_eq!(error.label(), "unsupported_op");
}

#[test]
fn typed_request_preserves_exact_wire_envelope_and_rejects_unknown_fields() {
    let target_agent = agent().public_key();
    let relay = "wss://relay.example.invalid".to_owned();

    // AgentConfig: list / read / apply round-trip through NIP-44 and exact wire JSON.
    let list_req = TypedRequest::new(
        "ac-list",
        TypedPayload::AgentConfig(AgentConfigRequest::List(agent_settings::ListRequest {
            relay: relay.clone(),
        })),
    );
    let list_wire = serde_json::to_value(&list_req).unwrap();
    assert_eq!(
        list_wire,
        json!({
            "v": 1,
            "op": "agentconfig",
            "request_id": "ac-list",
            "payload": {"action": "list", "relay": relay},
        })
    );
    let event =
        build_typed_request(&owner(), &manager().public_key(), None, &list_req, now()).unwrap();
    let opened = open_request(&event, &manager()).unwrap();
    assert_eq!(opened.decode_typed().unwrap(), list_req);

    // Profile: strictly `{}` on the wire; unknown fields rejected.
    let profile_req = TypedRequest::new("prof-1", TypedPayload::Profile(ProfileRequest {}));
    assert_eq!(
        serde_json::to_value(&profile_req).unwrap(),
        json!({"v": 1, "op": "profile", "request_id": "prof-1", "payload": {}})
    );
    let bad_profile = Request::new(Op::Profile, "prof-bad", json!({"extra": true}));
    assert_eq!(
        bad_profile.decode_typed().unwrap_err(),
        WireError::MalformedEnvelope
    );

    // AgentConfig: unknown fields or missing required `model`/`effort` rejected.
    for bad_payload in [
        json!({"action": "list", "relay": relay, "namespace": "other"}),
        json!({"action": "read", "agent": target_agent, "relay": relay, "extra": 1}),
        json!({"action": "apply", "agent": target_agent, "relay": relay, "revision": "1",
               "settings": {"runtime": "codex", "effort": null, "instructions": ""}}),
        json!({"action": "delete", "relay": relay}),
    ] {
        let req = Request::new(Op::AgentConfig, "ac-bad", bad_payload.clone());
        assert_eq!(
            req.decode_typed().unwrap_err(),
            WireError::MalformedEnvelope,
            "{bad_payload}"
        );
    }

    // Enroll: distinguishes omitted, null (disconnect), and set `codex_login`, rejects extra keys,
    // and redacts secrets in Debug.
    let mut profile_map = serde_json::Map::new();
    profile_map.insert("developer".into(), json!("ada"));
    profile_map.insert("token".into(), json!(API_KEY));
    let disconnect = TypedRequest::new(
        "enroll-disc",
        TypedPayload::Enroll(EnrollRequest {
            profile: profile_map.clone(),
            codex_login: Some(None),
            paseo: None,
        }),
    );
    let disc_wire = serde_json::to_value(&disconnect).unwrap();
    assert_eq!(disc_wire["payload"]["codex_login"], Value::Null);
    assert!(disc_wire["payload"].get("paseo").is_none());
    let decoded_disc: TypedRequest = serde_json::from_value(disc_wire).unwrap();
    assert_eq!(decoded_disc, disconnect);

    let keep = TypedRequest::new(
        "enroll-keep",
        TypedPayload::Enroll(EnrollRequest {
            profile: profile_map,
            codex_login: None,
            paseo: Some(json!({"github_read_token": OAUTH_TOKEN})),
        }),
    );
    let keep_wire = serde_json::to_value(&keep).unwrap();
    assert!(keep_wire["payload"].get("codex_login").is_none());
    let decoded_keep: TypedRequest = serde_json::from_value(keep_wire).unwrap();
    assert_eq!(decoded_keep, keep);
    let dbg = format!("{keep:?}");
    assert!(!dbg.contains(API_KEY) && !dbg.contains(OAUTH_TOKEN));

    let bad_enroll = Request::new(
        Op::Enroll,
        "enroll-bad",
        json!({"profile": {"developer": "ada"}, "extra": 1}),
    );
    assert_eq!(
        bad_enroll.decode_typed().unwrap_err(),
        WireError::MalformedEnvelope
    );
}

#[test]
fn work_account_action_wire_tags_validation_and_redaction() {
    let account = format!("wa_{}", "a".repeat(26));
    let target_agent = agent().public_key();
    let cases = [
        (
            "list",
            WorkAccountAction::List(work_accounts::ListAccountsRequest { relay: None }),
        ),
        (
            "connect",
            WorkAccountAction::Connect(work_accounts::ConnectAccountRequest {
                revision: String::new(),
                provider: "claude".into(),
                alias: Some("Work A".into()),
                max_data_tier: None,
            }),
        ),
        (
            "enable_codex",
            WorkAccountAction::EnableCodex(work_accounts::AccountRevisionRequest {
                revision: "7".into(),
                account: account.clone(),
            }),
        ),
        (
            "set_token",
            WorkAccountAction::SetToken(work_accounts::SetTokenRequest {
                revision: "7".into(),
                account: account.clone(),
                token: Some("sk-ant-oat01-fixture_Token-1".into()),
            }),
        ),
        (
            "signin",
            WorkAccountAction::SignIn(work_accounts::SignInRequest {
                account: account.clone(),
                flow: Some(work_accounts::SignInFlow::Browser),
            }),
        ),
        (
            "signin_status",
            WorkAccountAction::SignInStatus(work_accounts::SignInAccountRequest {
                account: account.clone(),
            }),
        ),
        (
            "signin_code",
            WorkAccountAction::SignInCode(work_accounts::SignInCodeRequest {
                account: account.clone(),
                attempt: "pod-1".into(),
                code: "fixture-code#state".into(),
            }),
        ),
        (
            "signin_cancel",
            WorkAccountAction::SignInCancel(work_accounts::SignInCancelRequest {
                account: account.clone(),
                attempt: Some("pod-1".into()),
            }),
        ),
        (
            "renew",
            WorkAccountAction::Renew(work_accounts::SignInAccountRequest {
                account: account.clone(),
            }),
        ),
        (
            "discard",
            WorkAccountAction::Discard(work_accounts::AccountRevisionRequest {
                revision: "7".into(),
                account: account.clone(),
            }),
        ),
        (
            "set_model_policy",
            WorkAccountAction::SetModelPolicy(work_accounts::SetModelPolicyRequest {
                revision: "4".into(),
                policy: Some(work_accounts::ModelPolicy::defaults()),
            }),
        ),
        (
            "set_level",
            WorkAccountAction::SetLevel(work_accounts::SetLevelRequest {
                agent: target_agent,
                relay: "wss://relay.example.invalid".into(),
                revision: "9".into(),
                level: Some("deep".into()),
            }),
        ),
        (
            "set_default",
            WorkAccountAction::SetDefault(work_accounts::SetDefaultRoutingRequest {
                revision: String::new(),
                default: work_accounts::RoutingMode::Auto,
            }),
        ),
        (
            "set_mode",
            WorkAccountAction::SetMode(work_accounts::SetWorkerModeRequest {
                agent: target_agent,
                relay: "wss://relay.example.invalid".into(),
                revision: "9".into(),
                mode: work_accounts::WorkerRoutingSetting::Default,
            }),
        ),
    ];

    for (expected_action, action) in cases {
        assert!(action.valid(), "{expected_action}");
        let wire = serde_json::to_value(&action).unwrap();
        assert_eq!(wire["action"], expected_action);
        let decoded: WorkAccountAction = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(decoded, action, "{expected_action}");
        // Unknown fields must be rejected.
        let mut extra = wire;
        extra["unexpected_field"] = json!(true);
        assert!(
            serde_json::from_value::<WorkAccountAction>(extra).is_err(),
            "{expected_action}"
        );
    }

    // Secrets inside WorkAccountAction Debug must be redacted.
    let secret_token = WorkAccountAction::SetToken(work_accounts::SetTokenRequest {
        revision: "7".into(),
        account: account.clone(),
        token: Some("sk-ant-oat01-do-not-leak".into()),
    });
    assert!(!format!("{secret_token:?}").contains("do-not-leak"));
    let secret_code = WorkAccountAction::SignInCode(work_accounts::SignInCodeRequest {
        account,
        attempt: "pod-1".into(),
        code: "secret-auth-code#state".into(),
    });
    assert!(!format!("{secret_code:?}").contains("secret-auth-code"));
}

#[test]
fn manager_error_profile_and_swarm_responses_match_wire_contract() {
    // Golden refusal fixture decodes cleanly into ManagerError.
    let golden_refusal = refusal();
    let decoded = golden_refusal
        .decode_response::<serde_json::Value>()
        .unwrap();
    assert_eq!(
        decoded,
        ManagerResponse::Err(ManagerError::new(
            RefusalCode::SessionEnded,
            "session ended: stopped"
        ))
    );

    // ManagerError serializes with exact {ok: false, code, error} shape and rejects ok: true.
    let err = ManagerError::new(RefusalCode::SwarmNotFound, "swarm was not found");
    assert_eq!(
        err.to_value(),
        json!({"ok": false, "code": "swarm_not_found", "error": "swarm was not found"})
    );
    assert_eq!(serde_json::to_value(&err).unwrap(), err.to_value());
    assert!(serde_json::from_value::<ManagerError>(json!({"ok": true})).is_err());
    assert!(serde_json::from_value::<ManagerError>(json!({"ok": false, "code": ""})).is_err());
    assert!(serde_json::from_value::<ManagerError>(json!({"ok": false, "error": "x"})).is_err());

    let indet = ManagerError::indeterminate();
    assert_eq!(
        indet.to_value(),
        json!({"ok": false, "write_indeterminate": true})
    );
    assert_eq!(serde_json::to_value(&indet).unwrap(), indet.to_value());
    assert_eq!(
        serde_json::from_value::<ManagerError>(indet.to_value()).unwrap(),
        indet
    );

    // Indeterminate with code and error matches enroll.rs wire format in both directions.
    let indet_coded = ManagerError::indeterminate_with(
        RefusalCode::ProfileStoreFailed,
        "profile write could not be confirmed",
    );
    assert_eq!(
        indet_coded.to_value(),
        json!({
            "ok": false,
            "code": "profile_store_failed",
            "error": "profile write could not be confirmed",
            "write_indeterminate": true
        })
    );
    assert_eq!(
        serde_json::to_value(&indet_coded).unwrap(),
        indet_coded.to_value()
    );
    assert_eq!(
        serde_json::from_value::<ManagerError>(indet_coded.to_value()).unwrap(),
        indet_coded
    );

    // Unknown refusal codes from newer peers round-trip via RefusalCode::Unknown and map to "unknown" metric label.
    let future_wire = json!({
        "ok": false,
        "code": "future_peer_refusal_v2",
        "error": "upgrade required",
        "retryable": false
    });
    let future_err: ManagerError = serde_json::from_value(future_wire.clone()).unwrap();
    assert_eq!(
        future_err,
        ManagerError::Refused(RefusedError {
            code: RefusalCode::Unknown("future_peer_refusal_v2".into()),
            error: "upgrade required".into(),
            retryable: Some(false),
            resets_at: None,
            restoring: None,
        })
    );
    assert_eq!(
        future_err.code().map(RefusalCode::metric_label),
        Some("unknown")
    );
    assert_eq!(future_err.to_value(), future_wire);
    assert_eq!(serde_json::to_value(&future_err).unwrap(), future_wire);

    // RefusalCode enforces string-only serde and rejects empty strings.
    assert!(serde_json::from_str::<RefusalCode>(r#""""#).is_err());
    assert!(serde_json::from_str::<RefusalCode>("42").is_err());
    assert_eq!(
        serde_json::from_str::<RefusalCode>(r#""work_accounts_exhausted""#).unwrap(),
        RefusalCode::WorkAccountsExhausted
    );
    assert_eq!(
        serde_json::to_string(&RefusalCode::WorkAccountsExhausted).unwrap(),
        r#""work_accounts_exhausted""#
    );

    // ReplyStatus classifies ok, typed refusals, indeterminate writes, and uncoded errors.
    assert_eq!(
        ReplyStatus::from_value(&json!({"ok": true})),
        Some(ReplyStatus::Ok)
    );
    assert_eq!(
        ReplyStatus::from_value(&json!({"ok": false, "error": "plain failure"})),
        Some(ReplyStatus::UncodedError {
            error: "plain failure".into(),
        })
    );
    assert_eq!(
        ReplyStatus::from_value(&json!({
            "ok": false,
            "code": "work_accounts_exhausted",
            "error": "exhausted",
            "retryable": false,
            "resets_at": 1_700_000_000_u64
        })),
        Some(ReplyStatus::Refused(ManagerError::Refused(RefusedError {
            code: RefusalCode::WorkAccountsExhausted,
            error: "exhausted".into(),
            retryable: Some(false),
            resets_at: Some(1_700_000_000),
            restoring: None,
        })))
    );

    // ProfileResponse decodes full manager reply and redacts pairing password in Debug.
    let reply = Reply::done(
        "prof-1",
        json!({
            "ok": true,
            "developer": "ada",
            "version_id": "v-1",
            "paseo_enabled": true,
            "paseo_gateway_reserved": true,
            "codex_login_pending": false,
            "profile": {
                "developer": "ada",
                "github": {"login": "ada-l", "token": true},
                "models": ["claude_oauth_token"]
            },
            "paseo": {
                "password": "secret-pairing-password",
                "server_id": "srv_1",
                "offer_url": "https://app.paseo.sh/#offer=secret",
                "gateway_pubkey": "11".repeat(32)
            }
        }),
    );
    let ManagerResponse::Ok(profile) = reply.decode_response::<ProfileResponse>().unwrap() else {
        panic!("expected Ok(ProfileResponse)");
    };
    assert_eq!(profile.developer.as_deref(), Some("ada"));
    assert_eq!(profile.paseo_enabled, Some(true));
    let dbg = format!("{profile:?}");
    assert!(!dbg.contains("secret-pairing-password"));
    assert!(!dbg.contains("offer=secret"));

    // SwarmResponse variants serialize with ok: true and omit None optional fields.
    let list_reply = swarm::SwarmResponse::list(Vec::new(), None);

    // Reply::done_typed emits ok: true so responses without an `ok` field round-trip through decode_response.
    let empty_agents = agent_settings::AgentListResponse {
        agents: Vec::new(),
        truncated: false,
    };
    let typed_reply = Reply::done_typed("list-1", &empty_agents).unwrap();
    assert_eq!(
        typed_reply.response.as_ref().and_then(|v| v.get("ok")),
        Some(&json!(true))
    );
    assert_eq!(
        typed_reply
            .decode_response::<agent_settings::AgentListResponse>()
            .unwrap(),
        ManagerResponse::Ok(empty_agents)
    );
    assert_eq!(
        serde_json::to_value(&list_reply).unwrap(),
        json!({"ok": true, "swarms": []})
    );
    let paged = swarm::SwarmResponse::list(
        Vec::new(),
        Some("1700000000:11111111-2222-4333-8444-555555555555".into()),
    );
    assert_eq!(
        serde_json::to_value(&paged).unwrap(),
        json!({"ok": true, "swarms": [], "next_cursor": "1700000000:11111111-2222-4333-8444-555555555555"})
    );
}
