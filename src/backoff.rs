//! How long to wait after a failed request.
//!
//! Failed device authentications are budgeted per source address at the edge (10 a minute), and
//! many signs at one site share an address. Signs provisioned together also expire together, so
//! every hold carries random jitter on top of its floor: a lockstep retry from a dozen signs
//! behind one NAT would spend the shared budget and lock out healthy neighbours. An auth hold
//! spreads over a whole floor rather than half of one, so a dozen expired signs average under
//! ten failures a minute from the first hold on.

use std::time::Duration;

/// Why a request failed, as far as waiting is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
  /// `401`: the token is wrong, expired or revoked.
  Auth,
  /// `429`, with its `Retry-After` in seconds when the server sent one.
  RateLimited(Option<u64>),
  /// A network error, a `5xx`, or any other answer worth retrying soon.
  Transient,
  /// A firmware download that did not complete and has tries left.
  Download,
}

/// First hold after a `401`.
pub const AUTH_FIRST_SECS: u64 = 60;
/// Longest hold after repeated `401`s.
pub const AUTH_MAX_SECS: u64 = 15 * 60;
/// First hold after a transient failure.
pub const TRANSIENT_FIRST_SECS: u64 = 5;
/// First hold after a failed firmware download. Every try fetches the whole image and the tries
/// are few, so they are spread over minutes: an outage of seconds must not spend them all.
pub const DOWNLOAD_FIRST_SECS: u64 = 60;
/// Longest hold after repeated failed downloads.
pub const DOWNLOAD_MAX_SECS: u64 = 15 * 60;
/// Longest `Retry-After` honoured; a larger value is a server fault, not a plan.
pub const RETRY_AFTER_MAX_SECS: u64 = 3600;

/// Consecutive-failure state. A success resets it.
#[derive(Debug, Default)]
pub struct Backoff {
  auth_failures: u32,
  transient_failures: u32,
  download_failures: u32,
}

impl Backoff {
  /// Forgets every failure: the next one starts from its first hold.
  pub fn on_success(&mut self) {
    *self = Backoff::default();
  }

  /// The hold before the next attempt. `interval_secs` is the normal poll cadence, which caps
  /// the transient backoff: retrying slower than a healthy poll would only delay recovery.
  pub fn on_failure(&mut self, failure: Failure, interval_secs: u64, rng: &mut Rng) -> Duration {
    let floor = match failure {
      Failure::Auth => {
        let hold = doubled(AUTH_FIRST_SECS, self.auth_failures).min(AUTH_MAX_SECS);
        self.auth_failures = self.auth_failures.saturating_add(1);
        return Duration::from_millis(spread(hold, hold, rng));
      }
      Failure::RateLimited(Some(secs)) => secs.clamp(1, RETRY_AFTER_MAX_SECS),
      Failure::Download => {
        let hold = doubled(DOWNLOAD_FIRST_SECS, self.download_failures).min(DOWNLOAD_MAX_SECS);
        self.download_failures = self.download_failures.saturating_add(1);
        hold
      }
      Failure::RateLimited(None) | Failure::Transient => {
        let cap = interval_secs.max(TRANSIENT_FIRST_SECS);
        let hold = doubled(TRANSIENT_FIRST_SECS, self.transient_failures).min(cap);
        self.transient_failures = self.transient_failures.saturating_add(1);
        hold
      }
    };
    Duration::from_millis(spread(floor, floor / 2, rng))
  }
}

fn doubled(first: u64, times: u32) -> u64 {
  first.saturating_mul(1u64.checked_shl(times.min(32)).unwrap_or(u64::MAX))
}

/// `floor` seconds plus up to `extra` more at random, in milliseconds: never shorter than the
/// floor.
fn spread(floor_secs: u64, extra_secs: u64, rng: &mut Rng) -> u64 {
  let floor_ms = floor_secs.saturating_mul(1000);
  floor_ms.saturating_add(rng.below(extra_secs.saturating_mul(1000) + 1))
}

/// A small xorshift generator for jitter. Not for anything secret.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
  /// Seeded from the kernel, falling back to the clock and pid where `/dev/urandom` is absent.
  pub fn from_os() -> Rng {
    let mut seed = [0u8; 8];
    let read = std::fs::File::open("/dev/urandom")
      .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut seed));
    let mut value = u64::from_le_bytes(seed);
    if read.is_err() || value == 0 {
      let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
      value = nanos ^ (u64::from(std::process::id()) << 32) ^ 0x9e37_79b9_7f4a_7c15;
    }
    Rng::seeded(value)
  }

  /// A generator with a fixed seed, for tests; a zero seed is replaced, as xorshift needs one.
  pub fn seeded(seed: u64) -> Rng {
    Rng(seed.max(1))
  }

  /// The next value.
  pub fn next_u64(&mut self) -> u64 {
    let mut x = self.0;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    self.0 = x;
    x
  }

  /// A value in `0..n`, or 0 when `n` is 0.
  pub fn below(&mut self, n: u64) -> u64 {
    if n == 0 {
      0
    } else {
      self.next_u64() % n
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
  }

  #[test]
  fn auth_holds_double_from_a_minute_to_fifteen() {
    let mut rng = Rng::seeded(7);
    let mut b = Backoff::default();
    let floors = [60.0, 120.0, 240.0, 480.0, 900.0, 900.0];
    for floor in floors {
      let hold = secs(b.on_failure(Failure::Auth, 60, &mut rng));
      assert!(
        hold >= floor && hold <= floor * 2.0,
        "{hold} outside {floor}..2x"
      );
    }
    b.on_success();
    let hold = secs(b.on_failure(Failure::Auth, 60, &mut rng));
    assert!((60.0..=120.0).contains(&hold));
  }

  #[test]
  fn transient_holds_are_capped_by_the_interval() {
    let mut rng = Rng::seeded(11);
    let mut b = Backoff::default();
    let floors = [5.0, 10.0, 20.0, 30.0, 30.0];
    for floor in floors {
      let hold = secs(b.on_failure(Failure::Transient, 30, &mut rng));
      assert!(
        hold >= floor && hold <= floor * 1.5,
        "{hold} outside {floor}..1.5x"
      );
    }
  }

  #[test]
  fn download_holds_double_from_a_minute_whatever_the_interval() {
    let mut rng = Rng::seeded(5);
    let mut b = Backoff::default();
    let floors = [60.0, 120.0, 240.0, 480.0, 900.0, 900.0];
    for floor in floors {
      let hold = secs(b.on_failure(Failure::Download, 5, &mut rng));
      assert!(
        hold >= floor && hold <= floor * 1.5,
        "{hold} outside {floor}..1.5x"
      );
    }
  }

  #[test]
  fn retry_after_is_honoured_and_bounded() {
    let mut rng = Rng::seeded(3);
    let mut b = Backoff::default();
    let hold = secs(b.on_failure(Failure::RateLimited(Some(42)), 60, &mut rng));
    assert!((42.0..=63.0).contains(&hold));
    let hold = secs(b.on_failure(Failure::RateLimited(Some(10_000_000)), 60, &mut rng));
    assert!(hold <= 3600.0 * 1.5);
    let hold = secs(b.on_failure(Failure::RateLimited(None), 60, &mut rng));
    assert!(hold >= 5.0);
  }

  #[test]
  fn jitter_spreads_signs_that_fail_together() {
    let mut holds: Vec<u128> = (1u64..=12)
      .map(|seed| {
        let mut rng = Rng::seeded(seed.wrapping_mul(0x2545_f491_4f6c_dd1d));
        Backoff::default()
          .on_failure(Failure::Auth, 60, &mut rng)
          .as_millis()
      })
      .collect();
    holds.sort_unstable();
    holds.dedup();
    assert!(
      holds.len() >= 10,
      "twelve signs landed on {} distinct holds",
      holds.len()
    );
    assert!(holds.iter().all(|&ms| (60_000..=120_000).contains(&ms)));
  }
}
