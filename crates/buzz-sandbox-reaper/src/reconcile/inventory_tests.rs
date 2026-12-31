use super::*;
use http::{Request, Response};
use kube::client::Body;

#[tokio::test]
async fn expired_tombstones_are_deleted_with_uid_and_version_preconditions() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let tombstone = |s: &fake::State, name: &str, ended_ago: i64| {
            sandbox(
                s,
                name,
                ended_ago + 600,
                "Suspended",
                json!({(LIFECYCLE): "ended", (ENDED_AT): ago(s, ended_ago),
                    (ENDED_REASON): "stopped", (CHECKPOINT): "missing"}),
            )
        };
        let old = tombstone(&s, "old", 30 * 24 * 3600);
        let recent = tombstone(&s, "recent", 30 * 24 * 3600 - 1);
        s.sandboxes.insert("old".into(), old);
        s.sandboxes.insert("recent".into(), recent);
    }
    let r = reconciler(&state, FakeStore::default());
    assert_eq!(pass(&r, &mut Memory::default()).await.unwrap().deleted, 1);
    let sent = writes(&state);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, http::Method::DELETE);
    assert!(sent[0].path.ends_with("/sandboxes/old"));
    assert_eq!(
        sent[0].body["preconditions"],
        json!({"uid": "sb-old", "resourceVersion": "1"})
    );
    assert!(state.lock().unwrap().sandboxes.contains_key("recent"));
}

/// Serve one page at a time over the real kube client. A write or a Pod
/// list before all Sandbox pages succeed is a test failure.
fn paged(
    mut page: impl FnMut(Option<&str>) -> Response<Body> + Send + 'static,
) -> Reconciler<FakeStore> {
    let service = tower::service_fn(move |request: Request<Body>| {
        assert_eq!(request.method(), http::Method::GET);
        let response = if request.uri().path().ends_with("/sandboxes") {
            let query: HashMap<_, _> =
                url::form_urlencoded::parse(request.uri().query().unwrap().as_bytes())
                    .into_owned()
                    .collect();
            assert_eq!(query["labelSelector"], selector());
            assert_eq!(query["limit"], inventory::PAGE_SIZE.to_string());
            page(query.get("continue").map(String::as_str))
        } else {
            assert!(request.uri().path().ends_with("/pods"));
            Response::new(Body::from(
                r#"{"metadata":{"resourceVersion":"2"},"items":[]}"#
                    .as_bytes()
                    .to_vec(),
            ))
        };
        std::future::ready(Ok::<_, std::convert::Infallible>(response))
    });
    Reconciler {
        client: Client::new(service, NS),
        store: FakeStore::default(),
        dry_run: false,
    }
}

fn response(s: &fake::State, items: Vec<Value>, token: &str, version: &str) -> Response<Body> {
    let body = json!({"metadata":{"resourceVersion":version,"continue":token},"items":items});
    Response::builder()
        .header(
            http::header::DATE,
            s.now.format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
        )
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

#[tokio::test]
async fn retained_history_is_counted_without_keeping_timers_or_receipts() {
    const COUNT: usize = 2_000;
    let s = fake::State::default();
    let r = paged(move |token| {
        let start = token.map_or(0, |t| t.parse::<usize>().unwrap());
        let end = COUNT.min(start + inventory::PAGE_SIZE as usize);
        let mut items = Vec::new();
        for n in start..end {
            let mut sb = sandbox(
                &s,
                &format!("session-{n}"),
                600,
                "Suspended",
                json!({
                    (INITIAL_POD): format!("pod-{n}"), (LIFECYCLE): "ended",
                    (ENDED_AT): ago(&s, 300), (CHECKPOINT): if n%2==0 { key() } else { "missing".into() },
                }),
            );
            sb["spec"]["podTemplate"] = json!({"padding":"x".repeat(4096)});
            items.push(sb);
        }
        let next = if end < COUNT {
            end.to_string()
        } else {
            String::new()
        };
        response(&s, items, &next, "42")
    });
    let mut memory = Memory::default();
    memory.receipts.insert("pod-1".into(), receipt(&key()));
    let summary = pass(&r, &mut memory).await.unwrap();
    assert_eq!(summary.states["ended"], COUNT as u64);
    assert_eq!(summary.checkpoint_objects_observed, COUNT as u64 / 2);
    assert!(memory.pod_missing_since.is_empty());
    assert!(memory.receipts.is_empty());
}

#[tokio::test]
async fn empty_page_continues_and_last_page_uses_the_first_clock() {
    let mut s = fake::State::default();
    let r = paged(move |token| match token {
        None => response(&s, vec![], "a+/=", "1"),
        Some("a+/=") => {
            let recent = sandbox(
                &s,
                "recent",
                3_000_000,
                "Suspended",
                json!({
                    (LIFECYCLE): "ended", (ENDED_AT): ago(&s, 30 * 86400 - 1),
                }),
            );
            let mut pending = sandbox(&s, "pending", 5, "Running", json!({}));
            pending["spec"]["podTemplate"] = json!({"unused":true});
            s.now += chrono::Duration::seconds(10);
            response(&s, vec![recent, pending], "", "1")
        }
        _ => panic!("unexpected continuation"),
    });
    let mut summary = Summary::default();
    let (pending, _) = r.list_sandboxes(NS, &config(), &mut summary).await.unwrap();
    assert_eq!(summary.states["ended"], 1);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].data, json!({"spec":{"operatingMode":"Running"}}));
}

#[tokio::test]
async fn incomplete_snapshots_are_discarded_before_writes_or_pruning() {
    for failure in ["expired", "changed", "repeated", "missing-date"] {
        let s = fake::State::default();
        let r = paged(move |token| {
            if token.is_none() {
                let expired = sandbox(
                    &s,
                    "expired",
                    4_000_000,
                    "Suspended",
                    json!({
                        (LIFECYCLE): "ended", (ENDED_AT): ago(&s, 3_000_000),
                    }),
                );
                return response(&s, vec![expired], "next", "42");
            }
            assert_eq!(token, Some("next"));
            match failure {
                "expired" => Response::builder().status(410).body(Body::empty()).unwrap(),
                "changed" => response(&s, vec![], "", "43"),
                "repeated" => response(&s, vec![], "next", "42"),
                _ => {
                    let mut reply = response(&s, vec![], "", "42");
                    reply.headers_mut().remove(http::header::DATE);
                    reply
                }
            }
        });
        let mut memory = Memory::default();
        memory.receipts.insert("waiting".into(), receipt(&key()));
        assert!(pass(&r, &mut memory).await.is_err(), "{failure}");
        assert!(memory.receipts.contains_key("waiting"));
        assert!(memory.pod_missing_since.is_empty());
    }
}
