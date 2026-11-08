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
//! - `tip_disagreement_falls_back_with_warning` — a server whose tip
//!   header does not hash to ours is refused before any history is
//!   asked, with the same warning + fallback.
//! - `gap_growth_reasks_the_newly_marked_window` — a payment observed in
//!   the proven history marks its payee; the grown window's new
//!   scripthash is re-asked until it stops growing (decision 3).
//! - `scanned_height_set_skips_the_fast_path` — a wallet with a
//!   persisted resume point never asks Electrum; the P2P scan resumes
//!   from `scanned_height + 1` as today.
//!
//! No live network: the Electrum server is a plain-TCP JSON-line fake on
//! a loopback port, driven from a `std::thread`.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_core::api::{CoreWarning, Event};
use rl_core::spv::{
    ClPhase, ElectrumConfig, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvRuntime,
    SpvSide, WalletWatch,
};
use rl_core::{Address, Chain, Params};
use rl_electrum::scripthash_of_script;
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Encodable, Encoder};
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
// the fake ElectrumX 1.4 server (plain TCP, JSON line per call)

/// The rows one fake server serves. Keys are display-hex ids.
#[derive(Default)]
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
        tables,
    }
}

/// A single-connection fake ElectrumX over loopback TCP (no tokio needed
/// server-side): one JSON line request in, one JSON line response out.
/// `calls` records every `method first-param` the client made.
struct FakeElectrum {
    server: String,
    calls: Arc<Mutex<Vec<String>>>,
    _thread: JoinHandle<()>,
}

impl FakeElectrum {
    fn start(state: FakeState) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        let thread = thread::Builder::new()
            .name("fake-electrum".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else {
                        break;
                    };
                    serve_conn(stream, &state, &log);
                }
            })
            .unwrap();
        Self {
            server: format!("127.0.0.1:{port}"),
            calls,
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
}

fn serve_conn(stream: TcpStream, state: &FakeState, log: &Mutex<Vec<String>>) {
    let reader = stream.try_clone().unwrap();
    let mut writer = stream;
    let mut lines = std::io::BufReader::new(reader).lines();
    while let Some(Ok(line)) = lines.next() {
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
        log.lock().unwrap().push(format!("{method} {first}"));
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
            if h == state.server_tip {
                Value::String(state.server_tip_header_hex.clone())
            } else {
                Value::Null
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
        while i < s.queued.len() {
            let payees = s.queued[i]
                .0
                .outputs
                .iter()
                .filter_map(|o| p2pkh_hash160(&o.script))
                .collect::<Vec<_>>();
            if payees.iter().any(|p| watch.hash160s.contains(p)) {
                let (tx, height) = s.queued.remove(i);
                events.push(SpvEvent::ScanTx {
                    tx,
                    height,
                    block_hash: self.blocks[height as usize].hash(),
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
/// fast path. Returns `(scan_calls, bus events, wallet dir, db path)`.
fn run_runtime(
    tag: &str,
    sc: &Scenario,
    side: Arc<FakeSide>,
    wallet: ScriptedWallet,
    settings: &[(&str, &str)],
    electrum: Option<ElectrumConfig>,
    addresses: &[Hash160],
) -> (Vec<(usize, u64)>, Vec<Event>, PathBuf, PathBuf) {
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
    rt.startup(&wallet).unwrap();
    let calls = side.scan_calls();
    (calls, drain_events(&mut rx), dir, db)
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
    // Server 1: subscribe errors (the finding's failure mode); it serves
    // nothing and must be skipped, not fatal.
    let mut bad = honest_state(&sc, Tables::default());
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
