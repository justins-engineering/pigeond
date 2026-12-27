//! Mock peers for the integration tests: a Redis that speaks enough RESP2 for the daemon.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use pigeond::agent::Agent;
use pigeond::apply::Apply;
use pigeond::backoff::Rng;
use pigeond::client::Client;
use pigeond::config::Config;
use pigeond::resp::{parse, Reply};

/// What the mock Redis has seen and holds.
#[derive(Default)]
pub struct RedisLog {
  pub commands: Vec<Vec<String>>,
  pub store: BTreeMap<String, String>,
  pub published: Vec<(String, String)>,
  /// When set, every `SET` is answered with an error.
  pub refuse_set: bool,
}

pub struct MockRedis {
  pub addr: pigeond::config::RedisAddr,
  pub log: Arc<Mutex<RedisLog>>,
}

impl MockRedis {
  pub fn tcp() -> MockRedis {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(RedisLog::default()));
    let shared = log.clone();
    std::thread::spawn(move || {
      for stream in listener.incoming().flatten() {
        let shared = shared.clone();
        std::thread::spawn(move || serve(stream, shared));
      }
    });
    let mut host = String::from("127.0.0.1:");
    host.push_str(&port.to_string());
    MockRedis {
      addr: pigeond::config::RedisAddr::Tcp(host),
      log,
    }
  }

  pub fn unix(path: &Path) -> MockRedis {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).unwrap();
    let log = Arc::new(Mutex::new(RedisLog::default()));
    let shared = log.clone();
    std::thread::spawn(move || {
      for stream in listener.incoming().flatten() {
        let shared = shared.clone();
        std::thread::spawn(move || serve(stream, shared));
      }
    });
    MockRedis {
      addr: pigeond::config::RedisAddr::Unix(path.to_path_buf()),
      log,
    }
  }

  /// Every command name seen, in order, leaving out the health check's `PING`s.
  pub fn names(&self) -> Vec<String> {
    let log = self.log.lock().unwrap();
    log
      .commands
      .iter()
      .map(|c| c[0].clone())
      .filter(|n| n != "PING")
      .collect()
  }

  /// Times the health check pinged.
  pub fn pings(&self) -> usize {
    let log = self.log.lock().unwrap();
    log.commands.iter().filter(|c| c[0] == "PING").count()
  }

  pub fn clear(&self) {
    let mut log = self.log.lock().unwrap();
    log.commands.clear();
    log.published.clear();
  }
}

fn serve<S: Read + Write>(stream: S, log: Arc<Mutex<RedisLog>>) {
  let mut reader = BufReader::new(stream);
  let mut queued: Option<Vec<(String, String)>> = None;
  loop {
    let Ok(Reply::Array(Some(items))) = parse(&mut reader) else {
      return;
    };
    let args: Vec<String> = items
      .into_iter()
      .map(|r| match r {
        Reply::Bulk(Some(b)) => String::from_utf8(b).unwrap(),
        _ => String::new(),
      })
      .collect();
    let reply: Vec<u8> = {
      let mut log = log.lock().unwrap();
      log.commands.push(args.clone());
      match args[0].as_str() {
        "PING" => b"+PONG\r\n".to_vec(),
        "MULTI" => {
          queued = Some(Vec::new());
          b"+OK\r\n".to_vec()
        }
        "SET" if log.refuse_set => b"-ERR refused\r\n".to_vec(),
        "SET" => match queued.as_mut() {
          Some(q) => {
            q.push((args[1].clone(), args[2].clone()));
            b"+QUEUED\r\n".to_vec()
          }
          None => {
            log.store.insert(args[1].clone(), args[2].clone());
            b"+OK\r\n".to_vec()
          }
        },
        "EXEC" => {
          let q = queued.take().unwrap_or_default();
          let mut out = Vec::new();
          out.extend_from_slice(b"*");
          out.extend_from_slice(q.len().to_string().as_bytes());
          out.extend_from_slice(b"\r\n");
          for (k, v) in q {
            log.store.insert(k, v);
            out.extend_from_slice(b"+OK\r\n");
          }
          out
        }
        "DISCARD" => {
          queued = None;
          b"+OK\r\n".to_vec()
        }
        "PUBLISH" => {
          log.published.push((args[1].clone(), args[2].clone()));
          b":1\r\n".to_vec()
        }
        _ => b"-ERR unknown command\r\n".to_vec(),
      }
    };
    if reader.get_mut().write_all(&reply).is_err() {
      return;
    }
  }
}

/// A fresh directory for one test under cargo's own `target/tmp`, not the system temp dir.
pub fn scratch(name: &str) -> PathBuf {
  let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
  let _ = std::fs::remove_dir_all(&dir);
  std::fs::create_dir_all(&dir).unwrap();
  dir
}

/// One request the mock backend received.
#[derive(Debug, Clone)]
pub struct Request {
  pub method: String,
  pub path: String,
  pub headers: BTreeMap<String, String>,
  pub body: Vec<u8>,
}

/// The mock backend's model of one pigeon: its shadow and what the device sent.
pub struct Pigeon {
  pub token: String,
  pub target_version: i32,
  pub current_version: i32,
  pub target_config: String,
  pub current_config: String,
  pub requests: Vec<Request>,
  /// Statuses to answer with instead, as (method, route, status, Retry-After), each consumed by
  /// the next matching request.
  pub forced: Vec<(String, String, u16, Option<String>)>,
  /// The image `GET /firmware` serves whole; none is a 404, as when no target names one.
  pub image: Vec<u8>,
  /// When set, the next image served stops after this many bytes, as on a link that drops.
  pub image_cut: Option<usize>,
}

impl Pigeon {
  /// Sets a new target, bumping the version only when the config changes, as dovecote does.
  pub fn put_target(&mut self, config: &str) {
    if self.target_config != config {
      self.target_config = config.to_string();
      self.target_version += 1;
    }
  }

  pub fn force(&mut self, method: &str, route: &str, status: u16, retry_after: Option<&str>) {
    let retry_after = retry_after.map(str::to_string);
    self
      .forced
      .push((method.to_string(), route.to_string(), status, retry_after));
  }

  pub fn requests_to(&self, method: &str, path: &str) -> Vec<Request> {
    self
      .requests
      .iter()
      .filter(|r| r.method == method && r.path == path)
      .cloned()
      .collect()
  }
}

pub struct MockDovecote {
  /// The pigeon's device URL, `http://127.0.0.1:<port>/device/pigeons/<id>`.
  pub endpoint: String,
  pub pigeon: Arc<Mutex<Pigeon>>,
}

pub const PIGEON_ID: &str = "pigeon-under-test";

impl MockDovecote {
  pub fn start(token: &str) -> MockDovecote {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let pigeon = Arc::new(Mutex::new(Pigeon {
      token: token.to_string(),
      target_version: 1,
      current_version: 0,
      target_config: "{}".to_string(),
      current_config: "{}".to_string(),
      requests: Vec::new(),
      forced: Vec::new(),
      image: Vec::new(),
      image_cut: None,
    }));
    let shared = pigeon.clone();
    std::thread::spawn(move || {
      for stream in listener.incoming().flatten() {
        let shared = shared.clone();
        std::thread::spawn(move || handle(stream, shared));
      }
    });
    let mut endpoint = String::from("http://127.0.0.1:");
    endpoint.push_str(&port.to_string());
    endpoint.push_str("/device/pigeons/");
    endpoint.push_str(PIGEON_ID);
    MockDovecote { endpoint, pigeon }
  }
}

fn read_request(stream: &mut impl Read) -> Option<Request> {
  let mut buf = Vec::new();
  let mut byte = [0u8; 1];
  while !buf.ends_with(b"\r\n\r\n") {
    if stream.read(&mut byte).ok()? == 0 {
      return None;
    }
    buf.push(byte[0]);
  }
  let head = String::from_utf8(buf).ok()?;
  let mut lines = head.split("\r\n");
  let mut first = lines.next()?.split(' ');
  let method = first.next()?.to_string();
  let path = first.next()?.to_string();
  let mut headers = BTreeMap::new();
  for line in lines.filter(|l| !l.is_empty()) {
    let (k, v) = line.split_once(':')?;
    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
  }
  let len: usize = headers
    .get("content-length")
    .and_then(|v| v.parse().ok())
    .unwrap_or(0);
  let mut body = vec![0u8; len];
  stream.read_exact(&mut body).ok()?;
  Some(Request {
    method,
    path,
    headers,
    body,
  })
}

fn handle(mut stream: std::net::TcpStream, pigeon: Arc<Mutex<Pigeon>>) {
  let Some(request) = read_request(&mut stream) else {
    return;
  };
  let image = request.method == "GET" && request.path.ends_with("/firmware");
  let (status, body, retry_after) = answer(&pigeon, request);
  let cut = match (image, status) {
    (true, 200) => pigeon.lock().unwrap().image_cut.take(),
    _ => None,
  };
  let mut out = String::from("HTTP/1.1 ");
  out.push_str(&status.to_string());
  out.push_str(" X\r\nConnection: close\r\nContent-Length: ");
  out.push_str(&body.len().to_string());
  out.push_str("\r\n");
  if let Some(secs) = retry_after {
    out.push_str("Retry-After: ");
    out.push_str(&secs);
    out.push_str("\r\n");
  }
  out.push_str("\r\n");
  let _ = stream.write_all(out.as_bytes());
  let _ = stream.write_all(&body[..cut.unwrap_or(body.len())]);
}

fn answer(pigeon: &Arc<Mutex<Pigeon>>, request: Request) -> (u16, Vec<u8>, Option<String>) {
  let mut p = pigeon.lock().unwrap();
  p.requests.push(request.clone());
  let mut prefix = String::from("/device/pigeons/");
  prefix.push_str(PIGEON_ID);
  let Some(route) = request.path.strip_prefix(&prefix).map(str::to_string) else {
    return (404, b"Not Found".to_vec(), None);
  };
  let matches =
    |(m, r, _, _): &(String, String, u16, Option<String>)| *m == request.method && *r == route;
  if let Some(i) = p.forced.iter().position(matches) {
    let (_, _, status, retry_after) = p.forced.remove(i);
    return (status, b"forced".to_vec(), retry_after);
  }
  let mut bearer = String::from("Bearer ");
  bearer.push_str(&p.token);
  if request.headers.get("authorization") != Some(&bearer) {
    return (401, b"Unauthorized".to_vec(), None);
  }
  let shadow = |p: &Pigeon| {
    serde_json::json!({
      "target_version": p.target_version,
      "current_version": p.current_version,
      "target_config": p.target_config,
      "current_config": p.current_config,
      "updated_at": 1_784_302_765,
    })
    .to_string()
    .into_bytes()
  };
  match (request.method.as_str(), route.as_str()) {
    ("GET", "/shadow") => (200, shadow(&p), None),
    ("POST", "/shadow") => {
      let Ok(v) = serde_json::from_slice::<serde_json::Value>(&request.body) else {
        return (400, b"Bad Request".to_vec(), None);
      };
      p.current_config = v["current_config"].to_string();
      p.current_version = v["current_version"].as_i64().unwrap() as i32;
      (200, shadow(&p), None)
    }
    ("GET", "/firmware") if p.image.is_empty() => (404, b"Not Found".to_vec(), None),
    ("GET", "/firmware") => (200, p.image.clone(), None),
    ("POST", "/telemetry") => (200, request.body.clone(), None),
    ("POST", "/logs") if request.body.is_empty() => (400, b"empty".to_vec(), None),
    ("POST", "/logs") if request.body.len() > 16 * 1024 => (413, b"too big".to_vec(), None),
    ("POST", "/logs") => (200, Vec::new(), None),
    _ => (404, b"Not Found".to_vec(), None),
  }
}

pub const TOKEN: &str = "AQAAAAB0b2tlbi1mb3ItdGVzdHM";

pub fn config(dir: &Path, endpoint: &str) -> Config {
  let mut text = String::from("endpoint = \"");
  text.push_str(endpoint);
  text.push_str("\"\ndefault_interval_secs = 20\nstate_file = \"");
  text.push_str(dir.join("state.json").to_str().unwrap());
  text.push_str("\"\ntoken_file = \"");
  text.push_str(dir.join("token").to_str().unwrap());
  text.push_str("\"\n");
  Config::parse(&text, true).unwrap()
}

pub fn agent(dir: &Path, dovecote: &MockDovecote, apply: Box<dyn Apply>, boot: &str) -> Agent {
  std::fs::write(dir.join("token"), TOKEN).unwrap();
  let cfg = config(dir, &dovecote.endpoint);
  let client = Client::new(&cfg.endpoint, TOKEN, true);
  Agent::new(
    cfg,
    client,
    apply,
    boot.to_string(),
    dir.join("token"),
    Rng::seeded(42),
  )
}

/// The daemon's files on an A/B device, under one test directory: `data` is the update dir
/// that survives a slot change, `run/checked-in` the gate's file, `cmdline` the kernel's.
pub fn update_agent(
  dir: &Path,
  dovecote: &MockDovecote,
  apply: Box<dyn Apply>,
  boot: &str,
  slot: &str,
) -> Agent {
  std::fs::create_dir_all(dir.join("data")).unwrap();
  std::fs::write(dir.join("token"), TOKEN).unwrap();
  let mut cmdline = String::from("root=/dev/vda2 rauc.slot=");
  cmdline.push_str(slot);
  cmdline.push_str(" console=ttyS0\n");
  std::fs::write(dir.join("cmdline"), cmdline).unwrap();
  let mut text = String::from("endpoint = \"");
  text.push_str(&dovecote.endpoint);
  text.push_str("\"\ndefault_interval_secs = 20\nupdate_dir = \"");
  text.push_str(dir.join("data").to_str().unwrap());
  text.push_str("\"\ntoken_file = \"");
  text.push_str(dir.join("token").to_str().unwrap());
  text.push_str("\"\n");
  let mut cfg = Config::parse(&text, true).unwrap();
  cfg.cmdline_file = dir.join("cmdline");
  cfg.checked_in_file = dir.join("run").join("checked-in");
  let client = Client::new(&cfg.endpoint, TOKEN, true);
  Agent::new(
    cfg,
    client,
    apply,
    boot.to_string(),
    dir.join("token"),
    Rng::seeded(42),
  )
}
