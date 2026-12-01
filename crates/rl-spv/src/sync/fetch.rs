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

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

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

/// P6-X116: how long [`TcpSegmentFetcher::fetch_full_blocks`] leaves a peer
/// alone after its connect or handshake failed (unless it runs out of other
/// peers).
const DEAD_PEER_REST: Duration = Duration::from_secs(600);

/// P6-X116: where a peer not asked yet sorts among the timed ones.
const UNTRIED_CHUNK: Duration = Duration::from_secs(2);

/// P7-S5: a hash whose peer has brought no block for this long is asked of
/// one more peer that has nothing else to do.
const HEDGE_AFTER: Duration = Duration::from_secs(3);

/// P7-S5: the same while that peer has not even shaken hands (a direct
/// connection: one of the first peers asked is often a dead one).
const HEDGE_UNOPENED: Duration = Duration::from_millis(700);

/// P7-S5: the most peers one hash is asked of at the same time.
const HEDGE_PEERS: usize = 4;

/// P7-S5: how often a lane with nothing to do looks again.
const HEDGE_POLL: Duration = Duration::from_millis(100);

/// P6-X116: what the last full-block lane to a peer found.
#[derive(Clone, Copy)]
enum PeerNote {
    /// Its connect or handshake failed at this time.
    Failed(Instant),
    /// It opened: from the lane's start to the end of its first chunk
    /// (`Duration::MAX`: it served none of it).
    FirstChunk(Duration),
}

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
    /// [`DEAD_PEER_REST`] (shorter in tests).
    dead_rest: Duration,
    /// [`HEDGE_AFTER`] (shorter in tests).
    hedge_after: Duration,
    /// P6-X116: the notes on the peers of the `fetch_full_blocks` calls so
    /// far, one per `host:port`. Never locked across an await.
    peers: Mutex<HashMap<String, PeerNote>>,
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
            dead_rest: DEAD_PEER_REST,
            hedge_after: HEDGE_AFTER,
            peers: Mutex::default(),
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

    /// Set how long a full-block peer that failed to open rests (10 min).
    pub fn with_dead_peer_rest(mut self, t: Duration) -> Self {
        self.dead_rest = t;
        self
    }

    /// Set how long a full-block peer may bring nothing before its hashes
    /// are asked of another one too (3 s).
    pub fn with_hedge_after(mut self, t: Duration) -> Self {
        self.hedge_after = t;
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

    fn notes(&self) -> MutexGuard<'_, HashMap<String, PeerNote>> {
        self.peers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// P6-X116: the order to ask `endpoints` for full blocks in (indices),
    /// as `(peers to ask now, resting peers)`: the peers that served fastest
    /// last time, then the ones not asked yet, then the ones that served
    /// nothing or have just ended their rest.
    pub fn full_block_peers(&self, endpoints: &[Endpoint]) -> (Vec<usize>, Vec<usize>) {
        let notes = self.notes();
        let mut now: Vec<(Duration, usize)> = Vec::new();
        let mut resting: Vec<usize> = Vec::new();
        for (li, ep) in endpoints.iter().enumerate() {
            match notes.get(&Self::ep_str(ep)) {
                Some(PeerNote::Failed(at)) if at.elapsed() < self.dead_rest => resting.push(li),
                Some(PeerNote::Failed(_)) => now.push((Duration::MAX, li)),
                Some(PeerNote::FirstChunk(t)) => now.push((*t, li)),
                None => now.push((UNTRIED_CHUNK, li)),
            }
        }
        now.sort();
        (now.into_iter().map(|(_, li)| li).collect(), resting)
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
    /// P6-F014b (finding 014, items 3-4): fetch a list of full blocks
    /// CONCURRENTLY across the given peers. Every peer's lane runs at the
    /// same time and takes its next chunk of `FULL_BLOCK_BATCH` (16 —
    /// still one `getdata` per chunk) from one shared queue (P6-X116), so
    /// a fast peer takes more and a slow one holds one chunk. Each lane
    /// keeps ONE connection open and reuses it across its consecutive
    /// chunks (re-opening only after the connection dies) — the per-chunk
    /// handshake cost of the old serial fetch is gone.
    ///
    /// P6-X116: a peer whose connect or handshake failed rests for
    /// `DEAD_PEER_REST` across calls: it is asked only for the hashes no
    /// other peer served (all peers resting: all are asked).
    ///
    /// Every served block went through the same checks as
    /// [`Self::fetch_full_block`] (full `Block` decode, header hashes to
    /// the requested hash): a block a peer cannot produce is refused and
    /// the hash is retried against another peer in the next round, and a
    /// failure reason names the peer that produced it. Each hash is tried
    /// at most once per peer, and with every peer that opens before it is
    /// given up, so the fetch always ends.
    ///
    /// P7-S5: a silent peer does not hold the call. When its hashes have
    /// brought no block for `hedge_after` (3 s; 0.7 s while it has not shaken
    /// hands), a lane with nothing left to do asks for them too; the first
    /// answer counts, and the call ends when every hash is answered, without
    /// waiting for the silent peer (which rests then, as after a failed
    /// connect).
    ///
    /// `deadline` (the sync's own, P4-B1-F10 decision 3) is enforced
    /// here: checked before each round and before each chunk's `getdata`,
    /// with read timeouts clamped to what remains. Once it passes, the
    /// not-yet-served hashes fail and the fetch returns what it already
    /// served — the caller books the partial result and replans the rest.
    /// Result order matches input order; an empty `endpoints` or `hashes`
    /// opens no connection.
    pub async fn fetch_full_blocks(
        &self,
        endpoints: &[Endpoint],
        hashes: &[BlockHash],
        deadline: Option<Instant>,
    ) -> Vec<Result<Block, SyncError>> {
        let n = hashes.len();
        if n == 0 {
            return Vec::new();
        }
        if endpoints.is_empty() {
            return (0..n)
                .map(|i| Err(Self::fetch_err(&hashes[i], "no endpoints wired")))
                .collect();
        }
        let mut settled: Vec<Option<Result<Block, SyncError>>> = (0..n).map(|_| None).collect();
        // Per hash: which peer tried it last, and with what detail.
        let mut last_ep: Vec<Option<String>> = vec![None; n];
        let mut last_detail: Vec<Option<String>> = vec![None; n];
        // Per hash: the peers it was tried on.
        let mut tried: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut pending: Vec<usize> = (0..n).collect();
        let (mut now, mut resting) = self.full_block_peers(endpoints);

        while !pending.is_empty() && !matches!(deadline, Some(d) if Instant::now() >= d) {
            // The peers that can still be asked for something; the resting
            // ones only once the others are used up.
            now.retain(|li| pending.iter().any(|&i| !tried[i].contains(li)));
            if now.is_empty() {
                now = std::mem::take(&mut resting);
            }
            if now.is_empty() {
                break; // every hash already tried every peer
            }
            let queue = RoundQueue {
                work: Mutex::new(RoundWork {
                    left: pending.clone(),
                    ..RoundWork::default()
                }),
                tried: &tried,
                hedge_after: self.hedge_after,
                hedge_unopened: match self.socks5 {
                    None => self.hedge_after.min(HEDGE_UNOPENED),
                    Some(_) => self.hedge_after,
                },
            };
            let futs = now
                .iter()
                .map(|&li| {
                    Box::pin(self.lane(li, &endpoints[li], &queue, hashes, deadline))
                        as Pin<Box<dyn Future<Output = LaneEnd> + Send + '_>>
                })
                .collect();
            let ends = PeerJoin::new(futs, now.clone(), &queue).await;
            let work = queue.work.into_inner();
            let work = work.unwrap_or_else(PoisonError::into_inner);
            for (li, end) in &ends {
                if !end.opened && end.asked {
                    now.retain(|p| p != li); // the peer never answered a connect
                }
            }
            // P7-S5: the lanes that were cut off with hashes others brought.
            for li in work.outrun {
                if ends.iter().any(|(done, _)| *done == li) {
                    continue;
                }
                let opened = work.opened.contains(&li);
                if !opened {
                    now.retain(|p| *p != li);
                }
                // Through a proxy a slow connect says little about the peer.
                let note = if opened || self.socks5.is_some() {
                    PeerNote::FirstChunk(Duration::MAX)
                } else {
                    PeerNote::Failed(Instant::now())
                };
                self.notes().insert(Self::ep_str(&endpoints[li]), note);
            }
            for (li, i, r) in work.results {
                tried[i].push(li);
                match r {
                    Ok(b) => settled[i] = Some(Ok(b)),
                    Err(e) => {
                        let detail = match e {
                            SyncError::FetchBlock { reason, .. } => reason,
                            other => other.to_string(),
                        };
                        last_ep[i] = Some(Self::ep_str(&endpoints[li]));
                        last_detail[i] = Some(detail);
                    }
                }
            }
            pending.retain(|i| settled[*i].is_none());
        }

        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            if let Some(r) = settled[i].take() {
                out.push(r);
                continue;
            }
            let hash = hashes[i];
            let reason = match (last_ep[i].clone(), last_detail[i].clone()) {
                (Some(ep), Some(detail)) => {
                    if detail.contains(&ep) {
                        detail
                    } else {
                        format!("{ep}: {detail}")
                    }
                }
                (_, Some(detail)) => detail,
                _ => {
                    if deadline.is_some() {
                        "the sync deadline passed".to_string()
                    } else {
                        "no endpoints wired".to_string()
                    }
                }
            };
            out.push(Err(Self::fetch_err(&hash, &reason)));
        }
        out
    }

    /// One `getdata`-style error for a single hash (the display form of the
    /// hash, as the wire and the old serial fetch spelled it).
    fn fetch_err(hash: &BlockHash, reason: &str) -> SyncError {
        SyncError::FetchBlock {
            hash: format!("{hash}"),
            reason: reason.to_string(),
        }
    }
}

/// P4-B1-F8: how many full blocks ONE `getdata` carries — the group size
/// [`TcpSegmentFetcher::fetch_full_blocks`] splits its input into.
/// P6-F014b: groups are no longer serial on one connection — they go to
/// the peers' lanes, all lanes running concurrently, each keeping its
/// connection open across its consecutive groups. (Core's
/// `MaxBlockSize`-sized replies make 16 a safe single-flight group; see
/// the card's mainnet measurement in `full_block_probe`.)
pub const FULL_BLOCK_BATCH: usize = 16;

impl TcpSegmentFetcher {
    /// One peer lane for one round: it takes chunks from the round's
    /// queue until the queue has none left for this peer (P7-S5: then the
    /// hashes a silent peer holds, [`RoundQueue::take`]). ONE connection
    /// serves all of them — it is kept open between the lane's consecutive
    /// chunks and re-opened only after a death (the per-chunk handshake
    /// cost the old serial fetch paid is gone). Each chunk is one `getdata`
    /// and a read loop ([`Self::read_chunk`]). A lane whose open fails, or
    /// whose peer serves nothing of a chunk, leaves the rest to the others.
    /// The answers go into the queue. `opened` false with `asked` means the
    /// lane never even connected (the coordinator stops sending work to that
    /// peer, and it rests, P6-X116).
    async fn lane(
        &self,
        li: usize,
        ep: &Endpoint,
        queue: &RoundQueue<'_>,
        hashes: &[BlockHash],
        deadline: Option<Instant>,
    ) -> LaneEnd {
        let mut end = LaneEnd::default();
        let mut conn: Option<Transport> = None;
        loop {
            let fail = |i: usize, detail: &str| (i, Err(Self::fetch_err(&hashes[i], detail)));
            // Deadline before this chunk's `getdata` (P4-B1-F10 d3).
            if matches!(deadline, Some(d) if Instant::now() >= d) {
                let chunk = queue.take_rest(li);
                end.asked |= !chunk.is_empty();
                let late = chunk.iter().map(|&i| fail(i, "the sync deadline passed"));
                queue.settle(li, late.collect());
                break;
            }
            let chunk = match queue.take(li) {
                Take::Chunk(chunk) => chunk,
                Take::Wait => {
                    tokio::time::sleep(HEDGE_POLL).await;
                    continue;
                }
                Take::Done => break,
            };
            let first = !end.asked;
            end.asked = true;
            let started = Instant::now();
            // (Re)establish a connection only when we don't have one —
            // the kept-open one is reused across consecutive chunks.
            let mut t = match conn.take() {
                Some(t) => t,
                None => match self.open(ep).await {
                    Ok(t) => {
                        end.opened = true;
                        queue.opened(li);
                        self.notes().remove(&Self::ep_str(ep));
                        t
                    }
                    Err(e) => {
                        let detail = e.to_string();
                        queue.settle(li, chunk.iter().map(|&i| fail(i, &detail)).collect());
                        if !end.opened {
                            let note = PeerNote::Failed(Instant::now());
                            self.notes().insert(Self::ep_str(ep), note);
                        }
                        break;
                    }
                },
            };
            let ch: Vec<BlockHash> = chunk.iter().map(|&i| hashes[i]).collect();
            let block_came = || queue.block_came(li);
            let (chunk_res, alive) = self.read_chunk(&mut t, &ch, deadline, block_came).await;
            let served = chunk_res.iter().any(Result::is_ok);
            queue.settle(li, chunk.into_iter().zip(chunk_res).collect());
            if first {
                let took = if served {
                    started.elapsed()
                } else {
                    Duration::MAX
                };
                let note = PeerNote::FirstChunk(took);
                self.notes().insert(Self::ep_str(ep), note);
            }
            if !served {
                break;
            }
            conn = alive.then_some(t);
        }
        end
    }

    /// One chunk over one live connection: one `getdata` for the whole
    /// chunk (≤ `FULL_BLOCK_BATCH`), then a read loop until every hash is
    /// resolved (served, `notfound`, or failed) or the connection ends.
    /// Read timeouts are clamped to what the `deadline` leaves
    /// (P4-B1-F10 d3); `block_came` is told of every asked block. Returns
    /// the per-hash results in chunk order, plus whether the connection
    /// survived for reuse on the next chunk.
    async fn read_chunk(
        &self,
        t: &mut Transport,
        hashes: &[BlockHash],
        deadline: Option<Instant>,
        block_came: impl Fn() + Send,
    ) -> (Vec<Result<Block, SyncError>>, bool) {
        let n = hashes.len();
        let mut got: Vec<Option<Block>> = vec![None; n];
        let mut failed: Vec<Option<SyncError>> = (0..n).map(|_| None).collect();

        // One getdata for the whole chunk (same wire form as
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
            return (
                settle_batch(
                    hashes,
                    &mut got,
                    &mut failed,
                    format!("encode getdata: {e}"),
                ),
                false,
            );
        }
        let payload = enc.finish();
        let cmd = match Command::new(names::GETDATA) {
            Ok(c) => c,
            Err(e) => {
                return (
                    settle_batch(hashes, &mut got, &mut failed, format!("command: {e}")),
                    false,
                );
            }
        };
        let frame = match Frame::new(self.magic, cmd, payload.clone()) {
            Ok(f) => f,
            Err(e) => {
                return (
                    settle_batch(hashes, &mut got, &mut failed, format!("frame: {e}")),
                    false,
                );
            }
        };
        self.note(4 + cmd.as_str().len() + payload.len());
        match tokio::time::timeout(self.read_timeout, t.write_frame(&frame)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return (
                    settle_batch(hashes, &mut got, &mut failed, format!("write: {e}")),
                    false,
                );
            }
            Err(_) => {
                return (
                    settle_batch(hashes, &mut got, &mut failed, "write timeout".to_string()),
                    false,
                );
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
            // Read timeout clamped to the remaining deadline (P4-B1-F10 d3).
            let budget = match deadline {
                Some(d) => self
                    .read_timeout
                    .min(d.saturating_duration_since(Instant::now())),
                None => self.read_timeout,
            };
            match tokio::time::timeout(budget, t.read_frame()).await {
                Ok(Ok(raw)) => {
                    self.note(raw.len());
                    let f = match Frame::decode(&raw) {
                        Ok(f) => f,
                        Err(e) => {
                            return (
                                settle_batch(
                                    hashes,
                                    &mut got,
                                    &mut failed,
                                    format!("frame decode: {e}"),
                                ),
                                false,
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
                                    block_came();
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
                                        return (
                                            settle_batch(
                                                hashes,
                                                &mut got,
                                                &mut failed,
                                                format!("write pong: {e}"),
                                            ),
                                            false,
                                        );
                                    }
                                }
                            }
                        }
                        // A reject of the chunk is not a per-hash answer —
                        // the peer refuses to serve; the remaining hashes
                        // fail (the caller retries them elsewhere).
                        names::REJECT => {
                            return (
                                settle_batch(
                                    hashes,
                                    &mut got,
                                    &mut failed,
                                    "peer sent reject".to_string(),
                                ),
                                false,
                            );
                        }
                        // addr / spork / LLMQ traffic: skip whole.
                        _ => {}
                    }
                }
                Ok(Err(e)) => {
                    return (
                        settle_batch(hashes, &mut got, &mut failed, format!("read: {e}")),
                        false,
                    );
                }
                Err(_) => {
                    // Timeout: either the peer went silent, or the
                    // deadline lapped us while we waited.
                    let reason = match deadline {
                        Some(d) if Instant::now() >= d => "the sync deadline passed".to_string(),
                        _ => "read timeout".to_string(),
                    };
                    return (settle_batch(hashes, &mut got, &mut failed, reason), false);
                }
            }
        }
        // Everything resolved: `reason` is never used on this path.
        (
            settle_batch(
                hashes,
                &mut got,
                &mut failed,
                "block not received (unreachable)".to_string(),
            ),
            true,
        )
    }
}

/// P6-X116: one round's work, shared by its lanes, and the peers each hash
/// was tried on in the rounds before.
struct RoundQueue<'a> {
    work: Mutex<RoundWork>,
    tried: &'a [Vec<usize>],
    hedge_after: Duration,
    hedge_unopened: Duration,
}

#[derive(Default)]
struct RoundWork {
    /// The hashes no lane has taken yet (input indices).
    left: Vec<usize>,
    /// The hashes asked of a peer and not answered yet.
    held: Vec<Held>,
    /// The answers: the lane, the hash, its block or the reason.
    results: Vec<(usize, usize, Result<Block, SyncError>)>,
    /// The lanes that opened their peer.
    opened: Vec<usize>,
    /// P7-S5: lanes that held a hash another lane asked for later and
    /// brought first.
    outrun: Vec<usize>,
}

/// A hash that is out: the lanes that asked for it, in this order, and when
/// the last one asked or last brought a block.
struct Held {
    i: usize,
    lanes: Vec<usize>,
    quiet_since: Instant,
}

/// What a lane does next.
enum Take {
    /// Ask for these.
    Chunk(Vec<usize>),
    /// Nothing now; a peer that holds hashes may turn out to be silent.
    Wait,
    /// Nothing any more.
    Done,
}

impl RoundQueue<'_> {
    fn work(&self) -> MutexGuard<'_, RoundWork> {
        self.work.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next chunk for peer `li`: hashes nobody has taken and it was not
    /// asked for yet; none left: hashes whose peers are silent (P7-S5).
    fn take(&self, li: usize) -> Take {
        let mut w = self.work();
        let now = Instant::now();
        let chunk = take_left(&mut w.left, self.tried, li, FULL_BLOCK_BATCH);
        if !chunk.is_empty() {
            w.held.extend(chunk.iter().map(|&i| Held {
                i,
                lanes: vec![li],
                quiet_since: now,
            }));
            return Take::Chunk(chunk);
        }
        let mut chunk = Vec::new();
        let mut wait = false;
        let RoundWork { held, opened, .. } = &mut *w;
        for h in held {
            if h.lanes.len() >= HEDGE_PEERS
                || h.lanes.contains(&li)
                || self.tried[h.i].contains(&li)
            {
                continue;
            }
            let patience = match h.lanes.iter().any(|l| opened.contains(l)) {
                true => self.hedge_after,
                false => self.hedge_unopened,
            };
            if chunk.len() < FULL_BLOCK_BATCH && now - h.quiet_since >= patience {
                h.lanes.push(li);
                h.quiet_since = now;
                chunk.push(h.i);
            } else {
                wait = true;
            }
        }
        match (chunk.is_empty(), wait) {
            (false, _) => Take::Chunk(chunk),
            (true, true) => Take::Wait,
            (true, false) => Take::Done,
        }
    }

    /// Every hash nobody has taken and peer `li` was not asked for.
    fn take_rest(&self, li: usize) -> Vec<usize> {
        take_left(&mut self.work().left, self.tried, li, usize::MAX)
    }

    fn opened(&self, li: usize) {
        self.work().opened.push(li);
    }

    /// Lane `li` got a block it asked for: its peer is not silent.
    fn block_came(&self, li: usize) {
        let now = Instant::now();
        for h in &mut self.work().held {
            if h.lanes.contains(&li) {
                h.quiet_since = now;
            }
        }
    }

    /// Lane `li`'s answers for the hashes it took. A hash another lane has
    /// brought meanwhile is left alone.
    fn settle(&self, li: usize, answers: Vec<(usize, Result<Block, SyncError>)>) {
        let mut w = self.work();
        for (i, r) in answers {
            if let Some(at) = w.held.iter().position(|h| h.i == i) {
                if r.is_ok() {
                    let before = w.held.swap_remove(at).lanes;
                    let before = before.into_iter().take_while(|&l| l != li);
                    w.outrun.extend(before);
                } else {
                    w.held[at].lanes.retain(|&l| l != li);
                    if w.held[at].lanes.is_empty() {
                        w.held.swap_remove(at);
                    }
                }
            } else if w.results.iter().any(|(_, j, r)| *j == i && r.is_ok()) {
                continue;
            }
            w.results.push((li, i, r));
        }
    }

    /// Every hash was taken and answered: a lane that still runs has nothing
    /// to bring.
    fn answered(&self) -> bool {
        let w = self.work();
        w.left.is_empty() && w.held.is_empty()
    }
}

/// Take up to `max` of `left` that peer `li` was not asked for yet.
fn take_left(left: &mut Vec<usize>, tried: &[Vec<usize>], li: usize, max: usize) -> Vec<usize> {
    let mut chunk = Vec::new();
    left.retain(|&i| {
        let take = chunk.len() < max && !tried[i].contains(&li);
        if take {
            chunk.push(i);
        }
        !take
    });
    chunk
}

/// How a lane ended: whether it ever opened its peer, and whether it was
/// given anything to ask for.
#[derive(Clone, Copy, Default)]
struct LaneEnd {
    opened: bool,
    asked: bool,
}

/// P6-F014b: join a dynamic set of peer lanes built per round inside the
/// current task — P6-F014a's lane-join pattern (the dependency allowlist
/// is closed, so no `futures` crate): one pass per poll walks the lanes,
/// polls each not-yet-ready lane once, and suspends the coordinator while
/// they are in flight — the chunks overlap in time. P7-S5: it ends when all
/// lanes did, or when every hash is answered (the lanes that still run are
/// dropped with their connections); the result holds the ended ones.
struct PeerJoin<'a> {
    futs: Vec<Pin<Box<dyn Future<Output = LaneEnd> + Send + 'a>>>,
    lane_of: Vec<usize>,
    out: Vec<Option<LaneEnd>>,
    queue: &'a RoundQueue<'a>,
}

impl<'a> PeerJoin<'a> {
    fn new(
        futs: Vec<Pin<Box<dyn Future<Output = LaneEnd> + Send + 'a>>>,
        lane_of: Vec<usize>,
        queue: &'a RoundQueue<'a>,
    ) -> Self {
        let len = futs.len();
        Self {
            futs,
            lane_of,
            out: (0..len).map(|_| None).collect(),
            queue,
        }
    }
}

impl Future for PeerJoin<'_> {
    type Output = Vec<(usize, LaneEnd)>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        for (fut, out) in this.futs.iter_mut().zip(&mut this.out) {
            if out.is_none()
                && let Poll::Ready(end) = fut.as_mut().poll(cx)
            {
                *out = Some(end);
            }
        }
        if !this.out.iter().all(Option::is_some) && !this.queue.answered() {
            return Poll::Pending;
        }
        let ended = this.lane_of.iter().zip(&this.out);
        Poll::Ready(ended.filter_map(|(&li, end)| Some((li, (*end)?))).collect())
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
