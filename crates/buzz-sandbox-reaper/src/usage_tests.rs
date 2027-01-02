use super::*;
use buzz_session_control::work_accounts::{Pool, Status};
use futures_util::future::BoxFuture;

fn owner() -> PublicKey {
    nostr::Keys::parse(&"33".repeat(32)).unwrap().public_key()
}

fn target(account: &str) -> Target {
    Target {
        account: account.into(),
        provider: "codex".into(),
    }
}

/// Answers `wa_ok` at once, `wa_other` about another account, and never
/// answers anything else.
struct Mixed;

impl Source for Mixed {
    fn report<'a>(
        &'a self,
        _owner: PublicKey,
        target: &'a Target,
    ) -> BoxFuture<'a, Option<Report>> {
        Box::pin(async move {
            match target.account.as_str() {
                "wa_ok" => Some(Report {
                    account: target.account.clone(),
                    provider: target.provider.clone(),
                    status: Reported::Available,
                    resets_at: None,
                }),
                "wa_other" => Some(Report {
                    account: "wa_ok".into(),
                    provider: target.provider.clone(),
                    status: Reported::Exhausted {
                        limit: crate::marks::LimitKind::UsageLimit,
                    },
                    resets_at: None,
                }),
                _ => std::future::pending().await,
            }
        })
    }
}

/// Every report is bounded by the timeout; a late or foreign answer is
/// unknown, and the answered one is kept.
#[tokio::test(start_paused = true)]
async fn late_and_foreign_reports_are_unknown() {
    let targets = [target("wa_ok"), target("wa_other"), target("wa_slow")];
    let started = tokio::time::Instant::now();
    let reports = probe(&Mixed, owner(), &targets, REPORT_TIMEOUT).await;
    assert_eq!(started.elapsed(), REPORT_TIMEOUT);
    let statuses: Vec<_> = reports
        .iter()
        .map(|r| (r.account.as_str(), r.status.clone()))
        .collect();
    assert_eq!(
        statuses,
        [
            ("wa_ok", Reported::Available),
            ("wa_other", Reported::Unknown),
            ("wa_slow", Reported::Unknown),
        ]
    );
}

/// Only ready accounts are asked about, and a target carries no token.
#[test]
fn targets_are_the_ready_accounts() {
    let account = |id: &str, status| crate::work_accounts::Stored {
        id: id.into(),
        provider: "gemini".into(),
        alias: id.into(),
        org: None,
        status,
        created_at: 1,
        gemini_login: None,
        grok_login: None,
        codex_worker: None,
        codex_grant: None,
        token: None,
        token_expires_at: None,
        max_data_tier: None,
    };
    let store = Store {
        accounts: vec![
            account("wa_ready", Status::Ready),
            account("wa_hold", Status::OnHold),
            account("wa_gone", Status::Revoked),
        ],
        pool: Pool::default(),
        model_policy: None,
        revision: "1".into(),
    };
    assert_eq!(
        targets(&store),
        [Target {
            account: "wa_ready".into(),
            provider: "gemini".into(),
        }]
    );
}
