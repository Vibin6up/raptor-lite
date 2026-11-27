//! assert_cmd suite for rl-cli (card P2-B4-2).
//!
//! End-to-end in temp data dirs; `--json` output is asserted **strict**
//! with serde_json (`predicates` is not on the allowlist): exactly one
//! JSON object on a single line, nothing before or after.
//!
//! Coverage (card scope): all six subcommands; the e2e chain create →
//! address → restore (from a generated dump) → address sequence
//! continues; the word-once rule counted at the process level (stdout);
//! each exit code (1 usage, 2 vault/wrong-password, 3 store, 4 import
//! parse) asserted against a forced-failure case.
//!
//! The "generated dump" is assembled in code from the M12 fixed BIP39/
//! BIP32 vector (published mnemonic, seed hex, xprv and xpub — the same
//! values, including the 1003/1001 counters, as the node-generated
//! `test-vectors/dumpwallet/hd_counter.txt`). PLAN §4.3 layering keeps
//! this test crate on `rl-cli`'s own deps only (no `rl-wallet`), so the
//! public vector is the way to keep the dump's HD cross-check
//! (mnemonic → seed → xprv → xpub) self-consistent. The vector's xprv is
//! mainnet-tagged, so the restore half runs on `--network mainnet`.

// Clippy's `allow-unwrap-in-tests` (clippy.toml) only recognises
// `#[cfg(test)]` code, not this integration-test crate. The file-level
// allow restores that policy (same as rl-spv/tests/dgw_vectors.rs).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use assert_cmd::Command;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

const VERSION: &str = env!("CARGO_PKG_VERSION");

// ---------------------------------------------------------------------------
// public fixed vector (test-vectors/dumpwallet/hd_counter.txt — no secrets)

/// BIP39 published vector "abandon … about" (12 words = 11×abandon + about).
const M12_WORDS: &str = "abandon abandon abandon abandon abandon \
 abandon abandon abandon abandon abandon \
 abandon about";
/// M12 seed (passphrase "") — published BIP39 vector.
const M12_SEED: &str = "5eb00bbddcf069084889a8ab9155568165f5c453ccb85e70\
811aaed6f6da5fc19a5ac40b389cd370d086206dec8aa6c43daea6690f20ad3d8d48b2d2ce9e38e4";
/// M12 master/account xprv — published BIP32 vector (mainnet-tagged).
const M12_XPRV: &str = "xprv9s21ZrQH143K3GJpoapnV8SFfukcVBSfeCficPSGfubm\
SFDxo1kuHnLisriDvSnRRuL2Qrg5ggqHKNVpxR86QEC8w35uxmGoggxtQTPvfUu";
/// M12 xpub — published BIP32 vector (the xprv's public half).
const M12_XPUB: &str = "xpub661MyMwAqRbcFkPHucMnrGNzDwb6teAX1RbKQmqtEF8k\
K3Z7LZ59qafCjB9eCRLiTVG3uxBxgKvRgbubRhqSKXnGGb1aoaqLrpMBDrVxga8";
/// The account-level xpub `m/44'/200'/0'` of the M12 seed — what the v0
/// runtime reports/stores (`xpub_for_account(DEFAULT_ACCOUNT)`; a
/// master-level xpub cannot be derived further). Deterministic public
/// material: derived once from the published M12 vector and pinned here.
const M12_ACCOUNT_XPUB: &str = "xpub6ByAYSDxTGNYMr6J7JPE3WUhRMRBLJoYXfdMPi\
qqve61qCfJQT6bTC57Luq82ZEnicWD5dDc7Fjm1ynhTYeJMv3WDXxDMK8886T64wWPf9N";
/// A mainnet WIF line from the node-generated vector (public value).
const VECTOR_WIF: &str = "KxkugHKyK15j8TbbhYnpresmFocUvrZ2gzyHXnqbdLeZtEYLrEn9";

fn bin() -> Command {
    let mut c = Command::cargo_bin("rl-cli").expect("rl-cli binary is built by cargo test");
    // Hermetic: data-dir and password resolution must not leak from the
    // ambient environment (every test passes --data-dir explicitly).
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c
}

/// A unique temp data dir, removed on drop.
struct TmpDir(PathBuf);

impl TmpDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("rl-cli-test-{}-{n}-{tag}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        TmpDir(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A password file written into `dir` holding `content` (the file form
/// trims one trailing newline, P6-W2); the path is returned.
fn pw_file(dir: &Path, tag: &str, content: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let p = dir.join(format!("pw-{tag}-{n}.txt"));
    std::fs::write(&p, content).unwrap();
    p
}

/// Run the binary with `args`, unwrapping the spawn.
fn run(args: &[&str]) -> std::process::Output {
    bin().args(args).output().unwrap()
}

/// Strict-JSON assertion: stdout is exactly one JSON object on one line.
fn json_stdout(out: &std::process::Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(s.starts_with('{'), "stdout must start with '{{': {s:?}");
    assert_eq!(s.lines().count(), 1, "strict JSON is a single line: {s:?}");
    assert!(
        s.ends_with('\n'),
        "strict JSON ends with a single newline: {s:?}"
    );
    serde_json::from_str::<Value>(&s)
        .unwrap_or_else(|e| panic!("stdout is not strict JSON ({e}): {s:?}"))
}

/// Count how many times `needle` occurs in `haystack` (the word-once check
/// counts the mnemonic in the process stdout this way).
fn count_occurrences(haystack: &str, needle: &str) -> usize {
    haystack.match_indices(needle).count()
}

/// The generated dumpwallet file (HD section only, no legacy keys) for the
/// M12 vector — mirrors the node-generated hd_counter.txt: same header
/// shape, same HD values, same 1003/1001 counters.
fn generated_dump() -> String {
    format!(
        "# Wallet dump created by Raptoreum Core v2.0.04.01-unk\n\
         # * Created on 2026-10-29T00:00:00Z\n\
         # * Best block at time of backup was 0 (missing block hash),\n\
         #   mined on 2026-10-29T00:00:00Z\n\
         \n\
         # mnemonic: {M12_WORDS}\n\
         # mnemonic passphrase: \n\
         \n\
         # HD seed: {M12_SEED}\n\
         \n\
         # extended private masterkey: {M12_XPRV}\n\
         # extended public masterkey: {M12_XPUB}\n\
         \n\
         # external chain counter: 1003\n\
         # internal chain counter: 1001\n\
         \n\
         # End of dump\n"
    )
}

/// `address` in `dir` (mainnet, human mode) — returns the single printed
/// line.
fn address_of(dir: &Path) -> String {
    let out = run(&[
        "address",
        "--data-dir",
        dir.to_str().unwrap(),
        "--network",
        "mainnet",
    ]);
    assert!(
        out.status.success(),
        "address failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    let mut lines = s.lines();
    let only = lines.next().unwrap_or_default().to_string();
    assert!(
        lines.next().is_none(),
        "address prints exactly one line: {s:?}"
    );
    assert!(!only.is_empty(), "address printed nothing: {s:?}");
    only
}

// ---------------------------------------------------------------------------
// version (no runtime — the BENCH cold-start line)

#[test]
fn version_human() {
    let out = run(&["version"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    assert_eq!(s, format!("rl-cli {VERSION}\n"));
    assert!(
        !s.contains('\u{1b}'),
        "human output must be plain text (no ANSI)"
    );
}

#[test]
fn version_json_strict() {
    let out = run(&["version", "--json"]);
    assert!(out.status.success());
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(v.get("name"), Some(&Value::String("rl-cli".into())));
    assert_eq!(v.get("version"), Some(&Value::String(VERSION.into())));
}

// ---------------------------------------------------------------------------
// usage errors (exit 1 — clap and the CLI's own input checks)

#[test]
fn usage_errors_exit_1() {
    let cases: &[(&[&str], &str)] = &[
        (&[], "no subcommand"),
        (&["frobnicate"], "unknown subcommand"),
        (
            &["create", "--data-dir", "/tmp/x", "--network", "regtest"],
            "create without --password",
        ),
        (
            &[
                "restore",
                "--data-dir",
                "/tmp/x",
                "--name",
                "m",
                "--password",
                "Rv8#nTq3!wLs",
            ],
            "restore without a source",
        ),
        (
            &[
                "restore",
                "--data-dir",
                "/tmp/x",
                "--name",
                "m",
                "--password",
                "Rv8#nTq3!wLs",
                "--file",
                "a.txt",
                "--xpub",
                "tpub",
            ],
            "restore with two sources",
        ),
        (
            &[
                "create",
                "--data-dir",
                "/tmp/x",
                "--network",
                "regtest",
                "--name",
                "a/b",
                "--password",
                "Rv8#nTq3!wLs",
            ],
            "invalid wallet name (slash)",
        ),
        (
            &[
                "create",
                "--data-dir",
                "/tmp/x",
                "--network",
                "regtest",
                "--name",
                ".hidden",
                "--password",
                "Rv8#nTq3!wLs",
            ],
            "invalid wallet name (leading dot)",
        ),
        (
            &["xpub", "--data-dir", "/tmp/x", "--network", "testnet"],
            "invalid network value",
        ),
    ];
    for (args, why) in cases {
        let out = run(args);
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected exit 1 ({why}): got {:?}; stderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.stderr.is_empty(),
            "usage errors report on stderr ({why})"
        );
    }
}

// ---------------------------------------------------------------------------
// create — the one-time mnemonic (word-once at the process level)

#[test]
fn create_human_shows_mnemonic_exactly_once() {
    let dir = TmpDir::new("create-human");
    let out = run(&[
        "create",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "regtest",
        // P6-W2: the file form (one trailing newline trimmed) — this test
        // asserts human mode writes nothing to stderr, and the inline
        // --password now warns there.
        "--password-file",
        pw_file(dir.path(), "create-human", "Rv8#nTq3!wLs\n")
            .to_str()
            .unwrap(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).is_empty(),
        "human-mode create must not write stderr"
    );
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(!s.contains('\u{1b}'), "plain text only (no ANSI): {s:?}");
    let lines: Vec<&str> = s.lines().collect();
    assert_eq!(
        lines.len(),
        4,
        "create prints exactly four lines (name, shown-once, words, xpub): {s:?}"
    );
    assert_eq!(lines[0], "wallet created: main");
    assert!(
        lines[1].contains("shown once"),
        "explicit shown-once line required: {s:?}"
    );
    let words: Vec<&str> = lines[2].split_whitespace().collect();
    assert_eq!(words.len(), 24, "BIP39-256 mnemonic is 24 words: {s:?}");
    assert!(
        words
            .iter()
            .all(|w| w.bytes().all(|b| b.is_ascii_lowercase())),
        "words are lowercase BIP39 alphabet: {s:?}"
    );
    // The process-level word-once assertion: the full mnemonic line
    // appears exactly once in the whole stdout (complements B4-1's
    // in-crate unit test).
    assert_eq!(
        count_occurrences(&s, lines[2]),
        1,
        "the one-time secret appears exactly once in stdout: {s:?}"
    );
    assert!(
        lines[3].starts_with("xpub: ") && lines[3].len() > "xpub: ".len(),
        "public xpub line: {s:?}"
    );
}

#[test]
fn create_json_strict_mnemonic_field_once() {
    let dir = TmpDir::new("create-json");
    let out = run(&[
        "create",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(v.get("name"), Some(&Value::String("main".into())));
    assert!(v.get("created_at").and_then(Value::as_i64).is_some());
    let mnemonic = v
        .get("mnemonic")
        .and_then(Value::as_str)
        .expect("mnemonic field present");
    assert_eq!(
        mnemonic.split_whitespace().count(),
        24,
        "24 words in the mnemonic field: {mnemonic}"
    );
    let xpub = v.get("xpub").and_then(Value::as_str).unwrap_or_default();
    assert!(!xpub.is_empty(), "create reports the public xpub");
    // The `mnemonic` field appears exactly once in the single JSON object,
    // and the words themselves nowhere else in the output.
    let raw = String::from_utf8_lossy(&out.stdout).to_string();
    assert_eq!(
        count_occurrences(&raw, "\"mnemonic\""),
        1,
        "the mnemonic field appears exactly once: {raw:?}"
    );
    assert_eq!(
        count_occurrences(&raw, mnemonic),
        1,
        "the words appear exactly once in the output: {raw:?}"
    );
}

// ---------------------------------------------------------------------------
// e2e: create -> address -> restore (from the generated dump) ->
//       address sequence continues

#[test]
fn e2e_create_address_restore_generated_dump_address_continues() {
    let a = TmpDir::new("e2e-create");
    let b = TmpDir::new("e2e-restore-dump");
    let c = TmpDir::new("e2e-restore-words");
    let scratch = TmpDir::new("e2e-scratch");
    let (a_s, b_s, c_s) = (
        a.path().to_str().unwrap(),
        b.path().to_str().unwrap(),
        c.path().to_str().unwrap(),
    );

    // 1) create (mainnet)
    let out = run(&[
        "create",
        "--data-dir",
        a_s,
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
    assert!(v.get("mnemonic").and_then(Value::as_str).is_some());
    assert!(v.get("xpub").and_then(Value::as_str).is_some());

    // 2) address — the sequence advances on the fresh wallet (0, 1, …)
    let a0 = address_of(a.path());
    let a1 = address_of(a.path());
    assert_ne!(a0, a1, "fresh wallet: addresses advance (got {a0} twice?)");

    // 3) generate the dump (M12 vector, external counter 1003)
    let dump = scratch.path().join("dump.txt");
    std::fs::write(&dump, generated_dump()).unwrap();

    // 4) restore from the dump (DumpFile variant)
    let out = run(&[
        "restore",
        "--data-dir",
        b_s,
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--file",
        dump.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(
        v.get("mnemonic"),
        Some(&Value::Null),
        "words are never re-shown on restore"
    );
    assert_eq!(
        v.get("xpub"),
        Some(&Value::String(M12_ACCOUNT_XPUB.to_string())),
        "the restored wallet's xpub is the dump's seed's account xpub"
    );

    // 5) the restored wallet's sequence continues from the dump's counter
    //    (external 1003): first address at index 1003, next at 1004.
    let b0 = address_of(b.path());
    let b1 = address_of(b.path());
    assert_ne!(
        b0, b1,
        "restored wallet: addresses advance (got {b0} twice?)"
    );

    // 6) the same wallet restored from its words (Mnemonic variant) starts
    //    at index 0 — the baseline the dump wallet must NOT match.
    let out = run(&[
        "restore",
        "--data-dir",
        c_s,
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--words",
        M12_WORDS,
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(
        v.get("xpub"),
        Some(&Value::String(M12_ACCOUNT_XPUB.to_string())),
        "same wallet: restoring the words yields the same account xpub"
    );
    let c0 = address_of(c.path());

    // 7) continuation, not restart: the dump's counter is honoured.
    assert_ne!(
        b0, c0,
        "the dump's external counter (1003) must be honoured — the restored \
         sequence continues, it does not restart (b0={b0}, c0={c0})"
    );
}

// ---------------------------------------------------------------------------
// restore — the remaining RestoreSource variants reach B4-1's restore_wallet

#[test]
fn restore_xpub_variant_reaches_runtime_and_stores_row() {
    // F2 (card P3-H10): only the account-level xpub is accepted —
    // `rl-cli xpub` prints `m/44'/200'/0'`, and a master (depth-0) xpub
    // must be refused with an error naming the expected key.
    let dir = TmpDir::new("restore-xpub");
    let out = run(&[
        "restore",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--xpub",
        M12_XPUB,
        "--json",
    ]);
    assert!(!out.status.success(), "master xpub must be refused (F2)");
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(false)));
    let err = v.get("error").and_then(Value::as_str).unwrap_or_default();
    assert!(
        err.contains("the account xpub (m/44'/200'/0')"),
        "error must name the expected key, got: {err}"
    );

    let out = run(&[
        "restore",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--xpub",
        M12_ACCOUNT_XPUB,
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(v.get("mnemonic"), Some(&Value::Null));
    assert_eq!(
        v.get("xpub"),
        Some(&Value::String(M12_ACCOUNT_XPUB.to_string()))
    );
    // The stored xpub row is readable through the v0 shortcut.
    let out = run(&[
        "xpub",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(
        v.get("xpub"),
        Some(&Value::String(M12_ACCOUNT_XPUB.to_string()))
    );
}

#[test]
fn import_wif_vector_succeeds_and_unlock_serves_imported_key() {
    let dir = TmpDir::new("import-wif");
    let wif_file = dir.path().join("wif.txt");
    std::fs::write(
        &wif_file,
        format!("# imported key\n{VECTOR_WIF} 2026-10-29T00:00:00Z reserve=1 # addr=R9HWWVuXwDpvHCz83teSGaFpDb3g2q2VRP\n"),
    )
    .unwrap();
    let out = run(&[
        "import",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        wif_file.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(v.get("mnemonic"), Some(&Value::Null));
    assert_eq!(
        v.get("xpub"),
        Some(&Value::Null),
        "a WIF wallet has no HD xpub"
    );

    // Locked: no address source — the frozen loud-fail translates to exit 3
    // (store) with the typed message and an unlock hint.
    let out = run(&[
        "address",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
    ]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(err.contains("no address source"), "stderr: {err}");
    assert!(
        err.contains("pass --password"),
        "hint points at the fix: {err}"
    );

    // Unlocked: the imported key provides the address (stable — one key).
    let out = run(&[
        "address",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    let addr = v.get("address").and_then(Value::as_str).unwrap_or_default();
    assert!(!addr.is_empty(), "imported-key address: {v}");
    // v0: a WIF (imported-key) wallet serves exactly ONE receive address.
    // P4-B5-F1: both calls SUCCEED and return that same address — no row
    // write, no counter advance (the pre-F1 code recorded the address at
    // a fresh index on each call and the second hit the frozen B4-1
    // loud-fail, UNIQUE constraint → exit 3). Single-address until a
    // later phase adds per-key allocation.
    let out = run(&[
        "address",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "the 2nd WIF receive must succeed (same single address); stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(
        v.get("address").and_then(Value::as_str).expect("address"),
        addr,
        "both calls must serve the wallet's one address: {v}"
    );
}

// ---------------------------------------------------------------------------
// exit codes against forced failures

#[test]
fn address_wrong_password_exit_2() {
    let dir = TmpDir::new("wrong-pw");
    let out = run(&[
        "create",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
    ]);
    assert!(out.status.success(), "create first: {:?}", out.status);

    // Wrong password (human): exit 2, typed message on stderr.
    let out = run(&[
        "address",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "wrong",
    ]);
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(err.contains("wrong password"), "stderr: {err}");
    assert!(out.stdout.is_empty(), "no stdout on failure (human mode)");

    // Wrong password (--json): strict object, code 2.
    let out = run(&[
        "address",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "wrong",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2));
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(false)));
    assert_eq!(v.get("code"), Some(&Value::from(2)));
    assert!(v.get("error").and_then(Value::as_str).is_some());

    // The vault is intact: the right password unlocks and serves an address.
    let out = run(&[
        "address",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert!(
        !v.get("address")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .is_empty()
    );
}

#[test]
fn create_twice_exit_3_wallet_exists() {
    let dir = TmpDir::new("dup");
    let out = run(&[
        "create",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
    ]);
    assert!(out.status.success(), "first create: {:?}", out.status);
    let out = run(&[
        "create",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
    ]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(err.contains("a wallet already exists"), "stderr: {err}");
}

#[test]
fn address_empty_dir_exit_3_no_wallet() {
    let dir = TmpDir::new("addr-empty");
    let out = run(&[
        "address",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
    ]);
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(err.contains("no wallet"), "stderr: {err}");
}

#[test]
fn restore_bad_words_exit_4_import_parse() {
    let dir = TmpDir::new("badwords");
    let out = run(&[
        "restore",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--words",
        "definitely not twelve words at all",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(4),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(false)));
    assert_eq!(v.get("code"), Some(&Value::from(4)));
    assert!(
        !v.get("error")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .is_empty()
    );
}

#[test]
fn import_garbage_wif_exit_4_import_parse() {
    let dir = TmpDir::new("badwif");
    let wif_file = dir.path().join("bad.txt");
    std::fs::write(&wif_file, "not-a-valid-wif\n").unwrap();
    let out = run(&[
        "import",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        wif_file.to_str().unwrap(),
        "--json",
    ]);
    // The file yields a token (no parse error at extraction), so this
    // reaches the runtime: the B3 WIF importer rejects it -> exit 4.
    assert_eq!(
        out.status.code(),
        Some(4),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("code"), Some(&Value::from(4)));
}

// ---------------------------------------------------------------------------
// xpub (v0 shortcut) — success path against a real wallet

#[test]
fn xpub_no_wallet_exit_3_human() {
    let dir = TmpDir::new("xpub-none");
    let out = run(&[
        "xpub",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "regtest",
    ]);
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(err.contains("no wallet"), "stderr: {err}");
    assert!(out.stdout.is_empty(), "no stdout on failure (human mode)");
}

#[test]
fn xpub_no_wallet_exit_3_json_strict() {
    let dir = TmpDir::new("xpub-none-json");
    let out = run(&[
        "xpub",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "regtest",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(3));
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(false)));
    assert_eq!(v.get("code"), Some(&Value::from(3)));
    assert!(v.get("error").and_then(|e| e.as_str()).is_some());
}

#[test]
fn import_missing_file_exit_3() {
    let dir = TmpDir::new("import-missing");
    let out = run(&[
        "import",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "/nonexistent/wif-file-that-does-not-exist.txt",
    ]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn import_file_without_wif_line_exit_4() {
    let dir = TmpDir::new("import-nowif");
    let wif_file = dir.path().join("empty.txt");
    std::fs::write(&wif_file, "# only comments here\n\n# more comments\n").unwrap();
    let out = run(&[
        "import",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        wif_file.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(4),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("code"), Some(&Value::from(4)));
}

#[test]
fn xpub_success_matches_create() {
    let dir = TmpDir::new("xpub-ok");
    let out = run(&[
        "create",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    let created_xpub = v
        .get("xpub")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    assert!(!created_xpub.is_empty());

    // JSON: strict object, same value as create reported.
    let out = run(&[
        "xpub",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(
        v.get("xpub"),
        Some(&Value::String(created_xpub.to_string()))
    );

    // Human: the bare xpub line, nothing else.
    let out = run(&[
        "xpub",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
    ]);
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{created_xpub}\n")
    );
}

#[test]
fn xpub_truncated_store_exit_3_fail_closed() {
    // B4-R F1: a partially copied / crashed store (main file truncated to
    // one page) must fail closed — exit 3 in both modes, no xpub printed.
    // The P2-B4-2 byte scanner returned exit 0 with the xpub for exactly
    // this state; the v0 helper reads through B1's WAL-aware store open,
    // which SQLite rejects as malformed.
    let dir = TmpDir::new("xpub-trunc");
    let out = run(&[
        "create",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Truncate the store to one page (a copy interrupted mid-file).
    // `--network mainnet` lays out under `<data-dir>/main` (Chain::name).
    let db = dir.path().join("main").join("wallets").join("main.sqlite");
    let raw = std::fs::read(&db).unwrap();
    assert!(raw.len() > 4096, "the created store is multi-page");
    std::fs::write(&db, &raw[..4096]).unwrap();

    // Human mode: exit 3, error on stderr, nothing on stdout.
    let out = run(&[
        "xpub",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
    ]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "no xpub from a corrupt store: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).starts_with("error:"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // --json: strict object, ok:false, code:3.
    let out = run(&[
        "xpub",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::from(false)));
    assert_eq!(v.get("code"), Some(&Value::from(3)));
}

// ---------------------------------------------------------------------------
// card P3-B4-4: v1 commands (sync, balance, history, receive, send, status,
// peers) — temp data dirs with no network; `sync` is stopped by its
// timeout flag, the snapshot readers run against the idle runtime.

/// The four sync-phase names the CLI reports (snake case, stable).
const PHASES: [&str; 4] = ["idle", "headers", "scanning", "steady_state"];

fn assert_phase(v: &Value) {
    let p = v
        .as_str()
        .unwrap_or_else(|| panic!("phase not a string: {v}"));
    assert!(PHASES.contains(&p), "unknown phase {p:?}");
}

fn assert_hash64(v: &Value) {
    let h = v
        .as_str()
        .unwrap_or_else(|| panic!("hash not a string: {v}"));
    assert_eq!(h.len(), 64, "hash must be 64 hex chars: {h}");
    assert!(
        h.bytes().all(|c| c.is_ascii_hexdigit()),
        "hash must be hex: {h}"
    );
}

/// `sync --timeout`: the card's no-network stop. A fresh dir never reaches
/// steady state, so the flag lands first — exit 5 in both modes.
#[test]
fn v1_sync_timeout_exit_5() {
    let dir = TmpDir::new("v1-sync");
    let ds = dir.path().to_str().unwrap();

    // Human mode: progress lines on stdout, "not synced" line, exit 5.
    let out = run(&[
        "sync",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--timeout",
        "1s",
    ]);
    assert_eq!(
        out.status.code(),
        Some(5),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("not synced"), "stdout: {s:?}");
    assert!(s.contains("sync:"), "a progress line must print: {s:?}");

    // JSON mode: nothing until the end, then one object.
    let out = run(&[
        "sync",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--timeout",
        "1s",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(5),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(v.get("synced"), Some(&Value::Bool(false)));
    assert_phase(v.get("phase").unwrap());
    assert!(v.get("height").and_then(Value::as_u64).is_some());
    assert!(v.get("target_height").and_then(Value::as_u64).is_some());
    assert!(v.get("peers").and_then(Value::as_u64).is_some());
    assert!(
        v.get("eta_secs")
            .map(|e| e.is_null() || e.is_u64())
            .unwrap_or(false),
        "eta_secs is null or a number: {v}"
    );
    assert_hash64(v.get("tip_hash").unwrap());
    assert!(
        v.get("tip_chainlocked")
            .map(Value::is_boolean)
            .unwrap_or(false)
    );
}

/// `balance` on a fresh dir (no wallet): all-zero RTM balances, §6.3 trio.
#[test]
fn v1_balance_zero_for_fresh_dir() {
    let dir = TmpDir::new("v1-balance");
    let ds = dir.path().to_str().unwrap();

    let out = run(&["balance", "--data-dir", ds, "--network", "mainnet"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stdout);
    for needle in ["confirmed:", "unconfirmed:", "future locked:", "maturing:"] {
        assert!(s.contains(needle), "missing {needle:?} in {s:?}");
    }
    assert!(s.contains("0 sat"), "fresh dir balances are zero: {s:?}");

    let out = run(&[
        "balance",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--json",
    ]);
    assert!(out.status.success());
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
    for k in [
        "confirmed_sats",
        "unconfirmed_sats",
        "future_locked_sats",
        "maturing_sats",
    ] {
        assert_eq!(v.get(k), Some(&Value::from(0)), "{k}: {v}");
    }
    for k in [
        "confirmed_rtm",
        "unconfirmed_rtm",
        "future_locked_rtm",
        "maturing_rtm",
    ] {
        assert_eq!(
            v.get(k),
            Some(&Value::String("0.00000000".into())),
            "{k}: {v}"
        );
    }
}

/// `history` on a fresh dir: no rows, in both modes.
#[test]
fn v1_history_empty_fresh_dir() {
    let dir = TmpDir::new("v1-history");
    let ds = dir.path().to_str().unwrap();

    let out = run(&["history", "--data-dir", ds, "--network", "mainnet"]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "no transactions\n");

    let out = run(&[
        "history",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--limit",
        "5",
        "--json",
    ]);
    assert!(out.status.success());
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(v.get("transactions"), Some(&Value::Array(vec![])));
}

/// `status`: tip / chainlock / sync / live-mode shape (card §4.3). The
/// frozen API has no InstantSend live-state field, so `instant_send` is
/// reported as null rather than guessed.
#[test]
fn v1_status_shape() {
    let dir = TmpDir::new("v1-status");
    let ds = dir.path().to_str().unwrap();

    let out = run(&["status", "--data-dir", ds, "--network", "mainnet", "--json"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
    let tip = v.get("tip").unwrap();
    assert!(tip.get("height").and_then(Value::as_u64).is_some());
    assert_hash64(tip.get("hash").unwrap());
    assert!(
        tip.get("chainlocked")
            .map(Value::is_boolean)
            .unwrap_or(false)
    );
    let sync = v.get("sync").unwrap();
    assert_phase(sync.get("phase").unwrap());
    assert!(sync.get("height").and_then(Value::as_u64).is_some());
    assert!(sync.get("target_height").and_then(Value::as_u64).is_some());
    assert!(sync.get("peers").and_then(Value::as_u64).is_some());
    let live = v.get("live").unwrap();
    assert!(
        live.get("chainlock")
            .map(Value::is_boolean)
            .unwrap_or(false)
    );
    assert_eq!(
        live.get("instant_send"),
        Some(&Value::Null),
        "IS live state is not exposed by the frozen API: {v}"
    );

    // Human mode covers the same fields.
    let out = run(&["status", "--data-dir", ds, "--network", "mainnet"]);
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    for needle in [
        "tip:",
        "chainlocked:",
        "sync:",
        "chainlock:",
        "instant send:",
    ] {
        assert!(s.contains(needle), "missing {needle:?} in {s:?}");
    }
}

/// `peers`: connected / limit / distinct-subnet summary, both modes.
#[test]
fn v1_peers_shape() {
    let dir = TmpDir::new("v1-peers");
    let ds = dir.path().to_str().unwrap();

    let out = run(&["peers", "--data-dir", ds, "--network", "mainnet", "--json"]);
    assert!(out.status.success());
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
    let connected = v.get("connected").and_then(Value::as_u64).unwrap();
    let limit = v.get("limit").and_then(Value::as_u64).unwrap();
    assert!(v.get("distinct_subnets").and_then(Value::as_u64).is_some());
    assert!(
        connected <= limit,
        "never more connected than the limit ({connected} > {limit})"
    );

    let out = run(&["peers", "--data-dir", ds, "--network", "mainnet"]);
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("distinct /16 subnets"), "human peer line: {s:?}");
}

/// `receive` with no wallet in the dir: exit 3 in both modes (same
/// fail-closed behaviour P2 gave `address`).
#[test]
fn v1_receive_no_wallet_exit_3() {
    let dir = TmpDir::new("v1-receive-none");
    let ds = dir.path().to_str().unwrap();

    let out = run(&["receive", "--data-dir", ds, "--network", "mainnet"]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "no address printed");
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("error:"));

    let out = run(&[
        "receive",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(false)));
    assert_eq!(v.get("code"), Some(&Value::from(3)));
}

/// `receive` after `create`: next unused address (HD public derivation
/// works while locked), the sequence advances, an optional label is
/// accepted, and the P2 `address` name keeps working in parallel.
#[test]
fn v1_receive_after_create_advances_sequence() {
    let dir = TmpDir::new("v1-receive-hd");
    let ds = dir.path().to_str().unwrap();
    let out = run(&[
        "create",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // First receive (no password: HD derivation needs no unlock).
    let out = run(&[
        "receive",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
    let a0 = v.get("address").and_then(Value::as_str).unwrap();
    assert!(
        !a0.is_empty() && !a0.contains(char::is_whitespace),
        "{a0:?}"
    );

    // Second receive (with a label): a different, next-in-sequence
    // address — receive and address share the wallet's derivation index.
    let a1 = address_of(dir.path());
    assert_ne!(a0, a1, "sequence must advance ({a0} twice?)");

    let out = run(&[
        "receive",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--label",
        "shop",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    let a2 = v.get("address").and_then(Value::as_str).unwrap();
    assert_ne!(a2, a0);
    assert_ne!(a2, a1);
}

/// `receive --password wrong` on a created wallet: exit 2 in both modes
/// (the unlock attempt fails before any derivation).
#[test]
fn v1_receive_wrong_password_exit_2() {
    let dir = TmpDir::new("v1-receive-wrongpw");
    let ds = dir.path().to_str().unwrap();
    let out = run(&[
        "create",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--password-file",
        pw_file(dir.path(), "create", "Rv8#nTq3!wLs\n")
            .to_str()
            .unwrap(),
        "--json",
    ]);
    assert!(out.status.success());

    let wrong = pw_file(dir.path(), "wrong", "wrong\n");
    let out = run(&[
        "receive",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--password-file",
        wrong.to_str().unwrap(),
    ]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "no address on a failed unlock");
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("error:"));

    let out = run(&[
        "receive",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--password",
        "wrong",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(false)));
    assert_eq!(v.get("code"), Some(&Value::from(2)));
}

/// `send` without a vault password: exit 1 (usage) — building the draft
/// needs the unlocked keychain, so the password is mandatory.
#[test]
fn v1_send_requires_password_exit_1() {
    let dir = TmpDir::new("v1-send-nopw");
    let ds = dir.path().to_str().unwrap();

    let out = run(&[
        "send",
        "TSomeMainnetAddress00000000000000000000000",
        "100",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(false)));
    assert_eq!(v.get("code"), Some(&Value::from(1)));
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .to_lowercase()
            .contains("password")
    );

    // Human mode says the same thing on stderr.
    let out = run(&[
        "send",
        "TSomeMainnetAddress00000000000000000000000",
        "100",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("error:"));
}

/// `send` with an address that does not parse: exit 1 before any store
/// work, in both modes.
#[test]
fn v1_send_invalid_address_exit_1() {
    let dir = TmpDir::new("v1-send-badaddr");
    let ds = dir.path().to_str().unwrap();
    let out = run(&[
        "create",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--json",
    ]);
    assert!(out.status.success());

    let out = run(&[
        "send",
        "not-an-address",
        "100",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(false)));
    assert_eq!(v.get("code"), Some(&Value::from(1)));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("invalid address"),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// `send` with the wrong password: exit 2 before the draft is built.
#[test]
fn v1_send_wrong_password_exit_2() {
    let dir = TmpDir::new("v1-send-wrongpw");
    let ds = dir.path().to_str().unwrap();
    let out = run(&[
        "create",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--json",
    ]);
    assert!(out.status.success());
    let to = address_of(dir.path());

    let out = run(&[
        "send",
        &to,
        "100",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--password",
        "wrong",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(false)));
    assert_eq!(v.get("code"), Some(&Value::from(2)));
}

/// `send` on a funded-nothing wallet: the draft fails with
/// InsufficientFunds — exit 3 in both modes, nothing broadcast (there is
/// no network here anyway, and the failure happens before broadcast).
#[test]
fn v1_send_insufficient_funds_exit_3() {
    let dir = TmpDir::new("v1-send-poor");
    let ds = dir.path().to_str().unwrap();
    let out = run(&[
        "create",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--password-file",
        pw_file(dir.path(), "create", "Rv8#nTq3!wLs\n")
            .to_str()
            .unwrap(),
        "--json",
    ]);
    assert!(out.status.success());
    let to = address_of(dir.path());

    // Human mode: error on stderr, clean stdout, exit 3.
    let out = run(&[
        "send",
        &to,
        "1000000",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--password-file",
        pw_file(dir.path(), "send", "Rv8#nTq3!wLs\n")
            .to_str()
            .unwrap(),
        "--yes",
    ]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "no draft shown when it fails");
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("error:"));

    // JSON mode: ok:false, code:3.
    let out = run(&[
        "send",
        &to,
        "1000000",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--password",
        "Rv8#nTq3!wLs",
        "--yes",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(false)));
    assert_eq!(v.get("code"), Some(&Value::from(3)));
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .to_lowercase()
            .contains("fund"),
        "the error names the funds: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// `--help` lists every v1 command (the card's argument-handling floor).
#[test]
fn v1_help_lists_all_commands() {
    let out = run(&["--help"]);
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    for cmd in [
        "sync", "balance", "history", "receive", "send", "status", "peers",
    ] {
        assert!(s.contains(cmd), "--help must list {cmd:?}:\n{s}");
    }
    // The new exit code is documented for scripting.
    assert!(
        s.contains("exit code 5") || s.contains("5  "),
        "help shows the exit codes: {s}"
    );
}

/// P6-M4b: `send --fee-included` — the typed AMOUNT_SATS is the TOTAL sent
/// (payment + miner fee), paid out of the recipient's output. Flag surface:
/// `send --help` lists it; on a funded-nothing wallet the draft fails with
/// InsufficientFunds (exit 3, like any send). (A future wrapper is refused
/// at the API level — `draft_send` refuses `FeeIncluded` together with a
/// future, tested in rl-core — the v1 `send` command itself carries no
/// future flags.)
#[test]
fn v1_send_fee_included_flag_surface() {
    let out = run(&["send", "--help"]);
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("--fee-included"), "send --help: {s}");

    let dir = TmpDir::new("v1-send-fee-included");
    let ds = dir.path().to_str().unwrap();
    let out = run(&[
        "create",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--password-file",
        pw_file(dir.path(), "create", "Rv8#nTq3!wLs\n")
            .to_str()
            .unwrap(),
        "--json",
    ]);
    assert!(out.status.success());
    let to = address_of(dir.path());

    // Funded-nothing: the draft fails with InsufficientFunds — exit 3,
    // error names the funds.
    let out = run(&[
        "send",
        &to,
        "1000000",
        "--fee-included",
        "--data-dir",
        ds,
        "--network",
        "mainnet",
        "--password-file",
        pw_file(dir.path(), "send", "Rv8#nTq3!wLs\n")
            .to_str()
            .unwrap(),
        "--yes",
    ]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "no draft shown when it fails");
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("error:"));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .to_lowercase()
            .contains("fund"),
        "the error names the funds: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// P6-V04 (finding 012): one process per data folder

/// Every file under `dir` with its bytes (sorted by path): "nothing written"
/// is this map unchanged.
fn tree_snapshot(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let p = entry.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let bytes = std::fs::read(&p).unwrap();
                out.insert(p, bytes);
            }
        }
    }
    out
}

/// [`tree_snapshot`] without SQLite's reader scaffolding: a read-only
/// connection to a WAL database may create the `-shm` index and an empty
/// `-wal` file. Neither holds wallet data; every other byte must match.
fn data_snapshot(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    tree_snapshot(dir)
        .into_iter()
        .filter(|(p, bytes)| {
            let name = p.to_string_lossy();
            !(name.ends_with("-shm") || (name.ends_with("-wal") && bytes.is_empty()))
        })
        .collect()
}

/// The already-running message (rl-core `CoreError::AlreadyRunning`).
const V04_MSG: &str = "Raptor Lite is already running with this wallet folder.";

/// A regtest wallet with no peers configured (no `--connect`, no seeds):
/// the Core runs alone. Returns the dir, its password file and one of its
/// own addresses (taken before any lock is held).
fn v04_wallet(tag: &str) -> (TmpDir, PathBuf, String) {
    let dir = TmpDir::new(tag);
    let ds = dir.path().to_str().unwrap().to_string();
    // A password the P6-V09 rule accepts (12+ characters).
    let pw = pw_file(dir.path(), tag, "Rv8#nTq3!wLs\n");
    let out = run(&[
        "create",
        "--data-dir",
        &ds,
        "--network",
        "regtest",
        "--password-file",
        pw.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "create: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run(&["address", "--data-dir", &ds, "--network", "regtest"]);
    assert!(out.status.success());
    let to = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (dir, pw, to)
}

/// Finding 012 item 4, the CLI test line: a write command while another
/// process (the GUI) holds the data folder's lock prints the already-running
/// message on stderr — in `--json` mode too, beside the strict JSON error
/// object — exits non-zero (3), and writes not one byte under the data dir.
/// `send` and `receive` (a new address is a write) shown; once the holder
/// lets go, the same send gets past the lock.
#[test]
fn v04_write_commands_under_a_held_lock_refuse_and_write_nothing() {
    use rl_core::Chain;
    use rl_core::data_dir::DataDirLock;

    let (dir, pw, to) = v04_wallet("v04-locked");
    let ds = dir.path().to_str().unwrap();
    let pws = pw.to_str().unwrap();
    let send = |json: bool| {
        let mut args = vec![
            "send",
            to.as_str(),
            "100000",
            "--data-dir",
            ds,
            "--network",
            "regtest",
            "--password-file",
            pws,
            "--yes",
        ];
        if json {
            args.push("--json");
        }
        run(&args)
    };

    // The GUI's lock, held by this (other) process.
    let held = DataDirLock::acquire(dir.path(), Chain::Regtest).expect("hold the lock");
    let before = tree_snapshot(dir.path());

    let out = send(false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stderr: {stderr}");
    assert!(stderr.contains(V04_MSG), "stderr names the lock: {stderr}");
    assert!(out.stdout.is_empty(), "no draft shown");

    let out = send(true);
    assert_eq!(out.status.code(), Some(3));
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(false)));
    assert_eq!(v.get("error").and_then(Value::as_str), Some(V04_MSG));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(V04_MSG),
        "--json: the refusal reaches stderr too: {stderr:?}"
    );

    for json in [false, true] {
        let mut args = vec!["receive", "--data-dir", ds, "--network", "regtest"];
        if json {
            args.push("--json");
        }
        let out = run(&args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(3),
            "receive (json {json}): {stderr}"
        );
        assert!(
            stderr.contains(V04_MSG),
            "receive (json {json}): {stderr:?}"
        );
        if json {
            assert_eq!(
                json_stdout(&out).get("error").and_then(Value::as_str),
                Some(V04_MSG)
            );
        } else {
            assert!(out.stdout.is_empty(), "no address handed out");
        }
    }

    assert_eq!(
        tree_snapshot(dir.path()),
        before,
        "nothing under the data dir changed while the lock was held"
    );

    // Released: the same send gets past the lock (and fails on funds).
    drop(held);
    let v = json_stdout(&send(true));
    assert_ne!(v.get("error").and_then(Value::as_str), Some(V04_MSG), "{v}");
}

/// P6-V04-F1 (finding 012 items 4-5): the read-only commands answer while
/// another process holds the lock — `balance`, `history`, `assets`,
/// `future list`, `status`, `peers` (both modes) and `xpub` — opening the
/// wallet SQLite read-only: no wallet byte changes and no lock is taken.
#[test]
fn v04f1_read_commands_answer_under_a_held_lock() {
    use rl_core::Chain;
    use rl_core::data_dir::DataDirLock;

    let (dir, _pw, _to) = v04_wallet("v04f1-read");
    let ds = dir.path().to_str().unwrap();
    let held = DataDirLock::acquire(dir.path(), Chain::Regtest).expect("hold the lock");
    let before = data_snapshot(dir.path());

    let reads: [&[&str]; 7] = [
        &["balance"],
        &["history"],
        &["assets"],
        &["future", "list"],
        &["status"],
        &["peers"],
        &["xpub"],
    ];
    for cmd in reads {
        for json in [false, true] {
            let mut args: Vec<&str> = cmd.to_vec();
            args.extend(["--data-dir", ds, "--network", "regtest"]);
            if json {
                args.push("--json");
            }
            let out = run(&args);
            assert!(
                out.status.success(),
                "{args:?} under a held lock: exit {:?}, stdout {}, stderr {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if json {
                assert_eq!(json_stdout(&out).get("ok"), Some(&Value::Bool(true)));
            }
        }
    }
    let out = run(&[
        "balance",
        "--data-dir",
        ds,
        "--network",
        "regtest",
        "--json",
    ]);
    assert_eq!(
        json_stdout(&out)
            .get("confirmed_sats")
            .and_then(Value::as_u64),
        Some(0)
    );
    let out = run(&["history", "--data-dir", ds, "--network", "regtest"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("no transactions"));

    assert_eq!(
        data_snapshot(dir.path()),
        before,
        "read-only commands change no wallet byte"
    );
    // The lock stayed with its holder the whole time.
    assert!(DataDirLock::acquire(dir.path(), Chain::Regtest).is_err());
    drop(held);
}

// ---------------------------------------------------------------------------
// P6-X09 (finding 209): `backup` / `restore-backup`, and the exit code of a
// new password the rule refuses.

/// A test password the P6-V09 rule accepts.
const X09_PW: &str = "Kp4!zW9#mQ2x";

/// A regtest wallet in a fresh data dir: the dir, its password file and the
/// xpub `create` reported. (`create --json` prints the one-time mnemonic:
/// stdout is never echoed.)
fn x09_wallet(tag: &str) -> (TmpDir, PathBuf, String) {
    let dir = TmpDir::new(tag);
    let pw = pw_file(dir.path(), tag, &format!("{X09_PW}\n"));
    let out = run(&[
        "create",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "regtest",
        "--password-file",
        pw.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "create: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let xpub = json_stdout(&out)["xpub"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!xpub.is_empty(), "create reports the xpub");
    (dir, pw, xpub)
}

fn x09_backup(dir: &Path, pw: &Path, out: &Path, extra: &[&str]) -> std::process::Output {
    let mut args = vec![
        "backup",
        "--data-dir",
        dir.to_str().unwrap(),
        "--network",
        "regtest",
        "--out",
        out.to_str().unwrap(),
        "--password-file",
        pw.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    run(&args)
}

fn x09_restore(
    dir: &Path,
    pw: &Path,
    file: &Path,
    name: &str,
    extra: &[&str],
) -> std::process::Output {
    let mut args = vec![
        "restore-backup",
        "--data-dir",
        dir.to_str().unwrap(),
        "--network",
        "regtest",
        "--file",
        file.to_str().unwrap(),
        "--name",
        name,
        "--password-file",
        pw.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    run(&args)
}

/// stdout and stderr as text.
fn x09_text(out: &std::process::Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The wallet files under `dir` for regtest (none = nothing was left
/// behind by a refused restore).
fn x09_wallet_files(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir.join("regtest").join("wallets"))
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".sqlite"))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// A restore-backup refusal in `--json`: the exit code, strict JSON, no
/// path in the output (finding 065) and no wallet left behind. Returns the
/// error text.
fn x09_assert_refused(out: &std::process::Output, dst: &Path, file: &Path, code: i32) -> String {
    let (o, e) = x09_text(out);
    assert_eq!(out.status.code(), Some(code), "stdout: {o}\nstderr: {e}");
    let v = json_stdout(out);
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(v["code"], code, "{v}");
    let file_s = file.to_str().unwrap();
    let parent_s = file.parent().unwrap().to_str().unwrap();
    for text in [&o, &e] {
        assert!(!text.contains(file_s), "the backup path leaked: {text}");
        assert!(!text.contains(parent_s), "the backup folder leaked: {text}");
    }
    assert!(
        x09_wallet_files(dst).is_empty(),
        "a refused restore leaves no wallet"
    );
    v["error"].as_str().unwrap().to_string()
}

/// Finding 209: `backup --out` with `--password-file`, then
/// `restore-backup` into a fresh data dir under another name: the same
/// account comes back and unlocks with the backup's password. An existing
/// file is never overwritten (exit 3), and no path shows in the output.
#[test]
fn x09_backup_then_restore_backup_round_trip() {
    let (src, pw, xpub) = x09_wallet("x09-src");
    let files = TmpDir::new("x09-files");
    let file = files.path().join("wallet.rlbackup");
    let file_s = file.to_str().unwrap().to_string();

    let out = x09_backup(src.path(), &pw, &file, &["--json"]);
    let (o, e) = x09_text(&out);
    assert_eq!(out.status.code(), Some(0), "stderr: {e}");
    let v = json_stdout(&out);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["wallet"], "main", "{v}");
    let bytes = v["bytes"].as_u64().unwrap();
    assert_eq!(std::fs::metadata(&file).unwrap().len(), bytes);
    assert!(
        !o.contains(&file_s) && !e.contains(&file_s),
        "no path: {o}{e}"
    );
    assert!(
        std::fs::read(&file).unwrap().starts_with(b"RTMVLT01"),
        "the store's backup envelope"
    );

    // Human mode, a second file.
    let file2 = files.path().join("wallet2.rlbackup");
    let out = x09_backup(src.path(), &pw, &file2, &[]);
    let (o, e) = x09_text(&out);
    assert_eq!(out.status.code(), Some(0), "stderr: {e}");
    assert!(o.contains("backup written: wallet main"), "stdout: {o}");
    assert!(file2.is_file());

    // Never over an existing file: exit 3, the file untouched, no path.
    let before = std::fs::read(&file).unwrap();
    let out = x09_backup(src.path(), &pw, &file, &["--json"]);
    let (o, e) = x09_text(&out);
    assert_eq!(out.status.code(), Some(3), "stdout: {o}\nstderr: {e}");
    let v = json_stdout(&out);
    assert!(
        v["error"].as_str().unwrap().contains("already there"),
        "{v}"
    );
    assert!(
        !o.contains(&file_s) && !e.contains(&file_s),
        "no path: {o}{e}"
    );
    assert_eq!(std::fs::read(&file).unwrap(), before, "file untouched");

    // Restore into a fresh data dir under another name.
    let dst = TmpDir::new("x09-dst");
    let out = x09_restore(dst.path(), &pw, &file, "beta", &["--json"]);
    let (o, e) = x09_text(&out);
    assert_eq!(out.status.code(), Some(0), "stderr: {e}");
    let v = json_stdout(&out);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["name"], "beta", "{v}");
    assert_eq!(v["xpub"], xpub.as_str(), "the same account comes back");
    assert!(v["mnemonic"].is_null(), "a restore shows no words");
    assert!(
        !o.contains(&file_s) && !e.contains(&file_s),
        "no path: {o}{e}"
    );
    assert_eq!(
        x09_wallet_files(dst.path()),
        vec!["beta.sqlite".to_string()]
    );

    // The restored wallet unlocks with the backup's password.
    let out = run(&[
        "receive",
        "--data-dir",
        dst.path().to_str().unwrap(),
        "--network",
        "regtest",
        "--password-file",
        pw.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(json_stdout(&out)["address"].is_string());

    // A second restore into the same dir: a wallet is already there.
    let out = x09_restore(dst.path(), &pw, &file2, "gamma", &[]);
    let (_, e) = x09_text(&out);
    assert_eq!(out.status.code(), Some(3), "stderr: {e}");
    assert!(e.contains("a wallet already exists"), "stderr: {e}");
    assert_eq!(
        x09_wallet_files(dst.path()),
        vec!["beta.sqlite".to_string()]
    );
}

/// Finding 209: a wrong password at `restore-backup` exits 2 in plain
/// words; nothing is restored.
#[test]
fn x09_restore_backup_wrong_password_exit_2() {
    let (src, pw, _) = x09_wallet("x09-wpw");
    let files = TmpDir::new("x09-wpw-files");
    let file = files.path().join("wallet.rlbackup");
    let out = x09_backup(src.path(), &pw, &file, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", x09_text(&out).1);

    let dst = TmpDir::new("x09-wpw-dst");
    let other = pw_file(dst.path(), "other", "Zx8@cVb6!nMq\n");
    let out = x09_restore(dst.path(), &other, &file, "beta", &["--json"]);
    let err = x09_assert_refused(&out, dst.path(), &file, 2);
    assert!(err.contains("wrong password"), "{err}");
    // P6-X29 (delta a3 GPT F7): a damaged header fails the same check.
    assert!(err.contains("or the backup file is damaged"), "{err}");
    assert!(err.contains("the backup was made with"), "{err}");
}

/// P6-X29 (delta a3 F1): `backup --out` inside the data directory exits 1
/// before the password is read, writes nothing there and names no path; a
/// second `*.sqlite` beside the wallet would stop every later command
/// ("multiple wallet files"). The next command still works.
#[test]
fn x29_backup_into_the_data_dir_exits_1_and_keeps_one_wallet() {
    let (dir, pw, _) = x09_wallet("x29-datadir");
    let wallets = dir.path().join("regtest").join("wallets");
    let before = x09_wallet_files(dir.path());
    assert_eq!(before, vec!["main.sqlite".to_string()]);
    for out_path in [
        wallets.join("copy.sqlite"),
        dir.path().join("x.rlbackup"),
        dir.path()
            .join("regtest")
            .join("not-yet")
            .join("x.rlbackup"),
    ] {
        for extra in [&["--json"][..], &[][..]] {
            let out = x09_backup(dir.path(), &pw, &out_path, extra);
            let (o, e) = x09_text(&out);
            assert_eq!(
                out.status.code(),
                Some(1),
                "stdout: {o}
stderr: {e}"
            );
            let text = format!("{o}{e}");
            assert!(text.contains("data directory"), "{text}");
            let dir_s = dir.path().to_str().unwrap();
            assert!(!text.contains(dir_s), "the data dir leaked: {text}");
            assert!(!out_path.exists(), "nothing written");
        }
    }
    assert_eq!(x09_wallet_files(dir.path()), before, "one wallet file");
    let out = run(&[
        "receive",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "regtest",
        "--password-file",
        pw.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// P6-X43 (fix-check a3 Fable F5a): the data-directory refusal comes
/// before the password is read and before the wallet is looked for. A data
/// directory with no wallet and a `--password-file` that is not there
/// still answer exit 1 with the data-directory text: not the password
/// file's error (also exit 1, another text) and not "no wallet" (exit 3).
/// Red: the early check in `cmd_backup` removed (Core's own check then
/// answers only after the password was read and the wallet opened).
#[test]
fn x43_backup_into_the_data_dir_is_refused_before_the_password_is_read() {
    let dir = TmpDir::new("x43-early");
    let no_pw = dir.path().join("no-such-password-file.txt");
    let out_path = dir.path().join("x.rlbackup");
    for extra in [&["--json"][..], &[][..]] {
        let out = x09_backup(dir.path(), &no_pw, &out_path, extra);
        let (o, e) = x09_text(&out);
        let text = format!("{o}{e}");
        assert_eq!(out.status.code(), Some(1), "{text}");
        assert!(text.contains("data directory"), "{text}");
        assert!(!text.contains("password"), "the password was read: {text}");
        assert!(!text.contains("no wallet"), "{text}");
        assert!(!out_path.exists(), "nothing written");
    }
}

/// P6-X43 (fix-check a3 GPT F6): what `backup --help` says about the two
/// refusals. A file that exists inside the data directory (here the live
/// wallet file) is refused as "in the data directory" (exit 1), not as
/// "already exists" (exit 3); an existing file outside it is exit 3. The
/// wallet file is not touched and no path shows. Red: the two checks in
/// `cmd_backup` swapped (the wallet file answers exit 3).
#[test]
fn x43_an_existing_file_in_the_data_dir_exits_1_and_outside_it_3() {
    let (dir, pw, _) = x09_wallet("x43-order");
    let live = dir
        .path()
        .join("regtest")
        .join("wallets")
        .join("main.sqlite");
    let live_bytes = std::fs::read(&live).unwrap();
    let files = TmpDir::new("x43-order-files");
    let outside = files.path().join("taken.rlbackup");
    std::fs::write(&outside, b"keep me").unwrap();
    for extra in [&["--json"][..], &[][..]] {
        let out = x09_backup(dir.path(), &pw, &live, extra);
        let (o, e) = x09_text(&out);
        let text = format!("{o}{e}");
        assert_eq!(out.status.code(), Some(1), "{text}");
        assert!(text.contains("data directory"), "{text}");
        assert!(!text.contains(dir.path().to_str().unwrap()), "{text}");

        let out = x09_backup(dir.path(), &pw, &outside, extra);
        let (o, e) = x09_text(&out);
        let text = format!("{o}{e}");
        assert_eq!(out.status.code(), Some(3), "{text}");
        assert!(!text.contains("data directory"), "{text}");
        assert!(!text.contains(files.path().to_str().unwrap()), "{text}");
    }
    assert_eq!(std::fs::read(&live).unwrap(), live_bytes, "the wallet file");
    assert_eq!(std::fs::read(&outside).unwrap(), b"keep me");
    // The help line says so.
    let help = run(&["backup", "--help"]);
    let help = String::from_utf8_lossy(&help.stdout).replace('\n', " ");
    let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        help.contains("a path inside it is refused first (exit 1)"),
        "{help}"
    );
}

/// P6-X51 (X43-R C1): the wallets folder is a link to another disk.
/// `backup --out` at its real place (a new name, or the live wallet file
/// by its real path) exits 1 with the data-directory text before the
/// password is read (a missing password file is never looked at), writes
/// nothing there and names no path. Red: the root-only early check (a new
/// name reads the password first, and the missing file's error shows; the
/// live file answers exit 3, "already exists").
#[cfg(unix)]
#[test]
fn x51_backup_into_a_linked_wallets_folder_exits_1_before_the_password() {
    let (dir, pw, _) = x09_wallet("x51-linked");
    let disk = TmpDir::new("x51-linked-disk");
    let wallets = dir.path().join("regtest").join("wallets");
    let real = disk.path().join("wallets");
    std::fs::rename(&wallets, &real).unwrap();
    std::os::unix::fs::symlink(&real, &wallets).unwrap();
    let live = real.join("main.sqlite");
    let names = |d: &Path| -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    let (before, live_bytes) = (names(&real), std::fs::read(&live).unwrap());
    let no_pw = dir.path().join("no-such-password-file.txt");
    for out_path in [
        real.join("copy.sqlite"),
        real.join("x.rlbackup"),
        live.clone(),
    ] {
        for p in [&pw, &no_pw] {
            for extra in [&["--json"][..], &[][..]] {
                let out = x09_backup(dir.path(), p, &out_path, extra);
                let (o, e) = x09_text(&out);
                let text = format!("{o}{e}");
                assert_eq!(out.status.code(), Some(1), "{}: {text}", out_path.display());
                assert!(text.contains("data directory"), "{text}");
                assert!(!text.contains("password"), "the password was read: {text}");
                for d in [dir.path(), disk.path()] {
                    assert!(!text.contains(d.to_str().unwrap()), "a path: {text}");
                }
            }
        }
    }
    assert_eq!(names(&real), before, "nothing written");
    assert_eq!(std::fs::read(&live).unwrap(), live_bytes, "the wallet file");
    assert_eq!(
        x09_wallet_files(dir.path()),
        vec!["main.sqlite".to_string()]
    );
}

/// P6-X51b (P6-X51-R "Tests"): two more linked layouts for `backup
/// --out`. (a) The chain folder is a link to another disk: a new name in
/// it or in its wallets folder, and the live wallet file by its real
/// path, exit 1 with the data-directory text before the password is read
/// (a missing password file is never looked at), naming no path.
/// (b) The wallet file itself is a link to a third folder: its real path
/// and its sidecars there exit 1 the same way (not exit 3, "already
/// exists"); a new name beside it that starts with the file's
/// (`main.sqlite.rlbackup`) is saved. Red: the shared rule root-only
/// (`rl_core::in_data_folder` comparing the data folder alone): the new
/// names read the password first and the live files answer exit 3.
#[cfg(unix)]
#[test]
fn x51b_backup_beside_a_linked_chain_folder_or_wallet_file_exits_1_before_the_password() {
    let refused = |dir: &Path, pw: &Path, out_path: &Path, disk: &Path| {
        let no_pw = dir.join("no-such-password-file.txt");
        for p in [pw, no_pw.as_path()] {
            for extra in [&["--json"][..], &[][..]] {
                let out = x09_backup(dir, p, out_path, extra);
                let (o, e) = x09_text(&out);
                let text = format!("{o}{e}");
                assert_eq!(out.status.code(), Some(1), "{}: {text}", out_path.display());
                assert!(text.contains("data directory"), "{text}");
                assert!(!text.contains("password"), "the password was read: {text}");
                for d in [dir, disk] {
                    assert!(!text.contains(d.to_str().unwrap()), "a path: {text}");
                }
            }
        }
    };

    // (a) The chain folder on another disk.
    let (dir, pw, _) = x09_wallet("x51b-chain");
    let disk = TmpDir::new("x51b-chain-disk");
    let real = disk.path().join("regtest");
    std::fs::rename(dir.path().join("regtest"), &real).unwrap();
    std::os::unix::fs::symlink(&real, dir.path().join("regtest")).unwrap();
    let live = real.join("wallets").join("main.sqlite");
    let live_bytes = std::fs::read(&live).unwrap();
    let new_names = [
        real.join("x.rlbackup"),
        real.join("wallets").join("copy.sqlite"),
    ];
    for out_path in new_names.iter().chain([&live]) {
        refused(dir.path(), &pw, out_path, disk.path());
    }
    for p in &new_names {
        assert!(!p.exists(), "nothing written: {}", p.display());
    }
    assert_eq!(std::fs::read(&live).unwrap(), live_bytes, "the wallet file");

    // (b) The wallet file on another disk, linked back.
    let (dir, pw, _) = x09_wallet("x51b-file");
    let disk = TmpDir::new("x51b-file-disk");
    let wallets = dir.path().join("regtest").join("wallets");
    for e in std::fs::read_dir(&wallets).unwrap() {
        let name = e.unwrap().file_name();
        if name.to_string_lossy().starts_with("main.sqlite") {
            std::fs::rename(wallets.join(&name), disk.path().join(&name)).unwrap();
        }
    }
    let real = disk.path().join("main.sqlite");
    std::os::unix::fs::symlink(&real, wallets.join("main.sqlite")).unwrap();
    let live_bytes = std::fs::read(&real).unwrap();
    for name in [
        "main.sqlite",
        "main.sqlite-wal",
        "main.sqlite-shm",
        "main.sqlite-journal",
    ] {
        refused(dir.path(), &pw, &disk.path().join(name), disk.path());
    }
    assert_eq!(std::fs::read(&real).unwrap(), live_bytes, "the wallet file");
    let beside = disk.path().join("main.sqlite.rlbackup");
    let out = x09_backup(dir.path(), &pw, &beside, &["--json"]);
    assert_eq!(out.status.code(), Some(0), "beside: {}", x09_text(&out).1);
    assert!(beside.is_file(), "a new name beside the real file is saved");
}

/// Finding 209 (and P6-X02): a backup file changed after it was made is
/// refused (exit 4, the damaged-file text); nothing is restored.
#[test]
fn x09_restore_backup_tampered_file_exit_4() {
    let (src, pw, _) = x09_wallet("x09-tamper");
    let files = TmpDir::new("x09-tamper-files");
    let file = files.path().join("wallet.rlbackup");
    let out = x09_backup(src.path(), &pw, &file, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", x09_text(&out).1);

    // One bit in the middle of the database image (after the 72-byte
    // header, before the 32-byte MAC).
    let mut bytes = std::fs::read(&file).unwrap();
    assert!(bytes.len() > 1024, "a whole wallet database");
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x01;
    let bad = files.path().join("tampered.rlbackup");
    std::fs::write(&bad, &bytes).unwrap();

    let dst = TmpDir::new("x09-tamper-dst");
    let out = x09_restore(dst.path(), &pw, &bad, "beta", &["--json"]);
    let err = x09_assert_refused(&out, dst.path(), &bad, 4);
    assert_eq!(
        err, "This file is not a Raptor Lite backup, or it is damaged.",
        "{err}"
    );
    // Human mode: the same words on stderr.
    let out = x09_restore(dst.path(), &pw, &bad, "beta", &[]);
    let (_, e) = x09_text(&out);
    assert_eq!(out.status.code(), Some(4), "stderr: {e}");
    assert!(e.contains("is damaged"), "stderr: {e}");
    assert!(x09_wallet_files(dst.path()).is_empty());
}

/// Finding 209 (and P6-X02): a backup in the early, unauthenticated
/// format (version 1, test builds only) is refused with the "make a new
/// backup" text (exit 4); nothing is restored.
#[test]
fn x09_restore_backup_early_format_exit_4() {
    let files = TmpDir::new("x09-v1-files");
    let mut v1 = b"RTMVLT01".to_vec();
    v1.extend_from_slice(&1_u32.to_le_bytes());
    let payload = b"an early test build's backup";
    v1.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    v1.extend_from_slice(payload);
    v1.extend_from_slice(&[0_u8; 32]);
    let file = files.path().join("early.rlbackup");
    std::fs::write(&file, &v1).unwrap();

    let dst = TmpDir::new("x09-v1-dst");
    let pw = pw_file(dst.path(), "v1", &format!("{X09_PW}\n"));
    let out = x09_restore(dst.path(), &pw, &file, "beta", &["--json"]);
    let err = x09_assert_refused(&out, dst.path(), &file, 4);
    assert!(err.contains("early test version"), "{err}");
    assert!(err.contains("make a new backup"), "{err}");
}

/// Finding 209: a new password the rule refuses (`password`) exits 1, the
/// usage code, with the rule's sentence — from create, restore and import
/// — never 3 (a store error: a script that retries on 3 would loop).
#[test]
fn x09_weak_password_exits_1_with_the_rules_sentence() {
    const RULE: &str = "The password needs at least 12 characters.";
    let dir = TmpDir::new("x09-weak");
    let ds = dir.path().to_str().unwrap().to_string();
    let pw = pw_file(dir.path(), "weak", "password\n");
    let pw_s = pw.to_str().unwrap().to_string();

    let out = run(&[
        "create",
        "--data-dir",
        &ds,
        "--network",
        "regtest",
        "--password-file",
        &pw_s,
    ]);
    let (o, e) = x09_text(&out);
    assert_eq!(out.status.code(), Some(1), "stdout: {o}\nstderr: {e}");
    assert!(e.contains(&format!("error: {RULE}")), "stderr: {e}");

    let out = run(&[
        "create",
        "--data-dir",
        &ds,
        "--network",
        "regtest",
        "--password-file",
        &pw_s,
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let v = json_stdout(&out);
    assert_eq!(v["code"], 1, "{v}");
    assert_eq!(v["error"], RULE, "{v}");

    let words = pw_file(dir.path(), "words", &format!("{M12_WORDS}\n"));
    let out = run(&[
        "restore",
        "--data-dir",
        &ds,
        "--network",
        "regtest",
        "--words-file",
        words.to_str().unwrap(),
        "--password-file",
        &pw_s,
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", x09_text(&out).1);
    assert_eq!(json_stdout(&out)["error"], RULE);

    let wif = pw_file(dir.path(), "wif", &format!("{VECTOR_WIF}\n"));
    let out = run(&[
        "import",
        wif.to_str().unwrap(),
        "--data-dir",
        &ds,
        "--network",
        "regtest",
        "--password-file",
        &pw_s,
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", x09_text(&out).1);
    assert_eq!(json_stdout(&out)["error"], RULE);

    assert!(
        x09_wallet_files(dir.path()).is_empty(),
        "no wallet was made"
    );
}
