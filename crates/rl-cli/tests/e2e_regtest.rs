//! Live regtest E2E for the CLI v1 surface (card P3-B4-5).
//!
//! Drives the built `rl-cli` binary against a live regtest harness
//! (`tools/regtest`) with the operator flow PLAN §9.3 prescribes
//! (`--network regtest --connect <harness node p2p ports>`). The card's
//! five scenarios, in order (they share one live chain, so they run
//! sequentially in a single test — no parallelism):
//!
//! 1. Harness default (full mode): `receive` → Instant → Confirmed →
//!    Final (ChainLock).
//! 2. `cargo xtask regtest mode mainnet`: `receive` → Pending →
//!    Confirmed → Final at 6 confirmations (sporks 2 and 19 off).
//! 3. `send` to a node address: the tx appears in the node mempool, stays
//!    known to the next `sync` (separate process), then is mined.
//! 4. Reorg: `invalidate <block with our tx>` puts it back to Pending and
//!    rolls the balance back; `reconsider` makes it Confirmed again.
//! 5. `send` WITHOUT `--connect` (P4-T2): after a `sync --connect`, the
//!    broadcaster dials the address book's handshake-passed peers (best
//!    score first, ≤ 8) and the node — running `-acceptnonstdtxn=0`, the
//!    mainnet relay policy (P4-T2 decision 1) — accepts the tx.
//!
//! `$E2E_ONLY` ("1,2,3,4,5") narrows the run to a scenario subset; unset
//! defaults to the acceptance set {1, 2, 3, 4, 5}. The scenarios share one
//! live chain, so listed ones still run sequentially (3/5 need 1/2's funds
//! and 2's mainnet mode; 4's mainnet round-trip leaves InstantSend
//! unrecoverable on the same mesh).
//!
//! Harness resolution: `$RL_REGTEST_ENV` if set (G1's workspace gate sets
//! it to `tools/regtest/regtest-env.json` after the harness smoke step),
//! else the harness default path. No env json (or a dead node) prints
//! `SKIP (no harness)` and passes — bring one up with
//! `cargo xtask regtest up`, or run under G1.
//!
//! PLAN §4.3 keeps this test crate on `rl-cli`'s own deps only (no
//! `rl-spv`/`rl-p2p`): wallet-side observation goes through the binary
//! (`create`, `receive`, `sync --connect`, `history`, `balance`,
//! `status`) and harness-side action goes through `cargo xtask regtest`
//! verbs plus direct RPC with the node credentials from the env json.
//!
//! Clock discipline (learned by the A-lane regtest suites): quorum IS
//! signing and ChainLock relay run on the *mocked* clock, so every wait
//! for a lock advances it a little; a non-InstantSend-locked tx only
//! enters a block once it is older than 600 s on that clock, so mining
//! one ages it first. The harness is restored to full mode before exit,
//! as the suites before it left it.

// Clippy's `allow-unwrap-in-tests` (clippy.toml) only recognises
// `#[cfg(test)]` code, not this integration-test crate. The file-level
// allow restores that policy (same as rl-spv/tests/dgw_vectors.rs).
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use assert_cmd::Command;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

const PASSWORD: &str = "e2e-vault";
/// Faucet funding per receive (RTM, decimal string for the `fund` verb).
const FUND_RTM: &str = "10";
/// Scenario 3 spend (sats): 1 RTM.
const SEND_SATS: u64 = 100_000_000;
/// `sync --timeout` cap for a live harness convergence.
const SYNC_TIMEOUT: &str = "180s";

// ---------------------------------------------------------------------------
// harness plumbing

/// Repo root (this file lives in `crates/rl-cli/tests/`).
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// The env json path: `$RL_REGTEST_ENV` or the harness default.
fn env_json_path() -> PathBuf {
    if let Ok(p) = std::env::var("RL_REGTEST_ENV")
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    repo_root()
        .join("tools")
        .join("regtest")
        .join("regtest-env.json")
}

#[derive(Clone, Debug)]
struct Node {
    idx: usize,
    role: String,
    p2p_port: u16,
    rpc_port: u16,
    rpc_user: String,
    rpc_password: String,
}

/// Parse the env json (schema: `tools/regtest/rl_env.py write_env_json`).
fn load_env() -> Result<(Vec<Node>, u64), String> {
    let path = env_json_path();
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("no regtest env ({path:?}): {e} — run `cargo xtask regtest up`"))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("bad env json: {e}"))?;
    let mut nodes = Vec::new();
    for n in v["nodes"].as_array().ok_or("env json: no nodes")? {
        nodes.push(Node {
            idx: n["idx"].as_u64().unwrap_or(0) as usize,
            role: n["role"].as_str().unwrap_or_default().to_string(),
            p2p_port: n["p2p_port"].as_u64().ok_or("env json: p2p_port")? as u16,
            rpc_port: n["rpc_port"].as_u64().ok_or("env json: rpc_port")? as u16,
            rpc_user: n["rpc_user"].as_str().unwrap_or_default().to_string(),
            rpc_password: n["rpc_password"].as_str().unwrap_or_default().to_string(),
        });
    }
    nodes.sort_by_key(|n| n.idx);
    if nodes.is_empty() {
        return Err("env json: zero nodes".into());
    }
    let mocktime = v["mocktime"].as_u64().ok_or("env json: no mocktime")?;
    Ok((nodes, mocktime))
}

/// One JSON-RPC call against a node (cookie auth straight from the env
/// json — the harness owns these credentials). Returns the `result`
/// field; an RPC error (or transport failure) is an `Err`.
fn rpc(node: &Node, method: &str, params: Value) -> Result<Value, String> {
    let body = json!({ "method": method, "params": params });
    let out = std::process::Command::new("curl")
        .args([
            "-s",
            "-S",
            "--max-time",
            "60",
            "-u",
            &format!("{}:{}", node.rpc_user, node.rpc_password),
            "-H",
            "Content-Type: application/json",
            "-d",
            &body.to_string(),
            &format!("http://127.0.0.1:{}", node.rpc_port),
        ])
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "rpc {method} on node {}: curl failed: {}",
            node.idx,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| {
        format!(
            "rpc {method} on node {}: bad reply ({e}): {}",
            node.idx,
            String::from_utf8_lossy(&out.stdout)
        )
    })?;
    if v.get("error").is_some_and(|e| !e.is_null()) {
        return Err(format!("rpc {method} on node {}: {}", node.idx, v["error"]));
    }
    Ok(v["result"].clone())
}

/// `cargo xtask regtest <verb…>` from the repo root.
fn xtask(verb: &[&str]) -> (i32, String, String) {
    let mut args = vec!["run", "-q", "-p", "xtask", "--", "regtest"];
    args.extend_from_slice(verb);
    let out = std::process::Command::new("cargo")
        .args(&args)
        .current_dir(repo_root())
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Run an xtask regtest verb that must succeed.
fn xtask_ok(verb: &[&str]) -> String {
    let (code, out, err) = xtask(verb);
    assert_eq!(
        code, 0,
        "xtask regtest {verb:?} failed:\nstdout: {out}\nstderr: {err}"
    );
    out
}

/// Advance the mocked clock on every node (the `mocktime` verb computes
/// from the current tip, so consecutive calls are monotonic while a mine
/// follows each bump).
fn mocktime(secs: i64) {
    xtask_ok(&["mocktime", &secs.to_string()]);
}

/// Mine `n` blocks (the harness `mine` verb; the faucet node mines).
fn mine(n: i64) {
    xtask_ok(&["mine", &n.to_string()]);
}

/// Confirm the given txs with the harness `mine-tx` verb (P4-T5-F1): the
/// miner drops a tx that is not IS-locked and younger than 600 s on the
/// mocked clock (Core IsTxSafeForMining), so a tx the next assert needs
/// mined is mined only once node0 holds its active lock (or the verb's 3 s
/// / 601 s age paths carry it — mainnet mode never IS-locks). Prints the
/// verb's path counts (lock wait / 3 s path / 601 s path) for the run log.
fn mine_tx(txids: &[&str]) {
    let verb: Vec<&str> = std::iter::once("mine-tx")
        .chain(txids.iter().copied())
        .collect();
    let out = xtask_ok(&verb);
    println!("  [mine-tx] {out}");
}

/// Settle the harness: bring its ChainLock up to the tip (the `settle` verb
/// advances the mocked clock + mines a batch until `getbestchainlock` reaches
/// `getblockcount`; a no-op when the tip is already chainlocked). Unlike
/// `mocktime` alone, it can complete the pending quorum/DKG, so an tip left
/// beyond the last valid quorum by an earlier file's per-block mining can be
/// re-covered (P4-T5).
fn settle() {
    xtask_ok(&["settle"]);
}

/// Bounded fallback for a `fund` that reports no InstantSend lock (P4-T5-F2
/// decision 2): wait for node0's `instantlock` on the same txid, mirroring the
/// framework's `wait_for_instantlock` — the IS relay runs on the mocked clock,
/// so advance it 3 s per 0.5 s poll (test_framework.py). Budget ≈ 120 s. This
/// never mines the tx: scenario 1 is full mode, and the lock is what it tests.
fn wait_fund_lock(nodes: &[Node], txid: &str, budget_s: u64) -> bool {
    let t0 = std::time::Instant::now();
    loop {
        let locked = rpc(&nodes[0], "getrawtransaction", json!([txid, true]))
            .ok()
            .and_then(|v| v.get("instantlock").and_then(Value::as_bool))
            .unwrap_or(false);
        if locked {
            return true;
        }
        if std::time::Instant::now().duration_since(t0).as_secs() >= budget_s {
            return false;
        }
        mocktime(3);
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

// ---------------------------------------------------------------------------
// CLI plumbing

/// The built `rl-cli` binary, hermetic (no ambient data-dir/password leak).
fn cli(args: &[&str]) -> std::process::Output {
    let mut c = Command::cargo_bin("rl-cli").expect("rl-cli binary is built by cargo test");
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c.args(args);
    c.output().unwrap()
}

/// `--json` stdout is strict: exactly one object on one line.
fn json_stdout(out: &std::process::Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    serde_json::from_str(s.trim()).unwrap_or_else(|e| {
        panic!("strict --json stdout is not one JSON object: {e}\nstdout: {s:?}");
    })
}

/// A one-shot `sync --connect …` that must reach steady state (exit 0).
/// Without a wired SPV side the runtime never converges and `sync` exits
/// 5 on its timeout — the panic message says where we stand.
fn sync(dir: &str, endpoints: &str) {
    let out = cli(&[
        "sync",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--connect",
        endpoints,
        "--timeout",
        SYNC_TIMEOUT,
        "--json",
    ]);
    // Kept for red runs: the sync JSON names the height the wallet stopped at,
    // so a mesh relay race (stale tip) is visible straight in the test output.
    eprintln!(
        "[e2e] sync --json: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "sync did not reach steady state:\nstdout: {}\nstderr: {}\n(the production SPV side must be wired into rl-core for the runtime to converge)",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("synced"), Some(&Value::Bool(true)), "{v}");
}

fn history_rows(dir: &str) -> Vec<Value> {
    let out = cli(&[
        "history",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--limit",
        "50",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "history failed: stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    json_stdout(&out)["transactions"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn row_for(dir: &str, txid: &str) -> Value {
    let rows = history_rows(dir);
    let all = format!("{rows:?}");
    rows.into_iter()
        .find(|r| r["txid"].as_str() == Some(txid))
        .unwrap_or_else(|| panic!("tx {txid} not in history:\n{all}"))
}

fn row_status(dir: &str, txid: &str) -> String {
    row_for(dir, txid)["status"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn confirmed_sats(dir: &str) -> u64 {
    let out = cli(&[
        "balance",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "balance failed: stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    json_stdout(&out)["confirmed_sats"]
        .as_u64()
        .unwrap_or_else(|| panic!("balance json: {}", String::from_utf8_lossy(&out.stdout)))
}

/// Poll `sync` until the tip reports chainlocked, advancing the mocked
/// clock before every run (quorum signing runs on the mocked clock).
/// `status` is offline by design — only `sync` drives the live side — so
/// the tip can only be (re)learned by re-syncing; each poll re-runs the
/// startup sequence and reads `tip_chainlocked` out of its JSON.
///
/// P4-T5: every poll logs its `peers`/`tip`/`tip_chainlocked` so an
/// in-gate stall is visible in the test output; on failure it dumps the
/// wallet's peers table plus node0's `getblockcount`/`getbestchainlock`/
/// `quorum list` and every node's `getpeerinfo` (see
/// [`dump_chainlock_diagnostics`]) — enough to separate "the node's tip
/// isn't chainlocked yet" from "the wallet dialed 0 peers".
fn wait_tip_chainlocked(dir: &str, endpoints: &str) {
    let mut last = String::new();
    let mut last_stderr = String::new();
    for it in 0..30 {
        // Settle the harness before trusting the wallet's report: advancing the
        // mocked clock alone can never form a new quorum, so a tip left beyond
        // the last valid quorum by an earlier file's per-block mining would
        // stall this wait forever. `settle` completes the pending DKG so the
        // node's tip is chainlocked; it is a no-op (a single RPC check) when
        // the tip already is (P4-T5).
        settle();
        let out = cli(&[
            "sync",
            "--data-dir",
            dir,
            "--network",
            "regtest",
            "--connect",
            endpoints,
            "--timeout",
            SYNC_TIMEOUT,
            "--json",
        ]);
        assert!(
            out.status.success(),
            "sync during the chainlock wait failed (exit {:?}): stderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        let v = json_stdout(&out);
        let synced = v.get("synced") == Some(&Value::Bool(true));
        let peers = v.get("peers").and_then(|p| p.as_u64()).unwrap_or(0);
        let tip = v
            .get("tip_height")
            .and_then(|t| t.as_u64())
            .map(|t| t.to_string())
            .unwrap_or_else(|| "-".into());
        let cl = v.get("tip_chainlocked") == Some(&Value::Bool(true));
        last = v.to_string();
        // Keep the sync's stderr: it carries the `live: clsig …` height/hash and
        // the `chainlock verification failed:` reason, so a stall says exactly
        // which quorum the CLSIG named and why it was rejected (P4-T5).
        last_stderr = String::from_utf8_lossy(&out.stderr).to_string();
        eprintln!(
            "[e2e][chainlock-wait] iter {it}: synced={synced} peers={peers} tip={tip} tip_chainlocked={cl}"
        );
        if synced && cl {
            return;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    eprintln!("[e2e][chainlock-wait] FAILED after 30 syncs; last sync json: {last}");
    dump_chainlock_diagnostics(dir, &last_stderr);
    panic!("tip not chainlocked after 30 syncs");
}

/// Poll `sync` until the row reads "final" (bounded like
/// [`wait_tip_chainlocked`]: up to 20 syncs or 120 s).
///
/// Mainnet-mode finality (§5.13) needs 6 confs AND the PoW-audited
/// frontier to cover the 6th confirmation (h+5). Since P4-G-F2 the audit
/// runs in a background pool `synced` does not wait for, so one sync
/// straight after mining can return before the headers are audited (the
/// mark ratchets per run: each sync re-audits the gap and re-applies the
/// tip with the higher frontier, re-evaluating the final rule). Poll
/// until the ledger promotes the row (P4F-T1).
fn wait_final(dir: &str, txid: &str, endpoints: &str) {
    let t0 = std::time::Instant::now();
    let mut last = String::new();
    for it in 0..20 {
        sync(dir, endpoints);
        last = row_status(dir, txid);
        eprintln!(
            "[e2e][final-wait] iter {it}: status={last} elapsed={:?}",
            t0.elapsed()
        );
        if last == "final" {
            return;
        }
        if t0.elapsed() >= Duration::from_secs(120) {
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    panic!("row {txid} not final after 20 syncs / 120 s; last status: {last}");
}

/// P4-T5 diagnostics, run only when [`wait_tip_chainlocked`] gives up.
/// Captures (best-effort — a failing probe is reported, never panics):
/// the wallet's `peers` table (banned_until/reason), node0's tip vs
/// `getbestchainlock` (the discriminator between chainlock-lag and
/// a dial failure), every node's `getpeerinfo`, and the `rl_env` log tail.
/// Written to `$TMPDIR/p4-t5-chainlock-diag-<pid>` and mirrored to stderr.
fn dump_chainlock_diagnostics(dir: &str, last_stderr: &str) {
    let mut lines: Vec<String> = Vec::new();
    let env_text = std::fs::read_to_string(env_json_path());
    // Wallet peers table (endpoint, score, banned_until, reason).
    let peer_out = cli(&["peers", "--data-dir", dir, "--network", "regtest", "--json"]);
    lines.push(format!(
        "wallet peers --json: {}",
        if peer_out.status.success() {
            String::from_utf8_lossy(&peer_out.stdout).to_string()
        } else {
            format!(
                "<exit {:?}> {}",
                peer_out.status.code(),
                String::from_utf8_lossy(&peer_out.stderr)
            )
        }
    ));
    if let Ok((nodes, _)) = load_env() {
        let probe = |n: &Node, method: &str, params: Value| -> String {
            match rpc(n, method, params) {
                Ok(v) => format!("{method} => {v}"),
                Err(e) => format!("{method} => ERR: {e}"),
            }
        };
        lines.push(probe(&nodes[0], "getblockcount", json!([])));
        lines.push(probe(&nodes[0], "getbestchainlock", json!([])));
        lines.push(probe(&nodes[0], "quorum", json!(["list"])));
        for n in &nodes {
            match rpc(n, "getpeerinfo", json!([])) {
                Ok(v) => {
                    if let Some(arr) = v.as_array() {
                        let addrs: Vec<String> = arr
                            .iter()
                            .map(|p| {
                                format!(
                                    "{}:{}/relay={}",
                                    p["addr"],
                                    p["state"].as_str().unwrap_or("?"),
                                    p["relay"].as_bool().unwrap_or(false)
                                )
                            })
                            .collect();
                        lines.push(format!(
                            "node{}({}) getpeerinfo [{} peers]: {}",
                            n.idx,
                            n.role,
                            arr.len(),
                            addrs.join(" | ")
                        ));
                    } else {
                        lines.push(format!("node{}({}) getpeerinfo => {v}", n.idx, n.role));
                    }
                }
                Err(e) => lines.push(format!("node{}({}) getpeerinfo ERR: {e}", n.idx, n.role)),
            }
        }
    } else {
        lines.push("node0: load_env failed".to_string());
    }
    // The CLSIG the last sync tried to verify: the `live: clsig height … hash …`
    // line names the quorum/signer, and `chainlock verification failed: …` gives
    // the exact rejection reason (NoQuorumSelected = the wallet's quorum set is
    // stale; DeadlineExceeded = the SML quorum fetch ran out of time). This is
    // the discriminator Claude's 22:1x note asked for (2026-11-04).
    if !last_stderr.trim().is_empty() {
        let live: Vec<String> = last_stderr
            .lines()
            .filter(|l| l.contains("clsig") || l.contains("chainlock"))
            .map(|s| s.to_string())
            .collect();
        lines.push("last sync stderr — live CLSIG lines:".to_string());
        if live.is_empty() {
            lines.push("(none — the sync produced no chainlock/clsig stderr)".to_string());
        } else {
            lines.extend(live);
        }
    }
    // The wallet's own stored quorum set (the §3.9 pool it verifies CLSIGs and
    // ISDLOCKs against): quorum hash, llmq type, mined height. If the signing
    // quorum the CLSIG names is absent here, the SPV's set went stale as the
    // env mined past several LLMQ rotations (P4-T5 lead, 2026-11-04).
    let mut dbs: Vec<std::path::PathBuf> = Vec::new();
    collect_chain_sqlite(std::path::Path::new(dir), &mut dbs);
    if dbs.is_empty() {
        lines.push("wallet chain.sqlite: none found under the data dir".to_string());
    }
    for db in &dbs {
        let query = "SELECT hex(quorum_hash), llmq_type, height FROM quorums ORDER BY height";
        match std::process::Command::new("sqlite3")
            .arg(db)
            .arg(query)
            .output()
        {
            Ok(o) if o.status.success() => {
                let body = String::from_utf8_lossy(&o.stdout).trim_end().to_string();
                lines.push(format!(
                    "wallet quorums in {}:\n{}",
                    db.display(),
                    if body.is_empty() {
                        "(empty quorum table)".to_string()
                    } else {
                        body
                    }
                ));
            }
            Ok(o) => lines.push(format!(
                "wallet quorums in {}: ERR {:?}\n{}",
                db.display(),
                o.status.code(),
                String::from_utf8_lossy(&o.stderr)
            )),
            Err(e) => lines.push(format!(
                "wallet quorums in {}: sqlite3 unavailable: {e}",
                db.display()
            )),
        }
    }
    if let Ok(text) = env_text
        && let Ok(v) = serde_json::from_str::<Value>(&text)
        && let Some(logfile) = v["log_file"].as_str()
    {
        match std::fs::read_to_string(logfile) {
            Ok(l) => {
                lines.push("rl_env.log tail:".to_string());
                let tail: Vec<&str> = l.lines().rev().take(40).collect();
                lines.extend(tail.iter().rev().map(|s| s.to_string()));
            }
            Err(e) => lines.push(format!("rl_env.log ({logfile}): {e}")),
        }
    }
    let joined = lines.join("\n");
    let diag_path =
        std::env::temp_dir().join(format!("p4-t5-chainlock-diag-{}", std::process::id()));
    let _ = std::fs::write(&diag_path, &joined);
    eprintln!(
        "[e2e][chainlock-wait] diagnostics -> {}\n{joined}",
        diag_path.display()
    );
}

/// Collect every `chain.sqlite` under `dir` (the wallet's SPV store) so the
/// diagnostic can read its quorum table regardless of the wallet subdir layout.
fn collect_chain_sqlite(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_chain_sqlite(&p, out);
        } else if p.file_name() == Some(std::ffi::OsStr::new("chain.sqlite")) {
            out.push(p);
        }
    }
}

// ---------------------------------------------------------------------------
// the four scenarios

fn scenario_1_full_mode(dir: &str, nodes: &[Node], endpoints: &str) {
    println!("[scenario 1] full mode: receive → instant → confirmed → final (chainlock)");

    let addr = receive(dir);
    // Settle right before the faucet fund (P4-T5-F2): a prior step can leave
    // the tip beyond the last valid quorum — a DKG pending completion — so
    // the faucet spend's InstantSend lock does not form until a fresh quorum
    // re-covers the tip. Both observed failures were exactly this shape: P4-I's
    // G1 run #2 (11-06 10:33, fund tx 0756506d… no lock in 60 s) and the P4-G
    // gate run (12:20, tip @ 511 chainlocked, smoke's fresh tx IS-locked in
    // 0.5 s, 1 s later scenario 1's fund tx 1562a8d1… no lock in 60 s) — each
    // right after the `regtest e2e` smoke, on a harness the step before had
    // just used. settle() completes the pending DKG and re-covers the tip; it
    // is a no-op when the tip is already chainlocked.
    settle();
    // Faucet pays 10 RTM and waits for the InstantSend lock (full mode:
    // spork 2 on). Parse the txid out of the verb's stdout.
    let out = xtask_ok(&["fund", &addr, FUND_RTM]);
    let (txid, locked) = parse_fund(&out);
    let locked = if locked {
        true
    } else {
        // The fund's own 60 s wait missed the lock: settle once more (the
        // pending DKG may complete only now) and give node0 a bounded ~120 s
        // window to lock the same txid — the framework's wait_for_instantlock
        // contract (P4-T5-F2 decision 2). Never mine it unlocked: scenario 1
        // is full mode, and the lock is what it tests.
        eprintln!(
            "[scenario 1] fund reported instantlock=false (txid={txid}); \
            settling and waiting up to 120 s for the lock"
        );
        settle();
        wait_fund_lock(nodes, &txid, 120)
    };
    assert!(
        locked,
        "scenario 1 runs in full mode — the faucet tx must IS-lock: {out}"
    );

    sync(dir, endpoints);
    assert_eq!(
        row_status(dir, &txid),
        "instant",
        "fund tx must be instant before any mine"
    );
    assert_eq!(
        row_for(dir, &txid)["net_sats"].as_i64().unwrap_or(0),
        1_000_000_000,
        "10 RTM credit"
    );

    // The fund tx must land: mine it only once node0 holds its IS lock
    // (P4-T5-F1) — the fund verb already waited for the lock, so this
    // returns at the first poll.
    mine_tx(&[&txid]);
    sync(dir, endpoints);
    let row = row_for(dir, &txid);
    assert_eq!(
        row["status"].as_str().unwrap_or_default(),
        "confirmed",
        "{row}"
    );
    assert!(
        row["height"].is_number(),
        "mined tx carries a height: {row}"
    );

    wait_tip_chainlocked(dir, endpoints);
    sync(dir, endpoints);
    assert_eq!(row_status(dir, &txid), "final", "chainlocked tip ⇒ final");
}

fn scenario_2_mainnet(dir: &str, endpoints: &str) {
    println!("[scenario 2] mode mainnet: receive → pending → confirmed → final at 6 confs");
    xtask_ok(&["mode", "mainnet"]);

    let addr = receive(dir);
    // No InstantSend (spork 2 off): the faucet waits its 60 s IS poll and
    // reports instantlock=false.
    let out = xtask_ok(&["fund", &addr, FUND_RTM]);
    let (txid, locked) = parse_fund(&out);
    assert!(!locked, "mainnet mode must not IS-lock: {out}");

    sync(dir, endpoints);
    assert_eq!(
        row_status(dir, &txid),
        "pending",
        "seen but not mined ⇒ pending"
    );

    // A non-IS-locked tx only mines once it is 600 s old on the mocked
    // clock: age it, then confirm in one block (the fund tx must land —
    // P4-T5-F1; here the lock wait times out and the age path carries it).
    mocktime(700);
    mine_tx(&[&txid]);
    sync(dir, endpoints);
    // The 6-confirmation rule stays tested: at one confirmation the row
    // is confirmed but NOT final, so the wait below must earn the
    // promotion (P4F-T1).
    assert_eq!(row_status(dir, &txid), "confirmed");

    // PoW-final at 6 confirmations (§5.13): five more blocks.
    for _ in 0..5 {
        mocktime(60);
        mine(1);
    }
    // One sync right after mining can return before the audit pool has
    // verified headers through h+5 (P4-G-F2): poll until final (P4F-T1).
    wait_final(dir, &txid, endpoints);
    assert_eq!(
        row_status(dir, &txid),
        "final",
        "6 confirmations ⇒ final in mainnet mode"
    );
}

fn scenario_3_send(dir: &str, nodes: &[Node], endpoints: &str) {
    println!("[scenario 3] send → node mempool → mined");
    let node_addr = rpc(&nodes[0], "getnewaddress", json!([]))
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| "getnewaddress did not return a bare address string".to_string())
        })
        .expect("node0 answers getnewaddress");

    let pre = confirmed_sats(dir);
    assert!(
        pre > 0,
        "scenario 3 needs a funded wallet before the send (pre={pre} sats)"
    );
    let out = cli(&[
        "send",
        &node_addr,
        &SEND_SATS.to_string(),
        "--yes",
        "--password",
        PASSWORD,
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--connect",
        endpoints,
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "send failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("confirmed"), Some(&Value::Bool(true)), "{v}");
    let txid = v["txid"]
        .as_str()
        .expect("send json carries the txid: {v}")
        .to_string();
    let fee = v["draft"]["miner_fee_sats"].as_u64().unwrap_or(0);

    // Node-side: the broadcast reached the node mempool.
    let mempool = rpc(&nodes[0], "getrawmempool", json!([])).unwrap();
    assert!(
        mempool
            .as_array()
            .map(|a| a.iter().any(|t| t.as_str() == Some(txid.as_str())))
            .unwrap_or(false),
        "our tx {txid} must be in the node mempool: {mempool}"
    );

    // Own txs across processes (card item 4): `send` was a separate
    // process — its in-memory `OwnTxs` registry is gone. The ledger
    // `OwnBroadcast` row is what survives: this `sync` (yet another
    // process) must still know the tx, pending.
    sync(dir, endpoints);
    assert_eq!(
        row_status(dir, &txid),
        "pending",
        "the sent tx must still be known after the next sync (ledger OwnBroadcast row)"
    );

    // Age past the 600 s rule (no IS lock in mainnet mode), then mine it
    // (the spend tx must land — P4-T5-F1; the age path carries it).
    mocktime(700);
    mine_tx(&[&txid]);
    sync(dir, endpoints);
    assert_eq!(
        row_status(dir, &txid),
        "confirmed",
        "our spend must be mined"
    );
    assert_eq!(
        confirmed_sats(dir),
        pre.saturating_sub(SEND_SATS + fee),
        "confirmed balance = pre-send − spend − fee"
    );
}

fn scenario_4_reorg(dir: &str, nodes: &[Node], endpoints: &str) {
    println!(
        "[scenario 4] reorg across restarts: fresh spend → invalidate → pending + balance rollback → reconsider → confirmed"
    );
    // Mainnet mode first: spork 19 off, so EnforceBestChainLock returns
    // early and cannot reset an invalidated locked block's failure flags —
    // and a fresh block sits above any stored ChainLock, so the ChainLock
    // rule can't refuse the fork either (P3-B4-10 items 1 and 3).
    xtask_ok(&["mode", "mainnet"]);

    let pre = confirmed_sats(dir);
    assert!(
        pre > 0,
        "scenario 4 needs a funded wallet before the send (pre={pre} sats)"
    );

    // A FRESH spend (scenario 3's block can't be used: it is or lies
    // below a stored ChainLock). Confirm it in one block.
    let node_addr = rpc(&nodes[0], "getnewaddress", json!([]))
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| "getnewaddress did not return a bare address string".to_string())
        })
        .expect("node0 answers getnewaddress");
    let out = cli(&[
        "send",
        &node_addr,
        &SEND_SATS.to_string(),
        "--yes",
        "--password",
        PASSWORD,
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--connect",
        endpoints,
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "send failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("confirmed"), Some(&Value::Bool(true)), "{v}");
    let txid = v["txid"]
        .as_str()
        .expect("send json carries the txid: {v}")
        .to_string();
    let fee = v["draft"]["miner_fee_sats"].as_u64().unwrap_or(0);

    // Mainnet mode: a non-IS-locked tx mines once it is 600 s old (the
    // fresh spend must land — P4-T5-F1; the age path carries it).
    mocktime(700);
    mine_tx(&[&txid]);
    sync(dir, endpoints);
    assert_eq!(
        row_status(dir, &txid),
        "confirmed",
        "the fresh spend must be mined"
    );
    let blockhash = rpc(&nodes[0], "gettransaction", json!([txid]))
        .and_then(|v| {
            v["blockhash"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| "gettransaction has no blockhash (tx unconfirmed?)".to_string())
        })
        .expect("the spend was mined in the fresh block");

    // Invalidate the whole mesh (every node), tip falls back one block.
    xtask_ok(&["invalidate", &blockhash]);

    // Node-side: the spend is back in the mempool.
    let mempool = rpc(&nodes[0], "getrawmempool", json!([])).unwrap();
    assert!(
        mempool
            .as_array()
            .map(|a| a.iter().any(|t| t.as_str() == Some(txid.as_str())))
            .unwrap_or(false),
        "the invalidated spend must be back in the node mempool: {mempool}"
    );

    // A restarted process (fresh TipState) must detect the fork, truncate
    // the store, and roll the ledger back.
    sync(dir, endpoints);
    assert_eq!(
        row_status(dir, &txid),
        "pending",
        "invalidated block ⇒ back to pending"
    );
    // The spend's change rolled back WITH it: it is back in the wallet as a
    // pending OWN coin, and §6.4 counts own unconfirmed change in Available.
    // But a rolled-back own spend keeps its input (F7, P3-H5 decision 4),
    // which §6.4 does NOT count — so the balance is pre − input + change,
    // not pre + change. (Before the change was recorded at all, this
    // compared 0 with 0 — P3-B4-11 item 6.)
    let change: u64 = v["draft"]["outputs"]
        .as_array()
        .map(|os| {
            os.iter()
                .filter(|o| o.get("is_ours").and_then(|b| b.as_bool()) == Some(true))
                .filter_map(|o| o.get("value_sats").and_then(|n| n.as_u64()))
                .sum()
        })
        .unwrap_or(0);
    let input: u64 = v["draft"]["inputs"]
        .as_array()
        .map(|ins| {
            ins.iter()
                .filter_map(|i| i.get("value_sats").and_then(|n| n.as_u64()))
                .sum()
        })
        .unwrap_or(0);
    let expected = pre.saturating_sub(input).saturating_add(change);
    let got = confirmed_sats(dir);
    if got != expected {
        eprintln!(
            "balance after invalidate: got {got}, expected {expected} (pre={pre} - input={input} + change={change})"
        );
    }
    assert_eq!(
        got, expected,
        "a rolled-back own spend keeps its input (F7, P3-H5); the balance shows the pending change only (PLAN §6.4)"
    );

    // Reconsider: the nodes reconnect the block, tip returns.
    xtask_ok(&["reconsider", &blockhash]);
    sync(dir, endpoints);
    assert_eq!(
        row_status(dir, &txid),
        "confirmed",
        "reconsider ⇒ confirmed again"
    );
    if confirmed_sats(dir) != pre.saturating_sub(SEND_SATS + fee) {
        eprintln!(
            "balance after reconsider: got {}, expected {}",
            confirmed_sats(dir),
            pre.saturating_sub(SEND_SATS + fee)
        );
    }
    assert_eq!(
        confirmed_sats(dir),
        pre.saturating_sub(SEND_SATS + fee),
        "the re-confirmed spend deducts again (PLAN §6.3)"
    );

    // Leave the harness full-mode like scenario 2: InstantSend does not
    // come back on the same harness after a mainnet round-trip, so each
    // full E2E run needs a fresh harness (`regtest down && up`).
    xtask_ok(&["mode", "full"]);
}

fn scenario_5_send_without_connect(dir: &str, nodes: &[Node], endpoints: &str) {
    println!(
        "[scenario 5] send WITHOUT --connect: the address book (from sync --connect) is the broadcaster"
    );
    let node_addr = rpc(&nodes[0], "getnewaddress", json!([]))
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| "getnewaddress did not return a bare address string".to_string())
        })
        .expect("node0 answers getnewaddress");

    let pre = confirmed_sats(dir);
    assert!(
        pre > 0,
        "scenario 5 needs a funded wallet before the send (pre={pre} sats)"
    );

    // `sync --connect` writes the address book (chain.sqlite `peers` table):
    // one record per dialed smartnode with last-handshake time + score.
    sync(dir, endpoints);

    // NO `--connect`: regtest has no embedded seeds, so the broadcaster
    // must come from the address book (P4-T2 decision 2 + the 2026-11-03
    // tier decision — handshooked rows first, then never-handshooked
    // rows; the /16 bookkeeping cap leaves a loopback peer handshaken but
    // recorded with `last_handshake = 0`, so the unhandshooked tier
    // supplies the broadcaster's third endpoint). A successful broadcast
    // therefore proves the book fallback wired the broadcaster. The node
    // runs with `-acceptnonstdtxn=0` (P4-T2 decision 1), so acceptance
    // also proves the wallet build is standard under the mainnet relay
    // policy.
    let out = cli(&[
        "send",
        &node_addr,
        &SEND_SATS.to_string(),
        "--yes",
        "--password",
        PASSWORD,
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "send without --connect failed (the address book must have carried it):\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("confirmed"), Some(&Value::Bool(true)), "{v}");
    let txid = v["txid"]
        .as_str()
        .expect("send json carries the txid: {v}")
        .to_string();
    let fee = v["draft"]["miner_fee_sats"].as_u64().unwrap_or(0);

    // Node-side: the broadcast reached the node mempool (accepted as
    // standard).
    let mempool = rpc(&nodes[0], "getrawmempool", json!([])).unwrap();
    assert!(
        mempool
            .as_array()
            .map(|a| a.iter().any(|t| t.as_str() == Some(txid.as_str())))
            .unwrap_or(false),
        "our tx {txid} must be in the node mempool: {mempool}"
    );

    // Same tail as scenario 3: age past the 600 s rule, mine, confirm
    // (the broadcast spend must land — P4-T5-F1; the age path carries it).
    mocktime(700);
    mine_tx(&[&txid]);
    sync(dir, endpoints);
    assert_eq!(
        row_status(dir, &txid),
        "confirmed",
        "the address-book-broadcast spend must be mined"
    );
    assert_eq!(
        confirmed_sats(dir),
        pre.saturating_sub(SEND_SATS + fee),
        "confirmed balance = pre-send − spend − fee"
    );
}

/// `receive --json` → the new address (HD derivation needs no unlock).
fn receive(dir: &str) -> String {
    let out = cli(&[
        "receive",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "receive failed: stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    v["address"]
        .as_str()
        .expect("receive json carries the address")
        .to_string()
}

/// Parse `fund ok txid=<64hex> instantlock=<bool>` from the verb stdout.
fn parse_fund(out: &str) -> (String, bool) {
    let line = out
        .lines()
        .find(|l| l.starts_with("fund ok"))
        .unwrap_or(out);
    let mut txid = String::new();
    let mut locked = false;
    for tok in line.split_whitespace() {
        if let Some(t) = tok.strip_prefix("txid=") {
            txid = t.to_string();
        } else if let Some(l) = tok.strip_prefix("instantlock=") {
            locked = l.eq_ignore_ascii_case("true");
        }
    }
    assert_eq!(txid.len(), 64, "fund stdout missing a 64-char txid: {line}");
    (txid, locked)
}

// ---------------------------------------------------------------------------
// entry

/// All four scenarios against one live harness (or the `$E2E_ONLY`
/// subset). Without a live env json the test prints `SKIP (no harness)`
/// and passes.
#[test]
fn e2e_regtest_scenarios() {
    if !env_json_path().is_file() {
        println!("SKIP (no harness)");
        return;
    }
    let (nodes, _mocktime) = match load_env() {
        Ok(v) => v,
        Err(e) => {
            println!("SKIP (no harness: {e})");
            return;
        }
    };
    // Liveness: node0 must answer. A stale env json is a skip, not a fail
    // (the G1 gate's harness smoke fails closed first anyway).
    if rpc(&nodes[0], "getblockcount", json!([])).is_err() {
        println!("SKIP (no harness: node0 does not answer)");
        return;
    }

    // Three smartnode P2P ports feed `--connect` (the broadcaster's first
    // two peers take the tx, the third confirms the relay echo).
    let endpoints: Vec<String> = nodes
        .iter()
        .filter(|n| n.role == "smartnode")
        .take(3)
        .map(|n| format!("127.0.0.1:{}", n.p2p_port))
        .collect();
    assert_eq!(endpoints.len(), 3, "the harness has five nodes: {nodes:?}");
    let endpoints = endpoints.join(",");

    // Fresh wallet data dir for this run (temp dirs are ours alone).
    let dir_path = std::env::temp_dir().join(format!("rl-e2e-regtest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let dir = dir_path.to_str().unwrap();

    // `create --json` prints the one-time mnemonic — never echo stdout.
    let out = cli(&[
        "create",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--password",
        PASSWORD,
        "--json",
    ]);
    assert!(
        out.status.success(),
        "create failed: stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(json_stdout(&out).get("ok"), Some(&Value::Bool(true)));

    let only = only_scenarios().or(Some(vec![1, 2, 3, 4, 5]));
    let want = |n: u32| only.as_deref().is_some_and(|v| v.contains(&n));
    if want(1) {
        scenario_1_full_mode(dir, &nodes, &endpoints);
    }
    if want(2) {
        scenario_2_mainnet(dir, &endpoints);
    }
    if want(3) {
        scenario_3_send(dir, &nodes, &endpoints);
    }
    if want(4) {
        scenario_4_reorg(dir, &nodes, &endpoints);
    }
    if want(5) {
        scenario_5_send_without_connect(dir, &nodes, &endpoints);
    }

    // Leave the harness as found: full mode, a fresh chainlocked block.
    xtask_ok(&["mode", "full"]);
    mocktime(60);
    mine(1);
    wait_tip_chainlocked(dir, &endpoints);
    println!("scenarios {only:?} green; harness restored to full mode");
}

/// `$E2E_ONLY` ("1,2,3,4,5") narrows the run to a scenario subset. Unset
/// (or unparseable) defaults to the acceptance set {1, 2, 3, 4, 5}.
/// Scenario 4 (reorg across restarts) needs a FRESH harness per full run:
/// its mainnet round-trip leaves InstantSend unrecoverable on the same
/// mesh, so run `regtest down && up` between full runs.
fn only_scenarios() -> Option<Vec<u32>> {
    let raw = std::env::var("E2E_ONLY").ok()?;
    let set: Vec<u32> = raw
        .split(',')
        .filter_map(|p| p.trim().parse().ok())
        .collect();
    if set.is_empty() { None } else { Some(set) }
}
