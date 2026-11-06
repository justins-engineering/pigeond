//! The daemon's own log: one line per event on stderr, with the `<N>` priority prefix journald
//! reads, so the journal keeps levels without a libsystemd dependency.

/// A warning: something failed and will be retried.
pub fn warn(msg: &str) {
  emit("<4>", msg);
}

/// An error: something the operator has to fix.
pub fn error(msg: &str) {
  emit("<3>", msg);
}

/// Normal operation worth one line.
pub fn info(msg: &str) {
  emit("<6>", msg);
}

fn emit(prefix: &str, msg: &str) {
  let mut line = String::with_capacity(prefix.len() + msg.len() + 1);
  line.push_str(prefix);
  line.push_str(msg);
  line.push('\n');
  let _ = std::io::Write::write_all(&mut std::io::stderr().lock(), line.as_bytes());
}

/// Joins message parts into one line without the formatting machinery.
pub fn line(parts: &[&str]) -> String {
  let mut out = String::with_capacity(parts.iter().map(|p| p.len()).sum());
  for part in parts {
    out.push_str(part);
  }
  out
}
