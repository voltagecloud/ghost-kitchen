//! Nextest relocates archived binaries. Plain Cargo tests use the build-time path.

use std::path::PathBuf;

pub fn agent() -> PathBuf {
    std::env::var_os("NEXTEST_BIN_EXE_buzz_agent")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_buzz-agent").into())
}

pub fn fake_mcp() -> PathBuf {
    std::env::var_os("NEXTEST_BIN_EXE_fake_mcp")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_fake-mcp").into())
}

pub fn auth_worker() -> PathBuf {
    std::env::var_os("NEXTEST_BIN_EXE_auth_worker")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_auth-worker").into())
}

pub fn lock_holder() -> PathBuf {
    std::env::var_os("NEXTEST_BIN_EXE_lock_holder")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_lock-holder").into())
}
