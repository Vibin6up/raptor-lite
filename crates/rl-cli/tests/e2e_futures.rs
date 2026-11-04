//! Live regtest E2E for futures (type-7 coins): blocks and mocktime
//! (card P4-B1-3).
//!
//! The card's four decisions, against one live harness
//! (`tools/regtest`, `cargo xtask regtest up`) — the scenarios share one
//! chain, so they run sequentially in a single test:
//!
//! 1. **Blocks path** — wallet A `future send --after-blocks 3` to our
//!    address; the coin is `FutureLocked` (`future list` shows it locked,
//!    `future_locked_sats` in the balance) and a test-only spend of the
//!    locked output is **rejected by the node** with the Core consensus
//!    reason `bad-txns-premature-spend-of-future`; mined to maturity the
//!    coin becomes spendable, `future_locked_sats` moves to available, and
//!    the node accepts the same spend.
//! 2. **Mocktime path** — the same with `--after-time 600`, where
//!    `cargo xtask regtest mocktime +SECS` drives the NODE-side maturity.
//! 3. **Receiving a future** — the faucet node sends a future to our
//!    address (`sendtoaddress … {"future_maturity": 2, "future_locktime": -1}`);
//!    it is `FutureLocked` until its first trigger fires.
//! 4. **Balances** — `future_locked_sats` moves to available at the
//!    trigger (asserted after every unlock above).
//!
//! # How a "test-only spend" is built
//! The RL wallet deliberately never coin-selects a `FutureLocked` output
//! (PLAN §6.5; `coinselect::is_spendable` statically excludes
//! `FLAG_FUTURE_LOCKED`), so the premature/mature spend is built directly
//! by the FAUCET's wallet raw-tx builder, bypassing selection:
//! `createrawtransaction` with the locked outpoint as the only explicit
//! input → `signrawtransactionwithwallet` → `sendrawtransaction`. The
//! faucet can sign because the test imports the shared WIF key below into
//! it (`importprivkey`) — the coin pays a wallet-B address derived from
//! that same key, i.e. genuinely "our" address (B is ours; it is the
//! `restore`-from-WIF half of this test). Note the Raptor Lite wallet's
//! ledger does honour BOTH triggers (block: `tip − confirmed_height ≥
//! maturity`; time: `now − confirmed_time ≥ lock_time`,
//! `ledger::future_unlocked`); only coin selection stays static — a
//! divergence from Core's wallet (`CWalletTx::isFutureSpendable`,
//! wallet.cpp:2124, selects matured futures) that a later card may close.
//!
//! # Clock asymmetry (what scenario 2 pins)
//! The harness node runs a MOCK clock (regtest genesis ≈ 2021) while the
//! RL wallet's time trigger compares against the real wall clock (2026).
//! So a 600 s lock-time future is `spendable` to wallet B from the moment
//! it confirms (wall − confirmed mock time ≫ 600 s), while the NODE still
//! rejects spending it until `mocktime 601` advances its own clock past
//! the confirmed block time. Each layer is consistent with its own clock;
//! the test asserts both sides.
//!
//! `$FUTURES_ONLY` ("1,2,3") narrows the run to a scenario subset; unset
//! defaults to {1, 2, 3}. No env json (or a dead node) prints
//! `SKIP (no harness)` and passes — bring one up with
//! `cargo xtask regtest up` (or run under the rl-cli gate).
//!
//! PLAN §4.3 keeps this test crate on `rl-cli`'s own deps only:
//! wallet-side observation goes through the built binary (`create`,
//! `import`, `receive`, `sync --connect`, `balance`, `future`),
//! harness-side action through `cargo xtask regtest` verbs and direct RPC
//! with the node credentials from the env json.

// Clippy's `allow-unwrap-in-tests` (clippy.toml) only recognises
// `#[cfg(test)]` code, not this integration-test crate. The file-level
// allow restores that policy (same as e2e_regtest.rs).
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use assert_cmd::Command;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const PASSWORD: &str = "futures-vault";
/// `sync --timeout` cap for a live harness convergence.
const SYNC_TIMEOUT: &str = "180s";
/// One whole RTM in satoshis.
const COIN_SATS: u64 = 100_000_000;
/// Future amount for the wallet-side sends (scenarios 1/2): 10 RTM.
const FUTURE_SATS: u64 = 1_000_000_000;
/// Future amount for the faucet-side future (scenario 3): 5 RTM.
const FAUCET_FUTURE_SATS: u64 = 500_000_000;
/// One-time throwaway regtest key (WIF, regtest prefix 0xEF, compressed)
/// shared between wallet B and the faucet node — never a mainnet secret;
/// passed by file/RPC parameter only, never printed.
const WIF: &str = "cUUk4QYK8Bd7LXPBCWrczcB6Kfa8vT6nyrV24sKpvAz7PHR6ns2B";
/// Funding for wallet A (two 100 RTM special fees + two 10 RTM payments
/// + miner fees).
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
        code,
        0,
        "xtask regtest {verb:?} failed:\nstdout: {out}\nstderr: {err}"
    );
    out
}

/// Advance the mocked clock on every node (`mocktime SECS` computes from
/// the current tip's block time, so consecutive calls are monotonic).
fn mocktime(secs: i64) {
    xtask_ok(&["mocktime", &secs.to_string()]);
}

/// Mine `n` blocks (the faucet node mines; rewards to its wallet,
/// immature for 100 confirmations).
fn mine(n: i64) {
    xtask_ok(&["mine", &n.to_string()]);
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

/// `balance --json` fields we assert on.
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

/// `future list --json` → the `locks` array.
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
fn fund(addr: &str, rtm: &str) {
    xtask_ok(&["fund", addr, rtm]);
}

/// `future send` with `--yes --json` → the broadcast txid. Asserts the
/// draft carried the NODE's spork-22 futures fee (see
/// `node_futures_fee_rt`) above the miner fee.
fn future_send(nodes: &[Node], dir: &str, to: &str, amount: u64, trigger: &[&str]) -> String {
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
        .any(|w| w.as_str().is_some_and(|w| w.contains("RTM in network fees")))
    {
        panic!("draft warnings do not name the futures fee: {draft}");
    }
    v["txid"]
        .as_str()
        .expect("confirmed future send returns a txid")
        .to_string()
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
    let v = rpc(&nodes[0], "spork", json!(["show"]))
        .expect("spork show on the controller");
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
                let out = format!("{:.8}", amount - fee);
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

/// The faucet's raw-tx builder for a test-only spend of ONE outpoint,
/// bypassing coin selection: `createrawtransaction` (explicit input only,
/// output of `out_rtm` to a fresh faucet address) →
/// `signrawtransactionwithwallet` → `sendrawtransaction`. `Ok` carries the
/// broadcast txid; `Err` carries the node's error message verbatim (that
/// is where the consensus reject reason surfaces).
fn faucet_spend(nodes: &[Node], txid: &str, vout: u32, out_rtm: &str) -> Result<String, String> {
    let node = &nodes[0];
    let addr_v = rpc(node, "getnewaddress", json!([])).map_err(|e| format!("getnewaddress: {e}"))?;
    let addr = addr_v
        .as_str()
        .map(String::from)
        .ok_or_else(|| format!("getnewaddress returned no address: {addr_v}"))?;
    let hex_v = rpc(
        node,
        "createrawtransaction",
        json!([[txid, vout], [{"address": addr, "amount": out_rtm}]]),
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

/// Mine `n` blocks and sync the wallets (`dir_a` may be absent when the
/// scenario no longer touches wallet A).
fn mine_and_sync(n: i64, dir_a: Option<&str>, dir_b: &str, endpoints: &str) {
    mine(n);
    if let Some(d) = dir_a {
        sync(d, endpoints);
    }
    sync(dir_b, endpoints);
}

// ---------------------------------------------------------------------------
// scenarios

/// Decision 2 — the mocktime path: `--after-time 600`. The NODE side is
/// driven by `cargo xtask regtest mocktime`; the wallet side documents the
/// wall-clock asymmetry (its time trigger is already past by 2026-vs-2021,
/// so the coin is spendable to B at once while the node still rejects).
fn scenario_2_mocktime(nodes: &[Node], dir_a: &str, dir_b: &str, addr_b: &str, endpoints: &str) {
    let txid = future_send(
        nodes,
        dir_a,
        addr_b,
        FUTURE_SATS,
        &["--after-time", "600"],
    );
    mine_and_sync(1, Some(dir_a), dir_b, endpoints);

    // Wallet B's view: the 600 s trigger is (by its real clock) already
    // past the confirmed (mock-2021) block time → spendable immediately,
    // and the coin counts in available, not in future_locked_sats.
    let lock = lock_for(dir_b, &txid);
    assert_eq!(lock["lock_time"].as_i64(), Some(600), "{lock}");
    assert!(
        lock["spendable"].as_bool() == Some(true),
        "wallet time trigger (wall clock) already fired: {lock}"
    );
    assert_eq!(
        balance_field(dir_b, "future_locked_sats"),
        0,
        "time-locked coin counts available by the wallet's clock: {}",
        balance(dir_b)
    );
    assert_eq!(
        balance_field(dir_b, "confirmed_sats"),
        FUTURE_SATS,
        "coin must be in available: {}",
        balance(dir_b)
    );

    // NODE side (its mocked clock has not advanced 600 s past the
    // confirmed block): the spend is rejected — naming the reason.
    let vout = 0u32; // lockOutputIndex = the recipient output (single output here)
    let err = faucet_spend(nodes, &txid, vout, "9.90000000").expect_err("pre-maturity spend must be rejected");
    assert_premature_reject(&err);

    // Advance the node's clock past the confirmed block time + 600 s and
    // mine: the same explicit-input spend is now ACCEPTED.
    mocktime(601);
    mine_and_sync(1, Some(dir_a), dir_b, endpoints);
    let spent_txid = faucet_spend(nodes, &txid, vout, "9.90000000")
        .unwrap_or_else(|e| panic!("post-mocktime spend must be accepted, got: {e}"));
    let mempool = rpc(&nodes[0], "getrawmempool", json!([])).unwrap();
    assert!(
        mempool.as_array().is_some_and(|m| m.iter().any(|t| t.as_str() == Some(&spent_txid))),
        "accepted spend {spent_txid} must sit in the mempool: {mempool}"
    );
    mine_and_sync(1, Some(dir_a), dir_b, endpoints);
    // B sees the coin spent: it leaves available.
    assert_eq!(
        balance_field(dir_b, "confirmed_sats"),
        0,
        "spent coin must leave available: {}",
        balance(dir_b)
    );
}

/// Decision 1 (+ 4) — the blocks path: `--after-blocks 3`. Premature spend
/// rejected (reason named); at tip − confirmed_height ≥ 3 the wallet
/// unlocks (spendable + `future_locked_sats` → available) and the node
/// accepts the same spend.
fn scenario_1_blocks(nodes: &[Node], dir_a: &str, dir_b: &str, addr_b: &str, endpoints: &str) {
    let txid = future_send(
        nodes,
        dir_a,
        addr_b,
        FUTURE_SATS,
        &["--after-blocks", "3"],
    );
    mine_and_sync(1, Some(dir_a), dir_b, endpoints);

    // Confirmed one block deep: locked, 3 blocks away.
    let lock = lock_for(dir_b, &txid);
    assert_eq!(lock["maturity"].as_u64(), Some(3), "{lock}");
    assert!(
        lock["spendable"].as_bool() == Some(false),
        "not yet mature: {lock}"
    );
    let cd = lock["countdown"].clone();
    assert_eq!(
        cd["blocks_left"].as_u64(),
        Some(3),
        "countdown must show 3 blocks left: {cd}"
    );
    assert_eq!(
        balance_field(dir_b, "future_locked_sats"),
        FUTURE_SATS,
        "locked coin must sit in future_locked_sats: {}",
        balance(dir_b)
    );
    assert_eq!(
        balance_field(dir_b, "confirmed_sats"),
        0,
        "locked coin must NOT count available: {}",
        balance(dir_b)
    );

    // Node rejects the premature spend (block trigger not met: depth 1 < 3).
    let vout = 0u32;
    let err = faucet_spend(nodes, &txid, vout, "9.90000000").expect_err("pre-maturity spend must be rejected");
    assert_premature_reject(&err);

    // Two more blocks: still 1 short — the wallet must stay locked.
    mine_and_sync(2, Some(dir_a), dir_b, endpoints);
    let lock = lock_for(dir_b, &txid);
    assert!(
        lock["spendable"].as_bool() == Some(false),
        "2 of 3 blocks: still locked: {lock}"
    );
    assert_eq!(
        balance_field(dir_b, "future_locked_sats"),
        FUTURE_SATS,
        "still locked: {}",
        balance(dir_b)
    );

    // The third block: the trigger fires.
    mine_and_sync(1, Some(dir_a), dir_b, endpoints);
    let lock = lock_for(dir_b, &txid);
    assert!(
        lock["spendable"].as_bool() == Some(true),
        "mature after 3 blocks: {lock}"
    );
    assert!(
        lock["countdown"].is_null(),
        "no countdown once spendable: {lock}"
    );
    // Decision 4: the balance moves at the trigger.
    assert_eq!(
        balance_field(dir_b, "future_locked_sats"),
        0,
        "unlock must empty future_locked_sats: {}",
        balance(dir_b)
    );
    assert_eq!(
        balance_field(dir_b, "confirmed_sats"),
        FUTURE_SATS,
        "unlocked coin must count available: {}",
        balance(dir_b)
    );

    // The node now accepts the same explicit-input spend.
    let spent_txid = faucet_spend(nodes, &txid, vout, "9.90000000")
        .unwrap_or_else(|e| panic!("post-maturity spend must be accepted, got: {e}"));
    mine_and_sync(1, Some(dir_a), dir_b, endpoints);
    assert_eq!(
        balance_field(dir_b, "confirmed_sats"),
        0,
        "spent coin must leave available: {}",
        balance(dir_b)
    );
    let _ = spent_txid;
}

/// Decision 3 — receiving a future: the faucet's wallet builds a
/// block-triggered future (spork-22 special fee paid by the faucet) and
/// it lands in wallet B locked until tip − confirmed_height ≥ 2.
fn scenario_3_receive(nodes: &[Node], dir_b: &str, addr_b: &str, endpoints: &str) {
    let addr_v = rpc(
        &nodes[0],
        "sendtoaddress",
        json!([addr_b, json!("5.00000000"), {"future_maturity": 2, "future_locktime": -1}]),
    )
    .unwrap_or_else(|e| panic!("faucet future sendtoaddress failed: {e}"));
    let txid = addr_v.as_str().map(String::from).unwrap_or_else(|| {
        panic!("faucet future sendtoaddress returned no txid: {addr_v}")
    });

    // Confirm it one block deep: still 1 short of maturity — the lock is
    // observed on a CONFIRMED coin (unconfirmed mempool coins count in no
    // balance bucket, so the locked-balance asserts stay unambiguous).
    mine(1);
    sync(dir_b, endpoints);
    let lock = lock_for(dir_b, &txid);
    assert_eq!(lock["maturity"].as_u64(), Some(2), "{lock}");
    assert!(
        lock["spendable"].as_bool() == Some(false),
        "received future locked 1 of 2 deep: {lock}"
    );
    assert_eq!(
        lock["countdown"]["blocks_left"].as_u64(),
        Some(1),
        "one block short: {lock}"
    );
    assert_eq!(
        balance_field(dir_b, "future_locked_sats"),
        FAUCET_FUTURE_SATS,
        "received future must sit in future_locked_sats: {}",
        balance(dir_b)
    );

    // Maturity at 2 confirmations: the trigger fires, the balance moves.
    mine_and_sync(2, None, dir_b, endpoints);
    let lock = lock_for(dir_b, &txid);
    assert!(
        lock["spendable"].as_bool() == Some(true),
        "mature after 2 blocks: {lock}"
    );
    assert_eq!(
        balance_field(dir_b, "future_locked_sats"),
        0,
        "unlock must empty future_locked_sats: {}",
        balance(dir_b)
    );
    assert_eq!(
        balance_field(dir_b, "confirmed_sats"),
        FAUCET_FUTURE_SATS,
        "unlocked coin must count available: {}",
        balance(dir_b)
    );

    // And the node accepts spending it, like any matured coin.
    let spent_txid = faucet_spend(nodes, &txid, 0, "4.90000000")
        .unwrap_or_else(|e| panic!("post-maturity spend must be accepted, got: {e}"));
    mine_and_sync(1, None, dir_b, endpoints);
    assert_eq!(
        balance_field(dir_b, "confirmed_sats"),
        0,
        "spent coin must leave available: {}",
        balance(dir_b)
    );
    let _ = spent_txid;
}

// ---------------------------------------------------------------------------
// entry

/// All three decisions against one live harness (or the `$FUTURES_ONLY`
/// subset). Without a live env json the test prints `SKIP (no harness)`
/// and passes — bring one up with `cargo xtask regtest up`.
#[test]
fn e2e_futures_scenarios() {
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
    // Liveness: node0 must answer (a stale env json is a skip, not a fail).
    if rpc(&nodes[0], "getblockcount", json!([])).is_err() {
        println!("SKIP (no harness: node0 does not answer)");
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

    // Shared-key setup: wallet A (HD) sends the futures; wallet B (the
    // shared WIF) receives and tracks them; the faucet signs the
    // test-only spends of B's outputs.
    create_wallet(&dir_a);
    import_wallet(&dir_b);
    let addr_b = receive(&dir_b);
    let addr_a = receive(&dir_a);
    rpc(&nodes[0], "importprivkey", json!([WIF])).unwrap_or_else(|e| {
        panic!("faucet importprivkey failed (shared key): {e}")
    });

    // Leftover type-7 future coins from earlier runs in this env must not
    // sit in the faucet's pool once the shared key is tracked: the node's
    // coin selection does not exclude them and consensus rejects any spend
    // of an immature one (see sweep_faucet_futures).
    sweep_faucet_futures(&nodes);

    // Top the faucet up FIRST so the funding below always has spendable
    // source coins (coinbases take 100 confirmations to mature).
    top_up_faucet(&nodes);
    // Fund A enough for two 100 RTM special fees + two 10 RTM payments.
    // `fund` only lands the tx in the mempool (IS-locked, unconfirmed), and
    // `top_up_faucet` may have mined nothing (faucet already topped up) — so
    // mine explicitly to confirm the funding before the syncs below.
    fund(&addr_a, FUND_RTM);
    mine(2);
    sync(&dir_a, &endpoints);
    sync(&dir_b, &endpoints);
    assert!(
        balance_field(&dir_a, "confirmed_sats") >= FUND_RTM.parse::<u64>().unwrap() * 100_000_000,
        "funding must be confirmed before the sends: {}",
        balance(&dir_a)
    );

    let raw: Option<String> = std::env::var("FUTURES_ONLY").ok();
    let set: Option<Vec<u32>> = raw.map(|s| {
        s.split(',')
            .filter_map(|p| p.trim().parse().ok())
            .collect()
    });
    let want = |n: u32| set.as_deref().is_none_or(|v| v.is_empty() || v.contains(&n));

    if want(2) {
        scenario_2_mocktime(&nodes, &dir_a, &dir_b, &addr_b, &endpoints);
    }
    if want(1) {
        scenario_1_blocks(&nodes, &dir_a, &dir_b, &addr_b, &endpoints);
    }
    if want(3) {
        scenario_3_receive(&nodes, &dir_b, &addr_b, &endpoints);
    }

    // Leave the harness as found: full mode (never changed here), fresh
    // mocktime cadence and a mined block.
    mocktime(60);
    mine(1);
    println!("futures scenarios {set:?} green; harness restored");
}
