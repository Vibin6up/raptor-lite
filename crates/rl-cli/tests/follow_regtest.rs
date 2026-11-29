//! Live regtest E2E for `sync --follow` (card P4-A4-1).
//!
//! The wallet runs `sync --follow` as ONE live process: startup to
//! steady state, then the steady-state pump every 5 s (peer tip probe →
//! header sync → scan from `scanned_height + 1` → one mempool step).
//! While it follows, the harness switches to mainnet mode (no
//! InstantSend), the faucet pays the wallet, and three blocks are
//! mined. The single follow process must take the tx from `pending`
//! (a mempool step — on regtest the /16 second-relay gate is off, so
//! the two-distinct-peers rule reaches Pending; P4-A2-F3) to
//! `confirmed` (the incremental scan) and count the credit in the
//! confirmed balance — all WITHOUT a restart. The process stops cleanly
//! on `--follow-secs` (exit 0; strict `--json`: exactly one object at
//! the very end).
//!
//! Harness resolution: `$RL_REGTEST_ENV` if set (the G0 workspace gate
//! sets it after the harness smoke step), else the harness default
//! path. No env json (or a dead node) prints an `E2E-SKIP:` marker and
//! passes — bring one up with `cargo xtask regtest up`, or run under
//! G0.
//!
//! PLAN §4.3 keeps this test crate on `rl-cli`'s own deps only:
//! wallet-side observation goes through the binary from separate
//! processes against the same data dir (the wallet db is WAL-mode, so
//! the follow process may hold it open while we read), and
//! harness-side action goes through `cargo xtask regtest` verbs.
//!
//! Clock discipline (learned by the A-lane regtest suites): quorum IS
//! signing and ChainLock relay run on the *mocked* clock, and a
//! non-InstantSend-locked tx only enters a block once it is older than
//! 600 s on that clock, so mining ages it first. The harness is
//! restored to full mode before exit, as the suites before it left it.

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
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::time::{Duration, Instant};

const PASSWORD: &str = "Rv8#nTq3!wLs";
/// Faucet funding (RTM, decimal string for the `fund` verb).
const FUND_RTM: &str = "10";
/// The fund credit in sats (10 RTM).
const CREDIT_SATS: u64 = 1_000_000_000;
/// The follow window in seconds: startup + the faucet's 60 s IS poll +
/// a few pump cycles on each side of the mine. Bounded, generous.
const FOLLOW_SECS: u64 = 240;
/// Polling deadline while waiting for a status/balance to appear
/// (a missed pump cycle is 5 s; a slow startup is the long pole).
const DEADLINE_SECS: u64 = 150;
/// How long to wait for the follow process to exit once its window
/// has passed. Margin over the window end (spawn + `FOLLOW_SECS`,
/// which already covers the startup inside the process): the shutdown
/// itself is immediate once the loop ends, so this only has to absorb
/// clock skew — a tight margin races the process's shutdown.
const EXIT_DEADLINE_SECS: u64 = 120;

// ---------------------------------------------------------------------------
// harness plumbing (same schema as e2e_regtest.rs)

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

/// Advance the mocked clock on every node.
fn mocktime(secs: i64) {
    xtask_ok(&["mocktime", &secs.to_string()]);
}

/// Mine `n` blocks (the harness `mine` verb; the faucet node mines).
fn mine(n: i64) {
    xtask_ok(&["mine", &n.to_string()]);
}

// ---------------------------------------------------------------------------
// CLI plumbing

/// The built `rl-cli` binary, hermetic (no ambient data-dir/password leak).
fn cli(args: &[&str]) -> Output {
    let mut c = Command::cargo_bin("rl-cli").expect("rl-cli binary is built by cargo test");
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c.args(args);
    c.output().unwrap()
}

/// `--json` stdout is strict: exactly one object on one line.
fn json_stdout(out: &Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    serde_json::from_str(s.trim()).unwrap_or_else(|e| {
        panic!("strict --json stdout is not one JSON object: {e}\nstdout: {s:?}");
    })
}

/// The same for a raw stdout string (the follow process's file-captured
/// stream).
fn json_stdout_str(s: &str) -> Value {
    serde_json::from_str(s.trim()).unwrap_or_else(|e| {
        panic!("strict --json stdout is not one JSON object: {e}\nstdout: {s:?}");
    })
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
    json_stdout(&out)["address"]
        .as_str()
        .expect("receive json carries the address")
        .to_string()
}

/// The already-running message (rl-core `CoreError::AlreadyRunning`).
const ALREADY_RUNNING: &str = "Raptor Lite is already running with this wallet folder.";

/// P6-V04-F1 (finding 012 item 4): while `follow` holds the data folder,
/// `receive` — a write (the new address must be stored) — refuses with the
/// already-running message on stderr and exit 3, handing out no address.
fn assert_receive_refused(dir: &str) {
    let out = cli(&[
        "receive",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--json",
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(3),
        "receive while follow runs must refuse: {stderr}"
    );
    assert!(
        stderr.contains(ALREADY_RUNNING),
        "the refusal names the running copy: {stderr:?}"
    );
    assert_eq!(json_stdout(&out).get("ok"), Some(&Value::Bool(false)));
}

/// The wallet's external (receive) addresses `0..count`, derived by node0
/// from the account xpub (`rl-cli xpub` reads it without the lock) with a
/// `pkh(<xpub>/0/*)` descriptor — the BIP44 receive chain. P6-V04-F1: the
/// growth test pays addresses while `follow` holds the folder, where
/// `receive` refuses; deriving them stores nothing, so the startup watch
/// window is only what the wallet itself allocated (none).
fn derived_receive_addresses(node: &Node, dir: &str, count: usize) -> Vec<String> {
    let out = cli(&["xpub", "--data-dir", dir, "--network", "regtest", "--json"]);
    assert!(
        out.status.success(),
        "xpub failed: stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let xpub = json_stdout(&out)["xpub"]
        .as_str()
        .expect("xpub json carries the xpub")
        .to_string();
    let desc = format!("pkh({xpub}/0/*)");
    let info = rpc(node, "getdescriptorinfo", json!([desc])).expect("getdescriptorinfo");
    let checksum = info["checksum"]
        .as_str()
        .expect("getdescriptorinfo returns a checksum")
        .to_string();
    let addrs = rpc(
        node,
        "deriveaddresses",
        json!([format!("{desc}#{checksum}"), [0, count - 1]]),
    )
    .expect("deriveaddresses");
    let addrs: Vec<String> = addrs
        .as_array()
        .expect("deriveaddresses returns an array")
        .iter()
        .map(|a| a.as_str().expect("an address string").to_string())
        .collect();
    assert_eq!(addrs.len(), count, "one address per index");
    addrs
}

/// One history row for a txid, or `None` while it is not booked yet
/// (the follow process has not run a mempool/scan step covering it).
fn row_for_opt(dir: &str, txid: &str) -> Option<Value> {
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
    let rows = json_stdout(&out)["transactions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    rows.into_iter().find(|r| r["txid"].as_str() == Some(txid))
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

/// Pay `addr` directly from the faucet (the controller node) — the
/// `sendtoaddress` the `fund` verb runs, WITHOUT the verb's 60 s IS-lock
/// poll (P6-X103). In mainnet mode the lock can never come (spork 2 off),
/// so the poll only burns the full 60 s; in full mode the quorum may lock
/// the tx on its own relay and `mine` then confirms it either way (locked
/// → "confirmed", aged past 600 s → "unconfirmed 1/6"). Returns the txid.
fn faucet_send(node: &Node, addr: &str, amt_rtm: &str) -> String {
    let v = rpc(node, "sendtoaddress", json!([addr, amt_rtm]))
        .unwrap_or_else(|e| panic!("faucet send to {addr} failed: {e}"));
    v.as_str()
        .expect("sendtoaddress returns the txid")
        .to_string()
}

// ---------------------------------------------------------------------------
// the follow process

/// Start `sync --follow --follow-secs N --json` detached, capturing
/// stdout/stderr to files (drained at exit — the strict `--json` stream
/// stays empty until the final object). Hermetic: no ambient data dir
/// or vault password. Uses `CARGO_BIN_EXE_rl-cli` (the built binary, as
/// `chainlock_live.rs` does) because assert_cmd's wrapper hides
/// `Child`.
fn spawn_follow(dir: &str, endpoints: &str, secs: u64, out_path: &Path, err_path: &Path) -> Child {
    let out_f = std::fs::File::create(out_path).expect("follow stdout file");
    let err_f = std::fs::File::create(err_path).expect("follow stderr file");
    let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_rl-cli"));
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c.args([
        "sync",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--connect",
        endpoints,
        "--follow",
        "--follow-secs",
        &secs.to_string(),
        "--json",
    ]);
    c.stdin(Stdio::null())
        .stdout(Stdio::from(out_f))
        .stderr(Stdio::from(err_f));
    c.spawn().expect("spawn the follow process")
}

/// Wait for the follow process to exit: its window (`window_end`)
/// plus `EXIT_DEADLINE_SECS` of margin. The margin is anchored to the
/// window end, NOT to this call — the functional waits (fund, mine,
/// confirm, balance) can finish long before the window does, and a
/// fixed margin from here would kill the process while it is still
/// following. Returns (exit code, stdout, stderr).
fn wait_follow_exit(
    follow: &mut Child,
    dir_path: &Path,
    window_end: Instant,
) -> (i32, String, String) {
    let read_streams = |dir_path: &Path| {
        let stdout = std::fs::read_to_string(dir_path.join("follow.stdout")).unwrap_or_default();
        let stderr = std::fs::read_to_string(dir_path.join("follow.stderr")).unwrap_or_default();
        (stdout, stderr)
    };
    let deadline = window_end + Duration::from_secs(EXIT_DEADLINE_SECS);
    loop {
        if let Some(st) = follow.try_wait().expect("wait on the follow process") {
            let code = st.code().unwrap_or(-1);
            let (stdout, stderr) = read_streams(dir_path);
            // Kept for red runs: the pump's per-round failures land here
            // (a header/scan/mempool failure logs and retries next round).
            eprintln!("[follow] stderr: {}", stderr.trim_end());
            eprintln!("[follow] stdout: {}", stdout.trim_end());
            return (code, stdout, stderr);
        }
        if Instant::now() >= deadline {
            follow.kill().expect("kill the follow process");
            let _ = follow.wait();
            let (stdout, stderr) = read_streams(dir_path);
            panic!(
                "follow process did not exit within {EXIT_DEADLINE_SECS}s of its window:\nstdout: {stdout}\nstderr: {stderr}"
            );
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Poll history until the tx shows one of `want` (the follow process
/// books it on a pump cycle — at most 5 s once the fact is observable).
/// Returns the status first observed.
fn wait_row_status(dir: &str, txid: &str, want: &[&str]) -> String {
    let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);
    let mut last: String;
    loop {
        last = row_for_opt(dir, txid)
            .map(|r| r["status"].as_str().unwrap_or_default().to_string())
            .unwrap_or_else(|| "absent".into());
        if want.contains(&last.as_str()) {
            return last;
        }
        if Instant::now() >= deadline {
            panic!(
                "tx {txid} never showed one of {want:?} in history while the follow \
                 process ran (last: {last}) — the pump must book it without a restart"
            );
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Poll the confirmed balance until it carries the full fund credit.
fn wait_confirmed_credit(dir: &str) {
    let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);
    loop {
        let got = confirmed_sats(dir);
        if got >= CREDIT_SATS {
            assert_eq!(
                got, CREDIT_SATS,
                "confirmed balance is exactly the fund credit: got {got}"
            );
            return;
        }
        if Instant::now() >= deadline {
            panic!("confirmed balance never carried the credit (last: {got} sats)");
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Poll history until EVERY txid of one paid block shows "confirmed"
/// (IS-locked — the lock is the proof) or "unconfirmed 1/6" (PoW-
/// confirmed in the block that just mined — P6-BADGE-2 words). P6-X103:
/// one shared wait per block of GROWTH_PER_BLOCK instead of serial
/// per-payment waits — all payments of a block land in the SAME block,
/// so the same pump round books them together (poll at 2 s; the pump
/// runs every 5 s). `first_idx` is the block's first address index.
fn wait_block_booked(dir: &str, block: &[String], first_idx: usize) {
    let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);
    loop {
        let out = cli(&[
            "history",
            "--data-dir",
            dir,
            "--network",
            "regtest",
            "--limit",
            "100",
            "--json",
        ]);
        assert!(
            out.status.success(),
            "history failed: stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows = json_stdout(&out)["transactions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let status: std::collections::HashMap<&str, String> = rows
            .iter()
            .filter_map(|r| {
                r["txid"]
                    .as_str()
                    .map(|t| (t, r["status"].as_str().unwrap_or_default().to_string()))
            })
            .collect();
        let missing: Vec<(usize, String)> = block
            .iter()
            .enumerate()
            .filter(|(k, _)| {
                !matches!(
                    status.get(block[*k].as_str()).map(|s| s.as_str()),
                    Some("confirmed") | Some("unconfirmed 1/6")
                )
            })
            .map(|(k, txid)| {
                (
                    first_idx + k,
                    status
                        .get(txid.as_str())
                        .cloned()
                        .unwrap_or_else(|| "absent".into()),
                )
            })
            .collect();
        if missing.is_empty() {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "block of payments starting at addr idx {first_idx}: not all booked \
                 while the follow process ran (missing: {missing:?}) — every payment, \
                 including the ones past the startup window, must be seen without a \
                 restart"
            );
        }
        std::thread::sleep(Duration::from_millis(2000));
    }
}

// ---------------------------------------------------------------------------
// entry

/// One live follow against the harness: startup → steady state → the
/// 5-s pump; while it follows, fund (mainnet mode ⇒ pending) and mine 3;
/// the SAME process takes the tx pending → confirmed and updates the
/// confirmed balance; the window ends in a clean exit (0) with the one
/// strict `--json` object at the very end.
#[test]
fn follow_regtest() {
    if !env_json_path().is_file() {
        early_return!("E2E-SKIP: follow_regtest: no harness");
        return;
    }
    let (nodes, _mocktime) = match load_env() {
        Ok(v) => v,
        Err(e) => {
            early_return!("E2E-SKIP: follow_regtest: no harness ({e})");
            return;
        }
    };
    // Liveness: node0 must answer. A stale env json is a skip, not a fail
    // (the G0 gate's harness smoke fails closed first anyway).
    if rpc(&nodes[0], "getblockcount", json!([])).is_err() {
        early_return!("E2E-SKIP: follow_regtest: node0 does not answer");
        return;
    }

    // Three smartnode P2P ports feed `--connect` (same mesh as e2e).
    let endpoints: Vec<String> = nodes
        .iter()
        .filter(|n| n.role == "smartnode")
        .take(3)
        .map(|n| format!("127.0.0.1:{}", n.p2p_port))
        .collect();
    assert_eq!(endpoints.len(), 3, "the harness has five nodes: {nodes:?}");
    let endpoints = endpoints.join(",");

    // Fresh wallet data dir for this run (temp dirs are ours alone).
    let dir_path = std::env::temp_dir().join(format!("rl-follow-regtest-{}", std::process::id()));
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

    // Mainnet mode: no InstantSend — the faucet tx goes PENDING in the
    // node mempool, then Confirmed once mined (not Instant→Final).
    xtask_ok(&["mode", "mainnet"]);
    let addr = receive(dir);

    // Start the follow process BEFORE funding: its startup runs inside
    // it, and the 5-s pump begins the moment steady state lands. The
    // faucet tx is in the node mempool almost immediately (the fund
    // verb's 60 s wait only polls for an IS lock mainnet mode never
    // grants), so a few pump cycles later the running process books it
    // pending — no restart in between.
    let out_path = dir_path.join("follow.stdout");
    let err_path = dir_path.join("follow.stderr");
    // Anchor for the exit wait: the window runs `FOLLOW_SECS` from this
    // moment (startup inside the process is extra, covered by
    // EXIT_DEADLINE_SECS' margin over `window_end`).
    let follow_started = Instant::now();
    let mut follow = spawn_follow(dir, &endpoints, FOLLOW_SECS, &out_path, &err_path);

    let fund_out = xtask_ok(&["fund", &addr, FUND_RTM]);
    let (txid, locked) = parse_fund(&fund_out);
    assert!(!locked, "mainnet mode must not IS-lock: {fund_out}");

    // 1) The running process sees the tx in a pre-mine state (a mempool
    //    step). Mainnet mode: no InstantSend — the tx sits in the node
    //    mempool. On regtest the /16 second-relay gate is off (P4-A2-F3:
    //    a local harness is ONE /16, so the chain params run the legacy
    //    two-distinct-peers rule), and two relays reach Pending.
    let pre_mine = wait_row_status(dir, &txid, &["unconfirmed 0/6"]);
    println!("follow: pre-mine state observed: {pre_mine}");
    // P6-V04-F1 (finding 012 item 4): the running follow holds the data
    // folder. The read-only `history` (above) and `balance` (below) answer
    // beside it; `receive`, a write, refuses — so the address was taken
    // before `follow` started.
    assert_receive_refused(dir);
    assert!(
        follow
            .try_wait()
            .expect("wait on the follow process")
            .is_none(),
        "the follow process must still be running once the tx is booked"
    );

    // 2) Age the tx past the 600 s non-IS rule and confirm it: the first
    //    block carries it, two more give it confirmations. The SAME
    //    process (still running) must scan the new blocks from
    //    `scanned_height + 1` and book it mined (P6-BADGE-2: three
    //    confirmations read "unconfirmed 3/6" — under six).
    mocktime(700);
    mine(3);
    let post_mine = wait_row_status(dir, &txid, &["unconfirmed 3/6"]);
    assert_eq!(
        post_mine, "unconfirmed 3/6",
        "the tx must be mined (3 of 6 blocks) after the mine"
    );

    // 3) The confirmed balance carries the credit (the ledger applied
    //    the scan events through the same on_event path as startup).
    wait_confirmed_credit(dir);
    assert!(
        follow
            .try_wait()
            .expect("wait on the follow process")
            .is_none(),
        "the follow process must still be running once the tx is confirmed"
    );

    // 4) The window ends: clean exit 0, strict --json = one object.
    let (code, stdout, stderr) = wait_follow_exit(
        &mut follow,
        &dir_path,
        follow_started + Duration::from_secs(FOLLOW_SECS),
    );
    assert_eq!(
        code, 0,
        "follow must exit 0 when --follow-secs elapses:\nstderr: {stderr}"
    );
    let v = json_stdout_str(&stdout);
    assert_eq!(
        v.get("synced"),
        Some(&Value::Bool(true)),
        "the final sync object must be synced: {v}"
    );

    // Leave the harness as found: full mode, a fresh chainlocked block.
    xtask_ok(&["mode", "full"]);
    mocktime(60);
    mine(1);
    println!(
        "follow green: {pre_mine} → confirmed, confirmed balance {CREDIT_SATS} sats, clean stop (no restart)"
    );
}

// ---------------------------------------------------------------------------
// P4F-13 (Fable F017): the steady-state pump grows the watch set
// ---------------------------------------------------------------------------

/// Payments in the growth test: 60 fresh receive addresses — 10 more
/// than the wallet's startup gap window (gap 50: indices 0..50 are
/// watched at startup). Indices 50..59 are past the window and are
/// seen only if the pump GROWS the watch set as payments mark
/// addresses used (a used index `i` extends the window to `i + 50`),
/// hands the grown set to the scan side (`extend_watch`) and re-scans
/// the round's range (F017). The pre-fix pump kept the startup window
/// forever: those payments would never be seen without a restart.
const GROWTH_PAYMENTS: usize = 60;
/// Payments mined per block (P6-X103): several per block keeps the same
/// property — every index ≥ 50 is only inside the window AFTER an
/// earlier payment's growth (window edge after index i: i + 50 ≫ the
/// 15 payments of its own block) — while cutting the one-block-at-a-time
/// mine+wait loop to 4 blocks. Far below the 50-index gap.
const GROWTH_PER_BLOCK: usize = 15;
/// Per-payment funding for the growth test (RTM). P6-X103: one fifth of
/// the base test's 10 — the amount scales the top-up, not the property
/// (window growth is amount-independent). 60 × 2 + 50 margin = 170 RTM
/// fits a fresh harness (the faucet starts ~280 RTM, ~238 spendable);
/// 10 RTM would force a 100-block PoW top-up on every fresh env.
const GROWTH_FUND_RTM: &str = "2";
/// The credit per growth payment in sats (2 RTM).
const GROWTH_CREDIT_SATS: u64 = 200_000_000;
/// The follow window is generous on purpose: the fund+mine+confirm
/// loop is the long pole and must not outlive the window; the process
/// is killed at the end (a clean stop on window end is the base
/// test's job, not this one's).
const GROWTH_FOLLOW_SECS: u64 = 2400;

/// The faucet's spendable balance in RTM (the controller node), or 0.0
/// when it cannot be read (a dead node reads as "cannot afford" → the
/// top-up loop mines; a truly dead harness was liveness-checked above).
fn faucet_rtm(nodes: &[Node]) -> f64 {
    let v = match rpc(&nodes[0], "getbalance", json!([])) {
        Ok(v) => v,
        Err(_) => return 0.0,
    };
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        .unwrap_or(0.0)
}

/// P4F-13 card test (Fable F017): start follow mode, then pay 60 fresh
/// addresses past the gap in blocks of GROWTH_PER_BLOCK — each block
/// funded, aged, mined, and waited on (P6-X103; one block at a time
/// made the 60 × (fund+mine+wait) loop the binary's long pole). The
/// addresses are derived from the wallet's xpub before `follow` starts
/// (P6-V04-F1: `receive` refuses while `follow` holds the folder —
/// checked here too). Every payment is seen by the SAME running
/// process: the pump marks each paid own address used, grows the
/// wallet's gap window, hands the grown set to the scan side and
/// re-scans the round's range until the window stops growing — so
/// indices 50..59, outside the startup window, are covered once the
/// window grows.
#[test]
fn follow_watch_growth_regtest() {
    if !env_json_path().is_file() {
        early_return!("E2E-SKIP: follow_watch_growth_regtest: no harness");
        return;
    }
    let (nodes, _mocktime) = match load_env() {
        Ok(v) => v,
        Err(e) => {
            early_return!("E2E-SKIP: follow_watch_growth_regtest: no harness ({e})");
            return;
        }
    };
    // Liveness (same as the base test): a stale env json is a skip.
    if rpc(&nodes[0], "getblockcount", json!([])).is_err() {
        early_return!("E2E-SKIP: follow_watch_growth_regtest: node0 does not answer");
        return;
    }

    // Three smartnode P2P ports feed `--connect` (same mesh as the base
    // test).
    let endpoints: Vec<String> = nodes
        .iter()
        .filter(|n| n.role == "smartnode")
        .take(3)
        .map(|n| format!("127.0.0.1:{}", n.p2p_port))
        .collect();
    assert_eq!(endpoints.len(), 3, "the harness has five nodes: {nodes:?}");
    let endpoints = endpoints.join(",");

    // 60 payments × 2 RTM: make sure the faucet can afford them (a
    // warm env may have handed most of its coins to earlier suites —
    // top it up with PoW rather than failing).
    let need = GROWTH_PAYMENTS as f64 * GROWTH_FUND_RTM.parse::<f64>().unwrap() + 50.0;
    let mut chunks = 0usize;
    while faucet_rtm(&nodes) < need && chunks < 20 {
        xtask_ok(&["mine", "50"]);
        chunks += 1;
    }
    if faucet_rtm(&nodes) < need {
        early_return!(
            "E2E-SKIP: follow_watch_growth_regtest: faucet cannot afford {need} RTM after {chunks} top-up chunks"
        );
        return;
    }

    // Fresh wallet data dir for this run (temp dirs are ours alone).
    let dir_path = std::env::temp_dir().join(format!("rl-follow-grow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let dir = dir_path.to_str().unwrap();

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

    // Regtest/full mode (the harness default) is kept: the faucet tx is
    // InstantSend-locked within a few seconds, so `fund` returns fast —
    // no mainnet-mode switch (the base test's pending→confirmed concern
    // does not apply to the growth property).
    // The 60 receive addresses (indices 0..59), derived from the xpub —
    // P6-V04-F1: `receive` refuses while `follow` holds the folder, and
    // deriving stores nothing, so the wallet allocates no address at all:
    // its startup gap window is exactly 0..49.
    let addrs = derived_receive_addresses(&nodes[0], dir, GROWTH_PAYMENTS);
    let distinct: std::collections::HashSet<&String> = addrs.iter().collect();
    assert_eq!(distinct.len(), GROWTH_PAYMENTS, "60 distinct addresses");

    // Start the follow process BEFORE the first payment: its startup
    // scan runs inside it, then the 5-s pump (peer tip probe → header
    // sync → scan from `scanned_height + 1` → mempool step).
    let out_path = dir_path.join("grow.stdout");
    let err_path = dir_path.join("grow.stderr");
    let mut follow = spawn_follow(dir, &endpoints, GROWTH_FOLLOW_SECS, &out_path, &err_path);

    // Paid in blocks of GROWTH_PER_BLOCK, in derivation order. Indices
    // 0..49 sit inside the startup gap window (50); 50..59 are past it
    // and only become watched once payments mark earlier addresses used
    // and the window grows during the pump. Each block: pay all its
    // addresses (direct faucet sends — P6-X103 skips the `fund` verb's
    // 60 s IS poll; in full mode the quorum may still lock some of the
    // txs on relay, and Core confirms either way: locked → "confirmed",
    // aged past 600 s → "unconfirmed 1/6"), age the block's txs with
    // ONE mocktime bump, mine ONE block carrying all of them, and wait
    // for the SAME running process to book every payment — no restart
    // in between.
    let mut txids: Vec<String> = Vec::new();
    for chunk_start in (0..GROWTH_PAYMENTS).step_by(GROWTH_PER_BLOCK) {
        let block_txids: Vec<String> = addrs[chunk_start..chunk_start + GROWTH_PER_BLOCK]
            .iter()
            .map(|addr| faucet_send(&nodes[0], addr, GROWTH_FUND_RTM))
            .collect();
        // Ages every tx in the block past IsTxSafeForMining's 600 s
        // non-IS rule (the same idiom as the base test's `mocktime(700)`
        // and the harness mine-tx verb's 601 s bump): a tx the quorum
        // locked is already safe; the rest are now 700 s old on the
        // mock clock, so the single block below carries all of them.
        mocktime(700);
        mine(1);
        wait_block_booked(dir, &block_txids, chunk_start);
        for (k, txid) in block_txids.iter().enumerate() {
            let i = chunk_start + k;
            txids.push(txid.clone());
            println!(
                "growth: payment {}/{} confirmed (addr idx {i})",
                i + 1,
                GROWTH_PAYMENTS
            );
        }
        if chunk_start == 0 {
            // The follow process has booked payments, so it holds the
            // folder: `receive` (a write) refuses beside it.
            assert_receive_refused(dir);
        }
    }

    // Every payment is booked: 60 distinct mined rows ("confirmed" past
    // six blocks / an IS lock, "unconfirmed n/6" under — P6-BADGE-2 words;
    // the property is that the payment is MINED, not which count it shows).
    let out = cli(&[
        "history",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--limit",
        "100",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "history failed: stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows = json_stdout(&out)["transactions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let booked_txids: std::collections::HashSet<&str> = rows
        .iter()
        .filter(|r| {
            let st = r["status"].as_str().unwrap_or_default();
            st == "confirmed" || st.starts_with("unconfirmed ")
        })
        .filter_map(|r| r["txid"].as_str())
        .collect();
    assert_eq!(
        booked_txids.len(),
        GROWTH_PAYMENTS,
        "history must carry all {GROWTH_PAYMENTS} payments as mined"
    );
    assert!(
        txids.iter().all(|t| booked_txids.contains(t.as_str())),
        "every funded txid must be booked (mined)"
    );

    // The confirmed balance carries the full credit.
    let target = GROWTH_PAYMENTS as u64 * GROWTH_CREDIT_SATS;
    let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);
    loop {
        let got = confirmed_sats(dir);
        if got >= target {
            assert_eq!(
                got, target,
                "confirmed balance is exactly 60 × the fund credit: got {got}"
            );
            break;
        }
        if Instant::now() >= deadline {
            panic!("confirmed balance never reached {target} sats (last: {got})");
        }
        std::thread::sleep(Duration::from_secs(5));
    }

    // The growth window (2400 s) never ends during the loop: kill the
    // follow process now — its work is proven by the ledger above.
    follow.kill().expect("kill the follow process");
    let _ = follow.wait();

    // Leave the harness as found: a fresh chainlocked block.
    mocktime(60);
    mine(1);
    println!(
        "follow growth green: {GROWTH_PAYMENTS} payments seen by one running process (the window grew past the gap)"
    );
}
