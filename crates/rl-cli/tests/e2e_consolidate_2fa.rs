//! Live regtest E2E: input consolidation signs and broadcasts under
//! two-step unlock, through the spending window a code opens (card
//! P6-V47e). Gate-only: it needs one live harness (`tools/regtest`,
//! `cargo xtask regtest up`) and a faucet with 12 RTM to spare.
//!
//! P6-V47 moved the GUI's consolidation sheet onto Send's path: with the
//! window shut and two-step unlock on it calls
//! `open_spending_window(SpendProof::Code(..))`, then
//! `confirm_consolidation_unlocked(plan)` — not the legacy
//! `confirm_consolidation(plan, password)`. This proves that path with a
//! real plan over real coins, in-process through Core's public API (one
//! `Core` + `LiveDriver`, as the GUI runs it; the CLI cannot hold a window
//! across calls):
//! 1. A fresh HD wallet gets 120 coins of 0.1 RTM (one 120-output faucet
//!    transaction, mined).
//! 2. Two-step unlock goes on through Core's own setup calls (the setup key
//!    is read back as a `TotpSecret` and codes are made from it, as
//!    `e2e_regtest`'s scenario 7 does); lock, then unlock with the password
//!    and a code — the window that unlock opens (D1) is shut again with
//!    `set_ask_again(true, ..)`, the public call that closes it (standing
//!    in for the five minutes passing).
//! 3. A plan (1 round, 1 transaction over the 120 coins). Window shut: a
//!    password proof is `SecondFactorRequired`; a wrong code is refused
//!    (`SecondFactorWrong`, or `ClockOff` when the harness's block times
//!    sit off this computer's clock); `confirm_consolidation_unlocked` is
//!    `SpendingWindowClosed`, signs nothing and sends nothing. The window
//!    stays shut throughout and the plan is kept (the closed-window confirm
//!    answers `SpendingWindowClosed`, not `UnknownDraft`, and the same plan
//!    confirms in step 4).
//! 4. The right code opens the window (1..=300 s left);
//!    `confirm_consolidation_unlocked` sends: node0's mempool gains exactly
//!    that transaction (120 inputs, every one a funded coin, one output to
//!    the wallet's first address). Mined: every funded coin is spent, the
//!    wallet holds one coin, and its balance is the funded total minus the
//!    fee Core reported.
//! 5. One more coin, a fresh plan (2 coins), then a lock: the window is
//!    shut and the wallet locked. The password alone does not unlock it
//!    (`SecondFactorRequired`) and the confirm is refused (`WalletLocked`);
//!    after a full unlock (password and code, which opens a new window by
//!    D1) the plan made before the lock is gone (`UnknownDraft`). Nothing
//!    is signed or sent.
//!
//! No env json (or a dead node0) prints an `E2E-SKIP:` marker and passes;
//! with the harness up every step asserts (no other early return). No seed,
//! password, setup key or code is printed: errors are matched by variant,
//! and codes never reach a message.

// Clippy's `allow-unwrap-in-tests` only recognises `#[cfg(test)]` code.
#![allow(clippy::expect_used, clippy::unwrap_used)]

/// P6-V42: an early return's marker goes straight to stderr, past libtest's
/// output capture, so a plain `cargo test` shows what did not run.
macro_rules! early_return {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

use rl_core::api::{
    ConsolidationEmpty, ConsolidationEnd, ConsolidationPlan, Core, CoreConfig, CoreError,
    CreateWallet, PlanId, SecretString, Snapshot, SpendProof, SyncPhase,
};
use rl_core::driver::LiveDriver;
use rl_core::totp::{TotpSecret, step_at};
use rl_core::{Chain, Params};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::runtime::Runtime;
use zeroize::Zeroizing;

const NAME: &str = "e2e_consolidate_two_step";

/// The test wallets' password (12+ characters, P6-V09).
const PASSWORD: &str = "Kp4!zW9#mQ2x";

/// 0.1 RTM, one funding coin.
const COIN_SATS: u64 = 10_000_000;

/// Funding coins: enough for a multi-input consolidation, one transaction.
const COINS: usize = 120;

/// 120 × 0.1 RTM = 12 RTM.
const TOTAL_SATS: u64 = COIN_SATS * COINS as u64;

/// The threshold (200 RTM, the GUI's default): every coin is under it.
const BELOW_SATS: u64 = 20_000_000_000;

/// The faucet's spendable floor before funding: 12.1 RTM plus fees.
const FAUCET_MIN_RTM: f64 = 20.0;

/// The spending window (`SPEND_WINDOW_SECS`).
const WINDOW_SECS: u32 = 300;

// ---------------------------------------------------------------------------
// harness plumbing (same pattern as e2e_consolidate.rs)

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
/// json; the body goes on stdin). Returns the `result` field; an RPC error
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
/// waits for node0's IS lock on each, mines one block, and fails if any is
/// still unmined.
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

/// One funding transaction: `n` (< 253) outputs of 0.1 RTM to `addr`,
/// funded, signed and sent by the faucet wallet. `createrawtransaction`
/// takes each address once, so its one-output template is widened by
/// hand: the serialisation is `version(4) vin(00) vout-count(01)
/// output(34) locktime(4)`, and the output repeats under a one-byte count.
fn fund_coins(nodes: &[Node], addr: &str, n: usize) -> String {
    assert!((1..0xfd).contains(&n), "a one-byte output count");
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
    let raw = format!("{version}00{n:02x}{}{locktime}", output.repeat(n));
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

/// A transaction output's address and value in sats.
fn out_addr_sats(vout: &Value) -> (String, u64) {
    let spk = &vout["scriptPubKey"];
    let addr = spk["addresses"][0]
        .as_str()
        .or_else(|| spk["address"].as_str())
        .unwrap_or_default()
        .to_string();
    let value = vout["valueSat"]
        .as_u64()
        .unwrap_or_else(|| (vout["value"].as_f64().unwrap() * 1e8).round() as u64);
    (addr, value)
}

/// The outpoints of `txid` that pay `addr`.
fn outpoints_to(nodes: &[Node], txid: &str, addr: &str) -> BTreeSet<(String, u64)> {
    let tx = rpc_ok(&nodes[0], "getrawtransaction", json!([txid, true]));
    tx["vout"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| out_addr_sats(o).0 == addr)
        .map(|o| (txid.to_string(), o["n"].as_u64().unwrap()))
        .collect()
}

// ---------------------------------------------------------------------------
// Core plumbing (in-process: this test binary starts no other Core)

fn pw() -> SecretString {
    SecretString::new(PASSWORD.to_string())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A code newer than the last accepted step `last` and inside the ±1 step
/// window: wait for the clock to reach `last`, then take the next step. The
/// code never leaves the `SecretString`.
fn fresh_code(secret: &TotpSecret, last: u64) -> (SecretString, u64) {
    while step_at(now_secs()) < last {
        std::thread::sleep(Duration::from_millis(500));
    }
    let step = step_at(now_secs()) + 1;
    (
        SecretString::new(format!("{:06}", secret.code_at_step(step))),
        step,
    )
}

/// A code that no step near now gives: wrong, however the clock moves.
fn wrong_code(secret: &TotpSecret) -> SecretString {
    let now = step_at(now_secs());
    let near: Vec<u32> = (now.saturating_sub(3)..=now + 3)
        .map(|s| secret.code_at_step(s))
        .collect();
    let mut w = (secret.code_at_step(now) + 500_000) % 1_000_000;
    while near.contains(&w) {
        w = (w + 1) % 1_000_000;
    }
    SecretString::new(format!("{w:06}"))
}

/// The variant's name only (a `CoreError` carries no secret, but a short
/// name keeps the panic messages plain).
fn err_name<T>(r: &Result<T, CoreError>) -> String {
    match r {
        Ok(_) => "Ok".into(),
        Err(e) => format!("Err({e:?})"),
    }
}

/// Poll the snapshot until `ok` holds (the driver's pump follows the chain).
fn wait_snap(core: &Core, what: &str, bound: Duration, ok: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let deadline = Instant::now() + bound;
    loop {
        let snap = core.snapshot();
        if ok(&snap) {
            return snap;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: not reached within {bound:?} (confirmed {} unconfirmed {} sats, \
             phase {:?}, h{}/{}, tip {}, peers {}, last_error {:?})",
            snap.balances.confirmed_sats,
            snap.balances.unconfirmed_sats,
            snap.sync.phase,
            snap.sync.height,
            snap.sync.target_height,
            snap.tip_height,
            snap.peers.connected,
            snap.sync.last_error
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Wait until the wallet's confirmed balance is exactly `sats` and nothing
/// is unconfirmed.
fn wait_balance(core: &Core, sats: u64, what: &str) -> Snapshot {
    wait_snap(core, what, Duration::from_secs(180), |s| {
        s.balances.confirmed_sats == sats && s.balances.unconfirmed_sats == 0
    })
}

/// Wait until the driver's tip reaches node0's height: a balance can read
/// "confirmed" on an InstantSend lock alone, while a plan takes only coins
/// with a block (`is_eligible`).
fn wait_tip(core: &Core, nodes: &[Node]) {
    let tip = rpc_ok(&nodes[0], "getblockcount", json!([]))
        .as_u64()
        .unwrap() as u32;
    wait_snap(
        core,
        "the driver follows node0's tip",
        Duration::from_secs(180),
        |s| s.tip_height >= tip,
    );
}

/// P6-X61: Core plans only once the scan has settled (the GUI's Tools card
/// asks again every 5 s meanwhile), and a block's scan may still be in
/// flight right after its balance shows; wait up to a minute.
fn plan(rt: &Runtime, core: &Core) -> ConsolidationPlan {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match rt.block_on(core.plan_consolidation(BELOW_SATS, None, None)) {
            Err(CoreError::StillSyncing) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(500));
            }
            r => return r.unwrap_or_else(|e| panic!("plan_consolidation: {e:?}")),
        }
    }
}

fn window_left(core: &Core) -> Option<u32> {
    core.lock_status().spend_secs_left
}

#[test]
fn e2e_consolidate_two_step() {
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
    // Liveness: node0 must answer (a stale env json is a skip, not a fail).
    if rpc(&nodes[0], "getblockcount", json!([])).is_err() {
        early_return!("E2E-SKIP: {NAME}: node0 does not answer");
        return;
    }
    let t0 = Instant::now();
    let lap = |what: &str| println!("[e2e-2fa] {:>6.1} s  {what}", t0.elapsed().as_secs_f64());

    // Three smartnode P2P ports: the driver's peers and broadcast endpoints.
    let connect: Vec<(String, u16)> = nodes
        .iter()
        .filter(|n| n.role == "smartnode")
        .take(3)
        .map(|n| ("127.0.0.1".to_string(), n.p2p_port))
        .collect();
    assert_eq!(
        connect.len(),
        3,
        "the harness has three smartnodes: {nodes:?}"
    );

    let base = std::env::temp_dir().join(format!("rl-e2e-consolidate-2fa-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let cfg = CoreConfig {
        data_dir: base.clone(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
        paranoid: false,
    };

    // One Core and its live side for the whole run, as the GUI holds them.
    // `LiveDriver::start` runs outside any runtime; the async calls go
    // through `block_on` on a current-thread runtime (the CLI's shape).
    let (core, driver) = LiveDriver::start(cfg, Some(connect)).expect("the driver starts a core");
    driver.spawn_startup();
    driver.spawn_pump(Duration::from_secs(2));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(core.create_wallet(CreateWallet {
        name: "w2fa".into(),
        password: pw(),
        passphrase: None,
    }))
    .unwrap_or_else(|e| panic!("create_wallet: {e:?}"));
    let params = Params::for_chain(Chain::Regtest);
    let addr = rt.block_on(core.receive_address(None)).display(&params);
    let tip = rpc_ok(&nodes[0], "getblockcount", json!([]))
        .as_u64()
        .unwrap() as u32;
    wait_snap(
        &core,
        "startup reaches the tip",
        Duration::from_secs(180),
        |s| s.sync.phase == SyncPhase::SteadyState && s.tip_height >= tip,
    );
    lap("wallet created, driver at the tip");

    // 1. 120 coins of 0.1 RTM in one transaction, mined.
    top_up_faucet(&nodes);
    let left = mempool(&nodes);
    if !left.is_empty() {
        let left: Vec<&str> = left.iter().map(String::as_str).collect();
        mine_tx(&left);
    }
    let fund = fund_coins(&nodes, &addr, COINS);
    let funded = outpoints_to(&nodes, &fund, &addr);
    assert_eq!(
        funded.len(),
        COINS,
        "the funding pays {COINS} coins to the wallet"
    );
    mine_tx(&[&fund]);
    wait_tip(&core, &nodes);
    wait_balance(&core, TOTAL_SATS, "12 RTM confirmed");
    lap("funded: 120 coins of 0.1 RTM, mined");

    // 2. Two-step unlock on, through Core's own setup calls.
    let setup = rt
        .block_on(core.begin_second_factor_setup())
        .unwrap_or_else(|e| panic!("begin_second_factor_setup: {e:?}"));
    let key: Zeroizing<String> = Zeroizing::new(
        setup
            .setup_key
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect(),
    );
    let secret = TotpSecret::from_base32(&key).expect("setup key is base32");
    drop(key);
    drop(setup);
    let mut last = step_at(now_secs());
    let code = SecretString::new(format!("{:06}", secret.code_at_step(last)));
    let st = rt
        .block_on(core.confirm_second_factor_setup(pw(), code))
        .unwrap_or_else(|e| panic!("confirm_second_factor_setup: {e:?}"));
    assert!(st.second_factor, "two-step unlock is on");
    // The user's start: the app opens with the password and a code.
    rt.block_on(core.lock());
    let (code, step) = fresh_code(&secret, last);
    let st = rt
        .block_on(core.unlock_with_code(pw(), Some(code)))
        .unwrap_or_else(|e| panic!("unlock_with_code: {e:?}"));
    last = step;
    assert!(st.unlocked && st.second_factor && st.ask_again, "{st:?}");
    // Five minutes later the window is shut: `set_ask_again(true, ..)`
    // closes it now (the switch stays on; no code is needed to keep it on).
    let st = rt
        .block_on(core.set_ask_again(true, pw(), None))
        .unwrap_or_else(|e| panic!("set_ask_again: {e:?}"));
    assert!(st.unlocked && st.second_factor && st.ask_again, "{st:?}");
    assert_eq!(st.spend_secs_left, None, "the window is shut");
    assert_eq!(window_left(&core), None, "the window is shut");
    lap("two-step unlock on; unlocked; window shut");

    // 3. The plan: one round, one transaction over the 120 coins.
    let p = plan(&rt, &core);
    let plan_id: PlanId =
        p.id.unwrap_or_else(|| panic!("a plan to confirm: {:?}", p.empty));
    assert_eq!(p.coins as usize, COINS, "every coin is planned: {p:?}");
    assert_eq!(p.total_in_sats, TOTAL_SATS, "{p:?}");
    assert_eq!(p.rounds.len(), 1, "one round: {p:?}");
    assert_eq!(
        (p.rounds[0].txs, p.rounds[0].inputs as usize),
        (1, COINS),
        "{p:?}"
    );
    assert_eq!(p.result_coins, 1, "{p:?}");
    assert_eq!(p.destination.display(&params), addr, "Your first address");
    assert!(
        p.total_fee_sats > 0 && p.total_fee_sats == p.rounds[0].fee_sats,
        "{p:?}"
    );
    let fee = p.total_fee_sats;
    println!(
        "  plan: {} coins, {} round(s), fee {fee} sats at {} sat/vB",
        p.coins,
        p.rounds.len(),
        p.fee_rate_sats_per_vb
    );

    // 3a. A password proof: two-step unlock wants a code; still shut.
    let r = rt.block_on(core.open_spending_window(SpendProof::Password(pw())));
    assert!(
        matches!(r, Err(CoreError::SecondFactorRequired)),
        "a password proof under two-step unlock: {}",
        err_name(&r)
    );
    assert_eq!(window_left(&core), None, "a password proof opens nothing");

    // 3b. A wrong code: refused (typed), still shut.
    let r = rt.block_on(core.open_spending_window(SpendProof::Code(wrong_code(&secret))));
    assert!(
        matches!(
            r,
            Err(CoreError::SecondFactorWrong) | Err(CoreError::ClockOff)
        ),
        "a wrong code: {}",
        err_name(&r)
    );
    println!("  wrong code: {}", err_name(&r));
    assert_eq!(window_left(&core), None, "a wrong code opens nothing");

    // 3c. Confirm with the window shut: refused, the plan kept (not
    // `UnknownDraft`), nothing signed, nothing sent.
    let pool_before = mempool(&nodes);
    let r = rt.block_on(core.confirm_consolidation_unlocked(plan_id));
    assert!(
        matches!(r, Err(CoreError::SpendingWindowClosed)),
        "confirm with the window shut: {}",
        err_name(&r)
    );
    assert!(rt.block_on(core.consolidation_status()).is_none(), "no run");
    assert!(
        rt.block_on(core.consolidation_signed_txs()).is_empty(),
        "nothing signed"
    );
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        mempool(&nodes),
        pool_before,
        "a refused confirm sends nothing"
    );
    assert_eq!(window_left(&core), None, "still shut");
    lap("window shut: password proof, wrong code and confirm all refused");

    // 4. The right code opens the window; the same plan confirms and sends.
    let (code, step) = fresh_code(&secret, last);
    let st = rt
        .block_on(core.open_spending_window(SpendProof::Code(code)))
        .unwrap_or_else(|e| panic!("open_spending_window with the right code: {e:?}"));
    last = step;
    let left = st.spend_secs_left;
    assert!(
        left.is_some_and(|s| (1..=WINDOW_SECS).contains(&s)),
        "the window is open: {left:?}"
    );
    let left = window_left(&core);
    assert!(
        left.is_some_and(|s| (1..=WINDOW_SECS).contains(&s)),
        "lock_status agrees: {left:?}"
    );
    let pool_before = mempool(&nodes);
    let run = rt
        .block_on(core.confirm_consolidation_unlocked(plan_id))
        .unwrap_or_else(|e| panic!("confirm_consolidation_unlocked with the window open: {e:?}"));
    let status = rt
        .block_on(core.consolidation_status())
        .expect("a run after the confirm");
    assert_eq!(status.progress.run, run);
    assert_eq!(status.txs.len(), 1, "one transaction: {status:?}");
    assert_eq!(status.txs[0].inputs as usize, COINS, "{status:?}");
    assert_eq!(status.txs[0].fee_sats, fee, "the fee the plan showed");
    let txid = status.txs[0].txid.to_string();
    wait_mempool(&nodes, &txid, "the consolidation");
    let pool = mempool(&nodes);
    let added: BTreeSet<&String> = pool.difference(&pool_before).collect();
    assert_eq!(
        added.len(),
        1,
        "the mempool gains exactly the consolidation: {added:?}"
    );
    assert!(added.contains(&txid));
    let tx = rpc_ok(&nodes[0], "getrawtransaction", json!([txid, true]));
    let spends: BTreeSet<(String, u64)> = tx["vin"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["txid"].as_str().unwrap().to_string(),
                i["vout"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(spends, funded, "it spends exactly the 120 funded coins");
    let vout = tx["vout"].as_array().unwrap();
    assert_eq!(vout.len(), 1, "one output: {tx}");
    assert_eq!(
        out_addr_sats(&vout[0]),
        (addr.clone(), TOTAL_SATS - fee),
        "one output to the wallet, the total minus the fee"
    );
    println!(
        "  sent {txid}: {} inputs, mempool {} tx(s)",
        spends.len(),
        pool.len()
    );
    lap("window open: confirmed and in node0's mempool");

    mine_tx(&[&txid]);
    wait_tip(&core, &nodes);
    for (t, n) in &funded {
        let out = rpc_ok(&nodes[0], "gettxout", json!([t, n]));
        assert!(out.is_null(), "funded coin {t}:{n} is spent");
    }
    let out = rpc_ok(&nodes[0], "gettxout", json!([txid, 0]));
    assert!(!out.is_null(), "the consolidated coin is unspent");
    let snap = wait_balance(&core, TOTAL_SATS - fee, "the funded total minus the fee");
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        let s = rt.block_on(core.consolidation_status()).expect("the run");
        if s.progress.end.is_some() || Instant::now() > deadline {
            break s;
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    assert_eq!(
        status.progress.end,
        Some(ConsolidationEnd::Completed),
        "the run completes: {status:?}"
    );
    let after = plan(&rt, &core);
    assert_eq!(
        after.empty,
        Some(ConsolidationEmpty::OneCoin),
        "one coin left: {after:?}"
    );
    println!(
        "  mined: balance {} sats = {TOTAL_SATS} - {fee}",
        snap.balances.confirmed_sats
    );
    lap("mined: every coin spent, one coin left, balance = total - fee");

    // 5. A lock shuts the window and drops the plan: one more coin, a
    // fresh plan, then the lock.
    let fund2 = fund_coins(&nodes, &addr, 1);
    mine_tx(&[&fund2]);
    wait_tip(&core, &nodes);
    wait_balance(
        &core,
        TOTAL_SATS - fee + COIN_SATS,
        "one more coin confirmed",
    );
    let p2 = plan(&rt, &core);
    let plan2 = p2
        .id
        .unwrap_or_else(|| panic!("a fresh plan: {:?}", p2.empty));
    assert_eq!(p2.coins, 2, "{p2:?}");
    rt.block_on(core.lock());
    let st = core.lock_status();
    assert!(!st.unlocked, "locked: {st:?}");
    assert_eq!(st.spend_secs_left, None, "the lock shut the window");
    let r = rt.block_on(core.unlock(pw()));
    assert!(
        matches!(r, Err(CoreError::SecondFactorRequired)),
        "the password alone under two-step unlock: {}",
        err_name(&r)
    );
    let st = core.lock_status();
    assert!(!st.unlocked, "still locked: {st:?}");
    assert_eq!(st.spend_secs_left, None, "still shut");
    let pool_before = mempool(&nodes);
    let r = rt.block_on(core.confirm_consolidation_unlocked(plan2));
    assert!(
        matches!(r, Err(CoreError::WalletLocked)),
        "confirm after the lock: {}",
        err_name(&r)
    );
    // A full unlock opens a new window (D1), but the plan made before the
    // lock is gone.
    let (code, _step) = fresh_code(&secret, last);
    let st = rt
        .block_on(core.unlock_with_code(pw(), Some(code)))
        .unwrap_or_else(|e| panic!("unlock_with_code: {e:?}"));
    assert!(st.unlocked, "{st:?}");
    let r = rt.block_on(core.confirm_consolidation_unlocked(plan2));
    assert!(
        matches!(r, Err(CoreError::UnknownDraft)),
        "a plan from before the lock after the next unlock: {}",
        err_name(&r)
    );
    let status = rt.block_on(core.consolidation_status()).expect("the run");
    assert_eq!(status.progress.run, run, "no new run");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(mempool(&nodes), pool_before, "nothing sent after the lock");
    lap("lock: window shut, password alone refused, old plan refused");

    driver.stop(core);
    let _ = std::fs::remove_dir_all(&base);
    lap("done");
}
