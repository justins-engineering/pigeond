//! Telemetry against the mock backend: what a reading carries, and batching through an outage.

mod common;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use common::{agent, scratch, MockDovecote, MockRedis};
use pigeond::apply::{NoopApply, RedisApply};
use pigeond::telemetry::Health;

const TELEMETRY: &str = "/device/pigeons/pigeon-under-test/telemetry";

fn batches(dovecote: &MockDovecote) -> Vec<serde_json::Value> {
  let p = dovecote.pigeon.lock().unwrap();
  let posts = p.requests_to("POST", TELEMETRY);
  posts
    .iter()
    .map(|r| serde_json::from_slice(&r.body).unwrap())
    .collect()
}

struct SignHealth;

impl Health for SignHealth {
  fn sample(&mut self, out: &mut BTreeMap<String, String>) {
    out.insert("brightness".to_string(), "80".to_string());
    out.insert("apply_state".to_string(), "spoofed".to_string());
  }
}

#[test]
fn a_reading_carries_uptime_the_apply_state_and_sign_health() {
  let dir = scratch("telemetry-reading");
  let dovecote = MockDovecote::start(common::TOKEN);
  let redis = MockRedis::tcp();
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"ipd_layout":{}}"#);
  let apply = RedisApply {
    addr: redis.addr.clone(),
    notify_channel: None,
  };
  // The hook runs last and must not be able to overwrite the daemon's own keys.
  let mut agent =
    agent(&dir, &dovecote, Box::new(apply), "0123456789abcdef").with_health(Box::new(SignHealth));
  agent.tick(Instant::now());
  assert!(agent.last_ok);

  let sent = batches(&dovecote);
  assert_eq!(sent.len(), 1);
  let reading = &sent[0]["reports"][0];
  assert_eq!(reading["age_secs"], 0);
  let m = &reading["metrics"];
  assert!(m["uptime_s"].as_str().unwrap().parse::<u64>().is_ok());
  assert_eq!(m["boot_id"], "01234567");
  assert_eq!(m["agent_version"], env!("CARGO_PKG_VERSION"));
  assert_eq!(m["applied_version"], "2");
  assert_eq!(m["apply_state"], "ok");
  assert_eq!(m["redis"], "ok");
  assert_eq!(m["brightness"], "80");
  assert!(m.get("apply_error").is_none());
  assert!(redis.pings() >= 1);
}

#[test]
fn an_apply_error_is_reported_in_telemetry() {
  let dir = scratch("telemetry-error");
  let dovecote = MockDovecote::start(common::TOKEN);
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"telemetry_interval":"soon"}"#);
  let mut agent = agent(&dir, &dovecote, Box::new(NoopApply), "boot");
  agent.tick(Instant::now());
  let m = batches(&dovecote)[0]["reports"][0]["metrics"].clone();
  assert_eq!(m["apply_state"], "error");
  assert_eq!(m["apply_error"], "bad_interval");
  assert_eq!(m["applied_version"], "none");
  assert!(
    m.get("redis").is_none(),
    "no Redis health on the no-op target"
  );
}

#[test]
fn readings_taken_during_an_outage_arrive_later_with_their_ages() {
  let dir = scratch("telemetry-outage");
  let dovecote = MockDovecote::start(common::TOKEN);
  {
    let mut p = dovecote.pigeon.lock().unwrap();
    p.force("GET", "/shadow", 503, None);
    p.force("GET", "/shadow", 503, None);
  }
  let start = Instant::now();
  let mut agent = agent(&dir, &dovecote, Box::new(NoopApply), "boot");
  agent.tick(start);
  agent.tick(start + Duration::from_secs(20));
  assert_eq!(agent.telemetry_pending(), 2);
  assert!(
    batches(&dovecote).is_empty(),
    "nothing is sent while the poll fails"
  );

  let wait = agent.tick(start + Duration::from_secs(30));
  assert!(agent.last_ok);
  assert_eq!(wait, Duration::from_secs(20));
  let sent = batches(&dovecote);
  assert_eq!(sent.len(), 1);
  let ages: Vec<u64> = sent[0]["reports"]
    .as_array()
    .unwrap()
    .iter()
    .map(|r| r["age_secs"].as_u64().unwrap())
    .collect();
  assert_eq!(
    ages,
    [30, 10],
    "the tick 10 s after the last reading takes none of its own"
  );
  assert_eq!(agent.telemetry_pending(), 0);
}

#[test]
fn a_failed_send_keeps_the_batch_and_a_refused_one_drops_it() {
  let dir = scratch("telemetry-send");
  let dovecote = MockDovecote::start(common::TOKEN);
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("POST", "/telemetry", 500, None);
  let start = Instant::now();
  let mut agent = agent(&dir, &dovecote, Box::new(NoopApply), "boot");
  agent.tick(start);
  assert!(!agent.last_ok);
  assert_eq!(agent.telemetry_pending(), 1);

  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("POST", "/telemetry", 400, None);
  agent.tick(start + Duration::from_secs(20));
  assert!(agent.last_ok, "a refusal is not an outage");
  assert_eq!(agent.telemetry_pending(), 0);

  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("POST", "/telemetry", 429, Some("30"));
  let wait = agent.tick(start + Duration::from_secs(40));
  assert!(wait >= Duration::from_secs(30) && wait <= Duration::from_secs(45));
  assert_eq!(agent.telemetry_pending(), 1);
}
