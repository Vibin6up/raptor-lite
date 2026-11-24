//! Signature hashing per spec 04: legacy Bitcoin sighash (no FORKID) with
//! the Raptoreum twist that **v3 special txs fold `vExtraPayload` into the
//! hash** (`src/script/interpreter.cpp:1371–1386`).
//!
//! Policy: low-S and strict DER are enforced by [`crate::ecdsa`] (P1-B3);
//! minimal data push, CLEANSTACK, NULLFAIL and DIP0020 opcodes are
//! interpreter-level policy (P2). This module provides the flag constants
//! and the sighash entry point, implemented in P1-B3 against the Core
//! reference (develop@458a069) with vectors in `test-vectors/sighash/`.

use crate::encoding::write_varint;
use crate::hash::Hash256;
use crate::tx::RawTx;

/// Sighash flag bits (legacy semantics, spec 04).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SighashFlags(u32);

impl std::ops::BitOr for SighashFlags {
    /// Combine two flag sets (e.g. `SINGLE | ANYONECANPAY`).
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl SighashFlags {
    /// Sign all outputs (the default for normal spends).
    pub const ALL: Self = Self(0x00);
    /// No output constraints (OP_0).
    pub const NONE: Self = Self(0x01);
    /// Only the output at `input_index` (OP_1); `OP_0xFFFFFFFF` when
    /// `input_index == outputs.len()`.
    pub const SINGLE: Self = Self(0x02);
    /// Ignore other inputs (OR-ed with the above).
    pub const ANYONECANPAY: Self = Self(0x80);

    /// Build a flag set from a raw **wire** hashtype (Core `script.h`:
    /// `SIGHASH_ALL=1`, `SIGHASH_NONE=2`, `SIGHASH_SINGLE=3`,
    /// `SIGHASH_ANYONECANPAY=0x80`) into this type's internal encoding
    /// (frozen constants: ALL=0, NONE=1, SINGLE=2, ANYONECANPAY=0x80).
    /// The frozen constants are an ordinal encoding; `legacy_sighash`
    /// translates back to Core's wire numerics in the preimage tail.
    /// Bits above 0xFF are ignored (Core masks with 0xff before use).
    pub const fn from_bits(bits: u32) -> Self {
        let base = match bits & 0x1F {
            0x01 => 0x00, // SIGHASH_ALL
            0x02 => 0x01, // SIGHASH_NONE
            0x03 => 0x02, // SIGHASH_SINGLE
            _ => 0x00,    // SIGHASH_DEFAULT (0): unused by RTM; ALL path
        };
        let acp = if bits & 0x80 != 0 { 0x80 } else { 0 };
        Self(base | acp)
    }

    /// Whether this flag set contains `other`.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// The raw flag bits.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Core's **wire** hashtype for this internal encoding. The frozen
    /// constants are ordinals (ALL=0, NONE=1, SINGLE=2); Core serializes
    /// `SIGHASH_ALL=1`, `SIGHASH_NONE=2`, `SIGHASH_SINGLE=3` (plus
    /// `SIGHASH_ANYONECANPAY=0x80`) in the preimage tail and in the
    /// scriptSig. `legacy_sighash` appends this value, never `bits()`.
    pub const fn wire_hashtype(self) -> u32 {
        let base = match self.0 & 0x1F {
            0x01 => 0x02, // NONE
            0x02 => 0x03, // SINGLE
            _ => 0x01,    // ALL (and anything unrecognized → ALL)
        };
        if self.0 & 0x80 != 0 {
            base | 0x80
        } else {
            base
        }
    }
}

/// Compute the sighash for `input_index` of `tx` (spec 04):
///
/// - `prev_scripts[i]` is the scriptPubKey of the input `i` spends
///   (substituted into position `input_index`);
/// - the serialized tx is the spec 04 layout with the signed input's
///   `scriptSig` emptied (its scriptPubKey, `scriptCode`, substituted in
///   place of it) and other inputs' `nSequence` cleared under
///   NONE/SINGLE. `nLockTime` is **always the real locktime** — the Raptoreum
///   fork does NOT zero it under NONE/SINGLE, unlike upstream Bitcoin
///   (develop@458a069 `interpreter.cpp` `CTransactionSignatureSerializer`);
/// - for v3 special txs (`version == 3 && nType != 0`) the
///   `vExtraPayload` is included in the hashed serialization;
/// - the digest is `SHA256d(preimage ‖ 4-byte little-endian wire hashtype)`
///   (Core numerics: ALL=1, NONE=2, SINGLE=3 — the frozen `SighashFlags`
///   constants are an internal ordinal encoding, mapped via
///   `SighashFlags::wire_hashtype`);
/// - the degenerate `SINGLE` case (`input_index >= outputs.len()`) returns
///   the constant `one` (Core: `uint256S("00…01")`), checked before
///   serialization.
///
/// **ECDSA digest byte order:** the returned `Hash256` stores Core's
/// internal (wire) bytes — the natural SHA256d digest — per AGENTS.md rule
/// 7. Core feeds exactly that storage to
/// `secp256k1_ecdsa_sign`/`verify` (`hash.begin()` in `CKey::Sign`,
/// `src/key.cpp`), so callers pass `Hash256::as_bytes()` to
/// [`crate::ecdsa::sign`] / [`crate::ecdsa::verify`] directly — no reversal
/// anywhere (recorded test-vector sighashes are display strings; compare
/// with `to_string()`).
///
/// `input_index` must index an input of `tx` (precondition, as in Core's
/// `assert(nIn < txTo.vin.size())`).
///
/// P1-B3: implemented; vectors in `test-vectors/sighash/` re-sign
/// byte-identical to `raptoreumd` (Core, develop@458a069).
pub fn legacy_sighash(
    tx: &RawTx,
    input_index: usize,
    prev_scripts: &[&[u8]],
    flags: SighashFlags,
) -> Hash256 {
    assert!(
        input_index < tx.inputs.len(),
        "input_index {input_index} out of range ({} inputs)",
        tx.inputs.len()
    );
    assert!(
        prev_scripts.len() >= tx.inputs.len(),
        "prev_scripts must carry every input's scriptPubKey ({} needed, {} given)",
        tx.inputs.len(),
        prev_scripts.len()
    );
    let flags_raw = flags.bits();
    // Core checks the degenerate SINGLE case before serializing.
    if (flags_raw & 0x1F) == SighashFlags::SINGLE.bits() && input_index >= tx.outputs.len() {
        return ONE;
    }
    let mut buf: Vec<u8> = Vec::with_capacity(256);
    write_preimage(&mut buf, tx, input_index, prev_scripts, flags_raw);
    // `ss << txTmp << nHashType; return ss.GetHash();` — the 4-byte
    // little-endian **wire** hashtype (Core numerics: ALL=1, NONE=2,
    // SINGLE=3, +0x80) is part of the serialized stream before the
    // double-SHA256. The frozen constants are ordinals, so this must be
    // the mapped value, never `flags_raw`.
    buf.extend_from_slice(&flags.wire_hashtype().to_le_bytes());
    Hash256::of(&buf)
}

/// Core's degenerate-SINGLE return value: `uint256S("00…0001")` = the number
/// 1, whose wire/stored bytes are `[0x01, 0x00, …, 0x00]`.
pub const ONE: Hash256 = Hash256::from_stored([
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
]);

/// OP_CODESEPARATOR (171) — stripped from `scriptCode` per Core's
/// `SerializeScriptCode` (opcode-level, not byte-level). Core 458a069
/// `script.h`: `OP_CODESEPARATOR = 0xab`; 0x61 is `OP_NOP`, which stays.
const OP_CODESEPARATOR: u8 = 0xAB;

/// The `CTransactionSignatureSerializer` preimage (everything up to and
/// including the optional `vExtraPayload`, before the hashtype append).
fn write_preimage(
    buf: &mut Vec<u8>,
    tx: &RawTx,
    n_in: usize,
    prev_scripts: &[&[u8]],
    flags_raw: u32,
) {
    let acp = flags_raw & SighashFlags::ANYONECANPAY.bits() != 0;
    let single = (flags_raw & 0x1F) == SighashFlags::SINGLE.bits();
    let none = (flags_raw & 0x1F) == SighashFlags::NONE.bits();

    // nVersion | (nType << 16), little-endian.
    buf.extend_from_slice(&tx.n32bit_version().to_le_bytes());

    // vin: ACP collapses the count to 1 (only the signed input).
    let n_inputs = if acp { 1 } else { tx.inputs.len() };
    write_varint(n_inputs as u64, buf);
    for i in 0..n_inputs {
        let j = if acp { n_in } else { i };
        let input = &tx.inputs[j];
        // prevout: 32-byte txid (stored bytes) + u32 vout.
        buf.extend_from_slice(input.prev_out.txid.as_bytes());
        buf.extend_from_slice(&input.prev_out.vout.to_le_bytes());
        // script: the signed input carries its scriptCode (separators
        // stripped); every other input is blanked to an empty script.
        // `j` stays in range by the entry preconditions above.
        if j != n_in {
            buf.push(0x00);
        } else {
            write_script_code(buf, prev_scripts[j]);
        }
        // nSequence: others are 0 under NONE/SINGLE ("let the others update
        // at will"); the signed input and ALL/NONE-only cases keep theirs.
        if j != n_in && (single || none) {
            buf.extend_from_slice(&0u32.to_le_bytes());
        } else {
            buf.extend_from_slice(&input.sequence.to_le_bytes());
        }
    }

    // vout: NONE → 0; SINGLE → nIn + 1 (foreign indices blank); ALL → all.
    let n_outputs = if none {
        0
    } else if single {
        n_in + 1
    } else {
        tx.outputs.len()
    };
    write_varint(n_outputs as u64, buf);
    for k in 0..n_outputs {
        if single && k != n_in {
            // blanked output: Core serializes a DEFAULT `CTxOut()` whose
            // `SetNull` leaves `nValue = -1` (primitives/transaction.h:150),
            // so the value bytes are ff×8 — NOT zero — plus an empty script.
            buf.extend_from_slice(&u64::MAX.to_le_bytes());
            buf.push(0x00);
        } else {
            let out = &tx.outputs[k];
            buf.extend_from_slice(&out.value.to_le_bytes());
            write_varint(out.script.len() as u64, buf);
            buf.extend_from_slice(&out.script);
        }
    }

    // nLockTime — the REAL locktime, always (RTM fork deviation from
    // upstream Bitcoin, which zeroed it under NONE/SINGLE).
    buf.extend_from_slice(&tx.nlocktime.to_le_bytes());

    // v3 special txs fold vExtraPayload into the signed serialization.
    if tx.version == 3 && tx.tx_type != 0 {
        write_varint(tx.extra_payload.len() as u64, buf);
        buf.extend_from_slice(&tx.extra_payload);
    }
}

/// `SerializeScriptCode`: write the script's length (minus separator bytes),
/// then the script with every OP_CODESEPARATOR byte removed. Separator
/// detection is opcode-level (a 0xAB inside push data is data, not a
/// separator) — mirrors Core's `GetOp` walk.
fn write_script_code(buf: &mut Vec<u8>, script: &[u8]) {
    let mut n_sep = 0usize;
    let mut pos = 0usize;
    while pos < script.len() {
        let (op, next) = next_opcode(script, pos);
        if op == OP_CODESEPARATOR {
            n_sep += 1;
        }
        pos = next;
    }
    write_varint((script.len() - n_sep) as u64, buf);
    let mut seg_start = 0usize;
    pos = 0;
    while pos < script.len() {
        let (op, next) = next_opcode(script, pos);
        if op == OP_CODESEPARATOR {
            buf.extend_from_slice(&script[seg_start..pos]);
            seg_start = next;
        }
        pos = next;
    }
    buf.extend_from_slice(&script[seg_start..]);
}

/// One `GetOp` step: returns `(opcode, next_pos)`. A pushdata descriptor that
/// runs past the end of the script clamps `next_pos` to the end (defensive;
/// well-formed scripts never hit this).
fn next_opcode(script: &[u8], pos: usize) -> (u8, usize) {
    let op = script[pos];
    let next = match op {
        0x00..=0x4B => pos + 1 + op as usize,
        0x4C => {
            // OP_PUSHDATA1
            let len = script.get(pos + 1).copied().unwrap_or(0) as usize;
            pos + 2 + len
        }
        0x4D => {
            // OP_PUSHDATA2
            let b0 = script.get(pos + 1).copied().unwrap_or(0);
            let b1 = script.get(pos + 2).copied().unwrap_or(0);
            let len = u16::from_le_bytes([b0, b1]) as usize;
            pos + 3 + len
        }
        0x4E => {
            // OP_PUSHDATA4
            let b0 = script.get(pos + 1).copied().unwrap_or(0);
            let b1 = script.get(pos + 2).copied().unwrap_or(0);
            let b2 = script.get(pos + 3).copied().unwrap_or(0);
            let b3 = script.get(pos + 4).copied().unwrap_or(0);
            let len = u32::from_le_bytes([b0, b1, b2, b3]) as usize;
            pos + 5 + len
        }
        _ => pos + 1,
    };
    (op, next.min(script.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tx::{OutPoint, TxIn, TxOut};

    #[test]
    fn flag_constants_and_contains() {
        assert_eq!(SighashFlags::ALL.bits(), 0);
        assert_eq!(SighashFlags::NONE.bits(), 1);
        assert_eq!(SighashFlags::SINGLE.bits(), 2);
        assert_eq!(SighashFlags::ANYONECANPAY.bits(), 0x80);

        let acp_single = SighashFlags::SINGLE | SighashFlags::ANYONECANPAY;
        assert!(acp_single.contains(SighashFlags::SINGLE));
        assert!(acp_single.contains(SighashFlags::ANYONECANPAY));
        assert!(!acp_single.contains(SighashFlags::NONE));
        assert!(SighashFlags::NONE.contains(SighashFlags::ALL));
    }

    /// A three-input / two-output test tx (type 0) for structural checks.
    /// More inputs than outputs so the degenerate-SINGLE case
    /// (`input_index >= outputs.len()`) is a *valid* input index.
    fn sample_tx() -> RawTx {
        RawTx {
            version: 1,
            tx_type: 0,
            inputs: vec![
                TxIn {
                    prev_out: OutPoint {
                        txid: Hash256::ZERO,
                        vout: 0,
                    },
                    script_sig: vec![],
                    sequence: 0xFFFF_FFFF,
                },
                TxIn {
                    prev_out: OutPoint {
                        txid: Hash256::ZERO,
                        vout: 1,
                    },
                    script_sig: vec![],
                    sequence: 0x0000_0001,
                },
                TxIn {
                    prev_out: OutPoint {
                        txid: Hash256::ZERO,
                        vout: 2,
                    },
                    script_sig: vec![],
                    sequence: 0xFFFF_FFFE,
                },
            ],
            outputs: vec![
                TxOut {
                    value: 1000,
                    script: vec![0x76, 0xA9, 0x14, 0x11, 0x22, 0x88, 0xAC],
                },
                TxOut {
                    value: 2000,
                    script: vec![0x76, 0xA9, 0x14, 0x33, 0x44, 0x88, 0xAC],
                },
            ],
            nlocktime: 0,
            extra_payload: vec![],
        }
    }

    #[test]
    fn single_degenerate_returns_one() {
        let tx = sample_tx();
        // input_index == outputs.len() with SINGLE → Core's `one` constant.
        let h = legacy_sighash(&tx, 2, &[&[0u8], &[0u8], &[0u8]], SighashFlags::SINGLE);
        assert_eq!(h, ONE);
        assert_eq!(h.as_bytes()[0], 0x01);
        assert!(h.as_bytes()[1..].iter().all(|&b| b == 0));
    }

    #[test]
    fn preimage_flags_flip_the_digest() {
        let tx = sample_tx();
        let script = &[0x76u8, 0xA9, 0x14, 0x11, 0x22, 0x88, 0xAC];
        let scripts: [&[u8]; 3] = [script, script, script];
        let all = legacy_sighash(&tx, 0, &scripts, SighashFlags::ALL);
        let none = legacy_sighash(&tx, 0, &scripts, SighashFlags::NONE);
        let single = legacy_sighash(&tx, 0, &scripts, SighashFlags::SINGLE);
        let acp = legacy_sighash(
            &tx,
            0,
            &scripts,
            SighashFlags::ALL | SighashFlags::ANYONECANPAY,
        );
        assert_ne!(all, none);
        assert_ne!(all, single);
        assert_ne!(all, acp);
    }

    #[test]
    fn extra_payload_participates_for_v3_special() {
        let mut tx = sample_tx();
        let script = &[0x76u8, 0xA9, 0x14, 0x11, 0x22, 0x88, 0xAC];
        let scripts: [&[u8]; 3] = [script, script, script];
        let plain = legacy_sighash(&tx, 0, &scripts, SighashFlags::ALL);

        // v1: payload never participates.
        tx.extra_payload = vec![0xDE, 0xAD];
        let v1_payload = legacy_sighash(&tx, 0, &scripts, SighashFlags::ALL);
        assert_eq!(plain, v1_payload);

        // v3 + type != 0: payload changes the digest.
        tx.version = 3;
        tx.tx_type = 7;
        let v3 = legacy_sighash(&tx, 0, &scripts, SighashFlags::ALL);
        assert_ne!(plain, v3);
        assert_ne!(v1_payload, v3);
    }

    /// `write_script_code` output for `script`: the length prefix, then the bytes.
    fn script_code(script: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        write_script_code(&mut buf, script);
        buf
    }

    /// OP_DUP OP_HASH160 `op` <push 20> OP_EQUALVERIFY OP_CHECKSIG: a P2PKH
    /// script with one extra opcode after OP_HASH160 (26 bytes).
    fn p2pkh_with(op: u8) -> Vec<u8> {
        let mut s = vec![0x76, 0xA9, op, 0x14];
        s.extend_from_slice(&[0x11; 20]);
        s.extend_from_slice(&[0x88, 0xAC]);
        s
    }

    /// P6-G20 (finding 072): Core's `SerializeScriptCode` (interpreter.cpp)
    /// drops every opcode-level OP_CODESEPARATOR, which is 0xAB
    /// (script.h `OP_CODESEPARATOR = 0xab`), and the length prefix counts
    /// only the bytes kept.
    #[test]
    fn script_code_separators_are_stripped() {
        let script = p2pkh_with(0xAB);
        let mut want = vec![25u8]; // 26 bytes minus one separator
        want.extend_from_slice(&script[..2]);
        want.extend_from_slice(&script[3..]);
        assert_eq!(script_code(&script), want);

        // Several separators, two in a row, at both ends.
        assert_eq!(
            script_code(&[0xAB, 0x51, 0xAB, 0xAB, 0x52, 0xAB]),
            vec![0x02, 0x51, 0x52]
        );
        // A script of separators only serializes as the empty script.
        assert_eq!(script_code(&[0xAB, 0xAB]), vec![0x00]);
    }

    /// P6-G20: 0x61 is OP_NOP in Core (script.h `OP_NOP = 0x61`); the
    /// scriptCode keeps it and its length is unchanged.
    #[test]
    fn script_code_keeps_op_nop() {
        let script = p2pkh_with(0x61);
        let mut want = vec![26u8];
        want.extend_from_slice(&script);
        assert_eq!(script_code(&script), want);
        assert_eq!(script_code(&[0x61]), vec![0x01, 0x61]);
    }

    /// P6-G20: the walk is opcode-level, as Core's `GetOp`: a 0xAB byte inside
    /// push data is data and stays; a real 0xAB after the push still goes.
    #[test]
    fn script_code_keeps_0xab_inside_push_data() {
        // A direct push of the one byte 0xAB.
        assert_eq!(script_code(&[0x01, 0xAB]), vec![0x02, 0x01, 0xAB]);
        // PUSHDATA1 of two bytes [0xAB, 0x76].
        assert_eq!(
            script_code(&[0x4C, 0x02, 0xAB, 0x76]),
            vec![0x04, 0x4C, 0x02, 0xAB, 0x76]
        );
        // The pushed 0xAB stays; the opcode-level 0xAB after it goes.
        assert_eq!(
            script_code(&[0x01, 0xAB, 0xAB, 0x51]),
            vec![0x03, 0x01, 0xAB, 0x51]
        );
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// One vector of Core's `src/test/data/sighash.json`, run as Core's
    /// `sighash_from_data` runs it (`SignatureHash(scriptCode, tx, nIn,
    /// nHashType)`, src/test/sighash_tests.cpp). Its hashtypes are random
    /// 32-bit values, which `SighashFlags` (standard hashtypes only) cannot
    /// carry, so this builds the same preimage and appends the raw value as
    /// Core does (`ss << txTmp << nHashType`).
    fn core_json_sighash(raw_tx: &str, script: &str, n_in: usize, hash_type: i32) -> String {
        let raw = hex(raw_tx);
        let mut d = crate::encoding::Decoder::new(&raw);
        let tx = <RawTx as crate::encoding::Decodable>::decode(&mut d).unwrap();
        assert!(d.is_finished());
        let script = hex(script);
        let mut prev: Vec<&[u8]> = vec![&[]; tx.inputs.len()];
        prev[n_in] = &script;
        let raw_type = hash_type as u32;
        let flags = SighashFlags::from_bits(raw_type).bits();
        if (flags & 0x1F) == SighashFlags::SINGLE.bits() && n_in >= tx.outputs.len() {
            return ONE.to_string();
        }
        let mut buf = Vec::new();
        write_preimage(&mut buf, &tx, n_in, &prev, flags);
        buf.extend_from_slice(&raw_type.to_le_bytes());
        Hash256::of(&buf).to_string()
    }

    /// P6-G20: vectors from Raptoreum Core 458a069 `src/test/data/sighash.json`
    /// whose scriptCode holds opcode-level OP_CODESEPARATORs (0xAB): ALL|ACP,
    /// SINGLE, NONE|ACP, ALL, and a second input signed with the first blanked.
    /// The expected hash is Core's display hex (`uint256::GetHex`).
    #[test]
    fn core_sighash_json_vectors_with_codeseparators() {
        const VECTORS: [(&str, &str, usize, i32, &str); 5] = [
            (
                "02000000014ab182f2ff5769feb7f7d9a76375b9c80dd641598eda2ac73b87bd1785754733000000000152ffffffff01552c8e0300000000010071ebe18f",
                "ab0051006a5263ab65",
                0,
                3533217,
                "6de1bf0790b318fb74f8791ca40737f3a126bface2c3ce3cc57e4d58c3fd4c7f",
            ),
            (
                "0200000001c1e4e3c12ec222c39417d24db930601d5fddbdaccd582f013ac9fece191edd89030000000763655163ab0063ffffffff01aa0ded010000000001ac00000000",
                "acab",
                0,
                -1936841469,
                "4f5d93a2cc86145e32a6cee05b8d8040ddfaedb5b00f04e095319889594f5669",
            ),
            (
                "010000000122624e8ef8840956eb4848adcb1a593ce08e033be49f057d821e264a4532e0b300000000096a6300ab656a516300ffffffff01f065c3030000000008acac6aab006aac5100000000",
                "abab5163ab",
                0,
                547503330,
                "98336c594ac9301492156e61154c1dcee3032a52b147f82c38361c52315c353e",
            ),
            (
                "02000000012731d2baf052bc16fe4c60db5aacd1d700d7f953499ef5f386c25a792b773140000000000451005251ffffffff03f3da0f0100000000036363ac62e5d2000000000002acac70e58d040000000003535153418b9f67",
                "515353526aabab51ac",
                0,
                1830785537,
                "b990eb60a5ef4e594d7fb2b7500ef34611146486ba663f495ee135f981541569",
            ),
            (
                "01000000025ba68b2bf0aab1caa7b526d878005e0b1ec430a55b7ade84eef292b2ba6cd5e4030000000453636a00ffffffff2684b245293fde20cad8dae629f9c2a53b0ac578eb40ca5906a3e0b13eaf00290000000008516a510052ac51536c21131a015051cb030000000002516a00000000",
                "5152ab5251",
                1,
                1500971381,
                "003d08890de21f4b7db0f1008b4876f019e94fc032d673e0f1aab9d27721a2ba",
            ),
        ];
        for (raw_tx, script, n_in, hash_type, want) in VECTORS {
            assert_eq!(
                core_json_sighash(raw_tx, script, n_in, hash_type),
                want,
                "script {script}"
            );
        }
    }

    #[test]
    fn locktime_is_never_zeroed_rtm_deviation() {
        let mut tx = sample_tx();
        tx.nlocktime = 0x00AB_CDEF;
        let script = &[0x76u8, 0xA9, 0x14, 0x11, 0x22, 0x88, 0xAC];
        // The real locktime must appear in the preimage regardless of flags.
        let scripts: [&[u8]; 3] = [script, script, script];
        let none = legacy_sighash(&tx, 0, &scripts, SighashFlags::NONE);
        let mut tx_zeroed = tx.clone();
        tx_zeroed.nlocktime = 0;
        let zeroed = legacy_sighash(&tx_zeroed, 0, &scripts, SighashFlags::NONE);
        assert_ne!(
            none, zeroed,
            "RTM serializes the real nLockTime (upstream zeros it)"
        );
    }
}

#[cfg(test)]
mod vector_corpus {
    #![allow(clippy::expect_used)] // vector tests panic on mismatch (clippy.toml intent)
    //! Oracle per card P1-B3: every `test-vectors/sighash/*.json` vector must
    //! (1) recompute its recorded sighash, (2) re-sign byte-identical to the
    //! recorded RFC 6979 signature (produced by raptoreumd), (3) verify, and
    //! (4) fail the tamper suite (flipped digest bit, wrong key, high-S).
    use super::*;
    use crate::ecdsa;
    use crate::encoding::{Decodable, Decoder, Encodable};
    use crate::tx::RawTx;

    fn hex_decode(s: &str) -> Vec<u8> {
        assert_eq!(s.len() % 2, 0, "odd-length hex: {s}");
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Machine-written vector files carry no JSON escapes, so a flat
    /// `"key": "value"` scan is sufficient (same pattern as tx.rs corpus).
    fn json_string_field(text: &str, key: &str) -> Option<String> {
        let pat = format!("\"{key}\"");
        let rest = &text[text.find(&pat)? + pat.len()..];
        let colon = rest.find(':')?;
        let v = rest[colon + 1..].trim_start();
        let v = v.strip_prefix('"')?;
        let end = v.find('"')?;
        Some(v[..end].to_string())
    }

    fn json_int_field(text: &str, key: &str) -> Option<i64> {
        let pat = format!("\"{key}\"");
        let rest = &text[text.find(&pat)? + pat.len()..];
        let colon = rest.find(':')?;
        let v = rest[colon + 1..].trim_start();
        let end = v
            .find(|c: char| c.is_whitespace() || c == ',' || c == '}')
            .unwrap_or(v.len());
        v[..end].parse::<i64>().ok()
    }

    #[test]
    fn sighash_vectors_recompute_resign_verify_and_tamper() {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/sighash");
        let mut paths: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
            .map(|e| e.unwrap().path())
            .collect();
        paths.retain(|p| p.extension().is_some_and(|e| e == "json"));
        paths.sort();
        assert!(
            paths.len() >= 4,
            "expected >= 4 sighash vectors, found {} (generate per the README)",
            paths.len()
        );

        // A fixed *other* key for the wrong-key tamper case.
        let other_key = secp256k1::SecretKey::from_slice(&[0x42u8; 32]).unwrap();
        let other_pub = other_key.public_key(&secp256k1::Secp256k1::signing_only());

        for path in &paths {
            let fname = path.file_name().unwrap().to_string_lossy().into_owned();
            let text =
                std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {fname}: {e}"));

            let unsigned_raw = hex_decode(
                &json_string_field(&text, "unsigned_raw_hex")
                    .unwrap_or_else(|| panic!("{fname}: no unsigned_raw_hex")),
            );
            let mut d = Decoder::new(&unsigned_raw);
            let tx = RawTx::decode(&mut d).unwrap_or_else(|e| panic!("{fname}: decode: {e}"));
            assert!(
                d.is_finished(),
                "{fname}: {} trailing bytes after decode",
                d.remaining()
            );

            let hashtype = json_int_field(&text, "hashtype").expect("hashtype");
            let idx =
                json_int_field(&text, "signing_input_index").expect("signing_input_index") as usize;
            let n_inputs = json_int_field(&text, "num_inputs").expect("num_inputs") as usize;
            let wif = json_string_field(&text, "private_key_wif").expect("private_key_wif");
            let pub_hex = json_string_field(&text, "public_key_hex").expect("public_key_hex");
            let expected = json_string_field(&text, "expected_sighash").expect("expected_sighash");
            let recorded_der =
                hex_decode(&json_string_field(&text, "produced_signature_der_hex").expect("der"));
            let sig_ht = json_int_field(&text, "signature_hashtype_byte").expect("sig_ht");

            // Sanity: the recorded metadata matches the decoded tx.
            assert_eq!(
                (tx.version, tx.tx_type),
                (
                    json_int_field(&text, "version").expect("version") as u32,
                    json_int_field(&text, "tx_type").expect("tx_type") as u16
                ),
                "{fname}: version/type mismatch"
            );
            assert_eq!(
                tx.nlocktime as i64,
                json_int_field(&text, "nlocktime").expect("nlocktime"),
                "{fname}: nlocktime mismatch"
            );
            assert_eq!(
                hex_decode(&json_string_field(&text, "extra_payload_hex").unwrap_or_default()),
                tx.extra_payload,
                "{fname}: extra_payload mismatch"
            );
            assert_eq!(tx.inputs.len(), n_inputs, "{fname}: num_inputs mismatch");

            let prev_scripts: Vec<Vec<u8>> = (0..n_inputs)
                .map(|i| {
                    hex_decode(
                        &json_string_field(&text, &format!("prev_script_{i}"))
                            .unwrap_or_else(|| panic!("{fname}: no prev_script_{i}")),
                    )
                })
                .collect();
            let prev_refs: Vec<&[u8]> = prev_scripts.iter().map(|s| s.as_slice()).collect();
            let flags = SighashFlags::from_bits(hashtype as u32);

            // (1) recomputed sighash == recorded (display string)
            let h = legacy_sighash(&tx, idx, &prev_refs, flags);
            assert_eq!(h.to_string(), expected, "{fname}: sighash mismatch");

            // Core feeds the digest to secp256k1 via `hash.begin()` —
            // `as_bytes()` is exactly that (Core's internal byte order),
            // so no reversal.
            let z = *h.as_bytes();

            // (2) RFC 6979 re-sign is byte-identical to Core's signature
            let key = ecdsa::secret_key_from_wif(&wif)
                .unwrap_or_else(|e| panic!("{fname}: bad WIF: {e}"));
            let resign = ecdsa::sign(&z, &key).unwrap_or_else(|e| panic!("{fname}: sign: {e}"));
            assert_eq!(resign, recorded_der, "{fname}: re-sign differs from Core");

            // (3) verify passes (strict DER + low-S + curve)
            let pubk = ecdsa::pubkey_from_hex(&pub_hex)
                .unwrap_or_else(|e| panic!("{fname}: bad pubkey hex: {e}"));
            ecdsa::verify(&z, &recorded_der, &pubk)
                .unwrap_or_else(|e| panic!("{fname}: verify: {e}"));

            // (4) tamper suite
            // (4a) flipped digest bit → invalid signature
            let mut bad_digest = z;
            bad_digest[0] ^= 0x01;
            assert_eq!(
                ecdsa::verify(&bad_digest, &recorded_der, &pubk),
                Err(ecdsa::EcdsaError::InvalidSignature),
                "{fname}: flipped-bit digest must not verify"
            );
            // (4b) wrong key → invalid signature
            assert_eq!(
                ecdsa::verify(&z, &recorded_der, &other_pub),
                Err(ecdsa::EcdsaError::InvalidSignature),
                "{fname}: wrong key must not verify"
            );
            // (4c) high-S (s → n - s) → policy rejection
            let sig = secp256k1::ecdsa::Signature::from_der(&recorded_der)
                .expect("{fname}: recorded DER parses");
            let compact = sig.serialize_compact();
            let mut s_arr = [0u8; 32];
            s_arr.copy_from_slice(&compact[32..]);
            let s_high = ecdsa::neg_mod_order(&s_arr);
            let mut high = compact;
            high[32..].copy_from_slice(&s_high);
            let high_der = secp256k1::ecdsa::Signature::from_compact(&high)
                .expect("compact valid")
                .serialize_der()
                .to_vec();
            assert_eq!(
                ecdsa::verify(&z, &high_der, &pubk),
                Err(ecdsa::EcdsaError::HighS),
                "{fname}: high-S must be rejected"
            );

            // (5) the signed tx (scriptSig filled) hashes to the SAME digest —
            // the preimage uses scriptCode, not scriptSig.
            let signed_raw =
                hex_decode(&json_string_field(&text, "signed_raw_hex").expect("signed_raw_hex"));
            let mut ds = Decoder::new(&signed_raw);
            let tx_signed =
                RawTx::decode(&mut ds).unwrap_or_else(|e| panic!("{fname}: decode signed: {e}"));
            assert!(
                ds.is_finished(),
                "{fname}: trailing bytes after signed decode"
            );
            assert_eq!(
                legacy_sighash(&tx_signed, idx, &prev_refs, flags),
                h,
                "{fname}: signed/unsigned digest differs"
            );
            // and the scriptSig is `<varint><DER||hashtype><0x21><33-byte
            // pubkey>` — split it exactly.
            let ss = &tx_signed.inputs[idx].script_sig;
            let der_len = recorded_der.len();
            assert_eq!(
                ss.len(),
                der_len + 36,
                "{fname}: scriptSig shape (1 varint + DER + hashtype + 0x21 + 33B pubkey), got {} bytes",
                ss.len()
            );
            assert_eq!(
                ss[0],
                (der_len + 1) as u8,
                "{fname}: sig push length varint"
            );
            assert_eq!(
                &ss[1..1 + der_len],
                &recorded_der,
                "{fname}: scriptSig DER part"
            );
            assert_eq!(
                ss[1 + der_len],
                sig_ht as u8,
                "{fname}: scriptSig hashtype byte"
            );
            assert_eq!(
                ss[2 + der_len],
                0x21,
                "{fname}: scriptSig pubkey push length"
            );
            assert_eq!(
                &ss[3 + der_len..],
                pubk.serialize(),
                "{fname}: scriptSig pubkey"
            );

            println!(
                "{fname}: ok (type {}, hashtype {}, sig {} bytes)",
                tx.tx_type,
                hashtype,
                recorded_der.len()
            );
        }
    }

    #[test]
    fn type7_vectors_fold_extra_payload() {
        // Structural guard: at least one type-7 vector exists (the card's
        // "type 0 and type 7" requirement) and its payload round-trips.
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/sighash");
        let mut paths: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
            .map(|e| e.unwrap().path())
            .collect();
        paths.retain(|p| {
            p.extension().is_some_and(|e| e == "json")
                && p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("type7_")
        });
        assert!(!paths.is_empty(), "no type-7 sighash vectors present");
        for path in &paths {
            let fname = path.file_name().unwrap().to_string_lossy().into_owned();
            let text = std::fs::read_to_string(path).unwrap();
            let raw = hex_decode(&json_string_field(&text, "unsigned_raw_hex").unwrap());
            let mut dec = Decoder::new(&raw);
            let tx = RawTx::decode(&mut dec).unwrap();
            assert_eq!(
                (tx.version, tx.tx_type),
                (3, 7),
                "{fname}: not a v3 type-7 tx"
            );
            assert!(!tx.extra_payload.is_empty(), "{fname}: empty extra payload");
            // re-encode byte-identical (B1 encode is the preimage builder's base)
            let mut enc = crate::encoding::Encoder::new();
            tx.encode(&mut enc).unwrap();
            assert_eq!(enc.finish(), raw, "{fname}: re-encode differs");
            println!("{fname}: ok (payload {} bytes)", tx.extra_payload.len());
        }
    }
}
