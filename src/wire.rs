//! The device contract with dovecote, the PidgeIoT backend.
//!
//! Defined here rather than imported from the backend's `capsules` crate: capsules carries the
//! backend's AGPL licence and a lockfile that needs Rust 1.89, while this client must build on
//! older Yocto toolchains and ships inside other vendors' images. The paired definitions are
//! `capsules::PigeonShadow`, `PigeonShadowReportRequest`, `TelemetryBatch`, `FirmwareTarget`
//! and the `MAX_*` caps; the PidgeIoT repository's `docs/api.md` is the authority when the two
//! disagree.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `GET <endpoint>/shadow`. Both configs arrive as JSON strings holding JSON text, so each
/// needs a second parse; unknown fields are ignored so the backend can add to the response.
#[derive(Debug, Clone, Deserialize)]
pub struct Shadow {
  /// Version of `target_config`; moves only when the config changes.
  pub target_version: i32,
  /// The version the device last reported applying.
  pub current_version: i32,
  /// What the device should run, as JSON text.
  pub target_config: String,
  /// What the device last reported running, as JSON text.
  pub current_config: String,
}

/// `POST <endpoint>/shadow`: the config as applied, as a plain object, with the
/// `target_version` it came from echoed back.
#[derive(Debug, Serialize)]
pub struct ShadowReport<'a> {
  /// The config as applied.
  pub current_config: &'a serde_json::Value,
  /// The `target_version` applied.
  pub current_version: i32,
}

/// `target_config.firmware`: the image the pigeon should run, served at
/// `GET <endpoint>/firmware`. Reported back in `current_config.firmware` for the bundle the
/// running slot was installed from. Pairs with `capsules::FirmwareTarget`. Also written as the
/// install request, and kept in the update records both slots' builds read, where a field added
/// here needs a serde default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Firmware {
  /// The catalog's label for the image.
  pub version: String,
  /// Bytes in the image.
  pub size: u64,
  /// The image's sha256, 64 lowercase hex digits.
  pub sha256: String,
}

/// `POST <endpoint>/telemetry`, batch form.
#[derive(Debug, Serialize)]
pub struct TelemetryBatch<'a> {
  /// The readings, oldest first.
  pub reports: &'a [TelemetryReading],
}

/// One reading in a batch. `age_secs` is how long before the send it was taken, the form that
/// needs no wall clock; the server clamps it to a day.
#[derive(Debug, Clone, Serialize)]
pub struct TelemetryReading {
  /// Seconds between taking the reading and sending it.
  pub age_secs: u64,
  /// Key to value, both strings.
  pub metrics: BTreeMap<String, String>,
}

/// Most keys one report may carry, and across one batch.
pub const MAX_TELEMETRY_KEYS: usize = 128;
/// Longest key. The backend refuses the whole report over any of these caps.
pub const MAX_TELEMETRY_KEY_BYTES: usize = 128;
/// Longest value.
pub const MAX_TELEMETRY_VALUE_BYTES: usize = 1024;
/// Most readings in one batch.
pub const MAX_TELEMETRY_BATCH_READINGS: usize = 64;
/// Largest batch body.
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
