//! Mock peers for the integration tests: a Redis that speaks enough RESP2 for the daemon.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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

  /// Every command name seen, in order.
  pub fn names(&self) -> Vec<String> {
    self
      .log
      .lock()
      .unwrap()
      .commands
      .iter()
      .map(|c| c[0].clone())
      .collect()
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

/// A fresh directory under the system temp dir for one test.
pub fn scratch(name: &str) -> PathBuf {
  let dir = std::env::temp_dir().join("pigeond-it").join(name);
  let _ = std::fs::remove_dir_all(&dir);
  std::fs::create_dir_all(&dir).unwrap();
  dir
}
