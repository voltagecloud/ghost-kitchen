use super::postgres_tests::{bridge_handler_test_state, make_nip98_headers, oneshot_request_full};
use axum::http::StatusCode;
use nostr::{EventBuilder, Keys, Kind};
use std::sync::Arc;

const QUERY_BODY: &[u8] = br#"[{"kinds":[1],"limit":1}]"#;

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn exhausted_reads_leave_signed_posts_available_and_vice_versa() {
    let mut state = (*bridge_handler_test_state()
        .await
        .expect("Postgres and Redis"))
    .clone();
    let host = format!("quota-{}.local", uuid::Uuid::new_v4());
    state.db.ensure_configured_community(&host).await.unwrap();
    let mut config = state.auth.config().clone();
    config.rate_limits.api_reads_per_min = Some(2);
    config.rate_limits.api_writes_per_min = Some(1);
    state.auth = Arc::new(buzz_auth::AuthService::new(config));
    let state = Arc::new(state);

    for writes_first in [false, true] {
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::Metadata, r#"{"name":"quota test"}"#)
            .sign_with_keys(&keys)
            .unwrap();
        let body = serde_json::to_vec(&event).unwrap();
        let check = async |path: &str, expected| {
            let data = if path == "/events" {
                body.as_slice()
            } else {
                QUERY_BODY
            };
            let headers = make_nip98_headers(&keys, &format!("https://{host}{path}"), "POST", data);
            let (status, _, _) =
                oneshot_request_full(state.clone(), "POST", path, &host, headers, data).await;
            assert_eq!(status, expected, "{path}, writes_first={writes_first}");
        };
        let writes = async || {
            check("/events", StatusCode::OK).await;
            check("/events", StatusCode::TOO_MANY_REQUESTS).await;
        };
        if writes_first {
            writes().await;
        }
        check("/query", StatusCode::OK).await;
        check("/count", StatusCode::OK).await;
        check("/query", StatusCode::TOO_MANY_REQUESTS).await;
        if !writes_first {
            writes().await;
        }
    }
}
