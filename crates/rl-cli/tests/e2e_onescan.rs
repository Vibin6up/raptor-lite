//! Live regtest end-to-end proof of the P6-X69 rule — "one initial scan, then
//! only new blocks" — driven through the `rl-cli` binary against the live
//! harness (card P6-X69d; design X69-DESIGN.md §5 T10 and §7 measurements).
//!
//! Scenario (one shared chain, sequential phases):
//!  1. Node-side history first (no wallet): at least 210 × 1 RTM to the import
//!     address, in batches of 10, each batch mined by the harness `mine-tx` verb
//!     (which carries every tx past the miner's 600 s IS-lock grace window),
//!     plus 200 noise blocks, then a `settle` that chainlocks the tip. Funding
//!     is idempotent: on a reused harness chain only the shortfall to the
//!     210-RTM target is funded, and the expected balance is read back from the
//!     chain afterwards.
//!  2. Wallet: `create` + `import` of a pinned test WIF (one-shot import stores
//!     the key; `sync` drives the scan).
//!  3. Run 1 — start `sync`, SIGINT while scanning: exit under 5 s.
//!  4. Run 2 — resume; SIGINT while the re-check runs: exit under 5 s.
//!  5. Run 3 — resume to `scan: settled at H`: exit 0, balance exactly equals
//!     what was funded, and the re-check resumes from its cursor (block > 1).
//!  6. Lock/unlock (`receive --password`, then `sync --timeout 60s`): zero
//!     history-scan lines, balance unchanged.
//!  7. Self-send 50 RTM to the same key (change returns): the balance drops
//!     by exactly the booked fee.
//!  8. After settling, mine 10 more blocks + one 5 RTM receive, settle the tip,
//!     and restart: the sync catches up only new blocks (zero history lines),
//!     settles again, and books the receive exactly.
//!  9. A many-input `sweep` (no change) on a separate MIXED wallet — the
//!     pinned regtest HD account plus the pinned imported key (the same
//!     uncompressed WIF the main leg imports; the only capture key without an
//!     `hdkeypath=`, so `restore` ingests it as an imported coin). It shares
//!     the main leg's address, so the sweep consolidates every funded coin at
//!     that address into one fresh HD index (v0 `sweep` sweeps only imported
//!     coins into the HD account, PLAN §6.1): the balance drops by exactly the
//!     booked fee. It runs last so sweeping the shared address cannot move
//!     the run-8 balance leg 8 just asserted.
//!
//! Measurement lines (greppable, one per line — the owner compares these on his
//! rc.2 re-run): `X69D <name>=<value>`.
//!
//! Waits are on conditions with bounded timeouts — no fixed sleeps for pacing.
//!
//! Harness resolution is the same as `e2e_regtest`: `$RL_REGTEST_ENV` or the
//! default path; no env json (or stopped node) → `E2E-SKIP:` marker + pass.
//!
//! Red on the pre-X69 commit (first parent of the X69 merge): the `scan:
//! checking for spent coins …` / `scan: settled at …` lines do not exist, the
//! startup rollback re-passes the tail of the chain (>1 `main pass done` in a
//! run), and no run ever reaches a settled state — the run-2 wait fails.
//!
//! The e2e files run in alphabetical order in one gate; this file leaves the
//! harness in FULL mode with a chainlocked tip for the files after it.

#![allow(clippy::expect_used, clippy::unwrap_used)]

macro_rules! early_return {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const PASSWORD: &str = "Kp4!zW9#mQ2x";

/// Pinned test key, same as e2e_regtest scenario 6 (the 0x43 × 32 key whose
/// regtest forms are pinned by rl-primitives `imported::tests` and whose
/// mainnet form lives in test-vectors/dumpwallet/legacy_wif.txt).
const IMPORT_WIF: &str = "926YJLcfX4bErvTz4TJSZspq4G6umdKc6WnV2W8866KsQGgTj8n";
const IMPORT_ADDR: &str = "yWqxMEQoxxeQUUpm2UiDuepa8XKNskzutx";

const FUND_RTM: f64 = 1.0;
const FUND_SATS: u64 = 100_000_000;
const N_FUNDS: usize = 210;
const FUND_BATCH: usize = 10;
const NOISE_BLOCKS: i64 = 200;

/// Quit-mid-scan must converge in under 5 s (X69 T10).
const QUIT_BOUND: Duration = Duration::from_secs(5);

fn repo_root() -> std::path::PathBuf {
    // This file lives in `crates/rl-cli/tests/` — same resolution as e2e_regtest.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn env_json_path() -> std::path::PathBuf {
    match std::env::var("RL_REGTEST_ENV") {
        Ok(p) if !p.is_empty() => std::path::PathBuf::from(p),
        _ => repo_root()
            .join("tools")
            .join("regtest")
            .join("regtest-env.json"),
    }
}

#[derive(Debug, Clone)]
struct Node {
    idx: usize,
    role: String,
    p2p_port: u16,
    rpc_port: u16,
    rpc_user: String,
    rpc_password: String,
}

fn load_env() -> Result<(Vec<Node>, i64), String> {
    let text = std::fs::read_to_string(env_json_path()).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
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
    let mocktime = v["mocktime"].as_i64().unwrap_or(0);
    Ok((nodes, mocktime))
}

/// Path to the built `rl-cli` binary (the test exe sits in `<profile>/deps/`).
fn rl_cli_path() -> std::path::PathBuf {
    std::env::current_exe()
        .expect("current exe")
        .parent()
        .expect("deps dir")
        .parent()
        .expect("profile dir")
        .join("rl-cli")
}

fn rpc(node: &Node, method: &str, params: Value) -> Result<Value, String> {
    let body = serde_json::to_string(&json!({
        "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
    }))
    .expect("rpc body");
    let out = std::process::Command::new("curl")
        .args([
            "-s",
            "-S",
            "--max-time",
            "60",
            "-u",
            &format!("{}:{}", node.rpc_user, node.rpc_password),
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-d",
            &body,
            &format!("http://127.0.0.1:{}", node.rpc_port),
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        return Err(err.to_string());
    }
    Ok(v["result"].clone())
}

fn xtask(args: &[&str]) -> std::process::Output {
    std::process::Command::new("cargo")
        .args(["xtask"])
        .args(args)
        .output()
        .unwrap()
}

fn xtask_ok(args: &[&str]) {
    let o = xtask(args);
    assert!(
        o.status.success(),
        "xtask {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
}

/// Mine `n` blocks (the harness `mine` verb; the faucet node mines).
/// Chunked at 2 blocks per call: one `generatetoaddress` for many blocks
/// exceeds the harness client's RPC timeout (10 s/block budget) on a loaded
/// host, while each small chunk stays inside its own timeout.
fn mine(n: i64) {
    let mut left = n;
    while left > 0 {
        let step = left.min(2);
        xtask_ok(&["regtest", "mine", &step.to_string()]);
        left -= step;
    }
}

/// Mine the given txs: each is carried past the miner's 600 s IS-lock grace
/// window (IS-lock wait, then the 3 s / 601 s age paths), then whole-mesh
/// convergence is waited on. The verb dies when a tx is not mined, so this
/// also confirms the txs.
fn mine_tx(txids: &[&str]) {
    let verb: Vec<&str> = std::iter::once("regtest")
        .chain(std::iter::once("mine-tx"))
        .chain(txids.iter().copied())
        .collect();
    let o = xtask(&verb);
    assert!(
        o.status.success(),
        "xtask {verb:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    println!("  [mine-tx] {}", String::from_utf8_lossy(&o.stdout).trim());
}

/// Settle the harness: bring its ChainLock up to the tip (the `settle` verb
/// advances the mocked clock + mines a batch until the tip is chainlocked; a
/// no-op when it already is).
fn settle() {
    xtask_ok(&["regtest", "settle"]);
}

fn tip_height(node: &Node) -> i64 {
    rpc(node, "getblockcount", json!([]))
        .expect("getblockcount")
        .as_i64()
        .expect("height")
}

/// How many sats the chain already owes `addr` — a `scantxoutset` over the
/// whole UTXO set (works for addresses outside the node's wallet, unlike
/// `getreceivedbyaddress`, which rejects them here). Lets the test be
/// idempotent on a reused (warm) harness chain: the runner keeps the chain
/// across back-to-back runs, and every run would otherwise fund the same
/// pinned address again.
fn addr_balance_sats(node: &Node, addr: &str) -> u64 {
    let v = rpc(
        node,
        "scantxoutset",
        json!(["start", [format!("addr({addr})")]]),
    )
    .expect("scantxoutset");
    let mut sats: u64 = 0;
    if let Some(unspents) = v["unspents"].as_array() {
        for u in unspents {
            if let Some(a) = u["amount"].as_f64() {
                sats += (a * 1e8) as u64;
            }
        }
    }
    sats
}

/// One hermetic rl-cli call; the caller decides how to treat the exit code.
fn cli(args: &[&str]) -> std::process::Output {
    let mut c = std::process::Command::new(rl_cli_path());
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c.env_remove("RL_2FA_CODE");
    c.args(args);
    c.output().expect("run rl-cli")
}

fn json_stdout(out: &std::process::Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout);
    // The output can be several JSON objects (an event stream then the final
    // state object) — take the last one.
    let docs: Vec<Value> = s
        .lines()
        .filter_map(|line| {
            let line = line.trim().trim_end_matches(',');
            if line.starts_with('{') {
                serde_json::from_str::<Value>(line).ok()
            } else {
                None
            }
        })
        .collect();
    docs.into_iter()
        .next_back()
        .expect("a json object on stdout")
}

/// `balance --json` confirmed sats. Read-only, so it can run beside a live sync.
fn balance_sats(dir: &str) -> u64 {
    let out = cli(&[
        "balance",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "balance failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    json_stdout(&out)["confirmed_sats"]
        .as_u64()
        .expect("balance json carries confirmed_sats")
}

fn tail(lines: &[String], n: usize) -> String {
    lines
        .iter()
        .rev()
        .take(n)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n")
}

/// X69's stderr observables (added by P6-X69 in rl-core spv.rs):
/// `scan: main pass done at H`, `scan: checking for spent coins A..B (N coins)`,
/// `scan: check resumed at C`, `scan: settled at H`.
#[derive(Default)]
struct ScanLines {
    pass_done: Vec<u64>,
    recheck_start: Vec<(u64, u64)>,
    recheck_resumed: Vec<u64>,
    settled: Vec<u64>,
}

impl ScanLines {
    fn from_stderr(lines: &[String]) -> Self {
        let mut s = Self::default();
        for l in lines {
            if let Some(v) = l
                .strip_prefix("scan: main pass done at ")
                .and_then(|h| h.trim().parse::<u64>().ok())
            {
                s.pass_done.push(v);
            } else if let Some(rest) = l.strip_prefix("scan: checking for spent coins ") {
                let end = rest.find(' ').unwrap_or(rest.len());
                let mut rng = rest[..end].splitn(2, "..");
                let a = rng.next().and_then(|x| x.parse::<u64>().ok());
                let b = rng.next().and_then(|x| x.parse::<u64>().ok());
                if let (Some(a), Some(b)) = (a, b) {
                    s.recheck_start.push((a, b));
                }
            } else if let Some(v) = l
                .strip_prefix("scan: check resumed at ")
                .and_then(|h| h.trim().parse::<u64>().ok())
            {
                s.recheck_resumed.push(v);
            } else if let Some(v) = l
                .strip_prefix("scan: settled at ")
                .and_then(|h| h.trim().parse::<u64>().ok())
            {
                s.settled.push(v);
            }
        }
        s
    }

    /// History-scan work below `marker`: a pass/progress/re-check line at or
    /// above the marker is the zero-range pass every cold start emits, not
    /// history work. A settled restart or a lock/unlock cycle must owe none.
    fn history_scan_below(&self, marker: u64) -> usize {
        self.pass_done.iter().filter(|h| **h < marker).count()
            + self
                .recheck_start
                .iter()
                .filter(|(a, _)| *a < marker)
                .count()
            + self.recheck_resumed.iter().filter(|h| **h < marker).count()
    }
}

/// Heights from the runtime progress line `sync: scanning H/T peers N …`.
fn scanning_heights(lines: &[String]) -> Vec<u64> {
    lines
        .iter()
        .filter_map(|l| {
            let i = l.find("scanning ")?;
            let rest = &l[i + "scanning ".len()..];
            let end = rest.find(' ').unwrap_or(rest.len());
            let mut parts = rest[..end].splitn(2, '/');
            let h: u64 = parts.next()?.parse().ok()?;
            let _t: u64 = parts.next()?.parse().ok()?;
            Some(h)
        })
        .collect()
}

/// A long-running `rl-cli sync` with piped stdio read line-by-line, so the test
/// can wait on conditions, send SIGINT mid-flight, and time the quit.
struct SyncRun {
    child: std::process::Child,
    stdout_lines: Arc<std::sync::Mutex<Vec<String>>>,
    stderr_lines: Arc<std::sync::Mutex<Vec<String>>>,
    peak_rss_kb: Arc<AtomicU64>,
    exit_code: Option<i32>,
}

impl SyncRun {
    fn spawn(dir: &str, endpoints: &str, timeout: Option<u64>) -> Self {
        let mut args: Vec<String> = vec![
            "sync".into(),
            "--data-dir".into(),
            dir.into(),
            "--network".into(),
            "regtest".into(),
            "--connect".into(),
            endpoints.into(),
        ];
        if let Some(t) = timeout {
            args.push("--timeout".into());
            args.push(format!("{t}s"));
        }
        // A test run started as a background job inherits an ignored SIGINT,
        // and `sync` keeps it ignored: the quit below would do nothing.
        // `env` execs, so the child's pid is still rl-cli's own.
        let mut c = std::process::Command::new("env");
        c.arg("--default-signal=INT").arg(rl_cli_path());
        c.env_remove("RL_DATA_DIR");
        c.env_remove("RL_VAULT_PASSWORD");
        c.env_remove("RL_2FA_CODE");
        c.args(&args);
        c.stdout(Stdio::piped());
        c.stderr(Stdio::piped());
        let mut child = c.spawn().expect("spawn rl-cli sync");
        let so = child.stdout.take().expect("stdout pipe");
        let se = child.stderr.take().expect("stderr pipe");

        let stdout_lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stderr_lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (sl, el) = (Arc::clone(&stdout_lines), Arc::clone(&stderr_lines));
        std::thread::spawn(move || {
            for l in BufReader::new(so).lines().map_while(Result::ok) {
                sl.lock().unwrap().push(l);
            }
        });
        std::thread::spawn(move || {
            for l in BufReader::new(se).lines().map_while(Result::ok) {
                el.lock().unwrap().push(l);
            }
        });

        // Peak memory (VmHWM) of the sync process, sampled while it is alive.
        let peak = Arc::new(AtomicU64::new(0));
        let (pk, pid) = (Arc::clone(&peak), child.id());
        std::thread::spawn(move || {
            while let Ok(txt) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
                for l in txt.lines() {
                    if let Some(v) = l.strip_prefix("VmHWM:") {
                        let kb: u64 = v
                            .split_whitespace()
                            .next()
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        let cur = pk.load(Ordering::Relaxed);
                        if kb > cur {
                            pk.store(kb, Ordering::Relaxed);
                        }
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        });

        Self {
            child,
            stdout_lines,
            stderr_lines,
            peak_rss_kb: peak,
            exit_code: None,
        }
    }

    fn snapshot(&self) -> (Vec<String>, Vec<String>) {
        (
            self.stdout_lines.lock().unwrap().clone(),
            self.stderr_lines.lock().unwrap().clone(),
        )
    }

    /// `Some(code)` when the child has exited, `None` while it still runs.
    /// Idempotent: the status is reaped once and remembered, so a caller that
    /// polls after another (e.g. `wait_until` drains the exit before the run-2
    /// quit logic reads it) still sees the same code.
    fn poll_exit(&mut self) -> Option<i32> {
        if let Some(c) = self.exit_code {
            return Some(c);
        }
        match self.child.try_wait() {
            Ok(Some(st)) => {
                let c = st.code().unwrap_or(-1);
                self.exit_code = Some(c);
                Some(c)
            }
            Ok(None) => None,
            Err(_) => {
                self.exit_code = Some(-1);
                Some(-1)
            }
        }
    }

    /// Poll until the scan activity goes quiet: the number of `scan:`/`live
    /// scan:` lines stops growing for `quiet`. Budget-bounded.
    fn wait_scan_quiet(&mut self, budget: Duration, quiet: Duration) -> bool {
        let t0 = Instant::now();
        let mut last_count: Option<usize> = None;
        let mut still_quiet = Instant::now();
        loop {
            let (_, err) = self.snapshot();
            let count = err
                .iter()
                .filter(|l| l.starts_with("scan:") || l.starts_with("live scan:"))
                .count();
            if Some(count) != last_count {
                last_count = Some(count);
                still_quiet = Instant::now();
            }
            if still_quiet.elapsed() >= quiet && t0.elapsed() >= quiet {
                return true;
            }
            if self.poll_exit().is_some() {
                return true;
            }
            if t0.elapsed() >= budget {
                return false;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// Poll until `pred` holds over the current lines, the child exits, or the
    /// budget runs out.
    fn wait_until(
        &mut self,
        budget: Duration,
        pred: impl Fn(&[String], &[String]) -> bool,
    ) -> bool {
        let t0 = Instant::now();
        loop {
            let (out, err) = self.snapshot();
            if pred(&out, &err) {
                return true;
            }
            if self.poll_exit().is_some() {
                // Drain whatever the reader threads still have in flight: two
                // consecutive unchanged snapshots means the pipes are closed.
                let mut last = self.snapshot();
                for _ in 0..20 {
                    std::thread::sleep(Duration::from_millis(100));
                    let cur = self.snapshot();
                    if cur == last {
                        return pred(&cur.0, &cur.1);
                    }
                    last = cur;
                }
                let (o2, e2) = self.snapshot();
                return pred(&o2, &e2);
            }
            if t0.elapsed() >= budget {
                return false;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// SIGINT, then wait for the process to exit. Returns the time to exit, or
    /// None if it had to be SIGKILLed.
    fn quit_sigint(&mut self, hard_budget: Duration) -> Option<Duration> {
        let ok = std::process::Command::new("kill")
            .args(["-INT", &self.child.id().to_string()])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(
            ok,
            "kill -INT {} failed (the sync process must be signallable)",
            self.child.id()
        );
        let t0 = Instant::now();
        loop {
            if self.poll_exit().is_some() {
                return Some(t0.elapsed());
            }
            if t0.elapsed() >= hard_budget {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait_exit(&mut self, budget: Duration) -> Option<i32> {
        let t0 = Instant::now();
        loop {
            if let Some(c) = self.poll_exit() {
                return Some(c);
            }
            if t0.elapsed() >= budget {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn peak_rss_mb(&self) -> u64 {
        self.peak_rss_kb.load(Ordering::Relaxed) / 1024
    }
}

/// Wait for the scan to visibly advance (two different progress heights) or for
/// an X69 phase line; returns a label for the abort point.
fn wait_for_abort_trigger(run: &mut SyncRun, budget: Duration) -> String {
    let hit = run.wait_until(budget, |out, err| {
        let s = ScanLines::from_stderr(err);
        if !s.settled.is_empty() || !s.recheck_start.is_empty() || !s.pass_done.is_empty() {
            return true;
        }
        let h = scanning_heights(out);
        h.windows(2).any(|w| w[1] > w[0])
    });
    if !hit {
        let (_, err) = run.snapshot();
        panic!(
            "run never entered a scan within {budget:?}; last stderr:\n{}",
            tail(&err, 20)
        );
    }
    let (_, err) = run.snapshot();
    let s = ScanLines::from_stderr(&err);
    if !s.settled.is_empty() {
        "settled-too-fast".into()
    } else if !s.recheck_start.is_empty() {
        "mid-recheck".into()
    } else if !s.pass_done.is_empty() {
        "post-pass".into()
    } else {
        "mid-main-pass".into()
    }
}

/// Fund `n` × 1 RTM to addr in batches: each batch is mined by `mine-tx`, which
/// carries every tx past the miner's 600 s IS-lock grace window.
fn fund_many(node: &Node, addr: &str, n: usize) {
    let batches = n.div_ceil(FUND_BATCH);
    for b in 0..batches {
        let count = FUND_BATCH.min(n - b * FUND_BATCH);
        let mut txids: Vec<String> = Vec::with_capacity(count);
        for _ in 0..count {
            let txid = rpc(node, "sendtoaddress", json!([addr, FUND_RTM]))
                .expect("sendtoaddress for a funded receive")
                .as_str()
                .expect("sendtoaddress txid")
                .to_string();
            txids.push(txid);
        }
        mine_tx(&txids.iter().map(|s| s.as_str()).collect::<Vec<_>>()[..]);
    }
}

#[test]
fn e2e_onescan_proof() {
    if !env_json_path().is_file() {
        early_return!("E2E-SKIP: e2e_onescan_proof: no harness (run `cargo xtask regtest up`)");
        return;
    }
    let (nodes, _mt) = match load_env() {
        Ok(v) => v,
        Err(e) => {
            early_return!("E2E-SKIP: e2e_onescan_proof: no harness ({e})");
            return;
        }
    };
    if rpc(&nodes[0], "getblockcount", json!([])).is_err() {
        early_return!("E2E-SKIP: e2e_onescan_proof: node0 does not answer");
        return;
    }

    // Four peers (T10): all of the harness's smart nodes.
    let endpoints: Vec<String> = nodes
        .iter()
        .filter(|n| n.role == "smartnode")
        .map(|n| format!("127.0.0.1:{}", n.p2p_port))
        .collect();
    assert_eq!(
        endpoints.len(),
        4,
        "the harness has four smart nodes: {nodes:?}"
    );
    let endpoints = endpoints.join(",");

    let dir_path = std::env::temp_dir().join(format!("rl-e2e-onescan-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).expect("create dir");
    let dir = dir_path.to_str().unwrap();
    let peak_max = Arc::new(AtomicU64::new(0));

    // ---- Node-side history: funded receives + noise, chainlocked tip.
    // Idempotent funding: on a reused harness chain the pinned address may
    // already hold coins from earlier runs, so fund only the shortfall.
    let tip_before = tip_height(&nodes[0]);
    let target_sats = (N_FUNDS as u64) * FUND_SATS;
    let pre_sats = addr_balance_sats(&nodes[0], IMPORT_ADDR);
    let to_fund_rtm = if pre_sats >= target_sats {
        0
    } else {
        (target_sats - pre_sats).div_ceil(FUND_SATS)
    };
    if to_fund_rtm > 0 {
        println!(
            "[x69d] funding {to_fund_rtm} × {FUND_RTM} RTM to {IMPORT_ADDR} in batches of \
             {FUND_BATCH} (chain already owed {pre_sats} sats)"
        );
        fund_many(&nodes[0], IMPORT_ADDR, to_fund_rtm as usize);
    } else {
        println!(
            "[x69d] warm chain already owes {pre_sats} sats (>= {target_sats}) to \
             {IMPORT_ADDR} — funding skipped"
        );
    }
    let expected_initial = addr_balance_sats(&nodes[0], IMPORT_ADDR);
    println!(
        "[x69d] mining {NOISE_BLOCKS} noise blocks and settling (expected initial balance \
         {expected_initial} sats)"
    );
    mine(NOISE_BLOCKS);
    settle();
    let tip1 = tip_height(&nodes[0]);
    assert!(tip1 > tip_before, "setup must have mined blocks");
    println!(
        "[x69d] history: {}..{} ({} funded + {} noise), chainlocked",
        tip_before, tip1, N_FUNDS, NOISE_BLOCKS
    );

    // ---- Wallet: import the pinned WIF into a fresh data dir (v0 is one
    // wallet per dir; `import` is the WIF-restore variant — e2e_futures's
    // import_wallet pattern. No `create`: the imported key is the only key.)
    let wif_path = dir_path.join("import-wif.txt");
    std::fs::write(&wif_path, format!("{IMPORT_WIF}\n")).expect("write wif file");
    let out = cli(&[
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
    assert!(
        out.status.success(),
        "import failed: stderr {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(json_stdout(&out).get("ok"), Some(&Value::Bool(true)));

    // ---- Run 1: abort mid-scan
    let mut r1 = SyncRun::spawn(dir, &endpoints, None);
    let t1 = Instant::now();
    let trigger1 = wait_for_abort_trigger(&mut r1, Duration::from_secs(420));
    let wall1 = t1.elapsed();
    let quit1 = r1.quit_sigint(Duration::from_secs(30));
    let (out1, err1) = r1.snapshot();
    let scan1 = ScanLines::from_stderr(&err1);
    let h1 = scanning_heights(&out1);
    let peak1 = r1.peak_rss_mb();
    peak_max.fetch_max(peak1, Ordering::Relaxed);
    assert!(
        quit1.is_some(),
        "run 1: quit did not converge within 30 s of SIGINT (SIGKILLed);\nstderr:\n{}",
        tail(&err1, 20)
    );
    let quit1 = quit1.unwrap();
    assert!(
        quit1 <= QUIT_BOUND,
        "run 1: quit took {quit1:?} (> 5 s);\nstderr:\n{}",
        tail(&err1, 20)
    );
    let b1 = balance_sats(dir);
    println!(
        "[x69d] run 1 aborted at {trigger1} after {} progress heights (max {:?}); quit in {:?}",
        h1.len(),
        h1.iter().max().copied().unwrap_or(0),
        quit1
    );

    // ---- Run 2: resume; let the re-check finish; measure the second quit
    let mut r2 = SyncRun::spawn(dir, &endpoints, None);
    let t2 = Instant::now();
    // A fast chain can let run 1 finish the whole main pass before the SIGINT
    // lands (its progress lines already reached the tip): run 2 then owes no
    // re-check — it settles with nothing to do and exits 0 without printing a
    // `scan:` line. "One pass plus at most one re-check" holds either way, so
    // branch on how far run 1's progress got.
    let pass_complete = h1.iter().max().copied().unwrap_or(0) >= u64::try_from(tip1).unwrap_or(0);
    let line_seen = r2.wait_until(Duration::from_secs(420), |_, err| {
        let s = ScanLines::from_stderr(err);
        !s.recheck_start.is_empty() || !s.settled.is_empty()
    });
    if !line_seen {
        if pass_complete {
            // Nothing owed: a natural exit 0 IS the settled state.
            let (_, err2) = r2.snapshot();
            assert_eq!(
                r2.poll_exit(),
                Some(0),
                "run 2 owed nothing (run 1's pass reached the tip) but neither settled nor exited 0 within 420 s;\nlast stderr:\n{}",
                tail(&err2, 20)
            );
        } else {
            let (_, err2) = r2.snapshot();
            let scan2 = ScanLines::from_stderr(&err2);
            panic!(
                "run 2: resume never reached the re-check or a settled state within 420 s;\n\
                 main pass done lines: {:?}\nrecheck lines: {:?}\nlast stderr:\n{}",
                scan2.pass_done,
                scan2.recheck_start,
                tail(&err2, 20)
            );
        }
    }
    // The re-check cursor persists across restarts: killing run 2 mid-flight
    // would leave it owed to run 3 and break the "settled restart scans
    // nothing" check. Wait until scan activity goes quiet (the re-check is
    // done) before measuring the second quit.
    let quiet2 = r2.wait_scan_quiet(Duration::from_secs(420), Duration::from_secs(30));
    let (out2, err2) = r2.snapshot();
    let scan2 = ScanLines::from_stderr(&err2);
    let h2 = scanning_heights(&out2);
    let peak2 = r2.peak_rss_mb();
    peak_max.fetch_max(peak2, Ordering::Relaxed);
    assert!(
        quiet2,
        "run 2: scan activity never went quiet within 420 s (re-check not done);\n\
         last stderr:\n{}",
        tail(&err2, 20)
    );
    let wall2 = t2.elapsed();
    let quit2 = match r2.poll_exit() {
        // `sync` (no --timeout) exits on its own once the wallet is settled:
        // nothing left to interrupt.
        Some(code) => {
            assert_eq!(code, 0, "run 2 settled but exited {code:?}");
            None
        }
        None => {
            let quit2 = r2.quit_sigint(Duration::from_secs(30));
            let (_, err2b) = r2.snapshot();
            assert!(
                quit2.is_some(),
                "run 2: quit did not converge within 30 s of SIGINT (SIGKILLed);\nstderr:\n{}",
                tail(&err2b, 20)
            );
            let quit2 = quit2.unwrap();
            assert!(
                quit2 <= QUIT_BOUND,
                "run 2: quit took {quit2:?} (> 5 s);\nstderr:\n{}",
                tail(&err2b, 20)
            );
            Some(quit2)
        }
    };
    let b_mid2 = balance_sats(dir);
    assert!(
        b_mid2 >= b1,
        "balance dipped across the resume ({b1} -> {b_mid2})"
    );
    println!(
        "[x69d] run 2 resumed, re-check done ({quit2:?} SIGINT quit / natural exit), wall {wall2:?}: \
         pass_done {:?}, recheck {:?}, settled {:?}, progress heights {}",
        scan2.pass_done,
        scan2.recheck_start,
        scan2.settled,
        h2.len()
    );

    // ---- Run 3: clean restart after settle — catch-up only, no history scan
    let mut r3 = SyncRun::spawn(dir, &endpoints, Some(60));
    let t3 = Instant::now();
    let settled3 = r3.wait_until(Duration::from_secs(420), |_, err| {
        !ScanLines::from_stderr(err).settled.is_empty()
    });
    // A fully-settled restart owes nothing and may exit naturally (code 0)
    // without printing a `scan:` line — accept that as the settled state too.
    let clean3 = !settled3 && r3.poll_exit() == Some(0);
    let code3 = r3.wait_exit(Duration::from_secs(120));
    let (out3, err3) = r3.snapshot();
    let scan3 = ScanLines::from_stderr(&err3);
    let h3 = scanning_heights(&out3);
    let wall3 = t3.elapsed();
    let peak3 = r3.peak_rss_mb();
    peak_max.fetch_max(peak3, Ordering::Relaxed);
    assert!(
        settled3 || clean3,
        "run 3: never reached `scan: settled` (or a clean exit 0) within 420 s;\nlast stderr:\n{}",
        tail(&err3, 20)
    );
    assert_eq!(code3, Some(0), "run 3 exited {code3:?} after settling");
    // The main-pass bookkeeping runs on every cold start; with the settled
    // marker it is a zero-range pass. What must not happen is scanning old
    // history: every pass/progress height stays at or above the marker, and
    // nothing is re-checked.
    let old_tip = scan2.settled.last().copied().unwrap_or(0);
    assert!(
        scan3.pass_done.iter().all(|h| *h >= old_tip),
        "run 3 passed below the settled marker {old_tip} (history re-scan): \
         pass_done {:?}\nstderr:\n{}",
        scan3.pass_done,
        tail(&err3, 20)
    );
    assert!(
        scan3.recheck_start.is_empty() && scan3.recheck_resumed.is_empty(),
        "run 3 re-checked history ({} start / {} resumed lines — nothing was owed):\n\
         stderr:\n{}",
        scan3.recheck_start.len(),
        scan3.recheck_resumed.len(),
        tail(&err3, 20)
    );
    assert!(
        h3.iter().all(|h| *h >= old_tip),
        "run 3 made progress below the settled marker {old_tip}: heights {:?}",
        h3
    );
    let b3 = balance_sats(dir);
    assert_eq!(
        b3, expected_initial,
        "settled balance {b3} != funded total {expected_initial}"
    );
    assert!(
        b3 >= b_mid2,
        "balance dipped across the settle ({b_mid2} -> {b3})"
    );
    println!(
        "[x69d] run 3 settled after {wall3:?}: pass_done {:?}, resumed {:?}, settled at {:?}, \
         progress heights {}",
        scan3.pass_done,
        scan3.recheck_resumed,
        scan3.settled,
        h3.len()
    );

    // ---- One-pass rule across runs 1..3
    // Every cold start ends its (possibly zero-range) main pass with a
    // `main pass done at H` bookkeeping line: for a settled restart H is the
    // tip and the pass does no work (design §3.3: a CatchUp restart owes no
    // history — it adds new blocks only). A REAL main pass is one whose run
    // made progress below the pass height; the zero-range bookkeeping lines
    // at the tip do not count toward "one pass, at most one resumed
    // continuation".
    fn real_passes(scan: &ScanLines, heights: &[u64]) -> usize {
        scan.pass_done
            .iter()
            .filter(|p| heights.iter().any(|h| *h < **p))
            .count()
    }
    let pass_done_total = scan1.pass_done.len() + scan2.pass_done.len() + scan3.pass_done.len();
    let real_passes =
        real_passes(&scan1, &h1) + real_passes(&scan2, &h2) + real_passes(&scan3, &h3);
    let recheck_sessions =
        scan1.recheck_start.len() + scan2.recheck_start.len() + scan3.recheck_start.len();
    assert!(
        recheck_sessions <= 2,
        "the re-check started {recheck_sessions} times (design: one session — it may be \
         seen starting in each of the two restarts that carry it)"
    );
    assert!(
        real_passes <= 2,
        "the main pass completed {real_passes} times across runs 1..3 \
         (design: one pass, at most one resumed continuation); {pass_done_total} \
         pass_done lines (run1 {:?}, run2 {:?}, run3 {:?}); progress heights \
         run1 {h1:?}, run2 {h2:?}, run3 {h3:?}\nlast stderr:\n{}\n{}\n{}",
        scan1.pass_done,
        scan2.pass_done,
        scan3.pass_done,
        tail(&err1, 10),
        tail(&err2, 10),
        tail(&err3, 10)
    );

    // ---- Lock/unlock: rescans nothing
    let out = cli(&[
        "receive",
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
        "receive (unlock) failed: stderr {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut r4 = SyncRun::spawn(dir, &endpoints, Some(60));
    let marker4 = tip_height(&nodes[0]);
    let steady4 = r4.wait_until(Duration::from_secs(120), |out, _| {
        out.iter().any(|l| l.starts_with("synced: steady state"))
    });
    let code4 = r4.wait_exit(Duration::from_secs(60));
    let (_, err4) = r4.snapshot();
    let scan4 = ScanLines::from_stderr(&err4);
    let peak4 = r4.peak_rss_mb();
    peak_max.fetch_max(peak4, Ordering::Relaxed);
    assert!(
        steady4,
        "lock/unlock sync did not reach steady state within 120 s;\nstderr:\n{}",
        tail(&err4, 20)
    );
    assert_eq!(code4, Some(0), "lock/unlock sync exited {code4:?}");
    assert_eq!(
        scan4.history_scan_below(marker4 as u64),
        0,
        "the lock/unlock cycle rescanned history below the settled marker {marker4}:\n\
         pass_done {:?}, recheck {:?}\nstderr:\n{}",
        scan4.pass_done,
        scan4.recheck_start,
        tail(&err4, 20)
    );
    let b4 = balance_sats(dir);
    assert_eq!(b4, b3, "lock/unlock changed the balance ({b3} -> {b4})");
    println!("[x69d] lock/unlock: no history scan, balance unchanged ({b4})");

    // ---- Self-send with change: the balance drops by exactly the booked fee
    let out = cli(&[
        "send",
        IMPORT_ADDR,
        "5000000000",
        "--yes",
        "--password",
        PASSWORD,
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--connect",
        &endpoints,
        "--json",
    ]);
    assert!(
        out.status.success(),
        "send failed: stderr {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    let send_txid = v["txid"].as_str().expect("txid").to_string();
    let fee1 = v["draft"]["miner_fee_sats"]
        .as_u64()
        .expect("draft miner_fee_sats");
    mine_tx(&[send_txid.as_str()]);
    let mut r5 = SyncRun::spawn(dir, &endpoints, Some(180));
    let steady5 = r5.wait_until(Duration::from_secs(240), |out, _| {
        out.iter().any(|l| l.starts_with("synced: steady state"))
    });
    let code5 = r5.wait_exit(Duration::from_secs(60));
    let peak5 = r5.peak_rss_mb();
    peak_max.fetch_max(peak5, Ordering::Relaxed);
    assert!(
        steady5,
        "post-send sync did not reach steady state;\nstderr:\n{}",
        tail(&r5.snapshot().1, 20)
    );
    assert_eq!(code5, Some(0), "post-send sync exited {code5:?}");
    let b5 = balance_sats(dir);
    assert_eq!(
        b5,
        b3 - fee1,
        "booked self-send must cost exactly its fee (before {b3}, after {b5}, fee {fee1})"
    );
    println!("[x69d] self-send: fee {fee1}, balance {b5}");

    // ---- Catch-up after settling: only new blocks
    let tip_after_spend = tip_height(&nodes[0]);
    mine(10);
    let new_txid = rpc(&nodes[0], "sendtoaddress", json!([IMPORT_ADDR, 5.0]))
        .expect("new receive")
        .as_str()
        .expect("txid")
        .to_string();
    mine_tx(&[new_txid.as_str()]);
    settle();
    let tip7 = tip_height(&nodes[0]);
    let new_blocks = tip7 - tip_after_spend;
    let mut r7 = SyncRun::spawn(dir, &endpoints, Some(180));
    let settled7 = r7.wait_until(Duration::from_secs(240), |_, err| {
        !ScanLines::from_stderr(err).settled.is_empty()
    });
    let code7 = r7.wait_exit(Duration::from_secs(60));
    let (_, err7) = r7.snapshot();
    let scan7 = ScanLines::from_stderr(&err7);
    let peak7 = r7.peak_rss_mb();
    peak_max.fetch_max(peak7, Ordering::Relaxed);
    assert!(
        settled7,
        "catch-up did not settle within 240 s;\nstderr:\n{}",
        tail(&err7, 20)
    );
    assert_eq!(code7, Some(0), "catch-up exited {code7:?}");
    assert_eq!(
        scan7.history_scan_below(tip_after_spend as u64),
        0,
        "restart after settling rescanned history below the marker (only {new_blocks} \
         new blocks were owed):\npass_done {:?}, recheck {:?}\nstderr:\n{}",
        scan7.pass_done,
        scan7.recheck_start,
        tail(&err7, 20)
    );
    let b7 = balance_sats(dir);
    assert_eq!(
        b7,
        b5 + 5 * FUND_SATS,
        "catch-up must book exactly the new receive (before {b5}, after {b7})"
    );
    println!("[x69d] catch-up: {new_blocks} new blocks, balance {b7}");

    // ---- Many-input sweep (no change) — a separate MIXED wallet (the
    // pinned regtest HD account + the pinned imported key). v0 `sweep`
    // sweeps only IMPORTED coins into the HD account (PLAN §6.1): a
    // WIF-only wallet is refused (no HD target to sweep into) and a pure HD
    // wallet has nothing imported to sweep. The imported key is `IMPORT_WIF`
    // (the same pinned uncompressed WIF the main leg imports — the ONLY
    // regtest-capture key WITHOUT an `hdkeypath=`, so the parser ingests it
    // as an imported coin rather than folding it into the mnemonic; every
    // `dumpwallet.wif_lines[*]` carries an `hdkeypath=` and would be dropped
    // here, leaving "no imported keys"). It shares `IMPORT_ADDR` with the
    // main leg, so the sweep consolidates EVERY funded coin at that address
    // (the whole run's receives) into one fresh HD index — a genuine
    // many-input sweep. This leg runs AFTER the catch-up leg so sweeping the
    // shared address can't move the run-7 balance that leg just asserted.
    let dir_w2 = format!("{dir}/sweepmix");
    std::fs::create_dir_all(&dir_w2).expect("create sweep wallet dir");
    let deriv: Value = serde_json::from_str(
        &std::fs::read_to_string(repo_root().join("test-vectors/keys/regtest_derivation.json"))
            .unwrap_or_else(|e| panic!("read regtest_derivation.json: {e}")),
    )
    .expect("parse regtest_derivation.json");
    let dw = &deriv["dumpwallet"];
    // No `hdkeypath=` suffix: a plain `<WIF> <ISO> reserve=1 # addr=<addr>`
    // line, exactly the shape scenario 6 of e2e_regtest feeds to `restore`.
    let sweep_wif_line =
        format!("{IMPORT_WIF} 2026-10-29T16:15:15Z reserve=1 # addr={IMPORT_ADDR}");
    let sweep_addr = IMPORT_ADDR.to_string();
    let dump = format!(
        "# Wallet dump created by Raptoreum Core v2.0.04.01-unk\n\
         # * Created on 2026-10-29T16:15:15Z\n\
         # * Best block at time of backup was 0 (b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0),\n\
         #   mined on 2021-02-26T20:00:00Z\n\n\
         # mnemonic: {}\n\
         # mnemonic passphrase: {}\n\n\
         # HD seed: {}\n\n\
         # extended private masterkey: {}\n\
         # extended public masterkey: {}\n\n\
         # external chain counter: {}\n\
         # internal chain counter: {}\n\n\
         {}\n\n\
         # End of dump\n",
        dw["mnemonic_line"].as_str().expect("mnemonic_line"),
        dw["mnemonic_passphrase_line"].as_str().unwrap_or(""),
        dw["hd_seed_line"].as_str().expect("hd_seed_line"),
        dw["xprv_master"].as_str().expect("xprv_master"),
        dw["xpub_master"].as_str().expect("xpub_master"),
        dw["external_counter"],
        dw["internal_counter"],
        sweep_wif_line
    );
    std::fs::write(format!("{dir_w2}/dump.txt"), dump).expect("dump file");
    let out = cli(&[
        "restore",
        "--data-dir",
        &dir_w2,
        "--network",
        "regtest",
        "--password",
        PASSWORD,
        "--file",
        &format!("{dir_w2}/dump.txt"),
        "--birthday",
        // The dump's account timestamps (2026-10-29, from the pinned vector)
        // would derive an importer birthday far AFTER this mocktime chain
        // (genesis 2021-02-26), so the main pass would start at the tip and
        // miss every older funded coin. Pin the regtest genesis month for a
        // full-history scan (the import path in the main leg writes no
        // birthday and is unaffected).
        "2021-02",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "restore (mixed sweep wallet) failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(json_stdout(&out).get("ok"), Some(&Value::Bool(true)));
    // Idempotent funding of the shared address: the main leg and the
    // catch-up leg already landed their receives there, so on any real run
    // this is skipped — the floor only bites on a chain that owes nothing.
    // Either way the sweep sees >= 12 fresh UTXOs (a many-input sweep).
    let sweep_target_sats = 12u64 * FUND_SATS;
    let pre_sweep_sats = addr_balance_sats(&nodes[0], &sweep_addr);
    if pre_sweep_sats < sweep_target_sats {
        let to_fund = (sweep_target_sats - pre_sweep_sats).div_ceil(FUND_SATS) as usize;
        println!(
            "[x69d] funding {to_fund} × {FUND_RTM} RTM to the sweep leg's imported \
             address (chain already owed {pre_sweep_sats} sats)"
        );
        fund_many(&nodes[0], &sweep_addr, to_fund);
    } else {
        println!(
            "[x69d] warm chain already owes {pre_sweep_sats} sats to the sweep leg's \
             address — funding skipped"
        );
    }
    settle();
    let mut rw2 = SyncRun::spawn(&dir_w2, &endpoints, Some(180));
    let steady_w2 = rw2.wait_until(Duration::from_secs(240), |out, _| {
        out.iter().any(|l| l.starts_with("synced: steady state"))
    });
    let code_w2 = rw2.wait_exit(Duration::from_secs(60));
    let peak_w2 = rw2.peak_rss_mb();
    peak_max.fetch_max(peak_w2, Ordering::Relaxed);
    assert!(
        steady_w2,
        "sweep-wallet sync did not reach steady state;\nstderr:\n{}",
        tail(&rw2.snapshot().1, 20)
    );
    assert_eq!(code_w2, Some(0), "sweep-wallet sync exited {code_w2:?}");
    // RELATIVE pre-sweep balance: on a warm chain the restored HD account
    // may inherit previously swept coins (the same pinned master across
    // runs), so the sweep assertion below is against this reading, not an
    // absolute.
    let b_w2_pre = balance_sats(&dir_w2);
    println!("[x69d] sweep wallet: pre-sweep balance {b_w2_pre} sats");
    let out = cli(&[
        "sweep",
        "--yes",
        "--password",
        PASSWORD,
        "--data-dir",
        &dir_w2,
        "--network",
        "regtest",
        "--connect",
        &endpoints,
        "--json",
    ]);
    assert!(
        out.status.success(),
        "sweep failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    let sweep_txid = v["txid"].as_str().expect("txid").to_string();
    let fee2 = v["draft"]["miner_fee_sats"]
        .as_u64()
        .expect("draft miner_fee_sats");
    let raw: Value = rpc(&nodes[0], "getrawtransaction", json!([sweep_txid, true]))
        .expect("sweep tx on the node");
    let vin_count = raw["vin"].as_array().map(|a| a.len()).unwrap_or(0);
    assert!(
        vin_count >= 8,
        "the sweep must consolidate many inputs (got {vin_count})"
    );
    mine_tx(&[sweep_txid.as_str()]);
    let mut r6 = SyncRun::spawn(&dir_w2, &endpoints, Some(180));
    let steady6 = r6.wait_until(Duration::from_secs(240), |out, _| {
        out.iter().any(|l| l.starts_with("synced: steady state"))
    });
    let code6 = r6.wait_exit(Duration::from_secs(60));
    let peak6 = r6.peak_rss_mb();
    peak_max.fetch_max(peak6, Ordering::Relaxed);
    assert!(steady6, "post-sweep sync did not reach steady state");
    assert_eq!(code6, Some(0), "post-sweep sync exited {code6:?}");
    let b6 = balance_sats(&dir_w2);
    assert_eq!(
        b6,
        b_w2_pre - fee2,
        "sweep must cost exactly its fee (before {b_w2_pre}, after {b6}, fee {fee2})"
    );
    println!(
        "[x69d] sweep (separate mixed wallet — HD account + the pinned imported \
         key, shared address): {vin_count} inputs, fee {fee2}, balance {b6}"
    );

    // ---- Leave the harness in full mode with a chainlocked tip for the e2e
    //     files that run after this one in the gate.
    xtask_ok(&["regtest", "mode", "full"]);
    settle();

    // ---- Measurement lines (greppable: one X69D <name>=<value> per line)
    let quit2_s = quit2.map(|q| q.as_secs_f64()).unwrap_or(0.0);
    println!("X69D scenario=regtest");
    println!(
        "X69D funds_target_rtm={N_FUNDS} funds_this_run_rtm={to_fund_rtm} fund_rtm={FUND_RTM} peers=4 noise_blocks={NOISE_BLOCKS}"
    );
    println!("X69D main_pass_done_lines={pass_done_total}");
    println!("X69D recheck_sessions={recheck_sessions}");
    println!(
        "X69D recheck_range_start={}",
        scan2.recheck_start.first().map(|(a, _)| *a).unwrap_or(0)
    );
    println!("X69D quit1_seconds={:.2}", quit1.as_secs_f64());
    println!("X69D quit2_seconds={:.2}", quit2_s);
    println!("X69D run1_wall_seconds={:.1}", wall1.as_secs_f64());
    println!("X69D run3_wall_seconds={:.1}", wall3.as_secs_f64());
    println!("X69D peak_rss_mb={}", peak_max.load(Ordering::Relaxed));
    println!("X69D balance_initial_sats={b3}");
    println!("X69D balance_final_sats={b7}");
    println!("X69D selfsend_fee_sats={fee1}");
    println!("X69D sweep_inputs={vin_count}");
    println!("X69D sweep_fee_sats={fee2}");
    println!("X69D catchup_new_blocks={new_blocks}");
    println!(
        "X69D catchup_history_scan_lines={}",
        scan7.history_scan_below(tip_after_spend as u64)
    );
    println!(
        "X69D unlock_history_scan_lines={}",
        scan4.history_scan_below(marker4 as u64)
    );
    println!(
        "x69d green: one pass + {recheck_sessions} re-check, quits <= 5 s, resume monotone, \
         lock/unlock and settled restart rescan nothing"
    );
}
