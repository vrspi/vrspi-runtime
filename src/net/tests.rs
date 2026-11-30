use super::{http, websocket};
use futures_util::{SinkExt, StreamExt};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

struct Handshake {
    token: &'static str,
}
impl tokio_tungstenite::tungstenite::handshake::server::Callback for Handshake {
    // tungstenite fixes this trait's error to an unboxed HTTP response.
    #[allow(clippy::result_large_err)]
    fn on_request(
        self,
        request: &tokio_tungstenite::tungstenite::handshake::server::Request,
        mut response: tokio_tungstenite::tungstenite::handshake::server::Response,
    ) -> Result<
        tokio_tungstenite::tungstenite::handshake::server::Response,
        tokio_tungstenite::tungstenite::handshake::server::ErrorResponse,
    > {
        assert_eq!(
            request.headers().get("authorization").expect("auth"),
            format!("Bearer {}", self.token).as_str()
        );
        assert_eq!(
            request
                .headers()
                .get("sec-websocket-protocol")
                .expect("subprotocol"),
            websocket::SUBPROTOCOL
        );
        assert!(request.headers().get("origin").is_none());
        assert_eq!(
            request.headers().get("x-vrspi-version").expect("version"),
            env!("CARGO_PKG_VERSION")
        );
        response.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            tokio_tungstenite::tungstenite::http::HeaderValue::from_static(websocket::SUBPROTOCOL),
        );
        Ok(response)
    }
}

struct Identity {
    cert: CertificateDer<'static>,
    key: Vec<u8>,
}
impl Identity {
    fn new(name: &str) -> Self {
        let identity =
            rcgen::generate_simple_self_signed(vec![name.to_owned()]).expect("certificate");
        Self {
            cert: identity.cert.der().clone(),
            key: identity.signing_key.serialize_der(),
        }
    }
    fn server(&self) -> Arc<rustls::ServerConfig> {
        Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![self.cert.clone()],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key.clone())),
                )
                .expect("server TLS"),
        )
    }
    fn connector(&self) -> tokio_tungstenite::Connector {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.cert.clone()).expect("test root");
        tokio_tungstenite::Connector::Rustls(Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        ))
    }
}

// The local peer records the request and sends arbitrary HTTP bytes over TLS.
// Every socket has a short timeout, so a negative certificate test cannot hang.
fn https_peer(identity: &Identity, reply: Vec<u8>) -> (String, std::thread::JoinHandle<Vec<u8>>) {
    https_peer_with_body_delay(identity, reply, Duration::ZERO)
}

fn https_peer_with_body_delay(
    identity: &Identity,
    reply: Vec<u8>,
    body_delay: Duration,
) -> (String, std::thread::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let address = listener.local_addr().expect("address");
    let config = identity.server();
    let thread = std::thread::spawn(move || {
        let (socket, _) = listener.accept().expect("accept");
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        socket
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        let connection = rustls::ServerConnection::new(config).expect("server connection");
        let mut tls = rustls::StreamOwned::new(connection, socket);
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            let Ok(count) = tls.read(&mut buffer) else {
                return request;
            };
            if count == 0 {
                return request;
            }
            request.extend_from_slice(&buffer[..count]);
            if let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..header_end]).to_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("content-length: ")
                            .and_then(|v| v.parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if request.len() >= header_end + 4 + length {
                    break;
                }
            }
        }
        if body_delay.is_zero() {
            let _ = tls.write_all(&reply);
        } else {
            let split = reply
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .expect("headers")
                + 4;
            let _ = tls.write_all(&reply[..split]);
            let _ = tls.flush();
            std::thread::sleep(body_delay);
            let _ = tls.write_all(&reply[split..]);
        }
        let _ = tls.flush();
        request
    });
    (format!("https://localhost:{}", address.port()), thread)
}
fn response(status: &str, body: &[u8], extra: &str) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

#[test]
fn https_sends_bearer_and_json_over_validated_tls() {
    let identity = Identity::new("localhost");
    let (url, peer) = https_peer(&identity, response("200 OK", br#"{"ok":true}"#, ""));
    let value = http::test_json(
        &http::test_client(&identity.cert, Duration::from_secs(2)),
        "POST",
        &url,
        Some("test-token"),
        Some(&serde_json::json!({ "name": "workstation" })),
    )
    .expect("JSON response");
    assert_eq!(value, serde_json::json!({"ok": true}));
    let request = String::from_utf8(peer.join().expect("join")).expect("request UTF8");
    assert!(request
        .to_lowercase()
        .contains("authorization: bearer test-token\r\n"));
    assert!(request.contains(r#"{"name":"workstation"}"#));
}

#[test]
fn oauth_form_is_encoded_in_process() {
    let identity = Identity::new("localhost");
    let (url, peer) = https_peer(&identity, response("200 OK", b"{}", ""));
    http::test_form(
        &http::test_client(&identity.cert, Duration::from_secs(2)),
        &url,
        &[("scope", "openid offline_access"), ("token", "a+b/c=&d")],
    )
    .expect("form response");
    let request = String::from_utf8(peer.join().expect("join")).expect("UTF8");
    assert!(request.contains("scope=openid+offline_access&token=a%2Bb%2Fc%3D%26d"));
    assert!(request
        .to_lowercase()
        .contains("content-type: application/x-www-form-urlencoded"));
}

#[test]
fn https_refuses_untrusted_and_wrong_hostname_certificates() {
    let identity = Identity::new("localhost");
    let (url, peer) = https_peer(&identity, response("200 OK", b"{}", ""));
    assert!(matches!(
        http::request_json("GET", &url, None, None),
        Err(http::Error::Network(_))
    ));
    assert!(peer.join().expect("join").is_empty());
    let wrong_name = Identity::new("other.invalid");
    let (url, peer) = https_peer(&wrong_name, response("200 OK", b"{}", ""));
    assert!(http::test_json(
        &http::test_client(&wrong_name.cert, Duration::from_secs(2)),
        "GET",
        &url,
        None,
        None
    )
    .is_err());
    assert!(peer.join().expect("join").is_empty());
}

#[test]
fn https_does_not_follow_redirects_or_forward_credentials() {
    let identity = Identity::new("localhost");
    let target = TcpListener::bind("127.0.0.1:0").expect("target");
    target.set_nonblocking(true).expect("nonblocking");
    let location = format!(
        "Location: https://localhost:{}/stolen\r\n",
        target.local_addr().expect("address").port()
    );
    let (url, peer) = https_peer(
        &identity,
        response("307 Temporary Redirect", b"", &location),
    );
    assert!(http::test_json(
        &http::test_client(&identity.cert, Duration::from_secs(2)),
        "POST",
        &url,
        Some("private-token"),
        None
    )
    .is_err());
    peer.join().expect("join");
    assert!(target.accept().is_err(), "no redirect connection attempted");
}

#[test]
fn https_response_limit_covers_declared_and_chunked_bodies() {
    let identity = Identity::new("localhost");
    for reply in [
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            http::MAX_RESPONSE_BYTES + 1
        )
        .into_bytes(),
        {
            let body = vec![b' '; http::MAX_RESPONSE_BYTES + 1];
            let mut out = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                body.len()
            )
            .into_bytes();
            out.extend(body);
            out.extend(b"\r\n0\r\n\r\n");
            out
        },
    ] {
        let (url, peer) = https_peer(&identity, reply);
        let result = http::test_json(
            &http::test_client(&identity.cert, Duration::from_secs(2)),
            "GET",
            &url,
            None,
            None,
        );
        assert!(
            matches!(result, Err(http::Error::Other(ref s)) if s.contains("too large")),
            "{result:?}"
        );
        peer.join().expect("join");
    }
}

#[test]
fn http_error_categories_preserve_oauth_and_empty_delete() {
    assert_eq!(http::parse_response(204, b""), Ok(serde_json::Value::Null));
    assert_eq!(
        http::parse_response(400, br#"{"error":"authorization_pending"}"#),
        Err(http::Error::Rejected("authorization_pending".into()))
    );
    assert_eq!(
        http::parse_response(401, b"<html>login</html>"),
        Err(http::Error::Rejected("not authorized".into()))
    );
    assert!(matches!(
        http::parse_response(503, b"oops"),
        Err(http::Error::Network(_))
    ));
    assert!(matches!(
        http::parse_response(200, b"not JSON"),
        Err(http::Error::Other(_))
    ));
}

#[test]
fn rejects_plaintext_url_credentials_and_header_injection_without_io() {
    for url in [
        "http://example.invalid/",
        "https://user:secret@localhost/",
        "file:///tmp/a",
        "https://localhost/#secret",
    ] {
        assert!(http::request_json("GET", url, None, None).is_err());
    }
    assert!(http::request_json(
        "GET",
        "https://localhost/",
        Some("token\r\nInjected: yes"),
        None
    )
    .is_err());
}

#[test]
fn http_timeout_includes_tls_handshake_and_redacts_url_secrets() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let address = listener.local_addr().expect("address");
    let hold = std::thread::spawn(move || {
        let _socket = listener.accept().expect("accept");
        std::thread::sleep(Duration::from_millis(300));
    });
    let client = http::test_client(&Identity::new("localhost").cert, Duration::from_millis(50));
    let error = http::test_json(
        &client,
        "GET",
        &format!("https://localhost:{}/?secret=do-not-log", address.port()),
        None,
        None,
    )
    .expect_err("timeout");
    assert!(!format!("{error:?}").contains("do-not-log"));
    assert!(matches!(error, http::Error::Network(_)));
    hold.join().expect("join");
}

#[tokio::test]
async fn wss_delivers_binary_control_and_close_frames_to_caller() {
    use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
    let identity = Identity::new("localhost");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let url = format!(
        "wss://localhost:{}",
        listener.local_addr().expect("address").port()
    );
    let acceptor = tokio_rustls::TlsAcceptor::from(identity.server());
    let peer = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acceptor.accept(tcp).await.expect("TLS");
        let mut ws = tokio_tungstenite::accept_hdr_async(
            tls,
            Handshake {
                token: "device-token",
            },
        )
        .await
        .expect("upgrade");
        assert_eq!(
            ws.next().await.expect("message").expect("binary"),
            websocket::Message::Binary(b"from-device".to_vec().into())
        );
        ws.send(websocket::Message::Binary(b"from-relay".to_vec().into()))
            .await
            .expect("send");
        ws.send(websocket::Message::Ping(b"probe".to_vec().into()))
            .await
            .expect("ping");
        ws.send(websocket::Message::Pong(b"answer".to_vec().into()))
            .await
            .expect("pong");
        ws.close(Some(CloseFrame {
            code: CloseCode::Library(4001),
            reason: "revoked".into(),
        }))
        .await
        .expect("close");
    });
    let mut ws = websocket::test_connect(
        &url,
        "device-token",
        Some(identity.connector()),
        websocket::Limits::default(),
    )
    .await
    .expect("connect");
    ws.send(websocket::Message::Binary(b"from-device".to_vec().into()))
        .await
        .expect("send");
    assert_eq!(
        ws.next().await.expect("data").expect("valid data"),
        websocket::Message::Binary(b"from-relay".to_vec().into())
    );
    assert!(matches!(
        ws.next().await,
        Some(Ok(websocket::Message::Ping(_)))
    ));
    assert!(matches!(
        ws.next().await,
        Some(Ok(websocket::Message::Pong(_)))
    ));
    let websocket::Message::Close(Some(close)) =
        ws.next().await.expect("close").expect("valid close")
    else {
        panic!("close")
    };
    assert_eq!(u16::from(close.code), 4001);
    assert_eq!(close.reason, "revoked");
    peer.await.expect("peer");
}

#[tokio::test]
async fn wss_rejects_untrusted_tls_and_upgrade_redirect() {
    let identity = Identity::new("localhost");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let url = format!(
        "wss://localhost:{}",
        listener.local_addr().expect("address").port()
    );
    let acceptor = tokio_rustls::TlsAcceptor::from(identity.server());
    let peer = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        assert!(acceptor.accept(tcp).await.is_err());
    });
    assert!(matches!(
        websocket::connect(&url, "device-token").await,
        Err(websocket::Error::Transport)
    ));
    peer.await.expect("peer");
    let (url, peer) = https_peer(
        &identity,
        response(
            "307 Temporary Redirect",
            b"",
            "Location: wss://other.invalid/\r\n",
        ),
    );
    let error = websocket::test_connect(
        &url.replacen("https:", "wss:", 1),
        "device-token",
        Some(identity.connector()),
        websocket::Limits::default(),
    )
    .await
    .expect_err("refused");
    assert_eq!(error, websocket::Error::Rejected(307));
    peer.join().expect("peer");
}

#[tokio::test]
async fn wss_limits_and_handshake_timeout_are_enforced() {
    let identity = Identity::new("localhost");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let url = format!(
        "wss://localhost:{}",
        listener.local_addr().expect("address").port()
    );
    let acceptor = tokio_rustls::TlsAcceptor::from(identity.server());
    let peer = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_hdr_async(
            acceptor.accept(tcp).await.expect("TLS"),
            Handshake { token: "token" },
        )
        .await
        .expect("upgrade");
        ws.send(websocket::Message::Binary(vec![0; 65].into()))
            .await
            .expect("send");
    });
    let limits = websocket::Limits {
        max_frame_bytes: 32,
        max_message_bytes: 64,
        ..Default::default()
    };
    let mut ws = websocket::test_connect(&url, "token", Some(identity.connector()), limits)
        .await
        .expect("connect");
    assert!(ws.next().await.expect("message").is_err());
    peer.await.expect("peer");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let url = format!(
        "wss://localhost:{}",
        listener.local_addr().expect("address").port()
    );
    let hold = tokio::spawn(async move {
        let _socket = listener.accept().await.expect("accept");
        tokio::time::sleep(Duration::from_millis(300)).await;
    });
    assert!(matches!(
        websocket::test_connect(
            &url,
            "token",
            None,
            websocket::Limits {
                connect_timeout: Duration::from_millis(50),
                ..Default::default()
            }
        )
        .await,
        Err(websocket::Error::Timeout)
    ));
    hold.await.expect("peer");
    assert!(matches!(
        websocket::connect("ws://example.invalid/", "token").await,
        Err(websocket::Error::InvalidEndpoint)
    ));
    assert!(matches!(
        websocket::connect("wss://localhost/", "token\r\nInjected: yes").await,
        Err(websocket::Error::InvalidCredential)
    ));
}

#[tokio::test]
async fn wss_rejects_message_overflow_across_small_fragments() {
    use tokio_tungstenite::tungstenite::protocol::frame::{
        coding::{Data, OpCode},
        Frame,
    };
    let identity = Identity::new("localhost");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let url = format!(
        "wss://localhost:{}",
        listener.local_addr().expect("address").port()
    );
    let acceptor = tokio_rustls::TlsAcceptor::from(identity.server());
    let peer = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acceptor.accept(tcp).await.expect("TLS");
        let mut ws = tokio_tungstenite::accept_hdr_async(tls, Handshake { token: "token" })
            .await
            .expect("upgrade");
        for (opcode, end) in [
            (Data::Binary, false),
            (Data::Continue, false),
            (Data::Continue, true),
        ] {
            let _ = ws
                .send(websocket::Message::Frame(Frame::message(
                    vec![0; 24],
                    OpCode::Data(opcode),
                    end,
                )))
                .await;
        }
    });
    let mut ws = websocket::test_connect(
        &url,
        "token",
        Some(identity.connector()),
        websocket::Limits {
            max_frame_bytes: 32,
            max_message_bytes: 64,
            ..Default::default()
        },
    )
    .await
    .expect("connect");
    assert!(ws.next().await.expect("message").is_err());
    peer.await.expect("peer");
}

#[tokio::test]
async fn wss_rejects_missing_subprotocol_and_preserves_unauthorized_status() {
    let identity = Identity::new("localhost");
    for (status, expected) in [
        ("101 Switching Protocols", websocket::Error::Protocol),
        ("401 Unauthorized", websocket::Error::Rejected(401)),
    ] {
        // The malformed 101 also lacks the accept key: both failures must stay
        // a safe protocol error, with no credential-bearing response retained.
        let (url, peer) = https_peer(&identity, response(status, b"", ""));
        let error = websocket::test_connect(
            &url.replacen("https:", "wss:", 1),
            "private-token",
            Some(identity.connector()),
            websocket::Limits::default(),
        )
        .await
        .expect_err("refused");
        assert_eq!(error, expected);
        assert!(!format!("{error:?}").contains("private-token"));
        peer.join().expect("peer");
    }
}

#[test]
fn http_global_timeout_remains_active_after_response_headers() {
    let identity = Identity::new("localhost");
    let (url, peer) = https_peer_with_body_delay(
        &identity,
        response("200 OK", br#"{"ok":true}"#, ""),
        Duration::from_millis(300),
    );
    let client = http::test_client(&identity.cert, Duration::from_millis(50));
    assert!(matches!(
        http::test_json(&client, "GET", &url, None, None),
        Err(http::Error::Network(_))
    ));
    peer.join().expect("peer");
}

#[test]
fn network_endpoint_validation_handles_ipv6_and_rejects_ambiguous_authorities() {
    for url in [
        "https://auth.vrspi.com/realm",
        "https://localhost:8443/path?q=value",
        "https://[::1]:8443/path",
    ] {
        assert!(super::secure_url(url, "https"), "{url}");
    }
    for url in [
        "http://localhost/",
        "https://user:secret@localhost/",
        "https://localhost/#hidden",
        "https://localhost/\r\nInjected: value",
        "https://",
        "/relative/path",
        "https://localhost\\@other.invalid/",
    ] {
        assert!(!super::secure_url(url, "https"), "{url}");
    }
}

#[test]
fn oauth_rejections_and_empty_delete_responses_pass_through_ureq() {
    let identity = Identity::new("localhost");
    let (url, peer) = https_peer(
        &identity,
        response(
            "400 Bad Request",
            br#"{"error":"authorization_pending"}"#,
            "",
        ),
    );
    assert_eq!(
        http::test_form(
            &http::test_client(&identity.cert, Duration::from_secs(2)),
            &url,
            &[("device_code", "test")]
        ),
        Err(http::Error::Rejected("authorization_pending".into()))
    );
    peer.join().expect("peer");
    let (url, peer) = https_peer(&identity, response("204 No Content", b"", ""));
    assert_eq!(
        http::test_json(
            &http::test_client(&identity.cert, Duration::from_secs(2)),
            "DELETE",
            &url,
            Some("token"),
            None
        ),
        Ok(serde_json::Value::Null)
    );
    peer.join().expect("peer");
}

fn plain_http_peer(reply: Vec<u8>) -> (String, std::thread::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let url = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("address").port()
    );
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept");
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let n = socket.read(&mut buffer).expect("read");
            assert!(n > 0, "request ended early");
            request.extend_from_slice(&buffer[..n]);
            if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..end]).to_lowercase();
                let size = headers
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("content-length: ")
                            .and_then(|s| s.parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if request.len() >= end + 4 + size {
                    break;
                }
            }
            assert!(request.len() <= 64 * 1024, "test request bound");
        }
        socket.write_all(&reply).expect("reply");
        request
    });
    (url, peer)
}

#[test]
fn exact_loopback_http_json_and_form_are_allowed() {
    for host in ["127.0.0.1", "localhost", "[::1]"] {
        assert!(super::loopback_url(
            &format!("http://{host}:8790/x"),
            "http"
        ));
    }
    let (url, peer) = plain_http_peer(response("200 OK", br#"{"registered":true}"#, ""));
    let answer = http::request_json(
        "POST",
        &url,
        Some("dev-token"),
        Some(&serde_json::json!({"name":"dev"})),
    )
    .expect("local JSON");
    assert_eq!(answer, serde_json::json!({"registered":true}));
    let request = String::from_utf8(peer.join().expect("peer"))
        .expect("UTF8")
        .to_lowercase();
    assert!(request.contains("authorization: bearer dev-token\r\n"));
    assert!(request.contains("application/json"));
    let (url, peer) = plain_http_peer(response("200 OK", b"{}", ""));
    let url = url.replacen("127.0.0.1", "localhost", 1);
    http::post_form(&url, &[("scope", "openid offline_access")]).expect("local form");
    let request = String::from_utf8(peer.join().expect("peer")).expect("UTF8");
    assert!(request.contains("scope=openid+offline_access"));
}

#[test]
fn non_loopback_plain_http_and_url_credentials_are_rejected_before_io() {
    for url in [
        "http://example.invalid/x",
        "http://192.168.1.2/x",
        "http://127.0.0.2/x",
        "http://127.1/x",
        "http://localhost.evil.invalid/x",
        "http://127.0.0.1.evil.invalid/x",
        "http://[::ffff:127.0.0.1]/x",
        "http://localhost./x",
        "http://user:secret@localhost/x",
        "http://localhost/x#hidden",
    ] {
        assert!(
            matches!(
                http::request_json("POST", url, Some("dev-token"), None),
                Err(http::Error::Other(_))
            ),
            "{url}"
        );
        assert!(
            matches!(
                http::post_form(url, &[("secret", "token")]),
                Err(http::Error::Other(_))
            ),
            "{url}"
        );
    }
}

#[test]
fn loopback_http_redirect_does_not_forward_bearer_credentials() {
    let target = TcpListener::bind("127.0.0.1:0").expect("target");
    target.set_nonblocking(true).expect("nonblocking");
    let location = format!(
        "Location: http://127.0.0.1:{}/stolen\r\n",
        target.local_addr().expect("address").port()
    );
    let (url, peer) = plain_http_peer(response("307 Temporary Redirect", b"", &location));
    assert!(http::request_json("POST", &url, Some("dev-token"), None).is_err());
    peer.join().expect("peer");
    assert!(target.accept().is_err(), "no redirect connection made");
}
