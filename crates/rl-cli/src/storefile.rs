//! Wallet-file access for the v0 `xpub` shortcut (card P2-B4-2).
//!
//! B4-1 exposes the xpub as `WalletInfo.xpub` on create/restore results;
//! there is no getter for an *existing* wallet's xpub behind the frozen
//! `Core` API (B4-1's `CoreRuntime::read_xpub_row` is `pub(crate)`). This
//! module is the v0 shortcut: it reads the stored xpub row straight from
//! the wallet file. That is safe because account xpubs are stored
//! **unencrypted** (PLAN line 700 / ADR-0005 — public material), it adds no
//! dependency (layering stays `rl-cli -> rl-core`), and it is marked
//! superseded by the P3-B4 snapshot, which will expose the xpub properly.
//!
//! The xpub row is short (78-byte BIP32 payload → 111 or 112 Base58
//! chars) — well under a SQLite page's overflow threshold — so it is
//! stored inline and contiguous inside the file. It occurs twice per
//! wallet (external + internal chain rows); deduping leaves one value.
//! Ambiguity (more than one distinct value) is reported, never guessed.
//!
//! Extraction is anchored on the network prefix (`xpub`/`tpub` — P0-06
//! pins these against raptoreumd) and verified with the Base58Check
//! checksum: a candidate must decode to exactly the 78-byte BIP32
//! extended-public-key serialization with a valid checksum. Neighbouring
//! cells (counters, timestamps) can glue extra Base58-alphabet bytes to
//! either side of the value inside the same file page, so a bare
//! length-only scan would false-match or miss; the checksum resolves it.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// Errors from the v0 store-file read. All messages are user-safe (no
/// secret material — the xpub itself is public by design).
#[derive(Debug)]
pub enum StorefileError {
    /// No wallet file in the data dir (or the dir is absent).
    NoWallet,
    /// Wallet exists but holds no xpub (WIF-only wallets have none).
    NoXpub(String),
    /// More than one distinct xpub found (v0 expects exactly one).
    Ambiguous(usize),
    /// File read failed.
    Io(std::io::Error),
}

impl fmt::Display for StorefileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorefileError::NoWallet => write!(f, "no wallet in this data directory"),
            StorefileError::NoXpub(why) => write!(f, "wallet has no xpub: {why}"),
            StorefileError::Ambiguous(n) => write!(
                f,
                "ambiguous xpub read: {n} distinct values found (v0 expects one)"
            ),
            StorefileError::Io(e) => write!(f, "failed to read wallet file: {e}"),
        }
    }
}

/// The `<data_dir>/<chain>/wallets` directory (PLAN §4.6 layout; same path
/// B4-1's single-wallet scan uses).
pub fn wallets_dir(data_dir: &Path, chain: &str) -> PathBuf {
    data_dir.join(chain).join("wallets")
}

/// Wallet `.sqlite` files in the data dir (sidecar `-wal`/`-shm` files are
/// excluded by the extension filter), sorted for determinism. A missing or
/// unreadable directory yields an empty list — callers report "no wallet".
pub fn wallet_files(data_dir: &Path, chain: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let entries = match fs::read_dir(wallets_dir(data_dir, chain)) {
        Ok(e) => e,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".sqlite") {
            out.push(entry.path());
        }
    }
    out.sort();
    out
}

/// Read the wallet's stored account xpub (v0 shortcut — see module docs).
pub fn read_xpub(data_dir: &Path, chain: &str) -> Result<String, StorefileError> {
    let mut files = wallet_files(data_dir, chain);
    if files.is_empty() {
        return Err(StorefileError::NoWallet);
    }
    // Scan WAL sidecars too: if a previous run crashed before the WAL was
    // checkpointed, the xpub may live only in unapplied pages. Deduping
    // makes scanning both harmless.
    for f in files.clone() {
        let wal = f.with_extension("sqlite-wal");
        if wal.exists() {
            files.push(wal);
        }
    }
    let mut found: BTreeSet<String> = BTreeSet::new();
    for f in &files {
        let bytes = fs::read(f).map_err(StorefileError::Io)?;
        found.extend(extract_xpub_candidates(&bytes));
    }
    match found.len() {
        0 => {
            return Err(StorefileError::NoXpub(
                "no xpub stored (WIF-imported wallets have no HD xpub)".into(),
            ));
        }
        n if n > 1 => return Err(StorefileError::Ambiguous(n)),
        _ => {}
    }
    // len == 1 here; keep a typed fallback rather than a panic if this ever
    // disagrees.
    match found.into_iter().next() {
        Some(x) => Ok(x),
        None => Err(StorefileError::NoXpub(
            "internal: no value extracted".into(),
        )),
    }
}

/// Base58-encoded lengths of a BIP32 extended public key (78-byte
/// payload): 111 or 112 chars depending on the key material (both
/// observed: the M12 vector encodes to 111, freshly created wallets to
/// 112).
const XPUB_LEN: &[usize] = &[111, 112];
/// Base58 runs longer than this cannot contain an xpub value plus a few
/// glued neighbour bytes; skipped as other data (hex digests, strings).
const MAX_RUN: usize = 200;

/// A byte in the standard Base58 alphabet (digits 1-9, A-Z minus I/O,
/// a-z minus l).
const fn is_base58(b: u8) -> bool {
    (b >= b'1' && b <= b'9')
        || (b >= b'A' && b <= b'Z' && b != b'I' && b != b'O')
        || (b >= b'a' && b <= b'z' && b != b'l')
}

/// Collect xpub candidates from raw store-file bytes.
///
/// Every base58 run of at most [`MAX_RUN`] bytes is scanned for the
/// network prefix (`xpub`/`tpub`); at each hit, both [`XPUB_LEN`]
/// candidates are checked (the run may carry glued neighbour bytes). A
/// candidate is emitted only when it is verified by Base58Check (decode
/// to exactly the 78-byte BIP32 serialization with a valid checksum) AND
/// it is not an unbounded start-of-run slice: a 111-char slice at a run
/// boundary inside a longer run is ambiguous (the trailing bytes may be
/// part of a 112-char encoding) and is dropped.
pub(crate) fn extract_xpub_candidates(bytes: &[u8]) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        if !is_base58(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && is_base58(bytes[i]) {
            i += 1;
        }
        let run = &bytes[start..i];
        if run.len() > MAX_RUN {
            continue;
        }
        let mut j = 0;
        while j + 4 <= run.len() {
            let prefix = &run[j..j + 4];
            if prefix == b"xpub" || prefix == b"tpub" {
                for &l in XPUB_LEN {
                    if j + l > run.len() {
                        continue;
                    }
                    // A slice that starts at the run boundary but does not
                    // reach the run's end is ambiguous: the trailing bytes
                    // may belong to the value itself (a 112-char encoding).
                    // Accept a slice only when it IS the whole run or is
                    // preceded by at least one run byte, which fixes the
                    // left boundary.
                    if j == 0 && j + l < run.len() {
                        continue;
                    }
                    let cand = String::from_utf8_lossy(&run[j..j + l]).into_owned();
                    if base58check_valid_xpub(cand.as_bytes()) {
                        out.insert(cand);
                    }
                }
                // A second prefix inside one run can only be the next
                // glued value (ambiguous → caller refuses); keep scanning
                // so it is found, not masked by the first hit.
                j += 4;
            } else {
                j += 1;
            }
        }
    }
    out.into_iter().collect()
}

/// Decode a Base58 string to its byte representation (None on non-
/// alphabet input). Leading `'1'` digits map to leading zero bytes
/// (Base58Check convention).
fn decode_base58(s: &[u8]) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new(); // big-endian accumulator
    for &b in s {
        let val = base58_value(b)? as u32;
        // out = out * 58 + val
        let mut carry = val;
        for byte in out.iter_mut().rev() {
            let cur = (*byte as u32) * 58 + carry;
            *byte = (cur & 0xff) as u8;
            carry = cur >> 8;
        }
        while carry > 0 {
            out.insert(0, (carry & 0xff) as u8);
            carry >>= 8;
        }
    }
    for &b in s.iter().take_while(|&&c| c == b'1') {
        let _ = b;
        out.insert(0, 0);
    }
    Some(out)
}

/// Value of a base58 digit (None outside the alphabet).
fn base58_value(b: u8) -> Option<u64> {
    const ALPHA: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    ALPHA.iter().position(|&a| a == b).map(|p| p as u64)
}

/// Verify a candidate xpub string: Base58Check-decodes to exactly the
/// 78-byte BIP32 extended-public-key serialization with a valid
/// 4-byte checksum (sha256d of the payload, first 4 bytes).
fn base58check_valid_xpub(s: &[u8]) -> bool {
    let decoded = match decode_base58(s) {
        Some(d) => d,
        None => return false,
    };
    const PAYLOAD: usize = 78;
    if decoded.len() != PAYLOAD + 4 {
        return false;
    }
    let digest = sha256(&sha256(&decoded[..PAYLOAD]));
    decoded[PAYLOAD..] == digest[..4]
}

/// SHA-256 (FIPS 180-4), stdlib-only implementation for the store-file
/// checksum verification (no new dependency; layering stays
/// `rl-cli -> rl-core`).
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    // Padding: 0x80, zeros, 8-byte big-endian bit length.
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d) = (h[0], h[1], h[2], h[3]);
        let (mut e, mut f, mut g, mut hh) = (h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Public BIP32 test-vector xpub (also the master xpub in
    /// test-vectors/dumpwallet/hd_counter.txt) — 111 chars, no secrets.
    const X: &str = "xpub661MyMwAqRbcFkPHucMnrGNzDwb6teAX1RbKQmqtEF8kK3Z7LZ59qafCjB9eCRLiTVG3uxBxgKvRgbubRhqSKXnGGb1aoaqLrpMBDrVxga8";

    fn tmp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "rl-cli-storefile-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    /// A second real (public) extended public key — a different wallet's
    /// account xpub, 111 chars, valid base58check (distinct from [`X`]).
    const OTHER: &str = "xpub6ByAYSDxTGNYMr6J7JPE3WUhRMRBLJoYXfdMPiqqve61\
qCfJQT6bTC57Luq82ZEnicWD5dDc7Fjm1ynhTYeJMv3WDXxDMK8886T64wWPf9N";

    #[test]
    fn vector_xpub_is_111_base58_chars() {
        assert_eq!(X.len(), 111);
        assert!(X.bytes().all(is_base58));
        assert_eq!(OTHER.len(), 111);
    }

    /// A synthetic store-file page: two rows carrying `x` (like the
    /// external + internal chain rows B4-1 stores), separated by the
    /// serial-type byte `sep` (outside the base58 alphabet).
    fn page_with(x: &str, sep: u8) -> Vec<u8> {
        let mut v = vec![0u8, sep];
        v.extend_from_slice(x.as_bytes());
        v.extend_from_slice(&[sep]);
        v.extend_from_slice(x.as_bytes());
        v.push(0);
        v
    }

    #[test]
    fn extraction_finds_the_value_twice_dedupes_to_one() {
        // Two "rows" (external + internal chain), separated by a serial-type
        // byte outside the base58 alphabet.
        let page = page_with(X, 0xdf);
        let found: BTreeSet<String> = extract_xpub_candidates(&page).into_iter().collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found.iter().next().unwrap(), X);
    }

    #[test]
    fn extraction_rejects_invalid_and_oversized_runs() {
        // 110 chars: no complete candidate — rejected.
        let short: &[u8] = &X.as_bytes()[..110];
        // 112 chars (X + glued neighbour 'A'): the base58check verification
        // fails (wrong checksum), so the run yields no candidate.
        let glued = &format!("{X}A");
        // 222 chars: two values merged into one run exceed [`MAX_RUN`] —
        // skipped entirely rather than parsed.
        let merged = &format!("{X}{X}");
        assert!(extract_xpub_candidates(short).is_empty());
        assert!(extract_xpub_candidates(glued.as_bytes()).is_empty());
        assert!(extract_xpub_candidates(merged.as_bytes()).is_empty());
    }

    #[test]
    fn extraction_recognizes_glued_neighbour_bytes() {
        // The observed on-disk layout: the value sits between neighbour
        // cells inside one page — a `5` before (serial-type byte 0x35) and
        // date digits `2026` after (base58-alphabet bytes from a timestamp
        // string) — all in one run. Prefix anchor + checksum must still
        // recover exactly the stored value.
        let mut page = vec![0u8, 0x35];
        page.extend_from_slice(X.as_bytes());
        page.extend_from_slice(b"2026");
        page.extend_from_slice(b"-10-29T00:00:00Z");
        let found: BTreeSet<String> = extract_xpub_candidates(&page).into_iter().collect();
        assert_eq!(found.iter().next().unwrap(), X);
        assert_eq!(found.len(), 1);
    }

    #[test]
    fn sha256_known_answers() {
        let empty = sha256(b"");
        assert_eq!(
            empty,
            [
                0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f,
                0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b,
                0x78, 0x52, 0xb8, 0x55,
            ]
        );
        let abc = sha256(b"abc");
        assert_eq!(
            abc,
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );
        // Multi-block input (>55 bytes forces the two-block padding case).
        let long = sha256(&[b'a'; 200]);
        assert_eq!(
            long,
            [
                0xc2, 0xa9, 0x08, 0xd9, 0x8f, 0x5d, 0xf9, 0x87, 0xad, 0xe4, 0x1b, 0x5f, 0xce, 0x21,
                0x30, 0x67, 0xef, 0xbc, 0xc2, 0x1e, 0xf2, 0x24, 0x02, 0x12, 0xa4, 0x1e, 0x54, 0xb5,
                0xe7, 0xc2, 0x8a, 0xe5,
            ]
        );
    }

    #[test]
    fn base58check_validation_accepts_real_rejects_corrupt() {
        // Real, valid extended public keys pass.
        assert!(base58check_valid_xpub(X.as_bytes()));
        assert!(base58check_valid_xpub(OTHER.as_bytes()));
        // Truncation, glued neighbour byte, and non-alphabet junk all fail.
        assert!(!base58check_valid_xpub(&X.as_bytes()[..110]));
        assert!(!base58check_valid_xpub(format!("{X}2").as_bytes()));
        assert!(!base58check_valid_xpub(b"not base58 at all"));
    }

    #[test]
    fn extraction_handles_end_of_file_run() {
        // A non-alphabet byte separates, then the run ends exactly at EOF
        // (the final flush must fire, not just the in-loop one).
        let page = format!("\x00{X}");
        let got = extract_xpub_candidates(page.as_bytes());
        assert_eq!(got, vec![X.to_string()]);
    }

    #[test]
    fn read_xpub_missing_dir_is_no_wallet() {
        let dir = tmp_dir("missing");
        match read_xpub(&dir, "regtest") {
            Err(StorefileError::NoWallet) => {}
            other => panic!("expected NoWallet, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_xpub_reads_stored_row() {
        let dir = tmp_dir("row");
        let wallets = dir.join("main").join("wallets");
        fs::create_dir_all(&wallets).unwrap();
        let page = page_with(X, 0xdf);
        fs::write(wallets.join("w.sqlite"), &page).unwrap();
        assert_eq!(read_xpub(&dir, "main").unwrap(), X);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_xpub_wal_sidecar_dedupes() {
        let dir = tmp_dir("wal");
        let wallets = dir.join("regtest").join("wallets");
        fs::create_dir_all(&wallets).unwrap();
        let page = page_with(X, 0xdf);
        fs::write(wallets.join("w.sqlite"), &page).unwrap();
        // Same value only in the WAL (unapplied page).
        fs::write(wallets.join("w.sqlite-wal"), &page).unwrap();
        assert_eq!(read_xpub(&dir, "regtest").unwrap(), X);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_xpub_wif_only_wallet_has_no_xpub() {
        let dir = tmp_dir("wif");
        let wallets = dir.join("main").join("wallets");
        fs::create_dir_all(&wallets).unwrap();
        fs::write(
            wallets.join("w.sqlite"),
            b"no base58 run of 111 here at all",
        )
        .unwrap();
        match read_xpub(&dir, "main") {
            Err(StorefileError::NoXpub(m)) => assert!(m.contains("WIF")),
            other => panic!("expected NoXpub, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_xpub_ambiguous_refuses() {
        let dir = tmp_dir("ambig");
        let wallets = dir.join("main").join("wallets");
        fs::create_dir_all(&wallets).unwrap();
        // Two distinct VALID values in one file (X and OTHER), so the
        // reader must refuse instead of guessing.
        let page = page_with(X, 0xdf);
        let mut two = page.clone();
        two.push(0xdf);
        two.extend_from_slice(OTHER.as_bytes());
        fs::write(wallets.join("w.sqlite"), &two).unwrap();
        match read_xpub(&dir, "main") {
            Err(StorefileError::Ambiguous(2)) => {}
            other => panic!("expected Ambiguous(2), got {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wallet_files_filters_sidecars_and_sorts() {
        let dir = tmp_dir("filter");
        let wallets = dir.join("regtest").join("wallets");
        fs::create_dir_all(&wallets).unwrap();
        for name in [
            "b.sqlite",
            "a.sqlite",
            "a.sqlite-wal",
            "a.sqlite-shm",
            "notes.txt",
        ] {
            fs::write(wallets.join(name), b"x").unwrap();
        }
        let files = wallet_files(&dir, "regtest");
        let names: Vec<_> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a.sqlite", "b.sqlite"]);
        let _ = fs::remove_dir_all(&dir);
    }
}
