//! Bounded synchronous ureq/rustls HTTP without a private async runtime.
//! Used for CLI account calls. Call from a blocking
//! context (or tokio::task::spawn_blocking), never directly on a Tokio worker.
use std::io::Read;
use std::time::Duration;

use serde_json::Value;
use ureq::config::Config;
use ureq::http::{HeaderValue, Method, Request, Response};
use ureq::{Agent, Body};

pub(crate) const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Network(&'static str),
    Rejected(String),
    /// 402: the account's plan does not include this. Kept apart from
    /// `Rejected` so callers can point at pricing without guessing from text.
    PlanRequired(String),
    Other(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Network(message) => f.write_str(message),
            Self::Rejected(message) | Self::PlanRequired(message) | Self::Other(message) => {
                f.write_str(message)
            }
        }
    }
}
impl std::error::Error for Error {}

fn client_config(timeout: Duration, root_certs: ureq::tls::RootCerts) -> Config {
    Agent::config_builder()
        .https_only(true)
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::Rustls)
                .root_certs(root_certs)
                .build(),
        )
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_resolve(Some(CONNECT_TIMEOUT))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(timeout))
        .max_response_header_size(64 * 1024)
        .user_agent(concat!("Vrspi/", env!("CARGO_PKG_VERSION")))
        .build()
}

pub(crate) fn request_json(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    body: Option<&Value>,
) -> Result<Value, Error> {
    let client = client_config(REQUEST_TIMEOUT, ureq::tls::RootCerts::WebPki).new_agent();
    json_with_client(&client, method, url, bearer, body)
}

fn json_with_client(
    client: &Agent,
    method: &str,
    url: &str,
    bearer: Option<&str>,
    body: Option<&Value>,
) -> Result<Value, Error> {
    let loopback = super::loopback_url(url, "http");
    if !super::secure_url(url, "https") && !loopback {
        return Err(Error::Other(
            "use HTTPS, or HTTP on 127.0.0.1/localhost/[::1], without URL credentials".into(),
        ));
    }
    let method = Method::from_bytes(method.as_bytes())
        .map_err(|_| Error::Other("invalid HTTP method".into()))?;
    if bearer.is_some_and(|token| !super::valid_bearer(token)) {
        return Err(Error::Other("invalid bearer credential".into()));
    }
    let mut request = Request::builder()
        .method(method)
        .uri(url)
        .header("Accept", "application/json");
    if let Some(token) = bearer {
        let mut credential = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| Error::Other("invalid bearer credential".into()))?;
        credential.set_sensitive(true);
        request = request.header("Authorization", credential);
    }
    let bytes = if let Some(body) = body {
        let bytes =
            serde_json::to_vec(body).map_err(|_| Error::Other("invalid JSON request".into()))?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err(Error::Other("JSON request is too large".into()));
        }
        request = request.header("Content-Type", "application/json");
        bytes
    } else {
        Vec::new()
    };
    let request = request
        .body(bytes)
        .map_err(|_| Error::Other("invalid HTTPS request".into()))?;
    // Keep the agent HTTPS-only by default; this individual request may use
    // plaintext only after the literal loopback guard above has accepted it.
    let request = client
        .configure_request(request)
        .https_only(!loopback)
        .build();
    read_response(client.run(request))
}

pub(crate) fn post_form(url: &str, pairs: &[(&str, &str)]) -> Result<Value, Error> {
    let client = client_config(REQUEST_TIMEOUT, ureq::tls::RootCerts::WebPki).new_agent();
    form_with_client(&client, url, pairs)
}

fn form_with_client(client: &Agent, url: &str, pairs: &[(&str, &str)]) -> Result<Value, Error> {
    let loopback = super::loopback_url(url, "http");
    if !super::secure_url(url, "https") && !loopback {
        return Err(Error::Other(
            "use HTTPS, or HTTP on 127.0.0.1/localhost/[::1], without URL credentials".into(),
        ));
    }
    read_response(
        client
            .post(url)
            .header("Accept", "application/json")
            .config()
            .https_only(!loopback)
            .build()
            .send_form(pairs.iter().copied()),
    )
}

fn read_response(response: Result<Response<Body>, ureq::Error>) -> Result<Value, Error> {
    // HTTP errors may contain a complete URL. Do not retain or display them:
    // credentials must never leak through diagnostics or process arguments.
    let mut response = response.map_err(|error| {
        Error::Network(if matches!(error, ureq::Error::Timeout(_)) {
            "HTTPS request timed out"
        } else {
            "HTTPS request failed"
        })
    })?;
    let status = response.status().as_u16();
    if response
        .body()
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
    {
        return Err(Error::Other("HTTPS response is too large".into()));
    }
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take((MAX_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::Network("HTTPS response could not be read"))?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(Error::Other("HTTPS response is too large".into()));
    }
    parse_response(status, &bytes)
}

pub(super) fn parse_response(status: u16, bytes: &[u8]) -> Result<Value, Error> {
    let json = if bytes.iter().all(u8::is_ascii_whitespace) {
        Some(Value::Null)
    } else {
        serde_json::from_slice::<Value>(bytes).ok()
    };
    match (status, json) {
        (200..=299, Some(json)) => Ok(json),
        (200..=299, None) => Err(Error::Other(format!("unexpected response ({status})"))),
        (402, json) => Err(Error::PlanRequired(
            json.as_ref()
                .and_then(|json| json.get("error"))
                .and_then(Value::as_str)
                .map(|error| error.chars().take(512).collect())
                .unwrap_or_else(|| "this needs a different Vrspi plan".into()),
        )),
        (400..=499, json) => Err(Error::Rejected(
            json.as_ref()
                .and_then(|json| json.get("error"))
                .and_then(Value::as_str)
                .map(|error| error.chars().take(512).collect())
                .unwrap_or_else(|| match status {
                    401 | 403 => "not authorized".into(),
                    _ => format!("rejected ({status})"),
                }),
        )),
        _ => Err(Error::Network(
            "HTTPS service returned an unexpected status",
        )),
    }
}

#[cfg(test)]
pub(crate) fn test_client(cert: &[u8], timeout: Duration) -> Agent {
    let roots = vec![ureq::tls::Certificate::from_der(cert).to_owned()].into();
    client_config(timeout, roots).new_agent()
}

#[cfg(test)]
pub(crate) fn test_json(
    client: &Agent,
    method: &str,
    url: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> Result<Value, Error> {
    json_with_client(client, method, url, token, body)
}

#[cfg(test)]
pub(crate) fn test_form(client: &Agent, url: &str, pairs: &[(&str, &str)]) -> Result<Value, Error> {
    form_with_client(client, url, pairs)
}

#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn agent_disables_proxy_discovery_and_redirects() {
        // Inspect the effective agent config: Agent defaults would otherwise
        // discover environment proxies, including ones set on developer machines.
        let agent = client_config(REQUEST_TIMEOUT, ureq::tls::RootCerts::WebPki).new_agent();
        assert!(agent.config().proxy().is_none());
        assert!(agent.config().https_only());
        assert_eq!(agent.config().max_redirects(), 0);
    }
}

#[cfg(test)]
mod plan_required_tests {
    use super::*;

    #[test]
    fn a_402_is_a_plan_refusal_with_the_relays_sentence() {
        let body = br#"{"error":"Vrspi Free includes one machine.","upgrade_url":"https://vrspi.com/pricing"}"#;
        match parse_response(402, body) {
            Err(Error::PlanRequired(message)) => {
                assert_eq!(message, "Vrspi Free includes one machine.")
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            parse_response(403, br#"{"error":"no"}"#),
            Err(Error::Rejected(_))
        ));
    }
}
