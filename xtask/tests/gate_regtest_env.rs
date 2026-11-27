//! P2-GATE-F / P2-GATE-F2: `owned_check` exempts EXACTLY
//! `tools/regtest/regtest-env.json` — nothing more. (P2-GATE-F put the skip
//! inside `changed_files()`; P2-GATE-F2 moved it into `owned_check`'s
//! violation loop after GATE-F-R F1, so the file stays in `changed_files()`
//! and the ignore/todo drift scan still sees it — see test 6.)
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

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::fresh_dir;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Fixture setup panics loudly on failure (workspace lints deny
/// unwrap/expect even in test files, so these match instead).
fn ok<T>(r: std::result::Result<T, impl std::fmt::Debug + std::fmt::Display>) -> T {
    match r {
        Ok(v) => v,
        Err(e) => panic!("test fixture setup failed: {e}"),
    }
}

/// An empty scratch folder; one an old run left at the name (a reused
/// pid) is cleared first (P6-X51b, the `gate_harden` fix).
fn temp_dir(tag: &str) -> PathBuf {
    fresh_dir(std::env::temp_dir().join(format!(
        "p2gatef-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    )))
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        ok(std::fs::create_dir_all(parent));
    }
    ok(std::fs::write(path, contents));
}

fn xtask(args: &[&str], cwd: &Path) -> std::process::ExitStatus {
    // P6-SMALL2: per-fixture build dir — see gate_enforcement.rs's `xtask`
    // for why (same-named fixture crates in the shared CARGO_TARGET_DIR
    // collide on one artifact slot; last build wins, one fixture runs
    // another's binary). Fixtures have no dependencies, so the private dir
    // costs nothing.
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(args)
        .current_dir(cwd)
        .env("CARGO_TARGET_DIR", cwd.join("target"))
        .status()
        .unwrap_or_else(|e| panic!("failed to run xtask {args:?}: {e}"))
}

/// Like `xtask`, but captures combined stdout+stderr so a test can pin the
/// check that failed, not just the exit code.
fn xtask_out(args: &[&str], cwd: &Path) -> (std::process::ExitStatus, String) {
    let out = ok(Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(args)
        .current_dir(cwd)
        .env("CARGO_TARGET_DIR", cwd.join("target"))
        .output());
    let mut s = String::from_utf8_lossy(&out.stdout).to_string();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status, s)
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

// ---------------------------------------------------------------------------
// 6. P2-GATE-F2 (GATE-F-R F1): the exemption lives in owned_check only. With
//    the skip out of changed_files(), the env file is back in the set that
//    feeds the ignore/todo drift scan (P0-01-R F4): a todo macro hidden in
//    the env file and include!'d into the probe crate makes `gate card`
//    FAIL on the drift scan while `owned-check` still PASSES. Fixture shaped
//    like f4_gate_card_catches_include_marker_smuggling (gate_enforcement.rs)
//    so the full gate (build → tests → … → drift) runs against it.
// ---------------------------------------------------------------------------
#[test]
fn env_file_exempt_from_owned_check_but_not_from_drift() {
    let dir = temp_dir("drift-env");
    write(
        &dir.join(".gitignore"),
        "/target/\nCargo.lock\nregtest-env.json\n",
    );
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/probe\"]\n",
    );
    write(
        &dir.join("deps-allowlist.toml"),
        "[allow]\nthiserror = { version = \"2\" }\n",
    );
    write(
        &dir.join("crates/probe/Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(
        &dir.join("crates/probe/src/lib.rs"),
        "#![forbid(unsafe_code)]\n//! probe\n\ninclude!(\"../../../tools/regtest/regtest-env.json\");\n",
    );
    write(
        &dir.join(".cards/GATEF2.owns"),
        "Cargo.toml\ndeps-allowlist.toml\ncrates/*/Cargo.toml\ncrates/*/src/lib.rs\ntest-vectors/LOCK.sha256\n",
    );
    write(
        &dir.join("test-vectors/LOCK.sha256"),
        "sha256:0000000000000000000000000000000000000000000000000000000000000000\n",
    );
    git(&dir, &["init", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "baseline"]);

    // The env file arrives AFTER the baseline (untracked + gitignored),
    // holding a todo macro. The marker is assembled from split literals so
    // THIS file stays marker-free (same convention as f4). The contents are
    // valid Rust (cfg'd away) because `gate card` compiles the probe crate,
    // whose lib.rs include!'s the file.
    let todo_call = format!("{}{}", "todo", "!()");
    write(
        &dir.join("tools/regtest/regtest-env.json"),
        &format!(
            "// regtest cluster snapshot written by tools/regtest/rl_env.py\n\
             #[cfg(any())]\nmod markers {{\n    #[test]\n    fn todo_probe() {{\n        {todo_call}\n    }}\n}}\n"
        ),
    );

    // 1) owned-check PASSES: the env file is exempt (exact path match, and
    //    git confirms untracked + ignored) even though it is outside the
    //    card's globs.
    let st = xtask(&["owned-check", "--card", "GATEF2"], &dir);
    assert!(
        st.success(),
        "P2-GATE-F2: owned-check failed while only the harness's own env \
         file (tools/regtest/regtest-env.json) was untracked and gitignored — \
         the exemption (now inside owned_check) must still cover it"
    );

    // 2) `gate card` FAILS: the file is back in changed_files(), so the
    //    ignore/todo drift scan sees the todo marker smuggled in via
    //    include!() and trips.
    let (st, out) = xtask_out(
        &["gate", "card", "--crate", "probe", "--card", "GATEF2"],
        &dir,
    );
    assert!(
        !st.success(),
        "P2-GATE-F2: `gate card` stayed GREEN while a todo macro sat in the \
         env file, include!'d into the probe crate — the exemption must not \
         drop the file from changed_files() (GATE-F-R F1)\n{out}"
    );
    assert!(
        out.contains("ignore/todo drift") && out.contains("marker added"),
        "P2-GATE-F2: the gate failed, but not on the drift scan — expected \
         `ignore/todo drift … marker added` for tools/regtest/regtest-env.json, \
         got:\n{out}"
    );
}
