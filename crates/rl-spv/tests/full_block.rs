//! P4-B1-F4 live acceptance: prove a future that the filter hides.
//!
//! Raptoreum Core 458a069 `src/merkleblock.cpp:37-49`: `CMerkleBlock` is
//! built from a fixed `allowedTxTypes` set `{NORMAL .. COINBASE}` (types
//! 0–5) — a v3 type-7 future never appears in ANY filtered block, even
//! when the peer's bloom filter matches its output. The mempool still
//! relays it; it is confirmable only through a FULL block. This test
//! proves both halves against one live regtest harness (skips when the
//! env json is absent, like `scan_regtest` / `filteradd_live`):
//!
//! 1. The faucet funds a trigger-less type-7 future (immediately
//!    mature). The raw tx is assembled with `rl_primitives` alone
//!    (`FutureTx` payload + `inputs_hash`) and signed by the node's
//!    wallet (`signrawtransactionwithwallet`); the locally computed
//!    txid must equal the txid the node accepts — codec agreement.
//! 2. One block is mined containing it. A scan peer loads a filter that
//!    matches BOTH the future's output hash160 and the coinbase's: the
//!    filtered block (merkleblock) delivers the coinbase but silently
//!    omits the future — the exact gap `RawTx::hidden_from_filtered_blocks`
//!    names, observed on the wire.
//! 3. `TcpSegmentFetcher::fetch_full_block` fetches the same block as a
//!    full `CBlock`; `verify_full_block` proves its txids' merkle root
//!    against the STORED header's root; the future is found inside it.
//!
//! Bring one up with `cargo xtask regtest up`; under the gate the env
//! json is named by `RL_REGTEST_ENV`.
//!
//! P4F-17 (real-bytes fixtures, finding 035) adds one OFFLINE test
//! against `test-vectors/electrum/mainnet_odd_block.json` (mainnet
//! h1468756, 5 txs — captured read-only from x1.raptoreum.com): the real
//! wire bytes decode with our codec, every captured `get_merkle` reply
//! folds to the recorded root, and the payment matches what the weave
//! test books (`fast_restore.rs`).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

/// P6-V42 (finding 070 item 5): an early return's marker goes straight to
/// stderr, past libtest's output capture, so a plain `cargo test` shows what
/// did not run (`eprintln!` output of a passing test is swallowed). The gates
/// run `--nocapture` and see the same line either way.
macro_rules! early_return {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rl_p2p::peer::transport::{Endpoint, Proxy};
use rl_primitives::address::Address;
use rl_primitives::block::{Block, BlockHeader, verify_full_block};
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::merkle::{MerkleProof, PartialMerkleTree};
use rl_primitives::network::Params;
use rl_primitives::tx::{FutureTx, OutPoint, RawTx, TxIn, TxOut, inputs_hash};
use rl_spv::bloom::BloomFilter;
use rl_spv::scan::headers::MemoryHeaders;
use rl_spv::scan::peer::{ScanMessage, ScanPeer};
use rl_spv::scan::tcp::{HeightIndex, TcpScanPeer, fetch_headers};
use rl_spv::sync::TcpSegmentFetcher;
use serde_json::{Value as Json, json};

/// The chain's magic + genesis for regtest (frozen spec 10 values).
const PARAMS: Params = Params::REGTEST;
/// One whole RTM in satoshis.
const COIN: u64 = 100_000_000;
/// The future's locked amount: 10 RTM.
const FUTURE_SATS: u64 = 10 * COIN;
/// Miner fee on top of the special fee (relay floor margin).
const MINER_FEE_SATS: u64 = 1_000;
/// Spendable (mature, non-future) faucet balance needed to fund the
/// future: 10 RTM + margin.
const FAUCET_MIN_SATS: u64 = 20 * COIN;
/// Per-phase drain window: the node answers getdata immediately, so this
/// also bounds how long the merkleblock would take to arrive.
const DRAIN_SECS: u64 = 15;

/// The env json path: `$RL_REGTEST_ENV` (the gate) or the harness default.
fn env_json_path() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("RL_REGTEST_ENV")
        && !p.is_empty()
    {
        return std::path::PathBuf::from(p);
    }
    if let Ok(p) = std::env::var("RAPTOR_LITE_ENV_JSON")
        && !p.is_empty()
    {
        return std::path::PathBuf::from(p);
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tools")
        .join("regtest")
        .join("regtest-env.json")
        .to_path_buf()
}

/// A node entry from the env json (only the fields this test needs).
#[derive(Clone)]
struct Node {
    idx: usize,
    role: String,
    p2p_port: u16,
    rpc_port: u16,
    rpc_user: String,
    rpc_password: String,
}

impl Node {
    fn rpc(&self, method: &str, params: &[Json]) -> Result<Json, String> {
        rpc(
            self.rpc_port,
            &self.rpc_user,
            &self.rpc_password,
            method,
            params,
        )
    }
}

fn load_nodes() -> Option<Vec<Node>> {
    let path = env_json_path();
    let text = std::fs::read_to_string(&path).ok()?;
    let v: Json = serde_json::from_str(&text).ok()?;
    let mut nodes = Vec::new();
    for n in v["nodes"].as_array()? {
        nodes.push(Node {
            idx: n["idx"].as_u64().unwrap_or(0) as usize,
            role: n["role"].as_str().unwrap_or_default().to_string(),
            p2p_port: n["p2p_port"].as_u64()? as u16,
            rpc_port: n["rpc_port"].as_u64()? as u16,
            rpc_user: n["rpc_user"].as_str().unwrap_or_default().to_string(),
            rpc_password: n["rpc_password"].as_str().unwrap_or_default().to_string(),
        });
    }
    nodes.sort_by_key(|n| n.idx);
    Some(nodes)
}

/// One JSON-RPC call to a regtest node via `curl` (no HTTP dependency).
fn rpc(port: u16, user: &str, pass: &str, method: &str, params: &[Json]) -> Result<Json, String> {
    let body = json!({
        "jsonrpc": "1.0",
        "id": 1,
        "method": method,
        "params": params,
    })
    .to_string();
    let out = Command::new("curl")
        .arg("-sS")
        .arg("--max-time")
        .arg("120")
        .arg("--user")
        .arg(format!("{user}:{pass}"))
        .arg("-H")
        .arg("Content-Type: application/json")
        .arg("-d")
        .arg(&body)
        .arg(format!("http://127.0.0.1:{port}/"))
        .output()
        .map_err(|e| format!("spawn curl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "curl failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let v: Json = serde_json::from_slice(&out.stdout).map_err(|e| {
        format!(
            "parse rpc reply: {e}: {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })?;
    if let Some(err) = v.get("error")
        && !err.is_null()
    {
        return Err(format!("{method} rpc error: {err}"));
    }
    Ok(v["result"].clone())
}

/// A `cargo run -q -p xtask -- regtest <args...>` that must succeed.
fn xtask_ok(args: &[&str]) -> Result<String, String> {
    let mut cmd = vec!["run", "-q", "-p", "xtask", "--", "regtest"];
    cmd.extend_from_slice(args);
    let out = Command::new("cargo")
        .args(&cmd)
        .output()
        .map_err(|e| format!("spawn cargo: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "xtask regtest {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Hex-encode bytes.
fn hex_encode(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for byte in b {
        s.push_str(&format!("{byte:02x}"));
    }
    s
}

/// Hex-decode (even length expected; odd → empty).
fn hex_decode(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .filter_map(|i| u8::from_str_radix(&s[i..i.saturating_add(2)], 16).ok())
        .collect()
}

/// The node's spork-22 futures fee in whole RTM (Core `getFutureFees`:
/// the LOW byte of `SPORK_22_SPECIAL_TX_FEE`). An inactive spork means
/// 0 RTM — the same value `spork show` simply does not carry.
fn futures_fee_rt(node: &Node) -> u16 {
    node.rpc("spork", &["show".into()])
        .ok()
        .and_then(|v| {
            v["SPORK_22_SPECIAL_TX_FEE"]
                .as_i64()
                .map(|v| (v & 0xff) as u16)
        })
        .unwrap_or(0)
}

/// Mine 10-block batches until the faucet's SPENDABLE balance covers the
/// future's funding (coinbases take 100 confirmations to mature, so a
/// freshly topped-up faucet otherwise cannot pay).
fn top_up_faucet(node: &Node) {
    for _ in 0..24 {
        if faucet_spendable_sats(node) >= FAUCET_MIN_SATS {
            return;
        }
        if let Err(e) = xtask_ok(&["mine", "10"]) {
            panic!("xtask mine during faucet top-up: {e}");
        }
    }
    panic!(
        "faucet spendable {} sats < {} after 24 top-up batches of 10 blocks",
        faucet_spendable_sats(node),
        FAUCET_MIN_SATS
    );
}

/// Sum of the faucet's mature, non-future UTXOs (sats, integer math).
fn faucet_spendable_sats(node: &Node) -> u64 {
    let lu = match node.rpc("listunspent", &[json!(1), json!(99999999)]) {
        Ok(lu) => lu,
        Err(e) => panic!("faucet listunspent: {e}"),
    };
    let total_rtm: f64 = lu
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|u| u["future"].as_bool() != Some(true))
                .filter_map(|u| u["amount"].as_f64())
                .sum::<f64>()
        })
        .unwrap_or(0.0);
    (total_rtm * COIN as f64).round() as u64 // sats (8 decimals exact in f64 at these magnitudes)
}

/// Wait until `txid` (display hex) sits in `node`'s mempool.
fn wait_mempool(node: &Node, txid: &str, what: &str) {
    for attempt in 0..60 {
        let m = node
            .rpc("getrawmempool", &[])
            .unwrap_or_else(|e| panic!("getrawmempool: {e}"));
        if m.as_array()
            .is_some_and(|a| a.iter().any(|t| t.as_str() == Some(txid)))
        {
            eprintln!("{what} in mempool after {attempt} poll(s) ✓");
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    panic!("{what} not in node idx {}'s mempool after 30 s", node.idx);
}

/// Poll `node` until its tip is above `before` (the smartnode is catching
/// up P2P from the mining controller); returns the new tip height.
fn wait_tip(node: &Node, before: u64) -> u64 {
    for _ in 0..60 {
        let count: u64 = node
            .rpc("getblockcount", &[])
            .ok()
            .and_then(|v| v.as_u64())
            .unwrap_or(before);
        if count > before {
            return count;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    panic!("tip did not advance past {before} within 30 s");
}

/// The 25-byte P2PKH `scriptPubKey` for the 20-byte key hash.
fn p2pkh_script(h160: &[u8; 20]) -> Vec<u8> {
    let mut s = vec![0x76, 0xa9, 0x14];
    s.extend_from_slice(h160);
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

/// Build + sign + broadcast the trigger-less type-7 future funded from
/// as many mature faucet UTXOs as it needs (regtest coinbases are 4 RTM,
/// the future is 10 RTM); returns (node-accepted txid display hex,
/// destination script bytes).
fn fund_future(node: &Node) -> (String, Vec<u8>) {
    // Gather mature, non-future UTXOs (largest first) until the total
    // covers the future + special fee + miner fee + a 1 RTM change margin.
    let lu = node
        .rpc("listunspent", &[json!(1), json!(99999999)])
        .unwrap_or_else(|e| panic!("listunspent: {e}"));
    let arr = lu.as_array().expect("listunspent returns an array");
    let mut utxos: Vec<(String, u32, u64)> = arr
        .iter()
        .filter(|u| u["future"].as_bool() != Some(true))
        .map(|u| {
            (
                u["txid"].as_str().expect("txid").to_string(),
                u["vout"].as_u64().expect("vout") as u32,
                (u["amount"].as_f64().expect("amount") * COIN as f64).round() as u64,
            )
        })
        .collect();
    utxos.sort_by_key(|u| std::cmp::Reverse(u.2));
    let fee_sats = futures_fee_rt(node) as u64 * COIN;
    let need = FUTURE_SATS + fee_sats + MINER_FEE_SATS + COIN; // 1 RTM change margin
    let mut total = 0u64;
    let mut chosen: Vec<(String, u32, u64)> = Vec::new();
    for utxo in utxos {
        chosen.push(utxo);
        total += chosen.last().unwrap().2;
        if total >= need {
            break;
        }
    }
    assert!(
        total >= need,
        "mature faucet UTXOs total {} sats < the {need}-sat requirement ({lu})",
        total
    );
    let change = total - FUTURE_SATS - fee_sats - MINER_FEE_SATS;
    assert!(
        change > 0,
        "UTXOs too small: {total} sats vs the {FUTURE_SATS}-sat future"
    );

    // Change script: the first chosen UTXO's own scriptPubKey (pay back).
    let change_script = {
        let raw = node
            .rpc(
                "getrawtransaction",
                &[chosen[0].0.clone().into(), json!(true)],
            )
            .unwrap_or_else(|e| panic!("getrawtransaction: {e}"));
        let hex = raw["vout"][chosen[0].1 as usize]["scriptPubKey"]["hex"]
            .as_str()
            .expect("scriptPubKey hex");
        hex_decode(hex)
    };

    // Destination: a fresh faucet address, parsed for its 20-byte hash160.
    let dest = node
        .rpc("getnewaddress", &[])
        .unwrap_or_else(|e| panic!("getnewaddress: {e}"));
    let dest_addr = dest.as_str().expect("address string");
    let Address::P2pkh(h) =
        Address::parse(dest_addr, &PARAMS).unwrap_or_else(|e| panic!("parse {dest_addr}: {e}"))
    else {
        panic!("expected a P2PKH address, got: {dest}");
    };
    let h160 = h.as_bytes();
    let dest_script = p2pkh_script(h160);

    // Assemble the future (version 3, type 7, no triggers) — one vin per
    // chosen UTXO; `inputs_hash` folds every prevout in order.
    let mut vins: Vec<TxIn> = Vec::with_capacity(chosen.len());
    for (txid, vout, _sats) in &chosen {
        vins.push(TxIn {
            prev_out: OutPoint {
                txid: Hash256::from_display_hex(txid)
                    .unwrap_or_else(|e| panic!("parse utxo txid: {e}")),
                vout: *vout,
            },
            script_sig: Vec::new(),
            sequence: 0xFFFF_FFFF,
        });
    }
    let payload = FutureTx {
        version: 1,
        maturity: -1,  // no block-count trigger (immediately mature)
        lock_time: -1, // no seconds trigger
        lock_output_index: 0,
        fee: futures_fee_rt(node),
        updatable_by_destination: false,
        ex_chain_type: 0,
        external_payout_script: Vec::new(),
        external_txid: Hash256::ZERO,
        external_confirmations: 0,
        inputs_hash: inputs_hash(&vins),
    };
    let mut e = Encoder::new();
    payload.encode(&mut e).expect("payload encode");
    let tx = RawTx {
        version: 3,
        tx_type: 7,
        inputs: vins,
        outputs: vec![
            TxOut {
                value: FUTURE_SATS,
                script: dest_script.clone(),
            },
            TxOut {
                value: change,
                script: change_script.clone(),
            },
        ],
        nlocktime: 0,
        extra_payload: e.finish(),
    };

    let mut enc = Encoder::new();
    tx.encode(&mut enc).expect("tx encode");
    let hex = hex_encode(&enc.finish());

    let signed = node
        .rpc("signrawtransactionwithwallet", &[json!(hex)])
        .unwrap_or_else(|e| panic!("signrawtransactionwithwallet: {e}"));
    assert!(
        signed["complete"].as_bool() == Some(true),
        "signrawtransactionwithwallet incomplete: {signed}"
    );
    let signed_hex = signed["hex"].as_str().expect("signed hex");
    // Codec agreement: decode the node's SIGNED bytes (the scriptSig is now
    // filled, so the unsigned txid is not comparable) and re-hash locally —
    // the recomputed txid must equal the one the node reports.
    let signed_tx =
        RawTx::decode(&mut Decoder::new(&hex_decode(signed_hex))).expect("decode signed tx");
    let txid_local = signed_tx.txid().to_display_hex();
    let sent = node
        .rpc("sendrawtransaction", &[json!(signed_hex)])
        .unwrap_or_else(|e| panic!("sendrawtransaction: {e}"));
    let txid_rpc = sent.as_str().expect("txid string").to_string();
    assert_eq!(
        txid_local, txid_rpc,
        "local txid diverges from the node's — codec disagreement"
    );
    (txid_rpc, dest_script)
}

#[test]
fn full_block_proves_a_future_the_filter_hides() {
    let nodes = match load_nodes() {
        Some(n) => n,
        None => {
            early_return!(
                "E2E-SKIP: full_block_proves_a_future_the_filter_hides: no regtest env (run `cargo xtask regtest up`)"
            );
            return;
        }
    };
    let controller = &nodes[0];
    let Some(node) = nodes.iter().find(|n| n.role == "smartnode") else {
        early_return!(
            "E2E-SKIP: full_block_proves_a_future_the_filter_hides: env has no role:smartnode node"
        );
        return;
    };
    let height: u64 = node
        .rpc("getblockcount", &[])
        .ok()
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if height == 0 {
        early_return!("E2E-SKIP: full_block_proves_a_future_the_filter_hides: node unreachable");
        return;
    }
    eprintln!(
        "live: tip {height}, controller {:?}, smartnode idx {}",
        controller.role, node.idx
    );

    // Fund a trigger-less type-7 future from the faucet and mine it.
    top_up_faucet(controller);
    let (future_txid, dest_script) = fund_future(controller);
    wait_mempool(controller, &future_txid, "the future tx");
    let tip_before = wait_tip(node, height - 1); // tolerate earlier test blocks
    // Mine until the block actually holds the future. A freshly
    // broadcast tx needs an InstantSend lock before the miner will
    // touch it (IsTxSafeForMining), so each retry advances mocktime on
    // every node and re-mines.
    let mut tip_min = tip_before;
    let (tip, block_hash, block_json) = (|| {
        for _attempt in 1..=3u32 {
            if let Err(e) = xtask_ok(&["mine", "1"]) {
                panic!("xtask mine: {e}");
            }
            let tip = wait_tip(node, tip_min);
            let bh = node
                .rpc("getblockhash", &[json!(tip)])
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| panic!("getblockhash {tip}"));
            let blk = node
                .rpc("getblock", &[json!(bh.clone()), json!(true)])
                .unwrap_or_else(|e| panic!("getblock {bh}: {e}"));
            let holds = blk["tx"]
                .as_array()
                .map(|txs| txs.iter().any(|t| t.as_str() == Some(future_txid.as_str())))
                .unwrap_or(false);
            if holds {
                return (tip, bh, blk);
            }
            eprintln!(
                "live: mined block {tip} misses the future {future_txid}; +700 s mocktime and re-mine"
            );
            let base: i64 = blk["time"].as_i64().unwrap_or(0);
            for n in &nodes {
                n.rpc("setmocktime", &[json!(base + 700)])
                    .unwrap_or_else(|e| panic!("setmocktime node {}: {e}", n.idx));
            }
            tip_min = tip;
        }
        panic!("the future {future_txid} was not mined into any of 3 blocks")
    })();
    eprintln!("live: mined block {tip} {block_hash} holding future {future_txid}");

    // The block's coinbase (tx[0]) = the control tx a filter CAN see
    // (type ≤ 5). This fork's getblock verbose lists `tx` as txid hex
    // strings (not raw txs; `cbTx` is only the coinbase payload dict),
    // so the coinbase's script comes from getrawtransaction.
    let cb_txid = block_json["tx"][0].as_str().expect("coinbase txid");
    let coinbase_txid = cb_txid.to_string();
    let cb_raw = node
        .rpc("getrawtransaction", &[json!(cb_txid), json!(true)])
        .unwrap_or_else(|e| panic!("getrawtransaction {cb_txid}: {e}"));
    let cb_script_hex = cb_raw["vout"][0]["scriptPubKey"]["hex"]
        .as_str()
        .expect("coinbase scriptPubKey hex");
    // The stored header's merkle root, cross-checked against RPC.
    let stored_root = node
        .rpc("getblockheader", &[json!(block_hash.clone()), json!(true)])
        .unwrap_or_else(|e| panic!("getblockheader {block_hash}: {e}"))["merkleroot"]
        .as_str()
        .expect("merkleroot")
        .to_string();

    // --- Phase A: the filtered block the wallet actually receives -------
    let ep = Endpoint::new("127.0.0.1", node.p2p_port);
    let headers_vec =
        match fetch_headers(PARAMS.magic, ep.clone(), PARAMS.genesis_hash, Proxy::None) {
            Ok(h) => h,
            Err(e) => {
                early_return!(
                    "E2E-SKIP: full_block_proves_a_future_the_filter_hides: fetch_headers: {e}"
                );
                return;
            }
        };
    let mut store = MemoryHeaders::new();
    for h in &headers_vec {
        store.push(*h);
    }
    // P4F-15 (finding 030): the session's shared height index.
    let index = HeightIndex::build(&store, 0).expect("height index over the stored headers");
    let mut peer = match TcpScanPeer::connect(PARAMS.magic, ep.clone(), index) {
        Ok(p) => p,
        Err(e) => {
            early_return!("E2E-SKIP: full_block_proves_a_future_the_filter_hides: connect: {e}");
            return;
        }
    };
    eprintln!("live: scan peer connected ({} headers)", headers_vec.len());

    // A filter matching BOTH the future's output and the coinbase's.
    // Core `CBloomFilter::CheckScript` (bloom.cpp:122) matches any DATA
    // ELEMENT of a scriptPubKey — for a P2PKH script that is the 20-byte
    // key hash INSIDE the script (bytes 4..24 of `76a914<20>88ac`), not
    // the hash of the whole script.
    let mut filter = BloomFilter::new(2, 0.000001, 0xA5A5_0001, 0);
    // P2PKH layout: 3-byte prefix + 20-byte key hash + 2-byte trailer.
    let dest_h160 = &dest_script[3..23];
    filter.insert(dest_h160);
    let cb_script = hex_decode(cb_script_hex);
    assert_eq!(
        &cb_script[..3],
        &[0x76, 0xA9, 0x14],
        "regtest coinbase is not P2PKH: {cb_script_hex}"
    );
    assert_eq!(cb_script.len(), 25, "P2PKH coinbase script is 25 bytes");
    let coinbase_key_hash = &cb_script[3..23];
    filter.insert(coinbase_key_hash);
    peer.load_filter(&filter)
        .unwrap_or_else(|e| panic!("filterload rejected: {e}"));
    peer.request_filtered_blocks(&[tip])
        .unwrap_or_else(|e| panic!("getdata block {tip}: {e}"));

    let deadline = Instant::now() + Duration::from_secs(DRAIN_SECS);
    let mut mb_seen: Option<rl_p2p::MerkleBlock> = None;
    while Instant::now() < deadline {
        while let Some(m) = peer.next_message() {
            if let ScanMessage::MerkleBlock(mb) = m {
                mb_seen = Some(mb);
                break;
            }
        }
        if mb_seen.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let mb = mb_seen.unwrap_or_else(|| panic!("no merkleblock arrived for block {tip}"));

    // The merkleblock is for OUR block: its header hashes to block_hash.
    let header_hash = Hash256::of(&mb.header);
    assert_eq!(
        header_hash.to_display_hex(),
        block_hash,
        "merkleblock header does not hash to {block_hash}"
    );
    // The stored header (decoded from the merkleblock itself).
    let stored_header =
        BlockHeader::decode(&mut Decoder::new(&mb.header)).expect("stored header decode");
    assert_eq!(
        stored_header.merkle_root.to_display_hex(),
        stored_root,
        "stored header root disagrees with the node's RPC"
    );

    // The PMT: coinbase matches and is delivered; the future (type 7,
    // outside Core's allowedTxTypes) is SILENTLY ABSENT despite the
    // filter matching its output.
    let mut pe = Encoder::new();
    mb.mtree.encode(&mut pe).expect("pmt encode");
    let mtree_bytes = pe.finish();
    let prim = PartialMerkleTree::decode(&mut Decoder::new(&mtree_bytes)).expect("pmt decode");
    let matches = prim.extract_matches().expect("pmt extract");
    assert_eq!(
        matches.root.to_display_hex(),
        stored_root,
        "PMT root disagrees with the stored header"
    );
    assert!(
        matches
            .txids
            .iter()
            .any(|t| t.to_display_hex() == coinbase_txid),
        "phase A: the filter-matched COINBASE must be in the PMT (got {:?})",
        matches
            .txids
            .iter()
            .map(|t| t.to_display_hex())
            .collect::<Vec<_>>()
    );
    assert!(
        !matches
            .txids
            .iter()
            .any(|t| t.to_display_hex() == future_txid),
        "phase A: a type-7 future must NEVER appear in a filtered block — PMT listed {future_txid}"
    );
    eprintln!(
        "live: filtered block delivers coinbase {coinbase_txid} but hides future {future_txid} ✓"
    );

    // --- Phase B: the full block proves what the filter hid -------------
    // The fetcher's API is async; like `fetch_headers` (rl-spv/src/scan/tcp.rs),
    // the test drives it with a fresh current-thread runtime (this is a plain
    // `#[test]`, so no runtime is already running here).
    let fetcher = TcpSegmentFetcher::new(PARAMS.magic);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let block = rt
        .block_on(fetcher.fetch_full_block(&ep, header_hash))
        .unwrap_or_else(|e| panic!("fetch_full_block: {e}"));
    assert_eq!(
        block.header, stored_header,
        "fetched header != stored header"
    );

    // The proof: non-empty, root == the STORED header's root, not mutated.
    verify_full_block(&block, stored_header.merkle_root)
        .expect("verify_full_block against the stored header");

    // And the future is inside it, with its locked output intact.
    let found = block
        .transactions
        .iter()
        .find(|t| t.txid().to_display_hex() == future_txid)
        .unwrap_or_else(|| {
            panic!(
                "the full block lacks the future tx {future_txid} ({} txs)",
                block.transactions.len()
            )
        });
    assert_eq!(found.tx_type, 7, "the found tx is not a future");
    assert!(
        found.hidden_from_filtered_blocks(),
        "a type-7 future must be hidden from filtered blocks"
    );
    assert_eq!(found.outputs[0].value, FUTURE_SATS, "locked amount");
    assert_eq!(found.outputs[0].script, dest_script, "locked script");
    eprintln!("live: fetch_full_block + verify_full_block prove the hidden future ✓");
}

// ---------------------------------------------------------------------------
// P4F-17 (real-bytes fixtures, finding 035): mainnet block h1468756
// captured read-only from x1.raptoreum.com — no network in this test.

/// The worktree root (two levels above the crate manifest dir).
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("manifest dir under the repo")
        .to_path_buf()
}

/// Fixture A (test-vectors/electrum/mainnet_odd_block.json): a real
/// mainnet block with an odd tx count (5). Its wire bytes decode with our
/// codec, every captured ElectrumX `get_merkle` reply folds to the
/// recorded root (Core's positional pairing rule), and the payment the
/// fast-restore weave test books is exactly what the fixture records.
#[test]
fn real_mainnet_odd_block_decodes_and_proves() {
    let path = repo_root().join("test-vectors/electrum/mainnet_odd_block.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let v: Json = serde_json::from_str(&text).expect("fixture A parses");

    // Decode the x1 header and every raw tx with the wallet's codec.
    let header = BlockHeader::decode(&mut Decoder::new(&hex_decode(
        v["header"].as_str().expect("header hex"),
    )))
    .expect("the real header decodes");
    let txs: Vec<RawTx> = v["raw_txs"]
        .as_array()
        .expect("raw txs array")
        .iter()
        .map(|r| {
            RawTx::decode(&mut Decoder::new(&hex_decode(
                r.as_str().expect("raw tx hex"),
            )))
            .expect("the real raw tx decodes")
        })
        .collect();
    let block = Block {
        header,
        transactions: txs,
    };

    let root = Hash256::from_display_hex(v["merkle_root"].as_str().expect("root hex"))
        .expect("the fixture root is display hex");
    assert_eq!(
        block.header.hash().to_display_hex(),
        v["block_hash"].as_str().expect("block hash"),
        "sha256d(header) must equal the node's getblockhash"
    );
    assert_eq!(block.header.merkle_root, root);
    // Codec agreement: every real tx re-hashes to the node's txid.
    for (t, id) in block
        .transactions
        .iter()
        .zip(v["txids"].as_array().expect("txids array").iter())
    {
        assert_eq!(
            t.txid().to_display_hex(),
            id.as_str().expect("txid hex"),
            "the decoded tx re-hashes to the node's txid"
        );
    }
    // And the block proves against the recorded root (not mutated).
    verify_full_block(&block, root).expect("the real block proves against the recorded root");

    // Every captured get_merkle reply folds to the root: the server's
    // branch entries are display-order hex; at level i the sibling sits
    // RIGHT iff bit i of pos is 0 (the leaf is then the left half).
    for p in v["proofs"].as_array().expect("proofs array").iter() {
        let leaf = Hash256::from_display_hex(p["txid"].as_str().expect("proof txid"))
            .expect("display hex");
        let pos = p["pos"].as_u64().expect("proof pos");
        let nodes: Vec<(Hash256, bool)> = p["merkle"]
            .as_array()
            .expect("branch array")
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let sib = Hash256::from_display_hex(h.as_str().expect("branch hex"))
                    .expect("display hex");
                (sib, ((pos >> i) & 1) == 0)
            })
            .collect();
        let proof = MerkleProof::new(leaf, nodes);
        assert!(
            proof.verify(&root),
            "get_merkle({}) must fold to the recorded root",
            p["txid"].as_str().expect("proof txid")
        );
    }

    // The payment the weave test books: pos 3, out 0 — value and payee
    // exactly as the fixture records them.
    let pay = &v["payment"];
    let tx = &block.transactions[pay["pos"].as_u64().expect("pay pos") as usize];
    assert_eq!(
        tx.txid().to_display_hex(),
        pay["txid"].as_str().expect("payment txid"),
        "the block's pos-N tx is the recorded payment"
    );
    let out = &tx.outputs[pay["output_n"].as_u64().expect("pay out n") as usize];
    assert_eq!(
        out.value,
        pay["value_sats"].as_u64().expect("value sats"),
        "payment value"
    );
    let h160 = Hash160::from_display_hex(pay["p2pkh_hash160"].as_str().expect("hash160 hex"))
        .expect("the fixture hash160 is display hex");
    assert_eq!(
        out.script,
        p2pkh_script(h160.as_bytes()),
        "the payment pays exactly the recorded hash160"
    );
}
