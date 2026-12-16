#![cfg(unix)]

use std::{fs, os::unix::fs::PermissionsExt, process::Command};

use serde_json::{json, Value};

// Keep the fixture PATH isolated, including the system tools on NixOS.
const SYSTEM_PATH: &str = "/usr/bin:/bin:/run/current-system/sw/bin";

fn run(response: &Value, gh_exit: u8, args: &[&str]) -> std::process::Output {
    let fixture = tempfile::tempdir().expect("fixture directory");
    let gh = fixture.path().join("gh");
    fs::write(
        &gh,
        format!(
            r#"#!/bin/sh
set -eu
[ "${{BUZZ_PRIVATE_KEY+x}}${{BUZZ_AUTH_TAG+x}}${{NOSTR_PRIVATE_KEY+x}}${{BUZZ_ACP_PRIVATE_KEY+x}}" = '' ]
[ "$#" -eq 6 ]
[ "$1 $2 $3 $4 $5" = 'api graphql --hostname github.com -f' ]
case "$6" in
  query=*'repository(owner:"voltagecloud",name:"ghost-kitchen")'*'commits(last:1)'*'isRequired(pullRequestNumber:'*) ;;
  *) exit 32 ;;
esac
printf '%s\n' 'fixture stderr must stay private' >&2
cat <<'JSON'
{response}
JSON
exit {gh_exit}
"#,
        ),
    )
    .expect("write gh fixture");
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o700)).expect("fixture is executable");

    Command::new(env!("CARGO_BIN_EXE_buzz"))
        .env(
            "PATH",
            format!("{}:{SYSTEM_PATH}", fixture.path().display()),
        )
        .env("BUZZ_PRIVATE_KEY", "fixture")
        .env("BUZZ_AUTH_TAG", "fixture")
        .env("NOSTR_PRIVATE_KEY", "fixture")
        .env("BUZZ_ACP_PRIVATE_KEY", "fixture")
        .args(["pr-snapshot"])
        .args(args)
        .output()
        .expect("run buzz")
}

fn snapshot(response: &Value, gh_exit: u8, numbers: &[&str]) -> Value {
    snapshot_with_status(response, gh_exit, numbers, true)
}

fn snapshot_with_status(response: &Value, gh_exit: u8, numbers: &[&str], success: bool) -> Value {
    let mut args = vec!["--repo", "voltagecloud/ghost-kitchen"];
    args.extend_from_slice(numbers);
    let output = run(response, gh_exit, &args);
    assert_eq!(output.status.code(), Some(if success { 0 } else { 4 }));
    if success {
        assert!(output.stderr.is_empty());
    } else {
        assert!(!String::from_utf8_lossy(&output.stderr).contains("fixture stderr"));
    }
    assert!(output.stdout.len() <= 6400);
    serde_json::from_slice(&output.stdout).expect("snapshot JSON")
}

const HEAD: &str = "1111111111111111111111111111111111111111";
const NEXT_HEAD: &str = "2222222222222222222222222222222222222222";
const ROLLUP: &str = "/commits/nodes/0/commit/statusCheckRollup";

fn pr(sha: &str, state: &str, nodes: &[Value]) -> Value {
    json!({
        "headRefOid": sha, "state": "OPEN", "isDraft": false,
        "reviewDecision": "APPROVED",
        "commits": {"nodes": [{"commit": {"oid": sha, "statusCheckRollup": {
            "state": state,
            "contexts": {
                "totalCount": nodes.len(), "pageInfo": {"hasNextPage": false},
                "checkRunCountsByState": [{"state": state, "count": nodes.len()}],
                "statusContextCountsByState": [],
                "nodes": nodes
            }
        }}}]}
    })
}

#[test]
fn unchanged_comparison_is_stable_and_a_head_change_invalidates_it() {
    let context = json!({"status":"COMPLETED","conclusion":"SUCCESS","isRequired":true});
    let mut result = json!({"data":{"repository":{
        "p1":pr(HEAD,"SUCCESS",std::slice::from_ref(&context)),
        "p2":pr(HEAD,"SUCCESS",std::slice::from_ref(&context))
    }}});
    let first = snapshot(&result, 0, &["1", "2"]);
    assert_eq!(first, snapshot(&result, 0, &["2", "1", "2"]));
    result["data"]["repository"]["p1"] = pr(NEXT_HEAD, "SUCCESS", &[context]);
    let next = snapshot(&result, 0, &["1", "2"]);
    assert_eq!(next["prs"][0]["head_sha"], NEXT_HEAD);
    assert_ne!(first["comparison_key"], next["comparison_key"]);
}

#[test]
fn signal_distinguishes_unchanged_changed_unavailable_and_recovery() {
    let read = |response, previous: Option<&str>| {
        let mut args = vec!["--repo", "voltagecloud/ghost-kitchen", "--signal", "1"];
        if let Some(key) = previous {
            args.extend(["--previous", key]);
        }
        let output = run(response, 0, &args);
        assert!(output.status.success(), "{:?}", output.status);
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let passed = json!({"status":"COMPLETED","conclusion":"SUCCESS","isRequired":true});
    let failed = json!({"status":"COMPLETED","conclusion":"FAILURE","isRequired":true});
    let initial = json!({"data":{"repository":{
        "p1":pr(HEAD,"SUCCESS",&[passed])
    }}});
    let baseline = read(&initial, None);
    assert_eq!(baseline["signal"], "baseline");
    let key = baseline["signal_key"].as_str().unwrap();
    assert_eq!(read(&initial, Some(key))["signal"], "unchanged");

    let inaccessible = json!({"data":{"repository":{"p1":null}}});
    for observation in [&inaccessible, &inaccessible] {
        let outcome = read(observation, Some(key));
        assert_eq!(outcome["signal"], "unavailable");
        assert_eq!(outcome["unavailable_prs"], json!([1]));
        assert!(outcome.get("signal_key").is_none());
    }
    let mut without_checks = initial.clone();
    *without_checks["data"]["repository"]["p1"]
        .pointer_mut(ROLLUP)
        .unwrap() = Value::Null;
    assert_eq!(read(&without_checks, Some(key))["signal"], "unavailable");
    let mut without_counts = initial.clone();
    without_counts["data"]["repository"]["p1"]
        .pointer_mut(ROLLUP)
        .unwrap()["contexts"]
        .as_object_mut()
        .unwrap()
        .remove("checkRunCountsByState");
    assert_eq!(read(&without_counts, Some(key))["signal"], "unavailable");
    let mut unknown_optional = initial.clone();
    let contexts = &mut unknown_optional["data"]["repository"]["p1"]
        .pointer_mut(ROLLUP)
        .unwrap()["contexts"];
    contexts["totalCount"] = json!(2);
    contexts["checkRunCountsByState"] = json!([
        {"state": "SUCCESS", "count": 1}, {"state": "FUTURE_STATE", "count": 1},
    ]);
    contexts["nodes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"isRequired": false}));
    let inaccessible = read(&unknown_optional, Some(key));
    assert_eq!(inaccessible["signal"], "unavailable");
    assert!(inaccessible.get("signal_key").is_none());
    assert_eq!(read(&initial, Some(key))["signal"], "unchanged");

    let changed = json!({"data":{"repository":{
        "p1":pr(NEXT_HEAD,"FAILURE",&[failed])
    }}});
    let mut incomplete_failure = changed.clone();
    incomplete_failure["data"]["repository"]["p1"]
        .pointer_mut(ROLLUP)
        .unwrap()["contexts"]["pageInfo"]["hasNextPage"] = json!(true);
    let incomplete = read(&incomplete_failure, Some(key));
    assert_eq!(incomplete["prs"][0]["required_checks"]["status"], "failed");
    assert_eq!(incomplete["signal"], "unavailable");
    let outcome = read(&changed, Some(key));
    assert_eq!(outcome["signal"], "changed");
    let next = outcome["signal_key"].as_str().unwrap();
    assert_eq!(read(&changed, Some(next))["signal"], "unchanged");
    let wrong_scope = run(
        &changed,
        0,
        &[
            "--repo",
            "voltagecloud/ghost-kitchen",
            "--signal",
            "2",
            "--previous",
            key,
        ],
    );
    assert!(!wrong_scope.status.success());
    assert!(wrong_scope.stdout.is_empty());
}

#[test]
fn mixed_results_preserve_head_scoped_ci_and_partial_permission_errors() {
    let pending = pr(
        HEAD,
        "PENDING",
        &[json!({"status":"QUEUED","isRequired":true})],
    );
    let failed = pr(
        HEAD,
        "FAILURE",
        &[json!({"state":"FAILURE","isRequired":true})],
    );
    let hidden = pr(HEAD, "SUCCESS", &[Value::Null]);
    let mut missing_ci = pr(HEAD, "SUCCESS", &[]);
    *missing_ci.pointer_mut(ROLLUP).expect("rollup exists") = Value::Null;
    let mut stale_commit = failed.clone();
    stale_commit["headRefOid"] = json!(NEXT_HEAD);
    let mut limited = pr(
        HEAD,
        "SUCCESS",
        &[json!({"state":"SUCCESS","isRequired":true})],
    );
    limited.pointer_mut(ROLLUP).unwrap()["contexts"]["pageInfo"]["hasNextPage"] = json!(true);
    let result = json!({
        "data":{"repository":{
            "p1":pending,"p2":failed,"p3":hidden,"p4":missing_ci,"p5":null,"p6":null,
            "p7":stale_commit,"p8":limited
        }},
        "errors":[
            {"type":"FORBIDDEN","path":["repository","p3","commits","nodes",0,"commit","statusCheckRollup","contexts","nodes",0]},
            {"type":"NOT_FOUND","path":["repository","p5"]},
            {"type":"FORBIDDEN","path":["repository","p6"]}
        ]
    });
    let snapshot = snapshot(&result, 1, &["1", "2", "3", "4", "5", "6", "7", "8"]);
    assert_eq!(snapshot["required_checks_scope"], "reported_contexts");
    let prs = snapshot["prs"].as_array().expect("PR list");
    assert_eq!(prs.len(), 8);
    for (pr, (availability, observed, required)) in prs.iter().zip([
        ("available", "pending", "pending"),
        ("available", "failed", "failed"),
        ("available", "passed", "inaccessible"),
        ("available", "missing", "missing"),
        ("missing", "missing", "missing"),
        ("inaccessible", "inaccessible", "inaccessible"),
        ("available", "inaccessible", "inaccessible"),
        ("available", "passed", "inaccessible"),
    ]) {
        assert_eq!(pr["availability"], availability);
        assert_eq!(pr["observed_ci"]["status"], observed);
        assert_eq!(pr["required_checks"]["status"], required);
    }
    assert_eq!(prs[2]["observed_ci"]["counts"]["passed"], 1);
    assert_eq!(prs[6]["head_sha"], NEXT_HEAD);
    assert_eq!(prs[0]["review_decision"], "approved");
    assert_eq!(
        prs[0]["checks_url"],
        "https://github.com/voltagecloud/ghost-kitchen/pull/1/checks"
    );
}

#[test]
fn confirmed_required_failure_survives_incomplete_coverage() {
    let failure = json!({"status":"COMPLETED","conclusion":"FAILURE","isRequired":true});
    let hidden = pr(HEAD, "FAILURE", &[failure.clone(), Value::Null]);
    let mut paginated = pr(HEAD, "FAILURE", std::slice::from_ref(&failure));
    let contexts = &mut paginated.pointer_mut(ROLLUP).unwrap()["contexts"];
    contexts["totalCount"] = json!(2);
    contexts["pageInfo"]["hasNextPage"] = json!(true);
    let complete = pr(HEAD, "FAILURE", &[failure]);
    let mut hidden_list = complete.clone();
    hidden_list.pointer_mut(ROLLUP).unwrap()["contexts"]["nodes"] = Value::Null;
    let result = json!({
        "data":{"repository":{"p1":hidden,"p2":paginated,"p3":complete,"p4":hidden_list}},
        "errors":[
            {"path":["repository","p1","commits","nodes",0,"commit","statusCheckRollup","contexts","nodes",1]},
            {"type":"FORBIDDEN","path":["repository","p4","commits","nodes",0,"commit","statusCheckRollup","contexts","nodes"]}
        ]
    });

    let output = snapshot(&result, 1, &["1", "2", "3", "4"]);
    for index in [0, 1] {
        let required = &output["prs"][index]["required_checks"];
        assert_eq!(required["status"], "failed");
        assert_eq!(required["counts"]["failed"], 1);
        assert_eq!(required["incomplete"], true);
    }
    let complete = &output["prs"][2]["required_checks"];
    assert_eq!(complete["status"], "failed");
    assert_eq!(complete["counts"]["failed"], 1);
    assert!(complete.get("incomplete").is_none());
    let hidden_list = &output["prs"][3];
    assert_eq!(hidden_list["observed_ci"]["status"], "failed");
    let required = &hidden_list["required_checks"];
    assert_eq!(required["status"], "inaccessible");
    assert_eq!(required["incomplete"], true);
    assert!(required.get("counts").is_none());
}

#[test]
fn protected_repository_and_oversize_response_are_inaccessible() {
    let hidden = snapshot_with_status(
        &json!({"data":{"repository": null},"errors":[
            {"type":"NOT_FOUND","path":["repository"],"message":"fixture private details"}
        ]}),
        1,
        &["1"],
        false,
    );
    assert_eq!(hidden["prs"][0]["availability"], "inaccessible");
    assert!(!hidden.to_string().contains("fixture private details"));

    let large = snapshot_with_status(
        &json!({"ignored": "x".repeat(513 * 1024)}),
        0,
        &["1"],
        false,
    );
    assert_eq!(large["request_error"], "response_too_large");
    assert_eq!(large["prs"][0]["observed_ci"]["status"], "inaccessible");
}

#[test]
fn rejects_implicit_or_invalid_repositories_and_unbounded_pr_lists() {
    for args in [
        vec!["1"],
        vec!["--repo", "voltagecloud/../buzz", "1"],
        vec!["--repo", "voltagecloud/ghost-kitchen", "0"],
        vec![
            "--repo",
            "voltagecloud/ghost-kitchen",
            "1",
            "2",
            "3",
            "4",
            "5",
            "6",
            "7",
            "8",
            "9",
        ],
    ] {
        let result = run(&Value::Null, 0, &args);
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stdout.is_empty());
    }
}

#[test]
fn nonzero_gh_exit_requires_pr_scoped_graphql_errors() {
    let data = json!({"data":{"repository":{"p1":pr(HEAD, "SUCCESS", &[])}}});
    let result = snapshot_with_status(&data, 1, &["1"], false);
    assert_eq!(result["request_error"], "gh_request_failed");
    assert_eq!(result["prs"][0]["availability"], "inaccessible");
}

#[cfg(target_os = "linux")]
#[test]
fn direct_signals_and_sandbox_group_kill_stop_gh() {
    use std::{
        os::unix::process::CommandExt,
        thread,
        time::{Duration, Instant},
    };

    use nix::{
        sys::signal::{kill, killpg, Signal},
        unistd::Pid,
    };

    for signal in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGKILL] {
        let fixture = tempfile::tempdir().expect("fixture directory");
        let gh = fixture.path().join("gh");
        fs::write(
            &gh,
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > ready\nexec sleep 30\n",
        )
        .expect("write stalled gh fixture");
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o700)).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_buzz"))
            .current_dir(fixture.path())
            .env(
                "PATH",
                format!("{}:{SYSTEM_PATH}", fixture.path().display()),
            )
            .args(["pr-snapshot", "--repo", "voltagecloud/ghost-kitchen", "1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn snapshot");
        let supervisor_group = Pid::from_raw(command.id() as i32);
        let wait = |condition: &mut dyn FnMut() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !condition() {
                if Instant::now() >= deadline {
                    let _ = killpg(supervisor_group, Signal::SIGKILL);
                    return false;
                }
                thread::sleep(Duration::from_millis(10));
            }
            true
        };
        let mut gh_pid: Option<i32> = None;
        assert!(
            wait(&mut || {
                gh_pid = fs::read_to_string(fixture.path().join("ready"))
                    .ok()
                    .and_then(|ready| ready.strip_suffix('\n')?.parse().ok());
                gh_pid.is_some()
            }),
            "gh did not start"
        );
        let gh_pid = gh_pid.unwrap();
        if signal == Signal::SIGKILL {
            // The Sandbox shell's immediate cancellation sends SIGKILL
            // to the command's entire process group.
            killpg(supervisor_group, signal).unwrap();
        } else {
            kill(supervisor_group, signal).unwrap();
        }
        assert!(
            wait(&mut || {
                let cli_stopped = command.try_wait().unwrap().is_some();
                let gh_stopped = match fs::read_to_string(format!("/proc/{gh_pid}/stat")) {
                    Ok(stat) => stat
                        .rsplit_once(") ")
                        .is_some_and(|(_, rest)| rest.starts_with(['Z', 'X'])),
                    Err(error) => error.kind() == std::io::ErrorKind::NotFound,
                };
                cli_stopped && gh_stopped
            }),
            "snapshot did not stop gh"
        );
        if signal != Signal::SIGKILL {
            assert_eq!(command.wait().unwrap().code(), Some(4));
        }
    }
}
