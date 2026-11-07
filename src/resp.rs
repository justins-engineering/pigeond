//! A minimal Redis client: RESP2 over a Unix socket or TCP.
//!
//! Hand-written rather than the `redis` crate: the daemon sends a handful of commands (`PING`,
//! `MULTI`, `SET`, `EXEC`, `PUBLISH`), while the crate needs Rust 1.88 and turns on ACL, streams,
//! geospatial, scripting and bignum support by default. RESP2 is a small line protocol, and this
//! keeps the static binary small and the lockfile inside older Yocto toolchains.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use crate::config::RedisAddr;

/// One RESP2 reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
  /// `+OK` and the like.
  Simple(String),
  /// `-ERR ...`, without the dash.
  Error(String),
  /// `:1`.
  Int(i64),
  /// `None` is the null bulk string.
  Bulk(Option<Vec<u8>>),
  /// `None` is the null array, which `EXEC` returns when a transaction is aborted.
  Array(Option<Vec<Reply>>),
}

/// Largest bulk reply accepted. The daemon only reads short status replies.
const MAX_BULK_BYTES: usize = 1024 * 1024;
/// Deepest nesting accepted, so a hostile peer cannot recurse the stack away.
const MAX_DEPTH: usize = 8;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

enum Stream {
  Unix(UnixStream),
  Tcp(TcpStream),
}

impl Read for Stream {
  fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    match self {
      Stream::Unix(s) => s.read(buf),
      Stream::Tcp(s) => s.read(buf),
    }
  }
}

impl Write for Stream {
  fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
    match self {
      Stream::Unix(s) => s.write(buf),
      Stream::Tcp(s) => s.write(buf),
    }
  }

  fn flush(&mut self) -> io::Result<()> {
    match self {
      Stream::Unix(s) => s.flush(),
      Stream::Tcp(s) => s.flush(),
    }
  }
}

/// An open connection.
pub struct Conn {
  stream: BufReader<Stream>,
}

impl Conn {
  /// Connects with a 5 s read and write timeout, so a hung Redis cannot stall the loop.
  pub fn connect(addr: &RedisAddr) -> io::Result<Conn> {
    let stream = match addr {
      RedisAddr::Unix(path) => {
        let s = UnixStream::connect(path)?;
        s.set_read_timeout(Some(IO_TIMEOUT))?;
        s.set_write_timeout(Some(IO_TIMEOUT))?;
        Stream::Unix(s)
      }
      RedisAddr::Tcp(host_port) => {
        let mut last = io::Error::new(io::ErrorKind::NotFound, "no address");
        let mut found = None;
        for sock in std::net::ToSocketAddrs::to_socket_addrs(host_port.as_str())? {
          match TcpStream::connect_timeout(&sock, IO_TIMEOUT) {
            Ok(s) => {
              found = Some(s);
              break;
            }
            Err(e) => last = e,
          }
        }
        let s = found.ok_or(last)?;
        s.set_read_timeout(Some(IO_TIMEOUT))?;
        s.set_write_timeout(Some(IO_TIMEOUT))?;
        s.set_nodelay(true)?;
        Stream::Tcp(s)
      }
    };
    Ok(Conn {
      stream: BufReader::new(stream),
    })
  }

  /// Sends one command and reads its reply.
  pub fn cmd(&mut self, args: &[&[u8]]) -> io::Result<Reply> {
    let mut out = Vec::with_capacity(encoded_len(args));
    encode(args, &mut out);
    self.stream.get_mut().write_all(&out)?;
    parse(&mut self.stream)
  }
}

fn encoded_len(args: &[&[u8]]) -> usize {
  // "*N\r\n" then "$len\r\narg\r\n" per argument; 20 bytes covers any usize in decimal.
  24 + args.iter().map(|a| a.len() + 26).sum::<usize>()
}

/// Appends `args` as one RESP2 command (an array of bulk strings).
pub fn encode(args: &[&[u8]], out: &mut Vec<u8>) {
  out.push(b'*');
  out.extend_from_slice(args.len().to_string().as_bytes());
  out.extend_from_slice(b"\r\n");
  for arg in args {
    out.push(b'$');
    out.extend_from_slice(arg.len().to_string().as_bytes());
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(arg);
    out.extend_from_slice(b"\r\n");
  }
}

/// Reads one reply.
pub fn parse(reader: &mut impl BufRead) -> io::Result<Reply> {
  parse_at(reader, 0)
}

fn parse_at(reader: &mut impl BufRead, depth: usize) -> io::Result<Reply> {
  if depth > MAX_DEPTH {
    return Err(bad("reply nested too deep"));
  }
  let line = read_line(reader)?;
  let (kind, rest) = line.split_first().ok_or_else(|| bad("empty reply line"))?;
  let text = || String::from_utf8_lossy(rest).into_owned();
  match kind {
    b'+' => Ok(Reply::Simple(text())),
    b'-' => Ok(Reply::Error(text())),
    b':' => Ok(Reply::Int(number(rest)?)),
    b'$' => {
      let len = number(rest)?;
      if len < 0 {
        return Ok(Reply::Bulk(None));
      }
      let len = usize::try_from(len).map_err(|_| bad("bulk length"))?;
      if len > MAX_BULK_BYTES {
        return Err(bad("bulk reply too large"));
      }
      let mut body = vec![0u8; len + 2];
      reader.read_exact(&mut body)?;
      if !body.ends_with(b"\r\n") {
        return Err(bad("bulk reply not terminated"));
      }
      body.truncate(len);
      Ok(Reply::Bulk(Some(body)))
    }
    b'*' => {
      let len = number(rest)?;
      if len < 0 {
        return Ok(Reply::Array(None));
      }
      let len = usize::try_from(len).map_err(|_| bad("array length"))?;
      if len > 1024 {
        return Err(bad("array reply too long"));
      }
      let mut items = Vec::with_capacity(len);
      for _ in 0..len {
        items.push(parse_at(reader, depth + 1)?);
      }
      Ok(Reply::Array(Some(items)))
    }
    _ => Err(bad("unknown reply type")),
  }
}

fn read_line(reader: &mut impl BufRead) -> io::Result<Vec<u8>> {
  let mut line = Vec::with_capacity(32);
  let read = reader.by_ref().take(4096).read_until(b'\n', &mut line)?;
  if read == 0 {
    return Err(io::Error::new(
      io::ErrorKind::UnexpectedEof,
      "connection closed",
    ));
  }
  if !line.ends_with(b"\r\n") {
    return Err(bad("reply line not terminated"));
  }
  line.truncate(line.len() - 2);
  Ok(line)
}

fn number(bytes: &[u8]) -> io::Result<i64> {
  std::str::from_utf8(bytes)
    .ok()
    .and_then(|s| s.parse().ok())
    .ok_or_else(|| bad("bad number in reply"))
}

fn bad(msg: &'static str) -> io::Error {
  io::Error::new(io::ErrorKind::InvalidData, msg)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn parse_bytes(bytes: &[u8]) -> io::Result<Reply> {
    parse(&mut io::Cursor::new(bytes))
  }

  #[test]
  fn encodes_a_command() {
    let mut out = Vec::new();
    encode(&[b"SET", b"ipd_layout", b"{\"a\":1}"], &mut out);
    assert_eq!(
      out,
      b"*3\r\n$3\r\nSET\r\n$10\r\nipd_layout\r\n$7\r\n{\"a\":1}\r\n"
    );
    assert!(out.len() <= encoded_len(&[b"SET", b"ipd_layout", b"{\"a\":1}"]));
  }

  #[test]
  fn parses_recorded_replies() {
    assert_eq!(parse_bytes(b"+OK\r\n").unwrap(), Reply::Simple("OK".into()));
    assert_eq!(
      parse_bytes(b"+PONG\r\n").unwrap(),
      Reply::Simple("PONG".into())
    );
    assert_eq!(
      parse_bytes(b"-ERR unknown command\r\n").unwrap(),
      Reply::Error("ERR unknown command".into())
    );
    assert_eq!(parse_bytes(b":3\r\n").unwrap(), Reply::Int(3));
    assert_eq!(
      parse_bytes(b"$5\r\nhello\r\n").unwrap(),
      Reply::Bulk(Some(b"hello".to_vec()))
    );
    assert_eq!(parse_bytes(b"$-1\r\n").unwrap(), Reply::Bulk(None));
    assert_eq!(parse_bytes(b"*-1\r\n").unwrap(), Reply::Array(None));
    assert_eq!(
      parse_bytes(b"*2\r\n+OK\r\n:1\r\n").unwrap(),
      Reply::Array(Some(vec![Reply::Simple("OK".into()), Reply::Int(1)]))
    );
  }

  #[test]
  fn refuses_malformed_replies() {
    assert!(parse_bytes(b"").is_err());
    assert!(parse_bytes(b"+OK\n").is_err());
    assert!(parse_bytes(b"?x\r\n").is_err());
    assert!(parse_bytes(b"$5\r\nhel").is_err());
    assert!(parse_bytes(b"$5\r\nhelloXX").is_err());
    assert!(parse_bytes(b":x\r\n").is_err());
    assert!(parse_bytes(b"$99999999\r\n").is_err());
    let deep = b"*1\r\n".repeat(20);
    assert!(parse_bytes(&deep).is_err());
  }
}
