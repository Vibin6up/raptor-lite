//! Dispatchers pre-wired in P0-01 so lane A never edits `xtask/` afterwards
//! (PLAN §10.2): each subcommand routes to a bin owned by a crate or a
//! `tools/` script, which the owning card fills in.

use std::process::Command;

use crate::paths;

/// Regtest node control — real wiring lands in P0-05 (tools/regtest/rl_env.py).
pub fn regtest(rest: &[String]) -> Result<(), String> {
    let verb = rest.first().map(String::as_str).ok_or(
        "regtest: missing verb (up|down|status|mine|fund|mocktime|create-asset|send-asset|e2e)"
            .to_string(),
    )?;
    match verb {
        "up" | "down" | "status" | "mine" | "fund" | "mocktime" | "create-asset" | "send-asset"
        | "e2e" => Err(format!(
            "regtest {verb}: not wired until P0-05 (tools/regtest/rl_env.py; PLAN §9.3)"
        )),
        other => Err(format!(
            "regtest: unknown verb `{other}` (up|down|status|mine|fund|mocktime|create-asset|send-asset|e2e)"
        )),
    }
}

/// Dispatch to a bin owned by another crate (gen-checkpoints → rl-spv,
/// gen-seeds → rl-p2p).
pub fn run_bin(crate_name: &str, bin: &str, rest: &[String]) -> Result<(), String> {
    let root = paths::repo_root()?;
    let mut cmd = Command::new("cargo");
    cmd.current_dir(&root)
        .arg("run")
        .arg("-p")
        .arg(crate_name)
        .arg("--bin")
        .arg(bin);
    for a in rest {
        cmd.arg(a);
    }
    let st = cmd
        .status()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    if !st.success() {
        return Err(format!(
            "cargo run -p {crate_name} --bin {bin} exited non-zero"
        ));
    }
    Ok(())
}

/// §2.3 budget enforcement (`bench --check`) — P2.
pub fn bench(_rest: &[String]) -> Result<(), String> {
    Err("bench: not implemented until P2 (PLAN §2.3 budgets; `bench --check` joins the gate from the P2 profile)".into())
}

/// Packaging — P6-B1.
pub fn dist() -> Result<(), String> {
    Err("dist: not implemented until P6-B1 (PLAN §11 packaging)".into())
}

/// Appendix D upstream watchlist — P2.
pub fn upstream_watch() -> Result<(), String> {
    Err("upstream-watch: not implemented until P2 (PLAN Appendix D watchlist)".into())
}

/// Run a phase-gate suite script from tools/suites/ (created by the owning
/// card). Fail closed: a missing script is an error (PLAN §9.5).
pub fn suite(rest: &[String]) -> Result<(), String> {
    let name = rest
        .first()
        .map(String::as_str)
        .ok_or("suite: missing name (e.g. fuzz-smoke, mainnet-ro)".to_string())?;
    if !is_safe_name(name) {
        return Err(format!("suite: name `{name}` may only contain [a-z0-9-]"));
    }
    let root = paths::repo_root()?;
    let script = root.join("tools").join("suites").join(format!("{name}.sh"));
    if !script.is_file() {
        return Err(format!(
            "suite {name}: not wired — expected tools/suites/{name}.sh (phase gates fail closed, PLAN §9.5)"
        ));
    }
    let st = Command::new("/bin/sh")
        .arg(script.as_os_str())
        .current_dir(&root)
        .status()
        .map_err(|e| e.to_string())?;
    if !st.success() {
        return Err(format!("suite {name} failed"));
    }
    Ok(())
}

fn is_safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
