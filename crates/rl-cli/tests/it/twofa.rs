//! P6-V18 (findings 011 card 3 + 066 card 8, the CLI part): the CLI follows
//! the lock and two-step unlock (2FA) rule.
//!
//! A test wallet gets two-step unlock through the Core API in-process
//! (`rl_core::totp` computes the codes), then the built `rl-cli` binary is
//! driven against it. These tests need no harness: the unlock happens
//! before any draft or network work, so `receive --password` (which only
//! unlocks and derives) proves an accepted code, and `send` proves the
//! refusals. The live "a right code sends" checks are scenario 7 of
//! `e2e_regtest.rs`.
//!
//! No code, password or TOTP secret is ever printed by these tests.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use assert_cmd::Command;
use rl_core::Chain;
use rl_core::api::{Core, CoreConfig, SecretString};
use rl_core::totp::{TotpSecret, step_at};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PASSWORD: &str = "Tq7!vRw2#kLp";
/// The locked-receive note (lock-2fa spec §3).
const NOTE: &str = "not checked against the wallet's keys until you unlock";

/// Core keeps one runtime per process: the in-process setups take turns.
static CORE_SLOT: Mutex<()> = Mutex::new(());

struct TmpDir(PathBuf);

impl TmpDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("rl-cli-v18-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn s(&self) -> &str {
        self.0.to_str().unwrap()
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

fn bin() -> Command {
    let mut c = Command::cargo_bin("rl-cli").expect("rl-cli binary is built by cargo test");
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c.env_remove("RL_2FA_CODE");
    // No test may hang on a prompt: stdin is never a terminal here.
    c.timeout(Duration::from_secs(120));
    c
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn code_for(secret: &TotpSecret, step: u64) -> String {
    format!("{:06}", secret.code_at_step(step))
}

/// A fresh, never-used code: the step after now (inside the ±1 window and
/// newer than the step the setup used, even across a 30 s boundary).
fn next_code(secret: &TotpSecret) -> String {
    code_for(secret, step_at(now_secs()) + 1)
}

/// A six-digit code that matches none of the steps the window accepts.
fn wrong_code(secret: &TotpSecret) -> String {
    let now = step_at(now_secs());
    let taken: Vec<u32> = (now.saturating_sub(2)..=now + 2)
        .map(|s| secret.code_at_step(s))
        .collect();
    let mut c = (secret.code_at_step(now) + 500_000) % 1_000_000;
    while taken.contains(&c) {
        c = (c + 1) % 1_000_000;
    }
    format!("{c:06}")
}

fn create_wallet(dir: &str) {
    let out = bin()
        .args([
            "create",
            "--data-dir",
            dir,
            "--network",
            "regtest",
            "--password",
            PASSWORD,
            "--json",
        ])
        .output()
        .unwrap();
    // `create --json` prints the one-time mnemonic: never echo stdout.
    assert!(
        out.status.success(),
        "create failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Create a regtest wallet and turn two-step unlock on through the Core
/// API in-process. Returns the authenticator secret.
fn wallet_with_2fa(dir: &Path) -> TotpSecret {
    create_wallet(dir.to_str().unwrap());
    let _slot = CORE_SLOT.lock().unwrap_or_else(|e| e.into_inner());
    let core = Core::start(CoreConfig {
        data_dir: dir.to_path_buf(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
        paranoid: false,
    })
    .expect("core starts on the test wallet");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let pw = || SecretString::new(PASSWORD.to_string());
    rt.block_on(core.unlock(pw())).expect("unlock");
    let setup = rt
        .block_on(core.begin_second_factor_setup())
        .expect("setup begins");
    let key: String = setup
        .setup_key
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let secret = TotpSecret::from_base32(&key).expect("setup key is base32");
    let code = SecretString::new(code_for(&secret, step_at(now_secs())));
    let status = rt
        .block_on(core.confirm_second_factor_setup(pw(), code))
        .expect("2FA turns on");
    assert!(status.second_factor, "two-step unlock is on");
    rt.block_on(core.lock());
    rt.block_on(core.shutdown());
    secret
}

fn receive_unlocked(dir: &str, extra: &[&str], env_code: Option<&str>) -> Output {
    let mut c = bin();
    c.args([
        "receive",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--password",
        PASSWORD,
        "--json",
    ]);
    c.args(extra);
    if let Some(code) = env_code {
        c.env("RL_2FA_CODE", code);
    }
    c.output().unwrap()
}

fn send(dir: &str, to: &str, extra: &[&str]) -> Output {
    bin()
        .args([
            "send",
            to,
            "100000",
            "--yes",
            "--data-dir",
            dir,
            "--network",
            "regtest",
            "--password",
            PASSWORD,
        ])
        .args(extra)
        .output()
        .unwrap()
}

fn text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn json_stdout(out: &Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(s.trim()).unwrap_or_else(|e| panic!("bad JSON {s:?}: {e}"))
}

/// The code never shows in stdout or stderr (finding 066: codes are
/// secrets for as long as they are valid).
fn assert_code_hidden(out: &Output, code: &str) {
    let (o, e) = text(out);
    assert!(!o.contains(code), "the code leaked into stdout");
    assert!(!e.contains(code), "the code leaked into stderr");
}

/// A plain wallet's own address, for the send refusals' destination.
fn own_address(dir: &str) -> String {
    let out = bin()
        .args([
            "receive",
            "--data-dir",
            dir,
            "--network",
            "regtest",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out).1);
    json_stdout(&out)["address"].as_str().unwrap().to_string()
}

// ---------------------------------------------------------------------------

#[test]
fn right_code_by_flag_unlocks_and_never_shows() {
    let dir = TmpDir::new("flag");
    let secret = wallet_with_2fa(dir.path());
    let code = next_code(&secret);
    let out = receive_unlocked(dir.s(), &["--code", &code], None);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", text(&out).1);
    assert!(json_stdout(&out)["address"].is_string());
    assert_code_hidden(&out, &code);
    // Unlocked: the locked-receive note does not apply.
    assert!(!text(&out).1.contains(NOTE));
}

#[test]
fn right_code_by_env_unlocks_and_never_shows() {
    let dir = TmpDir::new("env");
    let secret = wallet_with_2fa(dir.path());
    let code = next_code(&secret);
    let out = receive_unlocked(dir.s(), &[], Some(&code));
    assert_eq!(out.status.code(), Some(0), "stderr: {}", text(&out).1);
    assert!(json_stdout(&out)["address"].is_string());
    assert_code_hidden(&out, &code);
}

#[test]
fn wrong_code_refuses_send_in_plain_words() {
    let dir = TmpDir::new("wrong");
    let secret = wallet_with_2fa(dir.path());
    let to = own_address(dir.s());
    let code = wrong_code(&secret);
    let out = send(dir.s(), &to, &["--code", &code]);
    let (o, e) = text(&out);
    assert_eq!(out.status.code(), Some(2), "stdout: {o}\nstderr: {e}");
    assert!(e.contains("That code is not right"), "stderr: {e}");
    // Refused at the unlock: no draft was shown, nothing was broadcast.
    assert!(!o.contains("broadcast"), "stdout: {o}");
    assert!(!o.contains("fee"), "no draft is built: {o}");
    assert_code_hidden(&out, &code);

    // The same refusal in --json: one strict object on stdout.
    let code = wrong_code(&secret);
    let out = send(dir.s(), &to, &["--code", &code, "--json"]);
    assert_eq!(out.status.code(), Some(2));
    let v = json_stdout(&out);
    assert_eq!(v["ok"], Value::Bool(false));
    assert!(v.get("txid").is_none(), "{v}");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("That code is not right"),
        "{v}"
    );
    assert_code_hidden(&out, &code);
}

#[test]
fn no_code_and_no_terminal_errors_without_hanging() {
    let dir = TmpDir::new("nocode");
    let _secret = wallet_with_2fa(dir.path());
    let to = own_address(dir.s());
    // stdin is not a terminal (assert_cmd gives the child a closed stdin)
    // and the 120 s timeout in `bin()` fails the test on a hang.
    let out = send(dir.s(), &to, &[]);
    let (o, e) = text(&out);
    assert_eq!(out.status.code(), Some(2), "stdout: {o}\nstderr: {e}");
    assert!(e.contains("--code"), "names the flag: {e}");
    assert!(e.contains("RL_2FA_CODE"), "names the variable: {e}");
    assert!(!o.contains("broadcast"), "stdout: {o}");

    // `receive --password` asks for the code the same way.
    let out = receive_unlocked(dir.s(), &[], None);
    assert_eq!(out.status.code(), Some(2));
    let v = json_stdout(&out);
    assert!(v["error"].as_str().unwrap().contains("RL_2FA_CODE"), "{v}");
}

/// P6-V25: `consolidate` signs every round at its confirm, so it follows
/// `send`'s rule: with two-step unlock on, no code (and no terminal) and a
/// wrong code are refused at the unlock (exit 2), before any plan.
#[test]
fn consolidate_follows_the_two_step_unlock_rule() {
    let dir = TmpDir::new("consolidate");
    let secret = wallet_with_2fa(dir.path());
    let consolidate = |extra: &[&str]| {
        bin()
            .args([
                "consolidate",
                "--below",
                "20000000000",
                "--data-dir",
                dir.s(),
                "--network",
                "regtest",
                "--password",
                PASSWORD,
            ])
            .args(extra)
            .output()
            .unwrap()
    };

    let out = consolidate(&[]);
    let (o, e) = text(&out);
    assert_eq!(out.status.code(), Some(2), "stdout: {o}\nstderr: {e}");
    assert!(e.contains("--code"), "names the flag: {e}");
    assert!(e.contains("RL_2FA_CODE"), "names the variable: {e}");
    assert!(!o.contains("plan"), "no plan without the code: {o}");

    let code = wrong_code(&secret);
    let out = consolidate(&["--code", &code, "--json"]);
    assert_eq!(out.status.code(), Some(2));
    let v = json_stdout(&out);
    assert_eq!(v["ok"], Value::Bool(false));
    assert!(v.get("plan").is_none(), "{v}");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("That code is not right"),
        "{v}"
    );
    assert_code_hidden(&out, &code);
}

#[test]
fn a_used_code_says_how_long_to_wait() {
    let dir = TmpDir::new("used");
    let secret = wallet_with_2fa(dir.path());
    let code = next_code(&secret);
    let out = receive_unlocked(dir.s(), &["--code", &code], None);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", text(&out).1);
    // The same code again: single-use, so Core answers with a wait.
    let out = receive_unlocked(dir.s(), &["--code", &code], None);
    assert_eq!(out.status.code(), Some(2));
    let v = json_stdout(&out);
    let msg = v["error"].as_str().unwrap();
    assert!(
        msg.starts_with("Wait ") && msg.contains("second"),
        "the wait names its length: {msg}"
    );
    assert_code_hidden(&out, &code);
}

#[test]
fn locked_receive_prints_the_unchecked_note_on_stderr() {
    let dir = TmpDir::new("note");
    create_wallet(dir.s());
    // --json: stdout stays one strict object, the note goes to stderr.
    let out = bin()
        .args([
            "receive",
            "--data-dir",
            dir.s(),
            "--network",
            "regtest",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(json_stdout(&out)["address"].is_string());
    assert!(text(&out).1.contains(NOTE), "stderr: {}", text(&out).1);
    // Human mode: stdout is the address alone (scripts capture it).
    let out = bin()
        .args(["receive", "--data-dir", dir.s(), "--network", "regtest"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let (o, e) = text(&out);
    assert_eq!(o.trim().lines().count(), 1, "stdout: {o}");
    assert!(e.contains(NOTE), "stderr: {e}");
    // With the password the keys check the address: no note.
    let out = bin()
        .args([
            "receive",
            "--data-dir",
            dir.s(),
            "--network",
            "regtest",
            "--password",
            PASSWORD,
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(!text(&out).1.contains(NOTE));
}

#[test]
fn wallet_without_2fa_ignores_a_code() {
    // No two-step unlock: the password alone unlocks, nothing asks for a
    // code (stdin is closed), and a stray --code changes nothing.
    let dir = TmpDir::new("plain");
    create_wallet(dir.s());
    let out = receive_unlocked(dir.s(), &[], None);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", text(&out).1);
    let out = receive_unlocked(dir.s(), &["--code", "123456"], None);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", text(&out).1);
    assert_code_hidden(&out, "123456");
}

/// P6-X09 (finding 209): `backup` asks the code when two-step unlock is
/// on. No code and no terminal is refused (exit 2) before any file is
/// written; a right code writes the backup; a wrong code is refused and
/// writes nothing. The code never shows in the output.
#[test]
fn backup_asks_the_code_with_two_step_unlock_on() {
    let dir = TmpDir::new("backup");
    let secret = wallet_with_2fa(dir.path());
    let files = TmpDir::new("backup-files");
    let backup = |file: &Path, extra: &[&str]| {
        bin()
            .args([
                "backup",
                "--data-dir",
                dir.s(),
                "--network",
                "regtest",
                "--out",
                file.to_str().unwrap(),
                "--password",
                PASSWORD,
                "--json",
            ])
            .args(extra)
            .output()
            .unwrap()
    };

    let file = files.path().join("wallet.rlbackup");
    let out = backup(&file, &[]);
    assert_eq!(out.status.code(), Some(2), "stderr: {}", text(&out).1);
    let v = json_stdout(&out);
    let err = v["error"].as_str().unwrap();
    assert!(err.contains("--code"), "names the flag: {err}");
    assert!(err.contains("RL_2FA_CODE"), "names the variable: {err}");
    assert!(!file.exists(), "nothing is written without the code");

    let code = next_code(&secret);
    let out = backup(&file, &["--code", &code]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", text(&out).1);
    assert_eq!(json_stdout(&out)["ok"], Value::Bool(true));
    assert!(file.is_file(), "the backup is written");
    assert_code_hidden(&out, &code);

    let file2 = files.path().join("wallet2.rlbackup");
    let wrong = wrong_code(&secret);
    let out = backup(&file2, &["--code", &wrong]);
    assert_eq!(out.status.code(), Some(2), "stderr: {}", text(&out).1);
    assert!(
        json_stdout(&out)["error"]
            .as_str()
            .unwrap()
            .contains("That code is not right"),
        "plain words"
    );
    assert!(!file2.exists(), "a wrong code writes nothing");
    assert_code_hidden(&out, &wrong);
}
