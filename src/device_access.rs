//! Browser access for this machine (spec v2): what is stored, and how the
//! machine registers with the relay.
//!
//! Contract: `.local/prd/vrspi-browser-connect.md`, "Spec v2". Everything
//! here is machine-level, beside the config, so it survives sessions and
//! restarts. The tunnel itself runs inside the Vrspi server
//! (`crate::remote::device_link`); this module only reads and writes what it
//! needs and talks to the relay over HTTPS (`crate::net`), never through a
//! system program.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The relay run for vrspi.com accounts.
pub(crate) const RELAY_URL: &str = "https://app.vrspi.com";

const SETTINGS_FILE: &str = "browser-access.json";
const STATUS_FILE: &str = "browser-access-status.json";
/// Private directory: 0700 on Unix, an owner-only inheritable DACL on Windows,
/// so the token file inside is protected from the moment it exists [R6].
const PRIVATE_DIR: &str = "browser-access";
const TOKEN_FILE: &str = "device-token";

/// What this machine remembers about browser access.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Settings {
    /// Random, created once, kept with the machine. The relay keys devices by
    /// (account, install_id) [R4].
    pub install_id: String,
    /// Name shown in the device list.
    pub name: String,
    /// Relay-issued id of this machine, once registered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    /// Relay this machine registered with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    /// Where the server dials the tunnel; checked against `relay_url` [R3].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel_url: Option<String>,
    /// Whether the server should keep the tunnel up.
    #[serde(default)]
    pub browser_access: bool,
    /// The Vrspi session whose server runs the tunnel. Only one server may,
    /// or two would keep replacing each other's tunnel (4409).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

fn config_dir() -> PathBuf {
    crate::config::config_dir()
}

pub(crate) fn settings_path() -> PathBuf {
    config_dir().join(SETTINGS_FILE)
}

fn status_path() -> PathBuf {
    config_dir().join(STATUS_FILE)
}

fn private_dir() -> PathBuf {
    config_dir().join(PRIVATE_DIR)
}

fn token_path() -> PathBuf {
    private_dir().join(TOKEN_FILE)
}

/// The relay to use. `VRSPI_RELAY_URL` points this at a relay running locally,
/// for testing, but only plain HTTP on loopback or HTTPS is accepted.
pub(crate) fn relay_url() -> String {
    std::env::var("VRSPI_RELAY_URL")
        .ok()
        .map(|url| url.trim().trim_end_matches('/').to_string())
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| RELAY_URL.to_string())
}

/// `(scheme, host, port)` of an http(s)/ws(s) URL, lowercased host.
fn origin(url: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, after) = bracketed.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(port) => Some(port.parse().ok()?),
            None if after.is_empty() => None,
            None => return None,
        };
        (format!("[{host}]"), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host.to_string(), Some(port.parse().ok()?)),
            None => (authority.to_string(), None),
        }
    };
    let default_port = match scheme.as_str() {
        "https" | "wss" => 443,
        "http" | "ws" => 80,
        _ => return None,
    };
    Some((
        scheme,
        host.to_ascii_lowercase(),
        port.unwrap_or(default_port),
    ))
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// Whether a relay URL may be used at all: HTTPS, or plain HTTP on loopback.
pub(crate) fn relay_url_allowed(url: &str) -> bool {
    match origin(url) {
        Some((scheme, host, _)) => scheme == "https" || (scheme == "http" && is_loopback(&host)),
        None => false,
    }
}

/// [R3]: the tunnel URL from the relay must point at the same host and port as
/// the relay itself, `wss` for `https` and `ws` only for loopback `http`, so a
/// tampered answer cannot send the device token anywhere else.
pub(crate) fn tunnel_url_matches(relay_url: &str, tunnel_url: &str) -> bool {
    let (Some((relay_scheme, relay_host, relay_port)), Some((scheme, host, port))) =
        (origin(relay_url), origin(tunnel_url))
    else {
        return false;
    };
    let expected = match relay_scheme.as_str() {
        "https" => "wss",
        "http" if is_loopback(&relay_host) => "ws",
        _ => return false,
    };
    scheme == expected && host == relay_host && port == relay_port
}

/// A device token as the relay issues it: `vdt_` and 43 base64url characters.
pub(crate) fn valid_token(token: &str) -> bool {
    token.strip_prefix("vdt_").is_some_and(|rest| {
        rest.len() == 43
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    })
}

fn valid_device_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A fresh install id: 32 hex characters, unique per machine and run.
///
/// It only has to be unique within one account (the relay scopes it [R4]) and
/// is not a secret, so mixing time, process and address is enough and needs
/// no random-number dependency.
pub(crate) fn new_install_id() -> String {
    let marker = 0u8;
    let mut hasher = Sha256::new();
    hasher.update(format!(
        "{:?}|{}|{:p}|{:?}|{}",
        std::time::SystemTime::now(),
        std::process::id(),
        &marker,
        std::thread::current().id(),
        crate::platform::hostname().unwrap_or_default(),
    ));
    hasher
        .finalize()
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// This machine's name for the device list.
pub(crate) fn default_name() -> String {
    crate::platform::hostname()
        .map(|name| sanitize_name(&name))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "device".to_string())
}

/// Reduces a name to what the relay accepts: `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`.
///
/// A hostname with spaces, a `.local` suffix or other characters is
/// normalised here rather than refused by the relay after the fact.
pub(crate) fn sanitize_name(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches(".local");
    let cleaned: String = trimmed
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('-').to_string();
    if cleaned
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphanumeric())
    {
        cleaned.chars().take(64).collect()
    } else {
        format!("d{}", cleaned.chars().take(63).collect::<String>())
    }
}

pub(crate) fn load_settings() -> io::Result<Option<Settings>> {
    load_settings_from(&settings_path())
}

fn load_settings_from(path: &Path) -> io::Result<Option<Settings>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

pub(crate) fn store_settings(settings: &Settings) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(settings).map_err(io::Error::other)?;
    write_atomic(&settings_path(), &json)
}

/// Temp file and rename, so a reader never sees half a file.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn ensure_private_dir() -> io::Result<PathBuf> {
    let dir = private_dir();
    std::fs::create_dir_all(config_dir())?;
    match crate::platform::create_remote_private_dir(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    Ok(dir)
}

pub(crate) fn read_token() -> Option<String> {
    let token = std::fs::read_to_string(token_path()).ok()?;
    let token = token.trim().to_string();
    valid_token(&token).then_some(token)
}

/// Stores the token owner-only: created with mode 0600 inside the private
/// directory (Windows: inherits its owner-only DACL at creation), then renamed
/// into place.
pub(crate) fn write_token(token: &str) -> io::Result<()> {
    if !valid_token(token) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the relay sent a malformed device token",
        ));
    }
    let dir = ensure_private_dir()?;
    let tmp = dir.join(format!("{TOKEN_FILE}.tmp{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    {
        let mut file = crate::platform::create_remote_ssh_config_file(&tmp)?;
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, token_path())
}

pub(crate) fn delete_token() -> io::Result<()> {
    match std::fs::remove_file(token_path()) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// What the running server last reported, for `vrspi device status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StatusReport {
    /// `crate::remote::device_tunnel::Status::label`.
    pub status: String,
    /// The sentence shown to the user.
    pub detail: String,
    /// Process that wrote it, so a stale report from a stopped server, or one
    /// written by another server during a handoff, can be told apart.
    pub pid: u32,
    /// Unix seconds.
    pub at: u64,
}

pub(crate) fn read_status() -> Option<StatusReport> {
    serde_json::from_slice(&std::fs::read(status_path()).ok()?).ok()
}

pub(crate) fn write_status(status: &crate::remote::device_tunnel::Status) -> io::Result<()> {
    let report = StatusReport {
        status: status.label().to_string(),
        detail: status.sentence(),
        pid: std::process::id(),
        at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0),
    };
    let json = serde_json::to_vec_pretty(&report).map_err(io::Error::other)?;
    write_atomic(&status_path(), &json)
}

/// Why registration did not happen.
#[derive(Debug)]
pub(crate) enum RegisterError {
    /// The relay or the account server could not be reached.
    Unreachable(String),
    /// Refused, or the answer could not be used. Retrying will not help.
    Refused(String),
    /// The account's plan does not allow this (HTTP 402 from the relay).
    PlanRequired(String),
}

impl std::fmt::Display for RegisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(message) | Self::Refused(message) | Self::PlanRequired(message) => {
                f.write_str(message)
            }
        }
    }
}

fn account_error(err: crate::account::AccountError) -> RegisterError {
    match err {
        crate::account::AccountError::Network(message) => RegisterError::Unreachable(message),
        crate::account::AccountError::PlanRequired(message) => RegisterError::PlanRequired(message),
        crate::account::AccountError::Rejected(message)
        | crate::account::AccountError::Other(message) => RegisterError::Refused(message),
    }
}

/// The vrspi.com access token to present to `relay`.
///
/// For a relay on loopback HTTP, which only a local test relay can be,
/// `VRSPI_RELAY_DEV_BEARER` stands in for a signed-in account, so an
/// end-to-end test needs no real account. It is never used for any other
/// relay, so it cannot leak a credential anywhere.
fn access_token_for(relay: &str) -> Result<String, RegisterError> {
    let loopback_http =
        origin(relay).is_some_and(|(scheme, host, _)| scheme == "http" && is_loopback(&host));
    if loopback_http {
        if let Ok(token) = std::env::var("VRSPI_RELAY_DEV_BEARER") {
            if !token.is_empty() {
                return Ok(token);
            }
        }
    }
    crate::account::access_token().map_err(account_error)
}

/// What the relay answered.
#[derive(Debug, Deserialize)]
struct Registration {
    device_id: String,
    device_token: String,
    tunnel_url: String,
}

/// Registers (or re-registers) this machine and returns the updated settings.
/// The token is written to its private file; it never leaves this function
/// otherwise. Re-registering rotates the token [R4].
pub(crate) fn register(mut settings: Settings) -> Result<Settings, RegisterError> {
    let relay = relay_url();
    if !relay_url_allowed(&relay) {
        return Err(RegisterError::Refused(format!(
            "VRSPI_RELAY_URL must be https, or http on 127.0.0.1/localhost, not {relay}"
        )));
    }
    let access_token = access_token_for(&relay)?;
    let body = serde_json::json!({
        "name": settings.name,
        "install_id": settings.install_id,
    });
    let answer = crate::account::bearer_json(
        "POST",
        &format!("{relay}/api/devices/register"),
        &access_token,
        Some(&body),
    )
    .map_err(account_error)?;
    let registration: Registration = serde_json::from_value(answer).map_err(|err| {
        RegisterError::Refused(format!("unexpected answer from the relay: {err}"))
    })?;
    if !valid_device_id(&registration.device_id) {
        return Err(RegisterError::Refused(
            "the relay answered with a malformed device id".into(),
        ));
    }
    if !tunnel_url_matches(&relay, &registration.tunnel_url) {
        return Err(RegisterError::Refused(format!(
            "the relay's tunnel address {} does not belong to {relay}; refusing to send the device key there",
            registration.tunnel_url
        )));
    }
    write_token(&registration.device_token)
        .map_err(|err| RegisterError::Refused(format!("cannot save the device key: {err}")))?;
    settings.device_id = Some(registration.device_id);
    settings.tunnel_url = Some(registration.tunnel_url);
    settings.relay_url = Some(relay);
    Ok(settings)
}

/// Asks the relay to forget this machine. Best effort: the local token is
/// deleted either way, so a relay that cannot be reached still ends up
/// holding a token nobody has.
pub(crate) fn revoke(settings: &Settings) -> Result<(), RegisterError> {
    let (Some(device_id), Some(relay)) = (&settings.device_id, &settings.relay_url) else {
        return Ok(());
    };
    if !valid_device_id(device_id) || !relay_url_allowed(relay) {
        return Ok(());
    }
    let access_token = access_token_for(relay)?;
    crate::account::bearer_json(
        "DELETE",
        &format!("{relay}/api/devices/{device_id}"),
        &access_token,
        None,
    )
    .map(|_| ())
    .map_err(account_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token() -> String {
        format!("vdt_{}", "A".repeat(43))
    }

    #[test]
    fn a_device_token_has_the_relay_format() {
        let token = token();
        assert!(valid_token(&token));
        assert!(valid_token(&format!("vdt_{}-_", "A".repeat(41))));
        assert!(!valid_token("vdt_short"));
        assert!(!valid_token(&token.replace("vdt_", "xyz_")));
        assert!(!valid_token(&format!("{token}A")));
        assert!(!valid_token(&format!("vdt_{}/", "A".repeat(42))));
    }

    #[test]
    fn only_https_or_loopback_http_relays_are_allowed() {
        assert!(relay_url_allowed("https://app.vrspi.com"));
        assert!(relay_url_allowed("http://127.0.0.1:8790"));
        assert!(relay_url_allowed("http://localhost:8790"));
        assert!(relay_url_allowed("http://[::1]:8790"));
        assert!(!relay_url_allowed("http://app.vrspi.com"));
        assert!(!relay_url_allowed("http://192.168.1.4:8790"));
        assert!(!relay_url_allowed("https://user@app.vrspi.com"));
        assert!(!relay_url_allowed("ftp://app.vrspi.com"));
    }

    #[test]
    fn the_tunnel_must_belong_to_the_relay_that_issued_it() {
        // [R3]
        let relay = "https://app.vrspi.com";
        assert!(tunnel_url_matches(
            relay,
            "wss://app.vrspi.com/api/devices/tunnel"
        ));
        assert!(tunnel_url_matches(
            relay,
            "wss://APP.vrspi.com:443/api/devices/tunnel"
        ));
        assert!(!tunnel_url_matches(
            relay,
            "ws://app.vrspi.com/api/devices/tunnel"
        ));
        assert!(!tunnel_url_matches(
            relay,
            "wss://evil.example/api/devices/tunnel"
        ));
        assert!(!tunnel_url_matches(
            relay,
            "wss://app.vrspi.com:8443/api/devices/tunnel"
        ));
        assert!(!tunnel_url_matches(
            relay,
            "wss://app.vrspi.com@evil.example/"
        ));
        let local = "http://127.0.0.1:8790";
        assert!(tunnel_url_matches(
            local,
            "ws://127.0.0.1:8790/api/devices/tunnel"
        ));
        assert!(!tunnel_url_matches(
            local,
            "ws://127.0.0.1:9999/api/devices/tunnel"
        ));
        // Plain HTTP off loopback never yields a usable tunnel.
        assert!(!tunnel_url_matches(
            "http://app.vrspi.com",
            "ws://app.vrspi.com/x"
        ));
    }

    #[test]
    fn a_hostname_is_reduced_to_a_name_the_relay_accepts() {
        assert_eq!(sanitize_name("MacBook-Pro-2.local"), "MacBook-Pro-2");
        assert_eq!(sanitize_name("Khaireddine's Mac"), "Khaireddine-s-Mac");
        assert_eq!(sanitize_name("-x"), "x");
        assert_eq!(sanitize_name("_x"), "d_x");
        assert_eq!(sanitize_name(&"a".repeat(80)).len(), 64);
    }

    #[test]
    fn install_ids_are_hex_and_differ() {
        let first = new_install_id();
        let second = new_install_id();
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(first, second);
    }

    #[test]
    fn settings_written_before_any_field_existed_still_load() {
        let dir = std::env::temp_dir().join(format!("vrspi-ba-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SETTINGS_FILE);
        std::fs::write(&path, br#"{"install_id":"00","name":"mac"}"#).unwrap();
        let settings = load_settings_from(&path).unwrap().unwrap();
        assert!(!settings.browser_access);
        assert_eq!(settings.device_id, None);
        assert_eq!(load_settings_from(&dir.join("missing.json")).unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
