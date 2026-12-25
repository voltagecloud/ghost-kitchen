//! Nextest relocates archived binaries. Plain Cargo tests use the build-time path.

use std::path::PathBuf;

pub fn buzz() -> PathBuf {
    std::env::var_os("NEXTEST_BIN_EXE_buzz")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_buzz").into())
}

pub fn ghost_kitchen() -> PathBuf {
    std::env::var_os("NEXTEST_BIN_EXE_ghost_kitchen")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_ghost-kitchen").into())
}
