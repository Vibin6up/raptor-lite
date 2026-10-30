#![forbid(unsafe_code)]
//! Header store + checkpoints, DGW, PoW policy, SML/quorums, ChainLock/IS
//! verification, sporks, bloom scanning (PLAN §4.2).
//!
//! P2-A2 delivers the header-side persistence and chain state:
//!
//! - [`store`] — `headers.dat` (mmap'd 80-byte records, PLAN §4.6),
//!   `chain.sqlite` (schema v1 with forward-only migrations), the embedded
//!   mainnet checkpoint table (spec 15), and the [`store::Store`] facade;
//! - [`chain`] — chainwork math ([`chain::work`]) and [`chain::HeaderChain`]
//!   (linkage validation, most-work fork choice, ChainLock `pin` primitive);
//! - [`pow`] — difficulty engine (P2-A3): [`pow::next_work_required`] (Core
//!   `GetNextWorkRequired` port — DGW v3 + Bitcoin-style carry), `PowParams`
//!   (mainnet-consensus), `HeaderMeta`, `CompactTarget`; and the §5.5 PoW
//!   verification **policy engine** (P2-A4): [`pow::verify`] (bad-diffbits on
//!   every header, synchronous GhostRider gates in the tip window) over the
//!   background audit pool ([`pow::pool`]);
//! - [`params`] — per-network policy constants (PLAN §5.13; P2-A4);
//! - [`gen_checkpoints`] — the pure P2-A5-2 pipeline behind the
//!   `gen_checkpoints` binary (two-source cross-verification, full-chain
//!   linkage/DGW check, table build, Core-list assertion, and the
//!   `checkpoints_mainnet.json` shape);
//! - [`electrumx`] — the minimal ElectrumX JSON-RPC client that second-sources
//!   the header chain for P2-A5-2 (PLAN §5.11; the Phase-4 `rl-electrum`
//!   crate stays untouched).
//!
//! The whole chain directory is a disposable cache (PLAN §4.3): deleting it
//! must always be safe — re-sync rebuilds it from peers + checkpoints. No
//! `blocks` table exists by design (PLAN 467–468).

pub mod chain;
pub mod electrumx;
pub mod params;
pub mod peers;
pub mod pow;
pub mod store;
pub mod sync;

/// Checkpoint-generation pipeline (P2-A5-2, PLAN §5.11).
///
/// Pure functions only — no IO, no sockets: the `gen_checkpoints` binary
/// feeds these with what it fetched from the two independent sources, and
/// `tests/gen_checkpoints.rs` feeds them fixtures.
pub mod gen_checkpoints {
    use std::collections::BTreeSet;

    use rayon::prelude::*;
    use rl_primitives::block::BlockHeader;
    use rl_primitives::encoding::{Decodable, Decoder};
    use rl_primitives::hash::Hash256;
    use serde::{Deserialize, Serialize};
    use thiserror::Error;

    use crate::chain::hashes::wire_to_display;
    use crate::chain::work::block_work;
    use crate::pow::{HeaderMeta, PowParams, next_work_required};
    use crate::store::checkpoints::Checkpoint;
    use crate::store::error::U256;

    /// A checkpoint-generation failure (all variants are data-driven).
    #[derive(Debug, Error, PartialEq, Eq)]
    pub enum GenError {
        /// The raw header blob length is not a multiple of 80.
        #[error("raw header stream length {len} is not a multiple of 80")]
        BadRawLength {
            /// Stream length in bytes.
            len: usize,
        },
        /// The two sources disagree about how many headers the chain has.
        #[error("source length mismatch: p2p has {p2p} headers, electrum has {electrum}")]
        LengthMismatch {
            /// Headers seen from the P2P source.
            p2p: usize,
            /// Headers seen from the ElectrumX source.
            electrum: usize,
        },
        /// The two sources disagree on one header's bytes.
        #[error("height {height}: p2p and electrum disagree ({p2p} != {electrum})")]
        HeaderMismatch {
            /// Height that disagrees.
            height: u64,
            /// The P2P source's 80 bytes (hex, wire order).
            p2p: String,
            /// The ElectrumX source's 80 bytes (hex, wire order).
            electrum: String,
        },
        /// The decoded genesis is not the mainnet genesis.
        #[error("genesis hash mismatch: expected {expected}, got {actual}")]
        GenesisMismatch {
            /// Expected mainnet genesis hash (display order).
            expected: String,
            /// What was decoded (display order).
            actual: String,
        },
        /// A header's `prev_hash` does not link to its parent.
        #[error("height {height}: prev_hash broken (expected {expected}, got {actual})")]
        LinkageBroken {
            /// Height of the offending header.
            height: u64,
            /// Expected parent hash (display order).
            expected: String,
            /// The offending header's `prev_hash` (display order).
            actual: String,
        },
        /// A header's `nBits` is not what the DGW engine derives for its
        /// 60-block parent window.
        #[error("height {height}: nBits 0x{actual:08x} != expected 0x{expected:08x}")]
        BadNBits {
            /// Height of the offending header.
            height: u64,
            /// nBits as mined.
            actual: u32,
            /// nBits the difficulty engine derives.
            expected: u32,
        },
        /// A header failed the GhostRider PoW gate.
        #[error("height {height}: GhostRider PoW failed")]
        PowFailed {
            /// Height of the offending header.
            height: u64,
        },
        /// A Core (§3.15) checkpoint height is absent from the table.
        #[error("Core checkpoint at height {height} missing from table")]
        MissingCoreCheckpoint {
            /// The missing height.
            height: u64,
        },
        /// A Core checkpoint is in the table but its value differs.
        #[error(
            "Core checkpoint at height {height}: {field} mismatch (core {core}, table {table})"
        )]
        CoreCheckpointMismatch {
            /// The checkpoint height.
            height: u64,
            /// Which field differs (`hash`/`nBits`/`time`).
            field: &'static str,
            /// Core's value.
            core: String,
            /// The table's value.
            table: String,
        },
        /// The warm window cannot be cut (chain shorter than the newest
        /// checkpoint).
        #[error("newest checkpoint {cp} needs the chain to reach it, but it only reaches {tip}")]
        WarmWindowTooShort {
            /// Newest checkpoint height.
            cp: u64,
            /// Highest fetched height.
            tip: u64,
        },
        /// A header would not encode back to exactly 80 bytes.
        #[error("header at height {height} does not encode to 80 bytes: {why}")]
        Encode {
            /// Height concerned.
            height: u64,
            /// Encoder reason.
            why: String,
        },
        /// JSON (de)serialization or table-shape validation failed.
        #[error("json: {0}")]
        Json(String),
    }

    // ------------------------------------------------------------------
    // Decoding / cross-source agreement
    // ------------------------------------------------------------------

    /// Decode a raw 80-byte record at `height` into a [`BlockHeader`].
    pub fn decode_header_at(raw: &[u8], height: usize) -> Result<BlockHeader, GenError> {
        let off = height * 80;
        if raw.len() < off + 80 {
            return Err(GenError::BadRawLength { len: raw.len() });
        }
        let mut d = Decoder::new(&raw[off..off + 80]);
        BlockHeader::decode(&mut d).map_err(|e| GenError::Encode {
            height: height as u64,
            why: e.to_string(),
        })
    }

    /// Decode the whole raw blob (index == height).
    pub fn decode_chain(raw: &[u8]) -> Result<Vec<BlockHeader>, GenError> {
        if !raw.len().is_multiple_of(80) {
            return Err(GenError::BadRawLength { len: raw.len() });
        }
        (0..raw.len() / 80)
            .map(|i| decode_header_at(raw, i))
            .collect()
    }

    /// The 80-byte wire serialization of a header.
    pub fn header_serialization(h: &BlockHeader, height: u64) -> Result<[u8; 80], GenError> {
        crate::pow::verify::header_bytes(h).map_err(|e| GenError::Encode {
            height,
            why: e.to_string(),
        })
    }

    /// The two sources must agree byte-for-byte at every height.
    ///
    /// Returns the number of agreed headers on success.
    pub fn cross_verify(a: &[BlockHeader], b: &[BlockHeader]) -> Result<usize, GenError> {
        if a.len() != b.len() {
            return Err(GenError::LengthMismatch {
                p2p: a.len(),
                electrum: b.len(),
            });
        }
        for (i, (x, y)) in a.iter().zip(b.iter()).enumerate() {
            if x == y {
                continue;
            }
            // Fields are fixed-width and canonically encoded, so field
            // equality is byte equality; serialize only the disagreeing pair.
            let xb = header_serialization(x, i as u64)?;
            let yb = header_serialization(y, i as u64)?;
            return Err(GenError::HeaderMismatch {
                height: i as u64,
                p2p: hex(&xb),
                electrum: hex(&yb),
            });
        }
        Ok(a.len())
    }

    /// Genesis identity + `prev_hash` linkage across the whole chain.
    ///
    /// The chain stays in **wire** order: `prev_block` holds raw wire bytes,
    /// and the parent hash — computed over the un-mutated wire serialization —
    /// is flipped to wire order before the compare, so both sides of the
    /// equality are the same byte order. Reversing `prev` before hashing
    /// would corrupt every hash from block 1 onward (its non-zero prev field
    /// is part of the serialized bytes).
    pub fn verify_linkage(chain: &[BlockHeader], genesis_hash: Hash256) -> Result<(), GenError> {
        let Some(first) = chain.first() else {
            return Err(GenError::GenesisMismatch {
                expected: hash_display(&genesis_hash),
                actual: "<empty>".into(),
            });
        };
        if first.hash() != genesis_hash {
            return Err(GenError::GenesisMismatch {
                expected: hash_display(&genesis_hash),
                actual: hash_display(&first.hash()),
            });
        }
        for (i, h) in chain.iter().enumerate().skip(1) {
            // Wire bytes on both sides: the parent hash is stored in display
            // order and flipped back to wire for the compare; no header is
            // ever mutated, so `hash()` always sees the fetched serialization.
            let expected = wire_to_display(&chain[i - 1].hash());
            if h.prev_block != expected {
                return Err(GenError::LinkageBroken {
                    height: i as u64,
                    expected: hash_display(&expected),
                    actual: hash_display(&h.prev_block),
                });
            }
        }
        Ok(())
    }

    /// DGW across the whole chain: every header's `nBits` must equal
    /// [`next_work_required`] over its 60-block parent window (the A3/A4
    /// engine, which ports Core `GetNextWorkRequired`).
    pub fn verify_dgw(chain: &[BlockHeader], pow: &PowParams) -> Result<(), GenError> {
        let metas: Vec<HeaderMeta> = chain
            .iter()
            .enumerate()
            .map(|(i, h)| HeaderMeta {
                height: i as u64,
                time: h.time,
                bits: h.bits,
            })
            .collect();
        for (i, h) in chain.iter().enumerate().skip(1) {
            // Contract: `last` is the up-to-61 most recent headers before
            // `h` (oldest first, tip last) — `min(61, i)` entries.
            let start = i.saturating_sub(61);
            let expected = next_work_required(&metas[start..i], pow);
            if h.bits != expected.0 {
                return Err(GenError::BadNBits {
                    height: i as u64,
                    actual: h.bits,
                    expected: expected.0,
                });
            }
        }
        Ok(())
    }

    /// Cumulative chain work (Core's `GetBlockProof` total — see
    /// [`crate::chain::work`]).
    pub fn cumulative_work(chain: &[BlockHeader]) -> Vec<U256> {
        let mut out = Vec::with_capacity(chain.len());
        let mut total = U256::ZERO;
        for h in chain {
            total += block_work(h.bits);
            out.push(total);
        }
        out
    }

    // ------------------------------------------------------------------
    // Table build
    // ------------------------------------------------------------------

    /// Table rows: 0, every `spacing`-th header up to the chain tip, plus
    /// `extra_heights` (Core's §3.15 checkpoints) — sorted, deduped.
    ///
    /// Each row carries the **ElectrumX `cp_height` Merkle root** over all
    /// header hashes `0..=h` ([`prefix_merkle_root`]) — the convention
    /// ElectrumX's `blockchain.block.header(H, H)` reports (06:45 decision on
    /// the A5-2 cross-check; the old 10k-window root was a misread of PLAN's
    /// Electrum section and A2's constants keep it until P2-A2-F rewrites
    /// them).
    pub fn build_table(
        chain: &[BlockHeader],
        spacing: u64,
        extra_heights: &[u64],
    ) -> Vec<Checkpoint> {
        if chain.is_empty() {
            return Vec::new();
        }
        let tip = (chain.len() - 1) as u64;
        let mut heights: BTreeSet<u64> = BTreeSet::new();
        heights.insert(0);
        let mut h = spacing;
        while h <= tip {
            heights.insert(h);
            h += spacing;
        }
        for &e in extra_heights {
            if e <= tip {
                heights.insert(e);
            }
        }
        let work = cumulative_work(chain);
        // Wire-order leaf digests for every header, computed once (the root
        // of each row is a prefix tree over them).
        let leaves: Vec<[u8; 32]> = chain.iter().map(leaf_wire_digest).collect();
        let heights: Vec<u64> = heights.into_iter().collect();
        // Root per row. Chunked so the full 1.46M-header mainnet chain stays
        // within ~400 MB of live tree memory while still parallelizing
        // across the grid.
        heights
            .par_chunks(8)
            .map(|chunk| {
                chunk
                    .iter()
                    .map(|&h| {
                        let i = h as usize;
                        Checkpoint {
                            height: h,
                            hash: chain[i].hash(),
                            nbits: chain[i].bits,
                            time: chain[i].time,
                            chainwork: work[i],
                            merkle_root: prefix_root(&leaves, i + 1),
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .flatten()
            .collect()
    }

    /// The wire-order (internal) digest bytes of a header hash — the byte
    /// reversal of its display-order stored bytes. These are the Merkle
    /// leaves in the ElectrumX `cp_height` convention (the server folds
    /// digests exactly as it receives them on the wire).
    #[must_use]
    pub fn leaf_wire_digest(h: &BlockHeader) -> [u8; 32] {
        *wire_to_display(&h.hash()).as_bytes()
    }

    /// Double-SHA256 with the raw output bytes (internal/wire order — the
    /// order a digest has before Core prints it reversed).
    #[must_use]
    pub fn sha256d_raw(m: &[u8]) -> [u8; 32] {
        let mut r = *Hash256::of(m).as_bytes();
        r.reverse();
        r
    }

    /// Merkle root over the first `count` leaf digests in the ElectrumX
    /// `cp_height` convention (the 06:45 decision): a standard tree — when a
    /// level holds an odd number of nodes the last one is duplicated, and a
    /// parent is double-SHA256 of its two children concatenated in raw
    /// (internal/wire) byte order. `count == 1` is the identity: a lone leaf
    /// is its own root, so a genesis-only root equals the genesis hash. The
    /// result is returned in display order — the same order as the table's
    /// `hash` column and the `root` ElectrumX reports.
    #[must_use]
    pub fn prefix_root(leaves: &[[u8; 32]], count: usize) -> Hash256 {
        let n = count.min(leaves.len());
        if n == 0 {
            // No headers at all. No table row ever takes this branch (a row
            // covers 0..=h); the zero hash keeps the function total.
            return Hash256::from_stored([0u8; 32]);
        }
        if n == 1 {
            let mut d = leaves[0];
            d.reverse();
            return Hash256::from_stored(d);
        }
        let mut level: Vec<[u8; 32]> = leaves[..n].to_vec();
        while level.len() > 1 {
            let last = level[level.len() - 1];
            let mut next = Vec::with_capacity(level.len().div_ceil(2));
            let mut i = 0usize;
            while i < level.len() {
                let a = level[i];
                let b = if i + 1 < level.len() {
                    level[i + 1]
                } else {
                    last
                };
                let mut buf = [0u8; 64];
                buf[..32].copy_from_slice(&a);
                buf[32..].copy_from_slice(&b);
                next.push(sha256d_raw(&buf));
                i += 2;
            }
            level = next;
        }
        let root = level[0];
        let mut d = root;
        d.reverse();
        Hash256::from_stored(d)
    }

    /// The checkpoint-table Merkle root for height `h`: [`prefix_root`] over
    /// all header hashes `0..=h` (`h + 1` leaves), wire-order digests.
    #[must_use]
    pub fn prefix_merkle_root(chain: &[BlockHeader], h: usize) -> Hash256 {
        let leaves: Vec<[u8; 32]> = chain.iter().take(h + 1).map(leaf_wire_digest).collect();
        prefix_root(&leaves, h + 1)
    }

    /// Assert every Core checkpoint is in `table` with the exact same
    /// height + hash (the [`crate::store::checkpoints::CheckpointTable::load`]
    /// contract) and — for provenance strength — the same nBits/time.
    ///
    /// The Merkle root is deliberately NOT compared here: the table carries
    /// the ElectrumX `cp_height` prefix root (the 06:45 decision), while
    /// Core's embedded constants use the old 10k-window construction (P2-A2-F
    /// rewrites them). The run cross-checks the table's roots against live
    /// ElectrumX instead (`blockchain.block.header(H, H)` at 5145 / 1352257 /
    /// newest).
    pub fn assert_core_list(table: &[Checkpoint], core: &[Checkpoint]) -> Result<(), GenError> {
        for c in core {
            let Some(t) = table.iter().find(|t| t.height == c.height) else {
                return Err(GenError::MissingCoreCheckpoint { height: c.height });
            };
            if t.hash != c.hash {
                return Err(GenError::CoreCheckpointMismatch {
                    height: c.height,
                    field: "hash",
                    core: hash_display(&c.hash),
                    table: hash_display(&t.hash),
                });
            }
            if t.nbits != c.nbits {
                return Err(GenError::CoreCheckpointMismatch {
                    height: c.height,
                    field: "nBits",
                    core: format!("{:08x}", c.nbits),
                    table: format!("{:08x}", t.nbits),
                });
            }
            if t.time != c.time {
                return Err(GenError::CoreCheckpointMismatch {
                    height: c.height,
                    field: "time",
                    core: c.time.to_string(),
                    table: t.time.to_string(),
                });
            }
        }
        Ok(())
    }

    /// The raw headers for heights `[newest_cp - count, newest_cp)` — the
    /// DGW warm window a wallet starts from (PLAN §5.4). Returns what exists
    /// when fewer than `count` precede the checkpoint.
    pub fn pre_headers(raw: &[u8], newest_cp: u64, count: u64) -> Result<Vec<[u8; 80]>, GenError> {
        if !raw.len().is_multiple_of(80) {
            return Err(GenError::BadRawLength { len: raw.len() });
        }
        let len = (raw.len() / 80) as u64;
        if newest_cp >= len {
            return Err(GenError::WarmWindowTooShort {
                cp: newest_cp,
                tip: len.saturating_sub(1),
            });
        }
        let lo = newest_cp.saturating_sub(count) as usize;
        // Exactly the `count` headers *preceding* the checkpoint, clamped at
        // the origin — the half-open `[newest_cp - count, newest_cp)` interval
        // even when the blob runs past the checkpoint.
        let n = (newest_cp - lo as u64).min(count) as usize;
        let mut out = Vec::with_capacity(n);
        for c in raw.chunks_exact(80).skip(lo).take(n) {
            let mut rec = [0u8; 80];
            rec.copy_from_slice(c);
            out.push(rec);
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // The committed file shape (`checkpoints_mainnet.json`)
    // ------------------------------------------------------------------

    /// One table row, in JSON form (hashes display-ordered, like Core RPC).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct Row {
        /// Block height (ascending in the file).
        pub height: u64,
        /// Block hash, display-order hex (64 chars).
        pub hash: String,
        /// Compact target, `0x` + 8 hex digits.
        #[serde(rename = "nBits")]
        pub nbits: String,
        /// Unix time (nTime).
        pub time: u64,
        /// Cumulative chain work, `0x` + hex.
        pub chainwork: String,
        /// Merkle root over ALL header hashes `0..=height` (the ElectrumX
        /// `cp_height` convention: wire-order leaves, standard tree,
        /// double-SHA256) — display order, like the `hash` column.
        pub merkle_root: String,
    }

    /// Where and when the table was generated.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct Provenance {
        /// Mainnet seeds tried for the P2P source (port 10226).
        pub p2p_peers: Vec<String>,
        /// ElectrumX servers used (with `server.version` banners).
        pub electrum_servers: Vec<String>,
        /// Unix seconds the run finished.
        pub fetched_at: i64,
        /// Tip height the fetch targeted (frozen at run start).
        pub tip_height: u64,
        /// Tip hash, display-order hex (from Core RPC).
        pub tip_hash: String,
        /// Core node subversion the RPC cross-check ran against.
        pub core_node: String,
        /// Number of `getblockhash` cross-check calls made.
        pub getblockhash_checks: u64,
        /// Number of ElectrumX `blockchain.block.header(H, H)` root
        /// cross-checks (heights 5145, 1352257, and the newest checkpoint).
        pub electrum_root_checks: u64,
        /// Table spacing in blocks (10,000).
        pub spacing: u64,
    }

    /// The committed `crates/rl-spv/checkpoints_mainnet.json` document.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct MainnetTable {
        /// Always `"mainnet"` (this file is mainnet-only by design).
        pub network: String,
        /// Run provenance.
        pub provenance: Provenance,
        /// Table rows, ascending height (starts at 0).
        pub checkpoints: Vec<Row>,
        /// Raw 80-byte headers (160-char hex) preceding the newest
        /// checkpoint — the DGW warm window (PLAN §5.4).
        pub headers: Vec<String>,
    }

    impl MainnetTable {
        /// Highest checkpoint height in the table.
        pub fn newest_checkpoint(&self) -> Option<u64> {
            self.checkpoints.last().map(|r| r.height)
        }

        /// The wallet-runtime view: the rows as [`Checkpoint`]s in file
        /// order (ascending height) — exactly what
        /// [`crate::store::checkpoints::CheckpointTable::load`] consumes
        /// (it validates the Core-list membership itself).
        pub fn to_checkpoints(&self) -> Result<Vec<Checkpoint>, GenError> {
            self.checkpoints
                .iter()
                .map(|r| {
                    Ok(Checkpoint {
                        height: r.height,
                        hash: hash_from_display(&r.hash)?,
                        nbits: u32::from_str_radix(
                            r.nbits
                                .strip_prefix("0x")
                                .ok_or_else(|| GenError::Json("nBits lacks 0x".into()))?,
                            16,
                        )
                        .map_err(|e| GenError::Json(format!("nBits {:?}: {e}", r.nbits)))?,
                        time: u32::try_from(r.time)
                            .map_err(|_| GenError::Json("row time does not fit in u32".into()))?,
                        chainwork: u256_from_hex(&r.chainwork)?,
                        merkle_root: hash_from_display(&r.merkle_root)?,
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        }

        /// Parse-side sanity: ascending heights, hex widths, prefixes.
        pub fn validate(&self) -> Result<(), GenError> {
            if self.network != "mainnet" {
                return Err(GenError::Json(format!(
                    "network is {:?}, expected \"mainnet\"",
                    self.network
                )));
            }
            let mut prev = None;
            for r in &self.checkpoints {
                if prev.is_some_and(|p| r.height <= p) {
                    return Err(GenError::Json(format!(
                        "checkpoints not strictly ascending at height {}",
                        r.height
                    )));
                }
                prev = Some(r.height);
                if !is_hex(&r.hash, 64) {
                    return Err(GenError::Json(format!(
                        "row {}: hash is not 64 hex chars",
                        r.height
                    )));
                }
                if !is_hex(&r.merkle_root, 64) {
                    return Err(GenError::Json(format!(
                        "row {}: merkleRoot is not 64 hex chars",
                        r.height
                    )));
                }
                if r.chainwork.len() < 3
                    || !r.chainwork.starts_with("0x")
                    || !is_hex(&r.chainwork[2..], r.chainwork.len() - 2)
                {
                    return Err(GenError::Json(format!(
                        "row {}: chainwork {:?} is not 0x-prefixed hex",
                        r.height, r.chainwork
                    )));
                }
                if r.nbits.len() != 10 || !r.nbits.starts_with("0x") || !is_hex(&r.nbits[2..], 8) {
                    return Err(GenError::Json(format!(
                        "row {}: nBits {:?} is not 0x + 8 hex digits",
                        r.height, r.nbits
                    )));
                }
            }
            for (i, h) in self.headers.iter().enumerate() {
                if !is_hex(h, 160) {
                    return Err(GenError::Json(format!(
                        "embedded header {} is not 160 hex chars",
                        i
                    )));
                }
            }
            Ok(())
        }
    }

    /// Serialize `t` as pretty JSON (the committed file form).
    pub fn to_json(t: &MainnetTable) -> Result<String, GenError> {
        serde_json::to_string_pretty(t).map_err(|e| GenError::Json(e.to_string()))
    }

    /// Parse + sanity-check a `checkpoints_mainnet.json` document.
    pub fn from_json(s: &str) -> Result<MainnetTable, GenError> {
        let t: MainnetTable = serde_json::from_str(s).map_err(|e| GenError::Json(e.to_string()))?;
        t.validate()?;
        Ok(t)
    }

    /// Encode checkpoint rows into [`Row`]s (display order).
    pub fn rows_from_checkpoints(cps: &[Checkpoint]) -> Vec<Row> {
        cps.iter()
            .map(|c| Row {
                height: c.height,
                hash: hash_display(&c.hash),
                nbits: format!("0x{:08x}", c.nbits),
                time: c.time as u64,
                chainwork: u256_hex(&c.chainwork),
                merkle_root: hash_display(&c.merkle_root),
            })
            .collect()
    }

    // ------------------------------------------------------------------
    // Hex helpers
    // ------------------------------------------------------------------

    /// Lowercase hex of raw bytes.
    pub fn hex(b: &[u8]) -> String {
        let mut s = String::with_capacity(b.len() * 2);
        for x in b {
            s.push_str(&format!("{x:02x}"));
        }
        s
    }

    /// Display hex (Core RPC / `watch.json` convention) of a stored hash:
    /// the stored bytes ARE the display-order digest, so this is plain
    /// lowercase hex — no reversal (inverse of [`hash_from_display`]).
    pub fn hash_display(h: &Hash256) -> String {
        hex(h.as_bytes())
    }

    /// Parse 64 display-order hex chars into a stored-order hash (plain hex
    /// decode into `from_stored`; inverse of [`hash_display`]).
    pub fn hash_from_display(s: &str) -> Result<Hash256, GenError> {
        if s.len() != 64 || !is_hex(s, 64) {
            return Err(GenError::Json(format!("hash {s:?} is not 64 hex chars")));
        }
        let mut disp = [0u8; 32];
        for i in 0..32 {
            disp[i] = u8::from_str_radix(&s[2 * i..2 * i + 2], 16)
                .map_err(|e| GenError::Json(e.to_string()))?;
        }
        Ok(Hash256::from_stored(disp))
    }

    /// `0x`-prefixed hex of a chain-work value (no leading zeros; zero →
    /// `"0x0"`).
    pub fn u256_hex(v: &U256) -> String {
        let b: [u8; 32] = v.to_be_bytes();
        match b.iter().position(|&x| x != 0) {
            None => String::from("0x0"),
            Some(first) => format!("0x{}", hex(&b[first..])),
        }
    }

    /// Inverse of [`u256_hex`].
    pub fn u256_from_hex(s: &str) -> Result<U256, GenError> {
        let body = s
            .strip_prefix("0x")
            .ok_or_else(|| GenError::Json(format!("{s:?} lacks 0x")))?;
        if body.is_empty() || !is_hex(body, body.len()) {
            return Err(GenError::Json(format!("{s:?} is not 0x-prefixed hex")));
        }
        // Odd-length hex left-pads a zero nibble ("800" == "0800").
        let padded = if body.len() % 2 == 1 {
            format!("0{body}")
        } else {
            body.to_string()
        };
        let n = padded.len() / 2;
        if n > 32 {
            return Err(GenError::Json(format!("{s:?} exceeds 32 bytes")));
        }
        let mut b = [0u8; 32];
        for (i, chunk) in padded.as_bytes().chunks(2).enumerate() {
            // `is_hex` above guarantees lowercase hex digits, so this
            // arithmetic decode cannot fail (no unwrap needed).
            let byte = (hex_nib(chunk[0]) << 4) | hex_nib(chunk[1]);
            b[32 - n + i] = byte;
        }
        Ok(U256::from_be_bytes(b))
    }

    /// One lowercase-hex digit to its value (callers validate via `is_hex`).
    fn hex_nib(b: u8) -> u8 {
        match b {
            b'0'..=b'9' => b - b'0',
            _ => b - b'a' + 10, // 'a'..='f'
        }
    }

    /// Whether `s` is exactly `len` lowercase-hex characters.
    pub fn is_hex(s: &str, len: usize) -> bool {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    /// The newest checkpoint height at or below `tip` on the `spacing`
    /// grid (10,000).
    pub fn newest_grid_height(tip: u64, spacing: u64) -> u64 {
        (tip / spacing) * spacing
    }
}
