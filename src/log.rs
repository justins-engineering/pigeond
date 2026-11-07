//! The daemon's own log: one line per event on stderr, with the `<N>` priority prefix journald
//! reads, so the journal keeps levels without a libsystemd dependency.
//!
//! Warnings and errors are also kept for upload to the pigeon's log route, which takes opaque
//! chunks; here they are plain UTF-8 lines. Every chunk is a billable message, so information
//! lines stay local, a line that repeats the one before it is not kept again (a fault that
//! warns every round would otherwise send a chunk every round), and at most one chunk goes per
//! round.

use std::sync::Mutex;

use crate::wire::MAX_LOG_CHUNK_BYTES;

static PENDING: Mutex<Vec<u8>> = Mutex::new(Vec::new());
/// The last line logged at any level, so a repeat is told from a fault that came back.
static PREVIOUS: Mutex<String> = Mutex::new(String::new());

/// A warning: something failed and will be retried.
pub fn warn(msg: &str) {
  emit("<4>", msg);
  if !repeats(msg) {
    keep("W ", msg);
  }
}

/// An error: something the operator has to fix.
pub fn error(msg: &str) {
  emit("<3>", msg);
  if !repeats(msg) {
    keep("E ", msg);
  }
}

/// Normal operation worth one line.
pub fn info(msg: &str) {
  emit("<6>", msg);
  repeats(msg);
}

/// Whether `msg` is the line logged just before, remembering it either way. The journal still
/// gets every line; only the upload skips a repeat.
fn repeats(msg: &str) -> bool {
  let Ok(mut previous) = PREVIOUS.lock() else {
    return false;
  };
  if *previous == msg {
    return true;
  }
  previous.clear();
  previous.push_str(msg);
  false
}

fn emit(prefix: &str, msg: &str) {
  let mut line = String::with_capacity(prefix.len() + msg.len() + 1);
  line.push_str(prefix);
  line.push_str(msg);
  line.push('\n');
  let _ = std::io::Write::write_all(&mut std::io::stderr().lock(), line.as_bytes());
}

/// Appends `<uptime> <level><msg>\n`, dropping the oldest whole lines past one chunk.
fn keep(level: &str, msg: &str) {
  let uptime = crate::telemetry::uptime_secs().unwrap_or(0).to_string();
  let mut line = Vec::with_capacity(uptime.len() + 1 + level.len() + msg.len() + 1);
  line.extend_from_slice(uptime.as_bytes());
  line.push(b' ');
  line.extend_from_slice(level.as_bytes());
  line.extend_from_slice(msg.as_bytes());
  line.push(b'\n');
  line.truncate(MAX_LOG_CHUNK_BYTES);
  let Ok(mut pending) = PENDING.lock() else {
    return;
  };
  pending.extend_from_slice(&line);
  if pending.len() > MAX_LOG_CHUNK_BYTES {
    let excess = pending.len() - MAX_LOG_CHUNK_BYTES;
    let cut = pending[excess..]
      .iter()
      .position(|&b| b == b'\n')
      .map_or(pending.len(), |i| excess + i + 1);
    pending.drain(..cut);
  }
}

/// The lines waiting for upload, at most one chunk.
pub fn pending_chunk() -> Option<Vec<u8>> {
  let pending = PENDING.lock().ok()?;
  (!pending.is_empty()).then(|| pending.clone())
}

/// Forgets the first `len` bytes, once a chunk of that size was accepted or refused for good.
pub fn consume(len: usize) {
  if let Ok(mut pending) = PENDING.lock() {
    let len = len.min(pending.len());
    pending.drain(..len);
  }
}

/// Joins message parts into one line without the formatting machinery.
pub fn line(parts: &[&str]) -> String {
  let mut out = String::with_capacity(parts.iter().map(|p| p.len()).sum());
  for part in parts {
    out.push_str(part);
  }
  out
}
