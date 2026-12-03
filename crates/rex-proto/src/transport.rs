//! Async WebSocket transport over Unix domain sockets, TCP, rustls TLS (`https://`), and `ssh://` (`rex __internal dial-stdio`).
//!
//! Note: `tokio-tungstenite` does NOT enable `permessage-deflate`, strictly enforcing Rex's
//! requirement that `hello`, frames `< 512B`, and `/api/data` streams are never compressed.

use std::io;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Once, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpStream, UnixStream};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Response as WsHandshakeResponse;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message, WebSocketConfig};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use crate::ProtoError;
use crate::endpoint::{ApiPath, RexEndpoint};

/// Default timeout for establishing a transport connection + WebSocket HTTP 101 upgrade.
pub const DEFAULT_DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum incoming WebSocket message size (16 MiB, generously above Rex's 1 MiB control limit).
const MAX_WS_MESSAGE_SIZE: usize = 16 * 1024 * 1024;
/// Maximum incoming WebSocket frame size (4 MiB).
const MAX_WS_FRAME_SIZE: usize = 4 * 1024 * 1024;

static CRYPTO_PROVIDER_INIT: Once = Once::new();
static SSH_PQ_KEX_OPTION: OnceLock<Option<String>> = OnceLock::new();
static SSH_PQ_HOSTKEY_OPTION: OnceLock<Option<String>> = OnceLock::new();

/// Preferred SSH key-exchange algorithms: hybrid post-quantum first, then classical fallbacks.
const PREFERRED_SSH_KEX: &[&str] = &[
    "mlkem768x25519-sha256",
    "sntrup761x25519-sha512",
    "sntrup761x25519-sha512@openssh.com",
    "curve25519-sha256",
    "curve25519-sha256@libssh.org",
    "ecdh-sha2-nistp256",
];

/// Preferred SSH host-key algorithms: hybrid post-quantum ML-DSA44+Ed25519 first, then modern classical.
const PREFERRED_SSH_HOSTKEYS: &[&str] = &[
    "ssh-mldsa44-ed25519-cert",
    "ssh-mldsa44-ed25519",
    "ssh-ed25519-cert-v01@openssh.com",
    "ssh-ed25519",
    "sk-ssh-ed25519-cert-v01@openssh.com",
    "sk-ssh-ed25519@openssh.com",
    "ecdsa-sha2-nistp256-cert-v01@openssh.com",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384-cert-v01@openssh.com",
    "ecdsa-sha2-nistp384",
    "rsa-sha2-512-cert-v01@openssh.com",
    "rsa-sha2-512",
    "rsa-sha2-256-cert-v01@openssh.com",
    "rsa-sha2-256",
];

/// Builds the post-quantum `rustls` [`rustls::crypto::CryptoProvider`]:
/// - Prefers hybrid `X25519MLKEM768` key exchange
/// - Keeps classical `X25519` and `P-256` (`SECP256R1`) enabled as fallbacks
pub fn pq_crypto_provider() -> rustls::crypto::CryptoProvider {
    use rustls::crypto::aws_lc_rs::{default_provider, kx_group};
    let mut provider = default_provider();
    provider.kx_groups = vec![
        kx_group::X25519MLKEM768,
        kx_group::X25519,
        kx_group::SECP256R1,
    ];
    provider
}

fn ensure_crypto_provider() {
    CRYPTO_PROVIDER_INIT.call_once(|| {
        let _ = pq_crypto_provider().install_default();
    });
}

/// Builds the hardened `rustls::ClientConfig`:
/// - Strictly enforces TLS 1.3 (no TLS 1.2 downgrade)
/// - Prefers `X25519MLKEM768` with `X25519` and `P-256` fallbacks
pub fn build_tls_client_config() -> Result<Arc<rustls::ClientConfig>, ProtoError> {
    ensure_crypto_provider();
    let provider = Arc::new(pq_crypto_provider());
    let tls13_builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| ProtoError::Transport(format!("failed to configure TLS 1.3: {e}")))?;

    let cfg = match tls13_builder.with_platform_verifier() {
        Ok(builder) => builder.with_no_client_auth(),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "platform TLS verifier unavailable; falling back to webpki-roots"
            );
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            rustls::ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|e| ProtoError::Transport(format!("failed to configure TLS 1.3: {e}")))?
                .with_root_certificates(roots)
                .with_no_client_auth()
        }
    };
    Ok(Arc::new(cfg))
}

fn build_tls_connector() -> Result<Connector, ProtoError> {
    Ok(Connector::Rustls(build_tls_client_config()?))
}

fn filter_ssh_algorithms(query: &str, preferred: &[&str]) -> Option<String> {
    let out = std::process::Command::new("ssh")
        .args(["-Q", query])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let supported: Vec<&str> = std::str::from_utf8(&out.stdout)
        .ok()?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let selected: Vec<&str> = preferred
        .iter()
        .copied()
        .filter(|alg| supported.contains(alg))
        .collect();
    (!selected.is_empty()).then(|| selected.join(","))
}

fn ssh_pq_kex_option() -> Option<&'static str> {
    SSH_PQ_KEX_OPTION
        .get_or_init(|| filter_ssh_algorithms("kex", PREFERRED_SSH_KEX))
        .as_deref()
}

fn ssh_pq_hostkey_option() -> Option<&'static str> {
    SSH_PQ_HOSTKEY_OPTION
        .get_or_init(|| filter_ssh_algorithms("key", PREFERRED_SSH_HOSTKEYS))
        .as_deref()
}

fn validate_ssh_arg(field: &str, value: &str) -> Result<(), ProtoError> {
    if value.is_empty()
        || value.starts_with('-')
        || value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\'))
    {
        return Err(ProtoError::Endpoint(format!(
            "unsafe SSH {field} `{value}` rejected"
        )));
    }
    Ok(())
}

/// Builds hardened `ssh` CLI arguments for dialing `rex __internal dial-stdio`.
///
/// Prevents SSH option injection (`--` before host + strict validation), blocks agent/X11/port/tunnel
/// forwarding leaks, disables escape sequences, and enforces PQ-preferred KEX & host-key order.
pub(crate) fn build_ssh_dial_args(
    user: Option<&str>,
    host: &str,
    port: Option<u16>,
    kex_algorithms: Option<&str>,
    hostkey_algorithms: Option<&str>,
) -> Result<Vec<String>, ProtoError> {
    validate_ssh_arg("host", host)?;
    if let Some(u) = user {
        validate_ssh_arg("username", u)?;
    }

    let mut args = vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ForwardAgent=no".into(),
        "-o".into(),
        "ForwardX11=no".into(),
        "-o".into(),
        "ClearAllForwardings=yes".into(),
        "-o".into(),
        "PermitLocalCommand=no".into(),
        "-o".into(),
        "Tunnel=no".into(),
        "-e".into(),
        "none".into(),
        "-T".into(),
    ];
    if let Some(kex) = kex_algorithms {
        args.push("-o".into());
        args.push(format!("KexAlgorithms={kex}"));
    }
    if let Some(hk) = hostkey_algorithms {
        args.push("-o".into());
        args.push(format!("HostKeyAlgorithms={hk}"));
    }
    if let Some(p) = port {
        args.push("-p".into());
        args.push(p.to_string());
    }
    if let Some(u) = user {
        args.push("-l".into());
        args.push(u.to_owned());
    }
    args.push("--".into());
    args.push(host.to_owned());
    args.push("rex".into());
    args.push("__internal".into());
    args.push("dial-stdio".into());
    Ok(args)
}

fn rex_ws_config() -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(MAX_WS_MESSAGE_SIZE);
    cfg.max_frame_size = Some(MAX_WS_FRAME_SIZE);
    cfg
}

/// Async bidirectional byte stream backed by `ssh <target> rex __internal dial-stdio`.
pub struct SshStdioStream {
    _child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl std::fmt::Debug for SshStdioStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshStdioStream").finish_non_exhaustive()
    }
}

impl AsyncRead for SshStdioStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for SshStdioStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

/// Unified WebSocket stream over Unix socket, TCP/TLS, SSH stdio, or in-memory duplex (for tests).
pub enum RexWsStream {
    Unix(Box<WebSocketStream<UnixStream>>),
    Tcp(Box<WebSocketStream<MaybeTlsStream<TcpStream>>>),
    Ssh(Box<WebSocketStream<SshStdioStream>>),
    Duplex(Box<WebSocketStream<tokio::io::DuplexStream>>),
}

impl RexWsStream {
    /// Wrap an in-memory `DuplexStream` WebSocket (for unit tests).
    pub fn from_duplex(ws: WebSocketStream<tokio::io::DuplexStream>) -> Self {
        Self::Duplex(Box::new(ws))
    }

    /// Receive the next WebSocket message. Cancel-safe across all variants.
    pub async fn next_message(
        &mut self,
    ) -> Option<Result<Message, tokio_tungstenite::tungstenite::Error>> {
        match self {
            Self::Unix(ws) => ws.next().await,
            Self::Tcp(ws) => ws.next().await,
            Self::Ssh(ws) => ws.next().await,
            Self::Duplex(ws) => ws.next().await,
        }
    }

    /// Send a WebSocket message and flush.
    pub async fn send_message(&mut self, msg: Message) -> Result<(), ProtoError> {
        let res = match self {
            Self::Unix(ws) => ws.send(msg).await,
            Self::Tcp(ws) => ws.send(msg).await,
            Self::Ssh(ws) => ws.send(msg).await,
            Self::Duplex(ws) => ws.send(msg).await,
        };
        res.map_err(|e| ProtoError::Transport(e.to_string()))
    }

    /// Gracefully close the WebSocket with an optional close frame.
    pub async fn close(&mut self, frame: Option<CloseFrame>) -> Result<(), ProtoError> {
        let res = match self {
            Self::Unix(ws) => ws.close(frame).await,
            Self::Tcp(ws) => ws.close(frame).await,
            Self::Ssh(ws) => ws.close(frame).await,
            Self::Duplex(ws) => ws.close(frame).await,
        };
        res.map_err(|e| ProtoError::Transport(e.to_string()))
    }

    /// Splits this WebSocket stream into independent sink and stream halves for full-duplex I/O.
    pub fn split(self) -> (RexWsSink, RexWsStreamHalf) {
        match self {
            Self::Unix(ws) => {
                let (sink, stream) = (*ws).split();
                (RexWsSink::Unix(sink), RexWsStreamHalf::Unix(stream))
            }
            Self::Tcp(ws) => {
                let (sink, stream) = (*ws).split();
                (RexWsSink::Tcp(sink), RexWsStreamHalf::Tcp(stream))
            }
            Self::Ssh(ws) => {
                let (sink, stream) = (*ws).split();
                (RexWsSink::Ssh(sink), RexWsStreamHalf::Ssh(stream))
            }
            Self::Duplex(ws) => {
                let (sink, stream) = (*ws).split();
                (RexWsSink::Duplex(sink), RexWsStreamHalf::Duplex(stream))
            }
        }
    }
}

/// Write half of a split [`RexWsStream`].
pub enum RexWsSink {
    Unix(SplitSink<WebSocketStream<UnixStream>, Message>),
    Tcp(SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>),
    Ssh(SplitSink<WebSocketStream<SshStdioStream>, Message>),
    Duplex(SplitSink<WebSocketStream<tokio::io::DuplexStream>, Message>),
}

impl RexWsSink {
    pub async fn send_message(&mut self, msg: Message) -> Result<(), ProtoError> {
        let res = match self {
            Self::Unix(s) => s.send(msg).await,
            Self::Tcp(s) => s.send(msg).await,
            Self::Ssh(s) => s.send(msg).await,
            Self::Duplex(s) => s.send(msg).await,
        };
        res.map_err(|e| ProtoError::Transport(e.to_string()))
    }

    pub async fn close(&mut self) -> Result<(), ProtoError> {
        let res = match self {
            Self::Unix(s) => s.close().await,
            Self::Tcp(s) => s.close().await,
            Self::Ssh(s) => s.close().await,
            Self::Duplex(s) => s.close().await,
        };
        res.map_err(|e| ProtoError::Transport(e.to_string()))
    }
}

/// Read half of a split [`RexWsStream`].
pub enum RexWsStreamHalf {
    Unix(SplitStream<WebSocketStream<UnixStream>>),
    Tcp(SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>),
    Ssh(SplitStream<WebSocketStream<SshStdioStream>>),
    Duplex(SplitStream<WebSocketStream<tokio::io::DuplexStream>>),
}

impl RexWsStreamHalf {
    pub async fn next_message(
        &mut self,
    ) -> Option<Result<Message, tokio_tungstenite::tungstenite::Error>> {
        match self {
            Self::Unix(s) => s.next().await,
            Self::Tcp(s) => s.next().await,
            Self::Ssh(s) => s.next().await,
            Self::Duplex(s) => s.next().await,
        }
    }
}

/// Verifies that the server's HTTP 101 WebSocket upgrade response negotiated the requested
/// `Sec-WebSocket-Protocol` subprotocol.
pub(crate) fn verify_negotiated_subprotocol(
    resp: &WsHandshakeResponse,
    expected: &str,
) -> Result<(), ProtoError> {
    let negotiated = resp
        .headers()
        .get("Sec-WebSocket-Protocol")
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    match negotiated {
        Some(actual) if actual == expected => Ok(()),
        Some(actual) => Err(ProtoError::Protocol(format!(
            "server negotiated unexpected WebSocket subprotocol `{actual}` (expected `{expected}`)"
        ))),
        None => Err(ProtoError::Protocol(format!(
            "server omitted Sec-WebSocket-Protocol header (expected `{expected}`)"
        ))),
    }
}

/// Dial a typed Rex WebSocket [`ApiPath`] with [`DEFAULT_DIAL_TIMEOUT`] and strict
/// `Sec-WebSocket-Protocol` negotiation verification.
pub async fn dial_websocket_path(
    endpoint: &RexEndpoint,
    api_path: ApiPath,
    subprotocol: &str,
) -> Result<RexWsStream, ProtoError> {
    dial_websocket_path_with_timeout(endpoint, api_path, subprotocol, DEFAULT_DIAL_TIMEOUT).await
}

/// Dial a typed Rex WebSocket [`ApiPath`] with an explicit connect+upgrade timeout.
pub async fn dial_websocket_path_with_timeout(
    endpoint: &RexEndpoint,
    api_path: ApiPath,
    subprotocol: &str,
    timeout: Duration,
) -> Result<RexWsStream, ProtoError> {
    let uri = endpoint.ws_uri_for(api_path);
    tokio::time::timeout(timeout, dial_websocket_uri(endpoint, &uri, subprotocol))
        .await
        .map_err(|_| {
            ProtoError::Timeout(format!(
                "timed out dialing {endpoint}{} after {}s",
                api_path.as_str(),
                timeout.as_secs()
            ))
        })?
}

async fn dial_websocket_uri(
    endpoint: &RexEndpoint,
    uri: &str,
    subprotocol: &str,
) -> Result<RexWsStream, ProtoError> {
    let mut request = uri
        .into_client_request()
        .map_err(|e| ProtoError::Endpoint(format!("invalid websocket URI `{uri}`: {e}")))?;

    let proto_hdr = HeaderValue::from_str(subprotocol)
        .map_err(|e| ProtoError::Protocol(format!("invalid subprotocol `{subprotocol}`: {e}")))?;
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", proto_hdr);

    let ws_config = Some(rex_ws_config());

    match endpoint {
        RexEndpoint::Unix(path) => {
            let stream = UnixStream::connect(path).await.map_err(|e| {
                ProtoError::Transport(format!("failed to connect to {}: {e}", path.display()))
            })?;
            let (ws, resp) =
                tokio_tungstenite::client_async_with_config(request, stream, ws_config)
                    .await
                    .map_err(|e| ProtoError::Transport(format!("unix WS handshake failed: {e}")))?;
            verify_negotiated_subprotocol(&resp, subprotocol)?;
            Ok(RexWsStream::Unix(Box::new(ws)))
        }
        RexEndpoint::Tcp {
            host, port, tls, ..
        } => {
            let tcp = TcpStream::connect((host.as_str(), *port))
                .await
                .map_err(|e| ProtoError::Transport(format!("TCP connect {host}:{port}: {e}")))?;
            let _ = tcp.set_nodelay(true);
            let connector = if *tls {
                Some(build_tls_connector()?)
            } else {
                Some(Connector::Plain)
            };
            let (ws, resp) =
                tokio_tungstenite::client_async_tls_with_config(request, tcp, ws_config, connector)
                    .await
                    .map_err(|e| {
                        ProtoError::Transport(format!("TCP/TLS WS handshake failed: {e}"))
                    })?;
            verify_negotiated_subprotocol(&resp, subprotocol)?;
            Ok(RexWsStream::Tcp(Box::new(ws)))
        }
        RexEndpoint::Ssh { user, host, port } => {
            let ssh_args = build_ssh_dial_args(
                user.as_deref(),
                host,
                *port,
                ssh_pq_kex_option(),
                ssh_pq_hostkey_option(),
            )?;
            let mut cmd = Command::new("ssh");
            cmd.args(&ssh_args);
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);

            let mut child = cmd.spawn().map_err(|e| {
                ProtoError::Transport(format!("failed to spawn ssh tunnel to `{host}`: {e}"))
            })?;
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| ProtoError::Transport("missing ssh stdin pipe".into()))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| ProtoError::Transport("missing ssh stdout pipe".into()))?;

            let stdio = SshStdioStream {
                _child: child,
                stdin,
                stdout,
            };
            let (ws, resp) = tokio_tungstenite::client_async_with_config(request, stdio, ws_config)
                .await
                .map_err(|e| ProtoError::Transport(format!("ssh WS handshake failed: {e}")))?;
            verify_negotiated_subprotocol(&resp, subprotocol)?;
            Ok(RexWsStream::Ssh(Box::new(ws)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::http::Response;

    #[test]
    fn verifies_negotiated_subprotocol_strictly() {
        let ok = Response::builder()
            .status(101)
            .header("Sec-WebSocket-Protocol", "rex.control.v1")
            .body(None)
            .unwrap();
        assert!(verify_negotiated_subprotocol(&ok, "rex.control.v1").is_ok());

        let wrong = Response::builder()
            .status(101)
            .header("Sec-WebSocket-Protocol", "rex.data.terminal.v1")
            .body(None)
            .unwrap();
        assert!(matches!(
            verify_negotiated_subprotocol(&wrong, "rex.control.v1"),
            Err(ProtoError::Protocol(_))
        ));

        let missing = Response::builder().status(101).body(None).unwrap();
        assert!(matches!(
            verify_negotiated_subprotocol(&missing, "rex.control.v1"),
            Err(ProtoError::Protocol(_))
        ));
    }

    #[test]
    fn pq_provider_prefers_x25519mlkem768_with_classical_fallbacks() {
        use rustls::NamedGroup;
        let provider = pq_crypto_provider();
        let groups: Vec<NamedGroup> = provider.kx_groups.iter().map(|g| g.name()).collect();
        assert_eq!(
            groups,
            vec![
                NamedGroup::X25519MLKEM768,
                NamedGroup::X25519,
                NamedGroup::secp256r1,
            ]
        );
    }

    #[test]
    fn client_hello_enforces_tls13_and_offers_x25519mlkem768_key_share() {
        use rustls::pki_types::ServerName;

        let cfg = build_tls_client_config().expect("TLS 1.3 PQ config");
        let server_name = ServerName::try_from("rex.example.com").unwrap();
        let mut conn = rustls::ClientConnection::new(cfg, server_name).unwrap();
        let mut record = Vec::new();
        conn.write_tls(&mut record).unwrap();

        // Parse TLS record header (type=0x16 Handshake) + Handshake header (type=0x01 ClientHello).
        assert_eq!(record[0], 0x16, "expected TLS handshake record");
        let hs = &record[5..];
        assert_eq!(hs[0], 0x01, "expected ClientHello");
        let hs_len = ((hs[1] as usize) << 16) | ((hs[2] as usize) << 8) | (hs[3] as usize);
        let body = &hs[4..4 + hs_len];

        // Skip legacy_version(2) + random(32) + session_id + cipher_suites + compression_methods.
        let mut idx = 2 + 32;
        let sid_len = body[idx] as usize;
        idx += 1 + sid_len;
        let cs_len = u16::from_be_bytes([body[idx], body[idx + 1]]) as usize;
        idx += 2 + cs_len;
        let cm_len = body[idx] as usize;
        idx += 1 + cm_len;
        let ext_total = u16::from_be_bytes([body[idx], body[idx + 1]]) as usize;
        idx += 2;
        let ext_end = idx + ext_total;

        let mut supported_versions = Vec::new();
        let mut supported_groups = Vec::new();
        let mut key_share_groups = Vec::new();

        while idx + 4 <= ext_end {
            let ext_type = u16::from_be_bytes([body[idx], body[idx + 1]]);
            let ext_len = u16::from_be_bytes([body[idx + 2], body[idx + 3]]) as usize;
            let data = &body[idx + 4..idx + 4 + ext_len];
            idx += 4 + ext_len;

            match ext_type {
                // supported_versions (0x002b)
                0x002b => {
                    let list_len = data[0] as usize;
                    for &chunk in data[1..1 + list_len].as_chunks::<2>().0 {
                        supported_versions.push(u16::from_be_bytes(chunk));
                    }
                }
                // supported_groups (0x000a)
                0x000a => {
                    let list_len = u16::from_be_bytes([data[0], data[1]]) as usize;
                    for &chunk in data[2..2 + list_len].as_chunks::<2>().0 {
                        supported_groups.push(u16::from_be_bytes(chunk));
                    }
                }
                // key_share (0x0033)
                0x0033 => {
                    let list_len = u16::from_be_bytes([data[0], data[1]]) as usize;
                    let mut p = 2;
                    while p + 4 <= 2 + list_len {
                        let group = u16::from_be_bytes([data[p], data[p + 1]]);
                        let klen = u16::from_be_bytes([data[p + 2], data[p + 3]]) as usize;
                        key_share_groups.push(group);
                        p += 4 + klen;
                    }
                }
                _ => {}
            }
        }

        // 1. TLS 1.3 only (0x0304); TLS 1.2 (0x0303) must NOT be offered.
        assert_eq!(supported_versions, vec![0x0304]);
        // 2 & 3. X25519MLKEM768 (0x11ec) preferred, with X25519 (0x001d) & P-256 (0x0017) fallbacks.
        assert_eq!(supported_groups, vec![0x11ec, 0x001d, 0x0017]);
        // Initial key share leads with X25519MLKEM768.
        assert_eq!(key_share_groups.first().copied(), Some(0x11ec));
    }

    #[test]
    fn ssh_dial_args_prevent_leaks_and_option_injection() {
        let args = build_ssh_dial_args(
            Some("alice"),
            "devbox.ts.net",
            Some(2222),
            Some("mlkem768x25519-sha256,curve25519-sha256,ecdh-sha2-nistp256"),
            Some("ssh-mldsa44-ed25519,ssh-ed25519"),
        )
        .unwrap();

        assert!(args.windows(2).any(|w| w == ["-o", "BatchMode=yes"]));
        assert!(args.windows(2).any(|w| w == ["-o", "ForwardAgent=no"]));
        assert!(args.windows(2).any(|w| w == ["-o", "ForwardX11=no"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["-o", "ClearAllForwardings=yes"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["-o", "PermitLocalCommand=no"])
        );
        assert!(args.windows(2).any(|w| w == ["-o", "Tunnel=no"]));
        assert!(args.windows(2).any(|w| w == ["-e", "none"]));
        assert!(args.windows(2).any(|w| w
            == [
                "-o",
                "KexAlgorithms=mlkem768x25519-sha256,curve25519-sha256,ecdh-sha2-nistp256"
            ]));
        assert!(
            args.windows(2)
                .any(|w| w == ["-o", "HostKeyAlgorithms=ssh-mldsa44-ed25519,ssh-ed25519"])
        );
        let dash_pos = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[dash_pos + 1], "devbox.ts.net");
        assert_eq!(&args[dash_pos + 2..], ["rex", "__internal", "dial-stdio"]);

        // Reject option injection in host or username even if constructed directly.
        assert!(build_ssh_dial_args(None, "-oProxyCommand=id", None, None, None).is_err());
        assert!(build_ssh_dial_args(Some("-oForwardAgent=yes"), "host", None, None, None).is_err());
    }
}
