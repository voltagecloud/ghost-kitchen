use super::*;
use kube::{client::Body, Client};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

fn sandbox() -> DynamicObject {
    serde_json::from_value(json!({"metadata":{"uid":"s"}})).unwrap()
}

fn pod(state: Value) -> Value {
    json!({
        "apiVersion":"v1", "kind":"Pod",
        "metadata":{"name":"test","uid":"original","ownerReferences":[{
            "apiVersion":"agents.x-k8s.io/v1beta1","kind":"Sandbox","uid":"s",
            "name":"test","controller":true
        }]},
        "status":{"phase":"Running","containerStatuses":[{
            "name":"agent","image":"i","imageID":"","ready":false,"restartCount":0,"state":state
        }]}
    })
}

fn waiting() -> Value {
    pod(json!({"waiting":{"reason":"ImagePullBackOff","message":"private detail"}}))
}

fn running() -> Value {
    pod(json!({"running":{}}))
}

fn list(rv: u64, items: Vec<Value>) -> String {
    json!({"kind":"PodList","apiVersion":"v1","metadata":{"resourceVersion":rv.to_string()},"items":items}).to_string()
}

fn event(kind: &str, object: Value) -> String {
    format!("{}\n", json!({"type":kind, "object":object}))
}

// Each response specifies the expected watch version (None for a list)
// and the elapsed time before the apiserver replies. Extra requests fail.
fn api(responses: Vec<(Option<u64>, u64, String)>) -> Api<Pod> {
    let responses = Arc::new(Mutex::new(responses.into_iter()));
    let service = tower::service_fn(move |req: http::Request<Body>| {
        let (version, delay, body) = responses
            .lock()
            .unwrap()
            .next()
            .expect("unexpected request");
        async move {
            let query = req.uri().query().unwrap();
            assert!(
                query.contains("fieldSelector=metadata.name%3Dtest"),
                "{query}"
            );
            assert_eq!(query.contains("watch=true"), version.is_some());
            if let Some(rv) = version {
                assert!(query
                    .split('&')
                    .any(|v| v == format!("resourceVersion={rv}")));
            }
            if delay > 0 {
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }
            Ok::<_, std::convert::Infallible>(http::Response::new(Body::from(body.into_bytes())))
        }
    });
    Api::namespaced(Client::new(service, "agents"), "agents")
}

async fn start(pods: &Api<Pod>) -> Result<String, ProviderError> {
    wait_for_start(pods, &sandbox(), "test", "original").await
}

#[tokio::test(start_paused = true)]
async fn already_running_returns_without_watching() {
    let pods = api(vec![(None, 0, list(1, vec![running()]))]);
    assert_eq!(start(&pods).await.unwrap(), "test");
}

#[tokio::test(start_paused = true)]
async fn missing_pod_watches_from_empty_snapshot_until_added() {
    let pods = api(vec![
        (None, 0, list(4, vec![])),
        (Some(4), 1, event("ADDED", waiting())),
    ]);
    assert!(
        wait_for_creation(&pods, "test", Instant::now() + Duration::from_secs(2))
            .await
            .unwrap()
    );
}

#[tokio::test(start_paused = true)]
async fn cold_start_completes_on_agent_running_without_polling() {
    let pods = api(vec![
        (None, 0, list(7, vec![waiting()])),
        (Some(7), 76, event("MODIFIED", running())),
    ]);
    let before = Instant::now();
    assert_eq!(start(&pods).await.unwrap(), "test");
    assert_eq!(before.elapsed(), Duration::from_secs(76));
}

#[tokio::test(start_paused = true)]
async fn unrelated_pod_and_running_sidecar_do_not_confirm_startup() {
    let mut unrelated = running();
    unrelated["metadata"]["name"] = "other".into();
    let mut sidecar = running();
    sidecar["status"]["containerStatuses"][0]["name"] = "sidecar".into();
    let pods = api(vec![
        (None, 0, list(7, vec![waiting()])),
        (
            Some(7),
            0,
            event("MODIFIED", unrelated)
                + &event("MODIFIED", sidecar)
                + &event("DELETED", waiting()),
        ),
    ]);
    assert_eq!(
        start(&pods).await.unwrap_err().code,
        Some(ErrorCode::PodLost)
    );
}

#[tokio::test(start_paused = true)]
async fn refuses_lost_replaced_and_ended_pods_on_watch() {
    let mut replacement = running();
    replacement["metadata"]["uid"] = "other".into();
    let mut wrong_owner = running();
    wrong_owner["metadata"]["ownerReferences"][0]["uid"] = "other".into();
    let mut failed = waiting();
    failed["status"]["phase"] = "Failed".into();
    for (kind, object, code) in [
        ("DELETED", running(), ErrorCode::PodLost),
        ("MODIFIED", replacement, ErrorCode::PodReplaced),
        ("MODIFIED", wrong_owner, ErrorCode::PodReplaced),
        ("MODIFIED", failed, ErrorCode::PodEnded),
        (
            "MODIFIED",
            pod(json!({"terminated":{"exitCode":1}})),
            ErrorCode::PodEnded,
        ),
    ] {
        let pods = api(vec![
            (None, 0, list(2, vec![waiting()])),
            (Some(2), 0, event(kind, object)),
        ]);
        assert_eq!(start(&pods).await.unwrap_err().code, Some(code));
    }
}

#[tokio::test(start_paused = true)]
async fn expired_or_closed_watch_relists_without_extending_deadline() {
    let expired = json!({"status":"Failure","code":410,"reason":"Expired","message":"too old"});
    for body in [
        event("ERROR", expired.clone()),
        expired.to_string(),
        String::new(),
    ] {
        let pods = api(vec![
            (None, 0, list(5, vec![waiting()])),
            (Some(5), 70, body),
            (None, 0, list(9, vec![waiting()])),
            (Some(9), 80, event("MODIFIED", running())),
        ]);
        let before = Instant::now();
        let error = start(&pods).await.unwrap_err();
        assert_eq!(before.elapsed(), Duration::from_secs(DEPLOY_DEADLINE_SECS));
        assert!(error.message.contains("image pull pending"));
        assert!(!error.message.contains("private detail"));
    }
}

#[tokio::test(start_paused = true)]
async fn watch_denied_fails_immediately_without_leaking_the_api_message() {
    let denied =
        json!({"status":"Failure","code":403,"reason":"Forbidden","message":"private detail"});
    let pods = api(vec![
        (None, 0, list(1, vec![waiting()])),
        (Some(1), 0, denied.to_string()),
    ]);
    let error = start(&pods).await.unwrap_err();
    assert!(error.message.contains("Forbidden"));
    assert!(!error.message.contains("private detail"));
}
