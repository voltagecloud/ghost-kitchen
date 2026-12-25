//! Nextest relocates archived binaries. Plain Cargo tests use the build-time path.

use std::path::PathBuf;

pub fn dev_mcp() -> PathBuf {
    std::env::var_os("NEXTEST_BIN_EXE_buzz_dev_mcp")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_buzz-dev-mcp").into())
}
