//! The serialized secret payload: BIP39 mnemonic, BIP39 passphrase,
//! imported WIFs (PLAN §6.2).
//!
//! Wire format (little-endian lengths):
//! ```text
//! [u8 payload_version]
//! [u32le len][mnemonic bytes]          -- space-separated words, UTF-8
//! [u32le len][bip39_passphrase bytes]
//! [u32le wif_count]{[u32le len][wif bytes]}
//! ```
//!
//! Every field is `Zeroizing` (zeroized on drop). There is deliberately no
//! derived `Debug`: the manual impl prints a masked view (lengths only), so
//! a panic or log can never carry secret material (AGENTS rule 8).

use std::fmt;

use zeroize::Zeroizing;

use crate::error::VaultError;

/// Current payload format version.
pub const PAYLOAD_VERSION: u8 = 1;

/// The secrets held by one vault. Construct once, store/load via the
/// [`crate::vault`] API; fields are wiped when the value (and clones) drop.
#[derive(Clone)]
pub struct VaultSecrets {
    mnemonic: Zeroizing<Vec<u8>>,
    bip39_passphrase: Zeroizing<Vec<u8>>,
    imported_wifs: Vec<Zeroizing<Vec<u8>>>,
}

impl VaultSecrets {
    /// Wrap freshly created secrets. Ownership of the input bytes moves in
    /// (they are not copied a second time).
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

    /// Serialize to the on-disk payload (pre-encryption).
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + 3 * (4 + 64) + 16);
        out.push(PAYLOAD_VERSION);
        push_field(&mut out, &self.mnemonic);
        push_field(&mut out, &self.bip39_passphrase);
        out.extend_from_slice(&(self.imported_wifs.len() as u32).to_le_bytes());
        for wif in &self.imported_wifs {
            push_field(&mut out, wif);
        }
        out
    }

    /// Parse a decrypted payload; validates version and all length bounds.
    pub fn deserialize(data: &[u8]) -> Result<Self, VaultError> {
        let mut cur = Cursor { data, pos: 0 };
        let version = cur.u8()?;
        if version != PAYLOAD_VERSION {
            return Err(VaultError::Format("unsupported payload version"));
        }
        let mnemonic = Zeroizing::new(cur.field()?);
        let bip39_passphrase = Zeroizing::new(cur.field()?);
        let count = cur.u32()? as usize;
        let mut imported_wifs: Vec<Zeroizing<Vec<u8>>> = Vec::with_capacity(count);
        for _ in 0..count {
            imported_wifs.push(Zeroizing::new(cur.field()?));
        }
        Ok(Self {
            mnemonic,
            bip39_passphrase,
            imported_wifs,
        })
    }
}

impl fmt::Debug for VaultSecrets {
    /// Masked view: lengths only. Never the material itself.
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
            .finish()
    }
}

fn push_field(out: &mut Vec<u8>, field: &Zeroizing<Vec<u8>>) {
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
