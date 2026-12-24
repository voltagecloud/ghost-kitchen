//! Exercise the production message commands against actual HTTP responses.
use std::sync::Arc;

use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
use nostr::Keys;
use serde_json::{json, Value};

use super::{prepare_message, SendMessageParams};
use crate::{client::BuzzClient, error::CliError};

type Response = Arc<dyn Fn(Value) -> (StatusCode, String) + Send + Sync>;

struct Fixture {
    client: BuzzClient,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn fixture(
    response: impl Fn(Value) -> (StatusCode, String) + Send + Sync + 'static,
) -> Fixture {
    let app = Router::new()
        .route(
            "/query",
            post(
                |State(response): State<Response>, Json(filter): Json<Value>| async move {
                    response(filter)
                },
            ),
        )
        .with_state(Arc::new(response) as Response);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Fixture {
        client: BuzzClient::new(url, Keys::generate(), None, None).unwrap(),
        task,
    }
}

fn params(mention: String) -> SendMessageParams {
    SendMessageParams {
        paseo_transcript: None,
        channel_id: "6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e".into(),
        content: "hello".into(),
        kind: None,
        reply_to: None,
        broadcast: false,
        files: vec![],
        mentions: vec![mention],
    }
}

#[tokio::test]
async fn exhausted_rate_limit_preserves_status_retry_hint_and_retryability() {
    let f = fixture(|_| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            json!({"error":"rate-limited: quota exceeded; retry in 0s"}).to_string(),
        )
    })
    .await;
    let error = prepare_message(&f.client, &params(Keys::generate().public_key().to_hex()))
        .await
        .unwrap_err();
    assert!(matches!(error, CliError::Relay { status: 429, .. }));
    assert!(error.to_string().contains("rate-limited"));
    assert!(crate::error::is_retryable_error(&error));
}

#[tokio::test]
async fn malformed_or_missing_membership_never_builds_a_message() {
    for body in ["[]", "{\"events\":[]}", "not-json"] {
        let f = fixture(move |_| (StatusCode::OK, body.into())).await;
        let error = prepare_message(&f.client, &params(Keys::generate().public_key().to_hex()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("mention preflight"));
        assert!(!crate::error::is_retryable_error(&error));
    }
}

#[tokio::test]
async fn membership_success_still_rejects_a_nonmember_mention() {
    let member = Keys::generate().public_key().to_hex();
    let f = fixture(move |_| (StatusCode::OK, json!([{"tags":[["p",member]]}]).to_string())).await;
    let error = prepare_message(&f.client, &params(Keys::generate().public_key().to_hex()))
        .await
        .unwrap_err();
    assert!(matches!(error, CliError::Usage(_)));
    assert!(error.to_string().contains("not channel members"));
}

#[tokio::test]
async fn member_profile_errors_preserve_the_relay_failure() {
    let member = Keys::generate().public_key().to_hex();
    let mut p = params(member.clone());
    p.content = "hello @Alice".into();
    let f = fixture(move |filter| {
        if filter[0]["kinds"] == json!([39002]) {
            (StatusCode::OK, json!([{"tags":[["p",member]]}]).to_string())
        } else {
            (StatusCode::FORBIDDEN, "profile access denied".into())
        }
    })
    .await;
    let error = prepare_message(&f.client, &p).await.unwrap_err();
    assert!(error.to_string().contains("profile access denied"));
    assert!(!crate::error::is_retryable_error(&error));
}

#[derive(clap::Parser)]
struct MessageArgs {
    #[command(subcommand)]
    command: crate::MessagesCmd,
}

#[tokio::test]
async fn search_scopes_matches_on_the_relay_and_preserves_unscoped_search() {
    use clap::Parser;
    const CHANNEL: &str = "11111111-2222-4333-8444-555555555555";
    for scoped in [true, false] {
        let f = fixture(move |filters| {
            let mut expected = json!([{
                "kinds": [9, 40002, 45001, 45003], "search": "rollout decision", "limit": 5
            }]);
            if scoped {
                expected[0]["#h"] = json!([CHANNEL]);
            }
            if filters != expected {
                return (StatusCode::BAD_REQUEST, "wrong search scope".into());
            }
            (
                StatusCode::OK,
                json!([{
                    "id": "a".repeat(64), "created_at": 123, "content": "old rollout decision",
                    "tags": [["h", CHANNEL]]
                }])
                .to_string(),
            )
        })
        .await;
        let mut args = vec![
            "messages",
            "search",
            "--query",
            "rollout decision",
            "--limit",
            "5",
        ];
        if scoped {
            args.extend(["--channel", CHANNEL]);
        }
        let cmd = MessageArgs::try_parse_from(args).unwrap().command;
        super::dispatch(cmd, &f.client, &crate::OutputFormat::Compact)
            .await
            .unwrap();
    }
    assert!(MessageArgs::try_parse_from([
        "messages",
        "search",
        "--channel",
        "invalid",
        "--query",
        "x"
    ])
    .is_err());
}

#[tokio::test]
async fn search_rejects_invalid_or_out_of_scope_results() {
    let expected = uuid::Uuid::from_u128(1);
    for body in [
        "invalid".to_owned(),
        json!([{"tags":[]}]).to_string(),
        json!([{"tags":[["h", expected]]}, {"tags":[["h", uuid::Uuid::nil()]]}]).to_string(),
    ] {
        let f = fixture(move |_| (StatusCode::OK, body.clone())).await;
        let err = super::cmd_search(
            &f.client,
            Some(expected),
            Some("decision"),
            None,
            None,
            Some(5),
            &crate::OutputFormat::Compact,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CliError::Other(_)));
    }
}

mod persona_history {
    use axum::http::StatusCode;
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
    use serde_json::{json, Value};

    use super::{fixture, Fixture};
    use crate::commands::messages::PersonaHistory;

    fn request(owner: &Keys) -> PersonaHistory {
        PersonaHistory {
            owner: owner.public_key(),
            channel: uuid::Uuid::new_v4(),
            start: "2026-07-01".parse().unwrap(),
            end: "2026-10-01".parse().unwrap(),
            persona: Some("tyr".into()),
        }
    }

    fn signed(keys: &Keys, at: u64, kind: u16, tag: [&str; 2], content: &str) -> Value {
        let event = EventBuilder::new(Kind::Custom(kind), content)
            .tags([Tag::parse(tag).unwrap()])
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(keys)
            .unwrap();
        json!(event)
    }

    fn assignment(owner: &Keys, agent: &Keys, time: u64) -> Value {
        signed(
            owner,
            time,
            30177,
            ["d", &agent.public_key().to_hex()],
            r#"{"persona_id":"tyr"}"#,
        )
    }

    async fn relay(request: &PersonaHistory, links: Vec<Value>, messages: Vec<Value>) -> Fixture {
        let owner = request.owner.to_hex();
        let channel = request.channel.to_string();
        fixture(move |filters| {
            let filter = &filters[0];
            assert_eq!(filter["consistency"], "strong");
            if filter["kinds"] == json!([5, 40003]) || filter["kinds"] == json!([5]) {
                if filter["kinds"] == json!([5, 40003]) {
                    assert_eq!(filter["#h"], json!([channel]));
                } else {
                    assert!(filter.get("#h").is_none());
                }
                assert!(!filter["#e"].as_array().unwrap().is_empty());
                assert!(filter.get("until").is_none());
                return (StatusCode::OK, "[]".into());
            }
            if filter["kinds"] == json!([44201]) {
                assert_eq!(filter["#h"], json!([channel]));
                assert_eq!(filter["#p"].as_array().unwrap().len(), 1);
                return (StatusCode::OK, "[]".into());
            }
            let rows = if filter["kinds"] == json!([30177]) {
                assert_eq!(filter["authors"], json!([owner]));
                &links
            } else {
                assert!(!links.is_empty());
                assert_eq!(filter["#h"], json!([channel]));
                assert_eq!(filter["since"], 1782864000);
                assert_eq!(filter["until"], 1790812799);
                assert_eq!(filter["authors"].as_array().unwrap().len(), links.len());
                &messages
            };
            (StatusCode::OK, json!(rows).to_string())
        })
        .await
    }

    #[tokio::test]
    async fn combines_instances_once_within_the_quarter_and_current_assignment() {
        let (owner, first, second) = (Keys::generate(), Keys::generate(), Keys::generate());
        let req = request(&owner);
        let channel = req.channel.to_string();
        let message = |agent, time, text: &str| signed(agent, time, 9, ["h", &channel], text);
        let start = 1782864000;
        let end = 1790812800;
        let initial = message(&first, start, "initial");
        let last = message(&second, end - 1, "last");
        let server = relay(
            &req,
            vec![
                assignment(&owner, &first, start - 10),
                assignment(&owner, &second, start + 5),
            ],
            vec![
                last.clone(),
                message(&first, end, "future"),
                message(&first, start - 1, "past"),
                message(&second, start + 4, "old role"),
                message(&second, start + 5, "ambiguous"),
                initial.clone(),
                initial.clone(),
            ],
        )
        .await;
        let report = req.read(&server.client).await.unwrap();
        let rows = report["messages"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["event_id"], initial["id"]);
        assert_eq!(rows[1]["event_id"], last["id"]);
        assert_eq!(rows[1]["persona"], "tyr");
    }

    #[tokio::test]
    async fn named_channel_owner_edit_after_the_quarter_removes_lesson_and_excerpt() {
        let (owner, agent) = (Keys::generate(), Keys::generate());
        let req = request(&owner);
        let channel = req.channel.to_string();
        let link = assignment(&owner, &agent, 1);
        let original = signed(
            &agent,
            1782864000,
            9,
            ["h", &channel],
            "Always test the rollback before deploying a migration.",
        );
        let edit = EventBuilder::new(Kind::Custom(40003), "withdrawn")
            .tags([
                Tag::parse(["h", &channel]).unwrap(),
                Tag::parse(["e", original["id"].as_str().unwrap()]).unwrap(),
            ])
            .custom_created_at(Timestamp::from(1790812801u64))
            .sign_with_keys(&owner)
            .unwrap();
        let before = relay(&req, vec![link.clone()], vec![original.clone()]).await;
        let report = req.read(&before.client).await.unwrap();
        assert_eq!(report["proposed_lessons"].as_array().unwrap().len(), 1);
        let after = fixture(move |filters| {
            let filter = &filters[0];
            let named = filter["#h"] == json!([channel]);
            let rows = match filter["kinds"][0].as_u64().unwrap() {
                30177 => json!([link]),
                9 => json!([original]),
                5 if named
                    && filter["kinds"] == json!([5, 40003])
                    && filter.get("until").is_none() =>
                {
                    json!([edit])
                }
                _ => json!([]),
            };
            (StatusCode::OK, rows.to_string())
        })
        .await;
        let report = req.read(&after.client).await.unwrap();
        assert_eq!(report["messages"], json!([]));
        assert_eq!(report["proposed_lessons"], json!([]));
    }

    #[tokio::test]
    async fn rejects_wrong_channel_author_owner_and_modified_content() {
        let (owner, agent, other) = (Keys::generate(), Keys::generate(), Keys::generate());
        let req = request(&owner);
        let channel = req.channel.to_string();
        let mut forged = signed(&agent, 1782864000, 9, ["h", &channel], "real");
        forged["content"] = json!("fake");
        for row in [
            forged,
            signed(
                &agent,
                1782864000,
                9,
                ["h", &uuid::Uuid::new_v4().to_string()],
                "elsewhere",
            ),
            signed(&other, 1782864000, 9, ["h", &channel], "unrelated"),
        ] {
            let server = relay(&req, vec![assignment(&owner, &agent, 1)], vec![row]).await;
            assert!(req.read(&server.client).await.is_err());
        }
        let server = relay(&req, vec![assignment(&other, &agent, 1)], vec![]).await;
        assert!(req.read(&server.client).await.is_err());
    }

    #[tokio::test]
    async fn no_matching_persona_never_queries_all_authors() {
        let owner = Keys::generate();
        let mut req = request(&owner);
        req.persona = Some("other".into());
        let server = relay(&req, vec![assignment(&owner, &Keys::generate(), 1)], vec![]).await;
        assert_eq!(
            req.read(&server.client).await.unwrap()["messages"],
            json!([])
        );
    }

    #[tokio::test]
    async fn retired_instance_keeps_one_outcome_without_private_updates() {
        use buzz_sdk::transcript::{
            build_agent_session_transcript, encrypt_part, TranscriptEnvelope, TranscriptPayload,
            TurnPersona,
        };
        use nostr::EventId;
        let (owner, agent) = (Keys::generate(), Keys::generate());
        let foreign = Keys::generate();
        let profile = |keys: &Keys, owner: &Keys| {
            use buzz_sdk::nip_oa::{compute_auth_tag, parse_auth_tag};
            let auth = compute_auth_tag(owner, &keys.public_key(), "").unwrap();
            EventBuilder::new(Kind::Metadata, "{}")
                .tag(parse_auth_tag(&auth).unwrap())
                .sign_with_keys(keys)
                .unwrap()
        };
        let profiles = json!([
            profile(&agent, &owner),
            profile(&foreign, &Keys::generate())
        ]);
        let expected = agent.public_key();
        let req = request(&owner);
        let channel = req.channel;
        let server = fixture(move |filters| {
            let filter = &filters[0];
            if filter["kinds"] == json!([30177]) {
                return (StatusCode::OK, "[]".into());
            }
            if filter["kinds"] == json!([0]) {
                assert_eq!(filter["authors"].as_array().unwrap().len(), 2);
                assert_eq!(filter["consistency"], "strong");
                return (StatusCode::OK, profiles.to_string());
            }
            assert_eq!(filter["kinds"], json!([44201]));
            let recipient = nostr::PublicKey::from_hex(filter["#p"][0].as_str().unwrap()).unwrap();
            let thread_root = EventId::from_hex(&"ab".repeat(32)).unwrap();
            let payload = TranscriptPayload {
                persona: Some(TurnPersona {
                    owner: owner.public_key(),
                    persona_id: "tyr".into(),
                    assignment_event: EventId::from_hex(&"cd".repeat(32)).unwrap(),
                    definition_event: None,
                }),
                triggering_event_ids: vec![],
                v: 1,
                turn_id: "turn-1".into(),
                turn_seq: 1,
                thread_root: thread_root.to_hex(),
                started_at: "2026-08-01T00:00:00Z".into(),
                ended_at: "2026-08-01T00:01:00Z".into(),
                stop_reason: "error".into(),
                usage: None,
                context: None,
                workspace: vec![],
                omitted: 0,
                updates: vec![
                    json!({"sessionUpdate":"tool_call","title":"private-text","toolCallId":"a"}),
                ],
            };
            // Both signers claim the same owner in their encrypted payloads.
            let parts: Vec<_> = [&agent, &foreign]
                .into_iter()
                .flat_map(|signer| (0..2).map(move |index| (signer, index)))
                .map(|(signer, part_index)| {
                    let envelope = TranscriptEnvelope {
                        recipient,
                        thread_root,
                        channel,
                        turn_id: payload.turn_id.clone(),
                        part_index,
                        part_count: 2,
                    };
                    let content = encrypt_part(signer, &recipient, &payload).unwrap();
                    build_agent_session_transcript(&envelope, &content)
                        .unwrap()
                        .custom_created_at(Timestamp::from(1785542460u64))
                        .sign_with_keys(signer)
                        .unwrap()
                })
                .collect();
            (StatusCode::OK, json!(parts).to_string())
        })
        .await;
        let report = req.read(&server.client).await.unwrap();
        assert_eq!(report["turns"].as_array().unwrap().len(), 1);
        assert_eq!(report["excluded_transcript_parts"], 2);
        assert_eq!(report["turns"][0]["author"], expected.to_hex());
        assert_eq!(report["turns"][0]["stop_reason"], "error");
        assert_eq!(report["turns"][0]["persona"], "tyr");
        assert!(!report.to_string().contains("private-text"));
    }
}
