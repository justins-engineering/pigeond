//! Log upload against the mock backend. Its own test binary: the log buffer is process-wide.

mod common;

use std::time::{Duration, Instant};

use common::{agent, scratch, MockDovecote};
use pigeond::apply::NoopApply;

const LOGS: &str = "/device/pigeons/pigeon-under-test/logs";

#[test]
fn warnings_are_uploaded_once_in_one_chunk_and_kept_through_an_outage() {
  let dir = scratch("logs");
  let dovecote = MockDovecote::start(common::TOKEN);
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .put_target(r#"{"ipd_layout":"bad"}"#);
  let start = Instant::now();
  let mut agent = agent(&dir, &dovecote, Box::new(NoopApply), "boot");

  // The bad config logs a warning; the log upload then fails once and is kept.
  dovecote
    .pigeon
    .lock()
    .unwrap()
    .force("POST", "/logs", 503, None);
  agent.tick(start);
  assert!(!agent.last_ok);
  let first = dovecote.pigeon.lock().unwrap().requests_to("POST", LOGS);
  assert!(!first[0].body.is_empty());

  agent.tick(start + Duration::from_secs(20));
  let posts = dovecote.pigeon.lock().unwrap().requests_to("POST", LOGS);
  assert_eq!(posts.len(), 2);
  let text = String::from_utf8(posts[1].body.clone()).unwrap();
  assert!(
    text.contains(" W target_version 2 not applied: bad_table:ipd_layout\n"),
    "{text}"
  );
  assert!(
    text.contains("retrying in"),
    "the failed upload's own warning rides along"
  );
  assert!(!text.contains(common::TOKEN));
  assert_eq!(posts[1].headers["content-type"], "application/octet-stream");

  // Nothing new to say: no upload, so no billable message.
  pigeond::log::consume(usize::MAX);
  agent.tick(start + Duration::from_secs(40));
  let before = dovecote
    .pigeon
    .lock()
    .unwrap()
    .requests_to("POST", LOGS)
    .len();
  agent.tick(start + Duration::from_secs(60));
  assert_eq!(
    dovecote
      .pigeon
      .lock()
      .unwrap()
      .requests_to("POST", LOGS)
      .len(),
    before
  );

  // A flood keeps only the newest lines, inside one 16 KiB chunk.
  for i in 0..2000 {
    pigeond::log::warn(&pigeond::log::line(&["flood line ", &i.to_string()]));
  }
  agent.tick(start + Duration::from_secs(80));
  let posts = dovecote.pigeon.lock().unwrap().requests_to("POST", LOGS);
  let last = posts.last().unwrap();
  assert!(last.body.len() <= 16 * 1024);
  let text = String::from_utf8(last.body.clone()).unwrap();
  assert!(text.contains("flood line 1999\n"));
  assert!(!text.contains("flood line 0\n"));
  assert!(
    text.split('\n').next().unwrap().split(' ').nth(1) == Some("W"),
    "whole lines only"
  );
}
