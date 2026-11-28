//! Live regtest E2E for the Fast (Electrum) path (card P6-X85).
//!
//! Fast is the default restore and import path (P6-X63), so it is tested
//! end to end here against the harness's regtest Electrum server
//! (`cargo xtask regtest electrum`, tools/regtest/rl_electrum.py — Python
//! standard library only, two plain-TCP ports backed by one index):
//!
//! * `restore_fast_regtest`: a wallet made by `create` is funded, then
//!   restored from its words with `restore --fast` into a fresh folder.
//! * `import_fast_regtest`: a fresh key from the faucet node's wallet is
//!   funded, then `import --fast` brings it into a fresh folder.
//!
//! Each case checks the confirmed balance AND that the Fast path itself
//! carried the restore, from the server's request log: the funding tx was
//! proven on the first server (`blockchain.transaction.get_merkle <txid>`)
//! and the completeness cross-check then asked the second server
//! (`blockchain.scripthash.subscribe`). The product sends that cross-check
//! only after the first server's whole exchange proved out, so a P2P
//! fallback (same balance, no Fast) fails the test.
//!
//! Harness resolution as the other live suites: `$RL_REGTEST_ENV`, else the
//! harness default path; no env json (or a dead node0) prints `E2E-SKIP:`
//! and passes. The Electrum server is started on demand (the verb reuses a
//! running one); `cargo xtask regtest down` stops it with the harness.
//!
//! Secrets: the words and the WIF only ever go to files in this test's own
//! temp folder (mode 600) and are never printed.

// Clippy's `allow-unwrap-in-tests` (clippy.toml) only recognises
// `#[cfg(test)]` code, not this integration-test crate (same as
// follow_regtest.rs).
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

/// The early-return marker goes straight to stderr, past libtest's capture
/// (P6-V42), as in follow_regtest.rs.
macro_rules! early_return {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

use assert_cmd::Command;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Mutex;

const PASSWORD: &str = "Rv8#nTq3!wLs";
/// Faucet funding per case (RTM, decimal string for the `fund` verb).
const FUND_RTM: &str = "7";
/// The same in sats.
const FUND_SATS: u64 = 700_000_000;

/// The two cases share one harness and one Electrum log: never interleave.
static LIVE: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------------------
// harness plumbing (same schema as follow_regtest.rs)

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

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

fn load_nodes() -> Result<Vec<Node>, String> {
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

/// One JSON-RPC call (credentials from the env json; never printed).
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
        return Err(format!("rpc {method} on node {}: curl failed", node.idx));
    }
    let v: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("rpc {method} on node {}: bad reply ({e})", node.idx))?;
    if v.get("error").is_some_and(|e| !e.is_null()) {
        return Err(format!("rpc {method} on node {}: {}", node.idx, v["error"]));
    }
    Ok(v["result"].clone())
}

/// `cargo xtask regtest <verb…>` that must succeed; returns stdout.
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

/// The `key=value` line from a verb's stdout.
fn line_value(out: &str, key: &str) -> Option<String> {
    out.lines()
        .find_map(|l| l.trim().strip_prefix(key))
        .map(|v| v.trim().to_string())
}

/// The `fund ok txid=<64hex> …` txid.
fn fund_txid(out: &str) -> String {
    let txid = out
        .lines()
        .filter(|l| l.starts_with("fund ok"))
        .flat_map(|l| l.split_whitespace())
        .find_map(|t| t.strip_prefix("txid="))
        .unwrap_or_default()
        .to_string();
    assert_eq!(txid.len(), 64, "fund stdout missing a txid: {out}");
    txid
}

/// The running harness's Electrum endpoints and request log (the verb
/// starts the server or reuses the running one).
fn electrum() -> (Vec<String>, PathBuf) {
    let out = xtask_ok(&["electrum"]);
    let eps = line_value(&out, "ELECTRUM_ENDPOINTS=").expect("electrum verb prints its endpoints");
    let eps: Vec<String> = eps.split(',').map(str::to_string).collect();
    assert_eq!(eps.len(), 2, "two servers, one index: {eps:?}");
    let log = line_value(&out, "ELECTRUM_LOG=").expect("electrum verb prints its log path");
    (eps, PathBuf::from(log))
}

fn port_of(endpoint: &str) -> &str {
    endpoint
        .rsplit_once(':')
        .map(|(_, p)| p)
        .unwrap_or(endpoint)
}

// ---------------------------------------------------------------------------
// CLI plumbing

fn cli(args: &[&str]) -> Output {
    let mut c = Command::cargo_bin("rl-cli").expect("rl-cli binary is built by cargo test");
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c.args(args);
    c.output().unwrap()
}

fn json_stdout(out: &Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    serde_json::from_str(s.trim()).unwrap_or_else(|e| {
        panic!("strict --json stdout is not one JSON object: {e}");
    })
}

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
    json_stdout(&out)["address"]
        .as_str()
        .expect("receive json carries the address")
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
        .expect("balance json carries confirmed_sats")
}

/// A fresh temp folder for this run, removed on drop.
struct TmpDir(PathBuf);

impl TmpDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("rl-fast-regtest-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TmpDir(p)
    }
    fn sub(&self, name: &str) -> String {
        let p = self.0.join(name);
        std::fs::create_dir_all(&p).unwrap();
        p.to_str().unwrap().to_string()
    }
    /// Write a secret file (mode 600) and return its path.
    fn secret(&self, name: &str, text: &str) -> String {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let p = self.0.join(name);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&p)
            .unwrap();
        f.write_all(text.as_bytes()).unwrap();
        p.to_str().unwrap().to_string()
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// the shared flow

/// The live harness, or `None` after printing the skip marker.
fn harness(test: &str) -> Option<Vec<Node>> {
    if !env_json_path().is_file() {
        early_return!("E2E-SKIP: {test}: no harness");
        return None;
    }
    let nodes = match load_nodes() {
        Ok(n) => n,
        Err(e) => {
            early_return!("E2E-SKIP: {test}: no harness ({e})");
            return None;
        }
    };
    if rpc(&nodes[0], "getblockcount", json!([])).is_err() {
        early_return!("E2E-SKIP: {test}: node0 does not answer");
        return None;
    }
    Some(nodes)
}

/// Three smartnode P2P ports for `--connect` (as the other live suites).
fn connect_list(nodes: &[Node]) -> String {
    let eps: Vec<String> = nodes
        .iter()
        .filter(|n| n.role == "smartnode")
        .take(3)
        .map(|n| format!("127.0.0.1:{}", n.p2p_port))
        .collect();
    assert_eq!(eps.len(), 3, "the harness has five nodes: {nodes:?}");
    eps.join(",")
}

/// Pay `addr` from the faucet and confirm it: mine the tx in, then bring
/// the ChainLock up to the tip. Returns the txid.
fn fund_and_confirm(addr: &str) -> String {
    let txid = fund_txid(&xtask_ok(&["fund", addr, FUND_RTM]));
    xtask_ok(&["mine-tx", &txid]);
    xtask_ok(&["settle"]);
    txid
}

/// The request-log lines written since `mark` (the log's length before
/// the restore).
fn log_since(log: &Path, mark: u64) -> String {
    let text = std::fs::read(log).unwrap_or_default();
    let from = usize::try_from(mark).unwrap_or(usize::MAX).min(text.len());
    String::from_utf8_lossy(&text[from..]).into_owned()
}

fn log_len(log: &Path) -> u64 {
    std::fs::metadata(log).map(|m| m.len()).unwrap_or(0)
}

/// The Fast path carried the restore: the funding tx was proven on the
/// first server, and the completeness cross-check (sent only after that
/// exchange proved out) reached the second one.
fn assert_fast_path_ran(test: &str, lines: &str, eps: &[String], txid: &str) {
    let (p1, p2) = (port_of(&eps[0]), port_of(&eps[1]));
    let proven = format!(":{p1} blockchain.transaction.get_merkle {txid}");
    assert!(
        lines.contains(&proven),
        "{test}: the funding tx was never proven on the first server ({proven}); log:\n{lines}"
    );
    let at = lines.find(&proven).unwrap_or(0);
    let cross = format!(":{p2} blockchain.scripthash.subscribe");
    assert!(
        lines[at..].contains(&cross),
        "{test}: no completeness cross-check on the second server after the proof — \
         the Fast exchange did not prove out (P2P fallback); log:\n{lines}"
    );
}

/// Run a `--fast` restore/import command (global `--connect` first) and
/// require exit 0.
fn run_fast(test: &str, connect: &str, args: &[&str]) {
    let mut full = vec!["--connect", connect];
    full.extend_from_slice(args);
    let out = cli(&full);
    assert!(
        out.status.success(),
        "{test}: the --fast command failed (exit {:?}): stderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// the cases

#[test]
fn restore_fast_regtest() {
    const TEST: &str = "restore_fast_regtest";
    let _live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(nodes) = harness(TEST) else { return };
    let (eps, log) = electrum();
    let connect = connect_list(&nodes);
    let tmp = TmpDir::new("restore");
    let src = tmp.sub("source");
    let dst = tmp.sub("restored");

    // `create --json` prints the one-time words: kept in memory, then a
    // mode-600 file, never echoed.
    let out = cli(&[
        "create",
        "--data-dir",
        &src,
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
    let words = json_stdout(&out)["mnemonic"]
        .as_str()
        .expect("create --json carries the words")
        .to_string();
    let words_file = tmp.secret("words.txt", &words);
    drop(words);

    let addr = receive(&src);
    let txid = fund_and_confirm(&addr);

    let mark = log_len(&log);
    let servers = eps.join(",");
    run_fast(
        TEST,
        &connect,
        &[
            "restore",
            "--data-dir",
            &dst,
            "--network",
            "regtest",
            "--password",
            PASSWORD,
            "--words-file",
            &words_file,
            "--fast",
            "--electrum",
            &servers,
            "--json",
        ],
    );
    assert_eq!(
        confirmed_sats(&dst),
        FUND_SATS,
        "{TEST}: the restored wallet holds the funded coins"
    );
    assert_fast_path_ran(TEST, &log_since(&log, mark), &eps, &txid);
}

#[test]
fn import_fast_regtest() {
    const TEST: &str = "import_fast_regtest";
    let _live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(nodes) = harness(TEST) else { return };
    let (eps, log) = electrum();
    let connect = connect_list(&nodes);
    let tmp = TmpDir::new("import");
    let dst = tmp.sub("imported");

    // A fresh key from the faucet's own wallet (node0 — the smartnodes run
    // without a wallet). The faucet pays it 7 RTM; nothing spends it before
    // the import. The WIF goes straight to a mode-600 file.
    let node0 = &nodes[0];
    let addr = rpc(node0, "getnewaddress", json!([]))
        .expect("node0 getnewaddress")
        .as_str()
        .expect("an address string")
        .to_string();
    let wif = rpc(node0, "dumpprivkey", json!([addr])).expect("node0 dumpprivkey");
    let wif_file = tmp.secret("key.wif", wif.as_str().expect("a WIF string"));
    drop(wif);

    let txid = fund_and_confirm(&addr);

    let mark = log_len(&log);
    let servers = eps.join(",");
    run_fast(
        TEST,
        &connect,
        &[
            "import",
            "--data-dir",
            &dst,
            "--network",
            "regtest",
            "--password",
            PASSWORD,
            "--fast",
            "--electrum",
            &servers,
            &wif_file,
            "--json",
        ],
    );
    assert_eq!(
        confirmed_sats(&dst),
        FUND_SATS,
        "{TEST}: the imported key's coins are counted"
    );
    assert_fast_path_ran(TEST, &log_since(&log, mark), &eps, &txid);
}
