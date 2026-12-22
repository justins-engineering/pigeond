//! HTTPS to the pigeon's device routes, with the bearer token on every request.

use std::cell::Cell;
use std::io::{Read, Write};
use std::time::Duration;

use crate::backoff::Failure;

/// Sent on every request. Edge security can refuse generic agents before the token is read.
pub const USER_AGENT: &str = concat!("pigeond/", env!("CARGO_PKG_VERSION"));
/// Largest response body read into memory. A shadow is the only body the daemon parses; a
/// firmware image goes to disk through [`Client::download`] instead.
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest a download waits on one read before the link counts as stalled. Above
/// [`REQUEST_TIMEOUT`], since the try it ends starts the image over.
const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// The slowest transfer a download is given time for, on top of [`REQUEST_TIMEOUT`]: the ceiling
/// for a weak cellular link that keeps sending. A stall is cut by [`DOWNLOAD_READ_TIMEOUT`].
const MIN_DOWNLOAD_BYTES_PER_SEC: u64 = 16 * 1024;
/// Read and written per step of a download.
const DOWNLOAD_CHUNK_BYTES: usize = 16 * 1024;

/// Why a request did not succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallError {
  /// Worth retrying after a hold.
  Retry(Failure),
  /// Any other `4xx`: this exact request will never succeed, so it is dropped.
  Refused(u16),
}

impl CallError {
  /// The hold this error asks for, treating a refusal as transient.
  pub fn failure(self) -> Failure {
    match self {
      CallError::Retry(f) => f,
      CallError::Refused(_) => Failure::Transient,
    }
  }
}

/// Why a download did not complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadError {
  /// The request failed the way any other can.
  Call(CallError),
  /// The body is not the size asked for.
  Size,
  /// Writing the body out failed, and how.
  Write(std::io::ErrorKind),
}

/// A client for one pigeon. Deliberately not `Debug`: it holds the token.
pub struct Client {
  agent: ureq::Agent,
  endpoint: String,
  authorization: String,
  /// What went wrong with the last request, when it got no usable answer.
  last_failure: Cell<Option<&'static str>>,
}

impl Client {
  /// `endpoint` is the pigeon's device URL; `allow_http` permits plain http for the dev stack.
  pub fn new(endpoint: &str, token: &str, allow_http: bool) -> Client {
    let agent: ureq::Agent = ureq::Agent::config_builder()
      .http_status_as_error(false)
      .https_only(!allow_http)
      .user_agent(USER_AGENT)
      .timeout_global(Some(REQUEST_TIMEOUT))
      .max_redirects(0)
      .build()
      .into();
    Client {
      agent,
      endpoint: endpoint.to_string(),
      authorization: authorization(token),
      last_failure: Cell::new(None),
    }
  }

  /// Why the last request got no usable answer (`dns`, `connect`, `timeout`, `tls`, `5xx`, ...),
  /// so a field log tells a clock before NTP or a missing root from a failing backend. `None`
  /// after any answer the daemon could act on.
  pub fn last_failure(&self) -> Option<&'static str> {
    self.last_failure.get()
  }

  /// Replaces the token, after a `401` sent the daemon back to its token file.
  pub fn set_token(&mut self, token: &str) {
    self.authorization = authorization(token);
  }

  /// Whether `token` is the one in use, without exposing it.
  pub fn has_token(&self, token: &str) -> bool {
    self.authorization.len() == 7 + token.len() && self.authorization.ends_with(token)
  }

  /// `GET <endpoint><path>`, returning the body.
  pub fn get(&self, path: &str) -> Result<Vec<u8>, CallError> {
    let request = self
      .agent
      .get(&self.url(path))
      .header("Authorization", &self.authorization);
    self.finish(request.call())
  }

  /// `POST <endpoint><path>` with `body`, returning the response body.
  pub fn post(&self, path: &str, content_type: &str, body: &[u8]) -> Result<Vec<u8>, CallError> {
    let request = self
      .agent
      .post(&self.url(path))
      .header("Authorization", &self.authorization)
      .header("Content-Type", content_type);
    self.finish(request.send(body))
  }

  /// `GET <endpoint><path>`, streaming a body of exactly `size` bytes into `out`. No `Range`
  /// header, so one request carries the whole object and the per-request rate limit never
  /// comes into it. A read that waits a minute ends it as stalled, and the whole transfer has a
  /// time that grows with `size`.
  pub fn download(&self, path: &str, size: u64, out: &mut dyn Write) -> Result<(), DownloadError> {
    let timeout = REQUEST_TIMEOUT + Duration::from_secs(size / MIN_DOWNLOAD_BYTES_PER_SEC);
    let request = self
      .agent
      .get(&self.url(path))
      .header("Authorization", &self.authorization)
      .config()
      .timeout_global(Some(timeout))
      .timeout_per_read(Some(DOWNLOAD_READ_TIMEOUT))
      .build();
    self.last_failure.set(None);
    let transient = |e: &ureq::Error| {
      self.last_failure.set(Some(kind(e)));
      DownloadError::Call(CallError::Retry(Failure::Transient))
    };
    let mut response = request.call().map_err(|e| transient(&e))?;
    let status = response.status().as_u16();
    if !(200..=299).contains(&status) {
      match status {
        300..=399 => self.last_failure.set(Some("redirect")),
        500.. => self.last_failure.set(Some("5xx")),
        _ => {}
      }
      return outcome(&response, status)
        .map(|_| ())
        .map_err(DownloadError::Call);
    }
    let length = response
      .headers()
      .get("content-length")
      .and_then(|v| v.to_str().ok())
      .and_then(|v| v.parse::<u64>().ok());
    if length.is_some_and(|n| n != size) {
      return Err(DownloadError::Size);
    }
    let mut reader = response.body_mut().with_config().limit(size).reader();
    let mut buf = [0u8; DOWNLOAD_CHUNK_BYTES];
    let mut total: u64 = 0;
    loop {
      let n = match reader.read(&mut buf) {
        Ok(0) => break,
        Ok(n) => n,
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
        Err(e) => {
          let e = ureq::Error::from(e);
          if matches!(e, ureq::Error::BodyExceedsLimit(_)) {
            return Err(DownloadError::Size);
          }
          return Err(transient(&e));
        }
      };
      out
        .write_all(&buf[..n])
        .map_err(|e| DownloadError::Write(e.kind()))?;
      total += n as u64;
    }
    if total != size {
      return Err(DownloadError::Size);
    }
    Ok(())
  }

  fn url(&self, path: &str) -> String {
    let mut url = String::with_capacity(self.endpoint.len() + path.len());
    url.push_str(&self.endpoint);
    url.push_str(path);
    url
  }

  fn finish(
    &self,
    result: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
  ) -> Result<Vec<u8>, CallError> {
    self.last_failure.set(None);
    let mut response = match result {
      Ok(r) => r,
      Err(e) => {
        self.last_failure.set(Some(kind(&e)));
        return Err(CallError::Retry(Failure::Transient));
      }
    };
    let status = response.status().as_u16();
    match status {
      300..=399 => self.last_failure.set(Some("redirect")),
      500.. => self.last_failure.set(Some("5xx")),
      _ => {}
    }
    let read = |response: &mut ureq::http::Response<ureq::Body>| {
      response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .read_to_vec()
    };
    match status {
      200..=299 => read(&mut response).map_err(|e| {
        self.last_failure.set(Some(kind(&e)));
        CallError::Retry(Failure::Transient)
      }),
      _ => outcome(&response, status),
    }
  }
}

fn authorization(token: &str) -> String {
  let mut value = String::with_capacity(7 + token.len());
  value.push_str("Bearer ");
  value.push_str(token);
  value
}

/// A short name for a failure, never quoting the error: it may carry the URL.
fn kind(error: &ureq::Error) -> &'static str {
  use std::io::ErrorKind;
  match error {
    ureq::Error::HostNotFound => "dns",
    ureq::Error::ConnectionFailed => "connect",
    ureq::Error::Timeout(_) => "timeout",
    ureq::Error::Tls(_) | ureq::Error::Rustls(_) | ureq::Error::Pem(_) => "tls",
    ureq::Error::Protocol(_) | ureq::Error::Http(_) | ureq::Error::LargeResponseHeader(..) => {
      "protocol"
    }
    ureq::Error::BodyExceedsLimit(_) | ureq::Error::BodyStalled => "body",
    ureq::Error::Io(e) => match e.kind() {
      ErrorKind::ConnectionRefused
      | ErrorKind::ConnectionReset
      | ErrorKind::ConnectionAborted
      | ErrorKind::NotConnected
      | ErrorKind::HostUnreachable
      | ErrorKind::NetworkUnreachable
      | ErrorKind::AddrNotAvailable => "connect",
      ErrorKind::TimedOut | ErrorKind::WouldBlock => "timeout",
      // rustls reports a failed handshake, a bad certificate or a clock outside its validity
      // window as InvalidData.
      ErrorKind::InvalidData => "tls",
      // getaddrinfo failures have no ErrorKind of their own on stable Rust.
      _ if e.to_string().starts_with("failed to lookup address") => "dns",
      _ => "network",
    },
    _ => "other",
  }
}

fn outcome(response: &ureq::http::Response<ureq::Body>, status: u16) -> Result<Vec<u8>, CallError> {
  match status {
    401 => Err(CallError::Retry(Failure::Auth)),
    429 => {
      let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
      Err(CallError::Retry(Failure::RateLimited(retry_after)))
    }
    400..=499 => Err(CallError::Refused(status)),
    _ => Err(CallError::Retry(Failure::Transient)),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn endpoint(port: u16) -> String {
    let mut s = String::from("https://127.0.0.1:");
    s.push_str(&port.to_string());
    s.push_str("/device/pigeons/x");
    s
  }

  /// A client whose one request is answered with `body` and no `Content-Length`: the body ends
  /// where the connection does.
  fn unsized_body(body: Vec<u8>) -> Client {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
      let (mut s, _) = listener.accept().unwrap();
      let mut buf = [0u8; 512];
      let _ = s.read(&mut buf);
      let _ = s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
      let _ = s.write_all(&body);
    });
    Client::new(&endpoint(port).replacen("https", "http", 1), "t", true)
  }

  #[test]
  fn a_download_never_writes_more_than_its_size() {
    let mut out = Vec::new();
    let long = unsized_body(vec![b'x'; 300_000]);
    assert_eq!(
      long.download("/firmware", 100_000, &mut out),
      Err(DownloadError::Size)
    );
    assert!(out.len() <= 100_000, "{} bytes written", out.len());

    let short = unsized_body(vec![b'x'; 50_000]);
    assert_eq!(
      short.download("/firmware", 100_000, &mut out),
      Err(DownloadError::Size)
    );
  }

  #[test]
  fn a_failure_names_its_kind() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let client = Client::new(&endpoint(port), "t", false);
    assert_eq!(
      client.get("/shadow"),
      Err(CallError::Retry(Failure::Transient))
    );
    assert_eq!(client.last_failure(), Some("connect"));

    // Plain HTTP where TLS was expected: what a broken handshake looks like.
    let plain = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = plain.local_addr().unwrap().port();
    std::thread::spawn(move || {
      for mut s in plain.incoming().flatten() {
        let mut buf = [0u8; 512];
        let _ = s.read(&mut buf);
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
      }
    });
    let client = Client::new(&endpoint(port), "t", false);
    assert!(client.get("/shadow").is_err());
    assert_eq!(client.last_failure(), Some("tls"));
  }
}
