//! PLAN §2.3 budgets — `cargo xtask bench --check` (P2-BENCH).
//!
//! v0 process model: there are no long-running daemons yet, so the §2.3
//! budgets are measured **per CLI command** with the release `rl-cli`
//! binary (`cargo build --release -p rl-cli`, measured at
//! `<build dir>/release/rl-cli` — the cargo build dir, `target/` by
//! default). `--check` is the only subcommand (the
//! phase-2 gate invokes `dispatch::bench(&["--check"])`).
//!
//! | budget line         | measured how                                                      | limit |
//! |---------------------|-------------------------------------------------------------------|-------|
//! | `cold_start_ms`     | median of 3 fresh `rl-cli version --json` processes (the "GUI row" stand-in in v0) | target < 1000 ms (soft: recorded, never a failure) |
//! | `first_address_ms`  | median of 3 fresh data dirs: `create` then `address`              | target < 2000 ms (soft: recorded, never a failure) |
//! | `peak_rss_*_bytes`  | peak RSS of the command itself via `/usr/bin/time -v` (`maxrss`): `create`, `restore` (313 KB dump fixture), `address`, `xpub` | < 150 MB (hard: a miss fails the run) |
//! | `data_dir_bytes`    | total bytes of a data dir after `create` + 20 × `address`        | < 60 MB (hard: a miss fails the run) |
//! | `gui_cold_start_ms` | GUI: process start → first rendered Home frame (warm dir, 5,000 rows) | target < 1000 ms (soft: recorded, never a failure) |
//! | `gui_rss_bytes`     | GUI: RSS after 10 s idle                                          | < 150 MB (hard: a miss fails the run) |
//! | `gui_max_frame_ms`  | GUI: longest frame while scrolling all 5,000 Activity rows        | target < 16 ms (soft: recorded, never a failure) |
//!
//! Soft targets (the owner, 11-16, PLAN §2.3): every timing row is a target we
//! strive for — measured and reported, never a pass/fail goal; a missed
//! target is revisited once v1 runs fully. The RAM and disk rows stay hard:
//! a miss there fails the run.
//!
//! "MB" is read decimal (10^6 bytes) — the strict reading; every value on
//! this machine is far below either reading. One JSON line per budget is
//! printed to stdout: `{"budget": …, "value_ms_or_bytes": …, "limit": …,
//! "pass": …}` (plus `"soft":true` on the timing rows); the exit code is
//! non-zero if a HARD row (RAM/disk) misses. A timing row over its target
//! never fails the run — it is reported with one stderr line:
//! `bench: soft target(s) over (recorded): …`.
//!
//! Measurement notes (documented per the card):
//! - Cold start is a **fresh process** each run. Page-cache eviction is not
//!   available without root, so the binary may already be cached; v1's real
//!   "GUI startup trace" replaces this stand-in.
//! - Peak RSS is exact (kernel `rusage_maxrss` via GNU time), not sampled.
//! - The throwaway vault password for the temp wallets is the fixed literal
//!   `benchpw`; temp dirs live under `<build dir>/bench-p2-bench*` (the cargo
//!   build dir, `target/` by default — build output area, gitignored) and are
//!   wiped at the start of each run. CLI
//!   stdout (which carries the one-time mnemonic on `create`) is captured
//!   and discarded — never logged (AGENTS.md rule 8).
//! - Test-only limit overrides (the card's negative-test hook): set any of
//!   `RL_BENCH_LIMIT_COLD_START_MS`, `RL_BENCH_LIMIT_FIRST_ADDRESS_MS`,
//!   `RL_BENCH_LIMIT_RSS_BYTES` (all four RSS lines), `RL_BENCH_LIMIT_DATA_DIR_BYTES`,
//!   `RL_BENCH_LIMIT_GUI_COLD_START_MS`, `RL_BENCH_LIMIT_GUI_RSS_BYTES`,
//!   `RL_BENCH_LIMIT_GUI_MAX_FRAME_MS`
//!   to a u64. A present-but-malformed value is a hard error (fail closed).
//!   The phase gate refuses to run with any of them (or the print hook) set
//!   and measures against the defaults only (P6-V38, `check_for_gate`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::paths;
use crate::target_dir;

/// `rl-cli version --json` wall clock, median of 3 fresh processes (PLAN
/// §2.3 "Cold start → UI interactive (warm DB) < 1.0 s").
pub const COLD_START_LIMIT_MS: u64 = 1_000;
/// New wallet → first receive address: `create` then `address` in a fresh
/// data dir (PLAN §2.3 "< 2 s").
pub const FIRST_ADDRESS_LIMIT_MS: u64 = 2_000;
/// Peak RSS per CLI command (PLAN §2.3 "RAM steady state < 150 MB"), in
/// bytes (decimal MB).
pub const PEAK_RSS_LIMIT_BYTES: u64 = 150_000_000;
/// Data dir size after create + 20 `address` calls (PLAN §2.3 "Disk steady
/// state < 60 MB"), in bytes (decimal MB).
pub const DATA_DIR_LIMIT_BYTES: u64 = 60_000_000;
/// GUI cold start → first rendered frame of Home on a warm data dir (PLAN
/// §2.3 "Cold start → UI interactive (warm DB) < 1.0 s", P5-T3).
pub const GUI_COLD_START_LIMIT_MS: u64 = 1_000;
/// GUI steady-state RSS after 10 s idle (PLAN §2.3 "RAM steady state
/// < 150 MB"), in bytes (decimal MB).
pub const GUI_RSS_LIMIT_BYTES: u64 = 150_000_000;
/// The longest UI-thread frame while scrolling all 5,000 Activity rows
/// (PLAN §2.3 "no UI-thread stall > 16 ms").
pub const GUI_MAX_FRAME_LIMIT_MS: u64 = 16;

/// Number of `address` calls in the data-dir budget scenario. Pinned to
/// rl-core's `MAX_UNUSED_EXTERNAL` (20, `crates/rl-core/src/wallet_runtime.rs`,
/// P5-FX-019a): a fresh wallet hands out exactly 20 unused receive addresses,
/// then the 21st `address` exits 3 ("you already have 20 unused receive
/// addresses"). The count is this bench's own scenario, so 20 measures the
/// same steady state 100 would have.
const DATA_DIR_ADDRESS_CALLS: u32 = 20;

/// The restore RSS line uses the largest committed dump fixture (313 KB).
const RESTORE_DUMP_FIXTURE: &str = "test-vectors/dumpwallet/hd_passphrase.txt";

/// Test-only env overrides (see module docs).
const ENV_COLD_START_MS: &str = "RL_BENCH_LIMIT_COLD_START_MS";
const ENV_FIRST_ADDRESS_MS: &str = "RL_BENCH_LIMIT_FIRST_ADDRESS_MS";
const ENV_RSS_BYTES: &str = "RL_BENCH_LIMIT_RSS_BYTES";
const ENV_DATA_DIR_BYTES: &str = "RL_BENCH_LIMIT_DATA_DIR_BYTES";
const ENV_GUI_COLD_START_MS: &str = "RL_BENCH_LIMIT_GUI_COLD_START_MS";
const ENV_GUI_RSS_BYTES: &str = "RL_BENCH_LIMIT_GUI_RSS_BYTES";
const ENV_GUI_MAX_FRAME_MS: &str = "RL_BENCH_LIMIT_GUI_MAX_FRAME_MS";

/// Test-only: when set (any non-empty value) with `--check`, print the
/// resolved limits as one JSON line and exit 0 WITHOUT measuring. Lets the
/// unit tests prove an override flows env → `Limits` without building the
/// release binary (edition 2024 makes `env::set_var` unsafe, so overrides
/// are exercised in child processes, never in-process).
const ENV_PRINT_LIMITS: &str = "RL_BENCH_PRINT_LIMITS";

/// Throwaway vault password for the bench's temp wallets (never a user
/// secret; the temp dirs are destroyed after the run).
const BENCH_PASSWORD: &str = "Bn5!qR8#tWx2";

// ---------------------------------------------------------------------------
// limits

/// The §2.3 limits for one run (units follow the field names).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub cold_start_ms: u64,
    pub first_address_ms: u64,
    pub peak_rss_bytes: u64,
    pub data_dir_bytes: u64,
    /// GUI: cold start → first Home frame (ms).
    pub gui_cold_start_ms: u64,
    /// GUI: steady-state RSS after 10 s idle (bytes).
    pub gui_rss_bytes: u64,
    /// GUI: longest frame while scrolling 5,000 rows (ms).
    pub gui_max_frame_ms: u64,
}

/// The documented §2.3 defaults, no override applied: what the phase gate
/// measures against (P6-V38).
pub const DEFAULT_LIMITS: Limits = Limits {
    cold_start_ms: COLD_START_LIMIT_MS,
    first_address_ms: FIRST_ADDRESS_LIMIT_MS,
    peak_rss_bytes: PEAK_RSS_LIMIT_BYTES,
    data_dir_bytes: DATA_DIR_LIMIT_BYTES,
    gui_cold_start_ms: GUI_COLD_START_LIMIT_MS,
    gui_rss_bytes: GUI_RSS_LIMIT_BYTES,
    gui_max_frame_ms: GUI_MAX_FRAME_LIMIT_MS,
};

/// P6-V38 (finding 070 item 3): an env var that changes what `bench
/// --check` measures or how it judges: any `RL_BENCH_LIMIT_*` (the seven
/// test-only overrides, and any added later) or the print-only hook.
pub fn is_override_var(name: &str) -> bool {
    name.starts_with("RL_BENCH_LIMIT_") || name == ENV_PRINT_LIMITS
}

/// Every limit on one line, for the phase report's bench row.
pub fn limits_summary(l: &Limits) -> String {
    format!(
        "cold_start_ms={}, first_address_ms={}, peak_rss_bytes={}, data_dir_bytes={}, \
         gui_cold_start_ms={}, gui_rss_bytes={}, gui_max_frame_ms={}",
        l.cold_start_ms,
        l.first_address_ms,
        l.peak_rss_bytes,
        l.data_dir_bytes,
        l.gui_cold_start_ms,
        l.gui_rss_bytes,
        l.gui_max_frame_ms
    )
}

/// The documented defaults with the test-only env overrides applied.
pub fn limits_from_env() -> Result<Limits, String> {
    Ok(Limits {
        cold_start_ms: override_limit(ENV_COLD_START_MS, COLD_START_LIMIT_MS)?,
        first_address_ms: override_limit(ENV_FIRST_ADDRESS_MS, FIRST_ADDRESS_LIMIT_MS)?,
        peak_rss_bytes: override_limit(ENV_RSS_BYTES, PEAK_RSS_LIMIT_BYTES)?,
        data_dir_bytes: override_limit(ENV_DATA_DIR_BYTES, DATA_DIR_LIMIT_BYTES)?,
        gui_cold_start_ms: override_limit(ENV_GUI_COLD_START_MS, GUI_COLD_START_LIMIT_MS)?,
        gui_rss_bytes: override_limit(ENV_GUI_RSS_BYTES, GUI_RSS_LIMIT_BYTES)?,
        gui_max_frame_ms: override_limit(ENV_GUI_MAX_FRAME_MS, GUI_MAX_FRAME_LIMIT_MS)?,
    })
}

fn override_limit(var: &str, default: u64) -> Result<u64, String> {
    match std::env::var(var) {
        Ok(s) if !s.is_empty() => s
            .parse::<u64>()
            .map_err(|e| format!("env {var}={s:?} is not a u64 limit (test-only override): {e}")),
        _ => Ok(default),
    }
}

// ---------------------------------------------------------------------------
// result lines

/// One measured budget: name, value and limit. Value units follow the
/// budget name (`…_ms` → milliseconds, `…_bytes` → bytes); the JSON field
/// carries the generic name `value_ms_or_bytes`. An `informational` line is
/// reported but never budgeted (PLAN §2.3: a restore's peak RSS is reported,
/// not limited) — it always passes. A `soft` line is a timing target
/// (PLAN §2.3, the owner, 11-16): recorded and reported, never a failure — its
/// `pass` still says whether it met the target, but only hard lines shape
/// the verdict.
#[derive(Debug, Clone)]
pub struct BudgetLine {
    pub budget: &'static str,
    pub value: u64,
    pub limit: u64,
    pub informational: bool,
    /// A timing target: over-target is recorded, never a failure.
    pub soft: bool,
}

impl BudgetLine {
    /// Strict upper bound: a value equal to the limit misses. Informational
    /// lines never miss.
    pub fn pass(&self) -> bool {
        self.informational || self.value < self.limit
    }

    pub fn json_line(&self) -> String {
        if self.informational {
            // No `limit`/`pass` on an informational line: it is not a budget.
            format!(
                "{{\"budget\":\"{}\",\"value_ms_or_bytes\":{},\"informational\":true}}",
                self.budget, self.value
            )
        } else if self.soft {
            // Soft timing target: `soft:true` marks the recorded row; `pass`
            // still says whether the target was met.
            format!(
                "{{\"budget\":\"{}\",\"value_ms_or_bytes\":{},\"limit\":{},\"pass\":{},\"soft\":true}}",
                self.budget,
                self.value,
                self.limit,
                self.pass()
            )
        } else {
            format!(
                "{{\"budget\":\"{}\",\"value_ms_or_bytes\":{},\"limit\":{},\"pass\":{}}}",
                self.budget,
                self.value,
                self.limit,
                self.pass()
            )
        }
    }
}

// ---------------------------------------------------------------------------
// entry point

/// `--check` is the only subcommand (keeps the `gate.rs` phase-2 call site:
/// `dispatch::bench(&["--check"])`).
pub fn run(rest: &[String]) -> Result<(), String> {
    match rest {
        [only] if only == "--check" => check(),
        [] => Err("usage: cargo xtask bench --check (PLAN §2.3 budgets)".into()),
        other => Err(format!(
            "usage: cargo xtask bench --check — unexpected args: {}",
            other.join(" ")
        )),
    }
}

/// Measure every budget, print one JSON line per budget, and fail (non-zero
/// exit via the returned `Err`) if any line misses.
pub fn check() -> Result<(), String> {
    let limits = limits_from_env()?;
    // Test-only echo hook: prove env → Limits without measuring (no release
    // build needed). See ENV_PRINT_LIMITS.
    if std::env::var(ENV_PRINT_LIMITS).is_ok_and(|v| !v.is_empty()) {
        println!(
            "{{\"cold_start_ms\":{},\"first_address_ms\":{},\"peak_rss_bytes\":{},\
             \"data_dir_bytes\":{},\"gui_cold_start_ms\":{},\"gui_rss_bytes\":{},\
             \"gui_max_frame_ms\":{}}}",
            limits.cold_start_ms,
            limits.first_address_ms,
            limits.peak_rss_bytes,
            limits.data_dir_bytes,
            limits.gui_cold_start_ms,
            limits.gui_rss_bytes,
            limits.gui_max_frame_ms
        );
        return Ok(());
    }
    measure_and_judge(limits)
}

/// The phase gate's bench run (P6-V38, finding 070 item 3): it measures
/// against the §2.3 defaults only and returns them for the report. With any
/// override var in the gate's environment it errors instead: never the
/// print-only hook's success without measuring, never a raised limit.
pub fn check_for_gate(env: &BTreeMap<String, String>) -> Result<Limits, String> {
    let set: Vec<&str> = env
        .keys()
        .map(String::as_str)
        .filter(|k| is_override_var(k))
        .collect();
    if !set.is_empty() {
        return Err(format!(
            "bench: the phase gate measures against the §2.3 defaults only; \
             refusing with {} set (test-only)",
            set.join(", ")
        ));
    }
    measure_and_judge(DEFAULT_LIMITS)?;
    Ok(DEFAULT_LIMITS)
}

/// Measure every budget against `limits`, print one JSON line per budget,
/// and fail if any hard line misses.
fn measure_and_judge(limits: Limits) -> Result<(), String> {
    let root = paths::repo_root()?;
    let work = target_dir(&root)?.join("bench-p2-bench");
    let lines = measure(&root, &work, limits)?;
    for line in &lines {
        println!("{}", line.json_line());
    }
    // Soft timing targets over their target are recorded, never a failure
    // (PLAN §2.3, the owner, 11-16): one stderr line names them.
    let soft = soft_over(&lines);
    if !soft.is_empty() {
        eprintln!("bench: soft target(s) over (recorded): {}", soft.join(", "));
    }
    let missed = missed_budgets(&lines);
    if missed.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "bench: {} budget(s) missed: {}",
            missed.len(),
            missed.join(", ")
        ))
    }
}

/// The HARD budgets whose value misses its limit (strict `<`; a value equal
/// to the limit misses). Soft timing targets never count here — they are
/// recorded, not failures (PLAN §2.3, the owner, 11-16); see `soft_over`.
/// Empty = the run passes. Pure: unit-testable without a release binary.
fn missed_budgets(lines: &[BudgetLine]) -> Vec<&'static str> {
    lines
        .iter()
        .filter(|l| !l.soft && !l.pass())
        .map(|l| l.budget)
        .collect()
}

/// The soft timing targets that missed their target: they appear in the run
/// output (and one stderr line) but never fail it. Pure: unit-testable
/// without a release binary.
fn soft_over(lines: &[BudgetLine]) -> Vec<&'static str> {
    lines
        .iter()
        .filter(|l| l.soft && !l.pass())
        .map(|l| l.budget)
        .collect()
}

// ---------------------------------------------------------------------------
// measurement harness

/// Run all five budget scenarios under `work`; returns the lines in
/// budget order (cold start, first address, 4× peak RSS, data dir).
fn measure(root: &Path, work: &Path, lim: Limits) -> Result<Vec<BudgetLine>, String> {
    let cli = target_dir(root)?.join("release").join("rl-cli");
    let time_bin = PathBuf::from("/usr/bin/time");
    if !time_bin.is_file() {
        return Err(format!(
            "bench: {} (GNU time) is required for the exact peak-RSS measurement",
            time_bin.display()
        ));
    }
    let dump = root.join(RESTORE_DUMP_FIXTURE);
    if !dump.is_file() {
        return Err(format!(
            "bench: restore fixture missing: {}",
            dump.display()
        ));
    }
    build(root, &cli, &["-p", "rl-cli"])?;
    // Leftover from an earlier run: wipe (build-output area, safe to delete).
    let _ = fs::remove_dir_all(work);
    fs::create_dir_all(work)
        .map_err(|e| format!("bench: create work dir {}: {e}", work.display()))?;

    let mut lines = Vec::new();

    // 1. cold start → CLI ready: median of 3 fresh `version --json` runs.
    let cold_samples = (0..3)
        .map(|_| run_cli(&cli, &["version", "--json"]))
        .collect::<Result<Vec<_>, _>>()?;
    lines.push(BudgetLine {
        budget: "cold_start_ms",
        value: median_of(
            &cold_samples
                .iter()
                .map(|d| d.as_millis() as u64)
                .collect::<Vec<_>>(),
        ),
        limit: lim.cold_start_ms,
        informational: false,
        soft: true,
    });

    // 2. new wallet → first receive address: median of 3 (create + address)
    //    pairs, each in its own fresh data dir.
    let mut fa_samples = Vec::new();
    for i in 0..3u32 {
        let dir = work.join(format!("first-address-{i}"));
        let dir = dir_arg(&dir)?;
        let start = Instant::now();
        run_cli(
            &cli,
            &[
                "--data-dir",
                &dir,
                "create",
                "--password",
                BENCH_PASSWORD,
                "--json",
            ],
        )?;
        run_cli(&cli, &["--data-dir", &dir, "address", "--json"])?;
        fa_samples.push(start.elapsed());
    }
    lines.push(BudgetLine {
        budget: "first_address_ms",
        value: median_of(
            &fa_samples
                .iter()
                .map(|d| d.as_millis() as u64)
                .collect::<Vec<_>>(),
        ),
        limit: lim.first_address_ms,
        informational: false,
        soft: true,
    });

    // 3. peak RSS per command (`/usr/bin/time -v`, kernel maxrss → bytes).
    //    One created wallet serves both `address` and `xpub`.
    let rss_dir = work.join("rss");
    let rss_dir = dir_arg(&rss_dir)?;
    let rss_create = run_rss(
        &time_bin,
        &cli,
        "create",
        &[
            "--data-dir",
            rss_dir.as_str(),
            "create",
            "--password",
            BENCH_PASSWORD,
            "--json",
        ],
    )?;
    lines.push(BudgetLine {
        budget: "peak_rss_create_bytes",
        value: rss_create,
        limit: lim.peak_rss_bytes,
        informational: false,
        soft: false,
    });
    let rss_dir2 = dir_arg(&work.join("rss-restore"))?;
    let dump_arg = dir_arg(&dump)?;
    let rss_restore = run_rss(
        &time_bin,
        &cli,
        "restore",
        &[
            "--data-dir",
            rss_dir2.as_str(),
            "restore",
            "--password",
            BENCH_PASSWORD,
            "--file",
            dump_arg.as_str(),
            "--json",
        ],
    )?;
    lines.push(BudgetLine {
        budget: "peak_rss_restore_bytes",
        value: rss_restore,
        limit: lim.peak_rss_bytes,
        informational: false,
        soft: false,
    });
    let rss_address = run_rss(
        &time_bin,
        &cli,
        "address",
        &["--data-dir", rss_dir.as_str(), "address", "--json"],
    )?;
    lines.push(BudgetLine {
        budget: "peak_rss_address_bytes",
        value: rss_address,
        limit: lim.peak_rss_bytes,
        informational: false,
        soft: false,
    });
    let rss_xpub = run_rss(
        &time_bin,
        &cli,
        "xpub",
        &["--data-dir", rss_dir.as_str(), "xpub", "--json"],
    )?;
    lines.push(BudgetLine {
        budget: "peak_rss_xpub_bytes",
        value: rss_xpub,
        limit: lim.peak_rss_bytes,
        informational: false,
        soft: false,
    });

    // 4. data dir size: create + N address calls in one dir, then sum bytes.
    let disk_dir = work.join("data-dir");
    let disk_dir_arg = dir_arg(&disk_dir)?;
    run_cli(
        &cli,
        &[
            "--data-dir",
            disk_dir_arg.as_str(),
            "create",
            "--password",
            BENCH_PASSWORD,
            "--json",
        ],
    )?;
    for _ in 0..DATA_DIR_ADDRESS_CALLS {
        run_cli(
            &cli,
            &["--data-dir", disk_dir_arg.as_str(), "address", "--json"],
        )?;
    }
    lines.push(BudgetLine {
        budget: "data_dir_bytes",
        value: dir_size(&disk_dir)?,
        limit: lim.data_dir_bytes,
        informational: false,
        soft: false,
    });

    // 5. GUI budgets (P5-T3, PLAN §2.3 / §11 P5-G): `gui_bench` (headless
    //    software renderer) against the real Home/Activity screens. The warm
    //    data dir is built in a SEPARATE process so the bench process's t0 is
    //    the true process start; the restore peak is informational only.
    let gui = target_dir(root)?.join("release").join("gui_bench");
    build(root, &gui, &["-p", "rl-gui"])?;
    // The warm dir is seeded by rl-core's `seed_warm_wallet` example (ledger
    // writes sit one layer below rl-core; `gui_bench` stays rl-core-only,
    // P5-A0). The seeder is idempotent — a present dir is reused.
    let seed = target_dir(root)?
        .join("release")
        .join("examples")
        .join("seed_warm_wallet");
    build(
        root,
        &seed,
        &["-p", "rl-core", "--example", "seed_warm_wallet"],
    )?;
    let warm = dir_arg(&work.join("gui-warm"))?;
    let _ = run_captured(&seed, &[warm.as_str()])?;
    let out = run_captured(&gui, &["--data-dir", warm.as_str()])?;
    lines.push(BudgetLine {
        budget: "gui_cold_start_ms",
        value: gui_value(&out, "gui_cold_start_ms")?,
        limit: lim.gui_cold_start_ms,
        informational: false,
        soft: true,
    });
    lines.push(BudgetLine {
        budget: "gui_rss_bytes",
        value: gui_value(&out, "gui_rss_bytes")?,
        limit: lim.gui_rss_bytes,
        informational: false,
        soft: false,
    });
    lines.push(BudgetLine {
        budget: "gui_max_frame_ms",
        value: gui_value(&out, "gui_max_frame_ms")?,
        limit: lim.gui_max_frame_ms,
        informational: false,
        soft: true,
    });
    lines.push(BudgetLine {
        budget: "gui_restore_peak_rss_bytes",
        value: gui_value(&out, "gui_restore_peak_rss_bytes")?,
        limit: 0, // informational: not a budget (limit unused)
        informational: true,
        soft: false,
    });

    Ok(lines)
}

fn dir_arg(dir: &Path) -> Result<String, String> {
    dir.to_str()
        .map(str::to_string)
        .ok_or_else(|| format!("non-UTF-8 path: {}", dir.display()))
}

/// One release build (idempotent; fail closed on error) plus the
/// built-binary check. `args` is the cargo tail after `build --release`
/// (P5-X1: folded `build_cli` / `build_gui` / `build_seed`, whose only
/// difference was that tail — the error message carries the full command
/// it ran).
fn build(root: &Path, bin: &Path, args: &[&str]) -> Result<(), String> {
    let cmd = format!("cargo build --release {}", args.join(" "));
    let out = Command::new("cargo")
        .current_dir(root)
        .args(["build", "--release"])
        .args(args)
        .output()
        .map_err(|e| format!("bench: failed to run cargo: {e}"))?;
    if !out.status.success() {
        let tail = tail_lines(&String::from_utf8_lossy(&out.stderr), 400);
        return Err(format!(
            "bench: {cmd} exited {}:\n{tail}",
            out.status.code().unwrap_or(-1)
        ));
    }
    if !bin.is_file() {
        return Err(format!("bench: built binary missing: {}", bin.display()));
    }
    Ok(())
}

/// Run a binary once and return its captured STDOUT (unlike `run_cli`, the
/// output is needed, not dropped — `gui_bench`'s stdout is numeric JSON only,
/// never secrets; the stderr tail goes into the error only).
fn run_captured(bin: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| format!("bench: failed to run {}: {e}", bin.display()))?;
    if !out.status.success() {
        let tail = tail_lines(&String::from_utf8_lossy(&out.stderr), 300);
        return Err(format!(
            "bench: {} {} exited {:?}:\n{tail}",
            bin.file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default(),
            args.join(" "),
            out.status.code()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Pull one measured value out of `gui_bench`'s JSON-line output: the line
/// whose `"budget"` is `budget`, from its `value_ms_or_bytes` or `value_bytes`
/// field. Fails closed on a missing line or an unparseable value.
fn gui_value(stdout: &str, budget: &str) -> Result<u64, String> {
    for line in stdout.lines() {
        let line = line.trim();
        let Some(payload) = line.strip_prefix('{').and_then(|l| l.strip_suffix('}')) else {
            continue;
        };
        if !payload.contains(&format!("\"budget\":\"{budget}\"")) {
            continue;
        }
        for key in ["\"value_ms_or_bytes\":", "\"value_bytes\":"] {
            if let Some((_, rest)) = payload.split_once(key)
                && let Some(num) = rest.split(',').next()
            {
                return num
                    .parse::<u64>()
                    .map_err(|e| format!("bench: gui_bench value for {budget}: {e}"));
            }
        }
        return Err(format!(
            "bench: gui_bench line for {budget} has no value field: {line}"
        ));
    }
    Err(format!(
        "bench: gui_bench reported no {budget} line (stdout had {} lines)",
        stdout.lines().count()
    ))
}

/// Run the CLI once; returns the wall-clock duration. Stdout is captured
/// and DROPPED (it can carry the one-time mnemonic — AGENTS.md rule 8);
/// the stderr tail is included in the error only (CLI errors are user-safe
/// text by contract and carry no secrets).
fn run_cli(cli: &Path, args: &[&str]) -> Result<Duration, String> {
    let start = Instant::now();
    let out = Command::new(cli)
        .args(args)
        .output()
        .map_err(|e| format!("bench: failed to run {}: {e}", cli.display()))?;
    let elapsed = start.elapsed();
    if !out.status.success() {
        let tail = tail_lines(&String::from_utf8_lossy(&out.stderr), 300);
        return Err(format!(
            "bench: rl-cli {} exited {:?}:\n{tail}",
            args.join(" "),
            out.status.code()
        ));
    }
    let _ = String::from_utf8_lossy(&out.stdout); // consumed, never logged
    Ok(elapsed)
}

/// Run the CLI under `/usr/bin/time -v`; returns the child's peak RSS in
/// bytes (kbytes × 1024). The `maxrss` comes from the kernel rusage, so it
/// is the exact peak of the command itself. On a non-zero exit only the
/// exit code is reported (the time report echoes the argv, which includes
/// the throwaway password).
fn run_rss(time_bin: &Path, cli: &Path, label: &str, args: &[&str]) -> Result<u64, String> {
    let out = Command::new(time_bin)
        .arg("-v")
        .arg(cli)
        .args(args)
        .output()
        .map_err(|e| format!("bench: failed to run {time_bin:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "bench: rl-cli {label} exited {:?} (peak RSS measurement aborted)",
            out.status.code()
        ));
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    match parse_maxrss_bytes(&stderr) {
        Some(b) => Ok(b),
        None => Err(format!(
            "bench: no `Maximum resident set size` line in {time_bin:?} output ({label}); \
             is /usr/bin/time GNU time? stderr: {stderr}"
        )),
    }
}

/// Peak RSS in bytes from a `/usr/bin/time -v` stderr capture. GNU time
/// prefixes every stat line with a tab, so lines are trimmed before
/// matching; non-GNU `time` (no such line) yields `None`.
fn parse_maxrss_bytes(stderr: &str) -> Option<u64> {
    for line in stderr.lines() {
        let line = line.trim_start();
        if let Some(rest) = line.strip_prefix("Maximum resident set size (kbytes):") {
            return rest.trim().parse::<u64>().ok()?.checked_mul(1024);
        }
    }
    None
}

/// Median of a sample list (odd count expected; even → upper median).
fn median_of(samples: &[u64]) -> u64 {
    let mut s = samples.to_vec();
    s.sort_unstable();
    s[s.len() / 2]
}

/// Total size in bytes of every regular file under `dir` (recursive,
/// hidden files included).
fn dir_size(dir: &Path) -> Result<u64, String> {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let entries =
            fs::read_dir(&next).map_err(|e| format!("bench: read {}: {e}", next.display()))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| format!("bench: read entry in {}: {e}", next.display()))?;
            let path = entry.path();
            let md = entry
                .metadata()
                .map_err(|e| format!("bench: metadata {}: {e}", path.display()))?;
            if md.is_dir() {
                stack.push(path);
            } else if md.is_file() {
                total = total.checked_add(md.len()).ok_or("bench: size overflow")?;
            }
        }
    }
    Ok(total)
}

/// Last `max` chars of `text` (error tails; never contains secrets — see
/// the module docs on what stderr can carry here).
fn tail_lines(text: &str, max: usize) -> String {
    let t = text.trim();
    if t.len() <= max {
        t.to_string()
    } else {
        let start = t.len() - max;
        format!("…{}", &t[start..])
    }
}

// ---------------------------------------------------------------------------
// tests

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_root() -> PathBuf {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        match manifest.parent() {
            Some(p) => p.to_path_buf(),
            None => panic!("xtask has no parent directory (bad CARGO_MANIFEST_DIR)"),
        }
    }

    fn xtask_bin() -> PathBuf {
        target_dir(&repo_root())
            .unwrap_or_else(|e| panic!("resolve the build dir: {e}"))
            .join("debug")
            .join("xtask")
    }

    fn spawn_xtask(args: &[&str], extra_env: &[(&str, &str)]) -> std::process::Output {
        let bin = xtask_bin();
        if !bin.is_file() {
            panic!("xtask binary not built at {}", bin.display());
        }
        let mut cmd = Command::new(&bin);
        cmd.args(args);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        match cmd.output() {
            Ok(o) => o,
            Err(e) => panic!("failed to spawn {bin:?}: {e}"),
        }
    }

    /// Regression: GNU time prefixes every stat line with a TAB — the
    /// parser must trim before matching (the real capture failed on the raw
    /// `\tMaximum…` line otherwise).
    #[test]
    fn parse_maxrss_handles_gnu_time_tab_prefix() {
        let stderr = "\
\tCommand being timed: \"rl-cli create\"
\tUser time (seconds): 0.17
\tMaximum resident set size (kbytes): 71424
\tExit status: 0
";
        assert_eq!(parse_maxrss_bytes(stderr), Some(71424 * 1024));
        assert_eq!(parse_maxrss_bytes("nothing useful"), None);
        // Unparseable number → None (fail closed, no silent zero).
        assert_eq!(
            parse_maxrss_bytes("Maximum resident set size (kbytes): oops"),
            None
        );
    }

    #[test]
    fn usage_requires_the_check_flag() {
        let o = spawn_xtask(&["bench"], &[]);
        assert_eq!(o.status.code(), Some(1), "no args must exit non-zero");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("usage"), "usage error expected, got: {err}");

        let o = spawn_xtask(&["bench", "--check", "extra"], &[]);
        assert_eq!(o.status.code(), Some(1), "extra args must exit non-zero");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("unexpected args"), "got: {err}");

        let o = spawn_xtask(&["bench", "--bogus"], &[]);
        assert_eq!(o.status.code(), Some(1), "unknown flag must exit non-zero");
    }

    /// Test-only overrides are exercised through the child's environment
    /// (`Command::env`), never in-process: edition 2024 makes
    /// `std::env::set_var`/`remove_var` unsafe, and unsafe is forbidden
    /// outside `rl-ghostrider` (AGENTS.md rule 4). A malformed override must
    /// fail hard before any measurement (fail closed, no build needed).
    #[test]
    fn malformed_env_override_is_a_hard_error() {
        let o = spawn_xtask(
            &["bench", "--check"],
            &[(ENV_COLD_START_MS, "not-a-number")],
        );
        assert!(!o.status.success(), "malformed override must fail the run");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(
            err.contains(ENV_COLD_START_MS),
            "variable named expected: {err}"
        );
        assert!(err.contains("not a u64 limit"), "got: {err}");
    }

    /// A valid numeric override flows env → `Limits`: with the test-only
    /// echo hook (`RL_BENCH_PRINT_LIMITS`) the resolved limits are printed
    /// without measuring, so this needs no release build.
    #[test]
    fn valid_env_override_reaches_the_limits() {
        let o = spawn_xtask(
            &["bench", "--check"],
            &[(ENV_RSS_BYTES, "1"), (ENV_PRINT_LIMITS, "1")],
        );
        assert!(o.status.success(), "echo hook must exit 0");
        let out = String::from_utf8_lossy(&o.stdout).into_owned();
        // The overridden RSS limit (1 byte) must be reflected; the other
        // limits stay at their documented defaults.
        assert!(
            out.contains("\"peak_rss_bytes\":1"),
            "override missing: {out}"
        );
        assert!(
            out.contains("\"cold_start_ms\":1000"),
            "default expected: {out}"
        );
        assert!(
            out.contains("\"first_address_ms\":2000"),
            "default expected: {out}"
        );
        assert!(
            out.contains("\"data_dir_bytes\":60000000"),
            "default expected: {out}"
        );
        // The P5-T3 GUI limits ride the same echo at their documented
        // defaults (PLAN §2.3).
        assert!(
            out.contains("\"gui_cold_start_ms\":1000"),
            "default expected: {out}"
        );
        assert!(
            out.contains("\"gui_rss_bytes\":150000000"),
            "default expected: {out}"
        );
        assert!(
            out.contains("\"gui_max_frame_ms\":16"),
            "default expected: {out}"
        );
    }

    /// A GUI limit override flows env → `Limits` like the CLI ones
    /// (P5-T3): the echo hook shows the overridden value.
    #[test]
    fn gui_limit_override_reaches_the_limits() {
        let o = spawn_xtask(
            &["bench", "--check"],
            &[(ENV_GUI_MAX_FRAME_MS, "42"), (ENV_PRINT_LIMITS, "1")],
        );
        assert!(o.status.success(), "echo hook must exit 0");
        let out = String::from_utf8_lossy(&o.stdout).into_owned();
        assert!(
            out.contains("\"gui_max_frame_ms\":42"),
            "override missing: {out}"
        );
    }

    /// P6-V38 (finding 070 item 3): the gate's bench entry never takes the
    /// print-only hook's success without measuring.
    #[test]
    fn gate_bench_refuses_the_print_only_hook() {
        let env = BTreeMap::from([(ENV_PRINT_LIMITS.to_string(), "1".to_string())]);
        let err = check_for_gate(&env).expect_err("the print hook must not pass the gate");
        assert!(err.contains(ENV_PRINT_LIMITS), "names the var: {err}");
    }

    /// P6-V38 (finding 070 item 3): nor a raised limit; both refusals come
    /// before any build or measurement.
    #[test]
    fn gate_bench_refuses_a_raised_limit() {
        let env = BTreeMap::from([(ENV_RSS_BYTES.to_string(), "999999999999".to_string())]);
        let err = check_for_gate(&env).expect_err("a raised limit must not pass the gate");
        assert!(err.contains(ENV_RSS_BYTES), "names the var: {err}");
        for v in [
            ENV_COLD_START_MS,
            ENV_FIRST_ADDRESS_MS,
            ENV_DATA_DIR_BYTES,
            ENV_GUI_COLD_START_MS,
            ENV_GUI_RSS_BYTES,
            ENV_GUI_MAX_FRAME_MS,
            ENV_PRINT_LIMITS,
        ] {
            assert!(is_override_var(v), "{v} is an override");
        }
        assert!(!is_override_var("RL_BENCH_LIMITS_NOTE"));
    }

    /// Informational lines (the restore's peak RSS, PLAN §2.3) are reported
    /// but never budgeted: an absurd value still passes and the JSON line
    /// carries the flag, not a limit.
    #[test]
    fn informational_lines_are_reported_not_budgeted() {
        let info = BudgetLine {
            budget: "gui_restore_peak_rss_bytes",
            value: u64::MAX,
            limit: 0,
            informational: true,
            soft: false,
        };
        assert!(info.pass(), "informational never misses");
        assert!(
            missed_budgets(std::slice::from_ref(&info)).is_empty(),
            "informational lines are not in the verdict"
        );
        let json = info.json_line();
        assert!(json.contains("\"informational\":true"), "got: {json}");
        assert!(
            !json.contains("\"limit\""),
            "no limit on an informational line: {json}"
        );
        // A hard line keeps its exact previous shape (gate report compat).
        let plain = BudgetLine {
            budget: "data_dir_bytes",
            value: 50_000_000,
            limit: 60_000_000,
            informational: false,
            soft: false,
        };
        assert_eq!(
            plain.json_line(),
            "{\"budget\":\"data_dir_bytes\",\"value_ms_or_bytes\":50000000,\"limit\":60000000,\"pass\":true}"
        );
    }

    /// The `gui_bench` JSON-line parser: picks the right line/field, fails
    /// closed on missing or malformed lines.
    #[test]
    fn gui_value_parses_the_bench_lines() {
        let stdout = "\
gui_bench: cold_start 437 ms, rss 88.2 MiB, max frame 3 ms, restore peak 63.1 MiB (informational)\n\
{\"budget\":\"gui_cold_start_ms\",\"value_ms_or_bytes\":437}\n\
{\"budget\":\"gui_rss_bytes\",\"value_ms_or_bytes\":88214528}\n\
{\"budget\":\"gui_max_frame_ms\",\"value_ms_or_bytes\":3}\n\
{\"budget\":\"gui_restore_peak_rss_bytes\",\"value_bytes\":63136416,\"informational\":true}\n";
        assert_eq!(gui_value(stdout, "gui_cold_start_ms").unwrap(), 437);
        assert_eq!(gui_value(stdout, "gui_rss_bytes").unwrap(), 88_214_528);
        assert_eq!(gui_value(stdout, "gui_max_frame_ms").unwrap(), 3);
        assert_eq!(
            gui_value(stdout, "gui_restore_peak_rss_bytes").unwrap(),
            63_136_416
        );
        assert!(
            gui_value(stdout, "no_such_budget").is_err(),
            "missing line fails closed"
        );
        assert!(
            gui_value("{\"budget\":\"gui_rss_bytes\"}\n", "gui_rss_bytes").is_err(),
            "no value field fails closed"
        );
        assert!(
            gui_value(
                "{\"budget\":\"gui_rss_bytes\",\"value_ms_or_bytes\":nan}\n",
                "gui_rss_bytes"
            )
            .is_err(),
            "unparseable value fails closed"
        );
    }

    /// The card's negative test (fast, in-process): a HARD budget value that
    /// reaches or exceeds its limit misses (strict `<`), so `check()` returns
    /// `Err` → non-zero exit; a value under the limit passes. This is the
    /// verdict half of "env override breaks a limit → non-zero exit" (the
    /// override half is `valid_env_override_reaches_the_limits`; the full
    /// end-to-end break is recorded in the commit comment).
    #[test]
    fn verdict_is_strict_and_detects_missed_budgets() {
        // Under the limit → pass.
        let pass = [BudgetLine {
            budget: "data_dir_bytes",
            value: 50_000_000,
            limit: 60_000_000,
            informational: false,
            soft: false,
        }];
        assert!(missed_budgets(&pass).is_empty(), "value < limit passes");
        // Exactly the limit → miss (strict upper bound).
        let at = [BudgetLine {
            budget: "data_dir_bytes",
            value: 60_000_000,
            limit: 60_000_000,
            informational: false,
            soft: false,
        }];
        assert_eq!(
            missed_budgets(&at),
            vec!["data_dir_bytes"],
            "value == limit misses"
        );
        // Over the limit → miss, named in the verdict — even with a soft
        // timing line also over its target (the soft one stays out).
        let over = [
            BudgetLine {
                budget: "cold_start_ms",
                value: 1500,
                limit: 1000,
                informational: false,
                soft: true,
            },
            BudgetLine {
                budget: "data_dir_bytes",
                value: 70_000_000,
                limit: 60_000_000,
                informational: false,
                soft: false,
            },
        ];
        assert_eq!(
            missed_budgets(&over),
            vec!["data_dir_bytes"],
            "only the missed hard budget is in the verdict"
        );
        assert_eq!(soft_over(&over), vec!["cold_start_ms"]);
    }

    /// Soft timing targets (PLAN §2.3, the owner, 11-16): a timing line over its
    /// target is recorded — `soft:true` on its JSON line, named in the
    /// stderr line — but never fails the run; a RAM line over its limit
    /// still does.
    #[test]
    fn timing_targets_are_soft_and_recorded() {
        let timing = [BudgetLine {
            budget: "cold_start_ms",
            value: 5000,
            limit: 1000,
            informational: false,
            soft: true,
        }];
        assert!(
            missed_budgets(&timing).is_empty(),
            "a timing target over its target never fails the run"
        );
        assert_eq!(soft_over(&timing), vec!["cold_start_ms"]);
        let json = timing[0].json_line();
        assert!(json.contains("\"soft\":true"), "got: {json}");
        assert!(json.contains("\"pass\":false"), "got: {json}");
        // A RAM line over its limit still fails the run.
        let rss = [BudgetLine {
            budget: "gui_rss_bytes",
            value: 200_000_000,
            limit: 150_000_000,
            informational: false,
            soft: false,
        }];
        assert_eq!(missed_budgets(&rss), vec!["gui_rss_bytes"]);
        assert!(soft_over(&rss).is_empty());
        // Mix: a soft line over its target plus a hard line within its limit
        // → the run passes, the soft miss is only recorded.
        let mixed = [
            BudgetLine {
                budget: "gui_max_frame_ms",
                value: 40,
                limit: 16,
                informational: false,
                soft: true,
            },
            BudgetLine {
                budget: "peak_rss_create_bytes",
                value: 80_000_000,
                limit: 150_000_000,
                informational: false,
                soft: false,
            },
        ];
        assert!(missed_budgets(&mixed).is_empty(), "soft miss alone passes");
        assert_eq!(soft_over(&mixed), vec!["gui_max_frame_ms"]);
    }
}
