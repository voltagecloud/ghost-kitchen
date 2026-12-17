use super::*;
use std::os::unix::fs::{symlink, DirBuilderExt, PermissionsExt};
use std::path::PathBuf;

const NOW: u64 = 1_800_000_000;
struct Fixture {
    dir: PathBuf,
    owner: Keys,
    binding: Binding,
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("job-grant-{}", Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Self {
            dir,
            owner: Keys::generate(),
            binding: Binding {
                producer: Keys::generate().public_key(),
                chat_owner: Keys::generate().public_key(),
                relay: "wss://relay.example.invalid".into(),
                namespace: "dev-alice".into(),
                channel_id: Uuid::new_v4(),
                thread_root: EventId::from_hex(&"a".repeat(64)).unwrap(),
                repository: "example/demo".into(),
                attempt_number: 1,
                scope: ScopeIds {
                    kitchen: "alpha".into(),
                    run: "run".into(),
                    session: "session".into(),
                    attempt: "first".into(),
                    project: "demo".into(),
                },
            },
        }
    }

    fn issue(&self) -> Issued {
        issue(&self.dir, &self.owner, &self.binding, NOW, 90).unwrap()
    }

    fn read(&self) -> Result<Issued, Error> {
        recover(&self.dir, self.owner.public_key(), &self.binding, NOW + 1)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

#[test]
fn restart_keeps_the_wire_grant_and_anchor_without_persisting_the_signer() {
    let f = Fixture::new();
    assert!(matches!(f.read(), Err(Error::Storage(e)) if e.kind() == io::ErrorKind::NotFound));
    let first = f.issue();
    let path = f.dir.join(RECORD);
    let bytes = fs::read_to_string(&path).unwrap();
    assert!(!bytes.contains(&f.owner.secret_key().to_secret_hex()));
    assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
    let retry = issue(&f.dir, &f.owner, &f.binding, NOW + 30, 300).unwrap();
    assert_eq!(retry.issued_at, NOW);
    assert_eq!(retry.grant.expires_at, NOW + 90);
    assert_eq!(retry.grant, first.grant);
    assert_eq!(f.read().unwrap().grant, first.grant);
    assert!(matches!(
        issue(&f.dir, &f.owner, &f.binding, NOW + 90, 90),
        Err(Error::Expired)
    ));
    assert_eq!(fs::read_to_string(path).unwrap(), bytes);
}

#[test]
fn recovered_grant_matches_the_authenticated_wire_message() {
    use crate::job_events::{build_message, open_message, Body, RunnerOutcome, RunnerResult};
    let mut f = Fixture::new();
    let producer = Keys::generate();
    f.binding.producer = producer.public_key();
    let event = build_message(
        &producer,
        &f.issue().grant,
        "demo",
        0,
        Body::RunnerResult(RunnerResult {
            runner: "unit".into(),
            outcome: RunnerOutcome::Passed,
            duration_ms: 12,
        }),
        nostr::Timestamp::from(NOW),
    )
    .unwrap();
    let recovered = f.read().unwrap();
    let (verified, message) = open_message(&f.owner, &event, NOW + 1).unwrap();
    assert_eq!(verified.grant, recovered.grant);
    assert_eq!(message.scope, recovered.binding.scope);
}

#[test]
fn an_earlier_clock_cannot_replace_or_use_a_concurrent_grant() {
    let f = Fixture::new();
    let winner = issue(&f.dir, &f.owner, &f.binding, NOW + 1, 90).unwrap();
    assert!(matches!(
        issue(&f.dir, &f.owner, &f.binding, NOW, 90),
        Err(Error::NotYetValid)
    ));
    assert_eq!(f.read().unwrap().grant, winner.grant);
}

#[test]
fn racing_controllers_return_one_exact_grant() {
    let f = Fixture::new();
    let start = std::sync::Barrier::new(4);
    std::thread::scope(|threads| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                threads.spawn(|| {
                    start.wait();
                    f.issue().grant
                })
            })
            .collect();
        for handle in handles {
            assert_eq!(handle.join().unwrap(), f.read().unwrap().grant);
        }
    });
    assert_eq!(fs::read_dir(&f.dir).unwrap().count(), 1);
}

#[test]
fn retries_cannot_rebind_the_launch_or_its_accounting() {
    let f = Fixture::new();
    let first = f.issue();
    let changes: &[fn(&mut Binding)] = &[
        |b| b.chat_owner = Keys::generate().public_key(),
        |b| b.producer = Keys::generate().public_key(),
        |b| b.channel_id = Uuid::new_v4(),
        |b| b.thread_root = EventId::from_hex(&"b".repeat(64)).unwrap(),
        |b| b.relay = "wss://other.invalid".into(),
        |b| b.namespace = "dev-bob".into(),
        |b| b.repository = "example/other".into(),
        |b| b.attempt_number = 2,
        |b| b.scope.run.push('2'),
        |b| b.scope.session.push('2'),
        |b| b.scope.project.push('2'),
        |b| b.scope.kitchen.push('2'),
        |b| b.scope.attempt.push('2'),
    ];
    for change in changes {
        let mut other = f.binding.clone();
        change(&mut other);
        assert!(matches!(
            issue(&f.dir, &f.owner, &other, NOW, 90),
            Err(Error::Mismatch)
        ));
    }
    assert!(recover(&f.dir, Keys::generate().public_key(), &f.binding, NOW).is_err());
    assert_eq!(first.grant, f.read().unwrap().grant);
}

#[test]
fn local_fields_are_signed_and_corrupt_records_are_never_replaced() {
    let f = Fixture::new();
    f.issue();
    let path = f.dir.join(RECORD);
    let mut record: Record = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record.issued_at -= 1;
    for bytes in [
        serde_json::to_vec(&record).unwrap(),
        b"{".to_vec(),
        vec![0; LIMIT as usize + 1],
    ] {
        fs::write(&path, &bytes).unwrap();
        assert!(matches!(f.read(), Err(Error::Corrupt)));
        assert!(issue(&f.dir, &f.owner, &f.binding, NOW, 90).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn refuses_shared_or_redirected_storage() {
    let f = Fixture::new();
    fs::set_permissions(&f.dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        issue(&f.dir, &f.owner, &f.binding, NOW, 90),
        Err(Error::Permissions)
    ));
    fs::set_permissions(&f.dir, fs::Permissions::from_mode(0o700)).unwrap();
    f.issue();
    let path = f.dir.join(RECORD);
    let assert_refused = || {
        assert!(matches!(f.read(), Err(Error::Permissions)));
        assert!(matches!(
            issue(&f.dir, &f.owner, &f.binding, NOW, 90),
            Err(Error::Permissions)
        ));
    };
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_refused();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    f.read().unwrap();

    let saved = f.dir.join("saved");
    fs::rename(&path, &saved).unwrap();
    symlink(&saved, &path).unwrap();
    assert_refused();
}

#[test]
fn invalid_launch_cannot_create_an_issuance() {
    let f = Fixture::new();
    for lifetime in [0, MAX_GRANT_LIFETIME_SECS + 1, u64::MAX] {
        assert!(matches!(
            issue(&f.dir, &f.owner, &f.binding, NOW, lifetime),
            Err(Error::Invalid)
        ));
    }
    let mut bad = f.binding.clone();
    bad.chat_owner = f.owner.public_key();
    assert!(issue(&f.dir, &f.owner, &bad, NOW, 90).is_err());
    bad = f.binding.clone();
    bad.producer = bad.chat_owner;
    assert!(issue(&f.dir, &f.owner, &bad, NOW, 90).is_err());
    for endpoint in [
        "https://relay.invalid",
        "wss://token@relay.invalid",
        "wss://relay.invalid/?token=x",
    ] {
        bad = f.binding.clone();
        bad.relay = endpoint.into();
        assert!(issue(&f.dir, &f.owner, &bad, NOW, 90).is_err());
    }
    assert_eq!(fs::read_dir(&f.dir).unwrap().count(), 0);
}
