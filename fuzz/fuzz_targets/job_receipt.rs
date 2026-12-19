#![no_main]

use buzz_sdk::job_events::{
    Body, RunnerOutcome, RunnerResult, ScopeGrant, build_message, open_ack,
    owner::{Observation, OpenedDelivery, ReceiveError},
};
use futures_util::FutureExt;
use libfuzzer_sys::fuzz_target;
use nostr::Keys;

const NOW: u64 = 1_800_000_000;

fuzz_target!(|input: (u8, u64, u64)| {
    let (flags, seq, duration_ms) = input;
    let owner = Keys::parse(&"01".repeat(32)).unwrap();
    let producer = Keys::parse(&"02".repeat(32)).unwrap();
    let grant = ScopeGrant::sign(
        &owner,
        &producer.public_key(),
        ("k", "run", "s", "a"),
        &["p"],
        NOW + 600,
    )
    .unwrap();
    let body = Body::RunnerResult(RunnerResult {
        runner: "unit".into(),
        outcome: RunnerOutcome::Passed,
        duration_ms,
    });
    let event = build_message(&producer, &grant, "p", seq, body, NOW.into()).unwrap();
    let delivery = OpenedDelivery::open(&owner, &event, NOW).unwrap();
    let result = delivery
        .commit(&grant, async |obs: &Observation| {
            if flags & 1 != 0 {
                return Err(());
            }
            let mut row = obs.clone();
            if flags & 2 != 0 {
                row.id.seq ^= 1;
            }
            if flags & 4 != 0 {
                row.id.scope.project.push('x');
            }
            if flags & 8 != 0 {
                let Body::RunnerResult(runner) = &mut row.body else {
                    unreachable!()
                };
                runner.duration_ms ^= 1;
            }
            Ok((row, flags))
        })
        .now_or_never()
        .unwrap();
    if flags & 1 != 0 {
        assert!(matches!(result, Err(ReceiveError::Storage(()))));
    } else if flags & 14 != 0 {
        assert!(matches!(result, Err(ReceiveError::Conflict)));
    } else {
        let (ack, receipt) = result.unwrap().acknowledge().unwrap();
        let (validated, opened) = open_ack(&producer, &owner.public_key(), &ack, NOW).unwrap();
        assert_eq!(
            (validated.ack_of, opened.seq, receipt),
            (Some(event.id), seq, flags)
        );
    }
});
