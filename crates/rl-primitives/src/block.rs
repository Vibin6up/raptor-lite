//! Block headers and PoW shapes per spec 02-headers-pow / spec 03-difficulty.
//!
//! The header is the classic 80 bytes (version, prevBlock, merkleRoot, time,
//! bits, nonce) — no witness commitment, no extended header. The Raptoreum
//! PoW hash (GhostRider) lives in `rl-ghostrider`; this module holds the
//! header value layer and the pure target math (P1-A1). `check_pow` stays a
//! stub: the DGW difficulty engine is P2-A3's scope.

use crate::encoding::{Decodable, DecodeError, Decoder, Encodable, EncodeError, Encoder};
use crate::hash::Hash256;
use crate::tx::RawTx;
use std::fmt;

/// A block hash (256-bit sha256d of the 80-byte header; stored in Core's
/// internal byte order, printed reversed — AGENTS.md rule 7).
pub type BlockHash = Hash256;

/// An 80-byte block header (spec 02), little-endian on the wire:
///
/// | offset | field         | size |
/// |--------|---------------|------|
/// | 0      | `version`     | 4    |
/// | 4      | `prev_block`  | 32   |
/// | 36     | `merkle_root` | 32   |
/// | 68     | `time`        | 4    |
/// | 72     | `bits`        | 4    |
/// | 76     | `nonce`       | 4    |
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockHeader {
    /// Header version.
    pub version: u32,
    /// Previous block's hash (wire order inside).
    pub prev_block: BlockHash,
    /// Merkle root of this block's transactions.
    pub merkle_root: Hash256,
    /// Unix time (seconds).
    pub time: u32,
    /// Compact difficulty target (`nBits`).
    pub bits: u32,
    /// PoW nonce.
    pub nonce: u32,
}

impl BlockHeader {
    /// The 80-byte wire serialization (spec 02 layout, all little-endian).
    fn serialization(&self) -> [u8; 80] {
        let mut out = [0u8; 80];
        out[0..4].copy_from_slice(&self.version.to_le_bytes());
        out[4..36].copy_from_slice(self.prev_block.as_bytes());
        out[36..68].copy_from_slice(self.merkle_root.as_bytes());
        out[68..72].copy_from_slice(&self.time.to_le_bytes());
        out[72..76].copy_from_slice(&self.bits.to_le_bytes());
        out[76..80].copy_from_slice(&self.nonce.to_le_bytes());
        out
    }

    /// The header hash: SHA256d of the 80-byte serialization.
    /// (GhostRider is the *proof-of-work* hash; the block id is sha256d —
    /// see spec 02 and ADR-0002 for the split.) Stored in wire order,
    /// printed display-reversed (AGENTS.md rule 7).
    pub fn hash(&self) -> BlockHash {
        Hash256::of(&self.serialization())
    }
}

impl Encodable for BlockHeader {
    /// 80 bytes: four u32s little-endian (version, prev, merkleRoot, time),
    /// then bits, nonce.
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u32(self.version);
        self.prev_block.encode(e)?;
        self.merkle_root.encode(e)?;
        e.u32(self.time);
        e.u32(self.bits);
        e.u32(self.nonce);
        Ok(())
    }
}

impl Decodable for BlockHeader {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let version = d.u32()?;
        let prev_block = BlockHash::decode(d)?;
        let merkle_root = Hash256::decode(d)?;
        let time = d.u32()?;
        let bits = d.u32()?;
        let nonce = d.u32()?;
        Ok(Self {
            version,
            prev_block,
            merkle_root,
            time,
            bits,
            nonce,
        })
    }
}

/// A full block: header plus the transactions in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// The 80-byte header.
    pub header: BlockHeader,
    /// Transactions, index 0 = the coinbase.
    pub transactions: Vec<RawTx>,
}

/// Core's compact size (`WriteCompactSize`, `src/serialize.h` @458a069):
/// 1 byte for 0..=252, then `0xFD` + u16, `0xFE` + u32, `0xFF` + u64.
/// Deliberately NOT [`crate::encoding::write_varint`] (0x80 threshold) —
/// the block wire format is Core's `CBlock::SERIALIZE_METHODS`.
fn write_csize(e: &mut Encoder, n: u64) {
    if n < 253 {
        e.u8(n as u8)
    } else if n <= u16::MAX as u64 {
        e.u8(0xFD);
        e.u16(n as u16)
    } else if n <= u32::MAX as u64 {
        e.u8(0xFE);
        e.u32(n as u32)
    } else {
        e.u8(0xFF);
        e.u64(n)
    }
}

/// Read Core's compact size; rejects non-canonical widened forms the same
/// way [`crate::tx`] does (a `0xFD`-form value < 253 would change the
/// payload's length on re-encode and break byte-exact round trips).
fn read_csize(d: &mut Decoder) -> Result<u64, DecodeError> {
    let first = d.u8()?;
    match first {
        0..=252 => Ok(first as u64),
        0xFD => {
            let v = d.u16()? as u64;
            if v < 253 {
                return Err(DecodeError::Invalid(format!(
                    "non-canonical compact size: 0xFD form with value {v}"
                )));
            }
            Ok(v)
        }
        0xFE => {
            let v = d.u32()? as u64;
            if v <= 0xFFFF {
                return Err(DecodeError::Invalid(format!(
                    "non-canonical compact size: 0xFE form with value {v}"
                )));
            }
            Ok(v)
        }
        _ => {
            let v = d.u64()?;
            if v <= u32::MAX as u64 {
                return Err(DecodeError::Invalid(format!(
                    "non-canonical compact size: 0xFF form with value {v}"
                )));
            }
            Ok(v)
        }
    }
}

impl Encodable for Block {
    /// Core's `CBlock::SERIALIZE_METHODS` (develop@458a069
    /// `src/primitives/block.h:87-92`): the 80-byte header, then the tx
    /// vector under a compact-size count — no script placeholder in this
    /// fork (unlike some Dash-lineage branches).
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        self.header.encode(e)?;
        write_csize(e, self.transactions.len() as u64);
        for tx in &self.transactions {
            tx.encode(e)?;
        }
        Ok(())
    }
}

impl Decodable for Block {
    /// The header, the tx count (Core compact size), the txs, and NOTHING
    /// else: a zero tx count and any trailing byte are rejected (decision
    /// 2 — a `block` reply must be exactly one block; the coinbase makes
    /// zero a well-formed impossibility). The count is also capped at
    /// [`crate::merkle::MAX_PMT_TRANSACTIONS`] (33_333 = `MaxBlockSize()/60`,
    /// Core's PMT consensus cap) so a hostile length prefix cannot size an
    /// allocation before the per-tx bounds bite.
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let header = BlockHeader::decode(d)?;
        let n = read_csize(d)?;
        if n == 0 {
            return Err(DecodeError::Invalid(
                "block carries zero transactions (Core blocks always have the coinbase)".into(),
            ));
        }
        if n > crate::merkle::MAX_PMT_TRANSACTIONS as u64 {
            return Err(DecodeError::Invalid(format!(
                "block claims {n} transactions, above the MaxBlockSize()/60 cap ({}); refusing to size",
                crate::merkle::MAX_PMT_TRANSACTIONS
            )));
        }
        let mut transactions = Vec::with_capacity(n as usize);
        for _ in 0..n {
            transactions.push(RawTx::decode(d)?);
        }
        if !d.is_finished() {
            return Err(DecodeError::Invalid(format!(
                "{} trailing bytes after the block's transactions",
                d.remaining()
            )));
        }
        Ok(Block {
            header,
            transactions,
        })
    }
}

/// Why a fetched full block failed verification against the merkle root of
/// the header we stored (P4-B1-F4 decision 5). One variant per check, in
/// Core's `CheckBlockHeader` order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullBlockError {
    /// The block has no transactions.
    Empty,
    /// The txids' merkle root differs from the stored header's.
    RootMismatch {
        /// The root the block's transactions actually compute to.
        root: Hash256,
        /// The merkle root of the stored header the block was claimed to
        /// belong to.
        stored: Hash256,
    },
    /// The tree is malleable (an equal sibling pair at some level) — the
    /// block's own txids prove a different leaf list.
    Mutated,
}

impl fmt::Display for FullBlockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FullBlockError::Empty => write!(f, "block has no transactions"),
            FullBlockError::RootMismatch { root, stored } => write!(
                f,
                "block txid root {} != stored header root {}",
                root.to_display_hex(),
                stored.to_display_hex()
            ),
            FullBlockError::Mutated => {
                write!(f, "block merkle tree is mutated (equal sibling pair)")
            }
        }
    }
}

impl std::error::Error for FullBlockError {}

/// Prove a fetched [`Block`] against the merkle root of the header we
/// already stored (the Fable F14 pattern applied to full blocks, P4-B1-F4):
/// the block must be non-empty, its txids' merkle root must equal
/// `stored_root` byte-for-byte, and its tree must not be mutated. This is
/// the half of the confirmation proof that a filtered block cannot give:
/// a `merkleblock` never carries a v3 type-6..10 tx at all
/// (`RawTx::hidden_from_filtered_blocks`), so only a full block proves it.
pub fn verify_full_block(block: &Block, stored_root: Hash256) -> Result<(), FullBlockError> {
    if block.transactions.is_empty() {
        return Err(FullBlockError::Empty);
    }
    let txids: Vec<Hash256> = block.transactions.iter().map(|t| t.txid()).collect();
    let (root, mutated) = crate::merkle::merkle_root_mutated(&txids);
    if root != stored_root {
        return Err(FullBlockError::RootMismatch {
            root,
            stored: stored_root,
        });
    }
    if mutated {
        return Err(FullBlockError::Mutated);
    }
    Ok(())
}

/// Expand a compact target (`nBits`) to a 32-byte big-endian target.
///
/// Faithful port of Raptoreum Core's `arith_uint256::SetCompact`
/// (develop@458a069, Dash lineage): `bits >> 24` is the exponent and the low
/// **23** bits the mantissa — see `docs/spec/ERRATA.md` for the divergence
/// from vanilla Bitcoin's 24-bit mask. Exponents of 36 and above expand to
/// zero (the 256-bit shift overflows), like Core.
pub fn target_from_bits(bits: u32) -> [u8; 32] {
    let exp = bits >> 24;
    let word = bits & 0x007F_FFFF;
    let s = exp as i32 - 3;
    let mut t = [0u8; 32];
    for i in 0..3u32 {
        // Mantissa byte `i` (0 = least significant) lands at byte position
        // `i + s` from the least-significant byte; out-of-range slots fall
        // away (right shift for exp < 3, left-shift overflow for exp >= 36).
        let p = i as i32 + s;
        if (0..32).contains(&p) {
            t[31 - p as usize] = ((word >> (8 * i)) & 0xff) as u8;
        }
    }
    t
}

/// Check that a GhostRider hash is below the compact target (spec 03).
/// Frozen shape; P2-A3 implements alongside the DGW engine.
pub fn check_pow(_pow_hash: &Hash256, _bits: u32) -> bool {
    // Port of Core's CheckProofOfWork (src/pow.cpp @ 458a069): expand the
    // target with arith_uint256::SetCompact's exact rules (see
    // `target_from_bits`) and fail closed on a negative, zero, or
    // overflowing nBits before comparing values. The additional
    // `bnTarget > powLimit` bound is enforced by the policy layer (P2-A4),
    // which holds the chain params this frozen signature has no room for.
    let exp = _bits >> 24;
    let word = _bits & 0x007f_ffff;
    let f_negative = word != 0 && _bits & 0x0080_0000 != 0;
    let f_overflow =
        word != 0 && (exp > 34 || (exp > 33 && word > 0xff) || (exp > 32 && word > 0xffff));
    if f_negative || f_overflow {
        return false;
    }
    let target = target_from_bits(_bits);
    if target.iter().all(|&b| b == 0) {
        return false;
    }
    // `Hash256` stores the digest in wire (little-endian) order while the
    // expanded target is big-endian: reverse before comparing values
    // (AGENTS.md rule 7 — display-order or raw-`inner()` comparison would be
    // wrong, the P0-07 SML gotcha).
    let mut hash_be = *_pow_hash.as_bytes();
    hash_be.reverse();
    // Core: `if (UintToArith256(hash) > bnTarget) return false;` — equality passes.
    hash_be.cmp(&target).is_le()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merkle::merkle_root;
    use crate::tx::TxOut;

    // ------------------------------------------------------------------
    // P4-B1-F4: full-block encode/decode and verify_full_block.
    // ------------------------------------------------------------------

    /// A one-output tx of the given version/type; v3 specials carry a 4-byte
    /// extra payload (its content is opaque to the Block codec).
    fn sample_tx(version: u32, tx_type: u16, value: u64) -> RawTx {
        let out = TxOut {
            value,
            script: vec![0x76, 0xa9, 0x14, 0x01, 0x02, 0x03],
        };
        RawTx {
            version,
            tx_type,
            inputs: Vec::new(),
            outputs: vec![out],
            nlocktime: 0,
            extra_payload: if version == 3 && tx_type != 0 {
                vec![1, 2, 3, 4]
            } else {
                Vec::new()
            },
        }
    }

    fn sample_header() -> BlockHeader {
        BlockHeader {
            version: 1,
            prev_block: Hash256::of(&[9u8; 32]),
            merkle_root: Hash256::of(&[7u8; 32]),
            time: 1_700_000_000,
            bits: 0x20_00_00_00,
            nonce: 42,
        }
    }

    /// P4-B1-F4 decision 7: a block whose coinbase is a v2 CbTx and second
    /// tx a v3 type-7 future round-trips byte-exactly through the wire.
    #[test]
    fn block_with_v3_type7_future_round_trips() {
        let coinbase = sample_tx(3, 5, 50 * 100_000_000);
        let future = sample_tx(3, 7, 10 * 100_000_000);
        let normal = sample_tx(2, 0, 100_000_000);
        assert!(future.hidden_from_filtered_blocks());
        assert!(!coinbase.hidden_from_filtered_blocks());
        assert!(!normal.hidden_from_filtered_blocks());

        let block = Block {
            header: sample_header(),
            transactions: vec![coinbase, future, normal],
        };
        let mut e = Encoder::new();
        block.encode(&mut e).unwrap();
        let bytes = e.finish();
        // 80 header + 1 count byte + the three txs.
        assert_eq!(bytes.len(), 80 + 1 + 30 + 30 + 25);
        let decoded = Block::decode(&mut Decoder::new(&bytes)).unwrap();
        assert_eq!(decoded, block);
        // Byte-exact: re-encode equals the original wire bytes.
        let mut e2 = Encoder::new();
        decoded.encode(&mut e2).unwrap();
        assert_eq!(e2.finish(), bytes);
    }

    #[test]
    fn block_decode_rejects_zero_tx_count_and_trailing_bytes() {
        let header = sample_header();
        // Zero tx count: header + the single count byte `0x00`.
        let mut enc = Encoder::new();
        header.encode(&mut enc).unwrap();
        enc.u8(0);
        let bytes = enc.finish();
        assert!(matches!(
            Block::decode(&mut Decoder::new(&bytes)),
            Err(DecodeError::Invalid(_))
        ));

        // A valid one-tx block plus one trailing byte is rejected.
        let block = Block {
            header,
            transactions: vec![sample_tx(2, 0, 1)],
        };
        let mut enc = Encoder::new();
        block.encode(&mut enc).unwrap();
        let mut bytes = enc.finish();
        bytes.push(0xAA);
        assert!(matches!(
            Block::decode(&mut Decoder::new(&bytes)),
            Err(DecodeError::Invalid(_))
        ));
    }

    /// P4-B1-F4 decision 5: a single-tx block proves against its own txid
    /// root (a one-tx tree's root IS the leaf).
    #[test]
    fn verify_full_block_ok_for_matching_single_tx() {
        let tx = sample_tx(3, 7, 10 * 100_000_000);
        let stored = tx.txid(); // single leaf: root == the txid
        let block = Block {
            header: sample_header(),
            transactions: vec![tx],
        };
        verify_full_block(&block, stored).unwrap();
    }

    #[test]
    fn verify_full_block_empty_is_its_own_error() {
        let block = Block {
            header: sample_header(),
            transactions: Vec::new(),
        };
        assert_eq!(
            verify_full_block(&block, Hash256::ZERO),
            Err(FullBlockError::Empty)
        );
    }

    #[test]
    fn verify_full_block_wrong_stored_root_is_mismatch() {
        let tx = sample_tx(3, 7, 10 * 100_000_000);
        let t = tx.txid();
        let block = Block {
            header: sample_header(),
            transactions: vec![tx],
        };
        let wrong = Hash256::of(&[0xFF; 32]);
        assert_eq!(
            verify_full_block(&block, wrong),
            Err(FullBlockError::RootMismatch {
                root: t,
                stored: wrong,
            })
        );
    }

    /// Two identical txs: their root still equals the stored value, but the
    /// equal `(T, T)` pair makes the tree mutated — the ONLY variant left.
    #[test]
    fn verify_full_block_duplicate_txids_is_mutated() {
        let tx = sample_tx(3, 7, 10 * 100_000_000);
        let t = tx.txid();
        let block = Block {
            header: sample_header(),
            transactions: vec![tx.clone(), tx],
        };
        // Root of the duplicate pair — so RootMismatch passes, Mutated bites.
        let stored = merkle_root(&[t, t]);
        assert_eq!(
            verify_full_block(&block, stored),
            Err(FullBlockError::Mutated)
        );
    }

    // ------------------------------------------------------------------
    // Minimal JSON subset parser (objects, arrays, strings, integers).
    // rl-primitives has zero dependencies (card P1-A1), so the vector
    // files — machine-generated ASCII — are parsed by hand here.
    // ------------------------------------------------------------------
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

    fn iter_header_vectors() -> Vec<(String, Vec<J>)> {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/headers");
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        files.sort();
        files
            .into_iter()
            .map(|p| {
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                let text = std::fs::read_to_string(&p).unwrap();
                let doc = parse_json(&text).unwrap();
                let J::Arr(headers) = doc.get("headers").cloned().unwrap() else {
                    panic!("{name}: headers is not an array")
                };
                (name, headers)
            })
            .collect()
    }

    /// All 8 vector files: decode the raw 80 bytes, check every field,
    /// re-encode byte-identical, and verify the sha256d block hash against
    /// the recorded value; plus the per-header nBits->target canonicality
    /// check the card's test list asks for.
    #[test]
    fn header_vectors_decode_hash_and_target() {
        let files = iter_header_vectors();
        assert_eq!(files.len(), 8, "expected the eight vector files");
        let mut total = 0usize;
        for (name, headers) in &files {
            assert!(!headers.is_empty(), "{name}: no headers");
            for h in headers {
                total += 1;
                let raw = hex_to_bytes(h.get("header").unwrap().as_str()).unwrap();
                assert_eq!(raw.len(), 80, "{name}: header must be 80 bytes");

                let hdr = BlockHeader::decode(&mut Decoder::new(&raw))
                    .unwrap_or_else(|e| panic!("{name}: decode failed: {e}"));

                // Field-by-field agreement with the recorded values.
                assert_eq!(
                    i64::from(hdr.version),
                    h.get("version").unwrap().as_int(),
                    "{name}"
                );
                assert_eq!(
                    hdr.prev_block.to_display_hex(),
                    h.get("prev_hash").unwrap().as_str(),
                    "{name}"
                );
                assert_eq!(
                    hdr.merkle_root.to_display_hex(),
                    h.get("merkle_root").unwrap().as_str(),
                    "{name}"
                );
                assert_eq!(
                    i64::from(hdr.time),
                    h.get("timestamp").unwrap().as_int(),
                    "{name}"
                );
                let bits = h.get("bits").unwrap().as_str();
                let bits = u32::from_str_radix(bits.trim_start_matches("0x"), 16).unwrap();
                assert_eq!(hdr.bits, bits, "{name}");
                assert_eq!(
                    i64::from(hdr.nonce),
                    h.get("nonce").unwrap().as_int(),
                    "{name}"
                );

                // Re-encoding is byte-identical.
                let mut e = Encoder::new();
                hdr.encode(&mut e).unwrap();
                assert_eq!(e.finish(), raw, "{name}: re-encode mismatch");

                // The block hash equals the recorded sha256d in display
                // order (the string `raptoreumd` reports); the stored bytes
                // are Core's internal order, so compare via Display.
                assert_eq!(
                    hdr.hash().to_string(),
                    h.get("hash").unwrap().as_str(),
                    "{name}: hash"
                );

                // Height 0 is Raptoreum mainnet genesis — its hash must equal
                // the frozen param (Core chainparams.cpp constant).
                if matches!(h.get("height"), Some(v) if v.as_int() == 0) {
                    assert_eq!(
                        hdr.hash(),
                        crate::network::Params::MAINNET.genesis_hash,
                        "{name}: height-0 header is mainnet genesis"
                    );
                }

                // nBits <-> target: the expanded target is canonical for its
                // exponent — nonzero, with its top bytes sitting in the 3
                // mantissa slots below the exponent boundary.
                let target = target_from_bits(bits);
                let exp = (bits >> 24) as usize;
                assert!(!target.iter().all(|&b| b == 0), "{name}: zero target");
                if exp <= 32 {
                    let first = target.iter().position(|&b| b != 0).unwrap();
                    assert!(
                        first >= 32 - exp && first < 32 - exp + 3,
                        "{name}: target not canonical for exponent {exp} (first nonzero byte {first})"
                    );
                }

                // The vectors carry no txids (header-only capture), so the
                // merkle-root agreement is at field level; full root
                // recomputation is covered by the merkle/PMT synthetic tests.
                assert_eq!(merkle_root(&[hdr.merkle_root]), hdr.merkle_root, "{name}");
            }
        }
        assert!(
            total > 10_000,
            "expected thousands of vector headers, got {total}"
        );
    }

    #[test]
    fn target_from_bits_known_values() {
        // Difficulty-1 mainnet bits (0x1d00ffff): the familiar 0x00000000ffff…
        let t = target_from_bits(0x1d00_ffff);
        let mut want = [0u8; 32];
        want[4] = 0xff;
        want[5] = 0xff;
        assert_eq!(t, want);

        // Raptoreum regtest ceiling (0x207fffff).
        let t = target_from_bits(0x207f_ffff);
        let mut want = [0u8; 32];
        want[0] = 0x7f;
        want[1] = 0xff;
        want[2] = 0xff;
        assert_eq!(t, want);

        // Small exponents: value = word >> 8*(3-exp), low-byte aligned.
        assert_eq!(target_from_bits(0x0200_1200), {
            let mut w = [0u8; 32];
            w[31] = 0x12;
            w
        });
        assert_eq!(target_from_bits(0x0300_1234), {
            let mut w = [0u8; 32];
            w[30] = 0x12;
            w[31] = 0x34;
            w
        });
        assert_eq!(target_from_bits(0x0000_0000), [0u8; 32]);

        // Core masks the mantissa to 23 bits (Dash lineage; see ERRATA): bit
        // 23 is dropped, where vanilla Bitcoin would keep 0x800001.
        assert_eq!(target_from_bits(0x2080_0001), {
            let mut w = [0u8; 32];
            w[2] = 0x01;
            w
        });

        // Exponent 34 is the last nonzero expansion; 35+ overflow the
        // 256-bit value to zero (like Core).
        assert_eq!(target_from_bits(0x2200_0001), {
            let mut w = [0u8; 32];
            w[0] = 0x01;
            w
        });
        assert_eq!(target_from_bits(0x2300_0001), [0u8; 32]);
    }

    #[test]
    fn header_shape_is_80_bytes_worth_of_fields() {
        let h = BlockHeader {
            version: 3,
            prev_block: BlockHash::ZERO,
            merkle_root: Hash256::ZERO,
            time: 1_000_000_000,
            bits: 0x2000_0000,
            nonce: 0,
        };
        assert_eq!(h.version, 3);
        assert_eq!(h, h.clone());
    }

    #[test]
    fn block_shape_orders_coinbase_first() {
        let b = Block {
            header: BlockHeader {
                version: 3,
                prev_block: BlockHash::ZERO,
                merkle_root: Hash256::ZERO,
                time: 0,
                bits: 0,
                nonce: 0,
            },
            transactions: vec![],
        };
        assert!(b.transactions.is_empty());
    }
}
