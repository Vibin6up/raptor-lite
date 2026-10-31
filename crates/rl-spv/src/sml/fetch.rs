//! SML fetcher (P3-A1-2) — PLAN §5.2 step 4: fetch an `mnlistdiff` from a
//! peer over the P2P transport, in the style of [`crate::sync::fetch`].
//!
//! The request is Core's `getmnlistd(base, block)` message
//! ([`Command::GETMNLISTD`] — note Core's 12-char spelling, ERRATA); the
//! reply is the `mnlistdiff` message ([`Command::MNLISTDIFF`]). A peer that
//! answers `reject` fails the attempt and the sync loop moves to the next
//! peer; a peer that never answers within the read timeout is dropped the
//! same way.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rl_p2p::cmd::{Command, names};
use rl_p2p::framing::Frame;
use rl_p2p::mn::{GetMnListD, MnListDiff};
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::{Handshake, HandshakeConfig};
use rl_p2p::peer::transport::{Endpoint, Proxy, Transport, connect};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::Hash256;

use super::SmlError;

/// Fetch one `mnlistdiff` from a peer (PLAN §5.2 step 4).
///
/// Implemented by the TCP transport ([`TcpMnListFetcher`]) and by in-memory
/// fakes in tests. Implementations must not block forever: the sync loop
/// relies on the timeout to switch peers.
pub trait MnListFetcher: Send + Sync {
    /// Request the diff from `base` up to `block` from `endpoint`, waiting at
    /// most the fetcher's read timeout for the `mnlistdiff` reply.
    fn fetch_diff<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        base: Hash256,
        block: Hash256,
    ) -> Pin<Box<dyn Future<Output = Result<MnListDiff, SmlError>> + Send + 'a>>
    where
        Self: 'a;

    /// Total wire bytes seen so far (0 for test stubs).
    fn bytes_fetched(&self) -> u64 {
        0
    }
}

/// TCP implementation of [`MnListFetcher`]: one fresh connection +
/// handshake per fetch call (keeps peer rotation simple: a peer that dies
/// mid-fetch costs one reconnect, not a wedged session).
pub struct TcpMnListFetcher {
    magic: [u8; 4],
    /// Optional SOCKS5 proxy (`None` = direct).
    socks5: Option<std::net::SocketAddr>,
    connect_timeout: Duration,
    read_timeout: Duration,
    bytes: AtomicU64,
}

impl fmt::Debug for TcpMnListFetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpMnListFetcher")
            .field("magic", &format!("{:02x?}", self.magic))
            .field("socks5", &self.socks5)
            .finish()
    }
}

impl TcpMnListFetcher {
    /// Direct-connection fetcher for `magic` (10 s connect / 30 s read
    /// timeouts — the same defaults as [`crate::sync::fetch::TcpSegmentFetcher`]).
    pub fn new(magic: [u8; 4]) -> Self {
        Self {
            magic,
            socks5: None,
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(30),
            bytes: AtomicU64::new(0),
        }
    }

    /// Route connections through a SOCKS5 proxy.
    pub fn with_proxy(mut self, proxy: std::net::SocketAddr) -> Self {
        self.socks5 = Some(proxy);
        self
    }

    /// Set the read timeout (per frame read).
    pub fn with_read_timeout(mut self, t: Duration) -> Self {
        self.read_timeout = t;
        self
    }

    /// Total wire bytes seen so far (sent frames + received frames).
    pub fn wire_bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    fn note(&self, n: usize) {
        self.bytes.fetch_add(n as u64, Ordering::Relaxed);
    }

    fn ep_str(ep: &Endpoint) -> String {
        format!("{}:{}", ep.host, ep.port)
    }

    /// Connect + handshake one peer.
    async fn open(&self, ep: &Endpoint) -> Result<Transport, SmlError> {
        let proxy = self.socks5.map(Proxy::Socks5).unwrap_or(Proxy::None);
        let t = connect(ep, proxy, self.connect_timeout)
            .await
            .map_err(|e| SmlError::Connect {
                endpoint: Self::ep_str(ep),
                reason: e.to_string(),
            })?;
        let mut hs = Handshake::new(t, HandshakeConfig::new(self.magic));
        hs.start(self.connect_timeout)
            .await
            .map_err(|e| SmlError::Handshake {
                endpoint: Self::ep_str(ep),
                reason: e.to_string(),
            })?;
        Ok(hs.into_inner())
    }
}

impl MnListFetcher for TcpMnListFetcher {
    fn bytes_fetched(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    fn fetch_diff<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        base: Hash256,
        block: Hash256,
    ) -> Pin<Box<dyn Future<Output = Result<MnListDiff, SmlError>> + Send + 'a>>
    where
        Self: 'a,
    {
        Box::pin(async move {
            let mut t = self.open(endpoint).await?;
            let req = GetMnListD {
                base_block_hash: base,
                block_hash: block,
            };
            let mut enc = Encoder::new();
            req.encode(&mut enc).map_err(|e| SmlError::Wire {
                endpoint: Self::ep_str(endpoint),
                reason: format!("encode getmnlistd: {e}"),
            })?;
            let payload = enc.finish();
            let cmd = Command::new(names::GETMNLISTD).map_err(|e| SmlError::Wire {
                endpoint: Self::ep_str(endpoint),
                reason: format!("command: {e}"),
            })?;
            let frame =
                Frame::new(self.magic, cmd, payload.clone()).map_err(|e| SmlError::Wire {
                    endpoint: Self::ep_str(endpoint),
                    reason: format!("frame: {e}"),
                })?;
            self.note(4 + names::GETMNLISTD.len() + payload.len());
            tokio::time::timeout(self.read_timeout, t.write_frame(&frame))
                .await
                .map_err(|_| SmlError::Wire {
                    endpoint: Self::ep_str(endpoint),
                    reason: "write timeout".to_string(),
                })?
                .map_err(|e| SmlError::Wire {
                    endpoint: Self::ep_str(endpoint),
                    reason: format!("write: {e}"),
                })?;

            let mnlistdiff_cmd = Command::new(names::MNLISTDIFF).map_err(|e| SmlError::Wire {
                endpoint: Self::ep_str(endpoint),
                reason: format!("command: {e}"),
            })?;
            let reject_cmd = Command::new(names::REJECT).map_err(|e| SmlError::Wire {
                endpoint: Self::ep_str(endpoint),
                reason: format!("command: {e}"),
            })?;
            // Read frames until the mnlistdiff reply. Core answers an
            // unknown-block request with nothing; a well-behaved peer
            // answers exactly one mnlistdiff, but extra pushes (addr, ping)
            // are skipped, not fatal.
            loop {
                let raw = tokio::time::timeout(self.read_timeout, t.read_frame())
                    .await
                    .map_err(|_| SmlError::Wire {
                        endpoint: Self::ep_str(endpoint),
                        reason: "read timeout waiting for mnlistdiff".to_string(),
                    })?
                    .map_err(|e| SmlError::Wire {
                        endpoint: Self::ep_str(endpoint),
                        reason: format!("read: {e}"),
                    })?;
                self.note(raw.len());
                let f = Frame::decode(&raw).map_err(|e| SmlError::Wire {
                    endpoint: Self::ep_str(endpoint),
                    reason: format!("frame decode: {e}"),
                })?;
                if f.command == mnlistdiff_cmd {
                    let p = Payload::decode(&f.command, &f.payload).map_err(|e| {
                        SmlError::BadReply {
                            endpoint: Self::ep_str(endpoint),
                            reason: format!("mnlistdiff payload: {e}"),
                        }
                    })?;
                    return match p {
                        Payload::MnListDiff(m) => Ok(m),
                        _ => Err(SmlError::BadReply {
                            endpoint: Self::ep_str(endpoint),
                            reason: "non-mnlistdiff payload".to_string(),
                        }),
                    };
                }
                if f.command == reject_cmd {
                    return Err(SmlError::BadReply {
                        endpoint: Self::ep_str(endpoint),
                        reason: "peer sent reject".to_string(),
                    });
                }
                // Ping / version / whatever: keep reading for the reply.
            }
        })
    }
}
