//! Live regtest E2E for P6-X77-f1 (X77 Fable review C1-C4): the first-scan
//! send block reads the SAVED per-wallet flag, driven through the `rl-cli`
//! binary (card body test item: "CLI restore, send refused, `rl sync`, send
//! allowed").
//!
//! Flow (one shared chain, sequential; this file leaves the harness in FULL
//! mode like its neighbours, funding only its own address):
//!  1. Scan debt node-side: 50 empty blocks, then 2 RTM to the pinned WIF
//!     address, then 2 more blocks over it — all BEFORE any wallet exists.
//!  2. A fresh data dir: `restore --wif` (the key-import entry point writes
//!     the first-scan flag, same as a words restore). The restore process
//!     exits; the first scan has not run.
//!  3. `send` WITHOUT `--connect` (no peers: the live sync line could read
//!     anything — the guard must not read it): refused, non-zero exit, with
//!     Core's own FirstScanPending sentence. A SECOND process (a restart of
//!     the same wallet) is refused too — the flag survives restarts.
//!  4. `sync --connect …` reaches steady state (exit 0): the one settled
//!     steady round the runtime declares clears the saved flag to its
//!     settled marker, and books the coin.
//!  5. The same `send` now goes (txid in the JSON, the tx in the node
//!     mempool).
//!
//! Red on the pre-f1 (X77) live-line guard: step 3 is NOT refused — a CLI
//! one-shot never syncs, so the live line reads settled there and the send
//! goes out while the first scan still runs (C1); conversely the pre-f1
//! guard refused step 5 while any catch-up ran (C2).
//!
//! Harness resolution is the same as `e2e_regtest`: `$RL_REGTEST_ENV` or the
//! default path; no env json (or a dead node) prints an `E2E-SKIP:` marker
//! and passes — bring one up with `cargo xtask regtest up`, or run under G1.

#![allow(clippy::expect_used, clippy::unwrap_used)]

macro_rules! early_return {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

use serde_json::{Value, json};
use std::path::Path;

/// Vault password (test-only, repo vectors).
const PASSWORD: &str = "Kp4!zW9#mQ2x";
/// The pinned imported key (same WIF as e2e_onescan/e2e_regtest scenario 6;
/// the regtest forms are pinned by rl-primitives `imported::tests`).
const WIF: &str = "926YJLcfX4bErvTz4TJSZspq4G6umdKc6WnV2W8866KsQGgTj8n";
const WIF_ADDR: &str = "yWqxMEQoxxeQUUpm2UiDuepa8XKNskzutx";
/// The send (sats): 1 RTM.
const SEND_SATS: u64 = 100_000_000;
/// Scan debt blocks before the coin (a fresh scan spans them).
const DEBT_BLOCKS: i64 = 50;

fn repo_root() -> std::path::PathBuf {
    // This file lives in `crates/rl-cli/tests/` — same resolution as e2e_regtest.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn env_json_path() -> std::path::PathBuf {
    match std::env::var("RL_REGTEST_ENV") {
        Ok(p) if !p.is_empty() => std::path::PathBuf::from(p),
        _ => repo_root()
            .join("tools")
            .join("regtest")
            .join("regtest-env.json"),
    }
}

#[derive(Debug, Clone)]
struct Node {
    idx: usize,
    p2p_port: u16,
    rpc_port: u16,
    rpc_user: String,
    rpc_password: String,
}

fn load_env() -> Result<Vec<Node>, String> {
    let text = std::fs::read_to_string(env_json_path()).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let mut nodes = Vec::new();
    for n in v["nodes"].as_array().ok_or("env json: no nodes")? {
        nodes.push(Node {
            idx: n["idx"].as_u64().unwrap_or(0) as usize,
            p2p_port: n["p2p_port"].as_u64().ok_or("env json: p2p_port")? as u16,
            rpc_port: n["rpc_port"].as_u64().ok_or("env json: rpc_port")? as u16,
            rpc_user: n["rpc_user"].as_str().unwrap_or_default().to_string(),
            rpc_password: n["rpc_password"].as_str().unwrap_or_default().to_string(),
        });
    }
    nodes.sort_by_key(|n| n.idx);
    Ok(nodes)
}

/// Path to the built `rl-cli` binary (the test exe sits in `<profile>/deps/`).
fn rl_cli_path() -> std::path::PathBuf {
    std::env::current_exe()
        .expect("current exe")
        .parent()
        .expect("deps dir")
        .parent()
        .expect("profile dir")
        .join("rl-cli")
}

fn cli(args: &[&str]) -> std::process::Output {
    let mut c = std::process::Command::new(rl_cli_path());
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c.env_remove("RL_2FA_CODE");
    c.args(args);
    c.output().expect("rl-cli runs")
}

fn json_stdout(out: &std::process::Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    serde_json::from_str(s.trim()).unwrap_or_else(|e| {
        panic!("strict --json stdout is not one JSON object: {e}\nstdout: {s:?}");
    })
}

fn rpc(node: &Node, method: &str, params: Value) -> Result<Value, String> {
    let body = serde_json::to_string(&json!({
        "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
    }))
    .expect("rpc body");
    let out = std::process::Command::new("curl")
        .args([
            "-s",
            "-S",
            "--max-time",
            "60",
            "-u",
            &format!("{}:{}", node.rpc_user, node.rpc_password),
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-d",
            &body,
            &format!("http://127.0.0.1:{}", node.rpc_port),
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        return Err(err.to_string());
    }
    Ok(v["result"].clone())
}

fn xtask_ok(args: &[&str]) {
    let o = std::process::Command::new("cargo")
        .args(["xtask"])
        .args(args)
        .output()
        .expect("xtask runs");
    assert!(
        o.status.success(),
        "xtask {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
}

/// Mine `n` blocks, chunked at 2 per call (one big `generatetoaddress`
/// exceeds the harness client's RPC timeout on a loaded host).
fn mine(n: i64) {
    let mut left = n;
    while left > 0 {
        let step = left.min(2);
        xtask_ok(&["regtest", "mine", &step.to_string()]);
        left -= step;
    }
}

/// Faucet-fund `addr` with `rtm` RTM (the harness `fund` verb).
fn fund(addr: &str, rtm: &str) {
    xtask_ok(&["regtest", "fund", addr, rtm]);
}

fn fresh_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rl-e2e-firstscan-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("wallet dir");
    dir
}

#[test]
fn a_restored_wallets_first_scan_flag_refuses_send_until_a_sync_settles_it() {
    let nodes = match load_env() {
        Ok(n) if !n.is_empty() => n,
        _ => {
            early_return!(
                "E2E-SKIP: no regtest env json at {:?} (bring one up with `cargo xtask regtest up`)",
                env_json_path()
            );
            return;
        }
    };
    // A dead node → skip too (the harness may be down between files).
    if rpc(&nodes[0], "getblockcount", json!([])).is_err() {
        early_return!("E2E-SKIP: harness node 0 is not answering RPC");
        return;
    }
    let endpoints: String = nodes
        .iter()
        .map(|n| format!("127.0.0.1:{}", n.p2p_port))
        .collect::<Vec<_>>()
        .join(",");

    // ---- 1. Scan debt: empty blocks, then the coin, then 2 more — all
    // before any wallet exists (a fresh first scan spans the debt). 2 RTM:
    // the final send pays 1 RTM plus its fee. ----
    mine(DEBT_BLOCKS);
    fund(WIF_ADDR, "2");
    mine(2);
    println!(
        "[x77f1] debt + 2 RTM mined to {WIF_ADDR} (node0 h{})",
        rpc(&nodes[0], "getblockcount", json!([])).unwrap()
    );

    let dir = fresh_dir("w");
    let dir_s = dir.to_str().expect("utf8 dir").to_string();

    // ---- 2. Restore the pinned WIF: the import entry point writes the
    // first-scan flag. The process exits; no scan has run. ----
    let wif_s = WIF.to_string();
    let out = cli(&[
        "restore",
        "--data-dir",
        &dir_s,
        "--network",
        "regtest",
        "--password",
        PASSWORD,
        "--wif",
        &wif_s,
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "restore --wif failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(json_stdout(&out).get("ok"), Some(&Value::Bool(true)));
    println!("[x77f1] WIF restored; first scan flag set, scan not run");

    // ---- 3. Send WITHOUT --connect: refused from the saved flag. The live
    // sync line reads whatever a CLI one-shot never synced — the guard must
    // not read it (C1). A second process (a restart) is refused too: the
    // flag survives restarts. ----
    for pass in 1..=2 {
        let out = cli(&[
            "send",
            WIF_ADDR,
            &SEND_SATS.to_string(),
            "--yes",
            "--password",
            PASSWORD,
            "--data-dir",
            &dir_s,
            "--network",
            "regtest",
            "--json",
        ]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let combined = format!("{stdout} {stderr}");
        assert_ne!(
            out.status.code(),
            Some(0),
            "send pass {pass} must be refused while the first scan flag is set:{combined}"
        );
        assert!(
            combined.contains("still syncing"),
            "send pass {pass} must carry Core's FirstScanPending sentence:{combined}"
        );
        println!(
            "[x77f1] send pass {pass} refused (exit {:?})",
            out.status.code()
        );
    }

    // ---- 4. A one-shot `sync` reaches steady state (exit 0): the settled
    // steady round clears the saved flag and books the coin. ----
    let out = cli(&[
        "sync",
        "--data-dir",
        &dir_s,
        "--network",
        "regtest",
        "--connect",
        &endpoints,
        "--timeout",
        "180s",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "sync did not reach steady state:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("synced"), Some(&Value::Bool(true)), "{v}");
    println!("[x77f1] sync settled: {v}");

    // ---- 5. The same send now goes: the flag is cleared, the coin
    // booked, the broadcast lands in the node mempool. ----
    let out = cli(&[
        "send",
        WIF_ADDR,
        &SEND_SATS.to_string(),
        "--yes",
        "--password",
        PASSWORD,
        "--data-dir",
        &dir_s,
        "--network",
        "regtest",
        "--connect",
        &endpoints,
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "send after the settled sync must go:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    let txid = v["txid"].as_str().expect("txid").to_string();
    let mempool = rpc(&nodes[0], "getrawmempool", json!([])).expect("getrawmempool");
    assert!(
        mempool
            .as_array()
            .map(|a| a.iter().any(|t| t.as_str() == Some(txid.as_str())))
            .unwrap_or(false),
        "our tx {txid} must be in the node mempool: {mempool}"
    );
    println!("[x77f1] send allowed after the sync: {txid} in the node mempool");
    let _ = std::fs::remove_dir_all(&dir);
}
