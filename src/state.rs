//! What the daemon remembers across restarts, in one small JSON file.
//!
//! The shadow itself is the source of truth (apply whenever `target_version` differs from
//! `current_version`); this file is a cache on top of it. Losing it costs one re-apply, and
//! with firmware updates one install more: which bundle the slot runs and which target was
//! given up go with it.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use crate::wire::Firmware;

/// The state file's contents. Every field defaults, so a file from an older build still loads.
/// In `update_dir` both slots' builds share the file, so a field is never renamed or removed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
  /// The kernel boot id this state was written under. A different one means the sign rebooted
  /// (and reloaded its own config), not merely that the daemon restarted.
  pub boot_id: String,
  /// The `target_version` last applied cleanly, and a digest of its whole config: a reset
  /// backend can hand out a version number again with different content.
  pub applied_version: Option<i32>,
  /// Digest of the whole `target_config` text of `applied_version`.
  pub applied_digest: String,
  /// That text itself, so a sign that reboots while the backend is out of reach can be given
  /// its config back before the first poll. Empty when nothing was applied.
  pub applied_config: String,
  /// Digest of each table as last written, so an apply rewrites only the tables that changed.
  pub table_digests: BTreeMap<String, String>,
  /// `telemetry_interval` of the applied config, when it had one.
  pub interval_secs: Option<u64>,
  /// Failed applies of `attempt_version`, bounded by the apply budget.
  pub attempt_version: Option<i32>,
  /// How many applies of `attempt_version` failed through the config's own fault.
  pub attempts: u32,
  /// The bundle a slot was installed from, once it checked in. Kept with its slot: a device on
  /// the other slot does not claim it, and one that comes back to the slot does.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub firmware: Option<SlotFirmware>,
  /// The firmware target last tried, so a failed one is not tried again. Kept after a check-in,
  /// so a fallback to the other slot afterwards is read as a rollback of it.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub firmware_attempt: Option<FirmwareAttempt>,
}

/// A slot and the bundle it was installed from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SlotFirmware {
  /// `rauc.slot` from the kernel command line.
  pub slot: String,
  /// What it runs.
  pub firmware: Firmware,
}

/// Tries of one firmware target, named by its image and the `target_version` that carried it:
/// a new target reopens them, even for the same image.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FirmwareAttempt {
  /// The image's sha256.
  pub sha256: String,
  /// The `target_version` that named it.
  pub target_version: i32,
  /// Failed tries: downloads that did not complete and requests that vanished. The update step
  /// gives the target up at its budget.
  pub failures: u32,
  /// Why it was given up, when it was: never tried again under this target.
  pub error: Option<String>,
  /// Whether its slot checked in. A download waiting for its retry has no `error` either, so
  /// the lack of one does not say it.
  pub checked_in: bool,
}

impl State {
  /// Reads `path`. A missing or unreadable file is an empty state, which costs one re-apply
  /// and, where a firmware target is set, one more install of it.
  pub fn load(path: &Path) -> (State, Option<String>) {
    match std::fs::read(path) {
      Ok(bytes) => match serde_json::from_slice(&bytes) {
        Ok(state) => (state, None),
        Err(_) => (
          State::default(),
          Some("state file unreadable, starting fresh".to_string()),
        ),
      },
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => (State::default(), None),
      Err(e) => {
        let mut msg = String::with_capacity(48);
        msg.push_str("cannot read state file: ");
        msg.push_str(&e.kind().to_string());
        (State::default(), Some(msg))
      }
    }
  }

  /// Writes `path` with [`write_atomic`].
  pub fn save(&self, path: &Path) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(self).map_err(std::io::Error::other)?;
    write_atomic(path, &bytes)
  }
}

/// Writes `path` so a power cut leaves either the old file or the new one, and a reader never
/// sees half of it: a temporary file in the same directory, fsync, rename, fsync of the
/// directory.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
  let dir = path
    .parent()
    .filter(|d| !d.as_os_str().is_empty())
    .unwrap_or(Path::new("."));
  let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
  tmp_name.push(".tmp");
  let tmp = dir.join(tmp_name);
  {
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
  }
  std::fs::rename(&tmp, path)?;
  std::fs::File::open(dir)?.sync_all()
}

/// The kernel's boot id, or an empty string where `/proc` does not offer one.
pub fn boot_id() -> String {
  std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
    .map(|s| s.trim().to_string())
    .unwrap_or_default()
}

/// FNV-1a over `bytes`, as 16 hex digits. Stable across Rust releases, unlike `DefaultHasher`,
/// and only ever compared with itself, so a 64-bit non-cryptographic digest is enough.
pub fn digest(bytes: &[u8]) -> String {
  let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
  for &b in bytes {
    hash ^= u64::from(b);
    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
  }
  hex(&hash.to_be_bytes())
}

/// `bytes` as lowercase hex digits.
pub(crate) fn hex(bytes: &[u8]) -> String {
  const HEX: &[u8; 16] = b"0123456789abcdef";
  let mut out = String::with_capacity(bytes.len() * 2);
  for &b in bytes {
    out.push(HEX[usize::from(b >> 4)] as char);
    out.push(HEX[usize::from(b & 0xf)] as char);
  }
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  fn scratch(name: &str) -> std::path::PathBuf {
    crate::test_dir(&["state-", name].concat())
  }

  #[test]
  fn saves_and_loads_atomically() {
    let dir = scratch("roundtrip");
    let path = dir.join("state.json");
    let (empty, warning) = State::load(&path);
    assert_eq!(empty, State::default());
    assert!(warning.is_none());

    let state = State {
      boot_id: "b".to_string(),
      applied_version: Some(4),
      applied_digest: digest(b"{}"),
      applied_config: "{}".to_string(),
      table_digests: BTreeMap::from([("ipd_layout".to_string(), digest(b"[]"))]),
      interval_secs: Some(30),
      attempt_version: None,
      attempts: 0,
      firmware: None,
      firmware_attempt: None,
    };
    state.save(&path).unwrap();
    assert_eq!(State::load(&path).0, state);
    assert!(!dir.join("state.json.tmp").exists());
  }

  #[test]
  fn a_corrupt_file_is_a_fresh_start() {
    let dir = scratch("corrupt");
    let path = dir.join("state.json");
    std::fs::write(&path, b"{not json").unwrap();
    let (state, warning) = State::load(&path);
    assert_eq!(state, State::default());
    assert!(warning.is_some());
  }

  #[test]
  fn a_firmware_record_short_of_a_field_still_loads() {
    let dir = scratch("short-record");
    let path = dir.join("state.json");
    let text = r#"{"firmware_attempt":{"sha256":"x","target_version":2},"firmware":{"slot":"B"}}"#;
    std::fs::write(&path, text).unwrap();
    let (state, warning) = State::load(&path);
    assert!(warning.is_none());
    let attempt = state.firmware_attempt.unwrap();
    assert_eq!((attempt.failures, attempt.checked_in), (0, false));
    assert_eq!(state.firmware.unwrap().slot, "B");
  }

  #[test]
  fn digest_is_fnv1a() {
    assert_eq!(digest(b""), "cbf29ce484222325");
    assert_eq!(digest(b"a"), "af63dc4c8601ec8c");
  }

  #[test]
  fn boot_id_is_read_on_linux() {
    if Path::new("/proc/sys/kernel/random/boot_id").exists() {
      assert_eq!(boot_id().len(), 36);
    }
  }
}
