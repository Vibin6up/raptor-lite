//! Scripted-server tests for the proof layer (card P4-A1-2, decisions
//! 1–4): a `tokio::net::TcpListener` replays get_merkle /
//! block_header_proof / transaction.get replies while a fake header
//! store plays "the headers we hold". Every refusal case — tampered
//! branch, wrong position, header not held, forged checkpoint root,
//! raw-tx txid mismatch — lands on the right [`UnprovenKind`], and a
//! mixed history proves nothing partial (decision 3). Unit tests touch
//! no network.
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use rl_electrum::{
    CheckpointAnchor, ElectrumClient, ElectrumError, Endpoint, HeldHeaders, HistoryEntry,
    PROOF_REPLY_CREDIT, UnprovenKind, VerifiedEntry, VerifiedHistory, fold_branch, raw_tx_id,
    verify_checkpoint_header, verify_raw_tx_id, verify_tx_merkle,
};
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::merkle::{MerkleProof, merkle_root};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// scripted server (same pattern as tests/electrum_client.rs)
// ---------------------------------------------------------------------------

/// Spawn a one-shot TCP server that accepts one connection and writes
/// every recorded reply back-to-back (newline-terminated); request
/// lines the client sends are forwarded to `rx_requests`.
async fn spawn_scripted(replies: Vec<String>) -> (SocketAddr, mpsc::UnboundedReceiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let (req_tx, rx_requests) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (stream, _) = match listener.accept().await {
            Ok(conn) => conn,
            Err(_) => return,
        };
        let (read_half, mut write_half) = tokio::io::split(stream);
        for reply in replies {
            let mut line = reply;
            line.push('\n');
            if write_half.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
        let _ = write_half.flush().await;
        let mut reader = tokio::io::BufReader::new(read_half);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            if line.trim().is_empty() {
                break;
            }
            let _ = req_tx.send(line.trim().to_string());
        }
    });
    (addr, rx_requests)
}

async fn client_with(replies: Vec<String>) -> (ElectrumClient, mpsc::UnboundedReceiver<String>) {
    let (addr, rx_requests) = spawn_scripted(replies).await;
    let client = ElectrumClient::connect(&Endpoint::tcp("127.0.0.1", addr.port()))
        .await
        .expect("connect")
        .with_read_timeout(Duration::from_secs(5));
    (client, rx_requests)
}

async fn take_request(rx: &mut mpsc::UnboundedReceiver<String>) -> Value {
    let line = rx.recv().await.expect("request line");
    serde_json::from_str(&line).expect("request is valid JSON")
}

// ---------------------------------------------------------------------------
// fixtures
// ---------------------------------------------------------------------------

/// Deterministic fake hash `n` (the bytes of `n`, double-hashed).
fn h(n: u8) -> Hash256 {
    Hash256::of(&[n; 32])
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A header whose merkle root is `root` (the other fields are fake).
fn header_with(root: Hash256) -> BlockHeader {
    BlockHeader {
        version: 0x4000_0001,
        prev_block: h(0xFF),
        merkle_root: root,
        time: 1_700_000_000,
        bits: 0x1D_00_00_00,
        nonce: 7,
    }
}

/// The sibling path for `pos` in the full tree over `leaves` (Core's
/// pairing rule, last leaf duplicated at odd levels).
fn branch_for(leaves: &[Hash256], pos: usize) -> Vec<Hash256> {
    let mut level = leaves.to_vec();
    let mut pos = pos;
    let mut out = Vec::new();
    while level.len() > 1 {
        if !level.len().is_multiple_of(2) {
            level.push(level.last().copied().unwrap());
        }
        out.push(if pos.is_multiple_of(2) {
            level[pos + 1]
        } else {
            level[pos - 1]
        });
        pos /= 2;
        level = level
            .chunks_exact(2)
            .map(|p| merkle_root(&[p[0], p[1]]))
            .collect();
    }
    out
}

/// "The headers we hold": a base/tip range plus the stored headers.
#[derive(Clone)]
struct Store {
    base: u64,
    tip: u64,
    map: BTreeMap<u64, BlockHeader>,
}

impl Store {
    fn hold(mut self, height: u64, header: BlockHeader) -> Self {
        self.map.insert(height, header);
        self
    }
}

impl HeldHeaders for Store {
    fn base(&self) -> u64 {
        self.base
    }
    fn tip(&self) -> u64 {
        self.tip
    }
    fn header_at(&self, height: u64) -> Option<BlockHeader> {
        self.map.get(&height).cloned()
    }
}

/// The tx under test: raw bytes whose sha256d IS the txid, placed in a
/// 4-leaf fake block tree (like a real block with a coinbase ahead of
/// it). `raw_seed` makes each tree's tx unique; `pos` picks where the
/// txid sits in the leaves.
struct TxTree {
    raw: Vec<u8>,
    txid: Hash256,
    root: Hash256,
    pos: u64,
    branch: Vec<Hash256>,
}

fn tree(raw_seed: u8, pos: usize) -> TxTree {
    let raw: Vec<u8> = (raw_seed..raw_seed + 37u8).collect();
    let txid = raw_tx_id(&raw);
    let mut leaves: Vec<Hash256> = (0..4u8).map(|n| h(n + 1)).collect();
    leaves[pos] = txid;
    let branch = branch_for(&leaves, pos);
    TxTree {
        raw,
        txid,
        root: merkle_root(&leaves),
        pos: pos as u64,
        branch,
    }
}

/// The canonical tree: the tx at position 2 (the tests' fixture).
fn tx_tree() -> TxTree {
    tree(0, 2)
}

fn merkle_reply(id: u64, block_height: u64, pos: u64, merkle: &[Hash256]) -> String {
    json!({
        "id": id,
        "result": {
            "block_height": block_height,
            "pos": pos,
            "merkle": merkle.iter().map(|m| m.to_display_hex()).collect::<Vec<_>>(),
        },
    })
    .to_string()
}

fn raw_reply(id: u64, raw: &[u8]) -> String {
    json!({ "id": id, "result": hex(raw) }).to_string()
}

fn header_proof_reply(id: u64, header: &BlockHeader, branch: &[Hash256], root: &Hash256) -> String {
    // Serialize the header to its 160-hex wire form (the live wire shape
    // verified by P4-A1-1: object {header, branch, root} for cp > 0).
    let mut enc = Encoder::new();
    header.encode(&mut enc).expect("encode");
    let bytes = enc.finish();
    assert_eq!(bytes.len(), 80);
    json!({
        "id": id,
        "result": {
            "header": hex(&bytes),
            "branch": branch.iter().map(|b| b.to_display_hex()).collect::<Vec<_>>(),
            "root": root.to_display_hex(),
        },
    })
    .to_string()
}

fn expect_unproven(err: &ElectrumError, kind: UnprovenKind) {
    match err {
        ElectrumError::Unproven(u) => assert_eq!(u.kind, kind, "unexpected detail: {}", u.detail),
        other => panic!("expected Unproven({kind:?}), got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// decision 1 — the held-header happy path and its refusals
// ---------------------------------------------------------------------------

/// The held-header happy path: the branch folds to the held header's
/// merkle root and the raw tx re-hashes to the txid.
#[tokio::test]
async fn held_header_proof_ok() {
    let t = tx_tree();
    let header = header_with(t.root);
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(5, header);
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };
    let entry = HistoryEntry {
        tx_hash: t.txid,
        height: 5,
    };
    let replies = vec![merkle_reply(1, 5, t.pos, &t.branch), raw_reply(2, &t.raw)];
    let (mut client, mut rx) = client_with(replies).await;

    let v = VerifiedEntry::prove(&mut client, &store, &anchor, &entry)
        .await
        .expect("proves against the held header");
    assert_eq!(v.txid, t.txid);
    assert_eq!(v.height, 5);
    assert_eq!(v.block_hash, header.hash());
    assert_eq!(v.raw_tx, t.raw);
    // P4F-7 (finding 009): the PROVEN position is carried — the
    // fast restore sorts same-block events by it (parents before
    // their spends), and the header time rides along for below-base
    // heights' `note_header_times`.
    assert_eq!(v.pos, t.pos);
    assert_eq!(v.header_time, header.time);

    let req1 = take_request(&mut rx).await;
    assert_eq!(req1["method"], "blockchain.transaction.get_merkle");
    assert_eq!(req1["params"][0], t.txid.to_display_hex());
    assert_eq!(req1["params"][1], 5);
    let req2 = take_request(&mut rx).await;
    assert_eq!(req2["method"], "blockchain.transaction.get");
    assert_eq!(req2["params"][0], t.txid.to_display_hex());
}

/// A tampered branch (one flipped sibling byte) refuses.
#[tokio::test]
async fn tampered_branch_refused() {
    let t = tx_tree();
    let mut bad = t.branch.clone();
    let last = bad.last_mut().unwrap();
    *last = h(0xA5); // a sibling that is not in the tree
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(5, header_with(t.root));
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };
    let entry = HistoryEntry {
        tx_hash: t.txid,
        height: 5,
    };
    let (mut client, _rx) = client_with(vec![merkle_reply(1, 5, t.pos, &bad)]).await;

    let err = VerifiedEntry::prove(&mut client, &store, &anchor, &entry)
        .await
        .expect_err("tampered branch must be refused");
    expect_unproven(&err, UnprovenKind::TxBranchMismatch);
}

/// A branch valid for another position refuses (the claimed `pos` does
/// not sit where the server says).
#[tokio::test]
async fn wrong_position_refused() {
    let t = tx_tree();
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(5, header_with(t.root));
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };
    let entry = HistoryEntry {
        tx_hash: t.txid,
        height: 5,
    };
    // t.branch proves position 2; the server claims position 3.
    let (mut client, _rx) = client_with(vec![merkle_reply(1, 5, 3, &t.branch)]).await;

    let err = VerifiedEntry::prove(&mut client, &store, &anchor, &entry)
        .await
        .expect_err("wrong position must be refused");
    expect_unproven(&err, UnprovenKind::TxBranchMismatch);
}

/// A `get_merkle` reply claiming a different block height refuses.
#[tokio::test]
async fn merkle_reports_wrong_block_height() {
    let t = tx_tree();
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(5, header_with(t.root));
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };
    let entry = HistoryEntry {
        tx_hash: t.txid,
        height: 5,
    };
    let (mut client, _rx) = client_with(vec![merkle_reply(1, 6, t.pos, &t.branch)]).await;

    let err = VerifiedEntry::prove(&mut client, &store, &anchor, &entry)
        .await
        .expect_err("wrong block_height must be refused");
    expect_unproven(&err, UnprovenKind::TxBranchMismatch);
}

/// A height inside the store range but missing from the store (and a
/// height above the tip — same Option path) refuse: header not held.
#[tokio::test]
async fn header_not_held_refused() {
    let t = tx_tree();
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }; // gap at 5
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };
    let entry = HistoryEntry {
        tx_hash: t.txid,
        height: 5,
    };
    let (mut client, _rx) = client_with(vec![merkle_reply(1, 5, t.pos, &t.branch)]).await;
    let err = VerifiedEntry::prove(&mut client, &store, &anchor, &entry)
        .await
        .expect_err("gap height must be refused");
    expect_unproven(&err, UnprovenKind::HeaderNotHeld);

    let t = tx_tree();
    let entry = HistoryEntry {
        tx_hash: t.txid,
        height: 20,
    }; // above the tip
    let (mut client, _rx) = client_with(vec![merkle_reply(1, 20, t.pos, &t.branch)]).await;
    let err = VerifiedEntry::prove(&mut client, &store, &anchor, &entry)
        .await
        .expect_err("above-tip height must be refused");
    expect_unproven(&err, UnprovenKind::HeaderNotHeld);
}

/// A mempool entry has no block to prove against.
#[tokio::test]
async fn mempool_entry_refused() {
    let t = tx_tree();
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    };
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };
    // P6-X93: 0 (confirmed inputs) is a mempool mark too, not block 0.
    for height in [-1, 0] {
        let entry = HistoryEntry {
            tx_hash: t.txid,
            height,
        };
        let (mut client, _rx) = client_with(Vec::new()).await;

        let err = VerifiedEntry::prove(&mut client, &store, &anchor, &entry)
            .await
            .expect_err("mempool entry must be refused");
        expect_unproven(&err, UnprovenKind::HeaderNotHeld);
    }
}

/// The fetched raw tx that hashes to a different txid refuses.
#[tokio::test]
async fn raw_txid_mismatch_refused() {
    let t = tx_tree();
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(5, header_with(t.root));
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };
    let entry = HistoryEntry {
        tx_hash: t.txid,
        height: 5,
    };
    let mut wrong_raw = t.raw.clone();
    wrong_raw[0] ^= 0xFF; // hashes to a different txid
    let replies = vec![
        merkle_reply(1, 5, t.pos, &t.branch),
        raw_reply(2, &wrong_raw),
    ];
    let (mut client, _rx) = client_with(replies).await;

    let err = VerifiedEntry::prove(&mut client, &store, &anchor, &entry)
        .await
        .expect_err("raw txid mismatch must be refused");
    expect_unproven(&err, UnprovenKind::RawTxIdMismatch);
}

// ---------------------------------------------------------------------------
// decision 2 — below the store base, the header itself is checkpoint-proven
// ---------------------------------------------------------------------------

/// Fixtures for the below-base path: a tx tree (txid at pos 1 of a
/// 3-leaf block) whose header sits at checkpoint position 1 (odd —
/// sibling on the left), under the table root.
struct BelowBase {
    tx: TxTree,
    header: BlockHeader,
    cp_branch: Vec<Hash256>,
    anchor: CheckpointAnchor,
    height: u64,
}

fn below_base() -> BelowBase {
    let raw: Vec<u8> = (10..u8::MAX).cycle().take(53).collect();
    let txid = raw_tx_id(&raw);
    let leaves = [h(11), txid, h(13)];
    let pos = 1usize;
    let branch = branch_for(&leaves, pos);
    let tx_root = merkle_root(&leaves);
    let header = header_with(tx_root);
    // Checkpoint prefix tree [sib, header] — the header is at position 1.
    let sib = h(42);
    let root = merkle_root(&[sib, header.hash()]);
    let cp_branch = branch_for(&[sib, header.hash()], 1);
    BelowBase {
        tx: TxTree {
            raw,
            txid,
            root: tx_root,
            pos: pos as u64,
            branch,
        },
        header,
        cp_branch,
        anchor: CheckpointAnchor { height: 2, root },
        height: 1,
    }
}

/// The below-base happy path: the header proof is verified against the
/// checkpoint table's root before the tx branch is checked against the
/// header's merkle root.
#[tokio::test]
async fn below_base_checkpoint_proof_ok() {
    let b = below_base();
    let store = Store {
        base: 10,
        tip: 10,
        map: BTreeMap::new(),
    };
    let entry = HistoryEntry {
        tx_hash: b.tx.txid,
        height: b.height as i64,
    };
    let replies = vec![
        merkle_reply(1, b.height, b.tx.pos, &b.tx.branch),
        header_proof_reply(2, &b.header, &b.cp_branch, &b.anchor.root),
        raw_reply(3, &b.tx.raw),
    ];
    let (mut client, mut rx) = client_with(replies).await;

    let v = VerifiedEntry::prove(&mut client, &store, &b.anchor, &entry)
        .await
        .expect("proves against the checkpoint root");
    assert_eq!(v.txid, b.tx.txid);
    assert_eq!(v.height, b.height);
    assert_eq!(v.block_hash, b.header.hash());
    assert_eq!(v.raw_tx, b.tx.raw);

    let req1 = take_request(&mut rx).await;
    assert_eq!(req1["method"], "blockchain.transaction.get_merkle");
    let req2 = take_request(&mut rx).await;
    assert_eq!(req2["method"], "blockchain.block.header");
    assert_eq!(req2["params"][0], b.height);
    assert_eq!(req2["params"][1], b.anchor.height);
    let req3 = take_request(&mut rx).await;
    assert_eq!(req3["method"], "blockchain.transaction.get");
}

/// A forged checkpoint root: the branch folds to the forged root, so a
/// verifier that only checks `fold == reported` would pass it — the
/// comparison against the table's root must not.
#[tokio::test]
async fn forged_checkpoint_root_refused() {
    let b = below_base();
    let store = Store {
        base: 10,
        tip: 10,
        map: BTreeMap::new(),
    };
    let entry = HistoryEntry {
        tx_hash: b.tx.txid,
        height: b.height as i64,
    };
    // The forged tree [forged_sib, header]: the branch folds to the
    // forged root exactly.
    let forged_sib = h(44);
    let forged_root = merkle_root(&[forged_sib, b.header.hash()]);
    let forged_branch = branch_for(&[forged_sib, b.header.hash()], 1);
    let replies = vec![
        merkle_reply(1, b.height, b.tx.pos, &b.tx.branch),
        header_proof_reply(2, &b.header, &forged_branch, &forged_root),
    ];
    let (mut client, _rx) = client_with(replies).await;

    let err = VerifiedEntry::prove(&mut client, &store, &b.anchor, &entry)
        .await
        .expect_err("forged checkpoint root must be refused");
    expect_unproven(&err, UnprovenKind::CheckpointRootMismatch);
}

/// The reported root matches the table but the branch does not fold to
/// it (a tampered header branch).
#[tokio::test]
async fn tampered_header_branch_refused() {
    let b = below_base();
    let store = Store {
        base: 10,
        tip: 10,
        map: BTreeMap::new(),
    };
    let entry = HistoryEntry {
        tx_hash: b.tx.txid,
        height: b.height as i64,
    };
    let bad_branch = vec![h(0xB5)]; // folds nowhere near the table root
    let replies = vec![
        merkle_reply(1, b.height, b.tx.pos, &b.tx.branch),
        header_proof_reply(2, &b.header, &bad_branch, &b.anchor.root),
    ];
    let (mut client, _rx) = client_with(replies).await;

    let err = VerifiedEntry::prove(&mut client, &store, &b.anchor, &entry)
        .await
        .expect_err("tampered header branch must be refused");
    expect_unproven(&err, UnprovenKind::CheckpointRootMismatch);
}

// ---------------------------------------------------------------------------
// decision 3 — VerifiedHistory: nothing partial is returned as proven
// ---------------------------------------------------------------------------

/// A good entry followed by a bad one fails the whole history — no
/// partial result is returned.
#[tokio::test]
async fn partial_history_fails_whole() {
    let t = tx_tree();
    let header = header_with(t.root);
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(5, header);
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };
    let good = HistoryEntry {
        tx_hash: t.txid,
        height: 5,
    };
    let bad = HistoryEntry {
        tx_hash: t.txid,
        height: 6,
    }; // no header held at 6
    let replies = vec![
        merkle_reply(1, 5, t.pos, &t.branch),
        raw_reply(2, &t.raw),
        merkle_reply(3, 6, t.pos, &t.branch),
        // The pipelined burst (P4-G-F11) fires the bad entry's raw
        // request up front, alongside its merkle — the scripted server
        // answers it as a real one would; the failure still comes from
        // verification (no header held at 6), not from this reply.
        raw_reply(4, &t.raw),
    ];
    let (mut client, _rx) = client_with(replies).await;

    let err = VerifiedHistory::prove_all(&mut client, &store, &anchor, &[good, bad])
        .await
        .expect_err("one bad entry must fail the whole history");
    expect_unproven(&err, UnprovenKind::HeaderNotHeld);
}

/// Mempool entries are excluded (the P2P scan owns them); the mined
/// entries prove as usual.
#[tokio::test]
async fn mempool_entries_skipped() {
    let t = tx_tree();
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(5, header_with(t.root));
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };
    let mined = HistoryEntry {
        tx_hash: t.txid,
        height: 5,
    };
    let mempool = HistoryEntry {
        tx_hash: t.txid,
        height: -1,
    };
    // P6-X93: a pending payment whose inputs are all confirmed is listed at
    // height 0; it used to be asked for a proof in block 0, which failed the
    // whole restore.
    let pending = HistoryEntry {
        tx_hash: h(2),
        height: 0,
    };
    let replies = vec![merkle_reply(1, 5, t.pos, &t.branch), raw_reply(2, &t.raw)];
    let (mut client, _rx) = client_with(replies).await;

    let v = VerifiedHistory::prove_all(&mut client, &store, &anchor, &[mempool, pending, mined])
        .await
        .expect("mempool entries are skipped, the mined entry proves");
    assert_eq!(v.len(), 1);
    assert_eq!(v.entries()[0].txid, t.txid);
    assert_eq!(v.entries()[0].height, 5);
}

/// An all-mempool history proves to empty — and an empty one too.
#[tokio::test]
async fn empty_histories_prove_to_empty() {
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    };
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };
    let mempool = HistoryEntry {
        tx_hash: h(1),
        height: -1,
    };
    let (mut client, _rx) = client_with(Vec::new()).await;

    let v = VerifiedHistory::prove_all(&mut client, &store, &anchor, &[mempool])
        .await
        .expect("all-mempool proves to empty");
    assert!(v.is_empty());

    let (mut client, _rx) = client_with(Vec::new()).await;
    let v = VerifiedHistory::prove_all(&mut client, &store, &anchor, &[])
        .await
        .expect("empty history proves to empty");
    assert!(v.is_empty());
    assert_eq!(v.into_entries().len(), 0);
}

// ---------------------------------------------------------------------------
// P4-G-F11 — pipelined prove_all: one burst per history, replies in any
// order, entries still proven (and returned) in history order
// ---------------------------------------------------------------------------

/// A below-base entry (checkpoint-proven header) and a held-header entry
/// in one history: five burst replies arrive out of order (the second
/// entry's merkle first, the last reply the first entry's raw tx) and
/// every entry still proves; the verified entries keep history order.
#[tokio::test]
async fn prove_all_out_of_order_replies_prove_in_history_order() {
    let t = tx_tree();
    let b = below_base();
    let held_header = header_with(t.root);
    // Store holds height 5 (t's header); height 1 (b's header) is below
    // the base and must come from the checkpoint proof.
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(5, held_header);
    let below = HistoryEntry {
        tx_hash: b.tx.txid,
        height: b.height as i64,
    };
    let above = HistoryEntry {
        tx_hash: t.txid,
        height: 5,
    };
    // Requests fire as: below {merkle 1, block.header 2, raw 3},
    // above {merkle 4, raw 5}. Replies arrive: 4, 2, 5, 1, 3.
    let replies = vec![
        merkle_reply(4, 5, t.pos, &t.branch),
        header_proof_reply(2, &b.header, &b.cp_branch, &b.anchor.root),
        raw_reply(5, &t.raw),
        merkle_reply(1, b.height, b.tx.pos, &b.tx.branch),
        raw_reply(3, &b.tx.raw),
    ];
    let (mut client, mut rx) = client_with(replies).await;

    let v = VerifiedHistory::prove_all(&mut client, &store, &b.anchor, &[below, above])
        .await
        .expect("out-of-order burst replies prove");

    assert_eq!(v.len(), 2);
    assert_eq!(v.entries()[0].height, 1);
    assert_eq!(v.entries()[0].block_hash, b.header.hash());
    assert_eq!(v.entries()[0].raw_tx, b.tx.raw);
    assert_eq!(v.entries()[1].height, 5);
    assert_eq!(v.entries()[1].block_hash, held_header.hash());
    assert_eq!(v.entries()[1].raw_tx, t.raw);

    // The burst asked exactly the five network checks, in that order.
    let mut methods = Vec::new();
    for _ in 0..5 {
        let r = take_request(&mut rx).await;
        methods.push(r["method"].as_str().unwrap().to_string());
    }
    assert_eq!(
        methods,
        vec![
            "blockchain.transaction.get_merkle",
            "blockchain.block.header",
            "blockchain.transaction.get",
            "blockchain.transaction.get_merkle",
            "blockchain.transaction.get",
        ]
    );
}

/// A bad burst reply (an RPC error object on one id) fails the whole
/// history — no partial result, even though the other replies are valid.
#[tokio::test]
async fn prove_all_one_bad_burst_reply_fails_the_history() {
    let t = tx_tree();
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(5, header_with(t.root));
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };
    let entry = HistoryEntry {
        tx_hash: t.txid,
        height: 5,
    };
    // {merkle 1 ok, raw 2: JSON-RPC error object}
    let replies: Vec<String> = [
        merkle_reply(1, 5, t.pos, &t.branch),
        r#"{"id":2,"error":{"code":-8,"message":"Unknown tx hash"}}"#.to_string(),
    ]
    .into_iter()
    .collect();
    let (mut client, _rx) = client_with(replies).await;

    let err = VerifiedHistory::prove_all(&mut client, &store, &anchor, &[entry])
        .await
        .expect_err("one bad burst reply must fail the whole history");
    match &err {
        ElectrumError::Rpc { code, message } => {
            assert_eq!(*code, -8);
            assert_eq!(message, "Unknown tx hash");
        }
        other => panic!("expected the Rpc error object, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// P4F-7 (finding 014): several histories, one pipelined burst
// ---------------------------------------------------------------------------

/// `prove_many` sends ALL mined entries of ALL histories in one
/// pipelined burst (the requests interleave history by history, entry
/// by entry — the same three checks per entry as `prove_all`) and
/// keeps history order in the result. Each `VerifiedEntry` carries its
/// PROVEN position and the containing header's time (finding 009: the
/// fast restore sorts same-block events by `(height, pos)`).
#[tokio::test]
async fn prove_many_one_burst_keeps_pos_and_header_time() {
    // Two histories, one mined entry each, at DIFFERENT positions in
    // their blocks and on headers with different times.
    let t1 = tree(1, 2); // pos 2
    let t2 = tree(2, 1); // pos 1
    let mut h1 = header_with(t1.root);
    h1.time = 1_700_000_111;
    let h2 = header_with(t2.root); // time 1_700_000_000
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(5, h1)
    .hold(6, h2);
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };
    let hist1 = vec![HistoryEntry {
        tx_hash: t1.txid,
        height: 5,
    }];
    let hist2 = vec![HistoryEntry {
        tx_hash: t2.txid,
        height: 6,
    }];
    // ONE burst over both histories: t1 {merkle 1, raw 2},
    // t2 {merkle 3, raw 4}.
    let replies = vec![
        merkle_reply(1, 5, t1.pos, &t1.branch),
        raw_reply(2, &t1.raw),
        merkle_reply(3, 6, t2.pos, &t2.branch),
        raw_reply(4, &t2.raw),
    ];
    let (mut client, mut rx) = client_with(replies).await;

    let vhs = VerifiedHistory::prove_many(&mut client, &store, &anchor, &[&hist1, &hist2])
        .await
        .expect("one burst proves both histories");

    assert_eq!(vhs.len(), 2);
    assert_eq!(vhs[0].entries().len(), 1);
    assert_eq!(vhs[1].entries().len(), 1);
    // Position i of the result is histories[i]'s proven entries —
    // history order kept.
    assert_eq!(vhs[0].entries()[0].txid, t1.txid);
    assert_eq!(vhs[0].entries()[0].height, 5);
    assert_eq!(vhs[0].entries()[0].pos, t1.pos);
    assert_eq!(vhs[0].entries()[0].header_time, h1.time);
    assert_eq!(vhs[1].entries()[0].txid, t2.txid);
    assert_eq!(vhs[1].entries()[0].height, 6);
    assert_eq!(vhs[1].entries()[0].pos, t2.pos);
    assert_eq!(vhs[1].entries()[0].header_time, h2.time);

    // The burst asked exactly the four network checks, interleaved in
    // history order (no per-scripthash round trips between them).
    let mut methods = Vec::new();
    for _ in 0..4 {
        let r = take_request(&mut rx).await;
        methods.push(r["method"].as_str().unwrap().to_string());
    }
    assert_eq!(
        methods,
        vec![
            "blockchain.transaction.get_merkle",
            "blockchain.transaction.get",
            "blockchain.transaction.get_merkle",
            "blockchain.transaction.get",
        ]
    );
}

/// `prove_many` with a history that has NO mined entries still yields
/// an (empty) proven history at its position, and the empty-histories
/// call sends no requests at all.
#[tokio::test]
async fn prove_many_empty_history_keeps_its_slot() {
    let t = tx_tree();
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(5, header_with(t.root));
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };
    let mined = vec![HistoryEntry {
        tx_hash: t.txid,
        height: 5,
    }];
    let empty: Vec<HistoryEntry> = Vec::new();
    // One entry's worth of burst replies: {merkle 1, raw 2}.
    let replies = vec![merkle_reply(1, 5, t.pos, &t.branch), raw_reply(2, &t.raw)];
    let (mut client, _rx) = client_with(replies).await;

    let vhs = VerifiedHistory::prove_many(&mut client, &store, &anchor, &[&mined, &empty])
        .await
        .expect("the mixed pair proves");

    assert_eq!(vhs.len(), 2);
    assert_eq!(vhs[0].entries().len(), 1);
    assert!(vhs[1].entries().is_empty(), "the empty history stays empty");

    // All-memool/empty input: no network checks at all.
    let (mut client2, mut rx2) = client_with(Vec::new()).await;
    let vhs2 = VerifiedHistory::prove_many(&mut client2, &store, &anchor, &[&empty])
        .await
        .expect("no mined entries: nothing to prove");
    assert!(vhs2[0].entries().is_empty());
    assert!(rx2.try_recv().is_err(), "no request may have been sent");
}

// ---------------------------------------------------------------------------
// P6-X113 B: the read deadline follows the work. A fixed deadline cut every
// history of more than about 3,200 payments (measured 11-29: 3,815 payments
// = 10,872 replies in 70.8 s against a 60 s deadline).
// ---------------------------------------------------------------------------

/// A server that answers the first connection's requests in order, one
/// reply per `interval` on an absolute schedule, with `answer(method)` as
/// the result; after `limit` replies it goes silent and keeps reading.
async fn spawn_paced<A>(interval: Duration, limit: usize, answer: A) -> SocketAddr
where
    A: Fn(&str) -> Value + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut reader = tokio::io::BufReader::new(read_half);
        let mut schedule: Option<tokio::time::Interval> = None;
        let mut line = String::new();
        let mut sent = 0usize;
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if sent >= limit {
                continue;
            }
            // The first request starts the clock (its reply is one
            // interval later).
            let clock = schedule.get_or_insert_with(|| {
                tokio::time::interval_at(tokio::time::Instant::now() + interval, interval)
            });
            clock.tick().await;
            let req: Value = serde_json::from_str(&line).expect("request is valid JSON");
            let reply = json!({
                "id": req["id"],
                "result": answer(req["method"].as_str().unwrap_or_default()),
            });
            if write_half
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
            sent += 1;
        }
    });
    addr
}

/// The proof answers for one tx, as a [`spawn_paced`] server gives them.
fn proof_answers(t: &TxTree, height: u64) -> impl Fn(&str) -> Value + Send + 'static {
    let merkle = json!({
        "block_height": height,
        "pos": t.pos,
        "merkle": t.branch.iter().map(|m| m.to_display_hex()).collect::<Vec<_>>(),
    });
    let raw = Value::String(hex(&t.raw));
    move |method| match method {
        "blockchain.transaction.get_merkle" => merkle.clone(),
        _ => raw.clone(),
    }
}

/// A client with a read deadline `base` from now (the exchange's budget).
async fn client_with_base(addr: SocketAddr, base: Duration) -> ElectrumClient {
    ElectrumClient::connect(&Endpoint::tcp("127.0.0.1", addr.port()))
        .await
        .expect("connect")
        .with_read_timeout(Duration::from_secs(5))
        .with_read_deadline(Instant::now() + base)
}

/// `n` entries of the same proven tx (2 requests each: its block is held).
fn paced_proof(n: usize) -> (TxTree, Store, CheckpointAnchor, Vec<HistoryEntry>) {
    let t = tx_tree();
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(5, header_with(t.root));
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };
    let history = vec![
        HistoryEntry {
            tx_hash: t.txid,
            height: 5,
        };
        n
    ];
    (t, store, anchor, history)
}

/// The exchange's budget in these tests (60 s in the app).
const BASE: Duration = Duration::from_secs(1);

/// 60 replies a second (above the 50 a reply's 20 ms stand for) for longer
/// than the whole budget: the burst ends well.
#[tokio::test]
async fn x113_a_steady_server_outlasts_the_base_budget() {
    let (t, store, anchor, history) = paced_proof(75);
    let addr = spawn_paced(
        Duration::from_micros(16_667),
        usize::MAX,
        proof_answers(&t, 5),
    )
    .await;
    let mut client = client_with_base(addr, BASE).await;
    let started = Instant::now();
    let vhs = VerifiedHistory::prove_many(&mut client, &store, &anchor, &[&history])
        .await
        .expect("150 replies at 60/s are proven");
    assert_eq!(vhs[0].entries().len(), 75);
    assert!(
        started.elapsed() > 2 * BASE,
        "the burst must have outlasted the base: {:?}",
        started.elapsed()
    );
}

/// 5 replies a second: cut within the base plus what the replies earned.
#[tokio::test]
async fn x113_a_trickling_server_is_still_cut() {
    let (t, store, anchor, history) = paced_proof(75);
    let addr = spawn_paced(Duration::from_millis(200), usize::MAX, proof_answers(&t, 5)).await;
    let mut client = client_with_base(addr, BASE).await;
    let started = Instant::now();
    let err = VerifiedHistory::prove_many(&mut client, &store, &anchor, &[&history])
        .await
        .expect_err("30 s of replies do not fit");
    assert!(matches!(err, ElectrumError::Timeout), "{err:?}");
    let took = started.elapsed();
    // Five or six replies came: at most 120 ms on top of the base.
    assert!(took >= Duration::from_millis(950), "{took:?}");
    assert!(took < Duration::from_millis(1_700), "{took:?}");
}

/// A server that sends nothing is cut at the base, as before; one that
/// answers and then stops, at the base plus what it earned.
#[tokio::test]
async fn x113_a_silent_server_is_cut_at_the_base() {
    for replies in [0usize, 10] {
        let (t, store, anchor, history) = paced_proof(75);
        let addr = spawn_paced(Duration::from_millis(1), replies, proof_answers(&t, 5)).await;
        let mut client = client_with_base(addr, BASE).await;
        let started = Instant::now();
        let err = VerifiedHistory::prove_many(&mut client, &store, &anchor, &[&history])
            .await
            .expect_err("nothing (more) comes");
        assert!(matches!(err, ElectrumError::Timeout), "{err:?}");
        let took = started.elapsed();
        let earned = Duration::from_millis(20 * replies as u64);
        assert!(
            took + Duration::from_millis(50) >= BASE + earned,
            "{replies} replies: {took:?}"
        );
        assert!(
            took < BASE + earned + Duration::from_millis(500),
            "{replies} replies: {took:?}"
        );
    }
}

/// Only the proof burst earns time: history lines at the same 60/s are cut
/// at the base.
#[tokio::test]
async fn x113_the_history_burst_earns_no_time() {
    let addr = spawn_paced(Duration::from_micros(16_667), usize::MAX, |_| json!([])).await;
    let mut client = client_with_base(addr, BASE).await;
    let names: Vec<String> = (0..150u8).map(|n| h(n).to_display_hex()).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let started = Instant::now();
    let err = client
        .scripthash_get_histories(&refs)
        .await
        .expect_err("2.5 s of history replies do not fit the base");
    assert!(matches!(err, ElectrumError::Timeout), "{err:?}");
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(950), "{took:?}");
    assert!(took < Duration::from_millis(1_700), "{took:?}");
}

/// The progress report runs from 0 to the mined entries, one step an entry;
/// an error from it ends the burst; and the time the replies earned stays
/// on the connection's deadline.
#[tokio::test]
async fn x113_the_proofs_report_their_progress_and_keep_the_earned_time() {
    let (t, store, anchor, mut history) = paced_proof(20);
    // A mempool row is not a payment to prove.
    history.push(HistoryEntry {
        tx_hash: t.txid,
        height: 0,
    });
    let addr = spawn_paced(Duration::from_millis(1), usize::MAX, proof_answers(&t, 5)).await;
    let mut client = client_with_base(addr, BASE).await;
    let before = client.read_deadline().expect("a deadline is set");
    let mut seen = Vec::new();
    VerifiedHistory::prove_many_with(&mut client, &store, &anchor, &[&history], |done, total| {
        seen.push((done, total));
        Ok(())
    })
    .await
    .expect("20 entries are proven");
    let want: Vec<(usize, usize)> = (0..=20).map(|n| (n, 20)).collect();
    assert_eq!(seen, want);
    assert_eq!(
        client.read_deadline().expect("still set") - before,
        40 * PROOF_REPLY_CREDIT,
        "40 replies earned their time"
    );

    let addr = spawn_paced(Duration::from_millis(1), usize::MAX, proof_answers(&t, 5)).await;
    let mut client = client_with_base(addr, BASE).await;
    let err =
        VerifiedHistory::prove_many_with(&mut client, &store, &anchor, &[&history], |done, _| {
            if done == 3 {
                Err(ElectrumError::Stopped)
            } else {
                Ok(())
            }
        })
        .await
        .expect_err("the caller ended it");
    assert!(matches!(err, ElectrumError::Stopped), "{err:?}");

    // Without a deadline of its own a burst leaves none behind.
    let addr = spawn_paced(Duration::from_millis(1), usize::MAX, proof_answers(&t, 5)).await;
    let mut client = ElectrumClient::connect(&Endpoint::tcp("127.0.0.1", addr.port()))
        .await
        .expect("connect");
    VerifiedHistory::prove_many(&mut client, &store, &anchor, &[&history])
        .await
        .expect("proven");
    assert_eq!(client.read_deadline(), None);
}

// ---------------------------------------------------------------------------
// pure functions (no socket)
// ---------------------------------------------------------------------------

/// `fold_branch` agrees with `rl_primitives::merkle::MerkleProof` and
/// `merkle_root` on every position of a 5-leaf (odd, so the last leaf
/// is duplicated at level 0) tree — the parity convention is pinned
/// against Core's pairing rule, not just self-consistent.
#[test]
fn fold_branch_matches_merkle_primitives() {
    let leaves: Vec<Hash256> = (0..5u8).map(h).collect();
    let root = merkle_root(&leaves);
    for pos in 0..leaves.len() {
        let branch = branch_for(&leaves, pos);
        assert_eq!(
            fold_branch(&leaves[pos], pos as u64, &branch),
            root,
            "position {pos}"
        );
        // Cross-check the same fold through MerkleProof::verify (its
        // `right` flag: sibling on the right when the level bit is 0).
        let nodes = branch
            .iter()
            .enumerate()
            .map(|(i, x)| (*x, ((pos >> i) & 1) == 0))
            .collect();
        assert!(
            MerkleProof::new(leaves[pos], nodes).verify(&root),
            "MerkleProof disagrees at position {pos}"
        );
    }
}

/// The two-leaf case by hand: root = sha256d(A ‖ B); position 0's
/// sibling is B (right), position 1's is A (left).
#[test]
fn fold_two_leaf_by_hand() {
    let (a, b) = (h(1), h(2));
    let root = merkle_root(&[a, b]);
    assert_eq!(fold_branch(&a, 0, &[b]), root);
    assert_eq!(fold_branch(&b, 1, &[a]), root);
    // A tampered sibling folds somewhere else.
    assert_ne!(fold_branch(&a, 0, &[h(9)]), root);
}

/// The pure decision-1 check: happy, tampered branch, wrong position.
#[test]
fn verify_tx_merkle_pure() {
    let t = tx_tree();
    verify_tx_merkle(&t.txid, t.pos, &t.branch, &t.root).expect("happy path verifies");
    let mut bad = t.branch.clone();
    bad[0] = h(0xEE);
    assert_eq!(
        verify_tx_merkle(&t.txid, t.pos, &bad, &t.root)
            .unwrap_err()
            .kind,
        UnprovenKind::TxBranchMismatch
    );
    assert_eq!(
        verify_tx_merkle(&t.txid, t.pos.wrapping_add(1), &t.branch, &t.root)
            .unwrap_err()
            .kind,
        UnprovenKind::TxBranchMismatch
    );
}

/// The pure decision-2 check: happy, forged reported root, tampered
/// branch.
#[test]
fn verify_checkpoint_header_pure() {
    let b = below_base();
    verify_checkpoint_header(
        &b.header.hash(),
        b.height,
        &b.cp_branch,
        &b.anchor.root,
        &b.anchor,
    )
    .expect("happy path verifies");
    // Forged reported root (the branch folds to it — the table check
    // must catch it).
    let forged = CheckpointAnchor {
        height: 2,
        root: h(0xF0),
    };
    let err = verify_checkpoint_header(
        &b.header.hash(),
        b.height,
        &b.cp_branch,
        &forged.root,
        &b.anchor,
    )
    .unwrap_err();
    assert_eq!(err.kind, UnprovenKind::CheckpointRootMismatch);
    // Reported root fine, branch tampered.
    let err = verify_checkpoint_header(
        &b.header.hash(),
        b.height,
        &[h(0xBA)],
        &b.anchor.root,
        &b.anchor,
    )
    .unwrap_err();
    assert_eq!(err.kind, UnprovenKind::CheckpointRootMismatch);
}

/// The raw txid check: `raw_tx_id` is the natural double-SHA256 (rule 7)
/// and a mismatched tx refuses.
#[test]
fn verify_raw_tx_id_pure() {
    let raw: Vec<u8> = (0..11u8).collect();
    assert_eq!(raw_tx_id(&raw), Hash256::of(&raw));
    verify_raw_tx_id(&raw, &raw_tx_id(&raw)).expect("same txid verifies");
    assert_eq!(
        verify_raw_tx_id(&raw, &h(1)).unwrap_err().kind,
        UnprovenKind::RawTxIdMismatch
    );
}
