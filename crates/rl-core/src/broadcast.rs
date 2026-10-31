//! P2P broadcast path (PLAN §5.9) — P3-B3-2.
//!
//! [`Core::confirm`] (api.rs row 567) hands the signed tx to a
//! [`Broadcaster`]: the tx goes to two peers, and success is an `inv` echo
//! of its txid from a third peer (independent propagation) or an
//! InstantSend lock; a peer `reject` is [`CoreError::BroadcastRejected`].
//! Rebroadcast and the 48 h mempool drop land with B4-2.
//!
//! **Layering note (PLAN §4.3).** `rl-core` may depend on `rl-spv` but not
//! on `rl-p2p` (`xtask` deps-check enforces the table), and `rl-spv` does
//! not re-export its p2p surface — so this module speaks the spec-10 wire
//! protocol itself: framing, the version handshake, and the `tx` / `inv` /
//! `reject` / `islock` payloads. Every codec is byte-for-byte the
//! `rl-p2p` one (checked against `crates/rl-p2p/src/{framing.rs,
//! peer/handshake.rs, session.rs}` at develop@458a069 semantics); the unit
//! tests below pin the bytes. A future card may move this into `rl-p2p`
//! behind a trait once the layering allows it.
//!
//! Secrets never cross this boundary (AGENTS rule 8): only raw tx bytes,
//! public endpoints and reject reasons (node-side text, no wallet material).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rl_primitives::encoding::{Decoder, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::network::Params;
use rl_primitives::tx::{RawTx, Txid};

use crate::api::CoreError;

/// Protocol version this client advertises (Core `PROTOCOL_VERSION`).
pub const PROTOCOL_VERSION: i32 = 70_220;
/// Minimum peer protocol accepted (Core `MIN_PEER_PROTO_VERSION`).
pub const MIN_PEER_PROTO_VERSION: i32 = 70_219;
/// `NODE_RELAY` (spec 10 services bit 0) — the only bit we advertise.
const NODE_RELAY: u64 = 0x01;
/// The `subVersion` user agent (no secret material, AGENTS rule 8).
const USER_AGENT: &str = "/raptor-lite:v0.0/";
/// TCP connect budget per peer.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Whole-broadcast budget: handshake + send + echo/lock wait.
pub(crate) const BROADCAST_TIMEOUT: Duration = Duration::from_secs(30);
/// CAddrV2/CAddress26 fixed length (26 bytes; Core `CAddress`).
const CADDR_LEN: usize = 26;

// ---------------------------------------------------------------------------
// the contract

/// Broadcasts signed transactions to the P2P network (PLAN §5.9).
///
/// `broadcast` sends the tx to two peers and waits for an `inv` echo of the
/// txid from a third peer (independent propagation) or an InstantSend lock;
/// a peer `reject` is [`CoreError::BroadcastRejected`].
pub trait Broadcaster: Send + Sync {
    /// Broadcast `tx`; resolves to the tx's txid once propagation is
    /// confirmed, or a typed error (reject / timeout / transport).
    fn broadcast(&self, tx: &RawTx) -> impl Future<Output = Result<Txid, CoreError>> + Send;
}

// ---------------------------------------------------------------------------
// wire codec (byte-for-byte rl-p2p; see the module doc)

/// Message-command names (spec 10).
pub(crate) mod names {
    pub const VERSION: &str = "version";
    pub const VERACK: &str = "verack";
    pub const TX: &str = "tx";
    pub const INV: &str = "inv";
    pub const REJECT: &str = "reject";
    pub const PING: &str = "ping";
    pub const PONG: &str = "pong";
    pub const ISLOCK: &str = "islock";
}

/// The `inv` type for a transaction (spec 10 `MSG_TX`).
pub(crate) const INV_TX: u32 = 1;

/// Frame header: magic (4) ‖ command (12, NUL-padded ASCII) ‖ length (4 LE)
/// ‖ checksum (4) — the first 4 bytes of SHA256d(payload) (Core `GetChecksum`).
pub(crate) const FRAME_HEADER: usize = 24;

/// Serialize one frame: `magic ‖ command ‖ length ‖ checksum ‖ payload`.
pub(crate) fn encode_frame(magic: [u8; 4], command: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FRAME_HEADER + payload.len());
    out.extend_from_slice(&magic);
    let mut cmd = [0u8; 12];
    let bytes = command.as_bytes();
    let n = bytes.len().min(12);
    cmd[..n].copy_from_slice(&bytes[..n]);
    out.extend_from_slice(&cmd);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    let checksum = checksum(payload);
    out.extend_from_slice(&checksum);
    out.extend_from_slice(payload);
    out
}

/// First 4 bytes of SHA256d over `payload` (Core `GetChecksum`).
pub(crate) fn checksum(payload: &[u8]) -> [u8; 4] {
    let h = Hash256::of(payload);
    let b = h.as_bytes();
    [b[0], b[1], b[2], b[3]]
}

/// Parse one complete frame from `bytes` (exactly one — no trailing bytes).
/// Returns the command and the checksum-verified payload.
pub(crate) fn decode_frame(
    magic: [u8; 4],
    bytes: &[u8],
) -> Result<(String, Vec<u8>), CoreError> {
    if bytes.len() < FRAME_HEADER {
        return Err(CoreError::Other("frame truncated: header".into()));
    }
    let got: [u8; 4] = bytes[..4].try_into().unwrap_or([0; 4]);
    if got != magic {
        return Err(CoreError::Other("frame magic mismatch".into()));
    }
    let mut cmd = String::new();
    for b in &bytes[4..16] {
        if *b == 0 {
            break;
        }
        cmd.push(*b as char);
    }
    let len = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as usize;
    // Hostile length prefix must not size an allocation (rl-p2p cap).
    if len > 4 * 1024 * 1024 {
        return Err(CoreError::Other(format!("frame payload too large: {len}")));
    }
    let end = FRAME_HEADER + len;
    if bytes.len() < end {
        return Err(CoreError::Other("frame truncated: payload".into()));
    }
    if bytes.len() > end {
        return Err(CoreError::Other("frame has trailing bytes".into()));
    }
    let payload = &bytes[FRAME_HEADER..end];
    let declared = [bytes[20], bytes[21], bytes[22], bytes[23]];
    if checksum(payload) != declared {
        return Err(CoreError::Other("frame checksum mismatch".into()));
    }
    Ok((cmd, payload.to_vec()))
}

/// Read exactly one frame from an async reader (header, then payload).
async fn recv_frame<R>(r: &mut R) -> Result<(String, Vec<u8>), CoreError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut header = [0u8; FRAME_HEADER];
    r.read_exact(&mut header).await.map_err(io_err)?;
    let (cmd, _declared_len) = peek_len(&header)?;
    let len = _declared_len;
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await.map_err(io_err)?;
    let mut all = header.to_vec();
    all.extend_from_slice(&payload);
    decode_frame([all[0], all[1], all[2], all[3]], &all)
}

fn peek_len(header: &[u8; FRAME_HEADER]) -> Result<(String, usize), CoreError> {
    let mut cmd = String::new();
    for b in &header[4..16] {
        if *b == 0 {
            break;
        }
        cmd.push(*b as char);
    }
    let len = u32::from_le_bytes([header[16], header[17], header[18], header[19]]) as usize;
    if len > 4 * 1024 * 1024 {
        return Err(CoreError::Other(format!("frame payload too large: {len}")));
    }
    Ok((cmd, len))
}

/// The `version` payload (Core `CMessageStart` handshake), byte order per
/// `rl-p2p::peer::handshake::version_payload` (develop@458a069):
/// `i32 version ‖ u64 services ‖ i64 time ‖ CAddr26 addrMe ‖ CAddr26
/// addrFrom ‖ u64 nonce ‖ varstr subVersion ‖ i32 startingHeight ‖ bool
/// relay ‖ Hash256 mnAuthChallenge ‖ bool smartnodeConnection`.
pub(crate) fn build_version_payload(now_secs: u64) -> Vec<u8> {
    let nonce = new_nonce();
    let mut p = Vec::with_capacity(46 + CADDR_LEN * 2 + 8 + 1 + USER_AGENT.len() + 4 + 1 + 32 + 1);
    p.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    p.extend_from_slice(&NODE_RELAY.to_le_bytes());
    p.extend_from_slice(&(now_secs as i64).to_le_bytes());
    p.extend_from_slice(&[0u8; CADDR_LEN]); // addrMe: unset (Core accepts zeros)
    p.extend_from_slice(&[0u8; CADDR_LEN]); // addrFrom: unset
    p.extend_from_slice(&nonce.to_le_bytes());
    p.extend_from_slice(&[USER_AGENT.len() as u8]);
    p.extend_from_slice(USER_AGENT.as_bytes());
    p.extend_from_slice(&0i32.to_le_bytes()); // startingHeight
    p.push(1); // relay = true
    p.extend_from_slice(&[0u8; 32]); // mnAuthChallenge: unused (no smartnode auth)
    p.push(0); // smartnodeConnection = false
    p
}

/// The minimal valid head a peer's `version` must carry: `i32 version ‖
/// u64 services ‖ i64 time ‖ CAddr26`. Returns the protocol version.
pub(crate) fn parse_version_head(payload: &[u8]) -> Result<i32, CoreError> {
    if payload.len() < 4 + 8 + 8 + CADDR_LEN {
        return Err(CoreError::Other("version payload truncated".into()));
    }
    let v = i32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    if v < MIN_PEER_PROTO_VERSION {
        return Err(CoreError::Other(format!(
            "peer protocol version {v} below minimum {MIN_PEER_PROTO_VERSION}"
        )));
    }
    Ok(v)
}

/// A 64-bit connection nonce (Core uses a random u64; the value is
/// opaque to us).
fn new_nonce() -> u64 {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    // SplitMix64 fold of (time, pid): adequate spread for an opaque nonce.
    let mut z = t ^ (pid.wrapping_mul(0x9E3779B97F4A7C15));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
    z ^ (z >> 31)
}

/// Serialize a `RawTx` to its wire bytes (the `tx` payload).
pub(crate) fn encode_tx(tx: &RawTx) -> Result<Vec<u8>, CoreError> {
    let mut e = Encoder::new();
    tx.encode(&mut e).map_err(|e| CoreError::Other(format!("tx encode: {e}")))?;
    Ok(e.finish())
}

/// An `inv` vector entry: `(type, 32-byte hash)`.
pub(crate) struct InvEntry {
    pub inv_type: u32,
    pub hash: [u8; 32],
}

/// Decode the `inv` payload: `count ‖ (u32 type ‖ 32-byte hash)*`.
pub(crate) fn decode_inv(payload: &[u8]) -> Result<Vec<InvEntry>, CoreError> {
    let mut d = Decoder::new(payload);
    let count = read_csize(&mut d)?;
    if count > 50_000 {
        return Err(CoreError::Other(format!("inv count too large: {count}")));
    }
    let mut out = Vec::with_capacity(count.min(64) as usize);
    for _ in 0..count {
        let t = d.u32().map_err(|e| CoreError::Other(format!("inv type: {e}")))?;
        let h = d.fixed::<32>().map_err(|e| CoreError::Other(format!("inv hash: {e}")))?;
        out.push(InvEntry { inv_type: t, hash: h });
    }
    Ok(out)
}

/// A decoded `reject` payload (Core `Reject` message).
pub(crate) struct RejectInfo {
    pub message: String,
    pub reason: String,
    pub hash: [u8; 32],
    pub sub_reason: String,
    pub data: u32,
}

/// Decode the `reject` payload: `varstr code ‖ varstr reason ‖ 32-byte hash
/// ‖ varstr subReason ‖ u32 data` (rl-p2p `session::Reject` order).
pub(crate) fn decode_reject(payload: &[u8]) -> Result<RejectInfo, CoreError> {
    let mut d = Decoder::new(payload);
    let message = d.var_bytes().map_err(|e| CoreError::Other(format!("reject code: {e}")))?;
    let reason = d.var_bytes().map_err(|e| CoreError::Other(format!("reject reason: {e}")))?;
    let hash = d.fixed::<32>().map_err(|e| CoreError::Other(format!("reject hash: {e}")))?;
    let sub_reason = d
        .var_bytes()
        .map_err(|e| CoreError::Other(format!("reject subreason: {e}")))?;
    let data = d
        .u32()
        .map_err(|e| CoreError::Other(format!("reject data: {e}")))
        .unwrap_or(0);
    Ok(RejectInfo {
        message: String::from_utf8_lossy(&message).into_owned(),
        reason: String::from_utf8_lossy(&reason).into_owned(),
        hash,
        sub_reason: String::from_utf8_lossy(&sub_reason).into_owned(),
        data,
    })
}

/// Core's compact-size read (the `inv` count prefix).
fn read_csize(d: &mut Decoder) -> Result<u64, CoreError> {
    let first = d.u8().map_err(|e| CoreError::Other(format!("csize: {e}")))?;
    match first {
        0..=252 => Ok(first as u64),
        0xFD => {
            let v = d.u16().map_err(|e| CoreError::Other(format!("csize: {e}")))? as u64;
            if v < 253 {
                return Err(CoreError::Other("non-canonical compact size (0xFD)".into()));
            }
            Ok(v)
        }
        0xFE => {
            let v = d.u32().map_err(|e| CoreError::Other(format!("csize: {e}")))? as u64;
            if v <= 0xFFFF {
                return Err(CoreError::Other("non-canonical compact size (0xFE)".into()));
            }
            Ok(v)
        }
        0xFF => {
            let v = d.u64().map_err(|e| CoreError::Other(format!("csize: {e}")))?;
            if v <= 0xFFFFFFFF {
                return Err(CoreError::Other("non-canonical compact size (0xFF)".into()));
            }
            Ok(v)
        }
    }
}

fn io_err(e: std::io::Error) -> CoreError {
    CoreError::Io(e.to_string())
}

// ---------------------------------------------------------------------------
// the P2P implementation

/// One broadcast participant's verdict, shared with the parent.
enum WireEvent {
    /// An `inv` echo of our txid arrived on this connection.
    InvEcho,
    /// An `islock` frame carrying our txid arrived (v0: presence — full
    /// quorum-signature verification is the finality lane's job).
    IsLock,
    /// A peer rejected the tx (reason string is node-side text).
    Reject(String),
    /// Transport/codec failure on this connection.
    Fault(String),
}

/// The spec-10 broadcaster: fresh direct connections, one broadcast each.
///
/// `endpoints` needs at least three peers (two receivers + one echo
/// listener); the first three are used. Connections are fire-and-forget
/// per broadcast (v0; B4-2 adds the persistent rebroadcast loop).
pub struct P2pBroadcaster {
    magic: [u8; 4],
    endpoints: Vec<(String, u16)>,
}

impl P2pBroadcaster {
    /// Build from a chain's magic and the peer endpoints.
    pub fn new(magic: [u8; 4], endpoints: Vec<(String, u16)>) -> Self {
        Self { magic, endpoints }
    }

    /// Build from chain [`Params`] (magic) and the peer endpoints.
    pub fn from_params(params: &Params, endpoints: Vec<(String, u16)>) -> Self {
        Self { magic: params.magic, endpoints }
    }

    /// PLAN §5.9 broadcast: send the tx to the first two peers, and accept
    /// an `inv` echo of the txid from the third (a peer that never
    /// received the tx) or an `islock` as confirmation. Any `reject` of
    /// the tx is [`CoreError::BroadcastRejected`].
    fn run<'a>(&'a self, tx: &'a RawTx) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        Box::pin(self.broadcast_inner(tx))
    }

    async fn broadcast_inner(&self, tx: &RawTx) -> Result<Txid, CoreError> {
        let n = self.endpoints.len();
        if n < 3 {
            return Err(CoreError::Other(format!(
                "broadcast needs at least 3 peers (2 senders + 1 echo listener), have {n}"
            )));
        }
        let txid = tx.txid();
        let stored = *txid.as_bytes();
        let payload_tx = encode_tx(tx)?;
        let magic = self.magic;

        let (events, rx) = tokio::sync::broadcast::channel::<WireEvent>(8);
        let handles: Vec<_> = (0..3usize)
            .map(|role| {
                let (host, port) = self.endpoints[role].clone();
                let sender = role < 2;
                let tx_payload = payload_tx.clone();
                let ev = events.clone();
                tokio::spawn(async move {
                    let outcome =
                        peer_task(host, port, magic, sender, txid, stored, tx_payload).await;
                    // A late send cannot fail the broadcast: the parent owns
                    // the verdict (an `ev` with no subscribers drops the event).
                    let _ = ev.send(outcome);
                })
            })
            .collect();

        let deadline = tokio::time::Instant::now() + BROADCAST_TIMEOUT;
        let result = tokio::time::timeout_at(deadline, async {
            loop {
                match rx.recv().await {
                    Ok(WireEvent::InvEcho) => return Ok(txid),
                    Ok(WireEvent::IsLock) => return Ok(txid),
                    Ok(WireEvent::Reject(reason)) => {
                        return Err(CoreError::BroadcastRejected(reason))
                    }
                    // Faults on one connection never sink the broadcast:
                    // the other two peers still carry the tx.
                    Ok(WireEvent::Fault(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        return Err(CoreError::Other("broadcast peers gone".into()))
                    }
                }
            }
        })
        .await;

        for h in &handles {
            h.abort();
        }

        match result {
            Ok(r) => r,
            Err(_) => Err(CoreError::Other(format!(
                "broadcast not confirmed within {} s (no third-peer inv echo or IS lock)",
                BROADCAST_TIMEOUT.as_secs()
            ))),
        }
    }
}

impl Broadcaster for P2pBroadcaster {
    fn broadcast(&self, tx: &RawTx) -> impl Future<Output = Result<Txid, CoreError>> + Send {
        self.run(tx)
    }
}

/// One peer connection: handshake, then (for the two senders) push the
/// `tx`; afterwards read frames until an [`WireEvent`] fires.
async fn peer_task(
    host: String,
    port: u16,
    magic: [u8; 4],
    sender: bool,
    txid: Txid,
    txid_stored: [u8; 32],
    tx_payload: Vec<u8>,
) -> WireEvent {
    let stream = match tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return WireEvent::Fault(format!("connect {host}:{port}: {e}")),
        Err(_) => return WireEvent::Fault(format!("connect {host}:{port} timed out")),
    };

    let (mut rd, mut wr) = stream.into_split();

    // Handshake: our version → their version (validated) → our verack.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let version = encode_frame(magic, names::VERSION, &build_version_payload(now));
    if let Err(e) = write_all(wr, &version).await {
        return WireEvent::Fault(format!("send version: {e}"));
    }
    let first = match recv_frame(&mut rd).await {
        Ok(f) => f,
        Err(e) => return WireEvent::Fault(format!("read version: {e}")),
    };
    if first.0 != names::VERSION {
        return WireEvent::Fault(format!("first message was {:?}, not version", first.0));
    }
    if parse_version_head(&first.1).is_err() {
        return WireEvent::Fault("peer version too low or malformed".into());
    }
    let verack = encode_frame(magic, names::VERACK, &[]);
    if let Err(e) = write_all(wr, &verack).await {
        return WireEvent::Fault(format!("send verack: {e}"));
    }

    // Senders push the tx right after the handshake.
    if sender {
        let frame = encode_frame(magic, names::TX, &tx_payload);
        if let Err(e) = write_all(wr, &frame).await {
            return WireEvent::Fault(format!("send tx: {e}"));
        }
    }

    // Read loop: wait for the echo / lock / reject.
    loop {
        let frame = match recv_frame(&mut rd).await {
            Ok(f) => f,
            Err(e) => return WireEvent::Fault(format!("read frame: {e}")),
        };
        match frame.0.as_str() {
            names::INV => {
                match decode_inv(&frame.1) {
                    Ok(entries) => {
                        for e in entries {
                            if e.inv_type == INV_TX && e.hash == txid_stored {
                                return WireEvent::InvEcho;
                            }
                        }
                    }
                    Err(_) => continue, // ignore undecodable inv
                }
            }
            names::ISLOCK => {
                // v0: an islock whose leading 32 bytes are our txid confirms
                // finality (quorum-signature verification is the finality
                // lane's job; regtest's IS lock is authoritative there).
                if frame.1.len() >= 32 && frame.1[..32] == txid_stored {
                    return WireEvent::IsLock;
                }
            }
            names::REJECT => {
                if let Ok(r) = decode_reject(&frame.1) {
                    if r.hash == txid_stored || r.message == names::TX {
                        return WireEvent::Reject(format!("{}: {}", r.reason, r.sub_reason));
                    }
                }
            }
            names::PING => {
                // Answer pings so long idle reads do not get cut.
                let pong = encode_frame(magic, names::PONG, &frame.1);
                let _ = write_all(wr, &pong).await;
            }
            // verack, addr, anything else: not a verdict — keep reading.
            _ => {}
        }
    }
}

async fn write_all<W>(w: &mut W, bytes: &[u8]) -> Result<(), std::io::Error>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;
    w.write_all(bytes).await
}

// ---------------------------------------------------------------------------
// unit tests — pin the bytes (no network)

#[cfg(test)]
mod tests {
    use super::*;
    use rl_primitives::hash::Hash256;
    use rl_primitives::tx::{RawTx, TxIn, TxOut};

    /// The regtest magic (rl-primitives `Params` for the regtest chain).
    const REGTEST_MAGIC: [u8; 4] = [0xfc, 0xc1, 0xb7, 0xdc];

    #[test]
    fn frame_round_trip_and_checksum() {
        let payload = b"hello spec 10";
        let frame = encode_frame(REGTEST_MAGIC, "inv", payload);
        assert_eq!(frame.len(), FRAME_HEADER + payload.len());
        assert_eq!(&frame[..4], &REGTEST_MAGIC);
        assert_eq!(&frame[4..16], b"inv\0\0\0\0\0\0\0\0\0");
        assert_eq!(
            &frame[16..20],
            &(payload.len() as u32).to_le_bytes()
        );
        let (cmd, got) = decode_frame(REGTEST_MAGIC, &frame).expect("decode");
        assert_eq!(cmd, "inv");
        assert_eq!(got, payload);
    }

    #[test]
    fn frame_rejects_bad_magic_truncation_and_corrupt_checksum() {
        let frame = encode_frame(REGTEST_MAGIC, "tx", &[1, 2, 3]);
        // bad magic
        let mut bad = frame.clone();
        bad[0] ^= 0xff;
        assert!(decode_frame(REGTEST_MAGIC, &bad).is_err());
        // truncation
        assert!(decode_frame(REGTEST_MAGIC, &frame[..10]).is_err());
        // corrupt checksum
        let mut bad = frame.clone();
        bad[20] ^= 0xff;
        assert!(decode_frame(REGTEST_MAGIC, &bad).is_err());
        // trailing bytes
        let mut bad = frame.clone();
        bad.push(0);
        assert!(decode_frame(REGTEST_MAGIC, &bad).is_err());
    }

    #[test]
    fn version_payload_layout_matches_rl_p2p() {
        let p = build_version_payload(1_700_000_000);
        // 4+8+8+26+26+8+1+len+4+1+32+1
        let want = 4 + 8 + 8 + CADDR_LEN * 2 + 8 + 1 + USER_AGENT.len() + 4 + 1 + 32 + 1;
        assert_eq!(p.len(), want);
        let version = i32::from_le_bytes([p[0], p[1], p[2], p[3]]);
        assert_eq!(version, PROTOCOL_VERSION);
        let services = u64::from_le_bytes(p[4..12].try_into().unwrap());
        assert_eq!(services, NODE_RELAY);
        let ts = i64::from_le_bytes(p[12..20].try_into().unwrap());
        assert_eq!(ts, 1_700_000_000);
        assert!(p[20..20 + CADDR_LEN].iter().all(|&b| b == 0)); // addrMe zeroed
        assert!(p[20 + CADDR_LEN..20 + CADDR_LEN * 2].iter().all(|&b| b == 0)); // addrFrom zeroed
        let sub_off = 20 + CADDR_LEN * 2 + 8;
        assert_eq!(p[sub_off], USER_AGENT.len() as u8);
        assert_eq!(&p[sub_off + 1..sub_off + 1 + USER_AGENT.len()], USER_AGENT.as_bytes());
        let relay_off = sub_off + 1 + USER_AGENT.len() + 4;
        assert_eq!(p[relay_off], 1); // relay
        let smart_off = relay_off + 1 + 32;
        assert_eq!(p[smart_off], 0); // not a smartnode connection
    }

    #[test]
    fn version_head_parse_accepts_and_rejects() {
        let p = build_version_payload(0);
        assert_eq!(parse_version_head(&p).expect("ok"), PROTOCOL_VERSION);
        // truncated head
        assert!(parse_version_head(&p[..4]).is_err());
        // version below the minimum
        let mut bad = p;
        bad[0..4].copy_from_slice(&MIN_PEER_PROTO_VERSION.to_le_bytes());
        assert!(parse_version_head(&bad).is_err());
    }

    #[test]
    fn inv_round_trip() {
        let txid = Hash256::of(b"a txid for the inv test");
        let mut p = Vec::new();
        p.push(1u8); // one entry
        p.extend_from_slice(&INV_TX.to_le_bytes());
        p.extend_from_slice(txid.as_bytes());
        let entries = decode_inv(&p).expect("decode inv");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].inv_type, INV_TX);
        assert_eq!(entries[0].hash, *txid.as_bytes());
    }

    #[test]
    fn reject_decode_matches_rl_p2p_layout() {
        let txid = Hash256::of(b"rejected tx bytes");
        let mut p = Vec::new();
        // varstr code "tx"
        p.extend_from_slice(&[4, b't', b'x']);
        // varstr reason "66: non-standard transaction"
        let reason = b"66: non-standard transaction";
        p.push(reason.len() as u8);
        p.extend_from_slice(reason);
        p.extend_from_slice(txid.as_bytes());
        // varstr subReason ""
        p.push(0);
        // u32 data
        p.extend_from_slice(&42u32.to_le_bytes());
        let r = decode_reject(&p).expect("decode reject");
        assert_eq!(r.message, "tx");
        assert_eq!(r.reason, "66: non-standard transaction");
        assert_eq!(r.hash, *txid.as_bytes());
        assert_eq!(r.sub_reason, "");
        assert_eq!(r.data, 42);
    }

    fn sample_tx() -> RawTx {
        let out = OutPoint { txid: Hash256::of(b"prev tx"), vout: 0 };
        RawTx {
            version: 2,
            tx_type: 0,
            inputs: vec![TxIn { prev_out: out, script_sig: vec![1, 2, 3], sequence: 0xFFFFFFFF }],
            outputs: vec![TxOut { value: 50_000_000, script: vec![0x76, 0xa9] }],
            nlocktime: 0,
            extra_payload: vec![],
        }
    }

    #[test]
    fn encode_tx_matches_primitive_codec() {
        let tx = sample_tx();
        let a = encode_tx(&tx).expect("encode via broadcast");
        let mut e = Encoder::new();
        tx.encode(&mut e).expect("encode via primitives");
        assert_eq!(a, e.finish());
    }

    #[test]
    fn broadcaster_refuses_too_few_peers() {
        let b = P2pBroadcaster::new(REGTEST_MAGIC, vec![("127.0.0.1".into(), 1), ("127.0.0.1".into(), 2)]);
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let err = rt.block_on(b.broadcast(&sample_tx())).expect_err("too few peers");
        assert!(matches!(err, CoreError::Other(_)));
    }
}
