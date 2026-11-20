//! Merkle trees and partial merkle trees (PMTs) per spec 02 / spec 10 / PLAN §5.1.
//!
//! Every 32-byte hash in this module is a [`Hash256`] in wire order; PMT
//! verification recomputes the header merkle root and compares byte-for-byte
//! (raw-byte order, spec 09 note).
//!
//! [`PartialMerkleTree`] is a faithful port of Raptoreum Core's
//! `CPartialMerkleTree` (develop@458a069, `src/merkleblock.{h,cpp}`): build
//! takes the txid list plus a match selection; extraction is self-contained
//! (internal nodes are recomputed from the stored hashes, so no txid list is
//! needed) and returns the recomputed root. Structurally malleable trees —
//! a traversed sibling pair whose halves are equal — are rejected.

use crate::encoding::{
    Decodable, DecodeError, Decoder, Encodable, EncodeError, Encoder, read_varint, write_csize,
};
use crate::hash::Hash256;
use std::fmt;

/// Maximum number of transactions a PMT may describe. Core caps extraction
/// at `MaxBlockSize() / 60` (= 2_000_000 / 60, consensus limit).
pub const MAX_PMT_TRANSACTIONS: u32 = 33_333;

/// sha256d of `left ‖ right` (64 stored bytes), stored in wire order.
fn pair(left: &Hash256, right: &Hash256) -> Hash256 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(left.as_bytes());
    buf[32..].copy_from_slice(right.as_bytes());
    Hash256::of(&buf)
}

/// The merkle root of `hashes` — Core's `ComputeMerkleRoot` pairing rule:
/// pair adjacent nodes bottom-up, duplicating the last node at each level
/// when the count is odd. An empty input yields [`Hash256::ZERO`] (a block
/// never has zero transactions).
pub fn merkle_root(hashes: &[Hash256]) -> Hash256 {
    merkle_root_mutated(hashes).0
}

/// [`merkle_root`] plus Core's malleability flag (P4-B1-F4): a faithful port
/// of `consensus::ComputeMerkleRoot(hashes, &mut mutated)`
/// (develop@458a069 `src/consensus/merkle.cpp:46-63`).
///
/// At every level, BEFORE the odd last node is duplicated, equal adjacent
/// pairs at `(even, even + 1)` set `mutated`; the flag is sticky. This is
/// the CVE-2012-2459 malleability signal: two different leaf lists can
/// produce the SAME root, and the one that ever reaches an equal sibling
/// pair is the mutated one — Core rejects a block whose tree reports
/// `mutated` (`CheckBlockHeader`: "duplicate transaction id").
///
/// An empty input yields `(Hash256::ZERO, false)` (Core returns `uint256()`
/// for an empty vector; nothing was ever paired, so no mutation).
pub fn merkle_root_mutated(hashes: &[Hash256]) -> (Hash256, bool) {
    if hashes.is_empty() {
        return (Hash256::ZERO, false);
    }
    let mut mutated = false;
    let mut level: Vec<Hash256> = hashes.to_vec();
    while level.len() > 1 {
        // Core scans the level as-is, before padding the odd tail: pairs
        // (pos, pos + 1) for even `pos` while `pos + 1 < len`. The padded
        // duplicate (last, last) is NOT flagged at this level — that is
        // exactly what keeps the CVE pair honest.
        if !mutated {
            for chunk in level[..level.len() - level.len() % 2].chunks_exact(2) {
                if chunk[0] == chunk[1] {
                    mutated = true;
                    break;
                }
            }
        }
        if level.len() % 2 == 1 {
            let last = level[level.len() - 1];
            level.push(last);
        }
        let next = level.chunks_exact(2).map(|p| pair(&p[0], &p[1])).collect();
        level = next;
    }
    (level[0], mutated)
}

/// A single-node merkle proof.
///
/// Wire layout (frozen by P0-06): the leaf first, then one entry per node —
/// 32 bytes (the sibling hash) plus 1 flag byte (1 = that sibling sits to
/// the RIGHT of the accumulated path node). The proof ends at the root.
#[derive(Clone, Debug)]
pub struct MerkleProof {
    leaf: Hash256,
    nodes: Vec<(Hash256, bool)>,
}

impl MerkleProof {
    /// Build a proof from a leaf and its sibling-path (each entry: hash,
    /// `right` = that sibling is on the right).
    pub fn new(leaf: Hash256, nodes: Vec<(Hash256, bool)>) -> Self {
        Self { leaf, nodes }
    }

    /// Reconstruct the root by walking the path; compare byte-for-byte
    /// against the expected root (spec 09 note).
    pub fn verify(&self, root: &Hash256) -> bool {
        let mut cur = self.leaf;
        for (h, right) in &self.nodes {
            cur = if *right { pair(&cur, h) } else { pair(h, &cur) };
        }
        cur == *root
    }
}

impl Encodable for MerkleProof {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        self.leaf.encode(e)?;
        for (h, right) in &self.nodes {
            h.encode(e)?;
            e.u8(*right as u8);
        }
        Ok(())
    }
}

impl Decodable for MerkleProof {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let leaf = Hash256::decode(d)?;
        let mut nodes = Vec::new();
        while !d.is_finished() {
            let h = Hash256::decode(d)?;
            let f = d.u8()?;
            nodes.push((h, f != 0));
        }
        Ok(Self { leaf, nodes })
    }
}

/// Errors from [`PartialMerkleTree::extract_matches`].
#[derive(Debug)]
pub enum PmtError {
    /// The tree is structurally invalid (over-limit, truncated traversal,
    /// or malleable).
    Invalid(String),
}

impl fmt::Display for PmtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PmtError::Invalid(msg) => write!(f, "invalid partial merkle tree: {msg}"),
        }
    }
}

impl std::error::Error for PmtError {}

/// The result of a PMT extraction: the matched txids (in block order),
/// their block indices, and the recomputed merkle root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PmtMatches {
    /// Matched txids in block order.
    pub txids: Vec<Hash256>,
    /// Their indices within the block's transaction list.
    pub indices: Vec<u32>,
    /// The merkle root recomputed from the tree.
    pub root: Hash256,
}

/// A partial merkle tree over a block's transactions (Core
/// `CPartialMerkleTree`, develop@458a069).
///
/// Wire layout: `u32 n_transactions | csize n_hashes | hashes | csize
/// flag_bytes | flags` — flag bits address the stored hashes LSB-first.
/// The length prefixes are Core's compact size (threshold 253), exactly as
/// `CPartialMerkleTree::Serialize` writes `vHash` and the flag byte vector.
#[derive(Clone, Debug)]
pub struct PartialMerkleTree {
    n_transactions: u32,
    v_hash: Vec<Hash256>,
    /// Packed flag bits, LSB-first (Core `vBits` after `BytesToBits`).
    v_bits: Vec<u8>,
    /// Number of flag bits actually in use (`v_bits.len()*8` after decode,
    /// accumulated during build).
    n_bits: usize,
    f_bad: bool,
}

impl PartialMerkleTree {
    /// The empty (bad) tree — Core's default constructor sets `fBad`.
    pub fn new() -> Self {
        Self {
            n_transactions: 0,
            v_hash: Vec::new(),
            v_bits: Vec::new(),
            n_bits: 0,
            f_bad: true,
        }
    }

    /// Build the PMT for `txids`, storing every node on the paths to the
    /// `matched` leaves (a full tree for an all-true mask). The input must be
    /// non-empty with a matching mask length; violations yield the bad
    /// default (Core asserts here; the zero-dependency library returns a
    /// value).
    pub fn build(txids: &[Hash256], matched: &[bool]) -> Self {
        if txids.is_empty() || matched.len() != txids.len() {
            return Self::new();
        }
        let n_transactions = txids.len() as u32;
        let mut t = Self {
            n_transactions,
            v_hash: Vec::with_capacity(
                n_transactions.div_ceil(2) as usize + tree_height(n_transactions),
            ),
            v_bits: Vec::new(),
            n_bits: 0,
            f_bad: false,
        };
        traverse_build(&mut t, tree_height(n_transactions), 0, txids, matched);
        t
    }

    /// The number of transactions this tree describes.
    pub fn n_transactions(&self) -> u32 {
        self.n_transactions
    }

    /// Whether the tree failed structural validation (`fBad`).
    pub fn is_bad(&self) -> bool {
        self.f_bad
    }

    /// Recompute the full merkle root from the txid list (the build-side
    /// `CalcHash`: no duplicate check — that is Bitcoin-master-only).
    /// Returns `None` if the list length does not match the tree.
    pub fn calc_root(&self, txids: &[Hash256]) -> Option<Hash256> {
        if txids.is_empty() || txids.len() as u32 != self.n_transactions {
            return None;
        }
        Some(calc_hash(tree_height(self.n_transactions), 0, txids))
    }

    /// Extract the matched txids and return the recomputed merkle root
    /// (Core `ExtractMatches`, which returns the root — null on failure,
    /// mirrored here as `Err`).
    pub fn extract_matches(&self) -> Result<PmtMatches, PmtError> {
        if self.n_transactions == 0 {
            return Err(PmtError::Invalid("tree describes zero transactions".into()));
        }
        if self.n_transactions > MAX_PMT_TRANSACTIONS {
            return Err(PmtError::Invalid(format!(
                "tree describes {} transactions, over the {} limit",
                self.n_transactions, MAX_PMT_TRANSACTIONS
            )));
        }
        if self.v_hash.len() > self.n_transactions as usize {
            return Err(PmtError::Invalid(format!(
                "{} stored hashes exceed the {} described transactions",
                self.v_hash.len(),
                self.n_transactions
            )));
        }
        if self.n_bits < self.v_hash.len() {
            return Err(PmtError::Invalid(format!(
                "{} flag bits cannot address {} stored hashes",
                self.n_bits,
                self.v_hash.len()
            )));
        }
        let height = tree_height(self.n_transactions);
        let mut st = ExtractState {
            bad: false,
            hashes: &self.v_hash,
            bits: &self.v_bits,
            bits_used: 0,
            hash_used: 0,
            n_tx: self.n_transactions,
            matches: Vec::new(),
        };
        let root = traverse_extract(&mut st, height, 0);
        if st.bad {
            return Err(PmtError::Invalid(
                "traversal failed: malleable or truncated tree".into(),
            ));
        }
        if st.bits_used.div_ceil(8) != self.v_bits.len() {
            return Err(PmtError::Invalid(format!(
                "flags not fully consumed ({} of {} bits used)",
                st.bits_used, self.n_bits
            )));
        }
        if st.hash_used != self.v_hash.len() {
            return Err(PmtError::Invalid(format!(
                "hashes not fully consumed ({} of {} used)",
                st.hash_used,
                self.v_hash.len()
            )));
        }
        let (txids, indices) = st.matches.into_iter().unzip();
        Ok(PmtMatches {
            txids,
            indices,
            root,
        })
    }
}

impl Default for PartialMerkleTree {
    fn default() -> Self {
        Self::new()
    }
}

impl Encodable for PartialMerkleTree {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u32(self.n_transactions);
        write_csize(e, self.v_hash.len() as u64);
        for h in &self.v_hash {
            h.encode(e)?;
        }
        write_csize(e, self.v_bits.len() as u64);
        for b in &self.v_bits {
            e.u8(*b);
        }
        Ok(())
    }
}

impl Decodable for PartialMerkleTree {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let n_transactions = d.u32()?;
        let n_hashes = read_varint(d)? as usize;
        // A hostile peer may announce a maximal hash count with no hashes
        // present, so the pre-allocation is capped at what the remaining
        // bytes can hold (rl-p2p's `bounded_capacity` rule, min element 32
        // = a Hash256): the loop below still runs `n_hashes` times and
        // fails with Truncated when the frame runs dry. Decode results are
        // unchanged (P6-SMALL2: the pmt_raw fuzz regression panicked here
        // on a capacity overflow).
        let cap = d.remaining() / 32;
        let mut v_hash = Vec::with_capacity(n_hashes.min(cap));
        for _ in 0..n_hashes {
            v_hash.push(Hash256::decode(d)?);
        }
        let n_flag_bytes = read_varint(d)? as usize;
        // The flag-byte copy allocates at most what is left: `bytes`
        // refuses a count larger than the remaining bytes (Truncated), so
        // its result is always bounded by the input length.
        let v_bits = d.bytes(n_flag_bytes)?.to_vec();
        let n_bits = v_bits.len() * 8;
        Ok(Self {
            n_transactions,
            v_hash,
            v_bits,
            n_bits,
            f_bad: false,
        })
    }
}

/// Tree height (number of levels above the leaves) for `n` leaves — Core
/// `CPartialMerkleTree::init`'s height computation.
fn tree_height(n: u32) -> usize {
    let mut h = 0;
    let mut w = n;
    while w > 1 {
        w = w.div_ceil(2);
        h += 1;
    }
    h
}

/// Number of nodes at a given level (0 = leaves).
fn width(n: u32, height: usize) -> u64 {
    let mut w = n as u64;
    let mut h = height;
    while h > 0 {
        w = w.div_ceil(2);
        h -= 1;
    }
    w
}

/// Recompute one node from the txid list (build-side `CalcHash`).
fn calc_hash(height: usize, pos: u32, txids: &[Hash256]) -> Hash256 {
    if height == 0 {
        txids[pos as usize]
    } else {
        let left = calc_hash(height - 1, pos * 2, txids);
        let right = if ((pos * 2 + 1) as u64) < width(txids.len() as u32, height - 1) {
            calc_hash(height - 1, pos * 2 + 1, txids)
        } else {
            // Odd count: the virtual duplicate copies the left child.
            left
        };
        pair(&left, &right)
    }
}

/// Core `TraverseAndBuild`: store a node when no descendant matches;
/// recurse when some does.
fn traverse_build(
    t: &mut PartialMerkleTree,
    height: usize,
    pos: u32,
    txids: &[Hash256],
    matched: &[bool],
) {
    let n = t.n_transactions;
    let start = (pos as u64) << height;
    let end = ((pos + 1) as u64) << height;
    let mut parent_of_match = false;
    for p in start.min(n as u64)..end.min(n as u64) {
        if matched[p as usize] {
            parent_of_match = true;
        }
    }
    push_bit(t, parent_of_match);
    if height == 0 || !parent_of_match {
        t.v_hash.push(calc_hash(height, pos, txids));
    } else {
        traverse_build(t, height - 1, pos * 2, txids, matched);
        if ((pos * 2 + 1) as u64) < width(n, height - 1) {
            traverse_build(t, height - 1, pos * 2 + 1, txids, matched);
        }
    }
}

/// Append one flag bit (LSB-first packing, Core `vBits`).
fn push_bit(t: &mut PartialMerkleTree, b: bool) {
    if t.n_bits.is_multiple_of(8) {
        t.v_bits.push(0);
    }
    if b {
        let byte = t.v_bits.len() - 1;
        t.v_bits[byte] |= 1 << (t.n_bits % 8);
    }
    t.n_bits += 1;
}

struct ExtractState<'a> {
    bad: bool,
    hashes: &'a [Hash256],
    bits: &'a [u8],
    bits_used: usize,
    hash_used: usize,
    n_tx: u32,
    matches: Vec<(Hash256, u32)>,
}

/// Core `TraverseAndExtract`: consume the stored hashes, recompute internal
/// nodes, collect matched leaves. A traversed sibling pair with equal halves
/// is structurally malleable and marks the tree bad (the virtual-duplicate
/// branch is NOT checked — Core `right = left` without the equality test).
fn traverse_extract(st: &mut ExtractState, height: usize, pos: u32) -> Hash256 {
    if st.bits_used >= st.bits.len() * 8 {
        st.bad = true;
        return Hash256::ZERO;
    }
    let bit = (st.bits[st.bits_used / 8] >> (st.bits_used % 8)) & 1;
    st.bits_used += 1;
    if height == 0 || bit == 0 {
        if st.hash_used >= st.hashes.len() {
            st.bad = true;
            return Hash256::ZERO;
        }
        let h = st.hashes[st.hash_used];
        st.hash_used += 1;
        if height == 0 && bit == 1 {
            st.matches.push((h, pos));
        }
        h
    } else {
        let left = traverse_extract(st, height - 1, pos * 2);
        let right = if ((pos * 2 + 1) as u64) < width(st.n_tx, height - 1) {
            let r = traverse_extract(st, height - 1, pos * 2 + 1);
            if r == left {
                st.bad = true;
            }
            r
        } else {
            left
        };
        pair(&left, &right)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(tag: u8) -> Hash256 {
        Hash256::of(&[tag])
    }

    fn txids(n: usize) -> Vec<Hash256> {
        (0..n).map(|i| h(i as u8)).collect()
    }

    #[test]
    fn merkle_root_empty_is_zero() {
        assert_eq!(merkle_root(&[]), Hash256::ZERO);
    }

    #[test]
    fn merkle_root_single_is_the_leaf() {
        assert_eq!(merkle_root(&[h(1)]), h(1));
    }

    #[test]
    fn merkle_root_two_and_three() {
        let a = h(1);
        let b = h(2);
        let c = h(3);
        assert_eq!(merkle_root(&[a, b]), pair(&a, &b));
        // 3 leaves: level 1 = (ab, c c); root = H(ab ‖ cc).
        let cc = pair(&c, &c);
        assert_eq!(merkle_root(&[a, b, c]), pair(&pair(&a, &b), &cc));
    }

    /// P4-B1-F4 decision 7: the CVE-2012-2459 pair. `[a..f]` and
    /// `[a..f, e, f]` produce the SAME root; only the second is mutated —
    /// its level-0 pairs `(e,f)` twice into `ef`, so the level-1 scan hits
    /// the equal `(ef, ef)` sibling pair (the first list's odd `ef` tail is
    /// padded AFTER its scan and never flags).
    #[test]
    fn merkle_root_mutated_cve_pair_same_root_only_second_mutated() {
        let a = h(1);
        let b = h(2);
        let c = h(3);
        let d = h(4);
        let e = h(5);
        let f = h(6);

        let (root1, mut1) = merkle_root_mutated(&[a, b, c, d, e, f]);
        let (root2, mut2) = merkle_root_mutated(&[a, b, c, d, e, f, e, f]);

        assert_eq!(root1, root2, "the two leaf lists must collide on one root");
        assert!(
            !mut1,
            "[a..f] must be clean (no equal sibling at any level)"
        );
        assert!(mut2, "[a..f, e, f] must be mutated (equal (e, e) pair)");
        // The un-mutated path keeps its exact value.
        assert_eq!(root1, merkle_root(&[a, b, c, d, e, f]));
        assert_eq!(
            root1,
            pair(
                &pair(&pair(&a, &b), &pair(&c, &d)),
                &pair(&pair(&e, &f), &pair(&e, &f))
            )
        );
    }

    /// A single duplicate LEAF in an even list is flagged once its copy is
    /// paired; and a real block-shaped tree (all distinct) stays clean.
    #[test]
    fn merkle_root_mutated_flag_is_sticky_and_level_local() {
        let a = h(1);
        let b = h(2);
        let c = h(3);
        let d = h(4);
        // Duplicate at the very top: [ab, ab] -> mutated (level 1).
        let (root, mut_) = merkle_root_mutated(&[a, b, a, b]);
        assert!(mut_, "[ab, ab] must be mutated");
        assert_eq!(root, pair(&pair(&a, &b), &pair(&a, &b)));
        // All distinct: clean at every level.
        assert!(!merkle_root_mutated(&[a, b, c, d, h(5), h(6), h(7)]).1);
        // Empty: (ZERO, false).
        assert_eq!(merkle_root_mutated(&[]), (Hash256::ZERO, false));
        // Single: the leaf, clean.
        assert_eq!(merkle_root_mutated(&[a]), (a, false));
    }

    #[test]
    fn proof_verify_and_tamper_fail() {
        let a = h(1);
        let b = h(2);
        let c = h(3);
        let root = merkle_root(&[a, b, c]);

        // Proof for leaf b (index 1): siblings a (left), H(c c) (right).
        let proof = MerkleProof::new(b, vec![(a, false), (pair(&c, &c), true)]);
        assert!(proof.verify(&root));
        assert!(!proof.verify(&h(99)), "wrong root must fail");

        // Tamper a sibling → failure.
        let bad = MerkleProof::new(b, vec![(h(42), false), (pair(&c, &c), true)]);
        assert!(!bad.verify(&root));

        // Tamper the side flag → different recomputation → failure.
        let side = MerkleProof::new(b, vec![(a, true), (pair(&c, &c), true)]);
        assert!(!side.verify(&root));

        // Empty proof: the leaf IS the root (single-tx block).
        let p1 = MerkleProof::new(a, vec![]);
        assert!(p1.verify(&a));
    }

    #[test]
    fn proof_encode_decode_roundtrip() {
        let leaf = h(7);
        let s1 = h(8); // first sibling sits on the right
        let s2 = h(9); // second sibling sits on the left
        let proof = MerkleProof::new(leaf, vec![(s1, true), (s2, false)]);
        let root = pair(&s2, &pair(&leaf, &s1));
        assert!(proof.verify(&root));

        let mut e = Encoder::new();
        proof.encode(&mut e).unwrap();
        let wire = e.finish();
        // Frozen P0-06 layout: 32-byte leaf, then two 33-byte entries
        // (32-byte sibling hash + 1 flag byte each) = 98 bytes.
        assert_eq!(wire.len(), 32 + 2 * 33);
        let back = MerkleProof::decode(&mut Decoder::new(&wire)).unwrap();
        assert!(back.verify(&root));
        assert!(!back.verify(&h(0)), "unrelated root must fail");
    }

    #[test]
    fn pmt_full_tree_root_equals_direct() {
        for n in [1usize, 2, 3, 5, 12, 16, 33, 64, 100] {
            let txs = txids(n);
            let tree = PartialMerkleTree::build(&txs, &vec![true; n]);
            assert!(!tree.is_bad());
            assert_eq!(tree.calc_root(&txs), Some(merkle_root(&txs)));
            let m = tree.extract_matches().unwrap();
            assert_eq!(m.root, merkle_root(&txs));
            assert_eq!(m.txids, txs);
            assert_eq!(m.indices, (0..n as u32).collect::<Vec<_>>());
        }
    }

    #[test]
    fn pmt_single_tx_tree() {
        let t = h(5);
        let tree = PartialMerkleTree::build(&[t], &[true]);
        let m = tree.extract_matches().unwrap();
        assert_eq!(m.root, t);
        assert_eq!(m.txids, vec![t]);
        assert_eq!(m.indices, vec![0]);
    }

    #[test]
    fn pmt_partial_selects_only_matched() {
        let txs = txids(8);
        let matched = vec![false, true, false, false, true, false, false, false];
        let tree = PartialMerkleTree::build(&txs, &matched);
        let m = tree.extract_matches().unwrap();
        assert_eq!(m.root, merkle_root(&txs));
        assert_eq!(m.txids, vec![txs[1], txs[4]]);
        assert_eq!(m.indices, vec![1, 4]);
    }

    #[test]
    fn pmt_odd_all_matched_passes() {
        // 3 transactions, all matched: the virtual-duplicate branch is not
        // malleability-checked (Core `right = left` without the equality
        // test), so this must extract cleanly.
        let txs = txids(3);
        let tree = PartialMerkleTree::build(&txs, &[true, true, true]);
        let m = tree.extract_matches().unwrap();
        assert_eq!(m.root, merkle_root(&txs));
        assert_eq!(m.txids, txs);
    }

    #[test]
    fn pmt_malleability_rejected() {
        // Core's pmt_malleability case: 10 unique txids + duplicated 9th/10th
        // (12 total), matching the duplicate pair → equal traversed sibling
        // halves → the root is null in Core, `Err` here.
        let txs = (1u8..=10).map(h).chain([h(9), h(10)]).collect::<Vec<_>>();
        let matched = vec![
            false, false, false, false, false, false, false, false, false, true, true, false,
        ];
        let tree = PartialMerkleTree::build(&txs, &matched);
        let err = tree.extract_matches().unwrap_err();
        assert!(err.to_string().contains("malleable"));
    }

    #[test]
    fn pmt_encode_decode_roundtrip_preserves_extraction() {
        // n=513 is covered by pmt_full_period_duplicate_rejected instead:
        // with a 1-byte seed its txids are a full period of duplicates, a
        // tree Core itself rejects.
        for n in [1usize, 4, 7, 17, 56, 100, 127, 256, 312] {
            let txs = txids(n);
            let matched: Vec<bool> = (0..n).map(|i| i % 3 == 0).collect();
            let tree = PartialMerkleTree::build(&txs, &matched);
            let before = tree.extract_matches().unwrap();

            let mut e = Encoder::new();
            tree.encode(&mut e).unwrap();
            let wire = e.finish();
            let decoded = PartialMerkleTree::decode(&mut Decoder::new(&wire)).unwrap();
            assert_eq!(decoded.n_transactions(), n as u32);
            let after = decoded.extract_matches().unwrap();
            assert_eq!(before, after);
            assert_eq!(after.root, merkle_root(&txs));
        }
    }

    #[test]
    fn pmt_full_period_duplicate_rejected() {
        // 513 txids from a 1-byte seed: txids 256..511 repeat 0..255 exactly,
        // so the two child subtrees of node (height 9, pos 0) hash identically
        // — a genuinely malleable tree. Verified against Core develop@458a069
        // (compiled merkleblock.cpp: ExtractMatches returns the zero root for
        // exactly this input), so the port must reject it too.
        let txs = txids(513);
        let matched: Vec<bool> = (0..513).map(|i| i % 3 == 0).collect();
        let tree = PartialMerkleTree::build(&txs, &matched);
        let err = tree.extract_matches().unwrap_err();
        assert!(err.to_string().contains("malleable"));
    }

    #[test]
    fn pmt_encode_layout_is_core_serialization() {
        // 4 txs, only index 2 matched: Core serialization = u32 n | csize
        // n_hashes | hashes | csize n_flag_bytes | flags. Tree: root (1)
        // → left (0: stored `ab`) and right (1) → leaf 2 (1, matched) and
        // leaf 3 (0). So 3 stored hashes and 5 flag bits (1 byte, bits
        // LSB-first = 1+0·2+1·4+1·8+0·16 = 13).
        let txs = txids(4);
        let tree = PartialMerkleTree::build(&txs, &[false, false, true, false]);
        let mut e = Encoder::new();
        tree.encode(&mut e).unwrap();
        let wire = e.finish();
        // 4 + 1 + 3*32 + 1 + 1 = 105 bytes.
        assert_eq!(wire.len(), 4 + 1 + 3 * 32 + 1 + 1);
        assert_eq!(&wire[..4], &(4u32).to_le_bytes());
        assert_eq!(wire[4], 3); // csize hash count
        assert_eq!(wire[4 + 1 + 3 * 32], 1); // csize flag byte count
        assert_eq!(wire[4 + 1 + 3 * 32 + 1], 13); // the flag byte itself
    }

    #[test]
    fn pmt_encoded_size_bound_holds() {
        // Core pmt_test1's size guarantee: for matched leaves, the encoded
        // size stays within 10 + (258*n' + 7)/8 with n' = min(nTx, 1 +
        // matched * nHeight).
        for n in [1u32, 4, 7, 17, 56, 100, 127, 256, 312, 513, 1000, 4095] {
            let txs = txids(n as usize);
            for pattern in 0..3u8 {
                let matched: Vec<bool> = (0..n)
                    .map(|i| (i as u8).is_multiple_of(pattern + 1))
                    .collect();
                let n_matched = matched.iter().filter(|&&m| m).count() as u32;
                let tree = PartialMerkleTree::build(&txs, &matched);
                let mut e = Encoder::new();
                tree.encode(&mut e).unwrap();
                // Core's test-height loop (one level more conservative than
                // the strict height).
                let mut n_h = n;
                let mut nheight = 1u32;
                while n_h > 1 {
                    n_h = n_h.div_ceil(2);
                    nheight += 1;
                }
                let n_prime = n.min(1 + n_matched * nheight);
                let bound = 10usize + (258 * n_prime as usize).div_ceil(8);
                assert!(
                    e.finish().len() <= bound,
                    "n={n} pattern={pattern}: size exceeds Core bound {bound}"
                );
            }
        }
    }

    #[test]
    fn pmt_error_paths() {
        // Zero-transaction tree: bad by construction.
        assert!(PartialMerkleTree::new().extract_matches().is_err());

        // Over the 33333-transaction limit: crafted wire bytes
        // (u32 40000 | csize 0 hashes | csize 0 flag bytes).
        let over = [40000u32.to_le_bytes().as_slice(), &[0u8], &[0u8]].concat();
        let t = PartialMerkleTree::decode(&mut Decoder::new(&over)).unwrap();
        assert!(
            t.extract_matches()
                .unwrap_err()
                .to_string()
                .contains("limit")
        );

        // Stored hashes outnumber described transactions.
        let five = [4u32.to_le_bytes().as_slice(), &[5u8]]
            .concat()
            .into_iter()
            .chain(vec![0u8; 5 * 32])
            .chain([0u8])
            .collect::<Vec<_>>();
        let t = PartialMerkleTree::decode(&mut Decoder::new(&five)).unwrap();
        assert!(
            t.extract_matches()
                .unwrap_err()
                .to_string()
                .contains("exceed")
        );

        // Flag count explicitly zero (no flag bytes) cannot address the
        // stored hashes.
        let short = [4u32.to_le_bytes().as_slice(), &[4u8]]
            .concat()
            .into_iter()
            .chain(vec![0u8; 4 * 32])
            .chain([0u8])
            .collect::<Vec<_>>();
        let t = PartialMerkleTree::decode(&mut Decoder::new(&short)).unwrap();
        assert!(
            t.extract_matches()
                .unwrap_err()
                .to_string()
                .contains("cannot address")
        );

        // One all-zero flag byte: the root's flag bit stops the traversal
        // after the first stored hash, leaving 3 hashes unconsumed (Core's
        // `nHashUsed != vHash.size()` rejection).
        let trunc = [4u32.to_le_bytes().as_slice(), &[4u8]]
            .concat()
            .into_iter()
            .chain(vec![0u8; 4 * 32])
            .chain([1u8, 0u8])
            .collect::<Vec<_>>();
        let t = PartialMerkleTree::decode(&mut Decoder::new(&trunc)).unwrap();
        assert!(
            t.extract_matches()
                .unwrap_err()
                .to_string()
                .contains("not fully consumed")
        );

        // Truncated wire (not even a full u32) is a decode error.
        assert!(PartialMerkleTree::decode(&mut Decoder::new(&[1, 2])).is_err());
    }

    /// P6-SMALL2: the `pmt_raw` fuzzer's regression input —
    /// `fuzz/regressions/pmt_raw/crash-fb896ad766d4662df58c5688921b366310e27784`
    /// (13 bytes): `u32 0xffffffff | csize 0xff form` with a u64 hash count
    /// of ~5.4e18. The declared count cannot be an allocation, so decode
    /// must return the decoder's error (Truncated on the first hash read),
    /// never a capacity-overflow panic.
    #[test]
    fn pmt_decode_huge_hash_count_is_an_error_not_a_panic() {
        let crash: [u8; 13] = [
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x3b, 0x0a, 0x30,
        ];
        assert!(PartialMerkleTree::decode(&mut Decoder::new(&crash)).is_err());
    }

    /// P6-SMALL2: same rule on the flag-byte count — a canonical csize that
    /// names more flag bytes than remain is a decode error (the copy then
    /// allocates at most what is left; the count itself stays full for the
    /// `bytes` check so the rejection is unchanged).
    #[test]
    fn pmt_decode_huge_flag_count_is_an_error_not_a_panic() {
        // u32 0 | csize 0 hashes | csize 0xfe form, value 0x1_0000_0000.
        let big_flags: [u8; 10] = [0x00, 0x00, 0x00, 0x00, 0x00, 0xfe, 0x00, 0x00, 0x00, 0x01];
        assert!(PartialMerkleTree::decode(&mut Decoder::new(&big_flags)).is_err());
    }

    #[test]
    fn pmt_damage_breaks_authentication() {
        // Corrupting a stored hash changes the recomputed root (or fails
        // the structural checks) — authentication is broken either way.
        let txs = txids(10);
        let matched = vec![
            false, true, false, false, true, false, false, false, false, false,
        ];
        let tree = PartialMerkleTree::build(&txs, &matched);
        let good = tree.extract_matches().unwrap();
        assert_eq!(good.root, merkle_root(&txs));

        // Flip a bit in the first stored hash, re-wrap into a tree.
        let mut tampered_bytes = *tree.v_hash[0].as_bytes();
        tampered_bytes[0] ^= 0x01;
        let tampered = PartialMerkleTree {
            n_transactions: tree.n_transactions,
            v_hash: {
                let mut v = tree.v_hash.clone();
                v[0] = Hash256::from_stored(tampered_bytes);
                v
            },
            v_bits: tree.v_bits.clone(),
            n_bits: tree.n_bits,
            f_bad: false,
        };
        let res = tampered.extract_matches();
        // structural rejection (Err) is equally acceptable
        if let Ok(m) = res {
            assert_ne!(m.root, good.root, "damaged tree must not re-authenticate");
        }
    }

    // ------------------------------------------------------------------
    // Mainnet vectors (test-vectors/merkle/mainnet_blocks.json, card
    // P2-BO-3; captured read-only from local node p0-04 by
    // tools/vectors/merkle_mainnet.py): real multi-tx block roots and
    // Core-generated merkleblock proofs, pinning what P3's bloom path
    // depends on. The JSON subset parser mirrors block.rs's tests (the
    // crate is zero-dependency, so the machine-generated ASCII file is
    // parsed by hand).
    // ------------------------------------------------------------------

    use crate::block::BlockHeader;

    #[derive(Debug, Clone)]
    enum J {
        Str(String),
        Num(i64),
        Obj(Vec<(String, J)>),
        Arr(Vec<J>),
    }

    impl J {
        fn get(&self, key: &str) -> Option<&J> {
            match self {
                J::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
                _ => None,
            }
        }

        fn as_str(&self) -> &str {
            match self {
                J::Str(s) => s.as_str(),
                other => panic!("expected string, got {other:?}"),
            }
        }

        fn as_int(&self) -> i64 {
            match self {
                J::Num(n) => *n,
                other => panic!("expected number, got {other:?}"),
            }
        }
    }

    struct P<'a> {
        b: &'a [u8],
        i: usize,
    }

    impl<'a> P<'a> {
        fn ws(&mut self) {
            while matches!(
                self.b.get(self.i),
                Some(&c) if c == b' ' || c == b'\t' || c == b'\n' || c == b'\r'
            ) {
                self.i += 1;
            }
        }

        fn peek(&self) -> Option<u8> {
            self.b.get(self.i).copied()
        }

        fn expect(&mut self, c: u8) -> Option<()> {
            if self.peek()? == c {
                self.i += 1;
                Some(())
            } else {
                None
            }
        }

        fn value(&mut self) -> Option<J> {
            self.ws();
            match *self.b.get(self.i)? {
                b'{' => self.object(),
                b'[' => self.array(),
                b'"' => Some(J::Str(self.string()?)),
                _ => self.number().map(J::Num),
            }
        }

        fn object(&mut self) -> Option<J> {
            self.expect(b'{')?;
            let mut out = Vec::new();
            self.ws();
            if self.peek() == Some(b'}') {
                self.i += 1;
                return Some(J::Obj(out));
            }
            loop {
                self.ws();
                let key = self.string()?;
                self.ws();
                self.expect(b':')?;
                let val = self.value()?;
                out.push((key, val));
                self.ws();
                match self.peek()? {
                    b',' => self.i += 1,
                    b'}' => {
                        self.i += 1;
                        break;
                    }
                    _ => return None,
                }
            }
            Some(J::Obj(out))
        }

        fn array(&mut self) -> Option<J> {
            self.expect(b'[')?;
            let mut out = Vec::new();
            self.ws();
            if self.peek() == Some(b']') {
                self.i += 1;
                return Some(J::Arr(out));
            }
            loop {
                let val = self.value()?;
                out.push(val);
                self.ws();
                match self.peek()? {
                    b',' => self.i += 1,
                    b']' => {
                        self.i += 1;
                        break;
                    }
                    _ => return None,
                }
            }
            Some(J::Arr(out))
        }

        fn string(&mut self) -> Option<String> {
            self.expect(b'"')?;
            let mut out = String::new();
            loop {
                let c = *self.b.get(self.i)?;
                self.i += 1;
                match c {
                    b'"' => break,
                    b'\\' => {
                        let e = *self.b.get(self.i)?;
                        self.i += 1;
                        let ch = match e {
                            b'"' => '"',
                            b'\\' => '\\',
                            b'/' => '/',
                            b'b' => '\u{0008}',
                            b'f' => '\u{000C}',
                            b'n' => '\n',
                            b'r' => '\r',
                            b't' => '\t',
                            b'u' => {
                                let mut code = 0u32;
                                for _ in 0..4 {
                                    let h = *self.b.get(self.i)?;
                                    self.i += 1;
                                    code = code * 16 + (h as char).to_digit(16)?;
                                }
                                char::from_u32(code)?
                            }
                            _ => return None,
                        };
                        out.push(ch);
                    }
                    // The vector files are ASCII; take raw bytes as-is.
                    _ => out.push(c as char),
                }
            }
            Some(out)
        }

        fn number(&mut self) -> Option<i64> {
            let start = self.i;
            while matches!(
                self.b.get(self.i),
                Some(&c) if c.is_ascii_digit() || matches!(c, b'-' | b'.' | b'e' | b'E')
            ) {
                self.i += 1;
            }
            let s = std::str::from_utf8(&self.b[start..self.i]).ok()?;
            if s.is_empty() {
                return None;
            }
            s.parse().ok()
        }
    }

    fn parse_json(text: &str) -> Option<J> {
        let mut p = P {
            b: text.as_bytes(),
            i: 0,
        };
        p.value()
    }

    fn hex_to_bytes(s: &str) -> Option<Vec<u8>> {
        let b = s.as_bytes();
        if !b.len().is_multiple_of(2) {
            return None;
        }
        let mut out = Vec::with_capacity(b.len() / 2);
        for c in b.chunks_exact(2) {
            let hi = (c[0] as char).to_digit(16)?;
            let lo = (c[1] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
        }
        Some(out)
    }

    fn load_merkle_vectors() -> J {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../test-vectors/merkle/mainnet_blocks.json");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        parse_json(&text).expect("mainnet_blocks.json must parse")
    }

    fn j_arr<'a>(v: Option<&'a J>, what: &str) -> &'a [J] {
        match v {
            Some(J::Arr(a)) => a,
            other => panic!("{what} is not an array: {other:?}"),
        }
    }

    /// Per block (P2-BO-3): the header decodes from `header_hex` to the
    /// recorded block hash and merkle root, and `merkle_root` over the
    /// txids recomputes the header's root — real mainnet data, not
    /// synthetic.
    #[test]
    fn mainnet_block_headers_reproduce_hash_and_merkle_root() {
        let doc = load_merkle_vectors();
        let blocks = j_arr(doc.get("blocks"), "blocks");
        assert_eq!(blocks.len(), 8, "the card pins eight selected blocks");
        for b in blocks {
            let height = b.get("height").expect("height").as_int();
            let hash = b.get("hash").expect("hash").as_str().to_owned();
            let merkleroot = b.get("merkleroot").expect("merkleroot").as_str();
            let header_hex = b.get("header_hex").expect("header_hex").as_str();
            let txids_j = j_arr(b.get("txids"), "txids");
            assert!(!txids_j.is_empty());

            let raw = hex_to_bytes(header_hex)
                .unwrap_or_else(|| panic!("height {height}: bad header hex"));
            assert_eq!(raw.len(), 80, "height {height}: header must be 80 bytes");
            let hdr = BlockHeader::decode(&mut Decoder::new(&raw))
                .unwrap_or_else(|e| panic!("height {height}: decode failed: {e}"));

            assert_eq!(hdr.hash().to_string(), hash, "height {height}");
            assert_eq!(hdr.merkle_root.to_string(), merkleroot, "height {height}");

            let txids: Vec<Hash256> = txids_j
                .iter()
                .map(|t| {
                    Hash256::from_display_hex(t.as_str())
                        .unwrap_or_else(|e| panic!("height {height}: bad txid: {e}"))
                })
                .collect();
            assert_eq!(merkle_root(&txids), hdr.merkle_root, "height {height}");
        }
    }

    /// P4-B1-F4 decision 7: the same eight mainnet blocks through
    /// `merkle_root_mutated` — every mined block passes Core's
    /// `CheckBlockHeader` (it rejects a mutated tree), so each recomputed
    /// root must equal the header's stored root AND report not-mutated.
    #[test]
    fn mainnet_blocks_recompute_root_and_are_not_mutated() {
        let doc = load_merkle_vectors();
        let blocks = j_arr(doc.get("blocks"), "blocks");
        assert_eq!(blocks.len(), 8, "the card pins eight selected blocks");
        for b in blocks {
            let height = b.get("height").expect("height").as_int();
            let merkleroot = b.get("merkleroot").expect("merkleroot").as_str();
            let txids_j = j_arr(b.get("txids"), "txids");
            let txids: Vec<Hash256> = txids_j
                .iter()
                .map(|t| {
                    Hash256::from_display_hex(t.as_str())
                        .unwrap_or_else(|e| panic!("height {height}: bad txid: {e}"))
                })
                .collect();
            let (root, mutated) = merkle_root_mutated(&txids);
            assert_eq!(
                root,
                Hash256::from_display_hex(merkleroot).expect("display merkleroot"),
                "height {height}"
            );
            assert!(
                !mutated,
                "height {height}: a mined block cannot carry a mutated tree"
            );
        }
    }

    /// Per proof (P2-BO-3): the bytes after the 80-byte embedded header
    /// decode as a PMT whose extraction reproduces the header root, the
    /// requested txids in order, and the block's tx count.
    #[test]
    fn mainnet_merkleblock_proofs_extract_matches_and_root() {
        let doc = load_merkle_vectors();
        let blocks = j_arr(doc.get("blocks"), "blocks");
        let mut n_proofs = 0;
        for b in blocks {
            let height = b.get("height").expect("height").as_int();
            let header_hex = b.get("header_hex").expect("header_hex").as_str();
            let txids_j = j_arr(b.get("txids"), "txids");
            let Some(proofs) = b.get("proofs") else {
                continue;
            };
            for p in j_arr(Some(proofs), "proofs") {
                n_proofs += 1;
                let proof_hex = p.get("proof_hex").expect("proof_hex").as_str();
                let matched_j = j_arr(p.get("matched"), "matched");

                let raw = hex_to_bytes(proof_hex)
                    .unwrap_or_else(|| panic!("height {height}: bad proof hex"));
                assert!(
                    raw.len() > 80,
                    "height {height}: proof shorter than header + PMT"
                );
                let header_raw = hex_to_bytes(header_hex)
                    .unwrap_or_else(|| panic!("height {height}: bad header hex"));
                assert_eq!(&raw[..80], &header_raw, "height {height}: embedded header");
                let hdr = BlockHeader::decode(&mut Decoder::new(&raw[..80]))
                    .unwrap_or_else(|e| panic!("height {height}: header decode failed: {e}"));

                let pmt = PartialMerkleTree::decode(&mut Decoder::new(&raw[80..]))
                    .unwrap_or_else(|e| panic!("height {height}: PMT decode failed: {e}"));
                assert_eq!(
                    pmt.n_transactions() as usize,
                    txids_j.len(),
                    "height {height}: described tx count"
                );

                let m = pmt
                    .extract_matches()
                    .unwrap_or_else(|e| panic!("height {height}: extraction failed: {e}"));
                assert_eq!(m.root, hdr.merkle_root, "height {height}: recomputed root");
                let got: Vec<String> = m.txids.iter().map(|t| t.to_string()).collect();
                let want: Vec<&str> = matched_j.iter().map(|t| t.as_str()).collect();
                assert_eq!(got, want, "height {height}: matched txids in order");
            }
        }
        assert_eq!(n_proofs, 6, "three blocks carry two proofs each");
    }
}
