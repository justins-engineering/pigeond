//! A firmware target on a daemon with no `update_dir`. Its own test binary: the log buffer is
//! process-wide.

mod common;

use std::time::{Duration, Instant};

use common::{agent, scratch, MockDovecote, TOKEN};
use pigeond::apply::NoopApply;

const LOGS: &str = "/device/pigeons/pigeon-under-test/logs";
const TELEMETRY: &str = "/device/pigeons/pigeon-under-test/telemetry";
const WARNING: &str = "firmware target not acted on: no update_dir configured";

#[test]
fn a_firmware_target_is_warned_once_and_never_reported_applied() {
  let dir = scratch("update-unsupported");
  let dovecote = MockDovecote::start(TOKEN);
  {
    let mut p = dovecote.pigeon.lock().unwrap();
    p.image = b"an image".to_vec();
    let sha = "0".repeat(64);
    let config = serde_json::json!({
      "ipd_layout": {"rows": 1},
      "firmware": {"version": "1.1", "size": 8, "sha256": sha},
    });
    p.put_target(&config.to_string());
  }
  let start = Instant::now();
  let mut agent = agent(&dir, &dovecote, Box::new(NoopApply), "boot-1");
  agent.tick(start);
  assert!(agent.last_ok);
  // Another warning in between, so a second firmware warning could not pass as a repeat.
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("GET", "/shadow", 503, None);
  for i in 1..5 {
    agent.tick(start + Duration::from_secs(i * 60));
  }
  assert!(agent.last_ok);

  let p = dovecote.pigeon.lock().unwrap();
  assert!(p.requests.iter().all(|r| !r.path.ends_with("/firmware")));
  assert!(p.current_version < p.target_version);
  let current: serde_json::Value = serde_json::from_str(&p.current_config).unwrap();
  assert_eq!(current, serde_json::json!({"ipd_layout": {"rows": 1}}));
  let text: String = p
    .requests_to("POST", LOGS)
    .iter()
    .map(|r| String::from_utf8(r.body.clone()).unwrap())
    .collect();
  assert_eq!(text.matches(WARNING).count(), 1, "{text}");
  assert!(text.contains("backend unreachable"), "{text}");
  for post in p.requests_to("POST", TELEMETRY) {
    let body = String::from_utf8(post.body).unwrap();
    assert!(!body.contains("update_state"), "{body}");
  }
}
