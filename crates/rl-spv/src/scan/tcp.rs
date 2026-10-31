//! TCP scan peers over rl-p2p's transport (P3-A4-4; PLAN §5.8).
//!
//! [`TcpScanPeer`] is the live-network implementation of
//! [`super::peer::ScanPeer`]: one dedicated OS thread runs a
//! single-threaded tokio runtime that connects ([`rl_p2p::peer::transport::connect`]),
//! completes the `version`/`verack` handshake, and then pumps frames both
//! directions — outbound commands (`filterload`, `getdata`, `filteradd`)
//! and inbound `merkleblock` / `tx` / `notfound` payloads. Inbound
//! messages land in a bounded queue that the synchronous scanner core
//! drains through [`ScanPeer::next_message`].
//!
//! Only peers advertising [`NODE_BLOOM`] are accepted: Core disconnects
//! (and never answers `filterload` for) any peer without it, and the
//! card's network rule forbids sending `filterload` to such peers.
//!
//! A peer that advertises NODE_BLOOM but later drops the connection is
//! reported by the request methods (`PeerError`) once the dead channel is
//! observed, and as a silent (stalled) peer until then.

use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use rl_p2p::cmd::Command;
use rl_p2p::discovery::{FilterAdd, GetHeaders, Inv, InvType};
use rl_p2p::framing::Frame;
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::{Handshake, HandshakeConfig};
use rl_p2p::peer::transport::{Endpoint, Proxy, Transport, connect};
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decoder, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::{Decodable, Encodable};

use super::headers::HeaderProvider;
use super::peer::{PeerError, ScanMessage, ScanPeer};

/// The `NODE_BLOOM` service bit (Core `CSERVICE_FLAGS`): the peer accepts
/// BIP37 `filterload`. Only peers advertising it may be scan peers.
pub const NODE_BLOOM: u64 = 1 << 2;

/// Connect timeout for a scan peer (PLAN §5.8 liveness budget).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Per-frame read timeout; the worker reports it as an error.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Liveness ping interval while the session is idle.
const PING_INTERVAL: Duration = Duration::from_secs(10);
/// How long `connect` waits for the handshake result.
const HANDSHAKE_WAIT: Duration = Duration::from_secs(15);

/// One message the worker thread reports to the owning peer.
enum Inbound {
    /// Handshake complete; the peer's advertised service bits.
    Ready(u64),
    /// A scanner-relevant payload.
    Msg(ScanMessage),
    /// The session is over with this reason.
    Error(String),
}

/// One command the owning peer sends to the worker thread.
enum OutCmd {
    /// Write this frame to the peer.
    Frame(Frame),
    /// Close the session after the command is handled.
    Close,
}

/// A live BIP37 scan peer: an rl-p2p TCP session running on its own OS
/// thread, driven through the synchronous [`ScanPeer`] trait.
#[derive(Debug)]
pub struct TcpScanPeer {
    /// Where the peer lives (endpoint string, for errors).
    name: String,
    /// The network message magic (outbound frames).
    magic: [u8; 4],
    /// Height → stored block hash, for turning `getdata` height batches
    /// into wire invs (the scanner passes heights; the wire carries
    /// hashes).
    heights: BTreeMap<u64, Hash256>,
    /// Commands for the worker thread.
    out: Option<tokio::sync::mpsc::Sender<OutCmd>>,
    /// Messages from the worker thread.
    inbound: Receiver<Inbound>,
    /// The worker thread (joined on drop; `None` once reaped).
    worker: Option<std::thread::JoinHandle<()>>,
    /// Set once the session is known dead.
    dead: bool,
    /// The worker's last error text (`Inbound::Error`) — surfaced through
    /// [`ScanPeer::failure_reason`] so a stalled scan names the cause.
    last_error: Option<String>,
}

impl Drop for TcpScanPeer {
    fn drop(&mut self) {
        // Ask the worker to stop; if it is already gone, the send fails
        // and the join below reclaims it.
        if let Some(out) = self.out.as_ref() {
            let _ = out.try_send(OutCmd::Close);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl TcpScanPeer {
    /// Connect to `endpoint`, run the handshake, and accept the peer only
    /// if it advertises [`NODE_BLOOM`]. `headers` supplies the height →
    /// block-hash index for the scan range starting at `start`.
    pub fn connect(
        magic: [u8; 4],
        endpoint: Endpoint,
        headers: &dyn HeaderProvider,
        start: u64,
    ) -> Result<Self, PeerError> {
        let name = format!("{endpoint}");
        let mut heights = BTreeMap::new();
        let Some(tip) = headers.tip() else {
            return Err(PeerError::Failed(format!(
                "{name}: no stored headers to index"
            )));
        };
        if start > tip {
            return Err(PeerError::Failed(format!(
                "{name}: start {start} above stored tip {tip}"
            )));
        }
        for h in start..=tip {
            let Some(hdr) = headers.header_at(h) else {
                return Err(PeerError::Failed(format!(
                    "{name}: header store missing height {h}"
                )));
            };
            heights.insert(h, hdr.hash());
        }

        let (out, out_rx) = tokio::sync::mpsc::channel::<OutCmd>(64);
        let (in_tx, inbound) = std::sync::mpsc::channel::<Inbound>();
        let worker = std::thread::Builder::new()
            .name(format!("scan-peer-{name}"))
            .spawn(move || run_worker(magic, endpoint, out_rx, in_tx))
            .map_err(|e| PeerError::Failed(format!("{name}: spawn worker: {e}")))?;

        let mut peer = Self {
            name,
            magic,
            heights,
            out: Some(out),
            inbound,
            worker: Some(worker),
            dead: false,
            last_error: None,
        };
        // Wait for the handshake result (or a failure reason).
        match peer.inbound.recv_timeout(HANDSHAKE_WAIT) {
            Ok(Inbound::Ready(services)) => {
                if services & NODE_BLOOM == 0 {
                    let _ = peer.out.as_ref().map(|o| o.try_send(OutCmd::Close));
                    if let Some(worker) = peer.worker.take() {
                        let _ = worker.join();
                    }
                    return Err(PeerError::Failed(format!(
                        "{}: services 0x{services:016x} do not advertise NODE_BLOOM",
                        peer.name
                    )));
                }
                Ok(peer)
            }
            Ok(Inbound::Error(reason)) => {
                if let Some(worker) = peer.worker.take() {
                    let _ = worker.join();
                }
                Err(PeerError::Failed(format!("{}: {reason}", peer.name)))
            }
            Ok(Inbound::Msg(_)) => {
                // Unreachable: the worker reports Ready before any message.
                if let Some(worker) = peer.worker.take() {
                    let _ = worker.join();
                }
                Err(PeerError::Failed(format!(
                    "{}: protocol order violated",
                    peer.name
                )))
            }
            Err(_) => {
                if let Some(worker) = peer.worker.take() {
                    let _ = worker.join();
                }
                Err(PeerError::Failed(format!(
                    "{}: no handshake within {HANDSHAKE_WAIT:?}",
                    peer.name
                )))
            }
        }
    }
}

/// Run the session on the worker thread: connect, handshake, then pump
/// frames until the peer goes away.
fn run_worker(
    magic: [u8; 4],
    endpoint: Endpoint,
    mut out_rx: tokio::sync::mpsc::Receiver<OutCmd>,
    in_tx: mpsc::Sender<Inbound>,
) {
    let report = |in_tx: &mpsc::Sender<Inbound>, msg: Inbound| {
        let _ = in_tx.send(msg);
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            report(&in_tx, Inbound::Error(format!("tokio runtime: {e}")));
            return;
        }
    };
    runtime.block_on(async move {
        let name = format!("{endpoint}");
        let t = match tokio::time::timeout(
            CONNECT_TIMEOUT,
            connect(&endpoint, Proxy::None, CONNECT_TIMEOUT),
        )
        .await
        {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => return report(&in_tx, Inbound::Error(format!("connect: {e}"))),
            Err(_) => return report(&in_tx, Inbound::Error("connect timeout".to_string())),
        };
        let mut hs = Handshake::new(t, HandshakeConfig::new(magic));
        let info = match hs.start(READ_TIMEOUT).await {
            Ok(info) => info,
            Err(e) => return report(&in_tx, Inbound::Error(format!("handshake: {e}"))),
        };
        report(&in_tx, Inbound::Ready(info.services));
        let mut t = hs.into_inner();

        let mut ping = tokio::time::interval(PING_INTERVAL);
        ping.tick().await; // first tick completes immediately
        let mut ping_nonce = 0u64;

        loop {
            tokio::select! {
                cmd = out_rx.recv() => match cmd {
                    Some(OutCmd::Frame(frame)) => {
                        if t.write_frame(&frame).await.is_err() {
                            return report(&in_tx, Inbound::Error("write failed".to_string()));
                        }
                    }
                    Some(OutCmd::Close) | None => break,
                },
                read = tokio::time::timeout(READ_TIMEOUT, t.read_frame()) => {
                    let raw = match read {
                        Ok(Ok(raw)) => raw,
                        Ok(Err(e)) => return report(&in_tx, Inbound::Error(format!("read: {e}"))),
                        Err(_) => return report(&in_tx, Inbound::Error("read timeout".to_string())),
                    };
                    let frame = match Frame::decode(&raw) {
                        Ok(frame) => frame,
                        Err(e) => return report(&in_tx, Inbound::Error(format!("frame: {e}"))),
                    };
                    let payload = match Payload::decode(&frame.command, &frame.payload) {
                        Ok(payload) => payload,
                        Err(e) => return report(&in_tx, Inbound::Error(format!("payload: {e}"))),
                    };
                    match payload {
                        Payload::MerkleBlock(mb) => {
                            report(&in_tx, Inbound::Msg(ScanMessage::MerkleBlock(mb)));
                        }
                        Payload::Tx(tx) => {
                            report(&in_tx, Inbound::Msg(ScanMessage::Tx(tx)));
                        }
                        Payload::Notfound(invs) => {
                            for inv in invs {
                                report(&in_tx, Inbound::Msg(ScanMessage::NotFound(inv.hash)));
                            }
                        }
                        Payload::Ping(nonce) => {
                            let mut enc = Encoder::new();
                            if Payload::Pong(nonce).encode(&mut enc).is_err() {
                                continue; // malformed — ignore
                            }
                            let Some(frame) = build_frame(magic, "pong", enc.finish()) else {
                                continue;
                            };
                            if !write_or_die(&mut t, frame, &in_tx, "pong").await {
                                return;
                            }
                        }
                        // inv / addr / spork / whatever: a scan peer only
                        // consumes merkleblock, tx and notfound.
                        _ => {}
                    }
                }
                _ = ping.tick() => {
                    ping_nonce += 1;
                    let mut enc = Encoder::new();
                    enc.u64(ping_nonce);
                    let Some(frame) = build_frame(magic, "ping", enc.finish()) else {
                        continue;
                    };
                    if !write_or_die(&mut t, frame, &in_tx, "ping").await {
                        return;
                    }
                }
            }
        }
        // Clean close: nothing to report (the closed channel says it).
        let _ = name;
    });
}

/// Build one outbound frame, `None` when the command name is unknown.
fn build_frame(magic: [u8; 4], command: &str, payload: Vec<u8>) -> Option<Frame> {
    let cmd = Command::new(command).ok()?;
    Frame::new(magic, cmd, payload).ok()
}

/// Write one frame to the peer. On a write failure the reason is reported
/// to the owner and `false` is returned (the session must end).
async fn write_or_die(
    t: &mut Transport,
    frame: Frame,
    in_tx: &mpsc::Sender<Inbound>,
    what: &str,
) -> bool {
    match t.write_frame(&frame).await {
        Ok(()) => true,
        Err(_) => {
            let _ = in_tx.send(Inbound::Error(format!("{what} write failed")));
            false
        }
    }
}

impl ScanPeer for TcpScanPeer {
    fn load_filter(&mut self, filter: &crate::bloom::BloomFilter) -> Result<(), PeerError> {
        if self.dead {
            return Err(self.dead_error());
        }
        // `rl_p2p::FilterLoad` is byte-exact with Core's `CBloomFilter`
        // serialization (var_bytes vData | nHashFuncs u32 LE | nTweak u32
        // LE | nFlags u8, src/bloom.h @458a069) since P3-A4-4F added the
        // trailing `nFlags` byte — send it through the payload codec.
        let load = filter.to_filter_load();
        let mut enc = Encoder::new();
        load.encode(&mut enc)
            .map_err(|e| PeerError::Failed(format!("{}: filterload encode: {e}", self.name)))?;
        self.send_frame("filterload", enc.finish())
    }

    fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), PeerError> {
        if self.dead {
            return Err(self.dead_error());
        }
        let mut invs = Vec::with_capacity(heights.len());
        for &h in heights {
            let Some(hash) = self.heights.get(&h) else {
                return Err(PeerError::Failed(format!(
                    "{}: no block hash for requested height {h}",
                    self.name
                )));
            };
            invs.push(Inv {
                inv_type: InvType::FilteredBlock,
                hash: *hash,
            });
        }
        self.send_getdata(&invs)
    }

    fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), PeerError> {
        if self.dead {
            return Err(self.dead_error());
        }
        let invs: Vec<Inv> = txids
            .iter()
            .map(|&hash| Inv {
                inv_type: InvType::Tx,
                hash,
            })
            .collect();
        self.send_getdata(&invs)
    }

    fn add_elements(&mut self, items: &[Vec<u8>]) -> Result<(), PeerError> {
        if self.dead {
            return Err(self.dead_error());
        }
        let add = FilterAdd {
            items: items.to_vec(),
        };
        let mut enc = Encoder::new();
        add.encode(&mut enc)
            .map_err(|e| PeerError::Failed(format!("{}: filteradd encode: {e}", self.name)))?;
        self.send_frame("filteradd", enc.finish())
    }

    fn next_message(&mut self) -> Option<ScanMessage> {
        match self.inbound.try_recv() {
            Ok(Inbound::Msg(msg)) => Some(msg),
            Ok(Inbound::Ready(_)) => {
                // Handshake result was consumed by `connect`; a second
                // `Ready` cannot happen — mark the peer dead and go
                // quiet.
                self.dead = true;
                None
            }
            Ok(Inbound::Error(reason)) => {
                // The session died — remember why, mark it, go quiet.
                self.last_error = Some(reason);
                self.dead = true;
                None
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.dead = true;
                None
            }
        }
    }

    fn failure_reason(&self) -> Option<String> {
        self.last_error.clone()
    }
}

impl TcpScanPeer {
    /// A `PeerError` naming the dead session and, when the worker
    /// reported one, its last error text (the real reason).
    fn dead_error(&self) -> PeerError {
        let detail = match &self.last_error {
            Some(r) => format!(", last error: {r}"),
            None => String::new(),
        };
        PeerError::Failed(format!("{}: peer disconnected{detail}", self.name))
    }

    /// Encode a `getdata` for these invs and queue it for the worker.
    fn send_getdata(&mut self, invs: &[Inv]) -> Result<(), PeerError> {
        let mut enc = Encoder::new();
        Payload::GetData(invs.to_vec())
            .encode(&mut enc)
            .map_err(|e| PeerError::Failed(format!("{}: getdata encode: {e}", self.name)))?;
        self.send_frame("getdata", enc.finish())
    }

    /// Queue one outbound frame on the worker command channel.
    fn send_frame(&mut self, command: &str, payload: Vec<u8>) -> Result<(), PeerError> {
        let Some(frame) = build_frame(self.magic, command, payload) else {
            return Err(PeerError::Failed(format!(
                "{}: unknown command `{command}`",
                self.name
            )));
        };
        self.out
            .as_ref()
            .map(|out| out.try_send(OutCmd::Frame(frame)))
            .transpose()
            .map_err(|e: tokio::sync::mpsc::error::TrySendError<OutCmd>| {
                self.dead = true;
                PeerError::Failed(format!("{}: worker gone: {e}", self.name))
            })?;
        Ok(())
    }
}

/// Fetch the full header chain (genesis through tip) from one node over a
/// single P2P session: `getdata` the genesis block (first 80 bytes = its
/// header), then `getheaders` in 2,000-header pages until the node goes
/// quiet (PLAN §5.4 fetch shape; see [`crate::sync::fetch`]).
pub fn fetch_headers(
    magic: [u8; 4],
    endpoint: Endpoint,
    genesis: Hash256,
) -> Result<Vec<BlockHeader>, PeerError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| PeerError::Failed(format!("tokio runtime: {e}")))?;
    runtime.block_on(fetch_headers_async(magic, endpoint, genesis))
}

async fn fetch_headers_async(
    magic: [u8; 4],
    endpoint: Endpoint,
    genesis: Hash256,
) -> Result<Vec<BlockHeader>, PeerError> {
    let name = format!("{endpoint}");
    let t = match tokio::time::timeout(
        CONNECT_TIMEOUT,
        connect(&endpoint, Proxy::None, CONNECT_TIMEOUT),
    )
    .await
    {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => return Err(PeerError::Failed(format!("{name}: connect: {e}"))),
        Err(_) => return Err(PeerError::Failed(format!("{name}: connect timeout"))),
    };
    let mut hs = Handshake::new(t, HandshakeConfig::new(magic));
    let _info = hs
        .start(READ_TIMEOUT)
        .await
        .map_err(|e| PeerError::Failed(format!("{name}: handshake: {e}")))?;
    let mut t = hs.into_inner();

    // Page 0: the genesis block itself (a full `block` reply; the first
    // 80 bytes decode as its header).
    let genesis_header = fetch_genesis_header(&mut t, magic, &name, genesis).await?;
    let mut headers = vec![genesis_header];

    // Pages 1..N: getheaders with the single-cursor locator (PLAN §4.6),
    // stopping when the node has nothing further.
    let mut cursor = headers[0].hash();
    loop {
        let req = GetHeaders {
            start_height: (headers.len() - 1) as u32,
            block_locator: vec![cursor],
            hash_stop: Hash256::ZERO,
        };
        let mut enc = Encoder::new();
        req.encode(&mut enc)
            .map_err(|e| PeerError::Failed(format!("{name}: getheaders encode: {e}")))?;
        let Some(frame) = build_frame(magic, "getheaders", enc.finish()) else {
            return Err(PeerError::Failed(format!("{name}: unknown command")));
        };
        t.write_frame(&frame)
            .await
            .map_err(|e| PeerError::Failed(format!("{name}: getheaders write: {e}")))?;

        let mut got = Vec::new();
        let mut page_done = false;
        while !page_done {
            let raw = tokio::time::timeout(READ_TIMEOUT, t.read_frame())
                .await
                .map_err(|_| PeerError::Failed(format!("{name}: getheaders read timeout")))?
                .map_err(|e| PeerError::Failed(format!("{name}: getheaders read: {e}")))?;
            let frame = Frame::decode(&raw)
                .map_err(|e| PeerError::Failed(format!("{name}: frame: {e}")))?;
            let payload = Payload::decode(&frame.command, &frame.payload)
                .map_err(|e| PeerError::Failed(format!("{name}: payload: {e}")))?;
            match payload {
                // A headers page: Core caps a reply at 2,000, so a full
                // page may have a follow-up; a short one is the tip.
                Payload::Headers(hs) => {
                    got.extend(hs);
                    page_done = true;
                }
                Payload::Ping(nonce) => {
                    let mut enc = Encoder::new();
                    if Payload::Pong(nonce).encode(&mut enc).is_ok()
                        && let Some(frame) = build_frame(magic, "pong", enc.finish())
                    {
                        t.write_frame(&frame)
                            .await
                            .map_err(|e| PeerError::Failed(format!("{name}: pong write: {e}")))?;
                    }
                }
                Payload::Reject(_) => {
                    return Err(PeerError::Failed(format!(
                        "{name}: peer rejected getheaders"
                    )));
                }
                _ => {}
            }
        }
        let Some(last) = got.last() else {
            break; // empty page: tip reached
        };
        cursor = last.hash();
        headers.extend(got);
    }
    Ok(headers)
}

/// `getdata` the genesis block and parse its first 80 bytes as a header.
async fn fetch_genesis_header(
    t: &mut Transport,
    magic: [u8; 4],
    name: &str,
    genesis: Hash256,
) -> Result<BlockHeader, PeerError> {
    let invs = vec![Inv {
        inv_type: InvType::Block,
        hash: genesis,
    }];
    let mut enc = Encoder::new();
    Payload::GetData(invs)
        .encode(&mut enc)
        .map_err(|e| PeerError::Failed(format!("{name}: getdata encode: {e}")))?;
    let Some(frame) = build_frame(magic, "getdata", enc.finish()) else {
        return Err(PeerError::Failed(format!("{name}: unknown command")));
    };
    t.write_frame(&frame)
        .await
        .map_err(|e| PeerError::Failed(format!("{name}: getdata write: {e}")))?;

    loop {
        let raw = tokio::time::timeout(READ_TIMEOUT, t.read_frame())
            .await
            .map_err(|_| PeerError::Failed(format!("{name}: genesis read timeout")))?
            .map_err(|e| PeerError::Failed(format!("{name}: genesis read: {e}")))?;
        let frame =
            Frame::decode(&raw).map_err(|e| PeerError::Failed(format!("{name}: frame: {e}")))?;
        if frame.command.as_str() == "block" {
            // A full block reply: the first 80 bytes are the header.
            if frame.payload.len() < 80 {
                return Err(PeerError::Failed(format!(
                    "{name}: genesis block reply too short ({} bytes)",
                    frame.payload.len()
                )));
            }
            let mut dec = Decoder::new(&frame.payload);
            return BlockHeader::decode(&mut dec)
                .map_err(|e| PeerError::Failed(format!("{name}: genesis header: {e}")));
        }
        if frame.command.as_str() == "reject" {
            return Err(PeerError::Failed(format!(
                "{name}: peer rejected genesis getdata"
            )));
        }
        // pong / inv / anything else: keep reading.
    }
}
