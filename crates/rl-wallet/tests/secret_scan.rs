//! Repo-wide secret scan (PLAN §8.4 / §9.5; card P3-B5-2).
//!
//! Runs under `cargo test --workspace`, so G1 (and G2, which runs G1 first)
//! fails on a new leak. xtask stays dependency-free (its Cargo.toml says why),
//! so the detector lives here, where bip39 and rl-primitives already are.
//!
//! Scope: every file `git ls-files` lists at the workspace root, except
//! `crates/rl-ghostrider/vendor/**` (vendored Boost) and non-UTF-8 files.
//!
//! Detectors:
//! * `phrase` — 12 or more consecutive words that are all in the 2048-word
//!   BIP39 English wordlist (`bip39::Language::English`, bip39 3.0). A word is
//!   a maximal `[a-z]+` run; two words are consecutive when only whitespace
//!   (or a line-continuation backslash) separates them. A plain lowercase-word
//!   regex would also hit ordinary comments and vendored Boost; the 12-word
//!   minimum is what keeps it quiet on prose.
//! * `wif` — a maximal base58 run of 50..=53 chars that
//!   `rl_primitives::address::wif_parse` accepts for `Params::MAINNET` or
//!   `Params::REGTEST` (i.e. a well-formed mainnet/regtest WIF).
//!
//! Public fixtures pass by content, not by path: each allowed phrase or key is
//! the hex sha256 of its canonical text (phrase: words joined by single spaces;
//! WIF: the token itself), listed in `secret_scan_allow.txt` with a one-line
//! reason. A leaked secret is a NEW hash that is not listed, so the allowlist
//! grows one reviewed line at a time.
//!
//! A hit prints the path, line, kind and the first 12 hex chars of its hash —
//! never the match itself (AGENTS.md rule 8).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use bip39::Language;
use rl_primitives::address::{wif_encode, wif_parse};
use rl_primitives::hash::sha256;
use rl_primitives::network::Params;

/// Vendored Boost tree: skipped (card P3-B5-2).
const VENDOR_PREFIX: &str = "crates/rl-ghostrider/vendor/";
/// Minimum word-run length that is a phrase candidate (card P3-B5-2).
const MIN_PHRASE_WORDS: usize = 12;
/// WIF base58 token lengths: 33/34-byte payloads plus a 4-byte checksum.
const WIF_LEN_MIN: usize = 50;
const WIF_LEN_MAX: usize = 53;

/// One un-allowlisted secret found while scanning.
struct Hit {
    kind: &'static str,
    line: usize,
    hash: [u8; 32],
}

/// The BIP39 English wordlist (bip39 3.0), built once.
fn wordset() -> &'static BTreeSet<String> {
    static WORDSET: OnceLock<BTreeSet<String>> = OnceLock::new();
    WORDSET.get_or_init(|| {
        Language::English
            .word_list()
            .iter()
            .map(|s| s.to_string())
            .collect()
    })
}

/// Scan one file's text for secrets whose hash is not in `allow`. Returns the
/// hits. A vendor path yields none: the skip rule lives in the core so the
/// (path, text) pair is the whole interface.
fn scan_file(path: &str, text: &str, allow: &BTreeSet<String>) -> Vec<Hit> {
    if path.starts_with(VENDOR_PREFIX) {
        return Vec::new();
    }
    let mut hits = scan_phrases(text, allow);
    hits.extend(scan_wifs(text, allow));
    hits
}

/// Phrase detector: maximal adjacent runs of >= MIN_PHRASE_WORDS words that
/// are all in the BIP39 English list.
fn scan_phrases(text: &str, allow: &BTreeSet<String>) -> Vec<Hit> {
    let words = wordset();
    let toks = ascii_words(text);
    let mut hits = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let w = &text[toks[i].0..toks[i].1];
        if !words.contains(w) {
            i += 1;
            continue;
        }
        let mut run = vec![w.to_string()];
        let mut j = i + 1;
        while j < toks.len()
            && adjacent(text, toks[j - 1].1, toks[j].0)
            && words.contains(&text[toks[j].0..toks[j].1])
        {
            run.push(text[toks[j].0..toks[j].1].to_string());
            j += 1;
        }
        if run.len() >= MIN_PHRASE_WORDS {
            let canon = run.join(" ");
            let h = sha256(canon.as_bytes());
            if !allow.contains(hex(&h).as_str()) {
                hits.push(Hit {
                    kind: "phrase",
                    line: line_of(text, toks[i].0),
                    hash: h,
                });
            }
        }
        i = j;
    }
    hits
}

/// WIF detector: maximal base58 runs of WIF_LEN_MIN..=WIF_LEN_MAX chars that
/// `wif_parse` accepts for mainnet or regtest params.
fn scan_wifs(text: &str, allow: &BTreeSet<String>) -> Vec<Hit> {
    let b = text.as_bytes();
    let mut hits = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if !is_b58(b[i]) {
            i += 1;
            continue;
        }
        let s = i;
        while i < b.len() && is_b58(b[i]) {
            i += 1;
        }
        let tok = &text[s..i];
        if tok.len() < WIF_LEN_MIN || tok.len() > WIF_LEN_MAX {
            continue;
        }
        let accepted =
            wif_parse(tok, &Params::MAINNET).is_ok() || wif_parse(tok, &Params::REGTEST).is_ok();
        if accepted {
            let h = sha256(tok.as_bytes());
            if !allow.contains(hex(&h).as_str()) {
                hits.push(Hit {
                    kind: "wif",
                    line: line_of(text, s),
                    hash: h,
                });
            }
        }
    }
    hits
}

/// Maximal `[a-z]+` runs as (start, end) byte offsets.
fn ascii_words(text: &str) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_lowercase() {
            let s = i;
            while i < b.len() && b[i].is_ascii_lowercase() {
                i += 1;
            }
            toks.push((s, i));
        } else {
            i += 1;
        }
    }
    toks
}

/// Two tokens are consecutive when only whitespace separates them; a
/// backslash is additionally allowed so wrapped string literals (a `\` at
/// line end) still read as one phrase.
fn adjacent(text: &str, a_end: usize, b_start: usize) -> bool {
    text.as_bytes()[a_end..b_start]
        .iter()
        .all(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b'\\'))
}

/// Base58 alphabet: 1-9, A-Z without I/O, a-z without l.
fn is_b58(c: u8) -> bool {
    (matches!(c, b'1'..=b'9') || c.is_ascii_uppercase() || c.is_ascii_lowercase())
        && !matches!(c, b'I' | b'O' | b'l')
}

/// 1-based line number of a byte offset.
fn line_of(text: &str, idx: usize) -> usize {
    text.as_bytes()[..idx]
        .iter()
        .filter(|c| **c == b'\n')
        .count()
        + 1
}

/// Lowercase hex of a digest.
fn hex(d: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(d.len() * 2);
    for b in d {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

/// Load `tests/secret_scan_allow.txt`: one "<hex sha256> # reason" entry per
/// line; blank lines and `#` comments are ignored.
fn load_allowlist() -> BTreeSet<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("secret_scan_allow.txt");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("secret scan: cannot read {}: {e}", path.display()));
    let mut set = BTreeSet::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(h) = line.split_whitespace().next() {
            set.insert(h.to_ascii_lowercase());
        }
    }
    set
}

/// Workspace root: `crates/rl-wallet` is two levels below it.
fn repo_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let crates = manifest.parent().expect("crates/rl-wallet has a parent");
    crates
        .parent()
        .expect("crates/ sits in the workspace root")
        .to_path_buf()
}

/// Live repo scan: `git ls-files` at the workspace root; vendor and non-UTF-8
/// files are skipped; any un-allowlisted hit fails the test.
#[test]
fn live_repo_scan_has_no_unallowlisted_secrets() {
    let root = repo_root();
    let out = std::process::Command::new("git")
        .arg("ls-files")
        .current_dir(&root)
        .output()
        .unwrap_or_else(|e| panic!("secret scan: git ls-files: {e}"));
    assert!(
        out.status.success(),
        "git ls-files failed at {}",
        root.display()
    );
    let files: Vec<String> = std::str::from_utf8(&out.stdout)
        .expect("git ls-files output is UTF-8")
        .lines()
        .map(str::to_string)
        .collect();
    let allow = load_allowlist();
    let mut bad: Vec<(String, Hit)> = Vec::new();
    let mut scanned = 0usize;
    for path in &files {
        if path.starts_with(VENDOR_PREFIX) {
            continue;
        }
        let bytes = match std::fs::read(root.join(path)) {
            Ok(b) => b,
            Err(_) => continue,
        };
        let text = match String::from_utf8(bytes) {
            Ok(t) => t,
            Err(_) => continue, // non-UTF-8: skipped (card P3-B5-2)
        };
        scanned += 1;
        for h in scan_file(path, &text, &allow) {
            bad.push((path.clone(), h));
        }
    }
    if bad.is_empty() {
        println!(
            "secret scan: {scanned} files clean ({} allowlist entries)",
            allow.len()
        );
        return;
    }
    for (p, h) in &bad {
        println!(
            "secret scan hit {p}:{} kind={} hash={}",
            h.line,
            h.kind,
            &hex(&h.hash)[..12]
        );
    }
    panic!(
        "secret scan: {} unallowlisted secret hit(s) in {scanned} files — remove the secret or add a reviewed sha256 entry to tests/secret_scan_allow.txt",
        bad.len()
    );
}

/// The first 12 words of the BIP39 English wordlist.
const TWELVE: &str =
    "abandon ability able about absent absorb abstract absurd abuse access account accuse";

#[test]
fn a_twelve_word_wordlist_run_fails() {
    let hits = scan_file(
        "crates/rl-wallet/tests/fixture.rs",
        &format!("\"{TWELVE}\"\n"),
        &BTreeSet::new(),
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, "phrase");
    assert_eq!(hits[0].line, 1);
}

#[test]
fn an_eleven_word_run_does_not_fail() {
    let eleven = TWELVE.split(' ').take(11).collect::<Vec<_>>().join(" ");
    assert!(scan_file("x.rs", &format!("\"{eleven}\"\n"), &BTreeSet::new()).is_empty());
}

#[test]
fn a_wif_token_fails() {
    let wif = wif_encode(&[0xAB; 32], true, &Params::REGTEST);
    let hits = scan_file(
        "crates/rl-wallet/tests/fixture.rs",
        &format!("const K: &str = \"{wif}\";\n"),
        &BTreeSet::new(),
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, "wif");
    assert_eq!(hits[0].line, 1);
}

#[test]
fn an_allowlisted_phrase_passes() {
    let h = hex(&sha256(TWELVE.as_bytes()));
    let allow: BTreeSet<String> = BTreeSet::from([h]);
    let hits = scan_file(
        "crates/rl-wallet/tests/fixture.rs",
        &format!("\"{TWELVE}\"\n"),
        &allow,
    );
    assert!(hits.is_empty());
}

#[test]
fn an_allowlisted_wif_passes() {
    let wif = wif_encode(&[0xAB; 32], true, &Params::REGTEST);
    let h = hex(&sha256(wif.as_bytes()));
    let allow: BTreeSet<String> = BTreeSet::from([h]);
    let hits = scan_file("x.rs", &format!("const K: &str = \"{wif}\";\n"), &allow);
    assert!(hits.is_empty());
}

#[test]
fn a_vendor_path_is_skipped() {
    let hits = scan_file(
        "crates/rl-ghostrider/vendor/boost/lexical.hpp",
        &format!("\"{TWELVE}\"\n"),
        &BTreeSet::new(),
    );
    assert!(hits.is_empty());
}
