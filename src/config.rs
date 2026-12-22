//! The daemon's configuration file: a flat subset of TOML, one `key = value` per line.
//!
//! Every value here is plain: the bearer token lives in its own file ([`Config::token_path`]) so
//! this file can be world-readable and copied between signs with only the endpoint changed.

use std::path::{Path, PathBuf};

/// Where a sign's configuration is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyMode {
  /// Write the five `ipd_*` tables into Redis.
  Redis,
  /// Accept every config without touching anything, for a test bench with no sign software.
  Noop,
}

/// How to reach Redis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedisAddr {
  /// A Unix socket path.
  Unix(PathBuf),
  /// `host:port`.
  Tcp(String),
}

/// The parsed configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
  /// The pigeon's device URL as the dashboard shows it, `.../device/pigeons/<pigeon_id>`.
  pub endpoint: String,
  /// Optional cross-check: when set it must equal the endpoint's last path segment.
  pub pigeon_id: Option<String>,
  /// The token file used when systemd has not passed the token as a credential.
  pub token_file: PathBuf,
  /// Where [`crate::state::State`] is kept.
  pub state_file: PathBuf,
  /// Poll and telemetry cadence until a config carrying `telemetry_interval` is applied.
  pub default_interval_secs: u64,
  /// Where configs go.
  pub apply: ApplyMode,
  /// Redis, for [`ApplyMode::Redis`].
  pub redis: RedisAddr,
  /// When set, `PUBLISH`ed to after every Redis apply so the sign software can reload.
  pub redis_notify_channel: Option<String>,
  /// When set, `key=value` lines read from this file ride along with every telemetry reading.
  pub health_file: Option<PathBuf>,
  /// When set, firmware targets are downloaded here and handed to the root installer; see
  /// [`crate::update`]. An absolute path that must survive a slot change; it holds the state
  /// file unless `state_file` names another, which both slots must share as well.
  pub update_dir: Option<PathBuf>,
  /// Where the running slot is read. Not a file key: the kernel's, moved only by tests.
  pub cmdline_file: PathBuf,
  /// Created once a new firmware has polled and reported. Not a file key: the root gate unit
  /// that marks the slot good waits on this exact path, so it moves only in tests.
  pub checked_in_file: PathBuf,
}

/// Shortest cadence the daemon accepts, whatever a config asks for.
pub const MIN_INTERVAL_SECS: u64 = 5;
/// Longest cadence accepted from a config; a day keeps a sign visibly alive on the dashboard.
pub const MAX_INTERVAL_SECS: u64 = 86_400;

impl Config {
  /// Parses the file's text. `allow_http` permits an `http://` endpoint (the dev stack).
  pub fn parse(text: &str, allow_http: bool) -> Result<Config, String> {
    let mut endpoint = None;
    let mut pigeon_id = None;
    let mut token_file = PathBuf::from("/etc/pigeond/token");
    let mut state_file = None;
    let mut default_interval_secs = 60;
    let mut apply = ApplyMode::Redis;
    let mut redis = RedisAddr::Unix(PathBuf::from("/run/redis/redis.sock"));
    let mut redis_notify_channel = None;
    let mut health_file = None;
    let mut update_dir = None;

    for (index, raw) in text.lines().enumerate() {
      let line = raw.trim();
      if line.is_empty() || line.starts_with('#') {
        continue;
      }
      let at = |msg: &str| line_error(index + 1, msg);
      let Some((key, value)) = line.split_once('=') else {
        return Err(at("expected key = value"));
      };
      let key = key.trim();
      let value = parse_value(value.trim()).map_err(at)?;
      match key {
        "endpoint" => endpoint = Some(value.string().map_err(at)?),
        "pigeon_id" => pigeon_id = Some(value.string().map_err(at)?),
        "token_file" => token_file = PathBuf::from(value.string().map_err(at)?),
        "state_file" => state_file = Some(PathBuf::from(value.string().map_err(at)?)),
        "default_interval_secs" => default_interval_secs = value.int().map_err(at)?,
        "apply" => {
          apply = match value.string().map_err(at)?.as_str() {
            "redis" => ApplyMode::Redis,
            "noop" => ApplyMode::Noop,
            _ => return Err(at("apply must be \"redis\" or \"noop\"")),
          }
        }
        "redis" => redis = parse_redis(&value.string().map_err(at)?).map_err(at)?,
        "redis_notify_channel" => redis_notify_channel = Some(value.string().map_err(at)?),
        "health_file" => health_file = Some(PathBuf::from(value.string().map_err(at)?)),
        "update_dir" => {
          // The root units find these files at a fixed place, whatever directory the daemon
          // runs in.
          let dir = PathBuf::from(value.string().map_err(at)?);
          if !dir.is_absolute() {
            return Err(at("update_dir must be an absolute path"));
          }
          update_dir = Some(dir);
        }
        _ => return Err(at("unknown key")),
      }
    }

    let Some(endpoint) = endpoint else {
      return Err("endpoint is required".to_string());
    };
    let endpoint = endpoint.trim_end_matches('/').to_string();
    check_endpoint(&endpoint, pigeon_id.as_deref(), allow_http)?;
    if !(MIN_INTERVAL_SECS..=MAX_INTERVAL_SECS).contains(&default_interval_secs) {
      return Err("default_interval_secs must be between 5 and 86400".to_string());
    }
    // An A/B update replaces /var/lib with the slot, so the state goes where the bundle does.
    let state_file = match (state_file, &update_dir) {
      (Some(path), _) => path,
      (None, Some(dir)) => dir.join("state.json"),
      (None, None) => PathBuf::from("/var/lib/pigeond/state.json"),
    };
    Ok(Config {
      endpoint,
      pigeon_id,
      token_file,
      state_file,
      default_interval_secs,
      apply,
      redis,
      redis_notify_channel,
      health_file,
      update_dir,
      cmdline_file: PathBuf::from("/proc/cmdline"),
      checked_in_file: PathBuf::from("/run/pigeond/checked-in"),
    })
  }

  /// Reads and parses the file at `path`.
  pub fn load(path: &Path, allow_http: bool) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| {
      let mut msg = String::with_capacity(64);
      msg.push_str("cannot read config file: ");
      msg.push_str(&e.to_string());
      msg
    })?;
    Config::parse(&text, allow_http)
  }

  /// The token's path: systemd's `LoadCredential=token:...` copy when present, else
  /// [`Config::token_file`].
  pub fn token_path(&self) -> PathBuf {
    if let Some(dir) = std::env::var_os("CREDENTIALS_DIRECTORY") {
      let path = Path::new(&dir).join("token");
      if path.exists() {
        return path;
      }
    }
    self.token_file.clone()
  }
}

/// Reads the bearer token from `path`: one line, base64url. The error never quotes the file.
pub fn read_token(path: &Path) -> Result<String, String> {
  let text = std::fs::read_to_string(path).map_err(|e| {
    let mut msg = String::with_capacity(48);
    msg.push_str("cannot read token file: ");
    msg.push_str(&e.kind().to_string());
    msg
  })?;
  let token = text.trim();
  let base64url = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'=';
  if token.is_empty() || !token.bytes().all(base64url) {
    return Err("token file does not hold one base64url token".to_string());
  }
  Ok(token.to_string())
}

enum Value {
  Str(String),
  Int(u64),
}

impl Value {
  fn string(self) -> Result<String, &'static str> {
    match self {
      Value::Str(s) => Ok(s),
      Value::Int(_) => Err("expected a quoted string"),
    }
  }

  fn int(self) -> Result<u64, &'static str> {
    match self {
      Value::Int(n) => Ok(n),
      Value::Str(_) => Err("expected an integer"),
    }
  }
}

fn parse_value(text: &str) -> Result<Value, &'static str> {
  if let Some(rest) = text.strip_prefix('"') {
    let mut out = String::with_capacity(rest.len());
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
      match c {
        '"' => {
          let tail = chars.as_str().trim();
          if !tail.is_empty() && !tail.starts_with('#') {
            return Err("text after the closing quote");
          }
          return Ok(Value::Str(out));
        }
        '\\' => match chars.next() {
          Some('"') => out.push('"'),
          Some('\\') => out.push('\\'),
          _ => return Err("only \\\" and \\\\ escapes are supported"),
        },
        _ => out.push(c),
      }
    }
    return Err("unterminated string");
  }
  let bare = text.split('#').next().unwrap_or("").trim();
  bare
    .parse::<u64>()
    .map(Value::Int)
    .map_err(|_| "expected a quoted string or an integer")
}

fn parse_redis(text: &str) -> Result<RedisAddr, &'static str> {
  if let Some(path) = text.strip_prefix("unix:") {
    return Ok(RedisAddr::Unix(PathBuf::from(path)));
  }
  if let Some(addr) = text.strip_prefix("tcp:") {
    if addr
      .rsplit_once(':')
      .is_some_and(|(_, port)| port.parse::<u16>().is_ok())
    {
      return Ok(RedisAddr::Tcp(addr.to_string()));
    }
  }
  Err("redis must be \"unix:/path\" or \"tcp:host:port\"")
}

fn check_endpoint(endpoint: &str, pigeon_id: Option<&str>, allow_http: bool) -> Result<(), String> {
  let https = endpoint.starts_with("https://");
  if !https && !(allow_http && endpoint.starts_with("http://")) {
    return Err("endpoint must start with https:// (http:// only with --dev)".to_string());
  }
  let Some((base, id)) = endpoint.rsplit_once('/') else {
    return Err("endpoint must end in /device/pigeons/<pigeon_id>".to_string());
  };
  // A pigeon id is hex; refusing anything else catches a template's placeholder before the
  // daemon sends a doomed request that spends the site's shared failed-auth budget.
  let id_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
  if !base.ends_with("/device/pigeons") || id.is_empty() || !id.chars().all(id_char) {
    return Err("endpoint must end in /device/pigeons/<pigeon_id>".to_string());
  }
  if pigeon_id.is_some_and(|p| p != id) {
    return Err("pigeon_id does not match the endpoint".to_string());
  }
  Ok(())
}

fn line_error(line: usize, msg: &str) -> String {
  let line = line.to_string();
  let mut out = String::with_capacity(16 + line.len() + msg.len());
  out.push_str("config line ");
  out.push_str(&line);
  out.push_str(": ");
  out.push_str(msg);
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  const ID: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

  fn endpoint() -> String {
    let mut s = String::from("https://api.pidgeiot.com/device/pigeons/");
    s.push_str(ID);
    s
  }

  #[test]
  fn minimal_file_takes_defaults() {
    let mut text = String::from("endpoint = \"");
    text.push_str(&endpoint());
    text.push_str("\"\n");
    let cfg = Config::parse(&text, false).unwrap();
    assert_eq!(cfg.endpoint, endpoint());
    assert_eq!(cfg.default_interval_secs, 60);
    assert_eq!(cfg.apply, ApplyMode::Redis);
    assert_eq!(
      cfg.redis,
      RedisAddr::Unix(PathBuf::from("/run/redis/redis.sock"))
    );
    assert_eq!(cfg.token_file, PathBuf::from("/etc/pigeond/token"));
    assert_eq!(cfg.state_file, PathBuf::from("/var/lib/pigeond/state.json"));
    assert_eq!(cfg.update_dir, None);
  }

  #[test]
  fn update_dir_takes_the_state_file_unless_one_is_named() {
    let mut text = String::from("endpoint = \"");
    text.push_str(&endpoint());
    text.push_str("\"\nupdate_dir = \"/data/pigeond\"\n");
    let cfg = Config::parse(&text, false).unwrap();
    assert_eq!(cfg.update_dir, Some(PathBuf::from("/data/pigeond")));
    assert_eq!(cfg.state_file, PathBuf::from("/data/pigeond/state.json"));
    text.push_str("state_file = \"/data/s.json\"\n");
    let cfg = Config::parse(&text, false).unwrap();
    assert_eq!(cfg.state_file, PathBuf::from("/data/s.json"));
  }

  #[test]
  fn full_file_parses() {
    let mut text = String::from("# a sign\nendpoint = \"");
    text.push_str(&endpoint());
    text.push_str("/\"  # trailing slash is dropped\npigeon_id = \"");
    text.push_str(ID);
    text.push_str(
      "\"\ntoken_file = \"/tmp/t\"\nstate_file = \"/tmp/s.json\"\ndefault_interval_secs = 30\n\
       apply = \"noop\"\nredis = \"tcp:127.0.0.1:6379\"\nredis_notify_channel = \"ipd\"\n\
       health_file = \"/run/sign/health\"\n",
    );
    let cfg = Config::parse(&text, false).unwrap();
    assert_eq!(cfg.endpoint, endpoint());
    assert_eq!(cfg.pigeon_id.as_deref(), Some(ID));
    assert_eq!(cfg.default_interval_secs, 30);
    assert_eq!(cfg.apply, ApplyMode::Noop);
    assert_eq!(cfg.redis, RedisAddr::Tcp("127.0.0.1:6379".to_string()));
    assert_eq!(cfg.redis_notify_channel.as_deref(), Some("ipd"));
    assert_eq!(cfg.health_file, Some(PathBuf::from("/run/sign/health")));
  }

  #[test]
  fn refuses_bad_files() {
    let ok = {
      let mut s = String::from("endpoint = \"");
      s.push_str(&endpoint());
      s.push_str("\"\n");
      s
    };
    let with = |extra: &str| {
      let mut s = ok.clone();
      s.push_str(extra);
      Config::parse(&s, false)
    };
    assert!(Config::parse("", false).is_err());
    assert!(with("colour = \"blue\"\n").is_err());
    assert!(with("default_interval_secs = 1\n").is_err());
    assert!(with("default_interval_secs = \"60\"\n").is_err());
    assert!(with("apply = \"xml\"\n").is_err());
    assert!(with("redis = \"localhost\"\n").is_err());
    assert!(with("pigeon_id = \"other\"\n").is_err());
    assert!(with("update_dir = \"data/pigeond\"\n").is_err());
    assert!(with("update_dir = \"\"\n").is_err());
    assert!(with("endpoint\n").is_err());
    assert!(Config::parse("endpoint = \"https://x/device/pigeons/\"\n", false).is_err());
    assert!(Config::parse("endpoint = \"https://x/pigeons/abc\"\n", false).is_err());
    let template = "endpoint = \"https://x/device/pigeons/<pigeon_id>\"\n";
    assert!(Config::parse(template, false).is_err());
  }

  #[test]
  fn http_needs_dev() {
    let text = "endpoint = \"http://127.0.0.1:8787/device/pigeons/abc\"\n";
    assert!(Config::parse(text, false).is_err());
    assert!(Config::parse(text, true).is_ok());
  }

  #[test]
  fn token_file_is_trimmed_and_checked() {
    let dir = crate::test_dir("config");
    let path = dir.join("token");
    std::fs::write(&path, "AQID-_x\n").unwrap();
    assert_eq!(read_token(&path).unwrap(), "AQID-_x");
    std::fs::write(&path, "two words\n").unwrap();
    assert!(read_token(&path).is_err());
    assert!(read_token(&dir.join("missing")).is_err());
  }
}
