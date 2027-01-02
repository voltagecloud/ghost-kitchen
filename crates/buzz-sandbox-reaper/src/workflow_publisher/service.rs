//! Authenticated HTTP service for isolated trusted workflow draft publication.
//!
//! Exposes `POST /v1/workflow-proposals/publish` with dedicated service bearer
//! authentication, independent `buzz_sdk::workflow_draft::verify_event_v2`
//! signature/scope validation, isolated Git tree reconstruction and workflow
//! safety review, durable atomic duplicate prevention, and isolated signing,
//! new-branch-only push, and confirmed draft PR creation.

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request as AxumRequest, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response as HttpResponse};
use axum::routing::post;
use axum::{Json, Router};
use buzz_sdk::job_events::MAX_CREATED_AT_SKEW_SECS;
use buzz_sdk::workflow_draft::{
    expected_branch_for_run, verify_event_v2, ExpectedLaunch, NormalizedWorkflowDraftScope,
    WorkflowDraftError, MERGE_MODE,
};
use nostr::Timestamp;

use super::backends::{CommitSigner, CreateDraftPrRequest, ForgeClient, ForgeError};
use super::config::{constant_time_token_eq, read_private_token, PublisherConfig};
use super::contract::{
    validate_request, ErrorCode, PublishApiError, PublishWorkflowProposalRequest,
    PublishWorkflowProposalResponse, MAX_REQUEST_BODY_BYTES,
};
use super::git_check::reconstruct_and_verify_tree;
use super::store::{AuditEntry, ProposalRecord, ProposalStatus, StateStore, StoreError};

/// Clock callback for deterministic offline tests; defaults to Unix wall clock.
pub type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Isolated trusted workflow draft publisher service state.
#[derive(Clone)]
pub struct WorkflowPublisherService {
    config: Arc<PublisherConfig>,
    bearer_token_file: Arc<PathBuf>,
    store: Arc<StateStore>,
    signer: Arc<dyn CommitSigner>,
    forge: Arc<dyn ForgeClient>,
    clock: ClockFn,
}

impl WorkflowPublisherService {
    pub fn new(
        config: PublisherConfig,
        bearer_token_file: PathBuf,
        store: StateStore,
        signer: Arc<dyn CommitSigner>,
        forge: Arc<dyn ForgeClient>,
    ) -> Self {
        Self::with_clock(
            config,
            bearer_token_file,
            store,
            signer,
            forge,
            Arc::new(|| Timestamp::now().as_secs()),
        )
    }

    pub fn with_clock(
        config: PublisherConfig,
        bearer_token_file: PathBuf,
        store: StateStore,
        signer: Arc<dyn CommitSigner>,
        forge: Arc<dyn ForgeClient>,
        clock: ClockFn,
    ) -> Self {
        Self {
            config: Arc::new(config),
            bearer_token_file: Arc::new(bearer_token_file),
            store: Arc::new(store),
            signer,
            forge,
            clock,
        }
    }

    /// Build the authenticated Axum router serving `POST /v1/workflow-proposals/publish`.
    pub fn router(self) -> Router {
        let state = Arc::new(self);
        Router::new()
            .route("/v1/workflow-proposals/publish", post(handle_publish))
            .layer(middleware::from_fn_with_state(
                Arc::clone(&state),
                require_bearer_auth,
            ))
            .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
            .with_state(state)
    }

    fn secret_strings(&self) -> Vec<String> {
        let mut secrets = Vec::new();
        if let Ok(tok) = read_private_token(&self.bearer_token_file) {
            secrets.push(tok.to_string());
        }
        for s in self.forge.redact_secrets() {
            secrets.push(s.to_string());
        }
        secrets
    }

    #[allow(clippy::too_many_arguments)]
    fn audit_refusal(
        &self,
        now: u64,
        err: &PublishApiError,
        proposal_id: Option<&str>,
        event_id: Option<&str>,
        repository: Option<&str>,
        branch: Option<&str>,
        secrets: &[&str],
    ) {
        let _ = self.store.append_audit(
            AuditEntry {
                timestamp: now,
                outcome: "refused".into(),
                error_code: Some(err.body.code),
                proposal_id: proposal_id.map(str::to_owned),
                event_id: event_id.map(str::to_owned),
                repository: repository.map(str::to_owned),
                branch: branch.map(str::to_owned),
                pushed_head: err.body.pushed_head.clone(),
                detail: err.body.error.clone(),
            },
            secrets,
        );
    }

    async fn publish_bytes(
        &self,
        body: Bytes,
    ) -> Result<PublishWorkflowProposalResponse, PublishApiError> {
        let now = (self.clock)();
        let owned_secrets = self.secret_strings();
        let secret_refs: Vec<&str> = owned_secrets.iter().map(String::as_str).collect();

        if !self.config.enabled {
            let err = PublishApiError::permission_denied(
                "trusted workflow draft publisher is disabled by default",
            );
            self.audit_refusal(now, &err, None, None, None, None, &secret_refs);
            return Err(err);
        }

        let raw_req: PublishWorkflowProposalRequest =
            serde_json::from_slice(&body).map_err(|_| {
                let err = PublishApiError::policy_denied(
                    "malformed request or invalid/missing contract fields",
                );
                self.audit_refusal(now, &err, None, None, None, None, &secret_refs);
                err
            })?;

        let proposal_id_log = raw_req.proposal_id.clone();
        let event_id_log = raw_req.approval_event.id.to_hex();
        let repo_log = raw_req.expected_launch.repository.clone();
        let branch_log = raw_req.expected_launch.branch.clone();

        let result = self.publish_inner(raw_req, now, &secret_refs).await;
        if let Err(ref err) = result {
            self.audit_refusal(
                now,
                err,
                Some(&proposal_id_log),
                Some(&event_id_log),
                Some(&repo_log),
                Some(&branch_log),
                &secret_refs,
            );
        }
        result
    }

    async fn publish_inner(
        &self,
        raw_req: PublishWorkflowProposalRequest,
        now: u64,
        secrets: &[&str],
    ) -> Result<PublishWorkflowProposalResponse, PublishApiError> {
        let req = validate_request(raw_req)?;

        if req.proposal_created_at > now.saturating_add(MAX_CREATED_AT_SKEW_SECS) {
            return Err(PublishApiError::policy_denied(
                "proposal_created_at exceeds allowed clock skew",
            ));
        }

        // Map controller IDs to trusted local enrollment & repository records.
        let (enrolled_dev, approved_repo) = self
            .config
            .resolve_binding(
                &req.expected_launch.developer,
                &req.expected_owner,
                &req.expected_agent,
                &req.expected_launch.scope.kitchen,
                &req.expected_launch.scope.project,
                &req.expected_launch.repository,
            )
            .map_err(PublishApiError::permission_denied)?;

        if req.expected_launch.base_ref != approved_repo.base_ref {
            return Err(PublishApiError::policy_denied(
                "expected_launch.base_ref does not match approved repository base_ref",
            ));
        }
        let derived_branch = expected_branch_for_run(&req.expected_launch.scope.run);
        if req.expected_launch.branch != derived_branch {
            return Err(PublishApiError::policy_denied(
                "expected_launch.branch does not match assigned run branch",
            ));
        }

        // Independently verify original signed kind-24212 v2 approval event
        // against trusted enrollment and controller bindings.
        let verified = verify_event_v2(
            &req.approval_event,
            &ExpectedLaunch {
                developer: &enrolled_dev.id,
                owner: enrolled_dev.owner_pubkey,
                agent: req.expected_agent,
                channel_id: req.expected_launch.channel_id,
                thread_root: req.expected_thread_root,
                scope: &req.expected_launch.scope,
                repository: &approved_repo.repository,
                max_expires: req.expected_launch.max_expires,
                now,
            },
        )
        .map_err(|err| match err {
            WorkflowDraftError::OwnerMismatch => {
                PublishApiError::permission_denied(err.to_string())
            }
            other => PublishApiError::policy_denied(other.to_string()),
        })?;

        // Enforce owner approval signed after proposal retention.
        if req.approval_event.created_at.as_secs() < req.proposal_created_at {
            return Err(PublishApiError::policy_denied(
                "owner approval must be signed after proposal retention",
            ));
        }

        let NormalizedWorkflowDraftScope::V2(v2) = verified.normalized().clone() else {
            return Err(PublishApiError::policy_denied(
                "only v2 workflow draft approvals are accepted",
            ));
        };

        // Cross-check every verified signed field against the request and expected_launch.
        if v2.repository != req.expected_launch.repository
            || v2.base_ref != req.expected_launch.base_ref
            || v2.base != req.expected_launch.base
            || v2.branch != req.expected_launch.branch
            || v2.paths != req.expected_launch.paths
            || v2.candidate_tree != req.candidate_tree
            || v2.patch_sha256 != req.patch_sha256
            || !v2.draft_only
            || v2.merge_mode != MERGE_MODE
        {
            return Err(PublishApiError::policy_denied(
                "signed approval event does not match proposal or expected_launch fields",
            ));
        }

        // If a durable journal entry already exists for this authenticated,
        // signature-verified proposal, surface its recoverable outcome
        // immediately (preserving `ambiguous_outcome` + `pushed_head`) rather
        // than masking it behind a remote branch-exists check.
        if let Ok(Some(existing)) = self.store.read_proposal(&req.proposal_id) {
            return Err(map_existing_proposal(existing));
        }

        // Check remote base and managed new branch BEFORE reconstruction.
        self.check_remote_base_and_branch(
            &approved_repo.repository,
            &v2.base_ref,
            &v2.base,
            &v2.branch,
            secrets,
        )
        .await?;

        // Independently reconstruct the Git tree from private patch bytes and
        // validate diff, paths, modes, case collisions, and workflow structure.
        let bare_repo = approved_repo.local_bare_repo.clone();
        let base_oid = v2.base.clone();
        let cand_tree = v2.candidate_tree.clone();
        let patch_bytes = req.patch_bytes;
        let approved_wf = approved_repo.approved_workflows.clone();
        let approved_ci = approved_repo.approved_ci_tests.clone();
        let expected_paths = v2.paths.clone();

        let verified_tree = tokio::task::spawn_blocking(move || {
            reconstruct_and_verify_tree(
                &bare_repo,
                &base_oid,
                &cand_tree,
                &patch_bytes,
                &approved_wf,
                &approved_ci,
                &expected_paths,
            )
        })
        .await
        .map_err(|_| PublishApiError::policy_denied("git verification task failed"))?
        .map_err(|err| PublishApiError::policy_denied(err.0))?;

        let event_id_hex = verified.event_id().to_hex();
        let mut journal = ProposalRecord {
            proposal_id: req.proposal_id.clone(),
            event_id: event_id_hex.clone(),
            repository: approved_repo.repository.clone(),
            base_ref: v2.base_ref.clone(),
            base: v2.base.clone(),
            branch: v2.branch.clone(),
            status: ProposalStatus::InProgress,
            pushed_head: None,
            pr_url: None,
            updated_at: now,
        };

        // Atomically claim proposal_id on disk before consuming replay or signing.
        if let Err(err) = self.store.claim_proposal(&journal) {
            return Err(match err {
                StoreError::ProposalExists(existing) => map_existing_proposal(*existing),
                _ => PublishApiError::ambiguous(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "durable proposal journal unavailable",
                    None,
                    secrets,
                ),
            });
        }

        // Consume the linear VerifiedWorkflowDraftAny proof once via durable O_CREAT|O_EXCL.
        let store = Arc::clone(&self.store);
        let proposal_id_for_replay = req.proposal_id.clone();
        let consumed = verified.into_consumed(|event_id, expires| {
            store.consume_replay_once(&event_id.to_hex(), &proposal_id_for_replay, expires, now)
        });
        let _consumed_proof = match consumed {
            Ok(proof) => proof,
            Err(StoreError::ReplayAlreadyConsumed) => {
                self.store.release_unstarted_proposal(&req.proposal_id);
                return Err(PublishApiError::policy_conflict(
                    "approval event has already been consumed",
                    None,
                ));
            }
            Err(_) => {
                self.store.release_unstarted_proposal(&req.proposal_id);
                return Err(PublishApiError::ambiguous(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "durable replay store unavailable",
                    None,
                    secrets,
                ));
            }
        };

        // Re-check exact remote base and managed new branch immediately before signing/push.
        if let Err(err) = self
            .check_remote_base_and_branch(
                &approved_repo.repository,
                &v2.base_ref,
                &v2.base,
                &v2.branch,
                secrets,
            )
            .await
        {
            journal.status = ProposalStatus::PushFailedClean;
            journal.updated_at = (self.clock)();
            let _ = self.store.update_proposal(&journal);
            return Err(err);
        }

        // Stage 1: Sign commit in isolated trusted service.
        let signed_oid = match self
            .signer
            .sign_commit(
                &approved_repo.local_bare_repo,
                &verified_tree.tree_oid,
                &v2.base,
                &req.commit_message,
            )
            .await
        {
            Ok(oid) if super::contract::is_lower_hex(&oid, 40) => oid,
            Ok(_) => {
                journal.status = ProposalStatus::SignFailed;
                journal.updated_at = (self.clock)();
                let _ = self.store.update_proposal(&journal);
                return Err(PublishApiError::sanitized(
                    StatusCode::BAD_GATEWAY,
                    ErrorCode::SignFailed,
                    "signer returned invalid commit OID",
                    None,
                    secrets,
                ));
            }
            Err(err) => {
                journal.status = ProposalStatus::SignFailed;
                journal.updated_at = (self.clock)();
                let _ = self.store.update_proposal(&journal);
                return Err(PublishApiError::sanitized(
                    StatusCode::BAD_GATEWAY,
                    ErrorCode::SignFailed,
                    err.0,
                    None,
                    secrets,
                ));
            }
        };

        // Stage 2: Push new managed branch only.
        journal.status = ProposalStatus::PushPending;
        journal.updated_at = (self.clock)();
        self.store.update_proposal(&journal).map_err(|_| {
            PublishApiError::ambiguous(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not persist push_pending journal state",
                None,
                secrets,
            )
        })?;

        if let Err(push_err) = self
            .forge
            .push_new_branch(
                &approved_repo.local_bare_repo,
                &approved_repo.repository,
                &v2.branch,
                &signed_oid,
            )
            .await
        {
            // Probe once to distinguish clean failure from ambiguous landing.
            let branch_ref = format!("refs/heads/{}", v2.branch);
            match self
                .forge
                .get_ref_oid(&approved_repo.repository, &branch_ref)
                .await
            {
                Ok(None) => {
                    journal.status = ProposalStatus::PushFailedClean;
                    journal.updated_at = (self.clock)();
                    let _ = self.store.update_proposal(&journal);
                    return Err(PublishApiError::sanitized(
                        StatusCode::BAD_GATEWAY,
                        ErrorCode::PushFailed,
                        push_err.to_string(),
                        None,
                        secrets,
                    ));
                }
                Ok(Some(remote_oid)) if remote_oid == signed_oid => {
                    journal.status = ProposalStatus::PushUncertain;
                    journal.pushed_head = Some(signed_oid.clone());
                    journal.updated_at = (self.clock)();
                    let _ = self.store.update_proposal(&journal);
                    return Err(PublishApiError::ambiguous(
                        StatusCode::BAD_GATEWAY,
                        "push errored but signed commit landed on remote branch; inspect before recovery",
                        Some(signed_oid),
                        secrets,
                    ));
                }
                _ => {
                    journal.status = ProposalStatus::PushUncertain;
                    journal.updated_at = (self.clock)();
                    let _ = self.store.update_proposal(&journal);
                    return Err(PublishApiError::ambiguous(
                        StatusCode::BAD_GATEWAY,
                        format!("push outcome uncertain: {push_err}"),
                        None,
                        secrets,
                    ));
                }
            }
        }

        journal.status = ProposalStatus::BranchPushed;
        journal.pushed_head = Some(signed_oid.clone());
        journal.updated_at = (self.clock)();
        self.store.update_proposal(&journal).map_err(|_| {
            PublishApiError::ambiguous(
                StatusCode::INTERNAL_SERVER_ERROR,
                "branch pushed but could not persist branch_pushed journal state",
                Some(signed_oid.clone()),
                secrets,
            )
        })?;

        // Stage 3: Open draft-only PR and confirm its state on the forge.
        let created = match self
            .forge
            .create_draft_pr(CreateDraftPrRequest {
                repository: approved_repo.repository.clone(),
                head_branch: v2.branch.clone(),
                base_ref: v2.base_ref.clone(),
                title: req.pr_title,
                body: req.pr_body,
            })
            .await
        {
            Ok(pr) => pr,
            Err(ForgeError::Rejected(msg)) => {
                journal.status = ProposalStatus::PrFailed;
                journal.updated_at = (self.clock)();
                let _ = self.store.update_proposal(&journal);
                return Err(PublishApiError::sanitized(
                    StatusCode::BAD_GATEWAY,
                    ErrorCode::PrFailed,
                    msg,
                    Some(signed_oid),
                    secrets,
                ));
            }
            Err(ForgeError::Uncertain(msg)) => {
                journal.status = ProposalStatus::PrUncertain;
                journal.updated_at = (self.clock)();
                let _ = self.store.update_proposal(&journal);
                return Err(PublishApiError::ambiguous(
                    StatusCode::BAD_GATEWAY,
                    msg,
                    Some(signed_oid),
                    secrets,
                ));
            }
        };

        let confirmed = match self
            .forge
            .confirm_draft_pr(&approved_repo.repository, &created.pr_url)
            .await
        {
            Ok(c)
                if c.draft
                    && c.branch == v2.branch
                    && c.base_ref == v2.base_ref
                    && c.head_commit == signed_oid =>
            {
                c
            }
            Ok(_) => {
                journal.status = ProposalStatus::PrUncertain;
                journal.updated_at = (self.clock)();
                let _ = self.store.update_proposal(&journal);
                return Err(PublishApiError::ambiguous(
                    StatusCode::BAD_GATEWAY,
                    "confirmed PR does not match draft_only=true, branch, base_ref, and signed head",
                    Some(signed_oid),
                    secrets,
                ));
            }
            Err(err) => {
                journal.status = ProposalStatus::PrUncertain;
                journal.updated_at = (self.clock)();
                let _ = self.store.update_proposal(&journal);
                return Err(PublishApiError::ambiguous(
                    StatusCode::BAD_GATEWAY,
                    format!("draft PR confirmation uncertain: {err}"),
                    Some(signed_oid),
                    secrets,
                ));
            }
        };

        journal.status = ProposalStatus::Published;
        journal.pr_url = Some(confirmed.pr_url.clone());
        journal.updated_at = (self.clock)();
        let _ = self.store.update_proposal(&journal);

        let _ = self.store.append_audit(
            AuditEntry {
                timestamp: journal.updated_at,
                outcome: "published".into(),
                error_code: None,
                proposal_id: Some(req.proposal_id),
                event_id: Some(event_id_hex),
                repository: Some(approved_repo.repository.clone()),
                branch: Some(v2.branch),
                pushed_head: Some(signed_oid.clone()),
                detail: confirmed.pr_url.clone(),
            },
            secrets,
        );

        Ok(PublishWorkflowProposalResponse {
            head_commit: signed_oid,
            pr_url: confirmed.pr_url,
            draft_only: true,
            merge_mode: MERGE_MODE.to_owned(),
        })
    }

    async fn check_remote_base_and_branch(
        &self,
        repository: &str,
        base_ref: &str,
        expected_base_oid: &str,
        branch: &str,
        secrets: &[&str],
    ) -> Result<(), PublishApiError> {
        let base_full_ref = format!("refs/heads/{base_ref}");
        let remote_base = self
            .forge
            .get_ref_oid(repository, &base_full_ref)
            .await
            .map_err(|err| {
                PublishApiError::ambiguous(
                    StatusCode::BAD_GATEWAY,
                    format!("could not verify remote base ref: {err}"),
                    None,
                    secrets,
                )
            })?;
        match remote_base {
            Some(oid) if oid == expected_base_oid => {}
            Some(_) => {
                return Err(PublishApiError::policy_denied(
                    "base commit drifted from current remote base ref",
                ));
            }
            None => {
                return Err(PublishApiError::policy_denied(
                    "configured base_ref does not exist on remote repository",
                ));
            }
        }

        let branch_full_ref = format!("refs/heads/{branch}");
        let remote_branch = self
            .forge
            .get_ref_oid(repository, &branch_full_ref)
            .await
            .map_err(|err| {
                PublishApiError::ambiguous(
                    StatusCode::BAD_GATEWAY,
                    format!("could not verify managed branch absence: {err}"),
                    None,
                    secrets,
                )
            })?;
        if remote_branch.is_some() {
            return Err(PublishApiError::policy_conflict(
                "managed draft branch already exists on remote",
                None,
            ));
        }
        Ok(())
    }
}

fn map_existing_proposal(existing: ProposalRecord) -> PublishApiError {
    match existing.status {
        ProposalStatus::InProgress | ProposalStatus::PushPending | ProposalStatus::BranchPushed => {
            PublishApiError::new(
                StatusCode::CONFLICT,
                ErrorCode::AmbiguousOutcome,
                "publication already in progress for proposal",
                existing.pushed_head,
            )
        }
        ProposalStatus::PushUncertain | ProposalStatus::PrFailed | ProposalStatus::PrUncertain => {
            PublishApiError::new(
                StatusCode::CONFLICT,
                ErrorCode::AmbiguousOutcome,
                "prior publication ended with uncertain or incomplete outcome; manual inspection required",
                existing.pushed_head,
            )
        }
        ProposalStatus::Published => PublishApiError::policy_conflict(
            "proposal has already been published",
            existing.pushed_head,
        ),
        ProposalStatus::SignFailed | ProposalStatus::PushFailedClean => {
            PublishApiError::policy_conflict(
                "proposal was already attempted; issue a fresh proposal and owner approval",
                None,
            )
        }
    }
}

async fn require_bearer_auth(
    State(service): State<Arc<WorkflowPublisherService>>,
    req: AxumRequest,
    next: Next,
) -> HttpResponse {
    if let Err(err) = authenticate(req.headers(), &service.bearer_token_file).await {
        return err.into_response();
    }
    next.run(req).await
}

async fn authenticate(
    headers: &HeaderMap,
    token_file: &Arc<PathBuf>,
) -> Result<(), PublishApiError> {
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|tok| !tok.is_empty())
        .ok_or_else(PublishApiError::unauthorized)?;
    let path = Arc::clone(token_file);
    let expected = tokio::task::spawn_blocking(move || read_private_token(&path))
        .await
        .map_err(|_| PublishApiError::permission_denied("publisher bearer auth store unavailable"))?
        .map_err(|_| {
            PublishApiError::permission_denied("publisher bearer auth store unavailable")
        })?;
    if !constant_time_token_eq(presented.as_bytes(), expected.as_bytes()) {
        return Err(PublishApiError::unauthorized());
    }
    Ok(())
}

async fn handle_publish(
    State(service): State<Arc<WorkflowPublisherService>>,
    body: Bytes,
) -> Result<Json<PublishWorkflowProposalResponse>, PublishApiError> {
    service.publish_bytes(body).await.map(Json)
}
