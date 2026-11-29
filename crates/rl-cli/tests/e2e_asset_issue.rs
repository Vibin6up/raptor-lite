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
use std::time::{Duration, Instant};

use rl_core::Chain;
use rl_core::api::{
    AssetCreateRequest, CoreConfig, CoreWarning, Event, OwnerChoice, SecretString, TargetChoice,
};
use rl_core::driver::LiveDriver;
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

/// The go/no-go scenario (module doc). Without a live harness it prints an
/// `E2E-SKIP:` marker and passes.
#[test]
fn e2e_asset_issue() {
    if !env_json_path().is_file() {
        early_return!("E2E-SKIP: {NAME}: no harness");
        return;
    }
    let nodes = match load_env() {
        Ok(v) => v,
        Err(e) => {
            early_return!("E2E-SKIP: {NAME}: no harness ({e})");
            return;
        }
    };
    let node0 = &nodes[0];
    if rpc(node0, "getblockcount", json!([])).is_err() {
        early_return!("E2E-SKIP: {NAME}: node0 does not answer");
        return;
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
    let lap = |what: &str| println!("[{NAME} {:>4}s] {what}", started.elapsed().as_secs());

    let base = std::env::temp_dir().join(format!("rl-e2e-asset-issue-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let dir_path = base.join("wallet");
    let w = Wallet {
        dir: dir_path.to_str().unwrap().to_string(),
        endpoints,
    };

    // The harness opens assets (height 830, spork 22) with its own first
    // create; names carry the pid (the harness outlives a run and Core
    // refuses a name twice).
    let pid = std::process::id();
    let prep = xtask_ok(&["create-asset", &format!("RLPREP{pid}")]);
    assert!(prep.contains("create-asset ok"), "{prep}");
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
        LiveDriver::start(cfg, Some(smartnodes)).expect("the driver starts a core");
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

    let _ = std::fs::remove_dir_all(&base);
    println!("[{NAME}] RAN: all steps against a live harness");
}
