//! Telemetry: one reading per interval, buffered while the backend is unreachable and sent as
//! a batch with each reading's age, so an outage delays readings instead of losing them.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::wire::{
  TelemetryBatch, TelemetryReading, MAX_TELEMETRY_BACKDATE_SECS, MAX_TELEMETRY_BATCH_BYTES,
  MAX_TELEMETRY_BATCH_READINGS, MAX_TELEMETRY_KEYS, MAX_TELEMETRY_KEY_BYTES,
  MAX_TELEMETRY_VALUE_BYTES,
};

/// Most keys a health hook may add to one reading, leaving room for the daemon's own.
pub const MAX_HEALTH_KEYS: usize = 64;
/// Most bytes of keys and values a health hook may add to one reading. Half the batch cap, so
/// one reading always fits a batch with the daemon's own keys beside it.
pub const MAX_HEALTH_BYTES: usize = MAX_TELEMETRY_BATCH_BYTES / 2;

/// The hook for the sign's own health (brightness, light level, display state): whatever it
/// adds rides along with every reading, through [`merge_health`].
pub trait Health {
  /// Adds this round's health keys to `out`. Called once per reading; must not block for long.
  fn sample(&mut self, out: &mut BTreeMap<String, String>);
}

/// Adds a hook's keys to a reading: never over a key the daemon set, never past the per-key
/// caps (the backend would refuse the whole report), at most [`MAX_HEALTH_KEYS`] and
/// [`MAX_HEALTH_BYTES`]. Returns whether any of the hook's keys was left out.
pub fn merge_health(
  reading: &mut BTreeMap<String, String>,
  health: BTreeMap<String, String>,
) -> bool {
  let mut added = 0;
  let mut bytes = 0;
  let mut cut = false;
  for (key, value) in health {
    let size = key.len() + value.len();
    let fits = !key.is_empty()
      && key.len() <= MAX_TELEMETRY_KEY_BYTES
      && value.len() <= MAX_TELEMETRY_VALUE_BYTES
      && added < MAX_HEALTH_KEYS
      && bytes + size <= MAX_HEALTH_BYTES;
    if !fits {
      cut = true;
    } else if let std::collections::btree_map::Entry::Vacant(slot) = reading.entry(key) {
      slot.insert(value);
      added += 1;
      bytes += size;
    }
  }
  cut
}

/// No sign health.
pub struct NoHealth;

impl Health for NoHealth {
  fn sample(&mut self, _out: &mut BTreeMap<String, String>) {}
}

/// Most of the health file read each round. A file that is appended to rather than rewritten
/// would otherwise be read whole, however large it grew.
pub const MAX_HEALTH_FILE_BYTES: u64 = MAX_TELEMETRY_BATCH_BYTES as u64;

/// Reads `key=value` lines from a file the sign software (or a script) keeps current; `#`
/// starts a comment line. Only the first [`MAX_HEALTH_FILE_BYTES`] are read, up to the last
/// whole line.
pub struct FileHealth {
  /// The file to read.
  pub path: PathBuf,
}

impl Health for FileHealth {
  fn sample(&mut self, out: &mut BTreeMap<String, String>) {
    let mut bytes = Vec::new();
    let read = std::fs::File::open(&self.path)
      .and_then(|f| f.take(MAX_HEALTH_FILE_BYTES).read_to_end(&mut bytes));
    if read.is_err() {
      return;
    }
    if bytes.len() as u64 == MAX_HEALTH_FILE_BYTES {
      let whole = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
      bytes.truncate(whole);
    }
    let Ok(text) = String::from_utf8(bytes) else {
      return;
    };
    for line in text.lines() {
      let line = line.trim();
      if line.is_empty() || line.starts_with('#') {
        continue;
      }
      let Some((key, value)) = line.split_once('=') else {
        continue;
      };
      out.insert(key.trim().to_string(), value.trim().to_string());
    }
  }
}

/// Seconds since the kernel booted, from `/proc/uptime`.
pub fn uptime_secs() -> Option<u64> {
  let text = std::fs::read_to_string("/proc/uptime").ok()?;
  let first = text.split_whitespace().next()?;
  let whole = first.split('.').next()?;
  whole.parse().ok()
}

/// Readings taken but not yet accepted by the backend, oldest first.
#[derive(Default)]
pub struct Telemetry {
  pending: VecDeque<(Instant, BTreeMap<String, String>)>,
  last_sample: Option<Instant>,
}

impl Telemetry {
  /// Whether a reading is due at `now`.
  pub fn due(&self, now: Instant, interval: Duration) -> bool {
    self
      .last_sample
      .is_none_or(|t| now.saturating_duration_since(t) >= interval)
  }

  /// Buffers a reading, dropping the oldest past the batch cap.
  pub fn push(&mut self, now: Instant, metrics: BTreeMap<String, String>) {
    self.last_sample = Some(now);
    self.pending.push_back((now, metrics));
    while self.pending.len() > MAX_TELEMETRY_BATCH_READINGS {
      self.pending.pop_front();
    }
  }

  /// Readings waiting for the backend.
  pub fn pending(&self) -> usize {
    self.pending.len()
  }

  /// The batch body for everything pending, or `None` when nothing is. Readings past the
  /// server's backdate limit, or that would push the batch over its byte or key caps, are
  /// dropped oldest first: the newest readings matter most. A drop for the caps is logged.
  pub fn body(&mut self, now: Instant) -> Option<Vec<u8>> {
    let max_age = Duration::from_secs(MAX_TELEMETRY_BACKDATE_SECS);
    while self
      .pending
      .front()
      .is_some_and(|(t, _)| now.saturating_duration_since(*t) > max_age)
    {
      self.pending.pop_front();
    }
    loop {
      if self.pending.is_empty() {
        return None;
      }
      let keys: BTreeSet<&String> = self.pending.iter().flat_map(|(_, m)| m.keys()).collect();
      if keys.len() <= MAX_TELEMETRY_KEYS {
        let readings: Vec<TelemetryReading> = self
          .pending
          .iter()
          .map(|(t, m)| TelemetryReading {
            age_secs: now.saturating_duration_since(*t).as_secs(),
            metrics: m.clone(),
          })
          .collect();
        let bytes = serde_json::to_vec(&TelemetryBatch { reports: &readings }).ok()?;
        if bytes.len() <= MAX_TELEMETRY_BATCH_BYTES {
          return Some(bytes);
        }
      }
      self.pending.pop_front();
      crate::log::warn("telemetry reading dropped to fit the batch caps");
    }
  }

  /// Forgets the readings the last [`Telemetry::body`] carried, once the backend accepted them.
  pub fn sent(&mut self) {
    self.pending.clear();
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn reading(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
      .iter()
      .map(|(k, v)| (k.to_string(), v.to_string()))
      .collect()
  }

  #[test]
  fn batches_carry_each_readings_age() {
    let start = Instant::now();
    let mut t = Telemetry::default();
    let minute = Duration::from_secs(60);
    assert!(t.due(start, minute));
    t.push(start, reading(&[("uptime_s", "1")]));
    assert!(!t.due(start + Duration::from_secs(59), minute));
    assert!(t.due(start + minute, minute));
    t.push(start + minute, reading(&[("uptime_s", "61")]));
    let body = t.body(start + minute + Duration::from_secs(5)).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["reports"][0]["age_secs"], 65);
    assert_eq!(v["reports"][1]["age_secs"], 5);
    assert_eq!(v["reports"][1]["metrics"]["uptime_s"], "61");
    t.sent();
    assert_eq!(t.pending(), 0);
    assert!(t.body(start).is_none());
  }

  #[test]
  fn the_buffer_keeps_the_newest_sixty_four() {
    let start = Instant::now();
    let mut t = Telemetry::default();
    for i in 0..70u64 {
      t.push(
        start + Duration::from_secs(i),
        reading(&[("n", &i.to_string())]),
      );
    }
    assert_eq!(t.pending(), 64);
    let body = t.body(start + Duration::from_secs(70)).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["reports"][0]["metrics"]["n"], "6");
  }

  #[test]
  fn batches_stay_inside_the_byte_and_age_caps() {
    let start = Instant::now();
    let mut t = Telemetry::default();
    let big = "x".repeat(1000);
    for i in 0..30u64 {
      t.push(
        start + Duration::from_secs(i),
        reading(&[("a", &big), ("b", &big)]),
      );
    }
    let body = t.body(start + Duration::from_secs(30)).unwrap();
    assert!(body.len() <= MAX_TELEMETRY_BATCH_BYTES);
    assert!(t.pending() < 30);

    let mut old = Telemetry::default();
    old.push(start, reading(&[("a", "1")]));
    let day = Duration::from_secs(MAX_TELEMETRY_BACKDATE_SECS + 1);
    assert!(
      old.body(start + day).is_none(),
      "a reading the server would clamp is dropped"
    );
  }

  #[test]
  fn the_key_union_stays_under_the_cap() {
    let start = Instant::now();
    let mut t = Telemetry::default();
    for r in 0..3u64 {
      let keys: BTreeMap<String, String> = (0..60)
        .map(|k| (format!("r{r}k{k}"), "1".to_string()))
        .collect();
      t.push(start + Duration::from_secs(r), keys);
    }
    t.body(start + Duration::from_secs(3)).unwrap();
    assert_eq!(t.pending(), 2, "180 distinct keys: the oldest reading goes");
  }

  #[test]
  fn file_health_reads_key_value_lines() {
    let dir = crate::test_dir("health");
    let path = dir.join("health");
    let long = "k".repeat(200);
    let mut text = String::from("# sign health\nbrightness = 80\nlux=1200\nuptime_s=999\n");
    text.push_str(&long);
    text.push_str("=1\nno separator\n");
    std::fs::write(&path, text).unwrap();
    let mut health = BTreeMap::new();
    FileHealth { path: path.clone() }.sample(&mut health);
    assert_eq!(health["brightness"], "80");
    assert_eq!(health["lux"], "1200");
    assert_eq!(health.len(), 4);

    let mut out = reading(&[("uptime_s", "5")]);
    assert!(merge_health(&mut out, health), "the over-long key is a cut");
    assert_eq!(out["uptime_s"], "5", "the daemon's own key wins");
    assert_eq!(out.len(), 3, "the over-long key is left out");
    let mut grown = String::new();
    while grown.len() < 3 * MAX_HEALTH_FILE_BYTES as usize {
      grown.push_str("lux=1200\n");
    }
    std::fs::write(&path, grown).unwrap();
    let mut capped = BTreeMap::new();
    FileHealth { path: path.clone() }.sample(&mut capped);
    assert_eq!(capped["lux"], "1200", "a grown file is read up to the cap");

    let mut none = BTreeMap::new();
    FileHealth {
      path: dir.join("missing"),
    }
    .sample(&mut none);
    assert!(none.is_empty());
  }

  #[test]
  fn merge_stops_at_the_hook_cap() {
    let mut out = BTreeMap::new();
    let many = (0..100).map(|i| (i.to_string(), "1".to_string())).collect();
    assert!(merge_health(&mut out, many));
    assert_eq!(out.len(), MAX_HEALTH_KEYS);
  }

  #[test]
  fn a_large_hook_still_leaves_a_reading_that_sends() {
    let start = Instant::now();
    let mut out = reading(&[("uptime_s", "5")]);
    let big = "v".repeat(900);
    let hook = (0..20)
      .map(|i| (format!("hook{i:02}"), big.clone()))
      .collect();
    assert!(
      merge_health(&mut out, hook),
      "20 x 900 bytes is past the hook cap"
    );
    assert!(out.len() > 1 && out.len() < 21);
    let mut t = Telemetry::default();
    t.push(start, out);
    assert!(t.body(start).is_some(), "the cut reading fits one batch");

    let mut small = reading(&[]);
    assert!(!merge_health(&mut small, reading(&[("lux", "1200")])));
  }

  #[test]
  fn uptime_is_read_on_linux() {
    if std::path::Path::new("/proc/uptime").exists() {
      assert!(uptime_secs().is_some());
    }
  }
}
