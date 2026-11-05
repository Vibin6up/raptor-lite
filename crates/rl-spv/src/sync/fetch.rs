//! Segment fetching over A1's transport (P2-A5-1).
//!
//! [`TcpSegmentFetcher`] implements the driver's [`SegmentFetcher`](crate::sync::driver::SegmentFetcher)
//! seam on top of A1's `connect` + `Handshake` + framing:
//!
//! * **`getheaders`** — the driver's locator is a single cursor hash (the
//!   parent hash of the next header to fetch, per PLAN §4.6: "getheaders
//!   locator = segment start"); the live side's fork probe (P3-B4-10)
//!   reuses the same round-trip with a multi-hash locator. A reply
//!   carries up to [`MAX_HEADERS_RESULTS`] (2000) headers — Core's
//!   `MAX_HEADERS_RESULTS`, spec 10.
//! * **`getdata`** — one block by hash; the first 80 bytes of the `block`
//!   reply are the header (used for the cold-start base checkpoint header).
//!
//! Every wire byte is counted (sent frames + received frames) so
//! `sync_probe` can report `bytes`.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rl_p2p::cmd::{Command, names};
use rl_p2p::discovery::{GetHeaders, Inv, InvType};
use rl_p2p::framing::Frame;
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::{Handshake, HandshakeConfig};
use rl_p2p::peer::transport::{Endpoint, Proxy, Transport, connect};
use rl_primitives::block::{Block, BlockHash, BlockHeader};
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};

use crate::sync::driver::{SegmentFetcher, SyncError};

/// Core's `MAX_HEADERS_RESULTS` — max headers in one `getheaders` reply
/// (spec 10).
pub const MAX_HEADERS_RESULTS: usize = 2000;

/// TCP implementation of [`SegmentFetcher`]: one fresh connection +
/// handshake per fetch call (keeps the driver's rotation simple: a peer that
/// dies mid-segment costs one reconnect, not a wedged session).
pub struct TcpSegmentFetcher {
    magic: [u8; 4],
    /// Optional SOCKS5 proxy (`None` = direct).
    socks5: Option<std::net::SocketAddr>,
    connect_timeout: Duration,
    read_timeout: Duration,
    bytes: AtomicU64,
}

impl fmt::Debug for TcpSegmentFetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpSegmentFetcher")
            .field("magic", &format!("{:02x?}", self.magic))
            .field("socks5", &self.socks5)
            .finish()
    }
}

impl TcpSegmentFetcher {
    /// Direct-connection fetcher for `magic` (10 s connect / 30 s read
    /// timeouts).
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
    pub fn bytes_fetched(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    fn note(&self, n: usize) {
        self.bytes.fetch_add(n as u64, Ordering::Relaxed);
    }

    fn ep_str(ep: &Endpoint) -> String {
        format!("{}:{}", ep.host, ep.port)
    }

    /// Connect + handshake one peer.
    async fn open(&self, ep: &Endpoint) -> Result<Transport, SyncError> {
        let proxy = self.socks5.map(Proxy::Socks5).unwrap_or(Proxy::None);
        let t = connect(ep, proxy, self.connect_timeout)
            .await
            .map_err(|e| SyncError::Connect {
                endpoint: Self::ep_str(ep),
                reason: e.to_string(),
            })?;
        let mut hs = Handshake::new(t, HandshakeConfig::new(self.magic));
        let _info = hs
            .start(self.read_timeout)
            .await
            .map_err(|e| SyncError::Handshake {
                endpoint: Self::ep_str(ep),
                reason: e.to_string(),
            })?;
        Ok(hs.into_inner())
    }

    /// Connect + handshake one peer and return its announced starting
    /// height — the input to tip agreement (a `PeerTip`'s `height`).
    /// `None` when the peer did not announce a height.
    pub async fn probe_tip(&self, ep: &Endpoint) -> Result<Option<u64>, SyncError> {
        let proxy = self.socks5.map(Proxy::Socks5).unwrap_or(Proxy::None);
        let t = connect(ep, proxy, self.connect_timeout)
            .await
            .map_err(|e| SyncError::Connect {
                endpoint: Self::ep_str(ep),
                reason: e.to_string(),
            })?;
        let mut hs = Handshake::new(t, HandshakeConfig::new(self.magic));
        let info = hs
            .start(self.read_timeout)
            .await
            .map_err(|e| SyncError::Handshake {
                endpoint: Self::ep_str(ep),
                reason: e.to_string(),
            })?;
        Ok(info.starting_height.map(|h| h.max(0) as u64))
    }

    /// P3-B4-10 fork probe (PLAN §5.10): one `getheaders` round-trip with
    /// a multi-hash `locator` over a fresh connection; returns the peer's
    /// reply verbatim. An EMPTY reply means the peer's active chain
    /// shares none of the locator hashes (Core `FindForkInGlobalIndex` →
    /// nullptr → empty `headers` message, net_processing.cpp:3037–3042) —
    /// which is exactly what `invalidateblock` looks like to a wallet
    /// that stored the invalidated tip.
    pub async fn probe_headers(
        &self,
        ep: &Endpoint,
        locator: &[BlockHash],
        start_height: u64,
    ) -> Result<Vec<BlockHeader>, SyncError> {
        self.headers_roundtrip(ep, locator, start_height, BlockHash::ZERO)
            .await
    }

    /// One `getheaders` round-trip: send (locator, stop = `hash_stop`),
    /// read frames until the `headers` reply arrives, and decode its
    /// payload. Other traffic (pings, rejects) is handled: a `reject` is
    /// an error, anything else is skipped.
    async fn headers_roundtrip(
        &self,
        ep: &Endpoint,
        locator: &[BlockHash],
        start_height: u64,
        hash_stop: BlockHash,
    ) -> Result<Vec<BlockHeader>, SyncError> {
        let mut t = self.open(ep).await?;

        // The locator (and segment stop) are stored (internal/wire-order)
        // hashes — exactly the bytes Core's locator/stop fields carry, so
        // the encoder passes them through as-is (no reversal at this
        // boundary since P2-BO-2).
        let req = GetHeaders {
            start_height: start_height as u32,
            block_locator: locator.to_vec(),
            hash_stop,
        };
        let mut enc = Encoder::new();
        req.encode(&mut enc).map_err(|e| SyncError::GetHeaders {
            endpoint: Self::ep_str(ep),
            reason: format!("encode getheaders: {e}"),
        })?;
        let payload = enc.finish();
        let cmd = Command::new("getheaders").map_err(|e| SyncError::GetHeaders {
            endpoint: Self::ep_str(ep),
            reason: format!("command: {e}"),
        })?;
        let frame = Frame::new(self.magic, cmd, payload.clone())?;
        self.note(4 + cmd.as_str().len() + payload.len());
        tokio::time::timeout(self.read_timeout, t.write_frame(&frame))
            .await
            .map_err(|_| SyncError::GetHeaders {
                endpoint: Self::ep_str(ep),
                reason: "write timeout".to_string(),
            })?
            .map_err(|e| SyncError::GetHeaders {
                endpoint: Self::ep_str(ep),
                reason: format!("write: {e}"),
            })?;

        let hdrs_cmd = Command::new("headers").map_err(|e| SyncError::GetHeaders {
            endpoint: Self::ep_str(ep),
            reason: format!("command: {e}"),
        })?;
        let reject_cmd = Command::new("reject").map_err(|e| SyncError::GetHeaders {
            endpoint: Self::ep_str(ep),
            reason: format!("command: {e}"),
        })?;
        loop {
            let raw = tokio::time::timeout(self.read_timeout, t.read_frame())
                .await
                .map_err(|_| SyncError::GetHeaders {
                    endpoint: Self::ep_str(ep),
                    reason: "read timeout".to_string(),
                })?
                .map_err(|e| SyncError::GetHeaders {
                    endpoint: Self::ep_str(ep),
                    reason: format!("read: {e}"),
                })?;
            self.note(raw.len());
            let f = Frame::decode(&raw).map_err(|e| SyncError::GetHeaders {
                endpoint: Self::ep_str(ep),
                reason: format!("frame decode: {e}"),
            })?;
            if f.command == hdrs_cmd {
                let p =
                    Payload::decode(&f.command, &f.payload).map_err(|e| SyncError::GetHeaders {
                        endpoint: Self::ep_str(ep),
                        reason: format!("headers payload: {e}"),
                    })?;
                return match p {
                    Payload::Headers(hs) => Ok(hs),
                    _ => Err(SyncError::GetHeaders {
                        endpoint: Self::ep_str(ep),
                        reason: "non-headers payload".to_string(),
                    }),
                };
            }
            if f.command == reject_cmd {
                return Err(SyncError::GetHeaders {
                    endpoint: Self::ep_str(ep),
                    reason: "peer sent reject".to_string(),
                });
            }
            // Ping / version / whatever: keep reading for the reply.
        }
    }

    /// One `getdata` round-trip for a single block hash: write the
    /// `getdata` frame, read frames until a `block` reply (or a `reject`),
    /// and hand back the reply payload — the full serialized block from a
    /// peer without a loaded filter. Both [`fetch_block`] (header-only
    /// consumer) and [`fetch_full_block`] (full-block consumer) share this.
    async fn fetch_raw_block(&self, ep: &Endpoint, hash: BlockHash) -> Result<Vec<u8>, SyncError> {
        let mut t = self.open(ep).await?;

        // Wire boundary (A5-1-ER F1): since P2-BO-2 the driver keeps stored
        // (internal/wire-order) hashes, so the encoder passes the bytes
        // through as-is — the wire already carries what we hold.
        let invs = vec![Inv {
            inv_type: InvType::Block,
            hash,
        }];
        let mut enc = Encoder::new();
        Payload::GetData(invs)
            .encode(&mut enc)
            .map_err(|e| SyncError::FetchBlock {
                hash: format!("{hash}"),
                reason: format!("encode getdata: {e}"),
            })?;
        let payload = enc.finish();
        let cmd = Command::new("getdata").map_err(|e| SyncError::FetchBlock {
            hash: format!("{hash}"),
            reason: format!("command: {e}"),
        })?;
        let frame = Frame::new(self.magic, cmd, payload.clone())?;
        self.note(4 + cmd.as_str().len() + payload.len());
        tokio::time::timeout(self.read_timeout, t.write_frame(&frame))
            .await
            .map_err(|_| SyncError::FetchBlock {
                hash: format!("{hash}"),
                reason: "write timeout".to_string(),
            })?
            .map_err(|e| SyncError::FetchBlock {
                hash: format!("{hash}"),
                reason: format!("write: {e}"),
            })?;

        let block_cmd = Command::new("block").map_err(|e| SyncError::FetchBlock {
            hash: format!("{hash}"),
            reason: format!("command: {e}"),
        })?;
        let reject_cmd = Command::new("reject").map_err(|e| SyncError::FetchBlock {
            hash: format!("{hash}"),
            reason: format!("command: {e}"),
        })?;
        loop {
            let raw = tokio::time::timeout(self.read_timeout, t.read_frame())
                .await
                .map_err(|_| SyncError::FetchBlock {
                    hash: format!("{hash}"),
                    reason: "read timeout".to_string(),
                })?
                .map_err(|e| SyncError::FetchBlock {
                    hash: format!("{hash}"),
                    reason: format!("read: {e}"),
                })?;
            self.note(raw.len());
            let f = Frame::decode(&raw).map_err(|e| SyncError::FetchBlock {
                hash: format!("{hash}"),
                reason: format!("frame decode: {e}"),
            })?;
            if f.command == block_cmd {
                return Ok(f.payload);
            }
            if f.command == reject_cmd {
                return Err(SyncError::FetchBlock {
                    hash: format!("{hash}"),
                    reason: "peer sent reject".to_string(),
                });
            }
        }
    }

    /// One `getdata` round-trip for a single block; returns the first 80
    /// bytes parsed as a [`BlockHeader`].
    async fn fetch_block(&self, ep: &Endpoint, hash: BlockHash) -> Result<BlockHeader, SyncError> {
        let payload = self.fetch_raw_block(ep, hash).await?;
        if payload.len() < 80 {
            return Err(SyncError::FetchBlock {
                hash: format!("{hash}"),
                reason: format!("block reply too short ({} bytes)", payload.len()),
            });
        }
        let mut dec = Decoder::new(&payload);
        BlockHeader::decode(&mut dec).map_err(|e| SyncError::FetchBlock {
            hash: format!("{hash}"),
            reason: format!("header decode: {e}"),
        })
    }

    /// One `getdata` round-trip for a FULL block (P4-B1-F4 decision 4): the
    /// same request as `fetch_block` (header-only reply), but the reply must
    /// decode as a
    /// complete [`Block`] (header + every tx, Core `CBlock` serialization —
    /// `Block::decode` rejects trailing bytes and a zero tx count) and its
    /// header must hash to the requested `hash`.
    ///
    /// This is the fetch a filtered block cannot be: a peer with a loaded
    /// filter answers a `getdata` of a block with a `merkleblock` that never
    /// carries a v3 type-6..10 tx (`RawTx::hidden_from_filtered_blocks`),
    /// while a plain `block` reply carries everything. The caller proves the
    /// block against a stored header with
    /// [`rl_primitives::block::verify_full_block`].
    pub async fn fetch_full_block(
        &self,
        ep: &Endpoint,
        hash: BlockHash,
    ) -> Result<Block, SyncError> {
        let payload = self.fetch_raw_block(ep, hash).await?;
        if payload.len() < 80 {
            return Err(SyncError::FetchBlock {
                hash: format!("{hash}"),
                reason: format!("block reply too short ({} bytes)", payload.len()),
            });
        }
        let mut dec = Decoder::new(&payload);
        let block = Block::decode(&mut dec).map_err(|e| SyncError::FetchBlock {
            hash: format!("{hash}"),
            reason: format!("block decode: {e}"),
        })?;
        if block.header.hash() != hash {
            return Err(SyncError::FetchBlock {
                hash: format!("{hash}"),
                reason: format!(
                    "replied header {} does not hash to the requested block hash",
                    block.header.hash().to_display_hex()
                ),
            });
        }
        Ok(block)
    }

    /// P4-B1-F8: full blocks in batches over one connection.
    ///
    /// One connect + handshake, then ONE `getdata` carrying a block inv for
    /// every requested hash (no `filterload` — a plain block reply is what
    /// makes this fetch possible, same as [`Self::fetch_full_block`]).
    ///
    /// Replies are matched by HEADER HASH, not order: a `block` frame whose
    /// decoded header does not hash to a requested hash is refused (ignored),
    /// a `notfound` fails only the hash it names, a `ping` is answered with a
    /// `pong`, and every other frame is skipped whole. Each served block gets
    /// the same checks as [`Self::fetch_full_block`] (full `Block` decode,
    /// header hashes to the requested hash). If the connection drops (or the
    /// peer goes silent past the read timeout, or sends a `reject`), ONLY
    /// the hashes not yet received fail — the ones already served stay `Ok`.
    ///
    /// More than `FULL_BLOCK_BATCH` (16) hashes costs one connection per 16
    /// (the caller chunks; the batch itself never exceeds one getdata).
    /// Result order matches input order.
    pub async fn fetch_full_blocks(
        &self,
        ep: &Endpoint,
        hashes: &[BlockHash],
    ) -> Vec<Result<Block, SyncError>> {
        let mut out = Vec::with_capacity(hashes.len());
        for chunk in hashes.chunks(FULL_BLOCK_BATCH) {
            out.extend(self.fetch_full_block_batch(ep, chunk).await);
        }
        out
    }
}

/// P4-B1-F8: how many full blocks ONE `getdata` / ONE connection carries —
/// the batch size [`TcpSegmentFetcher::fetch_full_blocks`] chunks its input
/// into (Core's `MaxBlockSize`-sized replies make 16 a safe single-flight
/// batch; see the card's mainnet measurement in `full_block_probe`).
pub const FULL_BLOCK_BATCH: usize = 16;

impl TcpSegmentFetcher {
    /// One batch: one connection, one `getdata`, then a read loop until
    /// every hash is resolved (served, `notfound`, or failed) or the
    /// connection ends. Per-hash results keep the input order.
    async fn fetch_full_block_batch(
        &self,
        ep: &Endpoint,
        hashes: &[BlockHash],
    ) -> Vec<Result<Block, SyncError>> {
        let n = hashes.len();
        let mut got: Vec<Option<Block>> = vec![None; n];
        let mut failed: Vec<Option<SyncError>> = (0..n).map(|_| None).collect();

        let mut t = match self.open(ep).await {
            Ok(t) => t,
            Err(e) => return settle_batch(hashes, &mut got, &mut failed, format!("open: {e}")),
        };

        // One getdata for the whole batch (same wire form as
        // `fetch_raw_block`, several invs).
        let invs: Vec<Inv> = hashes
            .iter()
            .map(|&h| Inv {
                inv_type: InvType::Block,
                hash: h,
            })
            .collect();
        let mut enc = Encoder::new();
        if let Err(e) = Payload::GetData(invs).encode(&mut enc) {
            return settle_batch(
                hashes,
                &mut got,
                &mut failed,
                format!("encode getdata: {e}"),
            );
        }
        let payload = enc.finish();
        let cmd = match Command::new(names::GETDATA) {
            Ok(c) => c,
            Err(e) => return settle_batch(hashes, &mut got, &mut failed, format!("command: {e}")),
        };
        let frame = match Frame::new(self.magic, cmd, payload.clone()) {
            Ok(f) => f,
            Err(e) => return settle_batch(hashes, &mut got, &mut failed, format!("frame: {e}")),
        };
        self.note(4 + cmd.as_str().len() + payload.len());
        match tokio::time::timeout(self.read_timeout, t.write_frame(&frame)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return settle_batch(hashes, &mut got, &mut failed, format!("write: {e}"));
            }
            Err(_) => {
                return settle_batch(hashes, &mut got, &mut failed, "write timeout".to_string());
            }
        }

        loop {
            if got
                .iter()
                .zip(failed.iter())
                .all(|(g, f)| g.is_some() || f.is_some())
            {
                break;
            }
            match tokio::time::timeout(self.read_timeout, t.read_frame()).await {
                Ok(Ok(raw)) => {
                    self.note(raw.len());
                    let f = match Frame::decode(&raw) {
                        Ok(f) => f,
                        Err(e) => {
                            return settle_batch(
                                hashes,
                                &mut got,
                                &mut failed,
                                format!("frame decode: {e}"),
                            );
                        }
                    };
                    match f.command.as_str() {
                        // `block` — the names module has no const for it,
                        // same as `fetch_raw_block`'s literals.
                        "block" => {
                            // Same checks as `fetch_full_block`, but the
                            // reply is matched against EVERY requested
                            // hash by its header hash — a reply that
                            // matches none is refused, not fatal.
                            if f.payload.len() < 80 {
                                continue; // undecodable — refuse, keep waiting
                            }
                            let block = match Block::decode(&mut Decoder::new(&f.payload)) {
                                Ok(b) => b,
                                Err(_) => continue, // refuse
                            };
                            let hh = block.header.hash();
                            for i in 0..n {
                                if hashes[i] == hh && got[i].is_none() && failed[i].is_none() {
                                    got[i] = Some(block.clone());
                                }
                            }
                        }
                        names::NOTFOUND => {
                            // Core answers a getdata it cannot serve with a
                            // notfound naming the inv: it fails ONLY those
                            // hashes (the rest of the batch still arrives).
                            if let Ok(Payload::Notfound(invs)) =
                                Payload::decode(&f.command, &f.payload)
                            {
                                for inv in invs {
                                    for i in 0..n {
                                        if hashes[i] == inv.hash
                                            && got[i].is_none()
                                            && failed[i].is_none()
                                        {
                                            failed[i] = Some(SyncError::FetchBlock {
                                                hash: format!("{}", inv.hash),
                                                reason: "peer reported notfound".to_string(),
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        names::PING => {
                            // Keep the session alive; a dead write means the
                            // connection is gone — settle the rest.
                            if let Ok(Payload::Ping(nonce)) =
                                Payload::decode(&f.command, &f.payload)
                            {
                                let mut enc = Encoder::new();
                                let pong = match (
                                    Payload::Pong(nonce).encode(&mut enc),
                                    Command::new(names::PONG),
                                ) {
                                    (Ok(()), Ok(cmd)) => {
                                        match Frame::new(self.magic, cmd, enc.finish()) {
                                            Ok(f) => f,
                                            Err(_) => continue, // refuse — skip
                                        }
                                    }
                                    _ => continue,
                                };
                                match t.write_frame(&pong).await {
                                    Ok(()) => {}
                                    Err(e) => {
                                        return settle_batch(
                                            hashes,
                                            &mut got,
                                            &mut failed,
                                            format!("write pong: {e}"),
                                        );
                                    }
                                }
                            }
                        }
                        // A reject of the batch is not a per-hash answer —
                        // the peer refuses to serve; the remaining hashes
                        // fail (the caller retries them elsewhere).
                        names::REJECT => {
                            return settle_batch(
                                hashes,
                                &mut got,
                                &mut failed,
                                "peer sent reject".to_string(),
                            );
                        }
                        // addr / spork / LLMQ traffic: skip whole.
                        _ => {}
                    }
                }
                Ok(Err(e)) => {
                    return settle_batch(hashes, &mut got, &mut failed, format!("read: {e}"));
                }
                Err(_) => {
                    return settle_batch(hashes, &mut got, &mut failed, "read timeout".to_string());
                }
            }
        }
        // Everything resolved: `reason` is never used on this path.
        settle_batch(
            hashes,
            &mut got,
            &mut failed,
            "block not received (unreachable)".to_string(),
        )
    }
}

/// Finish a batch whose connection ended before every hash was answered:
/// keep what was already served, report each `notfound`ed hash, and fail
/// everything else with `reason`. Per-hash results keep the input order.
fn settle_batch(
    hashes: &[BlockHash],
    got: &mut [Option<Block>],
    failed: &mut [Option<SyncError>],
    reason: String,
) -> Vec<Result<Block, SyncError>> {
    (0..hashes.len())
        .map(|i| match (got[i].take(), failed[i].take()) {
            (Some(b), _) => Ok(b),
            (None, Some(e)) => Err(e),
            (None, None) => Err(SyncError::FetchBlock {
                hash: format!("{}", hashes[i]),
                reason: reason.clone(),
            }),
        })
        .collect()
}

impl SegmentFetcher for TcpSegmentFetcher {
    fn fetch_headers<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        locator: BlockHash,
        start_height: u64,
        max: usize,
        stop: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BlockHeader>, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        Box::pin(async move {
            let mut out: Vec<BlockHeader> = Vec::new();
            let mut cursor = locator;
            let mut height = start_height;
            while out.len() < max {
                let batch = self
                    .headers_roundtrip(endpoint, std::slice::from_ref(&cursor), height, stop)
                    .await?;
                let Some(last) = batch.last() else {
                    // Peer has nothing beyond our cursor (or ignored the
                    // locator): it is behind, try the next peer.
                    break;
                };
                cursor = last.hash();
                height += batch.len() as u64;
                out.extend(batch);
            }
            Ok(out)
        })
    }

    fn fetch_block_header<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        hash: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<BlockHeader, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        Box::pin(async move { self.fetch_block(endpoint, hash).await })
    }

    fn bytes_fetched(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }
}
