use buzz_core::playbook_workflow::{
    build_playbook_workflow_yaml, PlaybookSchedule, PlaybookWorkflowSpec,
};
use buzz_core::shared_memory::MemoryScope;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::client::{
    extract_d_tag, extract_relay_response_field, normalize_write_response, print_create_response,
    BuzzClient,
};
use crate::commands::mem_shared_learner::find_existing_workflow_for_update;
use crate::error::CliError;
use crate::validate::{parse_uuid, read_or_stdin, sdk_err, validate_uuid};

// TODO(phase-4): Replace raw nostr::EventBuilder usage with buzz-sdk builder functions

/// List workflows in a channel — query kind:30620 workflow definition events.
pub async fn cmd_list_workflows(client: &BuzzClient, channel_id: &str) -> Result<(), CliError> {
    validate_uuid(channel_id)?;
    let filter = serde_json::json!({
        "kinds": [30620],
        "#h": [channel_id]
    });
    let resp = client.query(&filter).await?;
    let events: Vec<serde_json::Value> = serde_json::from_str(&resp).unwrap_or_default();
    let workflows: Vec<serde_json::Value> = events
        .iter()
        .map(|e| {
            serde_json::json!({
                "workflow_id": extract_d_tag(e),
                "content": e.get("content").and_then(|v| v.as_str()).unwrap_or(""),
                "created_at": e.get("created_at").and_then(|v| v.as_u64()).unwrap_or(0),
                "pubkey": e.get("pubkey").and_then(|v| v.as_str()).unwrap_or(""),
            })
        })
        .collect();
    let output = serde_json::to_string(&workflows).unwrap_or_default();
    println!("{output}");
    Ok(())
}

/// Get a single workflow definition.
pub async fn cmd_get_workflow(client: &BuzzClient, workflow_id: &str) -> Result<(), CliError> {
    validate_uuid(workflow_id)?;
    let filter = serde_json::json!({
        "kinds": [30620],
        "#d": [workflow_id]
    });
    let resp = client.query(&filter).await?;
    let events: Vec<serde_json::Value> = serde_json::from_str(&resp).unwrap_or_default();
    if let Some(e) = events.first() {
        let normalized = serde_json::json!({
            "workflow_id": extract_d_tag(e),
            "content": e.get("content").and_then(|v| v.as_str()).unwrap_or(""),
            "created_at": e.get("created_at").and_then(|v| v.as_u64()).unwrap_or(0),
            "pubkey": e.get("pubkey").and_then(|v| v.as_str()).unwrap_or(""),
        });
        println!("{normalized}");
    } else {
        println!("null");
    }
    Ok(())
}

/// Read durable run history and the decisions needed by waiting runs.
pub async fn cmd_get_workflow_runs(
    client: &BuzzClient,
    workflow_id: &str,
    limit: Option<u32>,
) -> Result<(), CliError> {
    validate_uuid(workflow_id)?;
    let limit = limit.unwrap_or(20).clamp(1, 100);
    let response = client
        .get_authed(&format!("/workflows/{workflow_id}/runs?limit={limit}"))
        .await?;
    let history: serde_json::Value = serde_json::from_str(&response)
        .map_err(|e| CliError::Other(format!("invalid workflow history: {e}")))?;
    if !history.get("runs").is_some_and(serde_json::Value::is_array) {
        return Err(CliError::Other("workflow history is missing runs".into()));
    }
    println!("{history}");
    Ok(())
}

/// Create a workflow — sign and submit a kind:30620 event.
pub async fn cmd_create_workflow(
    client: &BuzzClient,
    channel_id: &str,
    yaml: &str,
) -> Result<(), CliError> {
    let channel_uuid = parse_uuid(channel_id)?;
    let yaml_definition = read_or_stdin(yaml)?;

    let workflow_id = uuid::Uuid::new_v4();
    let builder = buzz_sdk::build_workflow_def(channel_uuid, workflow_id, &yaml_definition)
        .map_err(sdk_err)?;
    let event = client.sign_event(builder)?;

    let resp = client.submit_event(event).await?;
    let final_workflow_id = extract_relay_response_field(&resp, "workflow_id")
        .unwrap_or_else(|| workflow_id.to_string());
    print_create_response(&resp, "workflow_id", &final_workflow_id);
    Ok(())
}

/// Update a workflow — sign and submit an updated kind:30620 event with same d-tag.
pub async fn cmd_update_workflow(
    client: &BuzzClient,
    channel_id: &str,
    workflow_id: &str,
    yaml: &str,
) -> Result<(), CliError> {
    let channel_uuid = parse_uuid(channel_id)?;
    let wf_uuid = parse_uuid(workflow_id)?;
    let yaml_definition = read_or_stdin(yaml)?;

    let filter = serde_json::json!({
        "kinds": [30620],
        "#d": [workflow_id]
    });
    let resp = client.query(&filter).await?;
    let events: Vec<serde_json::Value> = serde_json::from_str(&resp).unwrap_or_default();
    let expected_revision = events
        .first()
        .and_then(|event| event.get("id"))
        .and_then(|id| id.as_str())
        .ok_or_else(|| CliError::NotFound(format!("workflow {workflow_id} not found")))?;

    let builder =
        buzz_sdk::build_workflow_update(channel_uuid, wf_uuid, &yaml_definition, expected_revision)
            .map_err(sdk_err)?;
    let event = client.sign_event(builder)?;

    let resp = client.submit_event(event).await?;
    println!("{}", normalize_write_response(&resp));
    Ok(())
}

/// Delete a workflow — sign and submit a kind:5 deletion event.
pub async fn cmd_delete_workflow(client: &BuzzClient, workflow_id: &str) -> Result<(), CliError> {
    let wf_uuid = parse_uuid(workflow_id)?;
    let keys = client.keys();

    let builder =
        buzz_sdk::build_workflow_delete(&keys.public_key().to_hex(), wf_uuid).map_err(sdk_err)?;
    let event = client.sign_event(builder)?;

    let resp = client.submit_event(event).await?;
    println!("{}", normalize_write_response(&resp));
    Ok(())
}

/// Trigger a workflow — sign and submit a kind:46020 event.
///
/// When `inputs` is provided, it is parsed as a JSON object and used as the
/// event content (MCP parity). When omitted, the event content is `{}`.
pub async fn cmd_trigger_workflow(
    client: &BuzzClient,
    workflow_id: &str,
    inputs: Option<&str>,
) -> Result<(), CliError> {
    let wf_uuid = parse_uuid(workflow_id)?;

    if let Some(raw) = inputs {
        // Parse and validate it is a JSON object, then build the event manually
        // so we can embed the inputs as the event content.
        let parsed: serde_json::Value = serde_json::from_str(raw)
            .map_err(|e| CliError::Usage(format!("--inputs is not valid JSON: {e}")))?;
        if !parsed.is_object() {
            return Err(CliError::Usage("--inputs must be a JSON object".into()));
        }
        let content = serde_json::to_string(&parsed).unwrap_or_default();
        use nostr::{EventBuilder, Kind, Tag};
        let tags = vec![Tag::parse(["d", &wf_uuid.to_string()])
            .map_err(|e| CliError::Other(format!("tag error: {e}")))?];
        let builder = EventBuilder::new(
            Kind::Custom(buzz_sdk::kind::KIND_WORKFLOW_TRIGGER as u16),
            &content,
        )
        .tags(tags);
        let event = client.sign_event(builder)?;
        let resp = client.submit_event(event).await?;
        println!("{}", normalize_write_response(&resp));
    } else {
        let builder = buzz_sdk::build_workflow_trigger(wf_uuid).map_err(sdk_err)?;
        let event = client.sign_event(builder)?;
        let resp = client.submit_event(event).await?;
        println!("{}", normalize_write_response(&resp));
    }
    Ok(())
}

/// Approve or deny a workflow step — sign and submit a kind:46030 (grant) or 46031 (deny) event.
pub async fn cmd_approve_step(
    client: &BuzzClient,
    approval_token: Option<&str>,
    approval_ref: Option<&str>,
    approved: bool,
    note: Option<&str>,
) -> Result<(), CliError> {
    let token_hash = match (approval_token, approval_ref) {
        (Some(token), None) => {
            validate_uuid(token)?;
            hex::encode(Sha256::digest(token.as_bytes()))
        }
        (None, Some(reference))
            if reference.len() == 64 && reference.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            reference.to_ascii_lowercase()
        }
        _ => {
            return Err(CliError::Usage(
                "provide --approval-ref <64 hex> or legacy --token <UUID>".into(),
            ))
        }
    };
    let content = note.unwrap_or("");
    let builder =
        buzz_sdk::build_workflow_approval(&token_hash, approved, content).map_err(sdk_err)?;
    let event = client.sign_event(builder)?;

    let resp = client.submit_event(event).await?;
    println!("{}", normalize_write_response(&resp));
    Ok(())
}

/// Idempotently install or update a `kind:30620` workflow definition in `target_channel`
/// by matching its `name` field among existing definitions authored by the CLI key.
pub(crate) async fn install_or_update_workflow(
    client: &BuzzClient,
    target_channel: Uuid,
    expected_name: &str,
    yaml: &str,
) -> Result<String, CliError> {
    let (workflow_id, builder) = if let Some((existing_id, expected_revision)) =
        find_existing_workflow_for_update(client, target_channel, expected_name).await?
    {
        (
            existing_id,
            buzz_sdk::build_workflow_update(target_channel, existing_id, yaml, &expected_revision)
                .map_err(sdk_err)?,
        )
    } else {
        let new_id = Uuid::new_v4();
        (
            new_id,
            buzz_sdk::build_workflow_def(target_channel, new_id, yaml).map_err(sdk_err)?,
        )
    };
    let event = client.sign_event(builder)?;
    let resp = client.submit_event(event).await?;
    let final_id = extract_relay_response_field(&resp, "workflow_id")
        .unwrap_or_else(|| workflow_id.to_string());
    print_create_response(&resp, "workflow_id", &final_id);
    Ok(final_id)
}

/// `buzz workflows playbook` — render or idempotently install a scheduled playbook workflow.
#[allow(clippy::too_many_arguments)]
pub async fn cmd_playbook_workflow(
    client: &BuzzClient,
    skill: &str,
    workspace: bool,
    channel: Option<Uuid>,
    agent: &str,
    cron: Option<&str>,
    interval: Option<&str>,
    prefs_slug: Option<&str>,
    workflow_channel: Option<Uuid>,
    install: bool,
) -> Result<(), CliError> {
    let scope = match (workspace, channel) {
        (true, None) => MemoryScope::Workspace,
        (false, Some(channel_id)) => MemoryScope::Channel { channel_id },
        (true, Some(_)) => {
            return Err(CliError::Usage(
                "--workspace and --channel are mutually exclusive".into(),
            ));
        }
        (false, None) => {
            return Err(CliError::Usage(
                "specify either --workspace or --channel <uuid>".into(),
            ));
        }
    };

    let schedule = match (cron, interval) {
        (Some(expr), None) => PlaybookSchedule::Cron(expr.to_string()),
        (None, Some(dur)) => PlaybookSchedule::Interval(dur.to_string()),
        (Some(_), Some(_)) => {
            return Err(CliError::Usage(
                "--cron and --interval are mutually exclusive".into(),
            ));
        }
        (None, None) => {
            return Err(CliError::Usage(
                "specify either --cron <expr> or --interval <dur>".into(),
            ));
        }
    };

    let mut spec = PlaybookWorkflowSpec::new(skill, scope, agent, schedule);
    spec.prefs_slug = prefs_slug.map(str::to_string);

    let yaml = build_playbook_workflow_yaml(&spec).map_err(|e| CliError::Usage(e.to_string()))?;
    if !install {
        print!("{yaml}");
        return Ok(());
    }

    let target_channel = match (workflow_channel, scope) {
        (Some(wf_ch), MemoryScope::Channel { channel_id }) if wf_ch != channel_id => {
            return Err(CliError::Usage(format!(
                "--workflow-channel ({wf_ch}) must match --channel ({channel_id}) for channel-scoped playbooks"
            )));
        }
        (Some(wf_ch), _) => wf_ch,
        (None, MemoryScope::Channel { channel_id }) => channel_id,
        (None, MemoryScope::Workspace) => {
            return Err(CliError::Usage(
                "--workflow-channel <uuid> is required with --install --workspace".into(),
            ));
        }
    };

    let expected_name = spec
        .workflow_name()
        .map_err(|e| CliError::Usage(e.to_string()))?;
    install_or_update_workflow(client, target_channel, &expected_name, &yaml).await?;
    Ok(())
}

pub async fn dispatch(cmd: crate::WorkflowsCmd, client: &BuzzClient) -> Result<(), CliError> {
    use crate::WorkflowsCmd;
    match cmd {
        WorkflowsCmd::List { channel } => cmd_list_workflows(client, &channel).await,
        WorkflowsCmd::Get { workflow } => cmd_get_workflow(client, &workflow).await,
        WorkflowsCmd::Create { channel, yaml } => {
            cmd_create_workflow(client, &channel, &yaml).await
        }
        WorkflowsCmd::Update {
            channel,
            workflow,
            yaml,
        } => cmd_update_workflow(client, &channel, &workflow, &yaml).await,
        WorkflowsCmd::Delete { workflow } => cmd_delete_workflow(client, &workflow).await,
        WorkflowsCmd::Trigger { workflow, inputs } => {
            cmd_trigger_workflow(client, &workflow, inputs.as_deref()).await
        }
        WorkflowsCmd::Runs { workflow, limit } => {
            cmd_get_workflow_runs(client, &workflow, limit).await
        }
        WorkflowsCmd::Approve {
            token,
            approval_ref,
            approved,
            note,
        } => {
            // approved is already a bool — no parse_bool_flag needed
            cmd_approve_step(
                client,
                token.as_deref(),
                approval_ref.as_deref(),
                approved,
                note.as_deref(),
            )
            .await
        }
        WorkflowsCmd::Playbook {
            skill,
            workspace,
            channel,
            agent,
            cron,
            interval,
            prefs_slug,
            workflow_channel,
            install,
        } => {
            cmd_playbook_workflow(
                client,
                &skill,
                workspace,
                channel,
                &agent,
                cron.as_deref(),
                interval.as_deref(),
                prefs_slug.as_deref(),
                workflow_channel,
                install,
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{routing::post, Json, Router};
    use buzz_workflow::schema::parse_yaml;
    use buzz_workflow::{ActionDef, TriggerDef};
    use nostr::{Event, Keys};

    use super::*;

    #[test]
    fn playbook_workflow_yaml_passes_buzz_workflow_schema_and_literal_invariants() {
        let ch = Uuid::new_v4();
        let specs = [
            PlaybookWorkflowSpec::new(
                "skill/morning-brief",
                MemoryScope::Workspace,
                "Assistant",
                PlaybookSchedule::Cron("0 14 * * 1-5".into()),
            ),
            PlaybookWorkflowSpec::new(
                "skill/ops/triage",
                MemoryScope::Channel { channel_id: ch },
                "OpsBot",
                PlaybookSchedule::Interval("30m".into()),
            ),
        ];

        for spec in specs {
            let yaml = build_playbook_workflow_yaml(&spec).expect("render playbook yaml");
            let (def, _) = parse_yaml(&yaml).expect("buzz-workflow must parse playbook yaml");
            assert!(def.enabled);
            assert!(matches!(def.trigger, TriggerDef::Schedule { .. }));
            assert_eq!(def.steps.len(), 1);
            let step = &def.steps[0];
            let ActionDef::SendMessage {
                ref text,
                reply_in_thread,
                ..
            } = step.action
            else {
                panic!("expected send_message step");
            };
            assert!(!reply_in_thread);
            assert!(text.starts_with(&format!("@{} ", spec.agent_name)));
            assert!(
                !text.contains("{{") && !text.contains("}}"),
                "playbook workflow must remain pure literal for scheduled_literal provenance"
            );
        }
    }

    #[tokio::test]
    async fn playbook_install_creates_then_idempotently_updates_workflow() {
        let keys = Keys::generate();
        let target_ch = Uuid::new_v4();
        let stored: Arc<Mutex<Vec<Event>>> = Arc::new(Mutex::new(Vec::new()));

        let app = Router::new()
            .route(
                "/query",
                post({
                    let stored = Arc::clone(&stored);
                    move |Json(_filter): Json<serde_json::Value>| {
                        let stored = Arc::clone(&stored);
                        async move { Json(serde_json::json!(*stored.lock().unwrap())) }
                    }
                }),
            )
            .route(
                "/events",
                post({
                    let stored = Arc::clone(&stored);
                    move |Json(ev): Json<Event>| {
                        let stored = Arc::clone(&stored);
                        async move {
                            stored.lock().unwrap().push(ev);
                            Json(serde_json::json!({"accepted": true, "message": ""}))
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = BuzzClient::new(format!("http://{addr}"), keys, None, None).unwrap();

        // Workspace install without --workflow-channel fails closed
        let err = cmd_playbook_workflow(
            &client,
            "skill/morning-brief",
            true,
            None,
            "Assistant",
            Some("0 14 * * 1-5"),
            None,
            None,
            None,
            true,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CliError::Usage(_)));
        assert!(stored.lock().unwrap().is_empty());

        // Channel-scoped install rejects mismatched --workflow-channel (trust-scope isolation)
        let other_ch = Uuid::new_v4();
        let err = cmd_playbook_workflow(
            &client,
            "skill/morning-brief",
            false,
            Some(target_ch),
            "Assistant",
            Some("0 14 * * 1-5"),
            None,
            None,
            Some(other_ch),
            true,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CliError::Usage(_)));
        assert!(stored.lock().unwrap().is_empty());

        // Channel-scoped install defaults target channel to --channel
        cmd_playbook_workflow(
            &client,
            "skill/morning-brief",
            false,
            Some(target_ch),
            "Assistant",
            Some("0 14 * * 1-5"),
            None,
            None,
            None,
            true,
        )
        .await
        .unwrap();

        assert_eq!(stored.lock().unwrap().len(), 1);
        let first_d = stored.lock().unwrap()[0]
            .tags
            .iter()
            .find_map(|t| {
                (t.as_slice().first().map(String::as_str) == Some("d"))
                    .then(|| t.as_slice()[1].clone())
            })
            .unwrap();
        let first_id = stored.lock().unwrap()[0].id.to_hex();

        // Second install updates the same workflow ID with expected-revision
        cmd_playbook_workflow(
            &client,
            "skill/morning-brief",
            false,
            Some(target_ch),
            "Assistant",
            None,
            Some("1h"),
            None,
            None,
            true,
        )
        .await
        .unwrap();

        let events = stored.lock().unwrap();
        assert_eq!(events.len(), 2);
        let second_d = events[1]
            .tags
            .iter()
            .find_map(|t| {
                (t.as_slice().first().map(String::as_str) == Some("d"))
                    .then(|| t.as_slice()[1].clone())
            })
            .unwrap();
        let second_rev = events[1]
            .tags
            .iter()
            .find_map(|t| {
                (t.as_slice().first().map(String::as_str) == Some("expected-revision"))
                    .then(|| t.as_slice()[1].clone())
            })
            .unwrap();
        assert_eq!(second_d, first_d);
        assert_eq!(second_rev, first_id);
        server.abort();
    }
}
