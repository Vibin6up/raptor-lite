//! BIP39 mnemonics: generation (CSPRNG), validation, entropy↔words and seed
//! derivation with an optional passphrase (spec 13 §"Mnemonics").
//!
//! Core default: 256-bit entropy → 24-word English mnemonic —
//! `hdchain.cpp:92` `CMnemonic::Generate(256)` in the Core reference tree
//! (develop@458a069). Spec 13 permits 12 or 24 words;
//! [`Mnemonic::generate_core_default`] produces the Core default.
//!
//! Secret-handling rule (AGENTS rule 8): neither [`Mnemonic`] nor any value in
//! this module ever prints words, entropy or seed bytes through
//! `Debug`/`Display`.

use std::fmt;
use std::str::FromStr;

use bip39::{Mnemonic as Bip39Mnemonic, WordCount};
use rand::TryRng;
use rand::rngs::SysRng;

use crate::keys::errors::KeyError;

/// A BIP39 English mnemonic (12 or 24 words).
///
/// Construct with [`Mnemonic::generate`] (CSPRNG), [`Mnemonic::from_words`]
/// (parse + checksum-validate) or [`Mnemonic::from_entropy`].
#[derive(Clone)]
pub struct Mnemonic {
    inner: Bip39Mnemonic,
}

impl Mnemonic {
    /// Generate a new English mnemonic from the OS CSPRNG
    /// (`rand::rngs::SysRng`).
    #[inline]
    pub fn generate(word_count: WordCount) -> Result<Self, KeyError> {
        let entropy_bytes = match word_count {
            WordCount::Words12 => 16,
            WordCount::Words15 => 20,
            WordCount::Words18 => 24,
            WordCount::Words21 => 28,
            WordCount::Words24 => 32,
        };
        let mut entropy = vec![0u8; entropy_bytes];
        SysRng
            .try_fill_bytes(&mut entropy)
            .map_err(|_| KeyError::CspRng)?;
        Self::from_entropy(&entropy)
    }

    /// Core's default: 256-bit entropy → 24-word English mnemonic
    /// (`hdchain.cpp:92` `CMnemonic::Generate(256)`).
    #[inline]
    pub fn generate_core_default() -> Result<Self, KeyError> {
        Self::generate(WordCount::Words24)
    }

    /// Parse space-separated words, validating word count, vocabulary and
    /// BIP39 checksum. Typed errors on any failure (bad count →
    /// `bip39::Error::BadWordCount`, unknown word → `UnknownWord`, failed
    /// checksum → `InvalidChecksum`).
    #[inline]
    pub fn from_words(s: &str) -> Result<Self, KeyError> {
        Ok(Self {
            inner: Bip39Mnemonic::from_str(s)?,
        })
    }

    /// Build a mnemonic from raw entropy (128–256 bits in 32-bit steps).
    #[inline]
    pub fn from_entropy(entropy: &[u8]) -> Result<Self, KeyError> {
        Ok(Self {
            inner: Bip39Mnemonic::from_entropy(entropy)?,
        })
    }

    /// The mnemonic as a single space-separated string.
    #[inline]
    pub fn words(&self) -> String {
        self.inner.words().collect::<Vec<_>>().join(" ")
    }

    /// Number of words (12 or 24 for the sizes Core uses).
    #[inline]
    pub fn word_count(&self) -> usize {
        self.inner.word_count()
    }

    /// Recover the entropy bytes from the mnemonic words (BIP39 round-trip).
    #[inline]
    pub fn to_entropy(&self) -> Vec<u8> {
        self.inner.to_entropy()
    }

    /// BIP39 seed: PBKDF2-HMAC-SHA512, 2048 iterations, over
    /// `salt = "mnemonic" + passphrase`. An empty passphrase gives the stock
    /// BIP39 seed — the one Raptoreum Core stores as the HD seed when
    /// `-mnemonicpassphrase` is unset (cross-checked in
    /// `test-vectors/keys/*.json`).
    #[inline]
    pub fn seed(&self, passphrase: &str) -> [u8; 64] {
        self.inner.to_seed(passphrase)
    }
}

impl fmt::Debug for Mnemonic {
    /// Redacted: shows only the word count.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mnemonic")
            .field("words", &self.word_count())
            .finish_non_exhaustive()
    }
}

impl fmt::Display for Mnemonic {
    /// Redacted: never prints the words.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-word mnemonic (english)", self.word_count())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bip39::Error as Bip39Error;

    /// The official BIP39 128-bit zero-entropy vector (the classic spec
    /// example): eleven "abandon" + "about".
    const V12: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    #[test]
    fn core_default_is_24_words() {
        let m = Mnemonic::generate_core_default().expect("CSPRNG generate");
        assert_eq!(m.word_count(), 24);
        let entropy = m.to_entropy();
        assert_eq!(entropy.len(), 32);
        let m2 = Mnemonic::from_entropy(&entropy).expect("rebuild");
        assert_eq!(m.words(), m2.words());
        // independent draws disagree (astronomically likely)
        let n = Mnemonic::generate_core_default().expect("CSPRNG generate");
        assert_ne!(m.words(), n.words());
    }

    #[test]
    fn generate_12_words_round_trips() {
        let m = Mnemonic::generate(WordCount::Words12).expect("CSPRNG generate");
        assert_eq!(m.word_count(), 12);
        assert_eq!(m.to_entropy().len(), 16);
        let m2 = Mnemonic::from_words(&m.words()).expect("reparse");
        assert_eq!(m.to_entropy(), m2.to_entropy());
    }

    #[test]
    fn published_12_word_vector_parses() {
        let m = Mnemonic::from_words(V12).expect("valid vector");
        assert_eq!(m.word_count(), 12);
        // zero-entropy row of the published BIP39 test set
        assert_eq!(m.to_entropy(), vec![0u8; 16]);
    }

    #[test]
    fn bad_checksum_is_typed_error() {
        // Swap the last word: every word stays valid vocabulary, but the
        // checksum no longer holds.
        let words: Vec<&str> = V12.split_whitespace().collect();
        let bad = format!("{} zebra", words[..words.len() - 1].join(" "));
        let err = Mnemonic::from_words(&bad).unwrap_err();
        match err {
            KeyError::Mnemonic(Bip39Error::InvalidChecksum) => {}
            other => panic!("expected InvalidChecksum, got {other:?}"),
        }
    }

    #[test]
    fn bad_word_count_is_typed_error() {
        let err = Mnemonic::from_words("abandon ability able about").unwrap_err();
        match err {
            KeyError::Mnemonic(Bip39Error::BadWordCount(4)) => {}
            other => panic!("expected BadWordCount(4), got {other:?}"),
        }
    }

    #[test]
    fn unknown_word_is_typed_error() {
        // 12 valid-length words of non-vocabulary → UnknownWord (word-count
        // is checked first, so a short string would give BadWordCount).
        let err = Mnemonic::from_words(
            "zzzzz zzzzz zzzzz zzzzz zzzzz zzzzz zzzzz zzzzz zzzzz zzzzz zzzzz zzzzz",
        )
        .unwrap_err();
        match err {
            KeyError::Mnemonic(Bip39Error::UnknownWord(_)) => {}
            other => panic!("expected UnknownWord, got {other:?}"),
        }
    }

    #[test]
    fn bad_entropy_sizes_rejected() {
        match Mnemonic::from_entropy(&[0; 13]).unwrap_err() {
            KeyError::Mnemonic(Bip39Error::BadEntropyBitCount(_)) => {}
            other => panic!("expected BadEntropyBitCount, got {other:?}"),
        }
        match Mnemonic::from_entropy(&[0; 100]).unwrap_err() {
            KeyError::Mnemonic(Bip39Error::BadEntropyBitCount(_)) => {}
            other => panic!("expected BadEntropyBitCount, got {other:?}"),
        }
    }

    #[test]
    fn debug_and_display_hide_words() {
        let m = Mnemonic::from_words(V12).expect("vector");
        let dbg = format!("{m:?}");
        let disp = format!("{m}");
        for w in m.words().split_whitespace() {
            assert!(!dbg.contains(w), "Debug leaks word {w}: {dbg}");
            assert!(!disp.contains(w), "Display leaks word {w}: {disp}");
        }
        assert!(dbg.contains("12"), "{dbg}");
        assert_eq!(disp, "12-word mnemonic (english)");
    }
}
