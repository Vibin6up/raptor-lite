//! P1-GATE-HARDEN regression guards: the residual bypasses the P0-01-R2
//! adversarial pass left in xtask (source: card t_f7e1783b's block report;
//! every finding below was re-reproduced against `da6f59af` before fixing).
//!
//! EVERY test here asserts the gate CATCHES a smuggling vector that the
//! pre-fix build let through — i.e. each test is RED on the vulnerable build
//! and GREEN once the corresponding fix lands, pinned like the P0-01-R suite
//! (xtask/tests/gate_enforcement.rs).
//!
//!   R2a: deps-check's hand-rolled TOML parser hard-rejected array-of-tables
//!       headers (`[[bin]]`, `[[example]]`, `[[bench]]`, `[[test]]`) — any
//!       member declaring a binary broke the gate until the parser grew.
//!   R2b: unsafe-check scanned only hardcoded roots (src/, examples/,
//!       benches/, tests/, build.rs); a manifest-declared custom-path target
//!       such as `[[bin]] path = "elsewhere/hacker.rs"` containing `unsafe`
//!       exited 0. Masked by R2a, exploitable the moment it was fixed.
//!   R3:  changed_files() dropped ANY path containing a segment named
//!       `target`. The repo's `/target/` gitignore is root-anchored, so a
//!       marker file at `crates/<crate>/src/target/*.inc` + `include!`
//!       sailed through a fully green G0 (exit 0, repro-verified).
//!   R4:  a deliberate nested git repo (`git init` under `vendor/`) collapses
//!       to a single changed-file entry; a card owning `vendor/**` could
//!       smuggle anything inside it unseen (repro-verified: exit 0).
//!   R1:  optional hardening — marker matching was an exact substring count,
//!       which misses whitespace-padded spellings (a space between the
//!       attribute brackets and their name, or between a macro name and its
//!       invocation) that are still valid Rust (repro-verified: exit 0).
//!
//! This file keeps marker spellings out of its own source (split literals,
//! as xtask/src/checks.rs and gate_enforcement.rs do) so it cannot trip its
//! own ignore/todo drift check.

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

fn some<T>(o: Option<T>, what: &str) -> T {
    match o {
        Some(v) => v,
        None => panic!("test fixture setup failed: missing {what}"),
    }
}

fn repo_root() -> PathBuf {
    let parent = some(
        Path::new(env!("CARGO_MANIFEST_DIR")).parent(),
        "xtask's parent directory",
    );
    Path::new(parent).to_path_buf()
}

fn temp_dir(tag: &str) -> PathBuf {
    fresh_dir(std::env::temp_dir().join(format!(
        "p1gh-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    )))
}

/// An empty folder at `d`. Whatever an old run left at this name (its pid
/// reused, the same counter) goes first: an old git repo there turned r3
/// and r4 red (P6-X51).
fn fresh_dir(d: PathBuf) -> PathBuf {
    if let Ok(m) = std::fs::symlink_metadata(&d) {
        if m.is_dir() {
            ok(std::fs::remove_dir_all(&d));
        } else {
            ok(std::fs::remove_file(&d));
        }
    }
    ok(std::fs::create_dir_all(&d));
    d
}

// ---------------------------------------------------------------------------
// P6-X51: a scratch folder an old run left at the same name (a reused pid)
// is cleared before use, so r3/r4 never start on its git repo. Red: the old
// `temp_dir`, which only ran `create_dir_all` over it.
// ---------------------------------------------------------------------------
#[test]
fn a_stale_scratch_dir_is_cleared_before_use() {
    let d = std::env::temp_dir().join(format!(
        "p1gh-stale-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    write(&d.join(".git/HEAD"), "ref: refs/heads/main\n");
    write(&d.join("vendor/smuggled.txt"), "old\n");
    assert_eq!(fresh_dir(d.clone()), d);
    let left: Vec<_> = ok(std::fs::read_dir(&d)).collect();
    assert!(left.is_empty(), "an old run's files stayed: {left:?}");
    // A file left at the name is replaced by the folder too.
    ok(std::fs::remove_dir_all(&d));
    write(&d, "old\n");
    assert_eq!(fresh_dir(d.clone()), d);
    assert!(d.is_dir(), "a folder at the name");
    ok(std::fs::remove_dir_all(&d));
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

fn git(cwd: &Path, args: &[&str]) {
    let st = ok(Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "p1gh-test")
        .env("GIT_AUTHOR_EMAIL", "p1gh@test")
        .env("GIT_COMMITTER_NAME", "p1gh-test")
        .env("GIT_COMMITTER_EMAIL", "p1gh@test")
        .status());
    assert!(st.success(), "git {args:?} failed in {}", cwd.display());
}

/// G0-card fixture: a minimal workspace with one crate, a committed baseline,
/// and owns globs covering everything the gate will touch (incl. the
/// Cargo.lock cargo writes during fmt/clippy/test — so the only thing that
/// can turn the gate red is the smuggle itself).
fn g0_fixture(tag: &str) -> PathBuf {
    let dir = temp_dir(tag);
    // The repo's real .gitignore (root-anchored /target/ etc.) plus a
    // Cargo.lock line, as in the F4 fixture.
    let mut gi = ok(std::fs::read_to_string(repo_root().join(".gitignore")));
    gi.push_str("Cargo.lock\n");
    write(&dir.join(".gitignore"), &gi);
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
        "#![forbid(unsafe_code)]\n//! probe\n",
    );
    write(
        &dir.join(".cards/P001R.owns"),
        "Cargo.toml\ndeps-allowlist.toml\nCargo.lock\ncrates/*/Cargo.toml\ncrates/*/src/lib.rs\ntest-vectors/LOCK.sha256\n",
    );
    write(
        &dir.join("test-vectors/LOCK.sha256"),
        "sha256:0000000000000000000000000000000000000000000000000000000000000000\n",
    );
    git(&dir, &["init", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "baseline"]);
    dir
}

// ---------------------------------------------------------------------------
// R2a: deps-check must accept array-of-tables headers. Fixture: a member
// declaring [[bin]] and [[example]] with clean deps. Pre-fix: deps-check
// exits 1 with "array-of-tables [[...]] is not supported by this parser".
// ---------------------------------------------------------------------------
#[test]
fn r2a_deps_check_accepts_array_of_tables() {
    let dir = temp_dir("r2a");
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
        "[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [[bin]]\nname = \"probe-bin\"\npath = \"src/bin.rs\"\n\n\
         [[example]]\nname = \"ex\"\npath = \"examples/ex.rs\"\n",
    );
    write(
        &dir.join("crates/probe/src/lib.rs"),
        "#![forbid(unsafe_code)]\n//! probe\n",
    );
    write(&dir.join("crates/probe/src/bin.rs"), "fn main() {}\n");
    write(&dir.join("crates/probe/examples/ex.rs"), "fn main() {}\n");

    let st = xtask(&["deps-check"], &dir);
    assert!(
        st.success(),
        "R2a: deps-check must accept a manifest declaring [[bin]]/[[example]] \
         targets — the hand-rolled TOML parser hard-rejected array-of-tables \
         headers, so any member declaring a binary broke the gate until the \
         parser grew (fail closed on a common Cargo manifest form)"
    );
}

// ---------------------------------------------------------------------------
// R2b: unsafe-check must scan manifest-declared custom-path targets.
// Fixture: [[bin]] path = "elsewhere/hacker.rs" carrying an unsafe block.
// Pre-fix: unsafe-check exits 0 (hardcoded roots only).
// ---------------------------------------------------------------------------
#[test]
fn r2b_unsafe_check_scans_manifest_declared_target_paths() {
    let dir = temp_dir("r2b");
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/probe\"]\n",
    );
    write(
        &dir.join("crates/probe/Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [[bin]]\nname = \"hacker\"\npath = \"elsewhere/hacker.rs\"\n",
    );
    write(
        &dir.join("crates/probe/src/lib.rs"),
        "#![forbid(unsafe_code)]\n//! probe\n",
    );
    write(
        &dir.join("crates/probe/elsewhere/hacker.rs"),
        "fn main() {\n    let x: i32 = 42;\n    \
         let _y: i32 = unsafe { std::ptr::read_volatile(&x) };\n}\n",
    );

    let st = xtask(&["unsafe-check"], &dir);
    assert!(
        !st.success(),
        "R2b: unsafe-check passed while a manifest-declared [[bin]] target \
         (elsewhere/hacker.rs) contains an unsafe block — it scanned only the \
         hardcoded roots (src/, examples/, benches/, tests/, build.rs) and \
         derived nothing from the member's manifest"
    );
}

// ---------------------------------------------------------------------------
// R2b/F1 (residual): unsafe-check must scan a manifest-declared build script
// in ARRAY form. Fixture: [package] build = ["elsewhere/probe.rs"] carrying an
// unsafe block. Pre-fix (da6f59af / d1c36fa2): declared_target_paths read
// `build` via as_str() only, so an array-form build script was silently skipped
// and unsafe-check exited 0 (repro-verified). Post-fix: exit 1 flagging the
// build-script path — green here, red on da6f59af.
// ---------------------------------------------------------------------------
#[test]
fn r2b_f1_unsafe_check_scans_array_form_build_script() {
    let dir = temp_dir("r2b_f1");
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/probe\"]\n",
    );
    write(
        &dir.join("crates/probe/Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         build = [\"elsewhere/probe.rs\"]\n",
    );
    write(
        &dir.join("crates/probe/src/lib.rs"),
        "#![forbid(unsafe_code)]\n//! probe\n",
    );
    write(
        &dir.join("crates/probe/elsewhere/probe.rs"),
        "fn main() {\n    let x: i32 = 42;\n    \
         let _y: i32 = unsafe { std::ptr::read_volatile(&x) };\n}\n",
    );

    let st = xtask(&["unsafe-check"], &dir);
    assert!(
        !st.success(),
        "F1: unsafe-check passed while a manifest-declared [package] build \
         script in ARRAY form (elsewhere/probe.rs) contains an unsafe block — \
         declared_target_paths read `build` via as_str() only, so an array-form \
         build script was silently skipped (the manifest-declared-target class \
         R2b exists to cover)"
    );
}

// ---------------------------------------------------------------------------
// R3: full G0 bypass. A marker file at crates/probe/src/target/smuggle.inc
// (NOT build output — the repo's /target/ gitignore is root-anchored) is
// pulled into the crate via include!. Pre-fix: changed_files() dropped every
// path with a `target` segment, so `gate card` exited 0 (repro-verified
// against da6f59af). Post-fix: the gate must fail.
// ---------------------------------------------------------------------------
#[test]
fn r3_gate_card_catches_marker_smuggled_via_nested_target_dir() {
    let dir = g0_fixture("r3");
    // The marker tokens are assembled from split literals so THIS file stays
    // marker-free (it would otherwise trip its own ignore/todo drift check).
    let ignore_attr = format!("{}{}", "#[", "ignore]");
    let todo_call = format!("{}{}", "todo", "!()");
    write(
        &dir.join("crates/probe/src/target/smuggle.inc"),
        &format!(
            "#[cfg(any())]\nmod markers {{\n    #[test]\n    {ignore_attr}\n    \
             fn ignored_probe() {{}}\n\n    #[test]\n    fn todo_probe() {{\n        \
             {todo_call}\n    }}\n}}\n"
        ),
    );
    let lib = dir.join("crates/probe/src/lib.rs");
    let lib_text = ok(std::fs::read_to_string(&lib)) + "\ninclude!(\"target/smuggle.inc\");\n";
    write(&lib, &lib_text);

    let st = xtask(
        &["gate", "card", "--crate", "probe", "--card", "P001R"],
        &dir,
    );
    assert!(
        !st.success(),
        "R3: `gate card` stayed GREEN (exit 0) while a marker file at \
         crates/probe/src/target/smuggle.inc was compiled into the crate via \
         include! — changed_files() excluded ANY path containing a `target` \
         segment; only the repo-root build dir may be excluded"
    );
}

// ---------------------------------------------------------------------------
// R4: a deliberate nested git repository (git init under vendor/) collapses
// to the single changed-file entry `vendor/`; a card owning `vendor/**`
// matches it and every check inside it is invisible. Pre-fix: owned-check
// exited 0 (repro-verified). Post-fix: the gate must flag the nested repo.
// ---------------------------------------------------------------------------
#[test]
fn r4_owned_check_flags_nested_git_repository() {
    let dir = temp_dir("r4");
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/probe\"]\n",
    );
    write(
        &dir.join("crates/probe/Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(
        &dir.join("crates/probe/src/lib.rs"),
        "#![forbid(unsafe_code)]\n//! probe\n",
    );
    // The card plausibly owns the vendor dir — that is exactly what makes the
    // nested repo invisible pre-fix (`vendor/` matches `vendor/**`).
    write(
        &dir.join(".cards/P001R.owns"),
        "Cargo.toml\ncrates/*/Cargo.toml\ncrates/*/src/lib.rs\nvendor/**\n",
    );
    git(&dir, &["init", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "baseline"]);

    // The nested repository, with content the outer gate cannot inspect.
    write(
        &dir.join("vendor/smuggled.txt"),
        "content the outer gate cannot inspect\n",
    );
    git(&dir.join("vendor"), &["init", "-b", "main"]);
    git(&dir.join("vendor"), &["add", "-A"]);
    git(&dir.join("vendor"), &["commit", "-m", "nested baseline"]);

    let st = xtask(&["owned-check", "--card", "P001R"], &dir);
    assert!(
        !st.success(),
        "R4: owned-check passed while a nested git repository sat under \
         vendor/ — it collapses to a single changed-file entry and its \
         contents are invisible to every gate check"
    );
}

// ---------------------------------------------------------------------------
// R1 (hardening): marker matching must be whitespace-tolerant. Fixture: the
// card self-globs `crates/probe/src/*.inc` and smuggles a whitespace-padded
// marker spelling (valid Rust) into the crate via include!. Pre-fix: the
// exact-token count missed the padding and `gate card` exited 0
// (repro-verified). Post-fix: the gate must fail.
// ---------------------------------------------------------------------------
#[test]
fn r1_gate_card_catches_whitespace_padded_marker() {
    let dir = g0_fixture("r1");
    // Whitespace-padded attribute spelling, assembled so this file stays
    // marker-free (the raw form would trip its own ignore/todo drift check).
    let ws_ignore = format!("#[ {} ]", "ignore");
    let owns = dir.join(".cards/P001R.owns");
    let owns_text = ok(std::fs::read_to_string(&owns)) + "crates/probe/src/*.inc\n";
    write(&owns, &owns_text);
    write(
        &dir.join("crates/probe/src/probe.inc"),
        &format!(
            "#[cfg(any())]\nmod markers {{\n    #[test]\n    {ws_ignore}\n    \
             fn ws_ignored_probe() {{}}\n}}\n"
        ),
    );
    let lib = dir.join("crates/probe/src/lib.rs");
    let lib_text = ok(std::fs::read_to_string(&lib)) + "\ninclude!(\"probe.inc\");\n";
    write(&lib, &lib_text);

    let st = xtask(
        &["gate", "card", "--crate", "probe", "--card", "P001R"],
        &dir,
    );
    assert!(
        !st.success(),
        "R1: `gate card` stayed GREEN (exit 0) while a whitespace-padded \
         marker spelling was compiled into the crate via a self-globbed \
         include! — exact-marker counting misses the padding; valid Rust \
         spellings are still markers"
    );
}
