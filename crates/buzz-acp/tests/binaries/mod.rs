//! Nextest relocates archived binaries. Plain Cargo tests use the build-time path.

use std::path::PathBuf;

pub fn acp() -> PathBuf {
    std::env::var_os("NEXTEST_BIN_EXE_buzz_acp")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_buzz-acp").into())
}
