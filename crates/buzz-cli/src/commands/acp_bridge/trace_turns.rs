//! A read-only join. Keep session updates on the private session/load path.
use super::*;
use buzz_sdk::job_events::TurnTrace;
use nostr::Timestamp;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(rename = "sessionId")]
    session: String,
    channel: uuid::Uuid,
    trace: TurnTrace,
}

pub(super) async fn authorize<R: BridgeRelay>(relay: &R, scope: &Scope) -> Result<(), CliError> {
    let signer = scope.signer.public_key();
    if signer == scope.owner {
        return Ok(());
    }
    let grants = buzz_sdk::gateway::lookup(
        |mut filter| {
            filter["consistency"] = json!("strong");
            relay.query(filter)
        },
        scope.owner,
        &[scope.owner],
        Timestamp::now().as_secs(),
    )
    .await?;
    if grants
        .iter()
        .any(|grant| grant.gateway() == signer && grant.is_live_at(Timestamp::now().as_secs()))
    {
        Ok(())
    } else {
        Err(problem("live gateway grant required"))
    }
}

pub(super) async fn lookup<R: BridgeRelay>(
    relay: &R,
    scope: &Scope,
    workspaces: &workspaces::Cache,
    params: Value,
) -> Result<Value, CliError> {
    let unavailable = || problem("trace unavailable");
    let request: Request = serde_json::from_value(params).map_err(|_| unavailable())?;
    let agent = scope.agent.ok_or_else(unavailable)?;
    let root = EventId::from_hex(&request.session).map_err(|_| unavailable())?;
    authorize(relay, scope).await?;
    let (events, channel) = load_events(relay, scope, workspaces, &request.session).await?;
    if channel != request.channel || !events.iter().any(|event| involves(scope, event)) {
        return Err(unavailable());
    }
    let parts = transcripts::fetch_parts(relay, scope, agent, channel, root).await?;
    let turns = transcripts::assemble(scope, agent, channel, root, parts);
    let mut references = Vec::new();
    for turn in turns {
        let turn_ref = &turn.payload.turn_id;
        let Some(id) = request.trace.evidence_id(turn_ref) else {
            continue;
        };
        if turn.payload.job_evidence_id.as_ref() == Some(&id) {
            references.push(json!({"turn_ref":turn_ref,"evidence_id":id}));
        }
    }
    // No cached authorization or transcript survives a reconnect or a slow read.
    authorize(relay, scope).await?;
    if !Memberships::default().read(relay, scope, channel).await? {
        return Err(unavailable());
    }
    if references.is_empty() {
        return Ok(json!({"turns":[]}));
    }
    Ok(
        json!({"trace_id":request.trace.trace_id,"attempt":request.trace.attempt,
              "role":request.trace.role,"turns":references}),
    )
}
