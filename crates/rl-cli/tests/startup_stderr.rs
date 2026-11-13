//! P5-A0-F1: a failed startup phase reaches STDERR again.
//!
//! Before P5-A0-2 the inline startup thread printed its failures with
//! `eprintln!`; P5-A0-2 moved them into the driver, which logs through
//! `tracing` — invisible while rl-cli installed no subscriber. The CLI
//! now installs one minimal stderr subscriber at warn level
//! (`install_stderr_tracing`, `cli.rs`), so this test pins the restored
//! behaviour: a `sync` whose only peer is a dead local port fails its
//! startup phases (the driver warns and retries every 5 s), and the
//! warning line lands on stderr while strict `--json` stdout stays empty
//! until the process exits.
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long to wait for the driver's first failed-phase warning: one
/// startup cycle (dial refused on localhost is immediate) plus the
/// driver's retry cadence margin, capped well below the spawned
/// process's own `--timeout`.
const WARN_DEADLINE: Duration = Duration::from_secs(60);

#[test]
fn failing_startup_phase_prints_to_stderr() {
    // A port on 127.0.0.1 nothing listens on: bind port 0, take the port,
    // drop the listener — the dial the spawned process makes against it
    // gets an immediate connection-refused, in any environment (no
    // external network involved).
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    let port = listener.local_addr().expect("listener port").port();
    drop(listener);

    // Fresh data dir (temp dirs are ours alone).
    let dir_path = std::env::temp_dir().join(format!("rl-startup-stderr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).expect("create the temp data dir");
    let dir = dir_path.to_str().expect("utf-8 dir");

    let out_path = dir_path.join("sync.stdout");
    let err_path = dir_path.join("sync.stderr");
    let out_f = std::fs::File::create(&out_path).expect("stdout file");
    let err_f = std::fs::File::create(&err_path).expect("stderr file");

    // `sync` with exactly one unreachable endpoint: the live side wires,
    // the driver's startup thread dials it, fails, and warns. Strict
    // `--json`: stdout must stay empty until the process exits (we kill
    // it once the warning is captured, so it must be empty at all).
    let mut c = Command::new(env!("CARGO_BIN_EXE_rl-cli"));
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c.args([
        "sync",
        "--data-dir",
        dir,
        "--network",
        "regtest",
        "--connect",
        &format!("127.0.0.1:{port}"),
        "--timeout",
        "60s", // backstop: the process also self-exits (exit 5)
        "--json",
    ]);
    c.stdin(Stdio::null());
    c.stdout(Stdio::from(out_f));
    c.stderr(Stdio::from(err_f));
    let mut child = c.spawn().expect("spawn the sync process");

    // Poll the captured stderr for the driver's failed-phase warning.
    let deadline = Instant::now() + WARN_DEADLINE;
    let mut found: Option<String> = None;
    loop {
        let text = std::fs::read_to_string(&err_path).unwrap_or_default();
        if let Some(l) = text.lines().find(|l| l.contains("live driver: startup")) {
            found = Some(l.to_string());
            break;
        }
        if child
            .try_wait()
            .expect("wait on the sync process")
            .is_some()
        {
            break; // exited early (startup fatal or timeout) — final read
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let _ = child.kill();
    let _ = child.wait();
    let stderr = std::fs::read_to_string(&err_path).unwrap_or_default();
    let stdout = std::fs::read_to_string(&out_path).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir_path);

    assert!(
        found.is_some(),
        "a failed startup phase must print its line on stderr (driver \
         warning never appeared):\nstderr: {stderr}\nstdout: {stdout}"
    );
    let line = found.unwrap();
    // The first backoff gap is the 5 s base with a uniform ±20 % jitter
    // (driver.rs JITTER_SPAN, P5-FX-017c — landed on main after this
    // test was written, which asserted the exact pre-jitter value):
    // accept the documented range, not one exact draw.
    let Some(open) = line.find("(retrying in ") else {
        panic!("the warning must be the driver's failed-phase line: {line}");
    };
    let gap_text = line[open + "(retrying in ".len()..]
        .trim_end()
        .strip_suffix(')')
        .unwrap_or("")
        .trim_end()
        .strip_suffix('s')
        .map(str::trim)
        .unwrap_or("");
    let gap: f64 = gap_text
        .parse()
        .unwrap_or_else(|e| panic!("the gap must be seconds ({gap_text:?}): {line} ({e})"));
    assert!(
        (4.0..=6.0).contains(&gap),
        "the warning must be the driver's failed-phase line (5 s base ± 20 %): {line}"
    );
    // stdout stayed clean: strict --json is one object at the very end,
    // and the driver's warning is a stderr-only line.
    assert!(
        !stdout.contains("live driver"),
        "the startup line leaked to stdout: {stdout}"
    );
    assert!(
        stdout.trim().is_empty(),
        "strict --json stdout must stay empty before exit: {stdout}"
    );
    println!("startup-stderr green: {line}");
}
