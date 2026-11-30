//! Verified Electrum facts (PLAN §5.11, card P4-A1-2).
//!
//! An Electrum reply is a *claim*, not a fact. A transaction counts only
//! after its `get_merkle` branch — folded from the txid (decision 1) —
//! equals the `merkle_root` of a header **we hold** at that height; for
//! heights below the header store's base the header is first proven
//! against the embedded checkpoint table's header-merkle root
//! (decision 2), and only then is the tx branch checked against it. A
//! mismatch anywhere is [`Unproven`]: the fact is dropped, and nothing
//! partial is ever returned as proven (decision 3).
//!
//! Byte order (AGENTS.md rule 7, decision 5): Electrum hashes arrive in
//! display order; the decoders already reversed them into internal
//! (wire) bytes, so every fold here operates on stored bytes with
//! [`Hash256::of`] as the natural double-SHA256 — nothing is reversed.

use std::collections::HashMap;

use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash256;
use serde_json::{Value, json};
use thiserror::Error;

use crate::client::{
    ElectrumClient, HeaderProof, HistoryEntry, LineCheck, MAX_HISTORY_PER_ADDRESS,
    MAX_HISTORY_PER_BURST, PROOF_REPLY_CREDIT, burst_too_large, history_too_large, reply_cap,
};
use crate::error::ElectrumError;
use crate::{decode_header_proof, decode_hex_string, decode_merkle_result};

/// The longest merkle branch we accept (finding 041): a block holding
/// 2^32 transactions is ~8 MiB of leaves alone — far beyond any real
/// block — so a `get_merkle` / `block.header` branch longer than this is
/// a lie (or a bug) and is refused before [`fold_branch`] folds it. A
/// branch deeper than `u64`'s width would also overflow the shift inside
/// `fold_branch` (a panic in debug builds), which the cap removes.
pub const MAX_BRANCH_LEN: usize = 32;

/// The failed check that made an Electrum fact unproven (decision 4's
/// rejection cases, one per kind).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnprovenKind {
    /// The `get_merkle` branch does not fold to the header's merkle root.
    /// A tampered branch and a wrong `pos` both land here — one check
    /// covers both (decision 4).
    TxBranchMismatch,
    /// No held header covers the claimed height: a store gap, a height
    /// above the store's tip, or a mempool entry (`height` 0 or -1).
    HeaderNotHeld,
    /// The below-base checkpoint proof failed: the server-reported root
    /// differs from the checkpoint table's root, or the header branch
    /// does not fold to the table's root (a forged `cp_height` root).
    CheckpointRootMismatch,
    /// The fetched raw transaction hashes to a different txid than the
    /// one claimed.
    RawTxIdMismatch,
    /// A merkle branch longer than `MAX_BRANCH_LEN` (finding 041):
    /// refused before the fold, so a deep branch can never overflow the
    /// shift inside `fold_branch` (a debug-build panic) or burn CPU.
    BranchTooLong,
}

/// An Electrum reply that failed verification against what we hold
/// (PLAN §5.11). The fact is dropped — it never becomes a wallet event.
/// Carries no secrets (rule 8): heights and hex digests only.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unproven electrum fact ({kind:?}): {detail}")]
pub struct Unproven {
    /// Which verification failed.
    pub kind: UnprovenKind,
    /// A short diagnostic.
    pub detail: String,
}

/// The headers we hold — the store-backed lookup the scanner uses
/// (decision 1): a height inside `[base, tip]` is answered from the
/// stored dat, anything else is `None`. The wallet wires the
/// `rl-spv` store here; the proof never reaches into it directly
/// (PLAN §4.3 layering).
pub trait HeldHeaders: Send + Sync {
    /// The lowest height we hold (the store's base).
    fn base(&self) -> u64;
    /// The highest height we hold.
    fn tip(&self) -> u64;
    /// The held header at `height`, if any.
    fn header_at(&self, height: u64) -> Option<BlockHeader>;
}

/// The checkpoint anchor for heights below the header store's base
/// (decision 2): the newest checkpoint's height and the embedded
/// table's header-merkle root there (internal bytes). The wallet builds
/// this from `checkpoints_mainnet.json`'s newest row — the value
/// `checkpoint_prefix_root` produces over the full leaf prefix, pinned
/// by the table and the vector LOCK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointAnchor {
    /// The newest checkpoint height.
    pub height: u64,
    /// The table's header-merkle root at `height` (internal bytes).
    pub root: Hash256,
}

/// One proven fact from a `scripthash.get_history` reply: the tx, where
/// it sits, and the block it is included in — each independently
/// verified (decisions 1–3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedEntry {
    /// The transaction's txid (internal bytes).
    pub txid: Hash256,
    /// The block height the tx is included in.
    pub height: u64,
    /// The block's hash: the held header's hash (decision 1) or the
    /// checkpoint-proven header's hash (decision 2).
    pub block_hash: Hash256,
    /// The raw transaction bytes, re-hashed to `txid` before use.
    pub raw_tx: Vec<u8>,
    /// The tx's position inside the block's Merkle tree: the `pos`
    /// reported by `get_merkle`, proven by the branch fold — a lying
    /// server cannot reorder its own histories, so the fast restore
    /// sorts same-block events by it (P4F-7, finding 009; Core orders
    /// a block's transactions by exactly this position, parents
    /// before their spends).
    pub pos: u64,
    /// The containing header's `time` (the held or checkpoint-proven
    /// header). Heights below the header store's base feed
    /// `Ledger::note_header_times` from it (P4F-7, finding 009).
    pub header_time: u32,
}

/// Every mined entry of one `scripthash.get_history` reply, each
/// proven — nothing partial is ever returned as proven (decision 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedHistory {
    entries: Vec<VerifiedEntry>,
}

impl VerifiedHistory {
    /// Prove every mined entry of one `get_history` reply.
    ///
    /// Mempool entries (`height` 0 or -1) are excluded — they have no
    /// block to prove against; the P2P scan owns them. Any mined entry
    /// that fails fails the whole call.
    ///
    /// P4-G-F11: the network checks of every mined entry — each entry's
    /// `get_merkle`, its below-base `block.header` proof, and its raw
    /// `transaction.get` — go out as ONE pipelined burst on the one
    /// connection (up to the 32-reply window, `PIPELINE_WINDOW` in
    /// `client.rs`, in flight; replies matched by JSON-RPC id in any
    /// order). Same queries to the same server as the sequential path;
    /// each entry runs the very same checks as [`VerifiedEntry::prove`],
    /// as soon as its last reply arrives (finding 041, P6-V40a).
    ///
    /// P4F-7 (finding 014): a thin wrapper over [`Self::prove_many`] —
    /// one history is one burst, exactly as before.
    pub async fn prove_all(
        client: &mut ElectrumClient,
        headers: &dyn HeldHeaders,
        anchor: &CheckpointAnchor,
        history: &[HistoryEntry],
    ) -> Result<Self, ElectrumError> {
        let mut vhs = Self::prove_many(client, headers, anchor, &[history]).await?;
        // One input history yields exactly one proven history.
        vhs.pop().ok_or_else(|| {
            ElectrumError::Malformed("internal: prove_many returned no history".into())
        })
    }

    /// Prove every mined entry of SEVERAL `get_history` replies with ONE
    /// pipelined burst (P4F-7, finding 014): the requests run over all
    /// histories' mined entries in order — each entry's `get_merkle`, its
    /// below-base `block.header` proof, and its raw `transaction.get`
    /// (same three requests per entry, same `PIPELINE_WINDOW` as
    /// [`Self::prove_all`]) — and each entry runs the very same checks as
    /// [`VerifiedEntry::prove`]. Any failure fails the whole call; nothing
    /// partial is ever returned as proven (decision 3).
    ///
    /// Finding 041 (P6-V40a): the checks stream. Each entry is verified
    /// the moment its last reply arrives and only the proven entry is
    /// kept, its JSON dropped, so the replies held at once follow the
    /// window (at most `PIPELINE_WINDOW` + 1 entries part-answered), not
    /// the burst. A history over [`MAX_HISTORY_PER_ADDRESS`] entries, or
    /// more than [`MAX_HISTORY_PER_BURST`] across `histories`, is refused
    /// as [`ElectrumError::HistoryTooLarge`] before anything is sent.
    /// Failures surface in reply-arrival order, and the first one ends the
    /// burst (the caller drops the connection).
    ///
    /// Position `i` of the result is `histories[i]`'s proven entries.
    pub async fn prove_many(
        client: &mut ElectrumClient,
        headers: &dyn HeldHeaders,
        anchor: &CheckpointAnchor,
        histories: &[&[HistoryEntry]],
    ) -> Result<Vec<Self>, ElectrumError> {
        Self::prove_many_with(client, headers, anchor, histories, |_, _| Ok(())).await
    }

    /// [`Self::prove_many`] with a progress report (P6-X113): `progress`
    /// is told `(proven entries, mined entries)` before the burst and
    /// after each entry that proved; an error from it ends the burst
    /// ([`ElectrumError::Stopped`]), like one of a reply. A call with no
    /// mined entry reports nothing.
    pub async fn prove_many_with(
        client: &mut ElectrumClient,
        headers: &dyn HeldHeaders,
        anchor: &CheckpointAnchor,
        histories: &[&[HistoryEntry]],
        mut progress: impl FnMut(usize, usize) -> Result<(), ElectrumError>,
    ) -> Result<Vec<Self>, ElectrumError> {
        // Finding 041 (P6-V40a): an over-cap history is refused before
        // anything is sent; the restore falls back to the P2P scan.
        let mut listed = 0usize;
        for h in histories {
            if h.len() > MAX_HISTORY_PER_ADDRESS {
                return Err(history_too_large(h.len()));
            }
            listed = listed.saturating_add(h.len());
        }
        if listed > MAX_HISTORY_PER_BURST {
            return Err(burst_too_large(listed));
        }

        // The mined entries of every history, in order, as
        // `(history, slot in its proven list, entry)`; one empty slot per
        // mined entry, filled as the entry proves.
        let mut mined: Vec<(usize, usize, &HistoryEntry)> = Vec::new();
        let mut proven: Vec<Vec<Option<VerifiedEntry>>> = Vec::with_capacity(histories.len());
        for (hi, h) in histories.iter().enumerate() {
            let mut slots = Vec::new();
            for e in h.iter().filter(|e| e.is_mined()) {
                mined.push((hi, slots.len(), e));
                slots.push(None);
            }
            proven.push(slots);
        }
        if mined.is_empty() {
            return Ok(vec![
                Self {
                    entries: Vec::new()
                };
                histories.len()
            ]);
        }

        // One burst over every mined entry of every history (P4F-7,
        // finding 014): per entry its `get_merkle`, its below-base
        // `block.header` proof and its raw `transaction.get`. `first[k]`
        // is entry k's first request in the burst.
        let base = headers.base();
        let below = |e: &HistoryEntry| (e.height as u64) < base;
        let mut first: Vec<usize> = Vec::with_capacity(mined.len());
        let mut n = 0usize;
        for &(_, _, e) in &mined {
            first.push(n);
            n += if below(e) { 3 } else { 2 };
        }
        // Request `i` → (its entry, which of the entry's requests).
        let entry_of = |i: usize| {
            let k = first.partition_point(|&f| f <= i).saturating_sub(1);
            (k, i - first[k])
        };
        let make = |i: usize| {
            let (k, part) = entry_of(i);
            let e = mined[k].2;
            let h = e.height as u64;
            match (part, below(e)) {
                (0, _) => (
                    "blockchain.transaction.get_merkle",
                    json!([e.tx_hash.to_display_hex(), h]),
                ),
                (1, true) => ("blockchain.block.header", json!([h, anchor.height])),
                _ => (
                    "blockchain.transaction.get",
                    json!([e.tx_hash.to_display_hex()]),
                ),
            }
        };

        // Stream phase: an entry's replies are held only until its last
        // one arrives; then the entry runs the very same checks as
        // [`VerifiedEntry::prove`] and only the proven entry is kept.
        let mut partial: HashMap<usize, [Option<Value>; 3]> = HashMap::new();
        let total = mined.len();
        let mut done = 0usize;
        progress(done, total)?;
        let on_reply = |i: usize, result: Value| -> Result<(), ElectrumError> {
            let (k, part) = entry_of(i);
            let (hi, slot, e) = mined[k];
            let need = if below(e) { 3 } else { 2 };
            let parts = partial.entry(k).or_default();
            parts[part] = Some(result);
            if !parts.iter().take(need).all(Option::is_some) {
                return Ok(());
            }
            let internal =
                || ElectrumError::Malformed("internal: a proof reply went missing".into());
            let [Some(merkle_v), second, third] = partial.remove(&k).ok_or_else(internal)? else {
                return Err(internal());
            };
            let (header_v, raw_v) = if need == 3 {
                (second, third)
            } else {
                (None, second)
            };
            let raw_v = raw_v.ok_or_else(internal)?;
            let entry = Self::prove_replies(
                e,
                &merkle_v,
                header_v.as_ref(),
                &raw_v,
                base,
                headers,
                anchor,
            )?;
            proven[hi][slot] = Some(entry);
            done += 1;
            progress(done, total)
        };
        let cap = reply_cap("blockchain.transaction.get")
            .max(reply_cap("blockchain.transaction.get_merkle"))
            .max(reply_cap("blockchain.block.header"));
        client
            .request_stream(n, cap, LineCheck::Plain, PROOF_REPLY_CREDIT, make, on_reply)
            .await?;

        // The burst succeeded, so every mined entry proved.
        proven
            .into_iter()
            .map(|slots| {
                slots
                    .into_iter()
                    .collect::<Option<Vec<_>>>()
                    .map(|entries| Self { entries })
                    .ok_or_else(|| {
                        ElectrumError::Malformed("internal: a mined entry was not proven".into())
                    })
            })
            .collect()
    }

    /// One mined entry's checks over its replies — the very same checks,
    /// in the same order, as [`VerifiedEntry::prove`], run as soon as the
    /// entry's last reply arrives (finding 041, P6-V40a). `header_v` is
    /// the `block.header` proof reply for a height below `base`; `None`
    /// for a held height.
    fn prove_replies(
        e: &HistoryEntry,
        merkle_v: &Value,
        header_v: Option<&Value>,
        raw_v: &Value,
        base: u64,
        headers: &dyn HeldHeaders,
        anchor: &CheckpointAnchor,
    ) -> Result<VerifiedEntry, ElectrumError> {
        let h = e.height as u64;
        let txid_hex = e.tx_hash.to_display_hex();

        // The claimed branch — and the block it claims to sit in.
        let merkle = decode_merkle_result(merkle_v)
            .map_err(|m| ElectrumError::Malformed(format!("{txid_hex}: {m}")))?;
        if merkle.block_height != h {
            return Err(Unproven {
                kind: UnprovenKind::TxBranchMismatch,
                detail: format!(
                    "get_merkle reported block_height {} for requested height {h}",
                    merkle.block_height
                ),
            }
            .into());
        }

        // The header at `h`: held (decision 1) or checkpoint-proven
        // (decision 2, heights below the store's base).
        let header = if h >= base {
            headers.header_at(h).ok_or_else(|| Unproven {
                kind: UnprovenKind::HeaderNotHeld,
                detail: format!(
                    "no held header at height {h} (store base {base}, tip {})",
                    headers.tip()
                ),
            })?
        } else {
            let header_v = header_v.ok_or_else(|| {
                ElectrumError::Malformed(format!("{txid_hex}: internal: no header proof reply"))
            })?;
            let proof = decode_header_proof(header_v, h)
                .map_err(|m| ElectrumError::Malformed(format!("{txid_hex}: {m}")))?;
            checkpoint_proven_header(&proof, h, anchor)?
        };

        // The branch must fold to the header's merkle root.
        verify_tx_merkle(&e.tx_hash, merkle.pos, &merkle.merkle, &header.merkle_root)?;

        // The raw tx must actually be the claimed tx.
        let raw_tx = decode_hex_string(raw_v)
            .map_err(|m| ElectrumError::Malformed(format!("{txid_hex}: {m}")))?;
        verify_raw_tx_id(&raw_tx, &e.tx_hash)?;

        Ok(VerifiedEntry {
            txid: e.tx_hash,
            height: h,
            block_hash: header.hash(),
            raw_tx,
            pos: merkle.pos,
            header_time: header.time,
        })
    }

    /// The proven entries, in reply order.
    #[must_use]
    pub fn entries(&self) -> &[VerifiedEntry] {
        &self.entries
    }

    /// The number of proven entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no entry proved (an empty history proves to empty).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Consume the history into its entries.
    #[must_use]
    pub fn into_entries(self) -> Vec<VerifiedEntry> {
        self.entries
    }
}

impl VerifiedEntry {
    /// Prove one mined history entry end to end: the `get_merkle`
    /// branch, the header (held at or above the store's base, or
    /// checkpoint-proven below it), and the raw tx's own txid. The
    /// requests go out one at a time, and each check runs before the
    /// next request — a refusal costs only the requests up to it.
    /// (`VerifiedHistory::prove_all` pipelines the same checks over a
    /// whole history's burst, P4-G-F11.)
    pub async fn prove(
        client: &mut ElectrumClient,
        headers: &dyn HeldHeaders,
        anchor: &CheckpointAnchor,
        entry: &HistoryEntry,
    ) -> Result<Self, ElectrumError> {
        if !entry.is_mined() {
            return Err(Unproven {
                kind: UnprovenKind::HeaderNotHeld,
                detail: format!(
                    "mempool entry {} (height -1) has no block to prove against",
                    entry.tx_hash.to_display_hex()
                ),
            }
            .into());
        }
        let h = entry.height as u64;

        // 1. The claimed branch — and the block it claims to sit in.
        let merkle = client.tx_get_merkle(&entry.tx_hash, h).await?;
        if merkle.block_height != h {
            return Err(Unproven {
                kind: UnprovenKind::TxBranchMismatch,
                detail: format!(
                    "get_merkle reported block_height {} for requested height {h}",
                    merkle.block_height
                ),
            }
            .into());
        }

        // 2. The header at `h`: held (decision 1) or checkpoint-proven
        //    (decision 2, heights below the store's base).
        let header = if h >= headers.base() {
            headers.header_at(h).ok_or_else(|| Unproven {
                kind: UnprovenKind::HeaderNotHeld,
                detail: format!(
                    "no held header at height {h} (store base {}, tip {})",
                    headers.base(),
                    headers.tip()
                ),
            })?
        } else {
            let proof = client.block_header_proof(h, anchor.height).await?;
            checkpoint_proven_header(&proof, h, anchor)?
        };

        // 3. The branch must fold to the header's merkle root.
        verify_tx_merkle(
            &entry.tx_hash,
            merkle.pos,
            &merkle.merkle,
            &header.merkle_root,
        )?;

        // 4. The raw tx must actually be the claimed tx.
        let raw_tx = client.tx_get_raw(&entry.tx_hash).await?;
        verify_raw_tx_id(&raw_tx, &entry.tx_hash)?;

        Ok(Self {
            txid: entry.tx_hash,
            height: h,
            block_hash: header.hash(),
            raw_tx,
            pos: merkle.pos,
            header_time: header.time,
        })
    }
}

/// The pure heart of decision 1 (no I/O): fold the `get_merkle` branch
/// from the txid and require the result to equal the held header's
/// merkle root. A tampered branch and a wrong `pos` both fail here.
pub fn verify_tx_merkle(
    txid: &Hash256,
    pos: u64,
    branch: &[Hash256],
    header_root: &Hash256,
) -> Result<(), Unproven> {
    if branch.len() > MAX_BRANCH_LEN {
        return Err(Unproven {
            kind: UnprovenKind::BranchTooLong,
            detail: format!(
                "branch of {} siblings exceeds the {MAX_BRANCH_LEN}-sibling cap (finding 041)",
                branch.len()
            ),
        });
    }
    let got = fold_branch(txid, pos, branch);
    if got == *header_root {
        Ok(())
    } else {
        Err(Unproven {
            kind: UnprovenKind::TxBranchMismatch,
            detail: format!(
                "tx {}@{}: branch folds to {} but the header's merkle_root is {}",
                txid.to_display_hex(),
                pos,
                got.to_display_hex(),
                header_root.to_display_hex()
            ),
        })
    }
}

/// The pure heart of decision 2 (no I/O): the header-proof branch must
/// fold to the checkpoint table's root, and the server-reported root
/// must equal that root byte-for-byte (a forged `cp_height` root).
pub fn verify_checkpoint_header(
    header_hash: &Hash256,
    pos: u64,
    branch: &[Hash256],
    reported_root: &Hash256,
    anchor: &CheckpointAnchor,
) -> Result<(), Unproven> {
    if branch.len() > MAX_BRANCH_LEN {
        return Err(Unproven {
            kind: UnprovenKind::BranchTooLong,
            detail: format!(
                "branch of {} siblings exceeds the {MAX_BRANCH_LEN}-sibling cap (finding 041)",
                branch.len()
            ),
        });
    }
    if *reported_root != anchor.root {
        return Err(Unproven {
            kind: UnprovenKind::CheckpointRootMismatch,
            detail: format!(
                "header proof root {} != checkpoint table root {} @ height {}",
                reported_root.to_display_hex(),
                anchor.root.to_display_hex(),
                anchor.height
            ),
        });
    }
    let got = fold_branch(header_hash, pos, branch);
    if got != anchor.root {
        return Err(Unproven {
            kind: UnprovenKind::CheckpointRootMismatch,
            detail: format!(
                "header {}@{} branch folds to {} but the checkpoint table root is {}",
                header_hash.to_display_hex(),
                pos,
                got.to_display_hex(),
                anchor.root.to_display_hex()
            ),
        });
    }
    Ok(())
}

/// The txid of a raw transaction: double-SHA256 of the serialization
/// (rule 7 — the natural digest, internal bytes).
#[must_use]
pub fn raw_tx_id(raw: &[u8]) -> Hash256 {
    Hash256::of(raw)
}

/// The fetched raw tx must re-hash to the claimed txid.
pub fn verify_raw_tx_id(raw: &[u8], claimed: &Hash256) -> Result<(), Unproven> {
    let got = raw_tx_id(raw);
    if got == *claimed {
        Ok(())
    } else {
        Err(Unproven {
            kind: UnprovenKind::RawTxIdMismatch,
            detail: format!(
                "sha256d(raw tx) = {} but the claimed txid is {}",
                got.to_display_hex(),
                claimed.to_display_hex()
            ),
        })
    }
}

/// Fold a sibling branch into `leaf` starting at position `pos`: at
/// level `i`, bit `i` of `pos` says which side the sibling sits on —
/// 0: sibling right (pair `cur ‖ sib`), 1: sibling left (pair
/// `sib ‖ cur`) — Core's pairing rule over raw bytes, no reversal
/// anywhere (rule 7). Equivalent to
/// `rl_primitives::merkle::MerkleProof::new(leaf, path).verify(root)`
/// with `right = ((pos >> i) & 1) == 0` per level.
#[must_use]
pub fn fold_branch(leaf: &Hash256, pos: u64, branch: &[Hash256]) -> Hash256 {
    let mut cur = *leaf;
    for (level, sib) in branch.iter().enumerate() {
        // A branch deeper than `u64`'s width (level >= 64) must not
        // overflow the shift (a debug-build panic): treat the missing bit
        // as 0 (sibling on the right). The verifiers refuse branches over
        // `MAX_BRANCH_LEN` before folding, so this only guards a direct
        // call with a pathological length (finding 041).
        let bit = pos.checked_shr(level as u32).unwrap_or(0);
        let buf = if bit & 1 == 1 {
            concat_hash(sib, &cur)
        } else {
            concat_hash(&cur, sib)
        };
        cur = Hash256::of(&buf);
    }
    cur
}

/// `left ‖ right` as 64 stored bytes (the `pair` rule in
/// `rl-primitives::merkle`).
fn concat_hash(left: &Hash256, right: &Hash256) -> [u8; 64] {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(left.as_bytes());
    buf[32..].copy_from_slice(right.as_bytes());
    buf
}

/// Decode a below-base `blockchain.block.header(h, cp_height)` reply
/// into the proven header (decision 2): the header decodes to 80
/// bytes, its branch folds to the checkpoint table's root, and the
/// server-reported root equals that root byte-for-byte.
fn checkpoint_proven_header(
    proof: &HeaderProof,
    h: u64,
    anchor: &CheckpointAnchor,
) -> Result<BlockHeader, ElectrumError> {
    let header_hex = proof.header_hex.as_deref().ok_or_else(|| Unproven {
        kind: UnprovenKind::CheckpointRootMismatch,
        detail: format!("below-base header proof for height {h} carries no header"),
    })?;
    let raw = decode_hex_string(&serde_json::Value::String(header_hex.to_string()))
        .map_err(ElectrumError::Malformed)?;
    if raw.len() != 80 {
        return Err(ElectrumError::Malformed(format!(
            "below-base header for height {h} is {} bytes (want 80)",
            raw.len()
        )));
    }
    let header = BlockHeader::decode(&mut Decoder::new(&raw)).map_err(|e| {
        ElectrumError::Malformed(format!(
            "below-base header for height {h} does not decode: {e}"
        ))
    })?;
    let reported = proof.root.as_deref().ok_or_else(|| Unproven {
        kind: UnprovenKind::CheckpointRootMismatch,
        detail: format!("below-base header proof for height {h} carries no root"),
    })?;
    let reported = Hash256::from_display_hex(reported)
        .map_err(|e| ElectrumError::Malformed(format!("header proof root {reported}: {e}")))?;
    let branch: Vec<Hash256> = proof
        .branch
        .iter()
        .map(|s| {
            Hash256::from_display_hex(s)
                .map_err(|e| ElectrumError::Malformed(format!("header proof branch {s}: {e}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    verify_checkpoint_header(&header.hash(), h, &branch, &reported, anchor)?;
    Ok(header)
}
