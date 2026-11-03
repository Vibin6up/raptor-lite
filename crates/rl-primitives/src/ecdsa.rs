//! ECDSA over secp256k1 — RFC 6979 deterministic signing, verification, and the
//! low-S / strict-DER policy Raptoreum Core enforces in script checksig
//! (`script/bitcoin-consensus.h` + the low-S check in `CheckSignature`,
//! develop@458a069).
//!
//! This module is the signing side of P1-B3: [`crate::sighash::legacy_sighash`]
//! produces the digest to sign, this module turns that digest into the DER
//! signature bytes that go into a `scriptSig`, and it can verify them back.
//!
//! Policy (enforced on BOTH sign and verify, matching Core):
//! - signatures are DER-encoded (`ECDSASignature` shape: `30 len 02 r 02 s`);
//! - S is normalized to the low half of the order (S <= [`HALF_ORDER`]); a
//!   high-S signature is rejected by [`verify`].
//!
//! Determinism: `secp256k1` 0.29 implements RFC 6979 with SHA-256 as the hash
//! function, so signing the same digest with the same key is byte-identical —
//! the vectors in `test-vectors/sighash/` rely on exactly this (a re-sign must
//! reproduce the recorded signature byte for byte).
//!
//! Secrets (WIF keys, private scalars) never appear in logs, errors, or `Debug`
//! output (AGENTS.md rule 8): [`EcdsaError`] carries no key material, and the
//! WIF/secret helpers take `&str` / owned values but never print them.
//!
//! The `secp256k1` 0.29 crate is the same family that `bitcoin` 0.32 re-exports
//! (AGENTS.md rule 6 allowance); it is allowlisted in `deps-allowlist.toml`.

use secp256k1::{
    Message, PublicKey, Secp256k1, SecretKey,
    ecdsa::{RecoverableSignature, RecoveryId, Signature},
};

/// The secp256k1 group order n (big-endian), the well-known constant
/// `FFFFFFFF…FEBAAEDCE6AF48A03BBFD25E8CD0364141` (Core `src/key.cpp:119`).
pub const ORDER: [u8; 32] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE,
    0xBA, 0xAE, 0xDC, 0xE6, 0xAF, 0x48, 0xA0, 0x3B, 0xBF, 0xD2, 0x5E, 0x8C, 0xD0, 0x36, 0x41, 0x41,
];

/// floor(n / 2) — the maximum S value accepted by Core's low-S rule.
/// Core enforces it in `CPubKey::CheckLowS` (`src/pubkey.cpp`) via
/// `secp256k1_ecdsa_signature_normalize`, which keeps `s` only while
/// `s <= n/2` (strict `2s <= n`; n is odd). Signatures with
/// `s > HALF_ORDER` are non-standard and rejected.
pub const HALF_ORDER: [u8; 32] = [
    0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    0x5D, 0x57, 0x6E, 0x73, 0x57, 0xA4, 0x50, 0x1D, 0xDF, 0xE9, 0x2F, 0x46, 0x68, 0x1B, 0x20, 0xA0,
];

/// Errors for ECDSA operations. No error variant carries key or message
/// material (AGENTS.md rule 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EcdsaError {
    /// The DER blob is not a valid ECDSA signature encoding.
    MalformedDer,
    /// The signature's S value is above [`HALF_ORDER`] (non-standard, rejected).
    HighS,
    /// The signature is well-formed and low-S but does not verify for the
    /// (digest, pubkey) pair.
    InvalidSignature,
    /// A WIF string or hex public key could not be parsed.
    BadKeyEncoding,
    /// Not a well-formed 65-byte compact (recovery) signature: wrong
    /// length, or the 64-byte (r, s) payload is invalid (e.g. zero r/s —
    /// Core's `parse_compact` rejects it too).
    MalformedCompact,
    /// The compact signature parsed, but no public key could be recovered
    /// from it.
    RecoveryFailed,
}

impl std::fmt::Display for EcdsaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            EcdsaError::MalformedDer => "malformed DER signature",
            EcdsaError::HighS => "high-S signature rejected (low-S policy)",
            EcdsaError::InvalidSignature => "signature does not verify",
            EcdsaError::BadKeyEncoding => "key encoding is invalid",
            EcdsaError::MalformedCompact => "malformed compact (recovery) signature",
            EcdsaError::RecoveryFailed => "compact signature did not recover a public key",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for EcdsaError {}

/// Parse a WIF-encoded private key (Core `key_io.cpp` `DecodeSecret` via the
/// B2 codec [`crate::address::wif_parse`]). Tries the regtest prefix first,
/// then the mainnet prefix, so regtest vectors work out of the box. Returns
/// the 32-byte secret; the compressed flag is discarded here (the signing
/// API takes a [`SecretKey`] and the pubkey is derived separately).
pub fn secret_key_from_wif(wif: &str) -> Result<SecretKey, EcdsaError> {
    use crate::network::Params;
    let (key_bytes, _compressed) = match crate::address::wif_parse(wif, &Params::REGTEST) {
        Ok(v) => v,
        Err(_) => match crate::address::wif_parse(wif, &Params::MAINNET) {
            Ok(v) => v,
            Err(_) => return Err(EcdsaError::BadKeyEncoding),
        },
    };
    if key_bytes.len() != 32 {
        return Err(EcdsaError::BadKeyEncoding);
    }
    let mut raw = [0u8; 32];
    raw.copy_from_slice(&key_bytes);
    SecretKey::from_slice(&raw).map_err(|_| EcdsaError::BadKeyEncoding)
}

/// Parse a hex-encoded 33-byte compressed public key.
pub fn pubkey_from_hex(hex: &str) -> Result<PublicKey, EcdsaError> {
    if hex.len() != 66 {
        return Err(EcdsaError::BadKeyEncoding);
    }
    let mut raw = [0u8; 33];
    for i in 0..33 {
        raw[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|_| EcdsaError::BadKeyEncoding)?;
    }
    PublicKey::from_slice(&raw).map_err(|_| EcdsaError::BadKeyEncoding)
}

/// True when `sig`'s S coordinate is within the low half of the order
/// (`s <= HALF_ORDER`) — Core's low-S accept rule.
pub fn is_low_s(sig: &Signature) -> bool {
    let compact = sig.serialize_compact();
    le_bytes_le(&compact[32..], &HALF_ORDER)
}

/// Big-endian unsigned comparison `a <= b` (both 32 bytes).
fn le_bytes_le(a: &[u8], b: &[u8]) -> bool {
    a.cmp(b) <= std::cmp::Ordering::Equal
}

/// `n - s` (mod n) for big-endian 32-byte `s`, returned big-endian.
/// Used to build the high-S twin of a low-S S for tamper tests.
pub(crate) fn neg_mod_order(s: &[u8; 32]) -> [u8; 32] {
    let mut order_le = ORDER;
    order_le.reverse(); // big-endian constant → little-endian limbs
    let mut out = [0u8; 32];
    let mut borrow: u32 = 0;
    for i in 0..32 {
        let oi = order_le[i];
        let si = s[31 - i]; // s is big-endian; walk least significant first
        let (diff, b1) = oi.overflowing_sub(si);
        let (res, b2) = diff.overflowing_sub(borrow as u8);
        borrow = (b1 || b2) as u32;
        out[i] = res;
    }
    debug_assert_eq!(borrow, 0);
    out.reverse(); // LE accumulation → big-endian result
    out
}

/// Normalize a DER signature to low-S: if its S is above [`HALF_ORDER`],
/// re-encode with `s' = n - s`. An already-low-S signature is returned
/// unchanged (byte-identical). A malformed input yields [`EcdsaError::MalformedDer`].
pub fn low_s_normalize(der: &[u8]) -> Result<Vec<u8>, EcdsaError> {
    let sig = Signature::from_der(der).map_err(|_| EcdsaError::MalformedDer)?;
    if is_low_s(&sig) {
        return Ok(der.to_vec());
    }
    let compact = sig.serialize_compact();
    let mut s_arr = [0u8; 32];
    s_arr.copy_from_slice(&compact[32..]);
    let s_neg = neg_mod_order(&s_arr);
    let mut fixed = compact;
    fixed[32..].copy_from_slice(&s_neg);
    let fixed_sig = Signature::from_compact(&fixed).map_err(|_| EcdsaError::MalformedDer)?;
    Ok(fixed_sig.serialize_der().to_vec())
}

/// Deterministic ECDSA sign (RFC 6979, SHA-256). Returns the DER-encoded
/// signature with S already normalized to the low half, exactly the bytes a
/// `scriptSig` would carry before appending the hashtype byte.
///
/// `digest` is the 32-byte message to sign — for tx signing that is the
/// legacy sighash (`Hash256::as_bytes()` of [`crate::sighash::legacy_sighash`]).
/// Byte-identical output for identical (digest, secret) — RFC 6979.
pub fn sign(digest: &[u8; 32], secret: &SecretKey) -> Result<Vec<u8>, EcdsaError> {
    let msg = Message::from_digest_slice(digest).map_err(|_| EcdsaError::MalformedDer)?;
    let secp = Secp256k1::signing_only();
    let sig = secp.sign_ecdsa(&msg, secret);
    let der = sig.serialize_der().to_vec();
    low_s_normalize(&der)
}

/// Verify a DER-encoded ECDSA signature over `digest` for `pubkey`.
///
/// Policy mirror of Core's `CheckSignature` (develop@458a069): the signature
/// must parse as strict DER, carry a low-S value, and satisfy the curve check.
/// A high-S or malformed input is rejected with a specific error; a
/// well-formed-but-wrong signature yields [`EcdsaError::InvalidSignature`].
pub fn verify(digest: &[u8; 32], der: &[u8], pubkey: &PublicKey) -> Result<(), EcdsaError> {
    let sig = Signature::from_der(der).map_err(|_| EcdsaError::MalformedDer)?;
    if !is_low_s(&sig) {
        return Err(EcdsaError::HighS);
    }
    let msg = Message::from_digest_slice(digest).map_err(|_| EcdsaError::MalformedDer)?;
    let secp = Secp256k1::verification_only();
    secp.verify_ecdsa(&msg, &sig, pubkey)
        .map_err(|_| EcdsaError::InvalidSignature)
}

/// Recover a public key from a 65-byte compact (recovery) signature — Core's
/// `CPubKey::RecoverCompact` (`src/pubkey.cpp`, develop@458a069), the
/// verification path for spork signatures (spec 07).
///
/// Layout: `[first: u8, r: 32 big-endian, s: 32 big-endian]`. Core derives
/// `recid = (first - 27) & 3` and the compressed flag `(first - 27) & 4`;
/// the compressed base is 31, so live spork signatures start at `31 + recid`
/// (the captured mainnet and regtest vectors use 31/32). The full recid
/// range 0..=3 is accepted, exactly like Core's parser. The recovered key is
/// returned in the form callers serialize to the 33-byte compressed
/// encoding — spork addresses are P2PKH of compressed keys, so the caller
/// hashes `pubkey.serialize()` for the hash160 comparison.
///
/// `digest` is the 32-byte message hash — for sporks: the sha256d of
/// `varstr("DarkCoin Signed Message:\n") ‖ varstr(message)`
/// (`rl_spv::sporks::message_hash`).
///
/// Errors: [`EcdsaError::MalformedCompact`] when the blob is not exactly
/// 65 bytes or the (r, s) payload is invalid; [`EcdsaError::RecoveryFailed`]
/// when the curve recovery fails. No variant carries message or key material
/// (AGENTS.md rule 8).
pub fn recover_compact(digest: &[u8; 32], sig: &[u8]) -> Result<PublicKey, EcdsaError> {
    if sig.len() != 65 {
        return Err(EcdsaError::MalformedCompact);
    }
    // Core's arithmetic on the leading byte (unsigned char promoted to
    // int): `recid = (first - 27) & 3`. `wrapping_sub` replicates its signed
    // semantics for `first < 27`.
    let off = (sig[0] as i32).wrapping_sub(27);
    let recid = RecoveryId::from_i32(off & 3).map_err(|_| EcdsaError::MalformedCompact)?;
    let rsig = RecoverableSignature::from_compact(&sig[1..], recid)
        .map_err(|_| EcdsaError::MalformedCompact)?;
    let msg = Message::from_digest_slice(digest).map_err(|_| EcdsaError::MalformedCompact)?;
    Secp256k1::verification_only()
        .recover_ecdsa(&msg, &rsig)
        .map_err(|_| EcdsaError::RecoveryFailed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key() -> SecretKey {
        let mut k = [0u8; 32];
        k[0] = 0xC0;
        SecretKey::from_slice(&k).unwrap()
    }

    fn digest(n: u8) -> [u8; 32] {
        [n.wrapping_mul(0x9E) ^ 0x5A; 32]
    }

    #[test]
    fn sign_verify_roundtrip_and_determinism() {
        let key = test_key();
        let pubk = key.public_key(&Secp256k1::signing_only());
        let d = digest(1);
        let der1 = sign(&d, &key).unwrap();
        let der2 = sign(&d, &key).unwrap();
        assert_eq!(der1, der2, "RFC 6979 must be byte-identical");
        assert!(verify(&d, &der1, &pubk).is_ok());
    }

    #[test]
    fn produced_signatures_are_low_s() {
        let key = test_key();
        for i in 0..100u8 {
            let der = sign(&digest(i), &key).unwrap();
            let sig = Signature::from_der(&der).unwrap();
            assert!(is_low_s(&sig), "digest {i}: sign() must emit low-S");
        }
    }

    #[test]
    fn high_s_signature_rejected() {
        let key = test_key();
        let pubk = key.public_key(&Secp256k1::signing_only());
        let d = digest(9);
        let der = sign(&d, &key).unwrap();
        let sig = Signature::from_der(&der).unwrap();
        let compact = sig.serialize_compact();
        let mut s_arr = [0u8; 32];
        s_arr.copy_from_slice(&compact[32..]);
        let s_neg = neg_mod_order(&s_arr);
        assert!(!le_bytes_le(&s_neg, &HALF_ORDER), "n - low_s must be high");
        let mut high = compact;
        high[32..].copy_from_slice(&s_neg);
        let high_der = Signature::from_compact(&high)
            .unwrap()
            .serialize_der()
            .to_vec();
        // mathematically valid point, but policy rejects:
        assert_eq!(verify(&d, &high_der, &pubk), Err(EcdsaError::HighS));
        // and normalization round-trips:
        assert_eq!(low_s_normalize(&high_der).unwrap(), der);
        assert!(verify(&d, &low_s_normalize(&high_der).unwrap(), &pubk).is_ok());
    }

    #[test]
    fn normalize_low_s_is_identity() {
        let key = test_key();
        let der = sign(&digest(5), &key).unwrap();
        assert_eq!(low_s_normalize(&der).unwrap(), der);
    }

    #[test]
    fn half_order_is_order_shifted_right_one() {
        // HALF_ORDER == ORDER >> 1 (integer floor; ORDER is odd).
        let mut half = [0u8; 32];
        for i in 0..32 {
            // ORDER is big-endian: the bit that shifts INTO byte i comes
            // from the LSB of the PREVIOUS (more significant) byte.
            let lower_bit = if i > 0 { (ORDER[i - 1] & 1) << 7 } else { 0 };
            half[i] = (ORDER[i] >> 1) | lower_bit;
        }
        assert_eq!(half, HALF_ORDER);
        // And HALF_ORDER * 2 + 1 == ORDER.
        let mut twice = [0u8; 32];
        let mut carry: u32 = 0;
        for i in (0..32).rev() {
            let v = (HALF_ORDER[i] as u32) * 2 + carry;
            twice[i] = (v & 0xFF) as u8;
            carry = v >> 8;
        }
        assert_eq!(carry, 0);
        let mut plus1 = twice;
        let mut c: u32 = 1;
        for i in (0..32).rev() {
            let v = plus1[i] as u32 + c;
            plus1[i] = (v & 0xFF) as u8;
            c = v >> 8;
        }
        assert_eq!(c, 0);
        assert_eq!(plus1, ORDER);
    }

    #[test]
    fn order_constants_are_the_true_secp256k1_curve_order() {
        // Fable F9 guard: pin the constants against the crate's own curve
        // constant, not merely the mutual ORDER/HALF_ORDER relationship —
        // the two used to agree with each other while both were wrong.
        let n = secp256k1::constants::CURVE_ORDER;
        assert_eq!(ORDER, n, "ORDER must be the true curve order");
        // n >> 1 (n is odd): shift each byte, carrying the previous LSB.
        let mut half = [0u8; 32];
        for (i, b) in half.iter_mut().enumerate() {
            *b = (n[i] >> 1) | (if i > 0 { (n[i - 1] & 1) << 7 } else { 0 });
        }
        assert_eq!(half, HALF_ORDER, "HALF_ORDER must be n >> 1");
    }

    #[test]
    fn der_shape_is_canonical_envelope() {
        let key = test_key();
        let der = sign(&digest(3), &key).unwrap();
        assert_eq!(der[0], 0x30, "DER sequence tag");
        assert!(
            (der.len() >= 8) && (der.len() <= 73),
            "DER length bound: {}",
            der.len()
        );
        assert_eq!(der[1] as usize + 2, der.len(), "outer length covers body");
        assert_eq!(der[2], 0x02, "first integer tag");
        assert!(der[3] as usize >= 1 && der[3] as usize <= 33, "r length");
        let r_end = 2 + 2 + der[3] as usize;
        assert_eq!(der[r_end], 0x02, "second integer tag");
        let s_len = der[r_end + 1] as usize;
        assert!((r_end + 2 + s_len) == der.len(), "s length covers tail");
        assert_ne!(der[4], 0, "canonical r has no leading zero");
        assert_ne!(der[r_end + 2], 0, "canonical s has no leading zero");
    }

    #[test]
    fn malformed_der_rejected() {
        let key = test_key();
        let pubk = key.public_key(&Secp256k1::signing_only());
        assert_eq!(
            verify(&digest(1), &[0x30, 0x03, 0x02, 0x01, 0x01], &pubk),
            Err(EcdsaError::MalformedDer)
        );
        assert_eq!(
            verify(&digest(1), b"not-a-signature-at-all", &pubk),
            Err(EcdsaError::MalformedDer)
        );
        let der = sign(&digest(1), &key).unwrap();
        let mut trunc = der.clone();
        trunc.pop();
        assert_eq!(
            verify(&digest(1), &trunc, &pubk),
            Err(EcdsaError::MalformedDer)
        );
    }

    #[test]
    fn wrong_pubkey_fails_verify() {
        let key = test_key();
        let other = SecretKey::from_slice(&[0x42u8; 32]).unwrap();
        let der = sign(&digest(7), &key).unwrap();
        assert_eq!(
            verify(
                &digest(7),
                &der,
                &other.public_key(&Secp256k1::signing_only())
            ),
            Err(EcdsaError::InvalidSignature)
        );
    }

    #[test]
    fn wif_and_pubkey_parsers() {
        let key = test_key();
        // Regtest- and mainnet-prefixed WIFs (built via the B2 codec) both
        // parse; garbage does not.
        let wif_t =
            crate::address::wif_encode(&key.secret_bytes(), true, &crate::network::Params::REGTEST);
        assert_eq!(secret_key_from_wif(&wif_t).unwrap(), key);
        let wif_m =
            crate::address::wif_encode(&key.secret_bytes(), true, &crate::network::Params::MAINNET);
        assert_eq!(secret_key_from_wif(&wif_m).unwrap(), key);
        assert_eq!(
            secret_key_from_wif("cMcNsq9bogus"),
            Err(EcdsaError::BadKeyEncoding)
        );
        let pubk = key.public_key(&Secp256k1::signing_only());
        let raw = pubk.serialize();
        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(pubkey_from_hex(&hex).unwrap(), pubk);
        assert_eq!(pubkey_from_hex("00"), Err(EcdsaError::BadKeyEncoding));
        let der = sign(&digest(8), &key).unwrap();
        assert!(verify(&digest(8), &der, &pubkey_from_hex(&hex).unwrap()).is_ok());
    }

    #[test]
    fn recover_compact_roundtrip_and_rejects() {
        let key = test_key();
        let pubk = key.public_key(&Secp256k1::signing_only());
        let d = digest(7);
        // Sign via the direct recovery API (test-only usage) and wrap it in
        // Core's 65-byte form: compressed base 31 + recid, then r ‖ s.
        let msg = Message::from_digest_slice(&d).unwrap();
        let rs = Secp256k1::signing_only().sign_ecdsa_recoverable(&msg, &key);
        let (recid, compact) = rs.serialize_compact();
        let mut blob = Vec::with_capacity(65);
        blob.push(31 + recid.to_i32() as u8);
        blob.extend_from_slice(&compact);
        assert_eq!(recover_compact(&d, &blob).unwrap(), pubk);

        // A wrong digest still recovers a point — but never the signer's.
        let other = recover_compact(&digest(8), &blob).unwrap();
        assert_ne!(other, pubk);

        // Wrong lengths are malformed.
        assert_eq!(
            recover_compact(&d, &blob[..64]),
            Err(EcdsaError::MalformedCompact)
        );
        assert_eq!(
            recover_compact(&d, b"short"),
            Err(EcdsaError::MalformedCompact)
        );

        // Leading byte 33 → recid 2: accepted by Core's parser (full range
        // 0..=3), and recovers a different point — never the signer's.
        let mut recid2 = blob.clone();
        recid2[0] = 33;
        match recover_compact(&d, &recid2) {
            Err(EcdsaError::RecoveryFailed | EcdsaError::MalformedCompact) => {}
            Ok(pk) => assert_ne!(pk, pubk),
            Err(other) => panic!("unexpected variant from recover_compact: {other:?}"),
        }

        // Corrupt r/s: recovery either fails or yields a different key —
        // never the signer.
        let mut bad = blob.clone();
        bad[10] ^= 0x40;
        match recover_compact(&d, &bad) {
            Err(EcdsaError::RecoveryFailed | EcdsaError::MalformedCompact) => {}
            Ok(pk) => assert_ne!(pk, pubk),
            Err(other) => panic!("unexpected variant from recover_compact: {other:?}"),
        }
    }
}
