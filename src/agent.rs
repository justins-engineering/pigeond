//! One round of the daemon's loop: poll the shadow, apply a new target, report it back, act on
//! a firmware target, then send telemetry and the daemon's own log.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::apply::{plan, Apply, ApplyError, Table};
use crate::backoff::{Backoff, Failure, Rng};
use crate::client::{CallError, Client};
use crate::config::{self, Config};
use crate::log;
use crate::state::{digest, State};
use crate::telemetry::{merge_health, uptime_secs, FileHealth, Health, NoHealth, Telemetry};
use crate::update::{self, Target, Updater};
use crate::wire::{Shadow, ShadowReport};

/// Failed applies of one `target_version` before the daemon stops trying it. A new version
/// reopens the budget, the same rule the Zephyr library's FOTA attempt budget follows.
pub const APPLY_BUDGET: u32 = 3;

/// What the last apply did, for telemetry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyStatus {
  /// Nothing applied since the daemon started.
  None,
  /// The last apply landed.
  Ok,
  /// The last apply failed, with its `apply_error` code.
  Error(String),
}

/// What a poll calls for, decided from the shadow and the state file alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
  /// In sync: nothing to write or report.
  Nothing,
  /// Write the target.
  Apply {
    /// Rewrite every table, not only the changed ones.
    full: bool,
    /// Echo the version back afterwards.
    report: bool,
  },
  /// Already applied, but the report-back did not land.
  ReportOnly,
  /// The apply budget for this version is spent.
  Blocked,
}

/// The version a report claims. The target's own once the firmware it names runs, or when it
/// names none; until then the backend's copy, which stays below the target, or 0 when that copy
/// already claims the target (an older client echoed it, or a slot reported and then fell
/// back). So the dashboard reads "Behind" for as long as the old firmware runs.
pub fn report_version(shadow: &Shadow, firmware_done: bool) -> i32 {
  if firmware_done {
    return shadow.target_version;
  }
  if shadow.current_version < shadow.target_version {
    return shadow.current_version;
  }
  0
}

/// Whether the shadow's target is the one last applied: its version and its content, since a
/// reset backend can hand out a version number again.
fn target_applied(shadow: &Shadow, state: &State) -> bool {
  state.applied_version == Some(shadow.target_version)
    && state.applied_digest == digest(shadow.target_config.as_bytes())
}

/// The apply rule. The shadow decides: a `target_version` that differs from `current_version`
/// in either direction (a reset backend counts down) is applied. The state file only saves
/// work: a version already applied under this boot is just reported. After a reboot a target
/// whose sign reloads its own config at boot is written again even when in sync.
///
/// `firmware_done` says whether the firmware the target names runs (true when it names none).
/// Until it does, the version reported is held below the target ([`report_version`]), so in
/// sync means the backend holds that version and this target's tables are applied.
pub fn decide(
  shadow: &Shadow,
  state: &State,
  boot_id: &str,
  reapply_after_boot: bool,
  firmware_done: bool,
) -> Action {
  let new_boot = state.boot_id != boot_id;
  let version = shadow.target_version;
  let spent = state.attempt_version == Some(version) && state.attempts >= APPLY_BUDGET;
  let applied = target_applied(shadow, state);
  let claim = report_version(shadow, firmware_done);
  if shadow.current_version == claim && (claim == version || applied) {
    return match (new_boot && reapply_after_boot, spent) {
      (false, _) => Action::Nothing,
      (true, true) => Action::Blocked,
      (true, false) => Action::Apply {
        full: true,
        report: false,
      },
    };
  }
  if applied && !new_boot {
    return Action::ReportOnly;
  }
  if spent {
    return Action::Blocked;
  }
  Action::Apply {
    full: new_boot,
    report: true,
  }
}

/// The daemon.
pub struct Agent {
  /// The configuration file it was started with.
  pub config: Config,
  client: Client,
  apply: Box<dyn Apply>,
  /// What it remembers across restarts, as last saved.
  pub state: State,
  boot_id: String,
  token_path: PathBuf,
  backoff: Backoff,
  /// The last request was refused with a `401`.
  auth_refused: bool,
  rng: Rng,
  /// What the last apply did.
  pub apply_status: ApplyStatus,
  health: Box<dyn Health>,
  telemetry: Telemetry,
  /// Whether the last tick reached the backend and did everything it set out to.
  pub last_ok: bool,
  /// Whether a shadow has been read since start. Until then a reboot is answered from the state
  /// file's copy of the applied config; after it the shadow decides.
  polled: bool,
  /// The firmware update step, when `update_dir` is configured.
  update: Option<Updater>,
  /// The `target_version` whose firmware was last logged as not acted on, so it is said once.
  warned_firmware: Option<i32>,
  /// A report was answered under the slot waiting to check in, so a check-in whose file could
  /// not be created is retried without another one.
  checkin_reported: bool,
}

impl Agent {
  /// A daemon for `config`, loading its state file (a missing or corrupt one is a fresh start,
  /// logged). `boot_id` is the kernel's, and `token_path` the file re-read after a `401`.
  pub fn new(
    config: Config,
    client: Client,
    apply: Box<dyn Apply>,
    boot_id: String,
    token_path: PathBuf,
    rng: Rng,
  ) -> Agent {
    let (state, warning) = State::load(&config.state_file);
    if let Some(w) = warning {
      log::warn(&w);
    }
    let health: Box<dyn Health> = match &config.health_file {
      Some(path) => Box::new(FileHealth { path: path.clone() }),
      None => Box::new(NoHealth),
    };
    let update = config.update_dir.as_ref().map(|dir| {
      Updater::new(
        dir.clone(),
        &config.cmdline_file,
        config.checked_in_file.clone(),
      )
    });
    Agent {
      config,
      client,
      apply,
      state,
      boot_id,
      token_path,
      backoff: Backoff::default(),
      auth_refused: false,
      rng,
      apply_status: ApplyStatus::None,
      health,
      telemetry: Telemetry::default(),
      last_ok: false,
      polled: false,
      update,
      warned_firmware: None,
      checkin_reported: false,
    }
  }

  /// Replaces the sign-health hook the configuration chose.
  pub fn with_health(mut self, health: Box<dyn Health>) -> Agent {
    self.health = health;
    self
  }

  /// Readings waiting for the backend.
  pub fn telemetry_pending(&self) -> usize {
    self.telemetry.pending()
  }

  /// The cadence: the applied config's `telemetry_interval`, else the configured default.
  pub fn interval_secs(&self) -> u64 {
    let secs = self
      .state
      .interval_secs
      .unwrap_or(self.config.default_interval_secs);
    secs.clamp(config::MIN_INTERVAL_SECS, config::MAX_INTERVAL_SECS)
  }

  /// Whether a firmware install waits for the first round to settle it. A new slot is on the
  /// gate's clock until then.
  pub fn install_pending(&self) -> bool {
    self.update.as_ref().is_some_and(Updater::install_pending)
  }

  /// Runs one round and returns how long to sleep before the next.
  pub fn tick(&mut self, now: Instant) -> Duration {
    // Re-read the token file before the retry, not only after the refusal, so a token replaced
    // during the hold is used by the very next request instead of costing another 401.
    if self.auth_refused {
      self.reload_token();
    }
    if !self.polled {
      self.restore_after_boot();
    }
    if let Some(update) = self.update.as_mut() {
      if update.settle(&mut self.state, &self.boot_id) {
        self.save_state();
      }
    }
    let synced = self.sync_shadow();
    // A reading is taken on time whether or not the backend answered, so an outage delays
    // readings rather than leaving a gap.
    let interval = Duration::from_secs(self.interval_secs());
    if self.telemetry.due(now, interval) {
      let reading = self.sample();
      self.telemetry.push(now, reading);
    }
    match synced
      .and_then(|()| self.send_telemetry(now))
      .and_then(|()| self.send_log())
    {
      Ok(()) => {
        self.backoff.on_success();
        self.auth_refused = false;
        self.last_ok = true;
        Duration::from_secs(self.interval_secs())
      }
      Err(e) => {
        self.last_ok = false;
        self.hold(e)
      }
    }
  }

  fn hold(&mut self, error: CallError) -> Duration {
    self.auth_refused = error == CallError::Retry(Failure::Auth);
    let failure = error.failure();
    let hold = self
      .backoff
      .on_failure(failure, self.interval_secs(), &mut self.rng);
    let secs = hold.as_secs().to_string();
    match error {
      CallError::Retry(Failure::Auth) => {
        log::warn(&log::line(&[
          "device token refused (401), holding ",
          &secs,
          " s",
        ]));
      }
      CallError::Retry(Failure::RateLimited(_)) => {
        log::warn(&log::line(&["rate limited (429), holding ", &secs, " s"]));
      }
      CallError::Retry(Failure::Download) => {
        log::warn(&log::line(&["next firmware download in ", &secs, " s"]));
      }
      CallError::Retry(Failure::Transient) => {
        let kind = self.client.last_failure().unwrap_or("bad answer");
        log::warn(&log::line(&[
          "backend unreachable or failing (",
          kind,
          "), retrying in ",
          &secs,
          " s",
        ]));
      }
      CallError::Refused(status) => {
        let status = status.to_string();
        log::warn(&log::line(&[
          "request refused (",
          &status,
          "), retrying in ",
          &secs,
          " s",
        ]));
      }
    }
    hold
  }

  /// A refreshed token is installed by replacing the token file, so a `401` re-reads it before
  /// the next attempt. Under `LoadCredential=` the copy never changes and the token path unit
  /// restarts the daemon instead.
  fn reload_token(&mut self) {
    match config::read_token(&self.token_path) {
      Ok(token) if !self.client.has_token(&token) => {
        self.client.set_token(&token);
        log::info("token file changed, using the new token");
      }
      Ok(_) => {}
      Err(e) => log::error(&e),
    }
  }

  /// One reading: the daemon's own state, the apply target's health, then the sign's.
  fn sample(&mut self) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    let mut put = |k: &str, v: String| {
      m.insert(k.to_string(), v);
    };
    if let Some(up) = uptime_secs() {
      put("uptime_s", up.to_string());
    }
    put("boot_id", self.boot_id.chars().take(8).collect());
    put("agent_version", env!("CARGO_PKG_VERSION").to_string());
    let applied = self.state.applied_version.map(|v| v.to_string());
    put(
      "applied_version",
      applied.unwrap_or_else(|| "none".to_string()),
    );
    // An error key is sent with every reading: the backend keeps each key's last value, so a
    // key left out would go on showing an error that has passed.
    let (apply_state, apply_error) = match &self.apply_status {
      ApplyStatus::None => ("none", "none"),
      ApplyStatus::Ok => ("ok", "none"),
      ApplyStatus::Error(code) => ("error", code.as_str()),
    };
    put("apply_state", apply_state.to_string());
    put("apply_error", apply_error.to_string());
    if let Some(update) = &self.update {
      let running = update.running(&self.state);
      let version = running.map_or("unknown", |f| f.version.as_str());
      put("fw_version", version.to_string());
      if let Some(slot) = update.slot() {
        put("fw_slot", slot.to_string());
      }
      let (state, error) = update.status();
      put("update_state", state.as_str().to_string());
      put("update_error", error.unwrap_or("none").to_string());
    }
    if let Some((key, value)) = self.apply.health() {
      put(key, value.to_string());
    }
    let mut health = BTreeMap::new();
    self.health.sample(&mut health);
    if merge_health(&mut m, health) {
      log::warn("sign health cut to fit the telemetry caps");
    }
    m
  }

  /// Sends every pending reading in one batch. A refusal (`400`, `413`) would refuse the same
  /// batch again, so it is dropped rather than retried.
  fn send_telemetry(&mut self, now: Instant) -> Result<(), CallError> {
    let Some(body) = self.telemetry.body(now) else {
      return Ok(());
    };
    match self.client.post("/telemetry", "application/json", &body) {
      Ok(_) => {
        self.telemetry.sent();
        Ok(())
      }
      Err(CallError::Refused(status)) => {
        let status = status.to_string();
        log::warn(&log::line(&[
          "telemetry refused (",
          &status,
          "), dropping the batch",
        ]));
        self.telemetry.sent();
        Ok(())
      }
      Err(e) => Err(e),
    }
  }

  /// Uploads the pending log lines as one chunk.
  fn send_log(&mut self) -> Result<(), CallError> {
    let Some(chunk) = log::pending_chunk() else {
      return Ok(());
    };
    match self
      .client
      .post("/logs", "application/octet-stream", &chunk)
    {
      Ok(_) | Err(CallError::Refused(_)) => {
        log::consume(chunk.len());
        Ok(())
      }
      Err(e) => Err(e),
    }
  }

  /// After a reboot, writes the last applied config back from the state file, so a sign whose
  /// backend is out of reach does not stay on the config it loads at boot. A failure is left
  /// for the next round; `apply_status` reports it, and the poll logs it once it gets through.
  fn restore_after_boot(&mut self) {
    let rebooted = self.state.boot_id != self.boot_id;
    if !rebooted || self.state.applied_config.is_empty() || !self.apply.reapply_after_boot() {
      return;
    }
    let Ok(plan) = plan(&self.state.applied_config) else {
      self.state.applied_config.clear();
      return;
    };
    let tables: Vec<&Table> = plan.tables.iter().collect();
    if let Err(e) = self.apply.apply(&tables) {
      self.apply_status = ApplyStatus::Error(e.0);
      return;
    }
    self.state.table_digests.clear();
    for table in &plan.tables {
      self
        .state
        .table_digests
        .insert(table.key.to_string(), table.digest.clone());
    }
    self.state.boot_id.clone_from(&self.boot_id);
    self.save_state();
    self.apply_status = ApplyStatus::Ok;
    log::info("rewrote the applied config after a reboot");
  }

  fn sync_shadow(&mut self) -> Result<(), CallError> {
    let body = self.client.get("/shadow")?;
    self.polled = true;
    let Ok(shadow) = serde_json::from_slice::<Shadow>(&body) else {
      log::warn("shadow response did not parse");
      return Err(CallError::Retry(Failure::Transient));
    };
    let target = update::target(&shadow.target_config);
    let done = self.firmware_done(&target);
    let reapply = self.apply.reapply_after_boot();
    let reported = match decide(&shadow, &self.state, &self.boot_id, reapply, done) {
      Action::Nothing => {
        if self.state.boot_id != self.boot_id {
          self.state.boot_id.clone_from(&self.boot_id);
          self.save_state();
        }
        Ok(false)
      }
      Action::Blocked => {
        self.apply_status = ApplyStatus::Error("budget_spent".to_string());
        Ok(false)
      }
      Action::ReportOnly => match plan(&shadow.target_config) {
        Ok(p) => self
          .report(p.applied, report_version(&shadow, done))
          .map(|()| true),
        Err(e) => {
          self.fail_attempt(shadow.target_version, e);
          Ok(false)
        }
      },
      Action::Apply { full, report } => self.apply_target(&shadow, full, report, done),
    };
    self.check_in(&shadow, done, reported)?;
    self.step_firmware(&shadow, target, done)
  }

  /// Whether the running slot runs the firmware the target names, or it names none.
  fn firmware_done(&self, target: &Target) -> bool {
    let Target::Firmware(want) = target else {
      return *target == Target::None;
    };
    let Some(update) = &self.update else {
      return false;
    };
    update
      .running(&self.state)
      .is_some_and(|f| f.sha256 == want.sha256)
  }

  /// Under a new slot, once a poll and a report have both got through, tells the gate unit the
  /// slot is good. `reported` is how the round's own report went, and whether it had one: a
  /// round with nothing else to report sends the report the check-in needs, once per run.
  fn check_in(
    &mut self,
    shadow: &Shadow,
    done: bool,
    reported: Result<bool, CallError>,
  ) -> Result<(), CallError> {
    let mut answer = reported.map(|_| ());
    if !self.update.as_ref().is_some_and(Updater::checkin_due) {
      return answer;
    }
    if reported == Ok(false) && !self.checkin_reported {
      let (config, done) = if target_applied(shadow, &self.state) {
        (shadow.target_config.as_str(), done)
      } else {
        (self.state.applied_config.as_str(), false)
      };
      let config = plan(config).map_or_else(|_| serde_json::json!({}), |p| p.applied);
      answer = self.report(config, report_version(shadow, done));
    }
    // A 429 is the backend answering, and this round's poll already got through with the same
    // token. That is all the check-in vouches for, and an account over its allowance answers
    // every report with one. The round holds for it.
    if !matches!(
      answer,
      Ok(()) | Err(CallError::Retry(Failure::RateLimited(_)))
    ) {
      return answer;
    }
    self.checkin_reported = true;
    if let Some(update) = self.update.as_mut() {
      if update.check_in(&mut self.state) {
        self.save_state();
      }
    }
    answer
  }

  /// Acts on `target_config.firmware`: hands it to the update step, or says once that this
  /// daemon cannot act on it. Either way the target is not reported as applied until the
  /// firmware runs.
  fn step_firmware(
    &mut self,
    shadow: &Shadow,
    target: Target,
    done: bool,
  ) -> Result<(), CallError> {
    let Some(update) = self.update.as_mut() else {
      if target != Target::None && self.warned_firmware != Some(shadow.target_version) {
        log::warn("firmware target not acted on: no update_dir configured");
        self.warned_firmware = Some(shadow.target_version);
      }
      return Ok(());
    };
    let firmware = match target {
      Target::Firmware(f) if !done => f,
      Target::Invalid => {
        update.invalid();
        if self.warned_firmware != Some(shadow.target_version) {
          log::warn("firmware target not acted on: not {version, size, sha256}");
          self.warned_firmware = Some(shadow.target_version);
        }
        return Ok(());
      }
      _ => {
        update.rest(done && target != Target::None);
        return Ok(());
      }
    };
    let (changed, hold) = update.step(
      &self.client,
      &firmware,
      shadow.target_version,
      &mut self.state,
      &self.boot_id,
    );
    if changed {
      self.save_state();
    }
    hold
  }

  /// Writes the target and reports it when asked. Returns whether a report went out.
  fn apply_target(
    &mut self,
    shadow: &Shadow,
    full: bool,
    report: bool,
    done: bool,
  ) -> Result<bool, CallError> {
    let version = shadow.target_version;
    let plan = match plan(&shadow.target_config) {
      Ok(p) => p,
      Err(e) => {
        self.fail_attempt(version, e);
        return Ok(false);
      }
    };
    let changed: Vec<&Table> = plan
      .tables
      .iter()
      .filter(|t| full || self.state.table_digests.get(t.key) != Some(&t.digest))
      .collect();
    if let Err(e) = self.apply.apply(&changed) {
      self.fail_attempt(version, e);
      return Ok(false);
    }
    if full {
      self.state.table_digests.clear();
    }
    for table in &plan.tables {
      self
        .state
        .table_digests
        .insert(table.key.to_string(), table.digest.clone());
    }
    self.state.boot_id.clone_from(&self.boot_id);
    self.state.applied_version = Some(version);
    self.state.applied_digest = digest(shadow.target_config.as_bytes());
    self.state.applied_config.clone_from(&shadow.target_config);
    self.state.interval_secs = plan.interval_secs;
    self.state.attempt_version = None;
    self.state.attempts = 0;
    self.save_state();
    self.apply_status = ApplyStatus::Ok;
    let v = version.to_string();
    let n = changed.len().to_string();
    log::info(&log::line(&[
      "applied target_version ",
      &v,
      " (",
      &n,
      " tables written)",
    ]));
    if !report {
      return Ok(false);
    }
    self.report(plan.applied, report_version(shadow, done))?;
    Ok(true)
  }

  /// Posts `applied` as `current_config`, with the running bundle as its `firmware` when that
  /// is known, and `version` as `current_version`.
  fn report(&mut self, mut applied: serde_json::Value, version: i32) -> Result<(), CallError> {
    let running = self.update.as_ref().and_then(|u| u.running(&self.state));
    if let (Some(firmware), Some(object)) = (running, applied.as_object_mut()) {
      let Ok(firmware) = serde_json::to_value(firmware) else {
        return Err(CallError::Retry(Failure::Transient));
      };
      object.insert("firmware".to_string(), firmware);
    }
    let body = ShadowReport {
      current_config: &applied,
      current_version: version,
    };
    let Ok(bytes) = serde_json::to_vec(&body) else {
      return Err(CallError::Retry(Failure::Transient));
    };
    self
      .client
      .post("/shadow", "application/json", &bytes)
      .map(|_| ())
  }

  /// Counts a failed apply against the budget only when the config is at fault. A Redis that is
  /// down, wants a password, is still loading or missed the notify is the sign's state, and
  /// must not use up a good config's tries; the apply is retried every round until it lands.
  fn fail_attempt(&mut self, version: i32, error: ApplyError) {
    if error.is_config_fault() {
      if self.state.attempt_version == Some(version) {
        self.state.attempts = self.state.attempts.saturating_add(1);
      } else {
        self.state.attempt_version = Some(version);
        self.state.attempts = 1;
      }
      self.save_state();
    }
    let v = version.to_string();
    log::warn(&log::line(&[
      "target_version ",
      &v,
      " not applied: ",
      &error.0,
    ]));
    self.apply_status = ApplyStatus::Error(error.0);
  }

  fn save_state(&mut self) {
    if let Err(e) = self.state.save(&self.config.state_file) {
      log::error(&log::line(&[
        "cannot write state file: ",
        &e.kind().to_string(),
      ]));
      return;
    }
    if let Some(update) = self.update.as_mut() {
      update.saved();
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn shadow(target: i32, current: i32, config: &str) -> Shadow {
    Shadow {
      target_version: target,
      current_version: current,
      target_config: config.to_string(),
      current_config: "{}".to_string(),
    }
  }

  fn applied(version: i32, config: &str, boot: &str) -> State {
    State {
      boot_id: boot.to_string(),
      applied_version: Some(version),
      applied_digest: digest(config.as_bytes()),
      ..State::default()
    }
  }

  #[test]
  fn applies_any_version_that_differs() {
    let fresh = State {
      boot_id: "b".into(),
      ..State::default()
    };
    let up = Action::Apply {
      full: false,
      report: true,
    };
    assert_eq!(decide(&shadow(2, 1, "{}"), &fresh, "b", true, true), up);
    assert_eq!(
      decide(&shadow(1, 5, "{}"), &fresh, "b", true, true),
      up,
      "a version going down"
    );
  }

  #[test]
  fn in_sync_is_nothing_unless_a_reboot_needs_a_rewrite() {
    let state = applied(3, "{}", "b");
    assert_eq!(
      decide(&shadow(3, 3, "{}"), &state, "b", true, true),
      Action::Nothing
    );
    assert_eq!(
      decide(&shadow(3, 3, "{}"), &state, "rebooted", true, true),
      Action::Apply {
        full: true,
        report: false
      }
    );
    assert_eq!(
      decide(&shadow(3, 3, "{}"), &state, "rebooted", false, true),
      Action::Nothing
    );
  }

  #[test]
  fn an_applied_but_unreported_version_is_only_reported() {
    let state = applied(4, r#"{"a":1}"#, "b");
    assert_eq!(
      decide(&shadow(4, 3, r#"{"a":1}"#), &state, "b", true, true),
      Action::ReportOnly
    );
    assert_eq!(
      decide(&shadow(4, 3, r#"{"a":2}"#), &state, "b", true, true),
      Action::Apply {
        full: false,
        report: true
      },
      "same number, different content: a reset backend"
    );
    assert_eq!(
      decide(&shadow(4, 3, r#"{"a":1}"#), &state, "rebooted", true, true),
      Action::Apply {
        full: true,
        report: true
      }
    );
  }

  #[test]
  fn a_target_whose_firmware_does_not_run_is_held_below_it() {
    let config = r#"{"firmware":{}}"#;
    let state = applied(5, config, "b");
    assert_eq!(
      decide(&shadow(5, 4, config), &state, "b", true, false),
      Action::Nothing,
      "tables applied and the backend holds the version below"
    );
    assert_eq!(report_version(&shadow(5, 4, config), false), 4);
    assert_eq!(
      decide(&shadow(5, 5, config), &state, "b", true, false),
      Action::ReportOnly,
      "the backend claims the target: take the claim back"
    );
    assert_eq!(report_version(&shadow(5, 5, config), false), 0);
    let fresh = State {
      boot_id: "b".into(),
      ..State::default()
    };
    assert_eq!(
      decide(&shadow(5, 4, config), &fresh, "b", true, false),
      Action::Apply {
        full: false,
        report: true
      }
    );
    assert_eq!(
      decide(&shadow(5, 4, config), &state, "b", true, true),
      Action::ReportOnly,
      "the firmware runs: report the target"
    );
    assert_eq!(report_version(&shadow(5, 4, config), true), 5);
  }

  #[test]
  fn a_spent_budget_blocks_until_the_version_moves() {
    let state = State {
      boot_id: "b".into(),
      attempt_version: Some(7),
      attempts: APPLY_BUDGET,
      ..State::default()
    };
    assert_eq!(
      decide(&shadow(7, 6, "{}"), &state, "b", true, true),
      Action::Blocked
    );
    assert_eq!(
      decide(&shadow(8, 6, "{}"), &state, "b", true, true),
      Action::Apply {
        full: false,
        report: true
      }
    );
  }
}
