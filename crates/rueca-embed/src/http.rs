//! JSON over HTTP for endpoints and providers (RFC 0007 §18.6): rustls +
//! ring with the operating system's trust store, retries on 429, 5xx and
//! transport errors with exponential backoff or the answer's `Retry-After`.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use crate::error::{Error, Result};

/// Response bodies are read up to this many bytes.
const MAX_BODY_BYTES: u64 = 256 * 1024 * 1024;

pub use crate::endpoint::Backoff;

/// How a request authenticates.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Auth<'a> {
    /// No credentials.
    None,
    /// `Authorization: Bearer <token>`.
    Bearer(&'a str),
    /// A header of the provider's own.
    Header(&'static str, &'a str),
}

/// One request's outcome.
pub(crate) enum Attempt {
    Done(Value),
    Retry(Option<Duration>, String),
    Fail(String),
}

/// A JSON client of one server; `target` names it in errors.
pub(crate) struct Client {
    agent: ureq::Agent,
    target: String,
    backoff: Backoff,
}

impl Client {
    pub(crate) fn new(target: impl Into<String>, backoff: Backoff) -> Client {
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_recv_body(Some(Duration::from_secs(600)))
            .http_status_as_error(false)
            .build()
            .into();
        Client { agent, target: target.into(), backoff }
    }

    pub(crate) fn error(&self, message: impl Into<String>) -> Error {
        Error::Remote { target: self.target.clone(), message: message.into() }
    }

    /// POSTs `body` to `url` with retries; the parsed JSON answer.
    pub(crate) fn post(&self, url: &str, auth: Auth<'_>, body: &Value) -> Result<Value> {
        let payload = body.to_string();
        let b = self.backoff;
        let attempts = b.attempts.max(1);
        let mut wait = b.base;
        let mut last = String::new();
        for attempt in 1..=attempts {
            match self.send_once(url, auth, &payload) {
                Attempt::Done(v) => return Ok(v),
                Attempt::Fail(m) => return Err(self.error(m)),
                Attempt::Retry(after, m) => {
                    tracing::debug!(target = %self.target, attempt, "retrying: {m}");
                    last = m;
                    if attempt < attempts {
                        std::thread::sleep(after.unwrap_or(wait).min(b.max));
                        wait = (wait * 2).min(b.max);
                    }
                }
            }
        }
        Err(self.error(format!("{last} (after {attempts} attempts)")))
    }

    fn send_once(&self, url: &str, auth: Auth<'_>, payload: &str) -> Attempt {
        let mut req = self.agent.post(url).header("content-type", "application/json");
        req = match auth {
            Auth::None => req,
            Auth::Bearer(token) => req.header("authorization", &format!("Bearer {token}")),
            Auth::Header(name, value) => req.header(name, value),
        };
        let resp = match req.send(payload) {
            Ok(r) => r,
            Err(e) => return Attempt::Retry(None, format!("{url}: {e}")),
        };
        let status = resp.status().as_u16();
        let after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let text = match resp.into_body().into_with_config().limit(MAX_BODY_BYTES).read_to_string() {
            Ok(t) => t,
            Err(e) => return Attempt::Retry(None, format!("{url}: reading the answer: {e}")),
        };
        classify(status, after, &text, url)
    }
}

/// What a status and body mean: JSON for 2xx, a retry for 429 / 5xx, a
/// failure otherwise (with the server's message).
pub(crate) fn classify(status: u16, after: Option<Duration>, text: &str, url: &str) -> Attempt {
    let snippet: String = text.chars().take(300).collect();
    match status {
        200..=299 => match serde_json::from_str(text) {
            Ok(v) => Attempt::Done(v),
            Err(e) => Attempt::Fail(format!("{url}: answer is not JSON ({e}): {snippet}")),
        },
        429 | 500..=599 => Attempt::Retry(after, format!("{url}: HTTP {status}: {snippet}")),
        _ => Attempt::Fail(format!("{url}: HTTP {status}: {snippet}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_answers() {
        assert!(matches!(classify(200, None, "{\"a\":1}", "u"), Attempt::Done(_)));
        assert!(matches!(classify(200, None, "nope", "u"), Attempt::Fail(_)));
        assert!(matches!(classify(429, Some(Duration::from_secs(2)), "", "u"), Attempt::Retry(Some(_), _)));
        assert!(matches!(classify(503, None, "", "u"), Attempt::Retry(None, _)));
        assert!(
            matches!(classify(401, None, "{\"detail\":\"bad key\"}", "u"), Attempt::Fail(m) if m.contains("bad key"))
        );
    }
}
