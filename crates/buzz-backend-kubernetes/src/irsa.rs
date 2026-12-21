//! Render the EKS role projection before admission. The webhook otherwise
//! mutates both containers after the manager has fingerprinted the session.
use k8s_openapi::api::core::v1::{
    EnvVar, Pod, ProjectedVolumeSource, ServiceAccountTokenProjection, Volume, VolumeMount,
    VolumeProjection,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const VOLUME: &str = "aws-iam-token";
const MOUNT: &str = "/var/run/secrets/eks.amazonaws.com/serviceaccount";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    region: String,
    roles: BTreeMap<String, String>,
}

impl Config {
    /// A Sandbox intent depends only on the projection it will use.
    pub(crate) fn retain_role(&mut self, namespace: &str, account: &str) {
        let selected = format!("{namespace}/{account}");
        self.roles.retain(|key, _| key == &selected);
    }

    pub(crate) fn project(&self, pod: &mut Pod, namespace: &str) -> Result<(), String> {
        let spec = pod.spec.as_mut().ok_or("agent Pod has no spec")?;
        let account = spec
            .service_account_name
            .as_deref()
            .ok_or("EKS requires a service account")?;
        let role = self
            .roles
            .get(&format!("{namespace}/{account}"))
            .filter(|r| !r.is_empty() && !self.region.is_empty())
            .ok_or("missing EKS role or region for Sandbox service account")?;

        // No ambient credentials in the tools sidecar. The agent already has
        // the exact projection verified again before binding its Secret.
        pod.metadata.annotations.get_or_insert_default().insert(
            "eks.amazonaws.com/skip-containers".into(),
            if spec
                .init_containers
                .iter()
                .flatten()
                .any(|c| c.name == "brain-reader")
            {
                "agent,tools,brain-reader".into()
            } else {
                "agent,tools".into()
            },
        );
        spec.volumes.get_or_insert_default().push(Volume {
            name: VOLUME.into(),
            projected: Some(ProjectedVolumeSource {
                default_mode: Some(0o644),
                sources: Some(vec![VolumeProjection {
                    service_account_token: Some(ServiceAccountTokenProjection {
                        audience: Some("sts.amazonaws.com".into()),
                        expiration_seconds: Some(3600),
                        path: "token".into(),
                    }),
                    ..Default::default()
                }]),
            }),
            ..Default::default()
        });
        let agent = spec
            .containers
            .first_mut()
            .filter(|c| c.name == "agent")
            .ok_or("agent container missing")?;
        agent
            .volume_mounts
            .get_or_insert_default()
            .push(VolumeMount {
                name: VOLUME.into(),
                mount_path: MOUNT.into(),
                read_only: Some(true),
                ..Default::default()
            });
        for (name, value) in [
            ("AWS_STS_REGIONAL_ENDPOINTS", "regional"),
            ("AWS_DEFAULT_REGION", &self.region),
            ("AWS_REGION", &self.region),
            ("AWS_ROLE_ARN", role),
            ("AWS_WEB_IDENTITY_TOKEN_FILE", &format!("{MOUNT}/token")),
        ] {
            agent.env.get_or_insert_default().push(EnvVar {
                name: name.into(),
                value: Some(value.into()),
                ..Default::default()
            });
        }
        Ok(())
    }
}
