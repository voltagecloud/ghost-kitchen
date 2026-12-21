use super::*;
use serde_json::json;

const OWNER_HEX: &str = "1111111111111111111111111111111111111111111111111111111111111111";

fn t(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000 + secs, 0).unwrap()
}

/// A Running, managed, owner-matching Sandbox created at t(0) with nothing else.
fn base(now: i64) -> Observation {
    Observation {
        now: t(now),
        managed: true,
        binding_version: Some("2".into()),
        owner: Some(OWNER_HEX.into()),
        created: Some(t(0)),
        deleting: false,
        operating_mode: OperatingMode::Running,
        lifecycle: Lifecycle::Live,
        ended_reason: None,
        ended_at: None,
        initial_pod: None,
        pod: None,
        pod_missing_since: None,
    }
}

fn pod(uid: &str, container: Container) -> PodObservation {
    PodObservation {
        uid: uid.into(),
        created: Some(t(0)),
        deleting: false,
        owned: true,
        container,
    }
}

fn bound(now: i64, container: Container) -> Observation {
    Observation {
        initial_pod: Some("uid-1".into()),
        pod: Some(pod("uid-1", container)),
        ..base(now)
    }
}

fn classify_one(o: &Observation) -> State {
    classify(o, OWNER_HEX)
}

#[test]
fn a_failed_container_cannot_attest_its_final_checkpoint() {
    let sandbox: DynamicObject = serde_json::from_value(json!({
        "apiVersion":"agents.x-k8s.io/v1beta1", "kind":"Sandbox",
        "metadata":{"name":"session","uid":"sandbox"}
    }))
    .unwrap();
    for exit_code in [0, 1, 137] {
        let pod: Pod = serde_json::from_value(json!({
            "metadata":{"name":"session","uid":"pod"},
            "status":{"containerStatuses":[{
                "name":"agent","image":"test","imageID":"test","ready":false,"restartCount":0,
                "state":{"terminated":{"exitCode":exit_code,"message":"checkpoint receipt"}}
            }]}
        }))
        .unwrap();
        let Container::Terminated { message, .. } =
            PodObservation::from_pod(&pod, &sandbox).container
        else {
            panic!("the container must remain terminated");
        };
        assert_eq!(
            message.as_deref(),
            (exit_code == 0).then_some("checkpoint receipt")
        );
    }
}

#[test]
fn binding_and_bind_abandoned_split_at_the_bind_timeout() {
    assert_eq!(
        classify_one(&base(BIND_TIMEOUT_SECS - 1)),
        State::Binding { abandoned: false }
    );
    assert_eq!(
        classify_one(&base(BIND_TIMEOUT_SECS)),
        State::Binding { abandoned: true }
    );
    // An unbound Sandbox whose Pod exists is still Binding.
    let with_pod = Observation {
        pod: Some(pod("uid-1", Container::Running)),
        ..base(5)
    };
    assert_eq!(classify_one(&with_pod), State::Binding { abandoned: false });
    // No creation timestamp never ages into abandonment.
    let undated = Observation {
        created: None,
        ..base(BIND_TIMEOUT_SECS * 10)
    };
    assert_eq!(classify_one(&undated), State::Binding { abandoned: false });
}

#[test]
fn binding_incomplete_expires_on_pod_age() {
    assert_eq!(
        classify_one(&bound(BIND_TIMEOUT_SECS - 1, Container::NeverStarted)),
        State::BindingIncomplete { expired: false }
    );
    assert_eq!(
        classify_one(&bound(BIND_TIMEOUT_SECS, Container::NeverStarted)),
        State::BindingIncomplete { expired: true }
    );
}

#[test]
fn active_completed_and_replaced() {
    assert_eq!(classify_one(&bound(10, Container::Running)), State::Active);
    let terminated = Container::Terminated {
        finished_at: Some(t(5)),
        exit_code: Some(0),
        reason: Some("Completed".into()),
        message: Some("m".into()),
    };
    assert_eq!(
        classify_one(&bound(10, terminated)),
        State::Completed {
            finished_at: Some(t(5)),
            message: Some("m".into())
        }
    );
    let crashed = Container::Terminated {
        finished_at: Some(t(6)),
        exit_code: Some(1),
        reason: Some("Error".into()),
        message: None,
    };
    assert_eq!(
        classify_one(&bound(10, crashed)),
        State::Failed {
            exit_code: Some(1),
            finished_at: Some(t(6)),
            reason: Some("Error".into()),
        }
    );
    assert_eq!(
        classify_one(&bound(
            FATAL_START_GRACE_SECS - 1,
            Container::WaitingFatal {
                reason: "ImagePullBackOff".into(),
            }
        )),
        State::BindingIncomplete { expired: false }
    );
    assert_eq!(
        classify_one(&bound(
            FATAL_START_GRACE_SECS,
            Container::WaitingFatal {
                reason: "ImagePullBackOff".into(),
            }
        )),
        State::Failed {
            exit_code: None,
            finished_at: None,
            reason: Some("ImagePullBackOff".into()),
        }
    );
    let replaced = Observation {
        pod: Some(pod("uid-2", Container::Running)),
        ..bound(10, Container::Running)
    };
    assert_eq!(classify_one(&replaced), State::Replaced);
}

#[test]
fn lost_is_confirmed_only_after_the_grace() {
    let missing = |now, since| Observation {
        pod: None,
        pod_missing_since: since,
        ..bound(now, Container::Running)
    };
    assert_eq!(
        classify_one(&missing(100, None)),
        State::Lost { confirmed: false }
    );
    assert_eq!(
        classify_one(&missing(100, Some(t(100 - LOST_GRACE_SECS + 1)))),
        State::Lost { confirmed: false }
    );
    assert_eq!(
        classify_one(&missing(100, Some(t(100 - LOST_GRACE_SECS)))),
        State::Lost { confirmed: true }
    );
}

#[test]
fn draining_covers_deleting_objects_and_ending_with_a_pod() {
    let mut deleting_pod = bound(10, Container::Running);
    deleting_pod.pod.as_mut().unwrap().deleting = true;
    assert_eq!(classify_one(&deleting_pod), State::Draining);
    let deleting_sandbox = Observation {
        deleting: true,
        ..bound(10, Container::Running)
    };
    assert_eq!(classify_one(&deleting_sandbox), State::Draining);
    let ending = Observation {
        lifecycle: Lifecycle::Ending,
        operating_mode: OperatingMode::Suspended,
        ..bound(10, Container::Running)
    };
    assert_eq!(classify_one(&ending), State::Draining);
    let ended_pod = Observation {
        pod: None,
        ended_reason: Some(EndedReason::Stopped),
        ..ending
    };
    assert_eq!(
        classify_one(&ended_pod),
        State::Ending {
            reason: EndedReason::Stopped
        }
    );
}

#[test]
fn ended_tombstones_expire_after_thirty_days_and_never_without_a_date() {
    let ended = |now, at| Observation {
        operating_mode: OperatingMode::Suspended,
        lifecycle: Lifecycle::Ended,
        ended_at: at,
        ..base(now)
    };
    assert_eq!(
        classify_one(&ended(ENDED_RETENTION_SECS - 1, Some(t(0)))),
        State::Ended { expired: false }
    );
    assert_eq!(
        classify_one(&ended(ENDED_RETENTION_SECS, Some(t(0)))),
        State::Ended { expired: true }
    );
    assert_eq!(
        classify_one(&ended(ENDED_RETENTION_SECS * 2, None)),
        State::Ended { expired: false }
    );
    // `ended` while Running is somebody else's edit: hands off.
    let running = Observation {
        operating_mode: OperatingMode::Running,
        ..ended(ENDED_RETENTION_SECS * 2, Some(t(0)))
    };
    assert_eq!(
        classify_one(&running),
        State::Ignored(Ignored::Inconsistent)
    );
}

#[test]
fn foreign_unmarked_and_owner_mismatched_objects_are_ignored() {
    let unmarked = Observation {
        managed: false,
        ..base(BIND_TIMEOUT_SECS * 2)
    };
    assert_eq!(classify_one(&unmarked), State::Ignored(Ignored::Unmarked));
    let bare_pod_binding = Observation {
        binding_version: Some("1".into()),
        ..base(BIND_TIMEOUT_SECS * 2)
    };
    assert_eq!(
        classify_one(&bare_pod_binding),
        State::Ignored(Ignored::Unmarked)
    );
    for owner in [None, Some("2".repeat(64))] {
        let foreign = Observation {
            owner,
            ..base(BIND_TIMEOUT_SECS * 2)
        };
        assert_eq!(
            classify_one(&foreign),
            State::Ignored(Ignored::ForeignOwner)
        );
    }
    let mut foreign_pod = bound(10, Container::Running);
    foreign_pod.pod.as_mut().unwrap().owned = false;
    assert_eq!(
        classify_one(&foreign_pod),
        State::Ignored(Ignored::ForeignPod)
    );
    let suspended = Observation {
        operating_mode: OperatingMode::Suspended,
        ..base(BIND_TIMEOUT_SECS * 2)
    };
    assert_eq!(
        classify_one(&suspended),
        State::Ignored(Ignored::NotRunning)
    );
}

#[test]
fn observation_reads_live_objects() {
    let sandbox: DynamicObject = serde_json::from_value(json!({
        "apiVersion": "agents.x-k8s.io/v1beta1", "kind": "Sandbox",
        "metadata": {"name": "s", "uid": "sandbox-uid",
            "creationTimestamp": "2027-01-15T08:00:00Z",
            "labels": {(LABEL_MANAGED_BY): MANAGED_BY, (LABEL_BINDING_VERSION): "2"},
            "annotations": {(OWNER): OWNER_HEX, (INITIAL_POD): "pod-uid",
                (LIFECYCLE): "ending", (ENDED_REASON): "stopped"}},
        "spec": {"operatingMode": "Suspended"}
    }))
    .unwrap();
    let pod: Pod = serde_json::from_value(json!({
        "metadata": {"name": "s", "uid": "pod-uid", "ownerReferences": [{
            "apiVersion": "agents.x-k8s.io/v1beta1", "kind": "Sandbox",
            "name": "s", "uid": "sandbox-uid", "controller": true}]},
        "status": {"containerStatuses": [{"name": "agent", "image": "i", "imageID": "",
            "ready": false, "restartCount": 0,
            "state": {"terminated": {"exitCode": 0, "message": "{}",
                "finishedAt": "2027-01-15T09:00:00Z"}}}]}
    }))
    .unwrap();
    let observed = Observation::from_objects(&sandbox, Some(&pod), t(0), None);
    assert!(observed.managed);
    assert_eq!(observed.ended_reason, Some(EndedReason::Stopped));
    let pod = observed.pod.as_ref().unwrap();
    assert!(pod.owned);
    assert!(matches!(
        &pod.container,
        Container::Terminated {
            message: Some(m),
            finished_at: Some(_),
            ..
        } if m == "{}"
    ));
    assert_eq!(classify_one(&observed), State::Draining);
}

#[test]
fn receipts_bind_to_the_session_prefix() {
    let prefix = "dev/0123456789abcdef0123456789abcdef/";
    let key = format!("{prefix}6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz");
    let receipt = json!({"version": 1, "checkpoint": key}).to_string();
    assert_eq!(receipt_key(&receipt, prefix).as_deref(), Some(key.as_str()));
    // Another generation, another developer, traversal, nesting, junk.
    for bad in [
        json!({"version": 1, "checkpoint": "dev/ffffffffffffffffffffffffffffffff/x.tar.gz"}),
        json!({"version": 1, "checkpoint": "other/0123456789abcdef0123456789abcdef/x.tar.gz"}),
        json!({"version": 1, "checkpoint": format!("{prefix}../x.tar.gz")}),
        json!({"version": 1, "checkpoint": format!("{prefix}a/b.tar.gz")}),
        json!({"version": 1, "checkpoint": prefix}),
        json!({"version": 2, "checkpoint": key}),
        json!({"version": 1, "checkpoint": key, "extra": true}),
    ] {
        assert_eq!(receipt_key(&bad.to_string(), prefix), None, "{bad}");
    }
    assert_eq!(receipt_key("not json", prefix), None);
    assert_eq!(receipt_key(&receipt, ""), None);
    // The exact bytes buzz-acp's checkpoint tests assert it writes (legacy & with checkpoint_bytes).
    assert_eq!(
        receipt_key(
            r#"{"version":1,"checkpoint":"developer/session/id.tar.gz"}"#,
            "developer/session/"
        )
        .as_deref(),
        Some("developer/session/id.tar.gz")
    );
    assert_eq!(
        receipt_key(
            r#"{"version":1,"checkpoint":"developer/session/id.tar.gz","checkpoint_bytes":100}"#,
            "developer/session/"
        )
        .as_deref(),
        Some("developer/session/id.tar.gz")
    );
}

#[test]
fn checkpoint_receipt_round_trips_with_and_without_checkpoint_bytes() {
    assert_eq!(
        ANNOTATION_UPTIME_SECONDS,
        "sandbox.voltage.cloud/uptime-seconds"
    );
    assert_eq!(
        ANNOTATION_CHECKPOINT_BYTES,
        "sandbox.voltage.cloud/checkpoint-bytes"
    );

    let legacy_json = r#"{"version":1,"checkpoint":"developer/session/id.tar.gz"}"#;
    let legacy: CheckpointReceipt = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(legacy.checkpoint_bytes, None);
    let legacy_re = serde_json::to_string(&legacy).unwrap();
    assert!(!legacy_re.contains("checkpoint_bytes"));

    let with_bytes = CheckpointReceipt {
        version: 1,
        checkpoint: "developer/session/id.tar.gz".into(),
        checkpoint_bytes: Some(42_949_672_960),
        account_limit: None,
    };
    let encoded = serde_json::to_string(&with_bytes).unwrap();
    assert!(encoded.len() < 4096, "must fit inside kubelet 4 KiB budget");
    let decoded: CheckpointReceipt = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, with_bytes);
}

/// A runner's usage-limit record rides with the receipt without changing
/// it, and is readable without one.
#[test]
fn an_account_limit_record_keeps_the_receipt_and_stands_alone() {
    let prefix = "dev/0123456789abcdef0123456789abcdef/";
    let key = format!("{prefix}6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz");
    let limit = json!({"limit": "usage_limit", "resets_at": 5, "floor": 4});
    let with = json!({"version": 1, "checkpoint": key, "account_limit": limit}).to_string();
    assert_eq!(receipt_key(&with, prefix).as_deref(), Some(key.as_str()));
    assert_eq!(account_limit_record(&with), Some(limit.clone()));
    let alone = json!({"version": 1, "account_limit": limit}).to_string();
    assert_eq!(receipt_key(&alone, prefix), None);
    assert_eq!(account_limit_record(&alone), Some(limit.clone()));
    for bad in [
        json!({"version": 2, "account_limit": limit}).to_string(),
        json!({"version": 1, "account_limit": "usage_limit"}).to_string(),
        json!({"version": 1, "checkpoint": key}).to_string(),
        "not json".into(),
    ] {
        assert_eq!(account_limit_record(&bad), None, "{bad}");
    }
}

#[test]
fn reasons_round_trip_and_checkpoint_markers_are_not_keys() {
    for reason in [
        EndedReason::Stopped,
        EndedReason::Completed,
        EndedReason::Failed,
        EndedReason::Replaced,
        EndedReason::Lost,
        EndedReason::BindingFailed,
        EndedReason::BindAbandoned,
    ] {
        assert_eq!(EndedReason::parse(reason.as_str()), Some(reason));
    }
    assert_eq!(EndedReason::parse("bogus"), None);
    assert!(is_checkpoint_key("dev/g/x.tar.gz"));
    assert!(!is_checkpoint_key(CHECKPOINT_MISSING));
    assert!(!is_checkpoint_key(CHECKPOINT_UNCONFIGURED));
    assert!(!is_checkpoint_key(""));
}

#[test]
fn unknown_lifecycle_and_operating_mode_values_are_left_alone() {
    let unknown_lifecycle = Observation {
        lifecycle: Lifecycle::Unrecognized,
        ..bound(10, Container::Running)
    };
    assert_eq!(
        classify_one(&unknown_lifecycle),
        State::Ignored(Ignored::Inconsistent)
    );
    let unknown_mode = Observation {
        operating_mode: OperatingMode::Other,
        ..bound(10, Container::Running)
    };
    assert_eq!(
        classify_one(&unknown_mode),
        State::Ignored(Ignored::NotRunning)
    );
    let mut ending_foreign_pod = Observation {
        lifecycle: Lifecycle::Ending,
        operating_mode: OperatingMode::Suspended,
        ..bound(10, Container::Running)
    };
    ending_foreign_pod.pod.as_mut().unwrap().owned = false;
    assert_eq!(
        classify_one(&ending_foreign_pod),
        State::Ignored(Ignored::ForeignPod)
    );
}

#[test]
fn lifecycle_and_operating_mode_read_their_wire_spellings() {
    let object = |annotations: serde_json::Value, mode: serde_json::Value| -> DynamicObject {
        serde_json::from_value(json!({
            "apiVersion": "agents.x-k8s.io/v1beta1", "kind": "Sandbox",
            "metadata": {"name": "s", "annotations": annotations},
            "spec": {"operatingMode": mode}
        }))
        .unwrap()
    };
    let cases = [
        (json!({}), Lifecycle::Live),
        (json!({(LIFECYCLE): "ending"}), Lifecycle::Ending),
        (json!({(LIFECYCLE): "ended"}), Lifecycle::Ended),
        (json!({(LIFECYCLE): "Ended"}), Lifecycle::Unrecognized),
    ];
    for (annotations, expected) in cases {
        assert_eq!(
            Lifecycle::of(&object(annotations, json!("Running"))),
            expected
        );
    }
    for (mode, expected) in [
        (json!("Running"), OperatingMode::Running),
        (json!("Suspended"), OperatingMode::Suspended),
        (json!("Paused"), OperatingMode::Other),
        (serde_json::Value::Null, OperatingMode::Other),
    ] {
        assert_eq!(OperatingMode::of(&object(json!({}), mode)), expected);
    }
}

#[test]
fn an_unreadable_ended_reason_is_not_an_absent_one() {
    let observe = |annotations: serde_json::Value| {
        let sandbox: DynamicObject = serde_json::from_value(json!({
            "apiVersion": "agents.x-k8s.io/v1beta1", "kind": "Sandbox",
            "metadata": {"name": "s", "uid": "sandbox-uid",
                "labels": {(LABEL_MANAGED_BY): MANAGED_BY, (LABEL_BINDING_VERSION): "2"},
                "annotations": annotations},
            "spec": {"operatingMode": "Suspended"}
        }))
        .unwrap();
        classify_one(&Observation::from_objects(&sandbox, None, t(0), None))
    };
    let ending = |reason: Option<&str>| {
        let mut annotations = json!({(OWNER): OWNER_HEX, (LIFECYCLE): "ending"});
        if let Some(reason) = reason {
            annotations[ENDED_REASON] = reason.into();
        }
        observe(annotations)
    };
    assert_eq!(
        ending(None),
        State::Ending {
            reason: EndedReason::Stopped
        }
    );
    assert_eq!(
        ending(Some("lost")),
        State::Ending {
            reason: EndedReason::Lost
        }
    );
    for unreadable in ["Lost", "evicted", ""] {
        assert_eq!(
            ending(Some(unreadable)),
            State::Ignored(Ignored::Inconsistent),
            "{unreadable:?}"
        );
    }
    // A tombstone's reason is informational; an unknown one still retires.
    assert!(matches!(
        observe(json!({(OWNER): OWNER_HEX, (LIFECYCLE): "ended", (ENDED_REASON): "evicted"})),
        State::Ended { .. }
    ));
}

#[test]
fn a_bound_pod_without_a_uid_is_never_replaced() {
    let mut missing_uid = bound(10, Container::Running);
    missing_uid.pod.as_mut().unwrap().uid.clear();
    assert_eq!(
        classify_one(&missing_uid),
        State::Ignored(Ignored::Inconsistent)
    );
    let pod: Pod = serde_json::from_value(json!({"metadata": {"name": "s"}})).unwrap();
    let sandbox: DynamicObject = serde_json::from_value(json!({
        "apiVersion": "agents.x-k8s.io/v1beta1", "kind": "Sandbox",
        "metadata": {"name": "s", "uid": "sandbox-uid"}
    }))
    .unwrap();
    assert_eq!(PodObservation::from_pod(&pod, &sandbox).uid, "");
}

#[test]
fn pod_evidence_requires_explicit_proof_before_destructive_disposition() {
    // 1. Stale watch (bound Pod without UID) must preserve as Inconsistent, never Replaced.
    let mut stale_watch = bound(10, Container::Running);
    stale_watch.pod.as_mut().unwrap().uid.clear();
    let evidence = classify_live_pod(&stale_watch, OWNER_HEX).expect("owned live sandbox");
    match &evidence {
        PodEvidence::StaleWatch(ev) => assert_eq!(ev.expected_uid(), "uid-1"),
        other => panic!("expected StaleWatch evidence, got {other:?}"),
    }
    let disposition = evidence.disposition();
    assert!(!disposition.is_destructive());
    assert_eq!(
        disposition,
        PodDisposition::Preserve(NonDestructiveDisposition::Ignore(Ignored::Inconsistent))
    );

    // 2. Replaced Pod carries explicit expected vs observed UID evidence and authorizes Replaced.
    let replaced = Observation {
        pod: Some(pod("uid-2", Container::Running)),
        ..bound(10, Container::Running)
    };
    let evidence = classify_live_pod(&replaced, OWNER_HEX).expect("owned live sandbox");
    match &evidence {
        PodEvidence::Replaced(ev) => {
            assert_eq!(ev.expected_uid(), "uid-1");
            assert_eq!(ev.observed_uid(), "uid-2");
        }
        other => panic!("expected Replaced evidence, got {other:?}"),
    }
    match evidence.disposition() {
        PodDisposition::EndSession(action) => {
            assert_eq!(action.reason(), EndedReason::Replaced);
            assert!(matches!(
                action.evidence(),
                DestructiveEvidence::Replaced(ev)
                    if ev.expected_uid() == "uid-1" && ev.observed_uid() == "uid-2"
            ));
            assert_eq!(action.into_state(), State::Replaced);
        }
        other => panic!("expected destructive Replaced disposition, got {other:?}"),
    }

    // 2b. Guarded entry points refuse foreign-owner and unmarked observations even
    // when the observed Pod UID differs — callers cannot bypass ownership checks.
    let foreign_owner_replaced = Observation {
        owner: Some("other-owner".into()),
        ..replaced.clone()
    };
    assert_eq!(classify_live_pod(&foreign_owner_replaced, OWNER_HEX), None);
    let foreign_disp = classify_disposition(&foreign_owner_replaced, OWNER_HEX);
    assert!(!foreign_disp.is_destructive());
    assert_eq!(
        foreign_disp,
        PodDisposition::Preserve(NonDestructiveDisposition::Ignore(Ignored::ForeignOwner))
    );

    let unmarked_replaced = Observation {
        managed: false,
        ..replaced
    };
    assert_eq!(classify_live_pod(&unmarked_replaced, OWNER_HEX), None);
    let unmarked_disp = classify_disposition(&unmarked_replaced, OWNER_HEX);
    assert!(!unmarked_disp.is_destructive());
    assert_eq!(
        unmarked_disp,
        PodDisposition::Preserve(NonDestructiveDisposition::Ignore(Ignored::Unmarked))
    );

    // 3. Missing Pod inside grace period preserves session; at grace boundary authorizes Lost.
    let missing_untracked = Observation {
        pod: None,
        pod_missing_since: None,
        ..bound(100, Container::Running)
    };
    let ev = classify_live_pod(&missing_untracked, OWNER_HEX).expect("owned live sandbox");
    assert!(matches!(ev, PodEvidence::MissingWithinGrace(_)));
    assert!(!ev.disposition().is_destructive());

    let missing_inside_grace = Observation {
        pod: None,
        pod_missing_since: Some(t(100 - LOST_GRACE_SECS + 1)),
        ..bound(100, Container::Running)
    };
    let ev = classify_live_pod(&missing_inside_grace, OWNER_HEX).expect("owned live sandbox");
    assert!(matches!(ev, PodEvidence::MissingWithinGrace(_)));
    assert_eq!(
        ev.disposition(),
        PodDisposition::Preserve(NonDestructiveDisposition::KeepAlive(State::Lost {
            confirmed: false,
        }))
    );

    let missing_confirmed = Observation {
        pod: None,
        pod_missing_since: Some(t(100 - LOST_GRACE_SECS)),
        ..bound(100, Container::Running)
    };
    let ev = classify_live_pod(&missing_confirmed, OWNER_HEX).expect("owned live sandbox");
    match &ev {
        PodEvidence::LostConfirmed(lost) => {
            assert_eq!(lost.expected_uid(), "uid-1");
            assert_eq!(lost.missing_since(), t(100 - LOST_GRACE_SECS));
            assert_eq!(lost.observed_at(), t(100));
        }
        other => panic!("expected LostConfirmed evidence, got {other:?}"),
    }
    match ev.disposition() {
        PodDisposition::EndSession(action) => {
            assert_eq!(action.reason(), EndedReason::Lost);
            assert_eq!(action.into_state(), State::Lost { confirmed: true });
        }
        other => panic!("expected destructive Lost disposition, got {other:?}"),
    }

    // 4. Binding expiry and start expiry only become destructive at BIND_TIMEOUT_SECS.
    assert!(!classify_disposition(&base(BIND_TIMEOUT_SECS - 1), OWNER_HEX).is_destructive());
    match classify_disposition(&base(BIND_TIMEOUT_SECS), OWNER_HEX) {
        PodDisposition::EndSession(action) => {
            assert_eq!(action.reason(), EndedReason::BindAbandoned);
        }
        other => panic!("expected BindAbandoned, got {other:?}"),
    }
    assert!(!classify_disposition(
        &bound(BIND_TIMEOUT_SECS - 1, Container::NeverStarted),
        OWNER_HEX
    )
    .is_destructive());
    match classify_disposition(
        &bound(BIND_TIMEOUT_SECS, Container::NeverStarted),
        OWNER_HEX,
    ) {
        PodDisposition::EndSession(action) => {
            assert_eq!(action.reason(), EndedReason::BindingFailed);
        }
        other => panic!("expected BindingFailed, got {other:?}"),
    }

    // 5. Foreign Pod and fatal wait inside grace period stay non-destructive.
    let mut foreign = bound(10, Container::Running);
    foreign.pod.as_mut().unwrap().owned = false;
    assert_eq!(
        classify_disposition(&foreign, OWNER_HEX),
        PodDisposition::Preserve(NonDestructiveDisposition::Ignore(Ignored::ForeignPod))
    );
    let fatal_early = bound(
        FATAL_START_GRACE_SECS - 1,
        Container::WaitingFatal {
            reason: "ImagePullBackOff".into(),
        },
    );
    assert!(!classify_disposition(&fatal_early, OWNER_HEX).is_destructive());
    match classify_disposition(
        &bound(
            FATAL_START_GRACE_SECS,
            Container::WaitingFatal {
                reason: "ImagePullBackOff".into(),
            },
        ),
        OWNER_HEX,
    ) {
        PodDisposition::EndSession(action) => assert_eq!(action.reason(), EndedReason::Failed),
        other => panic!("expected Failed past grace, got {other:?}"),
    }
}
