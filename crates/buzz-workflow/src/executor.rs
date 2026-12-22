//! Sequential workflow executor.
//!
//! Responsibilities:
//! - Template variable resolution (`{{trigger.X}}`, `{{steps.ID.output.X}}`)
//! - Condition evaluation (`if:` expressions via `evalexpr`)
//! - Sequential step dispatch
//! - Execution trace updates in DB
//!
//! Action dispatch uses placeholder implementations that log intent.
//! Real event emission is wired in WF-07/08 (relay integration).

use std::collections::HashMap;

use buzz_core::tenant::CommunityId;
use evalexpr::HashMapContext;
use nostr::ToBech32;
use serde_json::Value as JsonValue;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::error::WorkflowError;
use crate::schema::{ActionDef, Step, WorkflowDef};
use crate::WorkflowEngine;

/// Data extracted from the triggering event, passed to every step.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TriggerContext {
    /// Stored schedule trigger captured by the scheduler or owner-authorized manual trigger.
    /// This server field is separate from untrusted inputs; old contexts default to false.
    #[serde(default)]
    pub scheduled: bool,
    /// Message content (message_posted trigger).
    pub text: String,
    /// Pubkey of the event author (hex string).
    pub author: String,
    /// Channel UUID as string.
    pub channel_id: String,
    /// Unix timestamp of the triggering event (as string for template use).
    pub timestamp: String,
    /// Emoji name (reaction_added trigger).
    pub emoji: String,
    /// Event ID of the triggering message (hex string).
    pub message_id: String,
    /// True when the triggering event is itself a threaded reply (carries a
    /// NIP-10 `reply`/`root` marker e-tag). Lets a `message_posted` filter
    /// select only top-level messages via `trigger_is_reply == false`.
    pub is_reply: bool,
    /// Arbitrary webhook body fields (webhook trigger).
    pub webhook_fields: HashMap<String, String>,
}

impl TriggerContext {
    /// Look up a trigger field by name.
    ///
    /// Returns `Some(&str)` for known fields; for webhook triggers, also
    /// checks `webhook_fields`. Returns `None` for unknown names.
    pub fn get_field(&self, name: &str) -> Option<&str> {
        match name {
            "text" => Some(&self.text),
            "author" => Some(&self.author),
            "channel_id" => Some(&self.channel_id),
            "timestamp" => Some(&self.timestamp),
            "emoji" => Some(&self.emoji),
            "message_id" => Some(&self.message_id),
            other => self.webhook_fields.get(other).map(|s| s.as_str()),
        }
    }
}

/// Resolve `{{trigger.X}}` and `{{steps.ID.output.X}}` placeholders in a string.
///
/// Supports filters:
/// - `| truncate(N)` — truncate to N characters
/// - `| npub` — encode a hex pubkey as its full bech32 `npub` (non-pubkey
///   values pass through unchanged); `truncate_pubkey` is a legacy alias
///
/// Unknown `{{keys}}` are left as literal text (no error, no substitution).
pub fn resolve_template(
    template: &str,
    trigger_ctx: &TriggerContext,
    step_outputs: &HashMap<String, JsonValue>,
) -> Result<String, WorkflowError> {
    if !template.contains("{{") {
        return Ok(template.to_owned());
    }

    let mut result = String::with_capacity(template.len());
    let mut remaining = template;

    while let Some(start) = remaining.find("{{") {
        result.push_str(&remaining[..start]);
        remaining = &remaining[start + 2..];

        let end = match remaining.find("}}") {
            Some(e) => e,
            None => {
                // Unclosed `{{` — emit literally and stop.
                result.push_str("{{");
                result.push_str(remaining);
                return Ok(result);
            }
        };

        let expr = remaining[..end].trim();
        remaining = &remaining[end + 2..];

        // Split on `|` to extract filters.
        let mut parts = expr.splitn(2, '|');
        let var_path = parts.next().unwrap_or("").trim();
        let filter = parts.next().map(|s| s.trim());

        let raw_value = resolve_variable(var_path, trigger_ctx, step_outputs);

        let value = match (raw_value, filter) {
            (Some(v), Some(f)) => apply_filter(v, f)?,
            (Some(v), None) => v,
            (None, _) => {
                // Unknown variable — emit the original `{{expr}}` literally.
                result.push_str("{{");
                result.push_str(expr);
                result.push_str("}}");
                continue;
            }
        };

        result.push_str(&value);
    }

    result.push_str(remaining);
    Ok(result)
}

/// Resolve a single variable path to its string value.
fn resolve_variable(
    path: &str,
    trigger_ctx: &TriggerContext,
    step_outputs: &HashMap<String, JsonValue>,
) -> Option<String> {
    if let Some(field) = path.strip_prefix("trigger.") {
        return trigger_ctx.get_field(field).map(|s| s.to_owned());
    }

    // Pattern: `steps.STEP_ID.output.FIELD`
    if let Some(rest) = path.strip_prefix("steps.") {
        let mut parts = rest.splitn(3, '.');
        let step_id = parts.next()?;
        let middle = parts.next()?; // must be "output"
        let field = parts.next()?;

        if middle != "output" {
            return None;
        }

        let output = step_outputs.get(step_id)?;
        return json_get_str(output, field);
    }

    None
}

/// Navigate a JSON value by a single key and return it as a string.
fn json_get_str(value: &JsonValue, key: &str) -> Option<String> {
    match value {
        JsonValue::Object(map) => {
            let v = map.get(key)?;
            Some(json_to_string(v))
        }
        _ => None,
    }
}

/// Convert a JSON value to a plain string for template substitution.
fn json_to_string(v: &JsonValue) -> String {
    match v {
        JsonValue::String(s) => s.clone(),
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::Number(n) => n.to_string(),
        JsonValue::Null => String::new(),
        other => other.to_string(),
    }
}

/// Apply a filter expression to a resolved value.
fn apply_filter(value: String, filter: &str) -> Result<String, WorkflowError> {
    let filter = filter.trim();

    if let Some(inner) = filter
        .strip_prefix("truncate(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let n: usize = inner.trim().parse().map_err(|_| {
            WorkflowError::TemplateError(format!("truncate() requires a number, got: {inner}"))
        })?;
        let truncated: String = value.chars().take(n).collect();
        return Ok(truncated);
    }

    // `npub` (alias `truncate_pubkey`): full bech32 npub — truncated prefixes are grindable.
    if filter == "npub" || filter == "truncate_pubkey" {
        if let Ok(pk) = nostr::PublicKey::from_hex(&value) {
            return Ok(pk.to_bech32().unwrap_or(value));
        }
        return Ok(value);
    }

    Err(WorkflowError::TemplateError(format!(
        "unknown filter: {filter}"
    )))
}

/// Build an `evalexpr::HashMapContext` from trigger context and step outputs.
///
/// Variable names use underscores (not dots) because `evalexpr` does not
/// support dotted identifiers:
///
/// | YAML reference                    | evalexpr variable         |
/// |-----------------------------------|---------------------------|
/// | `trigger.text`                    | `trigger_text`            |
/// | `trigger.author`                  | `trigger_author`          |
/// | `trigger.channel_id`              | `trigger_channel_id`      |
/// | `trigger.timestamp`               | `trigger_timestamp`       |
/// | `trigger.emoji`                   | `trigger_emoji`           |
/// | `trigger.message_id`              | `trigger_message_id`      |
/// | `trigger.is_reply`                | `trigger_is_reply` (bool) |
/// | `steps.STEP_ID.output.FIELD`      | `steps_STEP_ID_output_FIELD` |
///
/// Also registers string helper functions that the `cron` crate's `evalexpr` v11
/// does not include by default:
/// - `str_contains(haystack, needle)` → bool
/// - `str_starts_with(s, prefix)` → bool
/// - `str_ends_with(s, suffix)` → bool
/// - `str_len(s)` → int
pub fn build_eval_context(
    trigger_ctx: &TriggerContext,
    step_outputs: &HashMap<String, JsonValue>,
) -> Result<HashMapContext, WorkflowError> {
    use evalexpr::*;

    let mut ctx = HashMapContext::new();

    // evalexpr v11 does not ship str_contains / str_starts_with / str_ends_with.
    // Register them as custom functions so workflow YAML can use them.

    ctx.set_function(
        "str_contains".into(),
        Function::new(|args| {
            let args = args.as_fixed_len_tuple(2)?;
            let haystack = args[0].as_string()?;
            let needle = args[1].as_string()?;
            Ok(Value::Boolean(haystack.contains(needle.as_str())))
        }),
    )
    .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;

    ctx.set_function(
        "str_starts_with".into(),
        Function::new(|args| {
            let args = args.as_fixed_len_tuple(2)?;
            let s = args[0].as_string()?;
            let prefix = args[1].as_string()?;
            Ok(Value::Boolean(s.starts_with(prefix.as_str())))
        }),
    )
    .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;

    ctx.set_function(
        "str_ends_with".into(),
        Function::new(|args| {
            let args = args.as_fixed_len_tuple(2)?;
            let s = args[0].as_string()?;
            let suffix = args[1].as_string()?;
            Ok(Value::Boolean(s.ends_with(suffix.as_str())))
        }),
    )
    .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;

    ctx.set_function(
        "str_len".into(),
        Function::new(|arg| {
            let s = arg.as_string()?;
            Ok(Value::Int(s.len() as i64))
        }),
    )
    .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;

    // Register webhook fields first as `trigger_FIELD` so that standard trigger
    // fields inserted below always take precedence and cannot be spoofed.
    for (key, val) in &trigger_ctx.webhook_fields {
        // Skip any key that would collide with a standard trigger_ or steps_ variable.
        if key.starts_with("trigger_") || key.starts_with("steps_") {
            continue;
        }
        let var_name = format!("trigger_{key}");
        ctx.set_value(var_name, Value::String(val.clone()))
            .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;
    }

    let trigger_fields = [
        ("trigger_text", trigger_ctx.text.as_str()),
        ("trigger_author", trigger_ctx.author.as_str()),
        ("trigger_channel_id", trigger_ctx.channel_id.as_str()),
        ("trigger_timestamp", trigger_ctx.timestamp.as_str()),
        ("trigger_emoji", trigger_ctx.emoji.as_str()),
        ("trigger_message_id", trigger_ctx.message_id.as_str()),
    ];

    for (name, val) in &trigger_fields {
        ctx.set_value((*name).into(), Value::String((*val).to_owned()))
            .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;
    }

    // `trigger_is_reply` is boolean (not a string field), so a filter can read
    // `trigger_is_reply == false` to fire only on top-level messages.
    ctx.set_value(
        "trigger_is_reply".into(),
        Value::Boolean(trigger_ctx.is_reply),
    )
    .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;

    for (step_id, output) in step_outputs {
        if let JsonValue::Object(map) = output {
            for (field, val) in map {
                let var_name = format!("steps_{step_id}_output_{field}");
                let eval_val = json_value_to_eval(val);
                ctx.set_value(var_name, eval_val)
                    .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;
            }
        }
    }

    Ok(ctx)
}

/// Convert a `serde_json::Value` to an `evalexpr::Value`.
fn json_value_to_eval(v: &JsonValue) -> evalexpr::Value {
    use evalexpr::Value as EV;
    match v {
        JsonValue::String(s) => EV::String(s.clone()),
        JsonValue::Bool(b) => EV::Boolean(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                EV::Int(i)
            } else if let Some(f) = n.as_f64() {
                EV::Float(f)
            } else {
                EV::String(n.to_string())
            }
        }
        JsonValue::Null => EV::Empty,
        other => EV::String(other.to_string()),
    }
}

/// Maximum wall-clock time allowed for a single `evalexpr` evaluation.
///
/// `evalexpr` is not designed for adversarial input — a deeply nested or
/// recursive expression can spin indefinitely. We run the evaluation on a
/// blocking thread and impose a hard timeout.
const EVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);

/// Evaluate a boolean `if:` expression against the current execution context.
///
/// Returns `true` if the step should run, `false` if it should be skipped.
///
/// The evaluation is wrapped in a [`tokio::time::timeout`] to prevent a
/// malicious or pathological expression from blocking a Tokio worker thread.
pub async fn evaluate_condition(
    expr: &str,
    trigger_ctx: &TriggerContext,
    step_outputs: &HashMap<String, JsonValue>,
) -> Result<bool, WorkflowError> {
    let ctx = build_eval_context(trigger_ctx, step_outputs)?;
    let expr_owned = expr.to_owned();

    // Bound expression complexity to prevent pathological evaluation times.
    // The spawn_blocking thread cannot be cancelled by tokio::time::timeout —
    // it will run to completion even after timeout. Length-limiting the expression
    // prevents worst-case O(2^n) evaluation paths.
    const MAX_EXPR_LEN: usize = 4096;
    if expr_owned.len() > MAX_EXPR_LEN {
        return Err(WorkflowError::ConditionError(format!(
            "condition expression exceeds {} byte limit",
            MAX_EXPR_LEN
        )));
    }

    let result = tokio::time::timeout(
        EVAL_TIMEOUT,
        tokio::task::spawn_blocking(move || evalexpr::eval_boolean_with_context(&expr_owned, &ctx)),
    )
    .await
    .map_err(|_| {
        WorkflowError::ConditionError(format!(
            "'{expr}': evaluation timed out after {}ms",
            EVAL_TIMEOUT.as_millis()
        ))
    })?
    .map_err(|e| WorkflowError::ConditionError(format!("'{expr}': eval task panicked: {e}")))?
    .map_err(|e| WorkflowError::ConditionError(format!("'{expr}': {e}")))?;

    Ok(result)
}

/// Resolve all template variables in a step's action fields.
///
/// Returns a new `ActionDef` with all `{{...}}` placeholders substituted.
pub fn resolve_step_templates(
    step: &Step,
    trigger_ctx: &TriggerContext,
    step_outputs: &HashMap<String, JsonValue>,
) -> Result<ActionDef, WorkflowError> {
    use ActionDef::*;

    let t = |s: &str| resolve_template(s, trigger_ctx, step_outputs);
    let t_opt = |s: &Option<String>| -> Result<Option<String>, WorkflowError> {
        match s {
            Some(v) => Ok(Some(t(v)?)),
            None => Ok(None),
        }
    };

    match &step.action {
        SendMessage {
            text,
            channel,
            reply_in_thread,
            reply_to,
        } => Ok(SendMessage {
            text: t(text)?,
            channel: t_opt(channel)?,
            reply_in_thread: *reply_in_thread,
            reply_to: reply_to.clone(),
        }),
        SendDm { to, text } => Ok(SendDm {
            to: t(to)?,
            text: t(text)?,
        }),
        SetChannelTopic { topic } => Ok(SetChannelTopic { topic: t(topic)? }),
        AddReaction { emoji } => Ok(AddReaction { emoji: t(emoji)? }),
        CallWebhook {
            url,
            method,
            headers,
            body,
        } => {
            let resolved_headers = match headers {
                Some(h) => {
                    let mut out = std::collections::HashMap::new();
                    for (k, v) in h {
                        out.insert(k.clone(), t(v)?);
                    }
                    Some(out)
                }
                None => None,
            };
            Ok(CallWebhook {
                url: t(url)?,
                method: method.clone(),
                headers: resolved_headers,
                body: t_opt(body)?,
            })
        }
        RequestApproval {
            from,
            message,
            timeout,
        } => {
            crate::schema::validate_approver_selector(from)?;
            Ok(RequestApproval {
                from: from.clone(),
                message: t(message)?,
                timeout: timeout.clone(),
            })
        }
        Delay { duration } => Ok(Delay {
            duration: duration.clone(),
        }),
    }
}

/// Result of dispatching a single step action.
#[derive(Debug)]
pub enum StepResult {
    /// Step completed normally. Output is stored in `step_outputs`.
    Completed(JsonValue),
    /// Step requests suspension (approval gate). Execution must pause.
    Suspended {
        /// Token used to resume or reject this approval gate.
        approval_token: String,
    },
    /// Step was skipped due to `if:` condition being false.
    Skipped,
}

fn resolve_send_message_channel(
    explicit_channel: Option<&str>,
    trigger_channel: &str,
    workflow_channel_id: Option<Uuid>,
) -> Result<String, WorkflowError> {
    let explicit_channel = explicit_channel
        .map(str::trim)
        .filter(|value| !value.is_empty());

    if let Some(workflow_channel_id) = workflow_channel_id {
        if let Some(explicit_channel) = explicit_channel {
            let override_channel_id = explicit_channel.parse::<Uuid>().map_err(|e| {
                WorkflowError::InvalidDefinition(format!(
                    "SendMessage: invalid channel override UUID: {e}"
                ))
            })?;
            if override_channel_id != workflow_channel_id {
                return Err(WorkflowError::InvalidDefinition(format!(
                    "SendMessage: channel override must match the workflow channel ({workflow_channel_id})"
                )));
            }
        }
        return Ok(workflow_channel_id.to_string());
    }

    if let Some(explicit_channel) = explicit_channel {
        let override_channel_id = explicit_channel.parse::<Uuid>().map_err(|e| {
            WorkflowError::InvalidDefinition(format!(
                "SendMessage: invalid channel override UUID: {e}"
            ))
        })?;
        return Ok(override_channel_id.to_string());
    }

    if trigger_channel.trim().is_empty() {
        return Err(WorkflowError::InvalidDefinition(
            "SendMessage: no channel_id available (trigger has no channel context and no channel override was specified)"
                .into(),
        ));
    }

    Ok(trigger_channel.trim().to_string())
}

fn resolve_send_message_reply_to<'a>(
    reply_in_thread: bool,
    reply_to: Option<&'a str>,
    trigger_message_id: &'a str,
) -> Result<Option<&'a str>, WorkflowError> {
    if reply_in_thread && reply_to.is_some() {
        return Err(WorkflowError::InvalidDefinition(
            "SendMessage: reply_in_thread and reply_to are mutually exclusive".into(),
        ));
    }
    if reply_in_thread {
        if trigger_message_id.is_empty() {
            return Err(WorkflowError::InvalidDefinition(
                "SendMessage: reply_in_thread is set but the trigger has no message_id to reply to"
                    .into(),
            ));
        }
        Ok(Some(trigger_message_id))
    } else if let Some(id) = reply_to {
        crate::schema::validate_reply_to_event_id(id)?;
        Ok(Some(id))
    } else {
        Ok(None)
    }
}

/// Dispatch a resolved action and return its output.
///
/// For MVP, most actions log their intent and return a success output.
/// Real event emission is wired in WF-07/08 (relay integration).
///
/// `RequestApproval` returns `StepResult::Suspended` — the caller must
/// persist state and stop the execution loop.
pub async fn dispatch_action(
    step: &Step,
    action: &ActionDef,
    engine: &WorkflowEngine,
    community_id: CommunityId,
    run_id: Uuid,
    trigger_ctx: &TriggerContext,
) -> Result<StepResult, WorkflowError> {
    dispatch_action_with_claim(
        step,
        action,
        engine,
        community_id,
        run_id,
        trigger_ctx,
        None,
    )
    .await
}

/// Maximum allowed inline workflow delay (4.5 minutes), below the 300s step timeout.
const MAX_DELAY_SECS: u64 = 270;

fn parse_delay_secs(duration: &str) -> Result<u64, WorkflowError> {
    let secs = parse_duration_secs(duration)?;
    if secs > MAX_DELAY_SECS {
        return Err(WorkflowError::InvalidDefinition(format!(
            "delay exceeds maximum of {MAX_DELAY_SECS} seconds (got {secs}s); \
             use the scheduled resume pattern for long delays"
        )));
    }
    Ok(secs)
}

/// Acquire, verify, and immediately release the community serving-write fence.
///
/// Used around non-DB waits such as [`ActionDef::Delay`] so a sleeping workflow
/// never pins a community write lease or database pool connection while still
/// failing closed before and after the wait if the community is deleted.
async fn verify_community_write_fence(
    db: &buzz_db::Db,
    community_id: CommunityId,
) -> Result<(), WorkflowError> {
    let serving_write = buzz_deletion::acquire_serving_write(db, community_id, "workflow_action")
        .await
        .map_err(|error| {
            WorkflowError::WebhookError(format!(
                "community write fence rejected workflow side effect: {error}"
            ))
        })?;
    let verified = serving_write.verify().await.map_err(|error| {
        WorkflowError::WebhookError(format!("community write lease lost: {error}"))
    });
    let release = serving_write.finish().await.map_err(|error| {
        WorkflowError::WebhookError(format!("community write lease release failed: {error}"))
    });
    match verified {
        Ok(()) => release,
        Err(error) => {
            let _ = release;
            Err(error)
        }
    }
}

/// Execute a workflow delay without holding a serving-write lease across the sleep.
///
/// Validates the duration up front, checks the community write fence before
/// sleeping, releases the lease for the entire wait, and re-checks the fence
/// on resume so community deletion during the delay fails closed.
async fn execute_lease_free_delay<F, Fut, S, SFut>(
    duration: &str,
    run_id: Uuid,
    step_id: &str,
    mut verify_fence: F,
    mut sleep: S,
) -> Result<StepResult, WorkflowError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), WorkflowError>>,
    S: FnMut(std::time::Duration) -> SFut,
    SFut: std::future::Future<Output = ()>,
{
    let secs = parse_delay_secs(duration)?;
    verify_fence().await?;
    info!(run_id = %run_id, step = step_id, "Delay {duration} ({secs}s)");
    sleep(std::time::Duration::from_secs(secs)).await;
    verify_fence().await?;
    Ok(StepResult::Completed(
        serde_json::json!({ "slept_secs": secs }),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_action_with_claim(
    step: &Step,
    action: &ActionDef,
    engine: &WorkflowEngine,
    community_id: CommunityId,
    run_id: Uuid,
    trigger_ctx: &TriggerContext,
    claim: Option<&buzz_db::workflow::ApprovalRunClaim>,
) -> Result<StepResult, WorkflowError> {
    use ActionDef::*;

    let step_id = &step.id;

    // Delay never performs DB work while sleeping, so verify and release the
    // community write fence on both sides of the sleep instead of pinning a
    // lease + DB connection for up to 270 seconds.
    if let Delay { duration } = action {
        return execute_lease_free_delay(
            duration,
            run_id,
            step_id,
            || verify_community_write_fence(&engine.db, community_id),
            tokio::time::sleep,
        )
        .await;
    }

    // The workflow engine can outlive the serving request that spawned it.
    // Revalidate the durable community fence immediately before every external
    // side effect (message publish, webhook, approval). A storage failure is
    // a denial, never permission to continue.
    let serving_write =
        buzz_deletion::acquire_serving_write(&engine.db, community_id, "workflow_action")
            .await
            .map_err(|error| {
                WorkflowError::WebhookError(format!(
                    "community write fence rejected workflow side effect: {error}"
                ))
            })?;

    serving_write.verify().await.map_err(|error| {
        WorkflowError::WebhookError(format!("community write lease lost: {error}"))
    })?;

    let result = serving_write
        .protect(async {
            match action {
                SendMessage {
                    text,
                    channel,
                    reply_in_thread,
                    reply_to,
                } => {
                    // Look up workflow metadata for destination validation and
                    // attribution, scoped to the run's community — the same run/workflow
                    // UUID may exist in another community, so a bare-id lookup could
                    // load the wrong row and drive a side effect under it.
                    let wf_run = engine
                        .db
                        .get_workflow_run(community_id, run_id)
                        .await
                        .map_err(|e| {
                            WorkflowError::WebhookError(format!(
                                "SendMessage: failed to load workflow run {run_id}: {e}"
                            ))
                        })?;
                    let workflow = engine
                        .db
                        .get_workflow(community_id, wf_run.workflow_id)
                        .await
                        .map_err(|e| {
                            WorkflowError::WebhookError(format!(
                                "SendMessage: failed to load workflow {}: {e}",
                                wf_run.workflow_id
                            ))
                        })?;
                    let channel_id = resolve_send_message_channel(
                        channel.as_deref(),
                        &trigger_ctx.channel_id,
                        workflow.channel_id,
                    )?;
                    let owner_pubkey_hex = hex::encode(&workflow.owner_pubkey);

                    // Thread the reply onto the triggering message when
                    // `reply_in_thread` is set, or onto a literal `reply_to`
                    // event ID when provided.
                    let reply_to_target = resolve_send_message_reply_to(
                        *reply_in_thread,
                        reply_to.as_deref(),
                        &trigger_ctx.message_id,
                    )?;

                    info!(
                        run_id = %run_id,
                        step = step_id,
                        channel = %channel_id,
                        reply_in_thread = *reply_in_thread,
                        has_reply_to = reply_to_target.is_some(),
                        "SendMessage → {channel_id}: {text}"
                    );

                    let authored_text = match &step.action {
                        SendMessage { text, .. } => text.as_str(),
                        _ => {
                            return Err(WorkflowError::InvalidDefinition(
                                "SendMessage: resolved action does not match its authored step"
                                    .into(),
                            ));
                        }
                    };
                    // Always prove scheduled-prompt authorship against the freshly loaded
                    // workflow row so an owner editing or removing a scheduled message
                    // revokes authority immediately rather than honoring a stale run snapshot.
                    let stored_definition = serde_json::from_value::<WorkflowDef>(
                        workflow.definition,
                    )
                    .map_err(|_| {
                        WorkflowError::InvalidDefinition(
                            "SendMessage: stored definition is invalid".into(),
                        )
                    })?;
                    let authorship = crate::action_sink::MessageAuthorship::for_step(
                        &stored_definition,
                        &step.id,
                        authored_text,
                        trigger_ctx.scheduled,
                    )
                    .with_continuation(claim);
                    let event_id = engine
                        .action_sink()?
                        .send_message(
                            community_id,
                            &channel_id,
                            text,
                            authorship,
                            &owner_pubkey_hex,
                            reply_to_target,
                        )
                        .await
                        .map_err(WorkflowError::from)?;

                    Ok(StepResult::Completed(serde_json::json!({
                        "sent": true,
                        "event_id": event_id,
                    })))
                }

                SendDm { to, text: _ } => {
                    warn!(run_id = %run_id, step = step_id, "SendDm not yet implemented (to={to})");
                    // TODO (WF-07): emit DM event.
                    Err(WorkflowError::NotImplemented("SendDm".into()))
                }

                SetChannelTopic { topic: _ } => {
                    warn!(run_id = %run_id, step = step_id, "SetChannelTopic not yet implemented");
                    // TODO (WF-07): update channel topic via DB.
                    Err(WorkflowError::NotImplemented("SetChannelTopic".into()))
                }

                AddReaction { emoji } => {
                    info!(run_id = %run_id, step = step_id, "AddReaction → :{emoji}:");
                    if trigger_ctx.message_id.is_empty() {
                        Err(WorkflowError::InvalidDefinition(
                            "AddReaction: no trigger.message_id available".into(),
                        ))
                    } else {
                        #[cfg(feature = "reqwest")]
                        {
                            let result = add_reaction_impl(&trigger_ctx.message_id, emoji).await?;
                            Ok(StepResult::Completed(result))
                        }

                        #[cfg(not(feature = "reqwest"))]
                        {
                            warn!(
                                run_id = %run_id,
                                step = step_id,
                                "AddReaction: reqwest feature not enabled, skipping HTTP call"
                            );
                            Ok(StepResult::Completed(
                                serde_json::json!({ "added": false, "skipped": true }),
                            ))
                        }
                    }
                }

                CallWebhook {
                    url,
                    method,
                    headers,
                    body,
                } => {
                    let method_str = method.as_deref().unwrap_or("POST");
                    info!(run_id = %run_id, step = step_id, "CallWebhook → {method_str} {url}");

                    #[cfg(feature = "reqwest")]
                    {
                        let result = call_webhook_impl(url, method_str, headers, body).await?;
                        Ok(StepResult::Completed(result))
                    }

                    #[cfg(not(feature = "reqwest"))]
                    {
                        // reqwest not enabled — log and return placeholder.
                        warn!(
                            run_id = %run_id, step = step_id,
                            "CallWebhook: reqwest feature not enabled, skipping HTTP call"
                        );
                        let _ = (headers, body); // suppress unused warnings
                        Ok(StepResult::Completed(serde_json::json!({
                            "status": 0,
                            "body": null,
                            "skipped": true
                        })))
                    }
                }

                RequestApproval {
                    from,
                    message,
                    timeout,
                } => {
                    let timeout_str = timeout.as_deref().unwrap_or("24h");
                    info!(
                        run_id = %run_id, step = step_id,
                        "RequestApproval timeout={timeout_str}"
                    );

                    let _ = (from, message);
                    let token = generate_approval_token(run_id, step_id);

                    // execute_steps persists the gate and waiting trace atomically.

                    Ok(StepResult::Suspended {
                        approval_token: token,
                    })
                }

                Delay { .. } => {
                    unreachable!("ActionDef::Delay is handled lease-free before serving_write")
                }
            }
        })
        .await
        .map_err(|error| {
            WorkflowError::WebhookError(format!("community write lease lost: {error}"))
        })?;
    let release = serving_write.finish().await.map_err(|error| {
        WorkflowError::WebhookError(format!("community write lease release failed: {error}"))
    });
    match result {
        Ok(value) => {
            release?;
            Ok(value)
        }
        Err(error) => {
            let _ = release;
            Err(error)
        }
    }
}

/// Generate a cryptographically random approval token.
///
/// Uses `Uuid::new_v4()` which draws from the OS CSPRNG (via the `getrandom`
/// crate). The `run_id` and `step_id` parameters are accepted for logging
/// context but are not mixed into the token — the UUID's own randomness is
/// sufficient and avoids the predictability of time-based entropy.
fn generate_approval_token(_run_id: Uuid, _step_id: &str) -> String {
    Uuid::new_v4().to_string()
}

/// Parse a duration string like "5m", "1h", "30s" into seconds.
///
/// Exposed as `pub(crate)` so `schema.rs` can use it for interval validation.
pub(crate) fn parse_duration_secs(duration: &str) -> Result<u64, WorkflowError> {
    let duration = duration.trim();
    if let Some(n) = duration.strip_suffix('h') {
        let hours: u64 = n.trim().parse().map_err(|_| {
            WorkflowError::InvalidDefinition(format!("invalid duration: {duration}"))
        })?;
        return hours.checked_mul(3600).ok_or_else(|| {
            WorkflowError::InvalidDefinition(format!("duration overflow: {duration}"))
        });
    }
    if let Some(n) = duration.strip_suffix('m') {
        let mins: u64 = n.trim().parse().map_err(|_| {
            WorkflowError::InvalidDefinition(format!("invalid duration: {duration}"))
        })?;
        return mins.checked_mul(60).ok_or_else(|| {
            WorkflowError::InvalidDefinition(format!("duration overflow: {duration}"))
        });
    }
    if let Some(n) = duration.strip_suffix('s') {
        let secs: u64 = n.trim().parse().map_err(|_| {
            WorkflowError::InvalidDefinition(format!("invalid duration: {duration}"))
        })?;
        return Ok(secs);
    }
    // Plain number — assume seconds.
    duration
        .parse()
        .map_err(|_| WorkflowError::InvalidDefinition(format!("invalid duration: {duration}")))
}

// is_private_ip is provided by buzz_core::network::is_private_ip

/// Resolve `host` to IP addresses and reject if any are private/reserved.
///
/// Uses the OS resolver (blocking, run on a threadpool via `spawn_blocking`).
/// Rejects the request if DNS resolution fails, returns zero addresses, or
/// resolves to any private/reserved address.
#[cfg(feature = "reqwest")]
async fn resolve_public_addrs(
    host: &str,
    port: u16,
) -> Result<Vec<std::net::IpAddr>, WorkflowError> {
    let addr_str = format!("{host}:{port}");
    let addrs: Vec<std::net::IpAddr> = tokio::task::spawn_blocking(move || {
        use std::net::ToSocketAddrs;
        addr_str
            .to_socket_addrs()
            .map(|iter| iter.map(|sa| sa.ip()).collect::<Vec<_>>())
    })
    .await
    .map_err(|e| WorkflowError::WebhookError(format!("SSRF check task failed: {e}")))?
    .map_err(|e| WorkflowError::WebhookError(format!("DNS resolution failed: {e}")))?;

    if addrs.is_empty() {
        return Err(WorkflowError::WebhookError(
            "DNS resolution returned no addresses".into(),
        ));
    }

    debug!("Resolved webhook host '{}' → {:?}", host, addrs);

    for ip in &addrs {
        if buzz_core::network::is_private_ip(ip) {
            return Err(WorkflowError::WebhookError(format!(
                "SSRF blocked: '{host}' resolved to private/reserved address {ip}"
            )));
        }
    }

    Ok(addrs)
}

/// Custom DNS resolver for the shared webhook `reqwest::Client`.
///
/// Validating every resolved address inside `reqwest::dns::Resolve` connects
/// directly to the validated IPs with zero DNS-rebinding TOCTOU window while
/// reusing a single TLS/connector pool across webhook calls.
#[cfg(feature = "reqwest")]
struct SsrfSafeResolver;

#[cfg(feature = "reqwest")]
impl reqwest::dns::Resolve for SsrfSafeResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs = resolve_public_addrs(&host, 0)
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;
            let iter: reqwest::dns::Addrs =
                Box::new(addrs.into_iter().map(|ip| std::net::SocketAddr::new(ip, 0)));
            Ok(iter)
        })
    }
}

/// Returns the shared SSRF-safe `reqwest::Client` used by `call_webhook_impl`.
///
/// Reuses one rustls config + connector pool while enforcing no-proxy,
/// no-redirects, 10s timeout, and SSRF-validated DNS resolution on every new
/// connection. Callers still check literal IP URLs up front because hyper's
/// connector bypasses DNS resolution for IP literals.
#[cfg(feature = "reqwest")]
fn shared_webhook_client() -> Result<reqwest::Client, WorkflowError> {
    use std::sync::OnceLock;
    use std::time::Duration;
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        // A system proxy would resolve the original hostname itself,
        // bypassing the SSRF-checked DNS resolver.
        .no_proxy()
        // Disable redirects — a redirect to an internal host bypasses SSRF checks.
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(SsrfSafeResolver)
        .build()
        .map_err(|e| WorkflowError::WebhookError(format!("failed to build HTTP client: {e}")))?;
    let _ = CLIENT.set(client.clone());
    Ok(CLIENT.get().cloned().unwrap_or(client))
}

#[cfg(feature = "reqwest")]
fn format_webhook_send_error(err: reqwest::Error) -> WorkflowError {
    let mut source = std::error::Error::source(&err);
    while let Some(cur) = source {
        if let Some(WorkflowError::WebhookError(msg)) = cur.downcast_ref::<WorkflowError>() {
            return WorkflowError::WebhookError(msg.clone());
        }
        source = cur.source();
    }
    WorkflowError::WebhookError(err.to_string())
}

/// Maximum response body size for webhook calls (1 MiB).
#[cfg(feature = "reqwest")]
const WEBHOOK_MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Maximum response body size for internal reaction API calls (64 KiB).
#[cfg(feature = "reqwest")]
const REACTION_MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// Read a response body incrementally, rejecting before extending the buffer if
/// the incoming chunk would push the total past `max_bytes`.
#[cfg(feature = "reqwest")]
async fn read_bounded_response_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, WorkflowError> {
    let mut body_bytes = Vec::new();
    while let Some(bytes) = resp
        .chunk()
        .await
        .map_err(|e| WorkflowError::WebhookError(format!("reading response body: {e}")))?
    {
        if body_bytes.len().saturating_add(bytes.len()) > max_bytes {
            return Err(WorkflowError::WebhookError(format!(
                "response body exceeds {max_bytes} byte limit"
            )));
        }
        body_bytes.extend_from_slice(&bytes);
    }
    Ok(body_bytes)
}

#[cfg(feature = "reqwest")]
async fn call_webhook_impl(
    url: &str,
    method: &str,
    headers: &Option<std::collections::HashMap<String, String>>,
    body: &Option<String>,
) -> Result<JsonValue, WorkflowError> {
    let parsed_url = reqwest::Url::parse(url)
        .map_err(|e| WorkflowError::WebhookError(format!("invalid URL: {e}")))?;

    let host = parsed_url
        .host_str()
        .ok_or_else(|| WorkflowError::WebhookError("URL has no host".into()))?;

    // Hyper bypasses the custom DNS resolver for literal IP URLs, so reject
    // private/reserved IPv4 and bracketed IPv6 literals explicitly up front.
    let bare_host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = bare_host.parse::<std::net::IpAddr>() {
        if buzz_core::network::is_private_ip(&ip) {
            return Err(WorkflowError::WebhookError(format!(
                "SSRF blocked: '{host}' resolved to private/reserved address {ip}"
            )));
        }
    }

    let client = shared_webhook_client()?;

    let method_parsed = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|e| WorkflowError::WebhookError(e.to_string()))?;

    let mut req = client.request(method_parsed, parsed_url);

    if let Some(hdrs) = headers {
        for (k, v) in hdrs {
            req = req.header(k, v);
        }
    }

    if let Some(b) = body {
        req = req.body(b.clone());
    }

    let resp = req.send().await.map_err(format_webhook_send_error)?;

    let status = resp.status().as_u16();

    // Read incrementally to prevent OOM from a malicious server returning a
    // multi-GB payload, checking the cap before extending the buffer.
    let body_bytes = read_bounded_response_bytes(resp, WEBHOOK_MAX_RESPONSE_BYTES).await?;
    let body_text = String::from_utf8_lossy(&body_bytes).into_owned();

    Ok(serde_json::json!({
        "status": status,
        "body": body_text,
    }))
}

/// Returns a shared `reqwest::Client` reused across all workflow HTTP calls.
/// Sharing a single client reuses the underlying connection pool.
#[cfg(feature = "reqwest")]
fn shared_http_client() -> &'static reqwest::Client {
    use std::sync::LazyLock;
    use std::time::Duration;
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("HTTP client build must succeed")
    });
    &CLIENT
}

/// POST `{"emoji": emoji}` to `POST /api/messages/{message_id}/reactions`.
#[cfg(feature = "reqwest")]
async fn add_reaction_impl(message_id: &str, emoji: &str) -> Result<JsonValue, WorkflowError> {
    let base_url =
        std::env::var("BUZZ_RELAY_BASE_URL").unwrap_or_else(|_| "http://localhost:3000".to_owned());

    let url = format!("{base_url}/api/messages/{message_id}/reactions");

    let client = shared_http_client();

    let mut req = client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({ "emoji": emoji }));

    if let Ok(token) = std::env::var("BUZZ_API_TOKEN") {
        req = req.header("Authorization", format!("Bearer {token}"));
    } else if let Ok(pubkey) = std::env::var("BUZZ_RELAY_PUBKEY") {
        req = req.header("X-Pubkey", pubkey);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| WorkflowError::WebhookError(format!("AddReaction HTTP error: {e}")))?;

    let status = resp.status();

    if !status.is_success() {
        let body = read_bounded_response_bytes(resp, REACTION_MAX_RESPONSE_BYTES)
            .await
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_else(|_| "<unreadable>".to_owned());
        return Err(WorkflowError::WebhookError(format!(
            "AddReaction: relay returned {status} for message {message_id}: {body}"
        )));
    }

    let body_bytes = read_bounded_response_bytes(resp, REACTION_MAX_RESPONSE_BYTES).await?;
    let body_json: JsonValue = serde_json::from_slice(&body_bytes)
        .unwrap_or_else(|_| serde_json::json!({ "raw": String::from_utf8_lossy(&body_bytes) }));

    Ok(serde_json::json!({
        "added": true,
        "status": status.as_u16(),
        "response": body_json,
    }))
}

/// Rich return type from `execute_run` / `execute_from_step`.
///
/// Carries enough information for the caller to:
/// - Persist the approval record when suspended at a `RequestApproval` step.
/// - Update the run's execution trace and current step in the DB.
/// - Resume execution from the correct step after approval.
#[derive(Debug)]
pub struct ExecutionResult {
    /// Set when execution suspended at a `RequestApproval` step.
    /// `None` means the run completed normally.
    pub approval_token: Option<String>,
    /// Index of the step that suspended (or the total step count on completion).
    pub step_index: usize,
    /// Accumulated step outputs at the point of suspension or completion.
    pub step_outputs: HashMap<String, JsonValue>,
    /// Execution trace: one entry per completed/skipped step.
    pub trace: Vec<JsonValue>,
}

/// Execute a workflow run sequentially.
///
/// Steps run in order. Each step:
/// 1. Evaluates `if:` condition (skip if false).
/// 2. Resolves template variables in action fields.
/// 3. Dispatches the action.
/// 4. Stores the step output for use by later steps.
///
/// On `RequestApproval`: returns `ExecutionResult` with `approval_token = Some(token)`.
/// Caller must persist the approval record and update the run status.
///
/// Returns `ExecutionResult` with `approval_token = None` on normal completion.
///
/// Enforces `engine.config.max_concurrent` via a semaphore — returns
/// [`WorkflowError::CapacityExceeded`] immediately if all permits are taken.
/// Transitions the run to `Running` after acquiring a permit.
pub async fn execute_run(
    engine: &WorkflowEngine,
    community_id: CommunityId,
    run_id: Uuid,
    def: &WorkflowDef,
    trigger_ctx: &TriggerContext,
) -> Result<ExecutionResult, (WorkflowError, crate::error::PartialProgress)> {
    // Fail fast if all concurrency permits are in use — no queuing.
    let _permit = engine.run_semaphore.try_acquire().map_err(|_| {
        (
            WorkflowError::CapacityExceeded,
            crate::error::PartialProgress::default(),
        )
    })?;

    engine
        .db
        .update_workflow_run(
            community_id,
            run_id,
            buzz_db::workflow::RunStatus::Running,
            0,
            &serde_json::json!([]),
            None,
        )
        .await
        .map_err(|e| {
            (
                WorkflowError::from(e),
                crate::error::PartialProgress::default(),
            )
        })?;

    execute_steps(
        engine,
        community_id,
        run_id,
        def,
        trigger_ctx,
        0,
        StepContinuation::default(),
    )
    .await
}

/// Resume execution from a specific step index (used for approval resume).
///
/// Acquires a concurrency permit from `engine.run_semaphore` before executing —
/// returns [`WorkflowError::CapacityExceeded`] immediately if all permits are
/// taken.
///
/// Transitions the run to `Running` after acquiring a permit, so that
/// approval-resumed runs correctly reflect their active state.
///
/// `initial_outputs` should be reconstructed from the execution trace before
/// calling this function on resume, so that steps after the resume point can
/// reference `{{steps.PREV_STEP.output.X}}` correctly.
pub async fn execute_from_step(
    engine: &WorkflowEngine,
    community_id: CommunityId,
    run_id: Uuid,
    def: &WorkflowDef,
    trigger_ctx: &TriggerContext,
    start_index: usize,
    initial_outputs: Option<HashMap<String, JsonValue>>,
) -> Result<ExecutionResult, (WorkflowError, crate::error::PartialProgress)> {
    // Fail fast if all concurrency permits are in use — no queuing.
    let _permit = engine.run_semaphore.try_acquire().map_err(|_| {
        (
            WorkflowError::CapacityExceeded,
            crate::error::PartialProgress::default(),
        )
    })?;

    // Mark run as Running now that we have a permit (resume from approval).
    // Preserve the existing execution trace from pre-approval steps.
    let existing_trace = engine
        .db
        .get_workflow_run(community_id, run_id)
        .await
        .map_err(|e| {
            (
                WorkflowError::from(e),
                crate::error::PartialProgress::default(),
            )
        })?
        .execution_trace;
    engine
        .db
        .update_workflow_run(
            community_id,
            run_id,
            buzz_db::workflow::RunStatus::Running,
            start_index as i32,
            &existing_trace,
            None,
        )
        .await
        .map_err(|e| {
            (
                WorkflowError::from(e),
                crate::error::PartialProgress::default(),
            )
        })?;

    execute_steps(
        engine,
        community_id,
        run_id,
        def,
        trigger_ctx,
        start_index,
        StepContinuation {
            outputs: initial_outputs,
            claim: None,
            trace: Vec::new(),
            lease: None,
        },
    )
    .await
}

/// Execute only after a durable claim has transitioned an approved run to running.
/// The caller holds its concurrency permit and database session lease.
pub(crate) async fn execute_approved_run(
    engine: &WorkflowEngine,
    claim: &buzz_db::workflow::ApprovalRunClaim,
    lease: &mut buzz_db::workflow::ApprovalRunLease,
    def: &WorkflowDef,
    trigger_ctx: &TriggerContext,
    start_index: usize,
    initial_outputs: HashMap<String, JsonValue>,
) -> Result<ExecutionResult, (WorkflowError, crate::PartialProgress)> {
    let trace = def
        .steps
        .get(start_index.saturating_sub(1))
        .and_then(|step| {
            initial_outputs.get(&step.id).map(|output| serde_json::json!({
            "step_id": step.id, "status": "completed", "decision": "granted", "output": output,
        }))
        })
        .into_iter()
        .collect();
    execute_steps(
        engine,
        claim.community_id,
        claim.run_id,
        def,
        trigger_ctx,
        start_index,
        StepContinuation {
            outputs: Some(initial_outputs),
            claim: Some(claim),
            lease: Some(lease),
            trace,
        },
    )
    .await
}

/// Internal: execute workflow steps starting from `start_index`, without
/// acquiring the semaphore. Called by both [`execute_run`] and
/// [`execute_from_step`] after they have already acquired a permit.
///
/// On error, returns `(WorkflowError, PartialProgress)` so callers can persist
/// the trace of steps completed before the failure.
#[derive(Default)]
struct StepContinuation<'a> {
    outputs: Option<HashMap<String, JsonValue>>,
    claim: Option<&'a buzz_db::workflow::ApprovalRunClaim>,
    trace: Vec<JsonValue>,
    lease: Option<&'a mut buzz_db::workflow::ApprovalRunLease>,
}

async fn execute_steps(
    engine: &WorkflowEngine,
    community_id: CommunityId,
    run_id: Uuid,
    def: &WorkflowDef,
    trigger_ctx: &TriggerContext,
    start_index: usize,
    continuation: StepContinuation<'_>,
) -> Result<ExecutionResult, (WorkflowError, crate::error::PartialProgress)> {
    let StepContinuation {
        outputs: initial_outputs,
        claim,
        mut trace,
        mut lease,
    } = continuation;
    def.validate()
        .map_err(|error| (error, crate::PartialProgress::default()))?;
    let mut step_outputs: HashMap<String, JsonValue> = initial_outputs.unwrap_or_default();

    for (i, step) in def.steps.iter().enumerate() {
        if i < start_index {
            debug!(run_id = %run_id, step = %step.id, "Skipping already-executed step");
            continue;
        }

        if let Some(expr) = &step.if_expr {
            match evaluate_condition(expr, trigger_ctx, &step_outputs).await {
                Ok(true) => {
                    debug!(run_id = %run_id, step = %step.id, "Condition true — running step");
                }
                Ok(false) => {
                    info!(run_id = %run_id, step = %step.id, "Condition false — skipping step");
                    trace.push(serde_json::json!({
                        "step_id": step.id,
                        "status": "skipped",
                    }));
                    continue;
                }
                Err(e) => {
                    warn!(
                        run_id = %run_id,
                        step = %step.id,
                        error_kind = e.code(),
                        "Condition error"
                    );
                    let progress = crate::error::PartialProgress {
                        step_index: i,
                        trace,
                    };
                    return Err((e, progress));
                }
            }
        }

        let resolved_action = match resolve_step_templates(step, trigger_ctx, &step_outputs) {
            Ok(a) => a,
            Err(e) => {
                let progress = crate::error::PartialProgress {
                    step_index: i,
                    trace,
                };
                return Err((e, progress));
            }
        };

        if let Some(lease) = lease.as_deref_mut() {
            if let Err(error) = lease.check_connection().await {
                return Err((
                    WorkflowError::from(error),
                    crate::PartialProgress {
                        step_index: i,
                        trace,
                    },
                ));
            }
        }
        if let Some(claim) = claim {
            let current = match engine.db.workflow_claim_is_current(claim).await {
                Ok(current) => current,
                Err(error) => {
                    return Err((
                        WorkflowError::from(error),
                        crate::PartialProgress {
                            step_index: i,
                            trace,
                        },
                    ));
                }
            };
            if !current {
                return Err((
                    WorkflowError::Database("continuation generation is no longer current".into()),
                    crate::PartialProgress {
                        step_index: i,
                        trace,
                    },
                ));
            }
        }
        let timeout_secs = step
            .timeout_secs
            .unwrap_or(engine.config.default_timeout_secs);
        let dispatch_result = tokio::time::timeout(
            std::time::Duration::from_secs(timeout_secs),
            dispatch_action_with_claim(
                step,
                &resolved_action,
                engine,
                community_id,
                run_id,
                trigger_ctx,
                claim,
            ),
        )
        .await;

        let result = match dispatch_result {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let progress = crate::error::PartialProgress {
                    step_index: i,
                    trace,
                };
                return Err((e, progress));
            }
            Err(_timeout) => {
                let progress = crate::error::PartialProgress {
                    step_index: i,
                    trace,
                };
                return Err((
                    WorkflowError::StepTimeout {
                        step_id: step.id.clone(),
                        timeout_secs,
                    },
                    progress,
                ));
            }
        };

        match result {
            StepResult::Completed(output) => {
                debug!(run_id = %run_id, step = %step.id, "Step completed");
                trace.push(serde_json::json!({
                    "step_id": step.id,
                    "status": "completed",
                    "output": output,
                }));
                step_outputs.insert(step.id.clone(), output);
            }
            StepResult::Suspended { approval_token } => {
                info!(
                    run_id = %run_id, step = %step.id,
                    "Step suspended — awaiting approval (token: <redacted>)"
                );
                let (from, timeout) = match &resolved_action {
                    ActionDef::RequestApproval { from, timeout, .. } => (from, timeout),
                    _ => {
                        return Err((
                            WorkflowError::InvalidDefinition("invalid approval action".into()),
                            crate::error::PartialProgress {
                                step_index: i,
                                trace,
                            },
                        ))
                    }
                };
                let prepared = async {
                    crate::schema::validate_approver_selector(from)?;
                    let seconds = parse_duration_secs(timeout.as_deref().unwrap_or("24h"))?;
                    let seconds = i64::try_from(seconds).map_err(|_| {
                        WorkflowError::InvalidDefinition("approval timeout too large".into())
                    })?;
                    let expires_at = chrono::Utc::now()
                        .checked_add_signed(chrono::Duration::try_seconds(seconds).ok_or_else(
                            || {
                                WorkflowError::InvalidDefinition(
                                    "approval timeout too large".into(),
                                )
                            },
                        )?)
                        .ok_or_else(|| {
                            WorkflowError::InvalidDefinition(
                                "approval deadline out of range".into(),
                            )
                        })?;
                    let run = engine.db.get_workflow_run(community_id, run_id).await?;
                    let def_json = serde_json::to_value(def)
                        .map_err(|e| WorkflowError::InvalidDefinition(e.to_string()))?;
                    Ok::<_, WorkflowError>((expires_at, run, def_json))
                }
                .await;
                let (expires_at, run, def_json) = match prepared {
                    Ok(values) => values,
                    Err(error) => {
                        return Err((
                            error,
                            crate::error::PartialProgress {
                                step_index: i,
                                trace,
                            },
                        ));
                    }
                };
                let mut full_trace = match run.execution_trace {
                    JsonValue::Array(arr) => arr,
                    _ => Vec::new(),
                };
                let pre_len = full_trace.len();
                full_trace.extend(trace);
                full_trace.push(serde_json::json!({
                    "step_id": step.id, "status": "waiting_approval",
                    "request": resolved_action,
                }));
                let full_trace_val = JsonValue::Array(full_trace);
                let persist = engine
                    .db
                    .suspend_workflow_run(
                        buzz_db::workflow::CreateApprovalParams {
                            community_id,
                            token: &approval_token,
                            workflow_id: run.workflow_id,
                            run_id,
                            step_id: &step.id,
                            step_index: i as i32,
                            approver_spec: from,
                            expires_at,
                        },
                        &full_trace_val,
                        &def_json,
                        claim,
                    )
                    .await;
                let mut full_trace = match full_trace_val {
                    JsonValue::Array(arr) => arr,
                    _ => Vec::new(),
                };
                full_trace.pop();
                let trace = full_trace.split_off(pre_len);
                match persist {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err((
                            WorkflowError::Database("run no longer running".into()),
                            crate::error::PartialProgress {
                                step_index: i,
                                trace,
                            },
                        ));
                    }
                    Err(error) => {
                        return Err((
                            WorkflowError::from(error),
                            crate::error::PartialProgress {
                                step_index: i,
                                trace,
                            },
                        ));
                    }
                }
                return Ok(ExecutionResult {
                    approval_token: Some(approval_token),
                    step_index: i,
                    step_outputs,
                    trace,
                });
            }
            StepResult::Skipped => {
                debug!(run_id = %run_id, step = %step.id, "Step skipped");
                trace.push(serde_json::json!({
                    "step_id": step.id,
                    "status": "skipped",
                }));
            }
        }
    }

    info!(run_id = %run_id, "Workflow run completed");
    Ok(ExecutionResult {
        approval_token: None,
        step_index: def.steps.len(),
        step_outputs,
        trace,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_trigger() -> TriggerContext {
        TriggerContext {
            scheduled: false,
            text: "P1 incident in production".to_owned(),
            author: "abc123def456".to_owned(),
            channel_id: "channel-uuid-here".to_owned(),
            timestamp: "1700000000".to_owned(),
            emoji: "fire".to_owned(),
            message_id: "event-id-hex".to_owned(),
            is_reply: false,
            webhook_fields: HashMap::new(),
        }
    }

    #[test]
    fn resolve_trigger_text() {
        let ctx = make_trigger();
        let out = resolve_template("Alert: {{trigger.text}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "Alert: P1 incident in production");
    }

    #[test]
    fn resolve_trigger_author() {
        let ctx = make_trigger();
        let out = resolve_template("By {{trigger.author}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "By abc123def456");
    }

    #[test]
    fn resolve_step_output() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("ask".to_owned(), json!({ "replied": "yes" }));
        let out = resolve_template("Reply: {{steps.ask.output.replied}}", &ctx, &outputs).unwrap();
        assert_eq!(out, "Reply: yes");
    }

    #[test]
    fn resolve_unknown_variable_left_literal() {
        let ctx = make_trigger();
        let out = resolve_template("{{unknown.var}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "{{unknown.var}}");
    }

    #[test]
    fn resolve_truncate_filter() {
        let ctx = make_trigger();
        let out =
            resolve_template("{{trigger.text | truncate(5)}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "P1 in");
        assert_eq!(out.chars().count(), 5);
    }

    #[test]
    fn resolve_npub_filter_encodes_hex_pubkey() {
        let mut ctx = make_trigger();
        ctx.author = "e17e5abf7b1dbd363f0ed6fbda2455609727b2555428dea251388c542cd2f03f".to_owned();
        let out = resolve_template("{{trigger.author | npub}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(
            out,
            "npub1u9l940mmrk7nv0cw6maa5fz4vztj0vj42s5dagj38zx9gtxj7qls94fpux"
        );
    }

    #[test]
    fn resolve_truncate_pubkey_is_alias_for_npub() {
        let mut ctx = make_trigger();
        ctx.author = "e17e5abf7b1dbd363f0ed6fbda2455609727b2555428dea251388c542cd2f03f".to_owned();
        let out = resolve_template(
            "{{trigger.author | truncate_pubkey}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(
            out,
            "npub1u9l940mmrk7nv0cw6maa5fz4vztj0vj42s5dagj38zx9gtxj7qls94fpux"
        );
    }

    #[test]
    fn resolve_no_templates_fast_path() {
        let ctx = make_trigger();
        let out = resolve_template("no templates here", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "no templates here");
    }

    #[test]
    fn resolve_multiple_templates_in_one_string() {
        let ctx = make_trigger();
        let out = resolve_template(
            "{{trigger.author}} said: {{trigger.text}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(out, "abc123def456 said: P1 incident in production");
    }

    #[test]
    fn resolve_webhook_field() {
        let mut ctx = make_trigger();
        ctx.webhook_fields
            .insert("service".to_owned(), "api-gateway".to_owned());
        let out = resolve_template("Service: {{trigger.service}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "Service: api-gateway");
    }

    #[tokio::test]
    async fn condition_true_when_text_contains_p1() {
        let ctx = make_trigger(); // text = "P1 incident in production"
        let result =
            evaluate_condition("str_contains(trigger_text, \"P1\")", &ctx, &HashMap::new())
                .await
                .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_false_when_text_does_not_contain_p1() {
        let mut ctx = make_trigger();
        ctx.text = "normal message".to_owned();
        let result =
            evaluate_condition("str_contains(trigger_text, \"P1\")", &ctx, &HashMap::new())
                .await
                .unwrap();
        assert!(!result);
    }

    #[tokio::test]
    async fn condition_trigger_is_reply_selects_top_level_only() {
        // The top-level-only filter from the feature's use case.
        let mut ctx = make_trigger();

        ctx.is_reply = false;
        assert!(
            evaluate_condition("trigger_is_reply == false", &ctx, &HashMap::new())
                .await
                .unwrap(),
            "top-level message should pass the filter"
        );

        ctx.is_reply = true;
        assert!(
            !evaluate_condition("trigger_is_reply == false", &ctx, &HashMap::new())
                .await
                .unwrap(),
            "threaded reply should be filtered out"
        );
    }

    #[test]
    fn resolve_step_templates_carries_reply_in_thread() {
        let ctx = make_trigger();
        let step = Step {
            id: "reply".to_owned(),
            name: None,
            if_expr: None,
            timeout_secs: None,
            action: ActionDef::SendMessage {
                text: "hi {{trigger.author}}".to_owned(),
                channel: None,
                reply_in_thread: true,
                reply_to: None,
            },
        };
        let resolved = resolve_step_templates(&step, &ctx, &HashMap::new()).unwrap();
        match resolved {
            ActionDef::SendMessage {
                text,
                reply_in_thread,
                reply_to,
                ..
            } => {
                assert_eq!(text, "hi abc123def456");
                assert!(reply_in_thread, "reply_in_thread must survive resolution");
                assert!(reply_to.is_none());
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn resolve_step_templates_carries_reply_to_without_substitution() {
        let ctx = make_trigger();
        let literal_id = "ab".repeat(32);
        let step = Step {
            id: "checkin".to_owned(),
            name: None,
            if_expr: None,
            timeout_secs: None,
            action: ActionDef::SendMessage {
                text: "ping {{trigger.author}}".to_owned(),
                channel: None,
                reply_in_thread: false,
                reply_to: Some(literal_id.clone()),
            },
        };
        let resolved = resolve_step_templates(&step, &ctx, &HashMap::new()).unwrap();
        match resolved {
            ActionDef::SendMessage {
                text,
                reply_in_thread,
                reply_to,
                ..
            } => {
                assert_eq!(text, "ping abc123def456");
                assert!(!reply_in_thread);
                assert_eq!(reply_to.as_deref(), Some(literal_id.as_str()));
            }
            other => panic!("unexpected action: {other:?}"),
        }

        // Even if an unvalidated in-memory step contained a template marker in
        // `reply_to`, template resolution must never substitute it.
        let templated = Step {
            id: "unvalidated".to_owned(),
            name: None,
            if_expr: None,
            timeout_secs: None,
            action: ActionDef::SendMessage {
                text: "hi".to_owned(),
                channel: None,
                reply_in_thread: false,
                reply_to: Some("{{trigger.message_id}}".to_owned()),
            },
        };
        let resolved = resolve_step_templates(&templated, &ctx, &HashMap::new()).unwrap();
        match resolved {
            ActionDef::SendMessage { reply_to, .. } => {
                assert_eq!(reply_to.as_deref(), Some("{{trigger.message_id}}"));
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn resolve_send_message_reply_to_handles_modes_and_rejects_invalid() {
        let literal_id = "0123456789abcdef".repeat(4);
        assert_eq!(
            resolve_send_message_reply_to(false, None, "trigger-msg").unwrap(),
            None
        );
        assert_eq!(
            resolve_send_message_reply_to(true, None, "trigger-msg").unwrap(),
            Some("trigger-msg")
        );
        assert_eq!(
            resolve_send_message_reply_to(false, Some(&literal_id), "").unwrap(),
            Some(literal_id.as_str())
        );
        assert!(resolve_send_message_reply_to(true, None, "").is_err());
        assert!(resolve_send_message_reply_to(true, Some(&literal_id), "trigger-msg").is_err());
        assert!(resolve_send_message_reply_to(false, Some("{{trigger.message_id}}"), "").is_err());
    }

    #[tokio::test]
    async fn condition_or_expression() {
        let ctx = make_trigger(); // text contains "P1"
        let result = evaluate_condition(
            "str_contains(trigger_text, \"P1\") || str_contains(trigger_text, \"SEV1\")",
            &ctx,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_step_output_bool() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("request".to_owned(), json!({ "approved": true }));
        let result = evaluate_condition("steps_request_output_approved == true", &ctx, &outputs)
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_step_output_bool_false() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("request".to_owned(), json!({ "approved": false }));
        let result = evaluate_condition("steps_request_output_approved == false", &ctx, &outputs)
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_invalid_expression_returns_error() {
        let ctx = make_trigger();
        let err = evaluate_condition("this is not valid evalexpr @@@@", &ctx, &HashMap::new())
            .await
            .unwrap_err();
        assert!(matches!(err, WorkflowError::ConditionError(_)));
    }

    #[tokio::test]
    async fn condition_exceeding_max_expr_len_is_rejected() {
        let ctx = make_trigger();
        // Construct an expression that exceeds MAX_EXPR_LEN (4096 bytes).
        let long_expr = "true || ".repeat(625); // 8 * 625 = 5000 bytes
        let err = evaluate_condition(&long_expr, &ctx, &HashMap::new())
            .await
            .unwrap_err();
        match &err {
            WorkflowError::ConditionError(msg) => {
                assert!(
                    msg.contains("exceeds") || msg.contains("limit"),
                    "expected 'exceeds' or 'limit' in error message, got: {msg}"
                );
            }
            other => panic!("expected ConditionError, got: {other:?}"),
        }
    }

    #[test]
    fn parse_duration_hours() {
        assert_eq!(parse_duration_secs("1h").unwrap(), 3600);
        assert_eq!(parse_duration_secs("2h").unwrap(), 7200);
    }

    #[test]
    fn parse_duration_minutes() {
        assert_eq!(parse_duration_secs("5m").unwrap(), 300);
        assert_eq!(parse_duration_secs("30m").unwrap(), 1800);
    }

    #[test]
    fn parse_duration_seconds() {
        assert_eq!(parse_duration_secs("10s").unwrap(), 10);
        assert_eq!(parse_duration_secs("60s").unwrap(), 60);
    }

    #[test]
    fn parse_duration_plain_number() {
        assert_eq!(parse_duration_secs("42").unwrap(), 42);
    }

    #[test]
    fn parse_duration_invalid() {
        assert!(parse_duration_secs("not-a-duration").is_err());
    }

    #[test]
    fn resolve_unclosed_template_emits_literally() {
        // An unclosed `{{` should be emitted literally without panicking.
        let ctx = make_trigger();
        let out = resolve_template("Hello {{trigger.text", &ctx, &HashMap::new()).unwrap();
        // The unclosed `{{` and remaining text are emitted as-is.
        assert!(
            out.contains("{{"),
            "unclosed {{ should appear literally in output"
        );
    }

    #[test]
    fn resolve_empty_template_string() {
        let ctx = make_trigger();
        let out = resolve_template("", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "");
    }

    #[test]
    fn resolve_template_with_only_literal_text() {
        let ctx = make_trigger();
        let out = resolve_template("no placeholders at all", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "no placeholders at all");
    }

    #[test]
    fn resolve_multiple_different_trigger_fields() {
        let ctx = make_trigger();
        let out = resolve_template(
            "channel={{trigger.channel_id}} ts={{trigger.timestamp}} emoji={{trigger.emoji}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(out, "channel=channel-uuid-here ts=1700000000 emoji=fire");
    }

    #[test]
    fn resolve_trigger_message_id() {
        let ctx = make_trigger();
        let out = resolve_template("msg={{trigger.message_id}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "msg=event-id-hex");
    }

    #[test]
    fn resolve_step_output_boolean_value() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("gate".to_owned(), json!({ "approved": true }));
        let out =
            resolve_template("Approved: {{steps.gate.output.approved}}", &ctx, &outputs).unwrap();
        assert_eq!(out, "Approved: true");
    }

    #[test]
    fn resolve_step_output_number_value() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("count".to_owned(), json!({ "total": 42 }));
        let out = resolve_template("Total: {{steps.count.output.total}}", &ctx, &outputs).unwrap();
        assert_eq!(out, "Total: 42");
    }

    #[test]
    fn resolve_step_output_null_value_is_empty_string() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("step".to_owned(), json!({ "val": null }));
        let out = resolve_template("Val: {{steps.step.output.val}}", &ctx, &outputs).unwrap();
        assert_eq!(out, "Val: ");
    }

    #[test]
    fn resolve_unknown_step_id_left_literal() {
        let ctx = make_trigger();
        let out =
            resolve_template("{{steps.nonexistent.output.field}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "{{steps.nonexistent.output.field}}");
    }

    #[test]
    fn resolve_step_output_missing_field_left_literal() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("step".to_owned(), json!({ "other": "value" }));
        let out = resolve_template("{{steps.step.output.missing}}", &ctx, &outputs).unwrap();
        assert_eq!(out, "{{steps.step.output.missing}}");
    }

    #[test]
    fn resolve_truncate_zero_chars() {
        let ctx = make_trigger();
        let out =
            resolve_template("{{trigger.text | truncate(0)}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "");
    }

    #[test]
    fn resolve_truncate_longer_than_string() {
        let ctx = make_trigger(); // text = "P1 incident in production" (25 chars)
        let out =
            resolve_template("{{trigger.text | truncate(1000)}}", &ctx, &HashMap::new()).unwrap();
        // Truncating to more than the string length returns the full string.
        assert_eq!(out, "P1 incident in production");
    }

    #[test]
    fn resolve_pubkey_filter_non_pubkey_passes_through() {
        // Values that are not valid hex pubkeys are returned unchanged.
        let mut ctx = make_trigger();
        ctx.author = "short".to_owned();
        let out = resolve_template(
            "{{trigger.author | truncate_pubkey}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(out, "short");
    }

    #[test]
    fn resolve_npub_filter_passes_npub_through() {
        // Already-encoded npubs are not valid hex, so they pass through intact.
        let mut ctx = make_trigger();
        ctx.author = "npub1u9l940mmrk7nv0cw6maa5fz4vztj0vj42s5dagj38zx9gtxj7qls94fpux".to_owned();
        let out = resolve_template("{{trigger.author | npub}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, ctx.author);
    }

    #[test]
    fn resolve_unknown_filter_returns_error() {
        let ctx = make_trigger();
        let err = resolve_template(
            "{{trigger.text | nonexistent_filter}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap_err();
        assert!(matches!(err, WorkflowError::TemplateError(_)));
    }

    #[test]
    fn resolve_truncate_invalid_number_returns_error() {
        let ctx = make_trigger();
        let err = resolve_template("{{trigger.text | truncate(abc)}}", &ctx, &HashMap::new())
            .unwrap_err();
        assert!(matches!(err, WorkflowError::TemplateError(_)));
    }

    #[test]
    fn resolve_adjacent_templates_no_separator() {
        let ctx = make_trigger();
        let out =
            resolve_template("{{trigger.author}}{{trigger.emoji}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "abc123def456fire");
    }

    #[tokio::test]
    async fn condition_and_expression_both_true() {
        let ctx = make_trigger(); // text = "P1 incident in production"
        let result = evaluate_condition(
            "str_contains(trigger_text, \"P1\") && str_contains(trigger_text, \"production\")",
            &ctx,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_and_expression_one_false() {
        let ctx = make_trigger(); // text = "P1 incident in production"
        let result = evaluate_condition(
            "str_contains(trigger_text, \"P1\") && str_contains(trigger_text, \"staging\")",
            &ctx,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert!(!result);
    }

    #[tokio::test]
    async fn condition_not_expression() {
        let ctx = make_trigger(); // text = "P1 incident in production"
        let result =
            evaluate_condition("!str_contains(trigger_text, \"P2\")", &ctx, &HashMap::new())
                .await
                .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_str_starts_with() {
        let ctx = make_trigger(); // text = "P1 incident in production"
        let result = evaluate_condition(
            "str_starts_with(trigger_text, \"P1\")",
            &ctx,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_str_ends_with() {
        let ctx = make_trigger(); // text = "P1 incident in production"
        let result = evaluate_condition(
            "str_ends_with(trigger_text, \"production\")",
            &ctx,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_str_len() {
        let ctx = make_trigger(); // text = "P1 incident in production" (25 chars)
        let result = evaluate_condition("str_len(trigger_text) > 10", &ctx, &HashMap::new())
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_str_len_exact() {
        let mut ctx = make_trigger();
        ctx.text = "hello".to_owned(); // exactly 5 chars
        let result = evaluate_condition("str_len(trigger_text) == 5", &ctx, &HashMap::new())
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_emoji_field() {
        let ctx = make_trigger(); // emoji = "fire"
        let result = evaluate_condition("trigger_emoji == \"fire\"", &ctx, &HashMap::new())
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_author_field() {
        let ctx = make_trigger(); // author = "abc123def456"
        let result = evaluate_condition(
            "str_starts_with(trigger_author, \"abc\")",
            &ctx,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_webhook_field_registered() {
        let mut ctx = make_trigger();
        ctx.webhook_fields
            .insert("severity".to_owned(), "critical".to_owned());
        let result = evaluate_condition("trigger_severity == \"critical\"", &ctx, &HashMap::new())
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_step_output_string_comparison() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("fetch".to_owned(), json!({ "status": "ok" }));
        let result = evaluate_condition("steps_fetch_output_status == \"ok\"", &ctx, &outputs)
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_step_output_integer_comparison() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("count".to_owned(), json!({ "n": 5 }));
        let result = evaluate_condition("steps_count_output_n >= 5", &ctx, &outputs)
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_complex_nested_boolean() {
        let ctx = make_trigger(); // text = "P1 incident in production"
        let result = evaluate_condition(
            "(str_contains(trigger_text, \"P1\") || str_contains(trigger_text, \"P2\")) && str_contains(trigger_text, \"production\")",
            &ctx,
            &HashMap::new(),
        )
        .await.unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_false_literal() {
        let ctx = make_trigger();
        let result = evaluate_condition("false", &ctx, &HashMap::new())
            .await
            .unwrap();
        assert!(!result);
    }

    #[tokio::test]
    async fn condition_true_literal() {
        let ctx = make_trigger();
        let result = evaluate_condition("true", &ctx, &HashMap::new())
            .await
            .unwrap();
        assert!(result);
    }

    #[test]
    fn trigger_context_get_field_known_fields() {
        let ctx = make_trigger();
        assert_eq!(ctx.get_field("text"), Some("P1 incident in production"));
        assert_eq!(ctx.get_field("author"), Some("abc123def456"));
        assert_eq!(ctx.get_field("channel_id"), Some("channel-uuid-here"));
        assert_eq!(ctx.get_field("timestamp"), Some("1700000000"));
        assert_eq!(ctx.get_field("emoji"), Some("fire"));
        assert_eq!(ctx.get_field("message_id"), Some("event-id-hex"));
    }

    #[test]
    fn trigger_context_get_field_unknown_returns_none() {
        let ctx = make_trigger();
        assert!(ctx.get_field("nonexistent").is_none());
        assert!(ctx.get_field("").is_none());
    }

    #[test]
    fn trigger_context_get_field_webhook_field() {
        let mut ctx = make_trigger();
        ctx.webhook_fields
            .insert("repo".to_owned(), "buzz".to_owned());
        assert_eq!(ctx.get_field("repo"), Some("buzz"));
    }

    #[test]
    fn trigger_context_default_has_empty_fields() {
        let ctx = TriggerContext::default();
        assert_eq!(ctx.text, "");
        assert_eq!(ctx.author, "");
        assert_eq!(ctx.channel_id, "");
        assert_eq!(ctx.timestamp, "");
        assert_eq!(ctx.emoji, "");
        assert_eq!(ctx.message_id, "");
        assert!(ctx.webhook_fields.is_empty());
    }

    #[test]
    fn send_message_uses_bound_workflow_channel_by_default() {
        let workflow_channel_id = Uuid::new_v4();
        let resolved = resolve_send_message_channel(None, "", Some(workflow_channel_id))
            .expect("bound channel should be used");
        assert_eq!(resolved, workflow_channel_id.to_string());
    }

    #[test]
    fn send_message_rejects_cross_channel_override_for_bound_workflow() {
        let workflow_channel_id = Uuid::new_v4();
        let other_channel_id = Uuid::new_v4();
        let err = resolve_send_message_channel(
            Some(&other_channel_id.to_string()),
            "",
            Some(workflow_channel_id),
        )
        .unwrap_err();
        assert!(matches!(err, WorkflowError::InvalidDefinition(_)));
        assert!(
            err.to_string().contains("channel override must match"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn send_message_canonicalizes_valid_explicit_override_for_global_workflow() {
        let override_channel_id = Uuid::new_v4();
        let resolved =
            resolve_send_message_channel(Some(&override_channel_id.to_string()), "", None)
                .expect("override should be accepted");
        assert_eq!(resolved, override_channel_id.to_string());
    }

    #[tokio::test]
    async fn lease_free_delay_verifies_fence_before_and_after_sleep_without_holding_lease() {
        use std::sync::{Arc, Mutex};

        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let fence_events = Arc::clone(&events);
        let sleep_events = Arc::clone(&events);
        let result = execute_lease_free_delay(
            "30s",
            Uuid::new_v4(),
            "wait",
            move || {
                let fence_events = Arc::clone(&fence_events);
                async move {
                    fence_events.lock().unwrap().push("fence".to_owned());
                    Ok(())
                }
            },
            move |dur| {
                let sleep_events = Arc::clone(&sleep_events);
                async move {
                    sleep_events
                        .lock()
                        .unwrap()
                        .push(format!("sleep:{}s", dur.as_secs()));
                }
            },
        )
        .await
        .expect("lease-free delay should succeed");

        assert!(matches!(
            result,
            StepResult::Completed(ref value) if value["slept_secs"] == 30
        ));
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "fence".to_owned(),
                "sleep:30s".to_owned(),
                "fence".to_owned()
            ]
        );
    }

    #[tokio::test]
    async fn lease_free_delay_fails_closed_if_community_fence_closes_during_sleep() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let err = execute_lease_free_delay(
            "5s",
            Uuid::new_v4(),
            "wait",
            move || {
                let calls = Arc::clone(&calls_ref);
                async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        Ok(())
                    } else {
                        Err(WorkflowError::WebhookError(
                            "community write fence rejected workflow side effect: deleting".into(),
                        ))
                    }
                }
            },
            |_dur| async {},
        )
        .await
        .unwrap_err();

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(matches!(err, WorkflowError::WebhookError(msg) if msg.contains("deleting")));
    }

    #[tokio::test]
    async fn lease_free_delay_rejects_excessive_duration_before_touching_fence() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let err = execute_lease_free_delay(
            "5m",
            Uuid::new_v4(),
            "wait",
            move || {
                let calls = Arc::clone(&calls_ref);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
            |_dur| async {},
        )
        .await
        .unwrap_err();

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(matches!(err, WorkflowError::InvalidDefinition(_)));
    }

    #[cfg(feature = "reqwest")]
    #[tokio::test]
    async fn call_webhook_rejects_private_ip_literals_before_connecting() {
        for url in [
            "http://127.0.0.1:1/hook",
            "http://[::1]:1/hook",
            "http://169.254.169.254/latest/meta-data/",
        ] {
            let err = call_webhook_impl(url, "POST", &None, &None)
                .await
                .unwrap_err();
            assert!(
                matches!(err, WorkflowError::WebhookError(ref msg) if msg.contains("SSRF blocked")),
                "expected SSRF blocked for {url}, got {err:?}"
            );
        }
    }
}
