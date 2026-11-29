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
//! 6. An uncompressed imported key: own address, sync sees the coin, sweep
//!    (full mode: the fund's IS lock is asserted as in 1, P6-W37).
//! 7. Two-step unlock (P6-V18): a wallet with 2FA turned on through the
//!    Core API in-process; a wrong code sends nothing, the right code by
//!    `--code` and by `$RL_2FA_CODE` sends.
//! 8. P6-X83 (X56 review): `send` prints its caveat once. Every endpoint
//!    sits behind a relay that drops the node's `inv` frames, so no echo
//!    arrives and the broadcast comes back Unconfirmed after its 30 s budget.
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
//! an `E2E-SKIP:` marker and passes — bring one up with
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

/// P6-V42 (finding 070 item 5): an early return's marker goes straight to
/// stderr, past libtest's output capture, so a plain `cargo test` shows what
/// did not run (`eprintln!` output of a passing test is swallowed). The gates
/// run `--nocapture` and see the same line either way.
macro_rules! early_return {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

use assert_cmd::Command;
use rl_core::Chain;
use rl_core::api::{Core, CoreConfig, SecretString};
use rl_core::totp::{TotpSecret, step_at};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const PASSWORD: &str = "Rv8#nTq3!wLs";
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

/// llmq_test `dkgInterval` (tools/regtest/rl_env.py `LLMQ_TEST_DKG_INTERVAL`):
/// a DKG session starts at `height % 30 == 0` and its commitment can be mined
/// only at offsets 10..=18 of the session (`dkgMiningWindowStart/End`, Core
/// `CQuorumBlockProcessor::IsMiningPhase`).
const LLMQ_TEST_DKG_INTERVAL: u64 = 30;

/// Is `tip` an IS-lock-safe funding tip (P6-W33; the product side is P6-X16)?
/// Safe means `tip % 30` in 0..=9 or 26..=29: no llmq_test commitment can be
/// mined in the 8 blocks up to such a tip.
///
/// Why: Core's signer takes the lock's quorum from the pool at `tip - 8`
/// (`SIGN_HEIGHT_OFFSET`), while the verifier (Core's, and the wallet's rl-spv
/// `IsdLockChecker::check`) searches only the pools at `signHeight` (the tip,
/// inside the lock's cycle) and `signHeight - 30`. A commitment mined in
/// `(tip - 8, tip]` makes the first pool differ from the signer's, so the lock
/// rests on the second pass. At Core level that pass misses too when the two
/// newest commitments landed less than 30 blocks apart (a late DKG under
/// load): Core drops the lock as well. Before P6-X16 the wallet's second pass
/// also missed with commitments a normal 30 apart (`SmlSync::quorums_at` dated
/// each quorum to the first diff that listed it): P6-W33's G0 dropped the lock
/// that way ("isdlock rejected by every quorum", tip 885, `% 30 = 15`, cycle
/// 870), and P6-W33b's scratch mutation (fund at the tip that just mined a
/// commitment) brought it back at tip 311 (commitments mined at 311 and 281).
/// Commitments land only at offsets 10..=18, so from a safe tip both sides use
/// the same pool and the lock never rests on the second pass.
///
/// Test-only. P6-X16 fixes the wallet's half; the Core-level window stays, so
/// keep this (and [`settle_to_islock_safe_tip`], called before the scenario 1
/// and 6 funds) while those scenarios assert the lock strictly.
fn islock_safe_tip(tip: u64) -> bool {
    let off = tip % LLMQ_TEST_DKG_INTERVAL;
    off <= 9 || off >= 26
}

/// node0's tip height.
fn tip_height(nodes: &[Node]) -> u64 {
    rpc(&nodes[0], "getblockcount", json!([]))
        .ok()
        .and_then(|v| v.as_u64())
        .expect("node0 answers getblockcount")
}

/// The mined heights of node0's llmq_test pool (`quorum list`, newest first;
/// `quorum info 100 <hash>` names each commitment's `minedBlock`), for the
/// funding log line. Best effort: "?" where an RPC does not answer.
fn llmq_test_mined_heights(nodes: &[Node]) -> String {
    let list = rpc(&nodes[0], "quorum", json!(["list"])).unwrap_or(Value::Null);
    let hashes = list
        .get("llmq_test")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let heights: Vec<String> = hashes
        .iter()
        .filter_map(Value::as_str)
        .map(|q| {
            rpc(&nodes[0], "quorum", json!(["info", 100, q]))
                .ok()
                .and_then(|i| {
                    i.get("minedBlock")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .and_then(|b| rpc(&nodes[0], "getblockheader", json!([b])).ok())
                .and_then(|h| h.get("height").and_then(Value::as_u64))
                .map_or_else(|| "?".to_string(), |h| h.to_string())
        })
        .collect();
    if heights.is_empty() {
        "?".to_string()
    } else {
        heights.join(", ")
    }
}

/// Settle, then bring the tip into the [`islock_safe_tip`] window before a fund
/// whose IS lock the scenario asserts (P6-W33). From an offset in 10..=25
/// it steps one block at a time to offset 26 on the e2e cadence (clock +3 s,
/// mine 1), so a DKG in progress keeps its pace, then settles again. settle
/// mines 5-block batches while the ChainLock lags and can carry the tip on, so
/// it loops until a settled tip is safe; offset 26 leaves 14 safe blocks for
/// that. Logs the funding tip and the pool's mined heights. Returns the tip.
fn settle_to_islock_safe_tip(nodes: &[Node], label: &str) -> u64 {
    for _ in 0..4 {
        settle();
        let tip = tip_height(nodes);
        let off = tip % LLMQ_TEST_DKG_INTERVAL;
        if islock_safe_tip(tip) {
            println!(
                "[{label}] funding at tip {tip} (tip % 30 = {off}; IS-lock safe window \
                 0-9 / 26-29, P6-W33); llmq_test commitments mined at {}",
                llmq_test_mined_heights(nodes)
            );
            return tip;
        }
        for _ in off..26 {
            mocktime(3);
            mine(1);
        }
    }
    panic!("{label}: no IS-lock-safe settled tip after 4 rounds (P6-W33)");
}

// ---------------------------------------------------------------------------
// CLI plumbing

/// The built `rl-cli` binary, hermetic (no ambient data-dir/password leak).
fn cli(args: &[&str]) -> std::process::Output {
    cli_env(args, &[])
}

/// [`cli`] with extra environment variables (P6-V18: `RL_2FA_CODE`).
fn cli_env(args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let mut c = Command::cargo_bin("rl-cli").expect("rl-cli binary is built by cargo test");
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c.env_remove("RL_2FA_CODE");
    // stdin is closed (never a terminal): a code prompt is an error, not a wait.
    for (k, v) in env {
        c.env(k, v);
    }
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
/// 5 on its timeout — the panic message says where we stand. Returns the
/// run's stderr (the runtime's mempool / finality lines) so a caller can
/// show why a fact did not land in this run (P6-W33).
fn sync(dir: &str, endpoints: &str) -> String {
    let t0 = std::time::Instant::now();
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
    let took = t0.elapsed();
    // Kept for red runs: the sync JSON names the height the wallet stopped at,
    // so a mesh relay race (stale tip) is visible straight in the test output.
    // The duration feeds the P4F-21 cost note (watch-set size vs sync time).
    eprintln!(
        "[e2e] sync --json: {} ({} ms)",
        String::from_utf8_lossy(&out.stdout),
        took.as_millis()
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
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// How long [`wait_instant_locked`] keeps re-syncing for a lock that node0
/// already holds (P6-W33). A sync takes ~7-10 s on an idle harness, so 90 s
/// is several syncs; a lock that never reaches the wallet still fails.
const LOCK_SYNC_BUDGET: std::time::Duration = std::time::Duration::from_secs(90);

/// The runtime's stderr lines that say what happened to a lock in one sync
/// run: the mempool phase (peers, spork 2, settle, dropped IS locks: each
/// line says `mempool`, a dropped lock also `isdlock`) and finality (`live:
/// chainlock …`, the tip's ChainLock). Matched by these names, not by a bare
/// "lock", which also took every "block" (and "unlock") line and buried the
/// lock lines (P6-W37).
const LOCK_LINE_KEYS: [&str; 7] = [
    "mempool",
    "isdlock",
    "islock",
    "instantsend",
    "instant lock",
    "chainlock",
    "finality",
];

/// The [`LOCK_LINE_KEYS`] lines of one sync run's stderr.
fn lock_lines(stderr: &str) -> String {
    stderr
        .lines()
        .filter(|l| {
            let l = l.to_ascii_lowercase();
            LOCK_LINE_KEYS.iter().any(|k| l.contains(k))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// [`lock_lines`] of each sync run, separated by `--`.
fn runs_lock_lines(runs: &[String]) -> String {
    runs.iter()
        .map(|s| lock_lines(s))
        .collect::<Vec<_>>()
        .join("\n--\n")
}

/// P6-W37 (offline, no harness): [`lock_lines`] keeps the mempool phase,
/// the dropped IS locks and the ChainLock line of a sync run (the shapes
/// P6-W33b's diagnostics printed), and drops the runtime's "block",
/// "unlock" and file-lock lines that a bare "lock" match took.
#[test]
fn lock_lines_keep_the_lock_lines_and_drop_block_lines() {
    let kept = [
        "live: chainlock accepted at 311 (event Finalized(Hash256([30, 13])))",
        "live mempool: 311 stored headers, spork 2 active (4 peers' filters)",
        "live mempool: peer up 127.0.0.1:13855",
        "mempool: isdlock dropped (peer 0): txid 07de2d53, cycle height 300 (tip 311): \
         isdlock rejected by every quorum (peer 0): txid 07de2d53",
        "mempool: quiet after 3.3s — confirming rescan",
        "live mempool: settled after 6.3s, 2 events, 2 locks dropped",
    ];
    let dropped = [
        "hidden-catchup: height 305: bad block (Timeout); will retry",
        "scan-resolve: height 306: block failed verification (BadMerkle); the cap stands",
        "live: pruned 40 headers below 270 (base is now 270)",
        "raptor-lite: pending WAL checkpoint still busy on lock: database is locked",
        "raptor-lite: could not save the 2FA hint: denied",
    ];
    let stderr = [&kept[..2], &dropped[..], &kept[2..]].concat().join("\n");
    assert_eq!(lock_lines(&stderr), kept.join("\n"));
}

/// Full mode only, once node0 holds the fund tx's IS lock: the wallet's row
/// must come to carry `instant_locked` (P6-W33). A one-shot `sync` records
/// what its mempool phase sees in one bounded settle (two ~3 s quiet windows,
/// 20 s cap); a lock its peers do not announce, or that it does not verify,
/// in that window is not in that run. The lock is not lost: the next sync's
/// `mempool` request gets the tx and its lock again (Core sends a lock inv
/// after each matching mempool tx) and the runtime records it on the Pending
/// row. Loaded G0 runs (load 9-10) had the first sync miss it (the row read
/// "unconfirmed 0/6" without the flag); that one-shot assertion was the
/// flake. So re-sync until the row carries the lock, within
/// [`LOCK_SYNC_BUDGET`]; a lock that never reaches the wallet still fails,
/// with each run's lock lines. Each retry first moves the mocked clock 3 s,
/// like every harness wait for a lock (`wait_fund_lock`). Nothing is mined
/// while we wait, so the row must keep the pre-block word throughout.
/// `first` is the stderr of the sync the caller just ran.
fn wait_instant_locked(dir: &str, endpoints: &str, txid: &str, first: String) -> Value {
    let t0 = std::time::Instant::now();
    let mut runs = vec![first];
    loop {
        let row = row_for(dir, txid);
        assert_eq!(
            row["status"].as_str().unwrap_or_default(),
            "unconfirmed 0/6",
            "the fund tx stays pre-block while the wallet waits for its lock: {row}"
        );
        if row["instant_locked"] == Value::Bool(true) {
            if runs.len() > 1 {
                eprintln!(
                    "[e2e] IS lock for {txid} recorded on sync {} ({} ms after the first); \
                     earlier runs' lock lines:\n{}",
                    runs.len(),
                    t0.elapsed().as_millis(),
                    runs_lock_lines(&runs[..runs.len() - 1])
                );
            }
            return row;
        }
        assert!(
            t0.elapsed() < LOCK_SYNC_BUDGET,
            "the IS lock rides the instant_locked field: node0 holds the lock on {txid}, but \
             the wallet's row still lacks it after {} syncs over {} s: {row}\n\
             each run's lock lines:\n{}",
            runs.len(),
            t0.elapsed().as_secs(),
            runs_lock_lines(&runs)
        );
        mocktime(3);
        std::thread::sleep(std::time::Duration::from_secs(2));
        runs.push(sync(dir, endpoints));
    }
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

/// Poll `sync` until the row reads "confirmed" (the P6-BADGE-2 user word
/// for a six-deep / chainlocked row — bounded like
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
        if last == "confirmed" {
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
// the six scenarios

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
    // is a no-op when the tip is already chainlocked. It then steps to an
    // IS-lock-safe tip (P6-W33): a lock signed within 8 blocks after a fresh
    // llmq_test commitment rests on the verifier's second pass, which can miss.
    settle_to_islock_safe_tip(nodes, "scenario 1");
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

    let first = sync(dir, endpoints);
    assert_eq!(
        row_status(dir, &txid),
        "unconfirmed 0/6",
        "fund tx must be instant (locked, unmined) before any mine — the P6-BADGE-2 \
         word for the pre-block state"
    );
    // The IS lock rides the instant_locked field: the row must come to carry
    // it before any mine (P6-W33: a loaded gate may need a second sync).
    let row = wait_instant_locked(dir, endpoints, &txid, first);
    assert_eq!(
        row["net_sats"].as_i64().unwrap_or(0),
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
    assert_eq!(
        row_status(dir, &txid),
        "confirmed",
        "chainlocked tip ⇒ confirmed"
    );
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
        "unconfirmed 0/6",
        "seen but not mined ⇒ unconfirmed 0/6"
    );

    // A non-IS-locked tx only mines once it is 600 s old on the mocked
    // clock: age it, then confirm in one block (the fund tx must land —
    // P4-T5-F1; here the lock wait times out and the age path carries it).
    mocktime(700);
    mine_tx(&[&txid]);
    sync(dir, endpoints);
    // The 6-confirmation rule stays tested: at one confirmation the row is
    // mined but NOT confirmed (under six), so the wait below must earn the
    // promotion (P4F-T1).
    assert_eq!(row_status(dir, &txid), "unconfirmed 1/6");

    // PoW-final at 6 confirmations (§5.13): five more blocks.
    for _ in 0..5 {
        mocktime(60);
        mine(1);
    }
    // One sync right after mining can return before the audit pool has
    // verified headers through h+5 (P4-G-F2): poll until confirmed (P4F-T1).
    wait_final(dir, &txid, endpoints);
    assert_eq!(
        row_status(dir, &txid),
        "confirmed",
        "6 confirmations ⇒ confirmed in mainnet mode"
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
    // P6-V06 (finding 004, the owner, 11-22): no --fee-rate and no stored
    // setting → the Minimum preset, 1 sat/vB: the fee is the size in sats.
    let size = v["draft"]["size_bytes"].as_u64().unwrap_or(0);
    assert!(size > 0, "the draft carries its size: {v}");
    assert_eq!(fee, size, "a default send pays size x 1 sat (Minimum): {v}");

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
        "unconfirmed 0/6",
        "the sent tx must still be known after the next sync (ledger OwnBroadcast row)"
    );

    // Age past the 600 s rule (no IS lock in mainnet mode), then mine it
    // (the spend tx must land — P4-T5-F1; the age path carries it).
    mocktime(700);
    mine_tx(&[&txid]);
    sync(dir, endpoints);
    assert_eq!(
        row_status(dir, &txid),
        "unconfirmed 1/6",
        "our spend must be mined (one confirmation — under six)"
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
        "unconfirmed 1/6",
        "the fresh spend must be mined (one confirmation — under six)"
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
        "unconfirmed 0/6",
        "invalidated block ⇒ back to unmined (unconfirmed 0/6)"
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
        "unconfirmed 1/6",
        "reconsider ⇒ mined again (one confirmation — under six)"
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
        "unconfirmed 1/6",
        "the address-book-broadcast spend must be mined (one confirmation — under six)"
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

/// The uncompressed WIF and its P2PKH address for the deterministic
/// 0x43×32 key (test-vectors/dumpwallet/legacy_wif.txt carries the same
/// key's MAINNET forms: WIF `KyUT…pkW`, addr
/// `RDwVL9GMJBKofJM4sA7T8aMwRnd3seDzBC`). The regtest constants are
/// pinned against rl-primitives' own prefixes in
/// `imported::tests::uncompressed_wif_gets_its_own_address`.
const UNCOMPRESSED_WIF: &str = "926YJLcfX4bErvTz4TJSZspq4G6umdKc6WnV2W8866KsQGgTj8n";
const UNCOMPRESSED_ADDR: &str = "yWqxMEQoxxeQUUpm2UiDuepa8XKNskzutx";

/// The pinned P2-B2 node capture's `dumpwallet` section
/// (`test-vectors/keys/regtest_derivation.json`): its master keys are
/// regtest-tagged (`tprv…`/`tpub…`) and carry the full HD block
/// (mnemonic → seed → xprv → xpub → counters) that a mixed-wallet
/// restore needs. Read at runtime so no key material appears in this
/// source (secret_scan), mirroring `rl-core/tests/send.rs`.
fn regtest_hd_section() -> Value {
    let v: Value = serde_json::from_str(
        &std::fs::read_to_string(repo_root().join("test-vectors/keys/regtest_derivation.json"))
            .unwrap_or_else(|e| panic!("read regtest_derivation.json: {e}")),
    )
    .unwrap_or_else(|e| panic!("parse regtest_derivation.json: {e}"));
    v.get("dumpwallet")
        .cloned()
        .unwrap_or_else(|| panic!("regtest_derivation.json has no dumpwallet section"))
}

/// P4F-4: a WIF imported WITHOUT the compression flag (33-byte payload)
/// must live on its UNCOMPRESSED (65-byte 0x04) P2PKH address — Core's
/// pre-HD wallets pay there — and `sweep` must spend that coin with the
/// uncompressed form (a 65-byte key push, 180 B input) into a fresh HD
/// address. Regression shape of finding 028: if the wallet computed the
/// compressed address for the imported key, the funded coin on
/// `UNCOMPRESSED_ADDR` is invisible — no balance, no sweep coin.
fn scenario_6_uncompressed_import_sweep(dir: &str, nodes: &[Node], endpoints: &str) {
    println!("[scenario 6] uncompressed WIF → own address → sync sees the coin → sweep");
    // A MIXED wallet in its own data dir: the HD account (the sweep
    // target) from the pinned regtest capture's full HD block, the
    // imported uncompressed key from the WIF line — `restore --file` is
    // the only path that builds one (v0: one wallet per data dir, so it
    // cannot be layered onto this run's `create` wallet).
    let w6 = format!("{dir}/w6");
    std::fs::create_dir_all(&w6).expect("w6 data dir");
    let hd = regtest_hd_section();
    let mnemonic = hd["mnemonic_line"].as_str().expect("mnemonic_line");
    let passphrase = hd["mnemonic_passphrase_line"].as_str().unwrap_or("");
    let seed = hd["hd_seed_line"].as_str().expect("hd_seed_line");
    let xprv = hd["xprv_master"].as_str().expect("xprv_master");
    let xpub = hd["xpub_master"].as_str().expect("xpub_master");
    // The dump's chain-counter lines are metadata — how many addresses
    // the SOURCE wallet had generated; the pinned capture says 1005/1004
    // (a Core keypool is 1,000 keys, so real dumps sit near 1,000). This
    // e2e writes the capture's REAL counters (P4F-21): the sweep target
    // is the first unallocated HD index — the restored counter itself,
    // send.rs sweep step 5 — so the swept coin lands at external index
    // 1005. PLAN §3.13: the dump's chain counters give the exact scan
    // range — the runtime seeds the gap policy from the persisted
    // counters on open/create/restore (`wallet_runtime.rs
    // seed_gap_from_counters`), so the window covers 0..1054 external /
    // 0..1053 internal and the swept coin at 1005 is watched and reaches
    // Confirmed. Pre-P4F-21 the window was 0..50 every process and this
    // coin stayed Pending forever (the P4F-4 live finding). The pinned
    // capture's KEYS (mnemonic/seed/xprv/xpub) are used untouched.
    let (ext, inten): (u64, u64) = (1005, 1004);
    let dump = format!(
        "# Wallet dump created by Raptoreum Core v2.0.04.01-unk\n\
         # * Created on 2026-10-29T16:15:15Z\n\
         # * Best block at time of backup was 0 (b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0),\n\
         #   mined on 2021-02-26T20:00:00Z\n\
         \n\
         # mnemonic: {mnemonic}\n\
         # mnemonic passphrase: {passphrase}\n\
         \n\
         # HD seed: {seed}\n\
         \n\
         # extended private masterkey: {xprv}\n\
         # extended public masterkey: {xpub}\n\
         \n\
         # external chain counter: {ext}\n\
         # internal chain counter: {inten}\n\
         \n\
         {UNCOMPRESSED_WIF} 2026-10-29T16:15:15Z reserve=1 # addr={UNCOMPRESSED_ADDR}\n\
         \n\
         # End of dump\n"
    );
    std::fs::write(format!("{w6}/dump.txt"), dump).expect("dump file");
    let out = cli(&[
        "restore",
        "--data-dir",
        &w6,
        "--network",
        "regtest",
        "--password",
        PASSWORD,
        "--file",
        &format!("{w6}/dump.txt"),
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "restore (mnemonic + uncompressed WIF) failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(json_stdout(&out).get("ok"), Some(&Value::Bool(true)));

    // Inherited balance: repeated scenario-6 runs share the pinned
    // addresses on one harness chain, so an earlier run's swept coin may
    // already sit confirmed on a sweep-target HD index (>= 1005 with the
    // real counters) that this wallet watches through its seeded gap
    // window (the persisted counters drive it, P4F-21). A fresh harness
    // starts at 0; everything below is asserted RELATIVE to what the
    // first sync sees, before this run funds anything.
    sync(&w6, endpoints);
    let inherited = confirmed_sats(&w6);
    eprintln!("[scenario 6] inherited confirmed balance before funding: {inherited} sats");

    // Fund the UNCOMPRESSED form's address. If the wallet still mapped
    // the key to its compressed form, the coin lands on an address the
    // wallet does not know and every balance below reads 0. Settle and
    // fund at an IS-lock-safe tip, as scenario 1 does (P6-W33).
    settle_to_islock_safe_tip(nodes, "scenario 6");
    let out = xtask_ok(&["fund", UNCOMPRESSED_ADDR, FUND_RTM]);
    let (txid, locked) = parse_fund(&out);
    let locked = if locked {
        true
    } else {
        // Give the lock the scenario 1 bounded fallback (the pending DKG
        // may complete only now). Never mine it unlocked: like scenario 1,
        // scenario 6 runs in full mode and asserts the lock (P6-W37).
        eprintln!(
            "[scenario 6] fund reported instantlock=false (txid={txid}); \
            settling and waiting up to 120 s for the lock"
        );
        settle();
        wait_fund_lock(nodes, &txid, 120)
    };
    // Full mode only, like scenario 1: the settle steps above need
    // ChainLocks (spork 19) and so does the chainlock wait below, so there
    // is no mainnet-mode run of scenario 6 (an `$E2E_ONLY` subset with 2 or
    // 3 but not 4 leaves the harness in mainnet mode and fails at the first
    // settle). Before P6-W37 a fund that never locked took a mainnet-mode
    // branch here and skipped every lock check.
    assert!(
        locked,
        "scenario 6 runs in full mode — the faucet tx must IS-lock: {out}"
    );

    // Sync sees the coin: the wallet owns UNCOMPRESSED_ADDR. The IS-locked
    // fund tx reads "unconfirmed 0/6" WITH the instant_locked flag before
    // its mine (scenario 1's shape; P6-BADGE-2: the lock is the flag, not a
    // word). Wait (bounded) for the flag to land (P6-W33: a loaded gate may
    // need a second sync).
    let first = sync(&w6, endpoints);
    let fund_state = row_status(&w6, &txid);
    assert_eq!(
        fund_state, "unconfirmed 0/6",
        "the fund tx must be in history as unmined after the first sync (finding 028 regression: a compressed-form address would not own the coin)"
    );
    wait_instant_locked(&w6, endpoints, &txid, first);
    assert_eq!(
        row_for(&w6, &txid)["net_sats"].as_i64().unwrap_or(0),
        1_000_000_000,
        "10 RTM credit on the uncompressed form's address"
    );
    // Instant finality: an IS-locked fund tx reads confirmed before
    // its mine (scenario 1's shape) — instant lock is the guarantee.
    assert_eq!(
        confirmed_sats(&w6),
        inherited + 1_000_000_000,
        "IS-locked ⇒ the 10 RTM already reads confirmed before the mine (plus the inherited balance)"
    );
    // The fund tx must land: mine it only once node0 holds its IS lock
    // (P4-T5-F1), as scenario 1 does. The lock makes it "confirmed" from
    // its first block.
    mine_tx(&[&txid]);
    sync(&w6, endpoints);
    let mined_state = row_status(&w6, &txid);
    assert_eq!(
        mined_state, "confirmed",
        "the IS-locked fund tx reads confirmed from its first block after mine_tx"
    );
    wait_tip_chainlocked(&w6, endpoints);
    sync(&w6, endpoints);
    assert_eq!(
        row_status(&w6, &txid),
        "confirmed",
        "chainlocked tip ⇒ confirmed"
    );

    // Sweep it: draft → confirm → broadcast, into a fresh HD address.
    let out = cli(&[
        "sweep",
        "--yes",
        "--password",
        PASSWORD,
        "--data-dir",
        &w6,
        "--network",
        "regtest",
        "--connect",
        endpoints,
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "sweep failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("confirmed"), Some(&Value::Bool(true)), "{v}");
    let stx = v["txid"]
        .as_str()
        .expect("sweep json carries the txid: {v}")
        .to_string();
    let fee = v["draft"]["miner_fee_sats"].as_u64().unwrap_or(0);
    // The draft spends exactly the coin on the uncompressed form: the
    // input is a P2PKH over the 65-byte form's hash160, and the output
    // goes to the HD account — NOT the imported key's own address.
    let in_script = v["draft"]["inputs"][0]["script_hex"]
        .as_str()
        .unwrap_or_default();
    assert!(
        in_script.starts_with("76a914"),
        "sweep input must be the P2PKH on UNCOMPRESSED_ADDR: {in_script}"
    );
    let to_addr = v["draft"]["outputs"][0]["address"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert_ne!(
        to_addr, UNCOMPRESSED_ADDR,
        "the sweep output must go to the HD account, not back to the imported key"
    );

    // Mine the sweep and check the MINED shape. The P2PKH scriptSig is
    // `<sig> <pubkey>`: a DER sig push FIRST, then the key push. For the
    // uncompressed form the key push is `41 04 …` (65 bytes, 0x04
    // prefix) — the direct proof the uncompressed form was spent, not
    // the compressed twin (`21 02/03 …`, 33 bytes).
    mine_tx(&[&stx]);
    sync(&w6, endpoints);
    // Mined at one block: "confirmed" if the IS-lock fact reached the
    // ledger row, "unconfirmed 1/6" if it is still clearing (~30 s Core
    // IS-lock clearance, the P6-BADGE-1 item-4 gap) — the old word here
    // was the ledger's "confirmed" (mined), which the count-driven words
    // cover with exactly these two.
    let stx_state = row_status(&w6, &stx);
    assert!(
        matches!(stx_state.as_str(), "confirmed" | "unconfirmed 1/6"),
        "the sweep tx must be mined after mine_tx (got '{stx_state}')"
    );
    let raw =
        rpc(&nodes[0], "getrawtransaction", json!([stx, true])).expect("getrawtransaction answers");
    let ssig = raw["vin"][0]["scriptSig"]["hex"]
        .as_str()
        .unwrap_or_default();
    let sig_push = usize::from_str_radix(&ssig[..2], 16)
        .unwrap_or_else(|e| panic!("scriptSig must start with a push length: {ssig}: {e}"));
    let key_push = ssig.get(2 + sig_push * 2..).unwrap_or("");
    assert!(
        key_push.starts_with("4104"),
        "the swept coin's scriptSig must push a 65-byte uncompressed key (0x41 0x04 …): {ssig}"
    );
    assert_eq!(
        confirmed_sats(&w6),
        inherited + 1_000_000_000 - fee,
        "after the sweep: the inherited balance plus the 10 RTM minus the miner fee"
    );
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Turn two-step unlock (2FA) on for the wallet in `dir` through the Core
/// API in-process (this test binary starts no other Core), and hand back
/// the authenticator secret. The setup's code uses the current step.
fn enable_2fa(dir: &str) -> TotpSecret {
    let core = Core::start(CoreConfig {
        data_dir: PathBuf::from(dir),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
        paranoid: false,
    })
    .expect("core starts on the scenario 7 wallet");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let pw = || SecretString::new(PASSWORD.to_string());
    rt.block_on(core.unlock(pw())).expect("unlock");
    let setup = rt
        .block_on(core.begin_second_factor_setup())
        .expect("setup begins");
    let key: String = setup
        .setup_key
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let secret = TotpSecret::from_base32(&key).expect("setup key is base32");
    let code = SecretString::new(format!("{:06}", secret.code_at_step(step_at(now_secs()))));
    let status = rt
        .block_on(core.confirm_second_factor_setup(pw(), code))
        .expect("2FA turns on");
    assert!(status.second_factor);
    rt.block_on(core.lock());
    rt.block_on(core.shutdown());
    secret
}

/// The step after now: fresh (newer than any step used so far once the
/// clock has moved past it) and inside the ±1 step window.
fn fresh_code(secret: &TotpSecret, after_step: u64) -> (String, u64) {
    // A code whose step is not newer than the last used one is refused as
    // used: wait for the clock to move on.
    while step_at(now_secs()) < after_step {
        std::thread::sleep(Duration::from_millis(500));
    }
    let step = step_at(now_secs()) + 1;
    (format!("{:06}", secret.code_at_step(step)), step)
}

fn assert_code_hidden(out: &std::process::Output, code: &str) {
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains(code),
        "the code leaked into stdout"
    );
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains(code),
        "the code leaked into stderr"
    );
}

fn scenario_7_two_step_unlock_send(dir: &str, nodes: &[Node], endpoints: &str) {
    println!("[scenario 7] two-step unlock: wrong code sends nothing; --code and RL_2FA_CODE send");
    let w7 = format!("{dir}/w7");
    std::fs::create_dir_all(&w7).expect("w7 data dir");
    let out = cli(&[
        "create",
        "--data-dir",
        &w7,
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
    // Two coins, so the second send has a confirmed one left whatever the
    // first send picks. Six blocks make them PoW-final in either harness
    // mode (an InstantSend lock is not needed).
    let addr = receive(&w7);
    settle();
    let mut funds = Vec::new();
    for _ in 0..2 {
        let out = xtask_ok(&["fund", &addr, FUND_RTM]);
        funds.push(parse_fund(&out).0);
    }
    mocktime(700);
    mine_tx(&funds.iter().map(String::as_str).collect::<Vec<_>>());
    for _ in 0..5 {
        mocktime(60);
        mine(1);
    }
    sync(&w7, endpoints);
    let pre = confirmed_sats(&w7);
    assert!(
        pre >= 2_000_000_000,
        "scenario 7 needs both 10 RTM coins confirmed (got {pre} sats)"
    );

    let secret = enable_2fa(&w7);
    let node_addr = rpc(&nodes[0], "getnewaddress", json!([]))
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .expect("node0 answers getnewaddress");
    let amount = SEND_SATS.to_string();
    let send_args = |extra: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = [
            "send",
            &node_addr,
            &amount,
            "--yes",
            "--password",
            PASSWORD,
            "--data-dir",
            &w7,
            "--network",
            "regtest",
            "--connect",
            endpoints,
            "--json",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    let run = |args: &[String], env: &[(&str, &str)]| {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        cli_env(&refs, env)
    };

    // A wrong code: refused at the unlock (exit 2), nothing sent.
    let now = step_at(now_secs());
    let taken: Vec<u32> = (now.saturating_sub(2)..=now + 2)
        .map(|s| secret.code_at_step(s))
        .collect();
    let mut w = (secret.code_at_step(now) + 500_000) % 1_000_000;
    while taken.contains(&w) {
        w = (w + 1) % 1_000_000;
    }
    let wrong = format!("{w:06}");
    let out = run(&send_args(&["--code", &wrong]), &[]);
    assert_eq!(out.status.code(), Some(2), "wrong code must refuse");
    let v = json_stdout(&out);
    assert!(v.get("txid").is_none(), "{v}");
    assert!(
        v["error"].as_str().unwrap_or("").contains("not right"),
        "{v}"
    );
    assert_code_hidden(&out, &wrong);
    assert_eq!(confirmed_sats(&w7), pre, "a refused send spends nothing");

    let in_mempool = |txid: &str| {
        rpc(&nodes[0], "getrawmempool", json!([]))
            .ok()
            .and_then(|m| m.as_array().cloned())
            .is_some_and(|a| a.iter().any(|t| t.as_str() == Some(txid)))
    };

    // The right code by --code sends.
    let (code, used) = fresh_code(&secret, 0);
    let out = run(&send_args(&["--code", &code]), &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "send with --code failed: stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_code_hidden(&out, &code);
    let v = json_stdout(&out);
    let txid = v["txid"]
        .as_str()
        .expect("send json carries the txid")
        .to_string();
    assert!(
        in_mempool(&txid),
        "the --code send reached the node mempool"
    );

    // The right code by $RL_2FA_CODE sends (a newer step: codes are
    // single-use).
    let (code, _) = fresh_code(&secret, used);
    let out = run(&send_args(&[]), &[("RL_2FA_CODE", &code)]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "send with RL_2FA_CODE failed: stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_code_hidden(&out, &code);
    let v = json_stdout(&out);
    let txid2 = v["txid"]
        .as_str()
        .expect("send json carries the txid")
        .to_string();
    assert_ne!(txid, txid2);
    assert!(
        in_mempool(&txid2),
        "the RL_2FA_CODE send reached the node mempool"
    );

    // Mine both so the harness is left with an empty mempool.
    mocktime(700);
    mine_tx(&[&txid, &txid2]);
}

// ---------------------------------------------------------------------------
// entry

/// All seven scenarios against one live harness (or the `$E2E_ONLY`
/// subset). Without a live env json the test prints an `E2E-SKIP:` marker
/// and passes.
#[test]
fn e2e_regtest_scenarios() {
    if !env_json_path().is_file() {
        early_return!("E2E-SKIP: e2e_regtest_scenarios: no harness");
        return;
    }
    let (nodes, _mocktime) = match load_env() {
        Ok(v) => v,
        Err(e) => {
            early_return!("E2E-SKIP: e2e_regtest_scenarios: no harness ({e})");
            return;
        }
    };
    // Liveness: node0 must answer. A stale env json is a skip, not a fail
    // (the G1 gate's harness smoke fails closed first anyway).
    if rpc(&nodes[0], "getblockcount", json!([])).is_err() {
        early_return!("E2E-SKIP: e2e_regtest_scenarios: node0 does not answer");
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

    let only = only_scenarios().or(Some(vec![1, 2, 3, 4, 5, 6, 7, 8]));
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
    if want(6) {
        scenario_6_uncompressed_import_sweep(dir, &nodes, &endpoints);
    }
    if want(7) {
        scenario_7_two_step_unlock_send(dir, &nodes, &endpoints);
    }
    if want(8) {
        scenario_8_send_prints_its_caveat_once(dir, &nodes);
    }

    // Leave the harness as found: full mode, a fresh chainlocked block.
    xtask_ok(&["mode", "full"]);
    mocktime(60);
    mine(1);
    wait_tip_chainlocked(dir, &endpoints);
    println!("scenarios {only:?} green; harness restored to full mode");
}

/// P6-X83: a loopback relay in front of one node's P2P port. It passes every
/// frame both ways except the node's `inv` frames, so the wallet never sees a
/// relay echo through it. Returns the relay's port; its threads live until
/// the test process ends.
fn inv_dropping_relay(node_port: u16) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the relay binds");
    let port = listener.local_addr().expect("the relay's address").port();
    std::thread::spawn(move || {
        for wallet in listener.incoming().flatten() {
            let Ok(node) = TcpStream::connect(("127.0.0.1", node_port)) else {
                continue;
            };
            let (Ok(mut up_from), Ok(mut up_to)) = (wallet.try_clone(), node.try_clone()) else {
                continue;
            };
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut up_from, &mut up_to);
                let _ = up_to.shutdown(Shutdown::Write);
            });
            std::thread::spawn(move || {
                let _ = forward_without_inv(node, wallet);
            });
        }
    });
    port
}

/// The node-to-wallet half of [`inv_dropping_relay`]: whole P2P frames (a
/// 24-byte header: magic, 12-byte command, payload length, checksum), `inv`
/// dropped.
fn forward_without_inv(mut from: TcpStream, mut to: TcpStream) -> std::io::Result<()> {
    let mut header = [0u8; 24];
    loop {
        from.read_exact(&mut header)?;
        let len = u32::from_le_bytes([header[16], header[17], header[18], header[19]]) as usize;
        let mut payload = vec![0u8; len];
        from.read_exact(&mut payload)?;
        if &header[4..16] == b"inv\0\0\0\0\0\0\0\0\0" {
            continue;
        }
        to.write_all(&header)?;
        to.write_all(&payload)?;
    }
}

/// Scenario 8 (P6-X83, X56 review): **`send` prints its caveat once.** All
/// three endpoints sit behind [`inv_dropping_relay`]s: both senders take the
/// tx, but no relay echo reaches the wallet, so the broadcast comes back
/// Unconfirmed after its 30 s budget with one caveat, printed exactly once
/// (a second recording layer, the X56 bug, swallowed it). It runs last: the
/// relays' ports reach the address book, which scenario 5 reads.
fn scenario_8_send_prints_its_caveat_once(dir: &str, nodes: &[Node]) {
    println!("[scenario 8] send with no relay echo: the caveat prints once");
    let node_addr = rpc(&nodes[0], "getnewaddress", json!([]))
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| "getnewaddress did not return a bare address string".to_string())
        })
        .expect("node0 answers getnewaddress");
    let relayed: Vec<String> = nodes
        .iter()
        .filter(|n| n.role == "smartnode")
        .take(3)
        .map(|n| format!("127.0.0.1:{}", inv_dropping_relay(n.p2p_port)))
        .collect();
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
        &relayed.join(","),
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert_eq!(
        out.status.code(),
        Some(0),
        "the send with no relay echo failed:\nstdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let txid = stdout
        .lines()
        .find_map(|l| l.strip_prefix("broadcast: "))
        .expect("send prints the txid")
        .trim()
        .to_string();
    let printed = |caveat: &str| stdout.lines().filter(|l| l.starts_with(caveat)).count();
    assert_eq!(
        printed(rl_core::broadcast::UNCONFIRMED_WARNING),
        1,
        "the Unconfirmed caveat prints once:\n{stdout}"
    );
    assert_eq!(
        printed(rl_core::broadcast::ONE_PEER_WARNING),
        0,
        "both senders took the tx:\n{stdout}"
    );

    // Leave the mempool clean for the harness restore.
    mocktime(700);
    mine_tx(&[&txid]);
}

/// `$E2E_ONLY` ("1,2,3,4,5,6,7,8") narrows the run to a scenario subset. Unset
/// (or unparseable) defaults to the acceptance set {1, 2, 3, 4, 5, 6, 7, 8}.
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
