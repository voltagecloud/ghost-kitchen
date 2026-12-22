use super::*;
use serde_json::json;

const KEY: &str = "cccccccccccccccccccccccccc";

fn agent() -> nostr::Keys {
    nostr::Keys::parse(&"22".repeat(32)).unwrap()
}

/// A terminated work runner Pod whose agent container wrote `message`.
fn pod(labels: Value, message: &str) -> Pod {
    serde_json::from_value(json!({
        "metadata": {"name": "s", "uid": "pod-1", "labels": labels,
            "annotations": {
                lifecycle::ANNOTATION_PUBKEY_FULL: agent().public_key().to_hex(),
                lifecycle::CHANNEL: "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10",
                lifecycle::THREAD: "ab".repeat(32)}},
        "status": {"phase": "Succeeded", "containerStatuses": [{
            "name": "agent", "image": "i", "imageID": "", "ready": false, "restartCount": 0,
            "state": {"terminated": {"exitCode": 0, "message": message}}}]}
    }))
    .unwrap()
}

fn runner_labels() -> Value {
    json!({buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL: KEY})
}

/// The stop record names the limit, reset and floor; the account and thread
/// come from the manager's own labels and annotations.
#[test]
fn a_stopped_runner_is_read_from_its_termination_message() {
    let message = json!({"version": 1, "checkpoint": "dev/g/k.tar.gz",
        "account_limit": {"limit": "usage_limit", "resets_at": 1_800_000_000, "floor": 1_799_999_000}})
    .to_string();
    assert_eq!(
        Stopped::of(&pod(runner_labels(), &message)),
        Some(Stopped {
            pod: "pod-1".into(),
            session: "s".into(),
            account: format!("wa_{KEY}"),
            provider: crate::routing::Provider::Claude,
            agent: agent().public_key(),
            channel: "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10".into(),
            root: "ab".repeat(32),
            limit: "usage_limit".into(),
            resets_at: Some(1_800_000_000),
            floor: 1_799_999_000,
            service_account: None,
        })
    );
}

#[test]
fn gemini_and_codex_stops_are_attributed_to_their_named_account() {
    let labels = json!({buzz_backend_kubernetes::GEMINI_ACCOUNT_LABEL: KEY});
    let message = json!({"version": 1, "account_limit": {
        "limit": "usage_limit", "resets_at": null, "floor": 1_799_999_000
    }})
    .to_string();
    let stopped = Stopped::of(&pod(labels, &message)).unwrap();
    assert_eq!(stopped.provider, crate::routing::Provider::Gemini);
    let labels = json!({buzz_backend_kubernetes::CODEX_ACCOUNT_LABEL: KEY});
    let codex = Stopped::of(&pod(labels, &message)).unwrap();
    assert_eq!(codex.provider, crate::routing::Provider::Codex);
    assert_eq!(codex.account, format!("wa_{KEY}"));
    assert_eq!(stopped.account, format!("wa_{KEY}"));
}

/// Only a work runner's usage limit or exhausted credits continue: not a
/// hold, a plain receipt, a sign-in runner, or an unlabelled Pod.
#[test]
fn only_a_runner_limit_stop_continues() {
    let record = |limit: &str| {
        json!({"version": 1, "account_limit": {"limit": limit, "floor": 5}}).to_string()
    };
    assert!(Stopped::of(&pod(runner_labels(), &record("out_of_credits"))).is_some());
    assert!(Stopped::of(&pod(runner_labels(), &record("account_on_hold"))).is_none());
    assert!(Stopped::of(&pod(
        runner_labels(),
        &json!({"version": 1, "checkpoint": "dev/g/k.tar.gz"}).to_string()
    ))
    .is_none());
    let signin = json!({buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL: KEY,
        crate::claude_signin::SIGNIN_LABEL: "v1"});
    assert!(Stopped::of(&pod(signin, &record("usage_limit"))).is_none());
    assert!(Stopped::of(&pod(json!({}), &record("usage_limit"))).is_none());
    // A record without a floor cannot place the replay.
    let no_floor = json!({"version": 1, "account_limit": {"limit": "usage_limit"}}).to_string();
    assert!(Stopped::of(&pod(runner_labels(), &no_floor)).is_none());
}

#[test]
fn reset_times_read_as_utc_today_or_with_a_date() {
    // 2026-12-12T03:00:00Z.
    let now = 1_797_044_400;
    assert_eq!(reset_text(now + 12 * 3600 + 40 * 60, now), "15:40 UTC");
    assert_eq!(reset_text(now + 2 * 86_400, now), "Dec 14 03:00 UTC");
}

#[test]
fn an_exhausted_resolution_shows_the_earliest_reset() {
    let now = 1_797_044_400;
    let reply = Refusal::Exhausted(Some(now + 3600)).reply(None);
    assert_eq!(
        refusal_text(&reply, now),
        "Every work account in this worker's list is at its usage limit. The earliest reset is 04:00 UTC. Mention me again after that."
    );
    let revoked = Refusal::Revoked.reply(Some(2));
    assert!(refusal_text(&revoked, now).starts_with("I could not continue: A work account"));
}

/// A continuation keeps the profile the stopped Pod ran with. Mutation:
/// make `ran_full` return `true` → a deny-only runner continues full.
#[test]
fn a_continuation_keeps_the_stopped_pods_profile() {
    let message = json!({"version": 1,
        "account_limit": {"limit": "usage_limit", "resets_at": null, "floor": 1_799_999_000}})
    .to_string();
    let mut stopped = Stopped::of(&pod(runner_labels(), &message)).unwrap();
    let deny_only = Some("agent-deny-only");
    for (account, full) in [
        (Some("agent-workspace"), true),
        (Some("agent-deny-only"), false),
        (None, false),
    ] {
        stopped.service_account = account.map(str::to_owned);
        assert_eq!(stopped.ran_full(deny_only), full, "{account:?}");
    }
    stopped.service_account = Some("agent-workspace".into());
    assert!(stopped.ran_full(None), "no deny-only Sandbox configured");
}

#[test]
fn continuation_keeps_the_sanitized_connector_failure() {
    use crate::connectors::{App, Check, ProbeError};
    let mut reply = Check::Unverified([App::DocuSign].into(), ProbeError::Timeout).reply();
    reply["error"] = json!("private upstream text");
    let notice = refusal_text(&reply, 0);
    assert!(
        notice.contains("DocuSign") && notice.contains("timed out"),
        "{notice}"
    );
    assert!(!notice.contains("private"));
}
