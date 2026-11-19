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
//! `Debug`/`Display`. P6-W1 (PLAN §6.2): the mnemonic itself, and the
//! buffers [`Mnemonic::words`], [`Mnemonic::to_entropy`] and
//! [`Mnemonic::seed`] return, zeroize on drop. P6-F006 item 4: the CSPRNG
//! entropy buffer in [`Mnemonic::generate`] is a `Zeroizing` vec, so the 32
//! bytes that ARE the wallet wipe when `generate` returns.

use std::fmt;
use std::str::FromStr;

use bip39::{Mnemonic as Bip39Mnemonic, WordCount};
use rand::TryRng;
use rand::rngs::SysRng;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::keys::errors::KeyError;

/// A BIP39 English mnemonic (12 or 24 words).
///
/// Construct with [`Mnemonic::generate`] (CSPRNG), [`Mnemonic::from_words`]
/// (parse + checksum-validate) or [`Mnemonic::from_entropy`].
///
/// The stored words wipe on drop (P6-W1): `Mnemonic` implements
/// [`ZeroizeOnDrop`] and zeroes the inner `bip39::Mnemonic` (which derives
/// `ZeroizeOnDrop` under its `zeroize` feature).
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
        let mut entropy = Zeroizing::new(vec![0u8; entropy_bytes]);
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
    ///
    /// Returns a [`Zeroizing`] wrapper (P6-W1): the copy wipes when the
    /// caller is done with it.
    #[inline]
    pub fn words(&self) -> Zeroizing<String> {
        Zeroizing::new(self.inner.words().collect::<Vec<_>>().join(" "))
    }

    /// Number of words (12 or 24 for the sizes Core uses).
    #[inline]
    pub fn word_count(&self) -> usize {
        self.inner.word_count()
    }

    /// Recover the entropy bytes from the mnemonic words (BIP39 round-trip).
    ///
    /// Returns a [`Zeroizing`] wrapper (P6-F006 item 4): the entropy is the
    /// whole wallet, so the copy wipes when the caller drops it.
    #[inline]
    pub fn to_entropy(&self) -> Zeroizing<Vec<u8>> {
        Zeroizing::new(self.inner.to_entropy())
    }

    /// BIP39 seed: PBKDF2-HMAC-SHA512, 2048 iterations, over
    /// `salt = "mnemonic" + passphrase`. An empty passphrase gives the stock
    /// BIP39 seed — the one Raptoreum Core stores as the HD seed when
    /// `-mnemonicpassphrase` is unset (cross-checked in
    /// `test-vectors/keys/*.json`).
    ///
    /// Returns a [`Zeroizing`] wrapper (P6-W1): the 64 seed bytes wipe when
    /// the caller drops them.
    #[inline]
    pub fn seed(&self, passphrase: &str) -> Zeroizing<[u8; 64]> {
        Zeroizing::new(self.inner.to_seed(passphrase))
    }
}

impl Zeroize for Mnemonic {
    /// Wipe the stored words in place (idempotent); [`Drop`] runs this.
    fn zeroize(&mut self) {
        self.inner.zeroize();
    }
}

impl ZeroizeOnDrop for Mnemonic {}

impl Drop for Mnemonic {
    fn drop(&mut self) {
        // Zero explicitly so the wipe lives in this type (the inner
        // `bip39::Mnemonic` derives `ZeroizeOnDrop` under its `zeroize`
        // feature, but we do not rely on the derive alone) (P6-W1).
        self.inner.zeroize();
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
        assert_eq!(m.to_entropy().as_slice(), [0u8; 16].as_slice());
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

    /// P6-W1 (P3 Fable F3): `words()` and `seed()` hand back zeroizing
    /// wrappers (PLAN §6.2), and running their wipe leaves all-zero buffers.
    #[test]
    fn words_and_seed_are_zeroizing_and_wipe() {
        let m = Mnemonic::from_words(V12).expect("vector");

        // Type pins: both accessors return Zeroizing.
        let words: Zeroizing<String> = m.words();
        let seed: Zeroizing<[u8; 64]> = m.seed("");
        assert_eq!(words.as_str(), V12);
        assert_eq!(seed.len(), 64);
        assert!(seed.iter().any(|&b| b != 0), "seed must not be all-zero");

        // The exact call each wrapper's Drop runs, on clones — the
        // originals stay intact until they drop.
        let mut words2 = words.clone();
        let mut seed2 = seed.clone();
        words2.zeroize();
        seed2.zeroize();
        assert!(words2.as_str().bytes().all(|b| b == 0));
        assert!(seed2.iter().all(|&b| b == 0));
        assert_eq!(words.as_str(), V12);
        assert!(seed.iter().any(|&b| b != 0));
    }

    /// P6-W1: compile-time pin that the mnemonic types wipe on drop.
    #[test]
    fn mnemonic_is_zeroize_on_drop() {
        fn pin<T: ZeroizeOnDrop>() {}
        pin::<Mnemonic>();
        pin::<Bip39Mnemonic>(); // bip39's own derive, enabled by the feature
        pin::<Zeroizing<String>>();
        pin::<Zeroizing<[u8; 64]>>();
        pin::<Zeroizing<Vec<u8>>>(); // P6-F006 item 4: to_entropy
    }

    /// P6-F006 item 4: `to_entropy` hands back a `Zeroizing` vec — the
    /// entropy (the whole wallet) wipes on drop. Verified through the exact
    /// call the wrapper's `Drop` runs on a clone, while the original stays
    /// intact. A CSPRNG draw is used so the pre-wipe buffer is non-zero.
    #[test]
    fn to_entropy_is_zeroizing_and_wipes() {
        let m = Mnemonic::generate(WordCount::Words12).expect("CSPRNG generate");
        let entropy: Zeroizing<Vec<u8>> = m.to_entropy(); // type pin
        assert_eq!(entropy.len(), 16);
        assert!(
            entropy.iter().any(|&b| b != 0),
            "fresh entropy must not be all-zero"
        );
        let mut e2 = entropy.clone();
        e2.zeroize(); // the exact call the wrapper's Drop runs
        assert!(e2.as_slice().iter().all(|&b| b == 0), "clone must be wiped");
        assert!(
            entropy.iter().any(|&b| b != 0),
            "original untouched until it drops"
        );
    }

    /// P6-W1: the wipe the `Drop` impl runs zeroes the stored word indices
    /// in place (verified while the value still lives — freed memory is
    /// never read). The indices ARE the secret: a wiped mnemonic renders
    /// only vocabulary position 0.
    #[test]
    fn mnemonic_zeroize_wipes_the_words_in_place() {
        let mut m = Mnemonic::from_words(V12).expect("vector");
        assert_eq!(m.words().as_str(), V12);
        let before: Vec<usize> = m.inner.word_indices().collect();
        assert!(
            before.iter().any(|&i| i != 0),
            "test mnemonic needs a non-zero index"
        );
        m.zeroize(); // the exact call `Drop` runs
        // every stored index is now zero — no original index survives
        let after: Vec<usize> = m.inner.word_indices().collect();
        assert!(after.iter().all(|&i| i == 0), "indices must be wiped");
        assert!(!m.words().as_str().contains("about"), "words must be wiped");
    }
}
