//! The device contract with dovecote, the PidgeIoT backend.
//!
//! Defined here rather than imported from the backend's `capsules` crate: capsules carries the
//! backend's AGPL licence and a lockfile that needs Rust 1.89, while this client must build on
//! older Yocto toolchains and ships inside other vendors' images. The paired definitions are
//! `capsules::PigeonShadow`, `PigeonShadowReportRequest`, `TelemetryBatch` and the `MAX_*`
//! caps; the PidgeIoT repository's `docs/api.md` is the authority when the two disagree.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `GET <endpoint>/shadow`. Both configs arrive as JSON strings holding JSON text, so each
/// needs a second parse; unknown fields are ignored so the backend can add to the response.
#[derive(Debug, Clone, Deserialize)]
pub struct Shadow {
  pub target_version: i32,
  pub current_version: i32,
  pub target_config: String,
  pub current_config: String,
}

/// `POST <endpoint>/shadow`: the config as applied, as a plain object, with the
/// `target_version` it came from echoed back.
#[derive(Debug, Serialize)]
pub struct ShadowReport<'a> {
  pub current_config: &'a serde_json::Value,
  pub current_version: i32,
}

/// `POST <endpoint>/telemetry`, batch form.
#[derive(Debug, Serialize)]
pub struct TelemetryBatch<'a> {
  pub reports: &'a [TelemetryReading],
}

/// One reading in a batch. `age_secs` is how long before the send it was taken, the form that
/// needs no wall clock; the server clamps it to a day.
#[derive(Debug, Clone, Serialize)]
pub struct TelemetryReading {
  pub age_secs: u64,
  pub metrics: BTreeMap<String, String>,
}

/// Most keys one report may carry, and across one batch.
pub const MAX_TELEMETRY_KEYS: usize = 128;
pub const MAX_TELEMETRY_KEY_BYTES: usize = 128;
pub const MAX_TELEMETRY_VALUE_BYTES: usize = 1024;
pub const MAX_TELEMETRY_BATCH_READINGS: usize = 64;
pub const MAX_TELEMETRY_BATCH_BYTES: usize = 16 * 1024;
/// Readings older than this are clamped by the server, so holding them longer buys nothing.
pub const MAX_TELEMETRY_BACKDATE_SECS: u64 = 86_400;
/// `POST <endpoint>/logs` takes one opaque chunk up to this size.
pub const MAX_LOG_CHUNK_BYTES: usize = 16 * 1024;

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn shadow_decodes_the_documented_body() {
    let body = r#"{"target_version":1,"current_version":0,
      "target_config":"{\"telemetry_interval\":60}","current_config":"{}","updated_at":1784302765}"#;
    let shadow: Shadow = serde_json::from_str(body).unwrap();
    assert_eq!(shadow.target_version, 1);
    assert_eq!(shadow.current_version, 0);
    let target: serde_json::Value = serde_json::from_str(&shadow.target_config).unwrap();
    assert_eq!(target["telemetry_interval"], 60);
  }

  #[test]
  fn report_and_batch_encode_as_documented() {
    let config = serde_json::json!({"telemetry_interval": 60});
    let report = ShadowReport {
      current_config: &config,
      current_version: 1,
    };
    assert_eq!(
      serde_json::to_string(&report).unwrap(),
      r#"{"current_config":{"telemetry_interval":60},"current_version":1}"#
    );
    let reading = TelemetryReading {
      age_secs: 10,
      metrics: BTreeMap::from([("temp".to_string(), "21.5".to_string())]),
    };
    let batch = TelemetryBatch {
      reports: std::slice::from_ref(&reading),
    };
    assert_eq!(
      serde_json::to_string(&batch).unwrap(),
      r#"{"reports":[{"age_secs":10,"metrics":{"temp":"21.5"}}]}"#
    );
  }
}
