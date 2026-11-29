//! The go/no-go test for asset creation and minting (P6-AS6; asset-create
//! spec card A6, section 7 steps 1-9). Raptoreum Core is the judge: every
//! step is proven by a regtest node's own RPC, not by the wallet's view.
//!
//! One scenario on one wallet (the CLI's `asset create`, `asset mint` and
//! `asset owned`; one create through `Core::confirm_unlocked` in process,
//! the GUI's way):
//!
//! 1. The node's `SPORK_22_SPECIAL_TX_FEE` says the fee; the draft's
//!    special fee is that byte. Without the stored spork row (a copy of the
//!    data folder) the create refuses (S-R1).
//! 2. `asset create`: the review (no confirm: nothing sent), then `--yes`:
//!    node0's mempool holds a version 3, type 8 transaction with the payload
//!    as entered, and no "waiting for the network" warning (review C10).
//! 3. (After 4.) One block: `getassetdetailsbyname` knows the asset (id =
//!    our txid, owner = target = our first address, 0 of 3 mints); inputs −
//!    outputs = 100 RTM + the reviewed miner fee, to the satoshi.
//! 4. Mint before that block: refused in the wallet, no transaction.
//! 5. Mints 1 and 2 (type 10; spec steps 5 and 6): after a block
//!    `getassetdetailsbyid` counts the mints and the supply, the mined
//!    output carries 1,000 units to our address, `asset owned` and `assets`
//!    agree. Mint 2 proves the supply count in the owner's sign string; its
//!    inputs carry no asset coin.
//! 7. Mint 3, then a fourth: "All 3 mints are used.", no transaction.
//! 8. `asset send` of 10.50 to a node address (decimals and the verified
//!    metadata row the create itself proved).
//! 9. A taken name: the network's refusal in the spec's words (S-E1),
//!    nothing spent, the coins free for the next draft. Reserved and
//!    lower-case names: refused in the wallet.
//! 10. An asset that mints to an address outside the wallet (a node's):
//!     the review says so, the prompt confirms it, and its mint's tokens
//!     arrive there.
//! 11. A create through `confirm_unlocked` (the GUI's no-password confirm).
//!
//! The other tests (P6-AS7; spec card A7, section 7 step 10) use the same
//! harness, one at a time:
//!
//! - `e2e_asset_restore`: a wallet restored from its words lists its assets
//!   (one with an owner address never paid, one that mints to a node) with
//!   Core's counts and mints on; a mint in the mempool only; two copies that
//!   mint at once.
//! - `e2e_asset_dup`: two creates of one name, neither mined.
//! - `e2e_asset_imported_owner`: the owner is an imported key.
//! - `e2e_asset_reorg`: the create's block goes away and comes back.
//!
//! `--connect` names all four smartnodes: a create goes to one peer first
//! and needs another to announce it (or three to relay it to; reviews C3
//! and C10 of P6-AS4), so fewer endpoints could end a good create without
//! an answer.
//!
//! Two of the spec's proofs are read another way: the harness nodes run
//! without `-assetindex`, so `listassetbalancesbyaddress` answers nothing;
//! the mined output's own asset data and node0's wallet (`listassetsbalance`,
//! whole units) stand in.
//!
//! Harness resolution and the skip-if-no-harness contract mirror
//! `e2e_assets.rs`: no env json (or a dead node) prints an `E2E-SKIP:`
//! marker and passes — bring one up with `cargo xtask regtest up`.

// Clippy's `allow-unwrap-in-tests` (clippy.toml) only recognises
// `#[cfg(test)]` code, not this integration-test crate. The file-level
// allow restores that policy (same as e2e_assets.rs).
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

/// P6-V42 (finding 070 item 5): an early return's marker goes straight to
/// stderr, past libtest's output capture.
macro_rules! early_return {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

use assert_cmd::Command;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rl_core::api::{
    AssetCreateRequest, CoreConfig, CoreWarning, Event, OwnerChoice, SecretString, TargetChoice,
};
use rl_core::driver::LiveDriver;
use rl_core::{Chain, Params};
use serde_json::{Value, json};

const NAME: &str = "e2e_asset_issue";
/// The test wallet's password (12+ characters, P6-V09).
const PASSWORD: &str = "Kp4!zW9#mQ2x";
const COIN: u64 = 100_000_000;
/// `sync --timeout` cap for a live harness convergence.
const SYNC_TIMEOUT: &str = "180s";
/// Faucet coins: 7 special fees of 100 RTM, and room for the drafts that
/// never go out.
const FUND_RTM: [&str; 3] = ["300", "300", "300"];

const S_R1: &str =
    "The wallet doesn't know the network's asset fee yet. Wait for sync to finish, then try again.";
const WAITING_FIRST_BLOCK: &str = "Waiting for the asset's first block.";
const CREATE_NOTE: &str =
    "The creation fee is not refundable. The name and decimals can never be changed.";
const OUTSIDE_NOTE: &str = "Tokens minted to an address outside this wallet belong to whoever \
     holds that address. This wallet can't see or move them.";

// ---------------------------------------------------------------------------
// harness plumbing (mirrors e2e_assets.rs)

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

/// One JSON-RPC call against a node (credentials from the env json).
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

fn rpc_ok(node: &Node, method: &str, params: Value) -> Value {
    rpc(node, method, params).unwrap_or_else(|e| panic!("{e}"))
}

/// Run a `cargo xtask regtest <verb…>` that must succeed (repo root).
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

// ---------------------------------------------------------------------------
// what Core says

/// node0's mempool, sorted.
fn mempool(node: &Node) -> Vec<String> {
    let mut v: Vec<String> = rpc_ok(node, "getrawmempool", json!([]))
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap().to_string())
        .collect();
    v.sort();
    v
}

/// Wait until `node`'s mempool holds `txid` (relay runs on the mocked
/// clock, so nudge it).
fn wait_mempool(node: &Node, txid: &str) {
    for _ in 0..20 {
        if mempool(node).iter().any(|t| t == txid) {
            return;
        }
        xtask_ok(&["mocktime", "1"]);
        std::thread::sleep(Duration::from_secs(1));
    }
    panic!("{txid} never reached node {}'s mempool", node.idx);
}

/// `getrawtransaction <txid> 1`.
fn raw_tx(node: &Node, txid: &str) -> Value {
    rpc_ok(node, "getrawtransaction", json!([txid, 1]))
}

/// Mine `txid` (the harness waits for its InstantSend lock first) and prove
/// it is in a block.
fn mine_tx(node: &Node, txid: &str) {
    let out = xtask_ok(&["mine-tx", txid]);
    println!("  [mine-tx] {}", out.trim());
    let v = raw_tx(node, txid);
    assert!(
        v["confirmations"].as_u64().unwrap_or(0) >= 1,
        "{txid} must be mined: {v}"
    );
}

/// A JSON RTM number as satoshi.
fn sats(v: &Value) -> u64 {
    (v.as_f64().unwrap_or_else(|| panic!("a number: {v}")) * COIN as f64).round() as u64
}

/// A JSON number that Core may print as a number or a string.
fn num(v: &Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_f64().map(|f| f as i64))
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or_else(|| panic!("a number: {v}"))
}

/// What `txid` pays in fees: the values of the coins it spends minus its
/// outputs, read from the node.
fn paid_fee(node: &Node, txid: &str) -> u64 {
    let tx = raw_tx(node, txid);
    let inputs: u64 = tx["vin"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            let prev = raw_tx(node, i["txid"].as_str().unwrap());
            let n = i["vout"].as_u64().unwrap() as usize;
            sats(&prev["vout"][n]["value"])
        })
        .sum();
    let outputs: u64 = tx["vout"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| sats(&o["value"]))
        .sum();
    inputs - outputs
}

/// The outputs of `txid` that carry `asset_id`: (address text of the
/// script, whole units ×1e8).
fn asset_outputs(tx: &Value, asset_id: &str) -> Vec<(String, u64)> {
    tx["vout"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["scriptPubKey"]["asset"]["asset_id"] == json!(asset_id))
        .map(|o| {
            let spk = &o["scriptPubKey"];
            (spk["addresses"].to_string(), sats(&spk["asset"]["amount"]))
        })
        .collect()
}

fn asset_by_id(node: &Node, id: &str) -> Value {
    rpc_ok(node, "getassetdetailsbyid", json!([id]))
}

/// node0's wallet holding of `name` in whole units (0 when none).
fn node_units(node: &Node, name: &str) -> i64 {
    let v = rpc_ok(node, "listassetsbalance", json!([]));
    v.get(name).map_or(0, |a| num(&a["Balance"]))
}

// ---------------------------------------------------------------------------
// the wallet

/// The built `rl-cli` binary, hermetic, with `stdin` piped.
fn cli_in(args: &[&str], stdin: &str) -> std::process::Output {
    let mut c = Command::cargo_bin("rl-cli").expect("rl-cli binary is built by cargo test");
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c.args(args);
    c.write_stdin(stdin.to_string());
    c.output().unwrap()
}

/// `--json` stdout is strict: exactly one object on one line.
fn json_stdout(out: &std::process::Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    serde_json::from_str(s.trim()).unwrap_or_else(|e| {
        panic!(
            "strict --json stdout is not one JSON object: {e}\nstdout: {s:?}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    })
}

struct Wallet {
    dir: String,
    endpoints: String,
}

impl Wallet {
    fn run(&self, args: &[&str], stdin: &str) -> std::process::Output {
        let mut all = args.to_vec();
        all.extend_from_slice(&[
            "--data-dir",
            &self.dir,
            "--network",
            "regtest",
            "--connect",
            &self.endpoints,
        ]);
        cli_in(&all, stdin)
    }

    /// A `--json` command that must succeed.
    fn ok(&self, args: &[&str]) -> Value {
        let mut all = args.to_vec();
        all.push("--json");
        let out = self.run(&all, "");
        let v = json_stdout(&out);
        assert!(
            out.status.success() && v["ok"] == json!(true),
            "{args:?}: {v}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        v
    }

    /// A `--json` command that must fail; its error text.
    fn err(&self, args: &[&str]) -> String {
        let mut all = args.to_vec();
        all.push("--json");
        let out = self.run(&all, "");
        let v = json_stdout(&out);
        assert!(
            !out.status.success() && v["ok"] == json!(false),
            "{args:?} must be refused: {v}"
        );
        v["error"].as_str().unwrap().to_string()
    }

    fn sync(&self) {
        let v = json_stdout(&self.run(&["sync", "--timeout", SYNC_TIMEOUT, "--json"], ""));
        assert_eq!(v["synced"], json!(true), "sync: {v}");
    }

    fn balance(&self) -> Value {
        self.ok(&["balance"])
    }

    fn history(&self) -> Value {
        self.ok(&["history"])
    }

    /// `asset owned`'s row of `id`.
    fn owned(&self, id: &str) -> Value {
        let v = self.ok(&["asset", "owned", "--password", PASSWORD]);
        v["assets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["asset_id"] == json!(id))
            .unwrap_or_else(|| panic!("{id} is owned: {v}"))
            .clone()
    }

    /// The held base units of `id` (`assets --json`), with its decimals and
    /// name.
    fn held(&self, id: &str) -> Option<(i64, Value, Value)> {
        let v = self.ok(&["assets"]);
        v["assets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == json!(id))
            .map(|a| {
                (
                    a["amount_base"].as_i64().unwrap(),
                    a["decimals"].clone(),
                    a["name"].clone(),
                )
            })
    }

    /// `asset mint <id> --yes`.
    fn mint(&self, id: &str) -> Value {
        self.ok(&["asset", "mint", id, "--password", PASSWORD, "--yes"])
    }
}

/// The `asset create` arguments of one asset.
fn create_args<'a>(name: &'a str, amount: &'a str, mints: &'a str) -> Vec<&'a str> {
    vec![
        "asset",
        "create",
        "--name",
        name,
        "--decimals",
        "2",
        "--amount-per-mint",
        amount,
        "--mints",
        mints,
        "--password",
        PASSWORD,
    ]
}

fn with<'a>(mut args: Vec<&'a str>, more: &[&'a str]) -> Vec<&'a str> {
    args.extend_from_slice(more);
    args
}

fn txid_of(v: &Value) -> String {
    assert_eq!(v["confirmed"], json!(true), "{v}");
    v["txid"].as_str().unwrap().to_string()
}

/// A send that went out clean: no warning of any kind (review C10: a good
/// create must not end with "waiting for the network").
fn assert_no_warning(v: &Value) {
    assert!(v.get("warnings").is_none(), "the network answered: {v}");
}

/// The draft's inputs as (address, value) pairs; none carries an asset.
fn draft_inputs(v: &Value) -> Vec<(String, u64)> {
    v["draft"]["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            assert!(i["asset"].is_null(), "an asset coin pays for nothing: {i}");
            (
                i["address"].to_string(),
                i["value_sats"].as_u64().expect("an input value"),
            )
        })
        .collect()
}

/// `fund ADDR AMOUNT`, InstantSend-locked.
fn fund(addr: &str, amount: &str) {
    let out = xtask_ok(&["fund", addr, amount]);
    assert!(
        out.contains("fund ok") && out.to_ascii_lowercase().contains("instantlock=true"),
        "full mode — the faucet fund must IS-lock: {out}"
    );
}

/// A copy of the data folder without the stored spork-22 row (python3's
/// sqlite3: the rl-cli test crate has no rusqlite dep).
fn copy_without_spork22(dir: &str, to: &Path) {
    let out = std::process::Command::new("cp")
        .args(["-r", dir, to.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success(), "cp: {out:?}");
    let script = "import sqlite3, sys\n\
                  c = sqlite3.connect(sys.argv[1])\n\
                  n = c.execute(\"DELETE FROM sporks WHERE name = '10021'\").rowcount\n\
                  c.commit()\n\
                  c.close()\n\
                  assert n == 1, n\n";
    let out = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(to.join("regtest").join("chain.sqlite"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "spork row delete: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------

/// A live harness with assets open, and this run's scratch folder.
struct Harness {
    nodes: Vec<Node>,
    smartnodes: Vec<(String, u16)>,
    endpoints: String,
    base: PathBuf,
    pid: u32,
    started: Instant,
}

impl Harness {
    fn lap(&self, test: &str, what: &str) {
        println!("[{test} {:>4}s] {what}", self.started.elapsed().as_secs());
    }
}

/// One test at a time: they all mine on the one harness and read its mempool.
fn turn() -> MutexGuard<'static, ()> {
    static HARNESS: Mutex<()> = Mutex::new(());
    HARNESS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The harness, or `None` (with an `E2E-SKIP:` marker) when none is up.
fn harness(test: &str) -> Option<Harness> {
    if !env_json_path().is_file() {
        early_return!("E2E-SKIP: {test}: no harness");
        return None;
    }
    let nodes = match load_env() {
        Ok(v) => v,
        Err(e) => {
            early_return!("E2E-SKIP: {test}: no harness ({e})");
            return None;
        }
    };
    if rpc(&nodes[0], "getblockcount", json!([])).is_err() {
        early_return!("E2E-SKIP: {test}: node0 does not answer");
        return None;
    }
    let smartnodes: Vec<(String, u16)> = nodes
        .iter()
        .filter(|n| n.role == "smartnode")
        .map(|n| ("127.0.0.1".to_string(), n.p2p_port))
        .collect();
    assert_eq!(
        smartnodes.len(),
        4,
        "a create needs one first peer and three relays: {nodes:?}"
    );
    let endpoints = smartnodes
        .iter()
        .map(|(h, p)| format!("{h}:{p}"))
        .collect::<Vec<_>>()
        .join(",");
    let started = Instant::now();
    let pid = std::process::id();
    let base = std::env::temp_dir().join(format!("rl-{}-{pid}", test.replace('_', "-")));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    // The harness opens assets (height 830, spork 22) with its own first
    // create; names carry the pid (the harness outlives a run and Core
    // refuses a name twice).
    let prep_name = {
        static PREPS: AtomicUsize = AtomicUsize::new(0);
        let n = PREPS.fetch_add(1, Ordering::Relaxed);
        format!("RLPREP{n}X{pid}")
    };
    let prep = xtask_ok(&["create-asset", &prep_name]);
    assert!(prep.contains("create-asset ok"), "{prep}");
    Some(Harness {
        nodes,
        smartnodes,
        endpoints,
        base,
        pid,
        started,
    })
}

/// The go/no-go scenario (module doc). Without a live harness it prints an
/// `E2E-SKIP:` marker and passes.
#[test]
fn e2e_asset_issue() {
    let _turn = turn();
    let Some(h) = harness(NAME) else {
        return;
    };
    let (node0, base, pid) = (&h.nodes[0], &h.base, h.pid);
    let lap = |what: &str| println!("[{NAME} {:>4}s] {what}", h.started.elapsed().as_secs());
    let dir_path = base.join("wallet");
    let w = Wallet {
        dir: dir_path.to_str().unwrap().to_string(),
        endpoints: h.endpoints.clone(),
    };
    lap("assets active on the harness");

    // `create --json` prints the one-time mnemonic — never echo stdout.
    let out = w.run(&["create", "--password", PASSWORD, "--json"], "");
    assert!(
        out.status.success(),
        "create failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let addr = w.ok(&["receive"])["address"].as_str().unwrap().to_string();
    for rtm in FUND_RTM {
        fund(&addr, rtm);
    }
    w.sync();
    assert_eq!(
        w.balance()["confirmed_sats"].as_u64(),
        Some(900 * COIN),
        "the faucet's 900 RTM"
    );
    lap("wallet funded and synced");

    // --- 1. the fee ---------------------------------------------------------
    let spork = num(&rpc_ok(node0, "spork", json!(["show"]))["SPORK_22_SPECIAL_TX_FEE"]);
    let fee_rtm = (spork >> 8) & 0xff;
    assert_eq!(fee_rtm, 100, "the harness sets 25600");
    let name = format!("RLTEST.{pid}");
    let args = with(
        create_args(&name, "1000", "3"),
        &["--ipfs-hash", "QmRaptorLiteTestHash"],
    );
    let copy = base.join("no-spork");
    copy_without_spork22(&w.dir, &copy);
    let blind = Wallet {
        dir: copy.to_str().unwrap().to_string(),
        endpoints: w.endpoints.clone(),
    };
    assert_eq!(blind.err(&args), S_R1, "no spork row: S-R1");
    lap("step 1: fee 100 RTM; S-R1 without the spork row");

    // --- 2. create ----------------------------------------------------------
    // The review in words; no answer at the prompt sends nothing.
    let before = (mempool(node0), w.balance());
    let out = w.run(&args, "");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{text}");
    for want in [
        format!("Create {name}"),
        "Decimals:        2".to_string(),
        "Amount per mint: 1,000".to_string(),
        "Number of mints: 3".to_string(),
        format!("Maximum supply:  1,000 × 3 mints = 3,000 {name}"),
        "Changes later:   Not allowed".to_string(),
        "IPFS hash:       QmRaptorLiteTestHash".to_string(),
        format!("Your first address · {addr}"),
        "Mint to:         Same as owner".to_string(),
        "Creation fee:    100 RTM".to_string(),
        CREATE_NOTE.to_string(),
        "confirm create? [y/N]".to_string(),
        "not confirmed".to_string(),
    ] {
        assert!(text.contains(&want), "the review says {want:?}:\n{text}");
    }
    assert!(!text.contains("outside this wallet"), "{text}");
    assert_eq!(before, (mempool(node0), w.balance()), "nothing was sent");

    let v = w.ok(&with(args.clone(), &["--yes"]));
    let create_txid = txid_of(&v);
    assert_no_warning(&v);
    assert_eq!(v["asset"]["asset_id"], json!(create_txid));
    assert_eq!(num(&v["asset"]["fee_rtm"]), fee_rtm);
    assert_eq!(num(&v["asset"]["max_supply"]), 3_000);
    assert_eq!(
        v["asset"]["owner"],
        json!(addr),
        "the first address owns it"
    );
    assert_eq!(
        v["draft"]["special_fee_sats"].as_u64(),
        Some(fee_rtm as u64 * COIN),
        "the draft's special fee is the node's spork byte"
    );
    let reviewed_fee = v["draft"]["miner_fee_sats"].as_u64().unwrap();
    wait_mempool(node0, &create_txid);
    let tx = raw_tx(node0, &create_txid);
    assert_eq!((num(&tx["version"]), num(&tx["type"])), (3, 8), "{tx}");
    let p = &tx["newAssetTx"];
    for (field, want) in [
        ("name", json!(name)),
        ("isRoot", json!(true)),
        ("isUnique", json!(false)),
        ("updatable", json!(false)),
        ("referenceHash", json!("QmRaptorLiteTestHash")),
        ("targetAddress", json!(addr)),
        ("ownerAddress", json!(addr)),
    ] {
        assert_eq!(p[field], want, "{field}: {tx}");
    }
    for (field, want) in [
        ("maxMintCount", 3),
        ("decimalPoint", 2),
        ("fee", fee_rtm),
        ("type", 0),
        ("issueFrequency", 0),
        ("amount", 1_000 * COIN as i64),
    ] {
        assert_eq!(num(&p[field]), want, "{field}: {tx}");
    }
    let row = w.owned(&create_txid);
    assert_eq!(row["created_confirmed"], json!(false), "{row}");
    assert_eq!(row["state"], json!("Waiting for the first block"), "{row}");
    lap("step 2: create in the mempool, payload as entered, no warning");

    // --- 4. no mint before the first block ----------------------------------
    let pool = mempool(node0);
    assert_eq!(
        w.err(&[
            "asset",
            "mint",
            &create_txid,
            "--password",
            PASSWORD,
            "--yes"
        ]),
        WAITING_FIRST_BLOCK
    );
    assert_eq!(mempool(node0), pool, "no mint was sent");
    lap("step 4: mint before the block refused in the wallet");

    // --- 3. the create in a block -------------------------------------------
    mine_tx(node0, &create_txid);
    let d = rpc_ok(node0, "getassetdetailsbyname", json!([name]));
    assert_eq!(d["Asset_id"], json!(create_txid), "{d}");
    assert_eq!(d["Asset_name"], json!(name), "{d}");
    assert_eq!(d["owner"], json!(addr), "{d}");
    assert_eq!(d["Distribution"]["TargetAddress"], json!(addr), "{d}");
    assert_eq!(d["Isunique"], json!(false), "{d}");
    assert_eq!(d["Updatable"], json!(false), "{d}");
    assert_eq!(d["ReferenceHash"], json!("QmRaptorLiteTestHash"), "{d}");
    assert_eq!(
        (
            num(&d["Decimalpoint"]),
            num(&d["maxMintCount"]),
            num(&d["MintCount"]),
            num(&d["Circulating_supply"]),
            num(&d["Distribution"]["Amount"]),
        ),
        (2, 3, 0, 0, 1_000),
        "{d}"
    );
    assert_eq!(
        paid_fee(node0, &create_txid),
        fee_rtm as u64 * COIN + reviewed_fee,
        "inputs − outputs = the creation fee + the reviewed miner fee"
    );
    w.sync();
    let row = w.owned(&create_txid);
    assert_eq!(row["created_confirmed"], json!(true), "{row}");
    assert_eq!(row["state"], Value::Null, "mintable now: {row}");
    lap("step 3: Core knows the asset; the fee is exact");

    // --- 5.-7. three mints ---------------------------------------------------
    for n in 1..=3_i64 {
        let v = w.mint(&create_txid);
        let mint_txid = txid_of(&v);
        assert_no_warning(&v);
        assert_eq!(num(&v["asset"]["mint_number"]), n);
        assert_eq!(num(&v["asset"]["fee_rtm"]), fee_rtm);
        assert!(!draft_inputs(&v).is_empty());
        let reviewed = v["draft"]["miner_fee_sats"].as_u64().unwrap();
        wait_mempool(node0, &mint_txid);
        let tx = raw_tx(node0, &mint_txid);
        assert_eq!((num(&tx["version"]), num(&tx["type"])), (3, 10), "{tx}");
        assert_eq!(tx["MintAssetTx"]["assetId"], json!(create_txid), "{tx}");
        let row = w.owned(&create_txid);
        assert_eq!(row["mint_pending"], json!(true), "{row}");
        assert_eq!(row["state"], json!("A mint is waiting for a block."));

        mine_tx(node0, &mint_txid);
        let d = asset_by_id(node0, &create_txid);
        assert_eq!(
            (num(&d["MintCount"]), num(&d["Circulating_supply"])),
            (n, n * 1_000),
            "Core counts mint {n}: {d}"
        );
        let outs = asset_outputs(&raw_tx(node0, &mint_txid), &create_txid);
        assert_eq!(outs.len(), 1, "{outs:?}");
        assert!(outs[0].0.contains(&addr), "to our address: {outs:?}");
        assert_eq!(outs[0].1, 1_000 * COIN, "1,000 units: {outs:?}");
        assert_eq!(
            paid_fee(node0, &mint_txid),
            fee_rtm as u64 * COIN + reviewed,
            "inputs − outputs = the mint fee + the reviewed miner fee"
        );

        w.sync();
        let row = w.owned(&create_txid);
        assert_eq!(
            (
                num(&row["mints_confirmed"]),
                num(&row["supply"]),
                num(&row["max_supply"]),
                row["mint_pending"].clone()
            ),
            (n, n * 1_000, 3_000, json!(false)),
            "{row}"
        );
        let (held, decimals, held_name) = w.held(&create_txid).expect("the tokens arrived");
        assert_eq!(held, n * 1_000 * COIN as i64, "the wallet's balance");
        assert_eq!((decimals, held_name), (json!(2), json!(name)));
        lap(&format!("steps 5-7: mint {n} of 3 in a block, Core agrees"));
    }
    let out = w.run(&["asset", "owned", "--password", PASSWORD], "");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.contains(&format!(
            "{name}  {create_txid}  Minted: 3 of 3 mints (3,000 {name} of 3,000 {name})  \
             All 3 mints are used."
        )),
        "{text}"
    );
    let pool = mempool(node0);
    assert_eq!(
        w.err(&[
            "asset",
            "mint",
            &create_txid,
            "--password",
            PASSWORD,
            "--yes"
        ]),
        "All 3 mints are used."
    );
    assert_eq!(mempool(node0), pool, "no fourth mint was sent");
    lap("step 7: a fourth mint refused in the wallet");

    // --- 8. the minted tokens are spendable ----------------------------------
    let node_addr = rpc_ok(node0, "getnewaddress", json!([]))
        .as_str()
        .unwrap()
        .to_string();
    let v = w.ok(&[
        "asset",
        "send",
        "--asset",
        &create_txid,
        "--to",
        &node_addr,
        "--amount",
        "10.50",
        "--password",
        PASSWORD,
        "--yes",
    ]);
    let send_txid = txid_of(&v);
    wait_mempool(node0, &send_txid);
    mine_tx(node0, &send_txid);
    let outs = asset_outputs(&raw_tx(node0, &send_txid), &create_txid);
    let (to_node, change): (Vec<_>, Vec<_>) =
        outs.iter().partition(|(a, _)| a.contains(&node_addr));
    assert_eq!(to_node.len(), 1, "{outs:?}");
    assert_eq!(to_node[0].1, 1_050_000_000, "10.50 arrived: {outs:?}");
    let back: u64 = change.iter().map(|(_, n)| n).sum();
    assert_eq!(back % (1_000 * COIN), 98_950 * COIN / 100, "{outs:?}");
    assert_eq!(node_units(node0, &name), 10, "whole units of 10.50");
    w.sync();
    assert_eq!(
        w.held(&create_txid).unwrap().0,
        298_950 * COIN as i64 / 100,
        "3,000 − 10.50"
    );
    lap("step 8: 10.50 sent to the node");

    // --- 9. refusals spend nothing --------------------------------------------
    let dup = create_args(&name, "500", "2");
    let draft_before = w.ok(&dup);
    assert_eq!(draft_before["confirmed"], json!(false));
    let before = (w.balance(), w.history(), mempool(node0));
    assert_eq!(
        w.err(&with(dup.clone(), &["--yes"])),
        format!(
            "The name {name} already exists on the network. Nothing was spent. Pick another \
             name and try again."
        ),
        "S-E1 as it is, one peer's answer"
    );
    assert_eq!(
        before,
        (w.balance(), w.history(), mempool(node0)),
        "nothing was spent or recorded"
    );
    let draft_after = w.ok(&dup);
    assert_eq!(
        draft_inputs(&draft_before),
        draft_inputs(&draft_after),
        "the coins are free: the next draft spends the same ones"
    );
    assert_eq!(
        w.err(&create_args("RTM", "500", "2")),
        "This name is reserved."
    );
    assert_eq!(
        w.err(&create_args("rltest", "500", "2")),
        "Use 3 to 128 characters: A-Z, 0-9, dot or underscore."
    );
    assert_eq!(before, (w.balance(), w.history(), mempool(node0)));
    lap("step 9: taken, reserved and lower-case names refused, nothing spent");

    // --- 10. minting to an address outside the wallet --------------------------
    let ext = format!("RLEXT.{pid}");
    let ext_args = with(
        create_args(&ext, "7", "2"),
        &["--mint-to", &node_addr, "--updatable"],
    );
    let out = w.run(&ext_args, "y\n");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{text}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    for want in [
        format!("Mint to:         {node_addr} · outside this wallet"),
        OUTSIDE_NOTE.to_string(),
        "Changes later:   Allowed".to_string(),
        format!("Maximum supply:  7 × 2 mints = 14 {ext}"),
    ] {
        assert!(text.contains(&want), "the review says {want:?}:\n{text}");
    }
    let ext_id = text
        .lines()
        .find_map(|l| l.strip_prefix("asset id:  "))
        .unwrap_or_else(|| panic!("the prompt's y broadcasts: {text}"))
        .trim()
        .to_string();
    assert!(
        !text.contains(rl_core::broadcast::UNCONFIRMED_WARNING),
        "{text}"
    );
    wait_mempool(node0, &ext_id);
    let p = raw_tx(node0, &ext_id)["newAssetTx"].clone();
    assert_eq!(p["ownerAddress"], json!(addr), "{p}");
    assert_eq!(p["targetAddress"], json!(node_addr), "{p}");
    assert_eq!(p["updatable"], json!(true), "{p}");
    mine_tx(node0, &ext_id);
    let d = asset_by_id(node0, &ext_id);
    assert_eq!(d["owner"], json!(addr), "{d}");
    assert_eq!(d["Distribution"]["TargetAddress"], json!(node_addr), "{d}");
    w.sync();
    let mint_args = ["asset", "mint", &ext_id, "--password", PASSWORD];
    let out = w.run(&mint_args, "y\n");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.contains(&format!("{node_addr} · outside this wallet"))
            && text.contains(&format!("Amount:          7 {ext}"))
            && text.contains("Mint:            1 of 2"),
        "{text}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mint_txid = text
        .lines()
        .find_map(|l| l.split("broadcast: ").nth(1))
        .unwrap_or_else(|| panic!("the prompt's y broadcasts: {text}"))
        .trim()
        .to_string();
    wait_mempool(node0, &mint_txid);
    mine_tx(node0, &mint_txid);
    let d = asset_by_id(node0, &ext_id);
    assert_eq!(
        (num(&d["MintCount"]), num(&d["Circulating_supply"])),
        (1, 7),
        "{d}"
    );
    assert_eq!(node_units(node0, &ext), 7, "the node's wallet holds them");
    w.sync();
    assert!(
        w.held(&ext_id).is_none(),
        "minted tokens are outside this wallet"
    );
    assert_eq!(num(&w.owned(&ext_id)["mints_confirmed"]), 1);
    lap("step 10: owner here, tokens minted to the node");

    // --- 11. the GUI's no-password confirm ---------------------------------------
    let cfg = CoreConfig {
        data_dir: dir_path.clone(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
        paranoid: false,
    };
    let (core, driver) =
        LiveDriver::start(cfg, Some(h.smartnodes.clone())).expect("the driver starts a core");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let gui = format!("RLGUI.{pid}");
    let gui_txid = rt.block_on(async {
        core.unlock(SecretString::new(PASSWORD.to_string()))
            .await
            .unwrap_or_else(|e| panic!("unlock: {e}"));
        let d = core
            .draft_asset_create(AssetCreateRequest {
                name: gui.clone(),
                decimals: 0,
                amount_per_mint: 21,
                max_mints: 1,
                updatable: false,
                reference_hash: String::new(),
                owner: OwnerChoice::New,
                target: TargetChoice::SameAsOwner,
            })
            .await
            .unwrap_or_else(|e| panic!("draft: {e}"));
        let mut events = core.subscribe();
        let txid = core
            .confirm_unlocked(d.draft.id)
            .await
            .unwrap_or_else(|e| panic!("confirm_unlocked: {e}"));
        while let Ok(ev) = events.try_recv() {
            if let Event::Warning(CoreWarning::Message(m)) = ev {
                panic!("the network answered: {m}");
            }
        }
        txid.to_string()
    });
    driver.stop(core);
    wait_mempool(node0, &gui_txid);
    let p = raw_tx(node0, &gui_txid)["newAssetTx"].clone();
    assert_eq!(p["name"], json!(gui), "{p}");
    assert_eq!(p["ownerAddress"], p["targetAddress"], "{p}");
    assert_ne!(p["ownerAddress"], json!(addr), "a new receive address: {p}");
    mine_tx(node0, &gui_txid);
    let d = asset_by_id(node0, &gui_txid);
    assert_eq!(d["Asset_name"], json!(gui), "{d}");
    w.sync();
    let v = w.ok(&["asset", "owned", "--password", PASSWORD]);
    let names: Vec<&str> = v["assets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec![name.as_str(), ext.as_str(), gui.as_str()]);
    lap("step 11: confirm_unlocked created RLGUI; three assets owned");

    let _ = std::fs::remove_dir_all(base);
    println!("[{NAME}] RAN: all steps against a live harness");
}

// ---------------------------------------------------------------------------
// restore and reorg (P6-AS7)

const MINT_PENDING: &str = "A mint is waiting for a block.";
/// One whole token as `assets --json` counts it.
const UNIT: i64 = COIN as i64;
/// What the user reads when a peer answered a create or a mint with Core's
/// `asset-dup` (code 0x12: one create of a name, one mint of an asset at a
/// time in the mempool).
const DUP_WARNING: &str = "Sent — waiting for the network to confirm it. A peer rejected it (tx: \
     asset-dup). This payment may still go through; check Activity before sending again. The \
     coins stay reserved until it confirms (up to 48 h)";
const NOT_OWNED: &str = "This wallet doesn't own this asset, so it can't mint it.";
const NO_RTM: &str = "Not enough RTM. You need 100 RTM for the fee.";
const CHAINLOCKS: &str = "SPORK_19_CHAINLOCKS_ENABLED";

/// ChainLocks are off while this lives: a locked block cannot be
/// invalidated. The drop turns them on again whatever the test did.
struct ChainLocksOff;

impl ChainLocksOff {
    fn new() -> Self {
        xtask_ok(&["spork", CHAINLOCKS, "off"]);
        Self
    }
}

impl Drop for ChainLocksOff {
    fn drop(&mut self) {
        for verb in [&["spork", CHAINLOCKS, "on"][..], &["settle"][..]] {
            let _ = std::process::Command::new("cargo")
                .args(["run", "-q", "-p", "xtask", "--", "regtest"])
                .args(verb)
                .current_dir(repo_root())
                .output();
        }
    }
}

/// A python3 helper (stdlib only); its stdout. Nothing it prints is echoed:
/// the inputs and the output carry throwaway regtest keys.
fn python(script: &str, stdin: &str) -> String {
    use std::io::Write as _;
    let mut child = std::process::Command::new("python3")
        .args(["-c", script])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "the python helper failed");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

const B58: &str = "import hashlib, hmac, sys\n\
A = '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz'\n\
def b58c(b):\n\
\x20   b += hashlib.sha256(hashlib.sha256(b).digest()).digest()[:4]\n\
\x20   n, s = int.from_bytes(b, 'big'), ''\n\
\x20   while n:\n\
\x20       n, r = divmod(n, 58)\n\
\x20       s = A[r] + s\n\
\x20   return s\n";

/// A throwaway regtest key of this run, as a compressed WIF.
fn wif_of(text: &str) -> String {
    let prefix = Params::for_chain(Chain::Regtest).address.wif;
    python(
        &format!(
            "{B58}k = hashlib.sha256(sys.stdin.read().encode()).digest()\n\
             print(b58c(bytes([{prefix}]) + k + b'\\x01'))\n"
        ),
        text,
    )
}

/// A Core `dumpwallet` file of `words`' HD wallet plus the imported `wif`
/// (the only way a wallet holds both).
fn core_dump(words: &str, wif: &str, addr: &str) -> String {
    python(
        &format!(
            "{B58}\
words, wif, addr = sys.stdin.read().splitlines()\n\
seed = hashlib.pbkdf2_hmac('sha512', words.encode(), b'mnemonic', 2048)\n\
I = hmac.new(b'Bitcoin seed', seed, hashlib.sha512).digest()\n\
P = 2**256 - 2**32 - 977\n\
def add(a, b):\n\
\x20   if a is None: return b\n\
\x20   if b is None: return a\n\
\x20   if a[0] == b[0] and (a[1] + b[1]) % P == 0: return None\n\
\x20   m = (3*a[0]*a[0]*pow(2*a[1], P-2, P) if a == b else (b[1]-a[1])*pow(b[0]-a[0], P-2, P)) % P\n\
\x20   x = (m*m - a[0] - b[0]) % P\n\
\x20   return (x, (m*(a[0]-x) - a[1]) % P)\n\
G = (0x79BE667EF9DCBBAC55A06295CE870B07029BFCDB2DCE28D959F2815B16F81798,\n\
\x20    0x483ADA7726A3C4655DA4FBFC0E1108A8FD17B448A68554199C47D08FFB10D4B8)\n\
k, q = int.from_bytes(I[:32], 'big'), None\n\
while k:\n\
\x20   if k & 1: q = add(q, G)\n\
\x20   G, k = add(G, G), k >> 1\n\
pub = bytes([2 + (q[1] & 1)]) + q[0].to_bytes(32, 'big')\n\
ext = lambda v, key: b58c(bytes.fromhex(v) + bytes(9) + I[32:] + key)\n\
print('# Wallet dump created by Raptoreum Core v2.0.04.01-unk')\n\
print('# * Created on 2026-10-29T16:15:15Z')\n\
print('# * Best block at time of backup was 0 (b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0),')\n\
print('#   mined on 2021-02-26T20:00:00Z\\n')\n\
print('# mnemonic: ' + words)\n\
print('# mnemonic passphrase: \\n')\n\
print('# HD seed: ' + seed.hex() + '\\n')\n\
print('# extended private masterkey: ' + ext('04358394', b'\\0' + I[:32]))\n\
print('# extended public masterkey: ' + ext('043587cf', pub) + '\\n')\n\
print('# external chain counter: 5')\n\
print('# internal chain counter: 5\\n')\n\
print(wif + ' 2026-10-29T16:15:15Z label= # addr=' + addr + '\\n')\n\
print('# End of dump')\n"
        ),
        &format!("{words}\n{wif}\n{addr}\n"),
    ) + "\n"
}

/// An `asset mint` stopped at its prompt: the draft is made, nothing is
/// signed yet.
struct AtPrompt {
    child: std::process::Child,
    out: std::process::ChildStdout,
    seen: String,
}

impl AtPrompt {
    fn mint(w: &Wallet, id: &str) -> Self {
        use std::io::Read as _;
        let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("rl-cli"))
            .env_remove("RL_DATA_DIR")
            .env_remove("RL_VAULT_PASSWORD")
            .args(["asset", "mint", id, "--password", PASSWORD])
            .args(["--data-dir", &w.dir, "--network", "regtest"])
            .args(["--connect", &w.endpoints])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let mut seen = Vec::new();
        let mut byte = [0_u8; 1];
        while !String::from_utf8_lossy(&seen).contains("confirm mint? [y/N] ") {
            match out.read(&mut byte) {
                Ok(1) => seen.push(byte[0]),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("no mint prompt: {}", String::from_utf8_lossy(&seen));
                }
            }
        }
        Self {
            child,
            out,
            seen: String::from_utf8_lossy(&seen).into_owned(),
        }
    }

    /// Answer `y`; everything it printed, and whether it succeeded.
    fn yes(mut self) -> (String, bool) {
        use std::io::{Read as _, Write as _};
        self.child.stdin.take().unwrap().write_all(b"y\n").unwrap();
        let mut rest = String::new();
        let _ = self.out.read_to_string(&mut rest);
        let ok = self.child.wait().unwrap().success();
        (self.seen + &rest, ok)
    }
}

impl Wallet {
    fn at(h: &Harness, dir: &str) -> Self {
        Self {
            dir: h.base.join(dir).to_str().unwrap().to_string(),
            endpoints: h.endpoints.clone(),
        }
    }

    /// `create`: the wallet's words, held in memory and never printed.
    fn create(&self) -> String {
        let out = self.run(&["create", "--password", PASSWORD, "--json"], "");
        assert!(
            out.status.success(),
            "create failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        json_stdout(&out)["mnemonic"].as_str().unwrap().to_string()
    }

    /// A command that reads its secret from `stdin`; stdout is not echoed.
    fn secret(&self, args: &[&str], stdin: &str) {
        let out = self.run(
            &with(args.to_vec(), &["--password", PASSWORD, "--json"]),
            stdin,
        );
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// `restore` from the words into this (fresh) data dir, then sync.
    fn restore(&self, words: &str) {
        self.secret(&["restore", "--words-file", "-"], &format!("{words}\n"));
        self.sync();
    }

    /// `import` a WIF into this (fresh) data dir, then sync.
    fn import(&self, wif: &str) {
        self.secret(&["import", "-"], &format!("{wif}\n"));
        self.sync();
    }

    /// `restore --file` of a Core dump, then sync (the chain runs on a
    /// mocked 2021 clock).
    fn restore_dump(&self, dump: &str, path: &Path) {
        std::fs::write(path, dump).unwrap();
        let file = path.to_str().unwrap();
        self.secret(&["restore", "--file", file, "--birthday", "2021-02"], "");
        let _ = std::fs::remove_file(path);
        self.sync();
    }

    fn receive(&self) -> String {
        self.ok(&["receive", "--password", PASSWORD])["address"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// `asset owned`'s row of `id`, if it is listed.
    fn find_owned(&self, id: &str) -> Option<Value> {
        let v = self.ok(&["asset", "owned", "--password", PASSWORD]);
        v["assets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["asset_id"] == json!(id))
            .cloned()
    }

    /// The history status of `txid`.
    fn status(&self, txid: &str) -> Value {
        let v = self.history();
        let rows = v["transactions"].as_array().unwrap();
        let row = rows.iter().find(|t| t["txid"] == json!(txid));
        row.unwrap_or_else(|| panic!("{txid} is in {v}"))["status"].clone()
    }

    /// The chain runs on a mocked 2021 clock, and a tx rolled back out of a
    /// block keeps that block's time: the 48 h rule would drop an own one at
    /// the next start. Give it the time it was sent.
    fn real_times(&self) {
        let file = Path::new(&self.dir).join("regtest/wallets/main.sqlite");
        python(
            "import sqlite3, sys\n\
             c = sqlite3.connect(sys.stdin.read().strip())\n\
             n = c.execute('UPDATE transactions SET time = first_seen '\n\
                           'WHERE is_own = 1 AND height IS NULL').rowcount\n\
             c.commit()\n\
             assert n > 0\n",
            file.to_str().unwrap(),
        );
    }

    /// The spendable balance in satoshi.
    fn sats(&self) -> u64 {
        self.balance()["confirmed_sats"].as_u64().unwrap()
    }

    /// (mints in blocks, supply in whole units, a mint waits) of `id`.
    fn counts(&self, id: &str) -> (i64, i64, bool) {
        let row = self.owned(id);
        assert_eq!(row["created_confirmed"], json!(true), "{row}");
        (
            num(&row["mints_confirmed"]),
            num(&row["supply"]),
            row["mint_pending"].as_bool().unwrap(),
        )
    }

    /// A refused `asset mint --yes`: its error text.
    fn mint_err(&self, id: &str) -> String {
        self.err(&["asset", "mint", id, "--password", PASSWORD, "--yes"])
    }

    /// A mint that Core takes: in node0's mempool, unmined.
    fn mint_out(&self, node: &Node, id: &str) -> String {
        let v = self.mint(id);
        let txid = txid_of(&v);
        assert_no_warning(&v);
        wait_mempool(node, &txid);
        txid
    }

    /// `asset create --yes`: the asset id.
    fn create_asset(&self, node: &Node, args: &[&str]) -> String {
        let v = self.ok(&with(args.to_vec(), &["--yes"]));
        assert_no_warning(&v);
        let txid = txid_of(&v);
        wait_mempool(node, &txid);
        txid
    }
}

/// Core's (MintCount, Circulating_supply) of `id`.
fn core_counts(node: &Node, id: &str) -> (i64, i64) {
    let d = asset_by_id(node, id);
    (num(&d["MintCount"]), num(&d["Circulating_supply"]))
}

/// The mints of `id` in node0's mempool.
fn pool_mints(node: &Node, id: &str) -> Vec<String> {
    mempool(node)
        .into_iter()
        .filter(|t| raw_tx(node, t)["MintAssetTx"]["assetId"] == json!(id))
        .collect()
}

/// The block that holds `txid`.
fn block_of(node: &Node, txid: &str) -> String {
    raw_tx(node, txid)["blockhash"]
        .as_str()
        .unwrap()
        .to_string()
}

/// A wallet with `coins` coins of 400 RTM on its first address; its words
/// and that address.
fn funded(h: &Harness, coins: usize) -> (Wallet, String, String) {
    let w = Wallet::at(h, "a");
    let words = w.create();
    let first = w.receive();
    for _ in 0..coins {
        fund(&first, "400");
    }
    w.sync();
    (w, words, first)
}

/// Restore from the words (P6-AS7; spec card A7, R3), with Core as the
/// judge: an asset owned by an address that never held a coin, and one that
/// mints to a node's address; then a mint that is only in the mempool while
/// a copy restores, and two copies that mint at the same time.
#[test]
fn e2e_asset_restore() {
    const TEST: &str = "e2e_asset_restore";
    let _turn = turn();
    let Some(h) = harness(TEST) else {
        return;
    };
    let node0 = &h.nodes[0];
    let (a, words, first) = funded(&h, 6);
    let node_addr = rpc_ok(node0, "getnewaddress", json!([]))
        .as_str()
        .unwrap()
        .to_string();

    let (newa, exta) = (format!("RLNEW.{}", h.pid), format!("RLOUT.{}", h.pid));
    let new_args = with(
        create_args(&newa, "10", "8"),
        &["--owner", "new", "--mint-to", &first],
    );
    let new_id = a.create_asset(node0, &new_args);
    let owner = raw_tx(node0, &new_id)["newAssetTx"]["ownerAddress"].clone();
    assert_ne!(owner, json!(first), "a new owner address");
    let ext_args = with(create_args(&exta, "7", "2"), &["--mint-to", &node_addr]);
    let ext_id = a.create_asset(node0, &ext_args);
    mine_tx(node0, &new_id);
    mine_tx(node0, &ext_id);
    for id in [&new_id, &new_id, &ext_id] {
        let t = a.mint_out(node0, id);
        mine_tx(node0, &t);
    }
    a.sync();
    assert_eq!(core_counts(node0, &new_id), (2, 20));
    assert_eq!(core_counts(node0, &ext_id), (1, 7));
    assert_eq!(a.counts(&new_id), (2, 20, false));
    h.lap(TEST, "two assets, three mints, all in blocks");

    // --- the restored wallet lists both and mints both ----------------------
    // (Its RTM is not compared: the full-block catch-up records no coin of a
    // look-ahead address that has no row yet, so the RTM change of these
    // creates and mints is missing after a restore. P6-AS7 reports it.)
    let r = Wallet::at(&h, "r");
    r.restore(&words);
    assert_eq!(r.owned(&new_id), a.owned(&new_id), "an owner never paid");
    assert_eq!(r.owned(&ext_id), a.owned(&ext_id), "tokens minted outside");
    assert_eq!(r.owned(&new_id)["owner"], owner);
    assert_eq!(r.counts(&new_id), (2, 20, false));
    assert_eq!(r.counts(&ext_id), (1, 7, false));
    assert_eq!(r.held(&new_id).map(|x| x.0), Some(20 * UNIT));
    assert!(r.held(&ext_id).is_none());
    let t = r.mint_out(node0, &new_id);
    mine_tx(node0, &t);
    assert_eq!(core_counts(node0, &new_id), (3, 30), "minted after restore");
    let t = r.mint_out(node0, &ext_id);
    mine_tx(node0, &t);
    assert_eq!(core_counts(node0, &ext_id), (2, 14), "past an outside mint");
    r.sync();
    assert_eq!(r.counts(&new_id), (3, 30, false));
    assert_eq!(r.owned(&ext_id)["state"], json!("All 2 mints are used."));
    assert_eq!(r.mint_err(&ext_id), "All 2 mints are used.");
    a.sync();
    assert_eq!(a.owned(&new_id), r.owned(&new_id));
    assert_eq!(a.owned(&ext_id), r.owned(&ext_id));
    h.lap(TEST, "the restored wallet lists and mints both");

    // --- a mint in the mempool only, at restore time ------------------------
    let t = a.mint_out(node0, &new_id);
    let r2 = Wallet::at(&h, "r2");
    r2.restore(&words);
    assert_eq!(r2.counts(&new_id), (3, 30, true), "seen as pending");
    assert_eq!(r2.mint_err(&new_id), MINT_PENDING);
    assert_eq!(pool_mints(node0, &new_id), vec![t.clone()]);
    mine_tx(node0, &t);
    r2.sync();
    assert_eq!(r2.counts(&new_id), (4, 40, false));
    h.lap(
        TEST,
        "the restored wallet sees the pending mint and refuses",
    );

    // --- two copies: one is at its prompt while the other mints -------------
    // Coins of their own: a coin both spend would be a plain double spend.
    fund(&first, "350");
    a.sync();
    r2.sync();
    let waiting = AtPrompt::mint(&r2, &new_id);
    assert!(waiting.seen.contains("confirm mint?"), "{}", waiting.seen);
    fund(&first, "500");
    a.sync();
    let t = a.mint_out(node0, &new_id);
    let (text, ok) = waiting.yes();
    // Core takes one mint of an asset at a time (`asset-dup`, code 0x12);
    // the user is told, and the second mint is never mined.
    assert!(ok && text.contains(DUP_WARNING), "{text}");
    assert_eq!(pool_mints(node0, &new_id), vec![t.clone()]);
    assert_eq!(r2.counts(&new_id), (4, 40, true));
    mine_tx(node0, &t);
    assert_eq!(core_counts(node0, &new_id), (5, 50));
    r2.sync();
    // The lost mint (signed over the old supply) still waits, so this copy
    // mints nothing until the 48 h rule drops it.
    assert_eq!(r2.counts(&new_id), (5, 50, true));
    assert_eq!(r2.mint_err(&new_id), MINT_PENDING);
    let t = a.mint_out(node0, &new_id);
    mine_tx(node0, &t);
    assert_eq!(core_counts(node0, &new_id), (6, 60), "the other mints on");
    h.lap(TEST, "two copies raced: Core took one, the user was told");

    let _ = std::fs::remove_dir_all(&h.base);
    println!("[{TEST}] RAN: all steps against a live harness");
}

/// Two creates of one name with neither mined (P6-AS7; spec R4: recorded,
/// no new flow). Core answers the second with `asset-dup`, code 0x12, which
/// is not a refusal: the wallet keeps it and its coins.
#[test]
fn e2e_asset_dup() {
    const TEST: &str = "e2e_asset_dup";
    let _turn = turn();
    let Some(h) = harness(TEST) else {
        return;
    };
    let node0 = &h.nodes[0];
    let (a, _, _) = funded(&h, 2);
    let dup = format!("RLDUP.{}", h.pid);
    let args = create_args(&dup, "5", "2");
    let good = a.create_asset(node0, &args);
    let before = a.sats();
    let v = a.ok(&with(args, &["--yes"]));
    let lost = txid_of(&v);
    // What the user sees: one warning, then a second line of the same name
    // in the same state and an Activity row like the first one's.
    assert_eq!(v["warnings"], json!([DUP_WARNING]));
    let pool = mempool(node0);
    assert!(pool.contains(&good) && !pool.contains(&lost), "{pool:?}");
    for id in [&good, &lost] {
        let row = a.owned(id);
        assert_eq!(row["name"], json!(dup));
        assert_eq!(row["state"], json!("Waiting for the first block"), "{row}");
        assert_eq!(a.status(id), "unconfirmed 0/6");
    }
    // What it holds: its 400 RTM input. Its change counts as available, so
    // the balance is lower by the 100 RTM fee and the miner fee.
    let cost = 100 * COIN + v["draft"]["miner_fee_sats"].as_u64().unwrap();
    assert_eq!(draft_inputs(&v)[0].1, 400 * COIN);
    assert_eq!(a.sats(), before - cost);
    h.lap(TEST, "the second create: warned, kept, its coins held");

    // The first one mined frees nothing of the second one (its 48 h rule
    // will); the asset that exists is mintable. The second one's change is
    // still offered to new sends, which the network then cannot take
    // either (it has no parent): recorded, nothing here handles it.
    mine_tx(node0, &good);
    a.sync();
    let d = rpc_ok(node0, "getassetdetailsbyname", json!([dup]));
    assert_eq!(d["Asset_id"], json!(good));
    assert_eq!(a.owned(&good)["state"], Value::Null);
    assert_eq!(
        a.owned(&lost)["state"],
        json!("Waiting for the first block")
    );
    assert_eq!(a.status(&lost), "unconfirmed 0/6");
    assert_eq!(a.sats(), before - cost, "still held");
    assert_eq!(a.mint_err(&lost), WAITING_FIRST_BLOCK);
    h.lap(TEST, "the first one mined; the second still waits");

    let _ = std::fs::remove_dir_all(&h.base);
    println!("[{TEST}] RAN: all steps against a live harness");
}

/// An imported owner key (P6-AS7; Q5): a wallet of that key alone, and a
/// wallet whose words pay for an imported owner (a Core dump holds both).
#[test]
fn e2e_asset_imported_owner() {
    const TEST: &str = "e2e_asset_imported_owner";
    let _turn = turn();
    let Some(h) = harness(TEST) else {
        return;
    };
    let node0 = &h.nodes[0];
    let wif = wif_of(&format!("as7 key {}", h.pid));
    let k = Wallet::at(&h, "k");
    k.import(&wif);
    let kaddr = k.receive();
    fund(&kaddr, "250");
    k.sync();
    let imp = format!("RLKEY.{}", h.pid);
    let imp_id = k.create_asset(
        node0,
        &with(create_args(&imp, "3", "4"), &["--owner", &kaddr]),
    );
    mine_tx(node0, &imp_id);
    let k2 = Wallet::at(&h, "k2");
    k2.import(&wif);
    assert_eq!(k2.counts(&imp_id), (0, 0, false), "the key alone finds it");
    let t = k2.mint_out(node0, &imp_id);
    mine_tx(node0, &t);
    assert_eq!(core_counts(node0, &imp_id), (1, 3));
    k2.sync();
    assert_eq!(k2.counts(&imp_id), (1, 3, false));
    assert_eq!(k2.held(&imp_id).map(|x| x.0), Some(3 * UNIT));
    // 250 less two fees does not pay a third; a new coin does.
    assert_eq!(k2.mint_err(&imp_id), NO_RTM);
    fund(&kaddr, "150");
    let t = k2.mint_out(node0, &imp_id);
    mine_tx(node0, &t);
    assert_eq!(core_counts(node0, &imp_id), (2, 6));
    h.lap(TEST, "the re-imported key finds the asset and mints");

    // Words plus an imported owner: the words' coins pay.
    let wif = wif_of(&format!("as7 mixed key {}", h.pid));
    let probe = Wallet::at(&h, "probe");
    probe.secret(&["import", "-"], &format!("{wif}\n"));
    let xaddr = probe.receive();
    let seed_wallet = Wallet::at(&h, "seed");
    let words = seed_wallet.create();
    let haddr = seed_wallet.receive();
    let dump = core_dump(&words, &wif, &xaddr);
    fund(&haddr, "400");
    xtask_ok(&["mine", "1"]);
    let m = Wallet::at(&h, "m");
    m.restore_dump(&dump, &h.base.join("dump.txt"));
    let mix = format!("RLMIX.{}", h.pid);
    let mix_id = m.create_asset(
        node0,
        &with(create_args(&mix, "3", "4"), &["--owner", &xaddr]),
    );
    mine_tx(node0, &mix_id);
    let t = m.mint_out(node0, &mix_id);
    mine_tx(node0, &t);
    assert_eq!(core_counts(node0, &mix_id), (1, 3));
    // The key alone finds its tokens but not the asset: the create and its
    // mint spend the words' coins, and the create pays the owner nothing.
    let key_only = Wallet::at(&h, "key-only");
    key_only.import(&wif);
    assert_eq!(key_only.find_owned(&mix_id), None);
    assert_eq!(key_only.held(&mix_id).map(|x| x.0), Some(3 * UNIT));
    assert_eq!(key_only.mint_err(&mix_id), NOT_OWNED);
    // The dump (words and key) finds it. New RTM pays the fee (the RTM
    // change of these two is missing, as in `e2e_asset_restore`).
    let m2 = Wallet::at(&h, "m2");
    m2.restore_dump(&dump, &h.base.join("dump.txt"));
    assert_eq!(m2.counts(&mix_id), (1, 3, false));
    fund(&haddr, "400");
    xtask_ok(&["mine", "1"]);
    let t = m2.mint_out(node0, &mix_id);
    mine_tx(node0, &t);
    assert_eq!(core_counts(node0, &mix_id), (2, 6));
    h.lap(
        TEST,
        "words plus an imported owner: the dump brings it back",
    );

    let _ = std::fs::remove_dir_all(&h.base);
    println!("[{TEST}] RAN: all steps against a live harness");
}

/// A create's block that goes away (P6-AS7; spec 3.4), in the wallet that
/// sent it and in a copy restored from the words. (A mint's block cannot be
/// taken back here: the pinned Core fails to disconnect it, "failed to rundo
/// mint asset". rl-core's `asset_issue_restore` tests cover that case.)
#[test]
fn e2e_asset_reorg() {
    const TEST: &str = "e2e_asset_reorg";
    let _turn = turn();
    let Some(h) = harness(TEST) else {
        return;
    };
    let node0 = &h.nodes[0];
    let (a, words, _) = funded(&h, 3);
    // Coins with six blocks on them: they lock without a ChainLock.
    xtask_ok(&["mine", "7"]);
    a.sync();
    let off = ChainLocksOff::new();

    let reo = format!("RLREO.{}", h.pid);
    let reo_id = a.create_asset(node0, &create_args(&reo, "9", "4"));
    mine_tx(node0, &reo_id);
    a.sync();
    let r = Wallet::at(&h, "r");
    r.restore(&words);
    for w in [&a, &r] {
        assert_eq!(w.counts(&reo_id), (0, 0, false));
    }
    let block = block_of(node0, &reo_id);
    xtask_ok(&["invalidate", &block]);
    a.sync();
    r.sync();
    // The sender waits for a block again; the copy only knows the create
    // from that block and no longer lists it. Neither mints.
    let row = a.owned(&reo_id);
    assert_eq!(row["created_confirmed"], json!(false), "{row}");
    assert_eq!(row["state"], json!("Waiting for the first block"));
    a.real_times();
    assert_eq!(a.mint_err(&reo_id), WAITING_FIRST_BLOCK);
    assert_eq!(a.owned(&reo_id), row);
    assert_eq!(r.find_owned(&reo_id), None);
    assert_eq!(r.mint_err(&reo_id), NOT_OWNED);
    assert_eq!(pool_mints(node0, &reo_id), Vec::<String>::new());
    h.lap(TEST, "the create's block is gone: no mint");

    // The block comes back. (The pinned Core keeps the name taken after the
    // disconnect, `bad-assets-dup-name`, so no other block can hold it.)
    xtask_ok(&["reconsider", &block]);
    for w in [&a, &r] {
        w.sync();
        assert_eq!(w.counts(&reo_id), (0, 0, false));
    }
    for w in [&r, &a] {
        let t = w.mint_out(node0, &reo_id);
        mine_tx(node0, &t);
    }
    assert_eq!(core_counts(node0, &reo_id), (2, 18));
    h.lap(TEST, "the block is back: both wallets mint");
    drop(off);

    let _ = std::fs::remove_dir_all(&h.base);
    println!("[{TEST}] RAN: all steps against a live harness");
}
