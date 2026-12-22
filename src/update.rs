//! Firmware updates for an A/B device, by files, so the daemon needs no privilege.
//!
//! pigeond downloads the target's image into `update_dir`, checks its size and sha256, and
//! writes an install request. A root unit installs the bundle and reboots; pigeond never does
//! either. After the reboot the kernel command line names the slot that booted: the other slot
//! means the new firmware runs, and pigeond creates the checked-in file once it has polled and
//! reported, which a root gate unit waits on before marking the slot good. The same slot after
//! an install that went through means the bootloader fell back: a rollback. The files and their
//! shapes are the contract with the installer and the gate:
//!
//! - `bundle.raucb`: the image, written as `bundle.raucb.part` and renamed once it checks out.
//! - `pending`: pigeond's own record of the install it asked for, written before the request.
//! - `install-request`: `{"version","size","sha256"}` of that bundle, for the installer.
//! - `install-result`: `{"ok":true}` or `{"ok":false,"error":"<short>"}`, from the installer.
//!
//! The size and sha256 check proves only that the download is the image the target names: both
//! values come from the backend that serves it. Whether a bundle may run is the installer's to
//! decide, by the bundle's signature, and it takes `bundle.raucb` by its fixed name, since
//! pigeond can write anything in `update_dir`, the request included. The root side also renames
//! the result into place, readable, before it removes the request, removes a request left from
//! before a boot, and marks a slot good only after the checked-in file appears.
//!
//! A requested install is waited on until the installer answers or the device reboots, with
//! no deadline: pigeond cannot tell a request nobody took from an install still writing the
//! slot, and giving that one up would leave the new slot no record to check in with. A reboot
//! settles a request nobody took as `install_interrupted`.
//!
//! `pending` and the state file cross builds: the slot that asked writes them, the build on the
//! other slot reads them after the reboot, and the first reads them back after a rollback. A
//! field may be added to either with a serde default, and none renamed or removed, or the
//! release that does it rolls back on every device.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::backoff::Failure;
use crate::client::{CallError, Client, DownloadError};
use crate::log;
use crate::state::{hex, write_atomic, FirmwareAttempt, SlotFirmware, State};
use crate::wire::Firmware;

const BUNDLE: &str = "bundle.raucb";
const BUNDLE_PART: &str = "bundle.raucb.part";
const PENDING: &str = "pending";
const REQUEST: &str = "install-request";
const RESULT: &str = "install-result";
/// Longest installer error kept for telemetry; the installer's own log has the rest.
const MAX_INSTALL_ERROR_BYTES: usize = 64;
/// Longest firmware version taken. Every reading carries it as `fw_version`.
const MAX_VERSION_BYTES: usize = 64;
/// Failed tries of one firmware target before it is given up: downloads that did not complete
/// and requests that vanished. A new `target_version` reopens them.
const TRY_BUDGET: u32 = 3;

/// Where an update stands, as the `update_state` telemetry key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateState {
  /// Nothing to do.
  Idle,
  /// The image is being fetched, or the fetch is waiting for a retry.
  Downloading,
  /// The install is requested, or the new slot booted and has not checked in yet.
  Installing,
  /// The installer finished; the reboot comes next.
  AwaitingReboot,
  /// The target's firmware runs and checked in.
  Confirmed,
  /// The bootloader went back to the old slot.
  RolledBack,
  /// The target was given up; `update_error` says why.
  Failed,
}

impl UpdateState {
  /// The telemetry value.
  pub fn as_str(self) -> &'static str {
    match self {
      UpdateState::Idle => "idle",
      UpdateState::Downloading => "downloading",
      UpdateState::Installing => "installing",
      UpdateState::AwaitingReboot => "awaiting_reboot",
      UpdateState::Confirmed => "confirmed",
      UpdateState::RolledBack => "rolled_back",
      UpdateState::Failed => "failed",
    }
  }
}

/// What `target_config.firmware` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
  /// No `firmware` key.
  None,
  /// A `firmware` key that is not `{version, size, sha256}`, or holds a value [`target`] refuses.
  Invalid,
  /// An image to run.
  Firmware(Firmware),
}

/// Reads `firmware` from a target config's text. A config that is not a JSON object names no
/// firmware here; the table apply refuses it on its own. A `size` of 0 and a `sha256` that is
/// not 64 lowercase hex digits are refused.
///
/// The backend takes any text as `version`, so the rule is set here: 1 to 64 printable ASCII
/// characters, no space and no slash. The version goes as it is into log lines, telemetry and
/// the installer's records, so the installer has to take the same set.
pub fn target(target_config: &str) -> Target {
  let Ok(value) = serde_json::from_str::<serde_json::Value>(target_config) else {
    return Target::None;
  };
  let Some(firmware) = value.get("firmware").filter(|f| !f.is_null()) else {
    return Target::None;
  };
  let Ok(firmware) = Firmware::deserialize(firmware) else {
    return Target::Invalid;
  };
  let lower_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
  let sha_ok = firmware.sha256.len() == 64 && firmware.sha256.bytes().all(lower_hex);
  let plain = |b: u8| b.is_ascii_graphic() && b != b'/';
  let version = &firmware.version;
  let version_ok = (1..=MAX_VERSION_BYTES).contains(&version.len()) && version.bytes().all(plain);
  if !version_ok || firmware.size == 0 || !sha_ok {
    return Target::Invalid;
  }
  Target::Firmware(firmware)
}

/// The running slot: `rauc.slot=<name>` on the kernel command line.
fn slot_from_cmdline(cmdline: &str) -> Option<String> {
  cmdline
    .split_whitespace()
    .find_map(|arg| arg.strip_prefix("rauc.slot="))
    .filter(|slot| !slot.is_empty())
    .map(str::to_string)
}

/// pigeond's record of the install it asked for. `boot_id` tells the boot that asked from the
/// one after it; `from_slot` tells a new slot from a fallback. The other slot's build reads it:
/// these fields stay as they are, and a new one needs `#[serde(default)]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
  #[serde(flatten)]
  firmware: Firmware,
  target_version: i32,
  from_slot: String,
  boot_id: String,
}

#[derive(Deserialize)]
struct InstallResult {
  ok: bool,
  error: Option<String>,
}

/// The update step of one daemon.
pub struct Updater {
  dir: PathBuf,
  checked_in_file: PathBuf,
  /// The slot this boot runs, read once: it cannot change under a running kernel.
  slot: Option<String>,
  /// The install asked for, as last read from `pending`.
  pending: Option<Pending>,
  /// `pending` is there and cannot be used. Said once, and no install is asked for meanwhile.
  bad_pending: bool,
  /// The new slot booted: check in once a poll and a report get through.
  checkin_due: bool,
  /// An install was settled: its files go once the state that records it is saved, so a power
  /// cut or a failed save in between leaves `pending` to settle it again.
  cleanup_due: bool,
  state: UpdateState,
  error: Option<String>,
}

impl Updater {
  /// An update step working in `dir`, reading the slot from `cmdline_file`.
  pub fn new(dir: PathBuf, cmdline_file: &Path, checked_in_file: PathBuf) -> Updater {
    let cmdline = std::fs::read_to_string(cmdline_file).unwrap_or_default();
    let slot = slot_from_cmdline(&cmdline);
    if slot.is_none() {
      log::warn("no rauc.slot on the kernel command line: firmware updates are off");
    }
    // What a restart cut off is never resumed: a download starts from the first byte.
    let _ = std::fs::remove_file(dir.join(BUNDLE_PART));
    Updater {
      dir,
      checked_in_file,
      slot,
      pending: None,
      bad_pending: false,
      checkin_due: false,
      cleanup_due: false,
      state: UpdateState::Idle,
      error: None,
    }
  }

  /// The slot this boot runs, when the command line names one.
  pub fn slot(&self) -> Option<&str> {
    self.slot.as_deref()
  }

  /// Where the update stands, and why it failed when it did.
  pub fn status(&self) -> (UpdateState, Option<&str>) {
    (self.state, self.error.as_deref())
  }

  /// Whether an install was asked for and is not settled, by the record on disk. Unlike the
  /// rest, known before the first round.
  pub fn install_pending(&self) -> bool {
    self.dir.join(PENDING).exists()
  }

  /// Whether a new slot is waiting to check in.
  pub fn checkin_due(&self) -> bool {
    self.checkin_due
  }

  /// The bundle the running slot came from, when known: a new slot not yet checked in runs the
  /// pending bundle, and otherwise the state file's record counts only for its own slot.
  pub fn running<'a>(&'a self, state: &'a State) -> Option<&'a Firmware> {
    let slot = self.slot.as_deref()?;
    if self.checkin_due {
      return self.pending.as_ref().map(|p| &p.firmware);
    }
    state
      .firmware
      .as_ref()
      .filter(|f| f.slot == slot)
      .map(|f| &f.firmware)
  }

  /// Reads the install files and settles a pending install against this boot. Returns whether
  /// `state` changed and needs saving. Runs every round, before the poll, since the installer
  /// works while the daemon runs and the boot after it may never reach the backend.
  pub fn settle(&mut self, state: &mut State, boot_id: &str) -> bool {
    // A boot that names no slot cannot tell a new slot from a fallback: the files wait.
    if self.slot.is_none() {
      return false;
    }
    let pending = match self.read_pending() {
      Ok(pending) => pending,
      Err(why) => {
        // The install this record would settle may be under way or just booted, so the lack
        // of a record is not read as a fallback.
        if !self.bad_pending {
          log::error(&log::line(&[
            "cannot use the pending install record: ",
            &why,
          ]));
        }
        self.bad_pending = true;
        self.pending = None;
        return false;
      }
    };
    self.bad_pending = false;
    let Some(pending) = pending else {
      self.pending = None;
      return self.fell_back(state);
    };
    let target_version = pending.target_version;
    // The request before the result: the installer writes the result before it removes the
    // request, so seeing neither is not an install still running.
    let requested = self.dir.join(REQUEST).exists();
    let result = self.read_result();
    if pending.boot_id == boot_id {
      match result {
        None if !requested => {
          // Cut off between writing pending and the request, or the installer took the request
          // and left no result: start the target over, on the budget a failed download spends.
          if self.spend(state, &pending.firmware, target_version, "install_lost") {
            return true;
          }
          log::warn(&log::line(&[
            "firmware ",
            &pending.firmware.version,
            " has no request and no result, starting over",
          ]));
          let _ = std::fs::remove_file(self.dir.join(PENDING));
          // Fetched again if the target still stands, and of no use if it was withdrawn.
          let _ = std::fs::remove_file(self.dir.join(BUNDLE));
          self.pending = None;
          return true;
        }
        None => self.set(UpdateState::Installing, None),
        Some(Ok(())) => {
          if self.state != UpdateState::AwaitingReboot {
            log::info(&log::line(&[
              "firmware ",
              &pending.firmware.version,
              " installed, waiting for the reboot",
            ]));
          }
          self.set(UpdateState::AwaitingReboot, None);
        }
        Some(Err(e)) => {
          self.fail(state, &pending.firmware, target_version, &install_error(&e));
          return true;
        }
      }
      self.pending = Some(pending);
      return false;
    }
    if self.slot.as_deref() != Some(pending.from_slot.as_str()) {
      // A failed install left this slot as it was, so booting it is not the target running.
      if let Some(Err(e)) = result {
        self.fail(state, &pending.firmware, target_version, &install_error(&e));
        return true;
      }
      // No result still counts: the installer reboots after a good install even when it could
      // not hand the result over. The new slot is recorded as running only once it checks in,
      // so a slot that never does leaves the state file as it was for the fallback to read.
      self.pending = Some(pending);
      self.checkin_due = true;
      self.set(UpdateState::Installing, None);
      return false;
    }
    // The slot that asked runs again after a reboot: the install did not take.
    let firmware = &pending.firmware;
    match result {
      Some(Ok(())) => self.fail(state, firmware, target_version, "rolled_back"),
      Some(Err(e)) => self.fail(state, firmware, target_version, &install_error(&e)),
      // A reboot the installer did not cause. The boot unit has removed the request, so
      // nothing will install it.
      None => self.fail(state, firmware, target_version, "install_interrupted"),
    }
    true
  }

  /// A slot checked in and then the other one booted: the check-in came after the gate's
  /// deadline, or the slot failed later, and the bootloader went back. The target that checked
  /// in is rolled back. Its slot's record stays, for a boot that returns to that slot.
  fn fell_back(&mut self, state: &mut State) -> bool {
    let Some(slot) = self.slot.as_deref() else {
      return false;
    };
    let (Some(other), Some(attempt)) = (&state.firmware, &state.firmware_attempt) else {
      return false;
    };
    if other.slot == slot || attempt.sha256 != other.firmware.sha256 || !attempt.checked_in {
      return false;
    }
    let (firmware, target_version) = (other.firmware.clone(), attempt.target_version);
    self.fail(state, &firmware, target_version, "rolled_back");
    true
  }

  /// After a poll and a report under a new slot: tells the gate unit the slot is good and
  /// records what it runs. Returns whether `state` changed.
  pub fn check_in(&mut self, state: &mut State) -> bool {
    let (Some(pending), Some(slot)) = (self.pending.take(), self.slot.clone()) else {
      self.checkin_due = false;
      return false;
    };
    if let Err(e) = touch(&self.checked_in_file) {
      log::error(&log::line(&[
        "cannot create the checked-in file: ",
        &e.kind().to_string(),
      ]));
      self.pending = Some(pending);
      return false;
    }
    self.checkin_due = false;
    log::info(&log::line(&[
      "firmware ",
      &pending.firmware.version,
      " is running on slot ",
      &slot,
      ", checked in",
    ]));
    // The attempt stays beside the slot's firmware, so a fallback after the check-in is read
    // as a rollback of this target rather than as firmware to fetch again.
    state.firmware_attempt = Some(FirmwareAttempt {
      sha256: pending.firmware.sha256.clone(),
      target_version: pending.target_version,
      failures: 0,
      error: None,
      checked_in: true,
    });
    state.firmware = Some(SlotFirmware {
      slot,
      firmware: pending.firmware,
    });
    self.cleanup_due = true;
    self.set(UpdateState::Confirmed, None);
    true
  }

  /// Acts on a firmware target the running slot does not run: downloads it, checks it and asks
  /// for the install, unless an install is under way or this target already failed. Returns
  /// whether `state` changed, and a failure to hold on.
  pub fn step(
    &mut self,
    client: &Client,
    firmware: &Firmware,
    target_version: i32,
    state: &mut State,
    boot_id: &str,
  ) -> (bool, Result<(), CallError>) {
    // Until the last install's outcome is saved its files stay, and a new request would be
    // removed with them.
    if self.pending.is_some() || self.cleanup_due {
      return (false, Ok(()));
    }
    // A request would overwrite the record of an install that may be under way.
    if self.bad_pending {
      self.set(UpdateState::Failed, Some("bad_pending".to_string()));
      return (false, Ok(()));
    }
    let attempt = state
      .firmware_attempt
      .as_ref()
      .filter(|a| a.sha256 == firmware.sha256 && a.target_version == target_version);
    if let Some(error) = attempt.and_then(|a| a.error.clone()) {
      self.set(given_up(&error), Some(error));
      return (false, Ok(()));
    }
    // Not saved as a failure: the next boot may name a slot again.
    let Some(from_slot) = self.slot.clone() else {
      self.set(UpdateState::Failed, Some("no_slot".to_string()));
      return (false, Ok(()));
    };
    let pending = Pending {
      firmware: firmware.clone(),
      target_version,
      from_slot,
      boot_id: boot_id.to_string(),
    };

    self.set(UpdateState::Downloading, None);
    log::info(&log::line(&[
      "downloading firmware ",
      &firmware.version,
      " (",
      &firmware.size.to_string(),
      " bytes)",
    ]));
    let fetched = self.download(client, firmware).and_then(|()| {
      self.request(&pending).map_err(|e| {
        let _ = std::fs::remove_file(self.dir.join(PENDING));
        Fetch::Disk(e.kind())
      })
    });
    if let Err(e) = fetched {
      return self.failed_try(client, firmware, target_version, state, e);
    }
    log::info(&log::line(&[
      "firmware ",
      &firmware.version,
      " checked, install requested",
    ]));
    // The install overwrites the other slot, so a record of what that slot ran is stale.
    let stale = state
      .firmware
      .as_ref()
      .is_some_and(|f| f.slot != pending.from_slot);
    if stale {
      state.firmware = None;
    }
    self.pending = Some(pending);
    self.set(UpdateState::Installing, None);
    (stale, Ok(()))
  }

  /// A try that ended without a request: gives the target up, holds without counting the try,
  /// or counts it. Returns what [`Updater::step`] does.
  fn failed_try(
    &mut self,
    client: &Client,
    firmware: &Firmware,
    target_version: i32,
    state: &mut State,
    error: Fetch,
  ) -> (bool, Result<(), CallError>) {
    let code = match error {
      Fetch::Mismatch(code) => {
        self.fail(state, firmware, target_version, code);
        return (true, Ok(()));
      }
      // The token or the rate limit: the backend's state, not this image's. Hold, unspent.
      Fetch::Call(e @ CallError::Retry(Failure::Auth | Failure::RateLimited(_))) => {
        return (false, Err(e));
      }
      Fetch::Call(CallError::Refused(_)) => "4xx",
      Fetch::Call(_) => client.last_failure().unwrap_or("network"),
      Fetch::Disk(kind) => {
        log::error(&log::line(&[
          "cannot write the firmware image or its request: ",
          &kind.to_string(),
        ]));
        // A full disk fails the next try the same way, after it fetched the whole image again.
        if kind == std::io::ErrorKind::StorageFull {
          self.fail(state, firmware, target_version, "no_space");
          return (true, Ok(()));
        }
        "disk"
      }
    };
    log::warn(&log::line(&[
      "firmware ",
      &firmware.version,
      " not downloaded: ",
      code,
    ]));
    // Given up: nothing is left to hold for.
    if self.spend(state, firmware, target_version, "download") {
      return (true, Ok(()));
    }
    self.set(UpdateState::Downloading, Some(code.to_string()));
    (true, Err(CallError::Retry(Failure::Download)))
  }

  /// A `firmware` key this step cannot read: nothing to fetch, and nothing reported as done.
  pub fn invalid(&mut self) {
    if self.pending.is_none() && !self.checkin_due {
      self.set(UpdateState::Failed, Some("bad_firmware".to_string()));
    }
  }

  /// Nothing to fetch: the target's firmware runs (`confirmed`), or it names none.
  pub fn rest(&mut self, confirmed: bool) {
    if self.pending.is_none() && !self.checkin_due {
      let state = if confirmed {
        UpdateState::Confirmed
      } else {
        UpdateState::Idle
      };
      self.set(state, None);
    }
  }

  fn download(&self, client: &Client, firmware: &Firmware) -> Result<(), Fetch> {
    // An old bundle is never needed again, and update_dir need hold only one image at a time.
    let _ = std::fs::remove_file(self.dir.join(BUNDLE));
    let part = self.dir.join(BUNDLE_PART);
    let file = std::fs::File::create(&part).map_err(|e| Fetch::Disk(e.kind()))?;
    let mut out = Hashing {
      file,
      sha: ring::digest::Context::new(&ring::digest::SHA256),
    };
    let fetched = client.download("/firmware", firmware.size, &mut out);
    let fetched = fetched.and_then(|()| {
      let synced = out.file.sync_all();
      synced.map_err(|e| DownloadError::Write(e.kind()))
    });
    if let Err(e) = fetched {
      let _ = std::fs::remove_file(&part);
      return Err(match e {
        DownloadError::Call(e) => Fetch::Call(e),
        DownloadError::Size => Fetch::Mismatch("size"),
        DownloadError::Write(kind) => Fetch::Disk(kind),
      });
    }
    if hex(out.sha.finish().as_ref()) != firmware.sha256 {
      let _ = std::fs::remove_file(&part);
      return Err(Fetch::Mismatch("sha256"));
    }
    std::fs::rename(&part, self.dir.join(BUNDLE)).map_err(|e| Fetch::Disk(e.kind()))
  }

  /// The pending record first, so a request is never seen without the record that settles it.
  /// An old result goes before it, or it would settle the new request before the installer
  /// runs; the directory sync in `write_atomic` makes the removal last too.
  fn request(&self, pending: &Pending) -> std::io::Result<()> {
    if let Err(e) = std::fs::remove_file(self.dir.join(RESULT)) {
      if e.kind() != std::io::ErrorKind::NotFound {
        return Err(e);
      }
    }
    let bytes = serde_json::to_vec(pending).map_err(std::io::Error::other)?;
    write_atomic(&self.dir.join(PENDING), &bytes)?;
    let bytes = serde_json::to_vec(&pending.firmware).map_err(std::io::Error::other)?;
    write_atomic(&self.dir.join(REQUEST), &bytes)
  }

  /// Reads `pending`. `Err` says why a record that is there cannot be used.
  fn read_pending(&self) -> Result<Option<Pending>, String> {
    let bytes = match std::fs::read(self.dir.join(PENDING)) {
      Ok(bytes) => bytes,
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
      Err(e) => return Err(e.kind().to_string()),
    };
    serde_json::from_slice(&bytes)
      .map(Some)
      .map_err(|_| "it does not parse".to_string())
  }

  /// A result that is there and cannot be read is a failed install, like one that does not
  /// parse: read as none, its request would look never written and be started over.
  fn read_result(&self) -> Option<Result<(), String>> {
    let bytes = match std::fs::read(self.dir.join(RESULT)) {
      Ok(bytes) => bytes,
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
      Err(_) => return Some(Err("bad_result".to_string())),
    };
    let Ok(result) = serde_json::from_slice::<InstallResult>(&bytes) else {
      return Some(Err("bad_result".to_string()));
    };
    if result.ok {
      return Some(Ok(()));
    }
    Some(Err(result.error.unwrap_or_else(|| "unknown".to_string())))
  }

  /// Counts a failed try of a target. Returns whether it was the last one the budget allows,
  /// which gives the target up with `code`.
  fn spend(
    &mut self,
    state: &mut State,
    firmware: &Firmware,
    target_version: i32,
    code: &str,
  ) -> bool {
    let attempt = state
      .firmware_attempt
      .as_ref()
      .filter(|a| a.sha256 == firmware.sha256 && a.target_version == target_version);
    let failures = attempt.map_or(0, |a| a.failures).saturating_add(1);
    // A give-up whose save failed is settled again with its files still there: it stays given
    // up, where a count from 0 would reopen the budget.
    let spent = attempt.is_some_and(|a| a.error.is_some());
    if spent || failures >= TRY_BUDGET {
      self.fail(state, firmware, target_version, code);
      return true;
    }
    state.firmware_attempt = Some(FirmwareAttempt {
      sha256: firmware.sha256.clone(),
      target_version,
      failures,
      error: None,
      checked_in: false,
    });
    false
  }

  /// Gives up a target: it is not tried again under the same `target_version`.
  fn fail(&mut self, state: &mut State, firmware: &Firmware, target_version: i32, code: &str) {
    if code == "rolled_back" {
      log::warn(&log::line(&[
        "firmware ",
        &firmware.version,
        " rolled back: the bootloader went back to the other slot",
      ]));
    } else {
      log::warn(&log::line(&[
        "firmware ",
        &firmware.version,
        " not installed: ",
        code,
      ]));
    }
    state.firmware_attempt = Some(FirmwareAttempt {
      sha256: firmware.sha256.clone(),
      target_version,
      failures: 0,
      error: Some(code.to_string()),
      checked_in: false,
    });
    self.pending = None;
    self.checkin_due = false;
    self.cleanup_due = true;
    self.set(given_up(code), Some(code.to_string()));
  }

  /// Called once the state file is saved: removes what a settled install leaves. The request
  /// belongs to the installer, which removes it.
  pub fn saved(&mut self) {
    if !self.cleanup_due {
      return;
    }
    self.cleanup_due = false;
    for name in [PENDING, RESULT, BUNDLE, BUNDLE_PART] {
      let _ = std::fs::remove_file(self.dir.join(name));
    }
  }

  fn set(&mut self, state: UpdateState, error: Option<String>) {
    self.state = state;
    self.error = error;
  }
}

enum Fetch {
  Call(CallError),
  /// The image is not the one the target names.
  Mismatch(&'static str),
  /// The image or the install request could not be written.
  Disk(std::io::ErrorKind),
}

/// Writes the image to disk and hashes it on the way, so it is read once.
struct Hashing {
  file: std::fs::File,
  sha: ring::digest::Context,
}

impl Write for Hashing {
  fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
    let n = self.file.write(buf)?;
    self.sha.update(&buf[..n]);
    Ok(n)
  }

  fn flush(&mut self) -> std::io::Result<()> {
    self.file.flush()
  }
}

/// The state of a target given up with `code`.
fn given_up(code: &str) -> UpdateState {
  if code == "rolled_back" {
    UpdateState::RolledBack
  } else {
    UpdateState::Failed
  }
}

/// `install:<error>`, cut to fit a telemetry value and kept to one plain line.
fn install_error(error: &str) -> String {
  let mut code = String::with_capacity(8 + MAX_INSTALL_ERROR_BYTES);
  code.push_str("install:");
  for c in error.chars().filter(|c| !c.is_control()) {
    if code.len() + c.len_utf8() > 8 + MAX_INSTALL_ERROR_BYTES {
      break;
    }
    code.push(c);
  }
  code
}

fn touch(path: &Path) -> std::io::Result<()> {
  if let Some(dir) = path.parent() {
    std::fs::create_dir_all(dir)?;
  }
  std::fs::File::create(path).map(|_| ())
}

#[cfg(test)]
mod tests {
  use super::*;

  const SHA: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

  #[test]
  fn reads_the_target_firmware() {
    let text = r#"{"firmware":{"version":"1.1","size":4,"sha256":"SHA"}}"#.replace("SHA", SHA);
    let Target::Firmware(f) = target(&text) else {
      panic!("no firmware in {text}");
    };
    assert_eq!((f.version.as_str(), f.size), ("1.1", 4));
    assert_eq!(target("{}"), Target::None);
    assert_eq!(target(r#"{"firmware":null}"#), Target::None);
    assert_eq!(target("not json"), Target::None);
    assert_eq!(target(r#"{"firmware":{"version":"1"}}"#), Target::Invalid);
    let upper = text.replace(SHA, &SHA.to_uppercase());
    assert_eq!(target(&upper), Target::Invalid);
    let empty = text.replace("\"size\":4", "\"size\":0");
    assert_eq!(target(&empty), Target::Invalid);
  }

  #[test]
  fn a_version_is_a_short_plain_label() {
    let with = |version: &str| {
      let firmware = serde_json::json!({"version": version, "size": 4, "sha256": SHA});
      target(&serde_json::json!({"firmware": firmware}).to_string())
    };
    for version in ["0.1.0+0", "v2_rc-1~b", &"1".repeat(64)] {
      assert!(matches!(with(version), Target::Firmware(_)), "{version}");
    }
    let forged = "1.1\n<3>token refused";
    for version in ["", "1.1 rc1", "1/1", forged, "1.1\u{e9}", &"1".repeat(65)] {
      assert_eq!(with(version), Target::Invalid, "{version:?}");
    }
  }

  #[test]
  fn reads_the_slot_from_the_command_line() {
    let line = "BOOT_IMAGE=/bzImage root=/dev/vda2 rauc.slot=B console=ttyS0\n";
    assert_eq!(slot_from_cmdline(line).as_deref(), Some("B"));
    assert_eq!(slot_from_cmdline("root=/dev/vda2 quiet"), None);
    assert_eq!(slot_from_cmdline("rauc.slot="), None);
  }

  #[test]
  fn sha256_is_hex_of_the_digest() {
    let digest = ring::digest::digest(&ring::digest::SHA256, b"test");
    assert_eq!(hex(digest.as_ref()), SHA);
  }

  #[test]
  fn a_failed_install_that_gives_no_reason_is_still_named() {
    let dir = crate::test_dir("update-result");
    let updater = Updater::new(dir.clone(), &dir.join("cmdline"), dir.join("checked-in"));
    std::fs::write(dir.join(RESULT), r#"{"ok":false}"#).unwrap();
    assert_eq!(updater.read_result(), Some(Err("unknown".to_string())));
    std::fs::write(dir.join(RESULT), r#"{"ok":true}"#).unwrap();
    assert_eq!(updater.read_result(), Some(Ok(())));
  }

  #[test]
  fn an_install_error_is_one_short_line() {
    assert_eq!(install_error("no space"), "install:no space");
    assert_eq!(install_error("a\nb"), "install:ab");
    let long = "x".repeat(200);
    assert_eq!(install_error(&long).len(), 8 + MAX_INSTALL_ERROR_BYTES);
  }
}
