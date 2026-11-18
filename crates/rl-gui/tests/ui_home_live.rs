//! LIVE e2e (P6-W5c, Fable P5 028 item 5): a live test starts the real
//! `rl-gui` binary — not an in-process `Core` — and reaches Home.
//!
//! No suite before this one started the binary: P5's findings 001–003 lived
//! in its startup path (`main.rs` → `bootstrap`). The test brings up the
//! regtest harness, writes a fresh data dir (`gui.toml`: regtest + the
//! harness's P2P ports), and starts the built binary headless — its
//! `--smoke` mode installs Slint's software-renderer platform (the ui_shots
//! shape; the testing backend is a dev-dependency and can't be linked into
//! a bin) and pumps manually, because under that platform there is no
//! event loop. The smoke mode drives the create flow through the app's own
//! bootstrap with the same VM calls the UI callbacks make: welcome → create
//! (name/password → words → verify three positions) → outbound services →
//! **Home** (`SMOKE home-reached` on stdout).
//!
//! "Exits cleanly on a quit signal": stable Rust has no signal API and the
//! allowlist is closed (no `signal` crate — the P4-A4-1 precedent the CLI
//! hit for Ctrl-C), so the smoke mode watches for a `smoke-quit` file in
//! the data dir and this test writes it. The binary then stops through the
//! normal close path (tick off, Core stop within the PLAN §4.5 5 s bound,
//! DB flushed) and exits 0. The wallet db lands at
//! `<data>/regtest/wallets/smoke-live.sqlite`, written by the binary's own
//! `Core` during the create flow.
//!
//! Decision 2 (the card): no harness → `bring_up` prints `E2E-SKIP:` and
//! the test passes (G0 allows it; G1 fails); the harness comes down at the
//! end of the test, on panic included (`HarnessDown`).
//!
//! P6-W5c-F1 also holds ONE non-live test here: `--smoke` on a non-regtest
//! config must refuse before creating anything. It needs no harness (just
//! the built binary and a fresh temp dir) and lives in this file because
//! the card's `Owns` names it and the test drives the built binary the same
//! way the live test does.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

// The shared LIVE-test harness (bring-up/tear-down, temp dirs, `mark`/`tail`).
// This binary drives the BUILT `rl-gui` process (not an in-process `Core`), so
// it only uses the harness plumbing — the in-process pump/`Core`/faucet helpers
// stay unused here; the allow is scoped to the module so this file's own code
// stays strictly linted.
#[allow(dead_code)]
mod support;
use support::*;

/// The wallet the smoke flow creates (the db file the test asserts on; the
/// smoke mode's `SMOKE_WALLET`/`SMOKE_PASSWORD` fixtures in `main.rs` are
/// the two halves of this pair — keep them in sync if either changes).
const WALLET: &str = "smoke-live";
/// How long the binary may take to reach Home (boot + steady-state scan +
/// the create flow + services + Home).
const HOME_LIMIT: Duration = Duration::from_secs(600);
/// How long the clean stop may take after the quit signal (the close path
/// is bounded at 5 s; generous for a loaded CI box).
const EXIT_LIMIT: Duration = Duration::from_secs(120);

/// Kills the child when the test ends (on panic included): a leaked GUI
/// process would hold the data dir and the harness's P2P ports.
struct ChildKill(Option<Child>);

impl ChildKill {
    /// Poll the exit status without blocking (None: still running).
    fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.0.as_mut()?.try_wait().ok().flatten()
    }
}

impl Drop for ChildKill {
    fn drop(&mut self) {
        if let Some(c) = self.0.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Read the child's stdout line-by-line into a channel (Rust's stdout is
/// line-buffered, so the markers arrive as they are printed).
fn read_lines(out: std::process::ChildStdout) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(out).lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    rx
}

#[test]
fn gui_binary_reaches_home() {
    // No harness → `bring_up` printed `E2E-SKIP:` and the test passes.
    let Some(ports) = bring_up() else {
        return;
    };
    let _guard = HarnessDown;

    // A fresh data dir (the binary resolves it from `$RL_DATA_DIR`) with a
    // `gui.toml` pointing the live side at the harness (PLAN §5.3 `connect`).
    let dir = temp_dir("home", "binary");
    let connect: Vec<String> = ports.iter().map(|(h, p)| format!("{h}:{p}")).collect();
    let toml = format!(
        "network = \"regtest\"\nconnect = [{}]\n",
        connect
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(", ")
    );
    std::fs::write(dir.join("gui.toml"), toml).unwrap_or_else(|e| panic!("write gui.toml: {e}"));

    // Start the built binary in its `--smoke` mode. stderr goes to a file
    // (the bootstrap's eprintln diagnostics); stdout is piped for the
    // `SMOKE …` markers.
    let stderr_path = dir.join("child.stderr.log");
    let stderr = std::fs::File::create(&stderr_path)
        .unwrap_or_else(|e| panic!("create the stderr log: {e}"));
    let mut child = Command::new(env!("CARGO_BIN_EXE_rl-gui"))
        .arg("--smoke")
        .env("RL_DATA_DIR", &dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr))
        .spawn()
        .unwrap_or_else(|e| panic!("spawn the GUI binary: {e}"));
    mark("GUI binary started (--smoke, fresh data dir)");

    let lines = read_lines(child.stdout.take().expect("stdout piped"));
    let mut guard = ChildKill(Some(child));

    // Wait for Home (the markers are mirrored here; they never carry
    // secrets — the smoke mode prints none).
    let deadline = Instant::now() + HOME_LIMIT;
    let mut trace: Vec<String> = Vec::new();
    let mut reached_home = false;
    while !reached_home {
        match lines.recv_timeout(Duration::from_millis(500)) {
            Ok(line) => {
                println!("  | {line}");
                trace.push(line);
                reached_home = trace.iter().any(|l| l.contains("SMOKE home-reached"));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {}
        }
        if !reached_home {
            if let Some(status) = guard.try_wait() {
                let err_tail = std::fs::read_to_string(&stderr_path).unwrap_or_default();
                panic!(
                    "the GUI binary exited before Home (exit {status:?});\n\
                     --- stdout ---\n{}\n--- stderr ---\n{}",
                    trace.join("\n"),
                    tail(err_tail.as_bytes(), 30),
                );
            }
            if Instant::now() > deadline {
                panic!(
                    "the GUI binary never reached Home within {HOME_LIMIT:?};\n\
                     --- stdout ---\n{}",
                    trace.join("\n"),
                );
            }
        }
    }
    mark("GUI binary reached Home (SMOKE home-reached)");

    // The quit signal (see the module docs): the smoke mode polls for the
    // file in the data dir, then stops through the normal close path.
    std::fs::write(dir.join("smoke-quit"), b"quit\n")
        .unwrap_or_else(|e| panic!("write the quit signal: {e}"));
    mark("quit signal written (smoke-quit)");

    let deadline = Instant::now() + EXIT_LIMIT;
    loop {
        if let Some(status) = guard.try_wait() {
            assert!(
                status.success(),
                "the GUI binary exited with {status:?} after the quit signal (a clean stop \
                 through the close path is expected)"
            );
            break;
        }
        if Instant::now() > deadline {
            let _ = guard.0.as_mut().map(Child::kill);
            panic!("the GUI binary did not exit within {EXIT_LIMIT:?} after the quit signal");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    mark("GUI binary exited clean on the quit signal (code 0)");

    // The create flow ran through the binary's OWN Core: the wallet db
    // (created and flushed by it) lands in the fresh data dir.
    let db = dir
        .join("regtest")
        .join("wallets")
        .join(format!("{WALLET}.sqlite"));
    assert!(
        db.is_file(),
        "the wallet db did not land at {} (the create flow wrote it through the binary's \
         own Core)",
        db.display(),
    );
    mark(&format!("wallet db present: {}", db.display()));
    mark("live test green (harness down by the guard)");
}

/// Recursively fail if any `*.sqlite` file exists under `dir` (a wallet db
/// would only land as `<data>/<chain>/wallets/<name>.sqlite`).
fn assert_no_wallet_file(dir: &std::path::Path) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("scan {}: {e}", dir.display()));
    for entry in entries {
        let path = entry
            .unwrap_or_else(|e| panic!("scan {}: {e}", dir.display()))
            .path();
        if path.is_dir() {
            assert_no_wallet_file(&path);
        } else if path.extension().is_some_and(|ext| ext == "sqlite") {
            panic!("a wallet file was created: {}", path.display());
        }
    }
}

/// `--smoke` refuses a non-regtest config (P6-W5c-F1): the flag ships in
/// the release binary and the create flow types the public `SMOKE_PASSWORD`
/// constant, so it must not be able to create a wallet in a user's real
/// data dir. NOT a live test — no harness: the built binary, a fresh temp
/// dir with an explicit mainnet `gui.toml`, and nothing more.
#[test]
fn smoke_refuses_non_regtest_network() {
    // A fresh data dir with an explicit mainnet config.
    let dir = temp_dir("smoke", "refusal");
    std::fs::write(dir.join("gui.toml"), "network = \"mainnet\"\n")
        .unwrap_or_else(|e| panic!("write gui.toml: {e}"));

    // stdout and stderr to files: the refusal is one stderr line, and
    // stdout must stay free of any `SMOKE` marker (nothing boots).
    let stdout_path = dir.join("child.stdout.log");
    let stderr_path = dir.join("child.stderr.log");
    let stdout = std::fs::File::create(&stdout_path)
        .unwrap_or_else(|e| panic!("create the stdout log: {e}"));
    let stderr = std::fs::File::create(&stderr_path)
        .unwrap_or_else(|e| panic!("create the stderr log: {e}"));
    let mut child = Command::new(env!("CARGO_BIN_EXE_rl-gui"))
        .arg("--smoke")
        .env("RL_DATA_DIR", &dir)
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .unwrap_or_else(|e| panic!("spawn the GUI binary: {e}"));
    let status = child
        .wait()
        .unwrap_or_else(|e| panic!("wait on the GUI binary: {e}"));
    assert!(
        !status.success(),
        "--smoke with a mainnet config must exit non-zero (got {status:?})"
    );

    // The one stderr line (the network name is `Chain::name()`).
    let err = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    assert!(
        err.contains("--smoke runs on regtest only (network is main)"),
        "the refusal line is missing or wrong: {err:?}"
    );

    // Nothing booted and nothing was created: no `SMOKE` marker on stdout,
    // and no wallet file anywhere under the data dir (the check fires
    // before `bootstrap`, so even the chain dir must not exist).
    let out = std::fs::read_to_string(&stdout_path).unwrap_or_default();
    assert!(
        !out.contains("SMOKE"),
        "the smoke flow must not start on a non-regtest network: {out:?}"
    );
    assert!(
        !dir.join("main").exists(),
        "the check runs before bootstrap, so the mainnet chain dir must not exist"
    );
    assert_no_wallet_file(&dir);
}
