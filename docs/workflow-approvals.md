# Workflow approval gates

A workflow pauses before its gated action until an authorized channel member grants the request.
The relay stores the gate, run step, definition snapshot, and execution trace in one transaction.
Paseo reads this state through the CLI.

```mermaid
flowchart LR
    running[Running] --> waiting[Waiting for decision]
    waiting -->|Authorized grant| resume[Resume once]
    waiting -->|Deny or deadline| cancelled[Cancelled]
    resume --> completed[Completed]
    resume -->|Interrupted execution| failed[Failed: inspect effects]
```

## Create and decide

Use `request_approval` before the action that needs approval.
Set `from` to the exact public key of the deciding identity.
The selector must be literal; trigger data and previous outputs cannot choose the approver.
The display message can use templates.
For Paseo, use the gateway public key that signs the developer's decision.
The identity must remain a posting member of the workflow's channel.
An explicit `any` selector permits any posting member; empty selectors and display names are unsupported.

```yaml
name: approved-message
trigger:
  on: schedule
  interval: 1h
steps:
  - id: decision
    action: request_approval
    from: '<deciding-identity-64-character-hex-key>'
    message: Send the scheduled message?
    timeout: 24h
  - id: send
    action: send_message
    text: Approved scheduled message
```

Create the workflow with `buzz workflows create --channel <uuid> --yaml -`.
Supply the definition through standard input.
For integration triggers, retain the required source-author allowlist documented in [NIP-IG](nips/NIP-IG.md).

Read `buzz workflows runs --workflow <uuid>`.
One authorized read snapshot returns runs, their approval history, origin, and durable execution trace.
The pending prompt is bound to its exact approval reference.
Finished history retains the decision, actual signer, and note, including gates addressed to `any`.
Waiting runs also include `waiting_for`.
Show the prompt, deciding identity, deadline, and run ID before requesting a decision.

```sh
buzz workflows approve --approval-ref <hex-from-approvals> --approved true
buzz workflows approve --approval-ref <hex-from-approvals> --approved false --note 'Revise the plan'
```

Paseo exposes these writes through `buzz_write` operation `workflow_decide`.
Its assistant must receive the developer's explicit decision first.
Read operations cannot submit decisions.
Legacy `--token <UUID>` remains supported for callers holding raw tokens.

## Interpret status

| Observable state | Meaning | Next action |
|---|---|---|
| `waiting_approval`, pending gate | Normal wait for a decision | Show prompt, identity, deadline, and origin |
| Granted gate, waiting run | Durable dispatch is queued | Read again after the recovery sweep |
| `completed` | Granted execution finished | Inspect the trace and resulting thread |
| `cancelled`, `approval_denied` | Approver declined | Revise before starting another run |
| `cancelled`, `approval_expired` | Deadline elapsed | Obtain a fresh decision through a new run |
| `cancelled`, `workflow_disabled` | Workflow became inactive before continuation | Review its lifecycle state before starting another run |
| `failed`, `approval_resume_interrupted` | Execution stopped with uncertain effects | Inspect effects before starting another run |
| `failed`, `invalid_definition` | Snapshot missing or workflow changed while waiting | Review the definition and start a new run |

Signed decisions and gate transitions commit together.
Retrying the same signed event returns duplicate success.
A different event cannot decide an already resolved gate.
The decision locks its gate before checking wall-clock expiry.
Granting after the deadline is rejected even if the transaction began earlier.

## Recovery and compatibility

Every relay replica sweeps actionable gates on its existing 60-second scheduler tick.
The sweep dispatches at most four continuation workers without waiting for their external actions.
Denial and expiry settlement can proceed while another continuation waits.
A committed decision also requests an immediate sweep.
A database session lock excludes simultaneous dispatchers for the same community and run.
The holding session must atomically claim the granted gate before executing actions.
The claim locks the workflow row and verifies the revision observed during preflight.
The executor checks the lock session before every action.
Continuation writes must match that claim generation.
Relay-owned messages check the generation in the transaction that persists the message.
Waiting gates survive relay restart.
A grant committed before restart remains queued until a dispatcher resumes it.

An interrupted resumed run fails visibly instead of repeating external effects with uncertain outcomes.
This is not an exactly-once guarantee for arbitrary external services.
Completed and skipped steps before the gate are preserved and are not replayed.
The owner must retain channel authority when execution resumes.
A changed workflow definition fails the suspended run instead of executing newly edited steps under an older decision.

This change uses existing tables and enum values, without a schema migration.
Old relay binaries do not recover the new waiting gates.
The first production rollout must drain old relay replicas before the new version writes gates.
Use the chart's supported `Recreate` strategy for that separately authorized rollout.
Do not mix old approval handlers with the new dispatcher.
Before rollback, stop decisions and drain or cancel waiting runs with compatible code.
Stop compatible replicas before restarting old binaries.

## Rollout boundary

Verify changed relay behavior against an actual local Sandbox relay and disposable PostgreSQL.
Do not provision a staging relay or deploy the shared production relay for this work.
The production approval lifecycle depends on a future, separately authorized production relay rollout.
Paseo's new decision operation is usable only with a compatible relay.
Record local and staging component evidence separately.
