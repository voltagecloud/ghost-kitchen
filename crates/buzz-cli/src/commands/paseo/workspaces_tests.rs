use super::*;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

fn record(keys: &Keys, slug: &str, time: u64, sources: &[String]) -> Event {
    let mut tags = vec![
        vec!["d".into(), slug.into()],
        vec!["buzz-paseo".into(), "workspace".into()],
        vec!["buzz-channel".into(), Uuid::nil().to_string()],
    ];
    tags.extend(
        sources
            .iter()
            .map(|s| vec!["buzz-source".into(), s.clone()]),
    );
    signed(keys, tags, time)
}
fn signed(keys: &Keys, tags: Vec<Vec<String>>, time: u64) -> Event {
    EventBuilder::new(Kind::Custom(KIND_PROJECT as u16), "")
        .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
        .custom_created_at(Timestamp::from(time))
        .sign_with_keys(keys)
        .unwrap()
}
fn metadata(kind: &str, archived: bool) -> Vec<Value> {
    vec![
        json!({"kind":39000,"tags":[["d",Uuid::nil().to_string()],["t",kind],["archived",archived.to_string()]]}),
    ]
}
fn change(keys: &Keys, event: &Event, key: &str, values: &[Vec<&str>]) -> Event {
    let mut tags: Vec<Vec<String>> = event
        .tags
        .iter()
        .filter(|t| t.as_slice()[0] != key)
        .map(|t| t.as_slice().to_vec())
        .collect();
    tags.extend(
        values
            .iter()
            .map(|v| v.iter().map(|s| s.to_string()).collect()),
    );
    signed(keys, tags, event.created_at.as_secs() + 1)
}
#[test]
fn rootless_shared_channels_and_visibility() {
    let key = Keys::generate();
    let a = record(&key, "a", 2, &[]);
    let b = change(
        &key,
        &record(&key, "b", 1, &[]),
        "buzz-visibility",
        &[vec!["buzz-visibility", "unlisted"]],
    );
    let selection = select(key.public_key(), &[b, a], &metadata("stream", false));
    assert_eq!(
        selection
            .workspaces
            .iter()
            .map(|w| w.slug.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert!(selection.skipped.is_empty());
}
#[test]
fn channel_allowlist() {
    let key = Keys::generate();
    let event = record(&key, "x", 1, &[]);
    for (kind, archived, count) in [
        ("stream", false, 1),
        ("forum", false, 1),
        ("dm", false, 0),
        ("system", false, 0),
        ("unknown", false, 0),
        ("stream", true, 0),
    ] {
        assert_eq!(
            select(
                key.public_key(),
                std::slice::from_ref(&event),
                &metadata(kind, archived)
            )
            .workspaces
            .len(),
            count
        );
    }
    assert!(select(key.public_key(), &[event], &[])
        .workspaces
        .is_empty());
}
#[test]
fn archived_channel_workspaces_are_reported_apart_and_take_no_slot() {
    let key = Keys::generate();
    let (archived, active) = (Uuid::new_v4(), Uuid::new_v4());
    let on = |slug: &str, time: u64, channel: Uuid| {
        change(
            &key,
            &record(&key, slug, time, &[]),
            "buzz-channel",
            &[vec!["buzz-channel", &channel.to_string()]],
        )
    };
    let meta = |channel: Uuid, name: &str, archived: &str| json!({"kind":39000,"tags":[["d",channel.to_string()],["name",name],["t","forum"],["archived",archived]]});
    let mut events = vec![on("old", 1, archived), on("new", 5, archived)];
    // A full set of active workspaces: the archived ones do not count.
    events.extend((0..MAX_WORKSPACES as u64).map(|i| on(&format!("w{i}"), 10 + i, active)));
    // Invalid for another reason too: never listed as archived.
    events.push(change(
        &key,
        &on("bad", 3, archived),
        "buzz-source",
        &[vec!["buzz-source", "http://example.com"]],
    ));
    let metadata = [
        meta(archived, "old-team", "true"),
        meta(active, "team", "false"),
    ];
    let selection = select(key.public_key(), &events, &metadata);
    assert_eq!(selection.workspaces.len(), MAX_WORKSPACES);
    let listed: Vec<_> = selection
        .on_archived_channels
        .iter()
        .map(|w| (w.workspace.slug.as_str(), w.channel_name.as_str()))
        .collect();
    assert_eq!(listed, [("new", "old-team"), ("old", "old-team")]);
    assert_eq!(selection.on_archived_channels[0].workspace.directory, "new");
    // The daemon's view is unchanged: each is still a skipped record.
    for slug in ["new", "old", "bad"] {
        assert!(selection.skipped.iter().any(|s| s.slug == slug), "{slug}");
    }
    // Unarchived, they are active again.
    let metadata = [meta(archived, "old-team", "false")];
    let selection = select(key.public_key(), &events[..2], &metadata);
    assert_eq!(selection.workspaces.len(), 2);
    assert!(selection.on_archived_channels.is_empty());
}
#[test]
fn signature_owner_marker_and_replacement_validation() {
    let key = Keys::generate();
    let event = record(&key, "x", 1, &[]);
    let meta = metadata("stream", false);
    assert!(select(
        Keys::generate().public_key(),
        std::slice::from_ref(&event),
        &meta
    )
    .workspaces
    .is_empty());
    let mut invalid = event.clone();
    invalid.content = "tampered".into();
    assert!(select(key.public_key(), &[invalid], &meta)
        .workspaces
        .is_empty());
    for (tag, values) in [
        ("buzz-paseo", vec![]),
        (
            "buzz-paseo",
            vec![
                vec!["buzz-paseo", "workspace"],
                vec!["buzz-paseo", "workspace"],
            ],
        ),
        ("buzz-paseo", vec![vec!["buzz-paseo", "wrong"]]),
        ("buzz-channel", vec![]),
        ("buzz-channel", vec![vec!["buzz-channel", "bad"]]),
        (
            "buzz-channel",
            vec![
                vec!["buzz-channel", "00000000-0000-0000-0000-000000000000"],
                vec!["buzz-channel", "00000000-0000-0000-0000-000000000000"],
            ],
        ),
        ("auth", vec![vec!["auth", "owner"]]),
        ("d", vec![vec!["d", ""]]),
    ] {
        let bad = change(&key, &event, tag, &values);
        let values = if tag == "d" {
            vec![bad]
        } else {
            vec![event.clone(), bad]
        };
        assert!(
            select(key.public_key(), &values, &meta)
                .workspaces
                .is_empty(),
            "{tag}"
        );
    }
}
#[test]
fn source_rules_and_caps_with_overlap() {
    for source in [
        "http://github.com/o/r",
        "https://github.com/o/r/",
        "https://github.com/o/r?x",
        "https://github.com/o/..",
        "https://github.com/o/r#x",
        "https://user@github.com/o/r",
        "https://github.com/o/%2e",
        "https://github.com/o/r/extra",
    ] {
        assert!(validate_source(source).is_err(), "{source}");
    }
    assert!(validate_source(&format!("https://github.com/o/{}", "x".repeat(256))).is_err());
    let key = Keys::generate();
    let sources: Vec<_> = (0..65)
        .map(|i| format!("https://github.com/o/r{i}"))
        .collect();
    let mut events: Vec<_> = (0..4)
        .map(|i| {
            record(
                &key,
                &format!("w{i}"),
                100 - i as u64,
                &sources[i * 16..(i + 1) * 16],
            )
        })
        .collect();
    events.push(record(&key, "overlap", 90, &sources[..16]));
    events.push(record(&key, "overflow", 89, &sources[60..]));
    events.push(record(&key, "seventeen", 88, &sources[..17]));
    let selection = select(key.public_key(), &events, &metadata("stream", false));
    assert_eq!(selection.workspaces.len(), 5);
    assert_eq!(selection.skipped.len(), 2);
    let events: Vec<_> = (0..34)
        .rev()
        .map(|i| record(&key, &format!("w{i:02}"), 1, &[]))
        .collect();
    let selection = select(key.public_key(), &events, &metadata("stream", false));
    assert_eq!(selection.workspaces.len(), 32);
    assert_eq!(selection.workspaces[31].slug, "w31");
}
#[test]
fn directory_grammar_and_forced_collision() {
    for slug in ["x", "0", "a.b_c-d", &"a".repeat(64)] {
        assert_eq!(directory_name(slug), slug);
    }
    for slug in ["", "_x", "Upper", "../x", ".", "..", "é", &"a".repeat(65)] {
        let hashed = directory_name(slug);
        assert!(hashed.starts_with('_'));
        assert_eq!(hashed.len(), 17);
        assert_ne!(directory_name(&hashed), hashed);
    }
    let key = Keys::generate();
    let events = vec![record(&key, "a", 1, &[]), record(&key, "b", 2, &[])];
    let selection = select_with_directory(
        key.public_key(),
        &[],
        &events,
        &metadata("stream", false),
        |_| "collision".into(),
    );
    assert!(selection.workspaces.is_empty());
    assert_eq!(selection.skipped.len(), 2);
}

#[tokio::test]
async fn load_normalizes_channel_uuid_and_uses_strong_reads() {
    use axum::{routing::post, Json, Router};
    let key = Keys::generate();
    let event = change(
        &key,
        &record(&key, "x", 1, &[]),
        "buzz-channel",
        &[vec!["buzz-channel", "00000000000000000000000000000000"]],
    );
    let app = Router::new().route(
        "/query",
        post(move |Json(filters): Json<Value>| {
            let event = event.clone();
            async move {
                assert_eq!(filters[0]["consistency"], "strong");
                if filters[0]["kinds"][0] == buzz_core::kind::KIND_AGENT_GATEWAY_DELEGATION {
                    // The owner also reads its live gateways' workspaces; none here.
                    Json(json!([]))
                } else if filters[0]["kinds"][0] == KIND_PROJECT {
                    Json(json!([event]))
                } else {
                    assert_eq!(filters[0]["#d"], json!([Uuid::nil().to_string()]));
                    Json(json!(metadata("stream", false)))
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BuzzClient::new(url, key.clone(), None, None).unwrap();
    assert_eq!(
        load(&client, key.public_key())
            .await
            .unwrap()
            .workspaces
            .len(),
        1
    );
    server.abort();
}

#[test]
fn channel_labels_do_not_change_the_first_type_tag() {
    let key = Keys::generate();
    let event = record(&key, "labeled", 1, &[]);
    let mut meta = metadata("stream", false);
    meta[0]["tags"]
        .as_array_mut()
        .unwrap()
        .push(json!(["t", "urgent"]));
    assert_eq!(
        select(key.public_key(), &[event], &meta).workspaces.len(),
        1
    );
}

#[test]
fn metadata_ids_normalize_deduplicate_and_sort() {
    let keys = Keys::generate();
    let base = record(&keys, "x", 1, &[]);
    let ids = [
        "FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
        "00000000-0000-0000-0000-000000000000",
        "ffffffffffffffffffffffffffffffff",
        "invalid",
    ];
    let mut events: Vec<_> = ids
        .iter()
        .map(|id| change(&keys, &base, "buzz-channel", &[vec!["buzz-channel", id]]))
        .collect();
    events.push(change(&keys, &base, "buzz-channel", &[]));
    assert_eq!(
        metadata_ids(&events),
        [
            "00000000-0000-0000-0000-000000000000",
            "ffffffff-ffff-ffff-ffff-ffffffffffff"
        ]
    );
    assert!(metadata_ids(&[]).is_empty());
}

#[test]
fn reader_retains_hash_fallback_for_external_slugs() {
    let keys = Keys::generate();
    let event = record(&keys, "Payments Review", 1, &[]);
    let selection = select(keys.public_key(), &[event], &metadata("stream", false));
    assert!(selection.skipped.is_empty());
    assert_eq!(selection.workspaces.len(), 1);
    assert_eq!(
        selection.workspaces[0].directory,
        directory_name("Payments Review")
    );
    assert!(selection.workspaces[0].directory.starts_with('_'));
}

/// Ghost Kitchen Setup reads these skip reasons from `workspace list` stderr to say
/// that older workspaces are hidden (`voltage/paseo-setup/server/workspaces.ts`).
#[test]
fn cap_reasons_match_the_shared_plugin_fixture() {
    let rules: Value = serde_json::from_str(include_str!(
        "../../../../../test-fixtures/paseo-workspace-rules.json"
    ))
    .unwrap();
    let key = Keys::generate();
    let events: Vec<_> = (0..33)
        .map(|i| record(&key, &format!("w{i}"), 100 + i, &[]))
        .collect();
    let selection = select(key.public_key(), &events, &metadata("stream", false));
    assert_eq!(selection.skipped.len(), 1);
    assert_eq!(selection.skipped[0].slug, "w0", "the oldest is skipped");
    assert_eq!(
        selection.skipped[0].reason,
        rules["capReasons"]["workspaces"].as_str().unwrap()
    );
    let sources: Vec<String> = (0..65)
        .map(|i| format!("https://github.com/o/r{i}"))
        .collect();
    let events: Vec<_> = sources
        .chunks(16)
        .enumerate()
        .map(|(i, chunk)| record(&key, &format!("s{i}"), 100 + i as u64, chunk))
        .collect();
    let selection = select(key.public_key(), &events, &metadata("stream", false));
    assert_eq!(selection.skipped.len(), 1);
    assert_eq!(selection.skipped[0].slug, "s0", "the oldest is skipped");
    assert_eq!(
        selection.skipped[0].reason,
        rules["capReasons"]["sources"].as_str().unwrap()
    );
}

fn delegated(gateway: &Keys, owner: &PublicKey, slug: &str, time: u64) -> Event {
    let mut tags: Vec<Vec<String>> = record(gateway, slug, time, &[])
        .tags
        .iter()
        .map(|t| t.as_slice().to_vec())
        .collect();
    tags.push(vec!["buzz-owner".into(), owner.to_hex()]);
    signed(gateway, tags, time)
}

#[test]
fn only_a_trusted_gateway_naming_the_owner_adds_a_workspace() {
    let owner = Keys::generate();
    let gateway = Keys::generate();
    let other = Keys::generate();
    let meta = metadata("stream", false);
    let created = delegated(&gateway, &owner.public_key(), "team", 1);
    let trusted = [gateway.public_key()];

    let selection = select_with_gateways(
        owner.public_key(),
        &trusted,
        std::slice::from_ref(&created),
        &meta,
    );
    let [workspace] = selection.workspaces.as_slice() else {
        panic!("{:?}", selection.skipped);
    };
    assert_eq!(workspace.owner, owner.public_key());
    assert_eq!(workspace.signer, gateway.public_key());
    assert_eq!(workspace.directory, "team");

    // Untrusted signer, another owner, a missing or repeated owner tag, and
    // an owner record claiming delegation are all skipped.
    let for_other = delegated(&gateway, &other.public_key(), "a", 1);
    let untagged = record(&gateway, "b", 1, &[]);
    let repeated = change(
        &gateway,
        &created,
        "buzz-owner",
        &[
            vec!["buzz-owner", &owner.public_key().to_hex()],
            vec!["buzz-owner", &owner.public_key().to_hex()],
        ],
    );
    let claimed = delegated(&owner, &owner.public_key(), "c", 1);
    for event in [&for_other, &untagged, &repeated, &claimed] {
        let selection = select_with_gateways(
            owner.public_key(),
            &trusted,
            std::slice::from_ref(event),
            &meta,
        );
        assert!(selection.workspaces.is_empty(), "{event:?}");
    }
    assert!(
        select(owner.public_key(), std::slice::from_ref(&created), &meta)
            .workspaces
            .is_empty()
    );

    // The owner's workspace and the gateway's under one slug share a
    // directory, so neither is used.
    let mine = record(&owner, "team", 2, &[]);
    let selection = select_with_gateways(owner.public_key(), &trusted, &[mine, created], &meta);
    assert!(selection.workspaces.is_empty());
    assert!(selection
        .skipped
        .iter()
        .all(|skipped| skipped.reason == "directory collision"));
}

#[test]
fn granted_gateways_keep_trust_after_a_grant_lapses_or_is_revoked() {
    use buzz_sdk::gateway::Delegation;
    let owner = Keys::generate();
    let (live, expired, revoked) = (Keys::generate(), Keys::generate(), Keys::generate());
    let now = Timestamp::now().as_secs();
    let grant = |gateway: &Keys, created_at: u64| {
        Delegation::grant(gateway.public_key(), created_at + 3_600, created_at)
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap()
    };
    let revocation = Delegation::revoke(revoked.public_key(), now)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    // A stranger's grant and a non-grant event naming a gateway are not trust.
    let stranger = Keys::generate();
    let foreign = Delegation::grant(stranger.public_key(), now + 3_600, now)
        .unwrap()
        .sign_with_keys(&stranger)
        .unwrap();
    let not_a_grant = delegated(&owner, &stranger.public_key(), "x", now);
    let heads = [
        grant(&live, now),
        grant(&expired, now - 7_200),
        revocation,
        foreign,
        not_a_grant,
    ];

    let mut expected = vec![
        live.public_key(),
        expired.public_key(),
        revoked.public_key(),
    ];
    expected.sort_by_key(PublicKey::to_hex);
    let gateways = granted_gateways(owner.public_key(), &heads);
    assert_eq!(gateways, expected);

    // The owner still lists what the expired and revoked gateways created.
    let meta = metadata("stream", false);
    let created = [
        delegated(&expired, &owner.public_key(), "old", 1),
        delegated(&revoked, &owner.public_key(), "gone", 1),
        delegated(&stranger, &owner.public_key(), "forged", 1),
    ];
    let selection = select_with_gateways(owner.public_key(), &gateways, &created, &meta);
    let mut slugs: Vec<_> = selection
        .workspaces
        .iter()
        .map(|w| w.slug.as_str())
        .collect();
    slugs.sort_unstable();
    assert_eq!(slugs, ["gone", "old"]);
}
