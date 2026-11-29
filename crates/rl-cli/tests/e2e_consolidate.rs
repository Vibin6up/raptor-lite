//! Live regtest E2E for input consolidation (card P6-V27; consolidation
//! spec §4's V27 row), against one live harness (`tools/regtest`,
//! `cargo xtask regtest up`). Gate-only: it needs the harness and a
//! faucet with 150 RTM to spare.
//!
//! The run, driven through `rl-cli consolidate` (P6-V25):
//! 1. The faucet pays HD wallet A 1,500 coins of 0.1 RTM: three
//!    transactions of 500 outputs each, mined in one block. (`sendmany`
//!    takes each address once, so each is a raw transaction of 500 outputs
//!    to A's first address that the faucet funds, signs and sends.)
//! 2. Send all (`send <whole balance> --fee-included`) is refused with
//!    `TxTooLarge`, and nothing is sent.
//! 3. The plan (`consolidate` without `--yes`) has 2 rounds: 3
//!    transactions over the 1,500 coins, then 1 over their 3 results.
//! 4. `consolidate --yes` signs and sends round 1 ONLY (P6-X44, one round
//!    per run) and exits 0 on its own, with no block mined: node0's mempool
//!    then holds exactly those 3 transactions, each spending only A's
//!    coins into one output to A, and stays that way. The end carries the
//!    "run again" warning. A plan made now finds nothing to combine (the 3
//!    new coins are unconfirmed), so running again early is harmless.
//! 5. Mine, then `consolidate --yes` again: one transaction combines the 3
//!    round-1 coins, the run ends `completed` with no warning.
//! 6. Mine: A holds one coin, the balance is 150 RTM minus both runs'
//!    fees, and a new plan says "one_coin".
//! 7. Send all is accepted now.
//!
//! "Confirm, then lock" has no outside handle here: the CLI process holds
//! the only Core of the data folder, and the CLI has no lock command. The
//! run keeps its signed transactions in memory, so it does not ask for the
//! keys again; the lock cases are rl-core's (V24a "a lock right after
//! confirm returns leaves the run intact", X44 "a two-round plan sends
//! exactly round one and ends").
//!
//! No env json (or a dead node0) prints an `E2E-SKIP:` marker and passes;
//! with the harness up every step asserts (no other early return).

// Clippy's `allow-unwrap-in-tests` only recognises `#[cfg(test)]` code.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use assert_cmd::Command;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

const PASSWORD: &str = "Rv8#nTq3!wLs";

const SYNC_TIMEOUT: &str = "180s";

/// 0.1 RTM, one funding coin.
const COIN_SATS: u64 = 10_000_000;

/// Outputs per funding transaction, and funding transactions.
const OUTS_PER_TX: usize = 500;
const FUND_TXS: usize = 3;

/// 1,500 × 0.1 RTM = 150 RTM.
const TOTAL_SATS: u64 = COIN_SATS * (OUTS_PER_TX * FUND_TXS) as u64;

/// The threshold (200 RTM, the GUI's default): every funding coin is
/// under it.
const BELOW: &str = "20000000000";

/// The faucet's spendable floor before funding: 150 RTM plus fees.
const FAUCET_MIN_RTM: f64 = 160.0;

/// The send/consolidate refusal for too many small coins (rl-core
/// `CoreError::TxTooLarge`, finding 026).
const TOO_LARGE: &str = "This wallet has too many small coins to send in one transaction.";

// ---------------------------------------------------------------------------
// harness plumbing (same pattern as e2e_futures.rs)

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
fn load_env() -> Result<Vec<Node>, String> {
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
    Ok(nodes)
}

/// One JSON-RPC call against a node (credentials straight from the env
/// json — the harness owns them). Returns the `result` field; an RPC error
/// (or transport failure) is an `Err` with the node's message.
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
            "@-",
            &format!("http://127.0.0.1:{}", node.rpc_port),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            // The funding transactions run to ~35 KB of hex: the body goes
            // on stdin, not the command line.
            use std::io::Write;
            if let Some(mut stdin) = c.stdin.take() {
                stdin.write_all(body.to_string().as_bytes())?;
            }
            c.wait_with_output()
        })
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

fn rpc_ok(node: &Node, method: &str, params: Value) -> Value {
    rpc(node, method, params).unwrap_or_else(|e| panic!("rpc {method} failed: {e}"))
}

/// `cargo xtask regtest <verb…>` from the repo root; must succeed.
fn xtask_ok(verb: &[&str]) -> String {
    let mut args = vec!["run", "-q", "-p", "xtask", "--", "regtest"];
    args.extend_from_slice(verb);
    let out = std::process::Command::new("cargo")
        .args(&args)
        .current_dir(repo_root())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "xtask regtest {verb:?} failed:\nstdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

/// Mine `n` blocks on the faucet.
fn mine(n: i64) {
    xtask_ok(&["mine", &n.to_string()]);
}

/// Confirm the given txs with the harness `mine-tx` verb (P4-T5-F1): it
/// waits for node0's IS lock on each, mines one block, and carries a tx
/// left out through the 3 s / 601 s bump paths; it fails if any is still
/// unmined.
fn mine_tx(txids: &[&str]) {
    let verb: Vec<&str> = std::iter::once("mine-tx")
        .chain(txids.iter().copied())
        .collect();
    let out = xtask_ok(&verb);
    println!("  [mine-tx] {}", out.trim_end());
}

fn mempool(nodes: &[Node]) -> BTreeSet<String> {
    rpc_ok(&nodes[0], "getrawmempool", json!([]))
        .as_array()
        .expect("getrawmempool is an array")
        .iter()
        .map(|t| t.as_str().unwrap().to_string())
        .collect()
}

/// Wait until `txid` sits in node0's mempool (wallet broadcasts travel
/// P2P through the smartnodes).
fn wait_mempool(nodes: &[Node], txid: &str, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if mempool(nodes).contains(txid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    panic!(
        "{what}: {txid} not in node0's mempool after 60 s: {:?}",
        mempool(nodes)
    );
}

fn faucet_balance(nodes: &[Node]) -> f64 {
    rpc_ok(&nodes[0], "getwalletinfo", json!([]))["balance"]
        .as_f64()
        .expect("getwalletinfo has a balance")
}

/// Mine 10-block batches until the faucet's spendable balance covers the
/// funding (coinbases take 100 confirmations to mature).
fn top_up_faucet(nodes: &[Node]) {
    for _ in 0..24 {
        if faucet_balance(nodes) >= FAUCET_MIN_RTM {
            return;
        }
        mine(10);
    }
    panic!(
        "faucet balance {} RTM < {FAUCET_MIN_RTM} after 24 top-up batches",
        faucet_balance(nodes)
    );
}

fn faucet_address(nodes: &[Node]) -> String {
    rpc_ok(&nodes[0], "getnewaddress", json!([]))
        .as_str()
        .expect("getnewaddress returns an address")
        .to_string()
}

/// One funding transaction: `OUTS_PER_TX` outputs of 0.1 RTM to `addr`,
/// funded, signed and sent by the faucet wallet. `createrawtransaction`
/// takes each address once, so its one-output template is widened by
/// hand: the serialisation is `version(4) vin(00) vout-count(01)
/// output(34) locktime(4)`, and the output repeats under the count
/// `fd f4 01` (500).
fn fund_500(nodes: &[Node], addr: &str) -> String {
    let mut one = serde_json::Map::new();
    one.insert(addr.to_string(), json!(0.1));
    let template = rpc_ok(&nodes[0], "createrawtransaction", json!([[], one]));
    let t = template.as_str().unwrap();
    assert_eq!(t.len(), 88, "one-output template: {t}");
    assert_eq!(&t[8..12], "0001", "no inputs, one output: {t}");
    let (version, output, locktime) = (&t[..8], &t[12..80], &t[80..]);
    assert_eq!(
        &output[..16],
        "8096980000000000",
        "0.1 RTM, little-endian: {t}"
    );
    assert_eq!(OUTS_PER_TX, 0x01f4);
    let raw = format!("{version}00fdf401{}{locktime}", output.repeat(OUTS_PER_TX));
    let funded = rpc_ok(&nodes[0], "fundrawtransaction", json!([raw]));
    let signed = rpc_ok(
        &nodes[0],
        "signrawtransactionwithwallet",
        json!([funded["hex"]]),
    );
    assert_eq!(
        signed["complete"],
        Value::Bool(true),
        "faucet signs: {signed}"
    );
    rpc_ok(&nodes[0], "sendrawtransaction", json!([signed["hex"]]))
        .as_str()
        .unwrap()
        .to_string()
}

// ---------------------------------------------------------------------------
// CLI plumbing

/// The built `rl-cli` binary, hermetic (no ambient data-dir/password leak).
fn cli(args: &[&str]) -> std::process::Output {
    let mut c = Command::cargo_bin("rl-cli").expect("rl-cli binary is built by cargo test");
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c.env_remove("RL_2FA_CODE");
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
        "rl-cli {args:?} failed: stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    json_stdout(&out)
}

/// A one-shot `sync --connect …` that must reach steady state.
fn sync(dir: &str, endpoints: &str) {
    let v = cli_json_ok(&[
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
    assert_eq!(v.get("synced"), Some(&Value::Bool(true)), "{v}");
}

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

fn sats(v: &Value, field: &str) -> u64 {
    v[field]
        .as_u64()
        .unwrap_or_else(|| panic!("{field} missing: {v}"))
}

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
    v["address"].as_str().expect("receive address").to_string()
}

/// `send TO AMOUNT --fee-included --yes`: the GUI's Send all, from the CLI
/// (the whole balance as the total, the fee out of it).
fn send_all(dir: &str, endpoints: &str, to: &str, amount: u64) -> std::process::Output {
    cli(&[
        "send",
        to,
        &amount.to_string(),
        "--fee-included",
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
    ])
}

/// The plan alone (no `--yes`: nothing is signed or sent).
fn plan_only(dir: &str, endpoints: &str) -> Value {
    let v = cli_json_ok(&[
        "consolidate",
        "--below",
        BELOW,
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
    assert_eq!(v["event"], "plan", "{v}");
    assert_eq!(v["confirmed"], Value::Bool(false), "{v}");
    v["plan"].clone()
}

/// The confirmed run, detached: one JSON line per event lands in
/// `out_path` (stdout is line-buffered). Killed on drop, so a red assert
/// leaves no process behind.
struct Run {
    child: Child,
    out_path: PathBuf,
    err_path: PathBuf,
}

impl Run {
    fn start(dir: &str, endpoints: &str, base: &Path) -> Run {
        let out_path = base.join("consolidate.stdout");
        let err_path = base.join("consolidate.stderr");
        let out_f = std::fs::File::create(&out_path).unwrap();
        let err_f = std::fs::File::create(&err_path).unwrap();
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_rl-cli"));
        c.env_remove("RL_DATA_DIR");
        c.env_remove("RL_VAULT_PASSWORD");
        c.env_remove("RL_2FA_CODE");
        c.args([
            "consolidate",
            "--below",
            BELOW,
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
        c.stdin(Stdio::null())
            .stdout(Stdio::from(out_f))
            .stderr(Stdio::from(err_f));
        Run {
            child: c.spawn().expect("spawn rl-cli consolidate"),
            out_path,
            err_path,
        }
    }

    /// Every complete JSON line so far.
    fn lines(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.out_path)
            .unwrap_or_default()
            .lines()
            .map(|l| {
                serde_json::from_str(l)
                    .unwrap_or_else(|e| panic!("consolidate --json line is not JSON ({e}): {l:?}"))
            })
            .collect()
    }

    fn streams(&self) -> String {
        format!(
            "stdout:\n{}\nstderr:\n{}",
            std::fs::read_to_string(&self.out_path).unwrap_or_default(),
            std::fs::read_to_string(&self.err_path).unwrap_or_default()
        )
    }

    /// Wait up to `secs` for a line `pick` accepts. An exit first is red.
    fn wait_for(&mut self, secs: u64, what: &str, pick: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(v) = self.lines().into_iter().find(|v| pick(v)) {
                return v;
            }
            if let Some(st) = self.child.try_wait().unwrap() {
                // One last read: the line may have landed with the exit.
                if let Some(v) = self.lines().into_iter().find(|v| pick(v)) {
                    return v;
                }
                panic!(
                    "{what}: consolidate exited ({st}) first\n{}",
                    self.streams()
                );
            }
            if Instant::now() >= deadline {
                panic!("{what}: not within {secs} s\n{}", self.streams());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Wait for the process to exit; its code.
    fn wait_exit(&mut self, secs: u64) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(st) = self.child.try_wait().unwrap() {
                return st.code().unwrap_or(-1);
            }
            if Instant::now() >= deadline {
                panic!(
                    "consolidate did not exit within {secs} s\n{}",
                    self.streams()
                );
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// node0's view of a wallet tx: (input count, the one output's address
/// and value). Asserts the one-output shape.
fn one_output_tx(nodes: &[Node], txid: &str) -> (usize, String, u64) {
    let tx = rpc_ok(&nodes[0], "getrawtransaction", json!([txid, true]));
    let vin = tx["vin"].as_array().unwrap().len();
    let vout = tx["vout"].as_array().unwrap();
    assert_eq!(vout.len(), 1, "a consolidation tx has one output: {tx}");
    let spk = &vout[0]["scriptPubKey"];
    let addr = spk["addresses"][0]
        .as_str()
        .or_else(|| spk["address"].as_str())
        .unwrap_or_else(|| panic!("output address: {tx}"))
        .to_string();
    let value = vout[0]["valueSat"]
        .as_u64()
        .unwrap_or_else(|| (vout[0]["value"].as_f64().unwrap() * 1e8).round() as u64);
    (vin, addr, value)
}

/// The owner's words (11-26), as the CLI prints them and the GUI shows them.
const WARNING: &str = "Warning: Some outputs were below your chosen consolidation threshold. If \
                       you want to complete consolidation, you must wait for these transactions \
                       to confirm (usually 1 block) and then run the consolidation process \
                       again.";

fn txids_of_round(end: &Value, round: u64) -> BTreeSet<String> {
    end["txs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["round"].as_u64() == Some(round))
        .map(|t| t["txid"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn e2e_consolidate_rounds() {
    if !env_json_path().is_file() {
        println!("E2E-SKIP: e2e_consolidate_rounds: no harness");
        return;
    }
    let nodes = match load_env() {
        Ok(v) => v,
        Err(e) => {
            println!("E2E-SKIP: e2e_consolidate_rounds: no harness ({e})");
            return;
        }
    };
    // Liveness: node0 must answer (a stale env json is a skip, not a fail).
    if rpc(&nodes[0], "getblockcount", json!([])).is_err() {
        println!("E2E-SKIP: e2e_consolidate_rounds: node0 does not answer");
        return;
    }
    let t0 = Instant::now();
    let lap = |what: &str| {
        println!(
            "[e2e-consolidate] {:>6.1} s  {what}",
            t0.elapsed().as_secs_f64()
        )
    };

    // Three smartnode P2P ports feed `--connect`.
    let endpoints: Vec<String> = nodes
        .iter()
        .filter(|n| n.role == "smartnode")
        .take(3)
        .map(|n| format!("127.0.0.1:{}", n.p2p_port))
        .collect();
    assert_eq!(
        endpoints.len(),
        3,
        "the harness has three smartnodes: {nodes:?}"
    );
    let endpoints = endpoints.join(",");

    let base = std::env::temp_dir().join(format!("rl-e2e-consolidate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir_path = base.join("wallet-a");
    std::fs::create_dir_all(&dir_path).unwrap();
    let dir = dir_path.to_str().unwrap().to_string();

    create_wallet(&dir);
    let addr = receive(&dir);

    // 1. 1,500 coins of 0.1 RTM in three 500-output txs, one block.
    top_up_faucet(&nodes);
    // A clean mempool, so "exactly the 3 round-1 txs" below means it.
    let left = mempool(&nodes);
    if !left.is_empty() {
        let left: Vec<&str> = left.iter().map(String::as_str).collect();
        mine_tx(&left);
    }
    let fund: Vec<String> = (0..FUND_TXS).map(|_| fund_500(&nodes, &addr)).collect();
    let fund_refs: Vec<&str> = fund.iter().map(String::as_str).collect();
    mine_tx(&fund_refs);
    let blocks: BTreeSet<String> = fund
        .iter()
        .map(|t| {
            rpc_ok(&nodes[0], "gettransaction", json!([t]))["blockhash"]
                .as_str()
                .unwrap_or_else(|| panic!("funding {t} is mined"))
                .to_string()
        })
        .collect();
    assert_eq!(
        blocks.len(),
        1,
        "the three funding txs share one block: {blocks:?}"
    );
    sync(&dir, &endpoints);
    let b = balance(&dir);
    assert_eq!(
        sats(&b, "confirmed_sats"),
        TOTAL_SATS,
        "150 RTM confirmed: {b}"
    );
    assert_eq!(sats(&b, "unconfirmed_sats"), 0, "{b}");
    lap("funded: 1,500 coins of 0.1 RTM in one block");

    // 2. Send all is too large for one transaction; nothing is sent.
    let to = faucet_address(&nodes);
    let pool_before = mempool(&nodes);
    let out = send_all(&dir, &endpoints, &to, TOTAL_SATS);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "Send all of 1,500 coins must be refused: {text}"
    );
    assert!(
        text.contains(TOO_LARGE),
        "the refusal is TxTooLarge's: {text}"
    );
    assert_eq!(mempool(&nodes), pool_before, "a refused send sends nothing");
    lap("Send all refused: TxTooLarge");

    // 3. The plan: 2 rounds, 3 txs over the 1,500 coins, then 1 over 3.
    let plan = plan_only(&dir, &endpoints);
    println!("[e2e-consolidate] plan: {plan}");
    assert_eq!(plan["coins"], json!(1_500), "{plan}");
    assert_eq!(plan["total_in_sats"], json!(TOTAL_SATS), "{plan}");
    assert_eq!(
        plan["destination"],
        json!(addr),
        "the first address: {plan}"
    );
    assert_eq!(plan["skipped_uneconomic"], json!(0), "{plan}");
    assert_eq!(plan["skipped_unconfirmed"], json!(0), "{plan}");
    assert_eq!(plan["left_for_next_run"], json!(0), "{plan}");
    assert_eq!(plan["result_coins"], json!(1), "{plan}");
    let rounds = plan["rounds"].as_array().unwrap();
    assert_eq!(rounds.len(), 2, "two rounds: {plan}");
    assert_eq!(
        (&rounds[0]["txs"], &rounds[0]["inputs"]),
        (&json!(3), &json!(1_500)),
        "round 1: {plan}"
    );
    assert_eq!(
        (&rounds[1]["txs"], &rounds[1]["inputs"]),
        (&json!(1), &json!(3)),
        "round 2: {plan}"
    );
    let total_fee = plan["total_fee_sats"].as_u64().unwrap();
    assert!(total_fee > 0, "{plan}");
    lap("plan: 2 rounds (3 + 1)");

    // 4. Confirm: round 1 is signed and sent, and the run ends by itself.
    //    No block is mined before the end line.
    let mut run = Run::start(&dir, &endpoints, &base);
    let confirmed = run.wait_for(120, "the confirmed plan line", |v| {
        v["event"] == "plan" && v["confirmed"] == Value::Bool(true)
    });
    assert_eq!(
        confirmed["plan"]["rounds"], plan["rounds"],
        "the same plan: {confirmed}"
    );
    let end = run.wait_for(180, "the end line of run 1", |v| v["event"] == "end");
    let code = run.wait_exit(60);
    println!("[e2e-consolidate] run 1: {end}");
    assert_eq!(end["end"], "completed", "{end}\n{}", run.streams());
    assert_eq!((code, &end["ok"]), (0, &Value::Bool(true)), "{end}");
    assert_eq!(
        (&end["progress"]["sent"], &end["progress"]["total"]),
        (&json!(3), &json!(3)),
        "round 1 only: {end}"
    );
    assert_eq!(end["progress"]["rounds"], json!(1), "{end}");
    assert_eq!(end["warning"], json!(WARNING), "{end}");
    assert!(txids_of_round(&end, 2).is_empty(), "no round 2: {end}");
    let fee1: u64 = end["txs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["fee_sats"].as_u64().unwrap())
        .sum();
    assert_eq!(
        json!(fee1),
        rounds[0]["fee_sats"],
        "run 1 pays round 1's fees: {end}"
    );
    lap("run 1: round 1 sent, ended completed (exit 0) with the warning, no block mined");
    // node0's mempool holds exactly the 3 round-1 txs.
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut pool = mempool(&nodes);
    while pool.len() < 3 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
        pool = mempool(&nodes);
    }
    let fund_set: BTreeSet<&str> = fund.iter().map(String::as_str).collect();
    let mut inputs = 0;
    for t in &pool {
        let (vin, out_addr, _) = one_output_tx(&nodes, t);
        assert_eq!(out_addr, addr, "round 1 pays the first address");
        let tx = rpc_ok(&nodes[0], "getrawtransaction", json!([t, true]));
        for i in tx["vin"].as_array().unwrap() {
            assert!(
                fund_set.contains(i["txid"].as_str().unwrap()),
                "round 1 spends only the funding coins: {t}"
            );
        }
        inputs += vin;
    }
    // A late fourth would be red too: look again after a few seconds.
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(mempool(&nodes), pool, "the mempool stays at round 1");
    assert_eq!(
        pool.len(),
        3,
        "node0's mempool holds exactly the 3 round-1 txs: {pool:?}"
    );
    assert_eq!(inputs, 1_500, "round 1 spends all 1,500 coins");
    assert_eq!(
        txids_of_round(&end, 1),
        pool,
        "round 1 is what node0 holds: {end}"
    );
    lap("node0 mempool: exactly the 3 round-1 txs (1,500 inputs)");
    // Running again early is harmless: the 3 new coins are unconfirmed, so
    // a plan has nothing to sign.
    let early = plan_only(&dir, &endpoints);
    assert_eq!(early["id"], Value::Null, "nothing to confirm yet: {early}");
    assert_eq!(early["coins"], json!(0), "{early}");
    // C3: the summary counts the 3 new coins as not confirmed yet.
    assert_eq!(
        early["skipped_unconfirmed"],
        json!(3),
        "round 1's outputs: {early}"
    );
    assert_eq!(mempool(&nodes), pool, "an early plan sends nothing");
    lap("an early second plan: nothing to combine");

    // 5. Mine, then run again: one transaction over the 3 round-1 coins.
    let round1: Vec<&str> = pool.iter().map(String::as_str).collect();
    mine_tx(&round1);
    sync(&dir, &endpoints);
    let mut run = Run::start(&dir, &endpoints, &base);
    let end = run.wait_for(300, "the end line of run 2", |v| v["event"] == "end");
    let code = run.wait_exit(60);
    println!("[e2e-consolidate] run 2: {end}");
    assert_eq!(end["end"], "completed", "{end}\n{}", run.streams());
    assert_eq!((code, &end["ok"]), (0, &Value::Bool(true)), "{end}");
    assert_eq!(end["progress"]["sent"], json!(1), "{end}");
    assert_eq!(
        end["warning"],
        Value::Null,
        "nothing left to combine: {end}"
    );
    let round2 = txids_of_round(&end, 1);
    assert_eq!(round2.len(), 1, "{end}");
    let round2 = round2.into_iter().next().unwrap();
    let fee2 = end["txs"][0]["fee_sats"].as_u64().unwrap();
    assert_eq!(
        fee1 + fee2,
        total_fee,
        "both runs together pay what the first plan showed: {end}"
    );
    wait_mempool(&nodes, &round2, "run 2");
    let (vin2, addr2, value2) = one_output_tx(&nodes, &round2);
    assert_eq!(
        (vin2, addr2.as_str()),
        (3, addr.as_str()),
        "run 2 combines the 3 round-1 coins"
    );
    let tx2 = rpc_ok(&nodes[0], "getrawtransaction", json!([round2, true]));
    for i in tx2["vin"].as_array().unwrap() {
        assert!(
            pool.contains(i["txid"].as_str().unwrap()),
            "run 2 spends round 1: {tx2}"
        );
    }
    lap("mined; run 2 sent (3 inputs → 1), completed (exit 0), no warning");

    // 6. Mine: one coin left, 150 RTM minus the fees.
    mine_tx(&[&round2]);
    sync(&dir, &endpoints);
    let b = balance(&dir);
    let left = TOTAL_SATS - total_fee;
    assert_eq!(sats(&b, "confirmed_sats"), left, "150 RTM − fees: {b}");
    assert_eq!(sats(&b, "unconfirmed_sats"), 0, "{b}");
    assert_eq!(value2, left, "the one coin holds it all");
    let utxo = rpc_ok(&nodes[0], "gettxout", json!([round2, 0]));
    assert!(!utxo.is_null(), "the combined coin is unspent");
    let again = plan_only(&dir, &endpoints);
    assert_eq!(again["empty"], "one_coin", "one coin left: {again}");
    lap(&format!(
        "mined; one coin of {left} sats = 150 RTM − {total_fee} sats in fees"
    ));

    // 7. Send all is accepted now.
    let out = send_all(&dir, &endpoints, &to, left);
    assert!(
        out.status.success(),
        "Send all of one coin is accepted: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let sent = json_stdout(&out);
    assert_eq!(sent["confirmed"], Value::Bool(true), "{sent}");
    let txid = sent["txid"].as_str().expect("send txid").to_string();
    wait_mempool(&nodes, &txid, "Send all");
    mine_tx(&[&txid]);
    lap("Send all accepted and mined");

    println!(
        "[e2e-consolidate] summary: 2 runs (3 + 1 txs); mempool held {} round-1 txs; final balance \
         {left} sats (150 RTM − {total_fee}); {:.0} s",
        pool.len(),
        t0.elapsed().as_secs_f64()
    );
    let _ = std::fs::remove_dir_all(&base);
}
