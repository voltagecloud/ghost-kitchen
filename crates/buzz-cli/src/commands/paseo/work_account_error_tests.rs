use super::{refusal, Op, REFUSED};
use crate::error::{error_json, exit_code};
use serde_json::{json, Value};

fn account_error(reply: Value) -> Value {
    let error = refusal(Op::WorkAccounts, reply).unwrap_err();
    assert_eq!(exit_code(&error), 4);
    let record = error_json(&error);
    assert_eq!(record["error"], "error");
    assert_eq!(record["retryable"], false);
    record
}

#[test]
fn work_account_refusals_keep_the_wire_code_and_legacy_message() {
    for code in [
        "work_accounts_conflict",
        "work_account_delivery_failed",
        "future_code",
    ] {
        let reply = json!({"ok":false, "code":code, "error":"work_account_busy", "retryable":true});
        let record = account_error(reply);
        assert_eq!(
            record["work_account"],
            json!({"outcome":"refused","code":code})
        );
        assert_eq!(
            record["message"],
            format!("{REFUSED} ({code}): work_account_busy")
        );
    }
}

#[test]
fn work_account_uncertainty_takes_precedence_over_any_attached_code() {
    for reply in [
        json!({"ok":false, "write_indeterminate":true}),
        json!({"ok":false, "write_indeterminate":true, "code":"work_accounts_conflict", "retryable":true}),
    ] {
        let record = account_error(reply);
        assert_eq!(record["work_account"], json!({"outcome":"indeterminate"}));
        assert_eq!(
            record["message"],
            "The profile write could not be confirmed. Check profile status before retrying"
        );
    }
    let uncoded = account_error(json!({"ok":false,"error":"work_accounts_conflict"}));
    assert_eq!(uncoded["work_account"], json!({"outcome":"uncoded"}));
    assert_eq!(
        account_error(json!({}))["work_account"],
        json!({"outcome":"invalid_reply"})
    );
}

#[test]
fn work_account_metadata_does_not_change_success_or_other_operations() {
    let success = json!({"ok":true, "revision":"42"});
    assert_eq!(refusal(Op::WorkAccounts, success.clone()).unwrap(), success);
    let error = refusal(
        Op::AgentConfig,
        json!({"ok":false,"code":"signer_mismatch"}),
    )
    .unwrap_err();
    assert_eq!(
        error_json(&error),
        json!({
            "error":"error", "message":format!("{REFUSED} (signer_mismatch): unknown"), "retryable":false
        })
    );
}
