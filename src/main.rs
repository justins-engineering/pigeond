//! `pigeond [--config PATH] [--dev] [--once]`: run the PidgeIoT device client.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use pigeond::agent::Agent;
use pigeond::apply::{Apply, NoopApply, RedisApply};
use pigeond::backoff::Rng;
use pigeond::client::Client;
use pigeond::config::{read_token, ApplyMode, Config};
use pigeond::{log, state};

const USAGE: &str = "usage: pigeond [--config PATH] [--dev] [--once]\n\
  --config PATH  configuration file (default /etc/pigeond/pigeond.toml)\n\
  --dev          allow an http:// endpoint, for the local dev stack (debug builds only)\n\
  --once         run one round and exit 0 if it reached the backend\n";

fn main() {
  let mut config_path = PathBuf::from("/etc/pigeond/pigeond.toml");
  let mut dev = false;
  let mut once = false;
  let mut args = std::env::args().skip(1);
  while let Some(arg) = args.next() {
    match arg.as_str() {
      "--config" => match args.next() {
        Some(p) => config_path = PathBuf::from(p),
        None => exit_usage(),
      },
      // A release binary on a sign must never send its token in cleartext.
      "--dev" if cfg!(debug_assertions) => dev = true,
      "--dev" => fail("--dev is refused by a release build"),
      "--once" => once = true,
      "--version" => {
        println!("{}", pigeond::client::USER_AGENT);
        return;
      }
      "--help" | "-h" => {
        print!("{USAGE}");
        return;
      }
      _ => exit_usage(),
    }
  }

  let config = Config::load(&config_path, dev).unwrap_or_else(|e| fail(&e));
  let token_path = config.token_path();
  let token = read_token(&token_path).unwrap_or_else(|e| fail(&e));
  let client = Client::new(&config.endpoint, &token, dev);
  let apply: Box<dyn Apply> = match config.apply {
    ApplyMode::Redis => Box::new(RedisApply {
      addr: config.redis.clone(),
      notify_channel: config.redis_notify_channel.clone(),
    }),
    ApplyMode::Noop => Box::new(NoopApply),
  };
  log::info(&log::line(&[
    pigeond::client::USER_AGENT,
    " starting for ",
    &config.endpoint,
  ]));
  let mut agent = Agent::new(
    config,
    client,
    apply,
    state::boot_id(),
    token_path,
    Rng::from_os(),
  );
  // Signs at one site boot together after a power cut. A random start inside one interval keeps
  // them out of step, which matters most when their tokens expired together. A pending install
  // does not wait: a new slot has to check in before the gate's wait runs out.
  if !once && !agent.install_pending() {
    let interval_ms = agent.interval_secs().saturating_mul(1000);
    let start = Duration::from_millis(Rng::from_os().below(interval_ms));
    let secs = start.as_secs().to_string();
    log::info(&log::line(&["first round in ", &secs, " s"]));
    std::thread::sleep(start);
  }
  loop {
    let wait = agent.tick(Instant::now());
    if once {
      std::process::exit(if agent.last_ok { 0 } else { 1 });
    }
    std::thread::sleep(wait);
  }
}

fn exit_usage() -> ! {
  eprint!("{USAGE}");
  std::process::exit(2);
}

fn fail(msg: &str) -> ! {
  log::error(msg);
  std::process::exit(1);
}
