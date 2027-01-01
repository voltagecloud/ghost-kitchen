use std::fs;
use std::path::Path;

use buzz_sdk::job_events::ScopeIds;
use buzz_sdk::workflow_draft::{
    verify_event, verify_event_any, ExpectedLaunch, NormalizedWorkflowDraftScope,
    NormalizedWorkflowDraftV2, WorkflowDraftError,
};
use nostr::{Event, EventId, PublicKey};
use serde_json::Value;
use uuid::Uuid;

#[test]
fn golden_v2_workflow_draft_fixture_verifies_and_roundtrips() {
    let fixture_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workflow_draft_v2.golden.json");
    let raw = fs::read_to_string(&fixture_path).expect("golden fixture must exist");
    let doc: Value = serde_json::from_str(&raw).expect("golden fixture must be valid JSON");

    let now = doc["now"].as_u64().unwrap();
    let launch = &doc["expected_launch"];
    let owner = PublicKey::from_hex(launch["owner"].as_str().unwrap()).unwrap();
    let agent = PublicKey::from_hex(launch["agent"].as_str().unwrap()).unwrap();
    let channel_id = Uuid::parse_str(launch["channel_id"].as_str().unwrap()).unwrap();
    let thread_root = EventId::from_hex(launch["thread_root"].as_str().unwrap()).unwrap();
    let scope: ScopeIds = serde_json::from_value(launch["scope"].clone()).unwrap();
    let repository = launch["repository"].as_str().unwrap();
    let developer = launch["developer"].as_str().unwrap();

    let event: Event = serde_json::from_value(doc["event"].clone()).unwrap();
    let expected = ExpectedLaunch {
        developer,
        owner,
        agent,
        channel_id,
        thread_root,
        scope: &scope,
        repository,
        max_expires: None,
        now,
    };

    // V1 verifier refuses v2 golden fixture.
    assert_eq!(
        verify_event(&event, &expected).unwrap_err(),
        WorkflowDraftError::BadTag
    );

    let verified = verify_event_any(&event, &expected).expect("golden v2 event must verify");
    assert_eq!(verified.event_id(), event.id);
    let expected_norm: NormalizedWorkflowDraftV2 =
        serde_json::from_value(doc["normalized"].clone()).unwrap();
    assert_eq!(
        verified.normalized(),
        &NormalizedWorkflowDraftScope::V2(expected_norm.clone())
    );

    // Expired timestamp must fail closed.
    let expired = ExpectedLaunch {
        now: expected_norm.expires,
        ..expected
    };
    assert_eq!(
        verify_event_any(&event, &expired).unwrap_err(),
        WorkflowDraftError::Expired
    );
}
