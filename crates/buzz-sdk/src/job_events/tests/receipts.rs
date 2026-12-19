use std::collections::HashMap;
use std::future::Future;
use std::task::{Context, Poll, Waker};

use super::owner::{receive, Observation, ObservationId, ReceiveError};
use super::*;

fn ready<F: Future>(future: F) -> F::Output {
    match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("test store must not park"),
    }
}

#[test]
fn retry_after_a_lost_reply_and_renewal_gets_a_fresh_ack_for_one_record() {
    let f = fixture();
    let path = temp_journal();
    let mut outbox = Outbox::open(&path).unwrap();
    let seq = outbox.enqueue(&f.grant, "proj-a", body()).unwrap();
    let mut rows = HashMap::new();
    let mut persist = async |record: &Observation| {
        let row = rows
            .entry(record.id.clone())
            .or_insert_with(|| record.clone());
        Ok::<_, ()>(row.clone())
    };

    let first = outbox.due_events(&f.producer, &f.grant, NOW).unwrap();
    let first = &first.events[0].1;
    let lost = ready(receive(&f.owner, &f.grant, first, NOW, &mut persist)).unwrap();
    let (v, _) = open_ack(&f.producer, &f.grant.owner, &lost, NOW).unwrap();
    assert_eq!(v.ack_of, Some(first.id));

    // The producer never saw the first reply. Its restarted outbox resends
    // the observation with a new event id after the original grant expires.
    let mut outbox = Outbox::open(&path).unwrap();
    let renewed = ScopeGrant::sign(
        &f.owner,
        &f.producer.public_key(),
        ("k1", "run1", "s1", "a1"),
        &["proj-a", "proj-b"],
        EXP + 600,
    )
    .unwrap();
    let retry = outbox.due_events(&f.producer, &renewed, EXP).unwrap();
    let retry = &retry.events[0].1;
    assert_ne!(retry.id, first.id);
    let reply = ready(receive(&f.owner, &renewed, retry, EXP, persist)).unwrap();
    let (v, ack) = open_ack(&f.producer, &f.grant.owner, &reply, EXP).unwrap();
    assert_eq!(v.ack_of, Some(retry.id));
    assert_eq!(v.grant, renewed);
    assert_eq!(ack.seq, seq);
    assert_eq!(ack.scope, f.grant.ids_for("proj-a").unwrap());
    assert_eq!(rows.len(), 1);
    let id = ObservationId {
        owner: f.owner.public_key(),
        producer: f.producer.public_key(),
        scope: ack.scope.clone(),
        seq,
    };
    assert_eq!(rows[&id].body, body());
    assert!(outbox.acknowledge(&v, &ack).unwrap());
    assert_eq!(Outbox::open(&path).unwrap().pending(), 0);
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_dir(path.parent().unwrap()).unwrap();
}

#[test]
fn only_the_active_issuance_can_reach_storage() {
    let f = fixture();
    let other = Keys::generate();
    let issue = |producer: &Keys, attempt: &str, projects: &[&str], expiry| {
        ScopeGrant::sign(
            &f.owner,
            &producer.public_key(),
            ("k1", "run1", "s1", attempt),
            projects,
            expiry,
        )
        .unwrap()
    };
    let projects = &["proj-a", "proj-b"];
    for (producer, grant) in [
        (&other, issue(&other, "a1", projects, EXP)),
        (&f.producer, issue(&f.producer, "a2", projects, EXP)),
        (&f.producer, issue(&f.producer, "a1", &["proj-a"], EXP)),
        (&f.producer, issue(&f.producer, "a1", projects, EXP + 1)),
    ] {
        let event = build_message(producer, &grant, "proj-a", 1, body(), NOW.into()).unwrap();
        // Each is a legitimate message for this owner under a different grant.
        open_message(&f.owner, &event, NOW).unwrap();
        assert_rejected_before_storage(&f.owner, &f.grant, &event, JobEventError::NotBound);
    }
    let mut event = msg(&f, "proj-a", NOW).unwrap();
    assert_rejected_before_storage(&other, &f.grant, &event, JobEventError::NotBound);
    event.sig = msg(&f, "proj-b", NOW).unwrap().sig;
    assert_rejected_before_storage(&f.owner, &f.grant, &event, JobEventError::BadTag);
}

fn assert_rejected_before_storage(
    owner: &Keys,
    grant: &ScopeGrant,
    event: &Event,
    expected: JobEventError,
) {
    let result = ready(receive::<()>(owner, grant, event, NOW, async |_| {
        panic!("untrusted input reached storage")
    }));
    assert!(matches!(result, Err(ReceiveError::Event(error)) if error == expected));
}

#[test]
fn changed_body_at_the_same_sequence_cannot_earn_a_reply() {
    let f = fixture();
    let id = ObservationId {
        owner: f.grant.owner,
        producer: f.grant.producer,
        scope: f.grant.ids_for("proj-b").unwrap(),
        seq: 17,
    };
    let mut changed = body();
    let Body::RunnerResult(result) = &mut changed else {
        unreachable!()
    };
    result.duration_ms += 1;
    let conflict = build_message(&f.producer, &f.grant, "proj-b", 17, changed, NOW.into()).unwrap();
    let result = ready(receive(
        &f.owner,
        &f.grant,
        &conflict,
        NOW,
        async |record| {
            assert_eq!(record.id, id);
            Ok::<_, ()>(Observation { id, body: body() })
        },
    ));
    assert!(matches!(result, Err(ReceiveError::Conflict)));
}

#[test]
fn a_misdirected_receipt_or_unconfirmed_commit_cannot_earn_a_reply() {
    let f = fixture();
    let event = msg(&f, "proj-a", NOW).unwrap();
    let result = ready(receive(&f.owner, &f.grant, &event, NOW, async |record| {
        let mut unrelated = record.clone();
        unrelated.id.seq += 1;
        Ok::<_, ()>(unrelated)
    }));
    assert!(matches!(result, Err(ReceiveError::Conflict)));

    let result = ready(receive(&f.owner, &f.grant, &event, NOW, async |_| {
        Err("commit failed")
    }));
    assert!(matches!(
        result,
        Err(ReceiveError::Storage("commit failed"))
    ));
}

proptest::proptest! {
    #[test]
    fn only_matching_receipts_can_be_signed(seq in proptest::num::u64::ANY, change_seq in proptest::bool::ANY, receipt in proptest::num::u16::ANY) {
        let f = fixture();
        let event = build_message(&f.producer, &f.grant, "proj-a", seq, body(), NOW.into()).unwrap();
        let delivery = owner::OpenedDelivery::open(&f.owner, &event, NOW).unwrap();
        proptest::prop_assert_eq!(delivery.seq(), seq);
        let stored = ready(delivery.commit(&f.grant, async |obs: &Observation| {
            let mut row = obs.clone();
            if change_seq {
                row.id.seq ^= 1;
            }
            Ok::<_, ()>((row, receipt))
        }));
        if change_seq {
            proptest::prop_assert!(matches!(stored, Err(ReceiveError::Conflict)));
        } else {
            let (ack, actual) = stored.unwrap().acknowledge().unwrap();
            proptest::prop_assert_eq!(actual, receipt);
            let (validated, opened) = open_ack(&f.producer, &f.grant.owner, &ack, NOW).unwrap();
            proptest::prop_assert_eq!(validated.ack_of, Some(event.id));
            proptest::prop_assert_eq!(opened.seq, seq);
        }
    }
}
