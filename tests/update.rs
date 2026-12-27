//! The firmware update step against the mock backend, with the root installer and the reboots
//! played by the test: download, check, request, boot into the new slot, check in, roll back.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{scratch, update_agent, MockDovecote, MockRedis, TOKEN};
use pigeond::agent::Agent;
use pigeond::apply::{Apply, NoopApply, RedisApply};

const FIRMWARE: &str = "/device/pigeons/pigeon-under-test/firmware";
const SHADOW: &str = "/device/pigeons/pigeon-under-test/shadow";
const TELEMETRY: &str = "/device/pigeons/pigeon-under-test/telemetry";

/// A bundle's bytes, different for each version.
fn image(version: &str) -> Vec<u8> {
  let mut bytes = Vec::with_capacity(40_000);
  while bytes.len() < 40_000 {
    bytes.extend_from_slice(version.as_bytes());
    bytes.push(b'.');
  }
  bytes
}

fn sha256(bytes: &[u8]) -> String {
  const HEX: &[u8; 16] = b"0123456789abcdef";
  let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
  let mut out = String::with_capacity(64);
  for &b in digest.as_ref() {
    out.push(HEX[usize::from(b >> 4)] as char);
    out.push(HEX[usize::from(b & 0xf)] as char);
  }
  out
}

fn firmware(version: &str, size: usize, sha: &str) -> serde_json::Value {
  serde_json::json!({"version": version, "size": size, "sha256": sha})
}

/// Points the pigeon at `bytes` as firmware `version`, with `extra` keys in the target.
fn target(dovecote: &MockDovecote, version: &str, bytes: &[u8], extra: serde_json::Value) {
  let mut config = extra;
  config["firmware"] = firmware(version, bytes.len(), &sha256(bytes));
  let mut p = dovecote.pigeon.lock().unwrap();
  p.image = bytes.to_vec();
  p.put_target(&config.to_string());
}

/// The root installer: takes the request, says how it went, removes the request.
fn install(dir: &Path, ok: bool) {
  let data = dir.join("data");
  let request: serde_json::Value =
    serde_json::from_slice(&std::fs::read(data.join("install-request")).unwrap()).unwrap();
  let bundle = std::fs::read(data.join("bundle.raucb")).unwrap();
  assert_eq!(sha256(&bundle), request["sha256"]);
  assert_eq!(bundle.len() as u64, request["size"].as_u64().unwrap());
  let result = if ok {
    r#"{"ok":true}"#
  } else {
    r#"{"ok":false,"error":"Failed to verify bundle"}"#
  };
  std::fs::write(data.join("install-result"), result).unwrap();
  std::fs::remove_file(data.join("install-request")).unwrap();
}

/// Ticks far enough apart that every one takes a telemetry reading.
struct Clock(Instant, u64);

impl Clock {
  fn new() -> Clock {
    Clock(Instant::now(), 0)
  }

  fn tick(&mut self, agent: &mut Agent) -> Duration {
    self.1 += 3600;
    agent.tick(self.0 + Duration::from_secs(self.1))
  }
}

/// The newest telemetry reading the backend got.
fn metrics(dovecote: &MockDovecote) -> serde_json::Value {
  let p = dovecote.pigeon.lock().unwrap();
  let posts = p.requests_to("POST", TELEMETRY);
  let batch: serde_json::Value = serde_json::from_slice(&posts.last().unwrap().body).unwrap();
  batch["reports"].as_array().unwrap().last().unwrap()["metrics"].clone()
}

fn downloads(dovecote: &MockDovecote) -> usize {
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .requests_to("GET", FIRMWARE)
    .len()
}

/// Reports the backend got.
fn reports(dovecote: &MockDovecote) -> usize {
  let p = dovecote.pigeon.lock().unwrap();
  p.requests_to("POST", SHADOW).len()
}

/// (target_version, current_version, current_config) as the backend holds them.
fn shadow(dovecote: &MockDovecote) -> (i32, i32, serde_json::Value) {
  let p = dovecote.pigeon.lock().unwrap();
  let current = serde_json::from_str(&p.current_config).unwrap();
  (p.target_version, p.current_version, current)
}

fn noop() -> Box<dyn Apply> {
  Box::new(NoopApply)
}

#[test]
fn a_good_image_is_downloaded_checked_and_requested() {
  let dir = scratch("update-good");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  assert!(agent.last_ok);

  let data = dir.join("data");
  assert_eq!(std::fs::read(data.join("bundle.raucb")).unwrap(), bytes);
  assert!(!data.join("bundle.raucb.part").exists());
  let request: serde_json::Value =
    serde_json::from_slice(&std::fs::read(data.join("install-request")).unwrap()).unwrap();
  assert_eq!(request, firmware("1.1", bytes.len(), &sha256(&bytes)));
  let pending: serde_json::Value =
    serde_json::from_slice(&std::fs::read(data.join("pending")).unwrap()).unwrap();
  assert_eq!(pending["from_slot"], "A");
  assert_eq!(pending["target_version"], 2);
  assert!(
    data.join("state.json").exists(),
    "the state lives in update_dir"
  );

  let get = &dovecote.pigeon.lock().unwrap().requests_to("GET", FIRMWARE)[0];
  assert!(!get.headers.contains_key("range"), "one whole-object GET");
  assert_eq!(get.headers["authorization"], ["Bearer ", TOKEN].concat());

  let (target_version, current_version, current) = shadow(&dovecote);
  assert_eq!(target_version, 2);
  assert_eq!(
    current_version, 0,
    "held below the target until the image runs"
  );
  assert!(current.get("firmware").is_none());
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "installing");
  assert_eq!(m["fw_version"], "unknown");
  assert_eq!(m["fw_slot"], "A");

  // The installer has not run yet: nothing more is fetched or requested.
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 1);
  install(&dir, true);
  clock.tick(&mut agent);
  assert_eq!(metrics(&dovecote)["update_state"], "awaiting_reboot");
  assert_eq!(downloads(&dovecote), 1);
}

#[test]
fn a_wrong_size_is_refused_and_not_tried_again() {
  let dir = scratch("update-size");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  {
    let mut p = dovecote.pigeon.lock().unwrap();
    p.image = bytes.clone();
    let config = serde_json::json!({"firmware": firmware("1.1", bytes.len() + 1, &sha256(&bytes))});
    p.put_target(&config.to_string());
  }
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert_eq!(downloads(&dovecote), 1);
  let data = dir.join("data");
  assert!(!data.join("install-request").exists());
  assert!(!data.join("bundle.raucb").exists());
  assert!(!data.join("bundle.raucb.part").exists());
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "size");
  assert_eq!(shadow(&dovecote).1, 0);
}

#[test]
fn a_wrong_hash_is_refused_and_not_tried_again() {
  let dir = scratch("update-hash");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  {
    let mut p = dovecote.pigeon.lock().unwrap();
    p.image = bytes.clone();
    let other = sha256(b"another image");
    let config = serde_json::json!({"firmware": firmware("1.1", bytes.len(), &other)});
    p.put_target(&config.to_string());
  }
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 1);
  assert!(!dir.join("data").join("install-request").exists());
  assert!(!dir.join("data").join("bundle.raucb").exists());
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "sha256");
  assert_eq!(shadow(&dovecote).1, 0);
}

#[test]
fn a_network_failure_backs_off_and_retries_within_the_budget() {
  let dir = scratch("update-network");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("GET", "/firmware", 503, None);
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  let hold = clock.tick(&mut agent);
  assert!(!agent.last_ok);
  assert!(hold >= Duration::from_secs(60) && hold <= Duration::from_secs(90));
  assert!(!dir.join("data").join("install-request").exists());

  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert_eq!(downloads(&dovecote), 2);
  assert!(dir.join("data").join("install-request").exists());
  assert_eq!(metrics(&dovecote)["update_state"], "installing");
}

#[test]
fn a_download_cut_off_mid_body_is_retried_not_given_up() {
  let dir = scratch("update-cut");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  dovecote.pigeon.lock().unwrap().image_cut = Some(bytes.len() / 2);
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  assert!(!agent.last_ok);
  let data = dir.join("data");
  assert!(!data.join("bundle.raucb.part").exists());
  assert!(!data.join("install-request").exists());

  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert_eq!(downloads(&dovecote), 2);
  assert_eq!(std::fs::read(data.join("bundle.raucb")).unwrap(), bytes);
  // The held round's reading arrives with this one's: a failure of the link, not of the image.
  let p = dovecote.pigeon.lock().unwrap();
  let batch: serde_json::Value =
    serde_json::from_slice(&p.requests_to("POST", TELEMETRY)[0].body).unwrap();
  let held = &batch["reports"][0]["metrics"];
  assert_eq!(held["update_state"], "downloading");
  assert_eq!(held["update_error"], "network");
}

#[test]
fn a_download_that_keeps_failing_is_given_up() {
  let dir = scratch("update-network-budget");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  {
    let mut p = dovecote.pigeon.lock().unwrap();
    for _ in 0..3 {
      p.force("GET", "/firmware", 502, None);
    }
  }
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  // The poll backoff's two holds fit in 23 s. An outage that short must not spend every try.
  let first = clock.tick(&mut agent);
  let second = clock.tick(&mut agent);
  assert!(first >= Duration::from_secs(60), "{first:?}");
  assert!(second >= Duration::from_secs(120), "{second:?}");
  clock.tick(&mut agent);
  assert!(agent.last_ok, "given up: nothing to hold for");
  assert_eq!(downloads(&dovecote), 3);
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "download");
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 3);
}

#[test]
fn a_disk_failure_is_retried_within_the_budget() {
  let dir = scratch("update-disk");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  // The image cannot be created: a directory has its name.
  let part = dir.join("data").join("bundle.raucb.part");
  std::fs::create_dir(&part).unwrap();
  let hold = clock.tick(&mut agent);
  assert!(!agent.last_ok);
  assert!(hold >= Duration::from_secs(60), "{hold:?}");

  std::fs::remove_dir(&part).unwrap();
  clock.tick(&mut agent);
  assert!(dir.join("data").join("install-request").exists());
  // The held round's reading arrives with this one's.
  let p = dovecote.pigeon.lock().unwrap();
  let batch: serde_json::Value =
    serde_json::from_slice(&p.requests_to("POST", TELEMETRY)[0].body).unwrap();
  assert_eq!(batch["reports"][0]["metrics"]["update_error"], "disk");
  assert_eq!(batch["reports"][1]["metrics"]["update_state"], "installing");
}

#[test]
fn a_full_disk_gives_the_target_up_at_once() {
  let dir = scratch("update-no-space");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  // Every write to /dev/full fails for lack of space.
  let part = dir.join("data").join("bundle.raucb.part");
  std::os::unix::fs::symlink("/dev/full", &part).unwrap();
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 1);
  assert!(part.symlink_metadata().is_err());
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "no_space");
}

/// Failed tries counted against the target, as the state file would hold them.
fn failures(agent: &Agent) -> Option<u32> {
  agent.state.firmware_attempt.as_ref().map(|a| a.failures)
}

#[test]
fn a_401_or_a_429_on_the_image_holds_without_spending_a_try() {
  let dir = scratch("update-unspent");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  {
    let mut p = dovecote.pigeon.lock().unwrap();
    for status in [429, 401, 429, 401] {
      p.force("GET", "/firmware", status, None);
    }
  }
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  // One refusal more than the budget has tries.
  for _ in 0..4 {
    clock.tick(&mut agent);
    assert!(!agent.last_ok);
    assert_eq!(failures(&agent), None);
  }
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert_eq!(downloads(&dovecote), 5);
  assert!(dir.join("data").join("install-request").exists());
}

#[test]
fn a_restart_between_failed_downloads_does_not_reopen_the_budget() {
  let dir = scratch("update-budget-restarts");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  {
    let mut p = dovecote.pigeon.lock().unwrap();
    for _ in 0..3 {
      p.force("GET", "/firmware", 502, None);
    }
  }
  // A daemon restarted after every try has only the state file to count with.
  for tries in 1..=3 {
    update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
    assert_eq!(downloads(&dovecote), tries);
  }
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  assert_eq!(
    downloads(&dovecote),
    3,
    "the backend serves it again by then"
  );
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "download");
}

#[test]
fn a_disk_failure_that_stays_is_given_up() {
  let dir = scratch("update-disk-budget");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  std::fs::create_dir(dir.join("data").join("bundle.raucb.part")).unwrap();
  clock.tick(&mut agent);
  assert_eq!(failures(&agent), Some(1));
  clock.tick(&mut agent);
  assert_eq!(failures(&agent), Some(2));
  clock.tick(&mut agent);
  assert!(agent.last_ok, "given up: nothing to hold for");
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "download");
}

#[test]
fn a_new_target_version_reopens_the_download_budget() {
  let dir = scratch("update-budget-reopened");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  {
    let mut p = dovecote.pigeon.lock().unwrap();
    for _ in 0..4 {
      p.force("GET", "/firmware", 502, None);
    }
  }
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert_eq!(failures(&agent), Some(2));

  // One try left, and the same image comes under a new target_version.
  target(
    &dovecote,
    "1.1",
    &bytes,
    serde_json::json!({"firmware_repush": 1}),
  );
  clock.tick(&mut agent);
  assert_eq!(failures(&agent), Some(1));
  clock.tick(&mut agent);
  assert_eq!(failures(&agent), Some(2));
  assert!(!agent.last_ok, "still held for the third try");
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert_eq!(downloads(&dovecote), 5);
  assert!(dir.join("data").join("install-request").exists());
}

#[test]
fn a_start_over_spends_the_budget_a_failed_download_spends() {
  let dir = scratch("update-budget-shared");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("GET", "/firmware", 502, None);
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  assert_eq!(failures(&agent), Some(1));
  clock.tick(&mut agent);
  // The installer takes two requests and leaves no result for either.
  let request = dir.join("data").join("install-request");
  std::fs::remove_file(&request).unwrap();
  clock.tick(&mut agent);
  assert_eq!(failures(&agent), Some(2));
  std::fs::remove_file(&request).unwrap();
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 3);
  assert!(!request.exists());
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "install_lost");
}

#[test]
fn a_firmware_key_that_names_no_image_fails_and_is_not_claimed() {
  let dir = scratch("update-bad-firmware");
  let dovecote = MockDovecote::start(TOKEN);
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"firmware":{"version":"1.1"}}"#);
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert_eq!(downloads(&dovecote), 0);
  let (target_version, current_version, _) = shadow(&dovecote);
  assert!(current_version < target_version);
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "bad_firmware");
}

#[test]
fn the_new_slot_checks_in_and_reports_the_target() {
  let dir = scratch("update-checkin");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  let mut clock = Clock::new();
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  install(&dir, true);

  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert!(dir.join("run").join("checked-in").exists());
  let (target_version, current_version, current) = shadow(&dovecote);
  assert_eq!(current_version, target_version);
  assert_eq!(
    current["firmware"],
    firmware("1.1", bytes.len(), &sha256(&bytes))
  );
  let data = dir.join("data");
  for name in ["pending", "install-result", "bundle.raucb"] {
    assert!(!data.join(name).exists(), "{name} left behind");
  }
  let m = metrics(&dovecote);
  assert_eq!(m["fw_version"], "1.1");
  assert_eq!(m["fw_slot"], "B");
  assert_eq!(m["update_state"], "confirmed");

  // A restart under the same boot is in sync: no report, no download.
  let posts = reports(&dovecote);
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  clock.tick(&mut agent);
  assert_eq!(reports(&dovecote), posts);
  assert_eq!(downloads(&dovecote), 1);
}

#[test]
fn a_check_in_that_failed_is_retried_with_its_own_report() {
  let dir = scratch("update-checkin-retry");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  install(&dir, true);

  // The report lands, but the checked-in file cannot be made: its directory is a file.
  std::fs::write(dir.join("run"), b"").unwrap();
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  clock.tick(&mut agent);
  let (target_version, current_version, _) = shadow(&dovecote);
  assert_eq!(current_version, target_version);
  assert!(dir.join("data").join("pending").exists());

  // In sync with nothing to apply, the check-in still needs a report that gets through.
  std::fs::remove_file(dir.join("run")).unwrap();
  let posts = reports(&dovecote);
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  clock.tick(&mut agent);
  assert!(dir.join("run").join("checked-in").exists());
  assert_eq!(reports(&dovecote), posts + 1);
  assert_eq!(metrics(&dovecote)["update_state"], "confirmed");
}

/// 1.1 installed into slot B and checked in, the backend at its version.
fn on_1_1(dir: &Path, dovecote: &MockDovecote) -> Vec<u8> {
  let bytes = image("1.1");
  target(dovecote, "1.1", &bytes, serde_json::json!({}));
  update_agent(dir, dovecote, noop(), "boot-1", "A").tick(Instant::now());
  install(dir, true);
  update_agent(dir, dovecote, noop(), "boot-2", "B").tick(Instant::now());
  std::fs::remove_file(dir.join("run").join("checked-in")).unwrap();
  bytes
}

#[test]
fn a_rollback_is_reported_behind_and_not_tried_again() {
  let dir = scratch("update-rollback");
  let dovecote = MockDovecote::start(TOKEN);
  let old = on_1_1(&dir, &dovecote);
  let (_, version_1_1, _) = shadow(&dovecote);

  let broken = image("1.2");
  target(&dovecote, "1.2", &broken, serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-3", "B");
  clock.tick(&mut agent);
  assert_eq!(metrics(&dovecote)["update_state"], "installing");
  install(&dir, true);

  // 1.2 boots slot A but never reaches the backend, so it never checks in.
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("GET", "/shadow", 503, None);
  let mut broken_boot = update_agent(&dir, &dovecote, noop(), "boot-4", "A");
  broken_boot.tick(Instant::now());
  assert!(!dir.join("run").join("checked-in").exists());

  // The gate reboots and the bootloader goes back to B.
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-5", "B");
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  let (target_version, current_version, current) = shadow(&dovecote);
  assert_eq!(current_version, version_1_1, "still 1.1's version");
  assert!(
    current_version < target_version,
    "the dashboard reads Behind"
  );
  assert_eq!(
    current["firmware"],
    firmware("1.1", old.len(), &sha256(&old))
  );
  let m = metrics(&dovecote);
  assert_eq!(m["fw_version"], "1.1");
  assert_eq!(m["fw_slot"], "B");
  assert_eq!(m["update_state"], "rolled_back");
  assert_eq!(m["update_error"], "rolled_back");
  assert_eq!(downloads(&dovecote), 2, "1.2 is not fetched again");
  assert!(!dir.join("data").join("pending").exists());
}

#[test]
fn a_failed_install_is_not_tried_again_and_a_new_target_reopens_it() {
  let dir = scratch("update-reopen");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  install(&dir, false);
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "install:Failed to verify bundle");
  assert_eq!(downloads(&dovecote), 1);

  // The dashboard's re-push: the same image under a new target_version.
  target(
    &dovecote,
    "1.1",
    &bytes,
    serde_json::json!({"firmware_repush": 1}),
  );
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 2);
  assert!(dir.join("data").join("install-request").exists());
  assert_eq!(metrics(&dovecote)["update_state"], "installing");
}

#[test]
fn tables_apply_at_once_and_the_version_waits_for_the_firmware() {
  let dir = scratch("update-tables");
  let dovecote = MockDovecote::start(TOKEN);
  let redis = MockRedis::tcp();
  let redis_apply = || -> Box<dyn Apply> {
    Box::new(RedisApply {
      addr: redis.addr.clone(),
      notify_channel: None,
    })
  };
  let bytes = image("1.1");
  target(
    &dovecote,
    "1.1",
    &bytes,
    serde_json::json!({"telemetry_interval": 30, "ipd_layout": {"rows": 2}}),
  );
  let mut agent = update_agent(&dir, &dovecote, redis_apply(), "boot-1", "A");
  let wait = agent.tick(Instant::now());
  assert_eq!(wait, Duration::from_secs(30));
  assert_eq!(redis.names(), ["MULTI", "SET", "EXEC"]);
  assert_eq!(
    redis.log.lock().unwrap().store["ipd_layout"],
    r#"{"rows":2}"#
  );
  let (target_version, current_version, current) = shadow(&dovecote);
  assert_eq!(current_version, 0);
  assert_eq!(
    current,
    serde_json::json!({"telemetry_interval": 30, "ipd_layout": {"rows": 2}})
  );

  // Polls while the install runs neither rewrite the tables nor report again.
  redis.clear();
  let posts = reports(&dovecote);
  agent.tick(Instant::now());
  assert!(redis.names().is_empty());
  assert_eq!(reports(&dovecote), posts);

  install(&dir, true);
  let mut agent = update_agent(&dir, &dovecote, redis_apply(), "boot-2", "B");
  agent.tick(Instant::now());
  assert_eq!(
    redis.names(),
    ["MULTI", "SET", "EXEC"],
    "rewritten after the boot"
  );
  let (_, current_version, current) = shadow(&dovecote);
  assert_eq!(current_version, target_version);
  assert_eq!(current["ipd_layout"]["rows"], 2);
  assert_eq!(current["firmware"]["version"], "1.1");
  assert!(dir.join("run").join("checked-in").exists());
}

#[test]
fn a_target_with_no_firmware_applies_as_before() {
  let dir = scratch("update-no-firmware");
  let dovecote = MockDovecote::start(TOKEN);
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"ipd_layout":{"rows":3}}"#);
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  let (target_version, current_version, current) = shadow(&dovecote);
  assert_eq!(current_version, target_version);
  assert_eq!(current, serde_json::json!({"ipd_layout": {"rows": 3}}));
  assert_eq!(downloads(&dovecote), 0);
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "idle");
  assert_eq!(m["fw_version"], "unknown");
  assert!(!dir.join("data").join("install-request").exists());
}

/// Makes the state file unwritable for a while: its temporary name is taken by a directory.
fn block_saves(dir: &Path) -> std::path::PathBuf {
  let blocker = dir.join("data").join("state.json.tmp");
  std::fs::create_dir_all(&blocker).unwrap();
  blocker
}

#[test]
fn a_rollback_whose_save_fails_is_settled_again_not_retried() {
  let dir = scratch("update-rollback-unsaved");
  let dovecote = MockDovecote::start(TOKEN);
  on_1_1(&dir, &dovecote);
  let broken = image("1.2");
  target(&dovecote, "1.2", &broken, serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-3", "B").tick(Instant::now());
  install(&dir, true);

  // Back on B after 1.2 never checked in, and the state file cannot be written this boot.
  let blocker = block_saves(&dir);
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("GET", "/shadow", 503, None);
  update_agent(&dir, &dovecote, noop(), "boot-5", "B").tick(Instant::now());
  assert!(
    dir.join("data").join("pending").exists(),
    "kept until the rollback is saved"
  );
  std::fs::remove_dir(&blocker).unwrap();

  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-6", "B");
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 2, "1.2 is not fetched again");
  let data = dir.join("data");
  assert!(!data.join("install-request").exists());
  assert!(!data.join("pending").exists());
  assert_eq!(metrics(&dovecote)["update_state"], "rolled_back");
}

#[test]
fn a_check_in_whose_save_fails_is_settled_again_not_installed_twice() {
  let dir = scratch("update-checkin-unsaved");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  install(&dir, true);

  let blocker = block_saves(&dir);
  update_agent(&dir, &dovecote, noop(), "boot-2", "B").tick(Instant::now());
  assert!(dir.join("run").join("checked-in").exists());
  assert!(
    dir.join("data").join("pending").exists(),
    "kept until the check-in is saved"
  );
  std::fs::remove_dir(&blocker).unwrap();

  // A power cut, and B boots again as the good slot.
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-3", "B");
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 1, "1.1 is not fetched while it runs");
  let data = dir.join("data");
  assert!(!data.join("install-request").exists());
  assert!(!data.join("pending").exists());
  let m = metrics(&dovecote);
  assert_eq!(m["fw_version"], "1.1");
  assert_eq!(m["update_state"], "confirmed");
  let (target_version, current_version, _) = shadow(&dovecote);
  assert_eq!(current_version, target_version);
}

#[test]
fn an_old_install_result_does_not_settle_a_new_request() {
  let dir = scratch("update-old-result");
  std::fs::create_dir_all(dir.join("data")).unwrap();
  std::fs::write(
    dir.join("data").join("install-result"),
    r#"{"ok":false,"error":"old"}"#,
  )
  .unwrap();
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  let data = dir.join("data");
  assert!(!data.join("install-result").exists());
  assert!(data.join("install-request").exists());
  assert_eq!(std::fs::read(data.join("bundle.raucb")).unwrap(), bytes);
  assert_eq!(metrics(&dovecote)["update_state"], "installing");

  install(&dir, true);
  clock.tick(&mut agent);
  assert_eq!(metrics(&dovecote)["update_state"], "awaiting_reboot");
}

#[test]
fn the_pending_record_is_written_before_the_request() {
  let dir = scratch("update-order-pending");
  let data = dir.join("data");
  // The record cannot be written: a directory has its temporary name.
  std::fs::create_dir_all(data.join("pending.tmp")).unwrap();
  std::fs::write(data.join("install-result"), r#"{"ok":true}"#).unwrap();
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  assert!(!agent.last_ok);
  assert_eq!(failures(&agent), Some(1));
  assert!(
    !data.join("install-request").exists(),
    "no request without its record"
  );
  assert!(
    !data.join("install-result").exists(),
    "an old result goes before either"
  );

  std::fs::remove_dir(data.join("pending.tmp")).unwrap();
  clock.tick(&mut agent);
  assert!(data.join("install-request").exists());
  // The held round's reading arrives with this one's.
  let p = dovecote.pigeon.lock().unwrap();
  let batch: serde_json::Value =
    serde_json::from_slice(&p.requests_to("POST", TELEMETRY)[0].body).unwrap();
  assert_eq!(batch["reports"][0]["metrics"]["update_error"], "disk");
}

#[test]
fn a_request_that_cannot_be_written_leaves_no_pending_record() {
  let dir = scratch("update-order-request");
  let data = dir.join("data");
  std::fs::create_dir_all(data.join("install-request.tmp")).unwrap();
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  assert!(!agent.last_ok);
  assert!(!data.join("pending").exists());

  std::fs::remove_dir(data.join("install-request.tmp")).unwrap();
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert_eq!(downloads(&dovecote), 2);
  assert!(data.join("install-request").exists());
  assert_eq!(
    failures(&agent),
    Some(1),
    "one failed try, not a lost request too"
  );
}

#[test]
fn nothing_is_requested_while_the_last_outcome_is_unsaved() {
  let dir = scratch("update-outcome-unsaved");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  install(&dir, false);

  // The failure cannot be saved, and a re-push arrives. The save that comes later removes the
  // failed install's files, and would take a request written before it along.
  let blocker = block_saves(&dir);
  target(
    &dovecote,
    "1.1",
    &bytes,
    serde_json::json!({"firmware_repush": 1}),
  );
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 1);
  let data = dir.join("data");
  assert!(!data.join("install-request").exists());

  std::fs::remove_dir(&blocker).unwrap();
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 2);
  assert!(data.join("pending").exists());
  assert!(data.join("install-request").exists());
  assert_eq!(metrics(&dovecote)["update_state"], "installing");
}

#[test]
fn a_failed_install_read_after_a_reboot_keeps_its_reason() {
  let dir = scratch("update-failed-then-reboot");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  // The installer refuses the bundle, and the device reboots before pigeond reads the result.
  install(&dir, false);

  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "A");
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 1);
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "install:Failed to verify bundle");
}

#[test]
fn an_install_result_that_does_not_parse_is_a_failed_install() {
  let dir = scratch("update-result-garbled");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  let data = dir.join("data");
  std::fs::remove_file(data.join("install-request")).unwrap();
  std::fs::write(data.join("install-result"), b"{\"ok\":tr").unwrap();
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 1, "not started over");
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "install:bad_result");
}

#[test]
fn a_target_that_moves_while_a_request_waits_is_taken_after_the_check_in() {
  let dir = scratch("update-target-moves");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  target(&dovecote, "1.2", &image("1.2"), serde_json::json!({}));
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 1, "the request stands");
  install(&dir, true);

  // 1.1 boots, checks in, and only then asks for 1.2.
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  clock.tick(&mut agent);
  assert!(dir.join("run").join("checked-in").exists());
  assert_eq!(downloads(&dovecote), 2);
  let request: serde_json::Value =
    serde_json::from_slice(&std::fs::read(dir.join("data").join("install-request")).unwrap())
      .unwrap();
  assert_eq!(request["version"], "1.2");
  let (target_version, current_version, current) = shadow(&dovecote);
  assert!(current_version < target_version);
  assert_eq!(current["firmware"]["version"], "1.1");
  let m = metrics(&dovecote);
  assert_eq!(m["fw_version"], "1.1");
  assert_eq!(m["update_state"], "installing");
}

#[test]
fn a_request_cut_off_before_it_was_written_starts_the_target_over() {
  let dir = scratch("update-no-request");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  // A restart between writing pending and writing the request, in the same boot.
  std::fs::remove_file(dir.join("data").join("install-request")).unwrap();

  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 2);
  assert!(dir.join("data").join("install-request").exists());
  assert_eq!(metrics(&dovecote)["update_state"], "installing");
  install(&dir, true);
  clock.tick(&mut agent);
  assert_eq!(metrics(&dovecote)["update_state"], "awaiting_reboot");
}

#[test]
fn a_target_withdrawn_before_its_start_over_leaves_no_bundle() {
  let dir = scratch("update-no-request-withdrawn");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  let data = dir.join("data");
  std::fs::remove_file(data.join("install-request")).unwrap();
  dovecote.pigeon.lock().unwrap().put_target("{}");

  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 1);
  assert!(!data.join("pending").exists());
  assert!(!data.join("bundle.raucb").exists());
  assert_eq!(metrics(&dovecote)["update_state"], "idle");
}

#[test]
fn a_partial_download_left_by_a_restart_is_removed() {
  let dir = scratch("update-part-left");
  let dovecote = MockDovecote::start(TOKEN);
  let part = dir.join("data").join("bundle.raucb.part");
  std::fs::create_dir_all(dir.join("data")).unwrap();
  std::fs::write(&part, b"half an image").unwrap();
  update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  assert!(!part.exists());
}

#[test]
fn a_late_check_in_then_a_fallback_is_a_rollback() {
  let dir = scratch("update-late-checkin");
  let dovecote = MockDovecote::start(TOKEN);
  on_1_1(&dir, &dovecote);
  let broken = image("1.2");
  target(&dovecote, "1.2", &broken, serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-3", "B").tick(Instant::now());
  install(&dir, true);

  // 1.2 checks in after the gate's deadline: the gate reboots anyway and the bootloader goes
  // back to B.
  update_agent(&dir, &dovecote, noop(), "boot-4", "A").tick(Instant::now());
  assert!(dir.join("run").join("checked-in").exists());
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-5", "B");
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert_eq!(downloads(&dovecote), 2, "1.2 is not fetched again");
  assert!(!dir.join("data").join("install-request").exists());
  let (target_version, current_version, current) = shadow(&dovecote);
  assert!(
    current_version < target_version,
    "the dashboard reads Behind"
  );
  assert!(current.get("firmware").is_none(), "1.2 is not claimed");
  let m = metrics(&dovecote);
  assert_eq!(m["fw_version"], "unknown");
  assert_eq!(m["fw_slot"], "B");
  assert_eq!(m["update_state"], "rolled_back");
  assert_eq!(m["update_error"], "rolled_back");

  // The dashboard's re-push still reopens it.
  target(
    &dovecote,
    "1.2",
    &broken,
    serde_json::json!({"firmware_repush": 1}),
  );
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 3);
  assert!(dir.join("data").join("install-request").exists());
}

#[test]
fn an_install_cut_off_by_a_reboot_is_given_up() {
  let dir = scratch("update-interrupted");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());

  // A reboot the installer did not cause. The boot unit removes a request left from before it,
  // so pigeond gives the install up whether or not the request is still there.
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "A");
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 1);
  let data = dir.join("data");
  assert!(!data.join("pending").exists());
  assert!(!data.join("bundle.raucb").exists());
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "install_interrupted");
}

#[test]
fn a_refused_download_is_named_4xx() {
  let dir = scratch("update-404");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  // No image stored: the firmware route answers 404.
  dovecote.pigeon.lock().unwrap().image.clear();
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  // The readings of the two held rounds arrive with the third's.
  for _ in 0..3 {
    clock.tick(&mut agent);
  }
  let p = dovecote.pigeon.lock().unwrap();
  let posts = p.requests_to("POST", TELEMETRY);
  let batch: serde_json::Value = serde_json::from_slice(&posts.last().unwrap().body).unwrap();
  let errors: Vec<&str> = batch["reports"]
    .as_array()
    .unwrap()
    .iter()
    .filter_map(|r| r["metrics"]["update_error"].as_str())
    .collect();
  assert_eq!(errors, ["4xx", "4xx", "download"]);
}

#[test]
fn a_boot_that_names_no_slot_leaves_a_pending_install_alone() {
  let dir = scratch("update-no-slot");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = image("1.1");
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  install(&dir, true);

  // A rescue boot: no rauc.slot on the command line.
  let reported = reports(&dovecote);
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "");
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert_eq!(reports(&dovecote), reported, "nothing is reported");
  assert!(agent.state.firmware_attempt.is_none(), "nothing is saved");
  let data = dir.join("data");
  for name in ["pending", "install-result", "bundle.raucb"] {
    assert!(data.join(name).exists(), "{name} removed");
  }
  assert!(!dir.join("run").join("checked-in").exists());
  assert_eq!(downloads(&dovecote), 1);
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "no_slot");

  // The new slot boots after it and still checks in.
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-3", "B");
  clock.tick(&mut agent);
  assert!(dir.join("run").join("checked-in").exists());
  assert_eq!(metrics(&dovecote)["update_state"], "confirmed");
}

#[test]
fn a_return_to_the_slot_that_checked_in_reads_done_again() {
  let dir = scratch("update-return");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = on_1_1(&dir, &dovecote);

  // One boot of B is reset before the gate marks it, so the bootloader tries A once.
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-3", "A");
  clock.tick(&mut agent);
  let (target_version, current_version, _) = shadow(&dovecote);
  assert!(current_version < target_version);
  let m = metrics(&dovecote);
  assert_eq!(m["fw_version"], "unknown");
  assert_eq!(m["update_state"], "rolled_back");

  // B boots again and still runs 1.1.
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-4", "B");
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  let (target_version, current_version, current) = shadow(&dovecote);
  assert_eq!(current_version, target_version);
  assert_eq!(
    current["firmware"],
    firmware("1.1", bytes.len(), &sha256(&bytes))
  );
  let m = metrics(&dovecote);
  assert_eq!(m["fw_version"], "1.1");
  assert_eq!(m["update_state"], "confirmed");
  assert_eq!(m["update_error"], "none", "the rollback's error is cleared");
  assert_eq!(downloads(&dovecote), 1, "1.1 is not fetched while it runs");
}

#[test]
fn a_failed_download_is_not_read_as_a_rollback() {
  let dir = scratch("update-retry-not-rollback");
  let dovecote = MockDovecote::start(TOKEN);
  let bytes = on_1_1(&dir, &dovecote);
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-3", "A");
  clock.tick(&mut agent);
  assert_eq!(metrics(&dovecote)["update_state"], "rolled_back");

  // A re-push of 1.1 from A, the image B's record still names, and its first download fails.
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("GET", "/firmware", 503, None);
  target(
    &dovecote,
    "1.1",
    &bytes,
    serde_json::json!({"firmware_repush": 1}),
  );
  clock.tick(&mut agent);
  assert!(!agent.last_ok);
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert_eq!(downloads(&dovecote), 3);
  assert!(dir.join("data").join("install-request").exists());
  assert_eq!(metrics(&dovecote)["update_state"], "installing");
  let state = std::fs::read(dir.join("data").join("state.json")).unwrap();
  let state: serde_json::Value = serde_json::from_slice(&state).unwrap();
  assert!(
    state.get("firmware").is_none(),
    "the install overwrites B, so its record goes"
  );
}

#[test]
fn a_slot_change_after_a_failed_install_is_not_a_check_in() {
  let dir = scratch("update-failed-then-other-slot");
  let dovecote = MockDovecote::start(TOKEN);
  on_1_1(&dir, &dovecote);
  target(&dovecote, "1.2", &image("1.2"), serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-3", "B").tick(Instant::now());
  // The installer refuses 1.2, and a reset boots A before pigeond reads the result.
  install(&dir, false);

  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-4", "A");
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert!(!dir.join("run").join("checked-in").exists());
  let (target_version, current_version, current) = shadow(&dovecote);
  assert!(current_version < target_version);
  assert_ne!(current["firmware"]["version"], "1.2", "1.2 is not claimed");
  let m = metrics(&dovecote);
  assert_eq!(m["fw_version"], "unknown");
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "install:Failed to verify bundle");
  assert_eq!(downloads(&dovecote), 2, "1.2 is not fetched again");
}

#[test]
fn a_new_slot_checks_in_when_the_install_left_no_result() {
  let dir = scratch("update-no-result");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  // The installer could not hand its result over: it removes the request and reboots anyway.
  std::fs::remove_file(dir.join("data").join("install-request")).unwrap();

  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  clock.tick(&mut agent);
  assert!(dir.join("run").join("checked-in").exists());
  let m = metrics(&dovecote);
  assert_eq!(m["fw_version"], "1.1");
  assert_eq!(m["update_state"], "confirmed");
}

#[test]
fn a_request_that_keeps_vanishing_is_given_up() {
  let dir = scratch("update-lost");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  // An installer that takes every request and leaves no result.
  let request = dir.join("data").join("install-request");
  for _ in 0..3 {
    std::fs::remove_file(&request).unwrap();
    clock.tick(&mut agent);
  }
  assert_eq!(downloads(&dovecote), 3);
  assert!(!request.exists());
  assert!(!dir.join("data").join("pending").exists());
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "install_lost");
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 3);
}

#[test]
fn a_restart_between_start_overs_does_not_reopen_the_budget() {
  let dir = scratch("update-lost-restarts");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  // A daemon restarted after every lost request has only the state file to count with.
  let request = dir.join("data").join("install-request");
  for _ in 0..3 {
    std::fs::remove_file(&request).unwrap();
    update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  }
  assert_eq!(downloads(&dovecote), 3);
  assert!(!request.exists());
}

#[test]
fn a_give_up_whose_save_fails_is_settled_again_not_retried() {
  let dir = scratch("update-lost-unsaved");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  let request = dir.join("data").join("install-request");
  for _ in 0..2 {
    std::fs::remove_file(&request).unwrap();
    clock.tick(&mut agent);
  }
  // The third loss spends the budget, and the state file cannot be written that round.
  std::fs::remove_file(&request).unwrap();
  let blocker = block_saves(&dir);
  clock.tick(&mut agent);
  assert!(
    dir.join("data").join("pending").exists(),
    "kept until the give-up is saved"
  );
  std::fs::remove_dir(&blocker).unwrap();

  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 3, "1.1 is not fetched again");
  assert!(!request.exists());
  assert!(!dir.join("data").join("pending").exists());
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "install_lost");
}

#[test]
fn an_install_result_that_cannot_be_read_is_a_failed_install() {
  let dir = scratch("update-result-unreadable");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  // The installer takes the request and leaves a result pigeond cannot read: a directory.
  let data = dir.join("data");
  std::fs::remove_file(data.join("install-request")).unwrap();
  std::fs::create_dir(data.join("install-result")).unwrap();
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert_eq!(downloads(&dovecote), 1, "not started over");
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "install:bad_result");
}

#[test]
fn a_pending_record_that_does_not_parse_is_kept_and_nothing_is_installed() {
  let dir = scratch("update-bad-pending");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  clock.tick(&mut agent);
  let pending = dir.join("data").join("pending");
  std::fs::write(&pending, b"{not json").unwrap();

  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert_eq!(downloads(&dovecote), 1, "no second download over it");
  assert_eq!(std::fs::read(&pending).unwrap(), b"{not json");
  assert!(agent.state.firmware_attempt.is_none());
  let m = metrics(&dovecote);
  assert_eq!(m["update_state"], "failed");
  assert_eq!(m["update_error"], "bad_pending");

  // The other slot cannot tell what it runs, so it does not check in.
  install(&dir, true);
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  clock.tick(&mut agent);
  assert!(!dir.join("run").join("checked-in").exists());
  assert_eq!(downloads(&dovecote), 1);
  assert_eq!(metrics(&dovecote)["update_error"], "bad_pending");
}

#[test]
fn a_report_that_fails_blocks_the_check_in() {
  let dir = scratch("update-report-fails");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  install(&dir, true);

  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("POST", "/shadow", 503, None);
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  clock.tick(&mut agent);
  assert!(!agent.last_ok);
  assert!(!dir.join("run").join("checked-in").exists());
  assert!(dir.join("data").join("pending").exists());

  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert!(dir.join("run").join("checked-in").exists());
  assert_eq!(metrics(&dovecote)["update_state"], "confirmed");
}

#[test]
fn a_check_in_waits_for_its_own_report() {
  let dir = scratch("update-own-report-fails");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  install(&dir, true);

  // The round's report lands but the file cannot be made, so the daemon after a restart is in
  // sync and has only the check-in's own report to send.
  std::fs::write(dir.join("run"), b"").unwrap();
  update_agent(&dir, &dovecote, noop(), "boot-2", "B").tick(Instant::now());
  std::fs::remove_file(dir.join("run")).unwrap();
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("POST", "/shadow", 503, None);
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  clock.tick(&mut agent);
  assert!(!agent.last_ok);
  assert!(!dir.join("run").join("checked-in").exists());

  let reported = reports(&dovecote);
  clock.tick(&mut agent);
  assert!(agent.last_ok);
  assert_eq!(reports(&dovecote), reported + 1, "sent again");
  assert!(dir.join("run").join("checked-in").exists());
}

#[test]
fn a_rate_limited_report_still_checks_in_and_holds() {
  let dir = scratch("update-report-429");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  install(&dir, true);

  // An account over its allowance: the poll is answered, the report is not taken.
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("POST", "/shadow", 429, Some("42"));
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  let hold = clock.tick(&mut agent);
  assert!(!agent.last_ok);
  assert!(hold >= Duration::from_secs(42) && hold <= Duration::from_secs(63));
  assert!(dir.join("run").join("checked-in").exists());
  let (target_version, current_version, _) = shadow(&dovecote);
  assert!(current_version < target_version, "the report did not land");

  clock.tick(&mut agent);
  assert!(agent.last_ok);
  let (target_version, current_version, current) = shadow(&dovecote);
  assert_eq!(current_version, target_version);
  assert_eq!(current["firmware"]["version"], "1.1");
  assert_eq!(metrics(&dovecote)["update_state"], "confirmed");
}

#[test]
fn a_rate_limited_retry_of_the_report_still_checks_in() {
  let dir = scratch("update-report-retry-429");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  install(&dir, true);

  {
    let mut p = dovecote.pigeon.lock().unwrap();
    p.force("POST", "/shadow", 503, None);
    p.force("POST", "/shadow", 429, Some("42"));
  }
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  clock.tick(&mut agent);
  assert!(!dir.join("run").join("checked-in").exists());

  // The apply is saved, so this round only sends the report again.
  clock.tick(&mut agent);
  assert!(!agent.last_ok);
  assert!(dir.join("run").join("checked-in").exists());
}

#[test]
fn a_rate_limited_own_report_still_checks_in() {
  let dir = scratch("update-own-report-429");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  install(&dir, true);

  // In sync after a restart, so the check-in's own report is the only one sent.
  std::fs::write(dir.join("run"), b"").unwrap();
  update_agent(&dir, &dovecote, noop(), "boot-2", "B").tick(Instant::now());
  std::fs::remove_file(dir.join("run")).unwrap();
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("POST", "/shadow", 429, Some("42"));
  let reported = reports(&dovecote);
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  clock.tick(&mut agent);
  assert!(!agent.last_ok);
  assert_eq!(reports(&dovecote), reported + 1);
  assert!(dir.join("run").join("checked-in").exists());
}

#[test]
fn a_check_in_that_cannot_make_its_file_is_retried_without_a_report() {
  let dir = scratch("update-checkin-file");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  install(&dir, true);

  // The checked-in file's directory is a file.
  std::fs::write(dir.join("run"), b"").unwrap();
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  clock.tick(&mut agent);
  let reported = reports(&dovecote);
  clock.tick(&mut agent);
  clock.tick(&mut agent);
  assert_eq!(
    reports(&dovecote),
    reported,
    "one report is enough for this run"
  );
  assert_eq!(metrics(&dovecote)["update_state"], "installing");

  std::fs::remove_file(dir.join("run")).unwrap();
  clock.tick(&mut agent);
  assert!(dir.join("run").join("checked-in").exists());
  assert_eq!(reports(&dovecote), reported);
  assert_eq!(metrics(&dovecote)["update_state"], "confirmed");
}

#[test]
fn a_pending_install_is_known_before_the_first_round() {
  let dir = scratch("update-pending-at-start");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &image("1.1"), serde_json::json!({}));
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-1", "A");
  assert!(!agent.install_pending());
  agent.tick(Instant::now());
  install(&dir, true);

  // The new slot starts with it, which is what lets its first round skip the start delay.
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  assert!(agent.install_pending());
  agent.tick(Instant::now());
  assert!(dir.join("run").join("checked-in").exists());
  assert!(!agent.install_pending());
}

/// `pending` and the state file as this version writes them for `image("1.1")`, byte for byte.
/// The build on the other slot has to read this text, so keys may be added to it and none
/// renamed or removed.
const PENDING_TEXT: &str = concat!(
  r#"{"version":"1.1","size":40000,"#,
  r#""sha256":"e21999b4192163ad29ffaf2d1d96a4e3858c9f2735cdf9805f75f7891ee86101","#,
  r#""target_version":2,"from_slot":"A","boot_id":"boot-1"}"#
);
const STATE_TEXT: &str = concat!(
  r#"{"boot_id":"boot-1","applied_version":2,"applied_digest":"3a10986548854bab","#,
  r#""applied_config":"{\"firmware\":{"#,
  r#"\"sha256\":\"e21999b4192163ad29ffaf2d1d96a4e3858c9f2735cdf9805f75f7891ee86101\","#,
  r#"\"size\":40000,\"version\":\"1.1\"}}","#,
  r#""table_digests":{},"interval_secs":null,"attempt_version":null,"attempts":0}"#
);

#[test]
fn the_other_slot_reads_the_records_this_version_writes() {
  let bytes = image("1.1");
  let sha = sha256(&bytes);
  let dir = scratch("update-records-written");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  update_agent(&dir, &dovecote, noop(), "boot-1", "A").tick(Instant::now());
  let read = |dir: &Path, name: &str| std::fs::read_to_string(dir.join("data").join(name)).unwrap();
  assert_eq!(read(&dir, "pending"), PENDING_TEXT);
  assert_eq!(read(&dir, "state.json"), STATE_TEXT);

  // The new slot starts from that text alone.
  let dir = scratch("update-records-read");
  let dovecote = MockDovecote::start(TOKEN);
  target(&dovecote, "1.1", &bytes, serde_json::json!({}));
  let data = dir.join("data");
  std::fs::create_dir_all(&data).unwrap();
  std::fs::write(data.join("pending"), PENDING_TEXT).unwrap();
  std::fs::write(data.join("state.json"), STATE_TEXT).unwrap();
  std::fs::write(data.join("install-result"), r#"{"ok":true}"#).unwrap();
  let mut clock = Clock::new();
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-2", "B");
  clock.tick(&mut agent);
  assert!(dir.join("run").join("checked-in").exists());
  assert_eq!(metrics(&dovecote)["fw_version"], "1.1");
  let state: serde_json::Value = serde_json::from_str(&read(&dir, "state.json")).unwrap();
  assert_eq!(
    state["firmware"],
    serde_json::json!({"slot": "B", "firmware": firmware("1.1", bytes.len(), &sha)})
  );
  assert_eq!(
    state["firmware_attempt"],
    serde_json::json!({"sha256": sha, "target_version": 2, "failures": 0, "error": null,
      "checked_in": true})
  );

  // And the slot that asked reads the check-in back when the bootloader returns to it.
  let mut agent = update_agent(&dir, &dovecote, noop(), "boot-3", "A");
  clock.tick(&mut agent);
  assert_eq!(metrics(&dovecote)["update_state"], "rolled_back");
}
