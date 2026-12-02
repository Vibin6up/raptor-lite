//! Gate definitions G0 / G1 / G2 (PLAN §9.5). Fail closed: any step that
//! cannot run is an error, never a skip.

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use crate::checks;
use crate::dispatch;

pub fn run(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("card") => card_gate(args),
        Some("workspace") => workspace_gate(),
        Some("phase") => {
            let n = crate::flag(args, "--phase")?.to_string();
            let phase: u32 = n
                .parse()
                .map_err(|_| format!("--phase must be a number, got `{n}`"))?;
            // `--tag <name>`: re-gates (e.g. phase 3.1 after 3) tag `<name>`
            // instead of `phase-<n>` and write `reports/PHASE_<name>_REPORT.md`.
            let tag = crate::opt_flag(args, "--tag").map(String::from);
            // P5-T3 decision 4: `--dry-run` prints the phase's suite list and
            // exits without running anything (no builds, no suites, no tag).
            let dry_run = args.iter().any(|a| a == "--dry-run");
            phase_gate(phase, tag, dry_run, &env_map())
        }
        // P5-T1-F1: G1's final step on its own (the gate_enforcement fixture
        // exercises its E2E-SKIP scan + down-in-every-outcome without the
        // whole workspace gate; an operator can re-run it too).
        Some("cli-e2e") => cli_e2e_step(),
        // P5-FX-027: G1's `tests` step on its own — the gate_enforcement
        // fixture drives it in a scratch workspace to pin that a skip marker
        // landing after libtest's serial prefix (Fable 027: a println! marker
        // under --test-threads=1 --nocapture) fails the gate, without running
        // the whole workspace gate (no harness). An operator can re-run it too.
        Some("ws-tests") => ws_tests_step(),
        other => Err(format!(
            "gate: unknown target `{other:?}` (card | workspace | phase | cli-e2e | ws-tests)"
        )),
    }
}

/// What a gate step did (P6-V38, finding 070 item 4): it ran and passed, or
/// it found nothing of its kind to run. A skip is its own outcome, with its
/// own word, colour and count, never a silent `ok`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StepRun {
    Ran,
    Skipped(String),
}

fn step(name: &str, f: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    step_or_skip(name, &mut Vec::new(), || f().map(|()| StepRun::Ran))
}

/// `step` for a step that may have nothing to run. A skip prints
/// `SKIPPED — <why>` (yellow on a terminal) and lands in `skips` as
/// `<name>: <why>`, so the gate counts and lists it; it still passes.
fn step_or_skip(
    name: &str,
    skips: &mut Vec<String>,
    f: impl FnOnce() -> Result<StepRun, String>,
) -> Result<(), String> {
    let t0 = Instant::now();
    print!("  [{name}] ");
    let res = f();
    let secs = t0.elapsed().as_secs_f64();
    match res {
        // Finding 017 item 5: the duration goes on the same line — a
        // slow green step is visible where a bare `ok` was invisible.
        Ok(StepRun::Ran) => {
            println!("ok ({secs:.1}s)");
            Ok(())
        }
        Ok(StepRun::Skipped(why)) => {
            println!("{} — {why} ({secs:.1}s)", skipped_word(colour_stdout()));
            skips.push(format!("{name}: {why}"));
            Ok(())
        }
        Err(e) => {
            println!("FAIL ({secs:.1}s)");
            eprintln!("{e}");
            Err(format!("{name}: {e}"))
        }
    }
}

/// The skip word: yellow on a terminal, plain in a log file or with
/// `NO_COLOR` set.
fn skipped_word(colour: bool) -> &'static str {
    if colour {
        "\x1b[33mSKIPPED\x1b[0m"
    } else {
        "SKIPPED"
    }
}

fn colour_stdout() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// The tools-only gate's skip count, printed just above `G0 PASS` (P6-V38).
/// Worded without `skipped: ` so a grep for the live-test count
/// (`live tests skipped: N`) never matches it.
fn steps_skipped_line(skips: &[String]) -> String {
    if skips.is_empty() {
        return "steps skipped (nothing to run): 0".to_string();
    }
    format!(
        "steps skipped (nothing to run): {} — {}",
        skips.len(),
        skips.join("; ")
    )
}

fn cargo(root: &Path, args: &[&str]) -> Result<(), String> {
    let st = Command::new("cargo")
        .current_dir(root)
        .args(args)
        .status()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    if !st.success() {
        return Err(format!("cargo {} exited {st}", args.join(" ")));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// G0 — card

/// RUSTDOCFLAGS for the card gate's doc step (same as G1's workspace doc).
const DOC_FLAGS: &str = "-D warnings";

/// `cargo doc` args for the card gate's doc step — the G1 workspace variant
/// is the same with `--workspace` in place of `-p <crate>`.
fn card_doc_args(crate_name: &str) -> Vec<String> {
    vec![
        "doc".into(),
        "-p".into(),
        crate_name.into(),
        "--no-deps".into(),
    ]
}

/// Crate-card doc step: `cargo doc -p <crate> --no-deps` with
/// `RUSTDOCFLAGS="-D warnings"`, mirroring G1's workspace-wide doc gate.
fn card_doc(root: &Path, crate_name: &str) -> Result<(), String> {
    let st = Command::new("cargo")
        .current_dir(root)
        .env("RUSTDOCFLAGS", DOC_FLAGS)
        .args(card_doc_args(crate_name))
        .status()
        .map_err(|e| format!("failed to run cargo doc: {e}"))?;
    if !st.success() {
        return Err("cargo doc failed".into());
    }
    Ok(())
}

fn card_gate(args: &[String]) -> Result<(), String> {
    let card = crate::flag(args, "--card")?.to_string();
    let root = checks::repo_root_alias()?;
    let crate_name: Option<String> = crate::opt_flag(args, "--crate").map(String::from);

    match crate_name {
        Some(c) => {
            let members = checks::workspace_members()?;
            if !members.iter().any(|m| checks::crate_name(m) == c) {
                return Err(format!("`{c}` is not a workspace member"));
            }
            println!("G0 card gate — crate `{c}`, card {card}");
            step("fmt", || cargo(&root, &["fmt", "--check"]))?;
            // P6-X97: the cheap checks run before clippy and the tests, so a
            // rule break shows in seconds, not after the whole gate
            // (P6-AS10's red: 38 minutes of tests, then one 0.4 s check).
            // `--static` stops after them: a builder's quick check, no G0.
            step("deps-check", checks::deps_check)?;
            step("unsafe-check", checks::unsafe_check)?;
            // P6-V30: COIN and the dust limit are written in one module.
            step("amount literals", checks::amount_literals_check)?;
            // P6-X163: the embedded Rust-side table and the .po files agree.
            step("i18n table", checks::i18n_table_check)?;
            step("ignore/todo drift", || {
                checks::ignore_diff(&root, Some(card.as_str()))
            })?;
            step("vectors LOCK", || checks::lock_unchanged(&root, &card))?;
            // P6-E2: G0 runs only the touched crate's tests, so a card in
            // another crate could add a seed phrase or WIF fixture without
            // its allowlist line and only G1 would find it (P5-PF; P5-G
            // run 3). Run rl-wallet's repo-wide secret scan on every card;
            // skipped for --crate rl-wallet, whose tests step already runs
            // it. Takes about a minute (efficiency items 9 and 11).
            if c != "rl-wallet" {
                step("secret scan (rl-wallet)", || {
                    cargo(&root, &["test", "-p", "rl-wallet", "--test", "secret_scan"])
                })?;
            }
            // P6-W6c (Fable 030 patterns 1-2): rl-gui's tests must drive the
            // UI through elements. A direct `invoke_<x>(` needs a test that
            // reaches callback `<x>` through an element (click / key /
            // accessible action); `vm.navigate` and direct Slint-global
            // writes need an allowlisted helper module. Today's violations
            // are frozen in xtask/rl-gui-click-rule.allowlist with their
            // removal cards, so the gate passes now and new ones fail.
            if c == "rl-gui" {
                step("ui click-rule", || checks::rl_gui_click_rule(&root))?;
                // P6-V02 (Fable 010 item 2): an `invoke_<x>(` on a screen
                // global skips the element a user would type into or click;
                // each such call needs its own line, with a reason, in
                // xtask/rl-gui-invoke-rule.allowlist.
                step("ui invoke-rule", || checks::rl_gui_invoke_rule(&root))?;
                // P6-V34 (finding 063): the idle signal comes from input
                // handlers only — never a `changed` block (app writes fire it).
                step("ui auto-lock rule", || checks::rl_gui_autolock_rule(&root))?;
            }
            step("owned files", || checks::owned_check(&card))?;
            if args.iter().any(|a| a == "--static") {
                println!("static checks ok (crate `{c}`, card {card}); not a G0");
                return Ok(());
            }
            step("clippy -D warnings", || {
                cargo(
                    &root,
                    &["clippy", "-p", &c, "--all-targets", "--", "-D", "warnings"],
                )
            })?;
            // `--test-threads=1`: the live-harness acceptance tests must
            // not interleave — mempool_regtest (a) and (b) share one
            // harness and (b) flips `regtest mode` globally mid-run, so a
            // parallel (a) loses its InstantSend lock window (the test
            // file itself says to run single-threaded). Serial unit tests
            // cost a couple of minutes at the gate; correctness wins.
            // P6-E7: every crate except xtask runs with `--nocapture` so
            // libtest does not swallow a passing live test's `E2E-SKIP:`
            // line (P6-F005: rl-cli's G0 passed all four e2e binaries in 0 s
            // and the log showed nothing); the step tees both streams,
            // scans them, and shows the skips it found. P6-V42: a skip
            // fails G0 only with the harness up (`RL_REGTEST_ENV` handed to
            // the tests, `live_skip_decision`); G1 fails on any skip, and
            // each binary that did not run everything gets a summary line
            // (`test_binary_summaries`). P6-E2: `--crate xtask`
            // takes a different path — xtask has no live tests, so an
            // `E2E-SKIP:` marker in its own test output is a leak, and the
            // step captures both streams and scans them
            // (xtask_card_tests), still failing on any marker.
            let mut live_skipped = 0usize;
            step("tests", || {
                if c == "xtask" {
                    xtask_card_tests(&root)
                } else {
                    live_skipped = crate_card_tests(&root, &c)?;
                    Ok(())
                }
            })?;
            // Same doc gate as G1's workspace-wide `doc -D warnings`, scoped
            // to the crate: doc-comment breakage must not land on main.
            // Tools-only cards (no --crate) skip it.
            step("doc -D warnings", || card_doc(&root, &c))?;
            // P6-E7: the final line carries the live-skip count (0 for a
            // crate whose tests print no marker, or for xtask, where any
            // marker already failed the tests step).
            println!("{}", g0_pass_line(&c, &card, live_skipped));
        }
        None => {
            // Tools-only card (P0-03, P0-05): fmt/shellcheck/py-syntax over
            // owned files + the card's declared acceptance command.
            println!("G0 tools-only card gate — card {card}");
            step("fmt", || cargo(&root, &["fmt", "--check"]))?;
            // P6-V38 (finding 070 item 4): a step with nothing of its kind
            // to run passes as SKIPPED, counted on the line above G0 PASS.
            let mut skips = Vec::new();
            step_or_skip("shellcheck", &mut skips, || {
                shellcheck_files(&root, &owned_with_ext(&root, &card, ".sh")?)
            })?;
            step_or_skip("py-syntax", &mut skips, || {
                py_syntax_files(&root, &owned_with_ext(&root, &card, ".py")?)
            })?;
            step_or_skip("acceptance", &mut skips, || accept_card(&root, &card))?;
            // P6-E2: same secret-scan step as the crate branch — a tools-only
            // card can still add a fixture in another crate's tree, so the
            // scan runs here too (there is no --crate to skip it for).
            step("secret scan (rl-wallet)", || {
                cargo(&root, &["test", "-p", "rl-wallet", "--test", "secret_scan"])
            })?;
            step("owned files", || checks::owned_check(&card))?;
            println!("{}", steps_skipped_line(&skips));
            println!("G0 PASS (tools-only @ {card})");
        }
    }
    Ok(())
}

fn owned_files(root: &Path, card: &str) -> Result<Vec<String>, String> {
    let pats = checks::owns_patterns_pub(card)?;
    let changed = checks::changed_files(root)?;
    let exempt = format!(".cards/{card}.owns");
    let mut owned: Vec<String> = Vec::new();
    for f in &changed {
        if f == &exempt {
            continue;
        }
        if pats.iter().any(|p| crate::glob::match_(p, f)) {
            owned.push(f.clone());
        }
    }
    Ok(owned)
}

/// The card's changed, owned files ending in `ext` (`.sh`, `.py`).
fn owned_with_ext(root: &Path, card: &str, ext: &str) -> Result<Vec<String>, String> {
    Ok(owned_files(root, card)?
        .into_iter()
        .filter(|f| f.ends_with(ext))
        .collect())
}

fn shellcheck_files(root: &Path, files: &[String]) -> Result<StepRun, String> {
    if files.is_empty() {
        return Ok(StepRun::Skipped("no owned *.sh".into()));
    }
    let mut cmd = Command::new("shellcheck");
    for f in files {
        cmd.arg(root.join(f));
    }
    let st = cmd
        .status()
        .map_err(|e| format!("shellcheck not found (install it): {e}"))?;
    if !st.success() {
        return Err("shellcheck reported errors".into());
    }
    Ok(StepRun::Ran)
}

fn py_syntax_files(root: &Path, files: &[String]) -> Result<StepRun, String> {
    if files.is_empty() {
        return Ok(StepRun::Skipped("no owned *.py".into()));
    }
    // P4F-17-F1 (F2): compile each file IN MEMORY in one interpreter.
    // `python3 -m py_compile` writes __pycache__/*.pyc next to every file
    // on purpose, and the crate gate's vectors LOCK step walks the raw
    // disk — a stray cache poisons every later crate gate in the tree.
    // compile() writes nothing; -I keeps site/user paths out of the
    // syntax check. PYTHONDONTWRITEBYTECODE would not help here:
    // py_compile's whole job is writing the .pyc.
    let payload = "\
import sys
bad = 0
for p in sys.argv[1:]:
    with open(p, encoding='utf-8') as f:
        src = f.read()
    try:
        compile(src, p, 'exec')
    except SyntaxError as e:
        print(f'python syntax error in {p}: {e.msg} (line {e.lineno})', file=sys.stderr)
        bad = 1
sys.exit(bad)
";
    let paths: Vec<std::path::PathBuf> = files.iter().map(|f| root.join(f)).collect();
    let mut cmd = Command::new("python3");
    cmd.arg("-I").arg("-c").arg(payload);
    for p in &paths {
        cmd.arg(p);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("python3 not found: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = err.trim();
        return Err(if msg.is_empty() {
            "python syntax error in an owned *.py".to_string()
        } else {
            msg.to_string()
        });
    }
    Ok(StepRun::Ran)
}

/// A card may declare a free-form acceptance command in `.cards/<ID>.accept`
/// (one line, run from the repo root). P0-03/P0-05 use this.
fn accept_card(root: &Path, card: &str) -> Result<StepRun, String> {
    let p = root.join(".cards").join(format!("{card}.accept"));
    if !p.is_file() {
        return Ok(StepRun::Skipped(format!("no .cards/{card}.accept")));
    }
    let text = std::fs::read_to_string(&p).map_err(|e| e.to_string())?;
    let cmd = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .ok_or(format!(".cards/{card}.accept is empty"))?;
    println!("running: {cmd}");
    let st = Command::new("/bin/sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(root)
        .status()
        .map_err(|e| format!("failed to run acceptance command: {e}"))?;
    if !st.success() {
        return Err(format!("acceptance command failed: {cmd}"));
    }
    Ok(StepRun::Ran)
}

// ---------------------------------------------------------------------------
// G1 — workspace

/// P5-T1: the fixed marker line a live e2e test prints when it skips
/// (`E2E-SKIP: <test name>: <reason>`). G1 collects every marker line from
/// the tests step and fails on any of them: with the harness brought up by
/// the gate, a live e2e test that still skipped means it did not run, and a
/// skipped e2e must never let G1 pass (PLAN §9.5). Card gates (G0) never
/// fail on a skip — but P6-E7 makes them show it: every crate except xtask
/// runs its tests with `--nocapture` so libtest does not swallow a passing
/// live test's marker line (P6-F005), the step scans both streams and ends
/// with `live tests skipped: N` plus each marker line, and the gate's final
/// line carries the count (`G0 PASS (rl-cli @ P6-X; live tests skipped: 4)`).
/// Exception (P6-E2): with `--crate xtask`, xtask has no live tests, so a
/// marker in its own test output is a leak (the P5-T1-F1 shape) and the
/// xtask card's `tests` step scans its two streams and fails G0 on any hit.
const E2E_SKIP_MARKER: &str = "E2E-SKIP:";

/// Every `E2E-SKIP:` skip in a captured test run, in order (P5-T1).
///
/// A line records a skip when the marker sits at the line start, or (Fable 027)
/// right after libtest's serial prefix `test <name> ... `. With
/// `--test-threads=1 --nocapture` libtest prints `test <name> ... ` *before*
/// the test runs, so a `println!` marker lands on the test's own line
/// (`test live_out ... E2E-SKIP: live_out: no harness`) — the old line-start
/// scan missed it. A mention inside a longer line, or one carrying P5-I-F1's
/// `[xtask child] ` echo prefix, is still not a skip.
fn scan_e2e_skips(output: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in output.lines() {
        if let Some(marker) = skip_marker_in_line(line) {
            found.push(marker.to_string());
        }
    }
    found
}

/// The `E2E-SKIP: …` portion of `line` if the line records a skip, else
/// `None` (Fable 027). Two positions count: the marker at the line start (the
/// pre-Fable-027 shape), and the marker right after libtest's `test <name> ... `
/// serial prefix (what a `println!` marker looks like under `--test-threads=1
/// --nocapture`). A mention buried in a longer line, or one prefixed by
/// P5-I-F1's `[xtask child] ` echo (a fixture gate run's output re-echoed into
/// this suite's own `--nocapture` stream), is not a skip — G1's own scan must
/// not trip on it.
fn skip_marker_in_line(line: &str) -> Option<&str> {
    let line = line.trim();
    if let Some(marker) = marker_after(line) {
        return Some(marker);
    }
    if let Some(after) = strip_libtest_prefix(line) {
        return marker_after(after);
    }
    None
}

/// `E2E-SKIP: …` sitting at the start of `s`, with or without a `<name>:`
/// part (P5-FX-027-F1 drops Fable 027's `E2E-SKIP: \S+: ` requirement —
/// rl-gui's live tests print `E2E-SKIP: regtest harness did not come up`, no
/// name). Exactly the pre-Fable-027 rule, applied to whatever text the caller
/// has positioned the marker at (the line start, or right after libtest's
/// `test <name> ... ` prefix). Returns the marker substring (starting at
/// `E2E-SKIP:`) or `None`.
fn marker_after(s: &str) -> Option<&str> {
    s.strip_prefix(E2E_SKIP_MARKER).map(|_| s)
}

/// The text after libtest's serial prefix `test <name> ... `, or `None` if
/// `line` does not carry it. `<name>` is one run of non-whitespace (a test
/// path — `::` and friends are all non-space); `...` is the three dots
/// libtest prints before the test runs.
fn strip_libtest_prefix(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("test ")?;
    let mut end = 0usize;
    for (i, c) in rest.char_indices() {
        if c.is_whitespace() {
            end = i;
            break;
        }
        end = i + c.len_utf8();
    }
    if end == 0 {
        return None;
    }
    rest[end..].strip_prefix(" ... ")
}

/// Tee one piped stream to the gate's own stdout/stderr while collecting it
/// (P5-T1): the operator still watches the run live, and G1's tests step
/// scans the collected text for E2E-SKIP markers.
fn pump(stream: impl std::io::Read + Send + 'static, buf: Arc<Mutex<Vec<u8>>>, to_stdout: bool) {
    use std::io::Write;
    let mut r = stream;
    let mut chunk = [0u8; 8192];
    loop {
        let n = match r.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if to_stdout {
            let _ = std::io::stdout().write_all(&chunk[..n]);
            let _ = std::io::stdout().flush();
        } else {
            let _ = std::io::stderr().write_all(&chunk[..n]);
            let _ = std::io::stderr().flush();
        }
        if let Ok(mut b) = buf.lock() {
            b.extend_from_slice(&chunk[..n]);
        }
    }
}

/// P5-T1-F1: wait for a spawned `cargo test`, teeing both streams live into
/// the gate output while collecting them (P5-T1's `pump`), then judge the
/// run: a non-zero exit, or any E2E-SKIP marker in the captured output, is
/// an error. The G1 `tests` step and — P5-T1-F1 — the final `rl-cli e2e
/// (live harness)` step share this, so neither can pass on a skipped live
/// e2e (P5-T1-R note N1). Finding 017 item 5: on success the combined
/// output (stdout then stderr) is returned so the caller can report the
/// phase's test count (`count_passed`).
fn cargo_test_result(mut child: Child, what: &str) -> Result<String, String> {
    let (so, se) = match (child.stdout.take(), child.stderr.take()) {
        (Some(a), Some(b)) => (a, b),
        _ => return Err(format!("{what}: missing piped streams")),
    };
    // P5-FX-027: two independent buffers, one per stream. The old code pumped
    // both into ONE shared buffer, so stdout and stderr interleaved there — an
    // `eprintln!` marker was caught only when its stderr chunk happened to
    // start a line in the merged bytes. Kept separate, each stream's lines are
    // intact, so a marker on stderr always starts a line and the scan sees it.
    let out_buf = Arc::new(Mutex::new(Vec::new()));
    let err_buf = Arc::new(Mutex::new(Vec::new()));
    let t_out = {
        let b = Arc::clone(&out_buf);
        thread::spawn(move || pump(so, b, true))
    };
    let t_err = {
        let b = Arc::clone(&err_buf);
        thread::spawn(move || pump(se, b, false))
    };
    let status = child.wait().map_err(|e| format!("{what} wait: {e}"))?;
    let _ = t_out.join();
    let _ = t_err.join();
    if !status.success() {
        return Err(format!("{what} exited {status}"));
    }
    // Scan both buffers (stdout first, then stderr).
    let mut skipped = Vec::new();
    let mut out_text = String::new();
    let mut so_text = String::new();
    if let Ok(b) = out_buf.lock() {
        so_text = String::from_utf8_lossy(&b).into_owned();
        out_text.push_str(&so_text);
        skipped.extend(scan_e2e_skips(&so_text));
    }
    if let Ok(b) = err_buf.lock() {
        let t = String::from_utf8_lossy(&b);
        out_text.push_str(&t);
        skipped.extend(scan_e2e_skips(&t));
        // P6-V42 (finding 070 item 5): one line per binary that did not
        // run everything (informational; the skip rule is below).
        for line in test_binary_summaries(&so_text, &t) {
            println!("{line}");
        }
    }
    if !skipped.is_empty() {
        return Err(format!(
            "{what}: {} live e2e test(s) skipped even with the harness up:\n{}",
            skipped.len(),
            skipped.join("\n")
        ));
    }
    Ok(out_text)
}

/// Finding 017 item 5: the tests a phase ran — the sum of the `N passed`
/// counts over every `test result:` line (a phase runs one or more test
/// binaries, each ending with its own `test result:` line).
fn count_passed(text: &str) -> usize {
    let mut total = 0usize;
    for line in text.lines() {
        let Some(rest) = line.trim_start().strip_prefix("test result:") else {
            continue;
        };
        let toks: Vec<&str> = rest.split_whitespace().collect();
        // Shape: "ok. 42 passed; 0 failed; ..." — the number sits
        // immediately before the `passed` token, which always carries
        // its trailing semicolon (`passed;`); strip it before matching.
        let Some(pos) = toks
            .iter()
            .position(|&t| t.strip_suffix(';') == Some("passed"))
        else {
            continue;
        };
        // `pos > 0` via `checked_sub`: a summary never starts with a count.
        let Some(n) = pos
            .checked_sub(1)
            .and_then(|i| toks[i].parse::<usize>().ok())
        else {
            continue;
        };
        total += n;
    }
    total
}

/// P6-E3: the crates G1 keeps fully serial — every test binary of the crate
/// (unit, `it`, live/keep) runs under `--test-threads=1 --nocapture`, the
/// pre-P6-E3 shape. A crate lands here when its P6-E1 commit record shows
/// its `it` binary failing with default threads:
///
/// - rl-core — 61 failures: "core is already started" slot races in the
///   nine Core-starting modules (P6-E1c); its unit tests start the
///   process-wide Core slot too (P5-A3-F1).
/// - rl-gui — 9 failures: the Core-starting `it` tests collide on the
///   process-wide Core slot under parallelism (P6-E1b).
/// - rl-spv — 3 failures: deadline/stop-flag asserts that pass in a solo
///   re-run (P6-E1a).
const SERIAL_CRATES: &[&str] = &["rl-core", "rl-gui", "rl-spv"];

/// P6-E3: the integration-test target names a `cargo test -p <c> --no-run`
/// run reports for one crate: its `Executable tests/<path>` lines (`tests/`
/// is where every integration binary lives; `src/` unit-test lines are
/// ignored — they run in the parallel unit phase). A `tests/it/main.rs`
/// module dir lists its dir name (`it`); a plain file lists its stem.
fn executable_test_targets(listing: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in listing.lines() {
        let Some(rest) = line.trim().strip_prefix("Executable ") else {
            continue;
        };
        let path = rest.split_whitespace().next().unwrap_or_default();
        let Some(rel) = path.strip_prefix("tests/") else {
            continue;
        };
        if rel.ends_with("/main.rs") {
            names.push(rel.trim_end_matches("/main.rs").to_string());
        } else if let Some(stem) = rel.strip_suffix(".rs") {
            names.push(stem.to_string());
        }
    }
    names.sort();
    names.dedup();
    names
}

/// One planned `cargo` invocation of G1's `tests` step (P6-E3): the full
/// args (serial phases already carry `-- --test-threads=1 --nocapture`) and
/// a label for the gate log.
struct G1Phase {
    label: String,
    args: Vec<String>,
}

/// P6-E3: the ordered plan behind G1's `tests` step (pure —
/// `live_workspace_tests` feeds each phase to `cargo_test_result`).
///
/// `members`: workspace member package names, any order (the plan sorts
/// them). `targets`: crate → integration-test target names from the
/// `--no-run` listings (non-serial crates; a serial crate runs all its
/// targets, so it needs no entry). `serial`: `SERIAL_CRATES`.
///
/// The phases, in order:
/// 1. every non-serial crate's unit tests (`--lib --bins`), default
///    threads — the serial crates' units stay in their serial phase;
/// 2. the `it` binary of every non-serial crate that has one, default
///    threads (only crates whose P6-E1 record shows green default-thread
///    runs reach this phase — the rest are in `serial`);
/// 3. one serial phase per member, alphabetical (the old single
///    `--workspace` order): a serial crate runs its whole suite, a
///    non-serial crate runs its non-`it` integration targets (the live /
///    keep / self-rerunning binaries — one regtest harness, so never
///    concurrent), a member with neither gets no phase.
///
/// The order carries the harness hand-offs: the gate's `regtest up` feeds
/// rl-cli's e2e bins first (they never manage the harness themselves — no
/// env json means a skip marker, which fails G1), and rl-p2p's
/// `wire_effect` (alphabetically last of its targets) restarts the env and
/// leaves it up for rl-spv's live bins that follow (the pre-P6-E3
/// hand-off, kept).
fn g1_test_phases(
    members: &[&str],
    targets: &BTreeMap<String, Vec<String>>,
    serial: &[&str],
) -> Vec<G1Phase> {
    let mut members: Vec<&str> = members.to_vec();
    members.sort_unstable();
    let mut phases: Vec<G1Phase> = Vec::new();

    // 1 — unit tests, default threads. Only serial crates that ARE members
    // are excluded: a scratch workspace missing them (the Fable-027
    // fixture) must not get dead `--exclude` flags.
    let mut a: Vec<String> = vec!["test".into(), "--workspace".into()];
    for m in &members {
        if serial.contains(m) {
            a.push("--exclude".into());
            a.push((*m).to_string());
        }
    }
    a.push("--lib".into());
    a.push("--bins".into());
    phases.push(G1Phase {
        label: "unit (default threads)".into(),
        args: a,
    });

    // 2 — the parallel crates' `it` binaries, default threads.
    let it_members: Vec<&str> = members
        .iter()
        .filter(|m| !serial.contains(m))
        .filter(|m| {
            targets
                .get(**m)
                .is_some_and(|t| t.iter().any(|n| n == "it"))
        })
        .copied()
        .collect();
    if !it_members.is_empty() {
        let mut a: Vec<String> = vec!["test".into()];
        for m in &it_members {
            a.push("-p".into());
            a.push((*m).to_string());
        }
        a.push("--test".into());
        a.push("it".into());
        let what = it_members.join(", ");
        phases.push(G1Phase {
            label: format!("it {what} (default threads)"),
            args: a,
        });
    }

    // 3 — serial phases, one per member, alphabetical.
    for m in &members {
        if serial.contains(m) {
            phases.push(G1Phase {
                label: format!("{m} (serial)"),
                args: vec![
                    "test".into(),
                    "-p".into(),
                    (*m).to_string(),
                    "--".into(),
                    "--test-threads=1".into(),
                    "--nocapture".into(),
                ],
            });
            continue;
        }
        let Some(list) = targets.get(*m) else {
            continue;
        };
        let live: Vec<&String> = list.iter().filter(|t| t.as_str() != "it").collect();
        if live.is_empty() {
            continue;
        }
        let mut a: Vec<String> = vec!["test".into(), "-p".into(), (*m).to_string()];
        for t in &live {
            a.push("--test".into());
            a.push((*t).clone());
        }
        a.push("--".into());
        a.push("--test-threads=1".into());
        a.push("--nocapture".into());
        let what = live
            .iter()
            .map(|t| t.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        phases.push(G1Phase {
            label: format!("{m} live [{what}] (serial)"),
            args: a,
        });
    }
    phases
}

/// P6-E3: run `cargo test -p <member> --no-run` (both streams teed live, as
/// every other gate output) and return the combined listing — its
/// `Executable` lines identify the crate's test targets (`executable_test_
/// targets` parses it).
fn cargo_test_listing(root: &Path, member: &str) -> Result<String, String> {
    let mut child = Command::new("cargo")
        .current_dir(root)
        .args(["test", "-p", member, "--no-run"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    let (so, se) = match (child.stdout.take(), child.stderr.take()) {
        (Some(a), Some(b)) => (a, b),
        _ => {
            return Err(format!(
                "cargo test -p {member} --no-run: missing piped streams"
            ));
        }
    };
    let out_buf = Arc::new(Mutex::new(Vec::new()));
    let err_buf = Arc::new(Mutex::new(Vec::new()));
    let t_out = {
        let b = Arc::clone(&out_buf);
        thread::spawn(move || pump(so, b, true))
    };
    let t_err = {
        let b = Arc::clone(&err_buf);
        thread::spawn(move || pump(se, b, false))
    };
    let status = child
        .wait()
        .map_err(|e| format!("cargo test -p {member} --no-run wait: {e}"))?;
    let _ = t_out.join();
    let _ = t_err.join();
    if !status.success() {
        return Err(format!("cargo test -p {member} --no-run exited {status}"));
    }
    let mut listing = String::new();
    if let Ok(b) = out_buf.lock() {
        listing.push_str(&String::from_utf8_lossy(&b));
    }
    if let Ok(b) = err_buf.lock() {
        listing.push_str(&String::from_utf8_lossy(&b));
    }
    Ok(listing)
}

/// P6-E3: the G1 `tests` step against the live harness (the gate brings it
/// up before this step and takes it down after, even on failure).
///
/// Pre-P6-E3 this was one `cargo test --workspace -- --test-threads=1
/// --nocapture` — every test serial. The serial shape is still right for
/// the live suites (one regtest harness, and the hand-offs between them)
/// and for the crates whose tests carry process-wide state
/// (`SERIAL_CRATES`); everything else now runs with default threads
/// (`g1_test_phases`). Each phase is judged by `cargo_test_result`: exit
/// status plus the shared E2E-SKIP scan of both streams, so a skipping live
/// e2e fails the step exactly as before. `--nocapture` stays on every
/// phase that runs a live or keep binary — that is where the scan sees
/// test output; the parallel phases run no live tests, so cargo's stdout
/// capture swallows nothing the scan needs.
fn live_workspace_tests(root: &Path) -> Result<(), String> {
    let members = checks::workspace_members()?;
    // Package names (workspace members are paths like `crates/rl-cli`).
    let names: Vec<String> = members
        .iter()
        .map(|m| m.strip_prefix("crates/").unwrap_or(m).to_string())
        .collect();
    // Discover the integration targets of the parallel crates only: a
    // serial crate runs all its targets, so it needs no discovery.
    let mut targets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for m in &names {
        if !SERIAL_CRATES.contains(&m.as_str()) {
            let listing = cargo_test_listing(root, m)?;
            let t = executable_test_targets(&listing);
            eprintln!("    {m}: integration targets [{}]", t.join(", "));
            targets.insert(m.clone(), t);
        }
    }
    let member_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let phases = g1_test_phases(&member_refs, &targets, SERIAL_CRATES);
    for (i, p) in phases.iter().enumerate() {
        println!(
            "    phase {}/{}: cargo {}",
            i + 1,
            phases.len(),
            p.args.join(" ")
        );
        let t0 = Instant::now();
        let child = Command::new("cargo")
            .current_dir(root)
            .args(&p.args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to run cargo: {e}"))?;
        let out = cargo_test_result(
            child,
            &format!("G1 tests phase {}/{} ({})", i + 1, phases.len(), p.label),
        )?;
        // Finding 017 item 5: one line per phase with the test count and
        // duration — which phase ate the wall time was invisible before.
        println!(
            "    phase {}/{} done: {} test(s) in {:.1}s",
            i + 1,
            phases.len(),
            count_passed(&out),
            t0.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

/// P6-E2: the xtask card's `tests` step — `cargo test -p xtask --
/// --test-threads=1 --nocapture` (the G1 tests-step shape, scoped to one
/// crate), with both streams teed live into the gate output and collected.
/// xtask has no live tests, so an `E2E-SKIP:` marker reaching its own test
/// output is a leak (a fixture or test printing the marker without a live
/// run — the P5-T1-F1 shape) and fails G0. The shared G1 scanner does the
/// matching (P6-E2: reuse it, don't write a second one).
fn xtask_card_tests(root: &Path) -> Result<(), String> {
    let mut child = Command::new("cargo")
        .current_dir(root)
        .args([
            "test",
            "-p",
            "xtask",
            "--",
            "--test-threads=1",
            "--nocapture",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    let (so, se) = match (child.stdout.take(), child.stderr.take()) {
        (Some(a), Some(b)) => (a, b),
        _ => return Err("xtask tests: missing piped streams".to_string()),
    };
    // Same separate-buffer rule as `cargo_test_result` (P5-FX-027): a
    // merged stream let a stderr marker ride mid-line and hide.
    let out_buf = Arc::new(Mutex::new(Vec::new()));
    let err_buf = Arc::new(Mutex::new(Vec::new()));
    let t_out = {
        let b = Arc::clone(&out_buf);
        thread::spawn(move || pump(so, b, true))
    };
    let t_err = {
        let b = Arc::clone(&err_buf);
        thread::spawn(move || pump(se, b, false))
    };
    let status = child.wait().map_err(|e| format!("xtask tests wait: {e}"))?;
    let _ = t_out.join();
    let _ = t_err.join();
    if !status.success() {
        return Err(format!("cargo test -p xtask exited {status}"));
    }
    // Fail closed (this file's rule) on a poisoned buffer: dropping the scan
    // would let a leak through.
    let out = {
        let b = out_buf
            .lock()
            .map_err(|e| format!("xtask tests: stdout buffer poisoned: {e}"))?;
        String::from_utf8_lossy(&b).into_owned()
    };
    let err = {
        let b = err_buf
            .lock()
            .map_err(|e| format!("xtask tests: stderr buffer poisoned: {e}"))?;
        String::from_utf8_lossy(&b).into_owned()
    };
    xtask_tests_skip_decision("cargo test -p xtask", &out, &err)
}

/// P6-E2: the decision behind the xtask card's `tests` step, on its captured
/// output. xtask has no live tests, so an `E2E-SKIP:` marker anywhere in its
/// own test output is a leak and fails G0; a clean run passes. The two
/// streams are scanned separately (P5-FX-027: a merged stream hides a marker
/// mid-line) with the shared G1 line-start scanner (`scan_e2e_skips`), and
/// the failure lists the offending lines.
fn xtask_tests_skip_decision(what: &str, stdout: &str, stderr: &str) -> Result<(), String> {
    let mut skipped = scan_e2e_skips(stdout);
    skipped.extend(scan_e2e_skips(stderr));
    if skipped.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{what}: {} E2E-SKIP marker line(s) in xtask's own test output — xtask \
         has no live tests, so every marker is a leak:\n{}",
        skipped.len(),
        skipped.join("\n")
    ))
}

/// P6-E7: the card gate's final line for a crate card — the count of live
/// tests that skipped (no harness up) rides on it, so the skip is visible
/// on the last line a reader sees: `G0 PASS (rl-cli @ P6-E7; live tests
/// skipped: 4)`.
fn g0_pass_line(crate_name: &str, card: &str, skipped: usize) -> String {
    format!("G0 PASS ({crate_name} @ {card}; live tests skipped: {skipped})")
}

/// P6-E7: the decision behind a non-xtask card's `tests` step, on its
/// captured output. A live test that skipped (no harness up) never fails
/// G0 — G1 already fails on any skip — but every `E2E-SKIP:` marker line is
/// returned so the step can show it. The two streams are scanned separately
/// (P5-FX-027: a merged stream hides a marker mid-line) with the shared G1
/// line-start scanner (`scan_e2e_skips`).
fn crate_tests_skip_decision(stdout: &str, stderr: &str) -> Vec<String> {
    let mut skipped = scan_e2e_skips(stdout);
    skipped.extend(scan_e2e_skips(stderr));
    skipped
}

/// P6-V42 (finding 070 item 5): the env json the card gate's `tests` step
/// hands its live tests as `RL_REGTEST_ENV`, which is also the "harness is
/// up" signal `live_skip_decision` reads: the operator's own non-empty
/// `RL_REGTEST_ENV` when set, else the harness default
/// (`tools/regtest/regtest-env.json`) when `cargo xtask regtest up` wrote
/// it. `None` means no harness: a local G0 without regtest still runs.
fn harness_env_for_tests(var: Option<String>, default_json: &Path) -> Option<String> {
    if let Some(v) = var.filter(|v| !v.is_empty()) {
        return Some(v);
    }
    default_json
        .is_file()
        .then(|| default_json.display().to_string())
}

/// P6-V42 (finding 070 item 5): the card gate's live-skip rule. With the
/// harness up (`regtest_env`: the `RL_REGTEST_ENV` the step handed its
/// tests), a live test that still returned early did not run, so the step
/// fails, as G1's does. With no harness the skips are only shown: the
/// step prints each marker line and its binary's summary either way.
fn live_skip_decision(regtest_env: Option<&str>, skipped: &[String]) -> Result<(), String> {
    match regtest_env {
        Some(env) if !skipped.is_empty() => Err(format!(
            "{} live test(s) returned early with the harness up (RL_REGTEST_ENV={env}):\n{}",
            skipped.len(),
            skipped.join("\n")
        )),
        _ => Ok(()),
    }
}

/// P6-V42 (finding 070 item 5): the marker a test prints, past libtest's
/// capture, for a manual part it left off (`NOT-RUN: <test>: <reason>`:
/// an opt-in capture, a probe child reached without its variable). Never
/// a gate failure; `test_binary_summaries` reports it beside the
/// `E2E-SKIP:` early returns.
const NOT_RUN_MARKER: &str = "NOT-RUN:";

/// The `NOT-RUN: …` portion of `line`, in the two positions
/// `skip_marker_in_line` accepts (line start, or after libtest's
/// `test <name> ... ` prefix).
fn not_run_marker_in_line(line: &str) -> Option<&str> {
    let line = line.trim();
    if line.starts_with(NOT_RUN_MARKER) {
        return Some(line);
    }
    strip_libtest_prefix(line).filter(|after| after.starts_with(NOT_RUN_MARKER))
}

/// A cargo `Running <target> (<binary>)` or `Doc-tests <crate>` header
/// line (stderr) naming the test binary that runs next, or `None`. A
/// `cargo run` echo (a backticked command line, from a test that spawns
/// cargo) and a test's own "Running …" text are not headers: the binary
/// path in parentheses must sit under a `deps` dir.
fn cargo_test_binary_header(line: &str) -> Option<String> {
    let t = line.trim();
    if let Some(rest) = t.strip_prefix("Running ") {
        let (name, bin) = rest.rsplit_once(" (")?;
        let bin = bin.strip_suffix(')')?;
        if name.starts_with('`') || !bin.contains("deps") {
            return None;
        }
        return Some(name.to_string());
    }
    let krate = t.strip_prefix("Doc-tests ")?;
    (!krate.is_empty() && !krate.contains(' ')).then(|| format!("doc-tests {krate}"))
}

/// The count before `<word>` in a libtest `test result:` line's tail
/// (`ok. 3 passed; 0 failed; 2 ignored; …`), 0 if absent.
fn result_count(result: &str, word: &str) -> usize {
    let toks: Vec<&str> = result.split_whitespace().collect();
    toks.iter()
        .position(|t| t.trim_end_matches(';') == word)
        .and_then(|p| p.checked_sub(1))
        .and_then(|i| toks[i].parse().ok())
        .unwrap_or(0)
}

/// P6-V42 (finding 070 item 5): one summary line per test binary that did
/// not run everything: the tests it ran, how many of them returned early
/// (`E2E-SKIP:`) or left a manual part off (`NOT-RUN:`), how many libtest
/// ignored, and every marker line with its reason (`E2E-SKIP:` first, then
/// `NOT-RUN:`). A binary with no marker and nothing ignored gets no line.
///
/// Where the parts come from: cargo prints each binary's header on stderr
/// just before it runs the binary, and runs one binary at a time; libtest
/// prints exactly one `test result:` line per binary on stdout. So the
/// i-th header pairs with the i-th result line; a marker on stderr belongs
/// to the header above it, a marker on stdout to the next result line.
/// When the two counts differ (a binary died before its result line) the
/// counts are dropped and each binary's markers are still listed.
/// Informational: the step's decision is `live_skip_decision`.
fn test_binary_summaries(stdout: &str, stderr: &str) -> Vec<String> {
    let marker = |line: &str| -> Option<String> {
        skip_marker_in_line(line)
            .or_else(|| not_run_marker_in_line(line))
            .map(str::to_string)
    };
    let mut bins: Vec<(String, Vec<String>)> = Vec::new();
    let mut orphans: Vec<String> = Vec::new();
    for line in stderr.lines() {
        if let Some(name) = cargo_test_binary_header(line) {
            bins.push((name, Vec::new()));
        } else if let Some(m) = marker(line) {
            match bins.last_mut() {
                Some((_, markers)) => markers.push(m),
                None => orphans.push(m),
            }
        }
    }
    let mut results: Vec<(String, Vec<String>)> = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for line in stdout.lines() {
        if let Some(m) = marker(line) {
            pending.push(m);
        } else if let Some(rest) = line.trim_start().strip_prefix("test result:") {
            results.push((rest.trim().to_string(), std::mem::take(&mut pending)));
        }
    }
    let early = |ms: &[String]| ms.iter().filter(|m| m.starts_with(E2E_SKIP_MARKER)).count();
    let not_run = |ms: &[String]| ms.iter().filter(|m| m.starts_with(NOT_RUN_MARKER)).count();
    let reasons = |ms: &[String]| {
        if ms.is_empty() {
            String::new()
        } else {
            format!(" — {}", ms.join(" | "))
        }
    };
    let mut lines = Vec::new();
    if results.len() == bins.len() {
        for ((name, mut markers), (result, out_markers)) in bins.into_iter().zip(results) {
            markers.extend(out_markers);
            let ignored = result_count(&result, "ignored");
            if markers.is_empty() && ignored == 0 {
                continue;
            }
            markers.sort_by_key(|m| !m.starts_with(E2E_SKIP_MARKER));
            let ran = result_count(&result, "passed") + result_count(&result, "failed");
            lines.push(format!(
                "test binary {name}: {ran} ran ({} returned early, {} manual part(s) not run), {ignored} ignored{}",
                early(&markers),
                not_run(&markers),
                reasons(&markers)
            ));
        }
    } else {
        lines.push(format!(
            "test binary summary: {} binary header(s) vs {} `test result:` line(s) — counts omitted",
            bins.len(),
            results.len()
        ));
        for (name, mut markers) in bins {
            if markers.is_empty() {
                continue;
            }
            markers.sort_by_key(|m| !m.starts_with(E2E_SKIP_MARKER));
            lines.push(format!(
                "test binary {name}: {} returned early, {} manual part(s) not run{}",
                early(&markers),
                not_run(&markers),
                reasons(&markers)
            ));
        }
    }
    if !orphans.is_empty() {
        lines.push(format!(
            "test binary (unnamed): {} returned early, {} manual part(s) not run{}",
            early(&orphans),
            not_run(&orphans),
            reasons(&orphans)
        ));
    }
    lines
}

/// P6-E7: the card gate's `tests` step for every crate except xtask —
/// `cargo test -p <crate> -- --test-threads=1 --nocapture` (the G1 tests-
/// step shape, scoped to one crate). `--nocapture` keeps a passing live
/// test's `E2E-SKIP:` line out of libtest's swallowed output (P6-F005: rl-
/// cli's G0 passed all four e2e binaries in 0 s and the log showed
/// nothing). Both streams are teed live into the gate output (the existing
/// `pump`) and scanned; a skip never fails G0 — the step shows each marker
/// line and ends with `live tests skipped: N` (0 when none) — and returns N
/// so the gate's final line can carry the count. xtask keeps its own path
/// (`xtask_card_tests`), which still fails on a marker.
fn crate_card_tests(root: &Path, c: &str) -> Result<usize, String> {
    // P6-V42 (finding 070 item 5): with the harness up, the tests get its
    // env json as RL_REGTEST_ENV and a live early return fails the step.
    let regtest_env = harness_env_for_tests(
        std::env::var("RL_REGTEST_ENV").ok(),
        &root.join("tools").join("regtest").join("regtest-env.json"),
    );
    match &regtest_env {
        Some(env) => {
            println!("harness up (RL_REGTEST_ENV={env}): a live early return fails this step")
        }
        None => println!("no harness: live early returns are shown, not failed"),
    }
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["test", "-p", c, "--", "--test-threads=1", "--nocapture"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(env) = &regtest_env {
        cmd.env("RL_REGTEST_ENV", env);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    let (so, se) = match (child.stdout.take(), child.stderr.take()) {
        (Some(a), Some(b)) => (a, b),
        _ => return Err(format!("{c} tests: missing piped streams")),
    };
    // Same separate-buffer rule as `cargo_test_result` (P5-FX-027): a
    // merged stream let a stderr marker ride mid-line and hide.
    let out_buf = Arc::new(Mutex::new(Vec::new()));
    let err_buf = Arc::new(Mutex::new(Vec::new()));
    let t_out = {
        let b = Arc::clone(&out_buf);
        thread::spawn(move || pump(so, b, true))
    };
    let t_err = {
        let b = Arc::clone(&err_buf);
        thread::spawn(move || pump(se, b, false))
    };
    let status = child.wait().map_err(|e| format!("{c} tests wait: {e}"))?;
    let _ = t_out.join();
    let _ = t_err.join();
    if !status.success() {
        return Err(format!("cargo test -p {c} exited {status}"));
    }
    // Fail closed (this file's rule) on a poisoned buffer: dropping the scan
    // would lose markers.
    let out = {
        let b = out_buf
            .lock()
            .map_err(|e| format!("{c} tests: stdout buffer poisoned: {e}"))?;
        String::from_utf8_lossy(&b).into_owned()
    };
    let err = {
        let b = err_buf
            .lock()
            .map_err(|e| format!("{c} tests: stderr buffer poisoned: {e}"))?;
        String::from_utf8_lossy(&b).into_owned()
    };
    let skipped = crate_tests_skip_decision(&out, &err);
    for line in &skipped {
        println!("{line}");
    }
    for line in test_binary_summaries(&out, &err) {
        println!("{line}");
    }
    println!("live tests skipped: {}", skipped.len());
    live_skip_decision(regtest_env.as_deref(), &skipped)?;
    Ok(skipped.len())
}

pub fn workspace_gate() -> Result<(), String> {
    let root = checks::repo_root_alias()?;
    let members = checks::workspace_members()?;
    println!("G1 workspace gate (PLAN §9.5) — {} members", members.len());
    step("fmt", || cargo(&root, &["fmt", "--check"]))?;
    step("clippy -D warnings", || {
        cargo(
            &root,
            &[
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        )
    })?;
    // P5-T1: G1's tests run against a LIVE harness — a skipped live e2e
    // test is a red gate, never a silent pass (PLAN §9.5). `up` tears any
    // stale env down first, so every crate starts from the same fresh
    // cluster; in the serial phases rl-core's send e2e and rl-p2p's
    // wire_effect restart the env themselves and leave it up again for the
    // rl-spv live bins that follow.
    step("regtest up (live e2e)", || {
        dispatch::regtest(&["up".to_string()])
    })?;
    // P6-E3: the step itself now runs in phases (`live_workspace_tests` /
    // `g1_test_phases`): unit tests and the parallel crates' `it` binaries
    // with default threads; the live suites and `SERIAL_CRATES` serially,
    // in the old workspace order, with `--nocapture` where the E2E-SKIP
    // scan sees their output.
    let tests_res = step("tests", || live_workspace_tests(&root));
    // Down after the tests in every outcome: a red gate must not leave a
    // five-node env running for the next card (the HarnessDown rule,
    // P4-A2-F2).
    let down_res = step("regtest down", || dispatch::regtest(&["down".to_string()]));
    match (tests_res, down_res) {
        (Ok(()), Ok(())) => {}
        (Err(e), Ok(())) => return Err(e),
        (Ok(()), Err(e)) => return Err(e),
        (Err(e1), Err(e2)) => return Err(format!("{e1}; also regtest down failed: {e2}")),
    }
    step("doc -D warnings", || {
        let st = Command::new("cargo")
            .current_dir(&root)
            .env("RUSTDOCFLAGS", "-D warnings")
            .args(["doc", "--workspace", "--no-deps"])
            .status()
            .map_err(|e| format!("failed to run cargo doc: {e}"))?;
        if !st.success() {
            return Err("cargo doc failed".into());
        }
        Ok(())
    })?;
    step("cargo deny", || {
        let st = Command::new("cargo-deny")
            .current_dir(&root)
            .arg("check")
            .status()
            .map_err(|e| format!("cargo-deny not found (cargo install cargo-deny): {e}"))?;
        if !st.success() {
            return Err("cargo deny check failed".into());
        }
        Ok(())
    })?;
    step("deps-check", checks::deps_check)?;
    step("unsafe-check", checks::unsafe_check)?;
    step("amount literals", checks::amount_literals_check)?;
    // P6-X163: the embedded Rust-side table and the .po files agree.
    step("i18n table", checks::i18n_table_check)?;
    step("vector suite", checks::vectors_check)?;
    // P6-V38 (finding 070 item 4): no "not wired yet" skip any more — a
    // missing tools/regtest/rl_env.py fails this step (dispatch::regtest).
    step("regtest E2E suite", || {
        dispatch::regtest(&["e2e".to_string()])
    })?;
    step("rl-cli e2e (live harness)", || cli_e2e_regtest(&root))?;
    println!("G1 PASS");
    Ok(())
}

/// P3-B4-5: run `rl-cli`'s live regtest E2E (`crates/rl-cli/tests/
/// e2e_regtest.rs`) on a FRESH harness. `RL_REGTEST_ENV` names the env
/// json so the test runs; without a live harness it SKIPs.
///
/// P4-G (11-06): the env the earlier steps left running is not clean. A
/// `tests`-step test had the faucet send a future (type 7), so the faucet
/// wallet held that tx's change. Core's coin selection picked it before it
/// matured, and consensus refused scenario 1's fund tx (Core tx_verify.cpp
/// `validateFutureCoin`: bad-txns-premature-spend-of-future), so its IS lock
/// never came. `regtest up` tears any env down first, and a fresh faucet
/// wallet holds no such coin.
fn cli_e2e_regtest(root: &Path) -> Result<(), String> {
    dispatch::regtest(&["up".to_string()])?;
    let env_json = root.join("tools/regtest/regtest-env.json");
    // P5-T1-F1 (P5-T1-R note N1): `--nocapture` + piped streams so the run's
    // output is collected (teed live) and scanned for E2E-SKIP markers like
    // the `tests` step — a marker means e2e_regtest skipped, which must fail
    // the gate even though the test binary exits 0.
    let child = Command::new("cargo")
        .current_dir(root)
        .env("RL_REGTEST_ENV", &env_json)
        .args([
            "test",
            "-p",
            "rl-cli",
            "--test",
            "e2e_regtest",
            "--",
            "--nocapture",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run cargo test: {e}"))?;
    let tests_res = cargo_test_result(child, "rl-cli e2e_regtest");
    // Down in EVERY outcome — the same HarnessDown rule as the `tests` step:
    // a red step must not leave a five-node env running for the next card,
    // and a green one must not leave it running at all (N1).
    let down_res = dispatch::regtest(&["down".to_string()]);
    match (tests_res, down_res) {
        (Ok(_), Ok(())) => Ok(()),
        (Err(e), Ok(())) => Err(e),
        (Ok(_), Err(e)) => Err(e),
        (Err(e1), Err(e2)) => Err(format!("{e1}; also regtest down failed: {e2}")),
    }
}

/// P5-T1-F1: run G1's final step — `rl-cli e2e (live harness)` — on its own.
/// The gate_enforcement fixture drives it in a scratch workspace (stubbed
/// `rl_env.py`) to pin that a marker in its output fails the gate and the
/// harness is taken down in every outcome, without running the whole
/// workspace gate.
fn cli_e2e_step() -> Result<(), String> {
    let root = checks::repo_root_alias()?;
    step("rl-cli e2e (live harness)", || cli_e2e_regtest(&root))
}

/// P5-FX-027: run G1's `tests` step on its own. P6-E3's phased shape
/// (`g1_test_phases`) replaces the former single workspace-wide
/// `cargo test --workspace -- --test-threads=1 --nocapture`; the Fable-027
/// marker rules (a println! marker after libtest's serial prefix fails the
/// step, an `[xtask child] ` echo does not) are unchanged, because every
/// phase is still judged by `cargo_test_result`. The gate_enforcement
/// fixture drives it in a scratch workspace to pin that behaviour without
/// running the whole workspace gate (and without a harness — the fixture's
/// marker is a pure print, so no regtest env is needed).
fn ws_tests_step() -> Result<(), String> {
    let root = checks::repo_root_alias()?;
    step("tests", || live_workspace_tests(&root))
}

// ---------------------------------------------------------------------------
// G2 — phase

/// One suite slot in a phase profile: the script name plus the env vars set
/// for that run only (PLAN §9.5; P3-B5-2 splits phase 2/3 so the spend run
/// gets `RL_ALLOW_MAINNET_SPEND=1` and nothing else does).
#[derive(Debug, Clone, Copy)]
struct PhaseSuite {
    name: &'static str,
    env: &'static [(&'static str, &'static str)],
}

/// G2 phase profiles (PLAN §9.5, §11): which suites each phase runs and what
/// environment each suite gets. Pure, so unit tests pin it (P3-B5-2): phase 2
/// keeps its three suites, phase 3 adds mainnet-spend with
/// RL_ALLOW_MAINNET_SPEND scoped to that run only, phase 4+ adds
/// upstream-watch, and phase 5 (P5-T3) is phase 4 plus `ui-shots`.
fn phase_profile(phase: u32) -> Vec<PhaseSuite> {
    const SPEND: &[(&str, &str)] = &[("RL_ALLOW_MAINNET_SPEND", "1")];
    match phase {
        0 => Vec::new(),
        1 => vec![PhaseSuite {
            name: "fuzz-smoke",
            env: &[],
        }],
        2 => vec![
            PhaseSuite {
                name: "fuzz-smoke",
                env: &[],
            },
            PhaseSuite {
                name: "mainnet-ro",
                env: &[],
            },
            PhaseSuite {
                name: "bench",
                env: &[],
            },
        ],
        3 => vec![
            PhaseSuite {
                name: "fuzz-smoke",
                env: &[],
            },
            PhaseSuite {
                name: "mainnet-ro",
                env: &[],
            },
            PhaseSuite {
                name: "mainnet-spend",
                env: SPEND,
            },
            PhaseSuite {
                name: "bench",
                env: &[],
            },
        ],
        4 => phase_four_suites(SPEND),
        5 => {
            // P5-T3 decision 1: phase 5 = phase 4's suites + `ui-shots`
            // (all screens; a render failure fails the gate). The report's
            // "Screenshots (P5+)" section picks up the manifest afterwards.
            let mut suites = phase_four_suites(SPEND);
            suites.push(PhaseSuite {
                name: "ui-shots",
                env: &[],
            });
            suites
        }
        _ => phase_four_suites(SPEND),
    }
}

/// The phase-4 suite list (phases 4 and 5 share it; P5-T3 appends
/// `ui-shots` for phase 5). `SPEND` is the module-level
/// `RL_ALLOW_MAINNET_SPEND` pair.
fn phase_four_suites(spend: &'static [(&'static str, &'static str)]) -> Vec<PhaseSuite> {
    vec![
        PhaseSuite {
            name: "fuzz-smoke",
            env: &[],
        },
        PhaseSuite {
            name: "mainnet-ro",
            env: &[],
        },
        PhaseSuite {
            name: "mainnet-spend",
            env: spend,
        },
        PhaseSuite {
            name: "bench",
            env: &[],
        },
        PhaseSuite {
            name: "upstream-watch",
            env: &[],
        },
    ]
}

/// The process environment as a map (non-UTF-8 values lossy), read once at
/// the phase gate's start so its refusal checks are pure functions of it.
fn env_map() -> BTreeMap<String, String> {
    std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

/// The env var through which the money suites find the rl-cli under test.
const SPEND_CLI_VAR: &str = "RL_SPEND_CLI";

/// P6-V38 (finding 070 items 1 and 3): the phase gate refuses to start
/// with any env var set that lets it pass without checking. `RL_SPEND_CLI`
/// used to swap the binary under test for whatever file it named (the gate
/// now always builds its own release rl-cli with `--locked`);
/// `RL_BENCH_LIMIT_*` raise the §2.3 limits, and `RL_BENCH_PRINT_LIMITS`
/// makes `bench --check` succeed without measuring. Set at all counts, even
/// empty. `tools/suites/mainnet-spend.sh`'s self-tests set `RL_SPEND_CLI`
/// on their own child commands, never in the gate's environment.
fn phase_preflight(env: &BTreeMap<String, String>) -> Result<(), String> {
    let set: Vec<&str> = env
        .keys()
        .map(String::as_str)
        .filter(|k| *k == SPEND_CLI_VAR || crate::bench::is_override_var(k))
        .collect();
    if set.is_empty() {
        return Ok(());
    }
    Err(format!(
        "gate phase refuses to run with {} set: the gate tests the release rl-cli \
         it builds itself (--locked) against the §2.3 bench defaults; unset it and \
         run again",
        set.join(", ")
    ))
}

fn phase_gate(
    phase: u32,
    tag: Option<String>,
    dry_run: bool,
    env: &BTreeMap<String, String>,
) -> Result<(), String> {
    println!("G2 phase gate — phase {phase} (fail closed, PLAN §9.5)");
    // Before anything runs, a dry run included: it then says that the real
    // run would refuse.
    phase_preflight(env)?;
    if dry_run {
        // P5-T3 decision 4: print the suite list and exit — no builds, no
        // suites, no report, no tag.
        println!("dry run — suites that would run:");
        for s in phase_profile(phase) {
            let env: Vec<&str> = s.env.iter().map(|(k, _)| *k).collect();
            if env.is_empty() {
                println!("  {}", s.name);
            } else {
                println!("  {} (env: {})", s.name, env.join(", "));
            }
        }
        return Ok(());
    }
    let root = checks::repo_root_alias()?;
    workspace_gate()?;

    let mut rows: Vec<(String, String)> = vec![(
        "G1 workspace (G0 all crates + deny + suites)".into(),
        "PASS".into(),
    )];

    match phase {
        0 => {
            for id in ["ADR-0001", "ADR-0002", "ADR-0003"] {
                let found = adr_present(&root, id)?;
                rows.push((
                    format!("ADR {id}"),
                    if found { "PASS" } else { "FAIL" }.into(),
                ));
                if !found {
                    return Err(format!(
                        "phase 0 profile requires docs/adr/{id}-*.md (PLAN §11 P0 profile)"
                    ));
                }
            }
        }
        1 => {
            let id = "ADR-0004";
            let found = adr_present(&root, id)?;
            rows.push((
                format!("ADR {id}"),
                if found { "PASS" } else { "FAIL" }.into(),
            ));
            if !found {
                return Err(format!(
                    "phase 1 profile requires docs/adr/{id}-*.md (PLAN §11 P1 profile)"
                ));
            }
        }
        // Phases 2+ need no extra ADR: their suites (below) fail closed on
        // missing wiring (PLAN §9.5).
        _ => {}
    }
    // Suites that shell out to rl-cli (mainnet-spend) locate it through
    // RL_SPEND_CLI, always the release binary built right here (P3's first
    // gate failed on "rl-cli not on PATH"; P6-V38 dropped the old "an
    // exported RL_SPEND_CLI wins" path, which `phase_preflight` now refuses).
    // `--locked` (P6-F008): it builds from the committed Cargo.lock exactly.
    // `bench` builds rl-cli itself and needs no env; `upstream-watch` shells
    // out to git (PLAN Appendix D) and needs none either.
    step("build rl-cli (release)", || {
        cargo(&root, &["build", "--release", "--locked", "-p", "rl-cli"])
    })?;
    let spend_cli = spend_cli_env(&crate::target_dir(&root)?);
    run_suites(&phase_profile(phase), &[spend_cli], env, &mut rows)?;

    let tag_name = tag.clone().unwrap_or_else(|| format!("phase-{phase}"));
    let report = report_file_name(phase, tag.as_deref());
    let screenshots = screenshots_section(&root, &crate::target_dir(&root)?)?;
    let body = phase_report_body(phase, &today_iso()?, &rows, &screenshots);
    publish_phase_report(&root.join("reports"), &report, &body, || {
        tag_phase(&root, &tag_name)
    })?;
    println!("G2 PASS (phase {phase}) — report written ({report}), tag {tag_name} created");
    Ok(())
}

/// The `RL_SPEND_CLI` pair the phase suites receive: the release binary the
/// gate just built at `<build dir>/release/rl-cli` (the cargo build dir,
/// `target/` by default).
fn spend_cli_env(target: &Path) -> (String, String) {
    let value = target.join("release").join("rl-cli").display().to_string();
    (SPEND_CLI_VAR.to_string(), value)
}

/// The phase report's `bench` row: the result plus the limits the run
/// measured against (P6-V38, finding 070 item 3).
fn bench_row(limits: &crate::bench::Limits) -> String {
    format!("PASS (limits: {})", crate::bench::limits_summary(limits))
}

/// Report filename for a phase gate: `PHASE_<n>_REPORT.md` without `--tag`,
/// or `PHASE_<name>_REPORT.md` with it (dots and dashes become `_`, so the
/// name is a safe file stem).
fn report_file_name(phase: u32, tag: Option<&str>) -> String {
    match tag {
        Some(name) => format!("PHASE_{}_REPORT.md", name.replace(['.', '-'], "_")),
        None => format!("PHASE_{phase}_REPORT.md"),
    }
}

fn run_suites(
    suites: &[PhaseSuite],
    extra_env: &[(String, String)],
    gate_env: &BTreeMap<String, String>,
    rows: &mut Vec<(String, String)>,
) -> Result<(), String> {
    for s in suites {
        let mut env: Vec<(String, String)> = s
            .env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        // Gate-provided vars (e.g. RL_SPEND_CLI) join the suite's own env;
        // the key sets are disjoint (RL_SPEND_CLI vs RL_ALLOW_MAINNET_SPEND).
        env.extend(extra_env.iter().cloned());
        let r: Result<String, String> = match s.name {
            // P6-V38: the gate's own bench entry measures against the §2.3
            // defaults and errors on any override (never the print-only
            // hook); the row names the limits it used.
            "bench" => crate::bench::check_for_gate(gate_env).map(|l| bench_row(&l)),
            // `ui-shots` (P5-T2): render every screen headless; a render
            // failure exits non-zero and fails the gate (P5-T3 decision 1).
            "ui-shots" => dispatch::ui_shots(&[]).map(|()| "PASS".into()),
            // `upstream-watch` (PLAN Appendix D, P4-G-F8) returns its own
            // report row: `PASS (0 ...)` or `PASS (FLAG: <k> ...)` — the
            // gate goes on either way; the report flags the change.
            "upstream-watch" => dispatch::upstream_watch(),
            other => dispatch::suite_env(&[other.to_string()], &env).map(|()| "PASS".into()),
        };
        match r {
            Ok(row) => rows.push((s.name.to_string(), row)),
            Err(e) => {
                rows.push((s.name.to_string(), "FAIL".into()));
                return Err(format!("suite {}: {e}", s.name));
            }
        }
    }
    Ok(())
}

fn adr_present(root: &Path, id: &str) -> Result<bool, String> {
    let dir = root.join("docs").join("adr");
    if !dir.is_dir() {
        return Ok(false);
    }
    for e in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
        let e = e.map_err(|e| e.to_string())?;
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with(id) && name.ends_with(".md") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn today_iso() -> Result<String, String> {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?;
    let days = secs.as_secs() / 86400;
    // Hinnant civil_from_days.
    let z = days as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    Ok(format!("{y:04}-{m:02}-{d:02}"))
}

/// The phase report's text. Pure, so a test pins it. Rows whose result
/// starts with `SKIPPED` are listed at the top, above the result line
/// (P6-V38, finding 070 item 4). `screenshots` is the "Screenshots (P5+)"
/// body (P5-T3 decision 1: every PNG of the run's `ui-shots` step, copied
/// next to the report; "(none)" before P5).
fn phase_report_body(
    phase: u32,
    date: &str,
    rows: &[(String, String)],
    screenshots: &str,
) -> String {
    let mut s = format!("# Phase {phase} report — {date}\n\n");
    let skipped: Vec<String> = rows
        .iter()
        .filter(|(_, res)| res.starts_with("SKIPPED"))
        .map(|(name, res)| format!("- {name}: {res}"))
        .collect();
    if skipped.is_empty() {
        s += "## Result: GREEN\n\n";
    } else {
        s += &format!(
            "## Skipped steps ({n})\n\n{}\n\n## Result: GREEN with {n} skipped (listed above)\n\n",
            skipped.join("\n"),
            n = skipped.len()
        );
    }
    s += "| Suite | Result |\n|---|---|\n";
    for (name, res) in rows {
        s += &format!("| {name} | {res} |\n");
    }
    s += "\n## Merged cards\n\n(fill in by the integrator)\n";
    s += "\n## Open issues / blocked cards\n\n(none — phase gate is green)\n";
    s += &format!("\n## Screenshots (P5+)\n\n{screenshots}\n");
    s += "\n## What to try yourself (optional)\n\n    cargo xtask help\n";
    s
}

/// Write the phase report so that it carries its real name only once the
/// tag exists (P6-V38, finding 070 item 3b): the body goes to
/// `<file_name>.pending` first (a disk error fails before any tag), `tag`
/// runs, and only then is the file renamed. A failed tag removes the
/// pending file and returns the tag's error, so it never leaves a "passed"
/// report behind.
fn publish_phase_report(
    reports: &Path,
    file_name: &str,
    body: &str,
    tag: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    std::fs::create_dir_all(reports).map_err(|e| e.to_string())?;
    let done = reports.join(file_name);
    let pending = reports.join(format!("{file_name}.pending"));
    std::fs::write(&pending, body).map_err(|e| format!("write {}: {e}", pending.display()))?;
    if let Err(e) = tag() {
        let _ = std::fs::remove_file(&pending);
        return Err(e);
    }
    std::fs::rename(&pending, &done).map_err(|e| {
        format!(
            "tag created, but renaming {} to {} failed: {e}",
            pending.display(),
            done.display()
        )
    })
}

/// The "Screenshots (P5+)" section body (P5-T3 decision 1): lists every PNG
/// from the last `ui-shots` run (`<build dir>/ui-shots/manifest.json`, the
/// cargo build dir — `target/` by default) and copies
/// each one to `reports/p5-shots/` so the report and its images ship
/// together. Missing manifest → `(none)` (pre-P5 phases); a present-but-
/// malformed manifest fails closed.
fn screenshots_section(root: &Path, target: &Path) -> Result<String, String> {
    let shots_src = target.join("ui-shots");
    let manifest = shots_src.join("manifest.json");
    let Ok(text) = std::fs::read_to_string(&manifest) else {
        return Ok("(none)".into());
    };
    // The manifest is machine-generated by `ui_shots` in a constrained
    // shape (names/paths are `[a-z0-9-]`, one object per line), so a line
    // scan suffices — xtask stays dependency-free (pure std).
    if !text.contains("\"screens\"") {
        return Err(format!(
            "malformed ui-shots manifest (no \"screens\"): {}",
            manifest.display()
        ));
    }
    let mut section: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line
            .strip_prefix("{")
            .and_then(|r| r.split_once("\"name\": \""))
            .and_then(|(_, r)| r.split_once('"').map(|(v, _)| v))
        {
            current = Some(rest.to_string());
        }
        if let Some(rest) = line
            .strip_prefix("{")
            .and_then(|r| r.split_once("\"path\": \""))
            .and_then(|(_, r)| r.split_once('"').map(|(v, _)| v))
        {
            let fname = rest.to_string();
            // Reject anything that could escape the shots dir (`..`, `/`).
            if fname.starts_with("..") || fname.contains('/') || fname.is_empty() {
                return Err(format!(
                    "ui-shots manifest path escapes the shots dir: {fname}"
                ));
            }
            let src = shots_src.join(&fname);
            if !src.is_file() {
                return Err(format!(
                    "ui-shots manifest lists a missing PNG: {}",
                    src.display()
                ));
            }
            let shots = root.join("reports").join("p5-shots");
            std::fs::create_dir_all(&shots).map_err(|e| e.to_string())?;
            let dst = shots.join(&fname);
            std::fs::copy(&src, &dst)
                .map_err(|e| format!("copy {} to {}: {e}", src.display(), dst.display()))?;
            match &mut current {
                Some(screen) => {
                    let entry = format!("- `{screen}`: {fname}");
                    if !section.iter().any(|e| e == &entry) {
                        section.push(entry);
                    }
                }
                None => section.push(format!("- `{fname}`")),
            }
        }
    }
    if section.is_empty() {
        Ok("(none)".into())
    } else {
        Ok(section.join("\n"))
    }
}

/// Create the phase tag. `tag_name` is `phase-<n>` for the initial gate, or
/// the `--tag <name>` value for re-gates (P3-G7 worked around the refusal by
/// hand; now `gate phase --phase 3 --tag 3.1` does it). An existing tag of
/// any name still refuses.
fn tag_phase(root: &Path, tag_name: &str) -> Result<(), String> {
    let existing = crate::paths::git(root, &["tag", "--list", tag_name]).unwrap_or_default();
    if !existing.trim().is_empty() {
        return Err(format!(
            "tag {tag_name} already exists — refusing to re-gate"
        ));
    }
    crate::paths::git(root, &["tag", tag_name])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn phase_two_keeps_its_three_suites() {
        let p = phase_profile(2);
        let names: Vec<_> = p.iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["fuzz-smoke", "mainnet-ro", "bench"]);
        assert!(
            p.iter().all(|s| s.env.is_empty()),
            "phase 2 sets no suite env"
        );
    }

    #[test]
    fn phase_three_runs_the_four_suites() {
        let p = phase_profile(3);
        let names: Vec<_> = p.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            vec!["fuzz-smoke", "mainnet-ro", "mainnet-spend", "bench"]
        );
    }

    /// P5-T3 decision 1: phase 5 = phase 4's suites + `ui-shots` (last), and
    /// the extraction of `phase_four_suites` left phases 4/6 untouched.
    #[test]
    fn phase_five_is_phase_four_plus_ui_shots() {
        let four = phase_profile(4);
        let names4: Vec<_> = four.iter().map(|s| s.name).collect();
        assert_eq!(
            names4,
            vec![
                "fuzz-smoke",
                "mainnet-ro",
                "mainnet-spend",
                "bench",
                "upstream-watch"
            ]
        );
        let five = phase_profile(5);
        let names5: Vec<_> = five.iter().map(|s| s.name).collect();
        assert_eq!(
            names5,
            vec![
                "fuzz-smoke",
                "mainnet-ro",
                "mainnet-spend",
                "bench",
                "upstream-watch",
                "ui-shots"
            ],
            "ui-shots must run last (the report reads its manifest after)"
        );
        // The helper keeps the fallback for unknown phases stable.
        let six: Vec<_> = phase_profile(6).iter().map(|s| s.name).collect();
        assert_eq!(six, names4, "phase 6+ keeps the phase-4 profile");
        assert!(
            five.iter()
                .all(|s| s.env.is_empty() || s.name == "mainnet-spend"),
            "phase 5 sets no suite env besides mainnet-spend"
        );
    }

    #[test]
    fn spend_var_is_scoped_to_the_mainnet_spend_run() {
        for phase in [1u32, 2, 3, 4, 5] {
            for s in phase_profile(phase) {
                if s.name == "mainnet-spend" {
                    assert_eq!(s.env.len(), 1, "phase {phase}: mainnet-spend sets one var");
                    assert_eq!(s.env[0].0, "RL_ALLOW_MAINNET_SPEND");
                    assert_eq!(s.env[0].1, "1");
                } else {
                    assert!(
                        s.env.is_empty(),
                        "phase {phase}: env on non-spend suite `{}`",
                        s.name
                    );
                }
            }
        }
    }

    #[test]
    fn spend_cli_env_defaults_to_the_built_release_binary() {
        let (k, v) = spend_cli_env(Path::new("/repo/target"));
        assert_eq!(k, "RL_SPEND_CLI");
        assert_eq!(v, "/repo/target/release/rl-cli");
    }

    /// P5-T3 decision 1: the report section lists every manifest PNG, copies
    /// it to `reports/p5-shots/`, and keeps the pre-P5 "(none)" shape when the
    /// manifest is absent.
    #[test]
    fn screenshots_section_lists_and_copies_the_shots() {
        // One screen entry in exactly the shape `ui_shots` writes.
        let entry = |name: &str, path: &str, theme: &str| {
            format!(
                "    {{ \"name\": \"{name}\", \"files\": [\n\
                 {{ \"path\": \"{path}\", \"theme\": \"{theme}\", \"width\": 1024, \"height\": 700 }}\n\
                 ]}}\n"
            )
        };
        let manifest =
            |entries: &[&str]| format!("{{\n  \"screens\": [\n{}\n  ]\n}}\n", entries.join(",\n"));

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("rl-gate-shots-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // The synthetic build dir (the section takes it separately from the
        // repo root — P6-E0: the build dir is cargo's, not hand-built).
        let target = root.join("target");
        let shots = target.join("ui-shots");
        std::fs::create_dir_all(&shots).unwrap();
        // Pre-P5 shape: no manifest at all.
        assert_eq!(screenshots_section(&root, &target).unwrap(), "(none)");

        // A real-shaped manifest with one screen.
        std::fs::write(shots.join("home-light-1024x700.png"), [0u8, 1, 2]).unwrap();
        let e1 = entry("home", "home-light-1024x700.png", "light");
        std::fs::write(shots.join("manifest.json"), manifest(&[&e1])).unwrap();
        let section = screenshots_section(&root, &target).unwrap();
        assert!(
            section.contains("`home`: home-light-1024x700.png"),
            "got: {section}"
        );
        assert!(
            root.join("reports")
                .join("p5-shots")
                .join("home-light-1024x700.png")
                .is_file(),
            "PNG must be copied next to the report"
        );

        // A second screen joins the same section (no duplicate on re-run).
        std::fs::write(shots.join("activity-dark-1024x700.png"), [0u8, 3, 4]).unwrap();
        let e2 = entry("activity", "activity-dark-1024x700.png", "dark");
        std::fs::write(shots.join("manifest.json"), manifest(&[&e1, &e2])).unwrap();
        let section = screenshots_section(&root, &target).unwrap();
        assert!(
            section.contains("`home`: home-light-1024x700.png"),
            "got: {section}"
        );
        assert!(
            section.contains("`activity`: activity-dark-1024x700.png"),
            "got: {section}"
        );
        assert_eq!(section.matches("`home`").count(), 1, "no duplicate entries");

        // A listed-but-missing PNG fails closed (a broken run must not
        // silently drop screenshots from the report).
        let e3 = entry("ghost", "gone-1024x700.png", "light");
        std::fs::write(shots.join("manifest.json"), manifest(&[&e3])).unwrap();
        assert!(
            screenshots_section(&root, &target).is_err(),
            "missing PNG in manifest must fail closed"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn env_of(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// P6-V38 (finding 070 item 1): an `RL_SPEND_CLI` in the gate's own
    /// environment stops the phase gate before anything runs — shown through
    /// a dry run, which returns before any build or suite either way (the
    /// money suites come long after this check in a real run).
    #[test]
    fn rl_spend_cli_in_the_gate_env_stops_the_phase_gate() {
        let env = env_of(&[("PATH", "/usr/bin"), ("RL_SPEND_CLI", "/bin/true")]);
        let err = phase_gate(6, None, true, &env).expect_err("RL_SPEND_CLI must stop the gate");
        assert!(
            err.contains("RL_SPEND_CLI"),
            "the error names the var: {err}"
        );
        // Set at all counts, even empty.
        assert!(phase_preflight(&env_of(&[("RL_SPEND_CLI", "")])).is_err());
        // Without it the gate goes on (the dry run prints the suite list).
        assert!(phase_gate(6, None, true, &env_of(&[("PATH", "/usr/bin")])).is_ok());
    }

    /// P6-V38 (finding 070 item 3): a raised bench limit or the print-only
    /// hook in the gate's environment stops the phase gate.
    #[test]
    fn bench_overrides_in_the_gate_env_stop_the_phase_gate() {
        for var in [
            "RL_BENCH_LIMIT_RSS_BYTES",
            "RL_BENCH_PRINT_LIMITS",
            "RL_BENCH_LIMIT_SOME_FUTURE_LIMIT",
        ] {
            let env = env_of(&[("PATH", "/usr/bin"), (var, "1")]);
            let err =
                phase_gate(6, None, true, &env).expect_err(&format!("{var} must stop the gate"));
            assert!(err.contains(var), "the error names {var}: {err}");
        }
        // A look-alike name is not an override.
        assert!(phase_preflight(&env_of(&[("RL_BENCH_LIMITS_NOTE", "1")])).is_ok());
    }

    /// P6-V38 (finding 070 item 3): the report's bench row prints the
    /// limits the run used.
    #[test]
    fn bench_row_prints_the_limits_it_used() {
        let row = bench_row(&crate::bench::DEFAULT_LIMITS);
        assert!(row.starts_with("PASS"), "{row}");
        for want in [
            format!("cold_start_ms={}", crate::bench::COLD_START_LIMIT_MS),
            format!("peak_rss_bytes={}", crate::bench::PEAK_RSS_LIMIT_BYTES),
            format!("gui_max_frame_ms={}", crate::bench::GUI_MAX_FRAME_LIMIT_MS),
        ] {
            assert!(row.contains(&want), "row lacks `{want}`: {row}");
        }
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("rl-gate-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// P6-V38 (finding 070 item 3b): a failing tag step (a fake tagger)
    /// leaves no "passed" phase report on disk; a working one finds no
    /// report yet when it runs, and the report is there after.
    #[test]
    fn a_failed_tag_leaves_no_passed_report() {
        let dir = scratch_dir("tag");
        let body = "# Phase 9 report\n\n## Result: GREEN\n";
        let err = publish_phase_report(&dir, "PHASE_9_REPORT.md", body, || {
            Err("tag phase-9 already exists — refusing to re-gate".into())
        })
        .expect_err("a failed tag fails the publish");
        assert!(err.contains("already exists"), "{err}");
        assert!(!dir.join("PHASE_9_REPORT.md").exists());
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            let text = std::fs::read_to_string(&p).unwrap_or_default();
            assert!(
                !text.contains("Result: GREEN"),
                "a passed report survived a failed tag: {}",
                p.display()
            );
        }

        let done = dir.join("PHASE_9_REPORT.md");
        publish_phase_report(&dir, "PHASE_9_REPORT.md", body, || {
            assert!(!done.exists(), "the report must not exist before the tag");
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&done).unwrap(), body);
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "no pending file left"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-V38 (finding 070 item 4): a card that owns no `.sh`, no `.py` and
    /// no `.accept` passes each of those steps as SKIPPED, one count each,
    /// and the tools-only gate's count line lists them.
    #[test]
    fn a_card_owning_nothing_of_a_kind_passes_with_one_skip_per_step() {
        let root = scratch_dir("skips");
        let mut skips = Vec::new();
        assert!(step_or_skip("shellcheck", &mut skips, || shellcheck_files(&root, &[])).is_ok());
        assert_eq!(
            skips,
            vec!["shellcheck: no owned *.sh"],
            "count 1 after one step"
        );
        assert!(step_or_skip("py-syntax", &mut skips, || py_syntax_files(&root, &[])).is_ok());
        assert!(step_or_skip("acceptance", &mut skips, || accept_card(&root, "P0-NONE")).is_ok());
        assert_eq!(skips.len(), 3);
        assert_eq!(
            steps_skipped_line(&skips),
            "steps skipped (nothing to run): 3 — shellcheck: no owned *.sh; \
             py-syntax: no owned *.py; acceptance: no .cards/P0-NONE.accept"
        );
        // A step that ran adds nothing; the count line never reads like the
        // live-test count (`live tests skipped: N`).
        assert!(step_or_skip("fmt", &mut skips, || Ok(StepRun::Ran)).is_ok());
        assert_eq!(skips.len(), 3);
        assert!(!steps_skipped_line(&[]).contains("skipped: "));
        assert_eq!(steps_skipped_line(&[]), "steps skipped (nothing to run): 0");
        // Its own colour on a terminal, plain in a log.
        assert_eq!(skipped_word(false), "SKIPPED");
        assert_eq!(skipped_word(true), "\x1b[33mSKIPPED\x1b[0m");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// P6-V38 (finding 070 item 4): a phase report with skipped rows lists
    /// them at the top, above the result line.
    #[test]
    fn a_phase_report_with_skips_lists_them_at_the_top() {
        let rows = vec![
            ("G1 workspace".to_string(), "PASS".to_string()),
            (
                "regtest e2e".to_string(),
                "SKIPPED — no harness".to_string(),
            ),
        ];
        let body = phase_report_body(6, "2026-11-23", &rows, "(none)");
        let skipped = body.find("## Skipped steps (1)").expect("a skip section");
        let result = body.find("## Result:").expect("a result line");
        assert!(skipped < result, "skips come first:\n{body}");
        assert!(
            body.contains("- regtest e2e: SKIPPED — no harness"),
            "{body}"
        );
        // No skips: the plain GREEN shape, no skip section.
        let clean = phase_report_body(6, "2026-11-23", &rows[..1], "(none)");
        assert!(clean.contains("## Result: GREEN\n"), "{clean}");
        assert!(!clean.contains("Skipped"), "{clean}");
    }

    /// P6-E0: the build-dir helper's env branch — an absolute `CARGO_TARGET_DIR`
    /// is used as-is for any root, a relative value resolves against `root`.
    /// (No real `cargo metadata` in a unit test: the fallback branch needs a
    /// workspace and runs once per xtask invocation in production.)
    #[test]
    fn target_dir_env_and_relative_cases() {
        let root = Path::new("/repo");
        assert_eq!(
            crate::resolve_target_dir(root, "/abs/build"),
            PathBuf::from("/abs/build")
        );
        assert_eq!(
            crate::resolve_target_dir(root, "build"),
            PathBuf::from("/repo/build")
        );
        // With the env var set, `target_dir` honours it for any root — this is
        // the per-GPU case (P6): the worker's exported `CARGO_TARGET_DIR`.
        if let Some(v) = std::env::var("CARGO_TARGET_DIR")
            .ok()
            .filter(|v| !v.is_empty())
        {
            assert_eq!(crate::target_dir(root).unwrap(), PathBuf::from(&v));
        }
    }

    #[test]
    fn re_gate_report_name_maps_dots_and_dashes() {
        assert_eq!(report_file_name(3, None), "PHASE_3_REPORT.md");
        assert_eq!(report_file_name(3, Some("3.1")), "PHASE_3_1_REPORT.md");
        assert_eq!(
            report_file_name(3, Some("phase-3.1")),
            "PHASE_phase_3_1_REPORT.md"
        );
    }

    #[test]
    fn crate_card_doc_step_pins_doc_args_and_flags() {
        assert_eq!(
            card_doc_args("rl-cli"),
            vec!["doc", "-p", "rl-cli", "--no-deps"]
        );
        assert_eq!(DOC_FLAGS, "-D warnings");
    }

    // P5-T1: the E2E-SKIP marker scan behind G1's tests step — none, one,
    // several (no live harness needed: pure text).

    #[test]
    fn e2e_skip_scan_finds_nothing_in_a_clean_run() {
        let out = "\
Compiling rl-cli v0.1.0
test e2e_assets_flow ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;
";
        assert!(scan_e2e_skips(out).is_empty());
    }

    #[test]
    fn e2e_skip_scan_finds_one_marker() {
        let out = "\
test follow_regtest ... ok
E2E-SKIP: follow_regtest: no harness
test result: ok. 1 passed; 0 failed;
";
        assert_eq!(
            scan_e2e_skips(out),
            vec!["E2E-SKIP: follow_regtest: no harness"]
        );
    }

    #[test]
    fn e2e_skip_scan_finds_several_markers_in_order() {
        let out = "\
E2E-SKIP: e2e_assets_flow: no harness
test a_b ... ok
  E2E-SKIP: full_block_proves_a_future_the_filter_hides: node unreachable
E2E-SKIP: scan_regtest_acceptance: no regtest env
";
        let v = scan_e2e_skips(out);
        assert_eq!(v.len(), 3);
        assert_eq!(v[0], "E2E-SKIP: e2e_assets_flow: no harness");
        assert_eq!(
            v[1],
            "E2E-SKIP: full_block_proves_a_future_the_filter_hides: node unreachable"
        );
        assert_eq!(v[2], "E2E-SKIP: scan_regtest_acceptance: no regtest env");
    }

    #[test]
    fn e2e_skip_scan_ignores_mentions_that_do_not_start_the_line() {
        let out = "\
note: an E2E-SKIP: line would fail the gate
test E2E-SKIP: odd but not a skip ... ok
";
        assert!(scan_e2e_skips(out).is_empty());
    }

    // P5-FX-027 (Fable 027): a println! marker under --test-threads=1
    // --nocapture lands right after libtest's `test <name> ... ` serial prefix
    // — the line-start scan must still catch it, and return just the marker.
    #[test]
    fn e2e_skip_scan_finds_a_marker_after_libtests_serial_prefix() {
        let out = "\ntest live_out ... E2E-SKIP: live_out: no harness\ntest result: ok. 1 passed; 0 failed;\n";
        assert_eq!(scan_e2e_skips(out), vec!["E2E-SKIP: live_out: no harness"]);
    }

    // P5-FX-027: an eprintln! marker (stderr, captured in its own buffer) is
    // on its own line — a plain line-start marker, caught as before.
    #[test]
    fn e2e_skip_scan_finds_a_marker_on_its_own_line() {
        let out =
            "\ntest live_out ... ok\nE2E-SKIP: live_out: node0 does not answer\ntest result: ok.\n";
        assert_eq!(
            scan_e2e_skips(out),
            vec!["E2E-SKIP: live_out: node0 does not answer"]
        );
    }

    // P5-FX-027: the [xtask child] echo prefix (P5-I-F1) must never count as a
    // skip — neither as a bare line nor trailing a serial prefix.
    #[test]
    fn e2e_skip_scan_ignores_xtask_child_echo_prefix() {
        let out = "\n\
[xtask child] E2E-SKIP: e2e_regtest_scenarios: no harness (fixture)\n\
test e2e_ws_prefix ... [xtask child] E2E-SKIP: e2e_ws_prefix: no harness (fixture)\n";
        assert!(scan_e2e_skips(out).is_empty());
    }

    // P5-FX-027-F1: a marker WITHOUT the <name>: part — rl-gui's live tests
    // print `E2E-SKIP: regtest harness did not come up` — counts both at a
    // line start and right after libtest's serial prefix.
    #[test]
    fn e2e_skip_scan_finds_a_marker_without_a_test_name() {
        let out = "\
E2E-SKIP: regtest harness did not come up
test ui_send_live ... E2E-SKIP: regtest harness did not come up
";
        assert_eq!(
            scan_e2e_skips(out),
            vec![
                "E2E-SKIP: regtest harness did not come up",
                "E2E-SKIP: regtest harness did not come up"
            ]
        );
    }

    // P6-E2: the xtask card's `tests` step decision on two fixtures — one
    // leak line fails (listing the offending line), one clean run passes.
    // Pure text, no live harness; the fixture strings are never printed on a
    // passing run, so they cannot trip the gate's own scan.

    #[test]
    fn xtask_tests_step_decision_fails_on_a_leak_line() {
        let out = "\
Compiling xtask v0.1.0
test gate::tests::xtask_tests_step_decision_fails_on_a_leak_line ... ok
E2E-SKIP: gate_enforcement: fixture marker leaked
";
        let err = xtask_tests_skip_decision("cargo test -p xtask", out, "").unwrap_err();
        assert!(
            err.contains("E2E-SKIP: gate_enforcement: fixture marker leaked"),
            "the offending line must be listed: {err}"
        );
    }

    #[test]
    fn xtask_tests_step_decision_passes_clean_output() {
        let out = "\
Compiling xtask v0.1.0
test gate::tests::xtask_tests_step_decision_passes_clean_output ... ok

test result: ok. 42 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;
";
        assert!(
            xtask_tests_skip_decision("cargo test -p xtask", out, "").is_ok(),
            "a clean xtask run must pass"
        );
    }

    // P6-E7: G0 shows the live tests it skipped — a captured run with one
    // marker on stdout (Fable 027 shape: right after libtest's serial
    // prefix) and one on stderr (line start) counts both, and the final
    // line carries the count. Pure text, no live harness; the fixture
    // strings are never printed on a passing run, so they cannot trip the
    // gate's own scan.

    #[test]
    fn g0_shows_skips_from_both_streams_on_the_final_line() {
        let out = "\
Compiling rl-cli v0.1.0
test e2e_assets::live ... \
E2E-SKIP: e2e_assets: no harness up
";
        let err = "E2E-SKIP: e2e_regtest: no harness up\n";
        let skipped = crate_tests_skip_decision(out, err);
        assert_eq!(skipped.len(), 2, "one marker per stream must be counted");
        assert_eq!(
            g0_pass_line("rl-cli", "P6-E7", skipped.len()),
            "G0 PASS (rl-cli @ P6-E7; live tests skipped: 2)"
        );
    }

    #[test]
    fn g0_shows_zero_when_a_crate_prints_no_marker() {
        let out = "\
test result: ok. 42 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;
";
        assert!(crate_tests_skip_decision(out, "").is_empty());
        assert_eq!(
            g0_pass_line("rl-gui", "P6-E7", 0),
            "G0 PASS (rl-gui @ P6-E7; live tests skipped: 0)"
        );
    }

    // -----------------------------------------------------------------------
    // P6-E3 — the G1 test plan

    /// P6-E3: the `--no-run` listing parser — `tests/` paths become target
    /// names (`tests/it/main.rs` → `it`), `src/` unit-test lines are
    /// ignored, the result is sorted.
    #[test]
    fn executable_targets_parse_the_no_run_listing() {
        let listing = "\
    Compiling rl-cli v0.0.0 (fixtures/rl-cli)
     Finished `test` profile in 3.2s
      Executable unittests src/lib.rs (/t/deps/rl_cli-abc)
      Executable tests/e2e_regtest.rs (/t/deps/e2e_regtest-def)
      Executable tests/it/main.rs (/t/deps/it-ghi)
      Executable tests/e2e_assets.rs (/t/deps/e2e_assets-jkl)
";
        assert_eq!(
            executable_test_targets(listing),
            vec!["e2e_assets", "e2e_regtest", "it"]
        );
    }

    /// P6-E3: phase 1 is the parallel unit run — `--workspace --lib
    /// --bins`, excluding exactly the serial crates that ARE members. A
    /// scratch workspace missing them (the Fable-027 fixture) gets no dead
    /// `--exclude` flags.
    #[test]
    fn g1_phase_one_excludes_only_present_serial_crates() {
        let members = vec!["rl-cli", "rl-core"];
        let targets: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let phases = g1_test_phases(&members, &targets, SERIAL_CRATES);
        let first = &phases[0];
        assert!(
            !first.args.iter().any(|a| a == "--test-threads=1"),
            "the unit phase runs with default threads"
        );
        assert_eq!(
            first.args,
            vec![
                "test",
                "--workspace",
                "--exclude",
                "rl-core",
                "--lib",
                "--bins"
            ]
        );

        let fixture = vec!["rl-cli"];
        let phases = g1_test_phases(&fixture, &targets, SERIAL_CRATES);
        assert_eq!(
            phases[0].args,
            vec!["test", "--workspace", "--lib", "--bins"]
        );
    }

    /// P6-E3: the full plan on the workspace's member set — phase 2 is the
    /// `it` binaries of the parallel crates that have one (alphabetical);
    /// then one serial phase per member with serial content, alphabetical:
    /// a serial crate runs its whole suite, a non-serial crate only its
    /// non-`it` targets, a member with neither gets no phase.
    #[test]
    fn g1_plan_on_the_workspace_member_set() {
        let members: Vec<&str> = vec![
            "rl-bls",
            "rl-cli",
            "rl-core",
            "rl-electrum",
            "rl-ghostrider",
            "rl-gui",
            "rl-p2p",
            "rl-primitives",
            "rl-services",
            "rl-spv",
            "rl-store",
            "rl-wallet",
            "xtask",
        ];
        let mut targets: BTreeMap<String, Vec<String>> = BTreeMap::new();
        targets.insert(
            "rl-cli".into(),
            vec![
                "e2e_assets".into(),
                "e2e_futures".into(),
                "e2e_regtest".into(),
                "follow_regtest".into(),
                "it".into(),
                "socks5_p2p".into(),
            ],
        );
        targets.insert("rl-electrum".into(), vec!["it".into()]);
        targets.insert("rl-ghostrider".into(), vec!["gr_vectors".into()]);
        targets.insert(
            "rl-p2p".into(),
            vec!["alloc_bounds".into(), "it".into(), "wire_effect".into()],
        );
        targets.insert("rl-primitives".into(), vec!["spec01_network_values".into()]);
        targets.insert("rl-services".into(), vec!["services".into()]);
        targets.insert("rl-store".into(), vec!["backup".into(), "it".into()]);
        targets.insert("rl-wallet".into(), vec!["it".into(), "secret_scan".into()]);
        targets.insert(
            "xtask".into(),
            vec![
                "gate_enforcement".into(),
                "gate_harden".into(),
                "gate_regtest_env".into(),
            ],
        );
        let phases = g1_test_phases(&members, &targets, SERIAL_CRATES);

        // Phase 2: the five parallel crates with an `it` binary.
        assert!(
            !phases[1].args.iter().any(|a| a == "--test-threads=1"),
            "the it phase runs with default threads"
        );
        assert_eq!(
            phases[1].args,
            vec![
                "test",
                "-p",
                "rl-cli",
                "-p",
                "rl-electrum",
                "-p",
                "rl-p2p",
                "-p",
                "rl-store",
                "-p",
                "rl-wallet",
                "--test",
                "it"
            ]
        );

        // Serial phases: one per member with serial content, alphabetical
        // (rl-bls and the `it`-only rl-electrum get none).
        let labels: Vec<&str> = phases
            .iter()
            .skip(2)
            .map(|p| p.label.split_whitespace().next().unwrap_or(""))
            .collect();
        assert_eq!(
            labels,
            vec![
                "rl-cli",
                "rl-core",
                "rl-ghostrider",
                "rl-gui",
                "rl-p2p",
                "rl-primitives",
                "rl-services",
                "rl-spv",
                "rl-store",
                "rl-wallet",
                "xtask"
            ]
        );

        // rl-cli's e2e bins run first (the gate's fresh env feeds them).
        assert_eq!(
            phases[2].args,
            vec![
                "test",
                "-p",
                "rl-cli",
                "--test",
                "e2e_assets",
                "--test",
                "e2e_futures",
                "--test",
                "e2e_regtest",
                "--test",
                "follow_regtest",
                "--test",
                "socks5_p2p",
                "--",
                "--test-threads=1",
                "--nocapture"
            ]
        );
        // A serial crate runs its whole suite, no target selection.
        assert_eq!(
            phases[3].args,
            vec![
                "test",
                "-p",
                "rl-core",
                "--",
                "--test-threads=1",
                "--nocapture"
            ]
        );
        // wire_effect is alphabetically last of rl-p2p's targets — it leaves
        // the env up for rl-spv's live bins that follow.
        let p2p = &phases[6];
        assert_eq!(
            p2p.label,
            "rl-p2p live [alloc_bounds, wire_effect] (serial)"
        );
        assert!(
            p2p.args.iter().position(|a| a == "wire_effect").unwrap()
                > p2p.args.iter().position(|a| a == "alloc_bounds").unwrap()
        );
        assert_eq!(
            phases[9].args,
            vec![
                "test",
                "-p",
                "rl-spv",
                "--",
                "--test-threads=1",
                "--nocapture"
            ]
        );
    }

    /// P6-E3: the Fable-027 fixture shape — a scratch workspace with one
    /// non-serial crate and no `it` binary: two phases only (unit + the
    /// crate's non-`it` target), serial, with `--nocapture` — where the
    /// E2E-SKIP scan sees the fixture's marker.
    #[test]
    fn g1_plan_for_the_scratch_fixture_shape() {
        let members = vec!["rl-cli"];
        let mut targets: BTreeMap<String, Vec<String>> = BTreeMap::new();
        targets.insert("rl-cli".into(), vec!["e2e_ws".into()]);
        let phases = g1_test_phases(&members, &targets, SERIAL_CRATES);
        assert_eq!(phases.len(), 2);
        assert!(!phases[0].args.iter().any(|a| a == "--test-threads=1"));
        assert!(phases[1].args.iter().any(|a| a == "--test-threads=1"));
        assert!(phases[1].args.iter().any(|a| a == "--nocapture"));
        assert_eq!(
            phases[1].args,
            vec![
                "test",
                "-p",
                "rl-cli",
                "--test",
                "e2e_ws",
                "--",
                "--test-threads=1",
                "--nocapture"
            ]
        );
    }

    /// Finding 017 item 5: the per-phase line counts tests from the real
    /// cargo summary shape — `test result:` lines end every test binary
    /// and the `passed` token always carries its semicolon.
    #[test]
    fn count_passed_sums_the_test_result_lines() {
        let out = "\
running 10 tests
test a::b ... ok
test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.5s

running 3 tests
test c::d ... ok
test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.2s
";
        assert_eq!(count_passed(out), 12);
        assert_eq!(count_passed("no summaries here"), 0);
        assert_eq!(
            count_passed(
                "test result: ok. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s"
            ),
            0
        );
    }

    // P6-V42 (finding 070 item 5): a live test that returned early fails the
    // card gate when the harness is up, and is only shown when it is not.
    #[test]
    fn a_live_skip_with_the_harness_up_fails_the_card_gate() {
        let skipped = vec!["E2E-SKIP: follow_regtest: no harness".to_string()];
        let err = live_skip_decision(Some("/r/tools/regtest/regtest-env.json"), &skipped)
            .expect_err("harness up + an early return must fail the step");
        assert!(
            err.contains("RL_REGTEST_ENV=/r/tools/regtest/regtest-env.json"),
            "{err}"
        );
        assert!(
            err.contains("E2E-SKIP: follow_regtest: no harness"),
            "{err}"
        );
        // No skip: green with the harness up.
        assert_eq!(live_skip_decision(Some("/r/env.json"), &[]), Ok(()));
    }

    #[test]
    fn a_live_skip_without_the_harness_is_printed_not_failed() {
        let stderr = "   Compiling rl-cli v0.1.0
     Running tests/follow_regtest.rs (target/debug/deps/follow_regtest-0a1b2c)
E2E-SKIP: follow_regtest: no harness
";
        let stdout = "running 2 tests
test follow_regtest ... ok
test follow_regtest_tail ... ok
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";
        let skipped = crate_tests_skip_decision(stdout, stderr);
        assert_eq!(live_skip_decision(None, &skipped), Ok(()));
        assert_eq!(
            test_binary_summaries(stdout, stderr),
            vec![
                "test binary tests/follow_regtest.rs: 2 ran (1 returned early, 0 manual part(s) not run), 0 ignored — E2E-SKIP: follow_regtest: no harness"
                    .to_string()
            ]
        );
    }

    #[test]
    fn the_harness_env_comes_from_the_variable_or_the_default_json() {
        let dir = scratch_dir("harness-env");
        let json = dir.join("regtest-env.json");
        // No variable, no env json: no harness.
        assert_eq!(harness_env_for_tests(None, &json), None);
        assert_eq!(harness_env_for_tests(Some(String::new()), &json), None);
        // `regtest up` wrote the default env json: that path.
        std::fs::write(&json, "{}").unwrap();
        assert_eq!(
            harness_env_for_tests(None, &json),
            Some(json.display().to_string())
        );
        // The operator's own variable wins.
        assert_eq!(
            harness_env_for_tests(Some("/elsewhere/env.json".into()), &json),
            Some("/elsewhere/env.json".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn binary_summaries_pair_each_binary_with_its_result_and_markers() {
        let stderr = "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.4s
     Running unittests src/lib.rs (/t/debug/deps/rl_p2p-1111)
     Running tests/it/main.rs (/t/debug/deps/it-2222)
     Running `/t/debug/xtask regtest up`
     Running tests/wire_effect.rs (/t/debug/deps/wire_effect-3333)
E2E-SKIP: regtest_wire_effect: smartnode unreachable
   Doc-tests rl_p2p
";
        let stdout = "running 40 tests
test result: ok. 40 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.2s

running 12 tests
test probe::slow_case ... ignored
test wire_capture::regtest_wire_capture ... NOT-RUN: regtest_wire_capture: set RL_WIRE_CAPTURE=1
ok
test result: ok. 10 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 0.3s

running 1 test
test regtest_wire_effect ... NOT-RUN: regtest_wire_effect: corpus/manifest write off
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s

running 0 tests
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.0s
";
        assert_eq!(
            test_binary_summaries(stdout, stderr),
            vec![
                "test binary tests/it/main.rs: 10 ran (0 returned early, 1 manual part(s) not run), 2 ignored — NOT-RUN: regtest_wire_capture: set RL_WIRE_CAPTURE=1".to_string(),
                "test binary tests/wire_effect.rs: 1 ran (1 returned early, 1 manual part(s) not run), 0 ignored — E2E-SKIP: regtest_wire_effect: smartnode unreachable | NOT-RUN: regtest_wire_effect: corpus/manifest write off"
                    .to_string(),
            ],
            "clean binaries get no line; a `cargo run` line is not a binary"
        );
    }

    #[test]
    fn binary_summaries_without_matching_results_drop_the_counts() {
        // One header, no `test result:` line (a binary that died early):
        // the marker is still reported, without counts.
        let stderr = "     Running tests/live.rs (/t/debug/deps/live-4444)
E2E-SKIP: live: no harness
";
        assert_eq!(
            test_binary_summaries("", stderr),
            vec![
                "test binary summary: 1 binary header(s) vs 0 `test result:` line(s) — counts omitted"
                    .to_string(),
                "test binary tests/live.rs: 1 returned early, 0 manual part(s) not run — E2E-SKIP: live: no harness".to_string(),
            ]
        );
    }
}
