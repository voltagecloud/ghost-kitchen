#![cfg(unix)]

pub mod binaries;

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};

use axum::{
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::{json, Value};
use tokio::process::Command;
use uuid::Uuid;

// Keep the fixture PATH isolated, including the system tools on NixOS.
const SYSTEM_PATH: &str = "/usr/bin:/bin:/run/current-system/sw/bin";

#[tokio::test]
async fn a_fixture_build_outcome_reaches_the_reviewing_agent_as_a_signed_return() {
    let directory = tempfile::tempdir().unwrap();
    let status = directory.path().join("outcome.json");
    let intent = directory.path().join("intent.json");
    let worker_tool = directory.path().join("buzz-subagent");
    let job_id = "job-11111111111111111111111111111111";
    let revision = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let image_tool = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../voltage/images/buzz-agent/subagent.py");
    fs::write(
        &worker_tool,
        "#!/bin/sh\nexec python3 \"$FIXTURE_IMAGE_TOOL\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&worker_tool, fs::Permissions::from_mode(0o700)).unwrap();
    let aws = directory.path().join("aws");
    fs::write(
        &aws,
        r#"#!/bin/sh
set -eu
[ -z "${BUZZ_PRIVATE_KEY+x}${BUZZ_AUTH_TAG+x}" ]
[ "$1 $2" = "s3api get-object" ]
case "$6" in
  */intent.json) cp "$FIXTURE_JOB_ROOT/intent.json" "$9" ;;
  */outcome.json)
    if [ -f "$FIXTURE_JOB_ROOT/outcome.json" ]; then
      cp "$FIXTURE_JOB_ROOT/outcome.json" "$9"
    else
      printf '%s\n' '(404)' >&2
      exit 1
    fi ;;
  */cancel.json|*/submitted.json) printf '%s\n' '(404)' >&2; exit 1 ;;
  *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&aws, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(directory.path().join("namespace"), "fixture").unwrap();
    fs::write(directory.path().join("token"), "fixture-only").unwrap();
    fs::write(
        &intent,
        json!({"version":1,"job_id":job_id,"revision":revision}).to_string(),
    )
    .unwrap();

    let human = Keys::generate();
    let reviewer = Keys::generate();
    let worker = Keys::generate();
    let channel = Uuid::new_v4();
    let request = EventBuilder::new(Kind::Custom(9), "Build and review the fixture.")
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(reviewer.public_key()),
        ])
        .sign_with_keys(&human)
        .unwrap();
    let now = Timestamp::now().as_secs();
    let handoff = buzz_sdk::sharing::task::handoff(
        &request,
        reviewer.public_key(),
        worker.public_key(),
        "Run the fixture build.",
        now,
    )
    .unwrap()
    .sign_with_keys(&reviewer)
    .unwrap();
    let handoff_id = handoff.id;
    let writes = Arc::new(Mutex::new(Vec::<Event>::new()));
    let received = writes.clone();
    let claim_ready = Arc::new(AtomicBool::new(false));
    let claim_state = claim_ready.clone();
    let app = Router::new()
        .route(
            "/apis/extensions.agents.x-k8s.io/v1beta1/namespaces/fixture/sandboxclaims/{claim}",
            get(move || {
                let claim_state = claim_state.clone();
                async move {
                    if claim_state.load(Ordering::Relaxed) {
                        Json(json!({"metadata":{"labels":{"voltage.cloud/worker-task":job_id}}}))
                            .into_response()
                    } else {
                        StatusCode::NOT_FOUND.into_response()
                    }
                }
            }),
        )
        .route(
            "/query",
            post(move |Json(filters): Json<Vec<Value>>| {
                let handoff = handoff.clone();
                async move {
                    assert_eq!(filters[0]["ids"][0], handoff.id.to_hex());
                    Json(vec![handoff])
                }
            }),
        )
        .route(
            "/events",
            post(move |Json(event): Json<Event>| {
                let received = received.clone();
                async move {
                    event.verify().unwrap();
                    let id = event.id;
                    received.lock().unwrap().push(event);
                    Json(json!({"accepted":true, "event_id":id}))
                }
            }),
        );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&human, &worker.public_key(), "").unwrap();
    let run = || {
        let mut command = Command::new(binaries::buzz());
        command
            .env_clear()
            .env(
                "PATH",
                format!("{}:{SYSTEM_PATH}", directory.path().display()),
            )
            .env("FIXTURE_JOB_ROOT", directory.path())
            .env("FIXTURE_IMAGE_TOOL", &image_tool)
            .env("BUZZ_SUBAGENT_API", &relay)
            .env("BUZZ_SUBAGENT_CREDENTIALS", directory.path())
            .env("BUZZ_DEVELOPER_ID", "fixture")
            .env("BUZZ_CHECKPOINT_BUCKET", "fixture")
            .env("BUZZ_PRIVATE_KEY", worker.secret_key().to_secret_hex())
            .env("BUZZ_AUTH_TAG", &auth)
            .args([
                "--relay",
                &relay,
                "agents",
                "return",
                "--from",
                &handoff_id.to_hex(),
                "--job",
                job_id,
            ]);
        command
    };

    let unresolved = run().output().await.unwrap();
    assert!(!unresolved.status.success());
    assert!(String::from_utf8_lossy(&unresolved.stderr).contains("job outcome is unresolved"));
    assert!(writes.lock().unwrap().is_empty());
    claim_ready.store(true, Ordering::Relaxed);
    let pending = run().output().await.unwrap();
    assert!(!pending.status.success());
    assert!(String::from_utf8_lossy(&pending.stderr).contains("job is still pending"));
    assert!(writes.lock().unwrap().is_empty());

    let started = Instant::now();
    let build = Command::new("sh")
        .args(["-c", "printf private-fixture-output"])
        .output()
        .await
        .unwrap();
    assert!(build.status.success());
    fs::write(&status, json!({
        "version":1,"job_id":job_id,"state":"passed","revision":revision,"tested_revision":revision,
        "exit_code":build.status.code(),"elapsed_ms":started.elapsed().as_millis(),
        "summary":String::from_utf8_lossy(&build.stdout)
    }).to_string()).unwrap();
    let returned = run().output().await.unwrap();
    assert!(
        returned.status.success(),
        "{}",
        String::from_utf8_lossy(&returned.stderr)
    );
    let events = writes.lock().unwrap();
    assert_eq!(events.len(), 1);
    let result = &events[0];
    assert_eq!(result.pubkey, worker.public_key());
    assert_eq!(
        buzz_sdk::sharing::task::completion(result).unwrap(),
        Some((buzz_sdk::sharing::task::Completion::Reported, false))
    );
    assert_eq!(
        buzz_sdk::sharing::task::scope(result, reviewer.public_key(), now + 2)
            .unwrap()
            .root,
        request.id
    );
    assert_eq!(
        buzz_sdk::sharing::task::origin(result)
            .unwrap()
            .unwrap()
            .parent,
        handoff_id
    );
    let data: Value = serde_json::from_str(result.content.split_once('\n').unwrap().1).unwrap();
    assert_eq!(data["job_id"], job_id);
    assert_eq!(data["tested_revision"], revision);
    assert_eq!(data["state"], "passed");
    assert!(!result.content.contains("private-fixture-output"));
    server.abort();
}
