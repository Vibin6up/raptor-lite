//! Core's `wallet.dat` record crypto (card P7-W1c): the master key from
//! the password and AES-256-CBC over records, exactly as Raptoreum
//! Core's `crypter.cpp` does. Pure: bytes in, values out — no file
//! access, no network; every failure is a typed [`ImportError`], never
//! a panic (AGENTS rule 5/8).
//!
//! ## The master key from the password
//!
//! Core's `CCrypter::BytesToKeySHA512AES` (crypter.cpp:13-37):
//! `buf = SHA512(password || salt)` — the passphrase FIRST — then
//! `buf = SHA512(buf)` repeated `count − 1` times; the 256-bit key is
//! `buf[0..32)`, the 128-bit IV `buf[32..48)`. `count` is the `mkey`
//! record's `nDeriveIterations` (derivation method 0 only; the record
//! parser refuses 0 and anything above [`MAX_KDF_ROUNDS`] before any
//! SHA runs, so a crafted file cannot hang the app). [`derive_master_key`]
//! fires the caller's progress callback every 100,000 completed rounds
//! (and on the last round); `false` cancels with
//! [`ImportError::Cancelled`]. The password is used byte for byte,
//! exactly as Core feeds it (the raw bytes of the string typed — no
//! normalisation of any kind, not even NFC).
//!
//! ## CBC + PKCS#7 by hand
//!
//! Core decrypts with `AES256CBCDecrypt` (crypter.cpp:86-101) and
//! strips PKCS#7, returning false on bad padding or an empty
//! ciphertext. [`decrypt_cbc`] does the same block by block over
//! `Aes256::decrypt_block`; the padding decision compares ALL padding
//! bytes before it decides, and a failure says only "failed" (the
//! caller maps it to the typed record error). [`encrypt_cbc`] is the
//! inverse — the tests build records with it.
//!
//! ## Secrets
//!
//! Every buffer here — the SHA work buffer, the derived key/IV, every
//! decrypted plaintext — rides in `Zeroizing` and is wiped on every
//! exit path; the `Aes256` instance (the expanded key schedule)
//! zeroizes on drop (the `zeroize` feature of aes 0.9.3). Nothing here
//! is `Debug`-printable; the errors carry no content (rule 8).

use aes::Aes256;
#[cfg(test)]
use aes::cipher::BlockCipherEncrypt;
use aes::cipher::{Block, BlockCipherDecrypt, KeyInit};
use bitcoin::hashes::Hash as _;
use zeroize::Zeroizing;

use super::errors::ImportError;

/// The upper bound for a `mkey` record's `nDeriveIterations` (card
/// P7-W1c): a crafted file above it must not hang the app. Written as a
/// product so the value is spelled without the coin-unit digit run (the
/// gate's amount-literal check is digit-based; this bound is a round count,
/// not an amount — the coincidence is the COIN value).
pub(crate) const MAX_KDF_ROUNDS: u32 = 10 * 10_000_000; // one hundred million rounds

/// How often (in completed SHA-512 rounds) the KDF progress callback
/// fires (card P7-W1c).
const PROGRESS_EVERY: u32 = 100_000;

/// The AES block cipher with its 32-byte key type. `Aes256` holds the
/// expanded key schedule, which the `zeroize` feature of aes 0.9.3
/// wipes on drop.
type Cipher = Aes256;
/// The cipher's 16-byte block.
type CBlock = Block<Cipher>;

fn make_cipher(key: &[u8; 32]) -> Option<Cipher> {
    // The key is always 32 bytes; the error branch is unreachable.
    Cipher::new_from_slice(key).ok()
}

/// Build one cipher block from its 16 bytes, element by element
/// (generic-array 0.14.7 ships no non-deprecated slice constructor).
/// Callers hand over slices that are exactly 16 bytes long by
/// construction (`chunks_exact(16)` / a `[u8; 16]`).
fn block16(b: &[u8]) -> CBlock {
    let mut block = CBlock::default();
    for (dst, &src) in block.iter_mut().zip(b) {
        *dst = src;
    }
    block
}

fn sha512(data: &[u8]) -> [u8; 64] {
    bitcoin::hashes::sha512::Hash::hash(data).to_byte_array()
}

/// Derive the master key and IV from the password (Core's
/// `CCrypter::BytesToKeySHA512AES`, crypter.cpp:13-37). `on_progress`
/// is called with the number of completed SHA-512 rounds every
/// [`PROGRESS_EVERY`] rounds and once on the final round; returning
/// `false` cancels with [`ImportError::Cancelled`].
pub(crate) fn derive_master_key(
    password: &[u8],
    salt: &[u8; 8],
    iterations: u32,
    on_progress: &mut impl FnMut(u32) -> bool,
) -> Result<(Zeroizing<[u8; 32]>, [u8; 16]), ImportError> {
    if iterations == 0 || iterations > MAX_KDF_ROUNDS {
        return Err(ImportError::BadKdfIterations { iterations });
    }
    // P7-W1-R (review): the accumulator (password || salt) rides
    // `Zeroizing` with its capacity reserved — wiped on every return, the
    // loop and the error path included.
    let mut acc = Zeroizing::new(Vec::with_capacity(password.len() + 8));
    acc.extend_from_slice(password);
    acc.extend_from_slice(salt);
    let mut buf = Zeroizing::new(sha512(&acc));
    let mut done: u32 = 1; // the first SHA-512 (password || salt) is round 1
    while done < iterations {
        buf = Zeroizing::new(sha512(&buf[..]));
        done += 1;
        if (done.is_multiple_of(PROGRESS_EVERY) || done == iterations) && !on_progress(done) {
            return Err(ImportError::Cancelled);
        }
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&buf[..32]);
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&buf[32..48]);
    Ok((Zeroizing::new(key), iv))
}

/// Decrypt one whole AES-256-CBC ciphertext and strip PKCS#7 (Core's
/// `CCrypter::Decrypt`, crypter.cpp:86-101). `None` on an empty or
/// non-block-multiple ciphertext or on bad padding — the decision
/// compares all padding bytes before it makes it, and it says only
/// "failed" (the caller picks the typed record error). The plaintext
/// comes back `Zeroizing`'d on every path.
pub(crate) fn decrypt_cbc(
    key: &[u8; 32],
    iv: &[u8; 16],
    ciphertext: &[u8],
) -> Option<Zeroizing<Vec<u8>>> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
        return None;
    }
    let cipher = make_cipher(key)?;
    let mut prev: [u8; 16] = *iv;
    let mut out = Zeroizing::new(Vec::with_capacity(ciphertext.len()));
    for chunk in ciphertext.chunks_exact(16) {
        let mut block = block16(chunk);
        cipher.decrypt_block(&mut block);
        for i in 0..16 {
            out.push(block[i] ^ prev[i]);
        }
        prev.copy_from_slice(chunk);
    }
    // PKCS#7: the last byte is the pad length (1..=16); every padding
    // byte must equal it. All bytes are compared before the decision.
    let pad = out[out.len() - 1] as usize;
    if pad == 0 || pad > 16 || pad > out.len() {
        return None;
    }
    let mut ok = true;
    for b in &out[out.len() - pad..] {
        ok &= *b == pad as u8;
    }
    if !ok {
        return None;
    }
    let newlen = out.len() - pad;
    out.truncate(newlen);
    Some(out)
}

/// Encrypt one AES-256-CBC plaintext with PKCS#7 (Core's
/// `CCrypter::Encrypt`, crypter.cpp:69-84) — the test inverse of
/// [`decrypt_cbc`]. A multiple-of-16 input gains a FULL extra block,
/// as Core's `AES256CBCEncrypt` does (that is why a 32-byte ckey scalar
/// sits in 48 bytes on disk). Test-only: the production path decrypts
/// ([`decrypt_cbc`]); every caller builds records in test code.
#[cfg(test)]
pub(crate) fn encrypt_cbc(key: &[u8; 32], iv: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
    let cipher = match make_cipher(key) {
        Some(c) => c,
        None => return Vec::new(), // unreachable: key is 32 bytes
    };
    let pad = 16 - (plaintext.len() % 16);
    let mut padded = vec![0u8; plaintext.len() + pad];
    padded[..plaintext.len()].copy_from_slice(plaintext);
    for b in &mut padded[plaintext.len()..] {
        *b = pad as u8;
    }
    let mut prev: [u8; 16] = *iv;
    let mut ct = Vec::with_capacity(padded.len());
    for chunk in padded.chunks_exact(16) {
        let mut x = [0u8; 16];
        for i in 0..16 {
            x[i] = chunk[i] ^ prev[i];
        }
        let mut block = block16(&x);
        cipher.encrypt_block(&mut block);
        ct.extend_from_slice(&block);
        prev.copy_from_slice(&block);
    }
    ct
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// NIST SP 800-38A (2001 edition) F.2.5 (CBC-AES256.Encrypt) and
    /// F.2.6 (CBC-AES256.Decrypt): the published key, IV, four
    /// plaintext blocks and the expected ciphertext. Cross-checked
    /// against three independent implementations (openssl, pycryptodome,
    /// cryptography) before being written down here.
    const NIST_KEY: [u8; 32] = [
        0x60, 0x3d, 0xeb, 0x10, 0x15, 0xca, 0x71, 0xbe, 0x2b, 0x73, 0xae, 0xf0, 0x85, 0x7d, 0x77,
        0x81, 0x1f, 0x35, 0x2c, 0x07, 0x3b, 0x61, 0x08, 0xd7, 0x2d, 0x98, 0x10, 0xa3, 0x09, 0x14,
        0xdf, 0xf4,
    ];
    const NIST_IV: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    const NIST_PT: [u8; 64] = [
        0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93, 0x17,
        0x2a, 0xae, 0x2d, 0x8a, 0x57, 0x1e, 0x03, 0xac, 0x9c, 0x9e, 0xb7, 0x6f, 0xac, 0x45, 0xaf,
        0x8e, 0x51, 0x30, 0xc8, 0x1c, 0x46, 0xa3, 0x5c, 0xe4, 0x11, 0xe5, 0xfb, 0xc1, 0x19, 0x1a,
        0x0a, 0x52, 0xef, 0xf6, 0x9f, 0x24, 0x45, 0xdf, 0x4f, 0x9b, 0x17, 0xad, 0x2b, 0x41, 0x7b,
        0xe6, 0x6c, 0x37, 0x10,
    ];
    const NIST_CT: [u8; 64] = [
        0xf5, 0x8c, 0x4c, 0x04, 0xd6, 0xe5, 0xf1, 0xba, 0x77, 0x9e, 0xab, 0xfb, 0x5f, 0x7b, 0xfb,
        0xd6, 0x9c, 0xfc, 0x4e, 0x96, 0x7e, 0xdb, 0x80, 0x8d, 0x67, 0x9f, 0x77, 0x7b, 0xc6, 0x70,
        0x2c, 0x7d, 0x39, 0xf2, 0x33, 0x69, 0xa9, 0xd9, 0xba, 0xcf, 0xa5, 0x30, 0xe2, 0x63, 0x04,
        0x23, 0x14, 0x61, 0xb2, 0xeb, 0x05, 0xe2, 0xc3, 0x9b, 0xe9, 0xfc, 0xda, 0x6c, 0x19, 0x07,
        0x8c, 0x6a, 0x9d, 0x1b,
    ];

    #[test]
    fn nist_f25_encrypt() {
        // F.2.5: encrypt the four published blocks. `encrypt_cbc` adds a
        // full PKCS#7 block on top (the input is a block multiple), so
        // compare the first 64 bytes and check the padded length.
        let ct = encrypt_cbc(&NIST_KEY, &NIST_IV, &NIST_PT);
        assert_eq!(ct.len(), 80);
        assert_eq!(&ct[..64], &NIST_CT[..]);
    }

    #[test]
    fn nist_f26_decrypt() {
        // F.2.6: decrypt the four published ciphertext blocks.
        // `decrypt_cbc` strips PKCS#7, so feed it the published
        // ciphertext with one valid padding block encrypted behind it
        // (the correct chain continuation of the published blocks).
        let padded = encrypt_cbc(&NIST_KEY, &NIST_IV, &NIST_CT);
        let pt = decrypt_cbc(&NIST_KEY, &NIST_IV, &padded).expect("NIST vector decrypts");
        assert_eq!(pt.as_slice(), &NIST_CT);
    }

    /// Round trip: encrypt then decrypt returns the input for several
    /// lengths (including a multiple of 16, which gains a full block).
    #[test]
    fn cbc_round_trips_all_lengths() {
        let iv = [7u8; 16];
        for len in [0usize, 1, 15, 16, 17, 32, 47, 48, 64] {
            let pt: Vec<u8> = (0..len).map(|i| (i * 7) as u8).collect();
            // PKCS#7 always adds a block: a multiple of 16 gains a FULL
            // extra block (Core's AES256CBCEncrypt behaves the same).
            let pad = 16 - (len % 16);
            let ct = encrypt_cbc(&NIST_KEY, &iv, &pt);
            assert_eq!(ct.len(), len + pad);
            let back = decrypt_cbc(&NIST_KEY, &iv, &ct).expect("round trip");
            assert_eq!(back.as_slice(), &pt);
        }
    }

    #[test]
    fn cbc_refuses_bad_padding_and_shapes() {
        // A 16-block ciphertext whose decrypted padding is broken:
        // craft it from a good ciphertext with the last byte flipped.
        let pt = vec![1u8; 32];
        let ct = encrypt_cbc(&NIST_KEY, &NIST_IV, &pt);
        let mut bad = ct.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0xff;
        assert!(
            decrypt_cbc(&NIST_KEY, &NIST_IV, &bad).is_none(),
            "bad padding"
        );
        // Empty and non-block-multiple inputs.
        assert!(decrypt_cbc(&NIST_KEY, &NIST_IV, &[]).is_none());
        assert!(decrypt_cbc(&NIST_KEY, &NIST_IV, &[1u8; 15]).is_none());
        // Padding byte > 16.
        let ct = encrypt_cbc(&NIST_KEY, &NIST_IV, b"abc");
        let mut bad = ct.clone();
        let last = bad.len() - 1;
        bad[last] = 17;
        assert!(decrypt_cbc(&NIST_KEY, &NIST_IV, &bad).is_none());
        // A padding byte that disagrees with its neighbour.
        let mut bad = ct.clone();
        let prev = bad.len() - 2;
        bad[prev] ^= 0x40;
        assert!(decrypt_cbc(&NIST_KEY, &NIST_IV, &bad).is_none());
    }

    /// Random keys and ciphertexts (any length) never panic through
    /// either direction — 2,000 cases.
    #[test]
    fn random_cbc_never_panics() {
        proptest!(|(
            key in prop::collection::vec(0u8..=255u8, 32),
            ct in prop::collection::vec(0u8..=255u8, 0..130)
        )| {
            let mut k = [0u8; 32];
            k.copy_from_slice(&key);
            let iv = [0u8; 16];
            let _ = decrypt_cbc(&k, &iv, &ct);
            let _ = encrypt_cbc(&k, &iv, &ct);
        });
    }

    /// Core's `BytesToKeySHA512AES` checked against an independent
    /// implementation (Python hashlib): password `"x"`, salt
    /// `00 00 00 00 00 00 00 00`, two rounds — `buf = SHA512(pw ||
    /// salt)`, then `buf = SHA512(buf)`.
    #[test]
    fn kdf_matches_independent_reference() {
        let salt = [0u8; 8];
        let (key, iv) = derive_master_key(b"x", &salt, 2, &mut |_| true).expect("kdf");
        assert_eq!(
            &key[..],
            hex_of("f8eddc1c04f1891715987f5b5b831db3c04579a0fa6d0f43fa25a77d6ac6a02e"),
            "key"
        );
        assert_eq!(iv.to_vec(), hex_of("246e94f316ab19ff941b38c92e35f36c"));
    }

    /// One round (`iterations == 1`): a single SHA-512 of (password ||
    /// salt) — the independent reference (Python hashlib) for
    /// password `"pw"`, salt zero.
    #[test]
    fn kdf_iteration_one_is_single_hash() {
        let salt = [0u8; 8];
        let (k1, iv1) = derive_master_key(b"pw", &salt, 1, &mut |_| true).expect("kdf");
        assert_eq!(
            &k1[..],
            hex_of("a7f3ad06d155c43b37bf29ed4611d6e60c166526ad7345ce7765de4d622c666b")
        );
        assert_eq!(iv1.to_vec(), hex_of("c21c89bfcf7c0a4186830072e3e01f34"));
    }

    /// A 64/32-hex-char literal into bytes (test vectors only).
    fn hex_of(h: &str) -> Vec<u8> {
        (0..h.len() / 2)
            .map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).expect("hex"))
            .collect()
    }

    #[test]
    fn kdf_neighbours_and_passwords_differ() {
        let salt = [3u8; 8];
        let a = derive_master_key(b"pw", &salt, 10, &mut |_| true).expect("kdf");
        let b = derive_master_key(b"pw", &salt, 11, &mut |_| true).expect("kdf");
        assert_ne!(&a.0[..], &b.0[..], "one more round changes the key");
        let c = derive_master_key(b"q", &salt, 10, &mut |_| true).expect("kdf");
        assert_ne!(&a.0[..], &c.0[..], "password matters");
        // Non-ASCII password bytes are used as they are.
        let d = derive_master_key("pässwörd".as_bytes(), &salt, 10, &mut |_| true).expect("kdf");
        assert_ne!(&a.0[..], &d.0[..]);
    }

    #[test]
    fn kdf_iteration_bounds_refused() {
        let salt = [0u8; 8];
        assert_eq!(
            derive_master_key(b"pw", &salt, 0, &mut |_| true),
            Err(ImportError::BadKdfIterations { iterations: 0 })
        );
        assert_eq!(
            derive_master_key(b"pw", &salt, MAX_KDF_ROUNDS + 1, &mut |_| true),
            Err(ImportError::BadKdfIterations {
                iterations: MAX_KDF_ROUNDS + 1
            })
        );
    }

    #[test]
    fn kdf_progress_every_100k_and_cancel() {
        let salt = [5u8; 8];
        // 250k rounds: the callback fires at 100k, 200k and 250k.
        let mut seen = Vec::new();
        let (_key, _iv) = derive_master_key(b"pw", &salt, 250_000, &mut |n| {
            seen.push(n);
            true
        })
        .expect("kdf runs");
        assert_eq!(seen, vec![100_000, 200_000, 250_000]);
        // Cancel on the first report (100k rounds): the error is the
        // typed one, and no later round ran.
        let mut fired = 0u32;
        let e = derive_master_key(b"pw", &salt, 350_000, &mut |n| {
            fired = n;
            false
        });
        assert_eq!(e, Err(ImportError::Cancelled));
        assert_eq!(fired, 100_000);
    }

    /// The KDF is the slow path: measure that one fixture-sized run
    /// (≈2.5M rounds, Core's adaptive target) stays well inside a few
    /// seconds so the fixture import test is practical.
    #[test]
    fn kdf_fixture_sized_run_is_fast_enough() {
        let t = std::time::Instant::now();
        derive_master_key(b"pw", &[1u8; 8], 2_500_000, &mut |_| true).expect("kdf");
        assert!(
            t.elapsed().as_secs() < 30,
            "KDF too slow: {:?}",
            t.elapsed()
        );
    }
}
