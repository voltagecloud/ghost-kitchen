//! Isolated offline HTTP tests for `POST /v1/workflow-proposals/publish`.
//!
//! Uses real Axum HTTP routing, real local bare Git fixtures, real
//! `buzz_sdk::workflow_draft::sign_event_v2` signatures, and simulated
//! signer/forge backends (zero network or external credential access).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use buzz_sdk::job_events::ScopeIds;
use buzz_sdk::workflow_draft::{
    expected_branch_for_run, sign_event_v2, SignedWorkflowDraftPayloadV2, MERGE_MODE, PURPOSE_V2,
    VERSION_V2,
};
use http_body_util::BodyExt;
use nostr::{EventId, Keys, Timestamp};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::sync::Notify;
use tower::ServiceExt;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::backends::{
    BoxFuture, CommitSigner, ConfirmedPr, CreateDraftPrRequest, CreatedPr, ForgeClient, ForgeError,
    SignerError,
};
use super::config::{ApprovedRepository, EnrolledDeveloper, PublisherConfig};
use super::service::WorkflowPublisherService;
use super::store::{ProposalStatus, StateStore};

const BEARER_TOKEN: &str = "publisher_bearer_secret_token_for_tests_0123456789";
const FAKE_GITHUB_TOKEN: &str = "ghs_simulated_publisher_scoped_token_9876543210";
const PINNED_SHA: &str = "1111111111111111111111111111111111111111";
const RUN_ID: &str = "d37c716d-e5dc-4178-8bb1-1cddaaa3e383";
const REPO: &str = "voltagecloud/ghost-kitchen";
const BASE_REF: &str = "main";
const NOW: u64 = 1_800_000_100;
const PROPOSAL_CREATED_AT: u64 = 1_800_000_000;
const APPROVAL_CREATED_AT: u64 = 1_800_000_050;
const EXPIRES: u64 = 1_800_001_800;

fn safe_base_workflow() -> String {
    format!(
        "name: CI\non:\n  pull_request:\n    branches: [main]\npermissions:\n  contents: read\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@{PINNED_SHA}\n      - run: echo \"base\"\n"
    )
}

fn safe_updated_workflow() -> String {
    format!(
        "name: CI\non:\n  pull_request:\n    branches: [main]\npermissions:\n  contents: read\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@{PINNED_SHA}\n      - run: echo \"updated\"\n"
    )
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .expect("git command should run");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf8 git stdout")
}

fn init_fixture_repos(tmp: &Path) -> (PathBuf, PathBuf, String) {
    let work = tmp.join("work");
    fs::create_dir_all(work.join(".github/workflows")).unwrap();
    fs::create_dir_all(work.join("ci/tests")).unwrap();
    run_git(&work, &["init", "-b", "main"]);
    fs::write(work.join(".github/workflows/ci.yml"), safe_base_workflow()).unwrap();
    fs::write(work.join("ci/tests/smoke.py"), "assert True\n").unwrap();
    fs::write(work.join("README.md"), "hello\n").unwrap();
    run_git(&work, &["add", "."]);
    run_git(&work, &["commit", "-m", "base"]);
    let base_oid = run_git(&work, &["rev-parse", "HEAD"]).trim().to_owned();

    let bare = tmp.join("bare.git");
    run_git(
        tmp,
        &[
            "clone",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    (work, bare, base_oid)
}

fn build_patch_and_tree(work: &Path, updates: &[(&str, &str)]) -> (Vec<u8>, String) {
    run_git(work, &["reset", "--hard", "HEAD"]);
    run_git(work, &["clean", "-fdx"]);
    for (rel, content) in updates {
        let p = work.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, content).unwrap();
    }
    run_git(work, &["add", "-A"]);
    let patch = Command::new("git")
        .current_dir(work)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["diff", "--cached", "--binary"])
        .output()
        .unwrap();
    assert!(patch.status.success());
    let tree = run_git(work, &["write-tree"]).trim().to_owned();
    (patch.stdout, tree)
}

struct SimulatedSigner {
    calls: AtomicUsize,
    fail_with: Mutex<Option<String>>,
    gate_started: Option<Arc<Notify>>,
    gate_release: Option<Arc<Notify>>,
}

impl SimulatedSigner {
    fn ok() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            fail_with: Mutex::new(None),
            gate_started: None,
            gate_release: None,
        }
    }

    fn failing(msg: &str) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            fail_with: Mutex::new(Some(msg.to_owned())),
            gate_started: None,
            gate_release: None,
        }
    }

    fn gated(started: Arc<Notify>, release: Arc<Notify>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            fail_with: Mutex::new(None),
            gate_started: Some(started),
            gate_release: Some(release),
        }
    }
}

impl CommitSigner for SimulatedSigner {
    fn sign_commit<'a>(
        &'a self,
        _bare_repo: &'a Path,
        tree_oid: &'a str,
        parent_oid: &'a str,
        _commit_message: &'a str,
    ) -> BoxFuture<'a, Result<String, SignerError>> {
        let tree = tree_oid.to_owned();
        let parent = parent_oid.to_owned();
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let (Some(started), Some(release)) = (&self.gate_started, &self.gate_release) {
                started.notify_one();
                release.notified().await;
            }
            if let Some(err) = self.fail_with.lock().unwrap().clone() {
                return Err(SignerError(err));
            }
            let digest = hex::encode(Sha256::digest(format!("signed:{tree}:{parent}")));
            Ok(digest[..40].to_owned())
        })
    }
}

#[derive(Default)]
struct SimulatedForgeState {
    refs: BTreeMap<String, String>,
    push_calls: usize,
    pr_calls: usize,
    push_behavior: PushBehavior,
    create_pr_behavior: CreatePrBehavior,
    confirm_pr_behavior: ConfirmPrBehavior,
}

#[derive(Default, Clone)]
enum PushBehavior {
    #[default]
    Ok,
    CleanFail(String),
    LandedButError(String),
}

#[derive(Default, Clone)]
enum CreatePrBehavior {
    #[default]
    Ok,
    Rejected(String),
    Uncertain(String),
}

#[derive(Default, Clone)]
enum ConfirmPrBehavior {
    #[default]
    Ok,
    NonDraft,
    Uncertain(String),
}

struct SimulatedForge {
    state: Mutex<SimulatedForgeState>,
}

impl SimulatedForge {
    fn with_base(base_oid: &str) -> Self {
        let mut refs = BTreeMap::new();
        refs.insert(format!("{REPO}:refs/heads/{BASE_REF}"), base_oid.to_owned());
        Self {
            state: Mutex::new(SimulatedForgeState {
                refs,
                ..Default::default()
            }),
        }
    }
}

impl ForgeClient for SimulatedForge {
    fn get_ref_oid<'a>(
        &'a self,
        repository: &'a str,
        full_ref: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, ForgeError>> {
        let key = format!("{repository}:{full_ref}");
        Box::pin(async move {
            let st = self.state.lock().unwrap();
            Ok(st.refs.get(&key).cloned())
        })
    }

    fn push_new_branch<'a>(
        &'a self,
        _bare_repo: &'a Path,
        repository: &'a str,
        branch: &'a str,
        commit_oid: &'a str,
    ) -> BoxFuture<'a, Result<(), ForgeError>> {
        let key = format!("{repository}:refs/heads/{branch}");
        let oid = commit_oid.to_owned();
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.push_calls += 1;
            match st.push_behavior.clone() {
                PushBehavior::Ok => {
                    st.refs.insert(key, oid);
                    Ok(())
                }
                PushBehavior::CleanFail(msg) => Err(ForgeError::Rejected(msg)),
                PushBehavior::LandedButError(msg) => {
                    st.refs.insert(key, oid);
                    Err(ForgeError::Uncertain(msg))
                }
            }
        })
    }

    fn create_draft_pr<'a>(
        &'a self,
        req: CreateDraftPrRequest,
    ) -> BoxFuture<'a, Result<CreatedPr, ForgeError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.pr_calls += 1;
            match st.create_pr_behavior.clone() {
                CreatePrBehavior::Ok => Ok(CreatedPr {
                    pr_url: format!("https://github.com/{}/pull/901", req.repository),
                }),
                CreatePrBehavior::Rejected(msg) => Err(ForgeError::Rejected(msg)),
                CreatePrBehavior::Uncertain(msg) => Err(ForgeError::Uncertain(msg)),
            }
        })
    }

    fn confirm_draft_pr<'a>(
        &'a self,
        repository: &'a str,
        pr_url: &'a str,
    ) -> BoxFuture<'a, Result<ConfirmedPr, ForgeError>> {
        let repo = repository.to_owned();
        let url = pr_url.to_owned();
        Box::pin(async move {
            let st = self.state.lock().unwrap();
            let branch = expected_branch_for_run(RUN_ID);
            let head = st
                .refs
                .get(&format!("{repo}:refs/heads/{branch}"))
                .cloned()
                .unwrap_or_else(|| "0".repeat(40));
            match st.confirm_pr_behavior.clone() {
                ConfirmPrBehavior::Ok => Ok(ConfirmedPr {
                    pr_url: url,
                    draft: true,
                    branch,
                    base_ref: BASE_REF.to_owned(),
                    head_commit: head,
                }),
                ConfirmPrBehavior::NonDraft => Ok(ConfirmedPr {
                    pr_url: url,
                    draft: false,
                    branch,
                    base_ref: BASE_REF.to_owned(),
                    head_commit: head,
                }),
                ConfirmPrBehavior::Uncertain(msg) => Err(ForgeError::Uncertain(msg)),
            }
        })
    }

    fn redact_secrets(&self) -> Vec<Zeroizing<String>> {
        vec![Zeroizing::new(FAKE_GITHUB_TOKEN.to_owned())]
    }
}

struct Fixture {
    _tmp: TempDir,
    work: PathBuf,
    bare: PathBuf,
    state_dir: PathBuf,
    token_file: PathBuf,
    base_oid: String,
    owner_keys: Keys,
    agent_keys: Keys,
    channel_id: Uuid,
    thread_root: EventId,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let (work, bare, base_oid) = init_fixture_repos(tmp.path());
        let state_dir = tmp.path().join("state");
        let token_file = tmp.path().join("bearer.token");
        fs::write(&token_file, BEARER_TOKEN).unwrap();
        fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).unwrap();
        Self {
            _tmp: tmp,
            work,
            bare,
            state_dir,
            token_file,
            base_oid,
            owner_keys: Keys::generate(),
            agent_keys: Keys::generate(),
            channel_id: Uuid::parse_str("b462f128-d11a-4ee1-951b-dcef9fccbbd6").unwrap(),
            thread_root: EventId::from_hex(&"44".repeat(32)).unwrap(),
        }
    }

    fn config(&self, enabled: bool) -> PublisherConfig {
        let mut repos = BTreeMap::new();
        repos.insert(
            REPO.to_owned(),
            ApprovedRepository {
                repository: REPO.to_owned(),
                base_ref: BASE_REF.to_owned(),
                allowed_projects: BTreeSet::from(["ghost-kitchen".to_owned()]),
                approved_workflows: BTreeSet::from([".github/workflows/ci.yml".to_owned()]),
                approved_ci_tests: BTreeSet::from(["ci/tests/smoke.py".to_owned()]),
                local_bare_repo: self.bare.clone(),
            },
        );
        let mut developers = BTreeMap::new();
        developers.insert(
            "dev".to_owned(),
            EnrolledDeveloper {
                id: "dev".to_owned(),
                owner_pubkey: self.owner_keys.public_key(),
                allowed_kitchens: BTreeSet::from(["kitchen-1".to_owned()]),
                allowed_agents: BTreeSet::from([self.agent_keys.public_key()]),
                repositories: repos,
            },
        );
        PublisherConfig {
            enabled,
            developers,
        }
    }

    fn service(
        &self,
        enabled: bool,
        signer: Arc<dyn CommitSigner>,
        forge: Arc<dyn ForgeClient>,
    ) -> WorkflowPublisherService {
        let store = StateStore::open(self.state_dir.clone()).unwrap();
        WorkflowPublisherService::with_clock(
            self.config(enabled),
            self.token_file.clone(),
            store,
            signer,
            forge,
            Arc::new(|| NOW),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn valid_request_json(
        &self,
        proposal_id: &str,
        updates: &[(&str, &str)],
        paths: Vec<String>,
        signer_keys: &Keys,
        approval_created_at: u64,
        expires: u64,
        max_expires: Option<u64>,
    ) -> Value {
        let (patch_bytes, tree_oid) = build_patch_and_tree(&self.work, updates);
        let patch_sha256 = hex::encode(Sha256::digest(&patch_bytes));
        let patch_hex = hex::encode(&patch_bytes);
        let branch = expected_branch_for_run(RUN_ID);
        let scope = ScopeIds {
            kitchen: "kitchen-1".into(),
            run: RUN_ID.into(),
            session: "session-1".into(),
            attempt: "attempt-1".into(),
            project: "ghost-kitchen".into(),
        };
        let payload = SignedWorkflowDraftPayloadV2 {
            version: VERSION_V2,
            purpose: PURPOSE_V2.into(),
            developer: "dev".into(),
            owner: self.owner_keys.public_key().to_hex(),
            agent: self.agent_keys.public_key().to_hex(),
            channel_id: self.channel_id,
            thread_root: self.thread_root.to_hex(),
            scope: scope.clone(),
            repository: REPO.into(),
            base_ref: BASE_REF.into(),
            base: self.base_oid.clone(),
            paths: paths.clone(),
            candidate_tree: tree_oid.clone(),
            patch_sha256: patch_sha256.clone(),
            draft_only: true,
            branch: branch.clone(),
            expires,
            merge_mode: MERGE_MODE.into(),
        };
        let approval_event =
            sign_event_v2(signer_keys, &payload, Timestamp::from(approval_created_at)).unwrap();

        json!({
            "proposal_id": proposal_id,
            "candidate_ref": format!("refs/order-up/private/workflow-proposals/{proposal_id}"),
            "candidate_tree": tree_oid,
            "patch_sha256": patch_sha256,
            "patch_hex": patch_hex,
            "approval_event": approval_event,
            "commit_message": "ci: update workflow safely\n\nBody text.",
            "pr_title": "ci: update workflow safely",
            "pr_body": "Draft workflow PR body",
            "draft_only": true,
            "merge_mode": "human_manual",
            "proposal_created_at": PROPOSAL_CREATED_AT,
            "expected_launch": {
                "developer": "dev",
                "owner": self.owner_keys.public_key().to_hex(),
                "agent": self.agent_keys.public_key().to_hex(),
                "channel_id": self.channel_id,
                "thread_root": self.thread_root.to_hex(),
                "scope": scope,
                "repository": REPO,
                "base_ref": BASE_REF,
                "base": self.base_oid,
                "branch": branch,
                "paths": paths,
                "max_expires": max_expires
            }
        })
    }
}

async fn post_publish(
    router: axum::Router,
    auth: Option<&str>,
    body: &Value,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/v1/workflow-proposals/publish")
        .header("content-type", "application/json");
    if let Some(tok) = auth {
        builder = builder.header("authorization", format!("Bearer {tok}"));
    }
    let req = builder
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&bytes).expect("response must be valid JSON");
    (status, json)
}

#[tokio::test]
async fn publish_succeeds_end_to_end_and_records_sanitized_audit() {
    let fx = Fixture::new();
    let signer = Arc::new(SimulatedSigner::ok());
    let forge = Arc::new(SimulatedForge::with_base(&fx.base_oid));
    let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
    let body = fx.valid_request_json(
        "wfp-0123456789abcdef0123456789abcdef",
        &[(".github/workflows/ci.yml", &safe_updated_workflow())],
        vec![".github/workflows/ci.yml".into()],
        &fx.owner_keys,
        APPROVAL_CREATED_AT,
        EXPIRES,
        Some(EXPIRES + 600),
    );

    let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &body).await;
    assert_eq!(status, StatusCode::OK, "unexpected response: {resp}");
    assert_eq!(resp["draft_only"], json!(true));
    assert_eq!(resp["merge_mode"], json!("human_manual"));
    assert_eq!(
        resp["pr_url"],
        json!("https://github.com/voltagecloud/ghost-kitchen/pull/901")
    );
    let head = resp["head_commit"].as_str().unwrap();
    assert_eq!(head.len(), 40);
    assert_eq!(signer.calls.load(Ordering::SeqCst), 1);
    assert_eq!(forge.state.lock().unwrap().push_calls, 1);
    assert_eq!(forge.state.lock().unwrap().pr_calls, 1);

    let store = StateStore::open(fx.state_dir.clone()).unwrap();
    let rec = store
        .read_proposal("wfp-0123456789abcdef0123456789abcdef")
        .unwrap()
        .unwrap();
    assert_eq!(rec.status, ProposalStatus::Published);
    assert_eq!(rec.pushed_head.as_deref(), Some(head));

    let audit = store.read_audit_entries().unwrap();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].outcome, "published");
    let raw_audit = fs::read_to_string(fx.state_dir.join("audit.jsonl")).unwrap();
    assert!(!raw_audit.contains(BEARER_TOKEN));
    assert!(!raw_audit.contains(FAKE_GITHUB_TOKEN));
    assert!(!raw_audit.contains(body["patch_hex"].as_str().unwrap()));
}

#[tokio::test]
async fn rejects_absent_or_wrong_auth_and_default_disabled_config() {
    let fx = Fixture::new();
    let signer = Arc::new(SimulatedSigner::ok());
    let forge = Arc::new(SimulatedForge::with_base(&fx.base_oid));
    let body = fx.valid_request_json(
        "wfp-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        &[(".github/workflows/ci.yml", &safe_updated_workflow())],
        vec![".github/workflows/ci.yml".into()],
        &fx.owner_keys,
        APPROVAL_CREATED_AT,
        EXPIRES,
        None,
    );

    // Absent auth -> 401 permission_denied.
    let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
    let (status, resp) = post_publish(svc.router(), None, &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(resp["code"], json!("permission_denied"));
    assert_eq!(resp["pushed_head"], Value::Null);

    // Wrong bearer -> 401 permission_denied.
    let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
    let (status, resp) = post_publish(svc.router(), Some("wrong-token"), &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(resp["code"], json!("permission_denied"));

    // Disabled by default -> 403 permission_denied.
    let svc = fx.service(false, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
    let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(resp["code"], json!("permission_denied"));
    assert_eq!(signer.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn rejects_normalized_worker_object_tampering_and_stranger_signature() {
    let fx = Fixture::new();
    let signer = Arc::new(SimulatedSigner::ok());
    let forge = Arc::new(SimulatedForge::with_base(&fx.base_oid));

    // 1. Normalized worker object instead of signed Nostr event -> policy_denied.
    let mut normalized_body = fx.valid_request_json(
        "wfp-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        &[(".github/workflows/ci.yml", &safe_updated_workflow())],
        vec![".github/workflows/ci.yml".into()],
        &fx.owner_keys,
        APPROVAL_CREATED_AT,
        EXPIRES,
        None,
    );
    normalized_body["approval_event"] = json!({
        "version": 2,
        "purpose": PURPOSE_V2,
        "repository": REPO,
        "draft_only": true,
        "merge_mode": "human_manual"
    });
    let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
    let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &normalized_body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["code"], json!("policy_denied"));

    // 2. Stranger-signed approval_event -> 403 permission_denied.
    let stranger = Keys::generate();
    let stranger_body = fx.valid_request_json(
        "wfp-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbc",
        &[(".github/workflows/ci.yml", &safe_updated_workflow())],
        vec![".github/workflows/ci.yml".into()],
        &stranger,
        APPROVAL_CREATED_AT,
        EXPIRES,
        None,
    );
    let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
    let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &stranger_body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(resp["code"], json!("permission_denied"));

    // 3. Tampered patch_hex vs patch_sha256 -> policy_denied.
    let mut tampered = fx.valid_request_json(
        "wfp-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbd",
        &[(".github/workflows/ci.yml", &safe_updated_workflow())],
        vec![".github/workflows/ci.yml".into()],
        &fx.owner_keys,
        APPROVAL_CREATED_AT,
        EXPIRES,
        None,
    );
    tampered["patch_hex"] = json!("deadbeef");
    let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
    let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &tampered).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["code"], json!("policy_denied"));

    // 4. draft_only=false -> policy_denied.
    let mut non_draft = fx.valid_request_json(
        "wfp-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbe",
        &[(".github/workflows/ci.yml", &safe_updated_workflow())],
        vec![".github/workflows/ci.yml".into()],
        &fx.owner_keys,
        APPROVAL_CREATED_AT,
        EXPIRES,
        None,
    );
    non_draft["draft_only"] = json!(false);
    let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
    let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &non_draft).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["code"], json!("policy_denied"));
    assert_eq!(signer.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn rejects_scope_attempt_base_branch_drift_and_expiry_and_pre_retention_approval() {
    let fx = Fixture::new();
    let signer = Arc::new(SimulatedSigner::ok());
    let forge = Arc::new(SimulatedForge::with_base(&fx.base_oid));

    // 1. Attempt drift in expected_launch vs signed event -> policy_denied.
    let mut attempt_drift = fx.valid_request_json(
        "wfp-cccccccccccccccccccccccccccccccc",
        &[(".github/workflows/ci.yml", &safe_updated_workflow())],
        vec![".github/workflows/ci.yml".into()],
        &fx.owner_keys,
        APPROVAL_CREATED_AT,
        EXPIRES,
        None,
    );
    attempt_drift["expected_launch"]["scope"]["attempt"] = json!("attempt-2");
    let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
    let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &attempt_drift).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["code"], json!("policy_denied"));

    // 2. Unbound controller project -> permission_denied.
    let mut bad_proj = fx.valid_request_json(
        "wfp-cccccccccccccccccccccccccccccccd",
        &[(".github/workflows/ci.yml", &safe_updated_workflow())],
        vec![".github/workflows/ci.yml".into()],
        &fx.owner_keys,
        APPROVAL_CREATED_AT,
        EXPIRES,
        None,
    );
    bad_proj["expected_launch"]["scope"]["project"] = json!("other-project");
    let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
    let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &bad_proj).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(resp["code"], json!("permission_denied"));

    // 3. Expired approval (expires == NOW) -> policy_denied.
    let expired = fx.valid_request_json(
        "wfp-ccccccccccccccccccccccccccccccce",
        &[(".github/workflows/ci.yml", &safe_updated_workflow())],
        vec![".github/workflows/ci.yml".into()],
        &fx.owner_keys,
        APPROVAL_CREATED_AT,
        NOW,
        None,
    );
    let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
    let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &expired).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["code"], json!("policy_denied"));

    // 4. Exceeds max_expires -> policy_denied.
    let over_max = fx.valid_request_json(
        "wfp-cccccccccccccccccccccccccccccccf",
        &[(".github/workflows/ci.yml", &safe_updated_workflow())],
        vec![".github/workflows/ci.yml".into()],
        &fx.owner_keys,
        APPROVAL_CREATED_AT,
        EXPIRES,
        Some(EXPIRES - 1),
    );
    let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
    let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &over_max).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["code"], json!("policy_denied"));

    // 5. Approval signed BEFORE proposal_created_at -> policy_denied.
    let pre_retention = fx.valid_request_json(
        "wfp-ccccccccccccccccccccccccccccccd0",
        &[(".github/workflows/ci.yml", &safe_updated_workflow())],
        vec![".github/workflows/ci.yml".into()],
        &fx.owner_keys,
        PROPOSAL_CREATED_AT - 1,
        EXPIRES,
        None,
    );
    let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
    let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &pre_retention).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["code"], json!("policy_denied"));

    // 6. Remote base drift -> policy_denied.
    let drifted_forge = Arc::new(SimulatedForge::with_base(&"f".repeat(40)));
    let valid = fx.valid_request_json(
        "wfp-ccccccccccccccccccccccccccccccd1",
        &[(".github/workflows/ci.yml", &safe_updated_workflow())],
        vec![".github/workflows/ci.yml".into()],
        &fx.owner_keys,
        APPROVAL_CREATED_AT,
        EXPIRES,
        None,
    );
    let svc = fx.service(true, Arc::clone(&signer) as _, drifted_forge);
    let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &valid).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["code"], json!("policy_denied"));
    assert_eq!(signer.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn rejects_privileged_workflows_and_mixed_unapproved_paths() {
    let fx = Fixture::new();
    let signer = Arc::new(SimulatedSigner::ok());
    let forge = Arc::new(SimulatedForge::with_base(&fx.base_oid));

    // 1. Mixed approved workflow + unapproved README.md -> policy_denied.
    let mixed = fx.valid_request_json(
        "wfp-dddddddddddddddddddddddddddddddd",
        &[
            (".github/workflows/ci.yml", &safe_updated_workflow()),
            ("README.md", "tampered\n"),
        ],
        vec![".github/workflows/ci.yml".into(), "README.md".into()],
        &fx.owner_keys,
        APPROVAL_CREATED_AT,
        EXPIRES,
        None,
    );
    let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
    let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &mixed).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["code"], json!("policy_denied"));

    // 2. Privileged workflow variants must all fail closed.
    let bad_workflows = [
        // pull_request_target
        format!("name: CI\non:\n  pull_request_target:\npermissions:\n  contents: read\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@{PINNED_SHA}\n"),
        // write permissions
        format!("name: CI\non:\n  pull_request:\npermissions:\n  contents: write\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@{PINNED_SHA}\n"),
        // self-hosted runner
        format!("name: CI\non:\n  pull_request:\npermissions:\n  contents: read\njobs:\n  test:\n    runs-on: self-hosted\n    steps:\n      - uses: actions/checkout@{PINNED_SHA}\n"),
        // unpinned action
        "name: CI\non:\n  pull_request:\npermissions:\n  contents: read\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n".into(),
        // untrusted PR title interpolation
        format!("name: CI\non:\n  pull_request:\npermissions:\n  contents: read\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@{PINNED_SHA}\n      - run: echo ${{{{ github.event.pull_request.title }}}}\n"),
        // privileged container
        format!("name: CI\non:\n  pull_request:\npermissions:\n  contents: read\njobs:\n  test:\n    runs-on: ubuntu-latest\n    container:\n      image: alpine:3.22\n      options: --privileged\n    steps:\n      - uses: actions/checkout@{PINNED_SHA}\n"),
    ];
    for (idx, bad_wf) in bad_workflows.iter().enumerate() {
        let pid = format!("wfp-dddddddddddddddddddddddddddddd{idx:02x}");
        let body = fx.valid_request_json(
            &pid,
            &[(".github/workflows/ci.yml", bad_wf)],
            vec![".github/workflows/ci.yml".into()],
            &fx.owner_keys,
            APPROVAL_CREATED_AT,
            EXPIRES,
            None,
        );
        let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
        let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "case {idx}: {resp}");
        assert_eq!(resp["code"], json!("policy_denied"), "case {idx}: {resp}");
    }
    assert_eq!(signer.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn prevents_duplicate_publication_on_replay_restart_and_competing_requests() {
    let fx = Fixture::new();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let signer = Arc::new(SimulatedSigner::gated(
        Arc::clone(&started),
        Arc::clone(&release),
    ));
    let forge = Arc::new(SimulatedForge::with_base(&fx.base_oid));
    let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);

    let body = fx.valid_request_json(
        "wfp-eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        &[(".github/workflows/ci.yml", &safe_updated_workflow())],
        vec![".github/workflows/ci.yml".into()],
        &fx.owner_keys,
        APPROVAL_CREATED_AT,
        EXPIRES,
        None,
    );

    // Launch request #1 and wait until it is inside signer (holding durable claim).
    let router1 = svc.clone().router();
    let body1 = body.clone();
    let h1 = tokio::spawn(async move { post_publish(router1, Some(BEARER_TOKEN), &body1).await });
    started.notified().await;

    // Competing request #2 for the same proposal_id must fail closed immediately.
    let (status2, resp2) = post_publish(svc.clone().router(), Some(BEARER_TOKEN), &body).await;
    assert_eq!(status2, StatusCode::CONFLICT);
    assert_eq!(resp2["code"], json!("ambiguous_outcome"));

    // Release request #1 and confirm it succeeds once.
    release.notify_one();
    let (status1, resp1) = h1.await.unwrap();
    assert_eq!(status1, StatusCode::OK, "{resp1}");
    assert_eq!(signer.calls.load(Ordering::SeqCst), 1);

    // Replay after simulated restart (brand-new service instance on same state_dir).
    let signer_after_restart = Arc::new(SimulatedSigner::ok());
    let svc_after_restart = fx.service(
        true,
        Arc::clone(&signer_after_restart) as _,
        Arc::clone(&forge) as _,
    );
    let (status3, resp3) =
        post_publish(svc_after_restart.router(), Some(BEARER_TOKEN), &body).await;
    assert_eq!(status3, StatusCode::CONFLICT);
    assert_eq!(resp3["code"], json!("policy_denied"));
    assert_eq!(signer_after_restart.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn reports_typed_stage_failures_uncertain_outcomes_and_sanitizes_secrets() {
    // 1. sign_failed with secret in error -> sanitized, pushed_head=null.
    {
        let fx = Fixture::new();
        let signer = Arc::new(SimulatedSigner::failing(&format!(
            "ssh signer error with Bearer {BEARER_TOKEN} and {FAKE_GITHUB_TOKEN}"
        )));
        let forge = Arc::new(SimulatedForge::with_base(&fx.base_oid));
        let svc = fx.service(true, signer, forge);
        let body = fx.valid_request_json(
            "wfp-11111111111111111111111111111111",
            &[(".github/workflows/ci.yml", &safe_updated_workflow())],
            vec![".github/workflows/ci.yml".into()],
            &fx.owner_keys,
            APPROVAL_CREATED_AT,
            EXPIRES,
            None,
        );
        let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &body).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(resp["code"], json!("sign_failed"));
        assert_eq!(resp["pushed_head"], Value::Null);
        let msg = resp["error"].as_str().unwrap();
        assert!(!msg.contains(BEARER_TOKEN));
        assert!(!msg.contains(FAKE_GITHUB_TOKEN));
    }

    // 2. push_failed clean (probe confirms remote branch absent) -> push_failed, pushed_head=null.
    {
        let fx = Fixture::new();
        let signer = Arc::new(SimulatedSigner::ok());
        let forge = Arc::new(SimulatedForge::with_base(&fx.base_oid));
        forge.state.lock().unwrap().push_behavior =
            PushBehavior::CleanFail("remote rejected push".into());
        let svc = fx.service(true, signer, forge);
        let body = fx.valid_request_json(
            "wfp-22222222222222222222222222222222",
            &[(".github/workflows/ci.yml", &safe_updated_workflow())],
            vec![".github/workflows/ci.yml".into()],
            &fx.owner_keys,
            APPROVAL_CREATED_AT,
            EXPIRES,
            None,
        );
        let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &body).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(resp["code"], json!("push_failed"));
        assert_eq!(resp["pushed_head"], Value::Null);
    }

    // 3. Push errored but commit landed -> ambiguous_outcome with exact pushed_head, no blind retry.
    {
        let fx = Fixture::new();
        let signer = Arc::new(SimulatedSigner::ok());
        let forge = Arc::new(SimulatedForge::with_base(&fx.base_oid));
        forge.state.lock().unwrap().push_behavior =
            PushBehavior::LandedButError("connection reset after receive-pack".into());
        let svc = fx.service(true, Arc::clone(&signer) as _, Arc::clone(&forge) as _);
        let body = fx.valid_request_json(
            "wfp-33333333333333333333333333333333",
            &[(".github/workflows/ci.yml", &safe_updated_workflow())],
            vec![".github/workflows/ci.yml".into()],
            &fx.owner_keys,
            APPROVAL_CREATED_AT,
            EXPIRES,
            None,
        );
        let (status, resp) = post_publish(svc.clone().router(), Some(BEARER_TOKEN), &body).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(resp["code"], json!("ambiguous_outcome"));
        let pushed_head = resp["pushed_head"].as_str().unwrap().to_owned();
        assert_eq!(pushed_head.len(), 40);

        // Blind retry must NOT re-push; it must surface ambiguous_outcome with preserved pushed_head.
        let (status_retry, resp_retry) =
            post_publish(svc.router(), Some(BEARER_TOKEN), &body).await;
        assert_eq!(status_retry, StatusCode::CONFLICT);
        assert_eq!(resp_retry["code"], json!("ambiguous_outcome"));
        assert_eq!(resp_retry["pushed_head"], json!(pushed_head));
        assert_eq!(forge.state.lock().unwrap().push_calls, 1);
    }

    // 4. Push succeeded, PR creation rejected -> pr_failed with pushed_head.
    {
        let fx = Fixture::new();
        let signer = Arc::new(SimulatedSigner::ok());
        let forge = Arc::new(SimulatedForge::with_base(&fx.base_oid));
        forge.state.lock().unwrap().create_pr_behavior =
            CreatePrBehavior::Rejected("422 validation failed".into());
        let svc = fx.service(true, signer, forge);
        let body = fx.valid_request_json(
            "wfp-44444444444444444444444444444444",
            &[(".github/workflows/ci.yml", &safe_updated_workflow())],
            vec![".github/workflows/ci.yml".into()],
            &fx.owner_keys,
            APPROVAL_CREATED_AT,
            EXPIRES,
            None,
        );
        let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &body).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(resp["code"], json!("pr_failed"));
        assert_eq!(resp["pushed_head"].as_str().unwrap().len(), 40);
    }

    // 5. Push + PR creation succeeded, confirmation returned draft=false -> ambiguous_outcome with pushed_head.
    {
        let fx = Fixture::new();
        let signer = Arc::new(SimulatedSigner::ok());
        let forge = Arc::new(SimulatedForge::with_base(&fx.base_oid));
        forge.state.lock().unwrap().confirm_pr_behavior = ConfirmPrBehavior::NonDraft;
        let svc = fx.service(true, signer, forge);
        let body = fx.valid_request_json(
            "wfp-55555555555555555555555555555555",
            &[(".github/workflows/ci.yml", &safe_updated_workflow())],
            vec![".github/workflows/ci.yml".into()],
            &fx.owner_keys,
            APPROVAL_CREATED_AT,
            EXPIRES,
            None,
        );
        let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &body).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(resp["code"], json!("ambiguous_outcome"));
        assert_eq!(resp["pushed_head"].as_str().unwrap().len(), 40);
    }

    // 6. Push succeeded, PR creation transport uncertain -> ambiguous_outcome with pushed_head.
    {
        let fx = Fixture::new();
        let signer = Arc::new(SimulatedSigner::ok());
        let forge = Arc::new(SimulatedForge::with_base(&fx.base_oid));
        forge.state.lock().unwrap().create_pr_behavior =
            CreatePrBehavior::Uncertain("504 gateway timeout".into());
        let svc = fx.service(true, signer, forge);
        let body = fx.valid_request_json(
            "wfp-66666666666666666666666666666666",
            &[(".github/workflows/ci.yml", &safe_updated_workflow())],
            vec![".github/workflows/ci.yml".into()],
            &fx.owner_keys,
            APPROVAL_CREATED_AT,
            EXPIRES,
            None,
        );
        let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &body).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(resp["code"], json!("ambiguous_outcome"));
        assert_eq!(resp["pushed_head"].as_str().unwrap().len(), 40);
    }

    // 7. Push + PR creation succeeded, confirmation transport uncertain -> ambiguous_outcome with pushed_head.
    {
        let fx = Fixture::new();
        let signer = Arc::new(SimulatedSigner::ok());
        let forge = Arc::new(SimulatedForge::with_base(&fx.base_oid));
        forge.state.lock().unwrap().confirm_pr_behavior =
            ConfirmPrBehavior::Uncertain("connection reset".into());
        let svc = fx.service(true, signer, forge);
        let body = fx.valid_request_json(
            "wfp-77777777777777777777777777777777",
            &[(".github/workflows/ci.yml", &safe_updated_workflow())],
            vec![".github/workflows/ci.yml".into()],
            &fx.owner_keys,
            APPROVAL_CREATED_AT,
            EXPIRES,
            None,
        );
        let (status, resp) = post_publish(svc.router(), Some(BEARER_TOKEN), &body).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(resp["code"], json!("ambiguous_outcome"));
        assert_eq!(resp["pushed_head"].as_str().unwrap().len(), 40);
    }
}
