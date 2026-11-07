//! A fault that warns every round. Its own test binary: the log buffer is process-wide.

mod common;

use std::time::{Duration, Instant};

use common::{agent, scratch, MockDovecote};
use pigeond::apply::RedisApply;

const LOGS: &str = "/device/pigeons/pigeon-under-test/logs";

#[test]
fn a_warning_repeated_every_round_is_uploaded_once() {
  let dir = scratch("log-repeats");
  let dovecote = MockDovecote::start(common::TOKEN);
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"ipd_layout":{}}"#);
  let gone = RedisApply {
    addr: pigeond::config::RedisAddr::Unix(dir.join("absent.sock")),
    notify_channel: None,
  };
  let start = Instant::now();
  let mut agent = agent(&dir, &dovecote, Box::new(gone), "boot");
  for round in 0..10u64 {
    agent.tick(start + Duration::from_secs(round * 20));
    assert!(agent.last_ok, "the backend answered every round");
  }
  let posts = dovecote.pigeon.lock().unwrap().requests_to("POST", LOGS);
  assert_eq!(posts.len(), 1, "one chunk for ten identical warnings");
  let text = String::from_utf8(posts[0].body.clone()).unwrap();
  assert_eq!(text.matches("not applied: redis_down").count(), 1, "{text}");

  // The same fault coming back after something else happened is new again.
  pigeond::log::warn("something else");
  agent.tick(start + Duration::from_secs(220));
  let posts = dovecote.pigeon.lock().unwrap().requests_to("POST", LOGS);
  assert_eq!(posts.len(), 2);
  let text = String::from_utf8(posts[1].body.clone()).unwrap();
  assert!(text.contains("something else\n"), "{text}");
  assert!(text.contains("not applied: redis_down\n"), "{text}");
}
