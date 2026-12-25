//! Hosted gateway custody and owner binding.

use nostr::{Keys, PublicKey, SecretKey};

use super::{environment::GATEWAY_KEY, *};

pub(super) const OWNER_ANNOTATION: &str = "buzz.voltage.cloud/owner-pubkey";
pub(super) const STATE_ANNOTATION: &str = "buzz.voltage.cloud/paseo-state";
pub(super) const RESERVED: &str = "reserved";
pub(super) const ACTIVE: &str = "active";
pub(super) const DEVELOPER_LABEL: &str = "voltage.cloud/developer";

pub(super) struct Identity {
    pub(super) active: Option<Secret>,
    pub(super) gateway: Option<SecretKey>,
    pub(super) reservation: Option<Secret>,
}

impl Identity {
    pub(super) fn pairing(&self, endpoint: &str) -> Result<Option<Value>, Failed> {
        self.active
            .as_ref()
            .map(|secret| pairing(&read_env(secret)?, endpoint))
            .transpose()
    }
}

pub(super) fn parse_gateway(value: &str) -> Result<SecretKey, Failed> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Failed(RefusalCode::InvalidGatewayKey));
    }
    SecretKey::from_hex(value).map_err(|_| Failed(RefusalCode::InvalidGatewayKey))
}

fn gateway(secret: &Secret) -> Result<SecretKey, Failed> {
    let value = secret
        .data
        .as_ref()
        .and_then(|data| data.get(GATEWAY_KEY))
        .and_then(|key| std::str::from_utf8(&key.0).ok())
        .ok_or(Failed(RefusalCode::InvalidGatewayKey))?;
    parse_gateway(value)
}

impl DaemonSecrets {
    /// Check custody before enrollment can stage credentials.
    pub async fn enrollment_gateway(
        &self,
        developer: &Developer,
    ) -> Result<Option<PublicKey>, Failed> {
        let api: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let identity = self.identity(&api, developer).await?;
        identity.pairing(&self.relay_endpoint)?;
        Ok(identity.gateway.map(|key| Keys::new(key).public_key()))
    }

    /// Reserve one gateway for this configured owner and return its public key.
    /// Independent operators converge on the Kubernetes create/CAS winner.
    pub async fn reserve_gateway(
        &self,
        developer: &Developer,
        verified_legacy_gateway: Option<PublicKey>,
    ) -> Result<PublicKey, Failed> {
        let _serialized = self.lock.lock().await;
        let api: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let name = Self::name(&developer.id);
        for _ in 0..WRITE_ATTEMPTS {
            let identity = self
                .read_identity(&api, developer, verified_legacy_gateway)
                .await?;
            identity.pairing(&self.relay_endpoint)?;
            let keys = identity.gateway.map(Keys::new);
            if let Some(expected) = verified_legacy_gateway {
                if keys.as_ref().map(Keys::public_key) != Some(expected) {
                    return Err(Failed(RefusalCode::LegacyGatewayKeyMismatch));
                }
            }
            let keys = keys.unwrap_or_else(Keys::generate);
            if identity.reservation.is_some()
                || identity.active.as_ref().is_some_and(|secret| {
                    secret
                        .metadata
                        .annotations
                        .as_ref()
                        .is_some_and(|annotations| annotations.contains_key(OWNER_ANNOTATION))
                })
            {
                return Ok(keys.public_key());
            }
            // Legacy adoption changes metadata only. Old managers and daemon
            // pods can continue reading the unchanged runtime fields.
            if let Some(prior) = identity.active.as_ref() {
                if self
                    .save(&api, Some(prior), prior.clone(), &name, developer)
                    .await?
                {
                    return Ok(keys.public_key());
                }
                continue;
            }
            let secret = Secret {
                metadata: kube::core::ObjectMeta {
                    annotations: Some(BTreeMap::from([(STATE_ANNOTATION.into(), RESERVED.into())])),
                    ..Default::default()
                },
                string_data: Some(BTreeMap::from([(
                    GATEWAY_KEY.into(),
                    keys.secret_key().to_secret_hex(),
                )])),
                ..Default::default()
            };
            if self.save(&api, None, secret, &name, developer).await? {
                return Ok(keys.public_key());
            }
        }
        Err(Failed(RefusalCode::Conflict))
    }

    pub(super) async fn identity(
        &self,
        api: &Api<Secret>,
        developer: &Developer,
    ) -> Result<Identity, Failed> {
        self.read_identity(api, developer, None).await
    }

    async fn read_identity(
        &self,
        api: &Api<Secret>,
        developer: &Developer,
        verified_legacy_gateway: Option<PublicKey>,
    ) -> Result<Identity, Failed> {
        let name = Self::name(&developer.id);
        let stored = api
            .get_opt(&name)
            .await
            .map_err(|e| Failed(error_label(&e)))?;
        let Some(secret) = stored else {
            return Ok(Identity {
                active: None,
                reservation: None,
                gateway: None,
            });
        };
        let owner = self.saved_owner(&secret, &name, developer)?;
        let key = gateway(&secret)?;
        let state = secret
            .metadata
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.get(STATE_ANNOTATION))
            .map(String::as_str);
        let reserved = match state {
            Some(RESERVED) => {
                // This is a complete reservation, not a partial runtime Secret.
                // Terraform requires all pairing keys before a daemon starts.
                if secret.data.as_ref().is_none_or(|data| data.len() != 1)
                    || secret.immutable == Some(true)
                {
                    return Err(Failed(RefusalCode::InvalidGatewayReservation));
                }
                true
            }
            None | Some(ACTIVE) => false,
            Some(_) => return Err(Failed(RefusalCode::InvalidGatewayState)),
        };
        match owner {
            Some(owner) if owner == developer.owner.to_hex() => {}
            Some(_) => return Err(Failed(RefusalCode::GatewayBindingMismatch)),
            None if !reserved
                && verified_legacy_gateway == Some(Keys::new(key.clone()).public_key()) => {}
            None => return Err(Failed(RefusalCode::LegacyGatewayAdoptionRequired)),
        }
        let (active, reservation) = if reserved {
            (None, Some(secret))
        } else {
            (Some(secret), None)
        };
        Ok(Identity {
            active,
            reservation,
            gateway: Some(key),
        })
    }

    fn saved_owner<'a>(
        &self,
        secret: &'a Secret,
        name: &str,
        developer: &Developer,
    ) -> Result<Option<&'a str>, Failed> {
        let metadata = &secret.metadata;
        if metadata.name.as_deref() != Some(name)
            || metadata.namespace.as_deref() != Some(&self.namespace)
            || metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(DEVELOPER_LABEL))
                != Some(&developer.id)
        {
            return Err(Failed(RefusalCode::GatewayBindingMismatch));
        }
        Ok(metadata
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.get(OWNER_ANNOTATION))
            .map(String::as_str))
    }
}

#[cfg(test)]
#[path = "paseo_identity_tests.rs"]
mod tests;
