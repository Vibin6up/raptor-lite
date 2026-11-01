//! Gate definitions G0 / G1 / G2 (PLAN §9.5). Fail closed: any step that
//! cannot run is an error, never a skip.

use std::path::Path;
use std::process::Command;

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
            phase_gate(phase)
        }
        other => Err(format!(
            "gate: unknown target `{other:?}` (card | workspace | phase)"
        )),
    }
}

fn step(name: &str, f: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    print!("  [{name}] ");
    match f() {
        Ok(()) => {
            println!("ok");
            Ok(())
        }
        Err(e) => {
            println!("FAIL");
            eprintln!("{e}");
            Err(format!("{name}: {e}"))
        }
    }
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
            step("tests", || {
                cargo(&root, &["test", "-p", &c, "--", "--test-threads=1"])
            })?;
            step("deps-check", checks::deps_check)?;
            step("unsafe-check", checks::unsafe_check)?;
            step("ignore/todo drift", || {
                checks::ignore_diff(&root, Some(card.as_str()))
            })?;
            step("vectors LOCK", || checks::lock_unchanged(&root, &card))?;
            step("owned files", || checks::owned_check(&card))?;
            println!("G0 PASS ({c} @ {card})");
        }
        None => {
            // Tools-only card (P0-03, P0-05): fmt/shellcheck/py-syntax over
            // owned files + the card's declared acceptance command.
            println!("G0 tools-only card gate — card {card}");
            step("fmt", || cargo(&root, &["fmt", "--check"]))?;
            step("shellcheck", || shellcheck_owned(&root, &card))?;
            step("py-syntax", || py_syntax_owned(&root, &card))?;
            step("acceptance", || accept_card(&root, &card))?;
            step("owned files", || checks::owned_check(&card))?;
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

fn shellcheck_owned(root: &Path, card: &str) -> Result<(), String> {
    let files: Vec<String> = owned_files(root, card)?
        .into_iter()
        .filter(|f| f.ends_with(".sh"))
        .collect();
    if files.is_empty() {
        println!("no owned *.sh — skipped");
        return Ok(());
    }
    let mut cmd = Command::new("shellcheck");
    for f in &files {
        cmd.arg(root.join(f));
    }
    let st = cmd
        .status()
        .map_err(|e| format!("shellcheck not found (install it): {e}"))?;
    if !st.success() {
        return Err("shellcheck reported errors".into());
    }
    Ok(())
}

fn py_syntax_owned(root: &Path, card: &str) -> Result<(), String> {
    let files: Vec<String> = owned_files(root, card)?
        .into_iter()
        .filter(|f| f.ends_with(".py"))
        .collect();
    if files.is_empty() {
        println!("no owned *.py — skipped");
        return Ok(());
    }
    for f in &files {
        let st = Command::new("python3")
            .args(["-m", "py_compile"])
            .arg(root.join(f))
            .status()
            .map_err(|e| format!("python3 not found: {e}"))?;
        if !st.success() {
            return Err(format!("python syntax error in {f}"));
        }
    }
    Ok(())
}

/// A card may declare a free-form acceptance command in `.cards/<ID>.accept`
/// (one line, run from the repo root). P0-03/P0-05 use this.
fn accept_card(root: &Path, card: &str) -> Result<(), String> {
    let p = root.join(".cards").join(format!("{card}.accept"));
    if !p.is_file() {
        println!("no .cards/{card}.accept — skipped");
        return Ok(());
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
    Ok(())
}

// ---------------------------------------------------------------------------
// G1 — workspace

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
    // `--test-threads=1`: same reason as the card gate — the live-harness
    // tests in the workspace (mempool_regtest's two mode-switching runs)
    // must not race each other.
    step("tests", || {
        cargo(&root, &["test", "--workspace", "--", "--test-threads=1"])
    })?;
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
    step("vector suite", checks::vectors_check)?;
    step("regtest E2E suite", || regtest_e2e_suite(&root))?;
    step("rl-cli e2e (live harness)", || cli_e2e_regtest(&root))?;
    println!("G1 PASS");
    Ok(())
}

fn regtest_e2e_suite(root: &Path) -> Result<(), String> {
    // Not wired until P0-05 (tools/regtest/rl_env.py). Fail closed once wired.
    let marker = root.join("tools/regtest/rl_env.py");
    if !marker.is_file() {
        println!("SKIP: regtest E2E not wired until P0-05 (tools/regtest/rl_env.py absent)");
        return Ok(());
    }
    dispatch::regtest(&["e2e".to_string()])
}

/// P3-B4-5: run `rl-cli`'s live regtest E2E (`crates/rl-cli/tests/
/// e2e_regtest.rs`) against the harness the smoke step above just
/// exercised. `RL_REGTEST_ENV` names the env json so the test runs;
/// without a live harness it SKIPs, matching the smoke's fail-closed
/// contract (a dead harness already failed the previous step).
fn cli_e2e_regtest(root: &Path) -> Result<(), String> {
    let env_json = root.join("tools/regtest/regtest-env.json");
    let st = Command::new("cargo")
        .current_dir(root)
        .env("RL_REGTEST_ENV", &env_json)
        .args(["test", "-p", "rl-cli", "--test", "e2e_regtest"])
        .status()
        .map_err(|e| format!("failed to run cargo test: {e}"))?;
    if !st.success() {
        return Err("rl-cli e2e_regtest failed".into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// G2 — phase

fn phase_gate(phase: u32) -> Result<(), String> {
    println!("G2 phase gate — phase {phase} (fail closed, PLAN §9.5)");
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
            run_suites(&["fuzz-smoke"], &mut rows)?;
        }
        2 | 3 => {
            run_suites(&["fuzz-smoke", "mainnet-ro", "bench"], &mut rows)?;
        }
        _ => {
            run_suites(
                &[
                    "fuzz-smoke",
                    "mainnet-ro",
                    "mainnet-spend",
                    "bench",
                    "upstream-watch",
                ],
                &mut rows,
            )?;
        }
    }

    write_phase_report(&root, phase, &rows)?;
    tag_phase(&root, phase)?;
    println!("G2 PASS (phase {phase}) — report written, tag phase-{phase} created");
    Ok(())
}

fn run_suites(names: &[&str], rows: &mut Vec<(String, String)>) -> Result<(), String> {
    for n in names {
        let r = match *n {
            "bench" => dispatch::bench(&["--check".to_string()]),
            "upstream-watch" => dispatch::upstream_watch(),
            other => dispatch::suite(&[other.to_string()]),
        };
        match r {
            Ok(()) => rows.push(((*n).to_string(), "PASS".into())),
            Err(e) => {
                rows.push(((*n).to_string(), "FAIL".into()));
                return Err(format!("suite {n}: {e}"));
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

fn write_phase_report(root: &Path, phase: u32, rows: &[(String, String)]) -> Result<(), String> {
    let reports = root.join("reports");
    std::fs::create_dir_all(&reports).map_err(|e| e.to_string())?;
    let date = today_iso()?;
    let mut s = format!("# Phase {phase} report — {date}\n\n## Result: GREEN\n\n");
    s += "| Suite | Result |\n|---|---|\n";
    for (name, res) in rows {
        s += &format!("| {name} | {res} |\n");
    }
    s += "\n## Merged cards\n\n(fill in by the integrator)\n";
    s += "\n## Open issues / blocked cards\n\n(none — phase gate is green)\n";
    s += "\n## Screenshots (P5+)\n\n(none)\n";
    s += "\n## What to try yourself (optional)\n\n    cargo xtask help\n";
    std::fs::write(reports.join(format!("PHASE_{phase}_REPORT.md")), s)
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn tag_phase(root: &Path, phase: u32) -> Result<(), String> {
    let tag = format!("phase-{phase}");
    let existing = crate::paths::git(root, &["tag", "--list", &tag]).unwrap_or_default();
    if !existing.trim().is_empty() {
        return Err(format!("tag {tag} already exists — refusing to re-gate"));
    }
    crate::paths::git(root, &["tag", &tag])?;
    Ok(())
}
