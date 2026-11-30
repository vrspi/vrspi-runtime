//! Async WSS connection for the server-owned device tunnel. Stream consumers
//! own keepalive/reconnect policy; this layer bounds TLS/upgrade and WS buffers.
use std::time::Duration;

use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest, http::HeaderValue, protocol::WebSocketConfig,
};
use tokio_tungstenite::{
    connect_async_tls_with_config, Connector, MaybeTlsStream, WebSocketStream,
};

pub(crate) type Message = tokio_tungstenite::tungstenite::Message;
pub(crate) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
pub(crate) const MAX_FRAME_BYTES: usize = 64 * 1024;
pub(crate) const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
pub(crate) const SUBPROTOCOL: &str = "vrspi-tunnel.1";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error {
    InvalidEndpoint,
    InvalidCredential,
    InvalidLimits,
    Timeout,
    Rejected(u16),
    Transport,
    Protocol,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidEndpoint => {
                f.write_str("use WSS, or WS on 127.0.0.1/localhost/[::1], without URL credentials")
            }
            Self::InvalidLimits => f.write_str("invalid WebSocket resource limits"),
            Self::InvalidCredential => f.write_str("invalid device credential"),
            Self::Timeout => f.write_str("WSS connection timed out"),
            Self::Rejected(status) => write!(f, "WSS upgrade rejected ({status})"),
            Self::Protocol => f.write_str("WSS subprotocol negotiation failed"),
            Self::Transport => f.write_str("WSS connection failed"),
        }
    }
}
impl std::error::Error for Error {}

/// Caller-adjustable limits. No task is spawned: control frames and close codes
/// are read by the tunnel itself, which owns its keepalive/deadline policy.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub max_frame_bytes: usize,
    pub max_message_bytes: usize,
    pub connect_timeout: Duration,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_frame_bytes: MAX_FRAME_BYTES,
            max_message_bytes: MAX_MESSAGE_BYTES,
            connect_timeout: CONNECT_TIMEOUT,
        }
    }
}

/// Plaintext is permitted only for the exact development loopback names.
/// Never resolve an arbitrary hostname to decide whether credentials are local.
fn endpoint_allowed(url: &str) -> bool {
    super::secure_url(url, "wss") || super::loopback_url(url, "ws")
}

pub(crate) async fn connect(url: &str, token: &str) -> Result<Socket, Error> {
    connect_with_limits(url, token, Limits::default()).await
}

pub(crate) async fn connect_with_limits(
    url: &str,
    token: &str,
    limits: Limits,
) -> Result<Socket, Error> {
    connect_inner(url, token, None, limits, false).await
}

async fn connect_inner(
    url: &str,
    token: &str,
    connector: Option<Connector>,
    limits: Limits,
    device_header: bool,
) -> Result<Socket, Error> {
    if limits.max_frame_bytes == 0
        || limits.max_message_bytes == 0
        || limits.max_frame_bytes > 64 * 1024 * 1024
        || limits.max_message_bytes > 64 * 1024 * 1024
        || limits.connect_timeout.is_zero()
    {
        return Err(Error::InvalidLimits);
    }
    if !endpoint_allowed(url) {
        return Err(Error::InvalidEndpoint);
    }
    if !super::valid_bearer(token) {
        return Err(Error::InvalidCredential);
    }
    let mut request = url
        .into_client_request()
        .map_err(|_| Error::InvalidEndpoint)?;
    let mut credential = HeaderValue::from_str(&if device_header {
        token.to_owned()
    } else {
        format!("Bearer {token}")
    })
    .map_err(|_| Error::InvalidCredential)?;
    credential.set_sensitive(true);
    request.headers_mut().insert(
        if device_header {
            "X-Vrspi-Device-Token"
        } else {
            "Authorization"
        },
        credential,
    );
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static(SUBPROTOCOL),
    );
    request.headers_mut().insert(
        "X-Vrspi-Version",
        HeaderValue::from_static(env!("CARGO_PKG_VERSION")),
    );
    let config = WebSocketConfig::default()
        .read_buffer_size(16 * 1024)
        .write_buffer_size(16 * 1024)
        .max_write_buffer_size(limits.max_message_bytes.max(16 * 1024) + 32 * 1024)
        .max_frame_size(Some(limits.max_frame_bytes))
        .max_message_size(Some(limits.max_message_bytes))
        .accept_unmasked_frames(false);
    let result = tokio::time::timeout(
        limits.connect_timeout,
        connect_async_tls_with_config(request, Some(config), true, connector),
    )
    .await
    .map_err(|_| Error::Timeout)?;
    result
        .and_then(|(socket, response)| {
            if response.headers().get("Sec-WebSocket-Protocol").and_then(|v| v.to_str().ok()) != Some(SUBPROTOCOL) {
                return Err(tokio_tungstenite::tungstenite::Error::Protocol(
                    tokio_tungstenite::tungstenite::error::ProtocolError::SecWebSocketSubProtocolError(
                        tokio_tungstenite::tungstenite::error::SubProtocolError::NoSubProtocol
                    )
                ));
            }
            Ok(socket)
        })
        .map_err(|error| match error {
            tokio_tungstenite::tungstenite::Error::Http(response) => {
                Error::Rejected(response.status().as_u16())
            }
            tokio_tungstenite::tungstenite::Error::Protocol(_) => Error::Protocol,
            _ => Error::Transport,
        })
}

#[cfg(test)]
pub(crate) async fn test_connect(
    url: &str,
    token: &str,
    connector: Option<Connector>,
    limits: Limits,
) -> Result<Socket, Error> {
    connect_inner(url, token, connector, limits, false).await
}

#[cfg(test)]
pub(crate) async fn test_connect_device(
    url: &str,
    token: &str,
    connector: Option<Connector>,
    limits: Limits,
) -> Result<Socket, Error> {
    connect_inner(url, token, connector, limits, true).await
}

/// Dedicated device credential header required by the oauth2-proxy security
/// review: unlike Authorization, it is not parsed/stripped as an OIDC bearer.
/// Use this for the browser device tunnel when the reviewed spec is integrated.
pub(crate) async fn connect_device(
    url: &str,
    token: &str,
    limits: Limits,
) -> Result<Socket, Error> {
    connect_inner(url, token, None, limits, true).await
}

#[cfg(test)]
mod device_header_tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use std::sync::Arc;
    use tokio_tungstenite::tungstenite::handshake::server::{
        Callback, ErrorResponse, Request, Response,
    };
    struct Headers;
    impl Callback for Headers {
        // Callback's error response type is fixed by tungstenite's trait.
        #[allow(clippy::result_large_err)]
        fn on_request(
            self,
            request: &Request,
            mut response: Response,
        ) -> Result<Response, ErrorResponse> {
            assert!(request.headers().get("authorization").is_none());
            assert_eq!(
                request
                    .headers()
                    .get("x-vrspi-device-token")
                    .expect("device token"),
                "vdt_test-device-token"
            );
            assert!(request.headers().get("origin").is_none());
            response.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static(SUBPROTOCOL),
            );
            Ok(response)
        }
    }
    #[tokio::test]
    async fn dedicated_device_header_survives_without_an_oidc_authorization_header() {
        let identity =
            rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("certificate");
        let cert = identity.cert.der().clone();
        let server = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                    identity.signing_key.serialize_der(),
                )),
            )
            .expect("TLS");
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).expect("test root");
        let connector = Connector::Rustls(Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listen");
        let url = format!(
            "wss://localhost:{}",
            listener.local_addr().expect("address").port()
        );
        let peer = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let tls = tokio_rustls::TlsAcceptor::from(Arc::new(server))
                .accept(tcp)
                .await
                .expect("TLS");
            tokio_tungstenite::accept_hdr_async(tls, Headers)
                .await
                .expect("upgrade");
        });
        test_connect_device(
            &url,
            "vdt_test-device-token",
            Some(connector),
            Limits::default(),
        )
        .await
        .expect("connect");
        peer.await.expect("peer");
    }

    #[test]
    fn only_exact_loopback_hosts_allow_plaintext_websocket() {
        for url in [
            "ws://127.0.0.1:8790/api/devices/tunnel",
            "ws://localhost:8790/x",
            "ws://[::1]:8790/x",
            "wss://app.vrspi.com/api/devices/tunnel",
        ] {
            assert!(endpoint_allowed(url), "{url}");
        }
        for url in [
            "ws://app.vrspi.com/x",
            "ws://192.168.1.2/x",
            "ws://127.0.0.2/x",
            "ws://127.1/x",
            "ws://localhost.evil.invalid/x",
            "ws://127.0.0.1.evil.invalid/x",
            "ws://[::ffff:127.0.0.1]/x",
            "ws://localhost./x",
            "ws://user:secret@localhost/x",
            "ws://localhost/x#fragment",
            "http://localhost/x",
        ] {
            assert!(!endpoint_allowed(url), "{url}");
        }
    }

    #[tokio::test]
    async fn device_connect_reaches_plain_loopback_peer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listen");
        let url = format!(
            "ws://127.0.0.1:{}/api/devices/tunnel",
            listener.local_addr().expect("address").port()
        );
        let peer = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_hdr_async(tcp, Headers)
                .await
                .expect("upgrade");
            ws.send(Message::Binary(b"loopback".to_vec().into()))
                .await
                .expect("send");
        });
        let mut ws = connect_device(&url, "vdt_test-device-token", Limits::default())
            .await
            .expect("loopback connection");
        assert_eq!(
            ws.next().await.expect("message").expect("binary"),
            Message::Binary(b"loopback".to_vec().into())
        );
        peer.await.expect("peer");
        for url in [
            "ws://example.invalid/",
            "ws://192.168.1.2/",
            "ws://localhost.evil.invalid/",
        ] {
            assert!(
                matches!(
                    connect_device(url, "vdt_test-device-token", Limits::default()).await,
                    Err(Error::InvalidEndpoint)
                ),
                "{url}"
            );
        }
    }
}
