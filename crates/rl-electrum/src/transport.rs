//! Socket construction for the three routes (PLAN §5.11): plain TCP, TLS
//! (no public CA is consulted; the leaf's key is pinned per server when the
//! caller passes a [`TlsPins`] policy, P6-V31), and SOCKS5 (the target
//! hostname is passed to the proxy, so DNS resolves there — the same shape
//! `rl-p2p` uses for peers).
//!
//! The TLS path accepts any certificate *chain*: PLAN §5.11 does not trust
//! the certificate for integrity because every fact the server returns is
//! proven against headers/checkpoints we hold (A1-2). What it checks
//! (P6-V31, trust on first use) is the leaf's SubjectPublicKeyInfo against
//! the caller's pin policy, after the handshake and before any request; a
//! refused key fails the connect with [`ElectrumError::Tls`] carrying a
//! [`crate::CertRefused`]. The leaf's whole-certificate SHA-256 is still
//! recorded in [`crate::ServerInfo`] for provenance.

use std::sync::Arc;
use std::time::Duration;

use rl_primitives::hash::sha256;
use tokio::io::{AsyncRead, AsyncWrite, BufReader, ReadHalf, WriteHalf, split};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::SignatureScheme;
use tokio_rustls::rustls::client::WebPkiServerVerifier;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_socks::tcp::Socks5Stream;

use crate::endpoint::{Endpoint, TransportKind};
use crate::error::ElectrumError;
use crate::pin::{TlsPins, spki_fingerprint};

/// TCP/SOCKS/TLS-connect timeout for a new Electrum connection (the same
/// bound the gen_checkpoints client uses, `rl-spv::electrumx::CONNECT_TIMEOUT`).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Default per-request read timeout (the same bound as
/// `rl-spv::electrumx::READ_TIMEOUT`); override with
/// [`crate::ElectrumClient::with_read_timeout`].
pub const READ_TIMEOUT: Duration = Duration::from_secs(120);

/// A type-erased bidirectional stream: whatever a transport produces
/// (`TcpStream`, a TLS-wrapped stream, a SOCKS5 tunnel, …) is boxed into
/// this so [`crate::ElectrumClient`] stays non-generic. (Rust only allows
/// auto-traits as *additional* traits on a trait object, so the
/// read+write+unpin bound lives in one local trait.)
pub(crate) trait Stream: AsyncRead + AsyncWrite + Unpin {}
impl<T: AsyncRead + AsyncWrite + Unpin> Stream for T {}
pub(crate) type ErasedStream = Box<dyn Stream>;

/// A connected socket, split for read/write, plus the transport facts the
/// client records in [`crate::ServerInfo`].
pub(crate) struct Connected {
    pub(crate) reader: BufReader<ReadHalf<ErasedStream>>,
    pub(crate) writer: WriteHalf<ErasedStream>,
    pub(crate) fingerprint: Option<String>,
    pub(crate) kind: TransportKind,
}

/// Build the socket for `endpoint` (connect + optional handshake), within
/// [`CONNECT_TIMEOUT`]. On the two TLS routes a `Some(pins)` policy checks
/// the leaf's key before the socket is handed back (P6-V31); plain TCP and
/// SOCKS5-TCP carry no certificate, so `pins` doesn't apply to them.
pub(crate) async fn connect(
    endpoint: &Endpoint,
    pins: Option<&dyn TlsPins>,
) -> Result<Connected, ElectrumError> {
    match endpoint {
        Endpoint::Tcp { host, port } => {
            let stream = tcp_connect(host, *port).await?;
            let erased: ErasedStream = Box::new(stream);
            let (r, w) = split(erased);
            Ok(Connected {
                reader: BufReader::new(r),
                writer: w,
                fingerprint: None,
                kind: TransportKind::Tcp,
            })
        }
        Endpoint::Tls { host, port } => {
            let stream = tcp_connect(host, *port).await?;
            let (tls, fingerprint) = tls_handshake(host, *port, stream, pins).await?;
            let (r, w) = split(tls);
            Ok(Connected {
                reader: BufReader::new(r),
                writer: w,
                fingerprint,
                kind: TransportKind::Tls,
            })
        }
        Endpoint::Socks5 {
            proxy_host,
            proxy_port,
            host,
            port,
        } => {
            let stream = socks5_connect(proxy_host, *proxy_port, host, *port).await?;
            let erased: ErasedStream = Box::new(stream);
            let (r, w) = split(erased);
            Ok(Connected {
                reader: BufReader::new(r),
                writer: w,
                fingerprint: None,
                kind: TransportKind::Socks5Tcp,
            })
        }
        Endpoint::Socks5Tls {
            proxy_host,
            proxy_port,
            host,
            port,
        } => {
            let stream = socks5_connect(proxy_host, *proxy_port, host, *port).await?;
            let (tls, fingerprint) = tls_handshake(host, *port, stream, pins).await?;
            let (r, w) = split(tls);
            Ok(Connected {
                reader: BufReader::new(r),
                writer: w,
                fingerprint,
                kind: TransportKind::Socks5Tls,
            })
        }
    }
}

/// A plain `TcpStream` connect within [`CONNECT_TIMEOUT`].
async fn tcp_connect(host: &str, port: u16) -> Result<TcpStream, ElectrumError> {
    timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| ElectrumError::Connect {
            host: host.to_string(),
            port,
            reason: "connect timeout".to_string(),
        })?
        .map_err(|e| ElectrumError::Connect {
            host: host.to_string(),
            port,
            reason: e.to_string(),
        })
}

/// A SOCKS5 connect through `proxy_host:proxy_port` to `host:port`. The
/// target is passed as a **hostname** (SOCKS5 ATYP 3 — domain name), so the
/// proxy resolves it; DNS never leaks locally (the same rule `rl-p2p`
/// applies to peers).
async fn socks5_connect(
    proxy_host: &str,
    proxy_port: u16,
    host: &str,
    port: u16,
) -> Result<Socks5Stream<TcpStream>, ElectrumError> {
    match timeout(
        CONNECT_TIMEOUT,
        Socks5Stream::connect((proxy_host, proxy_port), (host, port)),
    )
    .await
    {
        Err(_) => Err(ElectrumError::Connect {
            host: proxy_host.to_string(),
            port: proxy_port,
            reason: "socks5 connect timeout".to_string(),
        }),
        Ok(Err(e)) => Err(ElectrumError::Socks(e)),
        Ok(Ok(stream)) => Ok(stream),
    }
}

/// Complete the TLS handshake over `stream`, accepting any server
/// certificate chain (see [`UntrustedServerCert`]) and recording the leaf
/// certificate's [`cert_fingerprint`]. With `Some(pins)` the leaf's
/// [`spki_fingerprint`] must pass [`TlsPins::check`] (P6-V31): a refusal,
/// or a leaf whose key can't be read, drops the connection before any
/// request is written. The returned stream is type-erased ([`ErasedStream`]).
async fn tls_handshake<S>(
    host: &str,
    port: u16,
    stream: S,
    pins: Option<&dyn TlsPins>,
) -> Result<(ErasedStream, Option<String>), ElectrumError>
where
    S: AsyncRead + AsyncWrite + Unpin + 'static,
{
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|e| ElectrumError::Malformed(format!("server name `{host}`: {e:?}")))?;
    let verifier = UntrustedServerCert::new()?;
    let config = ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(config));
    let tls = timeout(CONNECT_TIMEOUT, connector.connect(server_name, stream))
        .await
        .map_err(|_| ElectrumError::Connect {
            host: host.to_string(),
            port,
            reason: "tls handshake timeout".to_string(),
        })?
        .map_err(|e: std::io::Error| ElectrumError::Tls(Box::new(e)))?;
    // Record the fingerprints *before* boxing: `get_ref` borrows the
    // whole stream.
    let (fingerprint, spki) = {
        let (_, state) = tls.get_ref();
        let leaf = state.peer_certificates().and_then(|certs| certs.first());
        (
            leaf.map(|l| cert_fingerprint(l.as_ref())),
            leaf.and_then(|l| spki_fingerprint(l.as_ref())),
        )
    };
    if let Some(pins) = pins {
        // P6-V31: the key check runs before anything is sent; a refusal
        // returns here and the dropped stream closes the connection.
        let Some(spki) = spki else {
            return Err(ElectrumError::Tls(Box::new(
                tokio_rustls::rustls::Error::General(format!(
                    "{host}:{port}: the TLS certificate's public key can't be read"
                )),
            )));
        };
        pins.check(host, port, &spki)
            .map_err(|refused| ElectrumError::Tls(Box::new(refused)))?;
    }
    let erased: ErasedStream = Box::new(tls);
    Ok((erased, fingerprint))
}

/// The SHA-256 of a DER certificate, as a lowercase 64-char hex string
/// (plain bytes in order — this is a fingerprint, not a consensus hash, so
/// no display-order reversal applies).
#[must_use]
pub fn cert_fingerprint(der: &[u8]) -> String {
    let digest = sha256(der);
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// A `ServerCertVerifier` that accepts **any** server certificate chain:
/// `verify_server_cert` returns an assertion without consulting the chain
/// or the hostname, while the TLS handshake *signature* checks are still
/// delegated to a `WebPkiServerVerifier` (so a hand-shake impersonation
/// still fails cryptographic signature checks — what is deliberately NOT
/// checked is whether the certificate is publicly trusted).
///
/// PLAN §5.11: the certificate is not trusted for integrity — every fact
/// is proven (A1-2) — so no public CA is consulted. The key itself is
/// pinned per server after the handshake (P6-V31, [`crate::TlsPins`]): the
/// signature checks above prove the server holds the leaf's private key,
/// so a matching SPKI means the same key as at first use.
#[derive(Debug)]
pub struct UntrustedServerCert {
    /// Signature-check delegate. Its root anchor is a syntactic dummy
    /// (see [`DUMMY_ANCHOR_B64`]): the delegate's chain verification is
    /// never consulted because `verify_server_cert` asserts
    /// unconditionally; only its signature verification is used.
    sig: Arc<WebPkiServerVerifier>,
}

/// A self-signed EC (P-256) certificate generated for this purpose:
/// `openssl req -x509 -newkey ec ... -subj "/CN=rl-electrum dummy trust
/// anchor"`. It exists only to satisfy `WebPkiServerVerifier::builder`'s
/// non-empty-roots requirement; its contents are never used for a
/// trust decision.
const DUMMY_ANCHOR_B64: &str = "MIIBpjCCAU2gAwIBAgIULokB9NVY8F/YVG9DYzhG0yOWpjUwCgYIKoZIzj0EAwIwKTEn\
MCUGA1UEAwwecmwtZWxlY3RydW0gZHVtbXkgdHJ1c3QgYW5jaG9yMB4XDTI2MTEwMzE0NTIw\
NVoXDTM2MTAzMTE0NTIwNVowKTEnMCUGA1UEAwwecmwtZWxlY3RydW0gZHVtbXkgdHJ1c3Qg\
YW5jaG9yMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE8i4ulG1JpqGl81lb23z0Z52C0za+\
6YZu9UC4NsAj/AOct9OPG1dAgPMn8c0ggL5TC5E2SYQNas2VENVia7QqkKNTMFEwHQYDVR0O\
BBYEFNxIKQYtlcpzFq4/NaFfGZZWA5AiMB8GA1UdIwQYMBaAFNxIKQYtlcpzFq4/NaFfGZZW\
A5AiMA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDRwAwRAIgOhe/Z1SE3qKh4tGmaTIU\
qLfy4v9etq15qaom6IsItD0CICQkH+jVbQ+gm/Ue1fcfgCfMuO92vvIHgU3Zx8+iJP6f";

impl UntrustedServerCert {
    /// Build the verifier (parses the embedded dummy anchor; fails only if
    /// the constant itself is corrupted).
    pub fn new() -> Result<Self, ElectrumError> {
        let der = b64_decode(DUMMY_ANCHOR_B64).map_err(|e| {
            ElectrumError::Tls(Box::new(tokio_rustls::rustls::Error::General(format!(
                "embedded dummy anchor: {e}"
            ))))
        })?;
        let mut roots = tokio_rustls::rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from(der))
            .map_err(|e| ElectrumError::Tls(Box::new(e)))?;
        let sig = WebPkiServerVerifier::builder(Arc::new(roots))
            .build()
            .map_err(|e| {
                ElectrumError::Tls(Box::new(tokio_rustls::rustls::Error::General(format!(
                    "dummy anchor verifier: {e:?}"
                ))))
            })?;
        Ok(Self { sig })
    }
}

impl ServerCertVerifier for UntrustedServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, tokio_rustls::rustls::Error> {
        // Accept any certificate (PLAN §5.11 — see the type docs). The
        // leaf is fingerprinted by the transport after the handshake.
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        self.sig.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        self.sig.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.sig.supported_verify_schemes()
    }
}

/// Decode an unpadded or padded standard-alphabet base64 string (used only
/// for the embedded dummy anchor constant).
fn b64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for c in input.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            other => return Err(format!("invalid base64 byte {other}")),
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}
