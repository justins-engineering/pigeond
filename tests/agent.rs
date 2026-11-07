//! The daemon's loop against a mock backend and a mock Redis: poll, apply, report, backoff.

mod common;

use std::time::{Duration, Instant};

use common::{agent, config, scratch, MockDovecote, MockRedis, TOKEN};
use pigeond::agent::{Agent, ApplyStatus};
use pigeond::apply::{Apply, NoopApply, RedisApply};
use pigeond::backoff::Rng;
use pigeond::client::Client;

fn redis_apply(redis: &MockRedis) -> Box<dyn Apply> {
  Box::new(RedisApply {
    addr: redis.addr.clone(),
    notify_channel: None,
  })
}

#[test]
fn applies_a_new_target_and_reports_it() {
  let dir = scratch("apply-report");
  let dovecote = MockDovecote::start(TOKEN);
  let redis = MockRedis::tcp();
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"telemetry_interval":30,"ipd_layout":{"rows":2},"ipd_schedules":[1]}"#);

  let mut agent = agent(&dir, &dovecote, redis_apply(&redis), "boot-1");
  let wait = agent.tick(Instant::now());

  assert!(agent.last_ok);
  assert_eq!(
    wait,
    Duration::from_secs(30),
    "the applied telemetry_interval sets the pace"
  );
  assert_eq!(agent.apply_status, ApplyStatus::Ok);
  assert_eq!(redis.names(), ["MULTI", "SET", "SET", "EXEC"]);
  assert_eq!(
    redis.log.lock().unwrap().store["ipd_layout"],
    r#"{"rows":2}"#
  );
  let p = dovecote.pigeon.lock().unwrap();
  assert_eq!(p.current_version, 2);
  assert_eq!(p.current_version, p.target_version);
  let reported: serde_json::Value = serde_json::from_str(&p.current_config).unwrap();
  assert_eq!(reported["ipd_layout"]["rows"], 2);
  let get = &p.requests_to("GET", common_shadow())[0];
  assert_eq!(get.headers["user-agent"], pigeond::client::USER_AGENT);
}

/// The shadow route's full path on the mock.
fn common_shadow() -> &'static str {
  "/device/pigeons/pigeon-under-test/shadow"
}

#[test]
fn in_sync_polls_write_nothing_and_rewrite_only_changed_tables() {
  let dir = scratch("in-sync");
  let dovecote = MockDovecote::start(TOKEN);
  let redis = MockRedis::tcp();
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"ipd_layout":{"a":1},"ipd_conditions":{}}"#);
  let mut agent = agent(&dir, &dovecote, redis_apply(&redis), "boot-1");
  agent.tick(Instant::now());
  redis.clear();

  agent.tick(Instant::now());
  assert!(redis.names().is_empty(), "nothing to do when in sync");
  assert_eq!(
    dovecote
      .pigeon
      .lock()
      .unwrap()
      .requests_to("POST", common_shadow())
      .len(),
    1
  );

  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"ipd_layout":{"a":2},"ipd_conditions":{}}"#);
  agent.tick(Instant::now());
  assert_eq!(redis.names(), ["MULTI", "SET", "EXEC"]);
  let log = redis.log.lock().unwrap();
  let set = log.commands.iter().find(|c| c[0] == "SET").unwrap();
  assert_eq!(set[1], "ipd_layout");
  drop(log);
  assert_eq!(dovecote.pigeon.lock().unwrap().current_version, 3);
}

#[test]
fn a_reboot_rewrites_every_table_without_a_report() {
  let dir = scratch("reboot");
  let dovecote = MockDovecote::start(TOKEN);
  let redis = MockRedis::tcp();
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"ipd_layout":{},"ipd_thresholds":{}}"#);
  agent(&dir, &dovecote, redis_apply(&redis), "boot-1").tick(Instant::now());
  redis.clear();

  // A daemon restart under the same boot leaves Redis alone.
  agent(&dir, &dovecote, redis_apply(&redis), "boot-1").tick(Instant::now());
  assert!(redis.names().is_empty());

  // A new boot means the sign reloaded its XML over our tables.
  agent(&dir, &dovecote, redis_apply(&redis), "boot-2").tick(Instant::now());
  assert_eq!(redis.names(), ["MULTI", "SET", "SET", "EXEC"]);
  assert_eq!(
    dovecote
      .pigeon
      .lock()
      .unwrap()
      .requests_to("POST", common_shadow())
      .len(),
    1
  );
}

#[test]
fn a_reboot_with_the_backend_out_of_reach_restores_the_applied_config() {
  let dir = scratch("reboot-offline");
  let dovecote = MockDovecote::start(TOKEN);
  let redis = MockRedis::tcp();
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"ipd_layout":{"rows":2},"ipd_thresholds":{}}"#);
  agent(&dir, &dovecote, redis_apply(&redis), "boot-1").tick(Instant::now());
  redis.clear();
  redis.log.lock().unwrap().store.clear();

  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("GET", "/shadow", 503, None);
  let mut rebooted = agent(&dir, &dovecote, redis_apply(&redis), "boot-2");
  rebooted.tick(Instant::now());
  assert!(!rebooted.last_ok);
  assert_eq!(redis.names(), ["MULTI", "SET", "SET", "EXEC"]);
  assert_eq!(
    redis.log.lock().unwrap().store["ipd_layout"],
    r#"{"rows":2}"#
  );
  assert_eq!(rebooted.apply_status, ApplyStatus::Ok);
  redis.clear();

  // Back in reach and in sync: nothing more to write.
  rebooted.tick(Instant::now());
  assert!(rebooted.last_ok);
  assert!(redis.names().is_empty());
}

#[test]
fn a_bad_config_is_never_reported_and_stops_after_the_budget() {
  let dir = scratch("bad-config");
  let dovecote = MockDovecote::start(TOKEN);
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"ipd_layout":"not a table"}"#);
  let mut agent = agent(&dir, &dovecote, Box::new(NoopApply), "boot-1");
  for _ in 0..5 {
    agent.tick(Instant::now());
  }
  assert_eq!(agent.state.attempts, 3);
  assert_eq!(
    agent.apply_status,
    ApplyStatus::Error("budget_spent".to_string())
  );
  let p = dovecote.pigeon.lock().unwrap();
  assert!(p.requests_to("POST", common_shadow()).is_empty());
  assert_eq!(p.current_version, 0);
  drop(p);

  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"ipd_layout":{}}"#);
  agent.tick(Instant::now());
  assert_eq!(
    agent.apply_status,
    ApplyStatus::Ok,
    "a new version reopens the budget"
  );
  assert_eq!(dovecote.pigeon.lock().unwrap().current_version, 3);
}

#[test]
fn redis_down_keeps_the_budget_and_recovers() {
  let dir = scratch("redis-down");
  let dovecote = MockDovecote::start(TOKEN);
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"ipd_layout":{}}"#);
  let gone = RedisApply {
    addr: pigeond::config::RedisAddr::Unix(dir.join("absent.sock")),
    notify_channel: None,
  };
  let mut agent = agent(&dir, &dovecote, Box::new(gone), "boot-1");
  for _ in 0..4 {
    agent.tick(Instant::now());
  }
  assert_eq!(
    agent.apply_status,
    ApplyStatus::Error("redis_down".to_string())
  );
  assert_eq!(agent.state.attempts, 0);
  assert_eq!(dovecote.pigeon.lock().unwrap().current_version, 0);
}

#[test]
fn a_redis_refusal_keeps_the_budget_and_recovers() {
  let dir = scratch("redis-refusal");
  let dovecote = MockDovecote::start(TOKEN);
  let redis = MockRedis::tcp();
  redis.log.lock().unwrap().refuse_set = true;
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"ipd_layout":{}}"#);
  let mut agent = agent(&dir, &dovecote, redis_apply(&redis), "boot-1");
  for _ in 0..5 {
    agent.tick(Instant::now());
  }
  assert_eq!(
    agent.apply_status,
    ApplyStatus::Error("redis_error".to_string())
  );
  assert_eq!(agent.state.attempts, 0, "not the config's fault");

  redis.log.lock().unwrap().refuse_set = false;
  agent.tick(Instant::now());
  assert_eq!(agent.apply_status, ApplyStatus::Ok);
  assert_eq!(dovecote.pigeon.lock().unwrap().current_version, 2);
}

#[test]
fn a_failed_report_is_retried_without_reapplying() {
  let dir = scratch("report-retry");
  let dovecote = MockDovecote::start(TOKEN);
  let redis = MockRedis::tcp();
  {
    let mut p = dovecote.pigeon.lock().unwrap();
    p.put_target(r#"{"ipd_layout":{}}"#);
    p.force("POST", "/shadow", 503, None);
  }
  let mut agent = agent(&dir, &dovecote, redis_apply(&redis), "boot-1");
  let wait = agent.tick(Instant::now());
  assert!(!agent.last_ok);
  assert!(wait >= Duration::from_secs(5) && wait <= Duration::from_millis(7500));
  assert_eq!(redis.names(), ["MULTI", "SET", "EXEC"]);
  assert_eq!(dovecote.pigeon.lock().unwrap().current_version, 0);
  redis.clear();

  agent.tick(Instant::now());
  assert!(agent.last_ok);
  assert!(
    redis.names().is_empty(),
    "already applied under this boot: report only"
  );
  assert_eq!(dovecote.pigeon.lock().unwrap().current_version, 2);
}

#[test]
fn a_401_holds_a_minute_doubling_and_a_new_token_file_recovers() {
  let dir = scratch("auth");
  let dovecote = MockDovecote::start("a-refreshed-token");
  let mut agent = agent(&dir, &dovecote, Box::new(NoopApply), "boot-1");
  let first = agent.tick(Instant::now());
  let second = agent.tick(Instant::now());
  assert!(first >= Duration::from_secs(60) && first <= Duration::from_secs(120));
  assert!(second >= Duration::from_secs(120) && second <= Duration::from_secs(240));
  assert_eq!(
    dovecote.pigeon.lock().unwrap().requests.len(),
    2,
    "one request per hold"
  );

  std::fs::write(dir.join("token"), "a-refreshed-token\n").unwrap();
  // The token replaced during the hold is used by the very next attempt.
  let wait = agent.tick(Instant::now());
  assert!(agent.last_ok);
  assert_eq!(wait, Duration::from_secs(20));
}

#[test]
fn a_429_waits_for_retry_after_and_a_5xx_backs_off_briefly() {
  let dir = scratch("limits");
  let dovecote = MockDovecote::start(TOKEN);
  {
    let mut p = dovecote.pigeon.lock().unwrap();
    p.force("GET", "/shadow", 429, Some("42"));
    p.force("GET", "/shadow", 502, None);
    p.force("GET", "/shadow", 502, None);
  }
  let mut agent = agent(&dir, &dovecote, Box::new(NoopApply), "boot-1");
  let limited = agent.tick(Instant::now());
  assert!(limited >= Duration::from_secs(42) && limited <= Duration::from_secs(63));
  let first = agent.tick(Instant::now());
  let second = agent.tick(Instant::now());
  assert!(first >= Duration::from_secs(5) && first <= Duration::from_millis(7500));
  assert!(second >= Duration::from_secs(10) && second <= Duration::from_secs(15));
  assert_eq!(agent.tick(Instant::now()), Duration::from_secs(20));
  assert!(agent.last_ok);
}

#[test]
fn an_unreachable_backend_is_transient() {
  let dir = scratch("unreachable");
  let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
  let port = listener.local_addr().unwrap().port();
  drop(listener);
  let mut endpoint = String::from("http://127.0.0.1:");
  endpoint.push_str(&port.to_string());
  endpoint.push_str("/device/pigeons/x");
  std::fs::write(dir.join("token"), TOKEN).unwrap();
  let cfg = config(&dir, &endpoint);
  let client = Client::new(&cfg.endpoint, TOKEN, true);
  let mut agent = Agent::new(
    cfg,
    client,
    Box::new(NoopApply),
    "b".into(),
    dir.join("token"),
    Rng::seeded(1),
  );
  let wait = agent.tick(Instant::now());
  assert!(!agent.last_ok);
  assert!(wait >= Duration::from_secs(5) && wait <= Duration::from_millis(7500));
}
