use super::tests::{decode_secret_val, TestFixture};
use super::*;
use buzz_backend_kubernetes::sandbox_fake;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn direct_job_body(
    agent_hex: &str,
    channel_id: Uuid,
    thread_root: &str,
    run: &str,
    session: &str,
    attempt: &str,
    ingest_token: &str,
) -> Value {
    json!({
        "developer": "dev",
        "agent_pubkey": agent_hex,
        "channel_id": channel_id,
        "thread_root": thread_root,
        "job_events": {
            "scope": {
                "kitchen": "kitchen-1",
                "run": run,
                "session": session,
                "attempt": attempt,
                "project": "ghost-kitchen"
            },
            "repository": "voltagecloud/ghost-kitchen",
            "ingest_url": "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
            "ingest_token": ingest_token
        }
    })
}

fn tombstone_sandbox(
    state: &sandbox_fake::Shared,
    sandbox_name: &str,
    checkpoint_key: Option<&str>,
    checkpoint_source: Option<&str>,
) -> String {
    let mut state = state.lock().unwrap();
    let sb = state.sandboxes.get_mut(sandbox_name).unwrap();
    sb["spec"]["operatingMode"] = json!("Suspended");
    let annotations = sb["metadata"]["annotations"].as_object_mut().unwrap();
    let gen = annotations["sandbox.voltage.cloud/generation"]
        .as_str()
        .unwrap()
        .to_owned();
    annotations.insert("sandbox.voltage.cloud/lifecycle".into(), json!("ended"));
    annotations.insert("sandbox.voltage.cloud/ended-reason".into(), json!("lost"));
    annotations.insert(
        "sandbox.voltage.cloud/ended-at".into(),
        json!("2027-01-01T19:00:00Z"),
    );
    if let Some(key) = checkpoint_key {
        annotations.insert("sandbox.voltage.cloud/checkpoint".into(), json!(key));
    }
    if let Some(source) = checkpoint_source {
        annotations.insert(
            "sandbox.voltage.cloud/checkpoint-source".into(),
            json!(source),
        );
    }
    state.pods.remove(sandbox_name);
    gen
}

/// Synthetic `aws s3api` shim backed by a local directory for real
/// `checkpoint.py` save + restore-once verification with zero live services.
const FAKE_AWS_SCRIPT: &str = r#"#!/usr/bin/env python3
import base64, hashlib, json, os, shutil, sys
from pathlib import Path

store = Path(os.environ['FAKE_S3_DIR'])
args = sys.argv[1:]
if len(args) < 2 or args[0] != 's3api' or args[1] not in ('put-object', 'head-object', 'get-object'):
    sys.exit(2)
op = args[1]

def arg(flag):
    idx = args.index(flag)
    return args[idx + 1]

bucket = arg('--bucket')
key = arg('--key')
target = store / bucket / key
meta = store / bucket / (key + '.meta.json')

if op == 'put-object':
    body = Path(arg('--body'))
    checksum = arg('--checksum-sha256')
    if target.exists():
        sys.exit(1)
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(body, target)
    actual = base64.b64encode(hashlib.sha256(target.read_bytes()).digest()).decode()
    if actual != checksum:
        sys.exit(1)
    meta.write_text(json.dumps({'ChecksumSHA256': actual, 'ContentLength': target.stat().st_size}))
    print(json.dumps({'ETag': '"fake"'}))
elif op == 'head-object':
    if not meta.exists():
        sys.exit(1)
    print(meta.read_text())
elif op == 'get-object':
    dest = Path(args[-1])
    if not target.exists():
        sys.exit(1)
    shutil.copyfile(target, dest)
    print(meta.read_text())
"#;

const FAKE_GITLEAKS_SCRIPT: &str = r#"#!/usr/bin/env python3
import sys
sys.exit(0)
"#;

fn run_git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-c")
        .arg("commit.gpgsign=false")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn cross_attempt_direct_checkpoint_retry_restores_real_saved_edit_and_keeps_credentials_distinct(
) {
    let f = TestFixture::new().await;
    let channel_id = Uuid::new_v4();
    let thread_root = "a".repeat(64);
    let agent_hex = f.agent.public_key().to_hex();

    // 1. Start attempt 1 via POST /v1/jobs/start.
    let attempt1_body = direct_job_body(
        &agent_hex,
        channel_id,
        &thread_root,
        "run-cross-1",
        "session-1",
        "1",
        "token-attempt-1",
    );
    let (status, reply1) = f
        .post("/v1/jobs/start", Some(&f.token), attempt1_body)
        .await;
    assert_eq!(status, StatusCode::OK, "reply1={reply1}");
    let sandbox_name = reply1["sandbox_name"].as_str().unwrap().to_owned();

    // 2. Save a real verified edit with checkpoint.py into a local synthetic S3 store.
    let checkpoint_script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../voltage/images/buzz-agent/checkpoint.py");
    assert!(
        checkpoint_script.is_file(),
        "missing {}",
        checkpoint_script.display()
    );
    let gitleaks_cfg = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../voltage/images/buzz-agent/checkpoint-gitleaks.toml");
    let work_tmp = tempfile::tempdir().unwrap();
    let bin_dir = work_tmp.path().join("bin");
    let s3_dir = work_tmp.path().join("s3");
    let ws1 = work_tmp.path().join("ws-attempt-1");
    let ws2 = work_tmp.path().join("ws-attempt-2");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&s3_dir).unwrap();
    std::fs::create_dir_all(&ws1).unwrap();
    std::fs::create_dir_all(&ws2).unwrap();

    let fake_aws = bin_dir.join("aws");
    std::fs::write(&fake_aws, FAKE_AWS_SCRIPT).unwrap();
    std::fs::set_permissions(&fake_aws, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Use real gitleaks if installed; otherwise fall back to synthetic clean-scan shim.
    let has_gitleaks = Command::new("which")
        .arg("gitleaks")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_gitleaks {
        let fake_gitleaks = bin_dir.join("gitleaks");
        std::fs::write(&fake_gitleaks, FAKE_GITLEAKS_SCRIPT).unwrap();
        std::fs::set_permissions(&fake_gitleaks, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let repo1 = ws1.join("ghost-kitchen");
    std::fs::create_dir_all(&repo1).unwrap();
    run_git(&repo1, &["init", "-b", "main"]);
    run_git(&repo1, &["config", "user.name", "Fixture"]);
    run_git(&repo1, &["config", "user.email", "fixture@example.invalid"]);
    run_git(
        &repo1,
        &[
            "remote",
            "add",
            "origin",
            "ssh://git@ssh.github.com:443/voltagecloud/ghost-kitchen.git",
        ],
    );
    std::fs::write(repo1.join("lib.rs"), "pub fn answer() -> u32 { 1 }\n").unwrap();
    run_git(&repo1, &["add", "."]);
    run_git(&repo1, &["commit", "-m", "feat: initial"]);
    let head_out = Command::new("git")
        .arg("-C")
        .arg(&repo1)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let head = String::from_utf8(head_out.stdout)
        .unwrap()
        .trim()
        .to_owned();
    run_git(&repo1, &["update-ref", "refs/remotes/origin/main", &head]);

    // Real uncommitted edit saved during attempt 1.
    let saved_edit = "pub fn answer() -> u32 { 42 }\n";
    std::fs::write(repo1.join("lib.rs"), saved_edit).unwrap();

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let save_out = Command::new("python3")
        .arg(&checkpoint_script)
        .args(["save", "--intermediate", "--workspace"])
        .arg(&ws1)
        .env("PATH", &path_env)
        .env("FAKE_S3_DIR", &s3_dir)
        .env("BUZZ_CHECKPOINT_BUCKET", "agent-checkpoints-dev")
        .env("BUZZ_CHECKPOINT_PREFIX", "dev/")
        .env("BUZZ_CHECKPOINT_GITLEAKS_CONFIG", &gitleaks_cfg)
        .env("BUZZ_MANAGED_AGENT_START_NONCE", "b".repeat(32))
        .output()
        .expect("run checkpoint.py save");
    assert!(
        save_out.status.success(),
        "checkpoint save failed: stdout={} stderr={}",
        String::from_utf8_lossy(&save_out.stdout),
        String::from_utf8_lossy(&save_out.stderr)
    );
    let save_json: Value = serde_json::from_slice(&save_out.stdout).unwrap();
    let checkpoint_key = save_json["key"].as_str().unwrap().to_owned();

    // 3. Tombstone attempt 1 with that verified checkpoint key.
    let (gen1, pin1) = {
        let gen1 = tombstone_sandbox(
            &f.state,
            &sandbox_name,
            Some(&checkpoint_key),
            Some("listed"),
        );
        let state = f.state.lock().unwrap();
        let sb = state.sandboxes.get(&sandbox_name).unwrap();
        let pin1 = sb["metadata"]["annotations"]["sandbox.voltage.cloud/job-journal"]
            .as_str()
            .unwrap()
            .to_owned();
        (gen1, pin1)
    };

    // 4. Reproduce the bug: attempt 2 (different session + incremented attempt)
    // WITHOUT checkpoint_source is refused with 409 config_differs.
    let mut attempt2_no_source = direct_job_body(
        &agent_hex,
        channel_id,
        &thread_root,
        "run-cross-1",
        "session-2",
        "2",
        "token-attempt-2",
    );
    attempt2_no_source["recovery"] = json!({"mode": "checkpoint"});
    let (status, reply) = f
        .post("/v1/jobs/start", Some(&f.token), attempt2_no_source.clone())
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "reply={reply}");
    assert_eq!(reply["code"], "config_differs");

    // 5. Attempt 2 WITH verified checkpoint_source succeeds with distinct journal & token.
    let mut attempt2 = attempt2_no_source;
    attempt2["checkpoint_source"] = json!({
        "session": "session-1",
        "attempt": "1",
        "checkpoint_key": checkpoint_key,
    });
    let (status, reply2) = f
        .post("/v1/jobs/start", Some(&f.token), attempt2.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "reply2={reply2}");

    let restore_key_from_secret = {
        let state = f.state.lock().unwrap();
        let sb = state.sandboxes.get(&sandbox_name).unwrap();
        let annotations = sb["metadata"]["annotations"].as_object().unwrap();
        let gen2 = annotations["sandbox.voltage.cloud/generation"]
            .as_str()
            .unwrap();
        assert_ne!(gen2, gen1);
        assert_eq!(annotations["sandbox.voltage.cloud/recovered-from"], gen1);
        assert_eq!(
            annotations["sandbox.voltage.cloud/job-session-id"],
            "session-2"
        );
        assert_eq!(
            annotations["sandbox.voltage.cloud/restore-checkpoint"],
            checkpoint_key
        );
        assert_eq!(
            annotations["sandbox.voltage.cloud/restore-checkpoint-source"],
            "listed"
        );
        let pin2 = annotations["sandbox.voltage.cloud/job-journal"]
            .as_str()
            .unwrap();
        assert_ne!(pin2, pin1);
        assert!(pin2.ends_with(":isolated-v1:http-ingest-v1"));

        // Verify tool isolation & distinct 0400 ingest Secret mounted only on `agent`.
        let pod_spec = &sb["spec"]["podTemplate"]["spec"];
        let init_containers = pod_spec["initContainers"].as_array().unwrap();
        assert_eq!(init_containers.len(), 1);
        assert_eq!(init_containers[0]["name"], "tools");
        let tools_mounts = init_containers[0]["volumeMounts"].as_array().unwrap();
        assert!(tools_mounts
            .iter()
            .all(|m| m["name"] != "job-journal" && m["name"] != "job-ingest-token"));
        let ingest_secret = state
            .secrets
            .get(&format!("buzz-job-ingest-{gen2}"))
            .expect("attempt 2 ingest secret");
        assert_eq!(
            decode_secret_val(&ingest_secret["data"]["token"]),
            "token-attempt-2"
        );

        let launch_secret_name = pod_spec["containers"][0]["envFrom"][0]["secretRef"]["name"]
            .as_str()
            .unwrap();
        let data = state.secrets.get(launch_secret_name).unwrap()["data"]
            .as_object()
            .unwrap();
        let scope_json: Value =
            serde_json::from_str(&decode_secret_val(&data["BUZZ_JOB_EVENT_SCOPE"])).unwrap();
        assert_eq!(scope_json["session"], "session-2");
        assert_eq!(scope_json["attempt"], "2");
        for forbidden in [
            "BUZZ_JOB_EVENT_JOURNAL",
            "BUZZ_JOB_EVENT_ISOLATED",
            "BUZZ_JOB_EVENT_INGEST_TOKEN",
            "BUZZ_JOB_EVENT_INGEST_TOKEN_DATA",
            "BUZZ_JOB_EVENT_PRIOR_JOURNAL",
            "BUZZ_JOB_EVENT_PRIOR_SESSION",
            "BUZZ_JOB_EVENT_PRIOR_ATTEMPT",
            "BUZZ_JOB_EVENT_PRIOR_CHECKPOINT_KEY",
        ] {
            assert!(!data.contains_key(forbidden), "leaked {forbidden}");
        }
        decode_secret_val(&data["BUZZ_CHECKPOINT_RESTORE_KEY"])
    };
    assert_eq!(restore_key_from_secret, checkpoint_key);

    // 6. Restore the checkpoint into attempt 2's fresh workspace and verify the saved edit.
    let restore_out = Command::new("python3")
        .arg(&checkpoint_script)
        .args([
            "restore-once",
            "--key",
            &restore_key_from_secret,
            "--workspace",
        ])
        .arg(&ws2)
        .env("PATH", &path_env)
        .env("FAKE_S3_DIR", &s3_dir)
        .env("BUZZ_CHECKPOINT_BUCKET", "agent-checkpoints-dev")
        .env("BUZZ_CHECKPOINT_PREFIX", "dev/")
        .env("BUZZ_MANAGED_AGENT_START_NONCE", "c".repeat(32))
        .output()
        .expect("run checkpoint.py restore-once");
    assert!(
        restore_out.status.success(),
        "checkpoint restore-once failed: stdout={} stderr={}",
        String::from_utf8_lossy(&restore_out.stdout),
        String::from_utf8_lossy(&restore_out.stderr)
    );
    let restored = std::fs::read_to_string(ws2.join("ghost-kitchen/lib.rs")).unwrap();
    assert_eq!(restored, saved_edit);

    // 7. Replaying attempt 2 against the live Sandbox is refused with 409 session_active
    // without touching or cleaning up the live Sandbox.
    let (status, replay_live) = f
        .post("/v1/jobs/start", Some(&f.token), attempt2.clone())
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "replay_live={replay_live}");
    assert_eq!(replay_live["code"], "session_active");
    {
        let state = f.state.lock().unwrap();
        let sb = state.sandboxes.get(&sandbox_name).unwrap();
        assert_eq!(
            sb["metadata"]["annotations"]["sandbox.voltage.cloud/job-session-id"],
            "session-2"
        );
    }

    // 8. Once attempt 2 ends, replaying attempt 2 (with attempt 1's source) is refused.
    let key2 = "dev/gen2/22222222-2222-4222-8222-222222222222.tar.gz";
    let _gen2 = tombstone_sandbox(&f.state, &sandbox_name, Some(key2), Some("listed"));
    let (status, replay_ended) = f.post("/v1/jobs/start", Some(&f.token), attempt2).await;
    assert_eq!(status, StatusCode::CONFLICT, "replay_ended={replay_ended}");
    assert_eq!(replay_ended["code"], "config_differs");
}

#[tokio::test]
async fn checkpoint_source_rejects_invalid_mismatched_smuggled_and_non_job_cases() {
    let f = TestFixture::new().await;
    let channel_id = Uuid::new_v4();
    let thread_root = "b".repeat(64);
    let agent_hex = f.agent.public_key().to_hex();

    let attempt1 = direct_job_body(
        &agent_hex,
        channel_id,
        &thread_root,
        "run-neg-1",
        "session-1",
        "1",
        "token-1",
    );
    let (status, reply1) = f.post("/v1/jobs/start", Some(&f.token), attempt1).await;
    assert_eq!(status, StatusCode::OK, "reply1={reply1}");
    let sandbox_name = reply1["sandbox_name"].as_str().unwrap().to_owned();
    let key1 = "dev/g1/11111111-1111-4111-8111-111111111111.tar.gz";
    let _gen1 = tombstone_sandbox(&f.state, &sandbox_name, Some(key1), Some("listed"));

    // 1. checkpoint_source without recovery.mode="checkpoint" (omitted or fresh).
    for recovery in [None, Some(json!({"mode": "fresh"}))] {
        let mut body = direct_job_body(
            &agent_hex,
            channel_id,
            &thread_root,
            "run-neg-1",
            "session-2",
            "2",
            "token-2",
        );
        if let Some(r) = recovery {
            body["recovery"] = r;
        }
        body["checkpoint_source"] = json!({
            "session": "session-1",
            "attempt": "1",
            "checkpoint_key": key1,
        });
        let (status, reply) = f.post("/v1/jobs/start", Some(&f.token), body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "reply={reply}");
        assert_eq!(reply["code"], "invalid_checkpoint_source");
    }

    // 2. Non-consecutive attempts, same session, and invalid checkpoint_key.
    for (prior_sess, prior_att, next_sess, next_att, ck) in [
        ("session-1", "1", "session-2", "3", key1),
        ("session-1", "1", "session-2", "1", key1),
        ("session-1", "2", "session-2", "1", key1),
        ("session-1", "01", "session-2", "2", key1),
        ("session-1", "1", "session-1", "2", key1),
        ("session-1", "1", "session-2", "2", "missing"),
        ("session-1", "1", "session-2", "2", ""),
    ] {
        let mut body = direct_job_body(
            &agent_hex,
            channel_id,
            &thread_root,
            "run-neg-1",
            next_sess,
            next_att,
            "token-2",
        );
        body["recovery"] = json!({"mode": "checkpoint"});
        body["checkpoint_source"] = json!({
            "session": prior_sess,
            "attempt": prior_att,
            "checkpoint_key": ck,
        });
        let (status, reply) = f.post("/v1/jobs/start", Some(&f.token), body).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "case=({prior_sess},{prior_att}->{next_sess},{next_att},{ck}) reply={reply}"
        );
        assert_eq!(reply["code"], "invalid_checkpoint_source");
    }

    // 3. Mismatched checkpoint_key, prior session, run, or ingest_url -> 409 config_differs.
    for (run, prior_sess, ck, ingest_url) in [
        (
            "run-neg-1",
            "session-1",
            "dev/g1/99999999-1111-4111-8111-111111111111.tar.gz",
            "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
        ),
        (
            "run-neg-1",
            "session-wrong",
            key1,
            "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
        ),
        (
            "run-other",
            "session-1",
            key1,
            "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
        ),
        (
            "run-neg-1",
            "session-1",
            key1,
            "http://other-controller.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
        ),
    ] {
        let mut body = direct_job_body(
            &agent_hex,
            channel_id,
            &thread_root,
            run,
            "session-2",
            "2",
            "token-2",
        );
        body["job_events"]["ingest_url"] = json!(ingest_url);
        body["recovery"] = json!({"mode": "checkpoint"});
        body["checkpoint_source"] = json!({
            "session": prior_sess,
            "attempt": "1",
            "checkpoint_key": ck,
        });
        let (status, reply) = f.post("/v1/jobs/start", Some(&f.token), body).await;
        assert_eq!(status, StatusCode::CONFLICT, "reply={reply}");
        assert_eq!(reply["code"], "config_differs");
    }

    // 4. Caller trying to smuggle BUZZ_JOB_EVENT_PRIOR_* via req.env is stripped and refused.
    let mut smuggle = direct_job_body(
        &agent_hex,
        channel_id,
        &thread_root,
        "run-neg-1",
        "session-2",
        "2",
        "token-2",
    );
    smuggle["recovery"] = json!({"mode": "checkpoint"});
    smuggle["env"] = json!({
        "BUZZ_JOB_EVENT_PRIOR_JOURNAL": "job-forged",
        "BUZZ_JOB_EVENT_PRIOR_SESSION": "session-1",
        "BUZZ_JOB_EVENT_PRIOR_ATTEMPT": "1",
        "BUZZ_JOB_EVENT_PRIOR_CHECKPOINT_KEY": key1,
    });
    let (status, reply) = f.post("/v1/jobs/start", Some(&f.token), smuggle).await;
    assert_eq!(status, StatusCode::CONFLICT, "reply={reply}");
    assert_eq!(reply["code"], "config_differs");

    // 5. Ordinary non-job Sandbox tombstone (no job-journal) cannot be recovered via checkpoint_source.
    {
        let mut state = f.state.lock().unwrap();
        let sb = state.sandboxes.get_mut(&sandbox_name).unwrap();
        sb["metadata"]["annotations"]
            .as_object_mut()
            .unwrap()
            .remove("sandbox.voltage.cloud/job-journal");
    }
    let mut against_non_job = direct_job_body(
        &agent_hex,
        channel_id,
        &thread_root,
        "run-neg-1",
        "session-2",
        "2",
        "token-2",
    );
    against_non_job["recovery"] = json!({"mode": "checkpoint"});
    against_non_job["checkpoint_source"] = json!({
        "session": "session-1",
        "attempt": "1",
        "checkpoint_key": key1,
    });
    let (status, reply) = f
        .post("/v1/jobs/start", Some(&f.token), against_non_job)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "reply={reply}");
    assert_eq!(reply["code"], "config_differs");
}

#[tokio::test]
async fn cross_attempt_checkpoint_recovery_preserves_interrupted_recovery_idempotency() {
    let f = TestFixture::new().await;
    let channel_id = Uuid::new_v4();
    let thread_root = "e".repeat(64);
    let agent_hex = f.agent.public_key().to_hex();

    let attempt1 = direct_job_body(
        &agent_hex,
        channel_id,
        &thread_root,
        "run-idem-1",
        "session-1",
        "1",
        "token-1",
    );
    let (status, reply1) = f.post("/v1/jobs/start", Some(&f.token), attempt1).await;
    assert_eq!(status, StatusCode::OK, "reply1={reply1}");
    let sandbox_name = reply1["sandbox_name"].as_str().unwrap().to_owned();
    let key1 = "dev/g1/33333333-3333-4333-8333-333333333333.tar.gz";
    let gen1 = tombstone_sandbox(&f.state, &sandbox_name, Some(key1), Some("listed"));

    // Simulate an interrupted recovery: tombstone was preserved in `<name>-recovery`
    // and deleted from `sandboxes` before the replacement was created.
    let journal_name = format!("{sandbox_name}-recovery");
    {
        let mut state = f.state.lock().unwrap();
        let tombstone = state.sandboxes.remove(&sandbox_name).unwrap();
        let encoded = serde_json::to_string(&tombstone).unwrap();
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(encoded.as_bytes());
        state.secrets.insert(
            journal_name.clone(),
            json!({
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": {
                    "name": journal_name,
                    "namespace": "agent-ns-dev",
                    "uid": "uid-recovery-journal",
                    "resourceVersion": "1"
                },
                "immutable": true,
                "type": "sandbox.voltage.cloud/sandbox-recovery-v1",
                "data": { "tombstone.json": b64 }
            }),
        );
    }

    // Retry attempt 2 with the exact checkpoint_source completes recovery and clears the journal.
    let mut attempt2 = direct_job_body(
        &agent_hex,
        channel_id,
        &thread_root,
        "run-idem-1",
        "session-2",
        "2",
        "token-2",
    );
    attempt2["recovery"] = json!({"mode": "checkpoint"});
    attempt2["checkpoint_source"] = json!({
        "session": "session-1",
        "attempt": "1",
        "checkpoint_key": key1,
    });
    let (status, reply2) = f.post("/v1/jobs/start", Some(&f.token), attempt2).await;
    assert_eq!(status, StatusCode::OK, "reply2={reply2}");
    let state = f.state.lock().unwrap();
    let sb = state.sandboxes.get(&sandbox_name).unwrap();
    assert_eq!(
        sb["metadata"]["annotations"]["sandbox.voltage.cloud/recovered-from"],
        gen1
    );
    assert_eq!(
        sb["metadata"]["annotations"]["sandbox.voltage.cloud/restore-checkpoint"],
        key1
    );
    assert!(
        !state.secrets.contains_key(&journal_name),
        "recovery journal must be cleared once attempt 2 binds"
    );
}
