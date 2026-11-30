#![forbid(unsafe_code)]
//! Headless PNG screenshots of every screen (P5-T2, PLAN §7.5 point 4).
//!
//! Renders each screen in the registry (the `shots` module pulled in below) with Slint's
//! software renderer — at 1024x700 and at the window minimum size read from `theme.slint`, in
//! light and dark — and writes four PNGs per screen plus a `manifest.json` to
//! `<build dir>/ui-shots/<name>-<theme>-<w>x<h>.png` (the cargo build dir,
//! `target/` by default — P6-E0). The tool prints the output dir it used.
//!
//! `cargo xtask ui-shots [--screen <name>]` — no flag renders every screen.
//!
//! P6-W6a (Fable 030): every app scene renders THROUGH the real bootstrap, in one of
//! two worlds (P6-W6a-F1). The offline world is W6a's scripted Core — one dead
//! `connect` entry: the Core dials it, reaches nothing, and reports what it observed —
//! serving the scenes that need no chain data (welcome, onboarding, lock, settings,
//! about, kits, receive), with the fiat price toggle switched OFF through the
//! product's own setting so no shot makes a price-service call. The data scenes run
//! the live regtest world (`Chain::Regtest` against the regtest harness; its P2P
//! ports arrive through `RL_SHOTS_REGTEST_PORTS`) with the wallet created through
//! onboarding, funded by the harness, and real sends feeding the lists and sheets.
//! Each scene's render() drives the product's lifecycle through the shared `shots::ShotCtx`;
//! the kit scenes stop the app and render standalone galleries. A data scene with no
//! harness prints `E2E-SKIP:` and renders nothing (the live-suite convention).
//!
//! The platform is installed here, and only here, once per process. The render functions in
//! `shots` stay platform-free, so this tool and any `i-slint-backend-testing` test binary
//! (a different process) never install two platforms in one process (Fable 047). Fonts come
//! from the embedded Inter weights (S0), so output does not depend on system fonts, and a shot
//! that shows seed words or a key uses the BIP39 test vector only (decision 4).

#[path = "../shots/mod.rs"]
mod shots;

use slint::ComponentHandle;
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};
use slint::platform::{EventLoopProxy, Platform, WindowAdapter};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The scene the main thread is rendering right now (index into `shots::SCREENS`); the
/// watchdog prints it when it fires so the handoff names the wedging scene.
static CURRENT_SHOT: AtomicUsize = AtomicUsize::new(0);

/// A scene that wedges the main thread on a lock (a hard block) never returns — no
/// `Result` can catch it, and the run would hang forever with the harness left up. The
/// watchdog below kills the run once the tick counter (`shots::LIVENESS`) freezes long
/// enough that no legitimate phase (world bootstrap, a 180 s pump) could still be running.
const WEDGE_LIMIT_SECS: u64 = 600;

/// The cargo build dir (P6-E0): `$CARGO_TARGET_DIR` if set (a relative value
/// resolves against the current dir), else the folder above the running exe's
/// profile dir (`current_exe()` → `…/<build dir>/<profile>/ui_shots`).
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

/// The software platform: hands out the single window the tool renders into.
struct SoftwarePlatform(Rc<MinimalSoftwareWindow>);

/// The platform's event-loop proxy. The tool runs no event loop (it drives ticks by hand),
/// so `slint::invoke_from_event_loop` — which the product's Core door-result closures use
/// to apply a draft / confirm / sheet close — would fail with `NoEventLoopProvider`. The
/// proxy enqueues the closures in the shots' manual queue instead; the world's tick drains
/// them each tick, on the main thread, exactly where the real event loop would have run
/// them.
struct ShotEventLoopProxy;

impl EventLoopProxy for ShotEventLoopProxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        // Nothing to quit: the tool exits by finishing its renders.
        Ok(())
    }

    fn invoke_from_event_loop(
        &self,
        event: Box<dyn FnOnce() + Send>,
    ) -> Result<(), slint::EventLoopError> {
        shots::queue_event(event);
        Ok(())
    }
}

impl Platform for SoftwarePlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(ShotEventLoopProxy))
    }
}

/// What to render: every screen, or just the one named by `--screen`.
#[derive(PartialEq)]
enum Target {
    All,
    One(String),
    Help,
}

/// `(theme name, dark flag)` in the fixed render order.
const THEMES: [(&str, bool); 2] = [("light", false), ("dark", true)];

/// The larger window size; the smaller one is the theme's minimum, read at runtime.
const LARGE: (u32, u32) = (1024, 700);

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let target = parse_target(&args)?;
    if target == Target::Help {
        println!("usage: cargo xtask ui-shots [--screen <name>]");
        return Ok(());
    }

    // One platform and one software window for the whole process. `new` already returns an
    // `Rc` (Slint windows are reference-counted), so no extra wrapper.
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(SoftwarePlatform(window.clone())))
        .map_err(|e| format!("set platform: {e}"))?;

    // P6-W6a: the shared shot world for the whole run — a temp data dir and a scripted
    // fake Core (one dead connect entry). Each app scene's render() drives the
    // product's lifecycle through it (see `shots::ShotCtx`); the kit scenes stop the
    // app and render standalone galleries.
    let mut ctx = shots::ShotCtx::new().map_err(|e| format!("shot world: {e}"))?;

    // Window minimum size from the theme tokens (theme.slint), read off a throwaway shell.
    let (min_w, min_h) = min_window_size()?;
    let sizes = [(LARGE.0, LARGE.1), (min_w, min_h)];

    // P6-THEMES: `RL_SHOTS_SCHEME` picks the colour scheme; a non-default one renders into
    // its own directory so the Classic baseline is untouched.
    if let Ok(v) = std::env::var("RL_SHOTS_SCHEME")
        && rl_gui::config::Scheme::from_name(v.trim()).is_none()
    {
        return Err(format!(
            "RL_SHOTS_SCHEME must be classic, blue or ink (got {v:?})"
        ));
    }
    if let Ok(v) = std::env::var("RL_SHOTS_LANG")
        && rl_gui::config::Language::from_name(v.trim()).is_none()
    {
        return Err(format!("RL_SHOTS_LANG: no language {v:?}"));
    }
    let scheme = shots::scheme();
    let mut out_name = match scheme {
        rl_gui::config::Scheme::Classic => "ui-shots".to_string(),
        other => format!("ui-shots-{}", other.as_str()),
    };
    if shots::language() != rl_gui::config::Language::English {
        out_name = format!("{out_name}-{}", shots::language().as_str());
    }
    let dir = build_dir()
        .map_err(|e| format!("build dir: {e}"))?
        .join(out_name);
    println!("ui-shots: colour scheme {}", scheme.label());
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    println!("ui-shots: output dir {}", dir.display());

    // Validate `--screen` up front against the registry so an unknown name fails fast; the
    // render loop below then just skips screens that don't match.
    let available: Vec<String> = shots::SCREENS.iter().map(|s| s.name.to_string()).collect();
    let want: Option<String> = match &target {
        Target::One(name) => {
            if !available.contains(name) {
                return Err(format!(
                    "unknown --screen `{name}`; available: {}",
                    available.join(", ")
                ));
            }
            Some(name.clone())
        }
        _ => None,
    };
    let mut manifest: Vec<(String, &'static str, Vec<File>)> = Vec::new();
    // The wedge watchdog (see `WEDGE_LIMIT_SECS`): a frozen tick counter means the main
    // thread is blocked inside a scene; the watchdog ends the run with the PNGs written
    // so far instead of hanging the harness up forever. It SIGKILLs its own pid: a panic
    // on this thread does NOT end the process on this toolchain (verified: a background
    // panic is reported and the run continues), and `process::exit` is disallowed by the
    // workspace lints.
    match std::thread::Builder::new().name("shots-watchdog".into()).spawn(|| {
        let mut last = shots::LIVENESS.load(Ordering::Relaxed);
        let mut stale_since = Instant::now();
        loop {
            std::thread::sleep(Duration::from_secs(5));
            let now = shots::LIVENESS.load(Ordering::Relaxed);
            if now != last {
                last = now;
                stale_since = Instant::now();
                continue;
            }
            if stale_since.elapsed() >= Duration::from_secs(WEDGE_LIMIT_SECS) {
                let name = shots::SCREENS
                    .get(CURRENT_SHOT.load(Ordering::Relaxed))
                    .map(|s| s.name)
                    .unwrap_or("<unknown>");
                eprintln!(
                    "ui-shots: RUN-WEDGE on `{name}` — the main thread has made no ticks for {WEDGE_LIMIT_SECS}s (liveness frozen at {last}); the scene wedged on a lock and cannot return; ending the run with the PNGs written so far (tear the regtest harness down separately)"
                );
                // A panic on this thread does NOT end the process (verified on this
                // toolchain: a background panic is reported and the run continues), and
                // `process::exit` is disallowed by the workspace lints — SIGKILL our own
                // pid; it cannot be caught, so the run always ends.
                let pid = std::process::id();
                let _ = std::process::Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .status();
            }
        }
    }) {
        Ok(_) => {}
        Err(e) => eprintln!(
            "ui-shots: cannot spawn the wedge watchdog ({e}); a wedging scene will hang the run"
        ),
    }
    'outer: for (idx, shot) in shots::SCREENS.iter().enumerate() {
        CURRENT_SHOT.store(idx, Ordering::Relaxed);
        if want.as_deref().is_some_and(|w| w != shot.name) {
            continue;
        }
        // P6-W6a-F1: the data scenes run on the regtest world (harness ports passed
        // through RL_SHOTS_REGTEST_PORTS). Without one they print E2E-SKIP (the
        // live-suite convention) and contribute no PNGs; the offline scenes still
        // render.
        if shot.world == shots::ShotWorld::Regtest && !ctx.has_regtest() {
            println!(
                "E2E-SKIP: {} (no regtest harness — RL_SHOTS_REGTEST_PORTS unset)",
                shot.name
            );
            continue;
        }
        let mut files = Vec::new();
        for (theme, dark) in THEMES {
            for (w, h) in sizes {
                let buf = match (shot.render)(&mut ctx, &window, dark, w, h) {
                    Ok(b) => b,
                    Err(e) => {
                        let msg = format!("{} @ {}x{} {}: {e}", shot.name, theme, w, h);
                        if shot.world == shots::ShotWorld::Regtest {
                            // A data scene that cannot reach its state (a harness
                            // under load, a step that timed out) renders nothing but
                            // does not abort the run: the remaining scenes still
                            // produce their evidence, and the failure is listed in
                            // the handoff with its reason. Offline scenes are
                            // deterministic — an error there is a real regression
                            // and still aborts.
                            println!("SCENE-FAIL: {msg}");
                            continue 'outer;
                        }
                        return Err(msg);
                    }
                };
                let fname = format!("{}-{}-{}x{}.png", shot.name, theme, w, h);
                let fpath = dir.join(&fname);
                encode_png(&fpath, w, h, &buf).map_err(|e| format!("{fname}: {e}"))?;
                println!("wrote {fname} ({}x{}, {} colours)", w, h, distinct(&buf));
                files.push(File {
                    path: fname,
                    theme,
                    width: w,
                    height: h,
                });
            }
        }
        manifest.push((shot.name.to_string(), phase_label(shot.phase), files));
    }

    write_manifest(&dir.join("manifest.json"), &manifest)
        .map_err(|e| format!("write manifest.json: {e}"))?;
    println!(
        "wrote {} ({} screens)",
        dir.join("manifest.json").display(),
        manifest.len()
    );
    Ok(())
}

/// Parse `--screen <name>` / `-h`; no flag means every screen. Only the first argument is
/// considered (each recognised form returns immediately).
fn parse_target(args: &[String]) -> Result<Target, String> {
    match args.first().map(String::as_str) {
        Some("--screen") => {
            let value = args.get(1).ok_or("--screen needs a name")?;
            if value.is_empty() {
                return Err("--screen name must not be empty".into());
            }
            Ok(Target::One(value.clone()))
        }
        Some("-h") | Some("--help") => Ok(Target::Help),
        Some(other) => Err(format!(
            "unknown argument `{other}` — usage: cargo xtask ui-shots [--screen <name>]"
        )),
        None => Ok(Target::All),
    }
}

/// The window minimum size from the theme tokens, read off a throwaway shell (dropped before
/// return). Reads the real `Theme` so the shots track `theme.slint` if it changes.
fn min_window_size() -> Result<(u32, u32), String> {
    let app = rl_gui::App::new().map_err(|e| format!("build probe shell: {e}"))?;
    let theme = app.global::<rl_gui::Theme>();
    Ok((theme.get_min_width() as u32, theme.get_min_height() as u32))
}

/// Count the distinct (r,g,b) triples in a buffer — the spike's self-check that a shot is not
/// blank.
fn distinct(buf: &[PremultipliedRgbaColor]) -> usize {
    let mut set = std::collections::HashSet::new();
    for p in buf {
        set.insert((p.red, p.green, p.blue));
    }
    set.len()
}

/// Encode an RGBA buffer as an 8-bit PNG.
fn encode_png(
    path: &std::path::Path,
    width: u32,
    height: u32,
    buf: &[PremultipliedRgbaColor],
) -> std::io::Result<()> {
    let file = std::fs::File::create(path)?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut bytes = Vec::with_capacity(buf.len() * 4);
    for p in buf {
        bytes.extend_from_slice(&[p.red, p.green, p.blue, p.alpha]);
    }
    encoder.write_header()?.write_image_data(&bytes)?;
    Ok(())
}

/// One rendered file: its (relative) path and its pixel size.
struct File {
    path: String,
    theme: &'static str,
    width: u32,
    height: u32,
}

/// The phase's manifest label (all lowercase, no escaping needed).
fn phase_label(p: shots::Phase) -> &'static str {
    match p {
        shots::Phase::Kit => "kit",
        shots::Phase::Onboarding => "onboarding",
        shots::Phase::Services => "services",
        shots::Phase::Unlocked => "unlocked",
        shots::Phase::Locked => "locked",
    }
}

/// Write the run's manifest: every rendered screen, its lifecycle phase, its files and
/// their sizes. All names are `[a-z0-9-]` (or `light`/`dark`) and paths are
/// `<name>-<theme>-<w>x<h>.png`, so no JSON escaping is needed — the values are quoted
/// directly.
fn write_manifest(
    path: &std::path::Path,
    screens: &[(String, &'static str, Vec<File>)],
) -> std::io::Result<()> {
    let mut s = String::from("{\n  \"screens\": [\n");
    for (si, (name, phase, files)) in screens.iter().enumerate() {
        s.push_str(&format!(
            "    {{ \"name\": \"{}\", \"phase\": \"{}\", \"files\": [\n",
            name, phase
        ));
        for (fi, f) in files.iter().enumerate() {
            let comma = if fi + 1 < files.len() { "," } else { "" };
            s.push_str(&format!(
                "      {{ \"path\": \"{}\", \"theme\": \"{}\", \"width\": {}, \"height\": {} }}{}\n",
                f.path, f.theme, f.width, f.height, comma
            ));
        }
        let comma = if si + 1 < screens.len() { "," } else { "" };
        s.push_str(&format!("    ]}}{comma}\n"));
    }
    s.push_str("  ]\n}\n");
    std::fs::write(path, s)
}
