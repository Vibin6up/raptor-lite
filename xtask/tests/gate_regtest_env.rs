//! P2-GATE-F: owned-check exempts EXACTLY `tools/regtest/regtest-env.json`
//! from the ignored-untracked listing of `changed_files()` — nothing more.
//!
//! The P0-05 regtest harness writes its env file at that one fixed path
//! (`tools/regtest/rl_env.py:58`) whenever a cluster is up, so a card that
//! runs a cluster must not fail G0 on a file it never wrote. The exemption
//! must NOT swallow:
//!  - the same file name at any other path (crates/…, tools/regtest/sub/…);
//!  - any other ignored file;
//!  - the same path once tracked (a force-add shows up in the `git diff`
//!    listing, which the exemption does not touch);
//!  - the same path when it is NOT gitignored (the exemption applies to the
//!    `--ignored` untracked listing only).
//!
//! Fixture pattern copied from `f5_owned_check_flags_gitignored_files` in
//! gate_enforcement.rs (temp repo + baseline commit + `owned-check`): a
//! `.gitignore` carrying `regtest-env.json`, then the probes below.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Fixture setup panics loudly on failure (workspace lints deny
/// unwrap/expect even in test files, so these match instead).
fn ok<T>(r: std::result::Result<T, impl std::fmt::Debug + std::fmt::Display>) -> T {
    match r {
        Ok(v) => v,
        Err(e) => panic!("test fixture setup failed: {e}"),
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "p2gatef-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    ok(std::fs::create_dir_all(&d));
    d
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        ok(std::fs::create_dir_all(parent));
    }
    ok(std::fs::write(path, contents));
}

fn xtask(args: &[&str], cwd: &Path) -> std::process::ExitStatus {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(args)
        .current_dir(cwd)
        .status()
        .unwrap_or_else(|e| panic!("failed to run xtask {args:?}: {e}"))
}

fn git(cwd: &Path, args: &[&str]) {
    let st = ok(Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "p2gatef-test")
        .env("GIT_AUTHOR_EMAIL", "p2gatef@test")
        .env("GIT_COMMITTER_NAME", "p2gatef-test")
        .env("GIT_COMMITTER_EMAIL", "p2gatef@test")
        .status());
    assert!(st.success(), "git {args:?} failed in {}", cwd.display());
}

/// Temp repo shaped like the real one for this probe: a workspace root with
/// one probe crate, a `.gitignore` (as given — the real repo's is the
/// bare name `regtest-env.json`), and a card whose owns globs cover the
/// fixture files but NOT any `regtest-env.json` path. Baseline committed.
fn fixture(tag: &str, gitignore: &str) -> PathBuf {
    let dir = temp_dir(tag);
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/probe\"]\n",
    );
    write(&dir.join(".gitignore"), gitignore);
    write(
        &dir.join("crates/probe/Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(&dir.join("crates/probe/src/lib.rs"), "//! probe\n");
    write(
        &dir.join(".cards/GATEF.owns"),
        "Cargo.toml\ncrates/*/Cargo.toml\ncrates/*/src/lib.rs\n",
    );
    git(&dir, &["init", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "baseline"]);
    dir
}

// ---------------------------------------------------------------------------
// 1. The harness's own env file, untracked and gitignored, is exempt:
//    owned-check passes while a cluster's env file sits in the tree.
// ---------------------------------------------------------------------------
#[test]
fn exempted_path_untracked_ignored_passes() {
    let dir = fixture("exempt", "regtest-env.json\n");
    write(&dir.join("tools/regtest/regtest-env.json"), "{}\n");

    let st = xtask(&["owned-check", "--card", "GATEF"], &dir);
    assert!(
        st.success(),
        "P2-GATE-F: owned-check failed while only the harness's own env file \
         (tools/regtest/regtest-env.json, written by tools/regtest/rl_env.py:58) \
         was untracked and gitignored — that one path must be exempt"
    );
}

// ---------------------------------------------------------------------------
// 2. Same file name, different directory: NOT exempt.
// ---------------------------------------------------------------------------
#[test]
fn same_name_other_path_still_fails() {
    let dir = fixture("other-path", "regtest-env.json\n");
    write(&dir.join("crates/probe/regtest-env.json"), "{}\n");

    let st = xtask(&["owned-check", "--card", "GATEF"], &dir);
    assert!(
        !st.success(),
        "P2-GATE-F: owned-check passed while crates/probe/regtest-env.json was \
         created outside the card's globs — the exemption must be an exact \
         path match on tools/regtest/regtest-env.json, not a file-name match"
    );
}

// ---------------------------------------------------------------------------
// 3. Same file name one directory deeper under tools/regtest/: NOT exempt
//    (guards against a prefix match on the exempted path).
// ---------------------------------------------------------------------------
#[test]
fn nested_path_under_tools_regtest_still_fails() {
    let dir = fixture("nested", "regtest-env.json\n");
    write(&dir.join("tools/regtest/sub/regtest-env.json"), "{}\n");

    let st = xtask(&["owned-check", "--card", "GATEF"], &dir);
    assert!(
        !st.success(),
        "P2-GATE-F: owned-check passed while tools/regtest/sub/regtest-env.json \
         was created outside the card's globs — the exemption must be an exact \
         match, not a prefix match on the exempted path"
    );
}

// ---------------------------------------------------------------------------
// 4. The same path once TRACKED (force-added): the exemption does not touch
//    the `git diff` listing, so it still fails.
// ---------------------------------------------------------------------------
#[test]
fn exempted_path_force_added_still_fails() {
    let dir = fixture("force-add", "regtest-env.json\n");
    write(&dir.join("tools/regtest/regtest-env.json"), "{}\n");
    git(&dir, &["add", "-f", "tools/regtest/regtest-env.json"]);

    let st = xtask(&["owned-check", "--card", "GATEF"], &dir);
    assert!(
        !st.success(),
        "P2-GATE-F: owned-check passed while a force-added (tracked) \
         tools/regtest/regtest-env.json sat outside the card's globs — the \
         exemption applies to the ignored-untracked listing only, not the \
         git diff listing"
    );
}

// ---------------------------------------------------------------------------
// 5. The same path when NOT gitignored: it lands in the non-ignored
//    untracked listing, which the exemption does not touch — still fails.
// ---------------------------------------------------------------------------
#[test]
fn exempted_path_not_ignored_still_fails() {
    let dir = fixture("not-ignored", "\n");
    write(&dir.join("tools/regtest/regtest-env.json"), "{}\n");

    let st = xtask(&["owned-check", "--card", "GATEF"], &dir);
    assert!(
        !st.success(),
        "P2-GATE-F: owned-check passed while an unignored (non-gitignored) \
         tools/regtest/regtest-env.json was created outside the card's globs — \
         the exemption must apply to the --ignored untracked listing only"
    );
}
