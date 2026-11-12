//! Smartnode list: verify and apply `mnlistdiff`, sync, quorum history (P3-A1-1..A1-3; PLAN §3.8, §5.6).
//!
//! P3-A1-1: the pure verification core, no networking. [`apply_diff`]
//! verifies an `rl_p2p::mn::MnListDiff` against the current [`SmlState`] in
//! the same order Raptoreum Core does (`src/evo/cbtx.cpp`,
//! `src/evo/simplifiedmns.cpp`, develop@458a069):
//!
//! 1. the coinbase partial merkle tree proves `cbTx` inside the block:
//!    exactly one match equal to the coinbase txid, and the tree root equal
//!    to the block's merkle root;
//! 2. after applying `deletedMNs` + `mnList`, the list merkle root
//!    ([`rl_primitives::special::sml_merkle_root`]) equals the coinbase
//!    payload's `merkleRootMNList`;
//! 3. after applying `deletedQuorums` + `newQuorums`, the quorum root
//!    ([`rl_primitives::special::quorum_merkle_root`]) equals the payload's
//!    `merkleRootQuorums`.
//!
//! Wire-to-domain conversions follow the P1 codec rule: encode the
//! `rl-p2p` struct to its wire bytes, then decode into the frozen
//! `rl-primitives` type (so the primitives layer validates the bytes).
//! One deliberate exception: commitments are built as
//! `QuorumCommitment { raw }` with a local layout validation, because the
//! frozen `QuorumCommitment::decode` whitelists regtest `llmqType`s
//! (100/101) and would reject mainnet commitments; see the ERRATA entry
//! (P3-A1-1) and `wire_commitment_to_special`.

use std::collections::{BTreeMap, HashSet};

use rl_bls::Quorum;
use rl_p2p::mn::{CbTx, FinalCommitment, MnListDiff, SmlEntry as WireSmlEntry};
use rl_p2p::pmt::PartialMerkleTree as WirePmt;
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::merkle::PartialMerkleTree;
use rl_primitives::special::{self, QuorumCommitment, SmlEntry};
use rl_primitives::tx::CoinbaseV2;

/// One failed check of the mnlistdiff verification, in Core's order.
#[derive(Debug, thiserror::Error)]
pub enum SmlError {
    /// `diff.baseBlockHash` is neither `state.block_hash` (incremental) nor
    /// the zero hash (full list on a fresh state).
    #[error("mnlistdiff base mismatch: diff base {diff_base}, state base {state_base}")]
    BaseMismatch {
        /// Display hex of the diff's `baseBlockHash` (or `(zero)`).
        diff_base: String,
        /// Display hex of the state's current block hash (or `(initial)`).
        state_base: String,
    },

    /// `header.hash() != diff.blockHash` (only checked by [`apply_diff`]).
    #[error("block hash mismatch: header {header_hash}, diff {diff_hash}")]
    BlockHashMismatch {
        /// Display hex of the header hash.
        header_hash: String,
        /// Display hex of the diff's `blockHash`.
        diff_hash: String,
    },

    /// The PMT proves no transaction at all.
    #[error("coinbase PMT: no matched transaction")]
    CbTxProofNoMatch,

    /// The PMT proves more than one transaction (a valid coinbase PMT proves
    /// exactly one).
    #[error("coinbase PMT: {0} matches, expected exactly 1")]
    CbTxProofManyMatches(usize),

    /// Exactly one match, but it is not the coinbase txid.
    #[error("coinbase PMT: matched {matched} is not the coinbase {expected}")]
    CbTxProofWrongTx {
        /// Display hex of the matched txid.
        matched: String,
        /// Display hex of the coinbase txid.
        expected: String,
    },

    /// The PMT could not be decoded or traversed (malformed tree data).
    #[error("invalid coinbase PMT: {0}")]
    InvalidPmt(String),

    /// The PMT's recomputed root differs from the block's merkle root.
    #[error("block merkle root mismatch: proof root {proof_root}, block root {block_root}")]
    MerkleRootMismatch {
        /// Display hex of the root recomputed from the PMT.
        proof_root: String,
        /// Display hex of the block header's merkle root.
        block_root: String,
    },

    /// The coinbase transaction is not a v3 coinbase carrying the smartnode
    /// list extra payload.
    #[error("coinbase is not a v3 CbTx (version {version}, rtype {rtype})")]
    CbTxNotV3 { version: u16, rtype: u16 },

    /// The coinbase extra payload is not an exactly-sized `CoinbaseV2`.
    #[error("coinbase extra payload is not a valid CoinbaseV2: {0}")]
    CbTxPayload(String),

    /// Applied list root != coinbase `merkleRootMNList` (step 2).
    #[error("smartnode list merkle root mismatch: coinbase {expected}, applied {actual}")]
    SmlRootMismatch {
        /// Display hex of the coinbase payload root.
        expected: String,
        /// Display hex of the root computed over the applied list.
        actual: String,
    },

    /// Applied quorum set root != coinbase `merkleRootQuorums` (step 3).
    #[error("quorum merkle root mismatch: coinbase {expected}, applied {actual}")]
    QuorumRootMismatch {
        /// Display hex of the coinbase payload root.
        expected: String,
        /// Display hex of the root computed over the applied quorum set.
        actual: String,
    },

    /// A `newQuorums` commitment is malformed on the wire.
    #[error("malformed quorum commitment: {0}")]
    MalformedCommitment(String),

    /// The same `proRegTxHash` appears twice inside one diff's `mnList`.
    /// (An entry already in the base state is a Core update re-add and
    /// replaces it — see ERRATA, card P5-G-F1.)
    #[error("duplicate smartnode entry in diff: {0}")]
    DuplicateEntry(String),

    /// `newQuorums` adds a quorum whose `quorumHash` is already present.
    #[error("duplicate quorum in diff (llmq {llmq_type}, hash {quorum_hash})")]
    DuplicateQuorum { llmq_type: u8, quorum_hash: String },

    /// An SQLite operation against the SML tables failed.
    #[error("sml store: {0}")]
    Db(#[source] rusqlite::Error),

    /// A persisted snapshot blob could not be decoded (corruption/truncation).
    #[error("corrupt SML state blob: {0}")]
    CorruptState(String),

    /// A persisted snapshot blob uses an unsupported serialization version.
    #[error("unsupported SML state format version {0}")]
    UnsupportedStateVersion(u32),

    /// No stored header at the requested height (header sync is behind).
    #[error("no stored header at height {0}")]
    MissingHeader(u64),

    /// No peers available to fetch from.
    #[error("no peers to fetch the mnlistdiff from")]
    NoPeers,

    /// The TCP connection to a peer failed.
    #[error("connect {endpoint}: {reason}")]
    Connect { endpoint: String, reason: String },

    /// The P2P handshake with a peer failed.
    #[error("handshake {endpoint}: {reason}")]
    Handshake { endpoint: String, reason: String },

    /// A frame-level wire failure (encode/write/read/decode/timeout).
    #[error("wire {endpoint}: {reason}")]
    Wire { endpoint: String, reason: String },

    /// The peer's reply was not a decodable `mnlistdiff` (e.g. `reject`).
    #[error("bad mnlistdiff reply {endpoint}: {reason}")]
    BadReply { endpoint: String, reason: String },
}

pub mod fetch;
pub mod store;
pub mod sync;

pub use fetch::{MnListFetcher, TcpMnListFetcher};
pub use store::{LATEST_SNAPSHOT_HEIGHT, SNAPSHOT_PERIOD, SmlStore};
pub use sync::{FINALITY_DELAY, SliceHeaders, SmlHeaderSource, SmlSync};

/// One stored quorum commitment plus the fields [`SmlState::quorums`] needs
/// without re-parsing `raw` on every call.
#[derive(Clone, Debug)]
pub struct StoredQuorum {
    /// The validated commitment; `raw` is the exact `CFinalCommitment` wire
    /// bytes (its `sha256d(raw)` is the quorum leaf).
    pub commitment: QuorumCommitment,
    /// `CFinalCommitment::llmqType`.
    pub llmq_type: u8,
    /// The 32-byte `quorumHash` field of the commitment, in Core's internal
    /// byte order — the key `deletedQuorums` references.
    pub quorum_hash: [u8; 32],
    /// `quorumPublicKey`: the 48-byte compressed aggregated BLS public key.
    pub public_key: [u8; 48],
}

/// The wallet's simplified masternode list state (PLAN §3.8): the list
/// keyed by `proRegTxHash`, the active quorum commitments per LLMQ type
/// (in wire order — no recency; see [`Self::quorums`]), and the tip they
/// were built from.
#[derive(Clone, Debug)]
pub struct SmlState {
    /// Block hash the state was built from; the zero hash until the first
    /// (full) diff is applied.
    block_hash: Hash256,
    /// Height of that block.
    height: u32,
    /// Entries keyed by `proRegTxHash`.
    entries: BTreeMap<Hash256, SmlEntry>,
    /// Active quorums per LLMQ type, in wire order within each type
    /// (stored hash bytes ascending — no recency; see [`Self::quorums`]).
    quorums: BTreeMap<u8, Vec<StoredQuorum>>,
}

impl SmlState {
    /// A fresh state: a full diff (zero `baseBlockHash`) must be applied
    /// first.
    pub fn empty() -> Self {
        Self {
            block_hash: Hash256::ZERO,
            height: 0,
            entries: BTreeMap::new(),
            quorums: BTreeMap::new(),
        }
    }

    pub fn block_hash(&self) -> Hash256 {
        self.block_hash
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// The smartnode entries keyed by `proRegTxHash`.
    pub fn entries(&self) -> &BTreeMap<Hash256, SmlEntry> {
        &self.entries
    }

    pub fn entry(&self, pro_reg_tx_hash: &Hash256) -> Option<&SmlEntry> {
        self.entries.get(pro_reg_tx_hash)
    }

    /// All stored commitments (every LLMQ type, in wire order within each) —
    /// what `special::quorum_merkle_root` hashes (owned, since that root
    /// takes `&[QuorumCommitment]`; it sorts its leaves, so the order here
    /// is immaterial to the root).
    pub fn quorum_commitments(&self) -> Vec<QuorumCommitment> {
        self.quorums
            .values()
            .flatten()
            .map(|sq| sq.commitment.clone())
            .collect()
    }

    /// The active quorums of one LLMQ type (PLAN §3.8) in Core's wire
    /// order — stored hash bytes ascending within the type. Core builds the
    /// list by walking a `std::set<(llmqType, quorumHash)>`, so that order
    /// carries no recency: callers score every entry and never take from
    /// the front.
    ///
    /// `mnlistdiff` carries no mined height, so `mined_height` and
    /// `activation_height` are zero; use [`SmlSync::quorums_at`] (A1-3) for
    /// the same view with mined heights resolved from the `quorums` table
    /// (there `mined_height` is the height of the diff that first listed
    /// the quorum — an upper bound on the true mined height, not a sort key).
    pub fn quorums(&self, llmq_type: u8) -> Vec<Quorum> {
        let Some(v) = self.quorums.get(&llmq_type) else {
            return Vec::new();
        };
        v.iter()
            .map(|sq| Quorum {
                llmq_type,
                quorum_hash: sq.quorum_hash,
                activation_height: 0,
                mined_height: 0,
                public_key: sq.public_key,
            })
            .collect()
    }

    /// The LLMQ types present in the state, ascending (the `quorums` map
    /// is keyed by type).
    pub fn llmq_types(&self) -> Vec<u8> {
        self.quorums.keys().copied().collect()
    }
}

/// Decode the diff's coinbase PMT into `rl_primitives::merkle::PartialMerkleTree`.
fn pmt_to_primitives(mtree: &WirePmt) -> Result<PartialMerkleTree, SmlError> {
    let mut e = Encoder::new();
    mtree
        .encode(&mut e)
        .map_err(|err| SmlError::InvalidPmt(err.to_string()))?;
    let wire = e.finish();
    let mut d = Decoder::new(&wire);
    PartialMerkleTree::decode(&mut d).map_err(|err| SmlError::InvalidPmt(err.to_string()))
}

/// Coinbase txid = `SHA256d` over the fully serialized transaction — Core's
/// `CTxData::SerializeHash` includes Raptoreum's extra payload.
fn cb_tx_txid(cb_tx: &CbTx) -> Result<Hash256, SmlError> {
    let mut e = Encoder::new();
    cb_tx
        .encode(&mut e)
        .map_err(|err| SmlError::CbTxPayload(err.to_string()))?;
    Ok(Hash256::of(&e.finish()))
}

/// The coinbase `CoinbaseV2` payload: only v3 coinbases with a non-empty
/// extra payload carry the smartnode list roots, and the extra must decode
/// as an exactly-sized `CoinbaseV2`.
fn coinbase_v2(cb_tx: &CbTx) -> Result<CoinbaseV2, SmlError> {
    if cb_tx.version() != 3 {
        return Err(SmlError::CbTxNotV3 {
            version: cb_tx.version(),
            rtype: cb_tx.rtype(),
        });
    }
    let mut d = Decoder::new(&cb_tx.extra);
    let cb = CoinbaseV2::decode(&mut d).map_err(|err| SmlError::CbTxPayload(err.to_string()))?;
    if !d.is_finished() {
        return Err(SmlError::CbTxPayload(format!(
            "{} trailing byte(s) after CoinbaseV2",
            d.remaining()
        )));
    }
    Ok(cb)
}

/// Read a length prefix in the 0xFD/0xFE/0xFF framing (varint and
/// compact-size agree on every form except the 128..252 threshold; the
/// DYNBITSET counts in `CFinalCommitment` are written with the varint
/// framing, which is a 1-byte plain value below 0xFD anyway).
fn read_len(b: &[u8]) -> Result<(u64, usize), SmlError> {
    let err = || {
        SmlError::MalformedCommitment(format!(
            "truncated length prefix ({} byte(s) left)",
            b.len()
        ))
    };
    if b.is_empty() {
        return Err(err());
    }
    match b[0] {
        0..=0xFC => Ok((b[0] as u64, 1)),
        0xFD => {
            if b.len() < 3 {
                return Err(err());
            }
            Ok((u16::from_le_bytes([b[1], b[2]]) as u64, 3))
        }
        0xFE => {
            if b.len() < 5 {
                return Err(err());
            }
            let mut v = [0u8; 4];
            v.copy_from_slice(&b[1..5]);
            Ok((u32::from_le_bytes(v) as u64, 5))
        }
        0xFF => {
            if b.len() < 9 {
                return Err(err());
            }
            let mut v = [0u8; 8];
            v.copy_from_slice(&b[1..9]);
            Ok((u64::from_le_bytes(v), 9))
        }
    }
}

/// Extract `quorumHash` (32 bytes) and `quorumPublicKey` (48 bytes) from raw
/// `CFinalCommitment` bytes. Mirrors `special::validate_commitment`'s layout
/// without duplicating its checks: u16 version | u8 llmqType | 32B hash |
/// two DYNBITSETs (length prefix + `ceil(bits/8)` bytes, LSB-first) | when
/// version > 1: (u8 bit, u16 votes) records up to and including the (0,0)
/// sentinel | 48B pubkey | 32B vvecHash | 96B + 96B signatures.
fn parse_commitment_fields(raw: &[u8]) -> Result<([u8; 32], [u8; 48]), SmlError> {
    let err = |off: usize| SmlError::MalformedCommitment(format!("truncated at offset {off}"));
    if raw.len() < 2 + 1 + 32 + 48 {
        return Err(err(0));
    }
    let version = u16::from_le_bytes([raw[0], raw[1]]);
    let mut off = 3;
    let mut quorum_hash = [0u8; 32];
    quorum_hash.copy_from_slice(&raw[off..off + 32]);
    off += 32;

    for _ in 0..2 {
        let (bits, consumed) = read_len(&raw[off..])?;
        off += consumed;
        let nbytes = bits.div_ceil(8);
        if off + nbytes as usize > raw.len() {
            return Err(err(off));
        }
        off += nbytes as usize;
    }

    if version > 1 {
        loop {
            if off + 3 > raw.len() {
                return Err(err(off));
            }
            let bit = raw[off];
            let votes = u16::from_le_bytes([raw[off + 1], raw[off + 2]]);
            off += 3;
            if bit == 0 && votes == 0 {
                break;
            }
        }
    }

    if off + 48 > raw.len() {
        return Err(err(off));
    }
    let mut public_key = [0u8; 48];
    public_key.copy_from_slice(&raw[off..off + 48]);
    off += 48;
    // 32B vvec hash + 96B quorum sig + 96B members sig must be exactly the
    // remainder (mirrors `special::validate_commitment`'s exact consumption).
    let tail = raw.len() - off;
    if tail != 32 + 96 + 96 {
        return Err(SmlError::MalformedCommitment(format!(
            "CFinalCommitment: bad tail ({tail} byte(s), expected 224)"
        )));
    }
    Ok((quorum_hash, public_key))
}

/// Re-encode a wire commitment, validate its `CFinalCommitment` layout, and
/// store it as a `special::QuorumCommitment` (which keeps `raw`).
///
/// The commitment is constructed directly (`QuorumCommitment { raw }`)
/// instead of via `QuorumCommitment::decode`: the frozen P1-A2 validator
/// whitelists `llmqType ∈ {100, 101}` (regtest) and rejects mainnet
/// commitments (types 1–4), while Core's `CFinalCommitment` serialization
/// carries no type whitelist — validity against the network's LLMQ
/// parameters is decided elsewhere, and the quorum Merkle root check in
/// `apply_diff_with_root` is the integrity gate. Layout validation
/// (`parse_commitment_fields`) is applied in both cases. See
/// `docs/spec/ERRATA.md` (P3-A1-1 entry).
fn wire_commitment_to_special(fc: &FinalCommitment) -> Result<StoredQuorum, SmlError> {
    let mut e = Encoder::new();
    fc.encode(&mut e)
        .map_err(|err| SmlError::MalformedCommitment(err.to_string()))?;
    let raw = e.finish();
    let (quorum_hash, public_key) = parse_commitment_fields(&raw)
        .map_err(|err| SmlError::MalformedCommitment(err.to_string()))?;
    let commitment = QuorumCommitment { raw };
    Ok(StoredQuorum {
        commitment,
        llmq_type: fc.llmq_type,
        quorum_hash,
        public_key,
    })
}

/// Re-encode a wire entry into the frozen `special::SmlEntry` (151 bytes;
/// the encode-then-decode round-trip is identity for this codec).
fn wire_entry_to_special(e: &WireSmlEntry) -> SmlEntry {
    SmlEntry {
        pro_reg_tx_hash: e.pro_reg_tx_hash,
        confirmed_hash: e.confirmed_hash,
        net_addr: e.service,
        port: e.port,
        operator_pub_key: e.pub_key_operator,
        key_id_voting: e.key_id_voting,
        is_valid: e.is_valid,
    }
}

/// Step 1: verify the coinbase PMT — it must prove exactly one transaction,
/// equal to the coinbase txid — and return the recomputed block merkle root.
pub fn cbtx_proof_root(diff: &MnListDiff) -> Result<Hash256, SmlError> {
    let tree = pmt_to_primitives(&diff.mtree)?;
    let matches = tree
        .extract_matches()
        .map_err(|err| SmlError::InvalidPmt(err.to_string()))?;
    let cb_txid = cb_tx_txid(&diff.cb_tx)?;
    match matches.txids.as_slice() {
        [] => Err(SmlError::CbTxProofNoMatch),
        [txid] if *txid == cb_txid => Ok(matches.root),
        [txid] => Err(SmlError::CbTxProofWrongTx {
            matched: txid.to_display_hex(),
            expected: cb_txid.to_display_hex(),
        }),
        [..] => Err(SmlError::CbTxProofManyMatches(matches.txids.len())),
    }
}

/// Verify and apply a diff (Core's steps 1–3) given the block merkle root
/// directly (no header available yet — the vectors carry none).
///
/// `height` is the diff's block height. Returns the updated state; the
/// input state is left untouched.
pub fn apply_diff_with_root(
    state: &SmlState,
    diff: &MnListDiff,
    block_merkle_root: Hash256,
    height: u32,
) -> Result<SmlState, SmlError> {
    // Base check: a full list (zero base) only onto a fresh state, an
    // incremental only onto the exact base it claims.
    if state.block_hash == Hash256::ZERO {
        if diff.base_block_hash != Hash256::ZERO {
            return Err(SmlError::BaseMismatch {
                diff_base: diff.base_block_hash.to_display_hex(),
                state_base: "(initial)".to_string(),
            });
        }
    } else if diff.base_block_hash != state.block_hash {
        return Err(SmlError::BaseMismatch {
            diff_base: diff.base_block_hash.to_display_hex(),
            state_base: state.block_hash.to_display_hex(),
        });
    }

    // Step 1: coinbase proof inside the block.
    let proof_root = cbtx_proof_root(diff)?;
    if proof_root != block_merkle_root {
        return Err(SmlError::MerkleRootMismatch {
            proof_root: proof_root.to_display_hex(),
            block_root: block_merkle_root.to_display_hex(),
        });
    }

    let payload = coinbase_v2(&diff.cb_tx)?;

    // Step 2: apply deletedMNs + mnList, check the list merkle root.
    let mut entries = state.entries.clone();
    for h in &diff.deleted_mns {
        entries.remove(h);
    }
    // Core's BuildSimplifiedDiff (src/evo/deterministicmns.cpp:397-422)
    // puts an entry in mnList when it is new relative to the base OR when
    // its fields changed: an update arrives as a re-add (DIP-0004: "new or
    // updated"), so an entry whose proRegTxHash is already in the base
    // state replaces it. DuplicateEntry stays only for a genuine
    // duplicate — the same proRegTxHash appearing twice inside this
    // diff's mnList.
    let mut seen_in_diff = HashSet::with_capacity(diff.mn_list.len());
    for w in &diff.mn_list {
        let entry = wire_entry_to_special(w);
        if !seen_in_diff.insert(entry.pro_reg_tx_hash) {
            return Err(SmlError::DuplicateEntry(
                entry.pro_reg_tx_hash.to_display_hex(),
            ));
        }
        entries.insert(entry.pro_reg_tx_hash, entry);
    }
    let sml_root = special::sml_merkle_root(&entries.values().cloned().collect::<Vec<_>>());
    if sml_root != payload.merkle_root_mnlist {
        return Err(SmlError::SmlRootMismatch {
            expected: payload.merkle_root_mnlist.to_display_hex(),
            actual: sml_root.to_display_hex(),
        });
    }

    // Step 3: apply deletedQuorums + newQuorums, check the quorum root.
    let mut quorums = state.quorums.clone();
    for q in &diff.deleted_quorums {
        if let Some(v) = quorums.get_mut(&q.llmq_type) {
            let key = q.hash.as_bytes();
            v.retain(|sq| sq.quorum_hash != *key);
        }
    }
    let mut fresh = Vec::with_capacity(diff.new_quorums.len());
    for fc in &diff.new_quorums {
        fresh.push(wire_commitment_to_special(fc)?);
    }
    // Wire order is (llmqType, quorumHash) ascending — Core walks a
    // std::set — so appending keeps each stored list in that same wire
    // order; it carries no recency (see `Self::quorums`).
    for sq in fresh {
        let v = quorums.entry(sq.llmq_type).or_default();
        if v.iter().any(|x| x.quorum_hash == sq.quorum_hash) {
            return Err(SmlError::DuplicateQuorum {
                llmq_type: sq.llmq_type,
                quorum_hash: Hash256::from_stored(sq.quorum_hash).to_display_hex(),
            });
        }
        v.push(sq);
    }
    let commitments: Vec<QuorumCommitment> = quorums
        .values()
        .flatten()
        .map(|sq| sq.commitment.clone())
        .collect();
    let q_root = special::quorum_merkle_root(&commitments);
    if q_root != payload.merkle_root_quorums {
        return Err(SmlError::QuorumRootMismatch {
            expected: payload.merkle_root_quorums.to_display_hex(),
            actual: q_root.to_display_hex(),
        });
    }

    Ok(SmlState {
        block_hash: diff.block_hash,
        height,
        entries,
        quorums,
    })
}

/// Verify and apply a diff against a full block header: `header.hash()` must
/// equal the diff's `blockHash`, then delegates to [`apply_diff_with_root`]
/// with the header's merkle root.
pub fn apply_diff(
    state: &SmlState,
    diff: &MnListDiff,
    header: &BlockHeader,
    height: u32,
) -> Result<SmlState, SmlError> {
    if header.hash() != diff.block_hash {
        return Err(SmlError::BlockHashMismatch {
            header_hash: header.hash().to_display_hex(),
            diff_hash: diff.block_hash.to_display_hex(),
        });
    }
    apply_diff_with_root(state, diff, header.merkle_root, height)
}
