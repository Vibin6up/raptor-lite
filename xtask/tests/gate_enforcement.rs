//! Review regression tests for P0-01-R (review of the P0-01 workspace bootstrap).
//!
//! EVERY test in this file is EXPECTED TO FAIL on the P0-01 build as merged
//! (4a18021f on swarm/p0-01-bootstrap) and to PASS once the corresponding
//! review finding is fixed by the builder. See card t_9720a9b7 comments for
//! the full reproduction records.
//!
//!   F1: workspace bitcoin pin declares features that do not exist in
//!       bitcoin 0.32 -> any `bitcoin = { workspace = true }` consumer fails
//!       resolution. The gate is green only because no stub uses bitcoin.
//!   F2: deps-check ignores `[target.'cfg(...)'.dependencies]` (and dev/build
//!       variants), so unpinned/unlisted deps hide there; cargo-deny let the
//!       same mutation through as well (verified).
//!   F3: unsafe-check only scans crates/*/src/**; a genuinely-required unsafe
//!       block in examples/, benches/ or build.rs passes, and no clippy lint
//!       forbids unsafe at those crate roots.
//!   F4: a card may APPEND globs to its own .cards/<ID>.owns (the owns file is
//!       exempt from its own owned-set by design) and smuggle the ignore test
//!       attribute and the todo/unimplemented macros into a compiled crate via
//!       `include!()` on a non-.rs file: ignore/todo drift only counts markers
//!       in changed *.rs files, and owned-check accepts the self-added glob.
//!       Verified: `gate card` exits 0 (G0 PASS) with those markers compiled
//!       into the crate.
//!       This file keeps the marker spellings out of its own source (split
//!       literals, as xtask/src/checks.rs does) so it cannot trip its own
//!       ignore/todo drift check.
//!   F5: changed_files() uses `git ls-files --others --exclude-standard`, so
//!       .gitignore-matching files (*.env, *.pem, *.key, regtest-env.json, ...)
//!       can be created or edited ANYWHERE outside the card's globs unseen.
//!   F6: changed_files() diffs HEAD against the main TIP (`git diff main`);
//!       any branch that is behind main (every review/fix round in this shared
//!       repo) makes owned-check fail spuriously on main-only files
//!       (verified: clean HEAD -> "docs/PROGRESS.md" outside owns).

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

/// An empty scratch folder; one an old run left at the name (a reused
/// pid) is cleared first (P6-X51b, the `gate_harden` fix).
fn temp_dir(tag: &str) -> PathBuf {
    fresh_dir(std::env::temp_dir().join(format!(
        "p001r-{tag}-{}-{}",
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
    // Capture the child's streams and re-echo them prefixed (P5-I-F1): with
    // `.status()` the child's stdout is inherited, so a fixture gate run that
    // prints an `E2E-SKIP:` marker leaks straight into this suite's own
    // `--nocapture` output, which G1's tests step scans — the marker then
    // reds every full G1 (once from the fixture run, once from the step's
    // FAIL summary). The prefix keeps every echoed line from starting with
    // the marker, while a failing test still shows its output.
    //
    // P6-SMALL2: give the fixture its OWN build dir. Scratch fixture crates
    // share the inherited (GPU-wide) CARGO_TARGET_DIR, and same-named
    // fixtures in different temp dirs land in the same artifact slot — with
    // same-second mtimes cargo reads the earlier build's fingerprint as
    // fresh, so the last build wins and one fixture runs ANOTHER fixture's
    // test binary (e.g. the p5t1f1 pair, both named rl-cli because
    // cli_e2e_regtest hardcodes `-p rl-cli`, so unique names are impossible
    // there). A per-fixture dir gives every fixture a distinct slot; the
    // fixtures carry no dependencies, so nothing is rebuilt per fixture.
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(args)
        .current_dir(cwd)
        .env("CARGO_TARGET_DIR", cwd.join("target"))
        .output()
        .unwrap_or_else(|e| panic!("failed to run xtask {args:?}: {e}"));
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        println!("[xtask child] {line}");
    }
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        eprintln!("[xtask child] {line}");
    }
    output.status
}

fn git(cwd: &Path, args: &[&str]) {
    let st = ok(Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "p001r-test")
        .env("GIT_AUTHOR_EMAIL", "p001r@test")
        .env("GIT_COMMITTER_NAME", "p001r-test")
        .env("GIT_COMMITTER_EMAIL", "p001r@test")
        .status());
    assert!(st.success(), "git {args:?} failed in {}", cwd.display());
}

// ---------------------------------------------------------------------------
// F1: every [workspace.dependencies] entry (version + features as written)
// must actually resolve. A probe crate depends on ALL of them, so a single
// bad pin (like the bitcoin feature list in 4a18021f) makes this fail.
// ---------------------------------------------------------------------------
fn parse_ws_deps(root: &Path) -> Vec<(String, String, Vec<String>)> {
    let text = ok(std::fs::read_to_string(root.join("Cargo.toml")));
    let mut out = Vec::new();
    let mut in_ws_deps = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_ws_deps = t == "[workspace.dependencies]";
            continue;
        }
        if !in_ws_deps || t.is_empty() || t.starts_with('#') || !t.contains('=') {
            continue;
        }
        let (name, rhs) = some(t.split_once('='), "workspace dep entry");
        let name = name.trim().to_string();
        let rhs = rhs.trim();
        if let Some(stripped) = rhs.strip_prefix('"') {
            let first = some(stripped.split('"').next(), "quoted version");
            let version = first.to_string();
            out.push((name, version, Vec::new()));
        } else if rhs.starts_with('{') {
            let version = extract_quoted_after(rhs, "version = ").unwrap_or_default();
            let features = extract_features(rhs);
            out.push((name, version, features));
        }
    }
    out
}

fn extract_quoted_after(s: &str, key: &str) -> Option<String> {
    let i = s.find(key)?;
    let rest = &s[i + key.len()..];
    let start = rest.find('"')?;
    let end = rest[start + 1..].find('"')?;
    Some(rest[start + 1..start + 1 + end].to_string())
}

fn extract_features(s: &str) -> Vec<String> {
    let Some(i) = s.find("features = [") else {
        return Vec::new();
    };
    let start = i + "features = [".len();
    let Some(end) = s[start..].find(']') else {
        return Vec::new();
    };
    s[start..start + end]
        .split(',')
        .filter_map(|chunk| {
            let c = chunk.trim();
            c.strip_prefix('"')
                .and_then(|r| r.split('"').next())
                .map(str::to_string)
        })
        .collect()
}

#[test]
fn f1_workspace_dependency_pins_must_resolve() {
    let deps = parse_ws_deps(&repo_root());
    assert!(
        deps.iter().any(|(n, _, _)| n == "bitcoin"),
        "sanity: the workspace must pin bitcoin"
    );
    let dir = temp_dir("f1");
    let mut manifest = String::from(
        "[package]\nname = \"p001r-dep-probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[dependencies]\n",
    );
    for (name, version, features) in &deps {
        if features.is_empty() {
            manifest.push_str(&format!("{name} = \"{version}\"\n"));
        } else {
            let feats = features
                .iter()
                .map(|f| format!("\"{f}\""))
                .collect::<Vec<_>>()
                .join(", ");
            manifest.push_str(&format!(
                "{name} = {{ version = \"{version}\", features = [{feats}] }}\n"
            ));
        }
    }
    write(&dir.join("Cargo.toml"), &manifest);
    write(&dir.join("src/lib.rs"), "//! probe\n");
    std::fs::create_dir_all(dir.join("src")).unwrap();

    let st = Command::new("cargo")
        .args(["metadata", "--format-version", "1"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "F1: [workspace.dependencies] pins must resolve, but a probe crate depending on \
         every pinned dep (with the pinned features) failed to resolve:\n{}",
        String::from_utf8_lossy(&st.stderr)
    );
}

// ---------------------------------------------------------------------------
// F2: deps-check must reject deps declared in target-scoped sections.
// Fixture: `lazy_static = "1.4"` in [target.'cfg(unix)'.dependencies] -
// unpinned AND not in the allowlist. deps-check currently exits 0.
// ---------------------------------------------------------------------------
#[test]
fn f2_deps_check_catches_target_scoped_dependencies() {
    let dir = temp_dir("f2");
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
         [target.'cfg(unix)'.dependencies]\nlazy_static = \"1.4\"\n",
    );

    let st = xtask(&["deps-check"], &dir);
    assert!(
        !st.success(),
        "F2: deps-check passed with an unlisted, unpinned dep hidden in \
         [target.'cfg(unix)'.dependencies] (also passed cargo-deny - see F2 repro)"
    );
}

// ---------------------------------------------------------------------------
// F3: unsafe-check must scan examples/, benches/, tests/ and build.rs too.
// Fixture: a genuinely-required unsafe op in examples/u.rs. unsafe-check
// currently exits 0 (it only walks crates/*/src/**).
// ---------------------------------------------------------------------------
#[test]
fn f3_unsafe_check_catches_unsafe_outside_src() {
    let dir = temp_dir("f3");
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
    write(
        &dir.join("crates/probe/examples/u.rs"),
        "fn main() {\n    let x: i32 = 42;\n    let _y: i32 = unsafe { std::ptr::read_volatile(&x) };\n}\n",
    );

    let st = xtask(&["unsafe-check"], &dir);
    assert!(
        !st.success(),
        "F3: unsafe-check passed while a genuinely-required unsafe block sits in \
         crates/probe/examples/u.rs (src/** only is scanned)"
    );
}

// ---------------------------------------------------------------------------
// F4: full-bypass fixture. A card appends `crates/probe/src/*.inc` to its own
// .cards/P001R.owns, adds a .inc file carrying the ignore attribute and a
// todo macro (assembled from split literals below, so this file stays
// marker-free) and pulls it in via include!(). `gate card` currently exits 0
// (G0 PASS) - verified against the real repo too (4a18021f: exit 0 with
// markers compiled in).
// ---------------------------------------------------------------------------
#[test]
fn f4_gate_card_catches_include_marker_smuggling() {
    let dir = temp_dir("f4");
    write(&dir.join(".gitignore"), "/target/\nCargo.lock\n");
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
        "Cargo.toml\ndeps-allowlist.toml\ncrates/*/Cargo.toml\ncrates/*/src/lib.rs\ntest-vectors/LOCK.sha256\n",
    );
    write(
        &dir.join("test-vectors/LOCK.sha256"),
        "sha256:0000000000000000000000000000000000000000000000000000000000000000\n",
    );
    git(&dir, &["init", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "baseline"]);

    // The card's "self-expansion" + marker smuggling. The marker tokens are
    // assembled from split literals so THIS file stays marker-free (it would
    // otherwise trip its own ignore/todo drift check).
    let ignore_attr = format!("{}{}", "#[", "ignore]");
    let todo_call = format!("{}{}", "todo", "!()");
    let owns = dir.join(".cards/P001R.owns");
    let owns_text = std::fs::read_to_string(&owns).unwrap() + "crates/probe/src/*.inc\n";
    std::fs::write(&owns, owns_text).unwrap();
    write(
        &dir.join("crates/probe/src/probe.inc"),
        &format!(
            "#[cfg(any())]\nmod markers {{\n    #[test]\n    {ignore_attr}\n    fn ignored_probe() {{}}\n\n    #[test]\n    fn todo_probe() {{\n        {todo_call}\n    }}\n}}\n"
        ),
    );
    let lib = dir.join("crates/probe/src/lib.rs");
    let lib_text = std::fs::read_to_string(&lib).unwrap() + "\ninclude!(\"probe.inc\");\n";
    std::fs::write(&lib, lib_text).unwrap();

    let st = xtask(
        &["gate", "card", "--crate", "probe", "--card", "P001R"],
        &dir,
    );
    assert!(
        !st.success(),
        "F4: `gate card` stayed GREEN while the ignore attribute / todo macro were \
         compiled into the crate via include!() on a self-globbed non-.rs file \
         (ignore/todo drift skips non-.rs files; the owns file is exempt from its \
         own owned-set)"
    );
}

// ---------------------------------------------------------------------------
// F5: owned-check must see .gitignore-matching files. Fixture: a *.env file
// (gitignored) created outside the card's globs. owned-check currently exits 0
// because changed_files() filters untracked files with --exclude-standard.
// ---------------------------------------------------------------------------
#[test]
fn f5_owned_check_flags_gitignored_files() {
    let dir = temp_dir("f5");
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/probe\"]\n",
    );
    write(&dir.join(".gitignore"), "*.env\n");
    write(
        &dir.join("crates/probe/Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(&dir.join("crates/probe/src/lib.rs"), "//! probe\n");
    write(
        &dir.join(".cards/P001R.owns"),
        "Cargo.toml\ncrates/*/Cargo.toml\ncrates/*/src/lib.rs\n",
    );
    git(&dir, &["init", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "baseline"]);

    write(&dir.join("crates/probe/secret.env"), "key = top-secret\n");

    let st = xtask(&["owned-check", "--card", "P001R"], &dir);
    assert!(
        !st.success(),
        "F5: owned-check passed while a gitignored file (crates/probe/secret.env) \
         outside the card's globs was created - changed_files() drops ignored files"
    );
}

// ---------------------------------------------------------------------------
// F6: owned-check must not false-positive when main is ahead of the branch.
// Fixture: branch `card` sits at the baseline commit; main gains a docs/
// README.md commit. owned-check currently exits 1 flagging docs/README.md
// (verified against the real repo: clean HEAD flags docs/PROGRESS.md).
// ---------------------------------------------------------------------------
#[test]
fn f6_owned_check_ignores_main_advance() {
    let dir = temp_dir("f6");
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/probe\"]\n",
    );
    write(
        &dir.join("crates/probe/Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(&dir.join("crates/probe/src/lib.rs"), "//! probe\n");
    write(
        &dir.join(".cards/P001R.owns"),
        "Cargo.toml\ncrates/*/Cargo.toml\ncrates/*/src/lib.rs\n",
    );
    git(&dir, &["init", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "baseline"]);
    git(&dir, &["checkout", "-b", "card"]);
    // Advance main while the card branch stays at the baseline commit:
    git(&dir, &["checkout", "main"]);
    write(&dir.join("docs/README.md"), "# docs\n");
    git(&dir, &["add", "docs/README.md"]);
    git(&dir, &["commit", "-m", "docs on main"]);
    git(&dir, &["checkout", "card"]);

    let st = xtask(&["owned-check", "--card", "P001R"], &dir);
    assert!(
        st.success(),
        "F6: owned-check spuriously failed for a branch behind main - it diffs the \
         main TIP instead of the merge base, so main-only files (docs/README.md here; \
         docs/PROGRESS.md in the real repo) get flagged outside the card's owns"
    );
}

// ---------------------------------------------------------------------------
// S0b (the owner, 11-09): rl-gui alone may carry the `deny` attribute instead of
// `forbid`, because Slint's generated code opts out for its own glue. The token
// scan, the build.rs rule and the include!() rule still hold.
// ---------------------------------------------------------------------------
const S0B_BUILD: &str = "fn main() -> Result<(), Box<dyn std::error::Error>> {\n    \
                         slint_build::compile(\"ui/app.slint\")?;\n    Ok(())\n}\n";

fn s0b_lib() -> String {
    format!(
        "#![deny({}_code)]\n//! gui\nslint::include_modules!();\n",
        "unsafe"
    )
}

fn s0b_fixture(tag: &str, krate: &str, lib: &str, build: &str) -> PathBuf {
    let dir = temp_dir(tag);
    write(
        &dir.join("Cargo.toml"),
        &format!("[workspace]\nmembers = [\"crates/{krate}\"]\n"),
    );
    write(
        &dir.join(format!("crates/{krate}/Cargo.toml")),
        &format!("[package]\nname = \"{krate}\"\nversion = \"0.0.0\"\nedition = \"2021\"\n"),
    );
    write(&dir.join(format!("crates/{krate}/src/lib.rs")), lib);
    write(&dir.join(format!("crates/{krate}/build.rs")), build);
    dir
}

#[test]
fn s0b_rl_gui_deny_attribute_passes() {
    let dir = s0b_fixture("s0b-ok", "rl-gui", &s0b_lib(), S0B_BUILD);
    assert!(
        xtask(&["unsafe-check"], &dir).success(),
        "S0b: rl-gui with the deny attribute and a slint_build-only build.rs must pass"
    );
}

#[test]
fn s0b_deny_outside_rl_gui_fails() {
    let dir = s0b_fixture("s0b-probe", "probe", &s0b_lib(), S0B_BUILD);
    assert!(
        !xtask(&["unsafe-check"], &dir).success(),
        "S0b: only rl-gui may carry the deny attribute; any other crate keeps forbid"
    );
}

#[test]
fn s0b_rl_gui_hand_written_allow_fails() {
    let lib = format!(
        "{}#[allow({}_code)]\npub fn f() {{}}\n",
        s0b_lib(),
        "unsafe"
    );
    let dir = s0b_fixture("s0b-allow", "rl-gui", &lib, S0B_BUILD);
    assert!(
        !xtask(&["unsafe-check"], &dir).success(),
        "S0b: a hand-written allow attribute in rl-gui must still fail the token scan"
    );
}

#[test]
fn s0b_rl_gui_build_rs_file_write_fails() {
    let build = "fn main() {\n    slint_build::compile(\"ui/app.slint\").ok();\n    \
                 std::fs::write(\"gen.rs\", \"\").ok();\n}\n";
    let dir = s0b_fixture("s0b-build", "rl-gui", &s0b_lib(), build);
    assert!(
        !xtask(&["unsafe-check"], &dir).success(),
        "S0b: rl-gui's build.rs may only call slint_build (no file writes)"
    );
}

#[test]
fn s0b_rl_gui_include_fails() {
    let lib = format!(
        "{}include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n",
        s0b_lib()
    );
    let dir = s0b_fixture("s0b-include", "rl-gui", &lib, S0B_BUILD);
    assert!(
        !xtask(&["unsafe-check"], &dir).success(),
        "S0b: include!() of generated code is not allowed in rl-gui"
    );
}

// ---------------------------------------------------------------------------
// P5-T1-F1 (P5-T1-R note N1): G1's final `rl-cli e2e (live harness)` step
// must (a) fail the gate when ITS OWN output carries an E2E-SKIP marker
// (the test exits 0 on a skip — the scan is what catches it) and (b) take
// its harness down in every outcome. Fixture: a scratch workspace whose
// tools/regtest/rl_env.py is a stub logging every verb it is called with,
// and whose rl-cli e2e_regtest test either prints the marker (and still
// passes) or runs "live". `gate cli-e2e` drives the real step function
// (see xtask/src/gate.rs cli_e2e_step).
// ---------------------------------------------------------------------------
const P5T1F1_STUB_PY: &str = "import sys\n\n\
with open(\"regtest-verbs.log\", \"a\") as f:\n    \
f.write(sys.argv[1] + \"\\n\")\nprint(\"stub regtest \" + sys.argv[1] + \" ok\")\n";

fn p5t1f1_fixture(tag: &str, e2e_test_body: &str) -> PathBuf {
    let dir = temp_dir(tag);
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/rl-cli\"]\n",
    );
    write(
        &dir.join("crates/rl-cli/Cargo.toml"),
        "[package]\nname = \"rl-cli\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(&dir.join("crates/rl-cli/src/lib.rs"), "//! probe\n");
    write(
        &dir.join("crates/rl-cli/tests/e2e_regtest.rs"),
        e2e_test_body,
    );
    write(&dir.join("tools/regtest/rl_env.py"), P5T1F1_STUB_PY);
    dir
}

fn p5t1f1_verb_log(dir: &Path) -> String {
    ok(std::fs::read_to_string(dir.join("regtest-verbs.log")))
}

#[test]
fn p5t1f1_cli_e2e_step_marker_fails_the_gate() {
    let dir = p5t1f1_fixture(
        "p5t1f1-marker",
        "#[test]\nfn e2e_regtest_scenarios() {\n    \
         println!(\"E2E-SKIP: e2e_regtest_scenarios: no harness (fixture)\");\n}\n",
    );
    let st = xtask(&["gate", "cli-e2e"], &dir);
    assert!(
        !st.success(),
        "P5-T1-F1: `gate cli-e2e` passed although the step's own output carried an \
         E2E-SKIP marker — a skipped e2e_regtest must fail the gate (N1)"
    );
    let log = p5t1f1_verb_log(&dir);
    assert!(
        log.contains("up") && log.contains("down"),
        "P5-T1-F1: the step must take its harness down after a RED run too \
         (stub log: {log:?})"
    );
}

#[test]
fn p5t1f1_cli_e2e_step_clean_run_passes_and_downs() {
    let dir = p5t1f1_fixture(
        "p5t1f1-clean",
        "#[test]\nfn e2e_regtest_scenarios() {\n    // fixture: ran live\n}\n",
    );
    let st = xtask(&["gate", "cli-e2e"], &dir);
    assert!(
        st.success(),
        "P5-T1-F1: `gate cli-e2e` failed although e2e_regtest ran \
         (no marker in its output)"
    );
    let log = p5t1f1_verb_log(&dir);
    assert!(
        log.contains("up") && log.contains("down"),
        "P5-T1-F1: the step must take its harness down after a GREEN run too \
         (stub log: {log:?})"
    );
}

// ---------------------------------------------------------------------------
// P5-FX-027 (Fable 027): G1's `tests` step — `cargo test --workspace --
// --test-threads=1 --nocapture` — must (a) fail when a skip marker lands right
// after libtest's serial prefix (what a println! marker looks like), (b) fail
// when an eprintln! marker sits on its own, separately-captured stderr line,
// and (c) NOT fail on a line carrying P5-I-F1's `[xtask child] ` echo prefix.
// `gate ws-tests` drives the real step function in a scratch workspace (see
// xtask/src/gate.rs ws_tests_step).
// ---------------------------------------------------------------------------
fn p5fx027_fixture(tag: &str, test_body: &str) -> PathBuf {
    let dir = temp_dir(tag);
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/rl-cli\"]\n",
    );
    write(
        &dir.join("crates/rl-cli/Cargo.toml"),
        "[package]\nname = \"rl-cli\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(&dir.join("crates/rl-cli/src/lib.rs"), "//! probe\n");
    write(&dir.join("crates/rl-cli/tests/e2e_ws.rs"), test_body);
    dir
}

#[test]
fn p5fx027_tests_step_println_marker_after_prefix_fails_the_gate() {
    let dir = p5fx027_fixture(
        "p5fx027-println",
        "#[test]\nfn e2e_ws_probe() {\n    \
         println!(\"E2E-SKIP: e2e_ws_probe: no harness (fixture)\");\n}\n",
    );
    let st = xtask(&["gate", "ws-tests"], &dir);
    assert!(
        !st.success(),
        "P5-FX-027: `gate ws-tests` passed although a println! marker landed \
         right after libtest's serial prefix — a skipped live e2e must fail the \
         tests step (Fable 027)"
    );
}

#[test]
fn p5fx027_tests_step_eprintln_marker_on_own_line_fails_the_gate() {
    let dir = p5fx027_fixture(
        "p5fx027-eprintln",
        "#[test]\nfn e2e_ws_probe_err() {\n    \
         eprintln!(\"E2E-SKIP: e2e_ws_probe_err: no harness (fixture)\");\n}\n",
    );
    let st = xtask(&["gate", "ws-tests"], &dir);
    assert!(
        !st.success(),
        "P5-FX-027: `gate ws-tests` passed although an eprintln! marker sat on \
         its own (separately-captured stderr) line — a skipped live e2e must \
         fail the tests step (Fable 027)"
    );
}

#[test]
fn p5fx027_tests_step_xtask_child_echo_is_not_a_skip() {
    let dir = p5fx027_fixture(
        "p5fx027-echo",
        "#[test]\nfn e2e_ws_echo() {\n    \
         println!(\"[xtask child] E2E-SKIP: e2e_ws_echo: no harness (fixture)\");\n}\n",
    );
    let st = xtask(&["gate", "ws-tests"], &dir);
    assert!(
        st.success(),
        "P5-FX-027: `gate ws-tests` failed although the only marker line carried \
         P5-I-F1's `[xtask child] ` echo prefix — an echoed marker must not be a skip"
    );
}

// P5-FX-027-F1: rl-gui's live tests print a marker WITHOUT the <name>: part
// (`E2E-SKIP: regtest harness did not come up`). P5-FX-027's regex required
// `<name>: `, so those markers no longer counted anywhere; they must fail
// the gate exactly like the named shape.
#[test]
fn p5fx027f1_tests_step_marker_without_name_fails_the_gate() {
    let dir = p5fx027_fixture(
        "p5fx027f1-noname",
        "#[test]\nfn e2e_ws_probe_noname() {\n    \
         eprintln!(\"E2E-SKIP: regtest harness did not come up\");\n}\n",
    );
    let st = xtask(&["gate", "ws-tests"], &dir);
    assert!(
        !st.success(),
        "P5-FX-027-F1: `gate ws-tests` passed although a marker without a test name sat on \
         its own (separately-captured stderr) line — rl-gui's live-test shape must fail the \
         tests step"
    );
}
