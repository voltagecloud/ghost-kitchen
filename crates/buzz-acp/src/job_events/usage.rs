//! A bound harness can opt into provider deltas. Tool sockets cannot supply them.
use super::{job_env, Body, JobEventsHandle, Producer};
use anyhow::{Context, Result};
use buzz_sdk::job_events::{JobRole, TurnUsage};
use std::{ffi::OsString, sync::Arc};
use uuid::Uuid;

pub(crate) struct UsageSink {
    producer: Arc<Producer>,
    role: JobRole,
}

impl JobEventsHandle {
    pub(crate) fn usage_sink(&self, role: Option<OsString>) -> Result<Option<UsageSink>> {
        let Some(role) = role else { return Ok(None) };
        let role = role.into_string().ok().context(job_env::USAGE_ROLE)?;
        let role = serde_json::from_value(serde_json::Value::String(role))
            .ok()
            .context("invalid job usage role")?;
        Ok(Some(UsageSink {
            producer: self.producer.clone(),
            role,
        }))
    }
}

// Convert the provider's decimal USD once at the wire boundary. Keep an absent
// or invalid charge distinct from an explicitly reported zero.
fn micros(usd: f64) -> Option<u64> {
    let rounded = (usd * 1_000_000.0).round();
    (usd >= 0.0 && rounded <= TurnUsage::MAX_COST_MICROUSD as f64).then_some(rounded as u64)
}

impl UsageSink {
    pub(crate) async fn record(&self, turn_id: &str, usage: &crate::usage::TurnUsage) {
        if !usage.delta_reliable {
            return;
        }
        let initial = turn_id.strip_suffix(":initial");
        let Ok(turn_id) = Uuid::parse_str(initial.unwrap_or(turn_id)) else {
            return;
        };
        // A missing price is unknown. A supplied, invalid price invalidates
        // the whole turn, even when its token counts would otherwise pass.
        let cost_microusd = match usage.turn_cost_usd {
            Some(usd) => {
                let Some(cost) = micros(usd) else { return };
                Some(cost)
            }
            None => None,
        };
        let delta = TurnUsage {
            turn_id,
            initial: initial.is_some(),
            role: self.role,
            input_tokens: usage.turn_input_tokens,
            output_tokens: usage.turn_output_tokens,
            total_tokens: usage.turn_total_tokens,
            cache_read_tokens: usage.turn_cache_read_tokens,
            cache_write_tokens: usage.turn_cache_write_tokens,
            cost_microusd,
        };
        if !delta.is_valid() {
            return;
        }
        // The owner metric still publishes. Fail the harness at drain if a
        // measured turn never reached the durable outbox.
        if self
            .producer
            .enqueue(vec![Body::TurnUsage(delta)])
            .await
            .is_err()
        {
            self.producer.usage_failure.get_or_init(|| ());
            tracing::error!("could not journal job turn usage");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reported_cost_is_rounded_once_and_checked_before_conversion() {
        assert_eq!(micros(0.0), Some(0));
        assert_eq!(micros(0.0012346), Some(1235));
        assert_eq!(micros(1_000_000.0), Some(1_000_000_000_000));
        for invalid in [1_000_000.000_001, -0.1, f64::NAN, f64::INFINITY, f64::MAX] {
            assert_eq!(micros(invalid), None);
        }
    }
}
