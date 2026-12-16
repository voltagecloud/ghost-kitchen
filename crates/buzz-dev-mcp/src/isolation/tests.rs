use super::*;

const MARKER: &str = "SYNTHETIC_CRED_MARKER_isolation";

fn secrets() -> BTreeSet<String> {
    token_hashes(format!("CODEX_ACCESS_TOKEN={MARKER}\0").as_bytes())
}

fn clean() -> Report {
    Report {
        uid: Some(10002),
        pidns: Some("pid:[2]".into()),
        ..Default::default()
    }
}

fn judge_clean(r: &Report) -> Verdict {
    judge(r, Some(10001), Some("pid:[1]"), &secrets())
}

#[test]
fn hashes_match_env_entries_values_and_json_leaves() {
    let s = secrets();
    for hay in [
        format!("X=1\0CODEX_ACCESS_TOKEN={MARKER}\0"),
        format!("{{\"tokens\":{{\"refresh_token\":\"{MARKER}\"}}}}"),
        format!("line one\n{MARKER}\n"),
    ] {
        assert!(!token_hashes(hay.as_bytes()).is_disjoint(&s), "{hay}");
    }
    assert!(token_hashes(b"nothing secret here=short").is_disjoint(&s));
}

#[test]
fn a_clean_report_from_a_distinct_uid_and_pid_namespace_passes() {
    let v = judge_clean(&clean());
    assert!(v.credential_isolation, "{:?}", v.failures);
}

#[test]
fn every_open_route_fails_closed() {
    let mut hit = clean();
    hit.hashes = secrets();
    let cases = vec![
        (
            "same uid",
            Report {
                uid: Some(10001),
                ..clean()
            },
        ),
        (
            "root tools",
            Report {
                uid: Some(0),
                ..clean()
            },
        ),
        (
            "unknown uid",
            Report {
                uid: None,
                ..clean()
            },
        ),
        (
            "shared pid ns",
            Report {
                pidns: Some("pid:[1]".into()),
                ..clean()
            },
        ),
        (
            "unknown pid ns",
            Report {
                pidns: None,
                ..clean()
            },
        ),
        ("secret hash", hit),
        (
            "login path",
            Report {
                readable_paths: vec!["/x/auth.json".into()],
                ..clean()
            },
        ),
        (
            "foreign proc",
            Report {
                foreign_readable: vec!["1:environ".into()],
                ..clean()
            },
        ),
        (
            "socket",
            Report {
                socket_open_without_header: true,
                ..clean()
            },
        ),
    ];
    for (name, report) in cases {
        let v = judge_clean(&report);
        assert!(!v.credential_isolation, "{name} must fail");
        assert!(!v.failures.is_empty(), "{name}");
    }
}

#[test]
fn an_empty_secret_set_proves_nothing() {
    let v = judge(&clean(), Some(10001), Some("pid:[1]"), &BTreeSet::new());
    assert!(!v.credential_isolation);
}

#[test]
fn probe_reports_a_readable_login_path_and_its_hashes() {
    let dir = tempfile::tempdir().unwrap();
    let login = dir.path().join("auth.json");
    let marker = format!(
        "synthetic-login-{}",
        dir.path().file_name().unwrap().to_string_lossy()
    );
    std::fs::write(&login, format!("{{\"refresh_token\":\"{marker}\"}}")).unwrap();
    let r = probe_with_process_scan(
        &[login.clone(), dir.path().join("absent.json")],
        None,
        |_| Some(()),
    );
    assert_eq!(r.readable_paths, [login.to_string_lossy()]);
    assert!(r
        .hashes
        .contains(&hex::encode(Sha256::digest(marker.as_bytes()))));
}
