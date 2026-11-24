//! Live regtest E2E for the `rl-cli assets` command (card P4-B2-2).
//!
//! Drives the built `rl-cli` binary against a live regtest harness
//! (`tools/regtest`) with the operator flow PLAN §9.3 prescribes
//! (`--network regtest --connect <harness node p2p ports>`). One scenario
//! (the asset flow), in order:
//!
//! 1. Fresh wallet; `receive` → `fund` 10 RTM (full mode: IS-locked) →
//!    `sync`; the confirmed RTM balance is 10 RTM.
//! 2. The harness creates a FUNGIBLE asset (decimals 4) and a UNIQUE
//!    (`--nft`) asset, mints each, and sends both to the wallet address —
//!    the unique send in TWO quantities (99, then 1) so the wallet ends
//!    with whole-coin ranges [0,99) + [99,100) (the P4-B3-2 exact-id rule
//!    spends unique coins whole). Each step is mined by the faucet
//!    (`mine_until_confirmed` inside the verb); the wallet learns the
//!    asset coins on the next `sync`.
//! 3. `assets --json` reports exactly two assets — matched by the creation
//!    txid (`asset_id` is the create txid, cf. `rl-primitives::script.rs`
//!    `VECTOR_ASSET_ID`) — with the right base-unit amounts and unique-id
//!    ranges: the fungible hold is 25.5 whole units (2.55e9 base, no
//!    ranges); the unique hold is the minted batch (1e10 base, ids 0..100
//!    → the merged range `[0, 100)`).
//! 4. The RTM balance is unchanged by the asset receives: asset outputs
//!    carry 0 RTM and the special-tx fee is paid by the faucet, so the
//!    confirmed RTM stays at the 10 RTM fund.
//! 5. Verified-metadata rows land for both assets (P4-A3's rung 2 is
//!    mainnet-only — no regtest Electrum — so the test writes the same
//!    `verified` rows the resolver would), then `asset send` (P4-B3-2):
//!    an over-decimal amount is refused locally; part of the fungible
//!    (5.5) and one unique id (99) go to a node address via
//!    `asset send --yes`; the node mines and accepts both, and our
//!    balances drop by exactly that (fungible 2.55e9 → 2.0e9 base;
//!    unique 1e10 → 9.9e9 base, range [0,99)).
//!
//! Harness resolution and the skip-if-no-harness contract mirror
//! `e2e_regtest.rs`: `$RL_REGTEST_ENV` if set, else the harness default
//! path; no env json (or a dead node) prints an `E2E-SKIP:` marker and
//! passes — bring one up with `cargo xtask regtest up`.
//!
//! PLAN §4.3 keeps this test crate on `rl-cli`'s own deps only (no
//! `rl-spv`/`rl-p2p`): wallet-side observation goes through the binary
//! (`create`, `receive`, `sync --connect`, `balance`, `assets`) and
//! harness-side action through `cargo xtask regtest` verbs.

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
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

const PASSWORD: &str = "Rv8#nTq3!wLs";
/// Faucet funding per receive (RTM, decimal string for the `fund` verb).
const FUND_RTM: &str = "10";
/// `sync --timeout` cap for a live harness convergence.
const SYNC_TIMEOUT: &str = "180s";

// ---------------------------------------------------------------------------
// harness plumbing (mirrors e2e_regtest.rs)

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

/// One JSON-RPC call against a node (credentials from the env json).
/// Returns the `result` field; an RPC error (or transport failure) is an
/// `Err`.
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

/// Advance the mocked clock on every node.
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
/// mined is mined only once node0 holds its active lock. Prints the verb's
/// path counts (lock wait / 3 s path / 601 s path) for the run log.
fn mine_tx(txids: &[&str]) {
    let verb: Vec<&str> = std::iter::once("mine-tx")
        .chain(txids.iter().copied())
        .collect();
    let out = xtask_ok(&verb);
    println!("  [mine-tx] {out}");
}

// ---------------------------------------------------------------------------
// CLI plumbing (mirrors e2e_regtest.rs)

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
        "[e2e-assets] sync --json: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "sync did not reach steady state:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v.get("synced"), Some(&Value::Bool(true)), "{v}");
}

/// `receive --json` → the wallet address.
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

/// The confirmed RTM balance (sats) via `balance --json`.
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

/// `assets --json` → the `assets` array (one object per held asset).
fn assets_list(dir: &str) -> Vec<Value> {
    let out = cli(&[
        "assets",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "assets failed: stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    json_stdout(&out)["assets"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| {
            panic!(
                "assets json has no array: {}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
}

/// Poll `sync` until the tip reports chainlocked (quorum signing runs on the
/// mocked clock, so advance it before every run).
fn wait_tip_chainlocked(dir: &str, endpoints: &str) {
    for _ in 0..30 {
        mocktime(3);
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
        if v.get("synced") == Some(&Value::Bool(true)) && v["tip_chainlocked"] == Value::Bool(true)
        {
            return;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    panic!("tip not chainlocked after 30 syncs");
}

// ---------------------------------------------------------------------------
// asset verb helpers

/// Parse the send/create txid out of an asset-verb stdout line. `create-asset`
/// and `mint-asset` print a bare `txid=<64hex>`; `send-asset` prints the raw
/// RPC result as a Python dict repr — `txid={'txid': '<64hex>'}`. Scan after
/// the LAST `txid=` marker for maximal hex runs and take the LAST run of >= 64
/// chars: the dict form puts the key before the value, and the key `txid`
/// itself contains hex digits (`d`), so a plain "first hex run" mis-parses it.
fn parse_txid(out: &str) -> String {
    let marker = "txid=";
    let pos = out
        .rfind(marker)
        .unwrap_or_else(|| panic!("no txid= marker in asset-verb output:\n{out}"));
    let rest = &out[pos + marker.len()..];
    let mut runs: Vec<(usize, usize)> = Vec::new(); // (byte start, len)
    let mut start: Option<usize> = None;
    for (i, ch) in rest.char_indices() {
        if ch.is_ascii_hexdigit() {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(s) = start.take() {
            runs.push((s, i - s));
        }
    }
    if let Some(s) = start {
        runs.push((s, rest.len() - s));
    }
    for (s, len) in runs.into_iter().rev() {
        if len >= 64 {
            return rest[s..s + 64].to_string();
        }
    }
    panic!("no 64-char txid after txid= in asset-verb output:\n{out}");
}

#[test]
fn parse_txid_handles_bare_and_dict_forms() {
    // create-asset / mint-asset print a bare `txid=<64hex>`.
    let bare = "create-asset ok name=E2EFUN1 \
                txid=019e2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f8";
    assert_eq!(
        parse_txid(bare),
        "019e2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f8"
    );
    // send-asset prints the raw RPC result as a Python dict repr — run 2's
    // exact failing output, with the 64-char asset id on an earlier line.
    let dict = "[17:17:56] sent asset \
                1c518007f917e976b4e739dee58fd47966d5d43bfd5c36ce8ca5acaf0502a93a x25.5 \
                to yW3SZqWbk52PGSjmDdhvgSFXBLyNMkQzTH \
                (txid={'txid': 'a4bdc183981ef192fa67a0176cd5c32bf387422ba8b57e4ee8d0476f73e9dcfb'})\n\
                send-asset ok txid={'txid': 'a4bdc183981ef192fa67a0176cd5c32bf387422ba8b57e4ee8d0476f73e9dcfb'}";
    assert_eq!(
        parse_txid(dict),
        "a4bdc183981ef192fa67a0176cd5c32bf387422ba8b57e4ee8d0476f73e9dcfb"
    );
}

/// `create-asset NAME [--decimals D] [--nft] …` → the creation txid (the
/// wallet's `asset_id`). The verb mines the create tx to confirmation.
fn create_asset(name: &str, opts: &[&str]) -> String {
    let mut verb = vec!["create-asset", name];
    verb.extend_from_slice(opts);
    let out = xtask_ok(&verb);
    assert!(
        out.contains("create-asset ok"),
        "create-asset did not report ok:\n{out}"
    );
    parse_txid(&out)
}

/// `mint-asset ASSETID` (mint the distribution `amount` to the faucet).
fn mint_asset(asset_id: &str) {
    let out = xtask_ok(&["mint-asset", asset_id]);
    assert!(out.contains("mint-asset ok"), "mint-asset:\n{out}");
}

/// `send-asset ASSETID QTY ADDRESS` → the send txid.
fn send_asset(asset_id: &str, qty: &str, addr: &str) -> String {
    let out = xtask_ok(&["send-asset", asset_id, qty, addr]);
    assert!(out.contains("send-asset ok"), "send-asset:\n{out}");
    parse_txid(&out)
}

/// Write a `verified` `asset_meta` row into the wallet DB (python3 + its
/// stdlib sqlite3 — the rl-cli test crate has no rusqlite dep). The
/// P4F-5 stand-in for the resolver: `sync --electrum` wires rung 2 into
/// every held asset, but a regtest harness has no Electrum server, so the
/// test writes the same rows the resolver would (P4-A3's rung 2 shape).
/// Runs only while no rl-cli process holds the DB open.
fn seed_verified_meta(dir: &str, asset_id: &str, name: &str, decimals: u8, unique: bool) {
    let db = format!("{dir}/regtest/wallets/main.sqlite");
    // The values ride argv, not the script text: the asset id and name come
    // from RPC output, and passing them as arguments keeps every quote out
    // of the embedded Python one-liner.
    let script = r#"
import sqlite3, sys
db, aid, name, dec, uniq = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4]), int(sys.argv[5])
conn = sqlite3.connect(db)
sql = (
    "INSERT INTO asset_meta (asset_id, name, decimals, is_unique, reference_hash, source) "
    "VALUES (?, ?, ?, ?, '', 'verified') ON CONFLICT (asset_id) DO UPDATE SET "
    "name = excluded.name, decimals = excluded.decimals, "
    "is_unique = excluded.is_unique, source = excluded.source"
)
conn.execute(sql, (aid, name, dec, uniq))
conn.commit()
conn.close()
"#;
    let out = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&db)
        .arg(asset_id)
        .arg(name)
        .arg(decimals.to_string())
        .arg(i64::from(unique).to_string())
        .output()
        .unwrap_or_else(|e| panic!("python3 not available for the asset_meta seed: {e}"));
    assert!(
        out.status.success(),
        "asset_meta seed failed (db {db}):\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `rl-cli asset send … --yes --json` → the Output (stdout carries
/// `{"ok":true,"draft":…,"confirmed":true,"txid":"…"}`).
fn asset_send(
    dir: &str,
    endpoints: &str,
    asset: &str,
    to: &str,
    amount: &str,
    extra: &[&str],
) -> std::process::Output {
    let mut args: Vec<&str> = vec![
        "asset",
        "send",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--connect",
        endpoints,
        "--asset",
        asset,
        "--to",
        to,
        "--amount",
        amount,
    ];
    args.extend_from_slice(extra);
    args.extend_from_slice(&["--password", PASSWORD, "--yes", "--json"]);
    let out = cli(&args);
    assert!(
        out.status.success(),
        "asset send failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// `getrawtransaction <txid> 1` on `node` — the mined, verbose tx.
fn mined_tx(node: &Node, txid: &str) -> Value {
    let v = rpc(node, "getrawtransaction", json!([txid, 1]))
        .unwrap_or_else(|e| panic!("getrawtransaction {txid}: {e}"));
    assert!(
        v["confirmations"].as_u64().unwrap_or(0) >= 1,
        "tx {txid} must be mined: {v}"
    );
    assert_eq!(
        v["vin"].as_array().map(|a| a.len()),
        Some(2),
        "the send spends one asset coin + one RTM fee coin: {v}"
    );
    v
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
// the scenario

/// The full asset flow against one live harness. Without a live env json the
/// test prints an `E2E-SKIP:` marker and passes.
#[test]
fn e2e_assets_flow() {
    if !env_json_path().is_file() {
        early_return!("E2E-SKIP: e2e_assets_flow: no harness");
        return;
    }
    let (nodes, _mocktime) = match load_env() {
        Ok(v) => v,
        Err(e) => {
            early_return!("E2E-SKIP: e2e_assets_flow: no harness ({e})");
            return;
        }
    };
    // Liveness: node0 must answer. A stale env json is a skip, not a fail.
    if rpc(&nodes[0], "getblockcount", json!([])).is_err() {
        early_return!("E2E-SKIP: e2e_assets_flow: node0 does not answer");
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

    // Fresh wallet data dir for this run (temp dirs are ours alone).
    let dir_path = std::env::temp_dir().join(format!("rl-e2e-assets-{}", std::process::id()));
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

    // --- 1. fund 10 RTM (full mode: IS-locked) and confirm -----------------
    let addr = receive(dir);
    let out = xtask_ok(&["fund", &addr, FUND_RTM]);
    let (_txid, locked) = parse_fund(&out);
    assert!(locked, "full mode — the faucet fund must IS-lock: {out}");
    sync(dir, &endpoints);
    assert_eq!(
        confirmed_sats(dir),
        1_000_000_000,
        "10 RTM credit after the first sync"
    );

    // --- 2. fungible asset: create (decimals 4) → mint → send 25.5 ---------
    // Names are suffixed with the PID: the harness persists between runs and
    // Core rejects a duplicate asset name, so each process mints fresh assets
    // (the wallet data dir is per-PID too, so it only ever sees its own).
    let pid = std::process::id();
    let fungible_name = format!("E2EFUN{pid}");
    let unique_name = format!("E2EUNQ{pid}");
    println!("[e2e-assets] creating + minting + sending the fungible asset {fungible_name}");
    let fungible_id = create_asset(&fungible_name, &["--decimals", "4"]);
    mint_asset(&fungible_id);
    send_asset(&fungible_id, "25.5", &addr);
    sync(dir, &endpoints);

    // --- 3. unique asset: create (--nft) → mint → send 99 + send 1 --------
    // The unique send in TWO quantities (99, then 1): the wallet ends with
    // whole-coin ranges [0,99) + [99,100), so the P4-B3-2 exact-id send can
    // spend coin [99,100) whole — unique ids are never split across a send.
    println!("[e2e-assets] creating + minting + sending the unique asset {unique_name}");
    let unique_id = create_asset(&unique_name, &["--nft"]);
    mint_asset(&unique_id);
    send_asset(&unique_id, "99", &addr);
    send_asset(&unique_id, "1", &addr);
    sync(dir, &endpoints);

    // --- 4. verified metadata rows for both assets --------------------------
    // P4-A3's proven rung is mainnet-only (a regtest harness has no Electrum
    // server), so the test writes the same `verified` rows the resolver's
    // rung 2 would have written — direct SQL into the wallet DB while no
    // rl-cli process holds it open. `draft_asset_send` refuses to spend an
    // asset whose decimals are not verified (spec 06 §3.6), so without
    // these rows every send below would be refused.
    seed_verified_meta(dir, &fungible_id, &fungible_name, 4, false);
    seed_verified_meta(dir, &unique_id, &unique_name, 2, true); // --nft → decimalpoint 2 (the verb default)

    // --- 5. `assets --json`: two assets, right amounts + ranges ------------
    let assets = assets_list(dir);
    assert_eq!(assets.len(), 2, "exactly two assets held:\n{assets:?}");

    let fungible = assets
        .iter()
        .find(|a| a["id"] == Value::String(fungible_id.clone()))
        .unwrap_or_else(|| panic!("fungible asset {fungible_id} not in assets:\n{assets:?}"));
    assert_eq!(
        fungible["amount_base"].as_i64(),
        Some(2_550_000_000),
        "25.5 whole units at decimals 4 = 2.55e9 base: {fungible}"
    );
    assert_eq!(
        fungible["unique_ids"].clone(),
        json!([]),
        "a fungible hold has no unique ranges: {fungible}"
    );
    assert_eq!(
        fungible["decimals"].as_u64(),
        Some(4),
        "the seeded verified row carries decimals 4: {fungible}"
    );
    assert_eq!(fungible["unique"].as_bool(), Some(false));

    let unique = assets
        .iter()
        .find(|a| a["id"] == Value::String(unique_id.clone()))
        .unwrap_or_else(|| panic!("unique asset {unique_id} not in assets:\n{assets:?}"));
    assert_eq!(
        unique["amount_base"].as_i64(),
        Some(10_000_000_000),
        "the minted unique batch = 1e10 base: {unique}"
    );
    assert_eq!(
        unique["unique_ids"].clone(),
        json!([0, 100]),
        "the batch covers ids 0..100 (range [0,100)): {unique}"
    );
    assert_eq!(
        unique["decimals"].as_u64(),
        Some(2),
        "--nft mints at the verb's decimalpoint 2 default: {unique}"
    );
    assert_eq!(unique["unique"].as_bool(), Some(true));

    // --- 5. RTM balance unchanged by the asset receives --------------------
    assert_eq!(
        confirmed_sats(dir),
        1_000_000_000,
        "asset outputs carry 0 RTM and the faucet pays the special fee — the wallet's confirmed RTM stays at the 10 RTM fund"
    );

    // --- 7. human-readable `assets` names both assets ----------------------
    let out = cli(&["assets", "--data-dir", dir, "--network", "regtest"]);
    assert!(
        out.status.success(),
        "assets (human) failed: stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&fungible_id),
        "fungible id in human output:\n{stdout}"
    );
    assert!(
        stdout.contains(&unique_id),
        "unique id in human output:\n{stdout}"
    );
    // Metadata is resolved (step 4's verified rows): amounts render in the
    // asset's decimals — 25.5 whole units at d=4, the 100-id batch at d=2.
    assert!(
        stdout.contains("25.5000"),
        "fungible amount (decimals 4) in human output:\n{stdout}"
    );
    assert!(
        stdout.contains("100.00"),
        "unique amount (decimals 2) in human output:\n{stdout}"
    );
    assert!(
        stdout.contains("0-99"),
        "unique range 0-99 in human output:\n{stdout}"
    );

    // --- 8. `asset send`: over-decimals refused; fungible part + one unique id
    // The node address is the recipient. Each send is broadcast (the node
    // relays it), mined (consensus accepts it), and our balance drops by
    // exactly the sent amount.
    let node_addr = rpc(&nodes[0], "getnewaddress", json!([]))
        .expect("node0 getnewaddress")
        .as_str()
        .expect("getnewaddress returns an address")
        .to_string();

    // 8a. An amount with more digits than the asset's decimals is refused
    // locally — no network round trip, nothing broadcast.
    let out = cli(&[
        "asset",
        "send",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--asset",
        &fungible_id,
        "--to",
        &node_addr,
        "--amount",
        "1.23456", // decimals 4 → 6 fractional digits
        "--password",
        PASSWORD,
    ]);
    assert!(
        !out.status.success(),
        "over-decimals amount must be refused locally; stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("decimal places"),
        "the refusal names the decimals gate:\n{err}"
    );

    // 8b. Part of the fungible asset (5.5 of 25.5).
    let out = asset_send(dir, &endpoints, &fungible_id, &node_addr, "5.5", &[]);
    let fungible_txid = json_stdout(&out)["txid"]
        .as_str()
        .unwrap_or_else(|| panic!("asset send json: {}", String::from_utf8_lossy(&out.stdout)))
        .to_string();
    // The send tx must land: mine it only once node0 holds its IS lock
    // (P4-T5-F1) — a plain mine(1) races the lock's verification.
    mine_tx(&[&fungible_txid]);
    sync(dir, &endpoints);
    let assets = assets_list(dir);
    let fungible = assets
        .iter()
        .find(|a| a["id"] == Value::String(fungible_id.clone()))
        .unwrap_or_else(|| panic!("fungible asset after send:\n{assets:?}"));
    assert_eq!(
        fungible["amount_base"].as_i64(),
        Some(2_000_000_000),
        "25.5e9 − 5.5e9 = 2.0e9 base after the send: {fungible}"
    );
    // The node accepted the tx: mined with confirmations, asset output
    // first (0 RTM), RTM change second.
    let raw = mined_tx(&nodes[0], &fungible_txid);
    assert!(
        raw["vout"][0]["value"].as_f64() == Some(0.0),
        "the asset payment output carries 0 RTM: {raw}"
    );
    // P4F-3 (007): the draft sized the asset change output from its REAL
    // 106-byte script, so the node-reported size is within the signature
    // variance of the reported one — `asset_tx_size` prices 73-byte sigs
    // (148 B/input), real DER sigs run ±1–2, so the estimate bounds the
    // real size from above (that is what keeps the fee ≥ min relay).
    // Core's verbose `getrawtransaction` reports `size` — Raptoreum is
    // non-segwit, so size == vsize. The old 72-byte guess was 34 short.
    let draft_size = json_stdout(&out)["draft"]["size_bytes"]
        .as_u64()
        .unwrap_or_else(|| {
            panic!(
                "draft size_bytes in send json: {}",
                String::from_utf8_lossy(&out.stdout)
            )
        });
    let node_size = raw["size"]
        .as_u64()
        .unwrap_or_else(|| panic!("node size in getrawtransaction: {raw}"));
    assert!(
        (draft_size as i64 - node_size as i64).abs() <= 4,
        "draft size_bytes {draft_size} and the node-reported size {node_size} differ by more than the signature variance (the old 72-B asset-change guess was 34 short): {raw}"
    );

    // 8c. One unique id (99 — the wallet's whole [99,100) coin).
    let out = asset_send(
        dir,
        &endpoints,
        &unique_id,
        &node_addr,
        "1",
        &["--unique-id", "99"],
    );
    let unique_txid = json_stdout(&out)["txid"]
        .as_str()
        .unwrap_or_else(|| panic!("asset send json: {}", String::from_utf8_lossy(&out.stdout)))
        .to_string();
    // The send tx must land: mine it only once node0 holds its IS lock
    // (P4-T5-F1) — a plain mine(1) races the lock's verification.
    mine_tx(&[&unique_txid]);
    sync(dir, &endpoints);
    let assets = assets_list(dir);
    let unique = assets
        .iter()
        .find(|a| a["id"] == Value::String(unique_id.clone()))
        .unwrap_or_else(|| panic!("unique asset after send:\n{assets:?}"));
    assert_eq!(
        unique["amount_base"].as_i64(),
        Some(9_900_000_000),
        "100 ids − 1 = 99 ids after the send: {unique}"
    );
    assert_eq!(
        unique["unique_ids"].clone(),
        json!([0, 99]),
        "the remaining hold is ids 0..99: {unique}"
    );
    let raw = mined_tx(&nodes[0], &unique_txid);
    assert!(
        raw["vout"][0]["value"].as_f64() == Some(0.0),
        "the asset payment output carries 0 RTM: {raw}"
    );

    // Leave the harness as found: full mode, a fresh chainlocked block.
    xtask_ok(&["mode", "full"]);
    mocktime(60);
    mine(1);
    wait_tip_chainlocked(dir, &endpoints);
    println!("e2e_assets green; harness restored to full mode");
}
