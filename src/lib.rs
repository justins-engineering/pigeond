//! `pigeond`: a PidgeIoT pigeon for embedded Linux.
//!
//! One small daemon per sign. It polls the pigeon's shadow over HTTPS, applies a new target
//! config to the sign, hands a new firmware target to a root installer, reports what runs back,
//! and sends telemetry and its own logs, speaking the same device contract as the Zephyr
//! `pigeon` library.

#![warn(missing_docs)]

pub mod agent;
pub mod apply;
pub mod backoff;
pub mod client;
pub mod config;
pub mod log;
pub mod resp;
pub mod state;
pub mod telemetry;
pub mod update;
pub mod wire;

/// A scratch directory for one unit test under the crate's own `target/`, not the system temp
/// directory, which can be a small tmpfs shared with everything else on the machine.
#[cfg(test)]
pub(crate) fn test_dir(name: &str) -> std::path::PathBuf {
  let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
    .join("target")
    .join("test-tmp")
    .join(name);
  let _ = std::fs::remove_dir_all(&dir);
  std::fs::create_dir_all(&dir).unwrap();
  dir
}
