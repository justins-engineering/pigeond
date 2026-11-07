//! Turning a target config into the sign's own configuration.
//!
//! A sign's config is five tables, each its own top-level key in `target_config` so a flock
//! layer can share one table while a sign overrides another (the flock merge works on
//! top-level keys only). A table absent from the config is left alone.

use crate::config::RedisAddr;
use crate::resp::{Conn, Reply};
use crate::state::digest;

/// The five tables, in the order they are written.
pub const TABLES: [&str; 5] = [
  "ipd_layout",
  "ipd_data_items",
  "ipd_conditions",
  "ipd_thresholds",
  "ipd_schedules",
];

/// Why an apply failed, as a short code for the `apply_error` telemetry key. Codes starting
/// `bad_` or `not_` refuse the config itself; every other code (`redis_*`) is the sign's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyError(pub String);

impl ApplyError {
  /// Whether the config is at fault, so retrying the same config cannot help.
  pub fn is_config_fault(&self) -> bool {
    self.0.starts_with("bad_") || self.0.starts_with("not_")
  }

  fn code(code: &str) -> ApplyError {
    ApplyError(code.to_string())
  }

  fn with_key(code: &str, key: &str) -> ApplyError {
    let mut s = String::with_capacity(code.len() + 1 + key.len());
    s.push_str(code);
    s.push(':');
    s.push_str(key);
    ApplyError(s)
  }
}

/// One table to write: its key, its JSON text, and that text's digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
  /// One of [`TABLES`].
  pub key: &'static str,
  /// The table as canonical JSON text, what gets written.
  pub json: String,
  /// Digest of `json`, to tell a changed table from an unchanged one.
  pub digest: String,
}

/// A validated target config.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
  /// The tables the config carries.
  pub tables: Vec<Table>,
  /// `telemetry_interval`, when the config sets one.
  pub interval_secs: Option<u64>,
  /// What to report back as `current_config`: the config as applied, so only
  /// `telemetry_interval` and the tables. Anything else (`firmware`, `reboot`, `log`) is left
  /// out because this client does not act on it, and reporting it would claim it had.
  pub applied: serde_json::Value,
}

/// Checks a target config's text and splits it into tables. Nothing is written here, so a bad
/// config leaves the running one untouched.
pub fn plan(target_config: &str) -> Result<Plan, ApplyError> {
  let Ok(value) = serde_json::from_str::<serde_json::Value>(target_config) else {
    return Err(ApplyError::code("not_json"));
  };
  let Some(object) = value.as_object() else {
    return Err(ApplyError::code("not_object"));
  };
  let interval_secs = match object.get("telemetry_interval") {
    None => None,
    Some(v) => match v.as_u64() {
      Some(n) if (1..=crate::config::MAX_INTERVAL_SECS).contains(&n) => Some(n),
      _ => return Err(ApplyError::code("bad_interval")),
    },
  };
  let mut tables = Vec::with_capacity(TABLES.len());
  for key in TABLES {
    let Some(table) = object.get(key) else {
      continue;
    };
    if !(table.is_object() || table.is_array()) {
      return Err(ApplyError::with_key("bad_table", key));
    }
    // serde_json's map is ordered by key, so this text is canonical and its digest stable.
    let json = table.to_string();
    let digest = digest(json.as_bytes());
    tables.push(Table { key, json, digest });
  }
  let applied: serde_json::Map<String, serde_json::Value> = object
    .iter()
    .filter(|(k, _)| *k == "telemetry_interval" || TABLES.contains(&k.as_str()))
    .map(|(k, v)| (k.clone(), v.clone()))
    .collect();
  Ok(Plan {
    tables,
    interval_secs,
    applied: serde_json::Value::Object(applied),
  })
}

/// Where tables go.
pub trait Apply {
  /// Writes `tables` (only the changed ones) so the sign software sees all of them or none.
  fn apply(&mut self, tables: &[&Table]) -> Result<(), ApplyError>;

  /// Whether the target needs writing again after the sign reboots, because the sign reloads
  /// its own copy at boot and overwrites ours.
  fn reapply_after_boot(&self) -> bool;

  /// Telemetry about the target itself, such as whether Redis answers.
  fn health(&mut self) -> Option<(&'static str, &'static str)>;
}

/// Accepts everything and writes nothing: a bench with no sign software.
pub struct NoopApply;

impl Apply for NoopApply {
  fn apply(&mut self, _tables: &[&Table]) -> Result<(), ApplyError> {
    Ok(())
  }

  fn reapply_after_boot(&self) -> bool {
    false
  }

  fn health(&mut self) -> Option<(&'static str, &'static str)> {
    None
  }
}

/// Writes each table as one Redis string key holding its JSON text, all inside one
/// `MULTI`/`EXEC`. The sign software's real key layout is not known yet; one key per table is
/// the shape that a later rename-swap or per-field mapping can grow from.
pub struct RedisApply {
  /// Where Redis listens.
  pub addr: RedisAddr,
  /// Published to with the written table names after a successful write, when set.
  pub notify_channel: Option<String>,
}

impl RedisApply {
  fn write(&self, tables: &[&Table]) -> Result<(), ApplyError> {
    let mut conn = Conn::connect(&self.addr).map_err(|_| ApplyError::code("redis_down"))?;
    let failed = || ApplyError::code("redis_error");
    match conn.cmd(&[b"MULTI"]).map_err(|_| failed())? {
      Reply::Simple(s) if s == "OK" => {}
      other => return Err(unexpected(&other)),
    }
    for table in tables {
      let reply = conn.cmd(&[b"SET", table.key.as_bytes(), table.json.as_bytes()]);
      match reply.map_err(|_| failed())? {
        Reply::Simple(s) if s == "QUEUED" => {}
        other => {
          let _ = conn.cmd(&[b"DISCARD"]);
          return Err(unexpected(&other));
        }
      }
    }
    match conn.cmd(&[b"EXEC"]).map_err(|_| failed())? {
      Reply::Array(Some(items))
        if items.len() == tables.len()
          && items.iter().all(|r| *r == Reply::Simple("OK".to_string())) => {}
      other => return Err(unexpected(&other)),
    }
    if let Some(channel) = &self.notify_channel {
      let mut names = String::with_capacity(tables.len() * 16);
      for (i, table) in tables.iter().enumerate() {
        if i > 0 {
          names.push(' ');
        }
        names.push_str(table.key);
      }
      match conn.cmd(&[b"PUBLISH", channel.as_bytes(), names.as_bytes()]) {
        Ok(Reply::Int(_)) => {}
        _ => return Err(ApplyError::code("redis_notify")),
      }
    }
    Ok(())
  }
}

/// The code for a reply that is not the expected one. The two a sign meets in the field get
/// their own: a Redis that wants a password, and one still loading its data at boot.
fn unexpected(reply: &Reply) -> ApplyError {
  match reply {
    Reply::Error(e) if e.starts_with("NOAUTH") => ApplyError::code("redis_noauth"),
    Reply::Error(e) if e.starts_with("LOADING") => ApplyError::code("redis_loading"),
    _ => ApplyError::code("redis_error"),
  }
}

impl Apply for RedisApply {
  fn apply(&mut self, tables: &[&Table]) -> Result<(), ApplyError> {
    if tables.is_empty() {
      return Ok(());
    }
    self.write(tables)
  }

  fn reapply_after_boot(&self) -> bool {
    true
  }

  fn health(&mut self) -> Option<(&'static str, &'static str)> {
    let up = Conn::connect(&self.addr)
      .and_then(|mut c| c.cmd(&[b"PING"]))
      .is_ok_and(|r| r == Reply::Simple("PONG".to_string()));
    Some(("redis", if up { "ok" } else { "down" }))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn plan_splits_the_tables_and_reports_only_what_it_applies() {
    let text = concat!(
      r#"{"telemetry_interval":30,"ipd_layout":{"rows":2},"ipd_schedules":[],"#,
      r#""firmware":{},"reboot":true,"firmware_repush":2,"log":"debug"}"#
    );
    let plan = plan(text).unwrap();
    assert_eq!(plan.interval_secs, Some(30));
    let keys: Vec<_> = plan.tables.iter().map(|t| t.key).collect();
    assert_eq!(keys, ["ipd_layout", "ipd_schedules"]);
    assert_eq!(plan.tables[0].json, r#"{"rows":2}"#);
    assert_eq!(
      plan.applied,
      serde_json::json!({"telemetry_interval":30,"ipd_layout":{"rows":2},"ipd_schedules":[]})
    );
  }

  #[test]
  fn digests_ignore_key_order() {
    let a = plan(r#"{"ipd_layout":{"a":1,"b":2}}"#).unwrap();
    let b = plan(r#"{"ipd_layout":{"b":2,"a":1}}"#).unwrap();
    assert_eq!(a.tables[0].digest, b.tables[0].digest);
  }

  #[test]
  fn plan_refuses_configs_that_would_not_apply() {
    let code = |text: &str| plan(text).unwrap_err().0;
    assert_eq!(code("{"), "not_json");
    assert_eq!(code("[]"), "not_object");
    assert_eq!(code(r#"{"telemetry_interval":"60"}"#), "bad_interval");
    assert_eq!(code(r#"{"telemetry_interval":0}"#), "bad_interval");
    assert_eq!(code(r#"{"ipd_layout":"rows"}"#), "bad_table:ipd_layout");
    assert_eq!(
      code(r#"{"ipd_conditions":null}"#),
      "bad_table:ipd_conditions"
    );
  }

  #[test]
  fn only_a_refused_config_is_the_configs_fault() {
    assert!(plan("{").unwrap_err().is_config_fault());
    assert!(plan(r#"{"ipd_layout":1}"#).unwrap_err().is_config_fault());
    let error = |text: &str| unexpected(&Reply::Error(text.to_string()));
    assert_eq!(error("NOAUTH Authentication required.").0, "redis_noauth");
    assert_eq!(
      error("LOADING Redis is loading the dataset").0,
      "redis_loading"
    );
    assert_eq!(error("OOM command not allowed").0, "redis_error");
    for code in [
      "redis_down",
      "redis_noauth",
      "redis_loading",
      "redis_notify",
    ] {
      assert!(!ApplyError::code(code).is_config_fault(), "{code}");
    }
  }

  #[test]
  fn an_empty_config_is_a_clean_plan() {
    let plan = plan("{}").unwrap();
    assert!(plan.tables.is_empty());
    assert_eq!(plan.interval_secs, None);
  }
}
