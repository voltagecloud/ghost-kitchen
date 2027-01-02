use super::*;
use buzz_sdk::workflow_draft::{
    expected_branch_for_run, validate_workflow_proposal, ExpectedLaunch, NormalizedWorkflowDraft,
    NormalizedWorkflowDraftV2, ValidatedWorkflowProposal, WorkflowProposalRequest, MERGE_MODE,
    PURPOSE_V2, VERSION_V2,
};
use nostr::Keys;

pub(super) struct WorkflowJournalFixture {
    pub(super) owner: nostr::PublicKey,
    pub(super) agent: nostr::PublicKey,
    pub(super) channel_id: Uuid,
    pub(super) thread_root: EventId,
    pub(super) run: String,
    pub(super) ids: ScopeIds,
    pub(super) now: u64,
    pub(super) namespace: &'static str,
    pub(super) relay_url: &'static str,
    pub(super) ingest_url: &'static str,
    pub(super) repository: &'static str,
    pub(super) cfg: ProviderConfig,
    defaults: serde_json::Map<String, serde_json::Value>,
    pub(super) scope: Options,
}

impl WorkflowJournalFixture {
    pub(super) fn new() -> Self {
        let owner = Keys::generate().public_key();
        let agent = Keys::generate().public_key();
        let channel_id = Uuid::new_v4();
        let thread_root = EventId::from_byte_array([0x77; 32]);
        let run = "d37c716d-e5dc-4178-8bb1-1cddaaa3e383".to_owned();
        let ids = ScopeIds {
            kitchen: "kitchen-1".into(),
            run: run.clone(),
            session: "session-1".into(),
            attempt: "1".into(),
            project: "ghost-kitchen".into(),
        };
        let now = Timestamp::now().as_secs();
        let namespace = "buzz-agent-staging-dev";
        let relay_url = "wss://relay.example.invalid";
        let ingest_url =
            "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events";
        let repository = "voltagecloud/ghost-kitchen";
        let image = format!("example.invalid/agent@sha256:{}", "a".repeat(64));
        let defaults = serde_json::json!({
            "image": image,
            "namespace": namespace,
            "pod_options": {
                "active_deadline_seconds": 3600,
                "tool_isolation": true,
                "enable_subagents": false
            }
        });
        let cfg = crate::config::parse(&defaults).unwrap();
        let defaults = defaults.as_object().unwrap().clone();
        let scope = Options::Thread {
            channel_id: channel_id.to_string(),
            thread_root: thread_root.to_hex(),
            recovery: None,
            swarm: None,
        };
        Self {
            owner,
            agent,
            channel_id,
            thread_root,
            run,
            ids,
            now,
            namespace,
            relay_url,
            ingest_url,
            repository,
            cfg,
            defaults,
            scope,
        }
    }

    pub(super) fn base_env(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("BUZZ_DEVELOPER_ID".into(), "dev".into()),
            ("BUZZ_JOB_EVENT_REPOSITORY".into(), self.repository.into()),
        ])
    }

    pub(super) fn workflow_draft_v1(&self) -> NormalizedWorkflowDraft {
        NormalizedWorkflowDraft {
            repository: self.repository.into(),
            base_ref: "main".into(),
            base: "0".repeat(40),
            path: ".github/workflows/ci.yml".into(),
            content_sha256: "a".repeat(64),
            template_path: None,
            run: self.run.clone(),
            branch: expected_branch_for_run(&self.run),
            owner: self.owner.to_hex(),
            expires: self.now + 1800,
            merge_mode: MERGE_MODE.into(),
        }
    }

    pub(super) fn workflow_draft_v2(&self) -> NormalizedWorkflowDraftV2 {
        NormalizedWorkflowDraftV2 {
            version: VERSION_V2,
            purpose: PURPOSE_V2.into(),
            repository: self.repository.into(),
            base_ref: "main".into(),
            base: "da95a2b7c79bd3d4591da31a599fd87e2add8ac0".into(),
            paths: vec![
                ".github/workflows/ci.yml".into(),
                "ci/tests/smoke.py".into(),
            ],
            candidate_tree: "b".repeat(40),
            patch_sha256: "c".repeat(64),
            draft_only: true,
            run: self.run.clone(),
            branch: expected_branch_for_run(&self.run),
            owner: self.owner.to_hex(),
            expires: self.now + 1800,
            merge_mode: MERGE_MODE.into(),
        }
    }

    pub(super) fn validated_proposal(&self) -> ValidatedWorkflowProposal {
        let req = WorkflowProposalRequest {
            base: "47e023a88d035bd9bf4f27ce70b028a05bcb6451".into(),
            paths: vec![
                ".github/workflows/ci.yml".into(),
                "ci/tests/smoke.py".into(),
            ],
            expires_at: self.now + 1800,
        };
        let expected = ExpectedLaunch {
            developer: "dev",
            owner: self.owner,
            agent: self.agent,
            channel_id: self.channel_id,
            thread_root: self.thread_root,
            scope: &self.ids,
            repository: self.repository,
            max_expires: None,
            now: self.now,
        };
        validate_workflow_proposal(&req, &expected).unwrap()
    }

    pub(super) fn make_pin(&self, key: Vec<u8>) -> String {
        let file = hex::encode(Sha256::digest(key));
        let binding = serde_json::to_vec(&(
            self.namespace,
            &self.owner,
            self.relay_url,
            self.channel_id.to_string(),
            self.thread_root.to_hex(),
            &file,
        ))
        .unwrap();
        format!("job-{}", &hex::encode(Sha256::digest(binding))[..48])
    }

    pub(super) fn http_env(
        &self,
        pin: Option<String>,
        extra: &[(&str, &str)],
    ) -> BTreeMap<String, String> {
        let mut env = BTreeMap::from([
            ("BUZZ_DEVELOPER_ID".into(), "dev".into()),
            ("BUZZ_RELAY_URL".into(), self.relay_url.into()),
            ("BUZZ_JOB_EVENT_REPOSITORY".into(), self.repository.into()),
            (
                "BUZZ_JOB_EVENT_SCOPE".into(),
                serde_json::to_string(&self.ids).unwrap(),
            ),
            ("BUZZ_JOB_EVENT_SOCKET".into(), SOCKET.into()),
            (INGEST_URL.into(), self.ingest_url.into()),
            (
                INGEST_TOKEN_FILE.into(),
                buzz_sdk::isolation::JOB_INGEST_TOKEN_PATH.into(),
            ),
            (ISOLATED.into(), "1".into()),
            (INGEST_TOKEN_DATA.into(), "tok".into()),
        ]);
        if let Some(pin) = pin {
            env.insert(PIN.into(), pin);
        }
        for (k, v) in extra {
            env.insert((*k).into(), (*v).into());
        }
        env
    }

    pub(super) fn resolve_env(
        &self,
        mut env: BTreeMap<String, String>,
    ) -> Result<Option<Journal>, &'static str> {
        let state = crate::sandbox_fake::Shared::default();
        let target = Target::Managed {
            client: crate::sandbox_fake::client(&state),
            owner: self.owner,
            agent: self.agent,
            namespace: self.namespace.into(),
            defaults: self.defaults.clone(),
            gate: None,
            env: BTreeMap::new(),
        };
        let trusted = TrustedJournalEnv::extract_from_env(&mut env);
        Journal::resolve(&target, Some(&trusted), &self.cfg, &self.scope, &env)
    }

    pub(super) fn resolve_http_ordinary_journal(&self) -> Journal {
        let key = serde_json::to_vec(&("http-ingest-v1", &self.agent, &self.ids, self.ingest_url))
            .unwrap();
        let pin = self.make_pin(key);
        let env = self.http_env(Some(pin), &[]);
        self.resolve_env(env).unwrap().unwrap()
    }

    pub(super) fn resolve_http_proposal_journal(&self, raw_prop: &str) -> Journal {
        let key = serde_json::to_vec(&(
            "http-ingest-wf-proposal-v1",
            &self.agent,
            &self.ids,
            self.ingest_url,
            raw_prop,
        ))
        .unwrap();
        let pin = self.make_pin(key);
        let env = self.http_env(Some(pin), &[(WORKFLOW_PROPOSAL, raw_prop)]);
        self.resolve_env(env).unwrap().unwrap()
    }

    pub(super) fn grant_env(
        &self,
        controller: &Keys,
        expires_at: u64,
        pin: Option<String>,
        extra: &[(&str, &str)],
    ) -> BTreeMap<String, String> {
        let grant = ScopeGrant::sign(
            controller,
            &self.agent,
            (
                self.ids.kitchen.as_str(),
                self.ids.run.as_str(),
                self.ids.session.as_str(),
                self.ids.attempt.as_str(),
            ),
            &[self.ids.project.as_str()],
            expires_at,
        )
        .unwrap();
        let mut env = BTreeMap::from([
            ("BUZZ_DEVELOPER_ID".into(), "dev".into()),
            ("BUZZ_RELAY_URL".into(), self.relay_url.into()),
            ("BUZZ_JOB_EVENT_REPOSITORY".into(), self.repository.into()),
            (
                "BUZZ_JOB_EVENT_OWNER".into(),
                controller.public_key().to_hex(),
            ),
            (
                "BUZZ_JOB_EVENT_GRANT".into(),
                serde_json::to_string(&grant.to_tag().unwrap()).unwrap(),
            ),
            (
                "BUZZ_JOB_EVENT_SCOPE".into(),
                serde_json::to_string(&self.ids).unwrap(),
            ),
            ("BUZZ_JOB_EVENT_SOCKET".into(), SOCKET.into()),
            (ISOLATED.into(), "1".into()),
        ]);
        if let Some(pin) = pin {
            env.insert(PIN.into(), pin);
        }
        for (k, v) in extra {
            env.insert((*k).into(), (*v).into());
        }
        env
    }

    pub(super) fn strip_request_env(
        env_vars: BTreeMap<String, String>,
    ) -> crate::wire::DeployRequest {
        let mut request: crate::wire::DeployRequest = serde_json::from_value(serde_json::json!({
            "agent": {
                "relay_url": "wss://r",
                "private_key_nsec": "nsec1x",
                "env_vars": env_vars
            },
            "provider_config": {}
        }))
        .unwrap();
        Target::strip_enrolled_logins(&mut request);
        request
    }
}

#[tokio::test]
async fn workflow_draft_v1_and_v2_journal_validation_and_strip() {
    let fx = WorkflowJournalFixture::new();
    let env = fx.base_env();
    let raw_v1 = serde_json::to_string(&fx.workflow_draft_v1()).unwrap();
    let raw_v2 = serde_json::to_string(&fx.workflow_draft_v2()).unwrap();

    // Expiry boundary and grant-bounded max_expires fail closed for both v1 and v2.
    for (label, raw) in [("v1", &raw_v1), ("v2", &raw_v2)] {
        assert_eq!(
            validate_journal_workflow_draft(
                raw,
                true,
                &env,
                &fx.owner,
                &fx.ids,
                None,
                fx.now + 1800
            ),
            Err(REFUSED),
            "{label} must fail at expiry boundary"
        );
        assert_eq!(
            validate_journal_workflow_draft(
                raw,
                true,
                &env,
                &fx.owner,
                &fx.ids,
                Some(fx.now + 900),
                fx.now,
            ),
            Err(REFUSED),
            "{label} must fail when exceeding grant max_expires"
        );

        // Scope drift: wrong owner, wrong run ID, wrong repo, or missing repo.
        let other_owner = Keys::generate().public_key();
        assert_eq!(
            validate_journal_workflow_draft(raw, true, &env, &other_owner, &fx.ids, None, fx.now),
            Err(REFUSED),
            "{label} must fail on owner drift"
        );
        let mut wrong_ids = fx.ids.clone();
        wrong_ids.run = "00000000-0000-4000-8000-000000000000".into();
        assert_eq!(
            validate_journal_workflow_draft(raw, true, &env, &fx.owner, &wrong_ids, None, fx.now),
            Err(REFUSED),
            "{label} must fail on run drift"
        );
        let mut wrong_repo = env.clone();
        wrong_repo.insert("BUZZ_JOB_EVENT_REPOSITORY".into(), "other/repo".into());
        assert_eq!(
            validate_journal_workflow_draft(
                raw,
                true,
                &wrong_repo,
                &fx.owner,
                &fx.ids,
                None,
                fx.now
            ),
            Err(REFUSED),
            "{label} must fail on repository drift"
        );
        let mut missing_repo = env.clone();
        missing_repo.remove("BUZZ_JOB_EVENT_REPOSITORY");
        assert_eq!(
            validate_journal_workflow_draft(
                raw,
                true,
                &missing_repo,
                &fx.owner,
                &fx.ids,
                None,
                fx.now,
            ),
            Err(REFUSED),
            "{label} must fail when repository is absent"
        );
    }

    // Additional forbidden mode combinations fail closed.
    for forbidden in [
        "BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION",
        "BUZZ_JOB_EVENT_REVIEW_PR",
        WORKFLOW_PROPOSAL,
    ] {
        let mut bad_env = env.clone();
        bad_env.insert(forbidden.into(), "1".into());
        assert_eq!(
            validate_journal_workflow_draft(
                &raw_v2, true, &bad_env, &fx.owner, &fx.ids, None, fx.now,
            ),
            Err(REFUSED),
            "expected refusal when {forbidden} is set"
        );
    }

    // Real Journal::resolve for HTTP-ingest v2 workflow draft succeeds with its
    // dedicated pin, refuses an ordinary pin, and refuses unpinned WORKFLOW_DRAFT.
    let wf_http_key = serde_json::to_vec(&(
        "http-ingest-wf-v1",
        &fx.agent,
        &fx.ids,
        fx.ingest_url,
        &raw_v2,
    ))
    .unwrap();
    let wf_http_pin = fx.make_pin(wf_http_key);
    let resolved_wf = fx
        .resolve_env(fx.http_env(Some(wf_http_pin), &[(WORKFLOW_DRAFT, &raw_v2)]))
        .unwrap()
        .unwrap();
    assert!(!resolved_wf.workflow_proposal_only);
    assert!(!resolved_wf
        .launch_intent()
        .ends_with(WORKFLOW_PROPOSAL_SUFFIX));

    let ordinary_pin = fx.make_pin(
        serde_json::to_vec(&("http-ingest-v1", &fx.agent, &fx.ids, fx.ingest_url)).unwrap(),
    );
    assert!(fx
        .resolve_env(fx.http_env(Some(ordinary_pin), &[(WORKFLOW_DRAFT, &raw_v2)]))
        .is_err());
    let mut unpinned_env = fx.http_env(None, &[(WORKFLOW_DRAFT, &raw_v2)]);
    unpinned_env.remove(ISOLATED);
    assert!(fx.resolve_env(unpinned_env).is_err());

    // Real Journal::resolve for grant-backed v1 workflow draft enforces grant max_expires.
    let controller = Keys::generate();
    let wf_grant_key = serde_json::to_vec(&(
        "grant-wf-v1",
        controller.public_key(),
        &fx.agent,
        &fx.ids,
        &raw_v1,
    ))
    .unwrap();
    let wf_grant_pin = fx.make_pin(wf_grant_key);
    assert!(fx
        .resolve_env(fx.grant_env(
            &controller,
            fx.now + 3600,
            Some(wf_grant_pin.clone()),
            &[(WORKFLOW_DRAFT, &raw_v1)],
        ))
        .unwrap()
        .is_some());
    assert!(fx
        .resolve_env(fx.grant_env(
            &controller,
            fx.now + 900,
            Some(wf_grant_pin),
            &[(WORKFLOW_DRAFT, &raw_v1)],
        ))
        .is_err());

    // Stripping WORKFLOW_DRAFT preserves unrelated non-enrolled env vars.
    let stripped = WorkflowJournalFixture::strip_request_env(BTreeMap::from([
        (WORKFLOW_DRAFT.into(), raw_v1),
        ("CUSTOM_VAR".into(), "keep".into()),
    ]));
    assert!(!stripped.agent.env_vars.contains_key(WORKFLOW_DRAFT));
    assert_eq!(
        stripped
            .agent
            .env_vars
            .get("CUSTOM_VAR")
            .map(String::as_str),
        Some("keep")
    );
}

#[tokio::test]
async fn journal_workflow_proposal_validates_bounds_and_denies_reuse_or_mixed_modes() {
    let fx = WorkflowJournalFixture::new();
    let raw_prop = fx.validated_proposal().into_env_json().unwrap();
    let raw_v2 = serde_json::to_string(&fx.workflow_draft_v2()).unwrap();
    let env = fx.base_env();

    // Additional validation bounds: case-insensitive publish policy, grant max_expires,
    // and identity/scope drift (agent, owner, developer, channel, thread_root).
    let mut lower_policy = env.clone();
    lower_policy.insert("order_up_publish_policy".into(), "allow".into());
    assert_eq!(
        validate_journal_workflow_proposal(
            &raw_prop,
            true,
            &lower_policy,
            &fx.owner,
            &fx.agent,
            &fx.channel_id.to_string(),
            &fx.thread_root.to_hex(),
            &fx.ids,
            None,
            fx.now,
        ),
        Err(REFUSED)
    );
    assert_eq!(
        validate_journal_workflow_proposal(
            &raw_prop,
            true,
            &env,
            &fx.owner,
            &fx.agent,
            &fx.channel_id.to_string(),
            &fx.thread_root.to_hex(),
            &fx.ids,
            Some(fx.now + 900),
            fx.now,
        ),
        Err(REFUSED)
    );
    let other_agent = Keys::generate().public_key();
    assert_eq!(
        validate_journal_workflow_proposal(
            &raw_prop,
            true,
            &env,
            &fx.owner,
            &other_agent,
            &fx.channel_id.to_string(),
            &fx.thread_root.to_hex(),
            &fx.ids,
            None,
            fx.now,
        ),
        Err(REFUSED)
    );
    let other_owner = Keys::generate().public_key();
    assert_eq!(
        validate_journal_workflow_proposal(
            &raw_prop,
            true,
            &env,
            &other_owner,
            &fx.agent,
            &fx.channel_id.to_string(),
            &fx.thread_root.to_hex(),
            &fx.ids,
            None,
            fx.now,
        ),
        Err(REFUSED)
    );
    for bad_dev in ["other-dev", "   "] {
        let mut dev_env = env.clone();
        dev_env.insert("BUZZ_DEVELOPER_ID".into(), bad_dev.into());
        assert_eq!(
            validate_journal_workflow_proposal(
                &raw_prop,
                true,
                &dev_env,
                &fx.owner,
                &fx.agent,
                &fx.channel_id.to_string(),
                &fx.thread_root.to_hex(),
                &fx.ids,
                None,
                fx.now,
            ),
            Err(REFUSED)
        );
    }
    assert_eq!(
        validate_journal_workflow_proposal(
            &raw_prop,
            true,
            &env,
            &fx.owner,
            &fx.agent,
            &Uuid::new_v4().to_string(),
            &fx.thread_root.to_hex(),
            &fx.ids,
            None,
            fx.now,
        ),
        Err(REFUSED)
    );
    assert_eq!(
        validate_journal_workflow_proposal(
            &raw_prop,
            true,
            &env,
            &fx.owner,
            &fx.agent,
            &fx.channel_id.to_string(),
            &EventId::from_byte_array([0x88; 32]).to_hex(),
            &fx.ids,
            None,
            fx.now,
        ),
        Err(REFUSED)
    );

    // Real resolution with distinct HTTP-ingest pins for proposal-only vs ordinary journals.
    let prop_journal = fx.resolve_http_proposal_journal(&raw_prop);
    let ordinary_journal = fx.resolve_http_ordinary_journal();
    assert_ne!(prop_journal.pin, ordinary_journal.pin);
    let prop_intent = prop_journal.launch_intent();
    assert!(prop_intent.ends_with(WORKFLOW_PROPOSAL_SUFFIX));
    assert_eq!(
        Journal::check_previous(&prop_intent, Some(&prop_journal)),
        Ok(())
    );
    assert_eq!(
        Journal::check_previous(&prop_intent, Some(&ordinary_journal)),
        Err(REFUSED)
    );
    assert_eq!(Journal::check_previous(&prop_intent, None), Err(REFUSED));
    assert_eq!(
        Journal::check_previous(&ordinary_journal.launch_intent(), Some(&prop_journal)),
        Err(REFUSED)
    );

    // Real resolution refuses mixed WORKFLOW_DRAFT + WORKFLOW_PROPOSAL, wrong pins,
    // and unpinned WORKFLOW_PROPOSAL.
    assert!(fx
        .resolve_env(fx.http_env(
            Some(prop_journal.pin.clone()),
            &[(WORKFLOW_PROPOSAL, &raw_prop), (WORKFLOW_DRAFT, &raw_v2)],
        ))
        .is_err());
    assert!(fx
        .resolve_env(fx.http_env(
            Some(ordinary_journal.pin.clone()),
            &[(WORKFLOW_PROPOSAL, &raw_prop)],
        ))
        .is_err());
    let mut unpinned_env = fx.http_env(None, &[(WORKFLOW_PROPOSAL, &raw_prop)]);
    unpinned_env.remove(ISOLATED);
    assert!(fx.resolve_env(unpinned_env).is_err());

    // Grant-backed proposal resolution enforces grant expiry and pin binding.
    let controller = Keys::generate();
    let grant_prop_pin = fx.make_pin(
        serde_json::to_vec(&(
            "grant-wf-proposal-v1",
            controller.public_key(),
            &fx.agent,
            &fx.ids,
            &raw_prop,
        ))
        .unwrap(),
    );
    let grant_prop = fx
        .resolve_env(fx.grant_env(
            &controller,
            fx.now + 3600,
            Some(grant_prop_pin.clone()),
            &[(WORKFLOW_PROPOSAL, &raw_prop)],
        ))
        .unwrap()
        .unwrap();
    assert!(grant_prop.workflow_proposal_only);
    assert_ne!(grant_prop.pin, prop_journal.pin);
    assert!(fx
        .resolve_env(fx.grant_env(
            &controller,
            fx.now + 900,
            Some(grant_prop_pin),
            &[(WORKFLOW_PROPOSAL, &raw_prop)],
        ))
        .is_err());

    // Stripping WORKFLOW_PROPOSAL preserves unrelated non-enrolled env vars.
    let stripped = WorkflowJournalFixture::strip_request_env(BTreeMap::from([
        (WORKFLOW_PROPOSAL.into(), raw_prop),
        ("CUSTOM_VAR".into(), "keep".into()),
    ]));
    assert!(!stripped.agent.env_vars.contains_key(WORKFLOW_PROPOSAL));
    assert_eq!(
        stripped
            .agent
            .env_vars
            .get("CUSTOM_VAR")
            .map(String::as_str),
        Some("keep")
    );
}
