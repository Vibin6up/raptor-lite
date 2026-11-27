//! P6-X63a: `rl-cli import --fast [--electrum …]` mirrors `restore --fast`.
//!
//! - `import_help_lists_fast_and_electrum` — the usage lines are there.
//! - `import_fast_drives_the_live_side_as_restore_fast_does` — on a chain
//!   with nothing to dial (regtest, no `--connect`, an empty address book)
//!   `import --fast` needs the live side exactly as `restore --fast` does:
//!   the same exit code and message, and no wallet is created; without
//!   `--fast` the same import runs offline, as before.
//!
//! The fast path itself — Electrum proofs per import source and the P2P
//! fallback — is proven in rl-core (`restore_coverage::fast_import`), and
//! timed live by the mainnet-ro suite.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use assert_cmd::Command;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A regtest-only test key (the e2e suites' harness key; it is never used
/// on mainnet).
const REGTEST_WIF: &str = "cUUk4QYK8Bd7LXPBCWrczcB6Kfa8vT6nyrV24sKpvAz7PHR6ns2B";
/// A password that meets the 12-character rule (P6-V09).
const PW: &str = "Rv8#nTq3!wLs";

fn bin() -> Command {
    let mut c = Command::cargo_bin("rl-cli").expect("rl-cli binary is built by cargo test");
    // Hermetic: nothing leaks in from the ambient environment.
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c
}

/// A unique temp dir, removed on drop.
struct TmpDir(PathBuf);

impl TmpDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!(
            "rl-cli-fastimport-{}-{n}-{tag}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).unwrap();
        TmpDir(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn arg(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The one JSON object a `--json` run prints on stdout.
fn json_stdout(out: &std::process::Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    serde_json::from_str::<Value>(s.trim())
        .unwrap_or_else(|e| panic!("stdout is not one JSON object ({e}): {s:?}"))
}

/// Whether a wallet file (`wallets/*.sqlite`) exists anywhere under `dir`.
fn has_wallet_file(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    rd.flatten().any(|e| {
        let p = e.path();
        let in_wallets = dir.file_name().is_some_and(|n| n == "wallets");
        if p.is_dir() {
            has_wallet_file(&p)
        } else {
            in_wallets && p.extension().is_some_and(|x| x == "sqlite")
        }
    })
}

#[test]
fn import_help_lists_fast_and_electrum() {
    let out = bin().args(["import", "--help"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let help = String::from_utf8_lossy(&out.stdout).to_string();
    let tokens: Vec<&str> = help.split_whitespace().collect();
    for flag in ["--fast", "--electrum"] {
        assert!(
            tokens.contains(&flag),
            "`import --help` lists {flag}: {help}"
        );
    }
    assert!(
        help.contains("restore --fast"),
        "the usage line says it works as `restore --fast`: {help}"
    );
}

#[test]
fn import_fast_drives_the_live_side_as_restore_fast_does() {
    let src = TmpDir::new("src");
    let wif_file = src.path().join("wif.txt");
    std::fs::write(&wif_file, format!("{REGTEST_WIF}\n")).unwrap();
    let wif = wif_file.to_str().unwrap();

    // `import --fast`: the live side is required, and regtest without
    // `--connect` has nothing to dial — the start fails before any wallet
    // is written.
    let a = TmpDir::new("import-fast");
    let imp = bin()
        .args([
            "import",
            "--data-dir",
            a.arg(),
            "--network",
            "regtest",
            "--password",
            PW,
            "--fast",
            "--electrum",
            "127.0.0.1:50001",
            wif,
            "--json",
        ])
        .output()
        .unwrap();
    // `restore --fast` from the same key on the same kind of folder.
    let b = TmpDir::new("restore-fast");
    let res = bin()
        .args([
            "restore",
            "--data-dir",
            b.arg(),
            "--network",
            "regtest",
            "--password",
            PW,
            "--fast",
            "--electrum",
            "127.0.0.1:50001",
            "--wif-file",
            wif,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        !res.status.success(),
        "restore --fast needs the live side: {res:?}"
    );
    assert_eq!(
        imp.status.code(),
        res.status.code(),
        "import --fast exits as restore --fast does: import {imp:?} / restore {res:?}"
    );
    let (ji, jr) = (json_stdout(&imp), json_stdout(&res));
    assert_eq!(ji.get("ok"), Some(&Value::Bool(false)), "{ji}");
    assert_eq!(
        ji.get("error"),
        jr.get("error"),
        "the same start error: import {ji} / restore {jr}"
    );
    assert!(
        ji.get("error")
            .and_then(Value::as_str)
            .is_some_and(|e| e.contains("embedded seeds")),
        "the error names the missing live side: {ji}"
    );
    assert!(
        !has_wallet_file(a.path()),
        "a failed start writes no wallet"
    );

    // Without `--fast` the same import stays offline and succeeds.
    let c = TmpDir::new("import-plain");
    let plain = bin()
        .args([
            "import",
            "--data-dir",
            c.arg(),
            "--network",
            "regtest",
            "--password",
            PW,
            wif,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        plain.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&plain.stderr)
    );
    assert_eq!(json_stdout(&plain).get("ok"), Some(&Value::Bool(true)));
    assert!(
        has_wallet_file(c.path()),
        "the plain import wrote its wallet"
    );
}
