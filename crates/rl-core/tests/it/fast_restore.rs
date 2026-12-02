//! P4-A1-3 acceptance (fake Electrum): verified history becomes wallet
//! events (PLAN §5.11).
//!
//! - `proven_history_restores_same_ledger_rows_as_p2p_scan` — a fully
//!   proven Electrum history restores exactly the ledger rows a scripted
//!   P2P scan would, without touching the P2P scan, and persists the
//!   verified tip as `scanned_height`.
//! - `one_unproven_item_falls_back_with_warning_and_keeps_nothing` — one
//!   entry that fails verification (`Unproven`) yields an
//!   `ElectrumDisagreement` and the P2P fallback; nothing Electrum said
//!   is kept (the forged txid never reaches the ledger, the real payment
//!   lands exactly once — via the fallback).
//! - `history_over_the_cap_falls_back_to_p2p_and_keeps_nothing` — a
//!   history over the per-address cap is refused before any proof is
//!   asked (P6-V40a) and the P2P fallback runs; nothing is kept.
//! - `tip_disagreement_falls_back_with_warning` — a server whose tip
//!   header does not hash to ours is refused before any history is
//!   asked, with the same warning + fallback.
//! - `gap_growth_reasks_the_newly_marked_window` — a payment observed in
//!   the proven history marks its payee; the grown window's new
//!   scripthash is re-asked until it stops growing (decision 3).
//! - `scanned_height_set_skips_the_fast_path` — a wallet with a
//!   persisted resume point never asks Electrum; the P2P scan resumes
//!   from `scanned_height + 1` as today.
//! - `real_mainnet_payment_weaves_into_the_fast_path` — fixture A
//!   (`test-vectors/electrum/mainnet_odd_block.json`, mainnet h1468756,
//!   captured read-only from x1.raptoreum.com): the REAL payment (real
//!   wire bytes, 510491486 sats to a real p2pkh hash160) is woven into
//!   the scripted chain, served as real bytes with a folding merkle
//!   branch, and the restored wallet books exactly that output.
//!
//! - `refused_tls_key_restores_from_the_second_server` and
//!   `a_refused_only_server_falls_back_like_an_unreachable_one` (P6-V31):
//!   a server whose TLS key doesn't match its pin is handled exactly like
//!   an unreachable one — the next server restores, or the P2P scan runs —
//!   with one plain sentence, and the refusal noted in the pin file.
//!
//! No live network: the Electrum server is a plain-TCP JSON-line fake on
//! a loopback port, driven from a `std::thread` (P6-V31's TLS front is a
//! loopback TLS terminator in front of one).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_core::api::{CoreWarning, Event, SyncPhase};
use rl_core::electrum_pins::{ElectrumPins, Refusal};
use rl_core::spv::{
    ClPhase, ELECTRUM_TOO_SLOW, ElectrumConfig, FastRestoreStatus, HeaderPhase, MempoolPhase,
    ScanPhase, SpvError, SpvEvent, SpvRuntime, SpvSide, WalletWatch, spv_fast_restore_progress,
    spv_fast_restore_status,
};
use rl_core::{Address, Chain, Params};
use rl_electrum::scripthash_of_script;
use rl_primitives::block::{Block, BlockHeader};
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::merkle::merkle_root;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::scan::scanner::p2pkh_hash160;
use rl_spv::store::Store;
use rl_store::WalletDb;
use rl_wallet::ledger::{Ledger, TxStatus};
use serde_json::{Value, json};
use tokio::sync::broadcast;

/// Tip height of the scripted chain (12 headers at heights `0..=11`).
const TIP: u64 = 11;

// ---------------------------------------------------------------------------
// scenario: a 12-block chain with two payments (heights 3 and 5)

/// One address under test: `i` fills all 20 bytes of the hash160.
fn addr(i: u8) -> Hash160 {
    Hash160::of(&[i; 20])
}

fn p2pkh_script(h: &Hash160) -> Vec<u8> {
    let mut s = vec![0x76u8, 0xa9, 0x14];
    s.extend_from_slice(h.as_bytes());
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

/// A synthetic payment of 1 RTM to the P2PKH `payee`; `tag` keeps every
/// txid distinct.
fn pay_tx(payee: &Hash160, tag: u8) -> RawTx {
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Txid::from_stored([tag; 32]),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        outputs: vec![TxOut {
            value: 100_000_000,
            script: p2pkh_script(payee),
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// The scripted chain: 12 headers, each block holding two txs. The
/// payments sit at pos 1 of blocks 3 and 5 (so each Merkle branch is
/// `[the other txid]`).
struct Scenario {
    blocks: Vec<BlockHeader>,
    block_txids: Vec<Vec<Hash256>>,
    pay_a: (RawTx, u64),
    pay_b: (RawTx, u64),
}

fn scenario() -> Scenario {
    let (a, b) = (addr(1), addr(2));
    let pay_a = pay_tx(&a, 1);
    let pay_b = pay_tx(&b, 2);
    let mut blocks = Vec::with_capacity(TIP as usize + 1);
    let mut block_txids = Vec::with_capacity(TIP as usize + 1);
    let mut prev = Hash256::ZERO;
    for h in 0..=TIP {
        let txs: Vec<RawTx> = match h {
            3 => vec![pay_tx(&addr(9), 10 + h as u8), pay_a.clone()],
            5 => vec![pay_tx(&addr(9), 10 + h as u8), pay_b.clone()],
            _ => vec![
                pay_tx(&addr(9), 10 + h as u8),
                pay_tx(&addr(9), 100 + h as u8),
            ],
        };
        let txids: Vec<Hash256> = txs.iter().map(RawTx::txid).collect();
        let blk = BlockHeader {
            version: 0,
            prev_block: prev,
            merkle_root: merkle_root(&txids),
            time: (h * 10) as u32,
            bits: 0x207_ffff,
            nonce: h as u32,
        };
        prev = blk.hash();
        blocks.push(blk);
        block_txids.push(txids);
    }
    Scenario {
        blocks,
        block_txids,
        pay_a: (pay_a, 3),
        pay_b: (pay_b, 5),
    }
}

// ---------------------------------------------------------------------------
// hex + Merkle helpers (rule 7: wire bytes as-is; only Display reverses)

fn hex_encode(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

fn header_hex(h: &BlockHeader) -> String {
    let mut e = Encoder::new();
    h.encode(&mut e).unwrap();
    hex_encode(&e.finish())
}

fn tx_raw_hex(tx: &RawTx) -> String {
    let mut e = Encoder::new();
    tx.encode(&mut e).unwrap();
    hex_encode(&e.finish())
}

/// The Electrum scripthash of the p2pkh script for `h` (display hex) —
/// exactly the string the client sends.
fn sh_of(h: &Hash160) -> String {
    scripthash_of_script(&p2pkh_script(h)).to_display_hex()
}

/// `pair(left, right)` as `rl-primitives` computes it: `sha256d(l ‖ r)`.
fn pair_pub(left: &Hash256, right: &Hash256) -> Hash256 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(left.as_bytes());
    buf[32..].copy_from_slice(right.as_bytes());
    Hash256::of(&buf)
}

/// The sibling branch of the leaf at `pos` inside `txids` — the mirror of
/// the fold rule (bit i of pos: 0 → sibling right, 1 → sibling left; odd
/// counts self-pair). This is what the fake server must serve for the
/// proof to verify.
fn merkle_branch(txids: &[Hash256], pos: usize) -> Vec<Hash256> {
    let mut level = txids.to_vec();
    if level.len() % 2 == 1 {
        let last = level[level.len() - 1];
        level.push(last);
    }
    let mut branch = Vec::new();
    let mut p = pos;
    while level.len() > 1 {
        branch.push(level[p ^ 1]);
        let next = level
            .chunks_exact(2)
            .map(|c| pair_pub(&c[0], &c[1]))
            .collect();
        level = next;
        p >>= 1;
    }
    branch
}

/// Fold a branch from its leaf with the same rule `rl-primitives` applies.
fn fold_branch(leaf: &Hash256, pos: u64, branch: &[Hash256]) -> Hash256 {
    let mut cur = *leaf;
    for (i, sib) in branch.iter().enumerate() {
        let sib_left = ((pos >> i) & 1) == 1;
        cur = if sib_left {
            pair_pub(sib, &cur)
        } else {
            pair_pub(&cur, sib)
        };
    }
    cur
}

// ---------------------------------------------------------------------------
// P4F-17: real-bytes fixture A (mainnet odd-count block, captured from
// x1.raptoreum.com — read-only)

/// The worktree root (two levels above the crate manifest dir).
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("manifest dir under the repo")
        .to_path_buf()
}

/// Hex-decode a wire-hex string (test helper).
fn hex_decode(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hex"))
        .collect()
}

/// Fixture A on disk (`test-vectors/electrum/mainnet_odd_block.json`).
fn load_fixture_a() -> Value {
    let path = repo_root().join("test-vectors/electrum/mainnet_odd_block.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).expect("fixture A parses")
}

/// [`scenario`] with the real mainnet payment woven into block 3's pos 1
/// (in place of the synthetic pay_a): the tx's real txid is the leaf, so
/// the scenario's headers carry its real merkle position.
fn scenario_with_real_payment(real: &RawTx) -> Scenario {
    let b = addr(2);
    let pay_b = pay_tx(&b, 2);
    let mut blocks = Vec::with_capacity(TIP as usize + 1);
    let mut block_txids = Vec::with_capacity(TIP as usize + 1);
    let mut prev = Hash256::ZERO;
    for h in 0..=TIP {
        let txs: Vec<RawTx> = match h {
            3 => vec![pay_tx(&addr(9), 10 + h as u8), real.clone()],
            5 => vec![pay_tx(&addr(9), 10 + h as u8), pay_b.clone()],
            _ => vec![
                pay_tx(&addr(9), 10 + h as u8),
                pay_tx(&addr(9), 100 + h as u8),
            ],
        };
        let txids: Vec<Hash256> = txs.iter().map(RawTx::txid).collect();
        let blk = BlockHeader {
            version: 0,
            prev_block: prev,
            merkle_root: merkle_root(&txids),
            time: (h * 10) as u32,
            bits: 0x207_ffff,
            nonce: h as u32,
        };
        prev = blk.hash();
        blocks.push(blk);
        block_txids.push(txids);
    }
    Scenario {
        blocks,
        block_txids,
        pay_a: (real.clone(), 3),
        pay_b: (pay_b, 5),
    }
}

// ---------------------------------------------------------------------------
// the fake ElectrumX 1.4 server (plain TCP, JSON line per call)

/// The rows one fake server serves. Keys are display-hex ids.
#[derive(Default, Clone)]
struct Tables {
    /// `scripthash → [(txid, height)]`.
    histories: BTreeMap<String, Vec<(String, i64)>>,
    /// `txid → raw tx hex` (served by `transaction.get`).
    raw: BTreeMap<String, String>,
    /// `txid → (block_height, pos, branch display-hexes)` (served by
    /// `transaction.get_merkle`).
    merkle: BTreeMap<String, (u64, u64, Vec<String>)>,
}

fn tables_for(sc: &Scenario, tx: &RawTx, h: u64, tables: &mut Tables) {
    let txids = &sc.block_txids[h as usize];
    let txid = tx.txid();
    let pos = txids.iter().position(|t| t == &txid).unwrap();
    let branch = merkle_branch(txids, pos);
    assert_eq!(
        fold_branch(&txid, pos as u64, &branch),
        sc.blocks[h as usize].merkle_root,
        "the served branch must fold to block {h}'s stored merkle root"
    );
    let disp = txid.to_display_hex();
    tables.raw.insert(disp.clone(), tx_raw_hex(tx));
    tables.merkle.insert(
        disp,
        (
            h,
            pos as u64,
            branch.iter().map(|x| x.to_display_hex()).collect(),
        ),
    );
}

struct FakeState {
    /// The tip `blockchain.headers.subscribe` reports: the height of
    /// the header the server claims there (the header itself rides in
    /// `server_tip_header_hex`).
    server_tip: u64,
    /// A JSON-RPC error the server returns for `headers.subscribe`
    /// (finding 013's "height out of range" failure); honest servers
    /// leave it `None`.
    subscribe_error: Option<(i64, String)>,
    /// How long the server sleeps before every reply (the stall test —
    /// finding 012: each reply beats the 20 s fast-path read timeout,
    /// only the 60 s exchange deadline can stop the restore).
    reply_delay: Duration,
    /// The 160-hex encoding of the header the server claims to hold at
    /// `server_tip`: served both as the `block.header(server_tip, 0)`
    /// reply (server-ahead tip check) and inside the subscribe status
    /// `{"height", "hex"}` (the live Raptoreum ElectrumX wire form — the
    /// client hashes it; the disagreement test swaps it for a tampered
    /// header, the lagging test for our block TIP-1).
    server_tip_header_hex: String,
    /// Headers the server holds at heights other than `server_tip`,
    /// `height → 160-hex` — served by `block.header` for them. A
    /// server AHEAD of us answers the tip check's
    /// `block.header(our tip)` with our own tip header from here.
    header_at: BTreeMap<u64, String>,
    tables: Tables,
}

/// The honest fake: tip at `TIP`, header = the scenario's tip block
/// header (its hash is what the client derives), no subscribe error, no
/// reply delay.
fn honest_state(sc: &Scenario, tables: Tables) -> FakeState {
    FakeState {
        server_tip: TIP,
        subscribe_error: None,
        reply_delay: Duration::ZERO,
        server_tip_header_hex: header_hex(&sc.blocks[TIP as usize]),
        header_at: BTreeMap::new(),
        tables,
    }
}

/// A single-connection fake ElectrumX over loopback TCP (no tokio needed
/// server-side): one JSON line request in, one JSON line response out.
/// `calls` records every `method first-param` the client made; `bursts`
/// records the same with the client's pipelined-window epoch — the
/// fake bumps the epoch when a request arrives while zero replies are
/// still outstanding, i.e. when the client starts a new
/// `request_many` burst (finding 014's round-trip counter).
struct FakeElectrum {
    server: String,
    calls: Arc<Mutex<Vec<String>>>,
    bursts: Arc<Mutex<Vec<(u64, String)>>>,
    _thread: JoinHandle<()>,
}

impl FakeElectrum {
    fn start(state: FakeState) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let bursts = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        let bursts_thread = bursts.clone();
        let thread = thread::Builder::new()
            .name("fake-electrum".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else {
                        break;
                    };
                    serve_conn(stream, &state, &log, &bursts_thread);
                }
            })
            .unwrap();
        Self {
            server: format!("127.0.0.1:{port}"),
            calls,
            bursts,
            _thread: thread,
        }
    }

    /// Every method the client called, `"<method> <first param>"`.
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    /// Just the `scripthash.get_history` requests, in order.
    fn history_requests(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|c| c.starts_with("blockchain.scripthash.get_history"))
            .collect()
    }

    /// The largest single arrival group of PROOF requests
    /// (`transaction.get_merkle` / `transaction.get`). The fake's
    /// scripted reply delay makes Nagle hold a burst's lines until the
    /// first one is ACKed by that first reply — so one `request_many`
    /// burst of N proof requests arrives as 1 line, then N-1; a burst
    /// of 2 or fewer never yields a group bigger than 2. One burst
    /// over BOTH histories (finding 014) yields a group of >= 3; the
    /// old per-scripthash bursts (2 requests each) cannot.
    fn max_proof_group(&self) -> usize {
        let bursts = self.bursts.lock().unwrap();
        let mut epoch: Option<u64> = None;
        let mut count = 0;
        let mut max = 0;
        for (e, c) in bursts.iter() {
            let is_proof = c.starts_with("blockchain.transaction.get_merkle")
                || c.starts_with("blockchain.transaction.get ");
            count = if Some(*e) == epoch {
                count + usize::from(is_proof)
            } else {
                epoch = Some(*e);
                usize::from(is_proof)
            };
            max = max.max(count);
        }
        max
    }
}

fn serve_conn(
    stream: TcpStream,
    state: &FakeState,
    log: &Mutex<Vec<String>>,
    bursts: &Mutex<Vec<(u64, String)>>,
) {
    let reader = stream.try_clone().unwrap();
    let mut writer = stream;
    // Burst bookkeeping (finding 014) needs the client's WRITE times,
    // which a sequential read-then-sleep loop would distort (the fake
    // answers each request after `reply_delay`, so it only "sees" the
    // next pipelined line long after it arrived). A dedicated reader
    // records each line's true arrival instant; a new burst starts
    // when a line arrives >= half the scripted reply delay after the
    // previous one — within one burst the client writes every request
    // back-to-back, between bursts it blocks on a reply (>= the
    // delay). The processing below keeps the old sleep-then-answer
    // shape (the stall tests depend on it).
    let (tx, rx) = std::sync::mpsc::channel::<(Instant, String)>();
    let reader_thread = thread::Builder::new()
        .name("fake-electrum-reader".into())
        .spawn(move || {
            let mut lines = std::io::BufReader::new(reader).lines();
            while let Some(Ok(line)) = lines.next() {
                if tx.send((Instant::now(), line)).is_err() {
                    break;
                }
            }
        })
        .unwrap();
    let threshold = if state.reply_delay > Duration::ZERO {
        state.reply_delay / 2
    } else {
        Duration::from_millis(5)
    };
    let mut epoch: u64 = 0;
    let mut last_arrival: Option<Instant> = None;
    while let Ok((arrival, line)) = rx.recv() {
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let first = req
            .get("params")
            .and_then(|p| p.get(0))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let what = format!("{method} {first}");
        let new_burst = match last_arrival {
            Some(prev) => arrival.duration_since(prev) > threshold,
            None => true,
        };
        if new_burst {
            epoch += 1;
        }
        last_arrival = Some(arrival);
        log.lock().unwrap().push(what.clone());
        bursts.lock().unwrap().push((epoch, what));
        if state.reply_delay > Duration::ZERO {
            thread::sleep(state.reply_delay);
        }
        let mut obj = json!({ "id": id });
        match respond(&method, &req, state) {
            Ok(result) => obj["result"] = result,
            Err((code, msg)) => obj["error"] = json!({ "code": code, "message": msg }),
        }
        let mut out = serde_json::to_string(&obj).unwrap();
        out.push('\n');
        if writer.write_all(out.as_bytes()).is_err() {
            break;
        }
        let _ = writer.flush();
    }
    let _ = reader_thread.join();
}

/// The fake's answer to one method — `Ok(result)`, or the JSON-RPC
/// error object (finding 013: a server that errors on
/// `headers.subscribe` makes the exchange try the next server).
fn respond(method: &str, req: &Value, state: &FakeState) -> Result<Value, (i64, String)> {
    let first = req
        .get("params")
        .and_then(|p| p.get(0))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(match method {
        "server.version" => Value::String("rl-fake-electrum 1.0".to_string()),
        "blockchain.headers.subscribe" => {
            if let Some((code, msg)) = &state.subscribe_error {
                return Err((*code, msg.clone()));
            }
            // The live Raptoreum ElectrumX wire form (verified 11-08
            // against x1.raptoreum.com:50001): an object
            // {"height", "hex"} carrying the tip header itself — no
            // hash field; the client hashes the header.
            json!({ "height": state.server_tip, "hex": state.server_tip_header_hex })
        }
        "blockchain.headers.unsubscribe" => Value::Bool(true),
        "blockchain.block.header" => {
            let h = req
                .get("params")
                .and_then(|p| p.get(0))
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX);
            match state.header_at.get(&h) {
                Some(hex) => Value::String(hex.clone()),
                None if h == state.server_tip => Value::String(state.server_tip_header_hex.clone()),
                None => Value::Null,
            }
        }
        "blockchain.scripthash.get_history" => {
            let els = state
                .tables
                .histories
                .get(&first)
                .cloned()
                .unwrap_or_default();
            Value::Array(
                els.iter()
                    .map(|(t, h)| json!({ "tx_hash": t, "height": h }))
                    .collect(),
            )
        }
        // The P4F-7 completeness cross-check asks this: the status is
        // the `tx_hash#height` entries of the history, or null for an
        // empty one (the live ElectrumX shape). Both scripted servers
        // derive it from their tables, so honest ones agree and a
        // divergent table disagrees.
        "blockchain.scripthash.subscribe" => {
            let els = state
                .tables
                .histories
                .get(&first)
                .cloned()
                .unwrap_or_default();
            if els.is_empty() {
                Value::Null
            } else {
                let status = els
                    .iter()
                    .map(|(t, h)| format!("{t}#{h}"))
                    .collect::<Vec<_>>()
                    .join(",");
                Value::String(status)
            }
        }
        "blockchain.transaction.get_merkle" => match state.tables.merkle.get(&first) {
            Some((bh, pos, br)) => json!({ "block_height": bh, "pos": pos, "merkle": br }),
            None => Value::Null,
        },
        "blockchain.transaction.get" => state
            .tables
            .raw
            .get(&first)
            .cloned()
            .map(Value::String)
            .unwrap_or(Value::Null),
        _ => Value::Null,
    })
}

// ---------------------------------------------------------------------------
// the scripted P2P side

/// An SPV side whose tip is the last block given; `scan` delivers the
/// queued payments whose payee sits in THAT call's watch set (BIP37
/// filtering semantics) and records every `(watch_len, start)` call.
#[derive(Clone)]
struct FakeSide {
    inner: Arc<Mutex<FakeSideState>>,
    blocks: Vec<BlockHeader>,
}

struct FakeSideState {
    scan_calls: Vec<(usize, u64)>,
    queued: Vec<(RawTx, u64)>,
}

impl FakeSide {
    fn new(blocks: Vec<BlockHeader>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeSideState {
                scan_calls: Vec::new(),
                queued: Vec::new(),
            })),
            blocks,
        }
    }

    fn queue_payment(&self, tx: RawTx, height: u64) {
        self.inner.lock().unwrap().queued.push((tx, height));
    }

    fn scan_calls(&self) -> Vec<(usize, u64)> {
        self.inner.lock().unwrap().scan_calls.clone()
    }
}

impl SpvSide for FakeSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: TIP,
            hash: self.blocks[TIP as usize].hash(),
            pow_verified_through: TIP,
            forked_at: None,
            peers: 3,
            agreed: true,
        })
    }

    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        Ok(tip - 8)
    }

    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }

    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: Some(TIP),
            live: true,
        })
    }

    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        let mut s = self.inner.lock().unwrap();
        s.scan_calls.push((watch.hash160s.len(), start));
        let mut events = Vec::new();
        let mut i = 0;
        // BIP37-style delivery: a queued tx is delivered when it pays
        // the watch set, OR when it spends the output of a queued tx
        // (the outpoint filter — a spend of a coin we track, P4F-7
        // finding 009's spend S pays a foreign address).
        let queued_txids: std::collections::HashSet<Txid> =
            s.queued.iter().map(|(t, _)| t.txid()).collect();
        while i < s.queued.len() {
            let payees = s.queued[i]
                .0
                .outputs
                .iter()
                .filter_map(|o| p2pkh_hash160(&o.script))
                .collect::<Vec<_>>();
            let spends_tracked = s.queued[i]
                .0
                .inputs
                .iter()
                .any(|in_| queued_txids.contains(&in_.prev_out.txid));
            if payees.iter().any(|p| watch.hash160s.contains(p)) || spends_tracked {
                let (tx, height) = s.queued.remove(i);
                events.push({
                    let __x162 = tx;
                    SpvEvent::ScanTx {
                        txid: __x162.txid(),
                        tx: __x162,
                        height,
                        block_hash: self.blocks[height as usize].hash(),
                    }
                });
            } else {
                i += 1;
            }
        }
        Ok(ScanPhase {
            scanned: TIP,
            events,
            withheld: Vec::new(),
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase::default())
    }

    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// the wallet

/// A wallet with a fixed gap window; `mark_paid` may extend it (the growth
/// the Electrum loop must re-ask for the new scripthashes).
#[derive(Clone)]
struct ScriptedWallet {
    inner: Arc<Mutex<WState>>,
}

struct WState {
    window: Vec<Hash160>,
    grow: HashMap<Hash160, Hash160>,
}

impl ScriptedWallet {
    fn new(window: Vec<Hash160>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(WState {
                window,
                grow: HashMap::new(),
            })),
        }
    }

    /// `mark_paid(from)` extends the window with `to` (once).
    fn grow(&self, from: Hash160, to: Hash160) {
        self.inner.lock().unwrap().grow.insert(from, to);
    }

    fn window(&self) -> Vec<Hash160> {
        self.inner.lock().unwrap().window.clone()
    }
}

impl WalletWatch for ScriptedWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        Ok(WatchSet {
            hash160s: self.window(),
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        })
    }

    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }

    fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
        let mut s = self.inner.lock().unwrap();
        if let Some(to) = s.grow.get(hash).cloned()
            && !s.window.contains(&to)
        {
            s.window.push(to);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// run helpers (the live_scan.rs shapes)

fn temp_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rl-a13-{tag}-{}-{ts}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A fresh wallet db (through B1's `Ledger::create`) with `settings`
/// pre-seeded, plus the db path for [`SpvRuntime::with_wallet_db`].
fn make_wallet_db(tag: &str, settings: &[(&str, &str)]) -> (PathBuf, PathBuf) {
    let dir = temp_dir(tag);
    let path = dir.join("wallet.sqlite");
    Ledger::create(&path, Params::REGTEST).unwrap();
    let db = WalletDb::open(&path).unwrap();
    for (k, v) in settings {
        db.settings_set(k, v).unwrap();
    }
    drop(db);
    (dir, path)
}

/// A chain directory whose `headers.dat` holds the scenario's 12 headers
/// (base 0 — regtest embeds no checkpoint table).
fn make_chain_dir(sc: &Scenario) -> PathBuf {
    let dir = temp_dir("chain");
    let mut store = Store::open_cold(&dir, 0).unwrap();
    for h in &sc.blocks {
        store.append(h).unwrap();
    }
    store.dat.flush().unwrap();
    drop(store);
    dir
}

fn clock_fixed(v: u64) -> Box<dyn Fn() -> u64 + Send> {
    Box::new(move || v)
}

/// Register a derived address in the ledger's `addresses` table so a
/// payment to it is recorded (relevance check in `LedgerEvent::Mined`).
fn note_address(ledger: &Ledger, h: &Hash160, index: u32) {
    let addr = Address::p2pkh(*h).display(&Params::REGTEST);
    ledger
        .db()
        .conn()
        .execute(
            "INSERT INTO addresses (account, chain, derivation_index, address)\
             VALUES (0, 0, ?1, ?2)",
            rusqlite::params![index as i64, addr],
        )
        .unwrap();
}

fn drain_events(rx: &mut broadcast::Receiver<Event>) -> Vec<Event> {
    let mut out = Vec::new();
    while let Ok(e) = rx.try_recv() {
        out.push(e);
    }
    out
}

/// The `ElectrumDisagreement` warnings the bus carried.
fn disagreements(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Warning(CoreWarning::ElectrumDisagreement(d)) => Some(d.clone()),
            _ => None,
        })
        .collect()
}

/// The ledger's tracked coin rows, sorted by (txid, vout) — the shape two
/// runs must reproduce identically.
fn utxo_rows(db: &Path) -> Vec<(String, u32, u64, Option<u64>, TxStatus)> {
    let l = Ledger::open(db, Params::REGTEST).unwrap();
    let mut rows: Vec<_> = l
        .utxos()
        .unwrap()
        .into_iter()
        .map(|u| {
            (
                u.txid.to_display_hex(),
                u.vout,
                u.amount_sat,
                u.height,
                u.status,
            )
        })
        .collect();
    rows.sort_by(|a, b| (a.0.as_str(), a.1).cmp(&(b.0.as_str(), b.1)));
    rows
}

fn scanned_height(db: &Path) -> Option<String> {
    let d = WalletDb::open(db).unwrap();
    d.settings_get("scanned_height").unwrap()
}

/// Full startup of `side`/`wallet` (regtest) against a fresh wallet db
/// and a chain dir holding the scenario headers; `electrum` opts into the
/// fast path. Returns `(scan_calls, bus events, wallet dir, db path,
/// runtime)` — the runtime stays for the lag tests' catch-up pass
/// (P4F-6-F1).
fn run_runtime_keep(
    tag: &str,
    sc: &Scenario,
    side: Arc<FakeSide>,
    wallet: ScriptedWallet,
    settings: &[(&str, &str)],
    electrum: Option<ElectrumConfig>,
    addresses: &[Hash160],
) -> (Vec<(usize, u64)>, Vec<Event>, PathBuf, PathBuf, SpvRuntime) {
    run_runtime_with(tag, sc, side, wallet, settings, electrum, addresses, None)
}

/// [`run_runtime_keep`] with an Electrum TLS pin policy (P6-V31); `None`
/// keeps the runtime's default (the in-memory rule).
#[allow(clippy::too_many_arguments)] // the shared helper's shape plus the pins
fn run_runtime_with(
    tag: &str,
    sc: &Scenario,
    side: Arc<FakeSide>,
    wallet: ScriptedWallet,
    settings: &[(&str, &str)],
    electrum: Option<ElectrumConfig>,
    addresses: &[Hash160],
    pins: Option<Arc<ElectrumPins>>,
) -> (Vec<(usize, u64)>, Vec<Event>, PathBuf, PathBuf, SpvRuntime) {
    let (dir, db) = make_wallet_db(tag, settings);
    let chain_dir = make_chain_dir(sc);
    let ledger = Ledger::open(dir.join("wallet.sqlite"), Params::REGTEST).unwrap();
    for (i, h) in addresses.iter().enumerate() {
        note_address(&ledger, h, i as u32);
    }
    let (tx, mut rx) = broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side.clone(),
        None,
        tx,
        clock_fixed(0),
        Some(ledger),
    )
    .with_wallet_db(Some(db.clone()));
    rt = rt.with_chain_dir(chain_dir);
    if let Some(cfg) = electrum {
        rt = rt.with_electrum(Some(cfg));
    }
    if let Some(pins) = pins {
        rt = rt.with_electrum_pins(pins);
    }
    rt.startup(&wallet).unwrap();
    let calls = side.scan_calls();
    (calls, drain_events(&mut rx), dir, db, rt)
}

/// [`run_runtime_keep`] without the runtime (the pre-P4F-6-F1 shape).
fn run_runtime(
    tag: &str,
    sc: &Scenario,
    side: Arc<FakeSide>,
    wallet: ScriptedWallet,
    settings: &[(&str, &str)],
    electrum: Option<ElectrumConfig>,
    addresses: &[Hash160],
) -> (Vec<(usize, u64)>, Vec<Event>, PathBuf, PathBuf) {
    let (calls, events, dir, db, _rt) =
        run_runtime_keep(tag, sc, side, wallet, settings, electrum, addresses);
    (calls, events, dir, db)
}

// ---------------------------------------------------------------------------
// the card's five tests

#[test]
fn proven_history_restores_same_ledger_rows_as_p2p_scan() {
    let sc = scenario();
    let (a, b) = (addr(1), addr(2));

    // -- the proven Electrum run ------------------------------------------
    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables_for(&sc, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    tables
        .histories
        .insert(sh_of(&a), vec![(sc.pay_a.0.txid().to_display_hex(), 3)]);
    tables
        .histories
        .insert(sh_of(&b), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    let fe = FakeElectrum::start(honest_state(&sc, tables));

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    let wallet = ScriptedWallet::new(vec![a, b]);
    let (calls, events, _dir, db) = run_runtime(
        "a-fast",
        &sc,
        side.clone(),
        wallet,
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a, b],
    );

    assert!(
        calls.is_empty(),
        "a fully proven history must not touch the P2P scan: {calls:?}"
    );
    let warns = disagreements(&events);
    assert!(
        warns.is_empty(),
        "no disagreement on a proven run: {warns:?}"
    );
    let hist = fe.history_requests();
    assert_eq!(
        hist.len(),
        2,
        "both watched scripthashes were asked: {}",
        fe.calls().join("; ")
    );

    // -- the scripted P2P scan (same side, same wallet) --------------------
    let side2 = Arc::new(FakeSide::new(sc.blocks.clone()));
    side2.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side2.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    let (calls2, events2, _dir2, db2) = run_runtime(
        "a-p2p",
        &sc,
        side2.clone(),
        ScriptedWallet::new(vec![a, b]),
        &[],
        None,
        &[a, b],
    );
    assert_eq!(
        calls2.len(),
        1,
        "the P2P run is one stable pass: {calls2:?}"
    );
    assert!(disagreements(&events2).is_empty());

    // -- equivalence --------------------------------------------------------
    assert_eq!(
        utxo_rows(&db),
        utxo_rows(&db2),
        "the proven fast path must record the identical ledger rows the P2P scan records"
    );
    assert_eq!(utxo_rows(&db).len(), 2, "both payments landed");
    let l = Ledger::open(&db, Params::REGTEST).unwrap();
    for &(ref tx, _h) in [&sc.pay_a, &sc.pay_b] {
        let st = l.status_of(&tx.txid()).unwrap().unwrap();
        assert!(
            matches!(st, TxStatus::Confirmed | TxStatus::Final),
            "payment {tx:?} is mined: {st:?}"
        );
    }
    assert_eq!(scanned_height(&db), Some("11".to_string()));
    assert_eq!(scanned_height(&db2), Some("11".to_string()));
}

#[test]
fn one_unproven_item_falls_back_with_warning_and_keeps_nothing() {
    let sc = scenario();
    let a = addr(1);
    let forged = Hash256::of(&[0xEE; 32]);

    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    // The forged entry: a plausible merkle row for block 7 (it folds to
    // the held root), but the raw tx it serves rehashes to a different
    // txid → `RawTxIdMismatch` → `Unproven`.
    let t7 = &sc.block_txids[7];
    let branch7 = merkle_branch(t7, 0);
    tables.merkle.insert(
        forged.to_display_hex(),
        (7, 0, branch7.iter().map(|x| x.to_display_hex()).collect()),
    );
    tables
        .raw
        .insert(forged.to_display_hex(), tx_raw_hex(&sc.pay_a.0));
    tables.histories.insert(
        sh_of(&a),
        vec![
            (sc.pay_a.0.txid().to_display_hex(), 3),
            (forged.to_display_hex(), 7),
        ],
    );
    let fe = FakeElectrum::start(honest_state(&sc, tables));

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    let (calls, events, _dir, db) = run_runtime(
        "b-fast",
        &sc,
        side.clone(),
        ScriptedWallet::new(vec![a]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a],
    );

    let warns = disagreements(&events);
    assert_eq!(
        warns.len(),
        1,
        "exactly one ElectrumDisagreement (the unproven item): {warns:?}"
    );
    assert_eq!(calls.len(), 1, "the P2P fallback scan ran: {calls:?}");
    // Nothing Electrum said is kept: the forged txid never reaches the
    // ledger, and the real payment lands exactly once — via the fallback.
    let l = Ledger::open(&db, Params::REGTEST).unwrap();
    assert!(
        l.status_of(&forged).unwrap().is_none(),
        "the forged txid must not be recorded"
    );
    assert_eq!(
        utxo_rows(&db).len(),
        1,
        "exactly one row — the P2P fallback's payment (no double-apply)"
    );
    assert_eq!(scanned_height(&db), Some("11".to_string()));
}

/// P6-V40a (finding 041): a server whose history for a watched address
/// lists more than `MAX_HISTORY_PER_ADDRESS` entries (the real payment
/// plus 10,000 bogus ones) is refused before any proof is asked
/// (`HistoryTooLarge`), and the restore falls back to the P2P scan —
/// nothing that server said is kept. On `main` the client accepts the
/// 10,001-entry history and fires a proof burst over all of it (the bogus
/// entries then fail as malformed), so proof requests reach the server
/// and the warning does not name the cap.
#[test]
fn history_over_the_cap_falls_back_to_p2p_and_keeps_nothing() {
    let sc = scenario();
    let a = addr(1);

    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    let bogus: Vec<Hash256> = (0..rl_electrum::MAX_HISTORY_PER_ADDRESS as u32)
        .map(|i| Hash256::of(&i.to_le_bytes()))
        .collect();
    let mut listed = vec![(sc.pay_a.0.txid().to_display_hex(), 3)];
    listed.extend(bogus.iter().map(|t| (t.to_display_hex(), 3)));
    tables.histories.insert(sh_of(&a), listed);
    let fe = FakeElectrum::start(honest_state(&sc, tables));

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    let (calls, events, _dir, db) = run_runtime(
        "v40a-too-large",
        &sc,
        side.clone(),
        ScriptedWallet::new(vec![a]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a],
    );

    let warns = disagreements(&events);
    assert_eq!(
        warns.len(),
        1,
        "exactly one ElectrumDisagreement: {warns:?}"
    );
    assert!(
        warns[0].contains("history too large"),
        "the fallback names the history cap: {}",
        warns[0]
    );
    assert_eq!(calls.len(), 1, "the P2P fallback scan ran: {calls:?}");
    let proofs = fe
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("blockchain.transaction."))
        .count();
    assert_eq!(proofs, 0, "no proof request may reach the refused server");
    // Nothing the refused server said is kept: no bogus txid in the
    // ledger, and the real payment lands exactly once — via the fallback.
    let l = Ledger::open(&db, Params::REGTEST).unwrap();
    for t in bogus.iter().take(3) {
        assert!(
            l.status_of(t).unwrap().is_none(),
            "a listed-only txid must not be recorded"
        );
    }
    assert_eq!(
        utxo_rows(&db).len(),
        1,
        "exactly one row — the P2P fallback's payment"
    );
    assert_eq!(scanned_height(&db), Some("11".to_string()));
}

#[test]
fn tip_disagreement_falls_back_with_warning() {
    let sc = scenario();
    let a = addr(1);
    // The server's tip: our block 11 with a different nonce → a
    // different hash at the same height — a tip disagreement.
    let mut bad = sc.blocks[TIP as usize];
    bad.nonce += 1;
    let mut st = honest_state(&sc, Tables::default());
    // The claimed tip header is the tampered one: the hash the client
    // derives from it differs at the same height → a tip disagreement.
    st.server_tip_header_hex = header_hex(&bad);
    let fe = FakeElectrum::start(st);

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    let (calls, events, _dir, db) = run_runtime(
        "c-fast",
        &sc,
        side.clone(),
        ScriptedWallet::new(vec![a]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a],
    );

    let warns = disagreements(&events);
    assert_eq!(
        warns.len(),
        1,
        "one ElectrumDisagreement for the tip mismatch: {warns:?}"
    );
    assert!(
        warns[0].contains("tip"),
        "the warning names the disagreement: {}",
        warns[0]
    );
    assert_eq!(calls.len(), 1, "the P2P fallback scan ran: {calls:?}");
    let got = fe.calls();
    assert!(
        !got.iter()
            .any(|c| c.starts_with("blockchain.scripthash.get_history")),
        "no history is requested once the tip disagrees: {got:?}"
    );
    // The fallback found the payment; the resume point is persisted.
    let l = Ledger::open(&db, Params::REGTEST).unwrap();
    let st = l.status_of(&sc.pay_a.0.txid()).unwrap().unwrap();
    assert!(matches!(st, TxStatus::Confirmed | TxStatus::Final));
    assert_eq!(scanned_height(&db), Some("11".to_string()));
}

#[test]
fn gap_growth_reasks_the_newly_marked_window() {
    let sc = scenario();
    let (a, b) = (addr(1), addr(2));

    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables_for(&sc, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    tables
        .histories
        .insert(sh_of(&a), vec![(sc.pay_a.0.txid().to_display_hex(), 3)]);
    tables
        .histories
        .insert(sh_of(&b), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    let fe = FakeElectrum::start(honest_state(&sc, tables));

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    // The window starts at A only; observing the payment to A marks it
    // paid, which grows the window with B — the loop must re-ask.
    let wallet = ScriptedWallet::new(vec![a]);
    wallet.grow(a, b);
    let (calls, events, _dir, db) = run_runtime(
        "d-fast",
        &sc,
        side.clone(),
        wallet.clone(),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a, b],
    );

    assert!(
        calls.is_empty(),
        "the growth loop stays inside Electrum (no P2P scan): {calls:?}"
    );
    assert!(disagreements(&events).is_empty());
    let hist = fe.history_requests();
    assert_eq!(
        hist.len(),
        2,
        "both scripthashes were asked after the window grew: {hist:?}"
    );
    assert!(
        hist[0].contains(&sh_of(&a)) && hist[1].contains(&sh_of(&b)),
        "A first, B after its growth: {hist:?}"
    );
    // Both payments landed in the ledger.
    assert_eq!(utxo_rows(&db).len(), 2, "both payments recorded");
    let l = Ledger::open(&db, Params::REGTEST).unwrap();
    let st = l.status_of(&sc.pay_b.0.txid()).unwrap().unwrap();
    assert!(
        matches!(st, TxStatus::Confirmed | TxStatus::Final),
        "the grown-window payment is mined: {st:?}"
    );
    assert_eq!(
        wallet.window(),
        vec![a, b],
        "the wallet's window grew through mark_paid"
    );
}

/// P6-X69f (X93 review F1): the window grows on every exchange pass, so the
/// exchange ends at its pass cap with one address it never asked. The range is
/// owed to it: the startup re-checks it over P2P and books its coin, below the
/// marker that the restore stored (no steady round looks there).
#[test]
fn x69f_addresses_past_the_pass_cap_are_rechecked() {
    // w0..w7: one tx pays them all; each pass marks one more and learns the
    // next. w8 (pay_b's payee) is learnt by the last pass.
    let w: Vec<Hash160> = (20..28).map(addr).chain([addr(2)]).collect();
    let mut many = pay_tx(&w[0], 1);
    many.outputs = (w[..8].iter())
        .map(|h| TxOut {
            value: 100_000_000,
            script: p2pkh_script(h),
        })
        .collect();
    let sc = scenario_with_real_payment(&many);

    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables_for(&sc, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    for h in &w[..8] {
        tables
            .histories
            .insert(sh_of(h), vec![(many.txid().to_display_hex(), 3)]);
    }
    tables
        .histories
        .insert(sh_of(&w[8]), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    let fe = FakeElectrum::start(honest_state(&sc, tables));

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    let wallet = ScriptedWallet::new(vec![w[0]]);
    for pair in w.windows(2) {
        wallet.grow(pair[0], pair[1]);
    }
    let (calls, events, _dir, db) = run_runtime(
        "x69f-cap",
        &sc,
        side.clone(),
        wallet.clone(),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &w,
    );

    assert!(disagreements(&events).is_empty(), "the restore is kept");
    assert!(
        !fe.history_requests()
            .iter()
            .any(|r| r.contains(&sh_of(&w[8]))),
        "the cap: the last address was never asked"
    );
    assert_eq!(wallet.window(), w, "the window holds it");
    assert_eq!(
        calls,
        vec![(9, 1)],
        "the range is scanned for the whole window"
    );
    let l = Ledger::open(&db, Params::REGTEST).unwrap();
    assert!(
        l.status_of(&sc.pay_b.0.txid()).unwrap().is_some(),
        "the coin past the cap is booked"
    );
    assert_eq!(utxo_rows(&db).len(), 9);
    assert_eq!(scanned_height(&db), Some("11".to_string()));
    let floor = WalletDb::open(&db)
        .unwrap()
        .settings_get("scan_growth_floor")
        .unwrap();
    assert!(
        floor.as_deref().unwrap_or("").is_empty(),
        "settled: {floor:?}"
    );
    let warned = message_warnings(&events);
    assert!(
        (warned.iter()).any(|m| m.contains("still growing")
            && m.contains("the history is checked again for the new addresses")),
        "{warned:?}"
    );
}

/// P6-X98 (X69f review C3): the exchange succeeds and its booking fails, then
/// the P2P scan that takes over is cut at block 3 and resumed in the same
/// process. A payment in the rest widens the window: no restore proved the
/// blocks below the resume point, so the re-check covers the wallet's range.
#[test]
fn x98_c3_a_restore_that_was_not_booked_proves_nothing() {
    let sc = scenario();
    let (a, b, c) = (addr(1), addr(2), addr(9));
    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables
        .histories
        .insert(sh_of(&a), vec![(sc.pay_a.0.txid().to_display_hex(), 3)]);
    let fe = FakeElectrum::start(honest_state(&sc, tables));
    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    let wallet = ScriptedWallet::new(vec![a, b]);
    let (dir, db) = make_wallet_db("x98-c3", &[("first_scan_pending", "1")]);
    let ledger = Ledger::open(dir.join("wallet.sqlite"), Params::REGTEST).unwrap();
    for (i, h) in [a, b, c].iter().enumerate() {
        note_address(&ledger, h, i as u32);
    }
    let (tx, _rx) = broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side.clone(),
        None,
        tx,
        clock_fixed(0),
        Some(ledger),
    )
    .with_wallet_db(Some(db.clone()))
    .with_chain_dir(make_chain_dir(&sc))
    .with_electrum(Some(ElectrumConfig {
        servers: vec![fe.server.clone()],
        socks5: None,
    }));
    let sql = |sql: &str| {
        let db = WalletDb::open(&db).unwrap();
        db.conn().execute_batch(sql).unwrap();
    };

    sql("CREATE TRIGGER nobook BEFORE INSERT ON transactions
         BEGIN SELECT RAISE(ABORT, 'injected'); END;");
    assert!(rt.startup(&wallet).is_err(), "the booking fails");
    assert!(!fe.history_requests().is_empty(), "the exchange ran");
    assert!(side.scan_calls().is_empty(), "and no scan");

    sql("DROP TRIGGER nobook;");
    WalletDb::open(&db)
        .unwrap()
        .settings_set("scanned_height", "3")
        .unwrap();
    wallet.grow(b, c);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    rt.startup(&wallet).unwrap();
    assert_eq!(wallet.window(), vec![a, b, c], "the window widened");
    assert_eq!(
        side.scan_calls(),
        vec![(2, 4), (3, 1)],
        "the re-check starts at the wallet's own start"
    );
}

/// P6-X69f (X93 review F3): a fast restore has no pass end to report, so it
/// says `Scanning` at its height once booked, before the mempool look and the
/// `SteadyState` after it.
#[test]
fn x69f_a_fast_restore_reports_its_height_before_the_mempool_look() {
    let sc = scenario();
    let a = addr(1);
    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables
        .histories
        .insert(sh_of(&a), vec![(sc.pay_a.0.txid().to_display_hex(), 3)]);
    let fe = FakeElectrum::start(honest_state(&sc, tables));
    let (calls, events, _dir, _db) = run_runtime(
        "x69f-f3",
        &sc,
        Arc::new(FakeSide::new(sc.blocks.clone())),
        ScriptedWallet::new(vec![a]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a],
    );
    assert!(calls.is_empty(), "the fast path: {calls:?}");
    let syncs: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Sync(p) => Some((p.phase, p.height, p.target_height)),
            _ => None,
        })
        .collect();
    let tip = u32::try_from(TIP).unwrap();
    assert!(
        syncs.ends_with(&[
            (SyncPhase::Scanning, tip, tip),
            (SyncPhase::SteadyState, tip, tip),
        ]),
        "{syncs:?}"
    );
}

#[test]
fn scanned_height_set_skips_the_fast_path() {
    let sc = scenario();
    let a = addr(1);
    let fe = FakeElectrum::start(honest_state(&sc, Tables::default()));

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    let (calls, events, _dir, db) = run_runtime(
        "e-fast",
        &sc,
        side.clone(),
        ScriptedWallet::new(vec![a]),
        &[("scanned_height", "10")],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a],
    );

    assert!(
        fe.calls().is_empty(),
        "a wallet with a resume point never asks Electrum: {:?}",
        fe.calls()
    );
    assert!(disagreements(&events).is_empty());
    assert_eq!(
        calls,
        vec![(1, 11)],
        "the P2P scan resumes from scanned_height + 1"
    );
    assert_eq!(scanned_height(&db), Some("11".to_string()));
}

// ---------------------------------------------------------------------------
// P4F-6: the reply cap is unit-tested in rl-electrum; here the deadline
// (finding 012), the next-server try (finding 013) and the "tip within
// 2 blocks is accepted" decision.
// ---------------------------------------------------------------------------

/// Finding 013 / decision: a server whose tip lags ours by a block or
/// two (its index has not caught our newest block yet) is still
/// accepted — its tip hash is one of our stored headers, and the restore
/// runs fully proven without a P2P fallback. Before P4F-6 such a server
/// answered `block.header(our tip)` with a JSON-RPC error and the whole
/// exchange aborted for no reason.
///
/// P4F-6-F1 (card test: lag 1, no payment above the server's tip): the
/// RESUME POINT is the server's tip — the block above it stays for the
/// full-block catch-up / next scan — and the restore is kept.
#[test]
fn lagging_server_within_two_blocks_restores() {
    let sc = scenario();
    let (a, b) = (addr(1), addr(2));

    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables_for(&sc, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    tables
        .histories
        .insert(sh_of(&a), vec![(sc.pay_a.0.txid().to_display_hex(), 3)]);
    tables
        .histories
        .insert(sh_of(&b), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    // The server is one block behind us: its tip is our block TIP-1 —
    // it serves that header in the subscribe status.
    let mut st = honest_state(&sc, tables);
    st.server_tip = TIP - 1;
    st.server_tip_header_hex = header_hex(&sc.blocks[(TIP - 1) as usize]);
    let fe = FakeElectrum::start(st);

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    let (calls, events, _dir, db) = run_runtime(
        "f6-lag",
        &sc,
        side.clone(),
        ScriptedWallet::new(vec![a, b]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a, b],
    );

    assert!(
        calls.is_empty(),
        "a server one block behind must still serve the restore: {calls:?}"
    );
    assert!(
        disagreements(&events).is_empty(),
        "no disagreement for a 1-block-lagging server: {:?}",
        disagreements(&events)
    );
    let got = fe.calls();
    assert!(
        got.iter()
            .any(|c| c.starts_with("blockchain.headers.subscribe")),
        "the tip is read via headers.subscribe: {got:?}"
    );
    assert!(
        !got.iter().any(|c| c.starts_with("blockchain.block.header")),
        "a lagging tip settles from the subscribe hash — no block.header round trip: {got:?}"
    );
    assert_eq!(fe.history_requests().len(), 2);
    assert_eq!(utxo_rows(&db).len(), 2);
    // P4F-6-F1: the resume point is the SERVER'S tip — the block above
    // it (our tip) stays for the full-block catch-up / next scan.
    assert_eq!(scanned_height(&db), Some("10".to_string()));
}

/// REVIEW REPRO (P4F-6-R finding 1): the decision recorded in
/// `electrum_tip_check`'s doc comment (spv.rs) is "a tip within 2 blocks of
/// ours is accepted" / "a server 2+ blocks behind us — a disagreement"
/// (finding 013's proposal: accept when within 2, else TipMismatch). This
/// test pins the REJECT side: a server 3 blocks behind (on our chain) must
/// be a tip mismatch -> P2P fallback, not a kept partial restore. As
/// written on 6ac2781c it FAILS: the Greater branch accepts any lag whose
/// hash matches a stored header, so the restore is kept with no P2P pass.
#[test]
fn stale_server_beyond_two_blocks_is_a_tip_mismatch() {
    let sc = scenario();
    let (a, b) = (addr(1), addr(2));

    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables_for(&sc, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    tables
        .histories
        .insert(sh_of(&a), vec![(sc.pay_a.0.txid().to_display_hex(), 3)]);
    tables
        .histories
        .insert(sh_of(&b), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    // The server is THREE blocks behind us — beyond the documented
    // 2-block window. Its served entries all sit below its tip and prove,
    // but per the decision this server must be a tip mismatch, and the
    // restore must come from the P2P fallback (its history above its own
    // tip is invisible to it).
    let mut st = honest_state(&sc, tables);
    st.server_tip = TIP - 3;
    st.server_tip_header_hex = header_hex(&sc.blocks[(TIP - 3) as usize]);
    let fe = FakeElectrum::start(st);

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    let (calls, events, _dir, _db) = run_runtime(
        "f6-stale3",
        &sc,
        side,
        ScriptedWallet::new(vec![a, b]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a, b],
    );

    assert!(
        !calls.is_empty(),
        "a server 3+ blocks behind must be a tip mismatch (P2P fallback), \
         not a kept partial restore: {calls:?}"
    );
    assert!(
        disagreements(&events)
            .iter()
            .any(|w| w.contains("mismatch")),
        "the disagreement must name the tip mismatch: {:?}",
        disagreements(&events)
    );
}

/// P4F-6-F1 decision 2 (card test): a server TWO blocks behind is
/// accepted, but its history has no entries above ITS tip — a payment to
/// a watched address in block TIP-1 is invisible to it. The resume point
/// is the server's tip, the kept catch-up span is exactly the lag blocks,
/// and the wallet ends with the payment: this session's full-block pass
/// plans the lag blocks, and the next session's scan (resuming at the
/// server's tip) books the payment.
#[test]
fn lagging_server_payment_above_its_tip_is_not_lost() {
    let sc0 = scenario();
    let (a, b) = (addr(1), addr(2));

    // The lag payment: a normal payment to watched address `a` in block
    // TIP-1 (one block above the server's tip) — block TIP-1's tx list
    // gains it and its header's merkle root follows.
    let lag_pay = pay_tx(&a, 77);
    let txs_lag = vec![pay_tx(&addr(9), 10 + (TIP - 1) as u8), lag_pay.clone()];
    let txids_lag: Vec<Hash256> = txs_lag.iter().map(RawTx::txid).collect();
    let mut h_lag = sc0.blocks[(TIP - 1) as usize];
    h_lag.merkle_root = merkle_root(&txids_lag);
    // The next block links the new hash (the chain dir rejects a broken
    // link).
    let mut h_tip = sc0.blocks[TIP as usize];
    h_tip.prev_block = h_lag.hash();
    let mut sc = sc0;
    sc.blocks[(TIP - 1) as usize] = h_lag;
    sc.blocks[TIP as usize] = h_tip;
    sc.block_txids[(TIP - 1) as usize] = txids_lag;

    // The server's tables hold only entries at or below ITS tip (TIP-2)
    // — the lag payment is invisible to it.
    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables_for(&sc, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    tables
        .histories
        .insert(sh_of(&a), vec![(sc.pay_a.0.txid().to_display_hex(), 3)]);
    tables
        .histories
        .insert(sh_of(&b), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    let mut st = honest_state(&sc, tables);
    st.server_tip = TIP - 2;
    st.server_tip_header_hex = header_hex(&sc.blocks[(TIP - 2) as usize]);
    let fe = FakeElectrum::start(st);

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    side.queue_payment(lag_pay.clone(), TIP - 1);
    let (calls, events, _dir, db, mut rt) = run_runtime_keep(
        "f6f1-lag2",
        &sc,
        side,
        ScriptedWallet::new(vec![a, b]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a, b],
    );

    // Kept: no fallback, no disagreement, the entries at/below the
    // server's tip landed.
    assert!(
        calls.is_empty(),
        "a server two blocks behind still serves the restore: {calls:?}"
    );
    assert!(
        disagreements(&events).is_empty(),
        "no disagreement for a 2-block-lagging server: {:?}",
        disagreements(&events)
    );
    assert_eq!(
        utxo_rows(&db).len(),
        2,
        "the entries at/below its tip landed (the lag payment is not yet)"
    );
    assert_eq!(
        scanned_height(&db),
        Some("9".to_string()),
        "the resume point is the server's tip"
    );

    // The kept catch-up span is exactly the lag blocks: the plan asks for
    // the full blocks TIP-1 and TIP — the normal tail of (9, TIP].
    let plan = rt.plan_hidden_catchup().unwrap();
    let mut planned: Vec<u64> = plan.heights.iter().map(|(h, _)| *h).collect();
    planned.sort();
    assert_eq!(
        planned,
        vec![TIP - 1, TIP],
        "the lag span is the catch-up tail: {:?}",
        plan.heights
    );

    // Drive the pass: serve both full blocks. The lag payment is a
    // normal-type tx — the hidden-tx path skips those by design (the
    // filtered scan covers them); it must land via the resumed scan.
    let b_lag = Block {
        header: sc.blocks[(TIP - 1) as usize],
        transactions: txs_lag.clone(),
    };
    let b_tip = Block {
        header: sc.blocks[TIP as usize],
        transactions: vec![
            pay_tx(&addr(9), 10 + TIP as u8),
            pay_tx(&addr(9), 100 + TIP as u8),
        ],
    };
    let fetched = vec![
        (TIP - 1, sc.blocks[(TIP - 1) as usize].hash(), Some(b_lag)),
        (TIP, sc.blocks[TIP as usize].hash(), Some(b_tip)),
    ];
    let booked = rt.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(
        booked, 0,
        "a normal-type tx in a lag block is the filtered scan's job, not the hidden-tx pass'"
    );

    // Session 2 reuses session 1's wallet db: the scan resumes at the
    // server's tip and books the payment — the wallet ends with it.
    let side2 = Arc::new(FakeSide::new(sc.blocks.clone()));
    side2.queue_payment(lag_pay.clone(), TIP - 1);
    let chain_dir2 = make_chain_dir(&sc);
    let ledger2 = Ledger::open(db.clone(), Params::REGTEST).unwrap();
    let wallet2 = ScriptedWallet::new(vec![a, b]);
    let (tx2, mut rx2) = broadcast::channel::<Event>(64);
    let mut rt2 = SpvRuntime::new(
        Chain::Regtest,
        side2.clone(),
        None,
        tx2,
        clock_fixed(0),
        Some(ledger2),
    )
    .with_wallet_db(Some(db.clone()));
    rt2 = rt2.with_chain_dir(chain_dir2);
    rt2.startup(&wallet2).unwrap();
    let calls2 = side2.scan_calls();

    assert_eq!(
        calls2,
        vec![(2, 10)],
        "the resumed scan starts at the server's tip + 1: {calls2:?}"
    );
    assert!(disagreements(&drain_events(&mut rx2)).is_empty());
    let l2 = Ledger::open(&db, Params::REGTEST).unwrap();
    let stx = l2.status_of(&lag_pay.txid()).unwrap().unwrap();
    assert!(
        matches!(stx, TxStatus::Confirmed | TxStatus::Final),
        "the payment in block TIP-1 is mined after the resumed scan: {stx:?}"
    );
    let rows = utxo_rows(&db);
    assert!(
        rows.iter()
            .any(|(t, _, _, h, _)| t == &lag_pay.txid().to_display_hex() && *h == Some(TIP - 1)),
        "the lag payment is a ledger row at height {}: {rows:?}",
        TIP - 1
    );
    assert_eq!(
        rows.len(),
        3,
        "both histories' payments plus the lag one: {rows:?}"
    );
    assert_eq!(scanned_height(&db), Some("11".to_string()));
}

/// Finding 013 / card test: server 1 answers `headers.subscribe` with a
/// JSON-RPC error (the "height out of range" of the finding) — before
/// P4F-6 that `Exchange` error abandoned the whole fast restore. Now
/// the exchange moves on, and the honest server 2 restores.
#[test]
fn first_server_error_restores_from_the_second() {
    let sc = scenario();
    let (a, b) = (addr(1), addr(2));

    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables_for(&sc, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    tables
        .histories
        .insert(sh_of(&a), vec![(sc.pay_a.0.txid().to_display_hex(), 3)]);
    tables
        .histories
        .insert(sh_of(&b), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    // Server 1: subscribe errors (the finding's failure mode); it is
    // otherwise honest — it holds the same tables, so when the restore
    // comes from server 2 the P4F-7 completeness cross-check can ask
    // it for the statuses and they agree. It must be skipped by the
    // tip check, not fatal.
    let mut bad = honest_state(&sc, tables.clone());
    bad.subscribe_error = Some((-8, "height out of range".to_string()));
    let fe1 = FakeElectrum::start(bad);
    let fe2 = FakeElectrum::start(honest_state(&sc, tables));

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    let (calls, events, _dir, db) = run_runtime(
        "f6-two",
        &sc,
        side.clone(),
        ScriptedWallet::new(vec![a, b]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe1.server.clone(), fe2.server.clone()],
            socks5: None,
        }),
        &[a, b],
    );

    assert!(
        calls.is_empty(),
        "the restore must come from server 2, not the P2P scan: {calls:?}"
    );
    assert!(
        disagreements(&events).is_empty(),
        "a recovered fast restore warns nothing: {:?}",
        disagreements(&events)
    );
    assert!(
        fe1.history_requests().is_empty(),
        "server 1 served no history: {:?}",
        fe1.calls()
    );
    assert_eq!(fe2.history_requests().len(), 2);
    assert_eq!(utxo_rows(&db).len(), 2);
    assert_eq!(scanned_height(&db), Some("11".to_string()));
}

/// Finding 012 / card test: a server that answers every reply after 15 s
/// beats the 20 s fast-path read timeout on every single reply — only
/// the one 60 s exchange deadline can stop the restore. The scan phase
/// then falls back to the P2P scan with a warning naming the cause, and
/// the exchange ends in ~60 s, not per-reply-timeout-per-request.
#[test]
fn stalled_server_hits_the_exchange_deadline() {
    let sc = scenario();
    let (a, b) = (addr(1), addr(2));

    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables_for(&sc, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    tables
        .histories
        .insert(sh_of(&a), vec![(sc.pay_a.0.txid().to_display_hex(), 3)]);
    tables
        .histories
        .insert(sh_of(&b), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    // Every reply comes 15 s late: each one individually beats the 20 s
    // read timeout, so the cumulative 60 s deadline is the only bound.
    let mut st = honest_state(&sc, tables);
    st.reply_delay = Duration::from_secs(15);
    let fe = FakeElectrum::start(st);

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    let started = Instant::now();
    let (calls, events, _dir, db) = run_runtime(
        "f6-stall",
        &sc,
        side.clone(),
        ScriptedWallet::new(vec![a, b]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a, b],
    );
    let elapsed = started.elapsed();

    let warns = disagreements(&events);
    assert_eq!(
        warns.len(),
        1,
        "one ElectrumDisagreement (the deadline), not a per-request storm: {warns:?}"
    );
    assert!(
        warns[0].contains("deadline"),
        "the warning names the cause: {}",
        warns[0]
    );
    // P6-X113: in the class a display says in plain words.
    assert!(warns[0].starts_with(ELECTRUM_TOO_SLOW), "{}", warns[0]);
    assert_eq!(spv_fast_restore_status(), Some(FastRestoreStatus::Failed));
    assert_eq!(calls.len(), 1, "the P2P fallback scan ran once: {calls:?}");
    assert!(
        elapsed < Duration::from_secs(90),
        "the 60 s deadline must end the exchange (elapsed {elapsed:?})"
    );
    let l = Ledger::open(&db, Params::REGTEST).unwrap();
    for &(ref tx, _h) in [&sc.pay_a, &sc.pay_b] {
        let st = l.status_of(&tx.txid()).unwrap().unwrap();
        assert!(
            matches!(st, TxStatus::Confirmed | TxStatus::Final),
            "the fallback landed both payments: {tx:?} {st:?}"
        );
    }
    assert_eq!(scanned_height(&db), Some("11".to_string()));
}

// ---------------------------------------------------------------------------
// P4F-7: block order (009), one proof burst (014), completeness
// cross-check (010, layer 1).
// ---------------------------------------------------------------------------

/// The free-text warnings the bus carried — the "completeness not
/// cross-checked" notice is one of these, NOT an
/// `ElectrumDisagreement`.
fn message_warnings(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Warning(CoreWarning::Message(m)) => Some(m.clone()),
            _ => None,
        })
        .collect()
}

/// Finding 009's repro chain: like `scenario`, but block 4 holds a
/// filler (pos 0), the funding tx F (pos 1, pays our address) and the
/// spend S (pos 2, spends F's output, pays a foreign address) — with
/// S's display txid chosen to sort BEFORE F's, so the old
/// `(height, txid)` key applied the spend before its parent.
fn spend_scenario() -> (Scenario, RawTx, RawTx) {
    let a = addr(1);
    let foreign = addr(9);
    let f_tx = pay_tx(&a, 1);
    let f_txid = f_tx.txid();
    let f_disp = f_txid.to_display_hex();
    // S spends F's output and pays a foreign address; vary nlocktime
    // until S's display txid sorts before F's (≈ 50 % per try).
    let mut s_tx = RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: f_txid,
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        outputs: vec![TxOut {
            value: 90_000_000,
            script: p2pkh_script(&foreign),
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    };
    loop {
        if s_tx.txid().to_display_hex() < f_disp {
            break;
        }
        s_tx.nlocktime += 1;
        assert!(s_tx.nlocktime < 10_000, "no nlocktime sorts S before F");
    }
    let s_tx = s_tx;

    let mut blocks = Vec::with_capacity(TIP as usize + 1);
    let mut block_txids = Vec::with_capacity(TIP as usize + 1);
    let mut prev = Hash256::ZERO;
    for h in 0..=TIP {
        let txs: Vec<RawTx> = if h == 4 {
            vec![pay_tx(&foreign, 44), f_tx.clone(), s_tx.clone()]
        } else {
            vec![
                pay_tx(&foreign, 10 + h as u8),
                pay_tx(&foreign, 100 + h as u8),
            ]
        };
        let txids: Vec<Hash256> = txs.iter().map(RawTx::txid).collect();
        let blk = BlockHeader {
            version: 0,
            prev_block: prev,
            merkle_root: merkle_root(&txids),
            time: (h * 10) as u32,
            bits: 0x207_ffff,
            nonce: h as u32,
        };
        prev = blk.hash();
        blocks.push(blk);
        block_txids.push(txids);
    }
    (
        Scenario {
            blocks,
            block_txids,
            pay_a: (pay_tx(&a, 1), 3),
            pay_b: (pay_tx(&addr(2), 2), 5),
        },
        f_tx,
        s_tx,
    )
}

/// Finding 009 / card test: block 4 holds F (pays our address, pos 1)
/// and S (spends F's output, pays a foreign address, pos 2), and S's
/// display txid sorts BEFORE F's. The old `(height, txid)` key applied
/// S first — with no funding row yet, `relevant_on` dropped it, and F's
/// coin stayed wrongly spendable (and `scanned_height` pinned at the
/// tip means no P2P pass ever repairs it). Ordering by the PROVEN
/// position — Core's within-block order, parents before spends —
/// records the spend: F's coin ends spent in the fast restore AND in
/// its P2P twin.
#[test]
fn same_block_spend_applied_after_its_funding_tx() {
    let (sc, f_tx, s_tx) = spend_scenario();
    let a = addr(1);
    let s_txid = s_tx.txid();
    assert!(
        s_txid.to_display_hex() < f_tx.txid().to_display_hex(),
        "the repro needs the spend sorting before its funding tx"
    );

    let mut tables = Tables::default();
    tables_for(&sc, &f_tx, 4, &mut tables);
    tables_for(&sc, &s_tx, 4, &mut tables);
    // Electrum's history of a scripthash includes the spends of its
    // outputs: F pays A, so S (spending F) sits in A's history too.
    tables.histories.insert(
        sh_of(&a),
        vec![
            (f_tx.txid().to_display_hex(), 4),
            (s_txid.to_display_hex(), 4),
        ],
    );
    let fe = FakeElectrum::start(honest_state(&sc, tables));

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(f_tx.clone(), 4);
    side.queue_payment(s_tx.clone(), 4);
    let (calls, events, _dir, db) = run_runtime(
        "f7-order",
        &sc,
        side.clone(),
        ScriptedWallet::new(vec![a]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a],
    );

    assert!(
        calls.is_empty(),
        "no P2P scan on a proven restore: {calls:?}"
    );
    assert!(disagreements(&events).is_empty());
    let l = Ledger::open(&db, Params::REGTEST).unwrap();
    // The spend was APPLIED: F's coin carries the spend mark…
    let f_row = l
        .utxos()
        .unwrap()
        .into_iter()
        .find(|u| u.txid == f_tx.txid())
        .expect("F's coin row");
    assert_eq!(
        f_row.spent_by,
        Some((s_txid, 0)),
        "the spend must mark F's coin spent"
    );
    // …and the balance does not over-report it.
    assert_eq!(
        l.balances().unwrap().available,
        0,
        "the spent coin is not available"
    );
    // The spend itself is recorded (relevant through its input).
    assert!(l.status_of(&s_txid).unwrap().is_some(), "S is recorded");

    // -- the P2P twin (same block, block order) --------------------------
    let side2 = Arc::new(FakeSide::new(sc.blocks.clone()));
    side2.queue_payment(f_tx.clone(), 4);
    side2.queue_payment(s_tx.clone(), 4);
    let (calls2, _events2, _dir2, db2) = run_runtime(
        "f7-order-p2p",
        &sc,
        side2,
        ScriptedWallet::new(vec![a]),
        &[],
        None,
        &[a],
    );
    assert_eq!(calls2.len(), 1, "one P2P pass: {calls2:?}");
    assert_eq!(
        utxo_rows(&db),
        utxo_rows(&db2),
        "the fast path and the P2P scan must agree on the ledger rows"
    );
    let l2 = Ledger::open(&db2, Params::REGTEST).unwrap();
    let f2 = l2
        .utxos()
        .unwrap()
        .into_iter()
        .find(|u| u.txid == f_tx.txid())
        .expect("F's coin row");
    assert_eq!(f2.spent_by, Some((s_txid, 0)));
    assert_eq!(scanned_height(&db), Some("11".to_string()));
}

/// Finding 014 / card test: two paid scripthashes, ONE proof burst.
/// Before P4F-7 the fire phase ran one `request_many` window per
/// scripthash — at least one round trip per paid address. Now all
/// histories' mined entries go out as one burst: the scripted server
/// counts exactly ONE pipelined window carrying `get_merkle` requests,
/// and the request multiset is unchanged from the per-history path.
#[test]
fn one_proof_burst_over_all_histories() {
    let sc = scenario();
    let (a, b) = (addr(1), addr(2));

    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables_for(&sc, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    tables
        .histories
        .insert(sh_of(&a), vec![(sc.pay_a.0.txid().to_display_hex(), 3)]);
    tables
        .histories
        .insert(sh_of(&b), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    // A little reply latency makes the client's pipelined windows
    // observable as distinct bursts on the fake.
    let mut st = honest_state(&sc, tables);
    st.reply_delay = Duration::from_millis(25);
    let fe = FakeElectrum::start(st);

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    let (calls, events, _dir, db) = run_runtime(
        "f7-burst",
        &sc,
        side.clone(),
        ScriptedWallet::new(vec![a, b]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a, b],
    );

    assert!(calls.is_empty(), "no P2P scan: {calls:?}");
    assert!(disagreements(&events).is_empty());
    // ONE burst over both histories — not one per scripthash. Both
    // histories' proof requests must ride together in a single
    // `request_many` window: their arrival group holds >= 3 requests,
    // which the old per-scripthash bursts (2 each) can never do.
    assert!(
        fe.max_proof_group() >= 3,
        "both histories' proofs must share one pipelined burst: bursts={:?} calls={:?}",
        fe.bursts.lock().unwrap().clone(),
        fe.calls()
    );
    // The request multiset is the per-entry set — nothing more.
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for c in fe.calls() {
        let m = c.split(' ').next().unwrap().to_string();
        *counts.entry(m).or_insert(0) += 1;
    }
    assert_eq!(counts.get("blockchain.headers.subscribe"), Some(&1));
    assert_eq!(counts.get("blockchain.scripthash.get_history"), Some(&2));
    assert_eq!(counts.get("blockchain.transaction.get_merkle"), Some(&2));
    assert_eq!(counts.get("blockchain.transaction.get"), Some(&2));
    assert_eq!(counts.len(), 5, "no other requests: {counts:?}");
    // Single server: the completeness cross-check cannot run — the
    // restore is kept with the warning (decision 3).
    let mw = message_warnings(&events);
    assert_eq!(mw.len(), 1, "{mw:?}");
    assert!(
        mw[0].contains("completeness not cross-checked"),
        "{}",
        mw[0]
    );
    assert_eq!(utxo_rows(&db).len(), 2);
    assert_eq!(scanned_height(&db), Some("11".to_string()));
}

/// Finding 010 (layer 1) / card test: the primary server omits the
/// spend S from A's history (the finding's "withhold the spend").
/// Every served entry proves, so the exchange succeeds — but the
/// completeness cross-check asks the second server for the statuses
/// and they disagree: the restore is discarded, the
/// `ElectrumDisagreement` warning names the difference, and the P2P
/// fallback re-finds BOTH F and S from the chain.
#[test]
fn second_server_status_disagreement_falls_back() {
    let (sc, f_tx, s_tx) = spend_scenario();
    let a = addr(1);

    // Primary (served first): the OMISSION — F's row only.
    let mut omitted = Tables::default();
    tables_for(&sc, &f_tx, 4, &mut omitted);
    omitted
        .histories
        .insert(sh_of(&a), vec![(f_tx.txid().to_display_hex(), 4)]);
    let fe1 = FakeElectrum::start(honest_state(&sc, omitted));
    // The honest second server: the full history (F and its spend S).
    let mut full = Tables::default();
    tables_for(&sc, &f_tx, 4, &mut full);
    tables_for(&sc, &s_tx, 4, &mut full);
    full.histories.insert(
        sh_of(&a),
        vec![
            (f_tx.txid().to_display_hex(), 4),
            (s_tx.txid().to_display_hex(), 4),
        ],
    );
    let fe2 = FakeElectrum::start(honest_state(&sc, full));

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(f_tx.clone(), 4);
    side.queue_payment(s_tx.clone(), 4);
    let (calls, events, _dir, db) = run_runtime(
        "f7-xcheck",
        &sc,
        side.clone(),
        ScriptedWallet::new(vec![a]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe1.server.clone(), fe2.server.clone()],
            socks5: None,
        }),
        &[a],
    );

    let warns = disagreements(&events);
    assert_eq!(
        warns.len(),
        1,
        "one ElectrumDisagreement for the omitted spend: {warns:?}"
    );
    assert!(
        warns[0].contains("status differs"),
        "the warning names the disagreement: {}",
        warns[0]
    );
    assert_eq!(calls.len(), 1, "the P2P fallback scan ran: {calls:?}");
    // The cross-check asked the second server for STATUSES only. Its
    // lone `get_history` is the round-1 exchange (fe2 is primary after
    // fe1's cross-check fails) — the cross-check itself never fetches
    // histories.
    assert_eq!(fe2.history_requests().len(), 1, "{:?}", fe2.calls());
    assert!(
        fe2.calls()
            .iter()
            .filter(|c| c.starts_with("blockchain.scripthash.subscribe"))
            .count()
            >= 1,
        "{:?}",
        fe2.calls()
    );
    // Nothing Electrum said was kept… the fallback books the truth:
    // F spent by S.
    let l = Ledger::open(&db, Params::REGTEST).unwrap();
    let s_txid = s_tx.txid();
    let f_row = l
        .utxos()
        .unwrap()
        .into_iter()
        .find(|u| u.txid == f_tx.txid())
        .expect("F's coin row");
    assert_eq!(
        f_row.spent_by,
        Some((s_txid, 0)),
        "the fallback applied the spend"
    );
    assert!(
        l.status_of(&s_txid).unwrap().is_some(),
        "S is recorded via the fallback"
    );
    assert_eq!(scanned_height(&db), Some("11".to_string()));
}

/// Finding 010 (layer 1): the second server is unreachable — the
/// restore is KEPT (the proofs stand), with the "completeness not
/// cross-checked" warning instead of a fallback.
#[test]
fn unreachable_second_server_keeps_restore_with_warning() {
    let sc = scenario();
    let (a, b) = (addr(1), addr(2));

    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables_for(&sc, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    tables
        .histories
        .insert(sh_of(&a), vec![(sc.pay_a.0.txid().to_display_hex(), 3)]);
    tables
        .histories
        .insert(sh_of(&b), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    let fe1 = FakeElectrum::start(honest_state(&sc, tables));
    // A dead port: bind, read, drop — nothing listens there.
    let dead_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);
    let dead_server = format!("127.0.0.1:{dead}");

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    let (calls, events, _dir, db) = run_runtime(
        "f7-xcheck-dead",
        &sc,
        side.clone(),
        ScriptedWallet::new(vec![a, b]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe1.server.clone(), dead_server],
            socks5: None,
        }),
        &[a, b],
    );

    assert!(
        calls.is_empty(),
        "the restore stands — no P2P fallback: {calls:?}"
    );
    assert!(
        disagreements(&events).is_empty(),
        "an unreachable checker is not a disagreement: {:?}",
        disagreements(&events)
    );
    let mw = message_warnings(&events);
    assert_eq!(mw.len(), 1, "{mw:?}");
    assert!(
        mw[0].contains("completeness not cross-checked"),
        "{}",
        mw[0]
    );
    assert_eq!(utxo_rows(&db).len(), 2);
    assert_eq!(scanned_height(&db), Some("11".to_string()));
}

// ---------------------------------------------------------------------------
// P4F-17: the real mainnet payment through the proven fast path

#[test]
fn real_mainnet_payment_weaves_into_the_fast_path() {
    // Fixture A: the real payment bytes captured from x1.raptoreum.com.
    let v = load_fixture_a();
    let pay = &v["payment"];
    let raw = hex_decode(
        v["raw_txs"][pay["pos"].as_u64().expect("pay pos") as usize]
            .as_str()
            .expect("raw tx hex"),
    );
    let real = RawTx::decode(&mut Decoder::new(&raw)).expect("the real payment decodes");
    let payee = Hash160::from_display_hex(pay["p2pkh_hash160"].as_str().expect("hash160 hex"))
        .expect("the fixture hash160 is display hex");
    let value = pay["value_sats"].as_u64().expect("value sats");
    // The wire bytes re-hash to the node's txid and pay exactly the
    // recorded output.
    assert_eq!(
        real.txid(),
        Hash256::from_display_hex(pay["txid"].as_str().expect("payment txid"))
            .expect("display hex"),
        "the real bytes re-hash to the node's txid"
    );
    let out = &real.outputs[pay["output_n"].as_u64().expect("pay out n") as usize];
    assert_eq!(out.value, value, "payment value");
    assert_eq!(
        out.script,
        p2pkh_script(&payee),
        "the payment pays the recorded hash160"
    );

    // Weave it in: block 3's pos 1 becomes the REAL tx (real leaf in the
    // scenario's merkle tree); the fake serves its real bytes with the
    // folding branch.
    let sc = scenario_with_real_payment(&real);
    let mut tables = Tables::default();
    tables_for(&sc, &real, sc.pay_a.1, &mut tables);
    tables
        .histories
        .insert(sh_of(&payee), vec![(real.txid().to_display_hex(), 3)]);
    let fe = FakeElectrum::start(honest_state(&sc, tables));

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(real.clone(), 3);
    let (calls, events, _dir, db) = run_runtime(
        "a17-real",
        &sc,
        side.clone(),
        ScriptedWallet::new(vec![payee]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[payee],
    );

    assert!(
        calls.is_empty(),
        "the proven fast path must not touch the P2P scan: {calls:?}"
    );
    let warns = disagreements(&events);
    assert!(
        warns.is_empty(),
        "no disagreement on the real payment: {warns:?}"
    );

    // The restored wallet books EXACTLY the real output.
    let rows = utxo_rows(&db);
    assert_eq!(rows.len(), 1, "exactly one tracked output: {rows:?}");
    let (txid, vout, sats, height, _status) = &rows[0];
    assert_eq!(txid, &real.txid().to_display_hex());
    assert_eq!(*vout, 0);
    assert_eq!(*sats, value, "the booked amount is the real payment's");
    assert_eq!(*height, Some(3));
    let l = Ledger::open(&db, Params::REGTEST).unwrap();
    let st = l.status_of(&real.txid()).unwrap().unwrap();
    assert!(
        matches!(st, TxStatus::Confirmed | TxStatus::Final),
        "the real payment is mined: {st:?}"
    );
    assert_eq!(
        scanned_height(&db),
        Some("11".to_string()),
        "the verified tip is persisted"
    );
}

// ---------------------------------------------------------------------------
// P6-V31: a server whose TLS key doesn't match its pin

/// Cert B / key B of rl-electrum's pinning fixtures (P-256, self-signed,
/// made with openssl; no secret — a throwaway test key).
const PIN_CERT_B: &[u8] = include_bytes!("../../../rl-electrum/tests/fixtures/tls/cert-b.der");
const PIN_KEY_B: &[u8] = include_bytes!("../../../rl-electrum/tests/fixtures/tls/key-b.pk8.der");
/// The SPKI SHA-256 of fixture key A (the pin) and key B (what the front
/// serves) — openssl's `x509 -pubkey | pkey -pubin -outform der | sha256sum`.
const PIN_SPKI_A: &str = "f2dd0d6ebc5d8a0d23227e0acef5cf49a3d1668c7e126d63234874dc916bc659";
const PIN_SPKI_B: &str = "9a66a77eb6d7338f5f81d8d140eb8b6c0fb6d4c5f044ec7766978b1f30a9184a";

/// A loopback TLS terminator serving cert B in front of a [`FakeElectrum`]
/// backend. It listens on `127.a.b.c:50002` — port 50002 is what makes the
/// runtime dial TLS — on a fresh loopback address per front.
struct TlsFront {
    server: String,
    _thread: JoinHandle<()>,
}

impl TlsFront {
    fn start(backend: &str) -> Self {
        use tokio_rustls::rustls::ServerConfig;
        use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        let cfg = Arc::new(
            ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(PIN_CERT_B.to_vec())],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(PIN_KEY_B.to_vec())),
                )
                .unwrap(),
        );
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
            ^ std::process::id().rotate_left(13);
        let mut bound = None;
        for i in 0..64u32 {
            let x = seed.wrapping_add(i.wrapping_mul(2_654_435_761));
            let ip = format!(
                "127.{}.{}.{}",
                100 + x % 100,
                (x >> 8) % 250 + 1,
                (x >> 16) % 250 + 1
            );
            if let Ok(l) = TcpListener::bind((ip.as_str(), 50002)) {
                bound = Some((ip, l));
                break;
            }
        }
        let (ip, listener) = bound.expect("a free 127.x.y.z:50002");
        listener.set_nonblocking(true).unwrap();
        let backend = backend.to_string();
        let thread = thread::Builder::new()
            .name("tls-front".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    while let Ok((tcp, _)) = listener.accept().await {
                        let acceptor = tokio_rustls::TlsAcceptor::from(cfg.clone());
                        let backend = backend.clone();
                        tokio::spawn(async move {
                            let Ok(mut tls) = acceptor.accept(tcp).await else {
                                return;
                            };
                            let Ok(mut up) = tokio::net::TcpStream::connect(backend).await else {
                                return;
                            };
                            let _ = tokio::io::copy_bidirectional(&mut tls, &mut up).await;
                        });
                    }
                });
            })
            .unwrap();
        Self {
            server: format!("{ip}:50002"),
            _thread: thread,
        }
    }
}

/// A data dir whose pin file pins `server` to key A (the front serves B).
fn pinned_to_key_a(tag: &str, server: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rl-core-v31-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        rl_core::electrum_pins::pin_path(&dir),
        format!("pin {server} {PIN_SPKI_A} 2026-11-01\n"),
    )
    .unwrap();
    dir
}

/// The refusal sentences among the bus's message warnings.
fn refusal_messages(events: &[Event]) -> Vec<String> {
    message_warnings(events)
        .into_iter()
        .filter(|m| rl_core::electrum_pins::is_refusal_message(m))
        .collect()
}

fn pin_tables(sc: &Scenario, a: &Hash160, b: &Hash160) -> Tables {
    let mut tables = Tables::default();
    tables_for(sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables_for(sc, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    tables
        .histories
        .insert(sh_of(a), vec![(sc.pay_a.0.txid().to_display_hex(), 3)]);
    tables
        .histories
        .insert(sh_of(b), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    tables
}

/// P6-V31: server 1's TLS key differs from its pin, so it is refused
/// before any request — and the restore comes from server 2, exactly as
/// when server 1 is unreachable. Server 1 is also the completeness
/// checker, so the restore stands with "completeness not cross-checked"
/// (as `unreachable_second_server_keeps_restore_with_warning`). One plain
/// sentence names the refusal, and the pin file notes it for Settings →
/// Network's trust step (the pin itself is kept).
#[test]
fn refused_tls_key_restores_from_the_second_server() {
    let sc = scenario();
    let (a, b) = (addr(1), addr(2));
    let tables = pin_tables(&sc, &a, &b);
    let fe1 = FakeElectrum::start(honest_state(&sc, tables.clone()));
    let front = TlsFront::start(&fe1.server);
    let fe2 = FakeElectrum::start(honest_state(&sc, tables));
    let pin_dir = pinned_to_key_a("second", &front.server);

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    let (calls, events, _dir, db, _rt) = run_runtime_with(
        "v31-second",
        &sc,
        side.clone(),
        ScriptedWallet::new(vec![a, b]),
        &[],
        Some(ElectrumConfig {
            servers: vec![front.server.clone(), fe2.server.clone()],
            socks5: None,
        }),
        &[a, b],
        Some(Arc::new(ElectrumPins::open(&pin_dir))),
    );

    assert!(
        fe1.calls().is_empty(),
        "no request reaches a refused server: {:?}",
        fe1.calls()
    );
    assert!(
        calls.is_empty(),
        "the restore comes from server 2, not the P2P scan: {calls:?}"
    );
    assert!(
        disagreements(&events).is_empty(),
        "{:?}",
        disagreements(&events)
    );
    assert_eq!(fe2.history_requests().len(), 2);
    assert_eq!(utxo_rows(&db).len(), 2);
    assert_eq!(scanned_height(&db), Some("11".to_string()));
    let refusals = refusal_messages(&events);
    assert_eq!(refusals.len(), 1, "one sentence per server: {refusals:?}");
    assert!(
        refusals[0].starts_with(&format!("The certificate of {} changed", front.server)),
        "{}",
        refusals[0]
    );
    assert!(
        message_warnings(&events)
            .iter()
            .any(|m| m.contains("completeness not cross-checked")),
        "{:?}",
        message_warnings(&events)
    );
    let file = rl_core::electrum_pins::load(&pin_dir).unwrap();
    assert_eq!(
        file.refusals(),
        vec![Refusal {
            server: front.server.clone(),
            old: PIN_SPKI_A.to_string(),
            new: PIN_SPKI_B.to_string(),
        }]
    );
    assert_eq!(file.pins.len(), 1, "the pin is kept");
    assert_eq!(file.pins[0].spki_sha256, PIN_SPKI_A);
    let _ = std::fs::remove_dir_all(&pin_dir);
}

/// P6-V31: the only server is refused — the run is the one an
/// unreachable only server gives (the same P2P fallback scan, the same
/// warning count, the same ledger rows): pinning never blocks a restore.
#[test]
fn a_refused_only_server_falls_back_like_an_unreachable_one() {
    let sc = scenario();
    let (a, b) = (addr(1), addr(2));
    let fe1 = FakeElectrum::start(honest_state(&sc, pin_tables(&sc, &a, &b)));
    let front = TlsFront::start(&fe1.server);
    let pin_dir = pinned_to_key_a("only", &front.server);
    let dead_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = format!("127.0.0.1:{}", dead_listener.local_addr().unwrap().port());
    drop(dead_listener);

    let run = |tag: &str, server: String, pins: Option<Arc<ElectrumPins>>| {
        let side = Arc::new(FakeSide::new(sc.blocks.clone()));
        side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
        side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
        run_runtime_with(
            tag,
            &sc,
            side,
            ScriptedWallet::new(vec![a, b]),
            &[],
            Some(ElectrumConfig {
                servers: vec![server],
                socks5: None,
            }),
            &[a, b],
            pins,
        )
    };
    let (dead_calls, dead_events, _d1, dead_db, _r1) = run("v31-dead", dead, None);
    let (calls, events, _d2, db, _r2) = run(
        "v31-refused",
        front.server.clone(),
        Some(Arc::new(ElectrumPins::open(&pin_dir))),
    );

    assert!(!dead_calls.is_empty(), "unreachable: the P2P scan runs");
    assert_eq!(calls, dead_calls, "refused: the same P2P scan");
    assert_eq!(
        disagreements(&events).len(),
        disagreements(&dead_events).len(),
        "{:?} vs {:?}",
        disagreements(&events),
        disagreements(&dead_events)
    );
    assert_eq!(utxo_rows(&db), utxo_rows(&dead_db));
    assert_eq!(utxo_rows(&db).len(), 2);
    assert_eq!(scanned_height(&db), Some("11".to_string()));
    assert!(fe1.calls().is_empty(), "{:?}", fe1.calls());
    assert_eq!(refusal_messages(&events).len(), 1);
    assert!(refusal_messages(&dead_events).is_empty());
    let _ = std::fs::remove_dir_all(&pin_dir);
}

/// A TLS-route listener (port 50002 on a free 127.x.y.z) that accepts the
/// TCP connection through the kernel backlog and then never says a word:
/// the TLS handshake waits for a reply that never comes.
fn silent_tls_listener(salt: u32) -> (String, TcpListener) {
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos()
        ^ std::process::id().rotate_left(7)
        ^ salt.rotate_left(17);
    for i in 0..64u32 {
        let x = seed.wrapping_add(i.wrapping_mul(2_654_435_761));
        let ip = format!(
            "127.{}.{}.{}",
            100 + x % 100,
            (x >> 8) % 250 + 1,
            (x >> 16) % 250 + 1
        );
        if let Ok(l) = TcpListener::bind((ip.as_str(), 50002)) {
            return (format!("{ip}:50002"), l);
        }
    }
    panic!("a free 127.x.y.z:50002");
}

/// P6-X63b (the GUI's quick fallback): two servers that accept the TCP
/// connection but never finish the TLS handshake. The transport's own
/// bounds are 15 s per handshake, so the fast path used to wait 30 s
/// before the P2P scan; the shared connect budget caps it at about 10 s.
/// The P2P scan then books the wallet as the unreachable case does, and
/// the warning says no server was reachable (the GUI shows its plain
/// "using the peer-to-peer network instead" line for it).
#[test]
fn silent_servers_fall_back_to_p2p_within_the_connect_budget() {
    let sc = scenario();
    let (a, b) = (addr(1), addr(2));
    let (s1, _l1) = silent_tls_listener(1);
    let (s2, _l2) = silent_tls_listener(2);
    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    let started = Instant::now();
    let (calls, events, _dir, db, _rt) = run_runtime_with(
        "x63b-silent",
        &sc,
        side,
        ScriptedWallet::new(vec![a, b]),
        &[],
        Some(ElectrumConfig {
            servers: vec![s1, s2],
            socks5: None,
        }),
        &[a, b],
        None,
    );
    let took = started.elapsed();
    assert!(
        took < Duration::from_secs(14),
        "the P2P fallback waited {took:?} for silent servers (budget about 10 s)"
    );
    assert!(!calls.is_empty(), "the P2P scan runs");
    let warns = disagreements(&events);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert!(
        warns[0].starts_with("no reachable electrum server"),
        "{warns:?}"
    );
    assert_eq!(utxo_rows(&db).len(), 2);
    assert_eq!(scanned_height(&db), Some("11".to_string()));
}

/// P6-X63b review C1: the connect budget is shared, but a silent FIRST
/// server (SYNs dropped, or a hung TLS handshake) must not spend all of
/// it: each untried server gets a fair share of what is left, so the
/// honest second server is still tried inside the budget and the restore
/// comes from it. No P2P scan and no `ElectrumDisagreement` (the GUI's
/// "couldn't reach the Electrum servers" line would be untrue while one
/// server is up). The completeness cross-check then cannot reach the
/// silent server and keeps the restore with its "not cross-checked"
/// warning. The old code gave the first attempt the whole 10 s, never
/// tried the second server, and ran the P2P scan.
#[test]
fn silent_first_server_restores_from_the_second_within_the_budget() {
    let sc = scenario();
    let (a, b) = (addr(1), addr(2));
    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables_for(&sc, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    tables
        .histories
        .insert(sh_of(&a), vec![(sc.pay_a.0.txid().to_display_hex(), 3)]);
    tables
        .histories
        .insert(sh_of(&b), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    let (s1, _l1) = silent_tls_listener(3);
    let fe2 = FakeElectrum::start(honest_state(&sc, tables));
    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    let started = Instant::now();
    let (calls, events, _dir, db, _rt) = run_runtime_with(
        "x63b-silent-first",
        &sc,
        side,
        ScriptedWallet::new(vec![a, b]),
        &[],
        Some(ElectrumConfig {
            servers: vec![s1, fe2.server.clone()],
            socks5: None,
        }),
        &[a, b],
        None,
    );
    let took = started.elapsed();
    assert!(
        calls.is_empty(),
        "the restore must come from server 2, not the P2P scan: {calls:?}"
    );
    assert!(
        disagreements(&events).is_empty(),
        "server 2 was reachable, so no fallback warning: {:?}",
        disagreements(&events)
    );
    assert_eq!(fe2.history_requests().len(), 2, "{:?}", fe2.calls());
    let mw = message_warnings(&events);
    assert_eq!(mw.len(), 1, "{mw:?}");
    assert!(
        mw[0].contains("completeness not cross-checked"),
        "{}",
        mw[0]
    );
    assert_eq!(utxo_rows(&db).len(), 2);
    assert_eq!(scanned_height(&db), Some("11".to_string()));
    // Server 1's share (5 s of the 10 s budget), then the cross-check's
    // own try at it (the transport's 15 s handshake bound): about 20 s.
    // Before P6-X63b it was 15 s + 15 s.
    assert!(
        took < Duration::from_secs(28),
        "the restore from server 2 took {took:?}"
    );
}

// ---------------------------------------------------------------------------
// P6-X113 A: a refused scan start goes back to the header pass. The refusal
// used to leave the startup at the scan phase, so no header pass ran again
// in the process and a store based above the start was never extended
// (measured 11-29 on mainnet: "the store is being extended down first" at
// every retry, for ever).
// ---------------------------------------------------------------------------

/// What [`CoverSide`] saw, and its scripted failures.
#[derive(Default)]
struct CoverState {
    /// The lowest header the side holds.
    base: u64,
    /// The last `cover_from` ask (the live side's persistent cover).
    asked: Option<u64>,
    /// Every `cover_from` ask, in order.
    asks: Vec<u64>,
    /// `headers()` calls so far.
    passes: usize,
    /// Header passes that cannot extend the store yet (from the first on).
    failing_passes: usize,
    /// `sml()` calls so far, and which of them fail (by number, from 0).
    smls: usize,
    failing_smls: Vec<usize>,
    /// Every start `scan` was given.
    scans: Vec<u64>,
}

/// A side whose store is extended down only inside a header pass that was
/// asked for the wallet's full cover.
struct CoverSide {
    full: u64,
    tip_hash: Hash256,
    state: Mutex<CoverState>,
}

impl CoverSide {
    fn new(sc: &Scenario, base: u64, full: u64) -> Arc<Self> {
        Arc::new(Self {
            full,
            tip_hash: sc.blocks[TIP as usize].hash(),
            state: Mutex::new(CoverState {
                base,
                ..CoverState::default()
            }),
        })
    }

    fn with<R>(&self, f: impl FnOnce(&mut CoverState) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }
}

impl SpvSide for CoverSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        self.with(|s| {
            s.passes += 1;
            if s.passes > s.failing_passes && s.asked == Some(self.full) {
                s.base = s.base.min(self.full);
            }
        });
        Ok(HeaderPhase {
            tip: TIP,
            hash: self.tip_hash,
            pow_verified_through: TIP,
            forked_at: None,
            peers: 3,
            agreed: true,
        })
    }

    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        let fails = self.with(|s| {
            let n = s.smls;
            s.smls += 1;
            s.failing_smls.contains(&n)
        });
        if fails {
            return Err(SpvError::Phase {
                phase: "sml",
                message: "no sml".into(),
            });
        }
        Ok(tip - 8)
    }

    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }

    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: Some(TIP),
            live: true,
        })
    }

    fn scan(&self, _watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        self.with(|s| s.scans.push(start));
        Ok(ScanPhase {
            scanned: TIP,
            events: Vec::new(),
            withheld: Vec::new(),
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase::default())
    }

    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }

    fn cover_from(&self, height: u64) {
        self.with(|s| {
            s.asked = Some(height);
            s.asks.push(height);
        });
    }

    fn covers(&self, height: u64) -> bool {
        self.with(|s| height >= s.base)
    }
}

/// A mainnet runtime (the chain with a checkpoint table: its new-wallet
/// base is not genesis) over a [`CoverSide`]. Without a server the wallet's
/// cover is asked from the first pass on; with one (a port nothing listens
/// on) the fast restore is armed and fails.
fn cover_runtime(
    tag: &str,
    side: &Arc<CoverSide>,
    settings: &[(&str, &str)],
    server: Option<String>,
) -> (SpvRuntime, broadcast::Receiver<Event>, PathBuf) {
    let (_dir, db) = make_wallet_db(tag, settings);
    let (tx, rx) = broadcast::channel::<Event>(256);
    let rt = SpvRuntime::new(Chain::Mainnet, side.clone(), None, tx, clock_fixed(0), None)
        .with_wallet_db(Some(db.clone()))
        .with_electrum(server.map(|s| ElectrumConfig {
            servers: vec![s],
            socks5: None,
        }));
    (rt, rx, db)
}

/// A loopback address nothing listens on.
fn dead_server() -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("127.0.0.1:{}", l.local_addr().unwrap().port())
}

/// The measured bug: the fast restore of a full-history wallet fails, the
/// P2P fallback's start is below the store's base, and the startup is
/// refused. The NEXT startup runs the header pass again, now with the full
/// cover, and the scan runs from the start.
#[test]
fn x113_a_refused_fallback_runs_the_header_pass_again() {
    let sc = scenario();
    let side = CoverSide::new(&sc, 8, 0);
    let (mut rt, mut rx, db) = cover_runtime(
        "x113-refused",
        &side,
        &[("scan_from", "1")],
        Some(dead_server()),
    );
    let wallet = ScriptedWallet::new(vec![addr(1)]);

    let err = rt
        .startup(&wallet)
        .expect_err("a start below the store is refused");
    assert!(
        err.to_string()
            .contains("scan start 1 is below the stored headers"),
        "{err}"
    );
    assert_eq!(disagreements(&drain_events(&mut rx)).len(), 1);
    side.with(|s| {
        assert_eq!(s.passes, 1);
        // The header pass asked for the new-wallet base only, the refusal
        // for the wallet's own cover.
        assert_eq!(s.asks.len(), 2, "{:?}", s.asks);
        assert!(s.asks[0] > 0, "{:?}", s.asks);
        assert_eq!(s.asks[1], 0, "{:?}", s.asks);
        assert!(s.scans.is_empty(), "{:?}", s.scans);
    });
    assert_eq!(scanned_height(&db), None);

    rt.startup(&wallet)
        .expect("the header pass extended the store, so the scan runs");
    side.with(|s| {
        assert_eq!(s.passes, 2, "the retry must run the header pass again");
        assert_eq!(s.asks[2..], [0], "with the full cover: {:?}", s.asks);
        assert_eq!(s.scans, vec![1], "the P2P scan runs from the start");
    });
    assert_eq!(scanned_height(&db), Some(TIP.to_string()));
    assert!(
        disagreements(&drain_events(&mut rx)).is_empty(),
        "one exchange per process: the retry does not ask Electrum again"
    );
}

/// The same refusal as long as the peers cannot deliver: every retry runs
/// one header pass, and the first one that lands the extension lets the
/// scan run.
#[test]
fn x113_every_retry_of_a_refused_start_runs_one_header_pass() {
    let sc = scenario();
    let side = CoverSide::new(&sc, 8, 0);
    side.with(|s| s.failing_passes = 3);
    let (mut rt, _rx, db) = cover_runtime("x113-retries", &side, &[("scan_from", "1")], None);
    let wallet = ScriptedWallet::new(vec![addr(1)]);
    for pass in 1..=3 {
        rt.startup(&wallet).expect_err("not covered yet");
        side.with(|s| {
            assert_eq!(s.passes, pass);
            assert!(s.scans.is_empty());
        });
        assert_eq!(scanned_height(&db), None);
    }
    rt.startup(&wallet).expect("covered");
    side.with(|s| {
        assert_eq!(s.passes, 4);
        assert_eq!(s.scans, vec![1]);
    });
}

/// The re-check's refusal (a growth floor below the store's base) is the
/// same dead end, with the same way out.
#[test]
fn x113_a_refused_recheck_runs_the_header_pass_again() {
    let sc = scenario();
    let side = CoverSide::new(&sc, 8, 3);
    // The first pass cannot extend (no peer served the headers).
    side.with(|s| s.failing_passes = 1);
    let tip = TIP.to_string();
    let (mut rt, _rx, db) = cover_runtime(
        "x113-recheck",
        &side,
        &[("scanned_height", tip.as_str()), ("scan_growth_floor", "2")],
        None,
    );
    let wallet = ScriptedWallet::new(vec![addr(1)]);

    let err = rt
        .startup(&wallet)
        .expect_err("a re-check below the store is refused");
    assert!(
        err.to_string()
            .contains("scan re-check start 3 is below the stored headers"),
        "{err}"
    );
    side.with(|s| {
        assert_eq!(s.passes, 1);
        assert!(s.scans.is_empty(), "{:?}", s.scans);
    });

    rt.startup(&wallet)
        .expect("the header pass extended the store, so the re-check runs");
    side.with(|s| {
        assert_eq!(s.passes, 2, "the retry must run the header pass again");
        assert_eq!(
            s.scans.first(),
            Some(&3),
            "the re-check reads from its floor: {:?}",
            s.scans
        );
    });
    let d = WalletDb::open(&db).unwrap();
    assert_eq!(
        d.settings_get("scan_growth_floor")
            .unwrap()
            .unwrap_or_default(),
        "",
        "the re-check ran, so the floor is cleared"
    );
}

/// Running the finality phases a second time: an outage in the first run
/// ends when the second run's chain succeeds. (The steady round would
/// otherwise go on treating it as down: `Locked` events ignored, the chain
/// fetched again.)
#[test]
fn x113_a_repeated_finality_chain_ends_the_outage() {
    let sc = scenario();
    let side = CoverSide::new(&sc, 8, 0);
    side.with(|s| {
        s.failing_passes = 1;
        s.failing_smls = vec![0];
    });
    let (mut rt, _rx, _db) = cover_runtime("x113-fin-up", &side, &[("scan_from", "1")], None);
    let wallet = ScriptedWallet::new(vec![addr(1)]);
    rt.startup(&wallet).expect_err("not covered yet");
    assert!(!rt.chainlock_live(), "the sml phase failed");
    rt.startup(&wallet).expect("covered");
    assert!(rt.chainlock_live(), "the second chain is live");
    assert_eq!(side.with(|s| s.smls), 2);
    rt.pump(&wallet).expect("a steady round");
    assert_eq!(
        side.with(|s| s.smls),
        2,
        "no outage stands, so the round has nothing to retry"
    );
}

/// ...and one that fails the second time is down: the first run's live
/// flag does not outlive the chain that set it.
#[test]
fn x113_a_repeated_finality_chain_that_fails_is_down() {
    let sc = scenario();
    let side = CoverSide::new(&sc, 8, 0);
    side.with(|s| {
        s.failing_passes = 1;
        s.failing_smls = vec![1];
    });
    let (mut rt, _rx, _db) = cover_runtime("x113-fin-down", &side, &[("scan_from", "1")], None);
    let wallet = ScriptedWallet::new(vec![addr(1)]);
    rt.startup(&wallet).expect_err("not covered yet");
    assert!(rt.chainlock_live(), "the first chain is live");
    rt.startup(&wallet).expect("covered");
    assert!(!rt.chainlock_live(), "the second chain failed");
    rt.pump(&wallet).expect("a steady round");
    assert_eq!(side.with(|s| s.smls), 3, "the round retries the chain");
    assert!(rt.chainlock_live(), "and it recovered");
}

// ---------------------------------------------------------------------------
// P6-X113 B: the exchange's deadline follows the work, and the cross-check
// after a long exchange has its time.
// ---------------------------------------------------------------------------

/// The exchange's base budget in these tests (60 s in the app).
const X113_BASE: Duration = Duration::from_secs(1);

/// A history that lists payment A `n` times (the server proves each row on
/// its own: 2 replies a row, the block's header is held).
fn x113_tables(sc: &Scenario, n: usize) -> Tables {
    let mut tables = Tables::default();
    tables_for(sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables.histories.insert(
        sh_of(&addr(1)),
        vec![(sc.pay_a.0.txid().to_display_hex(), 3); n],
    );
    tables
}

/// A fake server over `tables` whose replies come `delay` apart.
fn x113_server(sc: &Scenario, tables: Tables, delay: Duration) -> FakeElectrum {
    let mut st = honest_state(sc, tables);
    st.reply_delay = delay;
    FakeElectrum::start(st)
}

/// What one startup with the short budget did.
struct X113Run {
    scans: Vec<(usize, u64)>,
    events: Vec<Event>,
    db: PathBuf,
    took: Duration,
}

/// A runtime with the short budget over `servers`, its P2P side, its event
/// stream and its wallet db.
fn x113_runtime(
    tag: &str,
    sc: &Scenario,
    servers: &[&FakeElectrum],
) -> (
    SpvRuntime,
    Arc<FakeSide>,
    broadcast::Receiver<Event>,
    PathBuf,
) {
    let a = addr(1);
    let (dir, db) = make_wallet_db(tag, &[]);
    let ledger = Ledger::open(dir.join("wallet.sqlite"), Params::REGTEST).unwrap();
    note_address(&ledger, &a, 0);
    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    let (tx, rx) = broadcast::channel::<Event>(64);
    let rt = SpvRuntime::new(
        Chain::Regtest,
        side.clone(),
        None,
        tx,
        clock_fixed(0),
        Some(ledger),
    )
    .with_wallet_db(Some(db.clone()))
    .with_chain_dir(make_chain_dir(sc))
    .with_electrum(Some(ElectrumConfig {
        servers: servers.iter().map(|s| s.server.clone()).collect(),
        socks5: None,
    }))
    .with_electrum_exchange_base(X113_BASE);
    (rt, side, rx, db)
}

fn x113_run(tag: &str, sc: &Scenario, servers: &[&FakeElectrum]) -> X113Run {
    let (mut rt, side, mut rx, db) = x113_runtime(tag, sc, servers);
    let started = Instant::now();
    rt.startup(&ScriptedWallet::new(vec![addr(1)])).unwrap();
    X113Run {
        scans: side.scan_calls(),
        events: drain_events(&mut rx),
        db,
        took: started.elapsed(),
    }
}

/// How often a server was asked for statuses (the cross-check's question).
fn status_asks(fe: &FakeElectrum) -> usize {
    fe.calls()
        .iter()
        .filter(|c| c.starts_with("blockchain.scripthash.subscribe"))
        .count()
}

/// An exchange longer than its base budget at a steady 100 replies/s is
/// kept, and the second server still cross-checks it.
#[test]
fn x113_a_long_exchange_is_kept_and_cross_checked() {
    let sc = scenario();
    let fe1 = x113_server(&sc, x113_tables(&sc, 75), Duration::from_millis(10));
    let fe2 = x113_server(&sc, x113_tables(&sc, 75), Duration::ZERO);
    let run = x113_run("x113-long-agree", &sc, &[&fe1, &fe2]);
    assert!(run.took > X113_BASE + X113_BASE / 4, "{:?}", run.took);
    assert!(
        disagreements(&run.events).is_empty(),
        "{:?}",
        disagreements(&run.events)
    );
    assert!(
        message_warnings(&run.events).is_empty(),
        "{:?}",
        message_warnings(&run.events)
    );
    assert!(run.scans.is_empty(), "no P2P scan: {:?}", run.scans);
    assert_eq!((status_asks(&fe1), status_asks(&fe2)), (1, 1));
    assert_eq!(utxo_rows(&run.db).len(), 1);
    assert_eq!(scanned_height(&run.db), Some(TIP.to_string()));
}

/// ...and a second server that disagrees still discards it.
#[test]
fn x113_a_long_exchange_still_loses_a_disagreeing_cross_check() {
    let sc = scenario();
    let fe1 = x113_server(&sc, x113_tables(&sc, 75), Duration::from_millis(10));
    let fe2 = x113_server(&sc, x113_tables(&sc, 74), Duration::ZERO);
    let run = x113_run("x113-long-differ", &sc, &[&fe1, &fe2]);
    assert!(run.took > X113_BASE + X113_BASE / 4, "{:?}", run.took);
    let warns = disagreements(&run.events);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert!(warns[0].contains("status differs"), "{}", warns[0]);
    assert_eq!(run.scans.len(), 1, "the P2P fallback ran: {:?}", run.scans);
    assert_eq!(scanned_height(&run.db), Some(TIP.to_string()));
}

/// The cross-check gets its own time however little the exchange left: a
/// second server that takes 3 s to answer agrees, although the budget ended
/// long before.
#[test]
fn x113_the_cross_check_has_time_after_a_late_exchange() {
    let sc = scenario();
    let fe1 = x113_server(&sc, x113_tables(&sc, 20), Duration::from_millis(10));
    let fe2 = x113_server(&sc, x113_tables(&sc, 20), Duration::from_secs(3));
    let run = x113_run("x113-floor", &sc, &[&fe1, &fe2]);
    assert!(run.took > Duration::from_secs(3), "{:?}", run.took);
    assert!(
        message_warnings(&run.events).is_empty(),
        "the restore must be cross-checked: {:?}",
        message_warnings(&run.events)
    );
    assert!(disagreements(&run.events).is_empty());
    assert!(run.scans.is_empty(), "no P2P scan: {:?}", run.scans);
    assert_eq!(status_asks(&fe2), 1);
}

// ---------------------------------------------------------------------------
// P6-X113 D + E: the counter, the failure classes, and a closing app.
// ---------------------------------------------------------------------------

/// The counter runs from 0 to the listed payments, never past them, never
/// back, and the next startup begins without one.
#[test]
fn x113_the_payment_counter_runs_to_the_total_and_resets() {
    let sc = scenario();
    let fe1 = x113_server(&sc, x113_tables(&sc, 75), Duration::from_millis(5));
    let fe2 = x113_server(&sc, x113_tables(&sc, 75), Duration::ZERO);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sampler = {
        let stop = stop.clone();
        thread::spawn(move || {
            let mut seen: Vec<(u64, u64)> = Vec::new();
            // The slot is the process's: an earlier test's last count may
            // stand in it until this run's startup resets it.
            let mut left_over = spv_fast_restore_progress();
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let now = spv_fast_restore_progress();
                if now != left_over {
                    left_over = None;
                }
                if let Some(n) = now
                    && left_over.is_none()
                    && seen.last() != Some(&n)
                {
                    seen.push(n);
                }
                thread::sleep(Duration::from_millis(1));
            }
            seen
        })
    };
    let run = x113_run("x113-counter", &sc, &[&fe1, &fe2]);
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let seen = sampler.join().unwrap();
    assert!(disagreements(&run.events).is_empty());
    assert_eq!(spv_fast_restore_status(), Some(FastRestoreStatus::Done));
    assert_eq!(spv_fast_restore_progress(), Some((75, 75)));
    assert!(seen.len() > 10, "the counter moved: {seen:?}");
    assert!(seen[0].0 < 10, "from the start: {seen:?}");
    assert!(
        seen.iter().all(|&(done, total)| total == 75 && done <= 75),
        "{seen:?}"
    );
    assert!(seen.windows(2).all(|w| w[0].0 < w[1].0), "{seen:?}");

    // The next startup (here one without a server) starts with no counter.
    let (mut rt, _side, _rx, _db) = x113_runtime("x113-counter-2", &sc, &[]);
    rt.startup(&ScriptedWallet::new(vec![addr(1)])).unwrap();
    assert_eq!(spv_fast_restore_progress(), None);
}

/// A payment in a grown window is counted on top of the earlier ones.
#[test]
fn x113_a_grown_window_adds_its_payments() {
    let sc = scenario();
    let (a, b) = (addr(1), addr(2));
    let mut tables = x113_tables(&sc, 3);
    tables_for(&sc, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    tables
        .histories
        .insert(sh_of(&b), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    let fe = x113_server(&sc, tables, Duration::ZERO);
    let (mut rt, _side, _rx, _db) = x113_runtime("x113-grown", &sc, &[&fe]);
    let wallet = ScriptedWallet::new(vec![a]);
    wallet.grow(a, b);
    rt.startup(&wallet).unwrap();
    assert_eq!(spv_fast_restore_progress(), Some((4, 4)));
}

/// A trickling server is reported in the "too slow" class; the P2P scan
/// runs.
#[test]
fn x113_a_slow_exchange_is_reported_as_slow() {
    let sc = scenario();
    let fe = x113_server(&sc, x113_tables(&sc, 75), Duration::from_millis(200));
    let run = x113_run("x113-slow", &sc, &[&fe]);
    let warns = disagreements(&run.events);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert!(warns[0].starts_with(ELECTRUM_TOO_SLOW), "{}", warns[0]);
    assert_eq!(spv_fast_restore_status(), Some(FastRestoreStatus::Failed));
    assert_eq!(run.scans.len(), 1, "{:?}", run.scans);
    assert!(run.took < Duration::from_secs(4), "{:?}", run.took);
}

/// A server that contradicts us is what the user is told, also when the
/// next one is too slow.
#[test]
fn x113_a_contradiction_is_not_hidden_behind_a_slow_server() {
    let sc = scenario();
    let mut bad = honest_state(&sc, x113_tables(&sc, 1));
    let mut tip = sc.blocks[TIP as usize];
    tip.nonce += 1;
    bad.server_tip_header_hex = header_hex(&tip);
    let fe1 = FakeElectrum::start(bad);
    let fe2 = x113_server(&sc, x113_tables(&sc, 75), Duration::from_millis(200));
    let run = x113_run("x113-contra", &sc, &[&fe1, &fe2]);
    let warns = disagreements(&run.events);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert!(
        warns[0].starts_with("electrum tip disagreement"),
        "{}",
        warns[0]
    );
    assert_eq!(run.scans.len(), 1, "{:?}", run.scans);
}

/// An app that closes during a long exchange does not wait it out: the
/// startup ends as a stopped one, nothing is reported as failed and nothing
/// is kept.
#[test]
fn x113_a_closing_app_ends_a_long_exchange() {
    let sc = scenario();
    let fe1 = x113_server(&sc, x113_tables(&sc, 400), Duration::from_millis(10));
    let fe2 = x113_server(&sc, x113_tables(&sc, 400), Duration::from_millis(10));
    let (mut rt, side, mut rx, db) = x113_runtime("x113-close", &sc, &[&fe1, &fe2]);
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    rl_spv::scan::scanner::set_stop_flag(Some(flag.clone()));
    let closer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(500));
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let started = Instant::now();
    let outcome = rt.startup(&ScriptedWallet::new(vec![addr(1)]));
    let took = started.elapsed();
    rl_spv::scan::scanner::set_stop_flag(None);
    closer.join().unwrap();
    let err = outcome.expect_err("a stopped startup is not done");
    assert!(err.to_string().contains("scan stopped"), "{err}");
    assert!(
        took < Duration::from_secs(3),
        "8 s of replies were left: {took:?}"
    );
    assert!(disagreements(&drain_events(&mut rx)).is_empty());
    assert_eq!(spv_fast_restore_status(), None);
    assert!(side.scan_calls().is_empty(), "{:?}", side.scan_calls());
    assert!(
        fe2.history_requests().is_empty(),
        "no further server is asked: {:?}",
        fe2.history_requests()
    );
    assert_eq!(scanned_height(&db), None);
}

/// P6-X122: the server is one block AHEAD of us (a block arrived while
/// our finality checks ran), and its history lists a payment to a watched
/// address in that newest block. Before P6-X122 the proof burst refused
/// that entry (no held header above our tip — `HeaderNotHeld`) and failed
/// the whole exchange, so the import fell back to the slow P2P scan —
/// although the events above our tip are dropped a few lines later anyway
/// (`entry.height <= self.tip.height`) and the normal catch-up reads
/// those blocks from the resume point `server_tip.min(self.tip.height)`.
/// Now the above-tip entries are dropped before the burst: the import
/// completes through Fast, the below-tip payment is booked, and the one
/// above our tip is left for the catch-up.
#[test]
fn a_payment_above_our_tip_does_not_fail_the_exchange() {
    let sc = scenario();
    let (a, b) = (addr(1), addr(2));

    // Block TIP+1 on top of our chain: the server has indexed it. It
    // holds one more payment to watched address `a` (at pos 1). Our
    // side and chain dir stay at TIP — only the server sees the new
    // block.
    let above_pay = pay_tx(&a, 78);
    let txs_above = [pay_tx(&addr(9), 200 + TIP as u8), above_pay.clone()];
    let txids_above: Vec<Hash256> = txs_above.iter().map(RawTx::txid).collect();
    let h_above = BlockHeader {
        version: 0,
        prev_block: sc.blocks[TIP as usize].hash(),
        merkle_root: merkle_root(&txids_above),
        time: ((TIP + 1) * 10) as u32,
        bits: 0x207_ffff,
        nonce: (TIP + 1) as u32,
    };
    // The extended scenario (one more block) exists only to build the
    // server's tables and served header — the runtime runs on `sc`.
    let mut sc_ext = scenario();
    sc_ext.blocks.push(h_above);
    sc_ext.block_txids.push(txids_above);

    // The server's tables: the usual payments plus the one in ITS newest
    // block; `a`'s history carries both its old and the new payment.
    let mut tables = Tables::default();
    tables_for(&sc_ext, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables_for(&sc_ext, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    tables_for(&sc_ext, &above_pay, TIP + 1, &mut tables);
    tables
        .histories
        .insert(sh_of(&a), vec![(sc.pay_a.0.txid().to_display_hex(), 3)]);
    tables
        .histories
        .insert(sh_of(&b), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    tables
        .histories
        .get_mut(&sh_of(&a))
        .unwrap()
        .push((above_pay.txid().to_display_hex(), (TIP + 1) as i64));
    // The server claims block TIP+1: subscribe serves that header, and
    // the ahead-of tip check's `block.header(our tip)` is answered with
    // our own tip header (the server has it — it built on it).
    let mut st = honest_state(&sc, tables);
    st.server_tip = TIP + 1;
    st.server_tip_header_hex = header_hex(&sc_ext.blocks[TIP as usize + 1]);
    st.header_at
        .insert(TIP, header_hex(&sc.blocks[TIP as usize]));
    let fe = FakeElectrum::start(st);

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    let (calls, events, _dir, db) = run_runtime(
        "x122-above",
        &sc,
        side,
        ScriptedWallet::new(vec![a, b]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a, b],
    );

    assert!(
        calls.is_empty(),
        "a server one block ahead must still serve the restore (the \
         above-tip entry is dropped, not a disagreement): {calls:?}"
    );
    assert!(
        disagreements(&events).is_empty(),
        "no ElectrumDisagreement: {:?}",
        disagreements(&events)
    );
    let rows = utxo_rows(&db);
    assert_eq!(
        rows.len(),
        2,
        "the two below-tip payments landed, the above-tip one did not: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|(t, _, _, h, _)| t == &sc.pay_a.0.txid().to_display_hex() && *h == Some(3)),
        "the first payment is booked: {rows:?}"
    );
    assert!(
        !rows
            .iter()
            .any(|(t, ..)| t == &above_pay.txid().to_display_hex()),
        "the payment above our tip is not booked by the exchange (the \
         catch-up owns it): {rows:?}"
    );
    assert_eq!(
        scanned_height(&db),
        Some("11".to_string()),
        "the resume point is our own tip when the server is ahead"
    );
}

/// P6-X122 boundary: an entry at EXACTLY our tip height is proved as
/// before — the drop above the tip is strict.
#[test]
fn a_payment_at_our_tip_is_still_proved() {
    let sc0 = scenario();
    let (a, b) = (addr(1), addr(2));

    // Rewrite the tip block so it pays `a`: its tx list gains the
    // payment and its merkle root follows. It is the last block, so
    // nothing links on.
    let tip_pay = pay_tx(&a, 79);
    let txs_tip = [pay_tx(&addr(9), 10 + TIP as u8), tip_pay.clone()];
    let txids_tip: Vec<Hash256> = txs_tip.iter().map(RawTx::txid).collect();
    let mut h_tip = sc0.blocks[TIP as usize];
    h_tip.merkle_root = merkle_root(&txids_tip);
    let mut sc = sc0;
    sc.blocks[TIP as usize] = h_tip;
    sc.block_txids[TIP as usize] = txids_tip;

    let mut tables = Tables::default();
    tables_for(&sc, &sc.pay_a.0, sc.pay_a.1, &mut tables);
    tables_for(&sc, &sc.pay_b.0, sc.pay_b.1, &mut tables);
    tables_for(&sc, &tip_pay, TIP, &mut tables);
    tables.histories.insert(
        sh_of(&a),
        vec![
            (sc.pay_a.0.txid().to_display_hex(), 3),
            (tip_pay.txid().to_display_hex(), TIP as i64),
        ],
    );
    tables
        .histories
        .insert(sh_of(&b), vec![(sc.pay_b.0.txid().to_display_hex(), 5)]);
    let st = honest_state(&sc, tables);
    let fe = FakeElectrum::start(st);

    let side = Arc::new(FakeSide::new(sc.blocks.clone()));
    side.queue_payment(sc.pay_a.0.clone(), sc.pay_a.1);
    side.queue_payment(sc.pay_b.0.clone(), sc.pay_b.1);
    side.queue_payment(tip_pay.clone(), TIP);
    let (calls, events, _dir, db) = run_runtime(
        "x122-at-tip",
        &sc,
        side,
        ScriptedWallet::new(vec![a, b]),
        &[],
        Some(ElectrumConfig {
            servers: vec![fe.server.clone()],
            socks5: None,
        }),
        &[a, b],
    );

    assert!(
        calls.is_empty(),
        "a server at our tip serves the restore: {calls:?}"
    );
    assert!(
        disagreements(&events).is_empty(),
        "no disagreement: {:?}",
        disagreements(&events)
    );
    let rows = utxo_rows(&db);
    assert_eq!(
        rows.len(),
        3,
        "both histories' payments plus the tip-block one: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|(t, _, _, h, _)| t == &tip_pay.txid().to_display_hex() && *h == Some(TIP)),
        "the payment in the tip block is booked: {rows:?}"
    );
    assert_eq!(
        scanned_height(&db),
        Some("11".to_string()),
        "the resume point is our tip"
    );
}
