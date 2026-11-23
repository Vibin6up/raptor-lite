//! The serialized secret payload: BIP39 mnemonic, BIP39 passphrase,
//! imported WIFs (PLAN §6.2), plus the tagged extensions of payload
//! version 2 (card P6-V16b).
//!
//! Wire format (little-endian lengths):
//! ```text
//! [u8 payload_version]
//! [u32le len][mnemonic bytes]          -- space-separated words, UTF-8
//! [u32le len][bip39_passphrase bytes]
//! [u32le wif_count]{[u32le len][wif bytes]}
//! -- version 2 only:
//! [u32le ext_count]{[u8 tag][u32le len][bytes]}
//! ```
//!
//! Extension tags (version 2):
//!
//! | Tag | Content | Length |
//! |---|---|---|
//! | 1 | the default account's xpub, UTF-8 (finding 047: the plain `keys` row is checked against it) | any |
//! | 2 | flags; bit 0 = "Ask again before sending" is OFF (finding 011) | 1 |
//! | 3 | the authenticator (TOTP) secret (finding 066) | 20 |
//! | 4 | the hash of the one reset code (finding 066) | 32 |
//! | 5 | the reset record: i64 LE Unix seconds + kind byte (1 words, 2 code) | 9 |
//!
//! A version 1 payload (every vault written before this card) still loads:
//! no xpub copy, "ask again" on, two-step unlock off. Writes are always
//! version 2. A tag this build does not know is kept and written back
//! unchanged, so a later field needs no version bump. A duplicate tag, a
//! wrong length for a known tag, or bytes after the last extension are
//! `VaultError::Format`.
//!
//! This is the **payload** version, inside the ciphertext. The envelope
//! (its own version byte, the KDF parameters, the salt) is `blob.rs` and is
//! not touched by these fields.
//!
//! Every secret field is `Zeroizing` (zeroized on drop). There is
//! deliberately no derived `Debug`: the manual impl prints a masked view
//! (lengths and on/off only), so a panic or log can never carry secret
//! material (AGENTS rule 8).

use std::fmt;

use zeroize::Zeroizing;

use crate::error::VaultError;
use crate::second_factor::ResetKind;

/// Current payload format version (written by [`VaultSecrets::serialize`]).
pub const PAYLOAD_VERSION: u8 = 2;
/// The first payload version: the three base fields, no extensions.
const PAYLOAD_V1: u8 = 1;

/// Length of the authenticator secret (RFC 4226's recommended 160 bits).
pub const TOTP_SECRET_LEN: usize = 20;
/// Length of the reset-code hash (SHA-256).
pub const RESET_HASH_LEN: usize = 32;

const TAG_ACCOUNT_XPUB: u8 = 1;
const TAG_FLAGS: u8 = 2;
const TAG_TOTP_SECRET: u8 = 3;
const TAG_RESET_HASH: u8 = 4;
const TAG_RESET_RECORD: u8 = 5;

/// Flags bit 0: "Ask again before sending" is OFF. Zero (the default, and
/// every version 1 payload) means ON.
const FLAG_ASK_AGAIN_OFF: u8 = 0b0000_0001;
/// Length of the reset record: i64 seconds + the kind byte.
const RESET_RECORD_LEN: usize = 9;

/// The secrets held by one vault. Construct once, store/load via the
/// [`crate::vault`] API; fields are wiped when the value (and clones) drop.
#[derive(Clone)]
pub struct VaultSecrets {
    mnemonic: Zeroizing<Vec<u8>>,
    bip39_passphrase: Zeroizing<Vec<u8>>,
    imported_wifs: Vec<Zeroizing<Vec<u8>>>,
    /// Tag 1. Public material, kept here for its integrity, not secrecy.
    account_xpub: Option<String>,
    /// Tag 2, the whole byte: bits this build does not know are kept.
    flags: u8,
    /// Tag 3.
    totp_secret: Option<Zeroizing<[u8; TOTP_SECRET_LEN]>>,
    /// Tag 4.
    reset_hash: Option<Zeroizing<[u8; RESET_HASH_LEN]>>,
    /// Tag 5.
    reset_record: Option<(i64, ResetKind)>,
    /// Extensions with a tag this build does not know, in stored order.
    unknown: Vec<(u8, Zeroizing<Vec<u8>>)>,
}

impl VaultSecrets {
    /// Wrap freshly created secrets. Ownership of the input bytes moves in
    /// (they are not copied a second time). The extension fields start at
    /// their defaults: no xpub copy, "ask again" on, two-step unlock off.
    pub fn new(
        mnemonic: impl Into<Vec<u8>>,
        bip39_passphrase: impl Into<Vec<u8>>,
        imported_wifs: Vec<Vec<u8>>,
    ) -> Self {
        let mnemonic = Zeroizing::new(mnemonic.into());
        let bip39_passphrase = Zeroizing::new(bip39_passphrase.into());
        let imported_wifs = imported_wifs.into_iter().map(Zeroizing::new).collect();
        Self {
            mnemonic,
            bip39_passphrase,
            imported_wifs,
            account_xpub: None,
            flags: 0,
            totp_secret: None,
            reset_hash: None,
            reset_record: None,
            unknown: Vec::new(),
        }
    }

    /// The BIP39 mnemonic (space-separated words, UTF-8).
    pub fn mnemonic(&self) -> &[u8] {
        &self.mnemonic
    }

    /// The BIP39 passphrase ("25th word"); empty when unset.
    pub fn bip39_passphrase(&self) -> &[u8] {
        &self.bip39_passphrase
    }

    /// Imported WIF private keys (one entry each, opaque bytes).
    pub fn imported_wifs(&self) -> &[Zeroizing<Vec<u8>>] {
        &self.imported_wifs
    }

    /// The default account's xpub as bound into the vault (finding 047);
    /// `None` for a wallet without one, and for a version 1 payload.
    pub fn account_xpub(&self) -> Option<&str> {
        self.account_xpub.as_deref()
    }

    /// Bind (or clear) the default account's xpub.
    pub fn set_account_xpub(&mut self, xpub: Option<String>) {
        self.account_xpub = xpub;
    }

    /// "Ask again before sending" (finding 011). On unless it was turned
    /// off through a vault write, which needs the password.
    pub fn ask_again(&self) -> bool {
        self.flags & FLAG_ASK_AGAIN_OFF == 0
    }

    /// Set "Ask again before sending".
    pub fn set_ask_again(&mut self, on: bool) {
        if on {
            self.flags &= !FLAG_ASK_AGAIN_OFF;
        } else {
            self.flags |= FLAG_ASK_AGAIN_OFF;
        }
    }

    /// The authenticator secret; `Some` means two-step unlock is on.
    pub fn totp_secret(&self) -> Option<&[u8; TOTP_SECRET_LEN]> {
        self.totp_secret.as_deref()
    }

    /// The hash of the one reset code (wallets without recovery words).
    pub fn reset_hash(&self) -> Option<&[u8; RESET_HASH_LEN]> {
        self.reset_hash.as_deref()
    }

    /// Turn two-step unlock on: store the authenticator secret and, for a
    /// wallet without recovery words, the reset-code hash. Replaces any
    /// earlier pair.
    pub fn set_second_factor(
        &mut self,
        secret: &[u8; TOTP_SECRET_LEN],
        reset_hash: Option<&[u8; RESET_HASH_LEN]>,
    ) {
        self.totp_secret = Some(Zeroizing::new(*secret));
        self.reset_hash = reset_hash.map(|h| Zeroizing::new(*h));
    }

    /// Turn two-step unlock off: the secret and the reset-code hash go.
    pub fn clear_second_factor(&mut self) {
        self.totp_secret = None;
        self.reset_hash = None;
    }

    /// When and how two-step unlock was last reset (Unix seconds, kind);
    /// kept until it is turned on again, so an owner who did not do it
    /// notices.
    pub fn second_factor_reset(&self) -> Option<(i64, ResetKind)> {
        self.reset_record
    }

    /// Set or clear the reset record.
    pub fn set_second_factor_reset(&mut self, record: Option<(i64, ResetKind)>) {
        self.reset_record = record;
    }

    /// The extensions to write, known tags first in tag order, then the
    /// unknown ones as stored. A field at its default writes no extension.
    fn extensions(&self) -> Vec<(u8, Zeroizing<Vec<u8>>)> {
        let mut ext: Vec<(u8, Zeroizing<Vec<u8>>)> = Vec::new();
        if let Some(xpub) = &self.account_xpub {
            ext.push((TAG_ACCOUNT_XPUB, Zeroizing::new(xpub.as_bytes().to_vec())));
        }
        if self.flags != 0 {
            ext.push((TAG_FLAGS, Zeroizing::new(vec![self.flags])));
        }
        if let Some(secret) = &self.totp_secret {
            ext.push((TAG_TOTP_SECRET, Zeroizing::new(secret.to_vec())));
        }
        if let Some(hash) = &self.reset_hash {
            ext.push((TAG_RESET_HASH, Zeroizing::new(hash.to_vec())));
        }
        if let Some((at, kind)) = self.reset_record {
            let mut rec = Vec::with_capacity(RESET_RECORD_LEN);
            rec.extend_from_slice(&at.to_le_bytes());
            rec.push(kind.as_byte());
            ext.push((TAG_RESET_RECORD, Zeroizing::new(rec)));
        }
        ext.extend(self.unknown.iter().cloned());
        ext
    }

    /// Serialize to the on-disk payload (pre-encryption), always version 2.
    /// The buffer is reserved once at its final size, so no partial copy of
    /// the secrets is left behind by a reallocation; the caller wraps it in
    /// `Zeroizing`.
    pub fn serialize(&self) -> Vec<u8> {
        let ext = self.extensions();
        let wifs: usize = self.imported_wifs.iter().map(|w| 4 + w.len()).sum();
        let exts: usize = ext.iter().map(|(_, v)| 1 + 4 + v.len()).sum();
        let size =
            1 + 4 + self.mnemonic.len() + 4 + self.bip39_passphrase.len() + 4 + wifs + 4 + exts;
        let mut out = Vec::with_capacity(size);
        out.push(PAYLOAD_VERSION);
        push_field(&mut out, &self.mnemonic);
        push_field(&mut out, &self.bip39_passphrase);
        out.extend_from_slice(&(self.imported_wifs.len() as u32).to_le_bytes());
        for wif in &self.imported_wifs {
            push_field(&mut out, wif);
        }
        out.extend_from_slice(&(ext.len() as u32).to_le_bytes());
        for (tag, value) in &ext {
            out.push(*tag);
            push_field(&mut out, value);
        }
        out
    }

    /// Parse a decrypted payload; validates version and all length bounds.
    pub fn deserialize(data: &[u8]) -> Result<Self, VaultError> {
        let mut cur = Cursor { data, pos: 0 };
        let version = cur.u8()?;
        if version != PAYLOAD_V1 && version != PAYLOAD_VERSION {
            return Err(VaultError::Format("unsupported payload version"));
        }
        let mnemonic = Zeroizing::new(cur.field()?);
        let bip39_passphrase = Zeroizing::new(cur.field()?);
        let count = cur.u32()? as usize;
        // Each entry needs at least its 4-byte length: a hostile count
        // cannot reserve more than the payload could hold.
        let mut imported_wifs: Vec<Zeroizing<Vec<u8>>> =
            Vec::with_capacity(count.min(cur.remaining() / 4));
        for _ in 0..count {
            imported_wifs.push(Zeroizing::new(cur.field()?));
        }
        let mut secrets = Self {
            mnemonic,
            bip39_passphrase,
            imported_wifs,
            account_xpub: None,
            flags: 0,
            totp_secret: None,
            reset_hash: None,
            reset_record: None,
            unknown: Vec::new(),
        };
        if version == PAYLOAD_V1 {
            // Version 1 ends with its base fields.
            return Ok(secrets);
        }
        let ext_count = cur.u32()?;
        let mut seen = [false; 256];
        for _ in 0..ext_count {
            let tag = cur.u8()?;
            let value = Zeroizing::new(cur.field()?);
            if std::mem::replace(&mut seen[usize::from(tag)], true) {
                return Err(VaultError::Format("duplicate payload extension"));
            }
            secrets.apply_extension(tag, value)?;
        }
        if cur.remaining() != 0 {
            return Err(VaultError::Format("bytes after the last payload extension"));
        }
        Ok(secrets)
    }

    /// Store one parsed extension; a known tag with the wrong length or
    /// content is a format error.
    fn apply_extension(&mut self, tag: u8, value: Zeroizing<Vec<u8>>) -> Result<(), VaultError> {
        match tag {
            TAG_ACCOUNT_XPUB => {
                let s = std::str::from_utf8(&value)
                    .map_err(|_| VaultError::Format("account xpub is not UTF-8"))?;
                self.account_xpub = Some(s.to_owned());
            }
            TAG_FLAGS => {
                let [flags] = value.as_slice() else {
                    return Err(VaultError::Format("flags extension has the wrong length"));
                };
                self.flags = *flags;
            }
            TAG_TOTP_SECRET => {
                let secret: [u8; TOTP_SECRET_LEN] = value
                    .as_slice()
                    .try_into()
                    .map_err(|_| VaultError::Format("authenticator secret has the wrong length"))?;
                self.totp_secret = Some(Zeroizing::new(secret));
            }
            TAG_RESET_HASH => {
                let hash: [u8; RESET_HASH_LEN] = value
                    .as_slice()
                    .try_into()
                    .map_err(|_| VaultError::Format("reset-code hash has the wrong length"))?;
                self.reset_hash = Some(Zeroizing::new(hash));
            }
            TAG_RESET_RECORD => {
                let rec: [u8; RESET_RECORD_LEN] = value
                    .as_slice()
                    .try_into()
                    .map_err(|_| VaultError::Format("reset record has the wrong length"))?;
                let at = i64::from_le_bytes([
                    rec[0], rec[1], rec[2], rec[3], rec[4], rec[5], rec[6], rec[7],
                ]);
                let kind = ResetKind::from_byte(rec[8])
                    .ok_or(VaultError::Format("reset record has an unknown kind"))?;
                self.reset_record = Some((at, kind));
            }
            other => self.unknown.push((other, value)),
        }
        Ok(())
    }
}

impl fmt::Debug for VaultSecrets {
    /// Masked view: lengths and on/off only. Never the material itself.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultSecrets")
            .field(
                "mnemonic",
                &format!("<redacted {} bytes>", self.mnemonic.len()),
            )
            .field(
                "bip39_passphrase",
                &format!("<redacted {} bytes>", self.bip39_passphrase.len()),
            )
            .field(
                "imported_wifs",
                &format!("{} entries", self.imported_wifs.len()),
            )
            .field("account_xpub", &self.account_xpub.is_some())
            .field("ask_again", &self.ask_again())
            .field("second_factor", &self.totp_secret.is_some())
            .field("reset_hash", &self.reset_hash.is_some())
            .field("reset_record", &self.reset_record.is_some())
            .field("unknown_extensions", &self.unknown.len())
            .finish()
    }
}

fn push_field(out: &mut Vec<u8>, field: &[u8]) {
    out.extend_from_slice(&(field.len() as u32).to_le_bytes());
    out.extend_from_slice(field);
}

/// Bounds-checked cursor over the payload; every read fails as
/// `VaultError::Format` rather than panicking on truncated data.
struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], VaultError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(VaultError::Format("payload length overflow"))?;
        if end > self.data.len() {
            return Err(VaultError::Format("truncated payload"));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn u8(&mut self) -> Result<u8, VaultError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, VaultError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn field(&mut self) -> Result<Vec<u8>, VaultError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test data only: short stand-ins, not real words or keys.
    const MN: &[u8] = b"alpha beta gamma";
    const PASS: &[u8] = b"pp";
    const WIF_A: &[u8] = b"wif-a";
    const WIF_B: &[u8] = b"wif-bb";
    const XPUB: &str = "xpub-test-value";
    const TOTP: [u8; TOTP_SECRET_LEN] = [0xA5; TOTP_SECRET_LEN];
    const HASH: [u8; RESET_HASH_LEN] = [0x5A; RESET_HASH_LEN];

    fn field(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(bytes);
    }

    /// The base fields exactly as payload version 1 wrote them (the layout
    /// frozen before this card), with the given version byte.
    fn base(version: u8) -> Vec<u8> {
        let mut out = vec![version];
        field(&mut out, MN);
        field(&mut out, PASS);
        out.extend_from_slice(&2u32.to_le_bytes());
        field(&mut out, WIF_A);
        field(&mut out, WIF_B);
        out
    }

    /// A version 2 payload: the base fields plus the given extensions.
    fn v2(ext: &[(u8, &[u8])]) -> Vec<u8> {
        let mut out = base(2);
        out.extend_from_slice(&(ext.len() as u32).to_le_bytes());
        for (tag, value) in ext {
            out.push(*tag);
            field(&mut out, value);
        }
        out
    }

    fn fixture() -> VaultSecrets {
        VaultSecrets::new(
            MN.to_vec(),
            PASS.to_vec(),
            vec![WIF_A.to_vec(), WIF_B.to_vec()],
        )
    }

    fn format_error(data: &[u8]) -> &'static str {
        match VaultSecrets::deserialize(data) {
            Err(VaultError::Format(msg)) => msg,
            Err(other) => panic!("expected a format error, got {other:?}"),
            Ok(_) => panic!("expected a format error, but the payload parsed"),
        }
    }

    #[test]
    fn a_version_1_payload_loads_with_the_defaults() {
        // The frozen version 1 bytes, written out by hand.
        let v1 = base(1);
        assert_eq!(v1[0], 1);
        let s = VaultSecrets::deserialize(&v1).unwrap();
        assert_eq!(s.mnemonic(), MN);
        assert_eq!(s.bip39_passphrase(), PASS);
        let wifs: Vec<&[u8]> = s.imported_wifs().iter().map(|w| w.as_slice()).collect();
        assert_eq!(wifs, vec![WIF_A, WIF_B]);
        assert_eq!(s.account_xpub(), None);
        assert!(s.ask_again(), "version 1 means ask again is on");
        assert!(s.totp_secret().is_none(), "version 1 has no second factor");
        assert!(s.reset_hash().is_none());
        assert!(s.second_factor_reset().is_none());
        // It is written back as version 2 with no extensions.
        assert_eq!(s.serialize(), v2(&[]));
    }

    #[test]
    fn new_secrets_serialize_as_version_2_with_no_extensions() {
        let bytes = fixture().serialize();
        assert_eq!(bytes[0], PAYLOAD_VERSION);
        assert_eq!(bytes, v2(&[]));
    }

    #[test]
    fn every_extension_round_trips() {
        let mut s = fixture();
        s.set_account_xpub(Some(XPUB.to_owned()));
        s.set_ask_again(false);
        s.set_second_factor(&TOTP, Some(&HASH));
        s.set_second_factor_reset(Some((1_700_000_000, ResetKind::Code)));

        let mut record = 1_700_000_000i64.to_le_bytes().to_vec();
        record.push(2);
        let want = v2(&[
            (1, XPUB.as_bytes()),
            (2, &[1]),
            (3, &TOTP),
            (4, &HASH),
            (5, &record),
        ]);
        let bytes = s.serialize();
        assert_eq!(bytes, want);

        let back = VaultSecrets::deserialize(&bytes).unwrap();
        assert_eq!(back.mnemonic(), MN);
        assert_eq!(back.account_xpub(), Some(XPUB));
        assert!(!back.ask_again());
        assert_eq!(back.totp_secret(), Some(&TOTP));
        assert_eq!(back.reset_hash(), Some(&HASH));
        assert_eq!(
            back.second_factor_reset(),
            Some((1_700_000_000, ResetKind::Code))
        );
        assert_eq!(back.serialize(), bytes);
    }

    #[test]
    fn setters_clear_what_they_set() {
        let mut s = VaultSecrets::new(MN.to_vec(), Vec::new(), Vec::new());
        s.set_second_factor(&TOTP, Some(&HASH));
        s.set_second_factor(&TOTP, None);
        assert!(s.reset_hash().is_none(), "a new pair replaces the old hash");
        s.clear_second_factor();
        assert!(s.totp_secret().is_none());
        s.set_ask_again(false);
        s.set_ask_again(true);
        s.set_account_xpub(Some(XPUB.to_owned()));
        s.set_account_xpub(None);
        s.set_second_factor_reset(Some((5, ResetKind::Words)));
        s.set_second_factor_reset(None);
        let mut want = vec![2u8];
        field(&mut want, MN);
        field(&mut want, b"");
        want.extend_from_slice(&0u32.to_le_bytes());
        want.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(s.serialize(), want, "back at the defaults: no extension");
    }

    #[test]
    fn an_unknown_tag_is_kept_and_written_back() {
        // Tag 200 and an unknown flag bit: a later build's fields.
        let bytes = v2(&[(2, &[0b1000_0000]), (3, &TOTP), (200, b"later-field")]);
        let mut s = VaultSecrets::deserialize(&bytes).unwrap();
        assert!(
            s.ask_again(),
            "an unknown flag bit does not turn ask-again off"
        );
        assert_eq!(s.serialize(), bytes, "unchanged on the way back");
        // A change to a known field keeps the unknown tag and the unknown bit.
        s.set_ask_again(false);
        s.clear_second_factor();
        assert_eq!(
            s.serialize(),
            v2(&[(2, &[0b1000_0001]), (200, b"later-field")])
        );
    }

    #[test]
    fn a_duplicate_tag_is_refused() {
        for dup in [
            v2(&[(3, &TOTP), (3, &TOTP)]),
            v2(&[(200, b"a"), (200, b"b")]),
        ] {
            assert_eq!(format_error(&dup), "duplicate payload extension");
        }
    }

    #[test]
    fn a_known_tag_with_the_wrong_length_or_content_is_refused() {
        let cases: [(u8, &[u8], &str); 8] = [
            (1, &[0xFF, 0xFE], "account xpub is not UTF-8"),
            (2, &[], "flags extension has the wrong length"),
            (2, &[0, 0], "flags extension has the wrong length"),
            (3, &[0; 19], "authenticator secret has the wrong length"),
            (3, &[0; 21], "authenticator secret has the wrong length"),
            (4, &[0; 31], "reset-code hash has the wrong length"),
            (5, &[0; 8], "reset record has the wrong length"),
            (
                5,
                &[0, 0, 0, 0, 0, 0, 0, 0, 3],
                "reset record has an unknown kind",
            ),
        ];
        for (tag, value, want) in cases {
            assert_eq!(format_error(&v2(&[(tag, value)])), want, "tag {tag}");
        }
    }

    #[test]
    fn trailing_or_missing_bytes_are_refused() {
        let mut trailing = v2(&[(3, &TOTP)]);
        trailing.push(0);
        assert_eq!(
            format_error(&trailing),
            "bytes after the last payload extension"
        );
        // Version 2 without its extension count.
        assert_eq!(format_error(&base(2)), "truncated payload");
        // An extension count larger than what follows.
        let mut short = base(2);
        short.extend_from_slice(&3u32.to_le_bytes());
        assert_eq!(format_error(&short), "truncated payload");
        // An extension whose length runs past the end.
        let mut cut = base(2);
        cut.extend_from_slice(&1u32.to_le_bytes());
        cut.push(3);
        cut.extend_from_slice(&20u32.to_le_bytes());
        cut.extend_from_slice(&[0; 5]);
        assert_eq!(format_error(&cut), "truncated payload");
        // A hostile WIF count reserves nothing and fails typed.
        let mut hostile = vec![2u8];
        field(&mut hostile, MN);
        field(&mut hostile, PASS);
        hostile.extend_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(format_error(&hostile), "truncated payload");
    }

    #[test]
    fn other_versions_are_refused() {
        for v in [0u8, 3, 255] {
            assert_eq!(format_error(&base(v)), "unsupported payload version");
        }
    }

    #[test]
    fn debug_shows_no_material() {
        let mut s = fixture();
        s.set_account_xpub(Some(XPUB.to_owned()));
        s.set_second_factor(&TOTP, Some(&HASH));
        let text = format!("{s:?}");
        assert!(text.contains("second_factor: true"), "{text}");
        assert!(!text.contains("alpha"), "{text}");
        assert!(!text.contains(XPUB), "{text}");
        assert!(!text.contains("wif-a"), "{text}");
    }
}
