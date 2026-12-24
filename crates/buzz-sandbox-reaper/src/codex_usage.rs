//! Codex `wham/usage` availability source backed by [`WorkAccountCodexBroker`].
//!
//! Queries `GET https://chatgpt.com/backend-api/wham/usage` with a fresh
//! access token from the per-account K8s-Secret-CAS broker and maps rate-limit
//! windows and credits to a fixed-shape [`crate::usage::Report`]. Never logs
//! tokens or upstream response bodies.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures_util::future::BoxFuture;
use futures_util::StreamExt;
use nostr::PublicKey;
use reqwest::{redirect::Policy, Client, StatusCode};
use serde::Deserialize;
use serde_json::{from_slice, Value};
use zeroize::Zeroizing;

use crate::codex_broker_k8s::WorkAccountCodexBroker;
use crate::codex_login::Error as BrokerError;
use crate::marks::LimitKind;
use crate::routing::Provider;
use crate::usage::{Report, Reported, Source, Target};

const USAGE_ENDPOINT: &str = "https://chatgpt.com/backend-api/wham/usage";
const MAX_USAGE_BYTES: usize = 65_536;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// Availability cache source for broker-backed Codex work accounts.
pub(crate) struct CodexUsageSource {
    broker: Arc<WorkAccountCodexBroker>,
    owners: BTreeMap<PublicKey, String>,
    client: Client,
    endpoint: String,
}

#[derive(Deserialize)]
struct WhamUsage {
    #[serde(default)]
    rate_limit: Option<RateLimit>,
    #[serde(default)]
    credits: Option<Credits>,
}

#[derive(Deserialize)]
struct RateLimit {
    #[serde(default)]
    allowed: Option<bool>,
    #[serde(default)]
    limit_reached: Option<bool>,
    #[serde(default)]
    primary_window: Option<Window>,
    #[serde(default)]
    secondary_window: Option<Window>,
}

#[derive(Deserialize)]
struct Window {
    #[serde(default)]
    used_percent: Option<f64>,
    #[serde(default)]
    reset_at: Option<u64>,
    #[serde(default)]
    reset_after_seconds: Option<u64>,
}

impl Window {
    fn exhausted(&self) -> bool {
        self.used_percent
            .is_some_and(|pct| pct.is_finite() && pct >= 100.0)
    }

    fn reset_time(&self, now: u64) -> Option<u64> {
        if let Some(at) = self.reset_at.filter(|&at| at > now) {
            return Some(at);
        }
        self.reset_after_seconds
            .filter(|&delta| delta > 0)
            .and_then(|delta| now.checked_add(delta))
    }
}

#[derive(Deserialize)]
struct Credits {
    #[serde(default)]
    has_credits: Option<bool>,
    #[serde(default)]
    unlimited: Option<bool>,
    #[serde(default)]
    balance: Option<Value>,
}

impl Credits {
    fn positive_balance(&self) -> Option<bool> {
        match &self.balance {
            Some(Value::Number(n)) => n.as_f64().filter(|v| v.is_finite()).map(|v| v > 0.0),
            Some(Value::String(s)) => s
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .map(|v| v > 0.0),
            _ => None,
        }
    }

    fn available(&self) -> bool {
        self.unlimited == Some(true)
            || (self.has_credits == Some(true) && self.positive_balance() != Some(false))
            || self.positive_balance() == Some(true)
    }

    fn explicitly_empty(&self) -> bool {
        self.unlimited == Some(false)
            && (self.has_credits == Some(false) || self.positive_balance() == Some(false))
    }
}

/// Map a parsed `wham/usage` payload to a fixed-shape status + reset time.
/// Returns `None` when the payload carries neither rate-limit nor credit state.
fn classify(usage: &WhamUsage, now: u64) -> Option<(Reported, Option<u64>)> {
    if let Some(limit) = &usage.rate_limit {
        let primary_hit = limit.primary_window.as_ref().is_some_and(Window::exhausted);
        let secondary_hit = limit
            .secondary_window
            .as_ref()
            .is_some_and(Window::exhausted);
        let exhausted_reset = if secondary_hit {
            limit
                .secondary_window
                .as_ref()
                .and_then(|w| w.reset_time(now))
        } else if primary_hit {
            limit
                .primary_window
                .as_ref()
                .and_then(|w| w.reset_time(now))
        } else {
            [&limit.secondary_window, &limit.primary_window]
                .into_iter()
                .flatten()
                .filter_map(|w| w.reset_time(now))
                .max()
        };

        if limit.allowed == Some(false) || limit.limit_reached == Some(true) {
            if !primary_hit
                && !secondary_hit
                && usage
                    .credits
                    .as_ref()
                    .is_some_and(Credits::explicitly_empty)
            {
                return Some((
                    Reported::Exhausted {
                        limit: LimitKind::OutOfCredits,
                    },
                    exhausted_reset,
                ));
            }
            return Some((
                Reported::Exhausted {
                    limit: LimitKind::UsageLimit,
                },
                exhausted_reset,
            ));
        }

        if primary_hit || secondary_hit {
            if usage.credits.as_ref().is_some_and(Credits::available) {
                return Some((Reported::Available, None));
            }
            return Some((
                Reported::Exhausted {
                    limit: LimitKind::UsageLimit,
                },
                exhausted_reset,
            ));
        }

        if limit.allowed == Some(true)
            || limit.limit_reached == Some(false)
            || limit.primary_window.is_some()
            || limit.secondary_window.is_some()
        {
            return Some((Reported::Available, None));
        }
    }

    if let Some(credits) = &usage.credits {
        if credits.available() {
            return Some((Reported::Available, None));
        }
        if credits.explicitly_empty() {
            return Some((
                Reported::Exhausted {
                    limit: LimitKind::OutOfCredits,
                },
                None,
            ));
        }
    }

    None
}

impl CodexUsageSource {
    /// Build a production usage source targeting `https://chatgpt.com/backend-api/wham/usage`.
    pub(crate) fn new(
        broker: Arc<WorkAccountCodexBroker>,
        owners: impl IntoIterator<Item = (PublicKey, String)>,
    ) -> Result<Self, reqwest::Error> {
        Self::with_endpoint(broker, owners, USAGE_ENDPOINT)
    }

    fn with_endpoint(
        broker: Arc<WorkAccountCodexBroker>,
        owners: impl IntoIterator<Item = (PublicKey, String)>,
        endpoint: &str,
    ) -> Result<Self, reqwest::Error> {
        let client = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(Policy::none())
            .build()?;
        Ok(Self {
            broker,
            owners: owners.into_iter().collect(),
            client,
            endpoint: endpoint.to_owned(),
        })
    }

    async fn query(&self, owner: PublicKey, target: &Target) -> Option<Report> {
        if Provider::parse(&target.provider) != Some(Provider::Codex) {
            return None;
        }
        let namespace = self.owners.get(&owner)?;
        let now_i64 = Utc::now().timestamp();
        let now = u64::try_from(now_i64).unwrap_or(0);
        let (access_token, account_id) = match self
            .broker
            .valid_access_token(namespace, &target.account, now_i64)
            .await
        {
            Ok(pair) => pair,
            Err(BrokerError::Interrupted | BrokerError::Rejected) => {
                return Some(Report {
                    account: target.account.clone(),
                    provider: target.provider.clone(),
                    status: Reported::NeedsSignIn,
                    resets_at: None,
                });
            }
            Err(_) => return None,
        };
        let response = self
            .client
            .get(&self.endpoint)
            .bearer_auth(access_token.as_str())
            .header("chatgpt-account-id", &account_id)
            .header("Accept", "application/json")
            .send()
            .await
            .ok()?;
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED {
            return Some(Report {
                account: target.account.clone(),
                provider: target.provider.clone(),
                status: Reported::NeedsSignIn,
                resets_at: None,
            });
        }
        if !status.is_success() {
            return None;
        }
        let mut body = Zeroizing::new(Vec::new());
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.ok()?;
            if body.len().saturating_add(chunk.len()) > MAX_USAGE_BYTES {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        let usage: WhamUsage = from_slice(&body).ok()?;
        let (reported, resets_at) = classify(&usage, now)?;
        Some(Report {
            account: target.account.clone(),
            provider: target.provider.clone(),
            status: reported,
            resets_at,
        })
    }
}

impl Source for CodexUsageSource {
    fn report<'a>(&'a self, owner: PublicKey, target: &'a Target) -> BoxFuture<'a, Option<Report>> {
        Box::pin(self.query(owner, target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::HeaderMap;
    use axum::routing::get;
    use axum::{Json, Router};
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use buzz_backend_kubernetes::sandbox_fake;
    use nostr::Keys;
    use serde_json::json;
    use std::sync::Mutex;
    use tokio::net::TcpListener;

    use crate::codex_login::{OAuth, Tokens};

    const NS: &str = "buzz-agent-staging-alice";
    const CA: &str = "-----BEGIN CERTIFICATE-----\nfixture\n-----END CERTIFICATE-----\n";
    const BROKER_URL: &str =
        "https://codex-refresh.buzz-sandbox-manager.svc.cluster.local:8443/oauth/token";

    fn owner() -> PublicKey {
        Keys::parse(&"55".repeat(32)).unwrap().public_key()
    }

    fn jwt(claims: Value) -> String {
        format!(
            "e30.{}.signature",
            URL_SAFE_NO_PAD.encode(claims.to_string())
        )
    }

    fn fresh_tokens(account: &str) -> Tokens {
        let exp = Utc::now().timestamp() + 3600;
        Tokens {
            id_token: jwt(json!({"https://api.openai.com/auth": {"chatgpt_account_id": account}})),
            access_token: jwt(json!({"exp": exp})),
            refresh_token: "rt-fixture".into(),
            account_id: account.into(),
        }
    }

    #[derive(Clone)]
    struct StubResponse {
        status: StatusCode,
        body: Value,
    }

    type SeenHeaders = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;

    #[derive(Clone)]
    struct WhamState {
        resp: Arc<Mutex<StubResponse>>,
        seen: SeenHeaders,
    }

    async fn start_wham(initial: StubResponse) -> (String, Arc<Mutex<StubResponse>>, SeenHeaders) {
        let current = Arc::new(Mutex::new(initial));
        let seen: SeenHeaders = Arc::new(Mutex::new(Vec::new()));
        let state = WhamState {
            resp: Arc::clone(&current),
            seen: Arc::clone(&seen),
        };
        let app = Router::new()
            .route(
                "/backend-api/wham/usage",
                get(
                    |State(state): State<WhamState>, headers: HeaderMap| async move {
                        state.seen.lock().unwrap().push((
                            headers
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned),
                            headers
                                .get("chatgpt-account-id")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned),
                        ));
                        let r = state.resp.lock().unwrap().clone();
                        (r.status, Json(r.body))
                    },
                ),
            )
            .with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (
            format!("http://{addr}/backend-api/wham/usage"),
            current,
            seen,
        )
    }

    #[tokio::test]
    async fn wham_usage_maps_available_exhausted_and_needs_signin() {
        let (endpoint, stub, seen) = start_wham(StubResponse {
            status: StatusCode::OK,
            body: json!({
                "rate_limit": {
                    "allowed": true,
                    "limit_reached": false,
                    "primary_window": {"used_percent": 35, "reset_at": 2_000_000_000u64}
                },
                "credits": {"has_credits": false, "unlimited": false, "balance": "0"}
            }),
        })
        .await;
        let state = sandbox_fake::Shared::default();
        let client = sandbox_fake::client(&state);
        let broker = Arc::new(
            WorkAccountCodexBroker::new(
                client,
                OAuth::local("http://127.0.0.1:1/oauth/token").unwrap(),
                [NS.to_owned()],
                BROKER_URL.to_owned(),
                CA.to_owned(),
            )
            .unwrap(),
        );
        let id = format!("wa_{}", "e".repeat(26));
        let tok = fresh_tokens("acct-wham");
        let expected_auth = format!("Bearer {}", tok.access_token);
        broker.enroll(NS, &id, tok).await.unwrap();

        let source =
            CodexUsageSource::with_endpoint(broker, [(owner(), NS.to_owned())], &endpoint).unwrap();
        let target = Target {
            account: id.clone(),
            provider: Provider::Codex.as_str().into(),
        };

        // 1. Available (even when Plus plan has credits.has_credits=false).
        let report = source.report(owner(), &target).await.unwrap();
        assert_eq!(report.status, Reported::Available);
        assert_eq!(report.resets_at, None);
        assert_eq!(
            seen.lock().unwrap().last().cloned(),
            Some((Some(expected_auth), Some("acct-wham".into())))
        );

        // 2. Non-codex target is skipped cleanly.
        let claude_target = Target {
            account: id.clone(),
            provider: "claude".into(),
        };
        assert!(source.report(owner(), &claude_target).await.is_none());

        // 3. Exhausted rate limit reports usage_limit + reset_at.
        let reset = Utc::now().timestamp() as u64 + 7200;
        *stub.lock().unwrap() = StubResponse {
            status: StatusCode::OK,
            body: json!({
                "rate_limit": {
                    "allowed": false,
                    "limit_reached": true,
                    "primary_window": {"used_percent": 100, "reset_at": reset}
                }
            }),
        };
        let report = source.report(owner(), &target).await.unwrap();
        assert_eq!(
            report.status,
            Reported::Exhausted {
                limit: LimitKind::UsageLimit
            }
        );
        assert_eq!(report.resets_at, Some(reset));

        // 4. Exhausted credits when rate limit windows are not at 100%.
        *stub.lock().unwrap() = StubResponse {
            status: StatusCode::OK,
            body: json!({
                "rate_limit": {
                    "allowed": false,
                    "limit_reached": true,
                    "primary_window": {"used_percent": 20}
                },
                "credits": {"has_credits": false, "unlimited": false, "balance": "0"}
            }),
        };
        let report = source.report(owner(), &target).await.unwrap();
        assert_eq!(
            report.status,
            Reported::Exhausted {
                limit: LimitKind::OutOfCredits
            }
        );

        // 5. HTTP 401 -> NeedsSignIn.
        *stub.lock().unwrap() = StubResponse {
            status: StatusCode::UNAUTHORIZED,
            body: json!({"detail": "token revoked"}),
        };
        let report = source.report(owner(), &target).await.unwrap();
        assert_eq!(report.status, Reported::NeedsSignIn);

        // 6. HTTP 500 -> None (Unknown, fail open).
        *stub.lock().unwrap() = StubResponse {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            body: json!({"error": "transient"}),
        };
        assert!(source.report(owner(), &target).await.is_none());
    }
}
