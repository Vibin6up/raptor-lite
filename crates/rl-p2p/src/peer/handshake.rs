//! Peer handshake state machine (spec 10 §3.10, PLAN §3.14/§5.3):
//! `version`/`verack` exchange plus ping/pong liveness.
//!
//! The client sends its `version` first (Core `PushNodeVersion` order), then
//! waits for the peer's `version`, validates it, and acknowledges with
//! `verack`. After that the connection is established and the stream is
//! usable for both further frames and ping/pong.
//!
//! Validation mirrors Core's `ProcessMessage` receive path for `version`:
//!
//! 1. frame magic must equal the network's magic (from frozen
//!    [`rl_primitives::network::Params`]) — wrong magic ⇒ [`HandshakeError::BadMagic`];
//! 2. the first message must be `version` — anything else ⇒ [`HandshakeError::BadFirstMessage`];
//! 3. the payload must decode as a full version payload in Core's receive
//!    form (see the wire-layout note below) — a truncated or over-long body
//!    ⇒ [`HandshakeError::MalformedVersion`];
//! 4. the peer's protocol version must be ≥ [`MIN_PROTOCOL_VERSION`] (Core
//!    `MIN_PEER_PROTO_VERSION`, `version.h`) — below ⇒ [`HandshakeError::VersionTooLow`].
//!
//! We send **all eleven** `CNetMsgVersion` fields, exactly the form Core
//! sends: Core's `PushNodeVersion` always includes the smartnode tail, and
//! its receive path only skips a tail that is *absent* — a partially
//! present one (e.g. stopping after `relay`) makes Core read the 32-byte
//! `mnAuthChallenge` past the end of the payload and drop the peer with
//! `CDataStream::read(): end of data`. raptor-lite never becomes a
//! smartnode, so `smartnodeConnection` is sent `false` and
//! `mnAuthChallenge` carries a `Hash256`-derived digest (Core uses 32
//! random bytes; the value is only consumed by smartnode auth, which we
//! never perform — spec 10: services 0, relay false until a filter loads).
//!
//! **Wire layout note (ERRATA, 2026-10-29):** Core serializes `version` on
//! a stream at `INIT_PROTO_VERSION` (209, `version.h`), which is below
//! `CADDR_TIME_VERSION` (31402), so each `CAddress` inside a `version`
//! payload is **26 bytes** — `nServices` (8) + `CService` (18), *no leading
//! `nTime`* — while post-handshake messages (e.g. `addr`) run on the
//! negotiated 70220 stream and carry the 30-byte form. This module
//! therefore has its own version-form codec ([`build_version`](Handshake::build_version),
//! [`decode_version`]); [`crate::session::Address`]`s 30-byte codec stays
//! the right shape for those other messages.
//!
//! `addrFrom` carries the peer's address when the transport knows it
//! (direct TCP: [`Transport::peer_endpoint`](crate::peer::transport::Transport::peer_endpoint));
//! behind a SOCKS5 proxy the only numeric address visible locally is the
//! proxy's, so it stays zero there — resolving the hostname locally would
//! leak DNS (PLAN §5.3).

use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use rl_primitives::Hash256;
use rl_primitives::encoding::{DecodeError, EncodeError};

use crate::cmd::{Command, names};
use crate::framing::{Frame, FrameError};
use crate::payload::Payload;
use crate::peer::transport::{TransportError, read_frame_from};
use crate::session::Address;

/// Protocol version raptor-lite speaks and sends (Core `PROTOCOL_VERSION`,
/// `version.h:14`; develop@458a069).
pub const PROTOCOL_VERSION: i32 = 70220;
/// Minimum peer protocol version accepted (Core `MIN_PEER_PROTO_VERSION`,
/// `version.h:22`; develop@458a069). Peers below it are rejected, matching
/// Core's `using obsolete version … disconnecting` rule.
pub const MIN_PROTOCOL_VERSION: i32 = 70219;

/// Errors from the handshake and post-handshake frame I/O.
#[derive(Debug, Error)]
pub enum HandshakeError {
    /// A socket-level failure (EOF, reset, write error, …).
    #[error("I/O error: {0}")]
    Io(#[source] std::io::Error),
    /// Framing-level failure while reading a frame (oversized declared
    /// payload, …).
    #[error("frame error: {0}")]
    Transport(#[source] TransportError),
    /// The peer's `version` (or pong) did not arrive within the deadline.
    #[error("handshake timed out after {0:?}")]
    Timeout(Duration),
    /// The frame magic did not match the network's magic.
    #[error("wrong magic: got {got:?}, expected {expected:?}")]
    BadMagic {
        /// Magic we expect (the frozen network's).
        expected: [u8; 4],
        /// Magic the peer sent.
        got: [u8; 4],
    },
    /// The peer's first message was not `version`.
    #[error("peer's first message is `{got}`, expected `version`")]
    BadFirstMessage {
        /// The command the peer actually sent first.
        got: String,
    },
    /// The peer's `version` payload is truncated or malformed.
    #[error("malformed version payload: {0}")]
    MalformedVersion(#[source] DecodeError),
    /// The peer's protocol version is below [`MIN_PROTOCOL_VERSION`].
    #[error("peer protocol version {got} is below the minimum {min}")]
    VersionTooLow {
        /// Version the peer reported.
        got: i32,
        /// Minimum version accepted.
        min: i32,
    },
    /// Encoding one of our own frames failed (in-tree encoding never fails
    /// today; kept so a future fallible sink does not change the API).
    #[error("encode error: {0}")]
    Encode(#[source] EncodeError),
    /// A framing-level error building one of our own frames.
    #[error("frame error: {0}")]
    Frame(#[source] FrameError),
    /// `start` was called twice on the same connection.
    #[error("handshake already completed")]
    AlreadyHandshaken,
    /// The connection was established, but a `pong` arrived with a nonce
    /// different from the one we pinged with.
    #[error("pong nonce {got} does not match ping nonce {expected}")]
    PongNonceMismatch {
        /// Nonce in the peer's pong.
        got: u64,
        /// Nonce we sent in the ping.
        expected: u64,
    },
    /// A non-pong message arrived while waiting for a pong.
    #[error("unexpected message `{command}` while waiting for pong")]
    UnexpectedMessage {
        /// The command that arrived instead of `pong`.
        command: String,
    },
    /// The task driving this handshake was cancelled (dropped, aborted)
    /// before it finished.
    #[error("handshake task was cancelled before it finished")]
    Cancelled,
}

impl From<TransportError> for HandshakeError {
    fn from(e: TransportError) -> Self {
        HandshakeError::Transport(e)
    }
}

/// What the handshake learned from the peer's `version`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerInfo {
    /// Peer's protocol version.
    pub version: i32,
    /// Service bits the peer offers.
    pub services: u64,
    /// Peer's sub-version string (e.g. `Satoshi:24.x/…`).
    pub sub_version: Option<String>,
    /// Peer's starting height.
    pub starting_height: Option<i32>,
    /// Peer's relay flag (`false` until the peer's filter loads).
    pub relay: Option<bool>,
    /// Peer's loopback-detection nonce.
    pub nonce: Option<u64>,
    /// Address the peer reports as its own (self-reported; untrusted).
    pub addr_me: Address,
}

/// Everything the handshake needs to build our `version` and to judge the
/// peer's.
#[derive(Clone, Debug)]
pub struct HandshakeConfig {
    /// Network magic from the frozen [`rl_primitives::network::Params`]
    /// (`Params::magic`, on-the-wire order). Frames with any other magic are
    /// rejected.
    pub magic: [u8; 4],
    /// Protocol version we advertise (sent in our `version`).
    pub protocol_version: i32,
    /// Minimum peer protocol version accepted (peers below are rejected).
    pub min_peer_version: i32,
    /// Service bits we offer (spec 10: 0).
    pub services: u64,
    /// Sub-version string, e.g. `raptor-lite/<version>`.
    pub user_agent: String,
    /// Our best block height (0 for a fresh probe).
    pub starting_height: i32,
    /// Our own address in the `addrMe` slot; `None` ⇒ all-zero address.
    pub addr_me: Option<Address>,
    /// The peer's numeric endpoint, when the transport knows it (direct
    /// TCP). `None` (proxy mode) ⇒ `addrFrom` stays zero — no local DNS.
    pub peer_endpoint: Option<SocketAddr>,
    /// Relay flag in our `version` (spec 10: `false` until a filter loads).
    pub relay: bool,
}

impl HandshakeConfig {
    /// Defaults for `magic`; everything else at spec-10 values (services 0,
    /// relay false, protocol [`PROTOCOL_VERSION`], min
    /// [`MIN_PROTOCOL_VERSION`]).
    pub fn new(magic: [u8; 4]) -> Self {
        Self {
            magic,
            protocol_version: PROTOCOL_VERSION,
            min_peer_version: MIN_PROTOCOL_VERSION,
            services: 0,
            user_agent: format!("raptor-lite/{}", env!("CARGO_PKG_VERSION")),
            starting_height: 0,
            addr_me: None,
            peer_endpoint: None,
            relay: false,
        }
    }

    /// Convenience: derive the network magic from the frozen params.
    pub fn from_params(params: &rl_primitives::network::Params) -> Self {
        Self::new(params.magic)
    }
}

/// Fresh 64-bit nonce for loopback detection.
///
/// Derived from the clock at nanosecond resolution — unique per call site
/// in practice (two connections from one process cannot start within the
/// same nanosecond tick). Not a CSPRNG; raptor-lite never needs to *hide*
/// the nonce, only to distinguish itself. A wallet that later holds a CSPRNG
/// can supply its own nonce through the [`Version`] it builds.
pub fn new_nonce() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// Unix seconds now (Core uses `time(nullptr)` in the `version` field).
fn unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Map an IP literal into the 16 bytes a `CService::ip` slot holds (IPv4
/// mapped to the `::ffff:0:0/96` block, like `in6_addr` does).
fn ip_to_service_bytes(ip: std::net::IpAddr) -> [u8; 16] {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let mut b = [0u8; 16];
            b[10] = 0xff;
            b[11] = 0xff;
            b[12..].copy_from_slice(&v4.octets());
            b
        }
        std::net::IpAddr::V6(v6) => v6.octets(),
    }
}

fn addr_from_service(peer_endpoint: Option<SocketAddr>) -> Address {
    match peer_endpoint.map(|a| a.ip()) {
        Some(ip) => Address {
            timestamp: unix_secs() as u32,
            services: 0,
            service: crate::session::CService {
                ip: ip_to_service_bytes(ip),
                port: 0,
            },
        },
        None => Address::default(),
    }
}

/// Serialize an address in the **26-byte `version`-context form**:
/// `nServices` (LE u64) + `CService` (16-byte IP + big-endian port). The
/// leading `nTime` of the 30-byte `addr`-context form is absent here — the
/// version stream runs at `INIT_PROTO_VERSION` (209), below
/// `CADDR_TIME_VERSION` (31402); see the module docs.
fn write_caddress26(out: &mut Vec<u8>, a: &Address) {
    out.extend_from_slice(&a.services.to_le_bytes());
    out.extend_from_slice(&a.service.ip);
    out.extend_from_slice(&a.service.port.to_be_bytes());
}

/// Parse a 26-byte `version`-context address at `buf[off..]`. The slot's
/// `nTime` does not exist on this wire form, so `timestamp` is 0.
fn read_caddress26(buf: &[u8], off: usize) -> Result<Address, DecodeError> {
    if buf.len() - off < 26 {
        return Err(DecodeError::Truncated {
            needed: 26,
            available: buf.len() - off,
        });
    }
    let mut svc = [0u8; 8];
    svc.copy_from_slice(&buf[off..off + 8]);
    let mut ip = [0u8; 16];
    ip.copy_from_slice(&buf[off + 8..off + 24]);
    let port = u16::from_be_bytes([buf[off + 24], buf[off + 25]]);
    Ok(Address {
        timestamp: 0,
        services: u64::from_le_bytes(svc),
        service: crate::session::CService { ip, port },
    })
}

/// Append a compact-size-prefixed string (Bitcoin `LIMITED_STRING` form:
/// 1-byte length below 0xFD, then `0xFD`+u16 or `0xFE`+u32). Total — all
/// three branches, so a long `subVersion` can never fail encoding.
fn write_varstr(out: &mut Vec<u8>, bytes: &[u8]) {
    if bytes.len() < 0xfd {
        out.push(bytes.len() as u8);
    } else if (bytes.len() as u32) < 0x10000 {
        out.push(0xfd);
        out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
    } else {
        out.push(0xfe);
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    }
    out.extend_from_slice(bytes);
}

/// Read `n` bytes at `*off`, advancing the offset. `Truncated` when fewer
/// than `n` remain. Shared by [`read_compact_len`] and [`decode_version`].
fn take<'a>(buf: &'a [u8], off: &mut usize, n: usize) -> Result<&'a [u8], DecodeError> {
    if buf.len() - *off < n {
        return Err(DecodeError::Truncated {
            needed: n,
            available: buf.len() - *off,
        });
    }
    let s = &buf[*off..*off + n];
    *off += n;
    Ok(s)
}

/// Read a compact-size length (see [`write_varstr`]).
fn read_compact_len(buf: &[u8], off: &mut usize) -> Result<usize, DecodeError> {
    let first = take(buf, off, 1)?[0];
    if first < 0xfd {
        Ok(first as usize)
    } else if first == 0xfd {
        let mut b = [0u8; 2];
        b.copy_from_slice(take(buf, off, 2)?);
        Ok(u16::from_le_bytes(b) as usize)
    } else {
        let mut b = [0u8; 4];
        b.copy_from_slice(take(buf, off, 4)?);
        Ok(u32::from_le_bytes(b) as usize)
    }
}

/// Assemble the full eleven-field `version` payload in Core's wire order
/// (26-byte addresses): `version`, `services`, `time`, `addrMe`,
/// `addrFrom`, `nonce`, `subVersion` (varstr), `startingHeight`, `relay`,
/// `mnAuthChallenge`, `smartnodeConnection`. The eleven parameters are the
/// eleven wire fields in order — a 1:1 mirror of `CNetMsgVersion`, so a
/// struct wrapper would hide the layout the codec exists to make explicit.
#[allow(clippy::too_many_arguments)]
fn version_payload(
    version: i32,
    services: u64,
    timestamp: i64,
    addr_me: &Address,
    addr_from: &Address,
    nonce: u64,
    sub_version: &str,
    starting_height: i32,
    relay: bool,
    mn_auth_challenge: &[u8; 32],
    smartnode_connection: bool,
) -> Vec<u8> {
    let mut p = Vec::with_capacity(46 + 34 + 1 + sub_version.len() + 4 + 1 + 32 + 1);
    p.extend_from_slice(&version.to_le_bytes());
    p.extend_from_slice(&services.to_le_bytes());
    p.extend_from_slice(&timestamp.to_le_bytes());
    write_caddress26(&mut p, addr_me);
    write_caddress26(&mut p, addr_from);
    p.extend_from_slice(&nonce.to_le_bytes());
    write_varstr(&mut p, sub_version.as_bytes());
    p.extend_from_slice(&starting_height.to_le_bytes());
    p.push(relay as u8);
    p.extend_from_slice(mn_auth_challenge);
    p.push(smartnode_connection as u8);
    p
}

/// Decode a peer's `version` payload exactly as Core's `ProcessMessage`
/// receive path does: the mandatory head (`i32 version`, `u64 services`,
/// `i64 time`, 26-byte `addrMe`) plus each optional segment read **only
/// while bytes remain** (`addrFrom`+`nonce` pair, `subVersion`,
/// `startingHeight`, `relay`, 32-byte `mnAuthChallenge`,
/// `smartnodeConnection`). A segment cut short mid-field is `Truncated`
/// (Core would throw `end of data`); bytes left over after a complete
/// chain are `Invalid` (no such field exists to consume them).
fn decode_version(payload: &[u8]) -> Result<PeerInfo, DecodeError> {
    let mut off = 0usize;
    let mut v = [0u8; 4];
    v.copy_from_slice(take(payload, &mut off, 4)?);
    let version = i32::from_le_bytes(v);
    let mut b = [0u8; 8];
    b.copy_from_slice(take(payload, &mut off, 8)?);
    let services = u64::from_le_bytes(b);
    b.copy_from_slice(take(payload, &mut off, 8)?);
    let _timestamp = i64::from_le_bytes(b); // present on the wire, unused by raptor-lite
    let addr_me = read_caddress26(payload, off)?;
    off += 26;

    let mut nonce = None;
    let mut sub_version = None;
    let mut starting_height = None;
    let mut relay = None;
    if off < payload.len() {
        let _addr_from = read_caddress26(payload, off)?; // loopback hint only; kept strict
        off += 26;
        let mut n = [0u8; 8];
        n.copy_from_slice(take(payload, &mut off, 8)?);
        nonce = Some(u64::from_le_bytes(n));
    }
    if off < payload.len() {
        let len = read_compact_len(payload, &mut off)?;
        let s = take(payload, &mut off, len)?;
        let text = String::from_utf8(s.to_vec())
            .map_err(|e| DecodeError::Utf8(String::from_utf8_lossy(e.as_bytes()).into()))?;
        sub_version = Some(text);
    }
    if off < payload.len() {
        let mut h = [0u8; 4];
        h.copy_from_slice(take(payload, &mut off, 4)?);
        starting_height = Some(i32::from_le_bytes(h));
    }
    if off < payload.len() {
        relay = Some(take(payload, &mut off, 1)?[0] != 0);
    }
    if off < payload.len() {
        let _mn_auth_challenge = take(payload, &mut off, 32)?;
    }
    if off < payload.len() {
        let _smartnode_connection = take(payload, &mut off, 1)?[0] != 0;
    }
    if off != payload.len() {
        return Err(DecodeError::Invalid(format!(
            "{} trailing byte(s) after the version field chain",
            payload.len() - off
        )));
    }
    Ok(PeerInfo {
        version,
        services,
        sub_version,
        starting_height,
        nonce,
        relay,
        addr_me,
    })
}

/// The 32-byte `mnAuthChallenge` slot. Core fills it with random bytes for
/// smartnode authentication; raptor-lite is never a smartnode, so a
/// `Hash256(nonce ‖ timestamp ‖ user agent)` digest stands in — unique per
/// connection, no entropy source required.
fn mn_auth_challenge(nonce: u64, timestamp: i64, user_agent: &str) -> [u8; 32] {
    let mut input = Vec::with_capacity(16 + user_agent.len());
    input.extend_from_slice(&nonce.to_le_bytes());
    input.extend_from_slice(&timestamp.to_le_bytes());
    input.extend_from_slice(user_agent.as_bytes());
    *Hash256::of(input.as_slice()).as_bytes()
}

/// A connection in the middle of (or done with) the `version`/`verack`
/// exchange.
///
/// Generic over the byte stream so production uses [`crate::peer::transport::Transport`]
/// and tests use an in-memory pipe (`tokio::io::duplex`).
pub struct Handshake<W> {
    stream: W,
    cfg: HandshakeConfig,
    peer: Option<PeerInfo>,
}

impl<W> Handshake<W>
where
    W: AsyncRead + AsyncWrite + Unpin,
{
    /// Wrap an already-connected stream. Call [`Self::start`] to run the
    /// exchange.
    pub fn new(stream: W, cfg: HandshakeConfig) -> Self {
        Self {
            stream,
            cfg,
            peer: None,
        }
    }

    /// The handshake configuration.
    pub fn config(&self) -> &HandshakeConfig {
        &self.cfg
    }

    /// The peer's `version` info, once [`Self::start`] has succeeded.
    pub fn peer(&self) -> Option<&PeerInfo> {
        self.peer.as_ref()
    }

    /// Build the `version` frame we send: all eleven `CNetMsgVersion`
    /// fields in Core's wire order, addresses in the 26-byte `version`
    /// form (see the module docs for the stream-version rule).
    fn build_version(&self) -> Result<Frame, HandshakeError> {
        let nonce = new_nonce();
        let ts = unix_secs();
        let payload = version_payload(
            self.cfg.protocol_version,
            self.cfg.services,
            ts,
            &self.cfg.addr_me.unwrap_or_default(),
            &addr_from_service(self.cfg.peer_endpoint),
            nonce,
            &self.cfg.user_agent,
            self.cfg.starting_height,
            self.cfg.relay,
            &mn_auth_challenge(nonce, ts, &self.cfg.user_agent),
            false, // smartnode_connection: raptor-lite is never a smartnode
        );
        let command = Command::new(names::VERSION).map_err(HandshakeError::Frame)?;
        let frame = Frame::new(self.cfg.magic, command, payload).map_err(HandshakeError::Frame)?;
        Ok(frame)
    }

    /// Run the handshake: send our `version`, wait for (and validate) the
    /// peer's `version` within `timeout`, then send `verack`.
    ///
    /// On success the connection is established; [`Self::peer`] returns the
    /// peer's info and ping/pong + raw frame I/O become available.
    pub async fn start(&mut self, timeout: Duration) -> Result<PeerInfo, HandshakeError> {
        if self.peer.is_some() {
            return Err(HandshakeError::AlreadyHandshaken);
        }
        let ours = self.build_version()?;
        self.write_frame(&ours).await?;

        // The whole exchange is one round trip: the deadline covers the
        // peer's version (its verack reply to us is fire-and-forget).
        let deadline = tokio::time::Instant::now() + timeout;
        let bytes = tokio::time::timeout_at(deadline, self.read_raw_frame())
            .await
            .map_err(|_| HandshakeError::Timeout(timeout))?
            .map_err(HandshakeError::Transport)?;

        let frame = Frame::decode(&bytes).map_err(HandshakeError::Frame)?;
        if frame.magic != self.cfg.magic {
            return Err(HandshakeError::BadMagic {
                expected: self.cfg.magic,
                got: frame.magic,
            });
        }
        if frame.command.as_str() != names::VERSION {
            return Err(HandshakeError::BadFirstMessage {
                got: frame.command.as_str().to_string(),
            });
        }
        let info = decode_version(&frame.payload).map_err(HandshakeError::MalformedVersion)?;
        if info.version < self.cfg.min_peer_version {
            return Err(HandshakeError::VersionTooLow {
                got: info.version,
                min: self.cfg.min_peer_version,
            });
        }
        let command = Command::new(names::VERACK).map_err(HandshakeError::Frame)?;
        let verack =
            Frame::new(self.cfg.magic, command, Vec::new()).map_err(HandshakeError::Frame)?;
        self.write_frame(&verack).await?;

        self.peer = Some(info.clone());
        Ok(info)
    }

    /// Send a `ping` with `nonce` (liveness probe / RTT measurement).
    pub async fn send_ping(&mut self, nonce: u64) -> Result<(), HandshakeError> {
        let payload = Payload::Ping(nonce)
            .to_vec()
            .map_err(HandshakeError::Encode)?;
        let command = Command::new(names::PING).map_err(HandshakeError::Frame)?;
        let frame = Frame::new(self.cfg.magic, command, payload).map_err(HandshakeError::Frame)?;
        self.write_frame(&frame).await
    }

    /// Read frames until a `pong` carrying `nonce` arrives (within
    /// `timeout`). Any other command arriving first is an error — liveness
    /// reads happen on an otherwise-quiet connection.
    pub async fn wait_pong(&mut self, nonce: u64, timeout: Duration) -> Result<(), HandshakeError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let bytes = tokio::time::timeout_at(deadline, self.read_raw_frame())
            .await
            .map_err(|_| HandshakeError::Timeout(timeout))?
            .map_err(HandshakeError::Transport)?;
        let frame = Frame::decode(&bytes).map_err(HandshakeError::Frame)?;
        if frame.magic != self.cfg.magic {
            return Err(HandshakeError::BadMagic {
                expected: self.cfg.magic,
                got: frame.magic,
            });
        }
        let payload = frame
            .decode_payload()
            .map_err(HandshakeError::MalformedVersion)?;
        match payload {
            Payload::Pong(got) => {
                if got == nonce {
                    Ok(())
                } else {
                    Err(HandshakeError::PongNonceMismatch {
                        got,
                        expected: nonce,
                    })
                }
            }
            _ => Err(HandshakeError::UnexpectedMessage {
                command: frame.command.as_str().to_string(),
            }),
        }
    }

    /// Read and fully validate one frame (magic + checksum via
    /// [`Frame::decode`]).
    pub async fn read_frame(&mut self) -> Result<Frame, HandshakeError> {
        let bytes = self
            .read_raw_frame()
            .await
            .map_err(HandshakeError::Transport)?;
        let frame = Frame::decode(&bytes).map_err(HandshakeError::Frame)?;
        if frame.magic != self.cfg.magic {
            return Err(HandshakeError::BadMagic {
                expected: self.cfg.magic,
                got: frame.magic,
            });
        }
        Ok(frame)
    }

    /// Serialize and write one frame to the peer.
    pub async fn write_frame(&mut self, frame: &Frame) -> Result<(), HandshakeError> {
        let bytes = frame.encode();
        self.stream
            .write_all(&bytes)
            .await
            .map_err(HandshakeError::Io)
    }

    /// Consume the handshake, returning the underlying stream (handshaken
    /// or not) for a caller that wants to drive the connection itself.
    pub fn into_inner(self) -> W {
        self.stream
    }

    async fn read_raw_frame(&mut self) -> Result<Vec<u8>, TransportError> {
        read_frame_from(&mut self.stream).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::CService;
    use rl_primitives::network::Params;

    fn fixed_addr(ip_tail: [u8; 2]) -> Address {
        Address {
            timestamp: 1_700_000_000,
            services: 1,
            service: CService {
                ip: [
                    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, ip_tail[0], ip_tail[1],
                ],
                port: 10226,
            },
        }
    }

    /// Build a peer `version` frame the way Core sends it: full 11-field
    /// chain, 26-byte address form, valid frame checksum.
    fn peer_version_bytes(magic: [u8; 4], version: i32, sub_version: &str) -> Vec<u8> {
        let payload = version_payload(
            version,
            1,
            1_700_000_000,
            &fixed_addr([0x01, 0x02]),
            &fixed_addr([0x0a, 0x0b]),
            0x1122_3344_5566_7788,
            sub_version,
            123,
            true,
            &[0xAB; 32],
            false,
        );
        let cmd = Command::new(names::VERSION).expect("cmd");
        Frame::new(magic, cmd, payload).expect("frame").encode()
    }

    /// A peer `version` frame whose payload is truncated mid-`addrFrom`
    /// (checksum stays valid over the short payload, so framing passes and
    /// the *codec* must reject it).
    ///
    /// Mandatory head is 46 bytes (i32 version + u64 services + i64
    /// timestamp + 26-byte addrMe); this payload is head + 3 stray bytes of
    /// the optional addrFrom+nonce segment.
    fn truncated_version_bytes(magic: [u8; 4]) -> Vec<u8> {
        let full = peer_version_bytes(magic, PROTOCOL_VERSION, "RaptoreumCore:test/");
        let payload_len = 46usize + 3;
        let payload = &full[24..24 + payload_len];
        let cmd = Command::new(names::VERSION).expect("cmd");
        Frame::new(magic, cmd, payload.to_vec())
            .expect("frame")
            .encode()
    }

    /// Scripted in-memory peer: reads our `version`, replies with `reply`,
    /// then optionally verifies our `verack`. Returns our version payload
    /// so tests can assert on what we sent.
    async fn scripted_peer(
        mut client: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        reply: Vec<u8>,
        expect_our_verack: bool,
    ) -> Vec<u8> {
        let our_version = read_frame_from(&mut client)
            .await
            .expect("read our version");
        let frame = Frame::decode(&our_version).expect("decode our version");
        assert_eq!(frame.command.as_str(), names::VERSION);
        let payload_bytes = frame.payload.clone();
        client.write_all(&reply).await.expect("write peer version");
        if expect_our_verack {
            let verack = read_frame_from(&mut client).await.expect("read verack");
            let f = Frame::decode(&verack).expect("decode verack");
            assert_eq!(f.command.as_str(), names::VERACK);
        }
        payload_bytes
    }

    #[tokio::test]
    async fn handshake_happy_path_regtest_magic() {
        let (client_end, peer_end) = tokio::io::duplex(65536);
        let magic = Params::REGTEST.magic;
        let reply = peer_version_bytes(magic, PROTOCOL_VERSION, "RaptoreumCore:24.04/");
        let peer_task = tokio::spawn(async move { scripted_peer(peer_end, reply, true).await });

        let mut hs = Handshake::new(client_end, HandshakeConfig::from_params(&Params::REGTEST));
        let info = hs.start(Duration::from_secs(5)).await.expect("handshake");

        assert_eq!(info.version, PROTOCOL_VERSION);
        assert_eq!(info.sub_version.as_deref(), Some("RaptoreumCore:24.04/"));
        assert_eq!(info.starting_height, Some(123));
        assert!(info.nonce.is_some());
        assert!(hs.peer().is_some());

        // What the peer saw from us: 70220, services 0, relay false, our
        // user agent, a fresh nonce, and a valid frame in the 11-field
        // 26-byte-address form (decode_version is Core's receive semantics).
        let our_payload = peer_task.await.expect("peer task");
        let our = decode_version(&our_payload).expect("our version decodes");
        assert_eq!(our.version, PROTOCOL_VERSION);
        assert_eq!(our.services, 0);
        assert_eq!(our.relay, Some(false));
        assert_eq!(
            our.sub_version.as_deref(),
            Some(format!("raptor-lite/{}", env!("CARGO_PKG_VERSION")).as_str())
        );
        assert!(our.nonce.is_some());
    }

    #[tokio::test]
    async fn handshake_rejects_wrong_magic() {
        let (client_end, peer_end) = tokio::io::duplex(65536);
        // Peer answers with MAINNET magic while we speak REGTEST.
        let reply = peer_version_bytes(Params::MAINNET.magic, PROTOCOL_VERSION, "x/");
        let peer_task = tokio::spawn(scripted_peer(peer_end, reply, false));

        let mut hs = Handshake::new(client_end, HandshakeConfig::from_params(&Params::REGTEST));
        let err = hs.start(Duration::from_secs(5)).await.expect_err("reject");
        match err {
            HandshakeError::BadMagic { expected, got } => {
                assert_eq!(expected, Params::REGTEST.magic);
                assert_eq!(got, Params::MAINNET.magic);
            }
            other => panic!("expected BadMagic, got {other:?}"),
        }
        drop(peer_task);
    }

    #[tokio::test]
    async fn handshake_rejects_old_version() {
        let (client_end, peer_end) = tokio::io::duplex(65536);
        // 70218 < MIN_PROTOCOL_VERSION (70219) — Core's OLD_MIN line is
        // 70213, but the current minimum is 70219.
        let reply = peer_version_bytes(Params::REGTEST.magic, 70218, "old/");
        let peer_task = tokio::spawn(scripted_peer(peer_end, reply, false));

        let mut hs = Handshake::new(client_end, HandshakeConfig::from_params(&Params::REGTEST));
        let err = hs.start(Duration::from_secs(5)).await.expect_err("reject");
        match err {
            HandshakeError::VersionTooLow { got, min } => {
                assert_eq!(got, 70218);
                assert_eq!(min, MIN_PROTOCOL_VERSION);
            }
            other => panic!("expected VersionTooLow, got {other:?}"),
        }
        drop(peer_task);
    }

    #[tokio::test]
    async fn handshake_rejects_truncated_version() {
        let (client_end, peer_end) = tokio::io::duplex(65536);
        let reply = truncated_version_bytes(Params::REGTEST.magic);
        let peer_task = tokio::spawn(scripted_peer(peer_end, reply, false));

        let mut hs = Handshake::new(client_end, HandshakeConfig::from_params(&Params::REGTEST));
        let err = hs.start(Duration::from_secs(5)).await.expect_err("reject");
        match err {
            HandshakeError::MalformedVersion(e) => {
                assert!(matches!(e, DecodeError::Truncated { .. }), "{e:?}");
            }
            other => panic!("expected MalformedVersion, got {other:?}"),
        }
        drop(peer_task);
    }

    #[tokio::test]
    async fn handshake_rejects_non_version_first_message() {
        let (client_end, peer_end) = tokio::io::duplex(65536);
        let ping_payload = Payload::Ping(42).to_vec().expect("encode");
        let reply = Frame::new(
            Params::REGTEST.magic,
            Command::new(names::PING).expect("cmd"),
            ping_payload,
        )
        .expect("frame")
        .encode();
        let peer_task = tokio::spawn(scripted_peer(peer_end, reply, false));

        let mut hs = Handshake::new(client_end, HandshakeConfig::from_params(&Params::REGTEST));
        let err = hs.start(Duration::from_secs(5)).await.expect_err("reject");
        match err {
            HandshakeError::BadFirstMessage { got } => assert_eq!(got, names::PING),
            other => panic!("expected BadFirstMessage, got {other:?}"),
        }
        drop(peer_task);
    }

    #[tokio::test]
    async fn handshake_times_out_when_peer_silence() {
        let (client_end, _peer_end) = tokio::io::duplex(65536);
        let mut hs = Handshake::new(client_end, HandshakeConfig::from_params(&Params::REGTEST));
        let err = hs
            .start(Duration::from_millis(50))
            .await
            .expect_err("timeout");
        assert!(matches!(err, HandshakeError::Timeout(_)));
    }

    #[tokio::test]
    async fn ping_pong_liveness() {
        let (client_end, peer_end) = tokio::io::duplex(65536);
        let magic = Params::REGTEST.magic;
        let reply = peer_version_bytes(magic, PROTOCOL_VERSION, "RaptoreumCore:24.04/");

        // Peer: handshake, then answer one ping with a matching pong.
        let peer_task = tokio::spawn(async move {
            let mut peer: tokio::io::DuplexStream = peer_end;
            let our_version = read_frame_from(&mut peer).await.expect("our version");
            let frame = Frame::decode(&our_version).expect("decode");
            assert_eq!(frame.command.as_str(), names::VERSION);
            peer.write_all(&reply).await.expect("peer version");
            let verack = read_frame_from(&mut peer).await.expect("verack");
            assert_eq!(
                Frame::decode(&verack).expect("decode").command.as_str(),
                names::VERACK
            );
            let ping = read_frame_from(&mut peer).await.expect("ping");
            let pframe = Frame::decode(&ping).expect("decode ping");
            assert_eq!(pframe.command.as_str(), names::PING);
            let Payload::Ping(nonce) = pframe.decode_payload().expect("ping payload") else {
                panic!("not a ping");
            };
            let pong = Payload::Pong(nonce).to_vec().expect("encode pong");
            let f =
                Frame::new(magic, Command::new(names::PONG).expect("cmd"), pong).expect("frame");
            peer.write_all(&f.encode()).await.expect("pong");
        });

        let mut hs = Handshake::new(client_end, HandshakeConfig::from_params(&Params::REGTEST));
        hs.start(Duration::from_secs(5)).await.expect("handshake");
        let nonce = new_nonce();
        hs.send_ping(nonce).await.expect("ping");
        hs.wait_pong(nonce, Duration::from_secs(5))
            .await
            .expect("pong");
        peer_task.await.expect("peer task");
    }

    #[tokio::test]
    async fn wait_pong_rejects_mismatched_nonce() {
        let (client_end, peer_end) = tokio::io::duplex(65536);
        let magic = Params::REGTEST.magic;
        let reply = peer_version_bytes(magic, PROTOCOL_VERSION, "x/");
        let peer_task = tokio::spawn(async move {
            let mut peer: tokio::io::DuplexStream = peer_end;
            read_frame_from(&mut peer).await.expect("our version");
            peer.write_all(&reply).await.expect("peer version");
            read_frame_from(&mut peer).await.expect("verack");
            read_frame_from(&mut peer).await.expect("ping");
            let pong = Payload::Pong(0xDEAD_BEEF).to_vec().expect("encode");
            let f =
                Frame::new(magic, Command::new(names::PONG).expect("cmd"), pong).expect("frame");
            peer.write_all(&f.encode()).await.expect("pong");
        });

        let mut hs = Handshake::new(client_end, HandshakeConfig::from_params(&Params::REGTEST));
        hs.start(Duration::from_secs(5)).await.expect("handshake");
        hs.send_ping(1).await.expect("ping");
        let err = hs
            .wait_pong(1, Duration::from_secs(5))
            .await
            .expect_err("mismatch");
        match err {
            HandshakeError::PongNonceMismatch { got, expected } => {
                assert_eq!(got, 0xDEAD_BEEF);
                assert_eq!(expected, 1);
            }
            other => panic!("expected PongNonceMismatch, got {other:?}"),
        }
        drop(peer_task);
    }

    fn hex_bytes(s: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(s.len() / 2);
        let mut it = s.chars().peekable();
        while let Some(c) = it.next() {
            let hi = c.to_digit(16).expect("hex digit");
            let lo = it.next().and_then(|c| c.to_digit(16)).expect("hex digit");
            out.push((hi * 16 + lo) as u8);
        }
        out
    }

    #[test]
    fn decode_real_core_regtest_capture() {
        // Ground truth: the raw `version` payload (154 bytes) captured
        // live from the P0-05 regtest harness node0 (raptoreumd), which
        // was `addnode`d into a throwaway TCP listener. Full 11-field
        // chain, 26-byte addresses — the stream-version rule in the
        // module docs.
        let payload = hex_bytes(concat!(
            "4c12010005040000000000006453396000000000000000000000000000000000",
            "0000000000000000000000000000050400000000000000000000000000000000",
            "0000000000000000d372f12d8c1af81d232f526170746f7265756d20436f7265",
            "3a322e302e342e3128746573746e6f646530292faa000000014aa67401f9a586",
            "feb719ec350f91047a0edcd579c85bb4d78af0c2591cb0db5d00",
        ));
        assert_eq!(payload.len(), 154);
        let info = decode_version(&payload).expect("capture decodes");
        assert_eq!(info.version, 70220);
        assert_eq!(info.services, 0x0405);
        assert_eq!(info.nonce, Some(0x1df81a8c2df172d3));
        assert_eq!(
            info.sub_version.as_deref(),
            Some("/Raptoreum Core:2.0.4.1(testnode0)/")
        );
        assert_eq!(info.starting_height, Some(170));
        assert_eq!(info.relay, Some(true));
        // addrMe is the first 26-byte slot: the node has no external
        // address, so it advertises nothing (services 0, port 0).
        assert_eq!(info.addr_me.services, 0);
        assert_eq!(info.addr_me.service.port, 0);
    }

    #[test]
    fn decode_head_only_is_valid() {
        // A frame carrying just the mandatory head (46 bytes) is valid
        // under Core's receive path: every optional segment is absent.
        let full = peer_version_bytes([0u8; 4], PROTOCOL_VERSION, "x/");
        let payload = &full[24..24 + 46];
        let info = decode_version(payload).expect("head-only decodes");
        assert_eq!(info.version, PROTOCOL_VERSION);
        assert_eq!(info.services, 1);
        assert_eq!(info.sub_version, None);
        assert_eq!(info.starting_height, None);
        assert_eq!(info.relay, None);
        assert_eq!(info.nonce, None);
    }

    #[test]
    fn decode_rejects_trailing_junk() {
        // No field exists after `smartnodeConnection`; a stray trailing
        // byte is a malformed version, not silently ignored.
        let full = peer_version_bytes([0u8; 4], PROTOCOL_VERSION, "x/");
        let mut payload = full[24..].to_vec();
        payload.push(0x00);
        let err = decode_version(&payload).expect_err("trailing junk rejected");
        assert!(matches!(err, DecodeError::Invalid(_)), "{err:?}");
    }
}
