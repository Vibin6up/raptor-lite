//! P3-A2-2 live acceptance for `cl_probe` (Card P3-A2-2, spec §5.2 step 6).
//!
//! Live acceptance tests (they run in the gate: they need a live network
//! and/or the regtest harness — `cargo xtask regtest up` plus the local
//! read-only mainnet node for (a)). (b) and (c) share the one regtest env,
//! so all three serialize on [`LIVE_LOCK`] instead of running concurrently:
//!
//! ```sh
//! cargo test -p rl-spv --test chainlock_live -- --exact <name> --test-threads=1
//! ```
//!
//! - `mainnet_best_chainlock_verifies_not_live` (a): the node's best
//!   ChainLock verifies against its historical quorum; `live == false`.
//! - `regtest_chainlocked_tip_live` (b): harness default env — the best
//!   CL verifies and `live` matches the `cl_live_window` arithmetic on
//!   the probed tip (`live: true` on a fresh env). Env must be up
//!   (`cargo xtask regtest up`).
//! - `regtest_mode_mainnet_not_live` (c): after `regtest mode mainnet` +
//!   30 mined blocks, the same probe reports "not live". Restores
//!   `mode full` afterwards.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rl_spv::params::REGTEST;

/// (a) Mainnet oracle + cookie of the local read-only mainnet node.
const MAINNET_ORACLE: &str = "127.0.0.1:18776";
const MAINNET_COOKIE: &str = ".cache/raptor-lite/p0-04-node/.cookie";

/// Serializes the three live tests: (b) and (c) share the one regtest env
/// (and (c) switches its spork mode), so they must not run concurrently.
/// Poison-tolerant: a panicking holder must not take the other tests down.
static LIVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_live() -> std::sync::MutexGuard<'static, ()> {
    LIVE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn probe_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cl_probe")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("rl-clprobe-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn run_probe(args: &[&str]) -> Output {
    Command::new(probe_bin())
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("spawn cl_probe: {e}"))
}

fn parse_json(out: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(out).unwrap_or(serde_json::Value::Null)
}

/// Seeds file from explorer.raptoreum.com getsmartnodes, port 10226 only
/// (network rule). Returns the path of the written seed file. Fetches via
/// `curl` (the endpoint is HTTPS; no TLS client dep in this crate).
fn mainnet_seeds_file() -> PathBuf {
    let out = Command::new("curl")
        .args([
            "-sS",
            "-m",
            "30",
            "https://explorer.raptoreum.com/api/getsmartnodes",
        ])
        .output()
        .expect("spawn curl");
    assert!(
        out.status.success(),
        "curl getsmartnodes failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The endpoint returns a bare JSON array of nodes with `ip` +
    // `address` ("host:port") fields.
    let body = String::from_utf8_lossy(&out.stdout).into_owned();
    let v: serde_json::Value =
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("parse getsmartnodes: {e}"));
    let arr = if v.is_array() {
        v.clone()
    } else {
        v.get("result").cloned().unwrap_or(v)
    };
    let mut lines = Vec::new();
    for item in arr.as_array().cloned().unwrap_or_default() {
        let ip = item
            .get("ip")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();
        let (host, port): (String, u16) = match item.get("address").and_then(|x| x.as_str()) {
            Some(a) => match a.rsplit_once(':') {
                Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok() => {
                    (h.to_string(), p.parse().unwrap())
                }
                _ => (ip.clone(), 0),
            },
            None => (ip.clone(), 0),
        };
        if host.is_empty() {
            continue;
        }
        if port != 10226 {
            continue; // mainnet peers are 10226 only
        }
        lines.push(format!("{host}:{port}"));
    }
    assert!(lines.len() >= 3, "too few 10226 seeds: {}", lines.len());
    let f = fresh_dir("seeds").join("seeds.txt");
    std::fs::write(&f, lines.join("\n") + "\n").unwrap();
    f
}

#[test]
fn mainnet_best_chainlock_verifies_not_live() {
    let _lock = lock_live();
    let cookie = Path::new(std::env::var("HOME").as_ref().unwrap()).join(MAINNET_COOKIE);
    assert!(cookie.is_file(), "cookie missing: {}", cookie.display());
    let seeds = mainnet_seeds_file();
    let dir = fresh_dir("mainnet");
    let args = [
        "--chain",
        "mainnet",
        "--seeds",
        seeds.to_str().unwrap(),
        "--dir",
        dir.to_str().unwrap(),
        "--oracle",
        MAINNET_ORACLE,
        "--cookie-file",
        cookie.to_str().unwrap(),
    ];
    let out = run_probe(&args);
    eprintln!("cl_probe stdout: {}", String::from_utf8_lossy(&out.stdout));
    eprintln!("cl_probe stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v = parse_json(&String::from_utf8_lossy(&out.stdout));
    // The card pins the historical best ChainLock of the moment.
    assert_eq!(
        v.get("height").and_then(|x| x.as_u64()),
        Some(1_122_354),
        "height: {v}"
    );
    assert_eq!(
        v.get("verified").and_then(|x| x.as_bool()),
        Some(true),
        "verified: {v}"
    );
    assert_eq!(
        v.get("live").and_then(|x| x.as_bool()),
        Some(false),
        "live: {v}"
    );
    assert!(out.status.success(), "exit code: {:?}", out.status.code());
}

fn regtest_env() -> serde_json::Value {
    let p = repo_root().join("tools/regtest/regtest-env.json");
    let body = std::fs::read_to_string(&p)
        .unwrap_or_else(|e| panic!("read {}: {e} (run `cargo xtask regtest up`)", p.display()));
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("parse env.json: {e}"))
}

fn run_regtest_probe(env: &serde_json::Value, tag: &str) -> (Output, serde_json::Value) {
    let faucet = env.get("faucet").cloned().unwrap();
    let rpc_port = faucet.get("rpc_port").and_then(|x| x.as_u64()).unwrap() as u16;
    // as_str: Value's Display renders JSON (quoted strings) — the auth must
    // be the raw USER:PASS or Core rejects the Basic header (403, empty body).
    let rpc_user = faucet["rpc_user"].as_str().unwrap_or_default();
    let rpc_pass = faucet["rpc_password"].as_str().unwrap_or_default();
    let rpc = format!("{rpc_user}:{rpc_pass}");
    // Pick a smartnode, not nodes[0] (the controller): the harness freezes
    // mocktime, so Core's CLSIG trickle fires once at connect and never
    // again on a non-smartnode (net_processing.cpp `fSendTrickle`).
    let smart = env["nodes"]
        .as_array()
        .and_then(|ns| ns.iter().find(|n| n["role"] == "smartnode").cloned())
        .expect("smartnode in env.json");
    let p2p = smart["p2p_port"].as_u64().unwrap() as u16;
    let seeds_dir = fresh_dir("seeds");
    let seeds = seeds_dir.join("seeds.txt");
    std::fs::write(&seeds, format!("127.0.0.1:{p2p}\n")).unwrap();
    let dir = fresh_dir(tag);
    let oracle = format!("127.0.0.1:{rpc_port}");
    let args = [
        "--chain",
        "regtest",
        "--seeds",
        seeds.to_str().unwrap(),
        "--dir",
        dir.to_str().unwrap(),
        "--oracle",
        oracle.as_str(),
        "--rpc",
        rpc.as_str(),
    ];
    let out = run_probe(&args);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    (out, parse_json(&stdout))
}

#[test]
fn regtest_chainlocked_tip_live() {
    let _lock = lock_live();
    let st = xtask_regtest("status", &[]);
    assert!(st.status.success(), "regtest status failed (env up?)");
    let st = parse_json(&String::from_utf8_lossy(&st.stdout));
    assert_eq!(
        st.get("up").and_then(|x| x.as_bool()),
        Some(true),
        "regtest env down: {st}"
    );
    let env = regtest_env();
    let (out, v) = run_regtest_probe(&env, "regtest");
    eprintln!("cl_probe stdout: {}", String::from_utf8_lossy(&out.stdout));
    eprintln!("cl_probe stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        v.get("verified").and_then(|x| x.as_bool()),
        Some(true),
        "verified: {v}"
    );
    let cl_height = v.get("height").and_then(|x| x.as_u64()).unwrap_or(0);
    let tip = v.get("tip").and_then(|x| x.as_u64()).unwrap_or(0);
    assert!(cl_height > 0, "probe reported no CL height: {v}");
    // `live` ⇔ the probed best CL is within `cl_live_window` of the probed
    // tip. A fresh env (tip == CL height) yields the pinned acceptance
    // `live: true`; after (c) or any later mining the tip drifts ahead and
    // the same probe must report `live: false` — assert the arithmetic on
    // the probe's own numbers, not the env state, so the test holds in
    // either test order and across gate runs.
    let expected_live = tip.saturating_sub(cl_height) <= u64::from(REGTEST.cl_live_window);
    assert_eq!(
        v.get("live").and_then(|x| x.as_bool()),
        Some(expected_live),
        "live (window {}, tip {}, cl {cl_height}): {v}",
        REGTEST.cl_live_window,
        tip
    );
    assert!(out.status.success(), "exit code: {:?}", out.status.code());
}

/// xtask regtest verb (runs from the repo root of this worktree).
fn xtask_regtest(verb: &str, extra: &[&str]) -> Output {
    let mut cmd = vec!["run", "--package", "xtask", "--", "regtest", verb];
    cmd.extend_from_slice(extra);
    let out = Command::new("cargo")
        .args(&cmd)
        .current_dir(repo_root())
        .output()
        .unwrap();
    if !out.status.success() {
        eprintln!("xtask {verb}: {}", String::from_utf8_lossy(&out.stderr));
    }
    out
}

#[test]
fn regtest_mode_mainnet_not_live() {
    let _lock = lock_live();
    // Switch to mainnet mode (ChainLocks stop) and mine 30 blocks.
    let o = xtask_regtest("mode", &["mainnet"]);
    assert!(o.status.success(), "mode mainnet failed");
    let o = xtask_regtest("mine", &["30"]);
    assert!(o.status.success(), "mine 30 failed");
    // Re-read env (chainlock field still names the pre-switch CL'd tip).
    let env = regtest_env();
    let (out, v) = run_regtest_probe(&env, "mode-mainnet");
    eprintln!("cl_probe stdout: {}", String::from_utf8_lossy(&out.stdout));
    eprintln!("cl_probe stderr: {}", String::from_utf8_lossy(&out.stderr));
    // Restore the harness default so later cards see a live-chainlock env.
    let o = xtask_regtest("mode", &["full"]);
    assert!(o.status.success(), "mode full (restore) failed");
    if v.is_null() {
        // Probe exited before printing JSON: acceptable only if the node
        // reports no best chainlock at all in mainnet mode.
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("no best chainlock"),
            "unexpected failure: {err}"
        );
    } else {
        assert_eq!(
            v.get("verified").and_then(|x| x.as_bool()),
            Some(true),
            "verified: {v}"
        );
        assert_eq!(
            v.get("live").and_then(|x| x.as_bool()),
            Some(false),
            "not live: {v}"
        );
    }
}
