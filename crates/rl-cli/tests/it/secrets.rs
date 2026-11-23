//! P6-W2 (P3 Fable F4): secrets from a file or stdin, not the command line.
//!
//! Every secret-taking flag (`--password`, `--passphrase`, `--words`,
//! `--wif`) gained a `--<name>-file <PATH|->` sibling: a path (or `-` for
//! stdin) read into a Zeroizing buffer with one trailing newline trimmed.
//! The inline forms keep working but are hidden from `--help` and print
//! one stderr warning; `$RL_VAULT_PASSWORD` stays the last fallback
//! (file > inline > env).
//!
//! Coverage (the card's Check list): each secret by file, by stdin and
//! inline (with the warning); precedence file > inline > env; missing /
//! empty secret files are usage errors; and (Unix) a ps-style check that
//! a spawned CLI's command line holds no secret in the file/stdin forms.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use assert_cmd::Command;
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child as StdChild, Command as StdCommand, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// public fixed vectors (duplicated from `it::cli` — module-private there;
// every value is a published BIP39/BIP32 vector, no secrets)

/// BIP39 published vector "abandon … about" (12 words = 11×abandon + about).
const M12_WORDS: &str = "abandon abandon abandon abandon abandon \
 abandon abandon abandon abandon abandon \
 abandon about";
/// M12 account-level xpub `m/44'/200'/0'` (published M12 vector, public).
const M12_ACCOUNT_XPUB: &str = "xpub6ByAYSDxTGNYMr6J7JPE3WUhRMRBLJoYXfdMPi\
qqve61qCfJQT6bTC57Luq82ZEnicWD5dDc7Fjm1ynhTYeJMv3WDXxDMK8886T64wWPf9N";
/// A mainnet WIF line from the node-generated vector (public value).
const VECTOR_WIF: &str = "KxkugHKyK15j8TbbhYnpresmFocUvrZ2gzyHXnqbdLeZtEYLrEn9";

/// Any syntactically shaped mainnet address (only parsed, never contacted).
const ADDR: &str = "TSomeMainnetAddress00000000000000000000000";

fn bin() -> Command {
    let mut c = Command::cargo_bin("rl-cli").expect("rl-cli binary is built by cargo test");
    // Hermetic: data-dir and password resolution must not leak from the
    // ambient environment.
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c
}

struct TmpDir(PathBuf);

impl TmpDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("rl-cli-p6w2-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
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

/// Write `content` (conventionally one trailing newline) into `dir`;
/// returns the path.
fn secret_file(dir: &Path, tag: &str, content: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let p = dir.join(format!("secret-{tag}-{n}.txt"));
    std::fs::write(&p, content).unwrap();
    p
}

fn run(args: &[&str]) -> Output {
    bin().args(args).output().unwrap()
}

/// `run` with `stdin` piped in (the `-` forms read it to EOF).
fn run_with_stdin(args: &[&str], stdin: &str) -> Output {
    bin().args(args).write_stdin(stdin).output().unwrap()
}

fn json_stdout(out: &Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(s.trim()).unwrap_or_else(|e| panic!("bad JSON {s:?}: {e}"))
}

/// How many stderr lines contain `needle` (the warning fires exactly once
/// per inline flag — counted here).
fn stderr_lines_with(stderr: &str, needle: &str) -> usize {
    stderr.lines().filter(|l| l.contains(needle)).count()
}

fn warn_count(stderr: &str) -> usize {
    stderr_lines_with(stderr, "visible to other users in the process list")
}

// ---------------------------------------------------------------------------
// `--help`: the file forms are shown, the inline forms are hidden

#[test]
fn help_hides_inline_secrets_shows_file_forms() {
    fn tokens(args: &[&str]) -> Vec<String> {
        let out = run(args);
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .map(String::from)
            .collect()
    }

    let t = tokens(&["create", "--help"]);
    assert!(t.contains(&"--password-file".into()), "{t:?}");
    assert!(t.contains(&"--passphrase-file".into()), "{t:?}");
    assert!(
        !t.contains(&"--password".into()),
        "hidden flag leaked: {t:?}"
    );
    assert!(
        !t.contains(&"--passphrase".into()),
        "hidden flag leaked: {t:?}"
    );

    let t = tokens(&["restore", "--help"]);
    for shown in [
        "--password-file",
        "--passphrase-file",
        "--words-file",
        "--wif-file",
    ] {
        assert!(t.contains(&shown.into()), "{t:?}");
    }
    for hidden in ["--password", "--passphrase", "--words", "--wif"] {
        assert!(!t.contains(&hidden.into()), "hidden flag leaked: {t:?}");
    }

    for args in [
        vec!["address", "--help"],
        vec!["receive", "--help"],
        vec!["send", "--help"],
        vec!["sweep", "--help"],
        vec!["asset", "send", "--help"],
        vec!["future", "send", "--help"],
    ] {
        let t = tokens(&args);
        assert!(
            t.contains(&"--password-file".into()),
            "{args:?}: file form missing: {t:?}"
        );
        assert!(
            !t.contains(&"--password".into()),
            "hidden flag leaked: {t:?}"
        );
    }

    // `import` takes only a password + its file form (the WIF is
    // positional, and `-` reads it from stdin).
    let t = tokens(&["import", "--help"]);
    assert!(t.contains(&"--password-file".into()), "{t:?}");
    assert!(
        !t.contains(&"--password".into()),
        "hidden flag leaked: {t:?}"
    );
}

// ---------------------------------------------------------------------------
// the password: file, stdin, inline (with warning), env

#[test]
fn password_by_file_stdin_and_inline_all_unlock() {
    let dir = TmpDir::new("pw-forms");
    let ds = dir.path().to_str().unwrap();
    let pw = secret_file(dir.path(), "Rv8#nTq3!wLs", "Rv8#nTq3!wLs\n"); // one trailing newline trimmed
    let pws = pw.to_str().unwrap();

    // file form: success, clean stderr (no warning for the file form).
    let out = run(&[
        "create",
        "--data-dir",
        ds,
        "--network",
        "regtest",
        "--password-file",
        pws,
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).is_empty(),
        "file form must not warn: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // inline form: still works, one stderr warning.
    let out = run(&[
        "receive",
        "--data-dir",
        ds,
        "--network",
        "regtest",
        "--password",
        "Rv8#nTq3!wLs",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(warn_count(&String::from_utf8_lossy(&out.stderr)), 1);

    // stdin form: `-` reads the words to EOF (trailing newline trimmed).
    let out = run_with_stdin(
        &[
            "receive",
            "--data-dir",
            ds,
            "--network",
            "regtest",
            "--password-file",
            "-",
        ],
        "Rv8#nTq3!wLs\n",
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).is_empty(),
        "stdin form must not warn: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn password_env_stays_the_last_fallback() {
    // env alone still supplies the password (unchanged behaviour).
    let dir = TmpDir::new("pw-env-only");
    let ds = dir.path().to_str().unwrap();
    let out = bin()
        .args(["create", "--data-dir", ds, "--network", "regtest"])
        .env("RL_VAULT_PASSWORD", "Env!Pw-9xQzT")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // file beats env (the file content is the stored password).
    let dir2 = TmpDir::new("pw-file-wins-env");
    let ds2 = dir2.path().to_str().unwrap();
    let pf = secret_file(dir2.path(), "file", "File!Pw-9xQz\n");
    let out = bin()
        .args([
            "create",
            "--data-dir",
            ds2,
            "--network",
            "regtest",
            "--password-file",
            pf.to_str().unwrap(),
        ])
        .env("RL_VAULT_PASSWORD", "Env!Pw-9xQzT")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // the stored password is the FILE's (the env value no longer unlocks).
    let out = bin()
        .args([
            "receive",
            "--data-dir",
            ds2,
            "--network",
            "regtest",
            "--password",
            "File!Pw-9xQz",
        ])
        .env("RL_VAULT_PASSWORD", "Env!Pw-9xQzT")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = bin()
        .args([
            "receive",
            "--data-dir",
            ds2,
            "--network",
            "regtest",
            "--password",
            "Env!Pw-9xQzT",
        ])
        .env("RL_VAULT_PASSWORD", "Env!Pw-9xQzT")
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "env must not override the file; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn inline_password_and_passphrase_warn_once_each() {
    let dir = TmpDir::new("warn-each");
    let ds = dir.path().to_str().unwrap();
    let out = run(&[
        "create",
        "--data-dir",
        ds,
        "--network",
        "regtest",
        "--password",
        "Wn3!aQ7#rTz5",
        "--passphrase",
        "b",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr_lines_with(&s, "--password is visible"), 1, "{s:?}");
    assert_eq!(stderr_lines_with(&s, "--passphrase is visible"), 1, "{s:?}");
    assert_eq!(warn_count(&s), 2, "{s:?}");
}

// ---------------------------------------------------------------------------
// the passphrase: file and inline derive the same keys

#[test]
fn passphrase_file_and_inline_derive_same_xpub() {
    let dir = TmpDir::new("pp-file");
    let ds = dir.path().to_str().unwrap();
    let pw = secret_file(dir.path(), "Rv8#nTq3!wLs", "Rv8#nTq3!wLs\n");
    let pp = secret_file(dir.path(), "pp", "pp\n");

    // create with both secrets from files.
    let out = run(&[
        "create",
        "--data-dir",
        ds,
        "--network",
        "regtest",
        "--json",
        "--password-file",
        pw.to_str().unwrap(),
        "--passphrase-file",
        pp.to_str().unwrap(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    let mnemonic = v.get("mnemonic").and_then(Value::as_str).unwrap();
    let xpub = v.get("xpub").and_then(Value::as_str).unwrap();
    assert_eq!(mnemonic.split_whitespace().count(), 24);

    let words = secret_file(dir.path(), "words", &format!("{mnemonic}\n"));

    // restore into a fresh dir: passphrase from a file.
    let dir2 = TmpDir::new("pp-file-restore");
    let out = run(&[
        "restore",
        "--data-dir",
        dir2.path().to_str().unwrap(),
        "--network",
        "regtest",
        "--json",
        "--password-file",
        pw.to_str().unwrap(),
        "--words-file",
        words.to_str().unwrap(),
        "--passphrase-file",
        pp.to_str().unwrap(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(
        v.get("xpub").and_then(Value::as_str),
        Some(xpub),
        "passphrase-file must change the seed: {v:?}"
    );

    // same restore with the passphrase INLINE (the warning must fire once).
    let dir3 = TmpDir::new("pp-inline-restore");
    let out = run(&[
        "restore",
        "--data-dir",
        dir3.path().to_str().unwrap(),
        "--network",
        "regtest",
        "--json",
        "--password-file",
        pw.to_str().unwrap(),
        "--words-file",
        words.to_str().unwrap(),
        "--passphrase",
        "pp",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stderr_lines_with(
            &String::from_utf8_lossy(&out.stderr),
            "--passphrase is visible"
        ),
        1
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("xpub").and_then(Value::as_str), Some(xpub));
}

// ---------------------------------------------------------------------------
// Windows file endings (Fable 003, P6-FIN): a leading UTF-8 BOM and one
// trailing line ending (LF or CR LF) are removed — nothing else (inner and
// leading spaces stay). Each case stores the secret from one form and must
// unlock it with another that resolves to the same secret; on main the CRLF
// and BOM variants red (the CR / BOM bytes become part of the stored value).

#[test]
fn password_file_bom_crlf_and_crcrlf_unlock_the_same_vault() {
    // (tag, create-file content, unlock-file content) pairs: `x\n`, `x\r\n`
    // and BOM+`x\r\n` all give `x`; `x\r\r\n` keeps one CR (exactly one line
    // ending is removed).
    let cases: [(&str, &str, &str); 4] = [
        ("pw-lf", "Rv8#nTq3!wLs\n", "Rv8#nTq3!wLs"),
        ("pw-crlf", "Rv8#nTq3!wLs\r\n", "Rv8#nTq3!wLs"),
        ("pw-bom", "\u{feff}Rv8#nTq3!wLs\r\n", "Rv8#nTq3!wLs"),
        ("pw-crcrlf", "Rv8#nTq3!wLs\r\r\n", "Rv8#nTq3!wLs\r"),
    ];
    for (tag, create_content, unlock_content) in cases {
        let dir = TmpDir::new(tag);
        let ds = dir.path().to_str().unwrap();
        let cf = secret_file(dir.path(), "create", create_content);
        let out = run(&[
            "create",
            "--data-dir",
            ds,
            "--network",
            "regtest",
            "--password-file",
            cf.to_str().unwrap(),
        ]);
        assert!(
            out.status.success(),
            "{tag}: create stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let uf = secret_file(dir.path(), "unlock", unlock_content);
        let out = run(&[
            "receive",
            "--data-dir",
            ds,
            "--network",
            "regtest",
            "--password-file",
            uf.to_str().unwrap(),
        ]);
        assert!(
            out.status.success(),
            "{tag}: unlock failed (the stored secret differs): stderr: {} stdout: {}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

#[test]
fn password_stdin_bom_and_crlf_unlock_the_same_vault() {
    for (tag, stdin, unlock_content) in [
        ("stdin-lf", "Rv8#nTq3!wLs\n", "Rv8#nTq3!wLs"),
        ("stdin-crlf", "Rv8#nTq3!wLs\r\n", "Rv8#nTq3!wLs"),
        ("stdin-bom", "\u{feff}Rv8#nTq3!wLs\r\n", "Rv8#nTq3!wLs"),
    ] {
        let dir = TmpDir::new(tag);
        let ds = dir.path().to_str().unwrap();
        let out = run_with_stdin(
            &[
                "create",
                "--data-dir",
                ds,
                "--network",
                "regtest",
                "--password-file",
                "-",
            ],
            stdin,
        );
        assert!(
            out.status.success(),
            "{tag}: create stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let uf = secret_file(dir.path(), "unlock", unlock_content);
        let out = run(&[
            "receive",
            "--data-dir",
            ds,
            "--network",
            "regtest",
            "--password-file",
            uf.to_str().unwrap(),
        ]);
        assert!(
            out.status.success(),
            "{tag}: unlock failed (the stored secret differs): stderr: {} stdout: {}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

#[test]
fn passphrase_file_bom_crlf_derive_the_same_xpub() {
    let words = format!("{M12_WORDS}\n");

    // (tag, passphrase-file content, comparison: inline passphrase or a
    // file resolving to the same value). CRLF / BOM files must derive the
    // same seed (xpub) as the plain form; `pp\r\r\n` keeps one CR, so it is
    // compared against a `pp\r` file (the inline form would be trimmed by
    // str::trim).
    for (tag, content, inline) in [
        ("pp-lf", "pp\n", Some("pp")),
        ("pp-crlf", "pp\r\n", Some("pp")),
        ("pp-bom", "\u{feff}pp\r\n", Some("pp")),
        ("pp-crcrlf", "pp\r\r\n", None),
    ] {
        let dir = TmpDir::new(tag);
        let pf = secret_file(dir.path(), "Rv8#nTq3!wLs", "Rv8#nTq3!wLs\n");
        let wf = secret_file(dir.path(), "words", &words);
        let ppf = secret_file(dir.path(), "pp", content);
        let out = run(&[
            "restore",
            "--data-dir",
            dir.path().to_str().unwrap(),
            "--network",
            "regtest",
            "--json",
            "--password-file",
            pf.to_str().unwrap(),
            "--words-file",
            wf.to_str().unwrap(),
            "--passphrase-file",
            ppf.to_str().unwrap(),
        ]);
        assert!(
            out.status.success(),
            "{tag}: stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let xpub = json_stdout(&out)
            .get("xpub")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();

        // Same words into a fresh dir; the seed (so the xpub) must be
        // identical.
        let dir2 = TmpDir::new(&format!("{tag}-compare"));
        let mut args = vec![
            "restore",
            "--data-dir",
            dir2.path().to_str().unwrap(),
            "--network",
            "regtest",
            "--json",
            "--password-file",
            pf.to_str().unwrap(),
            "--words-file",
            wf.to_str().unwrap(),
        ];
        let pp2 = secret_file(dir2.path(), "pp", "pp\r"); // only read when `inline` is None
        match inline {
            Some(p) => args.extend(["--passphrase", p]),
            None => args.extend(["--passphrase-file", pp2.to_str().unwrap()]),
        }
        let out = run(&args);
        assert!(
            out.status.success(),
            "{tag}: stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            json_stdout(&out).get("xpub").and_then(Value::as_str),
            Some(xpub.as_str()),
            "{tag}: the line ending leaked into the seed"
        );
    }
}

// ---------------------------------------------------------------------------
// the words: file, stdin and inline reproduce the published vector

#[test]
fn words_file_and_stdin_match_vector_xpub() {
    let words = format!("{M12_WORDS}\n");

    let dir = TmpDir::new("words-file");
    let pf = secret_file(dir.path(), "Rv8#nTq3!wLs", "Rv8#nTq3!wLs\n");
    let wf = secret_file(dir.path(), "words", &words);
    let out = run(&[
        "restore",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--json",
        "--password-file",
        pf.to_str().unwrap(),
        "--words-file",
        wf.to_str().unwrap(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(
        v.get("xpub").and_then(Value::as_str),
        Some(M12_ACCOUNT_XPUB)
    );

    // stdin form: the same vector through `-`.
    let dir2 = TmpDir::new("words-stdin");
    let out = run_with_stdin(
        &[
            "restore",
            "--data-dir",
            dir2.path().to_str().unwrap(),
            "--network",
            "mainnet",
            "--json",
            "--password-file",
            pf.to_str().unwrap(),
            "--words-file",
            "-",
        ],
        &words,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(
        v.get("xpub").and_then(Value::as_str),
        Some(M12_ACCOUNT_XPUB)
    );
}

#[test]
fn words_inline_still_works_and_warns() {
    let dir = TmpDir::new("words-inline");
    let out = run(&[
        "restore",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--json",
        "--words",
        M12_WORDS,
        "--password",
        "Rv8#nTq3!wLs",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr_lines_with(&s, "--words is visible"), 1, "{s:?}");
    assert_eq!(stderr_lines_with(&s, "--password is visible"), 1, "{s:?}");
    assert_eq!(warn_count(&s), 2, "{s:?}");
    let v = json_stdout(&out);
    assert_eq!(
        v.get("xpub").and_then(Value::as_str),
        Some(M12_ACCOUNT_XPUB)
    );
}

// ---------------------------------------------------------------------------
// the WIF: file, stdin and inline all restore the imported key

#[test]
fn wif_by_file_stdin_and_inline() {
    let wif = format!("{VECTOR_WIF}\n");

    let dir = TmpDir::new("wif-file");
    let pf = secret_file(dir.path(), "Rv8#nTq3!wLs", "Rv8#nTq3!wLs\n");
    let wf = secret_file(dir.path(), "wif", &wif);
    let out = run(&[
        "restore",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--json",
        "--password-file",
        pf.to_str().unwrap(),
        "--wif-file",
        wf.to_str().unwrap(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));

    // stdin form.
    let dir2 = TmpDir::new("wif-stdin");
    let out = run_with_stdin(
        &[
            "restore",
            "--data-dir",
            dir2.path().to_str().unwrap(),
            "--network",
            "mainnet",
            "--json",
            "--password-file",
            pf.to_str().unwrap(),
            "--wif-file",
            "-",
        ],
        &wif,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));

    // inline form (the warning fires once).
    let dir3 = TmpDir::new("wif-inline");
    let out = run(&[
        "restore",
        "--data-dir",
        dir3.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--json",
        "--wif",
        VECTOR_WIF,
        "--password",
        "Rv8#nTq3!wLs",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr_lines_with(&s, "--wif is visible"), 1, "{s:?}");
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
}

#[test]
fn import_wif_file_and_stdin_dash() {
    let wif = format!("{VECTOR_WIF}\n");

    // file form (one trailing newline trimmed).
    let dir = TmpDir::new("import-file");
    let pf = secret_file(dir.path(), "Rv8#nTq3!wLs", "Rv8#nTq3!wLs\n");
    let wf = secret_file(dir.path(), "wif", &wif);
    let out = run(&[
        "import",
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--network",
        "mainnet",
        "--json",
        "--password-file",
        pf.to_str().unwrap(),
        wf.to_str().unwrap(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));

    // `-`: the positional WIF file reads stdin to EOF.
    let dir2 = TmpDir::new("import-stdin");
    let out = run_with_stdin(
        &[
            "import",
            "--data-dir",
            dir2.path().to_str().unwrap(),
            "--network",
            "mainnet",
            "--json",
            "--password-file",
            pf.to_str().unwrap(),
            "-",
        ],
        &wif,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
}

// ---------------------------------------------------------------------------
// bad secret files are usage errors, not silent "no secret"

#[test]
fn missing_empty_and_newline_only_secret_files_exit_1() {
    let dir = TmpDir::new("bad-files");
    let ds = dir.path().to_str().unwrap();
    let missing = "/nonexistent-P6-W2-secret";

    let out = run(&[
        "create",
        "--data-dir",
        ds,
        "--network",
        "regtest",
        "--password-file",
        missing,
    ]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("reading secret file"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let empty = secret_file(dir.path(), "empty", "");
    let out = run(&[
        "create",
        "--data-dir",
        ds,
        "--network",
        "regtest",
        "--password-file",
        empty.to_str().unwrap(),
    ]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no secret in"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let nl = secret_file(dir.path(), "nl", "\n");
    let out = run(&[
        "create",
        "--data-dir",
        ds,
        "--network",
        "regtest",
        "--password-file",
        nl.to_str().unwrap(),
    ]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no secret in"),
        "a lone newline trims to nothing: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // optional context (address/receive): a MISSING --password-file is a hard
    // error too — it is not read as "no password".
    let out = run(&[
        "receive",
        "--data-dir",
        ds,
        "--network",
        "regtest",
        "--password-file",
        missing,
    ]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("reading secret file"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // stdin with nothing on it: same rule for the `-` form.
    let out = run_with_stdin(
        &[
            "create",
            "--data-dir",
            ds,
            "--network",
            "regtest",
            "--password-file",
            "-",
        ],
        "",
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no secret in stdin"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// every spend command resolves its --password-file before any other work

#[test]
fn spend_commands_take_password_file() {
    let dir = TmpDir::new("spend-file");
    let ds = dir.path().to_str().unwrap();
    let missing = "/nonexistent-P6-W2-secret";

    let cases: &[&[&str]] = &[
        &[
            "send",
            ADDR,
            "100",
            "--data-dir",
            ds,
            "--network",
            "regtest",
            "--password-file",
            missing,
        ],
        &[
            "sweep",
            "--data-dir",
            ds,
            "--network",
            "regtest",
            "--password-file",
            missing,
        ],
        &[
            "asset",
            "send",
            "--asset",
            "0000000000000000000000000000000000000000",
            "--to",
            ADDR,
            "--amount",
            "1",
            "--data-dir",
            ds,
            "--network",
            "regtest",
            "--password-file",
            missing,
        ],
        &[
            "future",
            "send",
            "--to",
            ADDR,
            "--amount",
            "1",
            "--after-blocks",
            "10",
            "--data-dir",
            ds,
            "--network",
            "regtest",
            "--password-file",
            missing,
        ],
    ];
    for c in cases {
        let out = run(c);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{c:?}: stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("reading secret file"),
            "{c:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

// ---------------------------------------------------------------------------
// ps-style: the spawned command line holds no secret (Unix)

#[cfg(unix)]
fn read_cmdline(pid: u32) -> String {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    String::from_utf8_lossy(&raw).replace('\0', " ")
}

/// Wait until the child's cmdline is readable (argv is there from exec),
/// or the child died early.
#[cfg(unix)]
fn wait_for_cmdline(child: &mut StdChild) -> String {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            panic!("child exited early");
        }
        let cmdline = read_cmdline(child.id());
        if !cmdline.is_empty() {
            return cmdline;
        }
        assert!(Instant::now() < deadline, "child never started");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[cfg(unix)]
fn spawned_cmdline_holds_no_secret_stdin() {
    let dir = TmpDir::new("ps-stdin");
    let pw = secret_file(dir.path(), "Rv8#nTq3!wLs", "Rv8#nTq3!wLs\n");
    let bin_path = std::env::var("CARGO_BIN_EXE_rl-cli").unwrap();

    let mut child = StdCommand::new(&bin_path)
        .args([
            "restore",
            "--data-dir",
            dir.path().to_str().unwrap(),
            "--network",
            "mainnet",
            "--password-file",
            pw.to_str().unwrap(),
            "--words-file",
            "-",
            "--json",
        ])
        .env_remove("RL_VAULT_PASSWORD")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = match child.stdin.take() {
        Some(s) => s,
        None => {
            let out = child.wait_with_output().unwrap();
            panic!(
                "child exited early: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    };

    // The child sits in read-to-EOF on our pipe; inspect /proc/<pid>/cmdline.
    let cmdline = wait_for_cmdline(&mut child);
    assert!(
        !cmdline.contains(M12_WORDS),
        "the mnemonic rides the command line: {cmdline}"
    );
    assert!(cmdline.contains("--words-file"), "{cmdline}");
    assert!(
        cmdline.contains(pw.file_name().unwrap().to_str().unwrap()),
        "{cmdline}"
    );

    // Only now deliver the secret; the child proceeds on EOF.
    stdin.write_all(M12_WORDS.as_bytes()).unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        v.get("xpub").and_then(Value::as_str),
        Some(M12_ACCOUNT_XPUB)
    );
}

#[test]
#[cfg(unix)]
fn spawned_cmdline_holds_no_secret_fifo() {
    let dir = TmpDir::new("ps-fifo");
    let fifo = dir.path().join("words.fifo");
    let mk = StdCommand::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(mk.success(), "mkfifo failed");
    let pw = secret_file(dir.path(), "Rv8#nTq3!wLs", "Rv8#nTq3!wLs\n");
    let bin_path = std::env::var("CARGO_BIN_EXE_rl-cli").unwrap();

    let mut child = StdCommand::new(&bin_path)
        .args([
            "restore",
            "--data-dir",
            dir.path().to_str().unwrap(),
            "--network",
            "mainnet",
            "--password-file",
            pw.to_str().unwrap(),
            "--words-file",
            fifo.to_str().unwrap(),
            "--json",
        ])
        .env_remove("RL_VAULT_PASSWORD")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(15);
    let cmdline = loop {
        if let Ok(Some(_)) = child.try_wait() {
            panic!("child exited early");
        }
        let c = read_cmdline(child.id());
        if !c.is_empty() && c.contains("words.fifo") {
            break c;
        }
        assert!(Instant::now() < deadline, "child never reached the read");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        !cmdline.contains(M12_WORDS),
        "the mnemonic rides the command line: {cmdline}"
    );

    // Opening the fifo for writing blocks until the child opens it for
    // reading — i.e. the child is AT the secret read. (No sync: fsync is
    // EINVAL on a fifo; the bytes hand straight over to the reader.)
    let mut f = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
    f.write_all(M12_WORDS.as_bytes()).unwrap();
    drop(f); // close: EOF for the child
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        v.get("xpub").and_then(Value::as_str),
        Some(M12_ACCOUNT_XPUB)
    );
}
