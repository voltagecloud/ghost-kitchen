//! Keep one page of retained sessions in memory. Only work that needs a
//! Pod lookup or an action survives until the snapshot is complete.

use super::*;
use kube::core::ListMeta;
use serde::Deserialize;

pub(super) const PAGE_SIZE: u32 = 128;
// Keep a byte ceiling even if the server ignores the requested page size.
const MAX_PAGE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Deserialize)]
struct Page {
    metadata: ListMeta,
    items: Vec<Sandbox>,
}

// The lifecycle classifier needs metadata and operatingMode. Skip the Pod
// template and status while decoding, before they become JSON trees.
#[derive(Deserialize)]
struct Sandbox {
    metadata: ObjectMeta,
    spec: Option<Spec>,
}

#[derive(Deserialize)]
struct Spec {
    #[serde(rename = "operatingMode")]
    operating_mode: Option<String>,
}

impl Sandbox {
    fn into_object(mut self) -> DynamicObject {
        self.metadata.managed_fields = None;
        DynamicObject {
            types: None,
            metadata: self.metadata,
            data: json!({"spec": {"operatingMode": self.spec.and_then(|s| s.operating_mode)}}),
        }
    }
}

impl<S: CheckpointStore> Reconciler<S> {
    async fn page(
        &self,
        namespace: &str,
        params: &ListParams,
    ) -> Result<(Page, DateTime<Utc>), String> {
        let url = format!("/apis/agents.x-k8s.io/v1beta1/namespaces/{namespace}/sandboxes");
        let request = kube::core::Request::new(url)
            .list(params)
            .map_err(|e| format!("build Sandbox list: {e}"))?;
        let (parts, body) = request.into_parts();
        let response = self
            .client
            .send(http::Request::from_parts(parts, body.into()))
            .await
            .map_err(|e| format!("list Sandboxes in {namespace}: {e}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "list Sandboxes in {namespace}: HTTP {}",
                response.status()
            ));
        }
        let now = response
            .headers()
            .get(http::header::DATE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| DateTime::parse_from_rfc2822(v).ok())
            .ok_or("apiserver response carried no usable Date; skipping pass")?
            .with_timezone(&Utc);
        let body = http_body_util::Limited::new(response.into_body(), MAX_PAGE_BYTES);
        let bytes = http_body_util::BodyExt::collect(body)
            .await
            .map_err(|e| format!("read Sandbox list: {e}"))?
            .to_bytes();
        let page =
            serde_json::from_slice(&bytes).map_err(|e| format!("decode Sandbox list: {e}"))?;
        Ok((page, now))
    }

    /// A failed continuation discards the entire snapshot before any writes
    /// or timer pruning. Use the first page's apiserver clock for every age.
    pub(super) async fn list_sandboxes(
        &self,
        namespace: &str,
        config: &Namespace,
        summary: &mut Summary,
    ) -> Result<(Vec<DynamicObject>, DateTime<Utc>), String> {
        let mut params = ListParams::default().labels(&selector()).limit(PAGE_SIZE);
        let (mut page, now) = self.page(namespace, &params).await?;
        let version = page.metadata.resource_version.clone();
        let mut pending = Vec::new();
        loop {
            for item in page.items {
                let sandbox = item.into_object();
                if sandbox.metadata.name.is_none() {
                    continue;
                }
                // Only the retained Ended state is independent of Pod evidence
                // and has no action. Still use the shared owner and expiry checks.
                let observation = Observation::from_objects(&sandbox, None, now, None);
                if matches!(
                    classify(&observation, &config.owner_pubkey),
                    State::Ended { expired: false }
                ) {
                    summary.retained(&sandbox);
                } else {
                    pending.push(sandbox);
                }
            }
            let Some(token) = page.metadata.continue_.filter(|t| !t.is_empty()) else {
                return Ok((pending, now));
            };
            if params.continue_token.as_ref() == Some(&token) {
                return Err(format!("repeated Sandbox continuation in {namespace}"));
            }
            params.continue_token = Some(token);
            page = self.page(namespace, &params).await?.0;
            if version.is_none() || page.metadata.resource_version != version {
                return Err(format!("inconsistent Sandbox list snapshot in {namespace}"));
            }
        }
    }
}
