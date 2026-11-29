//! Dispatchers pre-wired in P0-01 so lane A never edits `xtask/` afterwards
//! (PLAN §10.2): each subcommand routes to a bin owned by a crate or a
//! `tools/` script, which the owning card fills in.

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

use crate::paths;

/// Regtest node control — P0-05: dispatches to tools/regtest/rl_env.py
/// (live controller + 4 smartnodes with a quorum; PLAN §9.3).
pub fn regtest(rest: &[String]) -> Result<(), String> {
    crate::regtest::run(rest)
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
    // `--` separates cargo's own flags from the binary's arguments (P5-T2): without it a
    // forwarded flag like `ui_shots --screen` is parsed as a cargo option and rejected.
    // A trailing `--` with no following args is a valid no-op for the existing callers.
    cmd.arg("--");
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

/// §2.3 budget enforcement (`bench --check`) — P2-BENCH. `--check` is the
/// only subcommand (the phase-2 gate calls this with `&["--check"]`).
pub fn bench(rest: &[String]) -> Result<(), String> {
    crate::bench::run(rest)
}

/// Packaging — `dist linux` (P6-B1a) builds rl-gui + rl-cli with
/// `[profile.dist]` and packs them into an AppImage and a .deb under the
/// build dir's `dist/`; `dist windows` (P6-B1b) cross-builds them for
/// `x86_64-pc-windows-gnu` in WSL and packs a zip plus an NSIS installer
/// (PLAN §11 P6-B1).
pub fn dist(rest: &[String]) -> Result<(), String> {
    crate::dist::run(rest)
}

/// Appendix D upstream watchlist — P4-G-F8: diff Raptoreum Core
/// `develop` against the pinned 458a069 over the 22 consensus paths
/// (the verdict text is printed; the Ok is the phase-report row, on both
/// PASS and FLAG).
pub fn upstream_watch() -> Result<String, String> {
    crate::upstream::run()
}

/// Run a phase-gate suite script from tools/suites/ (created by the owning
/// card), with per-run env vars (`env`, applied for this run only — e.g.
/// `RL_ALLOW_MAINNET_SPEND=1` for the mainnet-spend run, P3-B5-2). Fail
/// closed: a missing script is an error (PLAN §9.5).
pub fn suite_env(rest: &[String], env: &[(String, String)]) -> Result<(), String> {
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
    let mut cmd = Command::new("/bin/sh");
    for a in suite_argv(&script, rest) {
        cmd.arg(a);
    }
    cmd.current_dir(&root);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let st = cmd.status().map_err(|e| e.to_string())?;
    if !st.success() {
        return Err(format!("suite {name} failed"));
    }
    Ok(())
}

/// The argument vector the suite script runs with: the script path first,
/// then every argument after the suite name (`rest[0]` is the name itself),
/// unchanged and in order. P6-E5: `cargo xtask suite mainnet-ro --only sync`
/// must reach the script as `mainnet-ro.sh --only sync`, not silently run the
/// whole suite (`--selftest` / `--dry-run` the same).
fn suite_argv(script: &Path, rest: &[String]) -> Vec<OsString> {
    let mut argv = vec![script.as_os_str().to_os_string()];
    argv.extend(rest.iter().skip(1).map(|a| OsString::from(a.as_str())));
    argv
}

/// Run a phase-gate suite script with no extra environment.
pub fn suite(rest: &[String]) -> Result<(), String> {
    suite_env(rest, &[])
}

/// Headless GUI screenshots — P5-T2: dispatches to the rl-gui `ui_shots` bin
/// (`cargo run -p rl-gui --bin ui_shots [args]`). `--screen <name>` renders one
/// screen; no flag renders all. PNGs land in `ui-shots/` in the cargo build
/// dir (`target/` by default).
pub fn ui_shots(rest: &[String]) -> Result<(), String> {
    // P6-W6a-F1: the data scenes run the product on regtest. The runner passes the
    // harness P2P ports to the binary through RL_SHOTS_REGTEST_PORTS. If the caller
    // already provided them (a gate hands over a live env), pass them through and
    // do not touch the harness; otherwise bring one up, pass its ports, and take
    // it down again after the run (0 stray nodes).
    // P6-X85: on its own harness the runner also starts the regtest Electrum
    // server and passes its endpoints through RL_SHOTS_REGTEST_ELECTRUM, so the
    // asset scenes resolve real (verified) names. A caller that hands over its
    // own ports may hand over RL_SHOTS_REGTEST_ELECTRUM too (it is inherited).
    let caller_ports = std::env::var("RL_SHOTS_REGTEST_PORTS").unwrap_or_default();
    if caller_ports.trim().is_empty() {
        let root = paths::repo_root()?;
        let mut brought_up = false;
        let ports = match crate::regtest::run(&["up".to_string()]) {
            Ok(()) => {
                brought_up = true;
                match read_p2p_ports(&root) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        eprintln!(
                            "ui-shots: could not read harness ports ({e}); the data scenes will E2E-SKIP"
                        );
                        None
                    }
                }
            }
            Err(e) => {
                eprintln!("ui-shots: regtest up failed ({e}); the data scenes will E2E-SKIP");
                None
            }
        };
        let electrum = match ports {
            Some(_) => match crate::regtest::electrum_endpoints() {
                Ok(e) => Some(e),
                Err(e) => {
                    eprintln!(
                        "ui-shots: regtest electrum failed ({e}); the asset scenes will show unverified metadata"
                    );
                    None
                }
            },
            None => None,
        };
        let result = match ports {
            Some(ports) => run_ui_shots_with_ports(rest, &ports, electrum.as_deref()),
            // No usable harness: run anyway — the data scenes print `E2E-SKIP:`
            // and the offline scenes still render.
            None => run_ui_shots_without_ports(rest),
        };
        if brought_up {
            // Always take the harness down again, even on a red run (0 stray nodes).
            match crate::regtest::run(&["down".to_string()]) {
                Ok(()) => println!("ui-shots: regtest harness down"),
                Err(e) => eprintln!("ui-shots: regtest down failed: {e}"),
            }
        }
        result
    } else {
        run_bin("rl-gui", "ui_shots", rest)
    }
}

/// Run the `ui_shots` binary without regtest ports (the offline world only; the
/// data scenes print `E2E-SKIP:`).
fn run_ui_shots_without_ports(rest: &[String]) -> Result<(), String> {
    let root = paths::repo_root()?;
    let mut cmd = Command::new("cargo");
    cmd.current_dir(&root)
        .arg("run")
        .arg("-p")
        .arg("rl-gui")
        .arg("--bin")
        .arg("ui_shots");
    // `--` separates cargo's own flags from the binary's arguments (P5-T2).
    cmd.arg("--");
    for a in rest {
        cmd.arg(a);
    }
    let st = cmd
        .status()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    if !st.success() {
        return Err("cargo run -p rl-gui --bin ui_shots exited non-zero".to_string());
    }
    Ok(())
}

/// Run the `ui_shots` binary with `RL_SHOTS_REGTEST_PORTS` set (the ports the
/// caller handed us, or the harness the runner brought up), and
/// `RL_SHOTS_REGTEST_ELECTRUM` when the regtest Electrum server is up (P6-X85).
fn run_ui_shots_with_ports(
    rest: &[String],
    ports: &str,
    electrum: Option<&str>,
) -> Result<(), String> {
    let root = paths::repo_root()?;
    let mut cmd = Command::new("cargo");
    cmd.current_dir(&root)
        .arg("run")
        .arg("-p")
        .arg("rl-gui")
        .arg("--bin")
        .arg("ui_shots")
        .env("RL_SHOTS_REGTEST_PORTS", ports);
    if let Some(e) = electrum {
        cmd.env("RL_SHOTS_REGTEST_ELECTRUM", e);
    }
    // `--` separates cargo's own flags from the binary's arguments (P5-T2).
    cmd.arg("--");
    for a in rest {
        cmd.arg(a);
    }
    let st = cmd
        .status()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    if !st.success() {
        return Err("cargo run -p rl-gui --bin ui_shots exited non-zero".to_string());
    }
    Ok(())
}

/// The node P2P ports out of the regtest env json (`tools/regtest/regtest-env.json`,
/// or `$RAPTOR_LITE_ENV_JSON`): the `"p2p_port": <n>` values in order, as
/// `127.0.0.1:<n>` pairs (the same hand parse `crates/rl-gui/tests/support` does —
/// xtask has no serde dependency).
fn read_p2p_ports(root: &Path) -> Result<String, String> {
    let path = match std::env::var("RAPTOR_LITE_ENV_JSON") {
        Ok(p) => {
            let p = std::path::PathBuf::from(p);
            if p.is_file() {
                p
            } else {
                root.join("tools/regtest/regtest-env.json")
            }
        }
        Err(_) => root.join("tools/regtest/regtest-env.json"),
    };
    let text =
        std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut ports = Vec::new();
    let mut rest = text.as_str();
    while let Some(i) = rest.find("\"p2p_port\"") {
        let after = &rest[i + "\"p2p_port\"".len()..];
        let after = after.trim_start();
        let after = after
            .strip_prefix(':')
            .ok_or_else(|| "no : after \"p2p_port\"".to_string())?;
        // The harness writes indented JSON (`"p2p_port": <n>`): trim the space
        // after the colon before taking the digits.
        let digits: String = after
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let n: u16 = digits
            .parse()
            .map_err(|_| format!("p2p_port not a u16: {digits}"))?;
        ports.push(format!("127.0.0.1:{n}"));
        rest = after;
    }
    if ports.is_empty() {
        return Err(format!("{} lists no node P2P ports", path.display()));
    }
    Ok(ports.join(","))
}

fn is_safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::suite_argv;
    use std::ffi::OsString;
    use std::path::Path;

    /// P6-E5: extra args after the name are forwarded verbatim and in order
    /// (`mainnet-ro --only sync` → script + `--only sync`).
    #[test]
    fn suite_forwards_extra_args_in_order() {
        let argv = suite_argv(
            Path::new("/x/mainnet-ro.sh"),
            &[
                "mainnet-ro".to_string(),
                "--only".to_string(),
                "sync".to_string(),
            ],
        );
        assert_eq!(
            argv,
            vec![
                OsString::from("/x/mainnet-ro.sh"),
                OsString::from("--only"),
                OsString::from("sync"),
            ]
        );
    }

    /// No extra args → the script only (the gate's existing call shape).
    #[test]
    fn suite_with_no_extra_args_is_script_only() {
        let argv = suite_argv(Path::new("/x/fuzz-smoke.sh"), &["fuzz-smoke".to_string()]);
        assert_eq!(argv, vec![OsString::from("/x/fuzz-smoke.sh")]);
    }
}
