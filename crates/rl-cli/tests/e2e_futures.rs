//! Live regtest E2E for futures (type-7 coins) on regtest: blocks and
//! mocktime (card P4-B1-3E), against one live harness
//! (`tools/regtest`, `cargo xtask regtest up`). The scenarios share one
//! chain, so they run sequentially in a single test.
//!
//! # Node-side proof (decision 1 — P4-B1-3's design, kept)
//! Wallet B is the shared throwaway WIF (`import --file`), and the
//! faucet node signs spends of B's outputs via `importprivkey`. A
//! premature spend of a locked output is **rejected by the node** with
//! the Core consensus reason `bad-txns-premature-spend-of-future`; once
//! mature, the SAME explicit-input spend is accepted — on the blocks
//! path (scenario 1), the mocktime path (scenario 2), and a future
//! received from the faucet (scenario 3). The explicit-input raw-tx
//! builder (`createrawtransaction` → `signrawtransactionwithwallet` →
//! `sendrawtransaction`) is the workaround for the NODE-side proof.
//!
//! # Wallet-side proof (decision 2 — BLOCKS path) and (P4-B1-F2) TIME
//! path
//! HD wallet A self-sends a future to ITS OWN fresh address (scenario
//! 4, block-only; scenario 5, time-only). The ledger records the coin
//! from A's own broadcast and decodes the type-7 triggers; before
//! maturity / before the lock fires, a normal `send` of an amount that
//! needs that coin fails as insufficient funds (coin selection
//! excludes it). The post-maturity / post-lock wallet-side selection
//! proof (the same `send` selecting the coin and the node accepting it)
//! is written by scenarios 4/5 now that the Core's merkleblock gap is
//! bridged: `CMerkleBlock` (src/merkleblock.cpp 37-53) still
//! bloom-tests only version-3 txs of type {normal, provider 1-4,
//! coinbase}, so a type-7 future is absent from every filtered block —
//! but the sync loop's hidden-tx catch-up (P4-B1-F5, run once after
//! startup and on every steady-state round, after `pump` and before
//! `tick`) fetches the FULL block, proves it against the stored
//! header's merkle root (P4-B1-F4) and books the waiting hidden txs
//! `Mined`, so the ledger row confirms like any normal coin. The
//! node-side matured-spend accept is proven by scenarios 1-3.
//! P4-B1-F2 landed the wallet-side time trigger wiring
//! (`Ledger::note_header_times` called from rl-core's ScanTx/Tip/Gone
//! arms with the verified header time, pruned to bounded storage): the
//! trigger LOGIC — a restored time-only future matures at the recorded
//! header time, the wallet's clock follows `setmocktime`, a header
//! ahead of the wall never unlocks early, noted tips stay bounded — is
//! pinned by `crates/rl-wallet/tests/future_spend.rs` and
//! `crates/rl-core/tests/header_times.rs`; scenario 5 pins the
//! time-trigger decode, ledger stability across a mocktime-advanced
//! mine, and the post-lock selection on regtest.
//!
//! # Fees (decision 3)
//! Every `future send` draft is asserted against the node's own spork-22
//! value (`spork show`): the LOW byte × COIN (Core `getFutureFees`). The
//! harness opens spork 22 at 25600 = 0x6400 → 0 RTM futures fee here
//! (the HIGH byte is the 100 RTM asset fee); spec 05's 100 RTM live
//! vector is 25700 = 0x6464.
//!
//! # The time trigger (P4-B1-F2 landed)
//! The wallet's time trigger is `now − confirmed_time ≥ lock_time`.
//! P4-B1-F2 records the VERIFYING header time on every confirmed
//! height (rl-core's ScanTx/Tip/Gone arms call `Ledger::note_header_times`
//! after the stored header hashes to the event's block id), pruned to
//! bounded storage (wallet-mine heights + the newest entry).
//! `confirmed_time` is thus the block's nTime (not the ingest wall
//! clock) and `now` (`effective_now`) is the wall clock capped by the
//! newest recorded header time — so on regtest the wallet follows the
//! mocked chain clock (`setmocktime`) once a block with it is mined,
//! agreeing with the node's `validateFutureCoin`. P4-B1-F7 closes the
//! remaining gap: the startup Headers phase notes the stored tip
//! header's time and each steady round retries the read for a `Tip`
//! whose dat row lagged the event — the tip's verified time reaches the
//! ledger EVERY sync, so the wallet's clock advances with no wallet
//! activity at all (a bare tip block suffices; scenario 5's trigger
//! mine is EMPTY). Scenario 2 pins the
//! NODE side of that agreement (`mocktime <decoded duration + 1>` +
//! mine 1 matures the coin on the node: reject before, accept after);
//! scenario 5 pins the
//! wallet side of the whole agreement — the decode, the stability, and
//! the post-lock selection (see the wallet-side proof section above).
//!
//! `$FUTURES_ONLY` ("1,2,3,4,5") narrows the run to a scenario subset;
//! unset defaults to all five. No env json (or a dead node) prints
//! an `E2E-SKIP:` marker and passes — bring one up with
//! `cargo xtask regtest up` (or run under the rl-cli gate).
//!
//! PLAN §4.3 keeps this test crate on `rl-cli`'s own deps only:
//! wallet-side observation goes through the built binary (`create`,
//! `import`, `receive`, `sync --connect`, `balance`, `future`, `send`),
//! harness-side action through `cargo xtask regtest` verbs and direct RPC
//! with the node credentials from the env json.

// Clippy's `allow-unwrap-in-tests` (clippy.toml) only recognises
// `#[cfg(test)]` code, not this integration-test crate. The file-level
// allow restores that policy (same as e2e_regtest.rs).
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
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const PASSWORD: &str = "Rv8#nTq3!wLs";
/// `sync --timeout` cap for a live harness convergence.
const SYNC_TIMEOUT: &str = "180s";
/// One whole RTM in satoshis.
const COIN_SATS: u64 = 100_000_000;
/// Future amount for scenarios 1/2/4: 10 RTM.
const FUTURE_SATS: u64 = 1_000_000_000;
/// Future amount for the faucet-side future (scenario 3): 5 RTM.
const FAUCET_FUTURE_SATS: u64 = 500_000_000;
/// Scenario 4's normal-send amount, OVER the wallet's confirmed balance:
/// it can only be paid with the matured future coin (5 RTM of which).
const SELF_SEND_EXTRA_SATS: u64 = 500_000_000;
/// One-time throwaway regtest key (WIF, regtest prefix 0xEF, compressed)
/// shared between wallet B and the faucet node — never a mainnet secret;
/// passed by file/RPC parameter only, never printed.
const WIF: &str = "cUUk4QYK8Bd7LXPBCWrczcB6Kfa8vT6nyrV24sKpvAz7PHR6ns2B";
/// Funding for wallet A: four 10 RTM future payments (scenarios
/// 2/1/4/5) + miner fees + margin (harness spork-22 fee is 0 RTM).
const FUND_RTM: &str = "230";
/// Faucet wallet balance (RTM) required before the scenarios spend out:
/// funding A (230) + scenario 3 (105) + margin.
const FAUCET_MIN_RTM: f64 = 350.0;
/// Core consensus reject reason for a premature future spend
/// (`src/consensus/tx_verify.cpp`, `validateFutureCoin`).
const PREMATURE_REASON: &str = "bad-txns-premature-spend-of-future";

// ---------------------------------------------------------------------------
// harness plumbing (same pattern as e2e_regtest.rs)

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
/// field; an RPC error (or transport failure) is an `Err` carrying the
/// node's error message (that is how the reject reason is observed).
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
        let err = &v["error"];
        return Err(format!(
            "{} {}",
            err["code"],
            err["message"].as_str().unwrap_or("?")
        ));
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

/// Advance the mocked clock on every node (`mocktime SECS` computes from
/// the current tip's block time, so consecutive calls are monotonic).
fn mocktime(secs: i64) {
    xtask_ok(&["mocktime", &secs.to_string()]);
}

/// Unix seconds → `YYYY-MM-DDTHH:MM:SSZ` (the test crate has no date
/// dependency; the same Hinnant civil walk as the CLI's parser).
fn iso_utc(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    let rem = ts.rem_euclid(86_400);
    let z = days + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60
    )
}

/// The ISO-8601 instant `--after-time` takes for a DURATION of ~`secs`
/// (P4F-1, finding 001): wall-clock now + `secs`. The CLI converts the
/// instant to a duration against ITS OWN wall clock, so the resulting
/// `lock_time` is ~`secs` (±1–2 s of process scheduling between here and
/// the CLI parse). The harness's 2021-era mock clock only matters to the
/// trigger itself: the coin matures at `confirmed_time + lock_time` on
/// the mocked clock, which `mocktime` advances below. (An instant 600 s
/// past the harness mocktime would sit YEARS in the wallet's past — the
/// conversion refuses it as "in the past".)
fn after_time_iso(secs: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    iso_utc(now + secs)
}

/// Mine `n` blocks (the faucet node mines; rewards to its wallet,
/// immature for 100 confirmations).
fn mine(n: i64) {
    xtask_ok(&["mine", &n.to_string()]);
}

/// Confirm the given txs with the harness `mine-tx` verb (P4-T5-F1): the
/// miner drops a tx that is not IS-locked and younger than 600 s on the
/// mocked clock (Core IsTxSafeForMining), so a tx the next assert needs
/// mined is mined only once node0 holds its active lock. Prints the verb's
/// path counts (lock wait / 3 s path / 601 s path) for the run log.
fn mine_tx(txids: &[&str]) {
    let verb: Vec<&str> = std::iter::once("mine-tx")
        .chain(txids.iter().copied())
        .collect();
    let out = xtask_ok(&verb);
    println!("  [mine-tx] {out}");
}

/// Wait until `txid` sits in node0's mempool. Wallet broadcasts travel
/// P2P through the smartnodes while `mine` builds blocks on the
/// controller — mining before propagation completes would leave the
/// coin unconfirmed, and every later spend of it would reject with
/// `bad-txns-unable-to-block-index-for-future` (mem-pool coin,
/// `nHeight = -1`) instead of the intended check.
fn wait_mempool(nodes: &[Node], txid: &str, what: &str) {
    for attempt in 0..120 {
        let m = rpc(&nodes[0], "getrawmempool", json!([]))
            .unwrap_or_else(|e| panic!("getrawmempool: {e}"));
        if m.as_array()
            .is_some_and(|v| v.iter().any(|t| t.as_str() == Some(txid)))
        {
            return;
        }
        if attempt < 119 {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
    let m =
        rpc(&nodes[0], "getrawmempool", json!([])).unwrap_or_else(|e| panic!("getrawmempool: {e}"));
    panic!("{what}: {txid} not in node0's mempool after 30 s: {m}");
}

/// Wait until a FAUCET-LOCAL broadcast is InstantSend-locked. The IS
/// relay runs on the mocked clock: with `setmocktime` pinning "now",
/// quorum work stalls until the clock advances — the harness's own
/// `fund` verb bumps it +3 s per poll while waiting for a lock. This
/// matters because the miner will not include a mempool tx that is
/// neither IS-locked nor older than 10 min (`IsTxSafeForMining`,
/// `WAIT_FOR_ISLOCK_TIMEOUT` in quorums_chainlocks.cpp) — a
/// node0-local spend mined before its lock would silently stay in the
/// mempool and its confirmation-dependent asserts would fail.
fn wait_islock(nodes: &[Node], txid: &str, what: &str) {
    let tip = rpc(&nodes[0], "getbestblockhash", json!([]))
        .unwrap_or_else(|e| panic!("getbestblockhash: {e}"));
    let blk =
        rpc(&nodes[0], "getblock", json!([tip, true])).unwrap_or_else(|e| panic!("getblock: {e}"));
    let base: i64 = blk["time"]
        .as_i64()
        .unwrap_or_else(|| panic!("tip block has no time: {blk}"));
    // Seed from the node's CURRENT mocked clock (getblocktemplate's
    // `curtime`) so an earlier advance — e.g. scenario 5's `mocktime 700`,
    // which must reach the trigger block's timestamp — is never rewound.
    // The bumps stay monotonic, as `mock_bump` in rl_env.py requires:
    // re-targeting from the tip's block time would jump BACKWARD past a
    // prior advance and strand the very block the advance was meant to
    // pin (run-6: the trigger block landed at tip+3, not tip+700).
    let tmpl = rpc(
        &nodes[0],
        "getblocktemplate",
        json!([{"rules": ["segwit"]}]),
    )
    .unwrap_or_else(|e| panic!("getblocktemplate: {e}"));
    let cur: i64 = tmpl["curtime"]
        .as_i64()
        .unwrap_or_else(|| panic!("getblocktemplate has no curtime: {tmpl}"));
    let mut target = i64::max(base, cur);
    for _ in 1..=200i64 {
        let r = rpc(&nodes[0], "getrawtransaction", json!([txid, true]))
            .unwrap_or_else(|e| panic!("getrawtransaction {txid}: {e}"));
        if r["instantlock"].as_bool() == Some(true) {
            return;
        }
        // Advance the mock clock on every node (+3 s per poll, as the
        // `fund` verb does) so the IS quorum can sign the lock.
        target += 3;
        for n in nodes {
            rpc(n, "setmocktime", json!([target]))
                .unwrap_or_else(|e| panic!("setmocktime on node {}: {e}", n.idx));
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    panic!("{what}: {txid} not IS-locked after 100 s of +3 s mocktime bumps");
}

/// Locate the vout paying exactly `sats` in `txid`. This fork's wallet
/// emits the CHANGE output first and the destination second (verified
/// on regtest: the fund tx and a future `sendtoaddress` both put
/// change at vout 0), so the future's index must not be assumed.
fn vout_of_value(nodes: &[Node], txid: &str, sats: u64) -> u32 {
    let r = rpc(&nodes[0], "getrawtransaction", json!([txid, true]))
        .unwrap_or_else(|e| panic!("getrawtransaction {txid}: {e}"));
    for (i, o) in r["vout"]
        .as_array()
        .expect("vout array present")
        .iter()
        .enumerate()
    {
        let sat = o["valueSat"].as_u64().or_else(|| {
            o["value"]
                .as_f64()
                .map(|v| (v * COIN_SATS as f64).round() as u64)
        });
        if sat == Some(sats) {
            return i as u32;
        }
    }
    panic!("no vout worth {sats} sats in {txid}: {r}");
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

fn cli_json_ok(args: &[&str]) -> Value {
    let out = cli(args);
    assert!(
        out.status.success(),
        "rl-cli {args:?} failed: stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    json_stdout(&out)
}

/// A one-shot `sync --connect …` that must reach steady state (exit 0).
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
    eprintln!(
        "[e2e-futures] sync {dir}: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "sync did not reach steady state:\nstdout: {}\\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("synced"), Some(&Value::Bool(true)), "{v}");
}

/// `balance --json` fields we assert on. No `--password`: query commands
/// have no password arg, and the wallet-side proof runs on HD wallet A,
/// which attributes coins while locked (xpub derivation).
fn balance(dir: &str) -> Value {
    cli_json_ok(&[
        "balance",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--json",
    ])
}

fn balance_field(dir: &str, field: &str) -> u64 {
    balance(dir)[field]
        .as_u64()
        .unwrap_or_else(|| panic!("{field} missing from balance: {}", balance(dir)))
}

/// A's TOTAL holdings in sats: confirmed, unconfirmed, future-locked and
/// maturing (P6-X36: rewards under 101 confirmations, their own bucket).
/// A self-sent future moves value between these buckets; only the fee
/// may leave the wallet, so a fee-less special send keeps this exact.
fn total_holding(dir: &str) -> u64 {
    let b = balance(dir);
    [
        "confirmed_sats",
        "unconfirmed_sats",
        "future_locked_sats",
        "maturing_sats",
    ]
    .iter()
    .map(|f| b[*f].as_u64().unwrap_or_else(|| panic!("{f} missing: {b}")))
    .sum()
}

/// The node's current tip height.
fn node_tip(nodes: &[Node]) -> u64 {
    rpc(&nodes[0], "getblockcount", json!([]))
        .and_then(|v| {
            v.as_u64()
                .ok_or_else(|| "getblockcount has no number".to_string())
        })
        .unwrap_or_else(|e| panic!("getblockcount failed: {e}"))
}

/// `future list --json` → the `locks` array. No `--password`: query
/// commands have no password arg (see `balance`).
fn future_locks(dir: &str) -> Vec<Value> {
    let v = cli_json_ok(&[
        "future",
        "list",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--json",
    ]);
    v["locks"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("future list has no locks: {v}"))
}

/// The lock entry for `txid` (panics with the whole list on a miss).
fn lock_for(dir: &str, txid: &str) -> Value {
    let locks = future_locks(dir);
    match locks.iter().find(|l| l["txid"].as_str() == Some(txid)) {
        Some(l) => l.clone(),
        None => panic!("tx {txid} not in future list: {locks:?}"),
    }
}

/// Poll `future list` until `txid` appears (or the 30 s deadline — the
/// same polling idiom as `wait_mempool`). The full-block catch-up
/// (P4-B1-F5) books a type-7 future out of its mined block on the
/// wallet's steady rounds, and the FIRST read right after `sync` can
/// predate the catch-up completing; every `future list` starts its own
/// Core and runs another sync round, so the polls drive the catch-up
/// forward. Re-reads after further activity keep using `lock_for`.
fn wait_lock(dir: &str, txid: &str) -> Value {
    for attempt in 0..60 {
        let locks = future_locks(dir);
        if let Some(l) = locks.iter().find(|l| l["txid"].as_str() == Some(txid)) {
            return l.clone();
        }
        if attempt < 59 {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }
    let locks = future_locks(dir);
    panic!("tx {txid} not in future list within 30 s: {locks:?}");
}

/// `receive --json` → the fresh external address. For wallet B (WIF) this
/// is the imported key's P2PKH address (`derive_external` falls back to
/// the imported key when there is no xpub row). The `--password` unlocks
/// the keychain — required for imported-key wallets (the imported keys
/// only exist in process memory once unlocked); harmless for HD wallets.
fn receive(dir: &str) -> String {
    let v = cli_json_ok(&[
        "receive",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--password",
        PASSWORD,
        "--json",
    ]);
    v["address"]
        .as_str()
        .expect("receive json carries the address")
        .to_string()
}

/// Create wallet A (HD mnemonic; its stdout mnemonic is never echoed).
fn create_wallet(dir: &str) {
    let v = cli_json_ok(&[
        "create",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--password",
        PASSWORD,
        "--json",
    ]);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
}

/// Restore wallet B from the shared WIF: `import --file` on a fresh data
/// dir (v0: one wallet per dir; `import` is the WIF-restore variant).
fn import_wallet(dir: &str) {
    let wif_path = Path::new(dir).join("wif.txt");
    std::fs::write(&wif_path, format!("{WIF}\n")).unwrap();
    let v = cli_json_ok(&[
        "import",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--password",
        PASSWORD,
        wif_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(v.get("ok"), Some(&Value::Bool(true)));
}

/// `fund ADDR AMT` (faucet send; waits for the InstantSend lock).
fn fund(addr: &str, rtm: &str) -> String {
    let out = xtask_ok(&["fund", addr, rtm]);
    // The verb prints "fund ok txid=<txid> instantlock=<bool>"; the txid is
    // what a must-mine confirming mine_tx (P4-T5-F1) needs.
    let txid = out
        .lines()
        .find(|l| l.starts_with("fund ok"))
        .and_then(|l| l.split_whitespace().find_map(|t| t.strip_prefix("txid=")))
        .unwrap_or_else(|| panic!("fund stdout carries no txid: {out}"))
        .to_string();
    assert_eq!(txid.len(), 64, "fund txid is not 64 chars: {out}");
    txid
}

/// `future send` with `--yes --json` → the broadcast txid. Asserts the
/// draft carried the NODE's spork-22 futures fee (see
/// `node_futures_fee_rt`) above the miner fee. Before returning it
/// waits for the broadcast to be InstantSend-locked (`wait_islock`), so
/// the caller's confirming mine can never skip the tx.
fn future_send(
    nodes: &[Node],
    dir: &str,
    to: &str,
    amount: u64,
    trigger: &[&str],
) -> (String, u64) {
    let amount_s = amount.to_string();
    let mut args = vec![
        "future",
        "send",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--to",
        to,
        "--amount",
        &amount_s,
        "--password",
        PASSWORD,
        "--yes",
        "--json",
    ];
    args.extend_from_slice(trigger);
    let v = cli_json_ok(&args);
    assert_eq!(v.get("confirmed"), Some(&Value::Bool(true)), "{v}");
    let draft = &v["draft"];
    let fee_rt = node_futures_fee_rt(nodes);
    assert_eq!(
        draft["special_fee_sats"].as_u64(),
        Some(fee_rt as u64 * COIN_SATS),
        "draft special fee must match the node's spork-22 futures fee ({fee_rt} RTM): {draft}"
    );
    if !draft["warnings"]
        .as_array()
        .expect("draft carries warnings")
        .iter()
        .any(|w| {
            w.as_str()
                .is_some_and(|w| w.contains("RTM in network fees"))
        })
    {
        panic!("draft warnings do not name the futures fee: {draft}");
    }
    let txid = v["txid"]
        .as_str()
        .expect("confirmed future send returns a txid")
        .to_string();
    // Wallet A's P2P broadcast needs the same IS-lock gate as the
    // faucet-local txs BEFORE any confirming mine: a cold quorum (idle
    // env) signs the lock only after the mock clock advances, and the
    // miner drops mempool txs that are neither IS-locked nor 10 min
    // old — without this the confirming mine can silently skip the
    // future and the premature-spend assert then sees
    // `bad-txns-unable-to-block-index-for-future` instead of the
    // maturity reason (run 9, idle env; the fresh-env run got a warm
    // quorum and the lock landed first).
    wait_islock(nodes, &txid, "the wallet future send");
    // The total fee the send paid: the wallet's miner fee plus the
    // spork-22 special fee — both priced by the draft this tx was
    // confirmed from.
    let fee_sats = draft["miner_fee_sats"]
        .as_u64()
        .expect("the draft carries its miner fee")
        + draft["special_fee_sats"].as_u64().unwrap_or(0);
    (txid, fee_sats)
}

/// The faucet wallet's spendable balance in RTM.
fn faucet_balance(nodes: &[Node]) -> f64 {
    rpc(&nodes[0], "getwalletinfo", json!([]))
        .and_then(|v| {
            v["balance"]
                .as_f64()
                .ok_or_else(|| "getwalletinfo has no balance".to_string())
        })
        .unwrap_or_else(|e| panic!("faucet getwalletinfo failed: {e}"))
}

/// The futures special fee (whole RTM) the NODE charges right now: the
/// LOW byte of spork 22's value (Core `getFutureFees`, `src/future/fee.cpp`)
/// read straight from the controller (`spork show`). The regtest harness
/// opens spork 22 at 25600 = 0x6400 — the HIGH byte is the asset fee
/// (100 RTM), the low byte the futures fee (0 RTM) — so the draft is
/// asserted against whatever the node itself charges, not a hardcoded
/// mainnet value (spec 05's 100 RTM live vector is 25700 = 0x6464).
fn node_futures_fee_rt(nodes: &[Node]) -> u32 {
    let v = rpc(&nodes[0], "spork", json!(["show"])).expect("spork show on the controller");
    let value = v["SPORK_22_SPECIAL_TX_FEE"]
        .as_i64()
        .unwrap_or_else(|| panic!("spork show lacks SPORK_22_SPECIAL_TX_FEE: {v}"));
    (value & 0xff) as u32
}

/// Mine 10-block batches until the faucet's SPENDABLE balance covers the
/// scenario spend-out (coinbases take 100 confirmations to mature, so a
/// freshly topped-up faucet otherwise cannot pay the 100 RTM special fees).
fn top_up_faucet(nodes: &[Node]) {
    for _ in 0..24 {
        if faucet_balance(nodes) >= FAUCET_MIN_RTM {
            return;
        }
        mine(10);
    }
    panic!(
        "faucet balance {} RTM < {} after 24 top-up batches",
        faucet_balance(nodes),
        FAUCET_MIN_RTM
    );
}

/// Neutralise future-locked UTXOs the faucet wallet tracks — leftovers of
/// earlier e2e runs in this long-lived regtest env (P4-B1-2's run sent
/// type-7 future coins to the shared address). Once the shared WIF is
/// imported, the faucet's coin selection can pick them up for
/// `sendtoaddress`, and consensus then rejects the WHOLE tx
/// (`bad-txns-premature-spend-of-future`) while the ledger keeps the entry
/// — that is what killed the funding in previous runs. Mature ones are
/// spent through explicit-input raw txs (no coin selection); immature ones
/// are pushed to maturity by block mining (block triggers) and a modest
/// mocktime bump (time triggers; kept small so the 2021 spork-phase window
/// is never left), then spent.
fn sweep_faucet_futures(nodes: &[Node]) {
    let fee = node_futures_fee_rt(nodes) as f64;
    for _ in 0..12 {
        let lu = rpc(&nodes[0], "listunspent", json!([0, 99999999]))
            .unwrap_or_else(|e| panic!("faucet listunspent: {e}"));
        let arr = lu.as_array().expect("listunspent returns an array");
        let futures: Vec<(String, u32, f64, bool)> = arr
            .iter()
            .filter(|u| u["future"].as_bool() == Some(true))
            .map(|u| {
                (
                    u["txid"].as_str().expect("txid").to_string(),
                    u["vout"].as_u64().expect("vout") as u32,
                    u["amount"].as_f64().expect("amount"),
                    u["futureSpendable"].as_bool().unwrap_or(false),
                )
            })
            .collect();
        if futures.is_empty() {
            return;
        }
        let mut any_immature = false;
        for (txid, vout, amount, spendable) in &futures {
            if *spendable {
                // amount − special fee − a 1000-sat miner fee: the raw tx
                // otherwise carries no relay fee and the node rejects it
                // (`min relay fee not met, 0 < 192` — code 66).
                let out = format!("{:.8}", amount - fee - 0.001);
                faucet_spend(nodes, txid, *vout, &out)
                    .unwrap_or_else(|e| panic!("sweep spend of {txid}:{vout} failed: {e}"));
            } else {
                any_immature = true;
            }
        }
        if !any_immature {
            continue; // spent every mature one; re-check for stragglers
        }
        // Push immature triggers: height for block triggers, +3 days for
        // time triggers (still deep inside the 2021 spork-phase window).
        mocktime(259_200 * 3);
        mine(10);
    }
    let lu = rpc(&nodes[0], "listunspent", json!([0, 99999999]))
        .unwrap_or_else(|e| panic!("faucet listunspent: {e}"));
    let stuck: Vec<Value> = lu
        .as_array()
        .expect("listunspent returns an array")
        .iter()
        .filter(|u| u["future"].as_bool() == Some(true))
        .cloned()
        .collect();
    assert!(
        stuck.is_empty(),
        "faucet still tracks un-matured future UTXOs after 12 sweep rounds: {stuck:?}"
    );
}

/// A fresh faucet wallet address — a safe sink for test payments (nothing
/// in this test asserts on the faucet's balance past the top-up).
fn faucet_address(nodes: &[Node]) -> String {
    let v = rpc(&nodes[0], "getnewaddress", json!([]))
        .unwrap_or_else(|e| panic!("getnewaddress failed: {e}"));
    v.as_str()
        .map(String::from)
        .unwrap_or_else(|| panic!("getnewaddress returned no address: {v}"))
}

/// Sats → RTM string with 8 decimals (integer math — no float drift).
fn rtm_str(sats: u64) -> String {
    format!("{}.{:08}", sats / COIN_SATS, sats % COIN_SATS)
}

/// The faucet's raw-tx builder for a test-only spend of ONE outpoint,
/// bypassing coin selection: `createrawtransaction` (explicit input only,
/// output of `out_rtm` to a fresh faucet address) →
/// `signrawtransactionwithwallet` → `sendrawtransaction`. `Ok` carries the
/// broadcast txid; `Err` carries the node's error message verbatim (that
/// is where the consensus reject reason surfaces).
fn faucet_spend(nodes: &[Node], txid: &str, vout: u32, out_rtm: &str) -> Result<String, String> {
    let node = &nodes[0];
    let addr = faucet_address(nodes);
    // Core's createrawtransaction wants inputs as an array of
    // {txid, vout} objects and outputs as single-key {<address>: amount}
    // objects (rawtransaction_util.cpp ConstructTransaction: inputs[idx]
    // .get_obj(); each output pair must contain exactly one key).
    let mut output_pair = serde_json::Map::new();
    output_pair.insert(addr, json!(out_rtm));
    let hex_v = rpc(
        node,
        "createrawtransaction",
        json!([
            [{ "txid": txid, "vout": vout }],
            [Value::Object(output_pair)]
        ]),
    )
    .map_err(|e| format!("createrawtransaction: {e}"))?;
    let hex = hex_v
        .as_str()
        .map(String::from)
        .ok_or_else(|| format!("createrawtransaction returned no hex: {hex_v}"))?;
    let signed = rpc(node, "signrawtransactionwithwallet", json!([hex]))
        .map_err(|e| format!("signrawtransactionwithwallet: {e}"))?;
    match signed["complete"].as_bool() {
        Some(true) => {}
        other => {
            return Err(format!(
                "signrawtransactionwithwallet incomplete: {:?}: {signed}",
                other
            ));
        }
    }
    let signed_hex = signed["hex"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| format!("signrawtransactionwithwallet: no hex: {signed}"))?;
    let tx_v = rpc(node, "sendrawtransaction", json!([signed_hex]))?;
    tx_v.as_str()
        .map(String::from)
        .ok_or_else(|| format!("sendrawtransaction returned no txid: {tx_v}"))
}

/// Assert the node rejected the spend with the consensus reason.
fn assert_premature_reject(err: &str) {
    assert!(
        err.contains(PREMATURE_REASON),
        "expected node reject reason `{PREMATURE_REASON}`, got: {err}"
    );
}

/// Mine `n` blocks and sync the wallets (either dir may be absent when
/// the scenario no longer touches that wallet).
fn mine_and_sync(n: i64, dir_a: Option<&str>, dir_b: Option<&str>, endpoints: &str) {
    mine(n);
    if let Some(d) = dir_a {
        sync(d, endpoints);
    }
    if let Some(d) = dir_b {
        sync(d, endpoints);
    }
}

// ---------------------------------------------------------------------------
// scenarios

/// Decision 1 (mocktime half) — the NODE-side proof: `--after-time` given
/// as an ISO-8601 instant ~600 s past the wallet's wall clock (P4F-1),
/// converted by the CLI to a ~600 s duration. The node's clock is mocked,
/// so `mocktime <duration+1>` + mine 1 matures the coin on the node
/// (reject before, accept after — the same explicit input spend). The
/// wallet-side twin on the time path is P4-B1-F2's: until the SPV layer
/// records header times, the wallet's time trigger measures REAL
/// wall-clock seconds and never sees regtest mocktime (F1 added
/// `Ledger::note_header_times`; nothing in rl-core calls it yet).
fn scenario_2_mocktime(nodes: &[Node], dir_a: &str, addr_b: &str, endpoints: &str) {
    let iso = after_time_iso(600);
    let (txid, _fee) = future_send(nodes, dir_a, addr_b, FUTURE_SATS, &["--after-time", &iso]);
    wait_mempool(nodes, &txid, "the S2 future send");
    // The future must be confirmed at the tip (P4-T5-F1): mine it only once
    // node0 holds its IS lock.
    mine_tx(&[&txid]);
    sync(dir_a, endpoints);

    // P4F-1: the ISO instant (~600 s past the wallet's wall clock) was
    // converted to a DURATION by the CLI (`after_time_to_lock`): the
    // decoded value is 600 minus the CLI's process-start lag — at most
    // 600, never more. A does not own this coin (it pays B), so the
    // wallet's `future list` cannot show it; the duration is verified
    // NODE-side: the spend below is rejected while the mocked clock has
    // not advanced past it, then accepted once it has. The WALLET-side
    // decode of an ISO-converted duration (~600 read back from
    // `future list`) is scenario 5's, where A keeps the coin.
    let vout = 0u32; // lockOutputIndex = the recipient output (single output here)
    let err = faucet_spend(nodes, &txid, vout, "9.90000000")
        .expect_err("pre-maturity spend must be rejected");
    assert_premature_reject(&err);

    // Advance the node's clock PAST the confirmed block time + 600 s and
    // mine: the same explicit-input spend is now ACCEPTED (the converted
    // duration is < 600 — it can only be shorter than 600, never longer).
    mocktime(601);
    mine_and_sync(1, Some(dir_a), None, endpoints);
    let spent_txid = faucet_spend(nodes, &txid, vout, "9.90000000")
        .unwrap_or_else(|e| panic!("post-mocktime spend must be accepted, got: {e}"));
    let mempool = rpc(&nodes[0], "getrawmempool", json!([])).unwrap();
    assert!(
        mempool
            .as_array()
            .is_some_and(|m| m.iter().any(|t| t.as_str() == Some(&spent_txid))),
        "accepted spend {spent_txid} must sit in the mempool: {mempool}"
    );
    // Confirm the spend: mine-tx holds its IS lock before mining (mining
    // policy: locked, or 10 min old — P4-T5-F1).
    mine_tx(&[&spent_txid]);
    sync(dir_a, endpoints);
}

/// Decision 1 (+4) — the blocks path: `--after-blocks 3`. Premature
/// spend rejected (reason named). The Core spendHeight rule
/// (`(tip + 1) − H ≥ 3`, i.e. the spend lands in the NEXT block)
/// matures the coin one block earlier than the pre-F1 `tip − H ≥ 3`
/// check — the node accepts the same spend at exactly that boundary
/// (tip − H = 2).
///
/// The wallet-side twin of that boundary: `future list` can only say
/// `spendable` for a CONFIRMED row (the ledger's one rule, F1), and on
/// the pinned Core the P2P SPV stack never confirms a type-7 future
/// (scenario 4's `CMerkleBlock` note), so no wallet in this test has a
/// confirmed future row — the `future list`-says-spendable assertion
/// lands with P4-B1-F4/F5 (full-block confirmation). Until then the
/// boundary is pinned where a confirmed row exists: the scripted
/// ledger test `futures_list_countdown_and_maturity_trigger`
/// (`crates/rl-core/tests/queries.rs`) — `futures()` spendable and a
/// normal send selecting the coin at the boundary block, locked with
/// `blocks_left` 1 one block before — plus scenario 4's pre-maturity
/// half (decode, `spendable` false, insufficient funds, ledger stable
/// at maturity depth). P4-B1-F3 removed the old-rule drift this card
/// fixes: `queries::futures` used to re-implement the pre-F1
/// `tip − h ≥ m` trigger on the stored tx time, so `future list` said
/// "locked" one block after `send` could already spend the coin; it
/// now reads `spendable` (and the countdown's time input) straight
/// from the ledger's `Ledger::future_lock`.
fn scenario_1_blocks(nodes: &[Node], dir_a: &str, addr_b: &str, endpoints: &str) {
    let (txid, _fee) = future_send(nodes, dir_a, addr_b, FUTURE_SATS, &["--after-blocks", "3"]);
    wait_mempool(nodes, &txid, "the S1 future send");
    // The future must be confirmed at the tip (P4-T5-F1): mine it only once
    // node0 holds its IS lock.
    mine_tx(&[&txid]);
    sync(dir_a, endpoints);

    // Confirmed at the tip (tip − H = 0): spendHeight − H = 1 < 3 —
    // the node rejects the premature spend.
    let vout = 0u32;
    let err = faucet_spend(nodes, &txid, vout, "9.90000000")
        .expect_err("pre-maturity spend must be rejected");
    assert_premature_reject(&err);

    // Two more blocks (tip − H = 2): spendHeight − H = 3 ≥ maturity —
    // the coin is mature NOW, one block earlier than the pre-F1
    // tip − H ≥ 3 check. The node accepts the same explicit-input
    // spend at that boundary.
    mine_and_sync(2, Some(dir_a), None, endpoints);
    let spent_txid = faucet_spend(nodes, &txid, vout, "9.90000000").unwrap_or_else(|e| {
        panic!("mature spend must be accepted at the spendHeight boundary, got: {e}")
    });
    let mempool = rpc(&nodes[0], "getrawmempool", json!([])).unwrap();
    assert!(
        mempool
            .as_array()
            .is_some_and(|m| m.iter().any(|t| t.as_str() == Some(&spent_txid))),
        "accepted spend {spent_txid} must sit in the mempool: {mempool}"
    );
    // Confirm the spend: mine-tx holds its IS lock before mining (mining
    // policy: locked, or 10 min old — P4-T5-F1).
    mine_tx(&[&spent_txid]);
    sync(dir_a, endpoints);
}

/// Decision 3 — receiving a future: the faucet node sends one to
/// wallet B's shared-WIF address (`sendtoaddress` with
/// `future_maturity`, `future_locktime = -1`). Node side, at the same
/// boundary scenario 1 pins: rejected while spendHeight − H < 2 (at
/// depth 0), accepted once (tip + 1) − H ≥ 2 (at depth 1).
fn scenario_3_receive(nodes: &[Node], addr_b: &str) {
    // The faucet node creates and broadcasts the future (node-side
    // future send: spec 05's `sendtoaddress … {"future_maturity": 2,
    // "future_locktime": -1}`).
    let args =
        json!([addr_b, rtm_str(FAUCET_FUTURE_SATS), {"future_maturity": 2, "future_locktime": -1}]);
    let v = rpc(&nodes[0], "sendtoaddress", args)
        .unwrap_or_else(|e| panic!("faucet future sendtoaddress failed: {e}"));
    let txid = v
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| panic!("faucet future sendtoaddress returned no txid: {v}"));
    // Confirm it once node0 holds its IS lock (mining policy: locked, or
    // 10 min old — P4-T5-F1); depth 0: the node rejects the premature
    // spend (spendHeight − H = 1 < 2)…
    mine_tx(&[&txid]);
    // The wallet puts the change output first: find the 5 RTM future
    // by its value, not by a fixed index.
    let vout = vout_of_value(nodes, &txid, FAUCET_FUTURE_SATS);
    let err = faucet_spend(nodes, &txid, vout, "4.90000000")
        .expect_err("pre-maturity spend must be rejected");
    assert_premature_reject(&err);

    // …one more block (depth 1): spendHeight − H = 2 = maturity. The
    // node accepts the spend.
    mine(1);
    let spent_txid = faucet_spend(nodes, &txid, vout, "4.90000000")
        .unwrap_or_else(|e| panic!("mature spend must be accepted, got: {e}"));
    let mempool = rpc(&nodes[0], "getrawmempool", json!([])).unwrap();
    assert!(
        mempool
            .as_array()
            .is_some_and(|m| m.iter().any(|t| t.as_str() == Some(&spent_txid))),
        "accepted spend {spent_txid} must sit in the mempool: {mempool}"
    );
    // Confirm the spend: mine-tx holds its IS lock before mining (mining
    // policy: locked, or 10 min old — P4-T5-F1).
    mine_tx(&[&spent_txid]);
}

/// Decision 2 — the wallet-side proof, BLOCKS path (P4-B1-F5E finishes
/// it; the time twin is scenario 5). HD wallet A sends a future to a
/// fresh address of ITS OWN. Before maturity, a normal `send` of an
/// amount that needs that coin fails as insufficient funds (coin
/// selection excludes the locked output). The sync loop's hidden-tx
/// catch-up (P4-B1-F5) confirms the coin out of the FULL block —
/// `future list` shows it confirmed at its mined block, the balance
/// falls by the fee only, one block before maturity it says not
/// spendable with `blocks_left` 1, and at the block where
/// `(tip + 1) − h == m` it says spendable with a null countdown. Then
/// the post-maturity half (the one 3E cut): the SAME normal `send` of
/// an amount over the pre-maturity confirmed balance selects the
/// future outpoint, and the node accepts it.
fn scenario_4_self_send(nodes: &[Node], dir_a: &str, endpoints: &str) {
    // A's own fresh address (keychain-derived; the payment comes back to
    // A — no second wallet involved).
    let own_addr = receive(dir_a);

    // Total A holds before the send (all buckets): only the fee may
    // leave the wallet.
    let total_before = total_holding(dir_a);

    // A 10 RTM future to itself, maturing in 3 blocks.
    let (txid, fee_sats) = future_send(
        nodes,
        dir_a,
        own_addr.as_str(),
        FUTURE_SATS,
        &["--after-blocks", "3"],
    );
    wait_mempool(nodes, &txid, "the S4 future send");
    // The future must be confirmed at the tip (P4-T5-F1): mine it only once
    // node0 holds its IS lock.
    mine_tx(&[&txid]);
    sync(dir_a, endpoints);

    // The sync loop's hidden-tx catch-up (P4-B1-F5) fetched the full
    // block, proved it against the stored header's merkle root (F4) and
    // booked the coin Mined — `future list` says confirmed, at the
    // block it was mined in (the node's tip).
    let h = node_tip(nodes);
    let lock = wait_lock(dir_a, &txid);
    assert_eq!(
        lock["confirmed_height"].as_u64(),
        Some(h),
        "the catch-up confirms the coin at its mined block: {lock}"
    );
    assert!(
        lock["spendable"].as_bool() == Some(false),
        "immature at depth 1 of 3: {lock}"
    );
    // Countdown: (h + 3) − (tip + 1) = 2 blocks left at tip h.
    assert_eq!(lock["countdown"]["blocks_left"].as_u64(), Some(2), "{lock}");

    // A's balance fell by the fee only: the 10 RTM moved from confirmed
    // into the future-locked bucket — nothing lost, nothing fabricated.
    // The fee is what the DRAFT priced (read from the send's own output
    // above): the wallet's miner fee plus the spork-22 special fee
    // (0 RTM in this harness).
    let total_after = total_holding(dir_a);
    assert_eq!(
        total_before.saturating_sub(total_after),
        fee_sats,
        "only the fee may leave the wallet: before {total_before}, after {total_after}, fee {fee_sats} ({})",
        balance(dir_a)
    );

    // Confirmed headroom: the funding coins (type 0) were scanned and
    // confirmed — selection must draw from them alone.
    let c0 = balance_field(dir_a, "confirmed_sats");
    assert!(
        c0 > SELF_SEND_EXTRA_SATS,
        "confirmed headroom must cover the extra 5 RTM: {c0}"
    );

    // The ledger knows the coin from A's OWN broadcast (no node
    // round-trip) and decoded the type-7 triggers from the payload:
    // maturity=3, time trigger off (a block-only future serialises
    // lock_time as null — the -1 lives in the Core RPC params, not the
    // ledger DTO), not spendable while the coin is immature/unconfirmed.
    let lock = lock_for(dir_a, &txid);
    assert_eq!(lock["amount_sats"].as_u64(), Some(FUTURE_SATS), "{lock}");
    assert_eq!(lock["maturity"].as_i64(), Some(3), "{lock}");
    assert!(
        lock["lock_time"].is_null(),
        "a block-only future carries no time trigger (lock_time is null): {lock}"
    );
    assert!(lock["spendable"].as_bool() == Some(false), "locked: {lock}");

    // A normal send of an amount ABOVE the confirmed balance: it can
    // only be paid with the locked coin → insufficient funds. `send`
    // takes TO and AMOUNT_SATS positionally (unlike `future send`).
    let target = faucet_address(nodes);
    let amount = (c0 + SELF_SEND_EXTRA_SATS).to_string();
    let out = cli(&[
        "send",
        "--data-dir",
        dir_a,
        "--network",
        "regtest",
        &target,
        &amount,
        "--password",
        PASSWORD,
        "--json",
    ]);
    assert!(
        !out.status.success(),
        "locked future must keep the send unaffordable: stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let err_v: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("strict --json stdout is not one JSON object: {e}"));
    assert_eq!(
        err_v["code"].as_i64(),
        Some(3), // cli::EXIT_STORE — store errors map to exit 3
        "{err_v}"
    );
    assert!(
        err_v["error"]
            .as_str()
            .is_some_and(|m| m.contains("insufficient funds")),
        "failure must be insufficient funds (not vault/usage): {err_v}"
    );

    // One block earlier than maturity ((tip + 1) − h = 2 < 3): the
    // ledger's one rule keeps the coin locked — `blocks_left` 1.
    mine_and_sync(1, Some(dir_a), None, endpoints);
    let lock = lock_for(dir_a, &txid);
    assert!(
        lock["spendable"].as_bool() == Some(false),
        "not spendable one block before maturity: {lock}"
    );
    assert_eq!(lock["countdown"]["blocks_left"].as_u64(), Some(1), "{lock}");
    assert_eq!(
        total_holding(dir_a),
        total_before.saturating_sub(fee_sats),
        "no value moves between the two boundary checks: {}",
        balance(dir_a)
    );

    // At the block where (tip + 1) − h == m the ledger matures the
    // coin: spendable with a null countdown — and the 10 RTM join
    // confirmed.
    mine_and_sync(1, Some(dir_a), None, endpoints);
    let lock = lock_for(dir_a, &txid);
    assert_eq!(
        lock["confirmed_height"].as_u64(),
        Some(h),
        "still confirmed at its original block: {lock}"
    );
    assert!(
        lock["spendable"].as_bool() == Some(true),
        "spendable at (tip + 1) − h == m: {lock}"
    );
    assert!(
        lock["countdown"].is_null(),
        "a spendable lock carries a null countdown: {lock}"
    );
    assert_eq!(
        balance_field(dir_a, "confirmed_sats"),
        c0 + FUTURE_SATS,
        "the matured coin joins confirmed: {}",
        balance(dir_a)
    );

    // The selection half (the one 3E cut): a normal `send` of an amount
    // OVER the pre-maturity confirmed balance can only be paid with the
    // matured future coin — coin selection selects the future outpoint —
    // and the node accepts it (mature at spendHeight h + 3:
    // spendHeight − h = 3 ≥ maturity).
    let target = faucet_address(nodes);
    let amount = (c0 + SELF_SEND_EXTRA_SATS).to_string();
    let v = cli_json_ok(&[
        "send",
        "--data-dir",
        dir_a,
        "--network",
        "regtest",
        &target,
        &amount,
        "--password",
        PASSWORD,
        "--yes",
        "--json",
    ]);
    let spend_txid = v["txid"]
        .as_str()
        .expect("the mature send returns a txid")
        .to_string();
    wait_mempool(nodes, &spend_txid, "the S4 mature spend");
    // Confirm the spend: mine-tx holds its IS lock before mining (mining
    // policy: locked, or 10 min old — P4-T5-F1).
    mine_tx(&[&spend_txid]);
    sync(dir_a, endpoints);
}

/// Decision 4 (P4-B1-F2, finished by P4-B1-F5E; P4F-1's S5 variant) —
/// the wallet-side TIME path: A self-sends a time-only future
/// (`--after-time` as an ISO-8601 instant ~600 s past the wallet's wall
/// clock, `maturity -1`) to ITS OWN fresh address. The CLI converts the
/// instant to a ~600 s DURATION (P4F-1), and the ledger decodes the time
/// trigger from A's own broadcast (maturity null — the -1 lives in the
/// Core RPC params, not the ledger DTO — and `lock_time` ~600); before
/// the lock fires, a normal `send` of an amount that needs the
/// coin fails as insufficient funds (coin selection excludes it). The
/// hidden-tx catch-up (P4-B1-F5) confirms the coin out of the full
/// block like scenario 4's; the lock has not fired then — the recorded
/// header times end at the coin's own block. The trigger then fires on
/// the MOCKED clock: `mocktime` advances the harness 700s past the
/// coin's confirmed block and ONE EMPTY block is mined — no wallet
/// activity. P4-B1-F7: the sync's startup Headers phase records the
/// stored tip header's verified time (the tip's time reaches the ledger
/// every sync; before that only a block carrying a wallet tx got its
/// time recorded, so F5E had to mine a 1 RTM self-send to pin this
/// advance), so `effective_now` passes `confirmed_time + 600`, the coin
/// becomes spendable with a null countdown, and the SAME normal `send`
/// selects the future outpoint; the node accepts it (its
/// `validateFutureCoin` agrees with the wallet's rule on the same
/// clock). This harness's genesis clock sits years BELOW the real wall
/// clock, so F2's `min(wall, recorded)` cap never binds and the mocked
/// advance reaches the trigger. The trigger LOGIC itself — a restored
/// time-only future matures at the recorded header time, the wallet's
/// clock follows `setmocktime`, a header ahead of the wall never
/// unlocks early, and noted tips stay bounded — is pinned by
/// `crates/rl-wallet/tests/future_spend.rs` and
/// `crates/rl-core/tests/header_times.rs` (F2's + F7's unit tests),
/// which run the exact ledger rules against scripted events.
fn scenario_5_time_self_send(nodes: &[Node], dir_a: &str, endpoints: &str) {
    // Scenario 4's mature send proves selection of the locked coin by
    // spending ABOVE the confirmed headroom — which drains the wallet
    // to ~5 RTM of change. S5 needs 10 RTM of its own, so top A up
    // again before the time-path proof.
    let fund_addr = receive(dir_a);
    let fund_txid = fund(&fund_addr, FUND_RTM);
    // The top-up must be confirmed before the send (P4-T5-F1).
    mine_tx(&[&fund_txid]);
    sync(dir_a, endpoints);
    assert!(
        balance_field(dir_a, "confirmed_sats") >= FUND_RTM.parse::<u64>().unwrap() * 100_000_000,
        "the S5 top-up must be confirmed before the send: {}",
        balance(dir_a)
    );

    // Create the time future in-scenario: A self-sends 10 RTM to its
    // own fresh address with a ~600s time trigger — the ISO instant is
    // ~600 s past the CLI's wall clock (P4F-1). Confirmed on the current
    // harness clock — 2021-era, years below the wall — its
    // `confirmed_time` can be reached by the mocked advance below (F2
    // caps `effective_now` at `min(wall, recorded)`, and on this
    // harness the wall sits far above every block time).
    let own_addr = receive(dir_a);
    let iso = after_time_iso(600);
    let (txid, _s5_fee) = future_send(
        nodes,
        dir_a,
        &own_addr,
        FUTURE_SATS,
        &["--after-time", &iso],
    );
    wait_mempool(nodes, &txid, "the S5 time future");
    // The future must be confirmed at the tip (P4-T5-F1): mine it only once
    // node0 holds its IS lock.
    mine_tx(&[&txid]);
    sync(dir_a, endpoints);
    let h = node_tip(nodes);

    // The catch-up (P4-B1-F5, same pass as scenario 4) already
    // confirmed the coin out of the full block — at its mined block —
    // and the time trigger has not fired: the newest recorded header
    // time is the coin's own block, so `effective_now` (capped at
    // `min(wall, recorded)`) equals `confirmed_time` — the 600s lock
    // is not close to passing.
    let lock = wait_lock(dir_a, &txid);
    assert_eq!(
        lock["confirmed_height"].as_u64(),
        Some(h),
        "the catch-up confirms the coin at its mined block: {lock}"
    );
    assert!(
        lock["spendable"].as_bool() == Some(false),
        "the lock has not fired yet: {lock}"
    );

    // Confirmed headroom: the funding coins (type 0) were scanned and
    // confirmed — selection must draw from them alone.
    let c0 = balance_field(dir_a, "confirmed_sats");
    assert!(
        c0 > SELF_SEND_EXTRA_SATS,
        "confirmed headroom must cover the extra 5 RTM: {c0}"
    );

    // The ledger decoded the TIME trigger from the payload (twin of
    // scenario 4's block trigger): maturity is off (null — the -1
    // lives in the Core RPC params, not the ledger DTO), lock_time ~600
    // (P4F-1: the ISO instant converted against the CLI's wall clock),
    // not spendable while the coin is unconfirmed and/or the lock has
    // not fired.
    let lock = lock_for(dir_a, &txid);
    assert_eq!(lock["amount_sats"].as_u64(), Some(FUTURE_SATS), "{lock}");
    assert!(
        lock["maturity"].is_null(),
        "a time-only future carries no block trigger (maturity is null): {lock}"
    );
    let dur5 = lock["lock_time"]
        .as_i64()
        .unwrap_or_else(|| panic!("S5 future must decode the time trigger: {lock}"));
    assert!(
        (598..=602).contains(&dur5),
        "S5 lock_time should be ~600 (ISO instant − wall now): {lock}"
    );
    assert!(lock["spendable"].as_bool() == Some(false), "locked: {lock}");

    // A normal send of an amount ABOVE the confirmed balance: it can
    // only be paid with the locked coin → insufficient funds.
    let target = faucet_address(nodes);
    let amount = (c0 + SELF_SEND_EXTRA_SATS).to_string();
    let out = cli(&[
        "send",
        "--data-dir",
        dir_a,
        "--network",
        "regtest",
        &target,
        &amount,
        "--password",
        PASSWORD,
        "--json",
    ]);
    assert!(
        !out.status.success(),
        "locked future must keep the send unaffordable: stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let err_v: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("strict --json stdout is not one JSON object: {e}"));
    assert_eq!(
        err_v["code"].as_i64(),
        Some(3), // cli::EXIT_STORE — store errors map to exit 3
        "{err_v}"
    );
    assert!(
        err_v["error"]
            .as_str()
            .is_some_and(|m| m.contains("insufficient funds")),
        "failure must be insufficient funds (not vault/usage): {err_v}"
    );

    // Fire the trigger on the MOCKED clock: `mocktime 700` targets the
    // current tip (= the coin's confirmed block) plus 700s, then mine
    // ONE EMPTY block and sync — no wallet activity. P4-B1-F7: the
    // sync's startup Headers phase records the stored tip header's
    // verified time (the tip's time reaches the ledger every sync;
    // before that only a block carrying a wallet tx got its
    // time recorded, so F5E had to mine a 1 RTM self-send to pin this
    // advance), so `effective_now` passes `confirmed_time + dur5`
    // (700 ≥ 602 covers the full ±2 s conversion jitter). This
    // harness's genesis clock sits years below the wall, so F2's
    // `min(wall, recorded)` cap never binds and the mocked advance
    // reaches the trigger.
    mocktime(700);
    mine(1);
    sync(dir_a, endpoints);

    // The time trigger fires: spendable with a null countdown — the
    // locked 10 RTM joins confirmed, nothing fabricated, nothing lost.
    let lock = lock_for(dir_a, &txid);
    assert_eq!(lock["lock_time"].as_i64(), Some(dur5), "{lock}");
    assert!(lock["maturity"].is_null(), "{lock}");
    assert!(
        lock["spendable"].as_bool() == Some(true),
        "spendable once the lock has fired: {lock}"
    );
    assert!(
        lock["countdown"].is_null(),
        "a spendable lock carries a null countdown: {lock}"
    );
    assert_eq!(
        balance_field(dir_a, "confirmed_sats"),
        c0 + FUTURE_SATS,
        "the matured coin joins confirmed; nothing was spent to fire the trigger: {}",
        balance(dir_a)
    );

    // The selection half (twin of scenario 4's): the SAME normal `send`
    // of an amount over the pre-lock confirmed balance selects the
    // future outpoint, and the node accepts it (the lock has fired —
    // the node's `validateFutureCoin` agrees with the wallet's rule on
    // the same mocked clock).
    let v = cli_json_ok(&[
        "send",
        "--data-dir",
        dir_a,
        "--network",
        "regtest",
        &target,
        &amount,
        "--password",
        PASSWORD,
        "--yes",
        "--json",
    ]);
    let spend_txid = v["txid"]
        .as_str()
        .expect("the mature send returns a txid")
        .to_string();
    wait_mempool(nodes, &spend_txid, "the S5 mature spend");
    // Wallet broadcast: IS-lock it before the confirming mine (mining
    // policy: locked, or 10 min old).
    wait_islock(nodes, &spend_txid, "the S5 mature spend");
    mine_and_sync(1, Some(dir_a), None, endpoints);
}

/// Decision 1 (F6E) — offline receipt. A syncs, then stays OFFLINE
/// (no CLI call at all). The faucet sends A a future
/// (`future_maturity` 3, `future_locktime` -1) and two blocks confirm it
/// while A is disconnected. A's next `sync` fetches that 2-block tail as
/// FULL blocks (P4-B1-F6's catch-up): the hidden type-7 payment — which
/// never appears in a filtered block — is booked Mined at its mined
/// height, not spendable, with `blocks_left` 1. One more block matures it
/// and a normal `send` of an amount OVER the confirmed balance selects the
/// future outpoint; the node accepts it.
fn scenario_6_offline_receive(nodes: &[Node], dir_a: &str, addr_a: &str, endpoints: &str) {
    // A leaves right after this last sync — nothing touches A until the
    // catch-up sync below.
    let tip0 = node_tip(nodes);
    let total_before = total_holding(dir_a);

    // The faucet node creates and broadcasts the future to A (node-side
    // future send: spec 05's `sendtoaddress … {"future_maturity": 3,
    // "future_locktime": -1}).
    let args =
        json!([addr_a, rtm_str(FAUCET_FUTURE_SATS), {"future_maturity": 3, "future_locktime": -1}]);
    let v = rpc(&nodes[0], "sendtoaddress", args)
        .unwrap_or_else(|e| panic!("S6 future sendtoaddress failed: {e}"));
    let txid = v
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| panic!("S6 future sendtoaddress returned no txid: {v}"));
    // …and two blocks confirm it while A is offline: the first mines the
    // future, the second is padding — mined at h = tip0 + 1, the tip is
    // now tip0 + 2. The exact 2-block offline window requires the future
    // in the FIRST block, so hold its IS lock here (a cold quorum may
    // sign slowly) and let mine_tx's single confirming block be
    // deterministic (P4-T5-F1).
    wait_islock(nodes, &txid, "the S6 future sendtoaddress");
    mine_tx(&[&txid]);
    mine(1);

    // A comes back: ONE sync. The 2-block gap fits in the catch-up
    // window, so both blocks arrive in full and the hidden future is
    // booked Mined at the block it was mined in.
    sync(dir_a, endpoints);
    let h = tip0 + 1;
    let lock = wait_lock(dir_a, &txid);
    assert_eq!(
        lock["confirmed_height"].as_u64(),
        Some(h),
        "the catch-up finds the offline-received future at its mined block: {lock}"
    );
    assert!(
        lock["spendable"].as_bool() == Some(false),
        "immature at depth 2 of 3: {lock}"
    );
    // Countdown: (tip + 1) − h = (tip0 + 3) − (tip0 + 1) = 2 < maturity
    // 3 → one block left.
    assert_eq!(lock["countdown"]["blocks_left"].as_u64(), Some(1), "{lock}");
    assert_eq!(
        lock["amount_sats"].as_u64(),
        Some(FAUCET_FUTURE_SATS),
        "{lock}"
    );
    assert_eq!(lock["maturity"].as_i64(), Some(3), "{lock}");
    assert!(
        lock["lock_time"].is_null(),
        "a block-only future carries no time trigger: {lock}"
    );
    // A's holdings grew by exactly what it received: the coin moved into
    // the future-locked bucket — nothing lost, nothing fabricated.
    assert_eq!(
        total_holding(dir_a),
        total_before + FAUCET_FUTURE_SATS,
        "the offline receipt adds exactly the received future: {}",
        balance(dir_a)
    );

    // Pre-maturity: a normal send of an amount ABOVE the confirmed
    // balance is unaffordable (coin selection excludes the locked
    // output)…
    assert_eq!(
        balance_field(dir_a, "unconfirmed_sats"),
        0,
        "no unconfirmed coins may muddy the selection check: {}",
        balance(dir_a)
    );
    let c0 = balance_field(dir_a, "confirmed_sats");
    let target = faucet_address(nodes);
    let amount = (c0 + FAUCET_FUTURE_SATS / 2).to_string();
    let out = cli(&[
        "send",
        "--data-dir",
        dir_a,
        "--network",
        "regtest",
        &target,
        &amount,
        "--password",
        PASSWORD,
        "--json",
    ]);
    assert!(
        !out.status.success(),
        "locked future must keep the send unaffordable: stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let err_v: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("strict --json stdout is not one JSON object: {e}"));
    assert_eq!(
        err_v["code"].as_i64(),
        Some(3), // cli::EXIT_STORE — store errors map to exit 3
        "{err_v}"
    );
    assert!(
        err_v["error"]
            .as_str()
            .is_some_and(|m| m.contains("insufficient funds")),
        "failure must be insufficient funds (not vault/usage): {err_v}"
    );

    // …one more block reaches (tip + 1) − h == 3: the ledger matures the
    // coin and it joins confirmed.
    mine_and_sync(1, Some(dir_a), None, endpoints);
    let lock = lock_for(dir_a, &txid);
    assert_eq!(
        lock["confirmed_height"].as_u64(),
        Some(h),
        "still confirmed at its original block: {lock}"
    );
    assert!(
        lock["spendable"].as_bool() == Some(true),
        "spendable at (tip + 1) − h == m: {lock}"
    );
    assert!(
        lock["countdown"].is_null(),
        "a spendable lock carries a null countdown: {lock}"
    );
    assert_eq!(
        balance_field(dir_a, "confirmed_sats"),
        c0 + FAUCET_FUTURE_SATS,
        "the matured coin joins confirmed: {}",
        balance(dir_a)
    );

    // The SAME send now succeeds: the amount over the pre-maturity
    // confirmed balance can only be paid with the matured future coin —
    // coin selection selects the future outpoint — and the node accepts
    // it (mature at spendHeight h + 3: spendHeight − h = 3 ≥ maturity).
    let v = cli_json_ok(&[
        "send",
        "--data-dir",
        dir_a,
        "--network",
        "regtest",
        &target,
        &amount,
        "--password",
        PASSWORD,
        "--yes",
        "--json",
    ]);
    let spend_txid = v["txid"]
        .as_str()
        .expect("the mature S6 send returns a txid")
        .to_string();
    wait_mempool(nodes, &spend_txid, "the S6 mature spend");
    // Confirm the spend: mine-tx holds its IS lock before mining (mining
    // policy: locked, or 10 min old — P4-T5-F1).
    mine_tx(&[&spend_txid]);
    sync(dir_a, endpoints);
}

// ---------------------------------------------------------------------------
// entry

/// P6-FUT-1 — outgoing futures list. A locks `FUTURE_SATS` (10 RTM) for
/// B's address AND locks `FAUCET_FUTURE_SATS` (5 RTM) for a fresh
/// address of its own; both confirm. A's `future list` shows the first
/// as ONE `Outgoing` row — recipient B's address, the amount, the
/// countdown data from the confirming block, never spendable (not A's
/// coin) — while the self future stays a single `Incoming` row (A's
/// coin, no recipient). B syncs and sees the same txid as `Incoming`
/// on its side (the watch set comes from B's imported address in the
/// `addresses` table).
fn scenario_7_outgoing(nodes: &[Node], dir_a: &str, addr_b: &str, dir_b: &str, endpoints: &str) {
    // Scenario 6's mature send spends A's WHOLE confirmed balance plus
    // 2.5 RTM of the matured future coin — no matter how much A was
    // funded earlier, it arrives with ~2.5 RTM of change, too little for
    // S7's 10 + 5 RTM futures. Top A up first, exactly as scenario 5 did
    // after scenario 4's drain.
    let fund_addr = receive(dir_a);
    let fund_txid = fund(&fund_addr, FUND_RTM);
    // The top-up must be confirmed before the send (P4-T5-F1).
    mine_tx(&[&fund_txid]);
    sync(dir_a, endpoints);
    assert!(
        balance_field(dir_a, "confirmed_sats") >= FUND_RTM.parse::<u64>().unwrap() * 100_000_000,
        "the S7 top-up must be confirmed before the send: {}",
        balance(dir_a)
    );

    // A locks 10 RTM for B — a future this wallet SENT for someone else.
    let (txid, _fee) = future_send(nodes, dir_a, addr_b, FUTURE_SATS, &["--after-blocks", "3"]);
    wait_mempool(nodes, &txid, "the S7 outgoing future");
    mine_tx(&[&txid]);

    // A locks 5 RTM for itself — A's coin; it must stay one Incoming row.
    let own_addr = receive(dir_a);
    let (self_txid, _fee) = future_send(
        nodes,
        dir_a,
        own_addr.as_str(),
        FAUCET_FUTURE_SATS,
        &["--after-blocks", "2"],
    );
    wait_mempool(nodes, &self_txid, "the S7 self future");
    mine_tx(&[&self_txid]);
    sync(dir_a, endpoints);

    let tip = node_tip(nodes);

    // The outgoing row: direction outgoing, recipient = B's address, the
    // amount, countdown from the confirming block, never spendable by A.
    let out = lock_for(dir_a, &txid);
    assert_eq!(out["direction"], json!("outgoing"), "{out}");
    assert_eq!(out["recipient"].as_str(), Some(addr_b), "{out}");
    assert_eq!(out["amount_sats"].as_u64(), Some(FUTURE_SATS), "{out}");
    assert_eq!(out["maturity"].as_i64(), Some(3), "{out}");
    assert_eq!(out["spendable"], Value::Bool(false), "{out}");
    let h_out = out["confirmed_height"]
        .as_u64()
        .expect("confirmed height: {out}");
    // The same countdown formula as the incoming rows (scenario 4 pins
    // 2 at depth 0): (h + 3) − (tip + 1).
    assert_eq!(
        out["countdown"]["blocks_left"].as_u64(),
        Some(3u64.saturating_sub(tip - h_out + 1)),
        "{out} tip={tip}"
    );

    // The self future: one Incoming row (A's coin), no recipient.
    let self_lock = lock_for(dir_a, &self_txid);
    assert_eq!(self_lock["direction"], json!("incoming"), "{self_lock}");
    assert_eq!(self_lock["recipient"], Value::Null, "{self_lock}");
    assert_eq!(
        self_lock["amount_sats"].as_u64(),
        Some(FAUCET_FUTURE_SATS),
        "{self_lock}"
    );
    assert!(
        self_lock["spendable"].as_bool() == Some(false),
        "{self_lock}"
    );

    // The receiver's side: B's wallet lists the same txid as INCOMING.
    sync(dir_b, endpoints);
    let b_lock = wait_lock(dir_b, &txid);
    assert_eq!(b_lock["direction"], json!("incoming"), "{b_lock}");
    assert_eq!(b_lock["recipient"], Value::Null, "{b_lock}");
    assert_eq!(
        b_lock["amount_sats"].as_u64(),
        Some(FUTURE_SATS),
        "{b_lock}"
    );
    assert!(b_lock["spendable"].as_bool() == Some(false), "{b_lock}");
}

/// All seven scenarios against one live harness (or the `$FUTURES_ONLY`
/// subset). Without a live env json the test prints an `E2E-SKIP:` marker
/// and passes — bring one up with `cargo xtask regtest up`.
#[test]
fn e2e_futures_scenarios() {
    if !env_json_path().is_file() {
        early_return!("E2E-SKIP: e2e_futures_scenarios: no harness");
        return;
    }
    let (nodes, _mocktime) = match load_env() {
        Ok(v) => v,
        Err(e) => {
            early_return!("E2E-SKIP: e2e_futures_scenarios: no harness ({e})");
            return;
        }
    };
    // Liveness: node0 must answer (a stale env json is a skip, not a fail).
    if rpc(&nodes[0], "getblockcount", json!([])).is_err() {
        early_return!("E2E-SKIP: e2e_futures_scenarios: node0 does not answer");
        return;
    }
    // Three smartnode P2P ports feed `--connect`.
    let endpoints: Vec<String> = nodes
        .iter()
        .filter(|n| n.role == "smartnode")
        .take(3)
        .map(|n| format!("127.0.0.1:{}", n.p2p_port))
        .collect();
    assert_eq!(endpoints.len(), 3, "the harness has five nodes: {nodes:?}");
    let endpoints = endpoints.join(",");

    // Fresh wallet data dirs for this run (temp dirs are ours alone).
    let base = std::env::temp_dir().join(format!("rl-e2e-futures-{}", std::process::id()));
    let dir_a = base.join("wallet-a");
    let dir_b = base.join("wallet-b");
    for d in [&dir_a, &dir_b] {
        let _ = std::fs::remove_dir_all(d);
        std::fs::create_dir_all(d).unwrap();
    }
    let dir_a = dir_a.to_str().unwrap().to_string();
    let dir_b = dir_b.to_str().unwrap().to_string();

    // Shared-key setup: wallet A (HD) sends the futures and carries the
    // wallet-side proof (scenario 4); wallet B (the shared WIF) supplies
    // the receive address for the node-side spends; the faucet signs
    // those spends via importprivkey.
    create_wallet(&dir_a);
    import_wallet(&dir_b);
    let addr_b = receive(&dir_b);
    let addr_a = receive(&dir_a);
    rpc(&nodes[0], "importprivkey", json!([WIF]))
        .unwrap_or_else(|e| panic!("faucet importprivkey failed (shared key): {e}"));

    // Leftover type-7 future coins from earlier runs in this env must not
    // sit in the faucet's pool once the shared key is tracked: the node's
    // coin selection does not exclude them and consensus rejects any spend
    // of an immature one (see sweep_faucet_futures).
    sweep_faucet_futures(&nodes);

    // Top the faucet up FIRST so the funding below always has spendable
    // source coins (coinbases take 100 confirmations to mature).
    top_up_faucet(&nodes);
    // Fund A enough for the 10 RTM futures of scenarios 2/1/4/5 and their
    // miner fees (scenarios 5 and 7 top A up themselves, after the
    // drains); scenario 3's 5 RTM future is paid by the faucet.
    // `fund` only lands the tx in the mempool (IS-locked, unconfirmed), and
    // `top_up_faucet` may have mined nothing (faucet already topped up) — so
    // mine explicitly to confirm the funding before the sync below (the
    // funding tx must land: P4-T5-F1).
    let fund_txid = fund(&addr_a, FUND_RTM);
    mine_tx(&[&fund_txid]);
    mine(1);
    sync(&dir_a, &endpoints);
    assert!(
        balance_field(&dir_a, "confirmed_sats") >= FUND_RTM.parse::<u64>().unwrap() * 100_000_000,
        "funding must be confirmed before the sends: {}",
        balance(&dir_a)
    );

    let raw: Option<String> = std::env::var("FUTURES_ONLY").ok();
    let set: Option<Vec<u32>> =
        raw.map(|s| s.split(',').filter_map(|p| p.trim().parse().ok()).collect());
    let want = |n: u32| {
        set.as_deref()
            .is_none_or(|v| v.is_empty() || v.contains(&n))
    };

    if want(2) {
        scenario_2_mocktime(&nodes, &dir_a, &addr_b, &endpoints);
    }
    if want(1) {
        scenario_1_blocks(&nodes, &dir_a, &addr_b, &endpoints);
    }
    if want(3) {
        scenario_3_receive(&nodes, &addr_b);
    }
    if want(4) {
        scenario_4_self_send(&nodes, &dir_a, &endpoints);
    }
    if want(5) {
        scenario_5_time_self_send(&nodes, &dir_a, &endpoints);
    }
    if want(6) {
        scenario_6_offline_receive(&nodes, &dir_a, &addr_a, &endpoints);
    }
    if want(7) {
        scenario_7_outgoing(&nodes, &dir_a, &addr_b, &dir_b, &endpoints);
    }

    // Leave the harness as found: full mode (never changed here), fresh
    // mocktime cadence and a mined block.
    mocktime(60);
    mine(1);
    println!("futures scenarios {set:?} green; harness restored");
}
