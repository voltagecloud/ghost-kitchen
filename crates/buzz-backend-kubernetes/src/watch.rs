//! A watch only invalidates an observation. Callers must re-read and check
//! identity, ownership and deletion fences before acting.
use std::{fmt::Debug, time::Duration};

use futures_util::StreamExt;
use kube::api::{Api, ListParams, WatchEvent, WatchParams};
use serde::de::DeserializeOwned;
use tokio::time::{timeout_at, Instant};

/// Only a confirmed absence should start a LIST. An existing object with
/// missing metadata cannot provide a watch cursor and needs a paced retry.
#[derive(Debug, Clone, Copy)]
pub enum Observation<'a> {
    Missing,
    Present(Option<&'a str>),
}

/// Wait for a named object to change since a GET, or appear after a 404.
/// A named LIST supplies a consistent starting version for the absent case.
/// Older roles without watch permission retain bounded read retries.
pub async fn object_changed<K: Clone + DeserializeOwned + Debug>(
    api: &Api<K>,
    name: &str,
    observed: Observation<'_>,
    deadline: Instant,
    retry: Duration,
) {
    let selector = format!("metadata.name={name}");
    let watch = async {
        let list;
        let version = match observed {
            Observation::Present(version) => version.filter(|v| !v.is_empty())?,
            Observation::Missing => {
                list = api
                    .list_metadata(&ListParams::default().fields(&selector))
                    .await
                    .ok()?;
                if !list.items.is_empty() {
                    return Some(());
                }
                list.metadata.resource_version.as_deref()?
            }
        };
        let params = WatchParams::default().fields(&selector).timeout(30);
        let stream = api.watch_metadata(&params, version).await.ok()?;
        tokio::pin!(stream);
        while let Some(event) = stream.next().await {
            match event.ok()? {
                WatchEvent::Bookmark(_) => continue,
                WatchEvent::Error(_) => return None,
                WatchEvent::Added(_) | WatchEvent::Modified(_) | WatchEvent::Deleted(_) => {
                    return Some(())
                }
            }
        }
        None
    };
    if matches!(timeout_at(deadline, watch).await, Ok(None)) {
        tokio::time::sleep_until(deadline.min(Instant::now() + retry)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::core::v1::Pod;
    use kube::{client::Body, Client};
    use tower::service_fn;

    #[tokio::test(start_paused = true)]
    async fn existing_unversioned_pod_retries_without_spinning() {
        let service = service_fn(|_: http::Request<Body>| async {
            // A LIST for the already-observed Pod would spuriously signal
            // an appearance and bypass the retry deadline.
            let data = r#"{"apiVersion":"meta.k8s.io/v1","kind":"PartialObjectMetadataList","metadata":{},"items":[{"metadata":{"name":"worker"}}]}"#;
            Ok::<_, std::convert::Infallible>(http::Response::new(Body::from(
                data.as_bytes().to_vec(),
            )))
        });
        let pods = Api::<Pod>::namespaced(Client::new(service, "ns"), "ns");
        let start = Instant::now();
        object_changed(
            &pods,
            "worker",
            Observation::Present(None),
            start + Duration::from_secs(10),
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn missing_pod_watches_from_list_version() {
        let service = service_fn(|request: http::Request<Body>| async move {
            let uri = request.uri().to_string();
            assert!(
                uri.contains("fieldSelector=metadata.name%3Dworker"),
                "{uri}"
            );
            let data = if uri.contains("watch=true") {
                assert!(uri.contains("resourceVersion=17"), "{uri}");
                r#"{"type":"ADDED","object":{"apiVersion":"meta.k8s.io/v1","kind":"PartialObjectMetadata","metadata":{"name":"worker","resourceVersion":"18"}}}"#
            } else {
                r#"{"apiVersion":"meta.k8s.io/v1","kind":"PartialObjectMetadataList","metadata":{"resourceVersion":"17"},"items":[]}"#
            };
            Ok::<_, std::convert::Infallible>(http::Response::new(Body::from(
                format!("{data}\n").into_bytes(),
            )))
        });
        let pods = Api::<Pod>::namespaced(Client::new(service, "ns"), "ns");
        tokio::time::timeout(
            Duration::from_secs(2),
            object_changed(
                &pods,
                "worker",
                Observation::Missing,
                Instant::now() + Duration::from_secs(10),
                Duration::from_secs(10),
            ),
        )
        .await
        .expect("watch event should wake the waiter");
    }
}
