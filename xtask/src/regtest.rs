//! `xtask regtest` — control the live Raptoreum regtest environment (P0-05;
//! PLAN §9.3). Every verb is dispatched to `tools/regtest/rl_env.py`, which
//! owns the environment lifecycle (controller + 4 smartnodes, DIP3, an
//! LLMQ_5_60 quorum, IS + ChainLock + spork 22, faucet, `regtest-env.json`).
//!
//! `up` blocks until a ChainLocked block and an IS-locked tx exist (10 min
//! watchdog in the python layer), then leaves the runner detached so later
//! E2E suites can read `tools/regtest/regtest-env.json` and drive
//! `raptor-lite-cli --network regtest --connect 127.0.0.1:<port>`.

use std::process::Command;

use crate::paths;

/// Verbs the python layer implements; anything else is a user error.
const VERBS: &[&str] = &[
    "up",
    "down",
    "status",
    "mine",
    "mine-tx",
    "settle",
    "fund",
    "mocktime",
    "spork",
    "mode",
    "invalidate",
    "reconsider",
    "rpc",
    "create-asset",
    "mint-asset",
    "send-asset",
    "e2e",
];

const VERB_LIST: &str = "up|down|status|mine|mine-tx|settle|fund|mocktime|spork|mode|invalidate|reconsider|\
rpc|create-asset|mint-asset|send-asset|e2e";

pub fn run(rest: &[String]) -> Result<(), String> {
    let verb = rest
        .first()
        .map(String::as_str)
        .ok_or_else(|| format!("regtest: missing verb ({VERB_LIST})"))?;
    if !VERBS.contains(&verb) {
        return Err(format!("regtest: unknown verb `{verb}` ({VERB_LIST})"));
    }
    let root = paths::repo_root()?;
    let script = root.join("tools").join("regtest").join("rl_env.py");
    if !script.is_file() {
        return Err(format!(
            "regtest {verb}: {} not found (P0-05 deliverable missing)",
            script.display()
        ));
    }
    let py = std::env::var("PYTHON").unwrap_or_else(|_| "python3".to_string());
    let mut cmd = Command::new(&py);
    cmd.current_dir(&root)
        .arg(&script)
        .arg(verb)
        .args(&rest[1..]);
    let status = cmd
        .status()
        .map_err(|e| format!("failed to run {py} regtest {verb}: {e}"))?;
    if !status.success() {
        let code = status.code().unwrap_or(-1);
        // `status` exits 3 to signal "env down" without an error message.
        return Err(format!("regtest {verb} exited with code {code}"));
    }
    Ok(())
}
