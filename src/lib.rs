//! `pigeond`: a PidgeIoT pigeon for embedded Linux.
//!
//! One small daemon per sign. It polls the pigeon's shadow over HTTPS, applies a new target
//! config to the sign, reports the applied config back, and sends telemetry and its own logs,
//! speaking the same device contract as the Zephyr `pigeon` library.

pub mod apply;
pub mod backoff;
pub mod config;
pub mod resp;
pub mod state;
pub mod wire;
