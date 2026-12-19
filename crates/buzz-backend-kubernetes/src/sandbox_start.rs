//! Observe the named Pod through the existing deployment deadlines. The list's
//! resource version bridges the snapshot and the watch without a missed update.
use super::{api_failure, owned_pod, DEPLOY_DEADLINE_SECS};
use crate::wire::{ErrorCode, ProviderError};
use futures_util::TryStreamExt;
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, ListParams, WatchEvent, WatchParams};
use kube::core::DynamicObject;
use std::time::Duration;
use tokio::time::{timeout_at, Instant};

pub(super) async fn wait_for_creation(
    pods: &Api<Pod>,
    name: &str,
    deadline: Instant,
) -> Result<bool, ProviderError> {
    // An empty list still supplies the version to watch from, unlike a 404.
    observe(pods, name, deadline, |pod| Ok(pod.is_some())).await
}

pub(super) async fn wait_for_start(
    pods: &Api<Pod>,
    sandbox: &DynamicObject,
    name: &str,
    uid: &str,
) -> Result<String, ProviderError> {
    let deadline = Instant::now() + Duration::from_secs(DEPLOY_DEADLINE_SECS);
    let mut condition = "waiting for the agent container";
    let started = observe(pods, name, deadline, |pod| {
        let child = pod.ok_or_else(|| {
            ProviderError::refused(
                ErrorCode::PodLost,
                "Sandbox lost its Pod during startup; explicit recovery is required",
            )
        })?;
        if child.metadata.uid.as_deref() != Some(uid)
            || !owned_pod(child, sandbox)
            || child.metadata.deletion_timestamp.is_some()
        {
            return Err(ProviderError::refused(
                ErrorCode::PodReplaced,
                "Sandbox Pod changed during startup; explicit recovery is required",
            ));
        }
        let status = child.status.as_ref();
        let state = status
            .and_then(|s| s.container_statuses.as_ref())
            .and_then(|containers| containers.iter().find(|c| c.name == "agent"))
            .and_then(|c| c.state.as_ref());
        if state.is_some_and(|s| s.terminated.is_some())
            || matches!(
                status.and_then(|s| s.phase.as_deref()),
                Some("Failed" | "Succeeded")
            )
        {
            return Err(ProviderError::refused(
                ErrorCode::PodEnded,
                "Sandbox process ended during startup; inspect its retained logs",
            ));
        }
        condition = match state.and_then(|s| s.waiting.as_ref()?.reason.as_deref()) {
            Some("ErrImagePull" | "ImagePullBackOff") => "image pull pending",
            Some("CreateContainerConfigError") => "container configuration pending",
            _ if status
                .and_then(|s| s.conditions.as_ref())
                .is_some_and(|conditions| {
                    conditions
                        .iter()
                        .any(|c| c.type_ == "PodScheduled" && c.status == "False")
                }) =>
            {
                "waiting for scheduling"
            }
            _ => "waiting for the agent container",
        };
        Ok(state.is_some_and(|s| s.running.is_some()))
    })
    .await?;
    if started {
        Ok(name.into())
    } else {
        Err(
            format!("Sandbox startup timed out: {condition}; inspect the Pod before retrying")
                .into(),
        )
    }
}

async fn observe(
    pods: &Api<Pod>,
    name: &str,
    deadline: Instant,
    mut complete: impl FnMut(Option<&Pod>) -> Result<bool, ProviderError>,
) -> Result<bool, ProviderError> {
    let selector = format!("metadata.name={name}");
    let list = ListParams::default().fields(&selector);
    let watch = WatchParams::default().fields(&selector);
    let observe = async {
        let mut backoff = Duration::from_millis(100);
        loop {
            let snapshot = pods.list(&list).await.map_err(observation_error)?;
            let pod = snapshot
                .items
                .iter()
                .find(|p| p.metadata.name.as_deref() == Some(name));
            if complete(pod)? {
                return Ok(true);
            }
            let version = snapshot
                .metadata
                .resource_version
                .as_deref()
                .filter(|v| !v.is_empty())
                .ok_or("Pod list has no resource version")?;
            match pods.watch(&watch, version).await {
                Ok(stream) => {
                    let mut stream = std::pin::pin!(stream);
                    loop {
                        let event = match stream.try_next().await {
                            Ok(Some(event)) => event,
                            Ok(None) | Err(kube::Error::ReadEvents(_)) => break,
                            Err(kube::Error::Api(e)) if e.code == 410 => break,
                            Err(e) => return Err(observation_error(e)),
                        };
                        let pod = match event {
                            WatchEvent::Added(pod) | WatchEvent::Modified(pod) => Some(pod),
                            WatchEvent::Deleted(pod)
                                if pod.metadata.name.as_deref() == Some(name) =>
                            {
                                None
                            }
                            WatchEvent::Deleted(_) | WatchEvent::Bookmark(_) => continue,
                            WatchEvent::Error(e) if e.code == 410 => break,
                            WatchEvent::Error(e) => {
                                return Err(observation_error(kube::Error::Api(e)))
                            }
                        };
                        if pod
                            .as_ref()
                            .is_some_and(|p| p.metadata.name.as_deref() != Some(name))
                        {
                            continue;
                        }
                        if complete(pod.as_ref())? {
                            return Ok(true);
                        }
                    }
                }
                Err(kube::Error::Api(e)) if e.code == 410 => {}
                Err(e) => return Err(observation_error(e)),
            }
            // A closed stream or expired version needs a fresh snapshot. Back
            // off only on reconnect, never on the normal startup path.
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(2));
        }
    };
    timeout_at(deadline, observe).await.unwrap_or(Ok(false))
}

fn observation_error(error: kube::Error) -> ProviderError {
    format!("observe Sandbox Pod: {}", api_failure(&error)).into()
}

#[cfg(test)]
#[path = "sandbox_start_tests.rs"]
mod tests;
