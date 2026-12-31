//! Classify by the authenticated handler, not the HTTP verb (all three use POST).
use super::{api_error, AppState, Json, StatusCode, TenantContext, Value};
use buzz_auth::{LimitType, RateLimitConfig};

#[derive(Clone, Copy)]
pub(crate) enum HttpQuota {
    Shared,
    Read,
    Write,
}

impl HttpQuota {
    fn budget(self, limits: &RateLimitConfig) -> (LimitType, u64, &'static str) {
        let dedicated = match self {
            Self::Read => limits
                .api_reads_per_min
                .map(|n| (LimitType::ApiReads, n, "api_reads")),
            Self::Write => limits
                .api_writes_per_min
                .map(|n| (LimitType::ApiWrites, n, "api_writes")),
            Self::Shared => None,
        };
        dedicated.unwrap_or((
            LimitType::ApiCalls,
            limits.human_api_calls_per_min,
            "api_calls",
        ))
    }
}

pub(crate) async fn enforce_http_admission(
    state: &AppState,
    tenant: &TenantContext,
    pubkey: &nostr::PublicKey,
    quota: HttpQuota,
) -> Result<(), (StatusCode, Json<Value>)> {
    let (kind, limit, bucket) = quota.budget(&state.auth.config().rate_limits);
    match crate::admission::check_principal(
        state.admission_rate_limiter.as_ref(),
        tenant,
        pubkey,
        kind,
        60,
        limit,
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(crate::admission::AdmissionError::Exceeded { reset_in_secs }) => {
            metrics::counter!("buzz_admission_rejections_total", "transport" => "http", "reason" => "quota", "bucket" => bucket).increment(1);
            let reason = buzz_core::RelayRefusal::quota_exceeded(reset_in_secs.max(1)).to_wire();
            Err(api_error(StatusCode::TOO_MANY_REQUESTS, &reason))
        }
        Err(crate::admission::AdmissionError::Unavailable) => {
            metrics::counter!("buzz_admission_rejections_total", "transport" => "http", "reason" => "unavailable", "bucket" => bucket).increment(1);
            let reason = buzz_core::RelayRefusal::shared_admission_unavailable().to_wire();
            Err(api_error(StatusCode::SERVICE_UNAVAILABLE, &reason))
        }
    }
}
