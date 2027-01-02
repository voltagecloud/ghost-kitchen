use super::*;

#[test]
fn workflow_draft_v1_and_v2_journal_validation_and_strip() {
    use buzz_sdk::workflow_draft::{
        expected_branch_for_run, NormalizedWorkflowDraft, NormalizedWorkflowDraftV2, MERGE_MODE,
        PURPOSE_V2, VERSION_V2,
    };

    let owner = nostr::Keys::generate().public_key();
    let run = "d37c716d-e5dc-4178-8bb1-1cddaaa3e383".to_owned();
    let ids = ScopeIds {
        kitchen: "k".into(),
        run: run.clone(),
        session: "s".into(),
        attempt: "1".into(),
        project: "ghost-kitchen".into(),
    };
    let now = Timestamp::now().as_secs();
    let mut env = BTreeMap::new();
    env.insert(
        "BUZZ_JOB_EVENT_REPOSITORY".into(),
        "voltagecloud/ghost-kitchen".into(),
    );

    let v1 = NormalizedWorkflowDraft {
        repository: "voltagecloud/ghost-kitchen".into(),
        base_ref: "main".into(),
        base: "0".repeat(40),
        path: ".github/workflows/ci.yml".into(),
        content_sha256: "a".repeat(64),
        template_path: None,
        run: run.clone(),
        branch: expected_branch_for_run(&run),
        owner: owner.to_hex(),
        expires: now + 1800,
        merge_mode: MERGE_MODE.into(),
    };
    let raw_v1 = serde_json::to_string(&v1).unwrap();
    assert_eq!(
        validate_journal_workflow_draft(&raw_v1, true, &env, &owner, &ids, None, now),
        Ok(())
    );
    // Non-isolated fails closed.
    assert_eq!(
        validate_journal_workflow_draft(&raw_v1, false, &env, &owner, &ids, None, now),
        Err(REFUSED)
    );

    let v2 = NormalizedWorkflowDraftV2 {
        version: VERSION_V2,
        purpose: PURPOSE_V2.into(),
        repository: "voltagecloud/ghost-kitchen".into(),
        base_ref: "main".into(),
        base: "da95a2b7c79bd3d4591da31a599fd87e2add8ac0".into(),
        paths: vec![
            ".github/workflows/ci.yml".into(),
            "ci/tests/smoke.py".into(),
        ],
        candidate_tree: "b".repeat(40),
        patch_sha256: "c".repeat(64),
        draft_only: true,
        run: run.clone(),
        branch: expected_branch_for_run(&run),
        owner: owner.to_hex(),
        expires: now + 1800,
        merge_mode: MERGE_MODE.into(),
    };
    let raw_v2 = serde_json::to_string(&v2).unwrap();
    assert_eq!(
        validate_journal_workflow_draft(&raw_v2, true, &env, &owner, &ids, None, now),
        Ok(())
    );
    // Combining with read-only or parent_pr fails closed.
    for forbidden in [
        "BUZZ_JOB_EVENT_READ_ONLY",
        "BUZZ_JOB_EVENT_PARENT_PR",
        "BUZZ_JOB_EVENT_REVISION",
    ] {
        let mut bad_env = env.clone();
        bad_env.insert(forbidden.into(), "1".into());
        assert_eq!(
            validate_journal_workflow_draft(&raw_v2, true, &bad_env, &owner, &ids, None, now),
            Err(REFUSED),
            "expected refusal when {forbidden} is set"
        );
    }

    // Unmanaged Target::Kubeconfig strips BUZZ_JOB_EVENT_WORKFLOW_DRAFT.
    let mut request: crate::wire::DeployRequest = serde_json::from_value(serde_json::json!({
        "agent": {
            "relay_url": "wss://r",
            "private_key_nsec": "nsec1x",
            "env_vars": { WORKFLOW_DRAFT: raw_v2 }
        },
        "provider_config": {}
    }))
    .unwrap();
    Target::strip_enrolled_logins(&mut request);
    assert!(!request.agent.env_vars.contains_key(WORKFLOW_DRAFT));
}

#[tokio::test]
async fn journal_workflow_proposal_validates_bounds_and_denies_reuse_or_mixed_modes() {
    use buzz_sdk::workflow_draft::{
        expected_branch_for_run, validate_workflow_proposal, ExpectedLaunch,
        WorkflowProposalRequest,
    };

    let owner = nostr::Keys::generate().public_key();
    let agent = nostr::Keys::generate().public_key();
    let now = Timestamp::now().as_secs();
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
    let req = WorkflowProposalRequest {
        base: "47e023a88d035bd9bf4f27ce70b028a05bcb6451".into(),
        paths: vec![
            ".github/workflows/ci.yml".into(),
            "ci/tests/smoke.py".into(),
        ],
        expires_at: now + 1800,
    };
    let expected = ExpectedLaunch {
        developer: "dev",
        owner,
        agent,
        channel_id,
        thread_root,
        scope: &ids,
        repository: "voltagecloud/ghost-kitchen",
        max_expires: None,
        now,
    };
    let validated = validate_workflow_proposal(&req, &expected).unwrap();
    assert_eq!(validated.normalized().branch, expected_branch_for_run(&run));
    let raw_prop = validated.into_env_json().unwrap();

    let mut env = BTreeMap::new();
    env.insert("BUZZ_DEVELOPER_ID".into(), "dev".into());
    env.insert(
        "BUZZ_JOB_EVENT_REPOSITORY".into(),
        "voltagecloud/ghost-kitchen".into(),
    );
    assert_eq!(
        validate_journal_workflow_proposal(
            &raw_prop,
            true,
            &env,
            &owner,
            &agent,
            &channel_id.to_string(),
            &thread_root.to_hex(),
            &ids,
            None,
            now,
        ),
        Ok(())
    );
    // Non-isolated or mixed modes fail closed.
    assert_eq!(
        validate_journal_workflow_proposal(
            &raw_prop,
            false,
            &env,
            &owner,
            &agent,
            &channel_id.to_string(),
            &thread_root.to_hex(),
            &ids,
            None,
            now,
        ),
        Err(REFUSED)
    );
    for forbidden in [
        "BUZZ_JOB_EVENT_READ_ONLY",
        "BUZZ_JOB_EVENT_REVIEW_PR",
        "BUZZ_JOB_EVENT_PARENT_PR",
        "BUZZ_JOB_EVENT_REVISION",
        "BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION",
        WORKFLOW_DRAFT,
        "ORDER_UP_PUBLISH_POLICY",
    ] {
        let mut bad_env = env.clone();
        bad_env.insert(forbidden.into(), "1".into());
        assert_eq!(
            validate_journal_workflow_proposal(
                &raw_prop,
                true,
                &bad_env,
                &owner,
                &agent,
                &channel_id.to_string(),
                &thread_root.to_hex(),
                &ids,
                None,
                now,
            ),
            Err(REFUSED),
            "expected refusal when {forbidden} is set"
        );
    }

    // Expired or wrong repo / thread fails closed.
    assert_eq!(
        validate_journal_workflow_proposal(
            &raw_prop,
            true,
            &env,
            &owner,
            &agent,
            &channel_id.to_string(),
            &thread_root.to_hex(),
            &ids,
            None,
            now + 1800,
        ),
        Err(REFUSED)
    );
    let mut wrong_repo = env.clone();
    wrong_repo.insert("BUZZ_JOB_EVENT_REPOSITORY".into(), "other/repo".into());
    assert_eq!(
        validate_journal_workflow_proposal(
            &raw_prop,
            true,
            &wrong_repo,
            &owner,
            &agent,
            &channel_id.to_string(),
            &thread_root.to_hex(),
            &ids,
            None,
            now,
        ),
        Err(REFUSED)
    );

    // Resolve real proposal-only and ordinary journals through Journal::resolve so
    // checkpoint isolation and journal recovery checks remain compatible with main.
    let relay_url = "wss://relay.example.invalid";
    let ingest_url = "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events";
    let namespace = "buzz-agent-staging-dev";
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
    let state = crate::sandbox_fake::Shared::default();
    let target = Target::Managed {
        client: crate::sandbox_fake::client(&state),
        owner,
        agent,
        namespace: namespace.into(),
        defaults: defaults.as_object().unwrap().clone(),
        gate: None,
        env: BTreeMap::new(),
    };
    let scope = Options::Thread {
        channel_id: channel_id.to_string(),
        thread_root: thread_root.to_hex(),
        recovery: None,
        swarm: None,
    };

    let make_pin = |key: Vec<u8>| -> String {
        let file = hex::encode(Sha256::digest(key));
        let binding = serde_json::to_vec(&(
            namespace,
            &owner,
            relay_url,
            channel_id.to_string(),
            thread_root.to_hex(),
            &file,
        ))
        .unwrap();
        format!("job-{}", &hex::encode(Sha256::digest(binding))[..48])
    };

    let prop_key = serde_json::to_vec(&(
        "http-ingest-wf-proposal-v1",
        &agent,
        &ids,
        ingest_url,
        &raw_prop,
    ))
    .unwrap();
    let prop_pin = make_pin(prop_key);
    let mut prop_env = BTreeMap::new();
    prop_env.insert("BUZZ_DEVELOPER_ID".into(), "dev".into());
    prop_env.insert("BUZZ_RELAY_URL".into(), relay_url.into());
    prop_env.insert(
        "BUZZ_JOB_EVENT_REPOSITORY".into(),
        "voltagecloud/ghost-kitchen".into(),
    );
    prop_env.insert(
        "BUZZ_JOB_EVENT_SCOPE".into(),
        serde_json::to_string(&ids).unwrap(),
    );
    prop_env.insert("BUZZ_JOB_EVENT_SOCKET".into(), SOCKET.into());
    prop_env.insert(INGEST_URL.into(), ingest_url.into());
    prop_env.insert(
        INGEST_TOKEN_FILE.into(),
        buzz_sdk::isolation::JOB_INGEST_TOKEN_PATH.into(),
    );
    prop_env.insert(WORKFLOW_PROPOSAL.into(), raw_prop.clone());
    prop_env.insert(PIN.into(), prop_pin);
    prop_env.insert(ISOLATED.into(), "1".into());
    prop_env.insert(INGEST_TOKEN_DATA.into(), "tok".into());
    let prop_trusted = TrustedJournalEnv::extract_from_env(&mut prop_env);
    let prop_journal = Journal::resolve(&target, Some(&prop_trusted), &cfg, &scope, &prop_env)
        .unwrap()
        .unwrap();

    let ord_key = serde_json::to_vec(&("http-ingest-v1", &agent, &ids, ingest_url)).unwrap();
    let ord_pin = make_pin(ord_key);
    let mut ord_env = BTreeMap::new();
    ord_env.insert("BUZZ_DEVELOPER_ID".into(), "dev".into());
    ord_env.insert("BUZZ_RELAY_URL".into(), relay_url.into());
    ord_env.insert(
        "BUZZ_JOB_EVENT_SCOPE".into(),
        serde_json::to_string(&ids).unwrap(),
    );
    ord_env.insert("BUZZ_JOB_EVENT_SOCKET".into(), SOCKET.into());
    ord_env.insert(INGEST_URL.into(), ingest_url.into());
    ord_env.insert(
        INGEST_TOKEN_FILE.into(),
        buzz_sdk::isolation::JOB_INGEST_TOKEN_PATH.into(),
    );
    ord_env.insert(PIN.into(), ord_pin);
    ord_env.insert(ISOLATED.into(), "1".into());
    ord_env.insert(INGEST_TOKEN_DATA.into(), "tok".into());
    let ord_trusted = TrustedJournalEnv::extract_from_env(&mut ord_env);
    let ordinary_journal = Journal::resolve(&target, Some(&ord_trusted), &cfg, &scope, &ord_env)
        .unwrap()
        .unwrap();

    let prop_intent = prop_journal.launch_intent();
    assert!(prop_intent.ends_with(":workflow-proposal-v1"));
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

    // Unmanaged Target::Kubeconfig strips BUZZ_JOB_EVENT_WORKFLOW_PROPOSAL.
    let mut request: crate::wire::DeployRequest = serde_json::from_value(serde_json::json!({
        "agent": {
            "relay_url": "wss://r",
            "private_key_nsec": "nsec1x",
            "env_vars": { WORKFLOW_PROPOSAL: raw_prop }
        },
        "provider_config": {}
    }))
    .unwrap();
    Target::strip_enrolled_logins(&mut request);
    assert!(!request.agent.env_vars.contains_key(WORKFLOW_PROPOSAL));
}
