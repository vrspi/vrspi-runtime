//! In-process network transports for accounts and browser devices.
//!
//! HTTPS/WSS are required except for the exact development loopback hosts.
//! rustls uses bundled Mozilla roots; no subprocess, system certificate program,
//! or insecure certificate bypass is used.
pub(crate) mod http;
// The dependent device-server task wires this API; local TLS tests exercise it now.
#[allow(dead_code)]
pub(crate) mod websocket;

pub(crate) fn valid_bearer(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 16 * 1024
        && token.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=')
        })
}

pub(crate) fn secure_url(url: &str, scheme: &str) -> bool {
    // HTTP's existing URI parser avoids pulling in a second URL/IDNA/ICU stack.
    // Reject fragments and userinfo explicitly rather than normalizing them away.
    !url.contains('#')
        && !url
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        && url.parse::<ureq::http::Uri>().is_ok_and(|uri| {
            uri.scheme_str() == Some(scheme)
                && uri.host().is_some_and(|host| !host.is_empty())
                && uri
                    .authority()
                    .is_some_and(|authority| !authority.as_str().contains('@'))
        })
}

/// A literal allowlist, not a DNS classification: never send plaintext
/// credentials to a lookalike hostname or a different 127/8 address.
pub(crate) fn loopback_url(url: &str, scheme: &str) -> bool {
    secure_url(url, scheme)
        && url
            .parse::<ureq::http::Uri>()
            .is_ok_and(|uri| matches!(uri.host(), Some("127.0.0.1" | "localhost" | "[::1]")))
}

#[cfg(test)]
mod tests;
