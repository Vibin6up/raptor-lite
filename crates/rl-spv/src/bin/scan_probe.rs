//! `scan_probe` — one-shot mainnet scan with an ElectrumX oracle (P3-A4-6).
//!
//! Builds a watch set from addresses (corpus file, plain list, or an account
//! xpub), fetches only the header segment the range needs (anchor from the
//! oracle, segment over P2P), scans it with the full scanner, and compares
//! the delivered transactions against both the ElectrumX scripthash history
//! and any corpus payments for the same range.
//!
//! Arguments:
//!   --watch FILE        corpus JSON: {"addresses":[{"address":..., "txs":[
//!                       {"block_hash":(display hex), "vout":N,
//!                        "value_satoshi":N}]}]}
//!   --addresses FILE    one address per line (no corpus payments)
//!   --xpub X            account xpub; derives both chains, /0/i and /1/i,
//!                       for i < --gap (the same address set rl-cli restore
//!                       --xpub builds, so a wallet with change on /1/i
//!                       compares equal — P4-A1-4)
//!   --gap N             derivation limit for --xpub (default 20)
//!   --from H            first height to scan (required)
//!   --to H              last height inclusive (default: peer tip)
//!   --electrum HOST:PORT  oracle endpoint (default x1.raptoreum.com:50001,
//!                       fallback x2.raptoreum.com:50001)
//!   --peers N           number of scan peers to connect (default 4, max 4)
//!   --seeds FILE        seed JSON (default crates/rl-p2p/seeds/mainnet.json)
//!
//! Output (stdout): a single JSON object:
//!   {addresses, blocks_scanned, txs_found, balance_sats, electrum_match, ms,
//!    peers, bloom:{elements, decoys, partitions, reloads, fp_observed},
//!    details:{...}}
//! Exit code 0 iff `electrum_match` (the delivered set equals the expected
//! set — in-range history entries that pay a watched script or spend one of
//! its in-range outputs, so `missing` and `extra` stay two-way — where
//! `extra` counts only delivered txs that touch watched material; bloom
//! false positives are unobservable noise reported under `bloom.fp_observed`,
//! and every in-range corpus payment matched; entries a bounded scan cannot
//! see are listed under `details.pre_range_spends`; and a v3 tx of type > 5 —
//! hidden from every filtered block by Core (`merkleblock.cpp`), so a P2P
//! filtered scan structurally cannot deliver it — is listed under
//! `details.hidden_expected` (txid, height, type) and does not fail the match;
//! the product covers it with the hidden-tx catch-up / `restore --fast`
//! (P4-A1-F1)); non-zero on mismatch or an operational error.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bitcoin::bip32::{DerivationPath, Xpub};
use rand::SeedableRng;
use rand::rngs::StdRng;
use rl_p2p::peer::transport::Endpoint;
use rl_primitives::Decodable;
use rl_primitives::address::Address;
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::encoding::Decoder;
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::Params;
use rl_primitives::tx::RawTx;
use rl_primitives::{Encodable, Encoder};
use rl_spv::bloom::BloomFilter;
use rl_spv::bloom::policy::{self, WatchSet};
use rl_spv::electrumx::{ElectrumClient, scripthash_of_script};
use rl_spv::scan::headers::HeaderProvider;
use rl_spv::scan::peer::PeerError;
use rl_spv::scan::scanner::{MAX_SCAN_PEERS, ScanControl, p2pkh_hash160};
use rl_spv::scan::tcp::TcpScanPeer;
use rl_spv::scan::{ScanEvent, ScanMessage, ScanPeer, ScanSink, Scanner};
use rl_spv::sync::{SegmentFetcher, TcpSegmentFetcher};
use secp256k1::Secp256k1;

const DEFAULT_ELECTRUM: &str = "x1.raptoreum.com:50001";
const FALLBACK_ELECTRUM: &str = "x2.raptoreum.com:50001";
const DEFAULT_SEEDS: &str = "crates/rl-p2p/seeds/mainnet.json";
const DEFAULT_PEERS: usize = 4;
const DEFAULT_GAP: u32 = 20;
/// Safety cap for header segments when no `--to` is given (the peer stops
/// at its tip well before this).
const MAX_SEGMENT_HEADERS: usize = 2_000_000;
/// P4-G-F4 decision 1: per-seed handshake probe timeout. Every seed is
/// probed in parallel, so the total cost is the slowest seed's handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// P4-G-F4 decision 2: the header segment is fetched in this many-header
/// batches — Core's `headers` message cap, so a batch is one roundtrip on
/// a fresh connection.
const SEG_BATCH_HEADERS: usize = 2_000;
/// P4-G-F4 decision 2: wall-clock cap per batch. A trickle peer never
/// trips the session read timeout, so the wall clock is the guard: a
/// batch over this is asked again from the next peer.
const SEG_BATCH_TIMEOUT: Duration = Duration::from_secs(10);
/// P4-G-F4 decision 2: one stderr line per this many segment headers
/// (height, headers/s, the serving peer).
const SEG_PROGRESS_EVERY: usize = 100_000;
/// P4-G-F4 decision 4: scan-phase progress line interval (seconds).
const SCAN_PROGRESS_SECS: u64 = 60;
/// P4-G-F4 decision 4: the stall budget — a frontier that does not advance
/// for this many seconds prints each peer's state and exits 1 naming the
/// stalled peers (the trickle-peer failure the read timeout cannot catch).
const SCAN_STALL_SECS: u64 = 600;
/// P4-G-F4 decision 4 companion: the byte budget for the stall test. A
/// frozen frontier is LEGITIMATE while a later pass (the minted rescan,
/// the defence) drains — they emit no Progress events — so the exit also
/// requires near-silence: fewer than this many bytes across all peers
/// since the frontier last advanced. A draining pass moves MB in 600 s;
/// a trickle peer trickles.
const STALL_BYTE_BUDGET: u64 = 64 * 1024;
/// Seed shared with the scanner's initial load so the recomputed load
/// (bloom report) is bit-identical to what the scanner actually sent.
const RNG_SEED: u64 = 42;

// P4-A2-3: a fixed partition key for the probe — like RNG_SEED it makes
// the shares deterministic run-to-run (a real wallet's key comes from its
// DB settings; the probe's data dir has none). 0x2a == RNG_SEED.
const PROBE_PARTITION_KEY: [u8; 32] = [0x2au8; 32];

/// One watched address plus its corpus payments (if any).
struct Watched {
    address: String,
    hash160: Hash160,
    script: Vec<u8>,
    payments: Vec<Payment>,
}

/// A corpus payment: where and how much it paid.
struct Payment {
    block_hash: String,
    vout: u32,
    value_sats: u64,
}

/// One oracle (ElectrumX) record per watched address.
struct OracleRec {
    scripthash: String,
    /// In-range history entries the scanner is expected to deliver for this
    /// address: entries whose raw tx (fetched via
    /// `blockchain.transaction.get`) pays a watched script, plus entries
    /// that spend an output of an in-range paying entry (the scanner's
    /// second pass, P3-A4-4C, re-scans for spends of outpoints it minted).
    expected: Vec<(Hash256, i64)>,
    /// In-range entries that are neither: spends of coins minted before
    /// `--from` (or of in-range outputs nobody watches) that a bounded scan
    /// never saw — listed in the report, not counted as missing.
    pre_range_spends: Vec<Hash256>,
    /// confirmed + unconfirmed, in satoshis.
    balance_sats: i128,
}

#[derive(Clone)]
struct Args {
    watch: Option<String>,
    addresses: Option<String>,
    xpub: Option<String>,
    gap: u32,
    from: u64,
    to: Option<u64>,
    electrum: Option<(String, u16)>,
    peers: usize,
    seeds: String,
}

fn parse_args() -> Result<Args, Box<dyn std::error::Error>> {
    let mut a = Args {
        watch: None,
        addresses: None,
        xpub: None,
        gap: DEFAULT_GAP,
        from: 0,
        to: None,
        electrum: None,
        peers: DEFAULT_PEERS,
        seeds: DEFAULT_SEEDS.to_string(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--watch" => a.watch = Some(it.next().ok_or("--watch needs a value")?),
            "--addresses" => a.addresses = Some(it.next().ok_or("--addresses needs a value")?),
            "--xpub" => a.xpub = Some(it.next().ok_or("--xpub needs a value")?),
            "--gap" => a.gap = it.next().ok_or("--gap needs a value")?.parse()?,
            "--from" => a.from = it.next().ok_or("--from needs a value")?.parse()?,
            "--to" => a.to = Some(it.next().ok_or("--to needs a value")?.parse()?),
            "--electrum" => {
                let s = it.next().ok_or("--electrum needs a value")?;
                let (host, port) = s.rsplit_once(':').ok_or("--electrum wants HOST:PORT")?;
                a.electrum = Some((host.to_string(), port.parse()?));
            }
            "--peers" => a.peers = it.next().ok_or("--peers needs a value")?.parse()?,
            "--seeds" => a.seeds = it.next().ok_or("--seeds needs a value")?,
            other => return Err(format!("unknown argument `{other}`").into()),
        }
    }
    if a.from == 0 {
        return Err("--from is required".into());
    }
    if a.to.map(|t| t <= a.from).unwrap_or(false) {
        return Err("--to must be greater than --from".into());
    }
    if a.peers == 0 || a.peers > MAX_SCAN_PEERS {
        return Err(format!("--peers must be 1..={MAX_SCAN_PEERS} (bloom partitions)").into());
    }
    if a.watch.is_none() && a.addresses.is_none() && a.xpub.is_none() {
        return Err("one of --watch, --addresses or --xpub is required".into());
    }
    Ok(a)
}

fn p2pkh_script(h: Hash160) -> Vec<u8> {
    let mut s = vec![0x76, 0xA9, 0x14];
    s.extend_from_slice(h.as_bytes());
    s.push(0x88);
    s.push(0xAC);
    s
}

/// Number of items Core tests for one transaction in
/// `CBloomFilter::IsRelevantAndUpdate` (src/bloom.cpp:210 @458a069): the txid
/// (1), then per input its prevout (1) plus every scriptSig data push, and
/// per output every scriptPubKey data push. A tx matches if *any* item
/// matches, so this count is what turns a filter's per-item false-positive
/// rate into a per-tx rate — the P3-A4-8 sizing target.
fn core_item_count(tx: &RawTx) -> usize {
    let mut items = 1usize; // the tx hash itself
    for vin in &tx.inputs {
        items += 1; // the input's prevout
        items += script_data_pushes(&vin.script_sig);
    }
    for vout in &tx.outputs {
        items += script_data_pushes(&vout.script);
    }
    items
}

/// Non-empty data pushes in a script — exactly the items
/// `CBloomFilter::CheckScript` tests (src/bloom.cpp:122 @458a069): one per
/// `GetOp` with non-empty data, stopping on a malformed or truncated push
/// (Core's `GetOp` failure breaks the loop).
fn script_data_pushes(script: &[u8]) -> usize {
    let mut items = 0usize;
    let mut i = 0usize;
    while i < script.len() {
        let op = script[i];
        i += 1;
        let (n, consumed) = match op {
            0x01..=0x4b => (op as usize, 0usize),
            0x4c => match le_len(script, i, 1) {
                Some(v) => (v, 1),
                None => return items,
            },
            0x4d => match le_len(script, i, 2) {
                Some(v) => (v, 2),
                None => return items,
            },
            0x4e => match le_len(script, i, 3) {
                Some(v) => (v, 3),
                None => return items,
            },
            _ => (0, 0),
        };
        i += consumed;
        if n > 0 {
            if i + n > script.len() {
                return items; // data runs past the script end — GetOp fails
            }
            i += n;
            items += 1;
        }
    }
    items
}

/// Little-endian length of up to 3 bytes at `i`; `None` if truncated.
fn le_len(script: &[u8], i: usize, nbytes: usize) -> Option<usize> {
    if i + nbytes > script.len() {
        return None;
    }
    let mut v = 0usize;
    for (k, b) in script[i..i + nbytes].iter().enumerate() {
        v |= (*b as usize) << (8 * k);
    }
    Some(v)
}

fn build_watched(a: &Args) -> Result<Vec<Watched>, Box<dyn std::error::Error>> {
    let params = Params::MAINNET;
    let mut out = Vec::new();
    if let Some(path) = &a.watch {
        let raw = std::fs::read_to_string(path)?;
        let corpus: serde_json::Value = serde_json::from_str(&raw)?;
        let entries = corpus
            .get("addresses")
            .and_then(serde_json::Value::as_array)
            .ok_or("corpus: missing `addresses` array")?;
        for entry in entries {
            let addr_s = entry
                .get("address")
                .and_then(serde_json::Value::as_str)
                .ok_or("corpus: entry missing `address`")?;
            let payments: Result<Vec<Payment>, Box<dyn std::error::Error>> = match entry.get("txs")
            {
                Some(serde_json::Value::Array(arr)) => arr
                    .iter()
                    .map(|t| {
                        let block_hash = t
                            .get("block_hash")
                            .and_then(serde_json::Value::as_str)
                            .ok_or_else(|| "corpus: payment missing `block_hash`".to_string())?
                            .to_string();
                        let vout = t
                            .get("vout")
                            .and_then(serde_json::Value::as_u64)
                            .ok_or_else(|| "corpus: payment missing `vout`".to_string())?
                            as u32;
                        let value_sats = t
                            .get("value_satoshi")
                            .or_else(|| t.get("value_sats"))
                            .and_then(serde_json::Value::as_u64)
                            .ok_or_else(|| "corpus: payment missing `value_satoshi`".to_string())?;
                        Ok(Payment {
                            block_hash,
                            vout,
                            value_sats,
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()
                    .map_err(|e| e.into()),
                Some(_) => Err("corpus: `txs` is not an array".into()),
                None => Ok(Vec::new()),
            };
            out.push(watch_one(addr_s, payments?, &params)?);
        }
    }
    if let Some(path) = &a.addresses {
        let raw = std::fs::read_to_string(path)?;
        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            out.push(watch_one(line, Vec::new(), &params)?);
        }
    }
    if let Some(x) = &a.xpub {
        let xpub = x.parse::<Xpub>()?;
        let secp = Secp256k1::new();
        // Both chains — external /0/i and change /1/i, the gap window on
        // each: the same address set `rl-cli restore --xpub` builds (the
        // full account). Deriving the external chain alone would miss the
        // change a send to a fresh /1/i address landed on, so a wallet
        // with change could never compare equal to its own restore (the
        // P4-A1-4 disagreement run 2 hit).
        for chain in 0..2 {
            for i in 0..a.gap {
                let path: DerivationPath = format!("{chain}/{i}").parse()?;
                let child = xpub.derive_pub(&secp, &path)?;
                let h = Hash160::of(&child.public_key.serialize());
                let addr = Address::p2pkh(h).display(&params);
                out.push(watch_one(&addr, Vec::new(), &params)?);
            }
        }
    }
    if out.is_empty() {
        return Err("no addresses resolved from the given arguments".into());
    }
    Ok(out)
}

fn watch_one(
    addr_s: &str,
    payments: Vec<Payment>,
    params: &Params,
) -> Result<Watched, Box<dyn std::error::Error>> {
    let addr = Address::parse(addr_s, params)?;
    match addr {
        Address::P2pkh(h) => Ok(Watched {
            address: addr_s.to_string(),
            hash160: h,
            script: p2pkh_script(h),
            payments,
        }),
        other => Err(format!(
            "unsupported address kind for scanning: {other:?} (only p2pkh is filterable)"
        )
        .into()),
    }
}

/// Raw 80-byte header decode (the oracle returns little-endian wire bytes).
fn decode_raw_header(raw: &[u8; 80]) -> Result<BlockHeader, Box<dyn std::error::Error>> {
    Ok(BlockHeader::decode(&mut Decoder::new(raw))?)
}

fn load_seeds(path: &str) -> Result<Vec<Endpoint>, Box<dyn std::error::Error>> {
    let raw = std::fs::read_to_string(path)?;
    let v: serde_json::Value = serde_json::from_str(&raw)?;
    let default_port = v
        .get("port")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(10226) as u16;
    let seeds = v
        .get("seeds")
        .and_then(serde_json::Value::as_array)
        .ok_or("seeds file missing `seeds` array")?;
    let mut out = Vec::new();
    for s in seeds {
        let Some(host) = s.get("host").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let port = s
            .get("port")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(default_port as u64) as u16;
        out.push(Endpoint::new(host, port));
    }
    if out.is_empty() {
        return Err("seeds file resolved no endpoints".into());
    }
    Ok(out)
}

/// Local in-memory header store for one contiguous segment.
struct RangeHeaders {
    base: u64,
    headers: Vec<BlockHeader>,
}

impl HeaderProvider for RangeHeaders {
    fn header_at(&self, height: u64) -> Option<BlockHeader> {
        let i = height.checked_sub(self.base)?;
        self.headers.get(i as usize).copied()
    }

    fn tip(&self) -> Option<u64> {
        if self.headers.is_empty() {
            None
        } else {
            Some(self.base + self.headers.len() as u64 - 1)
        }
    }
}

fn unix_secs() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

fn oracle_host_port(args: &Args) -> [(&str, u16); 2] {
    match &args.electrum {
        Some((h, p)) => [(h.as_str(), *p), parse_host_port(FALLBACK_ELECTRUM)],
        None => [
            parse_host_port(DEFAULT_ELECTRUM),
            parse_host_port(FALLBACK_ELECTRUM),
        ],
    }
}

/// One seed's handshake probe (P4-G-F4 decision 1): the connect + handshake
/// wall time in milliseconds and the height the peer announced (`None` when
/// it announced none). `ms = None` means the handshake failed or timed out —
/// those seeds sort last but still serve as a last resort.
#[derive(Debug)]
struct SeedScore {
    ep: Endpoint,
    ms: Option<u64>,
    height: Option<u64>,
}

/// Per-peer counters shared with the scan-phase reporter thread (P4-G-F4
/// decision 4): inbound messages and their approximate wire bytes, and when
/// the last one arrived (the trickle peer's evidence).
#[derive(Debug)]
struct PeerStats {
    name: String,
    msgs: AtomicU64,
    bytes: AtomicU64,
    last_msg_at: AtomicU64,
}

impl PeerStats {
    fn new(name: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            msgs: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            last_msg_at: AtomicU64::new(0),
        })
    }
}

/// Scan progress shared with the reporter thread (P4-G-F4 decision 4):
/// the frontier (highest fully-scanned height, initialised to the range
/// start), the total event count, and when the frontier last advanced
/// (unix seconds — the stall clock).
#[derive(Debug)]
struct ScanProgress {
    frontier: AtomicU64,
    events: AtomicU64,
    last_advance: AtomicU64,
}

/// The encoded length of one value (0 on an encode error).
fn enc_len<T: Encodable>(v: &T) -> u64 {
    let mut e = Encoder::new();
    if v.encode(&mut e).is_err() {
        return 0;
    }
    e.finish().len() as u64
}

/// Approximate wire size of one inbound message (the progress line's
/// per-peer bytes): the encoded length, a sum for the inv batch, a fixed
/// size for the bare hash. Diagnostic precision, not accounting.
fn msg_bytes(msg: &ScanMessage) -> u64 {
    match msg {
        ScanMessage::MerkleBlock(mb) => enc_len(mb),
        ScanMessage::Tx(tx) => enc_len(tx),
        ScanMessage::TxWithId { tx, .. } => enc_len(tx),
        ScanMessage::NotFound(h) => enc_len(h),
        ScanMessage::Inv(invs) => invs.iter().map(enc_len).sum(),
        ScanMessage::IsLock(p) => enc_len(p),
    }
}

/// Count each scan payload into its peer's [`PeerStats`] on the way from
/// the peers' shared inbox (`wire`) to the scanner's (`scan`), until `stop`
/// is set (P6-X33). Since P6-F013 the payloads reach the scanner through
/// the shared inbox, not [`LoggingPeer::next_message`], so the per-peer
/// counters stayed at zero: the reporter printed "0 msgs / 0 B" for every
/// peer, and its stall test (a frozen frontier AND near-silence) killed
/// the full-history scan 600 s into the minted rescan, which moves no
/// frontier. Both inboxes are bounded and one thread forwards, so a full
/// scanner inbox still pushes back into TCP and each peer's order holds.
fn count_and_forward(
    wire: &rl_spv::scan::tcp::BoundedInbox,
    scan: &rl_spv::scan::tcp::BoundedInbox,
    stats: &[Arc<PeerStats>],
    stop: &std::sync::atomic::AtomicBool,
) {
    while !stop.load(Ordering::Acquire) {
        let Some((i, msg)) = wire.recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        if let Some(ps) = stats.get(i) {
            ps.msgs.fetch_add(1, Ordering::Relaxed);
            ps.bytes.fetch_add(msg_bytes(&msg), Ordering::Relaxed);
            ps.last_msg_at.store(unix_secs() as u64, Ordering::Relaxed);
        }
        if !scan.send_unless((i, msg), stop) {
            break;
        }
    }
}

/// Debug wrapper logging every request/response of the wrapped peer,
/// time-stamped against the probe start. For diagnosing live-scan stalls
/// (a silent mainnet peer looks identical to a slow one without this).
/// Also feeds the scan-phase reporter's per-peer counters (P4-G-F4
/// decision 4).
struct LoggingPeer {
    inner: Box<dyn ScanPeer>,
    name: String,
    t0: Instant,
    stats: Arc<PeerStats>,
}

impl ScanPeer for LoggingPeer {
    fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), PeerError> {
        let r = self.inner.load_filter(filter);
        eprintln!(
            "[probe] {} @ {:5.1}s filterload {} ({} bytes, {} hash funcs)",
            self.name,
            self.t0.elapsed().as_secs_f64(),
            if r.is_ok() { "ok" } else { "ERR" },
            filter.data().len(),
            filter.n_hash_funcs()
        );
        r
    }

    fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), PeerError> {
        let r = self.inner.request_filtered_blocks(heights);
        eprintln!(
            "[probe] {} @ {:5.1}s getdata {} heights [{}..{}] {}",
            self.name,
            self.t0.elapsed().as_secs_f64(),
            heights.len(),
            heights.first().copied().unwrap_or(0),
            heights.last().copied().unwrap_or(0),
            if r.is_ok() { "sent" } else { "ERR" }
        );
        r
    }

    fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), PeerError> {
        let r = self.inner.request_txs(txids);
        eprintln!(
            "[probe] {} @ {:5.1}s getdata {} tx {}",
            self.name,
            self.t0.elapsed().as_secs_f64(),
            txids.len(),
            if r.is_ok() { "sent" } else { "ERR" }
        );
        r
    }

    fn add_elements(&mut self, items: &[Vec<u8>]) -> Result<(), PeerError> {
        let r = self.inner.add_elements(items);
        eprintln!(
            "[probe] {} @ {:5.1}s filteradd {} elements {}",
            self.name,
            self.t0.elapsed().as_secs_f64(),
            items.len(),
            if r.is_ok() { "ok" } else { "ERR" }
        );
        r
    }

    fn next_message(&mut self) -> Option<ScanMessage> {
        let msg = self.inner.next_message()?;
        let now = unix_secs() as u64;
        self.stats.msgs.fetch_add(1, Ordering::Relaxed);
        self.stats
            .bytes
            .fetch_add(msg_bytes(&msg), Ordering::Relaxed);
        self.stats.last_msg_at.store(now, Ordering::Relaxed);
        eprintln!(
            "[probe] {} @ {:5.1} <- msg variant={:?}",
            self.name,
            self.t0.elapsed().as_secs_f64(),
            std::mem::discriminant(&msg)
        );
        Some(msg)
    }

    fn failure_reason(&self) -> Option<String> {
        let r = self.inner.failure_reason();
        if let Some(r) = &r {
            eprintln!("[probe] {} failure: {r}", self.name);
        }
        r
    }

    fn dead(&self) -> bool {
        self.inner.dead()
    }

    fn exhausted(&self) -> bool {
        self.inner.exhausted()
    }
}

fn parse_host_port(s: &str) -> (&str, u16) {
    match s.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().unwrap_or(50001)),
        None => (s, 50001),
    }
}

/// One in-range history entry with the raw-tx facts needed to classify it.
struct HistEntry {
    txid: Hash256,
    height: i64,
    /// Indices of this tx's outputs that pay a watched script (empty for a
    /// spend-only entry).
    watched_vouts: Vec<u32>,
    /// (txid, vout) of each input.
    inputs: Vec<(Hash256, u32)>,
    /// The decoded tx's type. A v3 tx of type > 5 is hidden from every
    /// filtered block by Core (`merkleblock.cpp`), so a P2P filtered scan
    /// structurally cannot deliver it — listed under
    /// `details.hidden_expected`, not `missing` (P4-A1-F1).
    tx_type: u16,
    /// `RawTx::hidden_from_filtered_blocks()` of the decoded tx.
    hidden: bool,
}

/// Classify the in-range history entries against the watch set:
///
/// - an entry that pays a watched script is `expected` — the scanner's first
///   pass matches outputs, so it delivers it;
/// - an entry that spends an output of an in-range entry paying a watched
///   script is also `expected` — the scanner's second pass (P3-A4-4C)
///   re-scans for spends of the outpoints it minted;
/// - everything else goes into `pre_range_spends`: a spend of coins minted
///   before `--from` (or of an in-range output nobody watches) — the bounded
///   scan never saw that outpoint, so it is not expected, only listed.
fn classify_entries(entries: &[(usize, HistEntry)], oracle: &mut [OracleRec]) {
    let mut minted_watched: HashSet<(Hash256, u32)> = HashSet::new();
    for (_, e) in entries {
        for &v in &e.watched_vouts {
            minted_watched.insert((e.txid, v));
        }
    }
    for (wi, e) in entries.iter().map(|(wi, e)| (*wi, e)) {
        let is_expected = !e.watched_vouts.is_empty()
            || e.inputs
                .iter()
                .any(|(t, v)| minted_watched.contains(&(*t, *v)));
        if is_expected {
            oracle[wi].expected.push((e.txid, e.height));
        } else {
            oracle[wi].pre_range_spends.push(e.txid);
        }
    }
}

/// Split the not-yet-delivered expected txids (`pending`) into the genuine
/// mismatches (`missing`) and the ones a P2P filtered scan *cannot* deliver —
/// a v3 tx of type > 5, hidden from every filtered block by Core
/// (`merkleblock.cpp` 37-49, [`RawTx::hidden_from_filtered_blocks`]). A hidden
/// tx is listed under `details.hidden_expected` (txid, height, type) and does
/// not fail the match; the product covers it with the hidden-tx catch-up /
/// `restore --fast` (P4-A1-F1). `hidden` maps each hidden oracle txid to its
/// `(height, type)`. Returns `(missing, hidden_expected)` in txid order.
fn split_hidden_missing(
    pending: &BTreeSet<Hash256>,
    hidden: &BTreeMap<Hash256, (i64, u16)>,
) -> (Vec<String>, Vec<serde_json::Value>) {
    let mut missing = Vec::with_capacity(pending.len());
    let mut hidden_expected = Vec::new();
    for txid in pending {
        match hidden.get(txid) {
            Some(&(height, ty)) => {
                hidden_expected.push(serde_json::json!({
                    "txid": txid.to_display_hex(),
                    "height": height,
                    "type": ty,
                }));
            }
            None => missing.push(txid.to_display_hex()),
        }
    }
    (missing, hidden_expected)
}

/// Operational error carrying a human-readable message.
#[derive(Debug)]
pub struct ProbeError(String);

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ProbeError {}

/// Probe-side [`ScanSink`] (P4-A6-1): accumulates exactly what the report
/// reads from the delivered txs — the not-yet-delivered expected txids
/// (`pending`), the unexpected non-FP txids (`extra`), the per-tx item
/// census, the FP census, and one raw tx per corpus-payment block — and
/// drops every other raw tx the moment it is consumed. Holding neither a
/// per-event Vec nor a second copy of the txs is what keeps a
/// full-history scan's peak RSS bounded (the old VecSink-then-clone shape
/// peaked at 12 GB on the 3-address corpus).
struct ProbeSink {
    /// Every event the scanner emitted (any variant).
    events: u64,
    /// Shared scan progress for the reporter thread (P4-G-F4 decision 4):
    /// updated here as events arrive (the sink and the scanner run on the
    /// same thread; the reporter only reads).
    progress: Arc<ScanProgress>,
    /// Delivered tx count (the report's `txs_found`).
    txs_found: u64,
    /// Per-delivered-tx item count, delivery order (census input).
    item_counts: Vec<usize>,
    /// In-range oracle-expected txids not yet delivered; the remainder
    /// after the scan is `missing` (still in txid order).
    pending: BTreeSet<Hash256>,
    /// Delivered, not expected, not a pre-range spend, not a bloom FP.
    extra: Vec<Hash256>,
    /// Bloom false positives delivered (the report's `bloom.fp_observed`).
    fp: u64,
    /// One row per false-positive delivery.
    fp_txs: Vec<serde_json::Value>,
    /// Scanner warnings, delivery order.
    warnings: Vec<String>,
    /// Delivered raw txs of corpus-payment blocks, by (height, block) —
    /// the `unmatched_payments` vout-check population.
    payment_txs: BTreeMap<(u64, Hash256), Vec<RawTx>>,
    /// Every delivered txid, delivery order (FPs included) — the report's
    /// `details.real_txs`; the harness diffs it against the oracle's
    /// expected set instead of comparing counts (P4F-17, finding 034).
    real_txs: Vec<Hash256>,
    /// Outpoints consumed by delivered non-FP txs — `details.utxos_consumed`
    /// (the per-utxo spent-state reference for the fast-restore oracle).
    consumed: BTreeSet<(Hash256, u32)>,
    /// (height, block) of every in-range corpus payment: the only blocks
    /// whose delivered txs are kept (a handful, not the whole chain).
    payment_blocks: BTreeSet<(u64, Hash256)>,
    /// Pre-range spend txids — a bounded scan never sees them, so they
    /// are listed, not counted as missing (oracle classification).
    pre_range: BTreeSet<Hash256>,
    /// The watched scripts (exact-match arm of `hits_watched`).
    watch_scripts: Vec<Vec<u8>>,
    /// The watched hash160s (p2pkh arm of `hits_watched`).
    watch_hashes: BTreeSet<Hash160>,
}

impl ProbeSink {
    fn new(
        oracle: &[OracleRec],
        watched: &[Watched],
        from: u64,
        scan_to: u64,
        height_by_hash: &HashMap<Hash256, u64>,
        progress: Arc<ScanProgress>,
    ) -> Self {
        // Expected: the classified in-range history entries (paying +
        // second-pass spends), capped at what was actually scanned —
        // without `--to` the peer stops at its own tip, which bounds the
        // scan (so the cap is simply the segment end).
        let pending: BTreeSet<Hash256> = oracle
            .iter()
            .flat_map(|o| o.expected.iter())
            .filter(|(_, h)| {
                let h = *h;
                h >= 0 && (h as u64) >= from && (h as u64) <= scan_to
            })
            .map(|(t, _)| *t)
            .collect();
        let pre_range: BTreeSet<Hash256> = oracle
            .iter()
            .flat_map(|o| o.pre_range_spends.iter())
            .copied()
            .collect();
        let mut payment_blocks = BTreeSet::new();
        for w in watched {
            for p in &w.payments {
                let Ok(bh) = Hash256::from_display_hex(&p.block_hash) else {
                    continue;
                };
                let Some(&h) = height_by_hash.get(&bh) else {
                    continue;
                };
                payment_blocks.insert((h, bh));
            }
        }
        Self {
            events: 0,
            progress,
            txs_found: 0,
            item_counts: Vec::new(),
            pending,
            extra: Vec::new(),
            fp: 0,
            fp_txs: Vec::new(),
            warnings: Vec::new(),
            payment_txs: BTreeMap::new(),
            real_txs: Vec::new(),
            consumed: BTreeSet::new(),
            payment_blocks,
            pre_range,
            watch_scripts: watched.iter().map(|w| w.script.clone()).collect(),
            watch_hashes: watched.iter().map(|w| w.hash160).collect(),
        }
    }

    /// Does this tx touch watched material? (P3-A4-10's test: pays a
    /// watched script — exact or p2pkh hash160.)
    fn hits_watched(&self, tx: &RawTx) -> bool {
        tx.outputs.iter().any(|o| {
            self.watch_scripts.iter().any(|s| o.script == **s)
                || p2pkh_hash160(&o.script).is_some_and(|h| self.watch_hashes.contains(&h))
        })
    }
}

impl ScanSink for ProbeSink {
    fn event(&mut self, ev: ScanEvent) {
        self.events += 1;
        self.progress.events.fetch_add(1, Ordering::Relaxed);
        match ev {
            ScanEvent::Tx {
                tx,
                height,
                block_hash,
                ..
            } => {
                let txid = tx.txid();
                self.txs_found += 1;
                self.real_txs.push(txid);
                let items = core_item_count(&tx);
                self.item_counts.push(items);
                let hits = self.hits_watched(&tx);
                if !hits {
                    self.fp += 1;
                    self.fp_txs.push(serde_json::json!({
                        "txid": txid.to_display_hex(),
                        "height": height,
                        "block": block_hash.to_display_hex(),
                    }));
                } else {
                    // The per-utxo spent-state reference: every outpoint a
                    // real (non-FP) delivery consumes (P4F-17, finding 034).
                    for vin in &tx.inputs {
                        self.consumed.insert((vin.prev_out.txid, vin.prev_out.vout));
                    }
                }
                let was_expected = self.pending.remove(&txid);
                // `extra` (phantom): delivered, touches watched material,
                // never expected, not a pre-range spend. FPs (no watched
                // contact) go to the FP census only — the old code's
                // `extra` filter dropped `fp_set` before this split.
                if !was_expected && hits && !self.pre_range.contains(&txid) {
                    self.extra.push(txid);
                }
                // Keep the raw tx only for corpus-payment blocks (the
                // `unmatched_payments` vout check needs them); every other
                // delivered tx is dropped right here, after its match —
                // nothing downstream of the sink needs it (P4-A6-1).
                if self.payment_blocks.contains(&(height, block_hash)) {
                    self.payment_txs
                        .entry((height, block_hash))
                        .or_default()
                        .push(tx);
                }
            }
            ScanEvent::Progress { height } => {
                // Frontier: the highest fully-scanned height (a monotone
                // max — Progress heights never regress). A forward move
                // re-arms the stall clock (P4-G-F4 decision 4).
                let prev = self.progress.frontier.fetch_max(height, Ordering::Relaxed);
                if height > prev {
                    self.progress
                        .last_advance
                        .store(unix_secs() as u64, Ordering::Relaxed);
                }
            }
            ScanEvent::Warning { message } => self.warnings.push(message),
            ScanEvent::Done => {}
        }
    }
}

fn main() -> Result<(), ProbeError> {
    match run_inner() {
        Ok(report) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_default()
            );
            if report["electrum_match"].as_bool() == Some(true) {
                Ok(())
            } else {
                eprintln!("electrum_match is false — see details above");
                Err(ProbeError("electrum match failed".into()))
            }
        }
        Err(e) => {
            eprintln!("scan_probe: {e}");
            Err(ProbeError("operational error".into()))
        }
    }
}

fn run_inner() -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let args = parse_args()?;
    let params = Params::MAINNET;
    let watched = build_watched(&args)?;
    eprintln!(
        "[probe] {} address(es), range {}..{}",
        watched.len(),
        args.from,
        args.to
            .map(|t| t.to_string())
            .unwrap_or_else(|| "peer tip".into())
    );

    let seeds = load_seeds(&args.seeds)?;

    // ---- Phase 1 (async): oracle records + the P2P header segment --------
    let rt = tokio::runtime::Runtime::new()?;
    let (
        anchor,
        terminus,
        oracle,
        headers,
        ep_used,
        hidden_oracle,
        order,
    ) = rt.block_on(async {
        // P4-G-F4 decision 1: handshake every seed now, in parallel, while
        // the Electrum oracle phase runs — since A2-2 the seed list order
        // puts the four slowest handshakes (1.7–5.2 s) first, and the old
        // probe let the first one of them carry the whole header segment.
        // The scores order everything below (segment batches and scan
        // peers); failures sort last but stay a last resort.
        let hs_tasks: Vec<(Endpoint, tokio::task::JoinHandle<SeedScore>)> = seeds
            .iter()
            .map(|ep| {
                let task = tokio::spawn({
                    let ep = ep.clone();
                    async move {
                        let probe = TcpSegmentFetcher::new(params.magic)
                            .with_read_timeout(HANDSHAKE_TIMEOUT);
                        let t = Instant::now();
                        match tokio::time::timeout(HANDSHAKE_TIMEOUT, probe.probe_tip(&ep))
                            .await
                        {
                            Ok(Ok(h)) => SeedScore {
                                ep,
                                ms: Some(t.elapsed().as_millis() as u64),
                                height: h,
                            },
                            Ok(Err(e)) => {
                                eprintln!("[probe] seed handshake {ep}: {e} (sorted last)");
                                SeedScore { ep, ms: None, height: None }
                            }
                            Err(_) => {
                                eprintln!(
                                    "[probe] seed handshake {ep}: over {HANDSHAKE_TIMEOUT:?} (sorted last)"
                                );
                                SeedScore { ep, ms: None, height: None }
                            }
                        }
                    }
                });
                (ep.clone(), task)
            })
            .collect();
        let (host, port) = oracle_host_port(&args)[0];
        let (host2, port2) = oracle_host_port(&args)[1];
        let (host, port, client0) = match ElectrumClient::connect(host, port).await {
            Ok(c) => (host, port, c),
            Err(e) => {
                eprintln!("[probe] electrum {host}:{port} failed ({e}); trying fallback");
                let c = ElectrumClient::connect(host2, port2)
                    .await
                    .map_err(|e| format!("electrum fallback {host2}:{port2}: {e}"))?;
                (host2, port2, c)
            }
        };
        let mut client = client0;
        eprintln!(
            "[probe] electrum {host}:{port} (version {})",
            client.server_version().await?
        );
        let ep_used = format!("{host}:{port}");

        // Anchor: the raw header at `from - 1` (the segment's parent).
        let mut anchor_raw = [0u8; 80];
        client
            .fetch_headers(args.from - 1, args.from, 1, |_, raw| {
                anchor_raw.copy_from_slice(raw);
                Ok(())
            })
            .await?;
        let anchor = decode_raw_header(&anchor_raw)?;
        eprintln!(
            "[probe] anchor @ {}: {}",
            args.from - 1,
            anchor.hash().to_display_hex()
        );

        // Optional terminus: the raw header at `to`, to verify the segment
        // end independently of the peer.
        let terminus = match args.to {
            Some(to) => {
                let mut raw = [0u8; 80];
                client
                    .fetch_headers(to, to + 1, 1, |_, r| {
                        raw.copy_from_slice(r);
                        Ok(())
                    })
                    .await?;
                Some(decode_raw_header(&raw)?.hash())
            }
            None => None,
        };

        // Per-address scripthash history + balance, and the raw tx of every
        // in-range entry so it can be classified (pays a watched script /
        // spends an in-range minted output / neither).
        let watch_scripts: Vec<Vec<u8>> = watched.iter().map(|w| w.script.clone()).collect();
        let mut oracle: Vec<OracleRec> = Vec::with_capacity(watched.len());
        let mut entries: Vec<(usize, HistEntry)> = Vec::new();
        for (wi, w) in watched.iter().enumerate() {
            let scripthash = scripthash_of_script(&w.script).to_display_hex();
            let hist = client.scripthash_get_history(&scripthash).await?;
            let bal = client.scripthash_get_balance(&scripthash).await?;
            for h in &hist {
                let hi = h.height;
                if hi < 0 || (hi as u64) < args.from {
                    continue;
                }
                if args.to.is_some_and(|t| (hi as u64) > t) {
                    continue;
                }
                let raw = client.tx_get_raw(&h.tx_hash).await.map_err(|e| {
                    format!(
                        "blockchain.transaction.get {}: {e}",
                        h.tx_hash.to_display_hex()
                    )
                })?;
                let tx = RawTx::decode(&mut Decoder::new(&raw))
                    .map_err(|e| format!("decoding raw tx {}: {e}", h.tx_hash.to_display_hex()))?;
                let watched_vouts: Vec<u32> = tx
                    .outputs
                    .iter()
                    .enumerate()
                    .filter(|(_, o)| watch_scripts.contains(&o.script))
                    .map(|(i, _)| i as u32)
                    .collect();
                let inputs: Vec<(Hash256, u32)> = tx
                    .inputs
                    .iter()
                    .map(|i| (i.prev_out.txid, i.prev_out.vout))
                    .collect();
                entries.push((
                    wi,
                    HistEntry {
                        txid: h.tx_hash,
                        height: hi,
                        watched_vouts,
                        inputs,
                        tx_type: tx.tx_type,
                        hidden: tx.hidden_from_filtered_blocks(),
                    },
                ));
            }
            oracle.push(OracleRec {
                scripthash,
                expected: Vec::new(),
                pre_range_spends: Vec::new(),
                balance_sats: bal.confirmed_sats as i128 + bal.unconfirmed_sats as i128,
            });
        }
        classify_entries(&entries, &mut oracle);
        // Hidden-from-filtered-blocks txs the oracle fetched (a v3 tx of type
        // > 5): Core drops them from every filtered block, so the P2P scan can
        // never deliver them. Mapped here (txid -> height, type) so the match
        // lists them as hidden_expected rather than missing (P4-A1-F1).
        let hidden_oracle: BTreeMap<Hash256, (i64, u16)> = entries
            .iter()
            .filter(|(_, e)| e.hidden)
            .map(|(_, e)| (e.txid, (e.height, e.tx_type)))
            .collect();
        for (wi, o) in oracle.iter().enumerate() {
            eprintln!(
                "[probe] {} expected={} pre_range_spends={}",
                watched[wi].address,
                o.expected.len(),
                o.pre_range_spends.len()
            );
        }

        // Order the seeds by handshake latency: fastest first, failures
        // last (P4-G-F4 decision 1).
        let mut order: Vec<SeedScore> = Vec::with_capacity(seeds.len());
        for (ep, task) in hs_tasks {
            match task.await {
                Ok(s) => order.push(s),
                Err(e) => {
                    eprintln!("[probe] seed handshake {ep}: probe task failed ({e}) (sorted last)");
                    order.push(SeedScore { ep, ms: None, height: None });
                }
            }
        }
        // Option<u64> ascending would put the failed handshakes (None)
        // FIRST — Option orders None < Some — so map None to a sentinel:
        // fastest first, failures last.
        order.sort_by_key(|s| s.ms.unwrap_or(u64::MAX));
        {
            let parts: Vec<String> = order
                .iter()
                .map(|s| match (s.ms, s.height) {
                    (Some(ms), Some(h)) => format!("{}={ms}ms@h{h}", s.ep),
                    (Some(ms), None) => format!("{}={ms}ms", s.ep),
                    (None, _) => format!("{}=failed", s.ep),
                })
                .collect();
            eprintln!("[probe] seeds by handshake: {}", parts.join(", "));
        }

        // The header segment: only what [from..] needs (P4-G-F4 decision 2):
        // 2,000-header batches from the fastest seeds, in order. A batch
        // over 10 s is asked again from the next peer — a trickle peer
        // never trips the session read timeout, so the wall clock is the
        // guard. One stderr line per 100,000 headers (height, headers/s,
        // serving peer).
        let fetcher =
            TcpSegmentFetcher::new(params.magic).with_read_timeout(Duration::from_secs(60));
        let max = args
            .to
            .map(|t| (t - args.from + 1) as usize)
            .unwrap_or(MAX_SEGMENT_HEADERS);
        let stop = terminus.unwrap_or(BlockHash::ZERO);
        let t_seg = Instant::now();
        let mut headers: Vec<BlockHeader> = Vec::new();
        let mut cursor = anchor.hash();
        let mut height = args.from;
        let mut next_progress = SEG_PROGRESS_EVERY;
        while headers.len() < max {
            let want = SEG_BATCH_HEADERS.min(max - headers.len());
            let mut got: Option<(Vec<BlockHeader>, String)> = None;
            for s in &order {
                let ep = &s.ep;
                let res = tokio::time::timeout(
                    SEG_BATCH_TIMEOUT,
                    fetcher.fetch_headers(ep, cursor, height, want, stop),
                )
                .await;
                match res {
                    Ok(Ok(hdrs)) if !hdrs.is_empty() => {
                        got = Some((hdrs, ep.to_string()));
                        break;
                    }
                    Ok(Ok(_)) => eprintln!(
                        "[probe] {ep}: empty batch @ h{height} (at/behind its tip), trying next seed"
                    ),
                    Ok(Err(e)) => eprintln!("[probe] {ep}: batch @ h{height}: {e}"),
                    Err(_) => eprintln!(
                        "[probe] {ep}: batch @ h{height} over {SEG_BATCH_TIMEOUT:?}, asking the next peer"
                    ),
                }
            }
            let Some((hdrs, who)) = got else {
                if headers.is_empty() {
                    return Err("no seed returned the header segment".into());
                }
                // Every seed is at/behind its tip: the segment is complete.
                eprintln!(
                    "[probe] segment ends @ h{}: every seed at/behind its tip",
                    height - 1
                );
                break;
            };
            // Chain link before appending (the global check below re-verifies).
            if hdrs[0].prev_block != cursor {
                return Err(format!(
                    "segment batch from {who} does not chain to the cursor (got {}, want {})",
                    hdrs[0].prev_block.to_display_hex(),
                    cursor.to_display_hex()
                )
                .into());
            }
            let last = *hdrs.last().ok_or("batch reported non-empty but is empty (impossible)")?;
            cursor = last.hash();
            height = args.from + headers.len() as u64 + hdrs.len() as u64;
            headers.extend(hdrs);
            if headers.len() >= next_progress {
                let secs = t_seg.elapsed().as_secs_f64();
                eprintln!(
                    "[probe] segment: {} headers @ h{height} ({:.1} headers/s) via {who}",
                    headers.len(),
                    headers.len() as f64 / secs
                );
                next_progress += SEG_PROGRESS_EVERY;
            }
        }
        Ok::<_, Box<dyn std::error::Error>>(
            (anchor, terminus, oracle, headers, ep_used, hidden_oracle, order),
        )
    })?;
    drop(rt);

    // ---- Segment integrity ------------------------------------------------
    for (i, h) in headers.iter().enumerate() {
        if i == 0 {
            if h.prev_block != anchor.hash() {
                return Err(format!(
                    "segment does not chain to the anchor (got {}, want {})",
                    h.prev_block.to_display_hex(),
                    anchor.hash().to_display_hex()
                )
                .into());
            }
        } else if h.prev_block != headers[i - 1].hash() {
            return Err("segment has a broken prev-hash chain".into());
        }
    }
    if let Some(term) = terminus {
        let last = headers.last().ok_or("empty segment (checked above)")?;
        if last.hash() != term {
            return Err(format!(
                "segment end mismatch: peer last={}, oracle terminus={}",
                last.hash().to_display_hex(),
                term.to_display_hex()
            )
            .into());
        }
    }
    let blocks_scanned = headers.len() as u64;
    let scan_to = args.from + blocks_scanned - 1;
    let height_by_hash: HashMap<Hash256, u64> = headers
        .iter()
        .enumerate()
        .map(|(i, h)| (h.hash(), args.from + i as u64))
        .collect();
    eprintln!(
        "[probe] segment: {blocks_scanned} blocks @ {}..{scan_to}",
        args.from
    );

    // ---- Phase 2 (sync): connect scan peers, run the scanner -------------
    let store = RangeHeaders {
        base: args.from,
        headers,
    };
    // P4F-15 (finding 030): ONE shared height index for the whole run —
    // before, each peer decoded the entire range into its own
    // `BTreeMap` (four copies for a full-history restore).
    let index = rl_spv::scan::tcp::HeightIndex::build(&store, args.from)
        .map_err(|e| format!("height index: {e}"))?;
    let mut peers: Vec<Box<dyn ScanPeer>> = Vec::new();
    let mut peer_stats: Vec<Arc<PeerStats>> = Vec::new();
    let t0 = Instant::now();
    // P6-F013 (finding 013 items 2 and 4): the probe's scan peers share
    // ONE bounded inbound channel — the scanner drains it every round
    // and the quiet branch BLOCKS on it for one beat (waking on a peer
    // message) instead of sleep-polling; a full channel pushes back into
    // TCP instead of a peer queueing without limit.
    //
    // P6-X33: the peers report into `wire`; `count_and_forward` (started
    // below, once the peers are up) counts each payload into its peer's
    // stats and passes it on to `inbound`, the inbox the scanner drains.
    let inbound = rl_spv::scan::tcp::session_inbound();
    let wire = rl_spv::scan::tcp::session_inbound();
    // P4-G-F4 decision 3: the scan peers are the fastest `--peers` of the
    // handshake order (a failed handshake is still tried — a seed can fail
    // a probe and answer a real connect).
    for s in &order {
        if peers.len() >= args.peers {
            break;
        }
        match TcpScanPeer::connect_proxied_inbound(
            params.magic,
            s.ep.clone(),
            index.clone(),
            rl_p2p::peer::transport::Proxy::None,
            wire.clone(),
            peers.len(),
        ) {
            Ok(p) => {
                eprintln!(
                    "[probe] scan peer up: {} (handshake probe {})",
                    s.ep,
                    match s.ms {
                        Some(ms) => format!("{ms} ms"),
                        None => "failed".to_string(),
                    }
                );
                let stats = PeerStats::new(s.ep.to_string());
                peers.push(Box::new(LoggingPeer {
                    inner: Box::new(p),
                    name: s.ep.to_string(),
                    t0,
                    stats: stats.clone(),
                }));
                peer_stats.push(stats);
            }
            Err(e) => eprintln!("[probe] {}: {e}", s.ep),
        }
    }
    let n_peers = peers.len();
    if n_peers < policy::MIN_SCAN_PEERS {
        return Err(format!(
            "need at least {} scan peers, connected {n_peers}",
            policy::MIN_SCAN_PEERS
        )
        .into());
    }
    let watch = WatchSet {
        hash160s: watched.iter().map(|w| w.hash160).collect(),
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };
    let forward_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let (wire, scan) = (wire.clone(), inbound.clone());
        let (stats, stop) = (peer_stats.clone(), forward_stop.clone());
        std::thread::spawn(move || count_and_forward(&wire, &scan, &stats, &stop));
    }
    let clock: Box<dyn Fn() -> u32> = Box::new(unix_secs);
    let mut scanner = Scanner::new(
        store,
        peers,
        watch,
        PROBE_PARTITION_KEY,
        StdRng::seed_from_u64(RNG_SEED),
        clock,
        args.from,
        ScanControl::default(),
    )?
    .attach_inbound(inbound);
    let t0 = Instant::now();
    // ---- Streaming event processing (P4-A6-1) -----------------------------
    // A full-history scan delivers ~1.5M events. The old shape — a `VecSink`
    // holding every event, then a second `Vec` cloning every raw tx while
    // the sink was still alive — kept the matched transactions of the whole
    // chain in memory twice at once (12 GB peak on the 3-address corpus).
    // The report only needs per-txid sets, per-tx item counts and one raw
    // tx per corpus-payment block, so `ProbeSink` accumulates those inline
    // and drops each RawTx as soon as it is consumed.
    let progress = Arc::new(ScanProgress {
        frontier: AtomicU64::new(args.from),
        events: AtomicU64::new(0),
        last_advance: AtomicU64::new(unix_secs() as u64),
    });
    // P4-G-F4 decision 4: the scan runs synchronously, so a reporter
    // thread observes the shared progress: one stderr line every 60 s
    // (frontier height, events, per-peer bytes and messages since the last
    // line), and a stalled scan dies with a diagnosis instead of riding
    // the suite's outer timeout. The stall test is a frozen frontier for
    // 600 s AND near-silence: after pass 1 the later passes (the minted
    // rescan, the defence) drain with NO Progress events — a frozen
    // frontier alone would be healthy — so the exit additionally requires
    // less than STALL_BYTE_BUDGET across all peers since the frontier last
    // advanced (a draining pass moves MB; a trickle peer trickles).
    {
        let progress = progress.clone();
        let peer_stats = peer_stats.clone();
        let from = args.from;
        std::thread::spawn(move || {
            let mut last_msgs = vec![0u64; peer_stats.len()];
            let mut last_bytes = vec![0u64; peer_stats.len()];
            let mut base_frontier = from;
            let mut base_bytes: u64 = 0;
            loop {
                std::thread::sleep(Duration::from_secs(SCAN_PROGRESS_SECS));
                let frontier = progress.frontier.load(Ordering::Relaxed);
                let events = progress.events.load(Ordering::Relaxed);
                let now = unix_secs() as u64;
                let total_bytes: u64 = peer_stats
                    .iter()
                    .map(|ps| ps.bytes.load(Ordering::Relaxed))
                    .sum();
                if frontier > base_frontier {
                    base_frontier = frontier;
                    base_bytes = total_bytes;
                }
                let mut per_peer: Vec<String> = Vec::with_capacity(peer_stats.len());
                for (i, ps) in peer_stats.iter().enumerate() {
                    let msgs = ps.msgs.load(Ordering::Relaxed);
                    let bytes = ps.bytes.load(Ordering::Relaxed);
                    let d_msgs = msgs - last_msgs[i];
                    let d_bytes = bytes - last_bytes[i];
                    last_msgs[i] = msgs;
                    last_bytes[i] = bytes;
                    let last_age = now.saturating_sub(ps.last_msg_at.load(Ordering::Relaxed));
                    per_peer.push(format!(
                        "{} {}m/{}B (last msg {last_age}s ago)",
                        ps.name, d_msgs, d_bytes
                    ));
                }
                let at_tip = frontier >= scan_to;
                eprintln!(
                    "[probe] scan: frontier h{frontier} ({} blocks, {} events{}) | {}",
                    frontier.saturating_sub(from),
                    events,
                    if at_tip { ", at terminus" } else { "" },
                    per_peer.join(" ")
                );
                let idle = now.saturating_sub(progress.last_advance.load(Ordering::Relaxed));
                if idle < SCAN_STALL_SECS {
                    continue;
                }
                let since_advance = total_bytes.saturating_sub(base_bytes);
                if since_advance >= STALL_BYTE_BUDGET {
                    // Still moving: a later pass is draining — no Progress
                    // events expected, but the wire is busy. Keep reporting.
                    continue;
                }
                eprintln!(
                    "[probe] scan STALLED: frontier h{frontier} unchanged for {idle}s and only {since_advance} B crossed the wire since it last moved"
                );
                let mut silent: Vec<String> = Vec::new();
                let mut trickle: Vec<String> = Vec::new();
                for (i, ps) in peer_stats.iter().enumerate() {
                    let msgs = ps.msgs.load(Ordering::Relaxed);
                    let bytes = ps.bytes.load(Ordering::Relaxed);
                    let d_msgs = msgs - last_msgs[i];
                    let d_bytes = bytes - last_bytes[i];
                    let last_age = now.saturating_sub(ps.last_msg_at.load(Ordering::Relaxed));
                    // Per-line budget: the stall byte budget spread over the
                    // lines that make up the stall window (600 s / 60 s =
                    // 10 lines).
                    let line_budget = STALL_BYTE_BUDGET / (SCAN_STALL_SECS / SCAN_PROGRESS_SECS);
                    let marker = if d_bytes == 0 {
                        silent.push(ps.name.clone());
                        "  <- SILENT"
                    } else if d_bytes < line_budget {
                        trickle.push(ps.name.clone());
                        "  <- TRICKLE"
                    } else {
                        ""
                    };
                    eprintln!(
                        "[probe]   {} — {} msgs / {} B total, {} msgs / {} B since last line, last msg {last_age}s ago{marker}",
                        ps.name, msgs, bytes, d_msgs, d_bytes
                    );
                }
                eprintln!(
                    "[probe] scan stalled at h{frontier} (silent: {}trickle: {}) — exiting 1",
                    silent.join(", "),
                    trickle.join(", ")
                );
                // The verdict is made on the reporter thread while the main
                // thread is blocked inside the synchronous scan: there is
                // no caller left to return a Result to, so the process
                // exits here (P4-G-F4 decision 4's exit 1).
                #[allow(clippy::disallowed_methods)] // P4-G-F4: no caller to return to
                std::process::exit(1);
            }
        });
    }
    let mut sink = ProbeSink::new(
        &oracle,
        &watched,
        args.from,
        scan_to,
        &height_by_hash,
        progress,
    );
    let ran = scanner.run(&mut sink);
    forward_stop.store(true, Ordering::Release);
    ran?;
    let ms = t0.elapsed().as_millis() as u64;
    let reloads = scanner.filter_loads().saturating_sub(1);
    eprintln!(
        "[probe] scan done in {ms} ms ({} events, {} reload events)",
        sink.events,
        scanner.filter_loads()
    );

    // Item census over the delivered txs (P3-A4-8): how many items Core
    // tests per tx — the population the filters actually screened.
    let item_counts: Vec<usize> = sink.item_counts;
    let items_sum: usize = item_counts.iter().sum();
    let mut sorted_items = item_counts.clone();
    sorted_items.sort_unstable();
    let items_median = sorted_items
        .get(sorted_items.len() / 2)
        .copied()
        .unwrap_or(0);
    let items_max = sorted_items.last().copied().unwrap_or(0);
    let mut items_hist: BTreeMap<usize, usize> = BTreeMap::new();
    for c in &item_counts {
        *items_hist.entry(*c).or_insert(0) += 1;
    }

    // Bloom figures: recompute the initial load with the same seed the
    // scanner used in `new`, so the shares are identical to what was sent.
    let watch_stats = WatchSet {
        hash160s: watched.iter().map(|w| w.hash160).collect(),
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };
    let ids: Vec<usize> = (0..n_peers).collect();
    let load = policy::load(
        &watch_stats,
        &ids,
        &PROBE_PARTITION_KEY,
        &mut StdRng::seed_from_u64(RNG_SEED),
    )?;
    // P6-X157: the real elements, pubkeys included (the probe watches by
    // address, so it has none).
    let elements: usize = load.shares.iter().map(|s| s.real_count()).sum();
    let decoys: usize = load.shares.iter().map(|s| s.decoys.len()).sum();

    // ---- Match against the oracles ---------------------------------------
    // `hidden_expected`: oracle-expected txs the scan never delivered because
    // they are hidden from every filtered block (a v3 tx of type > 5 — Core
    // drops them from `CMerkleBlock`'s allowed set). A P2P filtered scan
    // structurally cannot deliver them; the product covers them with the
    // hidden-tx catch-up / `restore --fast`. Listed, not a mismatch (P4-A1-F1).
    // `missing`: the classified in-range history entries (paying +
    // second-pass spends) the scan never delivered for any other reason — the
    // sink's `pending` set (expected minus delivered) minus the hidden ones,
    // still in txid order.
    let (missing, hidden_expected) = split_hidden_missing(&sink.pending, &hidden_oracle);
    for h in &hidden_expected {
        eprintln!(
            "[probe] hidden-from-filtered-blocks: v3 type {} @ h{} {} expected missing from the P2P scan (Core drops it from every filtered block; ElectrumX catch-up / restore --fast covers it)",
            h["type"], h["height"], h["txid"]
        );
    }
    // `extra`: delivered txids that touch watched material yet the oracle
    // never expected — phantom payments/spends. Bloom false positives
    // (delivered txs that reference no watched output at all) are
    // unobservable noise — reported separately as `fp_observed` and
    // re-checked by the defence pass — and must not fail the match. A tx
    // whose only contact is an input (a spend of a watched outpoint) is in
    // the oracle by construction: the oracle classifies every such history
    // entry as `expected` or `pre_range_spends`, so dropping it here loses
    // nothing. Classified in the sink as events arrive; sorted into the
    // old BTreeSet iteration order (ascending txid).
    let mut extra = std::mem::take(&mut sink.extra);
    extra.sort();
    let extra: Vec<String> = extra.iter().map(|t| t.to_display_hex()).collect();

    // Corpus payments whose block lies inside the scanned segment.
    let mut unmatched_payments: Vec<serde_json::Value> = Vec::new();
    let mut in_range_payments = 0usize;
    for w in &watched {
        for p in &w.payments {
            let bh = match Hash256::from_display_hex(&p.block_hash) {
                Ok(b) => b,
                Err(e) => {
                    unmatched_payments.push(serde_json::json!({
                        "address": w.address,
                        "block_hash": p.block_hash,
                        "reason": format!("bad block_hash: {e}")
                    }));
                    continue;
                }
            };
            let Some(height) = height_by_hash.get(&bh) else {
                continue; // payment outside the scanned segment
            };
            in_range_payments += 1;
            // Every delivered tx of this block the sink kept — the old
            // code's `txs.iter().any(...)` over the whole delivery list.
            let ok = sink.payment_txs.get(&(*height, bh)).is_some_and(|vxs| {
                vxs.iter().any(|tx| {
                    tx.outputs
                        .get(p.vout as usize)
                        .is_some_and(|o| o.value == p.value_sats && o.script == w.script)
                })
            });
            if !ok {
                unmatched_payments.push(serde_json::json!({
                    "address": w.address,
                    "block_hash": p.block_hash,
                    "vout": p.vout,
                    "value_sats": p.value_sats,
                    "height": height,
                }));
            }
        }
    }

    let ProbeSink {
        txs_found,
        fp,
        fp_txs,
        warnings,
        real_txs,
        consumed,
        ..
    } = sink;

    let balance_sats: i128 = oracle.iter().map(|o| o.balance_sats).sum();
    let blocks_per_sec = if ms == 0 {
        0.0
    } else {
        blocks_scanned as f64 / (ms as f64 / 1000.0)
    };
    // Per-peer privacy stats (P4-A2-4): from each peer's LATEST load —
    // real elements, decoys, and its share of the real set — plus the
    // false-positive matches each peer's filter produced (a delivered tx
    // that touches no watched material, attributed to the peer whose
    // filter matched it first).
    let mut latest_per_peer: BTreeMap<usize, (u32, u32)> = BTreeMap::new();
    for t in scanner.load_traces() {
        latest_per_peer.insert(t.peer, (t.real_elements, t.decoys));
    }
    let total_real: u64 = latest_per_peer.values().map(|(r, _)| *r as u64).sum();
    let mut fp_by_peer: BTreeMap<usize, u64> = BTreeMap::new();
    // P4-A6-F1: the probe's bounded sink (P4-A6-1) holds no `txs` vector —
    // the FP census rows are the delivered false-positive population, and
    // the scanner attributes each to the peer whose filter matched it.
    for row in &fp_txs {
        let Some(hex) = row["txid"].as_str() else {
            continue;
        };
        let Ok(txid) = Hash256::from_display_hex(hex) else {
            continue;
        };
        let Some(p) = scanner.delivered_peer(&txid) else {
            continue;
        };
        *fp_by_peer.entry(p).or_insert(0) += 1;
    }
    let per_peer: Vec<serde_json::Value> = latest_per_peer
        .iter()
        .map(|(p, (real, decoys))| {
            serde_json::json!({
                "peer": p,
                "elements": real,
                "decoys": decoys,
                "fp_matches": fp_by_peer.get(p).copied().unwrap_or(0),
                "share_pct": if total_real == 0 {
                    0.0
                } else {
                    *real as f64 / total_real as f64 * 100.0
                },
            })
        })
        .collect();

    let report = serde_json::json!({
        "addresses": watched.iter().map(|w| w.address.clone()).collect::<Vec<_>>(),
        "blocks_scanned": blocks_scanned,
        "txs_found": txs_found,
        "balance_sats": balance_sats,
        "electrum_match": missing.is_empty() && extra.is_empty() && unmatched_payments.is_empty(),
        "ms": ms,
        "peers": n_peers,
        "bloom": {
            "elements": elements,
            "decoys": decoys,
            "partitions": n_peers,
            "reloads": reloads,
            "fp_observed": fp,
            "load_traces": scanner
            .load_traces()
            .iter()
            .map(|t| {
                serde_json::json!({
                    "peer": t.peer,
                    "elements": t.elements,
                    "bytes": t.bytes,
                    "hashes": t.n_hash_funcs,
                })
            })
            .collect::<Vec<_>>(),
            "per_peer": per_peer,
            "filteradds_since_load": scanner.filteradds_since_load().to_vec(),
            "items_per_tx": {
                "n": item_counts.len(),
                "avg": if item_counts.is_empty() {
                    0.0
                } else {
                    items_sum as f64 / item_counts.len() as f64
                },
                "median": items_median,
                "max": items_max,
                "hist": items_hist
                    .iter()
                    .map(|(c, n)| serde_json::json!({"items": c, "txs": n}))
                    .collect::<Vec<_>>(),
            },
        },
        "details": {
            "range": {"from": args.from, "to": scan_to},
            "electrum": ep_used,
            "scripthashes": oracle.iter().map(|o| o.scripthash.clone()).collect::<Vec<_>>(),
            "in_range_payments": in_range_payments,
            "pre_range_spends": oracle
                .iter()
                .flat_map(|o| o.pre_range_spends.iter().map(|t| t.to_display_hex()))
                .collect::<Vec<_>>(),
            "missing_from_scan": missing,
            "extra_in_scan": extra,
            "hidden_expected": hidden_expected,
            "unmatched_payments": unmatched_payments,
            // P4F-17 (finding 034): the delivered-txid set and the per-utxo
            // spent-state reference, so the harness compares sets (and both
            // differences) instead of a derived count.
            "real_txs": real_txs.iter().map(|t| t.to_display_hex()).collect::<Vec<_>>(),
            "utxos_consumed": consumed
                .iter()
                .map(|(t, n)| serde_json::json!({"txid": t.to_display_hex(), "n": n}))
                .collect::<Vec<_>>(),
            "fp_txs": fp_txs,
            "warnings": warnings,
            "blocks_per_sec": blocks_per_sec,
        },
    });
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P6-X33: payloads that cross the shared inbox are counted into
    /// their peer's stats (the reporter's stall test reads them) and
    /// reach the scanner's inbox in order.
    #[test]
    fn shared_inbox_payloads_are_counted_per_peer_and_forwarded_in_order() {
        let wire = rl_spv::scan::tcp::session_inbound();
        let scan = rl_spv::scan::tcp::session_inbound();
        let stats = vec![PeerStats::new("a"), PeerStats::new("b")];
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let h = |n: u8| Hash256::from_stored([n; 32]);
        wire.send((0, ScanMessage::NotFound(h(1))));
        wire.send((1, ScanMessage::NotFound(h(2))));
        wire.send((1, ScanMessage::NotFound(h(3))));
        let t = {
            let (wire, scan) = (wire.clone(), scan.clone());
            let (stats, stop) = (stats.clone(), stop.clone());
            std::thread::spawn(move || count_and_forward(&wire, &scan, &stats, &stop))
        };
        let mut got = Vec::new();
        for _ in 0..3 {
            let (i, msg) = scan
                .recv_timeout(Duration::from_secs(30))
                .expect("forwarded");
            let ScanMessage::NotFound(x) = msg else {
                panic!("the payload is passed on unchanged");
            };
            got.push((i, x));
        }
        stop.store(true, Ordering::Release);
        t.join().unwrap();
        assert_eq!(got, vec![(0, h(1)), (1, h(2)), (1, h(3))]);
        assert_eq!(stats[0].msgs.load(Ordering::Relaxed), 1);
        assert_eq!(stats[1].msgs.load(Ordering::Relaxed), 2);
        assert_eq!(stats[0].bytes.load(Ordering::Relaxed), 32);
        assert_eq!(stats[1].bytes.load(Ordering::Relaxed), 64);
        assert!(stats[1].last_msg_at.load(Ordering::Relaxed) > 0);
    }

    // The actual failing tx from A1-4's live run (S2 run 2's future: 1 RTM to
    // /0/8, change to /1/6) — a v3 type-7 (future) tx at h1466251.
    const HIDDEN_HEX: &str = "8d17616744fc3e1f3ac4b93693806630739c0898882345bd356da65141ca9c07";
    // A normal v1 (type 0) txid: never hidden.
    const V1_HEX: &str = "0000000000000000000000000000000000000000000000000000000000000001";

    #[test]
    fn missing_v3_type7_is_hidden_expected_not_a_mismatch() {
        // A missing v3 type-7 (future) tx is hidden from every filtered block:
        // it lands in hidden_expected (txid, height, type), and `missing` stays
        // empty — so electrum_match is unaffected by it.
        let pending = BTreeSet::from([Hash256::from_display_hex(HIDDEN_HEX).unwrap()]);
        let hidden = BTreeMap::from([(
            Hash256::from_display_hex(HIDDEN_HEX).unwrap(),
            (1466251i64, 7u16),
        )]);
        let (missing, hidden_expected) = split_hidden_missing(&pending, &hidden);
        assert!(missing.is_empty(), "a hidden tx must not be a mismatch");
        assert_eq!(hidden_expected.len(), 1);
        assert_eq!(hidden_expected[0]["txid"], HIDDEN_HEX);
        assert_eq!(hidden_expected[0]["height"], 1466251);
        assert_eq!(hidden_expected[0]["type"], 7);
    }

    #[test]
    fn missing_v1_tx_is_still_a_mismatch() {
        // A missing v1 (type 0) tx is NOT hidden: it is a genuine mismatch —
        // it stays in `missing`, and hidden_expected stays empty.
        let pending = BTreeSet::from([Hash256::from_display_hex(V1_HEX).unwrap()]);
        let hidden: BTreeMap<Hash256, (i64, u16)> = BTreeMap::new();
        let (missing, hidden_expected) = split_hidden_missing(&pending, &hidden);
        assert_eq!(missing, vec![V1_HEX]);
        assert!(hidden_expected.is_empty());
    }

    #[test]
    fn mixed_pending_splits_hidden_and_mismatch() {
        // One hidden (v3 t7) plus one normal (v1) missing tx: hidden_expected
        // gets the former, missing keeps the latter.
        let hidden_txid = Hash256::from_display_hex(HIDDEN_HEX).unwrap();
        let v1_txid = Hash256::from_display_hex(V1_HEX).unwrap();
        let pending = BTreeSet::from([hidden_txid, v1_txid]);
        let hidden = BTreeMap::from([(hidden_txid, (1466251i64, 7u16))]);
        let (missing, hidden_expected) = split_hidden_missing(&pending, &hidden);
        assert_eq!(missing, vec![V1_HEX]);
        assert_eq!(hidden_expected.len(), 1);
        assert_eq!(hidden_expected[0]["txid"], HIDDEN_HEX);
        assert_eq!(hidden_expected[0]["type"], 7);
    }
}
