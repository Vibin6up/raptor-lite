//! P6-V25 (finding 039; consolidation spec §4's V25 row): `rl-cli
//! consolidate` at the process level, with no harness. A regtest wallet
//! with no peers runs its Core alone, and these refusals all come before
//! anything could be signed or sent: the auth rule (as `send`, P6-V18; the
//! two-step unlock cases are in `twofa.rs`), the argument rules, and Core's
//! own refusals in the CLI's wording. "Without `--yes` nothing changes" is
//! shown on the data folder byte for byte.
//!
//! The `--yes` guard on a non-empty plan, the fee bound over a plan, the
//! exit codes per run end and Ctrl-C = Stop are proven on a scripted run in
//! `src/cli.rs`'s unit tests (the lib exposes only `run`, and a funded
//! wallet needs the harness). Sending real rounds is V27's regtest e2e.

// Clippy's `allow-unwrap-in-tests` only recognises `#[cfg(test)]` code (as
// in `cli.rs`).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use assert_cmd::Command;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicU32, Ordering};

/// A password the P6-V09 rule accepts (the shared test text).
const PW: &str = "Kp4!zW9#mQ2x";

/// A valid regtest address no test wallet holds (the uncompressed vector
/// of `e2e_regtest.rs`).
const FOREIGN: &str = "yWqxMEQoxxeQUUpm2UiDuepa8XKNskzutx";

/// 200 RTM in satoshi (the GUI's default threshold).
const BELOW: &str = "20000000000";

fn bin() -> Command {
    let mut c = Command::cargo_bin("rl-cli").expect("rl-cli binary is built by cargo test");
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c.env_remove("RL_2FA_CODE");
    c
}

struct TmpDir(PathBuf);

impl TmpDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("rl-cli-v25-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn s(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Strict JSON: one object on one line.
fn json_stdout(out: &Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout);
    assert_eq!(s.lines().count(), 1, "one JSON line: {s:?}");
    serde_json::from_str(s.trim()).unwrap_or_else(|e| panic!("bad JSON {s:?}: {e}"))
}

/// A regtest wallet (no peers: the Core runs alone), its password file
/// (outside the data folder) and its first address.
fn wallet(tag: &str) -> (TmpDir, TmpDir, PathBuf, String) {
    let dir = TmpDir::new(tag);
    let secrets = TmpDir::new(&format!("{tag}-pw"));
    let pw = secrets.0.join("pw.txt");
    std::fs::write(&pw, format!("{PW}\n")).unwrap();
    let out = bin()
        .args([
            "create",
            "--data-dir",
            dir.s(),
            "--network",
            "regtest",
            "--json",
        ])
        .arg("--password-file")
        .arg(&pw)
        .output()
        .unwrap();
    // `create --json` prints the one-time mnemonic: never echo stdout.
    assert!(out.status.success(), "create: {}", text(&out).1);
    let out = bin()
        .args(["address", "--data-dir", dir.s(), "--network", "regtest"])
        .output()
        .unwrap();
    assert!(out.status.success(), "address: {}", text(&out).1);
    let addr = text(&out).0.trim().to_string();
    (dir, secrets, pw, addr)
}

fn consolidate(dir: &str, extra: &[&str]) -> Output {
    bin()
        .args(["consolidate", "--data-dir", dir, "--network", "regtest"])
        .args(extra)
        .output()
        .unwrap()
}

fn consolidate_pw(dir: &str, pw: &Path, extra: &[&str]) -> Output {
    bin()
        .args(["consolidate", "--data-dir", dir, "--network", "regtest"])
        .arg("--password-file")
        .arg(pw)
        .args(extra)
        .output()
        .unwrap()
}

/// Every file under `dir` with its bytes, minus SQLite's reader scaffolding
/// (the `-shm` index and an empty `-wal`), which holds no wallet data.
fn data_snapshot(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let p = entry.unwrap().path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            let bytes = std::fs::read(&p).unwrap();
            let name = p.to_string_lossy();
            if !(name.ends_with("-shm") || (name.ends_with("-wal") && bytes.is_empty())) {
                out.insert(p, bytes);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// the auth rule (as `send`, P6-V18)

/// No password: a usage error (exit 1) before Core starts, in both modes —
/// the plan reads the unlocked keys, so the password is required.
#[test]
fn consolidate_needs_the_password() {
    let (dir, _s, _pw, _) = wallet("nopw");
    let out = consolidate(dir.s(), &["--below", BELOW, "--json"]);
    assert_eq!(out.status.code(), Some(1), "{:?}", text(&out));
    let v = json_stdout(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["code"], 1);
    assert!(v["error"].as_str().unwrap().contains("password"), "{v}");

    let out = consolidate(dir.s(), &["--below", BELOW]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(text(&out).1.starts_with("error:"), "{:?}", text(&out));
}

/// A wrong password: refused at the unlock (exit 2, Core's words), before
/// any plan.
#[test]
fn consolidate_with_a_wrong_password_refuses_at_the_unlock() {
    let (dir, s, _pw, _) = wallet("wrongpw");
    let bad = s.0.join("bad.txt");
    std::fs::write(&bad, "Wrong-Password-1!\n").unwrap();
    let out = consolidate_pw(dir.s(), &bad, &["--below", BELOW, "--json"]);
    assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
    let v = json_stdout(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"], "wrong password");
    assert!(v.get("plan").is_none(), "{v}");
}

// ---------------------------------------------------------------------------
// argument rules

/// `--to` and `--unused` name two destinations: a usage error (exit 1).
#[test]
fn consolidate_to_and_unused_together_refuse() {
    let (dir, _s, pw, addr) = wallet("both");
    let out = consolidate_pw(dir.s(), &pw, &["--below", BELOW, "--to", &addr, "--unused"]);
    let (o, e) = text(&out);
    assert_eq!(out.status.code(), Some(1), "stdout: {o}\nstderr: {e}");
    assert!(e.contains("cannot be used with"), "{e}");
    assert!(o.is_empty(), "{o}");
}

/// An address that does not parse: exit 1 before Core starts.
#[test]
fn consolidate_bad_address_refuses() {
    let (dir, _s, pw, _) = wallet("badaddr");
    let out = consolidate_pw(
        dir.s(),
        &pw,
        &["--below", BELOW, "--to", "not-an-address", "--json"],
    );
    assert_eq!(out.status.code(), Some(1), "{:?}", text(&out));
    let v = json_stdout(&out);
    assert!(
        v["error"].as_str().unwrap().contains("invalid address"),
        "{v}"
    );
}

/// A fee rate above the 1,000 sat/vB ceiling: exit 1, and `--allow-high-fee`
/// (which lifts the 1 RTM miner-fee bound) does not lift it. A zero
/// `--below` is refused the same way, in Core's words.
#[test]
fn consolidate_fee_rate_above_the_max_and_zero_below_refuse() {
    let (dir, _s, pw, _) = wallet("rate");
    for extra in [&[][..], &["--allow-high-fee"][..]] {
        let mut args = vec!["--below", BELOW, "--fee-rate", "1001", "--json"];
        args.extend_from_slice(extra);
        let out = consolidate_pw(dir.s(), &pw, &args);
        assert_eq!(out.status.code(), Some(1), "{:?}", text(&out));
        let v = json_stdout(&out);
        // P6-V06-F2: the limit comes from Core's constant, with its separator.
        assert!(v["error"].as_str().unwrap().contains("1,000 sat/vB"), "{v}");
    }
    let out = consolidate_pw(dir.s(), &pw, &["--below", "0", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{:?}", text(&out));
    let v = json_stdout(&out);
    assert!(v["error"].as_str().unwrap().contains("above zero"), "{v}");
}

/// A destination that is not this wallet's: Core's refusal, in its words,
/// as a store error (exit 3).
#[test]
fn consolidate_a_foreign_destination_refuses_in_cores_words() {
    let (dir, _s, pw, _) = wallet("foreign");
    let out = consolidate_pw(dir.s(), &pw, &["--below", BELOW, "--to", FOREIGN, "--json"]);
    assert_eq!(out.status.code(), Some(3), "{:?}", text(&out));
    let v = json_stdout(&out);
    assert_eq!(v["error"], "Choose one of this wallet's own addresses.");
}

// ---------------------------------------------------------------------------
// the plan without --yes

/// Without `--yes` the plan prints and the data folder (the wallet, its
/// rows and settings) is unchanged byte for byte; the same with `--yes` when
/// there is nothing to combine. `--unused` pays the address Receive shows.
#[test]
fn consolidate_without_yes_prints_the_plan_and_changes_nothing() {
    let (dir, _s, pw, addr) = wallet("plan");
    let before = data_snapshot(&dir.0);

    let out = consolidate_pw(dir.s(), &pw, &["--below", BELOW]);
    let (o, e) = text(&out);
    assert_eq!(out.status.code(), Some(0), "stdout: {o}\nstderr: {e}");
    assert!(o.starts_with("input consolidation plan:"), "{o}");
    assert!(o.contains("coins under:  200.00000000 RTM"), "{o}");
    assert!(o.contains(&format!("destination:  {addr}")), "{o}");
    assert!(o.contains("nothing to combine"), "{o}");
    assert!(
        !o.contains(PW) && !e.contains(PW),
        "the password never prints"
    );

    let out = consolidate_pw(dir.s(), &pw, &["--below", BELOW, "--json"]);
    assert_eq!(out.status.code(), Some(0), "{:?}", text(&out));
    let v = json_stdout(&out);
    assert_eq!(v["event"], "plan");
    assert_eq!(v["ok"], true);
    assert_eq!(v["confirmed"], false);
    assert_eq!(v["plan"]["id"], Value::Null);
    assert_eq!(v["plan"]["empty"], "no_coins");
    assert_eq!(v["plan"]["rounds"], Value::Array(vec![]));
    assert_eq!(v["plan"]["destination"], addr.as_str());
    assert_eq!(v["plan"]["threshold_sats"], 20_000_000_000u64);

    let out = consolidate_pw(dir.s(), &pw, &["--below", BELOW, "--yes", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{:?}", text(&out));
    assert_eq!(json_stdout(&out)["confirmed"], false);

    let out = consolidate_pw(dir.s(), &pw, &["--below", BELOW, "--unused", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{:?}", text(&out));
    assert_eq!(json_stdout(&out)["plan"]["destination"], addr.as_str());

    assert!(
        data_snapshot(&dir.0) == before,
        "the data folder changed under a plan that sent nothing"
    );
}
