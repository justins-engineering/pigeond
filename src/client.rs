//! HTTPS to the pigeon's device routes, with the bearer token on every request.

use std::time::Duration;

use crate::backoff::Failure;

/// Sent on every request. Edge security can refuse generic agents before the token is read.
pub const USER_AGENT: &str = concat!("pigeond/", env!("CARGO_PKG_VERSION"));
/// Largest response body read. A shadow is the only body the daemon parses.
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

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

/// A client for one pigeon. Deliberately not `Debug`: it holds the token.
pub struct Client {
  agent: ureq::Agent,
  endpoint: String,
  authorization: String,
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
    }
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
    finish(request.call())
  }

  /// `POST <endpoint><path>` with `body`, returning the response body.
  pub fn post(&self, path: &str, content_type: &str, body: &[u8]) -> Result<Vec<u8>, CallError> {
    let request = self
      .agent
      .post(&self.url(path))
      .header("Authorization", &self.authorization)
      .header("Content-Type", content_type);
    finish(request.send(body))
  }

  fn url(&self, path: &str) -> String {
    let mut url = String::with_capacity(self.endpoint.len() + path.len());
    url.push_str(&self.endpoint);
    url.push_str(path);
    url
  }
}

fn authorization(token: &str) -> String {
  let mut value = String::with_capacity(7 + token.len());
  value.push_str("Bearer ");
  value.push_str(token);
  value
}

fn finish(
  result: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<Vec<u8>, CallError> {
  let Ok(mut response) = result else {
    return Err(CallError::Retry(Failure::Transient));
  };
  let status = response.status().as_u16();
  match status {
    200..=299 => response
      .body_mut()
      .with_config()
      .limit(MAX_RESPONSE_BYTES)
      .read_to_vec()
      .map_err(|_| CallError::Retry(Failure::Transient)),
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
