//! `xtask regtest` — control the live Raptoreum regtest environment (P0-05;
//! PLAN §9.3). Every verb is dispatched to `tools/regtest/rl_env.py`, which
//! owns the environment lifecycle (controller + 4 smartnodes, DIP3, an
//! LLMQ_5_60 quorum, IS + ChainLock + spork 22, faucet, `regtest-env.json`).
//!
//! `up` blocks until a ChainLocked block and an IS-locked tx exist (10 min
//! watchdog in the python layer), then leaves the runner detached so later
//! E2E suites can read `tools/regtest/regtest-env.json` and drive
//! `raptor-lite-cli --network regtest --connect 127.0.0.1:<port>`.
//!
//! P6-X85: `up --electrum` (or the `electrum` verb on a running harness)
//! also starts the regtest Electrum server (`tools/regtest/rl_electrum.py`,
//! Python standard library only), so the Fast path can be tested end to end.

use std::process::{Command, Stdio};

use crate::paths;

/// Verbs the python layer implements; anything else is a user error.
const VERBS: &[&str] = &[
    "up",
    "electrum",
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

const VERB_LIST: &str = "up|electrum|down|status|mine|mine-tx|settle|fund|mocktime|spork|mode|invalidate|reconsider|\
rpc|create-asset|mint-asset|send-asset|e2e";

pub fn run(rest: &[String]) -> Result<(), String> {
    let verb = rest
        .first()
        .map(String::as_str)
        .ok_or_else(|| format!("regtest: missing verb ({VERB_LIST})"))?;
    if !VERBS.contains(&verb) {
        return Err(format!("regtest: unknown verb `{verb}` ({VERB_LIST})"));
    }
    let (py, mut cmd) = python_cmd(verb)?;
    cmd.args(&rest[1..]);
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

/// `python3 tools/regtest/rl_env.py <verb>` in the repo root (the interpreter
/// name is returned for error text).
fn python_cmd(verb: &str) -> Result<(String, Command), String> {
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
    cmd.current_dir(&root).arg(&script).arg(verb);
    Ok((py, cmd))
}

/// P6-X85: start (or reuse) the regtest Electrum server on the running
/// harness and return its endpoints (`127.0.0.1:A,127.0.0.1:B`). The verb's
/// output is echoed; the endpoints come from its `ELECTRUM_ENDPOINTS=` line.
pub fn electrum_endpoints() -> Result<String, String> {
    let (py, mut cmd) = python_cmd("electrum")?;
    let out = cmd
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("failed to run {py} regtest electrum: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    print!("{stdout}");
    if !out.status.success() {
        let code = out.status.code().unwrap_or(-1);
        return Err(format!("regtest electrum exited with code {code}"));
    }
    parse_electrum_endpoints(&stdout)
}

/// The value of the `ELECTRUM_ENDPOINTS=` line in the verb's output.
fn parse_electrum_endpoints(stdout: &str) -> Result<String, String> {
    stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("ELECTRUM_ENDPOINTS="))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "regtest electrum printed no ELECTRUM_ENDPOINTS= line".to_string())
}

#[cfg(test)]
mod tests {
    use super::{VERBS, parse_electrum_endpoints};

    /// The verb is dispatched (an unknown verb is refused before python runs).
    #[test]
    fn electrum_is_a_verb() {
        assert!(VERBS.contains(&"electrum"));
    }

    /// The endpoints line is found among the verb's log lines.
    #[test]
    fn endpoints_line_is_parsed() {
        let out = "[18:01:02] electrum server started (pid 7)\n\
                   ELECTRUM_ENDPOINTS=127.0.0.1:40001,127.0.0.1:40002\n\
                   ELECTRUM_LOG=/x/electrum.log\n";
        assert_eq!(
            parse_electrum_endpoints(out).unwrap(),
            "127.0.0.1:40001,127.0.0.1:40002"
        );
    }

    /// No line (or an empty value) is an error, never an empty endpoint list.
    #[test]
    fn missing_endpoints_line_is_an_error() {
        assert!(parse_electrum_endpoints("[18:01:02] something else\n").is_err());
        assert!(parse_electrum_endpoints("ELECTRUM_ENDPOINTS=\n").is_err());
    }
}
