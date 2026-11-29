//! P6-V31 (the owner, 11-22): TLS key pinning, trust on first use per server,
//! against a local TLS mock with two self-signed keys (fixtures in
//! `tests/fixtures/tls/`, made with openssl: keys A and B are P-256; cert
//! A1 and the "renewed" cert A2 share key A with a new serial and new
//! dates; cert B carries key B). The pin policy here is an in-memory copy of
//! the app's rule (rl-core's `electrum_pins` keeps the real one on disk).
//! Offline: the mock listens on 127.0.0.1 only.
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use rl_electrum::{
    CertRefused, ElectrumClient, ElectrumError, Endpoint, TlsPins, cert_fingerprint,
    spki_fingerprint,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

const CERT_A1: &[u8] = include_bytes!("../fixtures/tls/cert-a1.der");
const CERT_A2: &[u8] = include_bytes!("../fixtures/tls/cert-a2.der");
const CERT_B: &[u8] = include_bytes!("../fixtures/tls/cert-b.der");
const KEY_A: &[u8] = include_bytes!("../fixtures/tls/key-a.pk8.der");
const KEY_B: &[u8] = include_bytes!("../fixtures/tls/key-b.pk8.der");
/// x1.raptoreum.com:50002's leaf as served on 2026-11-24 (public data): the
/// SPKI walk on a real Let's Encrypt ECDSA certificate with extensions.
const CERT_X1: &[u8] = include_bytes!("../fixtures/tls/x1-raptoreum-com-2026-11-24.der");

/// `openssl x509 -inform der -pubkey -noout | openssl pkey -pubin -outform
/// der | sha256sum` over each fixture (2026-11-24): the parser must agree.
const SPKI_A: &str = "f2dd0d6ebc5d8a0d23227e0acef5cf49a3d1668c7e126d63234874dc916bc659";
const SPKI_B: &str = "9a66a77eb6d7338f5f81d8d140eb8b6c0fb6d4c5f044ec7766978b1f30a9184a";
const SPKI_X1: &str = "f6876f9d12796b97f99cf2a45f9a4b460d8b3811757886496d2217d1c5f3bae8";

#[derive(Clone, Copy, Debug)]
enum Cert {
    A1,
    A2,
    B,
}

fn server_config(c: Cert) -> Arc<ServerConfig> {
    let (cert, key) = match c {
        Cert::A1 => (CERT_A1, KEY_A),
        Cert::A2 => (CERT_A2, KEY_A),
        Cert::B => (CERT_B, KEY_B),
    };
    Arc::new(
        ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert.to_vec())],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.to_vec())),
            )
            .expect("server config"),
    )
}

/// A TLS ElectrumX stand-in on one 127.0.0.1 port (the pin key is
/// `host:port`, so a cert swap keeps the port). Each connection is served
/// the certificate current at accept time and answers every request with a
/// `server.version` reply.
struct TlsMock {
    addr: SocketAddr,
    cert: Arc<Mutex<Cert>>,
}

impl TlsMock {
    async fn start(c: Cert) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cert = Arc::new(Mutex::new(c));
        let current = cert.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let cfg = server_config(*current.lock().unwrap());
                tokio::spawn(async move {
                    let Ok(tls) = TlsAcceptor::from(cfg).accept(tcp).await else {
                        return;
                    };
                    let (r, mut w) = tokio::io::split(tls);
                    let mut lines = BufReader::new(r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Value = serde_json::from_str(&line).unwrap_or_default();
                        let reply = json!({"jsonrpc": "2.0", "id": req["id"], "result": ["ElectrumX test", "1.4"]});
                        if w.write_all(format!("{reply}\n").as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        Self { addr, cert }
    }

    /// Serve `c` from the next connection on.
    fn serve(&self, c: Cert) {
        *self.cert.lock().unwrap() = c;
    }

    fn endpoint(&self) -> Endpoint {
        Endpoint::tls("127.0.0.1", self.addr.port())
    }

    fn server(&self) -> String {
        format!("127.0.0.1:{}", self.addr.port())
    }
}

/// The app's trust-on-first-use rule, in memory: no pin → record it and go
/// on; the same key → go on; a different key → refuse; `trust` replaces.
#[derive(Default)]
struct MemPins {
    pins: Mutex<BTreeMap<String, String>>,
}

impl MemPins {
    fn pin(&self, server: &str) -> Option<String> {
        self.pins.lock().unwrap().get(server).cloned()
    }

    fn trust(&self, server: &str, spki: &str) {
        self.pins
            .lock()
            .unwrap()
            .insert(server.to_string(), spki.to_string());
    }
}

impl TlsPins for MemPins {
    fn check(&self, host: &str, port: u16, spki_sha256: &str) -> Result<(), CertRefused> {
        let server = format!("{host}:{port}");
        let mut pins = self.pins.lock().unwrap();
        match pins.get(&server) {
            None => {
                pins.insert(server, spki_sha256.to_string());
                Ok(())
            }
            Some(p) if p == spki_sha256 => Ok(()),
            Some(p) => Err(CertRefused::Changed {
                server,
                pinned: p.clone(),
                seen: spki_sha256.to_string(),
            }),
        }
    }
}

/// Refuses every key (a plain-TCP connect must never ask it).
struct RefuseAll;

impl TlsPins for RefuseAll {
    fn check(&self, host: &str, port: u16, spki_sha256: &str) -> Result<(), CertRefused> {
        Err(CertRefused::Changed {
            server: format!("{host}:{port}"),
            pinned: "0".repeat(64),
            seen: spki_sha256.to_string(),
        })
    }
}

/// Connect pinned and finish one request (the connection is usable).
async fn connect_and_ask(mock: &TlsMock, pins: &MemPins) -> Result<String, ElectrumError> {
    let mut c = ElectrumClient::connect_pinned(&mock.endpoint(), pins).await?;
    c.server_version().await
}

#[test]
fn spki_fingerprint_agrees_with_openssl_and_ignores_renewal() {
    assert_eq!(spki_fingerprint(CERT_A1).as_deref(), Some(SPKI_A));
    assert_eq!(spki_fingerprint(CERT_A2).as_deref(), Some(SPKI_A));
    assert_eq!(spki_fingerprint(CERT_B).as_deref(), Some(SPKI_B));
    assert_eq!(spki_fingerprint(CERT_X1).as_deref(), Some(SPKI_X1));
    // The renewal differs as a whole certificate (that's why the pin is
    // over the key, not the certificate).
    assert_ne!(cert_fingerprint(CERT_A1), cert_fingerprint(CERT_A2));
}

#[tokio::test]
async fn first_use_records_the_pin() {
    let mock = TlsMock::start(Cert::A1).await;
    let pins = MemPins::default();
    assert_eq!(pins.pin(&mock.server()), None);
    let banner = connect_and_ask(&mock, &pins)
        .await
        .expect("first use connects");
    assert_eq!(banner, "ElectrumX test");
    assert_eq!(
        pins.pin(&mock.server()).as_deref(),
        Some(SPKI_A),
        "key A recorded"
    );
}

#[tokio::test]
async fn the_same_key_connects_again() {
    let mock = TlsMock::start(Cert::A1).await;
    let pins = MemPins::default();
    connect_and_ask(&mock, &pins).await.expect("first use");
    connect_and_ask(&mock, &pins)
        .await
        .expect("same key connects");
    assert_eq!(pins.pin(&mock.server()).as_deref(), Some(SPKI_A));
}

#[tokio::test]
async fn a_new_key_is_refused_with_the_typed_reason() {
    let mock = TlsMock::start(Cert::A1).await;
    let pins = MemPins::default();
    connect_and_ask(&mock, &pins).await.expect("first use");
    mock.serve(Cert::B);
    let err = ElectrumClient::connect_pinned(&mock.endpoint(), &pins)
        .await
        .expect_err("a changed key must be refused");
    let refused = CertRefused::from_error(&err).expect("ElectrumError::Tls carrying CertRefused");
    assert_eq!(
        refused,
        &CertRefused::Changed {
            server: mock.server(),
            pinned: SPKI_A.to_string(),
            seen: SPKI_B.to_string(),
        }
    );
    assert_eq!(refused.server(), mock.server());
    assert!(matches!(err, ElectrumError::Tls(_)), "{err:?}");
    assert_eq!(
        pins.pin(&mock.server()).as_deref(),
        Some(SPKI_A),
        "the pin is kept"
    );
}

#[tokio::test]
async fn a_renewed_certificate_with_the_same_key_connects() {
    let mock = TlsMock::start(Cert::A1).await;
    let pins = MemPins::default();
    connect_and_ask(&mock, &pins).await.expect("first use");
    mock.serve(Cert::A2);
    connect_and_ask(&mock, &pins)
        .await
        .expect("a renewal that keeps the key still matches");
    assert_eq!(pins.pin(&mock.server()).as_deref(), Some(SPKI_A));
}

#[tokio::test]
async fn after_trust_the_new_key_connects() {
    let mock = TlsMock::start(Cert::A1).await;
    let pins = MemPins::default();
    connect_and_ask(&mock, &pins).await.expect("first use");
    mock.serve(Cert::B);
    assert!(
        connect_and_ask(&mock, &pins).await.is_err(),
        "refused before trust"
    );
    pins.trust(&mock.server(), SPKI_B);
    connect_and_ask(&mock, &pins)
        .await
        .expect("trusted key connects");
    // ...and the old key is now the stranger.
    mock.serve(Cert::A1);
    let err = connect_and_ask(&mock, &pins)
        .await
        .expect_err("old key refused");
    assert!(CertRefused::from_error(&err).is_some(), "{err:?}");
}

#[tokio::test]
async fn unpinned_connect_still_accepts_any_key() {
    // Probes and tests keep `connect` (no policy): any key goes.
    let mock = TlsMock::start(Cert::B).await;
    let mut c = ElectrumClient::connect(&mock.endpoint())
        .await
        .expect("connect");
    assert_eq!(c.server_version().await.expect("version"), "ElectrumX test");
}

#[tokio::test]
async fn plain_tcp_never_asks_the_pin_policy() {
    // 50001-family plain TCP carries no certificate: unchanged by P6-V31.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = listener.accept().await;
    });
    ElectrumClient::connect_pinned(&Endpoint::tcp("127.0.0.1", port), &RefuseAll)
        .await
        .expect("plain TCP connects with any policy");
}
