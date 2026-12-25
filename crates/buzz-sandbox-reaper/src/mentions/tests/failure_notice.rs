use super::*;
use nostr::Keys;

fn fixture() -> (Identity, Event) {
    let owner = Keys::parse(&"33".repeat(32)).unwrap();
    let keys = Keys::parse(&"22".repeat(32)).unwrap();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &keys.public_key(), "").unwrap();
    let identity = Identity {
        name: "fixture".into(),
        namespace: "fixture".into(),
        revision: "1".into(),
        registered_at: 0,
        owner: owner.public_key(),
        keys,
        auth: buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap(),
        relay: "ws://127.0.0.1:3000".into(),
    };
    let event = EventBuilder::new(Kind::Custom(9), "task text must not appear in the notice")
        .tags([
            Tag::parse(["h", "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10"]).unwrap(),
            Tag::public_key(identity.keys.public_key()),
        ])
        .sign_with_keys(&owner)
        .unwrap();
    (identity, event)
}

#[test]
fn only_uninterrupted_busy_refusals_confirm_no_start() {
    let (identity, event) = fixture();
    let busy = crate::routing::Refusal::Busy.reply(None);
    let error = ManagerError::from_reply_value(&busy).unwrap();
    let code = error.code().unwrap();
    for (prior, receipt) in [(0, false), (1, false), (0, true)] {
        // Resume a journal that predates busy counts. Any existing attempt
        // may have timed out or crashed after submitting the launch.
        let mut pending: crate::mentions::journal::Pending = serde_json::from_value(json!({
            "event": event, "attempts": prior, "retry_at": 0, "notice": null
        }))
        .unwrap();
        loop {
            pending.attempts += 1;
            let outcome = pending.record_failure(code.clone(), receipt);
            if gives_up(Some(&error), &outcome, pending.attempts) {
                assert_eq!(pending.attempts, MAX_ATTEMPTS);
                let notice =
                    failure_notice(&identity, &event, &outcome, Some("private detail")).unwrap();
                assert!(notice.verify().is_ok());
                if prior == 0 && !receipt {
                    assert_eq!(
                        notice.content,
                        format!("I did not start: {}", busy["error"].as_str().unwrap())
                    );
                    assert!(notice.content.contains("reserved"));
                } else {
                    assert_eq!(notice.content, UNCERTAIN);
                }
                break;
            }
            pending = serde_json::from_value(serde_json::to_value(pending).unwrap()).unwrap();
        }
    }
}

#[test]
fn denial_reports_the_reason_in_the_signed_thread_reply() {
    let (identity, event) = fixture();
    for reason in [
        "agent is private in this channel",
        "agent handoff requires task ancestry",
        "handoff parent does not match this task",
        "four agent handoffs already admitted; ask a human before continuing",
    ] {
        let notice = failure_notice(
            &identity,
            &event,
            &RefusalCode::SharedTaskDenied,
            Some(reason),
        )
        .unwrap();
        assert_eq!(notice.content, format!("Shared task refused: {reason}"));
        assert_eq!(notice.pubkey, identity.keys.public_key());
        assert!(notice.verify().is_ok());
        for tag in [
            vec!["h", "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10"],
            vec!["e", &event.id.to_hex(), "", "root"],
            vec!["e", &event.id.to_hex(), "", "reply"],
        ] {
            assert!(notice.tags.iter().any(|actual| actual.as_slice() == tag));
        }
    }
}

#[test]
fn missing_reasons_and_other_failures_keep_existing_notices() {
    let (identity, event) = fixture();
    for reason in [None, Some(""), Some("   ")] {
        let notice =
            failure_notice(&identity, &event, &RefusalCode::SharedTaskDenied, reason).unwrap();
        assert!(notice
            .content
            .starts_with("Shared task refused: current sharing permission"));
    }
    for code in [
        RefusalCode::SharedTaskRetry,
        RefusalCode::LaunchFailed,
        RefusalCode::SessionEnded,
    ] {
        let original = failure_notice(&identity, &event, &code, None).unwrap();
        let with_detail =
            failure_notice(&identity, &event, &code, Some("private upstream detail")).unwrap();
        assert_eq!(with_detail.content, original.content);
        assert!(!with_detail.content.contains("private upstream detail"));
    }
}

/// Every work account exhausted: the notice names the earliest reset.
#[test]
fn an_exhausted_list_shows_the_earliest_reset() {
    let (identity, event) = fixture();
    let reset = Timestamp::now().as_secs() + 3 * 24 * 60 * 60;
    let notice = failure_notice_from_reply(
        &identity,
        &event,
        &RefusalCode::WorkAccountsExhausted,
        &json!({"resets_at": reset}),
    )
    .unwrap();
    let expected = crate::continuation::reset_text(reset, Timestamp::now().as_secs());
    assert!(
        notice.content.starts_with(
            "I did not start: Every work account in this worker's list is at its usage limit."
        ),
        "{}",
        notice.content
    );
    assert!(
        notice
            .content
            .ends_with(&format!(" The earliest reset is {expected}.")),
        "{}",
        notice.content
    );
    let without =
        failure_notice(&identity, &event, &RefusalCode::WorkAccountsExhausted, None).unwrap();
    assert!(!without.content.contains("earliest reset"));
}

#[test]
fn duplicate_is_terminal_but_original_pickup_is_unknown() {
    let (identity, event) = fixture();
    let code = RefusalCode::SharedHandoffDuplicate;
    assert!(gives_up(
        Some(&ManagerError::new(code.clone(), "")),
        &code,
        1
    ));
    let notice = failure_notice(&identity, &event, &code, None).unwrap();
    notice.verify().unwrap();
    assert!(notice
        .tags
        .iter()
        .any(|tag| tag.as_slice() == ["buzz-handoff-status", "unknown"]));
}

#[test]
fn connector_notice_rebuilds_the_reason_without_echoing_untrusted_text() {
    use crate::connectors::{App, Check, State};
    let (identity, event) = fixture();
    let mut reply = Check::Checked([(App::Grain, State::NoCallableTool)].into()).reply();
    let expected = reply["error"].as_str().unwrap().to_owned();
    reply["error"] = json!("private provider output");
    let code = RefusalCode::WorkAccountAppsMissing;
    let signed = failure_notice_from_reply(&identity, &event, &code, &reply).unwrap();
    signed.verify().unwrap();
    assert_eq!(signed.content, format!("I did not start: {expected}"));
    assert!(signed.content.contains("Grain"));
    reply["connector_check"] = json!({"checked":{"grain":"private output"}});
    let safe = failure_notice_from_reply(&identity, &event, &code, &reply).unwrap();
    assert!(!safe.content.contains("private"));
}
