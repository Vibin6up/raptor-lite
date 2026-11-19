//! Scripts: the raw `scriptPubKey`/`scriptSig` bytes plus classification
//! predicates per spec 04 (policy ops) and spec 06 (asset transfer suffix).
//!
//! The value type is the raw bytes — everything else (opcodes, DIP0020,
//! asset-suffix detection) is behaviour that P1-B2 implements. The frozen
//! contract is: what the predicates return and what `asset_transfer` yields
//! (`CAssetTransfer`, spec 06).

use crate::encoding::{DecodeError, Decoder, Encodable, Encoder};
use crate::hash::Hash160;
use crate::tx::AssetTransfer;

/// A script (raw op-bytes) — `scriptPubKey` or `scriptSig` content.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Script(Vec<u8>);

impl Script {
    /// Wrap already-parsed script bytes.
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// The empty script.
    pub const fn empty() -> Self {
        Self(vec![])
    }

    /// The raw script bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Byte length of the script.
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the script has no bytes.
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// P2PKH: `OP_DUP OP_HASH160 <20 bytes> OP_EQUAL OP_EQUALHASH` (25 bytes).
    /// Frozen shape; P1-B2 implements.
    pub fn is_p2pkh(&self) -> bool {
        // Core shape (spec 04 §2, corpus `scriptPubKey` `76a914…88ac`): 25
        // bytes, `OP_DUP OP_HASH160 <20 hash> OP_EQUALVERIFY OP_CHECKSIG`
        // (0x76 0xa9 0x14 … 0x88 0xac per src/script/script.h @458a069).
        // Only the frame bytes are checked — the 20 hash bytes are
        // position-checked, never content-checked.
        self.0.len() == 25
            && self.0[0] == 0x76
            && self.0[1] == 0xA9
            && self.0[2] == 0x14
            && self.0[23] == 0x88
            && self.0[24] == 0xAC
    }

    /// P2SH: `OP_HASH160 <20 bytes> OP_EQUAL` (23 bytes).
    /// Frozen shape; P1-B2 implements.
    pub fn is_p2sh(&self) -> bool {
        // Core shape (spec 04 §2, corpus `a914…87`): 23 bytes,
        // `OP_HASH160 <20 hash> OP_EQUAL` (0xa9 0x14 … 0x87).
        self.0.len() == 23 && self.0[0] == 0xA9 && self.0[1] == 0x14 && self.0[22] == 0x87
    }

    /// A witness-program-shaped script (bech32 address backing).
    /// Frozen shape; P1-B2 implements.
    pub fn is_witness_program(&self) -> bool {
        // BIP-141 shape check, mirroring upstream `CScript::IsWitnessProgram`
        // (src/script/script.cpp @458a069): total 3..=42 bytes, a version
        // opcode OP_1..=OP_16 (0x51..=0x60), a plain push-length byte of
        // 1..=40, and the program filling the rest of the script exactly.
        // Policy: witness programs don't occur on RTM (No-SegWit, spec 04
        // DIP0020 note) — this is the frozen shape check only.
        if self.0.len() < 3 || self.0.len() > 42 {
            return false;
        }
        let version = self.0[0];
        if !(0x51..=0x60).contains(&version) {
            return false;
        }
        let program_len = self.0[1] as usize;
        if !(1..=40).contains(&program_len) {
            return false;
        }
        program_len + 2 == self.0.len()
    }

    /// `CScript::IsAssetScript` exactly (spec 06): size > 31, byte\[25\] ==
    /// `0xbc` (OP_ASSET_ID), `rtm` marker at index 27 (short push) or 28
    /// (`size >= 105`, PUSHDATA1). Frozen shape; P1-B2 implements.
    pub fn is_asset_script(&self) -> bool {
        self.asset_script_index().is_some()
    }

    /// Position where the trailing `CAssetTransfer` serialization starts —
    /// the output of Core `IsAssetScript(int &nIndex)`
    /// (src/script/script.cpp @458a069): `Some(30)` for the short-push
    /// layout (`OP_ASSET_ID <len> "rtm" <payload>`, marker at bytes 27..30),
    /// `Some(31)` for the `PUSHDATA1 (0x4c)` layout (marker at bytes
    /// 28..31),
    /// `None` otherwise.
    fn asset_script_index(&self) -> Option<usize> {
        if self.0.len() > 31 && self.0[25] == 0xBC {
            if self.0[27] == b'r' {
                // Short-push branch (nIndex = 30).
                (self.0[28] == b't' && self.0[29] == b'm').then_some(30)
            } else if self.0[28] == b'r' && self.0[29] == b't' && self.0[30] == b'm' {
                // PUSHDATA1 branch (nIndex = 31).
                Some(31)
            } else {
                None
            }
        } else {
            None
        }
    }

    /// Parse the trailing `CAssetTransfer` out of an asset transfer script
    /// (the 25-byte P2PKH prefix carries the payee; this is the metadata
    /// after it). Returns an error for scripts that are not asset scripts.
    /// Frozen shape; P1-B2 implements.
    pub fn asset_transfer(&self) -> Result<AssetTransfer, DecodeError> {
        // Core `GetTransferAsset` (src/assets/assetstype.cpp @458a069):
        // require an asset script, then deserialize `CAssetTransfer` from
        // `script[nIndex..end]` — var-string assetId | bool isUnique |
        // [u64 uniqueId] | i64 amount (LE). Bytes beyond the layout (e.g.
        // the closing OP_DROP) are left unconsumed; a truncated layout is a
        // `Truncated` error.
        let index = self
            .asset_script_index()
            .ok_or_else(|| DecodeError::Invalid("not an asset script".into()))?;
        let mut d = Decoder::new(&self.0[index..]);
        let asset_id = String::from_utf8(d.var_bytes()?)
            .map_err(|_| DecodeError::Utf8("asset id is not valid UTF-8".into()))?;
        let is_unique = d.u8()? != 0;
        let unique_id = if is_unique { Some(d.u64()?) } else { None };
        let amount = d.i64()?;
        Ok(AssetTransfer {
            asset_id,
            is_unique,
            unique_id,
            amount,
        })
    }

    /// Build the asset transfer script paying `h` (P2PKH) for `transfer`
    /// (spec 06 §3.6): the 25-byte P2PKH frame followed by
    /// `OP_ASSET_ID (0xbc) <push "rtm" ‖ CAssetTransfer> OP_DROP` —
    /// byte-for-byte Core's `CAssetTransfer::BuildAssetTransaction`
    /// (src/assets/assetstype.cpp @458a069), which pushes the whole
    /// `"rtm" ‖ serialized-transfer` payload with
    /// `CScript::operator<<(vector<unsigned char>)`.
    ///
    /// That operator uses a short push-length byte below 76 bytes and
    /// `PUSHDATA1 (0x4c)` at 76 and above — note RTM's opcode numbering
    /// differs from Bitcoin (script.h @458a069: `OP_PUSHDATA1 = 0x4c`,
    /// `OP_PUSHDATA2 = 0x4d`, `OP_PUSHDATA4 = 0x4e`); those are exactly
    /// the two marker positions [`Script::is_asset_script`] accepts
    /// (index 27 vs 28). A payload of 256+ bytes would need
    /// `PUSHDATA2 (0x4d)`, which `IsAssetScript` does *not* detect —
    /// such a script could never round-trip, so it is refused with
    /// [`DecodeError`] instead of emitted.
    ///
    /// The result round-trips through [`Script::is_asset_script`] and
    /// [`Script::asset_transfer`]; `test-vectors/assets/asset_transfer.json`
    /// (regtest capture, PUSHDATA1 form) pins the bytes.
    pub fn p2pkh_asset_transfer(h: Hash160, t: &AssetTransfer) -> Result<Self, DecodeError> {
        // The `CAssetTransfer` serialization via the frozen
        // [`AssetTransfer::encode`] layout (var-string assetId | bool
        // isUnique | [u64 uniqueId] | i64 amount).
        let mut e = Encoder::new();
        t.encode(&mut e)
            .map_err(|e| DecodeError::Invalid(e.to_string()))?;
        let transfer = e.finish();
        let payload = 3 + transfer.len(); // "rtm" ‖ CAssetTransfer
        if payload > 0xFF {
            return Err(DecodeError::Invalid(format!(
                "asset transfer payload is {payload} bytes; a PUSHDATA2 push is not detected by IsAssetScript"
            )));
        }
        let mut b = Vec::with_capacity(25 + 2 + payload + 1);
        // The 25-byte P2PKH frame paying `h`.
        b.extend_from_slice(&[0x76, 0xA9, 0x14]);
        b.extend_from_slice(h.as_bytes());
        b.extend_from_slice(&[0x88, 0xAC]);
        // OP_ASSET_ID, then the push.
        b.push(0xBC);
        if payload < 76 {
            b.push(payload as u8);
        } else {
            b.push(0x4C); // RTM OP_PUSHDATA1 (Bitcoin's is 0x4d)
            b.push(payload as u8);
        }
        b.extend_from_slice(b"rtm");
        b.extend_from_slice(&transfer);
        b.push(0x75); // OP_DROP
        Ok(Self(b))
    }

    /// The serialized length (bytes) of the script
    /// [`Self::p2pkh_asset_transfer`] produces for `t` — the 25-byte P2PKH
    /// frame, OP_ASSET_ID, the `rtm` ‖ CAssetTransfer push (short push
    /// below 76 bytes, PUSHDATA1 above), and OP_DROP. Fee sizing must use
    /// this, not a constant: a 64-hex fungible id serializes to 106 bytes
    /// (P4F-3 — the old 72-byte guess was 34 short).
    pub fn asset_transfer_script_len(t: &AssetTransfer) -> Result<usize, DecodeError> {
        let mut e = Encoder::new();
        t.encode(&mut e)
            .map_err(|e| DecodeError::Invalid(e.to_string()))?;
        let transfer = e.finish();
        let payload = 3 + transfer.len(); // "rtm" ‖ CAssetTransfer
        if payload > 0xFF {
            return Err(DecodeError::Invalid(format!(
                "asset transfer payload is {payload} bytes; a PUSHDATA2 push is not detected by IsAssetScript"
            )));
        }
        Ok(25 + 1 + if payload < 76 { 1 } else { 2 } + payload + 1)
    }
}

impl From<Vec<u8>> for Script {
    /// Wrap owned bytes.
    fn from(bytes: Vec<u8>) -> Self {
        Self::new(bytes)
    }
}

#[cfg(test)]
mod tests {
    // Vector tests panic on mismatch (clippy.toml allow-unwrap-in-tests intent).
    #![allow(clippy::expect_used)]
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        assert_eq!(s.len() % 2, 0, "odd-length hex: {s}");
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Collect every `"key": "value"` string field from a machine-written
    /// vector file. Zero-dependency by design (rl-primitives has no JSON
    /// crate) — same pattern as the P1-B1 tx vector-corpus tests; the
    /// address vector files contain no escaped quotes in the fields read
    /// here.
    fn json_string_fields(text: &str, key: &str) -> Vec<String> {
        let pat = format!("\"{key}\": \"");
        let mut out = Vec::new();
        let mut idx = 0;
        while let Some(rel) = text[idx..].find(&pat) {
            let start = idx + rel + pat.len();
            let end = text[start..].find('"').expect("unterminated string value");
            out.push(text[start..start + end].to_string());
            idx = start;
        }
        out
    }

    /// The two 106-byte asset scripts from
    /// `test-vectors/assets/asset_transfer.json` (regtest capture, see that
    /// README): vout[0] and vout[1] of the mint/transfer tx, both carrying
    /// the same asset id.
    fn mk_p2pkh(fill: u8) -> Vec<u8> {
        let mut v = vec![0x76, 0xA9, 0x14];
        v.extend(std::iter::repeat_n(fill, 20));
        v.extend([0x88, 0xAC]);
        v
    }

    fn mk_p2sh(fill: u8) -> Vec<u8> {
        let mut v = vec![0xA9, 0x14];
        v.extend(std::iter::repeat_n(fill, 20));
        v.extend([0x87]);
        v
    }

    fn mk_witness(ver: u8, plen: u8, prog: &[u8]) -> Vec<u8> {
        let mut v = vec![ver, plen];
        v.extend_from_slice(prog);
        v
    }

    fn zeros(n: usize) -> Vec<u8> {
        vec![0u8; n]
    }

    fn corpus_asset_scripts() -> (Vec<u8>, Vec<u8>) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../test-vectors/assets/asset_transfer.json");
        let text = std::fs::read_to_string(&path).expect("read asset_transfer.json");
        let spks = json_string_fields(&text, "script_pub_key");
        let mut seen: Vec<String> = Vec::new();
        for s in spks {
            if !seen.contains(&s) {
                seen.push(s);
            }
        }
        assert!(
            seen.len() >= 2 && seen[0].len() == 212 && seen[1].len() == 212,
            "corpus must carry the two 106-byte asset scripts first"
        );
        (hex(&seen[0]), hex(&seen[1]))
    }

    #[test]
    fn script_constructors_and_accessors() {
        let s = Script::new(vec![0x76, 0xA9, 0x14, 0x00, 0x71]);
        assert_eq!(s.as_bytes(), &[0x76, 0xA9, 0x14, 0x00, 0x71]);
        assert_eq!(s.len(), 5);
        assert!(!s.is_empty());
        assert!(Script::empty().is_empty());

        let from_vec: Script = vec![1, 2].into();
        assert_eq!(from_vec.as_bytes(), &[1, 2]);
    }

    #[test]
    fn p2pkh_shape() {
        let spk = Script::new(mk_p2pkh(0));
        assert!(spk.is_p2pkh());
        assert!(!spk.is_p2sh());

        // any wrong opcode position → false
        let mut bad = spk.as_bytes().to_vec();
        bad[0] = 0x75;
        assert!(!Script::new(bad).is_p2pkh());
        bad = spk.as_bytes().to_vec();
        bad[2] = 0x15;
        assert!(!Script::new(bad).is_p2pkh());
        bad = spk.as_bytes().to_vec();
        bad[23] = 0x87;
        assert!(!Script::new(bad).is_p2pkh());
        bad = spk.as_bytes().to_vec();
        bad[24] = 0x87;
        assert!(!Script::new(bad).is_p2pkh());
        // wrong length → false
        let mut bad = spk.as_bytes().to_vec();
        bad.pop();
        assert!(!Script::new(bad.clone()).is_p2pkh());
        bad.push(0x00);
        assert!(!Script::new(bad).is_p2pkh());
        assert!(!Script::empty().is_p2pkh());
        // cross-check: a P2SH script is not P2PKH
        let p2sh = Script::new(mk_p2sh(7));
        assert!(!p2sh.is_p2pkh());
    }

    #[test]
    fn p2sh_shape() {
        let spk = Script::new(mk_p2sh(0));
        assert!(spk.is_p2sh());
        assert!(!spk.is_p2pkh());

        let mut bad = spk.as_bytes().to_vec();
        bad[0] = 0x76;
        assert!(!Script::new(bad).is_p2sh());
        bad = spk.as_bytes().to_vec();
        bad[22] = 0x88;
        assert!(!Script::new(bad).is_p2sh());
        // wrong length → false
        let mut bad = spk.as_bytes().to_vec();
        bad.push(0x00);
        assert!(!Script::new(bad).is_p2sh());
        assert!(!Script::empty().is_p2sh());
    }

    #[test]
    fn witness_program_shape() {
        // BIP-141 shape (upstream `CScript::IsWitnessProgram` lineage — this
        // fork removed witness programs entirely; RTM is No-SegWit, spec 04,
        // so the predicate is a frozen shape-check only and witness programs
        // do not occur on RTM).
        let p2wpkh = Script::new(mk_witness(0x51, 0x14, &zeros(20))); // OP_1 + 20B program
        assert!(p2wpkh.is_witness_program());
        // max: OP_16 + 40-byte program (42 bytes, within the 44-byte bound)
        let max = Script::new(mk_witness(0x60, 0x28, &zeros(40)));
        assert!(max.is_witness_program());
        // OP_0 is not a valid witness version
        assert!(!Script::new(mk_witness(0x00, 0x14, &zeros(20))).is_witness_program());
        // OP_17 is out of range
        assert!(!Script::new(mk_witness(0x61, 0x14, &zeros(20))).is_witness_program());
        // PUSHDATA1 as the program-size byte is rejected
        assert!(
            !Script::new({
                let mut v = vec![0x51, 0x4C];
                v.extend_from_slice(&[0x14]);
                v.extend(zeros(20));
                v
            })
            .is_witness_program()
        );
        // program length > 40 → false even though total size stays ≤ 44
        assert!(!Script::new(mk_witness(0x51, 0x29, &zeros(41))).is_witness_program());
        // declared program longer than the remaining bytes → false
        assert!(!Script::new(mk_witness(0x51, 0x14, &[1])).is_witness_program());
        // fewer than 3 bytes → false
        assert!(!Script::new(vec![0x51]).is_witness_program());
        assert!(!Script::empty().is_witness_program());
    }

    #[test]
    fn asset_script_corpus_matches_core() {
        let (v0, v1) = corpus_asset_scripts();
        // Corpus facts: 106-byte scripts; byte 25 = OP_ASSET_ID (0xbc);
        // byte 26 = 0x4c (PUSHDATA1) with length 77 at byte 27, so the `rtm`
        // marker sits at index 28 — Core `IsAssetScript`'s size >= 105 branch.
        for (name, s) in [("vout0", v0.as_slice()), ("vout1", v1.as_slice())] {
            assert_eq!(s.len(), 106, "{name}: corpus script length");
            assert_eq!(s[25], 0xBC, "{name}: OP_ASSET_ID");
            assert_eq!(&s[26..28], &[0x4C, 0x4D], "{name}: PUSHDATA1, length 77");
            assert_eq!(&s[28..31], b"rtm", "{name}: rtm marker at 28");
            assert!(
                Script::new(s[..25].to_vec()).is_p2pkh(),
                "{name}: 25-byte P2PKH payee prefix"
            );
        }
        assert!(Script::new(v0).is_asset_script());
        assert!(Script::new(v1).is_asset_script());
    }

    #[test]
    fn asset_script_short_push_branch() {
        // 42 bytes: 25-byte P2PKH + bc + short push 0x20 (length 32) +
        // "rtm" + varstring "A" + isUnique 0 + amount 1 (8B LE) + OP_DROP.
        // size > 31 with the marker at 27 (short-push branch).
        let mut s = mk_p2pkh(0);
        s.push(0xBC);
        s.push(0x20);
        s.extend_from_slice(b"rtm");
        s.push(0x01);
        s.push(b'A');
        s.push(0x00);
        s.extend_from_slice(&1i64.to_le_bytes());
        s.push(0x75);
        assert_eq!(s.len(), 42);
        let sc = Script::new(s);
        assert!(sc.is_asset_script());
        let t = sc.asset_transfer().expect("short-push asset script parses");
        assert_eq!(t.asset_id, "A");
        assert!(!t.is_unique);
        assert_eq!(t.unique_id, None);
        assert_eq!(t.amount, 1);
    }

    #[test]
    fn asset_script_marker_negative_cases() {
        // exactly 31 bytes → never an asset script (size > 31 guard)
        assert!(
            !Script::new({
                let mut v = vec![0xBC];
                v.extend(zeros(30));
                v
            })
            .is_asset_script()
        );
        // 32 bytes, right byte 25, wrong marker letters → false
        let mut s = vec![0u8; 32];
        s[25] = 0xBC;
        s[27..30].copy_from_slice(b"rtn");
        assert!(!Script::new(s).is_asset_script());
        // wrong byte 25 → false
        let mut s = vec![0u8; 32];
        s[25] = 0xBD;
        s[27..30].copy_from_slice(b"rtm");
        assert!(!Script::new(s).is_asset_script());
        // branch-equivalence edge: byte 27 == 'r' but the marker "rtm" is at
        // 28..31. Core takes the short-push branch (byte 27 checked) and its
        // else-branch does NOT run, so Core returns false. A loose port that
        // ORs the two windows would return true here.
        let mut s = vec![0u8; 32];
        s[25] = 0xBC;
        s[27] = b'r';
        s[28..31].copy_from_slice(b"rtm");
        assert!(!Script::new(s).is_asset_script());
        // byte 27 not 'r' and marker at 28 → true (the PUSHDATA1 branch)
        let mut s = vec![0u8; 32];
        s[25] = 0xBC;
        s[26] = 0x4C;
        s[28..31].copy_from_slice(b"rtm");
        assert!(Script::new(s).is_asset_script());
        // a plain 25-byte P2PKH is not an asset script
        assert!(!Script::new(mk_p2pkh(0)).is_asset_script());
    }

    #[test]
    fn asset_transfer_corpus_values() {
        let (v0, v1) = corpus_asset_scripts();
        let t0 = Script::new(v0).asset_transfer().expect("vout0 parses");
        assert_eq!(
            t0.asset_id,
            "019e0856aa0f114b9962b9e68a45724a7d90ab6635cf25c744db6ac593982314"
        );
        assert!(!t0.is_unique);
        assert_eq!(t0.unique_id, None);
        assert_eq!(t0.amount, 150_000_000); // 1.5 RTM (8 decimals)
        let t1 = Script::new(v1).asset_transfer().expect("vout1 parses");
        assert_eq!(t1.asset_id, t0.asset_id);
        assert!(!t1.is_unique);
        assert_eq!(t1.unique_id, None);
        assert_eq!(t1.amount, 9_850_000_000); // change leg
    }

    #[test]
    fn asset_transfer_unique_and_negative_amount() {
        // 25-byte P2PKH + bc + 0x1f (length 31) + "rtm" + varstring "AB" +
        // isUnique 1 + uniqueId 0xdeadbeef (LE) + amount -5 (LE) + OP_DROP.
        let mut s = mk_p2pkh(0);
        s.push(0xBC);
        s.push(0x1F);
        s.extend_from_slice(b"rtm");
        s.push(0x02);
        s.extend_from_slice(b"AB");
        s.push(0x01);
        s.extend_from_slice(&0xDEAD_BEEFu64.to_le_bytes());
        s.extend_from_slice(&(-5i64).to_le_bytes());
        s.push(0x75);
        let sc = Script::new(s.clone());
        assert!(sc.is_asset_script());
        let t = sc.asset_transfer().expect("unique asset script parses");
        assert_eq!(t.asset_id, "AB");
        assert!(t.is_unique);
        assert_eq!(t.unique_id, Some(0xDEAD_BEEF));
        assert_eq!(t.amount, -5);
        // a non-asset script rejects
        assert!(Script::new(mk_p2pkh(0)).asset_transfer().is_err());
        // truncated payload (amount chopped off) rejects
        let trunc = &s[..s.len() - 9];
        assert!(Script::new(trunc.to_vec()).asset_transfer().is_err());
    }

    #[test]
    fn p2pkh_asset_transfer_roundtrip_short_push() {
        // A short asset id keeps the payload under 76 bytes → the short-push
        // layout (marker at index 27).
        let h = Hash160::from_stored([0x11; 20]);
        let t = AssetTransfer {
            asset_id: "AB".into(),
            is_unique: false,
            unique_id: None,
            amount: 123_456,
        };
        let s = Script::p2pkh_asset_transfer(h, &t).expect("builds");
        let b = s.as_bytes();
        // 25-byte P2PKH frame paying [0x11;20].
        assert_eq!(&b[..3], &[0x76, 0xA9, 0x14]);
        assert_eq!(&b[3..23], &[0x11; 20]);
        assert_eq!(&b[23..25], &[0x88, 0xAC]);
        // OP_ASSET_ID + short push length (3 + 1 + 2 + 1 + 8 = 15) + "rtm" …
        assert_eq!(b[25], 0xBC);
        assert_eq!(b[26], 15);
        assert_eq!(&b[27..30], b"rtm");
        assert!(s.is_asset_script());
        assert_eq!(s.asset_transfer().expect("round-trips"), t);
    }

    #[test]
    fn asset_transfer_agrees_on_long_ids_128_to_235() {
        use crate::encoding::Decodable;
        // P6-F007: the id length is Core's CompactSize — 128..=235 bytes use
        // the 1-byte form (the old 0x7F helper widened them to `0xFD xx 00`
        // and the old reader rejected them as bogus prefixes). For such ids
        // `Script::asset_transfer` (via `var_bytes`) and `AssetTransfer::decode`
        // must agree, and the built script must round-trip.
        for len in [128usize, 129, 200, 235] {
            let t = AssetTransfer {
                asset_id: format!("a{}", "b".repeat(len - 1)),
                is_unique: false,
                unique_id: None,
                amount: 7,
            };
            // 1) Both decode paths agree on the same transfer bytes, which
            //    must start with a bare 1-byte length (Core form, len ≤ 252).
            let mut e = Encoder::new();
            t.encode(&mut e).expect("encode");
            let wire = e.finish();
            assert_eq!(wire[0], len as u8, "id length {len} is 1-byte compact size");
            let decoded =
                AssetTransfer::decode(&mut Decoder::new(&wire)).expect("AssetTransfer::decode");
            assert_eq!(decoded, t);
            // 2) The full asset script round-trips through Script::asset_transfer
            //    to the same value (payload = 3 + 1 + len + 1 + 8 ≤ 248 → PUSHDATA1).
            let h = Hash160::from_stored([0x33; 20]);
            let s = Script::p2pkh_asset_transfer(h, &t).expect("builds");
            assert!(s.is_asset_script());
            assert_eq!(s.asset_transfer().expect("round-trips"), decoded);
        }
    }

    #[test]
    fn p2pkh_asset_transfer_roundtrip_unique() {
        // Unique transfer: isUnique 1 + u64 uniqueId in the payload.
        let h = Hash160::from_stored([0x22; 20]);
        let t = AssetTransfer {
            asset_id: "AB".into(),
            is_unique: true,
            unique_id: Some(7),
            amount: 100_000_000,
        };
        let s = Script::p2pkh_asset_transfer(h, &t).expect("builds");
        assert!(s.is_asset_script());
        assert_eq!(s.asset_transfer().expect("round-trips"), t);
    }

    #[test]
    fn p2pkh_asset_transfer_matches_core_vector() {
        // The regtest capture's vout[0] (PUSHDATA1 form: 64-char txid asset
        // id → 77-byte payload ≥ 76): rebuild it byte-for-byte.
        let (v0, _v1) = corpus_asset_scripts();
        let payee: Vec<u8> = hex("3bfcbaf8314c7d2fe726998ee25fa79c0e2f456d");
        let h = Hash160::from_stored(payee.try_into().expect("20-byte payee"));
        let t = AssetTransfer {
            asset_id: "019e0856aa0f114b9962b9e68a45724a7d90ab6635cf25c744db6ac593982314".into(),
            is_unique: false,
            unique_id: None,
            amount: 150_000_000,
        };
        let s = Script::p2pkh_asset_transfer(h, &t).expect("builds");
        assert_eq!(
            s.as_bytes(),
            &v0[..],
            "bytes must equal Core's captured script"
        );
        assert!(s.is_asset_script());
        assert_eq!(s.asset_transfer().expect("round-trips"), t);
    }

    #[test]
    fn asset_transfer_script_len_matches_the_build() {
        // The fee sizer's length must equal what the builder actually emits
        // (P4F-3 — a wrong constant prices the miner fee): check both push
        // forms against the real script, not an assumed byte count.
        let h = Hash160::from_stored([0x33; 20]);
        // 64-hex fungible id: payload 77 ≥ 76 → PUSHDATA1 → 106 bytes.
        let fungible = AssetTransfer {
            asset_id: "019e0856aa0f114b9962b9e68a45724a7d90ab6635cf25c744db6ac593982314".into(),
            is_unique: false,
            unique_id: None,
            amount: 150_000_000,
        };
        let s = Script::p2pkh_asset_transfer(h, &fungible).expect("builds");
        assert_eq!(
            Script::asset_transfer_script_len(&fungible).expect("len"),
            s.len(),
        );
        assert_eq!(s.len(), 106, "the vector's script is 106 bytes");
        // 64-hex unique id: +8 uniqueId → payload 85 → 114 bytes.
        let unique = AssetTransfer {
            asset_id: "019e0856aa0f114b9962b9e68a45724a7d90ab6635cf25c744db6ac593982314".into(),
            is_unique: true,
            unique_id: Some(42),
            amount: 100_000_000,
        };
        let s = Script::p2pkh_asset_transfer(h, &unique).expect("builds");
        assert_eq!(
            Script::asset_transfer_script_len(&unique).expect("len"),
            s.len(),
        );
        assert_eq!(s.len(), 114);
        // Short id (payload < 76 → short push): 25 + 1 + 1 + 15 + 1 = 43.
        let short = AssetTransfer {
            asset_id: "AB".into(),
            is_unique: false,
            unique_id: None,
            amount: 123_456,
        };
        let s = Script::p2pkh_asset_transfer(h, &short).expect("builds");
        assert_eq!(
            Script::asset_transfer_script_len(&short).expect("len"),
            s.len(),
        );
    }

    #[test]
    fn p2pkh_asset_transfer_refuses_pushdata2() {
        // A 244-char id makes the payload 257 bytes → PUSHDATA2, which
        // IsAssetScript cannot detect — refuse rather than emit it.
        let h = Hash160::from_stored([0x33; 20]);
        let t = AssetTransfer {
            asset_id: "x".repeat(244),
            is_unique: false,
            unique_id: None,
            amount: 1,
        };
        assert!(Script::p2pkh_asset_transfer(h, &t).is_err());
    }
}
