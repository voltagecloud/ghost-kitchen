use super::*;
use crate::usage::{PromptResponseUsage, StandardAdapterKind, StandardUsageTracker};

pub(super) fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../../test-fixtures/job-events/turn-usage.json"
    ))
    .unwrap()
}

fn usage() -> crate::usage::TurnUsage {
    let mut tracker = StandardUsageTracker::default();
    tracker.begin_turn("private-session");
    tracker.record_prompt_usage(
        "private-session",
        PromptResponseUsage {
            input_tokens: 12,
            output_tokens: 7,
            total_tokens: 22,
            cached_read_tokens: Some(3),
            cached_write_tokens: None,
        },
        StandardAdapterKind::Codex,
    );
    tracker.take().unwrap()
}

pub(super) async fn record_oversized_turns(handle: &JobEventsHandle) {
    let sink = handle
        .usage_sink(Some("implement".into()))
        .unwrap()
        .unwrap();
    let fixture = fixture();
    let id = fixture["turn_id"].as_str().unwrap();
    let mut oversized = usage();
    oversized.turn_input_tokens = Some(2_147_483_648);
    sink.record(id, &oversized).await;
    for cost in [1_000_000.000_001, f64::MAX] {
        let mut overpriced = usage();
        overpriced.turn_cost_usd = Some(cost);
        sink.record(id, &overpriced).await;
    }
}

#[test]
fn both_outbox_transports_enforce_each_usage_limit_before_assigning_a_sequence() {
    let f = Fixture::new();
    let scope = f.grant.ids_for("project").unwrap();
    let path = f.socket.with_extension("journal");
    let mut outbox = Outbox::open(&path).unwrap();
    let mut expected = Vec::new();
    for (field, limit) in [
        ("input_tokens", 2_147_483_647_u64),
        ("output_tokens", 2_147_483_647),
        ("total_tokens", 2_147_483_647),
        ("cache_read_tokens", 2_147_483_647),
        ("cache_write_tokens", 2_147_483_647),
        ("cost_microusd", 1_000_000_000_000),
    ] {
        let mut value = fixture();
        value[field] = json!(limit + 1);
        let bad: Body = serde_json::from_value(value.clone()).unwrap();
        assert!(
            outbox.enqueue(&f.grant, "project", bad.clone()).is_err(),
            "{field}"
        );
        assert!(
            outbox.enqueue_batch_for_scope(&scope, vec![bad]).is_err(),
            "{field}"
        );
        assert_eq!(outbox.pending(), expected.len());

        value[field] = json!(limit);
        let good: Body = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(
            outbox.enqueue(&f.grant, "project", good.clone()).unwrap(),
            expected.len() as u64
        );
        expected.push(value.clone());
        assert_eq!(
            outbox.enqueue_batch_for_scope(&scope, vec![good]).unwrap(),
            expected.len() as u64
        );
        expected.push(value);
    }
    drop(outbox);
    let actual: Vec<_> = Outbox::open(path)
        .unwrap()
        .pending_observations(&scope)
        .unwrap()
        .into_iter()
        .map(|entry| json!(entry.body))
        .collect();
    assert_eq!(actual, expected);
}

pub(super) async fn publish(handle: &JobEventsHandle) {
    let mut ctx = crate::pool::tests::make_prompt_context_no_owner();
    ctx.job_usage = handle.usage_sink(Some("implement".into())).unwrap();
    crate::pool::publish_agent_turn_metric(
        &ctx,
        Some(usage()),
        None,
        "private-session",
        fixture()["turn_id"].as_str().unwrap(),
        None,
    )
    .await;
}

#[tokio::test]
async fn job_usage_is_opt_in_scoped_and_replayed_from_the_journal() {
    let f = Fixture::new();
    let (producer, listener) = f.open(&f.grant).unwrap();
    let handle = JobEventsHandle {
        producer,
        tasks: JoinSet::new(),
    };
    assert!(handle.usage_sink(None).unwrap().is_none());
    assert!(handle.usage_sink(Some("unknown".into())).is_err());
    let sink = handle.usage_sink(Some("review".into())).unwrap().unwrap();
    let mut unreliable = usage();
    unreliable.delta_reliable = false;
    let id = format!("{}:initial", fixture()["turn_id"].as_str().unwrap());
    sink.record(&id, &unreliable).await;
    sink.record("untrusted text", &usage()).await;
    assert_eq!(handle.producer.outbox.lock().unwrap().pending(), 0);
    publish(&handle).await;
    let mut priced = usage();
    priced.turn_cost_usd = Some(0.000042);
    priced.cumulative_cost_usd = Some(1234.0);
    sink.record(&id, &priced).await;
    drop(sink);
    drop(listener);
    drop(handle);

    let (reopened, _listener) = f.open(&f.grant).unwrap();
    let now = Timestamp::now().as_secs();
    let due = reopened
        .outbox
        .lock()
        .unwrap()
        .due_events(&f.keys, &f.grant, now)
        .unwrap();
    assert_eq!(due.events.len(), 2);
    for (seq, event) in due.events {
        let (_, message) = open_message(&f.owner, &event, now).unwrap();
        assert_eq!(message.scope, f.grant.ids_for("project").unwrap());
        assert_eq!(message.seq, seq);
        let mut expected = fixture();
        if seq == 1 {
            expected["role"] = json!("review");
            expected["initial"] = json!(true);
            expected["cost_microusd"] = json!(42);
        }
        assert_eq!(json!(message.body), expected);
    }
}

#[tokio::test]
async fn measured_turn_with_expired_grant_fails_harness_drain() {
    let f = Fixture::new();
    let (mut producer, _listener) = f.open(&f.grant).unwrap();
    Arc::get_mut(&mut producer)
        .unwrap()
        .grant
        .as_mut()
        .unwrap()
        .expires_at = 0;
    let handle = JobEventsHandle {
        producer,
        tasks: JoinSet::new(),
    };
    publish(&handle).await;
    assert_eq!(handle.producer.outbox.lock().unwrap().pending(), 0);
    let error = handle.drain(Duration::ZERO).await.unwrap_err();
    assert!(error.to_string().contains("usage was not journaled"));
}

#[test]
fn turn_usage_rejects_extra_fields_empty_counts_and_out_of_range_values() {
    let mut extra = fixture();
    extra["prompt"] = json!("private");
    assert!(serde_json::from_value::<Body>(extra).is_err());
    let f = Fixture::new();
    let mut empty = fixture();
    for field in [
        "input_tokens",
        "output_tokens",
        "total_tokens",
        "cache_read_tokens",
    ] {
        empty[field] = Value::Null;
    }
    for cost in [Value::Null, json!(u64::MAX)] {
        empty["cost_microusd"] = cost;
        let body: Body = serde_json::from_value(empty.clone()).unwrap();
        assert!(build_message(&f.keys, &f.grant, "project", 0, body, Timestamp::now()).is_err());
    }
}
