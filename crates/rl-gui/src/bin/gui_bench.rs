#![forbid(unsafe_code)]
//! GUI budget bench (P5-T3, PLAN §2.3 rows `gui_*`, §11 P5-G — the owner's
//! sign-off 16): measures the three GUI rows headless with Slint's
//! software renderer against the REAL Home and Activity screens (P5-B1).
//! The two timing rows are soft targets (PLAN §2.3, the owner, 11-16):
//! measured and reported, never a pass/fail — the verdict lives in
//! `xtask bench --check`; the RAM row stays the enforced limit:
//!
//! | row                  | measured how                                                          |
//! |----------------------|-----------------------------------------------------------------------|
//! | `gui_cold_start_ms`  | process start → first rendered frame of Home on a warm data dir —     |
//! |                      | target < 1.0 s (recorded)                                             |
//! | `gui_rss_bytes`      | RSS after 10 s idle (limit < 150 MB)                                  |
//! | `gui_max_frame_ms`   | longest frame while scrolling all 5,000 Activity rows —               |
//! |                      | target < 16 ms (recorded)                                             |
//!
//! `gui_restore_peak_rss_bytes` is printed as an INFORMATIONAL line (PLAN §2.3:
//! "a restore's peak is reported, not budgeted").
//!
//! CLI:
//! - `gui_bench --prepare <dir>` — build the warm data dir once (idempotent):
//!   runs rl-core's `seed_warm_wallet` example as a subprocess (a wallet from
//!   `Core::create_wallet`, fixed test password, plus 5,000 ledger rows), then
//!   verifies the row count through `Core::history`. The seeder lives in
//!   rl-core because ledger writes sit one layer below it (PLAN §4.3), so this
//!   binary stays rl-core-only (P5-A0).
//! - `gui_bench --data-dir <dir>` — run the bench against a ready warm dir.
//! - `gui_bench` — same, with the default dir `<build dir>/gui-bench/warm` (the
//!   cargo build dir, `target/` by default — P6-E0);
//!   if it is missing this process prepares it first and the cold-start figure
//!   is then taken from the start of the measurement phase (a stderr caveat
//!   says so; `xtask bench` preps in a separate process so its figure is the
//!   true process-start time).
//!
//! One JSON line per measured value goes to stdout (the `xtask bench --check`
//! harness parses them); human notes go to stderr. The one-time BIP39 words
//! from `create_wallet` are captured and dropped — never printed (AGENTS.md
//! rule 8). No element search is used (dev-dependency territory): scrolling
//! drives the real Flickable through public `WindowEvent` dispatch —
//! `PointerScrolled` dispatches as a cancelled-phase wheel event, which the
//! Flickable applies as an immediate, clamped content jump (i-slint-core 1.18.1
//! `flickable.rs`), so one event = one deterministic 400 px scroll step.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use rl_core::Chain;
use rl_core::api::{Core, CoreConfig, HistoryQuery, RestoreSource, RestoreWallet, SecretString};
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize};

/// The row count of the warm data dir (PLAN §2.3: "5,000 rows").
pub const WARM_ROW_COUNT: u64 = 5_000;
/// Wallet name for the bench (ledger file `<dir>/regtest/wallets/w.sqlite`).
const WALLET_NAME: &str = "w";
/// Fixed test password for the bench wallet (throwaway literal, like the
/// `benchpw` of xtask bench; the dirs are scratch under the cargo build dir,
/// `target/` by default).
const TEST_PASSWORD: &str = "Gb6!wK3#rNy8";
/// The canonical BIP39 test vector (all-zero entropy) for the restore
/// sub-bench — test vocabulary only, no real key.
const VECTOR_12: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
/// Window size for the measurement (the `ui-shots` large size).
const WIN: (u32, u32) = (1024, 700);
/// One scroll step (logical px) per wheel event.
const SCROLL_STEP: f32 = 400.0;
/// Safety cap on scroll steps: content = 5,000 × Theme.s8 (48 px) ≈ 240,000 px,
/// so 700 × 400 px already over-covers the full list.
const MAX_SCROLL_STEPS: u32 = 700;
/// Self-check: at least this many frames must actually redraw while scrolling,
/// else the wheel events did not reach the list (wrong pointer target) and the
/// run fails instead of reporting a bogus 0 ms.
const MIN_SCROLLED_FRAMES: u32 = 5;
/// The pointer target: inside the Activity list (window 1024×700; the list
/// spans roughly y 150–684 below the header/chips row).
const POINTER: LogicalPosition = LogicalPosition::new(512.0, 350.0);

/// What this invocation does.
#[derive(Debug)]
enum Mode {
    /// Build (or verify) the warm data dir, then exit.
    Prepare(PathBuf),
    /// Run the bench against an existing warm data dir.
    Run {
        data_dir: PathBuf,
        /// True when the default dir was requested (bare run): a missing dir
        /// is prepared in-process before measuring.
        default_dir: bool,
    },
    /// Print the usage line and exit.
    Help,
}

const USAGE: &str = "usage: gui_bench [--prepare <dir> | --data-dir <dir>]";

fn parse_args(args: &[String]) -> Result<Mode, String> {
    match args.first().map(String::as_str) {
        Some("--prepare") => {
            let dir = args.get(1).ok_or("--prepare needs a dir")?;
            if dir.is_empty() {
                return Err("--prepare dir must not be empty".into());
            }
            Ok(Mode::Prepare(PathBuf::from(dir)))
        }
        Some("--data-dir") => {
            let dir = args.get(1).ok_or("--data-dir needs a dir")?;
            if dir.is_empty() {
                return Err("--data-dir dir must not be empty".into());
            }
            Ok(Mode::Run {
                data_dir: PathBuf::from(dir),
                default_dir: false,
            })
        }
        Some("-h") | Some("--help") => Ok(Mode::Help),
        Some(other) => Err(format!("unknown argument `{other}` — {USAGE}")),
        None => Ok(Mode::Run {
            data_dir: default_base()?.join("warm"),
            default_dir: true,
        }),
    }
}

/// The bench's scratch root: `<build dir>/gui-bench` (build area, gitignored
/// in the default `target/`).
fn default_base() -> Result<PathBuf, String> {
    Ok(build_dir()?.join("gui-bench"))
}

/// The cargo build dir (P6-E0): `$CARGO_TARGET_DIR` if set (a relative value
/// resolves against the current dir), else the folder above the running exe's
/// profile dir (`current_exe()` → `…/<build dir>/<profile>/gui_bench`).
fn build_dir() -> Result<PathBuf, String> {
    match std::env::var_os("CARGO_TARGET_DIR") {
        Some(v) if !v.is_empty() => {
            let p = PathBuf::from(v);
            Ok(if p.is_relative() {
                std::env::current_dir()
                    .map_err(|e| format!("current dir: {e}"))?
                    .join(p)
            } else {
                p
            })
        }
        _ => {
            let exe = std::env::current_exe().map_err(|e| format!("current exe: {e}"))?;
            let profile = exe
                .parent()
                .ok_or_else(|| format!("exe has no profile dir: {}", exe.display()))?;
            Ok(profile
                .parent()
                .ok_or_else(|| format!("exe has no build dir: {}", profile.display()))?
                .to_path_buf())
        }
    }
}

/// The wallet's ledger file (B1 layout, as in rl-core's api_gui tests).
fn ledger_path(data_dir: &Path) -> PathBuf {
    data_dir
        .join("regtest")
        .join("wallets")
        .join(format!("{WALLET_NAME}.sqlite"))
}

/// Ready = the wallet's ledger file exists (prepare is idempotent on it).
fn dir_ready(data_dir: &Path) -> bool {
    ledger_path(data_dir).is_file()
}

fn main() -> ExitCode {
    let proc_start = Instant::now();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = match parse_args(&args) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("gui_bench: {e}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("gui_bench: build tokio runtime: {e}");
            return ExitCode::from(2);
        }
    };

    match mode {
        Mode::Help => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Mode::Prepare(dir) => match rt.block_on(prepare(&dir)) {
            Ok(n) => {
                println!("prepared {}: {n} ledger rows", dir.display());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("gui_bench: {e}");
                ExitCode::from(2)
            }
        },
        Mode::Run {
            data_dir,
            default_dir,
        } => {
            let t0 = if !dir_ready(&data_dir) {
                if !default_dir {
                    eprintln!(
                        "gui_bench: warm data dir not ready at {} — run `gui_bench --prepare {}` first",
                        data_dir.display(),
                        data_dir.display()
                    );
                    return ExitCode::from(2);
                }
                eprintln!(
                    "gui_bench: preparing the default warm data dir at {} (this run's \
                     cold_start_ms is measured from the start of the measurement phase, \
                     not process start)",
                    data_dir.display()
                );
                if let Err(e) = rt.block_on(prepare(&data_dir)) {
                    eprintln!("gui_bench: {e}");
                    return ExitCode::from(2);
                }
                Instant::now()
            } else {
                proc_start
            };
            match measure(&rt, &data_dir, t0) {
                Ok(m) => {
                    println!(
                        "{}",
                        format_line("gui_cold_start_ms", "value_ms_or_bytes", m.cold_start_ms)
                    );
                    println!(
                        "{}",
                        format_line("gui_rss_bytes", "value_ms_or_bytes", m.rss_idle_bytes)
                    );
                    println!(
                        "{}",
                        format_line("gui_max_frame_ms", "value_ms_or_bytes", m.max_frame_ms)
                    );
                    println!(
                        "{{\"budget\":\"gui_restore_peak_rss_bytes\",\"value_bytes\":{},\
                         \"informational\":true}}",
                        m.restore_peak_rss
                    );
                    eprintln!(
                        "gui_bench: cold_start {m2:.0} ms, rss {rss:.1} MiB, max frame {f:.0} ms, \
                         restore peak {r:.1} MiB (informational)",
                        m2 = m.cold_start_ms,
                        rss = m.rss_idle_bytes as f64 / 1_048_576.0,
                        f = m.max_frame_ms,
                        r = m.restore_peak_rss as f64 / 1_048_576.0
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("gui_bench: {e}");
                    ExitCode::from(2)
                }
            }
        }
    }
}

/// One JSON value line: `{"budget":…,"value_ms_or_bytes"|"value_bytes":N}`.
fn format_line(budget: &str, field: &str, value: u64) -> String {
    format!("{{\"budget\":\"{budget}\",\"{field}\":{value}}}")
}

// ---------------------------------------------------------------------------
// the warm data dir (decision 3)

/// Build the warm data dir: rl-core's `seed_warm_wallet` example (run as a
/// subprocess) seeds a wallet plus `WARM_ROW_COUNT` synthetic funding rows —
/// ledger writes sit one layer below rl-core (PLAN §4.3), so the seeder lives
/// there and this binary stays rl-core-only (P5-A0). Idempotent: an existing
/// dir is verified, not re-seeded. Returns the ledger row count.
pub async fn prepare(data_dir: &Path) -> Result<u64, String> {
    if !dir_ready(data_dir) {
        run_seeder(data_dir)?;
    }
    verify_rows(data_dir).await
}

/// The seeder subprocess: `cargo run -p rl-core --example seed_warm_wallet
/// -- <dir> <rows>` from the workspace root. Its stdout carries no secrets
/// (one status line); the stderr tail goes into the error only.
fn run_seeder(data_dir: &Path) -> Result<(), String> {
    let root = workspace_root()?;
    let dir = data_dir
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 path: {}", data_dir.display()))?;
    let out = std::process::Command::new("cargo")
        .current_dir(root)
        .args([
            "run",
            "-p",
            "rl-core",
            "--example",
            "seed_warm_wallet",
            "--",
            dir,
            &WARM_ROW_COUNT.to_string(),
        ])
        .output()
        .map_err(|e| format!("failed to run cargo (seed_warm_wallet): {e}"))?;
    if !out.status.success() {
        let tail = tail_lines(&String::from_utf8_lossy(&out.stderr), 300);
        return Err(format!(
            "seed_warm_wallet exited {:?}:\n{tail}",
            out.status.code()
        ));
    }
    Ok(())
}

/// The workspace root: walk up from the CWD looking for `crates/rl-core`;
/// fall back to the binary's location (`<root>/target/<profile>/gui_bench`).
fn workspace_root() -> Result<PathBuf, String> {
    let mut dir = std::env::current_dir().map_err(|e| format!("current dir: {e}"))?;
    loop {
        if dir.join("crates/rl-core/Cargo.toml").is_file() {
            return Ok(dir);
        }
        match dir.parent() {
            Some(p) => dir = p.to_path_buf(),
            None => break,
        }
    }
    let exe = std::env::current_exe().map_err(|e| format!("current exe: {e}"))?;
    let mut p = exe.as_path();
    for _ in 0..3 {
        p = match p.parent() {
            Some(p) => p,
            None => break,
        };
    }
    if p.join("crates/rl-core/Cargo.toml").is_file() {
        return Ok(p.to_path_buf());
    }
    Err(format!(
        "cannot locate the workspace root (looked up from {} and {})",
        std::env::current_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|e| format!("<unknown: {e}>")),
        exe.display()
    ))
}

/// The last `n` chars of a log tail (for error messages).
fn tail_lines(text: &str, max_chars: usize) -> String {
    let mut lines: Vec<&str> = text.lines().rev().take(10).collect();
    lines.reverse();
    let tail = lines.join("\n");
    if tail.len() <= max_chars {
        tail
    } else {
        tail.chars()
            .rev()
            .take(max_chars)
            .collect::<String>()
            .chars()
            .rev()
            .collect()
    }
}

/// Reopen the Core on an already-prepared dir and count the ledger rows.
async fn verify_rows(data_dir: &Path) -> Result<u64, String> {
    let core = Core::start(core_config(data_dir)).map_err(|e| format!("Core::start: {e}"))?;
    let rows = core
        .history(HistoryQuery {
            limit: None,
            ..HistoryQuery::default()
        })
        .await;
    core.shutdown().await;
    Ok(rows.len() as u64)
}

fn core_config(data_dir: &Path) -> CoreConfig {
    CoreConfig {
        data_dir: data_dir.to_path_buf(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    }
}

// ---------------------------------------------------------------------------
// the measurement

/// The two timing targets + the RAM limit + the informational
/// restore peak.
struct Measures {
    cold_start_ms: u64,
    rss_idle_bytes: u64,
    max_frame_ms: u64,
    restore_peak_rss: u64,
}

/// Run the full bench: Home cold start → 10 s idle RSS → 5,000-row scroll →
/// restore peak. `t0` is the process start (or the measurement-phase start
/// when this process also prepared the dir — see `main`).
fn measure(rt: &tokio::runtime::Runtime, data_dir: &Path, t0: Instant) -> Result<Measures, String> {
    // --- 1. The Core phase (part of the cold start): start on the warm dir,
    // snapshot, pull ALL history rows, release the process slot.
    let (snap, rows) = rt
        .block_on(async {
            let core =
                Core::start(core_config(data_dir)).map_err(|e| format!("Core::start: {e}"))?;
            let snap = core.snapshot();
            let rows = core
                .history(HistoryQuery {
                    limit: None,
                    ..HistoryQuery::default()
                })
                .await;
            core.shutdown().await;
            Ok::<_, String>((snap, rows))
        })
        .map_err(|e| format!("core phase: {e}"))?;
    if rows.len() as u64 != WARM_ROW_COUNT {
        return Err(format!(
            "warm dir has {} rows, expected {WARM_ROW_COUNT}",
            rows.len()
        ));
    }

    // --- 2. The real view models (P5-B1): one snapshot flush for Home, all
    // rows through ActivityVm (its `visible()` formats them for the screen).
    let now = rl_gui::vm::home::unix_now();
    let flush = rl_gui::events::snapshot_to_flush(snap);
    let mut home = rl_gui::vm::home::HomeVm::default();
    home.apply_flush(&flush);
    let mut act = rl_gui::vm::activity::ActivityVm::new();
    act.enter();
    act.apply_page(None, &rows);

    // --- 3. First rendered frame of Home (the software platform is installed
    // here, once — the Fable 047 single-platform-per-process rule, as in ui_shots).
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(SoftwarePlatform(window.clone())))
        .map_err(|e| format!("set platform: {e}"))?;
    let app = rl_gui::App::new().map_err(|e| format!("build App: {e}"))?;
    app.global::<rl_gui::Theme>().set_dark(false);
    app.global::<rl_gui::Router>()
        .set_route(rl_gui::vm::router::Screen::Home.discriminant());
    rl_gui::vm::home::sync_to_global(&app, &home, now);
    rl_gui::vm::activity::sync_to_global(&app, &act, now);
    app.show().map_err(|e| format!("show: {e}"))?;
    window.set_size(PhysicalSize::new(WIN.0, WIN.1));
    window.request_redraw();
    slint::platform::update_timers_and_animations();
    let mut buf = vec![PremultipliedRgbaColor::default(); (WIN.0 * WIN.1) as usize];
    let drew = window.draw_if_needed(|r| {
        let _ = r.render(&mut buf, WIN.0 as usize);
    });
    if !drew {
        return Err("the first Home frame did not render (software window)".into());
    }
    let cold_start_ms = ceil_ms(t0.elapsed());

    // --- 4. RAM steady state: RSS after 10 s idle (PLAN §2.3 "RAM steady").
    let rss_before = current_rss_bytes()?;
    std::thread::sleep(Duration::from_secs(10));
    let rss_idle = current_rss_bytes()?.max(rss_before);

    // --- 5. UI-thread stalls: the longest frame while scrolling every row.
    app.global::<rl_gui::Router>()
        .set_route(rl_gui::vm::router::Screen::Activity.discriminant());
    let max_frame = scroll_max_frame_ms(&window, &app, &mut buf)?;

    // --- 6. Informational: the peak RSS of a restore (reported, not budgeted).
    let restore_peak_rss = restore_peak_rss(rt)?;

    Ok(Measures {
        cold_start_ms,
        rss_idle_bytes: rss_idle,
        max_frame_ms: max_frame,
        restore_peak_rss,
    })
}

/// The software platform: hands out the single window the bench renders into
/// (same shape as ui_shots').
struct SoftwarePlatform(Rc<MinimalSoftwareWindow>);

impl Platform for SoftwarePlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

/// Scroll the Activity list to the bottom; returns the longest frame (ms,
/// rounded up). Each iteration is one UI-thread frame: the wheel event, the
/// timer/animation tick and the repaint. The run fails closed when the wheel
/// events never reached the list (fewer than `MIN_SCROLLED_FRAMES` redraws).
fn scroll_max_frame_ms(
    window: &Rc<MinimalSoftwareWindow>,
    app: &rl_gui::App,
    buf: &mut Vec<PremultipliedRgbaColor>,
) -> Result<u64, String> {
    let w = app.window();
    // Move the pointer over the list first (hover engages the rows).
    w.dispatch_event(WindowEvent::PointerMoved { position: POINTER });

    // One UI-thread frame: the timer/animation tick and the repaint. The
    // frame's duration is measured around whatever work happened just before
    // (the first frame: the route change; each scroll step: the wheel event).
    let frame = |buf: &mut Vec<PremultipliedRgbaColor>| -> bool {
        slint::platform::update_timers_and_animations();
        window.draw_if_needed(|r| {
            let _ = r.render(buf, WIN.0 as usize);
        })
    };

    let start = Instant::now();
    if !frame(buf) {
        return Err("the Activity first frame did not render after the route change".into());
    }
    let mut max = Instant::now() - start;
    let mut drawn = 1u32;

    for _ in 0..MAX_SCROLL_STEPS {
        let start = Instant::now();
        w.dispatch_event(WindowEvent::PointerScrolled {
            position: POINTER,
            delta_x: 0.0,
            delta_y: -SCROLL_STEP,
        });
        let drew = frame(buf);
        if Instant::now() - start > max {
            max = Instant::now() - start;
        }
        if drew {
            drawn += 1;
        } else if drawn >= MIN_SCROLLED_FRAMES {
            // Nothing redrew: the list is clamped at its bottom — settled.
            break;
        }
    }
    if drawn < MIN_SCROLLED_FRAMES {
        return Err(format!(
            "scroll did not engage: only {drawn} frame(s) redrew (the wheel events \
             should hit the Activity list at {POINTER:?})"
        ));
    }
    Ok(ceil_ms(max))
}

/// Peak RSS (bytes) of a wallet restore (BIP39 vector, fixed test password) in
/// a scratch dir under the bench root. Informational only (PLAN §2.3). The
/// restore writes the wallet and returns without awaiting a network scan
/// (rl-core's api_gui restore tests complete offline), so this is a local,
/// bounded measurement.
fn restore_peak_rss(rt: &tokio::runtime::Runtime) -> Result<u64, String> {
    let base = default_base().map_err(|e| format!("current dir: {e}"))?;
    let dir = base.join("restore");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let peak = rt
        .block_on(async {
            let mut peak = current_rss_bytes().map_err(|e| format!("rss: {e}"))?;
            let core = Core::start(core_config(&dir))
                .map_err(|e| format!("Core::start (restore): {e}"))?;
            peak = peak.max(current_rss_bytes().map_err(|e| format!("rss: {e}"))?);
            core.restore_wallet(RestoreWallet {
                name: WALLET_NAME.into(),
                password: SecretString::new(TEST_PASSWORD.to_string()),
                source: RestoreSource::Mnemonic {
                    words: VECTOR_12.to_string(),
                    passphrase: None,
                },
                birthday: None,
            })
            .await
            .map_err(|e| format!("restore_wallet: {e}"))?;
            peak = peak.max(current_rss_bytes().map_err(|e| format!("rss: {e}"))?);
            core.shutdown().await;
            Ok::<u64, String>(peak)
        })
        .map_err(|e| format!("restore sub-bench: {e}"))?;
    let _ = std::fs::remove_dir_all(&dir); // scratch; keep the bench root clean
    Ok(peak)
}

/// Current process RSS in bytes (`/proc/self/status` VmRSS, kbytes × 1024).
fn current_rss_bytes() -> Result<u64, String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|e| format!("read /proc/self/status: {e}"))?;
    for line in status.lines() {
        if let Some(v) = line.strip_prefix("VmRSS:") {
            let kb: u64 = v
                .trim()
                .trim_end_matches("kB")
                .trim()
                .parse()
                .map_err(|e| format!("parse VmRSS `{v:?}`: {e}"))?;
            return Ok(kb * 1024);
        }
    }
    Err("no VmRSS line in /proc/self/status".into())
}

/// Wall duration → whole milliseconds, rounded up (a 16.1 ms frame must not
/// report 16). `try_from` over the u128 nanos space: overflow means a
/// duration longer than ~584 billion years, which can only mean a broken
/// clock — report `u64::MAX` and let the budget comparison fail closed.
fn ceil_ms(d: Duration) -> u64 {
    u64::try_from(d.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------------------
// tests

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: arg parsing is strict (unknown flags fail; both dir forms
    /// need a non-empty value).
    #[test]
    fn args_parse_strictly() {
        assert!(matches!(
            parse_args(&["--prepare".into(), "d".into()]),
            Ok(Mode::Prepare(p)) if p.as_path() == "d"
        ));
        assert!(matches!(
            parse_args(&["--data-dir".into(), "d".into()]),
            Ok(Mode::Run {
                default_dir: false,
                ..
            })
        ));
        assert!(parse_args(&["--prepare".into()]).is_err());
        assert!(parse_args(&["--prepare".into(), "".into()]).is_err());
        assert!(parse_args(&["bogus".into()]).is_err());
    }

    /// Round-up semantics: the budget comparisons are strict, so a sub-ms
    /// remainder must never hide a budget miss.
    #[test]
    fn ceil_ms_rounds_up() {
        assert_eq!(ceil_ms(Duration::from_millis(16)), 16);
        assert_eq!(
            ceil_ms(Duration::from_millis(15) + Duration::from_nanos(1)),
            16
        );
        assert_eq!(ceil_ms(Duration::ZERO), 0);
    }

    /// The value line is exactly what `xtask bench --check` parses.
    #[test]
    fn json_line_shape() {
        assert_eq!(
            format_line("gui_max_frame_ms", "value_ms_or_bytes", 3),
            "{\"budget\":\"gui_max_frame_ms\",\"value_ms_or_bytes\":3}"
        );
    }

    /// The card's unit test: the warm dir carries exactly 5,000 rows and the
    /// wallet shows a balance (one Core runtime per process — single test).
    #[test]
    fn prepare_seeds_exactly_5000_rows() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir()
                .join(format!("rl-gui-bench-prep-{}-{nanos}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);

            let n = prepare(&dir).await.expect("prepare");
            assert_eq!(n, WARM_ROW_COUNT);
            // Idempotent: a second prepare verifies instead of re-seeding.
            let n2 = prepare(&dir).await.expect("re-prepare");
            assert_eq!(n2, WARM_ROW_COUNT);

            let core = Core::start(core_config(&dir)).expect("Core::start");
            let snap = core.snapshot();
            let rows = core
                .history(HistoryQuery {
                    limit: None,
                    ..HistoryQuery::default()
                })
                .await;
            assert_eq!(rows.len(), WARM_ROW_COUNT as usize, "ledger row count");
            assert!(
                snap.balances.confirmed_sats > 0,
                "funded wallet must show a confirmed balance"
            );
            // Header times landed (subtitles vary, none is the "—" zero).
            assert!(
                rows.iter().all(|r| r.timestamp > 0),
                "every row carries its header time"
            );
            core.shutdown().await;
            let _ = std::fs::remove_dir_all(&dir);
        });
    }
}
