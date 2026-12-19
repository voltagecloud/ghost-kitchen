//! Both commands use a synthetic home, throwaway signer and unused loopback
//! endpoint. No prompt, live relay or daemon is involved.
#![cfg(unix)]
use std::{
    fs::OpenOptions,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[test]
fn worker_and_thread_share_the_last_slot_across_processes_and_restarts() {
    let home = tempfile::tempdir().unwrap();
    // Default capacity is high (uncapped for practical workloads) without creating slot files eagerly.
    let default_report = Command::new(env!("CARGO_BIN_EXE_buzz"))
        .env_clear()
        .env("HOME", home.path())
        .env("TOKIO_WORKER_THREADS", "1")
        .arg("bridge-capacity")
        .output()
        .unwrap();
    assert!(default_report.status.success());
    let default_cap: serde_json::Value = serde_json::from_slice(&default_report.stdout).unwrap();
    assert!(default_cap["limit"].as_u64().unwrap() >= 10_000);
    assert_eq!(default_cap["free"], default_cap["limit"]);

    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_buzz"));
        cmd.env_clear()
            .env("HOME", home.path())
            .env("TOKIO_WORKER_THREADS", "1")
            .env("BUZZ_MAX_BRIDGES", "40")
            .env("BUZZ_RELAY_URL", "wss://127.0.0.1:9")
            .env("BUZZ_PRIVATE_KEY", "01".repeat(32));
        cmd
    };
    let capacity = || {
        let report = command().arg("bridge-capacity").output().unwrap();
        assert!(report.status.success());
        serde_json::from_slice::<serde_json::Value>(&report.stdout).unwrap()
    };
    assert_eq!(capacity()["free"], 40);
    let gate = OpenOptions::new()
        .read(true)
        .write(true)
        .open(home.path().join(".buzz-bridge-slots/gate"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&gate).unwrap();
    let started = Instant::now();
    let mut blocked = command()
        .args(["acp-bridge", "--threads"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    while blocked.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(5) {
            let _ = blocked.kill();
            let _ = blocked.wait();
            panic!("admission blocked past its deadline");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let denied = blocked.wait_with_output().unwrap();
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("cannot verify local bridge capacity"));
    drop(gate);
    assert_eq!(capacity()["free"], 40);
    let _leases: Vec<_> = (0..39)
        .map(|index| {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(
                    home.path()
                        .join(".buzz-bridge-slots")
                        .join(index.to_string()),
                )
                .unwrap();
            fs2::FileExt::try_lock_exclusive(&file).unwrap();
            file
        })
        .collect();
    let worker = [
        "acp-bridge",
        "--agent",
        "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
    ];
    let thread = ["acp-bridge", "--threads"];
    for (first, second) in [(&worker[..], &thread[..]), (&thread[..], &worker[..])] {
        let before = capacity();
        assert_eq!(before["free"], 1);
        let mut child = command()
            .args(first)
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while capacity()["free"] != 0 {
            assert!(
                child.try_wait().unwrap().is_none(),
                "bridge failed to start"
            );
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        let refused = command().args(second).output().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("all 40 Buzz bridges"));
        let after = capacity();
        assert_ne!(before["contention"], after["contention"]);
        assert_eq!(after["free"], 1);
    }
}
