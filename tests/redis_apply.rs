//! The Redis apply against a mock Redis, over TCP and a Unix socket.

mod common;

use common::MockRedis;
use pigeond::apply::{plan, Apply, RedisApply};

#[test]
fn writes_the_tables_in_one_transaction_and_notifies() {
  let redis = MockRedis::tcp();
  let mut apply = RedisApply {
    addr: redis.addr.clone(),
    notify_channel: Some("ipd_config".to_string()),
  };
  let plan =
    plan(r#"{"ipd_layout":{"rows":2},"ipd_thresholds":{"lux":[10,20]},"telemetry_interval":9}"#)
      .unwrap();
  let tables: Vec<_> = plan.tables.iter().collect();
  apply.apply(&tables).unwrap();

  assert_eq!(redis.names(), ["MULTI", "SET", "SET", "EXEC", "PUBLISH"]);
  let log = redis.log.lock().unwrap();
  assert_eq!(log.store["ipd_layout"], r#"{"rows":2}"#);
  assert_eq!(log.store["ipd_thresholds"], r#"{"lux":[10,20]}"#);
  assert!(!log.store.contains_key("telemetry_interval"));
  assert_eq!(
    log.published,
    [(
      "ipd_config".to_string(),
      "ipd_layout ipd_thresholds".to_string()
    )]
  );
}

#[test]
fn a_refused_write_is_an_error_and_discards() {
  let redis = MockRedis::tcp();
  redis.log.lock().unwrap().refuse_set = true;
  let mut apply = RedisApply {
    addr: redis.addr.clone(),
    notify_channel: None,
  };
  let plan = plan(r#"{"ipd_layout":{}}"#).unwrap();
  let tables: Vec<_> = plan.tables.iter().collect();
  assert_eq!(apply.apply(&tables).unwrap_err().0, "redis_error");
  assert_eq!(redis.names(), ["MULTI", "SET", "DISCARD"]);
  assert!(redis.log.lock().unwrap().store.is_empty());
}

#[test]
fn health_pings_over_a_unix_socket() {
  // A socket's path has to fit in 108 bytes, which a deep target directory does not leave, so
  // this one goes under the system temp dir.
  let mut name = String::from("pigeond-test-");
  name.push_str(&std::process::id().to_string());
  let dir = std::env::temp_dir().join(name);
  std::fs::create_dir_all(&dir).unwrap();
  let redis = MockRedis::unix(&dir.join("redis.sock"));
  let mut apply = RedisApply {
    addr: redis.addr.clone(),
    notify_channel: None,
  };
  assert_eq!(apply.health(), Some(("redis", "ok")));
  let mut gone = RedisApply {
    addr: pigeond::config::RedisAddr::Unix(dir.join("absent.sock")),
    notify_channel: None,
  };
  assert_eq!(gone.health(), Some(("redis", "down")));
  let plan = plan(r#"{"ipd_layout":{}}"#).unwrap();
  let tables: Vec<_> = plan.tables.iter().collect();
  assert_eq!(gone.apply(&tables).unwrap_err().0, "redis_down");
  let _ = std::fs::remove_dir_all(&dir);
}
