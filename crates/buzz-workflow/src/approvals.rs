//! Durable approval dispatch. Decisions remain queued as waiting runs until a
//! dispatcher owns the run's database session lock. Interrupted external work
//! fails visibly instead of replaying effects whose outcome is unknown.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use buzz_db::workflow::{ApprovalStatus, RunStatus, WorkflowRunFailure};

use crate::{executor, ApprovalRecoveryGuard, WorkflowEngine, WorkflowError};

impl WorkflowEngine {
    /// Recover pending decisions and expire gates across active communities.
    /// Safe to call on every relay replica and after a relay restart.
    pub async fn recover_approvals(self: &Arc<Self>) -> Result<(), WorkflowError> {
        let Some(guard) = ApprovalRecoveryGuard::try_acquire(&self.approval_recovery_active) else {
            return Ok(());
        };
        self.recover_approvals_with_guard_and_shutdown(guard, Arc::new(AtomicBool::new(false)))
            .await
    }

    pub(crate) async fn recover_approvals_with_guard_and_shutdown(
        self: &Arc<Self>,
        _guard: ApprovalRecoveryGuard,
        shutdown: Arc<AtomicBool>,
    ) -> Result<(), WorkflowError> {
        if shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        for (community, candidate) in self.db.actionable_workflow_approvals().await? {
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            let Some(mut lease) = self
                .db
                .try_lock_approval_run(community, candidate.run_id)
                .await?
            else {
                continue;
            };
            let approval = self
                .db
                .get_approval_by_stored_hash(community, &candidate.token)
                .await?;
            let run = self.db.get_workflow_run(community, approval.run_id).await?;
            if run.status == RunStatus::Running
                && approval.status == ApprovalStatus::Granted
                && run.current_step == approval.step_index + 1
            {
                let claim = run
                    .trigger_context
                    .as_ref()
                    .and_then(|context| context.get("approval_claim"))
                    .and_then(|value| value.as_str())
                    .and_then(|value| uuid::Uuid::parse_str(value).ok())
                    .map(|generation| buzz_db::workflow::ApprovalRunClaim {
                        community_id: community,
                        run_id: run.id,
                        generation,
                    });
                self.db.save_workflow_run_state(community, run.id, claim.as_ref(),
                    buzz_db::workflow::WorkflowRunState {
                        status: RunStatus::Failed, current_step: run.current_step, trace: &run.execution_trace,
                        failure: Some(WorkflowRunFailure {
                            code: "approval_resume_interrupted",
                            message: "approval execution was interrupted; effects may have occurred; inspect before starting a new run",
                        }),
                    }).await?;
                continue;
            }
            if run.status != RunStatus::WaitingApproval || run.current_step != approval.step_index {
                continue;
            }
            match approval.status {
                ApprovalStatus::Pending => {
                    self.db
                        .expire_workflow_approval(community, &approval)
                        .await?;
                }
                ApprovalStatus::Denied | ApprovalStatus::Expired => {
                    self.db
                        .cancel_decided_workflow_approval(community, &approval)
                        .await?;
                }
                ApprovalStatus::Granted => {
                    let Ok(dispatch_permit) = self.approval_dispatch.clone().try_acquire_owned()
                    else {
                        continue;
                    };
                    let Ok(run_permit) = self.run_semaphore.clone().try_acquire_owned() else {
                        continue;
                    };
                    let result = async {
                        let snapshot = run
                            .trigger_context
                            .as_ref()
                            .and_then(|context| context.get("approval_definition"))
                            .ok_or_else(|| {
                                WorkflowError::InvalidDefinition(
                                    "approval definition snapshot missing".into(),
                                )
                            })?;
                        let def: crate::WorkflowDef = serde_json::from_value(snapshot.clone())
                            .map_err(|e| WorkflowError::InvalidDefinition(e.to_string()))?;
                        let workflow = self.db.get_workflow(community, run.workflow_id).await?;
                        if serde_json::to_value(&def)
                            .map_err(|e| WorkflowError::InvalidDefinition(e.to_string()))?
                            != serde_json::to_value(
                                serde_json::from_value::<crate::WorkflowDef>(
                                    workflow.definition.clone(),
                                )
                                .map_err(|e| WorkflowError::InvalidDefinition(e.to_string()))?,
                            )
                            .map_err(|e| WorkflowError::InvalidDefinition(e.to_string()))?
                        {
                            return Err(WorkflowError::InvalidDefinition(
                                "workflow changed while awaiting approval; start a new run".into(),
                            ));
                        }
                        let channel = workflow.channel_id.ok_or_else(|| {
                            WorkflowError::Unauthorized("workflow has no channel".into())
                        })?;
                        self.check_owner_authority(
                            community,
                            channel,
                            &workflow.owner_pubkey,
                            &def,
                        )
                        .await?;
                        let ctx = run.trigger_context.as_ref().ok_or_else(|| {
                            WorkflowError::InvalidDefinition("trigger context missing".into())
                        })?;
                        let ctx = serde_json::from_value(ctx.clone()).map_err(|e| {
                            WorkflowError::InvalidDefinition(format!(
                                "invalid trigger context: {e}"
                            ))
                        })?;
                        let mut outputs: std::collections::HashMap<String, serde_json::Value> = run
                            .execution_trace
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|entry| {
                                Some((
                                    entry.get("step_id")?.as_str()?.to_owned(),
                                    entry.get("output")?.clone(),
                                ))
                            })
                            .collect();
                        outputs.insert(approval.step_id.clone(), serde_json::json!({
                            "approved": true, "approver_pubkey": approval.approver_pubkey.as_ref().map(hex::encode),
                            "note": approval.note,
                        }));
                        Ok::<_, WorkflowError>((def, ctx, outputs, workflow.definition_hash))
                    }
                    .await;
                    // No action has started: transient lookup failures leave the grant queued.
                    if let Err(WorkflowError::Database(_)) = &result {
                        return result.map(|_| ());
                    }
                    let revision = match &result {
                        Ok((_, _, _, revision)) => revision.clone(),
                        Err(_) => {
                            self.db
                                .get_workflow(community, run.workflow_id)
                                .await?
                                .definition_hash
                        }
                    };
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    let Some(claim) = lease.claim(&approval, &revision).await? else {
                        continue;
                    };
                    #[cfg(test)]
                    if let Some(hook) = self.post_approval_claim_hook.get() {
                        hook();
                    }
                    let engine = Arc::clone(self);
                    tokio::spawn(async move {
                        let _capacity = (dispatch_permit, run_permit);
                        let result = match result {
                            Ok((def, ctx, outputs, _)) => {
                                executor::execute_approved_run(
                                    &engine,
                                    &claim,
                                    &mut lease,
                                    &def,
                                    &ctx,
                                    approval.step_index as usize + 1,
                                    outputs,
                                )
                                .await
                            }
                            Err(error) => Err((
                                error,
                                crate::PartialProgress {
                                    step_index: run.current_step as usize,
                                    trace: vec![],
                                },
                            )),
                        };
                        // Do not publish a stale completion after losing the session
                        // that excluded other recovery workers.
                        if let Err(error) = lease.check_connection().await {
                            tracing::error!(run_id = %run.id, error = %WorkflowError::from(error).log_text(), "Approval worker lost its session; durable recovery will reconcile");
                            return;
                        }
                        engine
                            .finalize_run_with_claim(
                                community,
                                run.id,
                                result,
                                run.execution_trace.as_array().cloned(),
                                Some(&claim),
                            )
                            .await;
                    });
                }
            }
        }
        Ok(())
    }
}
