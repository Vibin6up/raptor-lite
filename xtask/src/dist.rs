//! `cargo xtask dist <platform>` — packaging (PLAN §11 P6-B1).
//!
//! Builds `rl-gui` and `rl-cli` with `[profile.dist]` (inherits release: thin
//! LTO, one codegen unit, stripped — runtime speed is the goal) and writes,
//! under the build dir's `dist/` (a test build: `dist/test/`, see below):
//!
//! ```text
//! linux   (P6-B1a)  raptor-lite-<version>-x86_64.AppImage
//!                       raptor-lite_<version>_amd64.deb
//! windows (P6-B1b)  raptor-lite-<version>-windows-x86_64.zip
//!                       raptor-lite-<version>-setup.exe
//! linux / windows   SHA256SUMS-linux / SHA256SUMS-windows (P6-G13: sha256sum
//!                       format over the platform's artifacts), plus `.minisig`
//!                       signatures when the release is signed here
//! ```
//!
//! Signing (P6-G13, finding 051): minisign is required for a release, and its
//! secret key stays off this box (D4). With `RL_MINISIGN_KEY` (the secret key
//! file, where the key is) dist signs every artifact and then the checksum
//! file, and `tools/verify-release.sh` must pass on the result; without it dist
//! prints "minisign: skipped" and the exact commands to run on the key's box.
//! Authenticode is optional: `RL_AUTHENTICODE_PFX` + `RL_AUTHENTICODE_PASS_FILE`
//! (+ `RL_AUTHENTICODE_TIMESTAMP`) sign both exes before the zip and the
//! installer, then the installer; unset, "authenticode: skipped". No password
//! is ever passed on a command line or printed: minisign asks on the inherited
//! terminal, osslsigncode reads the password file itself.
//!
//! The release tree (finding 323): dist reads every tag on HEAD (`git tag
//! --points-at HEAD`) and wants `v{version}` among them; other tags (the phase
//! gate's `phase-N`) are ignored, and a version-shaped tag that is not
//! `v{version}` fails. dist refuses a dirty tree (uncommitted or untracked
//! changes) and an untagged HEAD whatever the signing setup (delta a6 F1: the
//! minisign key stays off this box, so the build box never "has signing").
//! `--allow-dirty` (never the default) makes a TEST build of such a tree
//! (`cargo xtask dist linux --allow-dirty`): About shows the commit with
//! `-dirty` when the tree has changes (`RL_BUILD_COMMIT`), dist prints no
//! signing commands and ends with "NOT a release build: do not sign or
//! publish these files", and a test build with signing configured fails
//! before the build. A test build writes its files, with the release names,
//! to `dist/test/` (P6-X14e, the owner, 11-26), so it never replaces a release
//! run's artifacts or checksum file in `dist/`. The tree is checked again
//! right after the build (a change during it fails the run), and one dist
//! run at a time, test or release, holds the build dir's `dist.lock` (beside
//! `dist/`, never inside an output folder).
//!
//! Builder paths (finding 324, the owner, 11-24: "Yes, have dist remap paths per
//! your recommendation."): dist's own `cargo build` maps the workspace root,
//! the build dir, `$CARGO_HOME` and the rustup sysroot to fixed names with
//! rustc's `--remap-path-prefix` (through `CARGO_ENCODED_RUSTFLAGS`) and, for
//! the C that build scripts compile, gcc's `-ffile-prefix-map` (through
//! `CFLAGS`) — set on dist's build only, so dev builds and their caches are
//! untouched — and dist fails when a built binary
//! still holds one of those paths or `$HOME`. The zip's entries carry a fixed
//! time and mode.
//!
//! Stale files (finding 320): every run starts its staging folders (the
//! AppDir, the deb tree, `windows-stage`) empty and deletes the artifact it is
//! about to build, and a packaging tool's non-zero exit fails the run, so a
//! file an earlier run left behind is never shipped or signed.
//!
//! Licensing (P6-B2c, PLAN §7.6): before packaging, the committed
//! `THIRD_PARTY_LICENSES.html` is regenerated with `cargo about` and the run
//! fails if it changed without being committed (or the About screen lost its
//! `AboutSlint` badge, or the royalty-free text is missing). Every artifact
//! (AppImage, deb, Windows zip) carries a `LICENSES/` folder with the
//! license list (the deb under `usr/share/doc/raptor-lite/`), and dist
//! verifies the folder landed inside the produced
//! artifacts. Verification is otherwise `tools/verify-release.sh <dir>`
//! (checksums, then minisign when a public key is present — the minisign
//! secret key stays off this box, D4).
//!
//! The stripped binary sizes are printed for information only: v1 has no
//! binary-size budget (PLAN §2.3 note, the owner, 11-15) and nothing fails on
//! them. The .deb's `Depends` lists the shared libraries `ldd` shows the GUI
//! needs, mapped to Debian/Ubuntu package names via a static table — a library
//! outside the table fails the build (fail closed: a new dependency must not
//! silently drop a `Depends` entry) — plus what the GUI loads at run time,
//! which `ldd` cannot see (`DEB_RUNTIME_DEPENDS`: libdbus-1-3 for the
//! Save/Open dialogs' portal, tzdata for local times), and Recommends
//! `xdg-desktop-portal | zenity`. The Windows zip bundles the mingw
//! runtime DLLs the exes import (unless linked statically) — same fail-closed
//! rule: an import that is neither a Windows system DLL nor resolvable on the
//! host fails the build.
//!
//! The smoke checks run inside the command and fail it on failure:
//! the AppImage's `rl-cli --version` runs; the GUI starts on a display and
//! stays up 10 s (`timeout`) with no error on stderr or in its own log (a
//! release build re-launches itself with stderr on `<data>/logs/rl-gui.log`,
//! which the smoke reads and requires, with the re-launch's start line;
//! finding 321, delta a6 GPT F5) and must boot: it runs
//! on a fresh throw-away `RL_DATA_DIR` (never the builder's wallet dir;
//! removed afterwards) and must write its chain folder there — a 124 kill
//! alone is no pass (P6-G15). Run dist under `xvfb-run` so no window opens
//! on a desktop. A release build with no `DISPLAY` fails before the build
//! (the owner, 11-25, P6-X14c); only an `--allow-dirty` test build skips the GUI
//! check. `dpkg-deb --info` and `--contents` look right: both binaries
//! (executable by all), the licences, the desktop entry and the icon. The deb's control
//! `Version:` is the Debian form (`1.0.0-rc.1` → `1.0.0~rc1`, so an rc
//! sorts below the final); the .deb file name keeps the workspace version.
//! The deb is never installed system-wide. For Windows, the zip is unpacked into a scratch dir under the
//! Windows user temp (via WSL interop) and `rl-cli.exe --version` runs from
//! there; the scratch dir is removed afterwards. The GUI is never launched
//! and the installer is never run here — the owner's hands-on check comes at
//! the end.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::paths;

/// `dist <platform>` — `linux` (P6-B1a) and `windows` (P6-B1b).
pub fn run(rest: &[String]) -> Result<(), String> {
    let platform = rest
        .first()
        .map(String::as_str)
        .ok_or("usage: cargo xtask dist <platform> [--allow-dirty]")?;
    let opts = parse_opts(&rest[1..])?;
    match platform {
        "linux" => linux(&opts),
        "windows" => windows(&opts),
        other => Err(format!(
            "dist: `{other}` is not supported (PLAN §11 P6-B1 builds linux and windows)"
        )),
    }
}

/// `dist <platform>` options.
#[derive(Debug, Default, PartialEq)]
struct DistOpts {
    /// `--allow-dirty`: build a dirty or untagged tree as a TEST build, never
    /// signed or published (finding 323, delta a6 F1). The commit About shows
    /// still carries `-dirty`.
    allow_dirty: bool,
}

/// Parse the options after the platform; an unknown one fails.
fn parse_opts(args: &[String]) -> Result<DistOpts, String> {
    let mut opts = DistOpts::default();
    for a in args {
        match a.as_str() {
            "--allow-dirty" => opts.allow_dirty = true,
            other => {
                return Err(format!(
                    "dist: unknown option `{other}` (the only option is --allow-dirty)"
                ));
            }
        }
    }
    Ok(opts)
}

fn linux(opts: &DistOpts) -> Result<(), String> {
    let root = paths::repo_root()?;
    let version = workspace_version(&root)?;
    println!("dist linux: version {version}");
    let (commit, build) = release_commit(&root, &version, false, opts)?;
    // The tag both re-checks want on HEAD (a release build only).
    let tag = (build == Build::Release).then(|| format!("v{version}"));
    // A release build must run the GUI smoke (P6-X14c): no display fails
    // here, before the build, not after it.
    let display = gui_smoke_display(build, std::env::var("DISPLAY").ok().as_deref())?;

    // 0. Licences first (P6-B2c): fail fast, before the expensive build, if
    //    the committed THIRD_PARTY_LICENSES.html is stale/missing or the
    //    AboutSlint badge is gone.
    let target = crate::target_dir(&root)?;
    let out = out_dir(&target, build);
    std::fs::create_dir_all(&out).map_err(|e| format!("mkdir {}: {e}", out.display()))?;
    let _lock = lock_dist(&target)?;
    check_licenses(&root, &target)?;
    signing_preflight(false)?;
    let builder = builder_paths(&root, &target)?;
    let rustflags = dist_rustflags(&process_env, &remap_flags(&builder));
    let cflags = dist_cflags(&process_env, &builder)?;

    // 1. Build both binaries with the dist profile. Only the two product
    //    bins — not rl-gui's ui_shots/gui_bench — so the packaging build
    //    stays as small as it needs to be. `--locked` (P6-F008): a release
    //    must build from the committed Cargo.lock exactly — a stale or
    //    drifting lock fails the build instead of silently changing the
    //    dependency set. Builder paths are remapped (finding 324).
    println!(
        "dist: cargo build --profile dist --locked (build dir {}; {REMAP_NOTE})",
        target.display()
    );
    let st = Command::new("cargo")
        .args([
            "build",
            "--profile",
            "dist",
            "--locked",
            "-p",
            "rl-gui",
            "--bin",
            "rl-gui",
            "-p",
            "rl-cli",
            "--bin",
            "rl-cli",
        ])
        .env("RL_BUILD_COMMIT", &commit)
        .env("CARGO_ENCODED_RUSTFLAGS", &rustflags)
        .env("CFLAGS", &cflags)
        .current_dir(&root)
        .status()
        .map_err(|e| format!("cargo build --profile dist: {e}"))?;
    if !st.success() {
        return Err("cargo build --profile dist exited non-zero".into());
    }
    recheck_tree(&root, &commit, tag.as_deref())?;

    // 2. Sizes — printed for information only (no budget, nothing fails).
    let bin_dir = target.join("dist");
    let gui_bin = bin_dir.join("rl-gui");
    let cli_bin = bin_dir.join("rl-cli");
    for b in [&gui_bin, &cli_bin] {
        let n = fs_len(b).ok_or_else(|| format!("built binary missing: {}", b.display()))?;
        println!(
            "dist: {} {} ({n} bytes) — stripped, profile dist",
            b.file_name().unwrap_or_default().to_string_lossy(),
            human(n)
        );
    }
    // 2b. Finding 324: no builder path (home dir, user name) left inside.
    let needles = builder_needles(&builder);
    for b in [&gui_bin, &cli_bin] {
        check_no_builder_paths(b, &needles)?;
    }

    // 3. AppImage (stages the LICENSES/ folder; verified below).
    let appimage = build_appimage(&root, &out, &gui_bin, &cli_bin, &version)?;

    // 4. .deb (stages the LICENSES/ folder; verified by the smoke).
    let deb = build_deb(&root, &out, &gui_bin, &cli_bin, &version)?;

    // 5. Smoke: the AppImage's rl-cli --version must run.
    let version_out = smoke_cli(&appimage)?;
    println!("dist: smoke ok — AppImage rl-cli --version: {version_out}");

    // 6. Smoke: the GUI stays up 10 s on a display with no error on stderr.
    //    Only a test build gets here with no display (`gui_smoke_display`).
    match &display {
        Some(d) => smoke_gui(&appimage, d)?,
        None => println!("dist: smoke skip — no DISPLAY (GUI 10 s check needs a display)"),
    }

    // 7. Smoke: dpkg-deb --info and --contents look right.
    smoke_deb(&deb)?;

    // 8. Licences landed inside the produced artifacts (P6-B2c).
    check_appimage_licenses(&appimage)?;

    // 9. SHA256SUMS-linux over every artifact this run produced (P6-B2c),
    //    once the tree is checked again: staging read AppRun, the desktop
    //    entry, the deb control file and the licences from it (fix-check a6
    //    F3).
    recheck_tree(&root, &commit, tag.as_deref())?;
    let sums = write_sha256sums(&out, &[&appimage, &deb], "linux")?;
    println!(
        "dist: wrote {} ({} entries)",
        sums.display(),
        artifacts_count(&sums)?
    );

    // 10. minisign: the artifacts, then the checksum file (P6-G13).
    let minisign = minisign_release(&root, &target, "linux", &[&appimage, &deb, &sums], build)?;

    print!(
        "{}",
        done_summary(
            build,
            &commit,
            &[&appimage, &deb, &sums],
            &[&minisign, "authenticode: n/a (linux)"]
        )
    );
    Ok(())
}

/// Where a run writes its files (P6-X14e; fix-check a6 Fable F2 / GPT F4,
/// The owner, 11-26 option a): a release build in the build dir's `dist/`, a
/// test build in `dist/test/` with the same file names, so a test build
/// never replaces a release run's artifacts or checksum file. Both take one
/// lock (`lock_dist`): they share cargo's dist-profile binaries.
fn out_dir(target: &Path, build: Build) -> PathBuf {
    match build {
        Build::Release => target.join("dist"),
        Build::Test => target.join("dist").join("test"),
    }
}

/// The run's last lines: the files it wrote (in `out_dir`), the signing
/// status lines, and for a test build the verdict as the very last line.
fn done_summary(build: Build, commit: &str, files: &[&Path], status: &[&str]) -> String {
    let mut t = format!("dist: done (commit {commit})\n");
    for f in files {
        t.push_str(&format!("  {}\n", f.display()));
    }
    for s in status {
        t.push_str(&format!("  {s}\n"));
    }
    if build == Build::Test {
        t.push_str(&format!("dist: {NOT_A_RELEASE}\n"));
    }
    t
}

/// Number of lines in a file (for the SHA256SUMS summary line).
fn artifacts_count(p: &Path) -> Result<usize, String> {
    let data = std::fs::read(p).map_err(|e| format!("read {}: {e}", p.display()))?;
    Ok(String::from_utf8_lossy(&data).lines().count())
}

// ---------------------------------------------------------------------------
// version + helpers

/// The workspace version (the `[workspace.package] version` that both product
/// crates inherit) — read from the root Cargo.toml with the pure-std TOML
/// subset parser.
fn workspace_version(root: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(root.join("Cargo.toml"))
        .map_err(|e| format!("read Cargo.toml: {e}"))?;
    let doc = crate::toml::parse(&text).map_err(|e| format!("parse Cargo.toml: {e}"))?;
    let version = doc
        .get("workspace")
        .and_then(crate::toml::Val::as_tab)
        .and_then(|w| w.get("package"))
        .and_then(crate::toml::Val::as_tab)
        .and_then(|p| p.get("version"))
        .and_then(crate::toml::Val::as_str)
        .ok_or("Cargo.toml has no [workspace.package] version")?;
    Ok(version.to_string())
}

/// The ONE publisher constant (finding 051 split 3, P6-G19): the workspace
/// `authors` list's single entry — the installer's Publisher, the exe's
/// version information and the About page all read it, so it matches the
/// code-signing certificate later. Read from the root Cargo.toml like
/// [`workspace_version`].
fn workspace_publisher(root: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(root.join("Cargo.toml"))
        .map_err(|e| format!("read Cargo.toml: {e}"))?;
    let doc = crate::toml::parse(&text).map_err(|e| format!("parse Cargo.toml: {e}"))?;
    let authors = doc
        .get("workspace")
        .and_then(crate::toml::Val::as_tab)
        .and_then(|w| w.get("package"))
        .and_then(crate::toml::Val::as_tab)
        .and_then(|p| p.get("authors"))
        .and_then(crate::toml::Val::as_str_arr)
        .ok_or("Cargo.toml has no [workspace.package] authors")?;
    let [publisher] = authors.as_slice() else {
        return Err("Cargo.toml has more than one workspace author (the ONE publisher)".into());
    };
    Ok(publisher.clone())
}

/// What a dist run builds (finding 323; delta a6 F1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Build {
    /// A clean tree whose HEAD carries `v{version}`: a release build.
    Release,
    /// `--allow-dirty` on a dirty or untagged tree: a test build. It is never
    /// signed, and dist prints no signing commands for it.
    Test,
}

/// The tree a dist run builds from (finding 323).
#[derive(Debug, Clone, Copy)]
struct TreeState {
    /// Uncommitted or untracked changes (`git status --porcelain`).
    dirty: bool,
    /// Signing is configured for this run (`signing_configured`).
    signing: bool,
    /// `--allow-dirty`.
    allow_dirty: bool,
}

/// A tag shaped like a version (`v1.0.0`, `1.0.0-rc.1`, `v1.0.0-rc1`), as
/// against the phase gate's `phase-6`.
fn version_like_tag(t: &str) -> bool {
    t.strip_prefix('v')
        .unwrap_or(t)
        .starts_with(|c: char| c.is_ascii_digit())
}

/// The release version gate (findings 037, 323; delta a6 F1), run before any
/// build: a `0.0.0` workspace never ships; HEAD is tagged when `v{version}`
/// is among ALL its tags (other tags such as `phase-6` are ignored), and a
/// version-shaped tag that is not `v{version}` fails. A dirty tree or an
/// untagged HEAD fails whatever the signing setup (the minisign key stays
/// off this box, so "signing configured" says nothing about a release),
/// unless `--allow-dirty` makes it a test build; a test build with signing
/// configured fails too, so no release key ever signs one.
fn check_release_version(version: &str, tags: &[String], tree: TreeState) -> Result<Build, String> {
    if version == "0.0.0" {
        return Err("dist: refusing a 0.0.0 release (set [workspace.package] version)".into());
    }
    let want = format!("v{version}");
    // Any other version-shaped tag fails, also beside `v{version}`
    // (fix-check a6, GPT F7): HEAD would name two versions.
    if let Some(t) = tags.iter().find(|t| version_like_tag(t) && **t != want) {
        return Err(format!(
            "dist: tag `{t}` does not match the workspace version `{version}` (expected `{want}`)"
        ));
    }
    let tagged = tags.contains(&want);
    if tagged && !tree.dirty {
        return Ok(Build::Release);
    }
    let why = not_release_reasons(tree.dirty, tagged, &want);
    if !tree.allow_dirty {
        return Err(format!(
            "dist: not a release tree ({why}): a release builds from a clean tree whose HEAD \
             carries `{want}` (commit or stash the changes, tag HEAD). `--allow-dirty` makes a \
             test build instead, which is never signed or published"
        ));
    }
    if tree.signing {
        return Err(format!(
            "dist: refusing to sign a test build ({why}; --allow-dirty): unset \
             {ENV_MINISIGN_KEY}, {ENV_PFX} and {ENV_PASS_FILE}, or build a clean tree tagged `{want}`"
        ));
    }
    Ok(Build::Test)
}

/// Why a tree is not a release tree, for the gate's messages.
fn not_release_reasons(dirty: bool, tagged: bool, want: &str) -> String {
    let mut why = Vec::new();
    if dirty {
        why.push("uncommitted or untracked changes".to_string());
    }
    if !tagged {
        why.push(format!("HEAD has no tag `{want}`"));
    }
    why.join(", ")
}

/// The commit About shows (`RL_BUILD_COMMIT`): HEAD's short hash, with
/// `-dirty` when the tree has changes the hash does not name (finding 323).
fn build_commit(short: &str, dirty: bool) -> String {
    match dirty {
        true => format!("{short}-dirty"),
        false => short.to_owned(),
    }
}

/// Every tag on HEAD (`git tag --points-at HEAD`, annotated tags included).
fn head_tags(root: &Path) -> Result<Vec<String>, String> {
    Ok(paths::git(root, &["tag", "--points-at", "HEAD"])?
        .lines()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(String::from)
        .collect())
}

/// Uncommitted or untracked (not ignored) changes in the tree. Untracked
/// files are asked for explicitly: a builder's `status.showUntrackedFiles=no`
/// would hide them from a plain `git status` (delta a6 F1, GPT F2).
fn tree_dirty(root: &Path) -> Result<bool, String> {
    Ok(
        !paths::git(root, &["status", "--porcelain", "--untracked-files=normal"])?
            .trim()
            .is_empty(),
    )
}

/// Is a signing step configured for this run? minisign, or for `windows`
/// the Authenticode pair (a half-set pair or a missing named file fails).
fn signing_configured(windows: bool) -> Result<bool, String> {
    let (minisign, authenticode) = signing_steps(&process_env, &[])?;
    Ok(minisign != Signing::Skipped || (windows && authenticode != Signing::Skipped))
}

/// Run the release gate on the real tree; returns the build commit and what
/// the run builds.
fn release_commit(
    root: &Path,
    version: &str,
    windows: bool,
    opts: &DistOpts,
) -> Result<(String, Build), String> {
    let tags = head_tags(root)?;
    let tree = TreeState {
        dirty: tree_dirty(root)?,
        signing: signing_configured(windows)?,
        allow_dirty: opts.allow_dirty,
    };
    let build = check_release_version(version, &tags, tree)?;
    let commit = build_commit(&head_commit(root)?, tree.dirty);
    let want = format!("v{version}");
    match build {
        Build::Release => println!("dist: release build — HEAD is tagged {want}, tree clean"),
        Build::Test => {
            let why = not_release_reasons(tree.dirty, tags.contains(&want), &want);
            println!(
                "dist: TEST build (--allow-dirty; {why}) — About shows commit {commit}; \
                 {NOT_A_RELEASE}"
            );
        }
    }
    Ok((commit, build))
}

/// A test build's verdict, printed when the gate passes it and again as the
/// run's last line.
const NOT_A_RELEASE: &str = "NOT a release build: do not sign or publish these files";

/// The command line that gives `dist linux` a display with no window on a
/// desktop: `-a` takes a free server number and the 24-bit screen is the one
/// the P6-G15 GUI smoke ran on (xvfb-run's default screen is 8-bit).
const XVFB_DIST_LINUX: &str = r#"xvfb-run -a -s "-screen 0 1280x800x24" cargo xtask dist linux"#;

/// The X display the GUI smoke runs on, read before the build (the owner, 11-25,
/// P6-X14c: the GUI smoke is mandatory for a release build). A release build
/// with no `DISPLAY` fails and names the `xvfb-run` command line. Only a test
/// build (`--allow-dirty`) may skip the check (`None`); it prints its skip
/// line at the smoke step. The smoke drops `WAYLAND_DISPLAY` and runs the GUI
/// on X, so a Wayland-only session counts as no display.
fn gui_smoke_display(build: Build, display: Option<&str>) -> Result<Option<String>, String> {
    match (display.filter(|d| !d.is_empty()), build) {
        (Some(d), _) => Ok(Some(d.to_string())),
        (None, Build::Test) => Ok(None),
        (None, Build::Release) => Err(format!(
            "dist: a release build must pass the GUI smoke, and there is no DISPLAY (the smoke \
             runs the GUI on X; WAYLAND_DISPLAY alone does not count). Run dist under xvfb-run: \
             {XVFB_DIST_LINUX}"
        )),
    }
}

/// The Windows user temp the smoke runs `rl-cli.exe --version` from (WSL
/// interop), found before the build (fix-check a6 F4): as on linux, a
/// release build must not skip its smoke, so one with no Windows temp (not
/// in WSL, or C: not mounted) fails here. Only a test build (`--allow-dirty`)
/// may skip it (`None`), with its skip line at the smoke step. The Windows
/// GUI and the installer are never run by dist: they are checked by hand.
fn windows_smoke_temp(build: Build, temp: Option<PathBuf>) -> Result<Option<PathBuf>, String> {
    match (temp, build) {
        (Some(t), _) => Ok(Some(t)),
        (None, Build::Test) => Ok(None),
        (None, Build::Release) => Err(
            "dist: a release build must pass the Windows smoke (rl-cli.exe --version through WSL \
             interop), and no Windows user temp dir was found under /mnt/c/Users: run `cargo \
             xtask dist windows` in WSL with C: mounted"
                .into(),
        ),
    }
}

/// The tree must still be the one the gate passed (delta a6, GPT F2): an
/// edit, commit or checkout during the run would ship source that the
/// commit About shows does not name. A release build's `tag` (`v{version}`)
/// must also still be on HEAD (fix-check a6, GPT F3): that catches a HEAD
/// switch between the gate's tag read and its commit read, and a tag
/// deleted or moved during the run. Run right after the build and again
/// after the last packaging input is read, before the checksum file
/// (fix-check a6 F3: AppRun, the installer script, the deb control file and
/// the licences are read from the tree after the build).
fn recheck_tree(root: &Path, commit: &str, tag: Option<&str>) -> Result<(), String> {
    let now = build_commit(&head_commit(root)?, tree_dirty(root)?);
    if now != commit {
        return Err(format!(
            "dist: the tree changed during the run (built as {commit}, now {now}): run dist \
             again on an unchanged tree"
        ));
    }
    match tag {
        Some(t) if !head_tags(root)?.iter().any(|h| h == t) => Err(format!(
            "dist: HEAD no longer carries `{t}` (the tag moved or was deleted during the run): \
             run dist again on the tagged tree"
        )),
        _ => Ok(()),
    }
}

/// One dist run per build dir at a time (delta a6, GPT F3): two runs would
/// empty each other's staging folders and could package each other's
/// files. The lock is held until the returned file is dropped (the end of
/// the run); a second run fails at once instead of waiting. A test build,
/// which writes to `dist/test/` (P6-X14e), takes the same lock: it rebuilds
/// the dist-profile binaries a release run packages. The lock file is
/// `<target>/dist.lock`, beside the output folders and never in one (a file
/// there is unlisted to `tools/verify-release.sh`); an older dist's
/// `dist/.dist.lock` is removed once the lock is held.
fn lock_dist(target: &Path) -> Result<std::fs::File, String> {
    let p = target.join("dist.lock");
    let f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&p)
        .map_err(|e| format!("open {}: {e}", p.display()))?;
    match f.try_lock() {
        Ok(()) => {
            let _ = std::fs::remove_file(target.join("dist").join(".dist.lock"));
            Ok(f)
        }
        Err(std::fs::TryLockError::WouldBlock) => Err(format!(
            "dist: another dist run is using {} — wait for it to finish",
            target.join("dist").display()
        )),
        Err(std::fs::TryLockError::Error(e)) => Err(format!("lock {}: {e}", p.display())),
    }
}

/// HEAD's short commit for About (`RL_BUILD_COMMIT`); build.rs may not run
/// git (PLAN §9.6), so dist passes it to `cargo build`.
fn head_commit(root: &Path) -> Result<String, String> {
    let c = paths::git(root, &["rev-parse", "--short=8", "HEAD"])?;
    Ok(c.trim().to_owned())
}

/// Byte length of a file.
fn fs_len(p: &Path) -> Option<u64> {
    std::fs::metadata(p).map(|m| m.len()).ok()
}

/// Human size: `45.5 MiB`.
fn human(n: u64) -> String {
    format!("{:.1} MiB", n as f64 / 1_048_576.0)
}

/// Copy a file, preserving the executable bit where it is set on the source.
fn copy_file(src: &Path, dst: &Path) -> Result<(), String> {
    let st = std::fs::metadata(src).map_err(|e| format!("stat {}: {e}", src.display()))?;
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {} : {e}", parent.display()))?;
    }
    std::fs::copy(src, dst)
        .map_err(|e| format!("copy {} → {}: {e}", src.display(), dst.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if st.permissions().mode() & 0o111 != 0 {
            std::fs::set_permissions(dst, st.permissions())
                .map_err(|e| format!("chmod {}: {e}", dst.display()))?;
        }
    }
    // No executable bit off unix; the stat above still fails a missing source
    // early (and keeps the Windows-target clippy run free of unused-variable).
    #[cfg(not(unix))]
    let _ = st;
    Ok(())
}

/// Recursively delete a dir tree (smoke cleanup: the extract-and-run
/// squashfs-root).
fn remove_dir(p: impl AsRef<Path>) {
    let _ = std::fs::remove_dir_all(p.as_ref());
}

/// Empty a staging folder (finding 320): remove it with everything an
/// earlier run staged there, then create it again. A failed removal fails.
fn fresh_dir(dir: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("remove {}: {e}", dir.display())),
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))
}

/// Delete the artifact a step is about to build (finding 320), so a file an
/// earlier run left there can never pass the checks after a failed tool.
fn remove_stale(p: &Path) -> Result<(), String> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove stale {}: {e}", p.display())),
    }
}

/// Locate `appimagetool`: PATH first, then `~/.local/bin` (the WSL install
/// location).
fn appimagetool() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("appimagetool");
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    let p = Path::new(&home).join(".local/bin/appimagetool");
    if p.is_file() {
        return Ok(p);
    }
    Err("appimagetool not found on PATH or in ~/.local/bin (install it)".into())
}

/// Locate `dpkg-deb` on PATH (Debian/Ubuntu hosts).
fn dpkg_deb() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("dpkg-deb");
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    Err("dpkg-deb not found on PATH (install it — dpkg-dev)".into())
}

/// Run a command, capturing both streams; returns (exit code, stdout, stderr).
fn run_capture(cmd: &mut Command) -> Result<(i32, String, String), String> {
    let out = cmd
        .output()
        .map_err(|e| format!("run {}: {e}", cmd.get_program().to_string_lossy()))?;
    Ok((
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

// ---------------------------------------------------------------------------
// builder paths (finding 324, the owner, 11-24: "Yes, have dist remap paths per
// your recommendation.")

/// What each builder path is mapped to: fixed names, so the panic-location
/// strings in a release binary never name the builder's home dir or user
/// name, and two builders' binaries can match.
const REMAP_ROOT: &str = ".";
const REMAP_TARGET: &str = "/target";
const REMAP_CARGO_HOME: &str = "/cargo";
const REMAP_SYSROOT: &str = "/rust";

/// The build line's note on the remap.
const REMAP_NOTE: &str = "builder paths remapped for rustc and C: root → ., build dir → \
                          /target, $CARGO_HOME → /cargo, rustup sysroot → /rust";

/// The builder's paths for one dist run.
#[derive(Debug)]
struct BuilderPaths {
    root: PathBuf,
    target: PathBuf,
    cargo_home: PathBuf,
    sysroot: PathBuf,
    home: Option<PathBuf>,
}

/// Read the builder's paths: `$CARGO_HOME` (else `$HOME/.cargo`, cargo's
/// default) and the sysroot of the toolchain the root pins (`rustc --print
/// sysroot`, run in the root).
fn builder_paths(root: &Path, target: &Path) -> Result<BuilderPaths, String> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let cargo_home = match std::env::var_os("CARGO_HOME").filter(|h| !h.is_empty()) {
        Some(h) => PathBuf::from(h),
        None => home
            .as_ref()
            .ok_or("neither CARGO_HOME nor HOME is set")?
            .join(".cargo"),
    };
    let (code, stdout, stderr) = run_capture(
        Command::new("rustc")
            .args(["--print", "sysroot"])
            .current_dir(root),
    )?;
    let sysroot = PathBuf::from(stdout.trim());
    if code != 0 || sysroot.as_os_str().is_empty() {
        return Err(format!(
            "rustc --print sysroot failed (exit {code}): {stderr}"
        ));
    }
    Ok(BuilderPaths {
        root: root.to_path_buf(),
        target: target.to_path_buf(),
        cargo_home,
        sysroot,
        home,
    })
}

/// The (FROM, TO) prefix pairs. rustc and gcc both apply the LAST mapping
/// that matches, so they go shortest FROM first: a path nested in another
/// (the default build dir inside the root) wins over its parent.
fn remap_pairs(p: &BuilderPaths) -> [(&Path, &'static str); 4] {
    let mut pairs = [
        (p.sysroot.as_path(), REMAP_SYSROOT),
        (p.cargo_home.as_path(), REMAP_CARGO_HOME),
        (p.root.as_path(), REMAP_ROOT),
        (p.target.as_path(), REMAP_TARGET),
    ];
    pairs.sort_by_key(|(from, _)| from.as_os_str().len());
    pairs
}

/// The `--remap-path-prefix=FROM=TO` flags for rustc.
fn remap_flags(p: &BuilderPaths) -> Vec<String> {
    remap_pairs(p)
        .iter()
        .map(|(from, to)| format!("--remap-path-prefix={}={to}", from.display()))
        .collect()
}

/// dist's `CFLAGS`: C code that build scripts compile through the `cc`
/// crate (rl-ghostrider's vendored hash code) embeds its source paths in
/// `assert` messages (`__FILE__`), out of rustc's reach; gcc's
/// `-ffile-prefix-map` maps the same prefixes there. The environment's own
/// `CFLAGS` come first. `cc` splits `CFLAGS` on whitespace, so a builder path
/// holding a space fails here, before the build.
fn dist_cflags(env: Env, p: &BuilderPaths) -> Result<String, String> {
    let mut flags: Vec<String> = env("CFLAGS")
        .map(|c| c.split_whitespace().map(String::from).collect())
        .unwrap_or_default();
    for (from, to) in remap_pairs(p) {
        let from = from.display().to_string();
        if from.contains(char::is_whitespace) {
            return Err(format!(
                "dist: the builder path `{from}` holds a space, which CFLAGS cannot carry \
                 (-ffile-prefix-map, finding 324)"
            ));
        }
        flags.push(format!("-ffile-prefix-map={from}={to}"));
    }
    Ok(flags.join(" "))
}

/// dist's `CARGO_ENCODED_RUSTFLAGS` (0x1f between flags, so a path with a
/// space stays one flag): the environment's own flags
/// (`CARGO_ENCODED_RUSTFLAGS`, else `RUSTFLAGS`), then the remap flags. Set
/// on dist's `cargo build` only. Config-file rustflags would be passed over;
/// the repo's `.cargo/config.toml` sets none.
fn dist_rustflags(env: Env, remap: &[String]) -> String {
    let mut flags: Vec<String> = match env("CARGO_ENCODED_RUSTFLAGS") {
        Some(e) => e
            .split('\x1f')
            .filter(|f| !f.is_empty())
            .map(String::from)
            .collect(),
        None => env("RUSTFLAGS")
            .map(|r| r.split_whitespace().map(String::from).collect())
            .unwrap_or_default(),
    };
    flags.extend(remap.iter().cloned());
    flags.join("\x1f")
}

/// The paths a release binary must not hold: the remapped ones and `$HOME`,
/// each only with two or more named components (a short one such as `/` or
/// `/src` would match unrelated bytes).
fn builder_needles(p: &BuilderPaths) -> Vec<String> {
    let mut v: Vec<String> = [
        Some(&p.root),
        Some(&p.target),
        Some(&p.cargo_home),
        Some(&p.sysroot),
        p.home.as_ref(),
    ]
    .into_iter()
    .flatten()
    .filter(|path| {
        path.components()
            .filter(|c| matches!(c, std::path::Component::Normal(_)))
            .count()
            >= 2
    })
    .map(|path| path.display().to_string())
    .collect();
    v.sort();
    v.dedup();
    v
}

/// The needles found in `bytes` (a std-only byte search).
fn builder_paths_in(bytes: &[u8], needles: &[String]) -> Vec<String> {
    needles
        .iter()
        .filter(|n| contains_bytes(bytes, n.as_bytes()))
        .cloned()
        .collect()
}

fn contains_bytes(hay: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return false;
    };
    hay.iter()
        .enumerate()
        .any(|(i, &b)| b == first && hay[i + 1..].starts_with(rest))
}

/// Dist step: a built binary must hold no builder path (finding 324) — the
/// home dir names the builder's user.
fn check_no_builder_paths(bin: &Path, needles: &[String]) -> Result<(), String> {
    let bytes = std::fs::read(bin).map_err(|e| format!("read {}: {e}", bin.display()))?;
    let name = bin.file_name().unwrap_or_default().to_string_lossy();
    let found = builder_paths_in(&bytes, needles);
    if found.is_empty() {
        println!(
            "dist: {name} holds no builder path ({} paths checked)",
            needles.len()
        );
        Ok(())
    } else {
        Err(format!(
            "dist: {name} still holds builder paths (the --remap-path-prefix flags missed \
             them): {}",
            found.join(", ")
        ))
    }
}

// ---------------------------------------------------------------------------
// licences + SHA256SUMS (P6-B2c)

/// The committed cargo-about output (generated from `about.toml` + `about.hbs`).
const THIRD_PARTY_LICENSES: &str = "THIRD_PARTY_LICENSES.html";

/// The About screen carrying the `AboutSlint` badge (royalty-free terms).
const ABOUT_SCREEN: &str = "crates/rl-gui/ui/screens/about.slint";

/// Name of the folder every release artifact ships with the licence list.
const LICENSES_DIR: &str = "LICENSES";

/// sha256sum-format file over the artifacts one dist run produced; the
/// platform goes after a dash (`SHA256SUMS-linux`, `SHA256SUMS-windows`).
const SHA256SUMS: &str = "SHA256SUMS";

/// Does the About screen source carry the `AboutSlint` widget the royalty-free
/// terms require — the std-widgets import AND the badge element?
fn about_slint_present(src: &str) -> bool {
    src.contains("import { AboutSlint } from \"std-widgets.slint\"") && src.contains("AboutSlint {")
}

/// Does the generated HTML carry the Slint royalty-free license text
/// (PLAN §7.6: the royalty-free branch requires the text in the release)?
fn royalty_free_text_present(html: &str) -> bool {
    html.contains("Slint Royalty-free Desktop, Mobile, and Web Applications License")
}

/// Fail-fast licence gate (P6-B2c): the About screen still carries the
/// `AboutSlint` badge, `THIRD_PARTY_LICENSES.html` is committed, a fresh
/// `cargo about` regeneration is byte-identical to it (a changed dependency
/// licence set must be regenerated and committed, not shipped stale), and the
/// royalty-free text is present in it. The regeneration goes to `scratch` (the
/// build dir, never `dist/`: dist holds only release files).
fn check_licenses(root: &Path, scratch: &Path) -> Result<(), String> {
    let screen = std::fs::read_to_string(root.join(ABOUT_SCREEN))
        .map_err(|e| format!("read {ABOUT_SCREEN}: {e}"))?;
    if !about_slint_present(&screen) {
        return Err(format!(
            "{ABOUT_SCREEN} is missing the AboutSlint widget — PLAN §7.6: the Slint \
             royalty-free terms require the \"Made with Slint\" badge in About"
        ));
    }

    let committed = root.join(THIRD_PARTY_LICENSES);
    if !committed.is_file() {
        return Err(format!(
            "{THIRD_PARTY_LICENSES} is not committed — run \
             `cargo about generate about.hbs -o {THIRD_PARTY_LICENSES}` and commit the result"
        ));
    }

    let fresh = scratch.join("third-party-licenses.fresh.html");
    let st = Command::new("cargo")
        .args([
            "about",
            "generate",
            "about.hbs",
            "-o",
            &fresh.display().to_string(),
        ])
        .current_dir(root)
        .status()
        .map_err(|e| format!("cargo about generate: {e}"))?;
    let fresh_data = match st.success() {
        true => std::fs::read(&fresh)
            .map_err(|e| format!("read regenerated {THIRD_PARTY_LICENSES}: {e}"))?,
        false => {
            let _ = std::fs::remove_file(&fresh);
            return Err("cargo about generate exited non-zero (is cargo-about installed?)".into());
        }
    };
    let _ = std::fs::remove_file(&fresh);

    let committed_data =
        std::fs::read(&committed).map_err(|e| format!("read {THIRD_PARTY_LICENSES}: {e}"))?;
    if !same_modulo_line_endings(&committed_data, &fresh_data) {
        return Err(format!(
            "{THIRD_PARTY_LICENSES} is stale — the cargo-about regeneration differs from \
             the committed copy (the dependency licence set changed); regenerate it and \
             commit the new HTML"
        ));
    }
    if !royalty_free_text_present(&String::from_utf8_lossy(&committed_data)) {
        return Err(format!(
            "{THIRD_PARTY_LICENSES} does not carry the Slint royalty-free license text"
        ));
    }

    println!(
        "dist: licences ok — {THIRD_PARTY_LICENSES} matches the cargo-about regeneration \
         (AboutSlint badge present, royalty-free text shipped)"
    );
    Ok(())
}

/// The committed licence list is LF-only (`.gitattributes`: `* text=auto eol=lf`
/// converts CR LF on commit), while cargo-about copies each crate's licence text
/// verbatim, and some ship CR LF (vcpkg's does). Fold CR LF to LF on both sides so
/// line endings alone never fail the check; a lone CR is still content.
fn same_modulo_line_endings(a: &[u8], b: &[u8]) -> bool {
    lf_only(a) == lf_only(b)
}

fn lf_only(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for (i, &c) in bytes.iter().enumerate() {
        if c == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            continue;
        }
        out.push(c);
    }
    out
}

/// Copy the committed licence list into `<dir>/LICENSES/` — the folder every
/// release artifact ships (zip, AppImage, deb).
fn stage_licenses(root: &Path, dir: &Path) -> Result<(), String> {
    let src = root.join(THIRD_PARTY_LICENSES);
    copy_file(&src, &dir.join(LICENSES_DIR).join(THIRD_PARTY_LICENSES))
}

/// Write `<out>/SHA256SUMS-<platform>` (sha256sum format, `<hex>  <name>` per
/// line) over the artifacts this dist run produced.
fn write_sha256sums(out: &Path, artifacts: &[&Path], platform: &str) -> Result<PathBuf, String> {
    let mut text = String::new();
    for p in artifacts {
        let data =
            std::fs::read(p).map_err(|e| format!("read {} for {SHA256SUMS}: {e}", p.display()))?;
        text.push_str(&format!(
            "{}  {}\n",
            crate::sha256::hex(&crate::sha256::sha256(&data)),
            p.file_name().unwrap_or_default().to_string_lossy()
        ));
    }
    let sums = out.join(format!("{SHA256SUMS}-{platform}"));
    std::fs::write(&sums, text).map_err(|e| format!("write {}: {e}", sums.display()))?;
    Ok(sums)
}

// ---------------------------------------------------------------------------
// release signing (P6-G13, finding 051 — see the module doc)

const ENV_MINISIGN_KEY: &str = "RL_MINISIGN_KEY";
const ENV_PFX: &str = "RL_AUTHENTICODE_PFX";
const ENV_PASS_FILE: &str = "RL_AUTHENTICODE_PASS_FILE";
const ENV_TIMESTAMP: &str = "RL_AUTHENTICODE_TIMESTAMP";

/// minisign's default secret key path: the key the off-box commands name.
const MINISIGN_DEFAULT_KEY: &str = "~/.minisign/minisign.key";

/// The program description Authenticode shows (`osslsigncode -n`).
const AUTHENTICODE_NAME: &str = "Raptor Lite";

/// An env lookup, so the planners need no process environment in tests.
type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The process environment; an empty value counts as unset.
fn process_env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

/// One signing command over one file. `argv[0]` is the program; no argument
/// is ever a password.
#[derive(Debug, PartialEq)]
struct SignStep {
    file: PathBuf,
    argv: Vec<String>,
    /// Authenticode writes a signed copy here; on success it replaces `file`.
    signed_copy: Option<PathBuf>,
}

/// One signing method's plan.
#[derive(Debug, PartialEq)]
enum Signing {
    /// Not configured: reported "skipped".
    Skipped,
    Steps(Vec<SignStep>),
}

fn env_set(env: Env, k: &str) -> Option<String> {
    env(k).filter(|v| !v.trim().is_empty())
}

fn named_file(var: &str, p: &str) -> Result<(), String> {
    match Path::new(p).is_file() {
        true => Ok(()),
        false => Err(format!("{var}: no such file: {p}")),
    }
}

fn minisign_argv(key: &str, file: &str) -> Vec<String> {
    ["minisign", "-S", "-s", key, "-m", file]
        .map(String::from)
        .to_vec()
}

/// minisign: `minisign -S -s <key> -m <file>` per file, in the order given
/// (the artifacts, then the checksum file). Skipped without `RL_MINISIGN_KEY`.
fn minisign_steps(env: Env, files: &[&Path]) -> Result<Signing, String> {
    let Some(key) = env_set(env, ENV_MINISIGN_KEY) else {
        return Ok(Signing::Skipped);
    };
    named_file(ENV_MINISIGN_KEY, &key)?;
    Ok(Signing::Steps(
        files
            .iter()
            .map(|f| SignStep {
                file: f.to_path_buf(),
                argv: minisign_argv(&key, &f.display().to_string()),
                signed_copy: None,
            })
            .collect(),
    ))
}

/// Authenticode: `osslsigncode sign -pkcs12 <pfx> -readpass <file> -n "Raptor
/// Lite" [-t <ts>] -in <exe> -out <exe>.signing` per `.exe` in `files`.
/// Skipped when neither `RL_AUTHENTICODE_PFX` nor `RL_AUTHENTICODE_PASS_FILE`
/// is set; one without the other, or a named file that is missing, fails.
fn authenticode_steps(env: Env, files: &[&Path]) -> Result<Signing, String> {
    let (pfx, pass) = match (env_set(env, ENV_PFX), env_set(env, ENV_PASS_FILE)) {
        (None, None) => return Ok(Signing::Skipped),
        (Some(pfx), Some(pass)) => (pfx, pass),
        (Some(_), None) => return Err(format!("{ENV_PFX} is set but {ENV_PASS_FILE} is not")),
        (None, Some(_)) => return Err(format!("{ENV_PASS_FILE} is set but {ENV_PFX} is not")),
    };
    named_file(ENV_PFX, &pfx)?;
    named_file(ENV_PASS_FILE, &pass)?;
    let ts = env_set(env, ENV_TIMESTAMP);
    let mut steps = Vec::new();
    for f in files
        .iter()
        .filter(|f| f.extension().is_some_and(|e| e == "exe"))
    {
        let mut copy = f.as_os_str().to_owned();
        copy.push(".signing");
        let copy = PathBuf::from(copy);
        let mut argv: Vec<String> = [
            "osslsigncode",
            "sign",
            "-pkcs12",
            pfx.as_str(),
            "-readpass",
            pass.as_str(),
        ]
        .map(String::from)
        .to_vec();
        argv.extend(["-n".into(), AUTHENTICODE_NAME.into()]);
        if let Some(ts) = &ts {
            argv.extend(["-t".into(), ts.clone()]);
        }
        argv.extend([
            "-in".into(),
            f.display().to_string(),
            "-out".into(),
            copy.display().to_string(),
        ]);
        steps.push(SignStep {
            file: f.to_path_buf(),
            argv,
            signed_copy: Some(copy),
        });
    }
    Ok(Signing::Steps(steps))
}

/// Both plans over the same files: (minisign, Authenticode).
fn signing_steps(env: Env, files: &[&Path]) -> Result<(Signing, Signing), String> {
    Ok((minisign_steps(env, files)?, authenticode_steps(env, files)?))
}

/// Fail before the build on a signing config that would fail after it: a
/// half-set Authenticode pair, a named file that is missing, or a configured
/// signing tool that is not on PATH (osslsigncode only for `windows`).
fn signing_preflight(windows: bool) -> Result<(), String> {
    let (minisign, authenticode) = signing_steps(&process_env, &[])?;
    if minisign != Signing::Skipped {
        need_tool("minisign")?;
    }
    if windows && authenticode != Signing::Skipped {
        need_tool("osslsigncode")?;
    }
    Ok(())
}

fn need_tool(name: &str) -> Result<(), String> {
    let found = std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()));
    match found {
        true => Ok(()),
        false => Err(format!(
            "{name} not found on PATH (the configured signing step needs it)"
        )),
    }
}

/// Run signing steps with the terminal inherited (minisign asks for the key
/// password there). A failed step removes its partial signed copy.
fn run_sign_steps(steps: &[SignStep]) -> Result<(), String> {
    for s in steps {
        let prog = &s.argv[0];
        let name = s.file.file_name().unwrap_or_default().to_string_lossy();
        println!("dist: {prog} signs {name}");
        let ok = match Command::new(prog).args(&s.argv[1..]).status() {
            Ok(st) => st.success(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!("{prog} not found on PATH"));
            }
            Err(e) => return Err(format!("run {prog}: {e}")),
        };
        match (&s.signed_copy, ok) {
            (Some(copy), true) => std::fs::rename(copy, &s.file)
                .map_err(|e| format!("replace {} with its signed copy: {e}", s.file.display()))?,
            (Some(copy), false) => {
                let _ = std::fs::remove_file(copy);
                return Err(format!("{prog} failed to sign {name}"));
            }
            (None, true) => {}
            (None, false) => return Err(format!("{prog} failed to sign {name}")),
        }
    }
    Ok(())
}

/// Authenticode over `exes` (optional — never blocks a release). Returns the
/// status line for the "dist: done" summary.
fn authenticode_sign(exes: &[&Path]) -> Result<String, String> {
    match authenticode_steps(&process_env, exes)? {
        Signing::Skipped => {
            let line = "authenticode: skipped (no certificate configured)";
            println!("dist: {line}");
            Ok(line.into())
        }
        Signing::Steps(steps) => {
            run_sign_steps(&steps)?;
            Ok("authenticode: signed".into())
        }
    }
}

fn minisig_path(f: &Path) -> PathBuf {
    let mut s = f.as_os_str().to_owned();
    s.push(".minisig");
    PathBuf::from(s)
}

/// The commands to run on the box that holds the minisign key.
fn offbox_minisign_text(files: &[&Path]) -> String {
    let mut t = String::from("  1. copy these files into an empty folder there:\n");
    for f in files {
        t.push_str(&format!("       {}\n", f.display()));
    }
    t.push_str("  2. in that folder (minisign asks for the key password each time):\n");
    for f in files {
        let name = f.file_name().unwrap_or_default().to_string_lossy();
        t.push_str(&format!(
            "       {}\n",
            minisign_argv(MINISIGN_DEFAULT_KEY, &name).join(" ")
        ));
    }
    t.push_str("  3. check that folder (must exit 0), then publish its files:\n");
    t.push_str("       tools/verify-release.sh <that folder> packaging/minisign.pub\n");
    t.push_str(
        "       (its last line must end: key id ED7C043C2A7A9F70, the Raptor Lite release key)\n",
    );
    t
}

/// What dist prints when it does not sign (delta a6 F1): for a release build
/// the off-box signing commands; for a test build no commands at all, only
/// that it must not be signed. Returns (the summary's status line, the text).
fn unsigned_report(build: Build, files: &[&Path]) -> (String, String) {
    match build {
        Build::Release => {
            let line = format!("minisign: skipped ({ENV_MINISIGN_KEY} not set)");
            let text = format!(
                "dist: {line}. Sign on the box that holds the key:\n{}",
                offbox_minisign_text(files)
            );
            (line, text)
        }
        Build::Test => {
            let line = "minisign: not signed (test build)".to_string();
            let text = format!("dist: {line} — {NOT_A_RELEASE}\n");
            (line, text)
        }
    }
}

/// minisign over the release `files` (the artifacts, then the checksum file),
/// then `tools/verify-release.sh` must pass; without `RL_MINISIGN_KEY`, print
/// the off-box commands instead. A test build is never signed (the gate
/// refuses one with signing configured). Returns the summary's status line.
fn minisign_release(
    root: &Path,
    target: &Path,
    platform: &str,
    files: &[&Path],
    build: Build,
) -> Result<String, String> {
    // This run rebuilt the files: a signature left beside one no longer matches.
    for f in files {
        let _ = std::fs::remove_file(minisig_path(f));
    }
    match (build, minisign_steps(&process_env, files)?) {
        (_, Signing::Skipped) => {
            let (line, text) = unsigned_report(build, files);
            print!("{text}");
            Ok(line)
        }
        (Build::Release, Signing::Steps(steps)) => {
            run_sign_steps(&steps)?;
            verify_signed(root, target, platform, files)?;
            Ok("minisign: signed, verify-release ok".into())
        }
        (Build::Test, Signing::Steps(_)) => Err(format!(
            "dist: refusing to sign a test build ({ENV_MINISIGN_KEY} is set)"
        )),
    }
}

/// `tools/verify-release.sh <dir> packaging/minisign.pub` must exit 0, run on
/// a folder beside dist/ holding exactly these files and their `.minisig`:
/// dist/ also holds cargo's dist-profile output (rl-gui, rl-cli), which the
/// script fails as unlisted files.
fn verify_signed(
    root: &Path,
    target: &Path,
    platform: &str,
    files: &[&Path],
) -> Result<(), String> {
    let dir = target.join(format!("dist-verify-{platform}"));
    remove_dir(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    for f in files {
        for src in [f.to_path_buf(), minisig_path(f)] {
            let dst = dir.join(src.file_name().unwrap_or_default());
            if std::fs::hard_link(&src, &dst).is_err() {
                copy_file(&src, &dst)?;
            }
        }
    }
    let st = Command::new("bash")
        .arg(root.join("tools/verify-release.sh"))
        .arg(&dir)
        .arg(root.join("packaging/minisign.pub"))
        .current_dir(root)
        .status();
    remove_dir(&dir);
    match st {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!(
            "tools/verify-release.sh failed on the signed release (exit {}; 2 = \
             packaging/minisign.pub is not a valid key — commit the release public key)",
            s.code().unwrap_or(-1)
        )),
        Err(e) => Err(format!("run tools/verify-release.sh: {e}")),
    }
}

/// Extract the AppImage and require the `LICENSES/` folder inside it (the
/// squashfs-root scratch is removed on every path).
fn check_appimage_licenses(appimage: &Path) -> Result<(), String> {
    let cwd = appimage.parent().ok_or("AppImage has no parent dir")?;
    let mut cmd = Command::new(appimage);
    cmd.arg("--appimage-extract")
        .env("APPIMAGE_EXTRACT_AND_RUN", "1")
        .current_dir(cwd);
    let (code, _stdout, stderr) = run_capture(&mut cmd)?;
    let lic = cwd
        .join("squashfs-root")
        .join(LICENSES_DIR)
        .join(THIRD_PARTY_LICENSES);
    let ok = lic.is_file();
    remove_dir(cwd.join("squashfs-root"));
    if code != 0 || !ok {
        return Err(format!(
            "AppImage is missing {LICENSES_DIR}/{THIRD_PARTY_LICENSES} (extract exited {code})\n{stderr}"
        ));
    }
    println!("dist: licences ok — AppImage carries {LICENSES_DIR}/{THIRD_PARTY_LICENSES}");
    Ok(())
}

/// Require the `LICENSES/` entry inside the Windows zip (via `python3 -m
/// zipfile -l`, the same tool `build_zip` writes with).
fn check_zip_licenses(zip: &Path) -> Result<(), String> {
    let py = python3()?;
    let mut c = Command::new(&py);
    c.args(["-m", "zipfile", "-l", &zip.display().to_string()]);
    let (code, stdout, stderr) = run_capture(&mut c)?;
    if code != 0 {
        return Err(format!("python3 -m zipfile -l exited {code}:\n{stderr}"));
    }
    let want = format!("{LICENSES_DIR}/{THIRD_PARTY_LICENSES}");
    if !stdout.lines().any(|l| l.contains(&want)) {
        return Err(format!("zip is missing {want}:\n{stdout}"));
    }
    println!("dist: licences ok — zip carries {want}");
    Ok(())
}

// ---------------------------------------------------------------------------
// AppImage

/// Stage the AppDir under `<out>/appdir/` and run `appimagetool`. WSL has no
/// FUSE, so `APPIMAGE_EXTRACT_AND_RUN=1` is exported (harmless for the pack
/// step, required when the produced image is run for the smoke).
fn build_appimage(
    root: &Path,
    out: &Path,
    gui_bin: &Path,
    cli_bin: &Path,
    version: &str,
) -> Result<PathBuf, String> {
    let appdir = stage_appdir(root, out, gui_bin, cli_bin)?;
    let name = format!("raptor-lite-{version}-x86_64.AppImage");
    let tool = appimagetool()?;
    println!("dist: {} → {name}", tool.display());
    pack_appimage(&tool, &appdir, out, &name)
}

/// Stage the AppDir under `<out>/appdir/raptor-lite/`, emptied first
/// (finding 320). Returns the AppDir.
fn stage_appdir(
    root: &Path,
    out: &Path,
    gui_bin: &Path,
    cli_bin: &Path,
) -> Result<PathBuf, String> {
    let pkg = root.join("packaging/linux");
    let appdir = out.join("appdir").join("raptor-lite");
    fresh_dir(&appdir)?;
    std::fs::create_dir_all(appdir.join("usr/bin"))
        .map_err(|e| format!("mkdir {}: {e}", appdir.display()))?;
    copy_file(&pkg.join("AppRun"), &appdir.join("AppRun"))?;
    copy_file(
        &pkg.join("raptor-lite.desktop"),
        &appdir.join("raptor-lite.desktop"),
    )?;
    copy_file(
        &pkg.join("raptor-lite.png"),
        &appdir.join("raptor-lite.png"),
    )?;
    copy_file(gui_bin, &appdir.join("usr/bin/rl-gui"))?;
    copy_file(cli_bin, &appdir.join("usr/bin/rl-cli"))?;
    stage_licenses(root, &appdir)?;
    Ok(appdir)
}

/// Run `tool` (appimagetool) on `appdir` into `<out>/<name>`. The old image
/// is deleted first and the tool must exit 0 and write the file (finding
/// 320).
fn pack_appimage(tool: &Path, appdir: &Path, out: &Path, name: &str) -> Result<PathBuf, String> {
    let appimage = out.join(name);
    remove_stale(&appimage)?;
    let mut cmd = Command::new(tool);
    cmd.arg(appdir)
        .arg(name)
        .current_dir(out)
        .env("APPIMAGE_EXTRACT_AND_RUN", "1")
        .env("ARCH", "x86_64");
    let (code, stdout, stderr) = run_capture(&mut cmd)?;
    if code != 0 || !appimage.is_file() {
        return Err(format!(
            "appimagetool failed (exit {code}) or did not produce {}:\n{stdout}\n{stderr}",
            appimage.display()
        ));
    }
    Ok(appimage)
}

// ---------------------------------------------------------------------------
// .deb

/// Shared-library SONAME → Debian/Ubuntu (amd64) package name. Fail closed:
/// a library outside this table makes `dep_packages` fail rather than
/// shipping a deb with a missing `Depends` entry.
fn lib_to_package(lib: &str) -> Option<&'static str> {
    Some(match lib {
        // glibc (libm/libresolv/libpthread/libdl ship inside libc6; so does
        // the dynamic linker itself)
        "libc.so.6"
        | "libm.so.6"
        | "libresolv.so.2"
        | "libpthread.so.0"
        | "libdl.so.2"
        | "librt.so.1"
        | "ld-linux-x86-64.so.2" => "libc6",
        // the C++ runtime Rust's std links against
        "libstdc++.so.6" => "libstdc++6",
        "libgcc_s.so.1" => "libgcc-s1",
        // compression
        "libz.so.1" => "zlib1g",
        "libbz2.so.1.0" => "libbz2-1.0",
        "libbrotlicommon.so.1" | "libbrotlidec.so.1" | "libbrotlienc.so.1" => "libbrotli1",
        "libpng16.so.16" => "libpng16-16",
        // font stack (Slint text shaping)
        "libfontconfig.so.1" => "libfontconfig1",
        "libfreetype.so.6" => "libfreetype6",
        "libexpat.so.1" => "libexpat1",
        // X11 / Xwayland (winit backend)
        "libX11.so.6" => "libx11-6",
        "libX11-xcb.so.1" => "libx11-xcb1",
        "libXcursor.so.1" => "libxcursor1",
        "libXext.so.6" => "libxext6",
        "libXfixes.so.3" => "libxfixes3",
        "libXi.so.6" => "libxi6",
        "libXrender.so.1" => "libxrender1",
        "libXrandr.so.2" => "libxrandr2",
        "libxcb.so.1" => "libxcb1",
        "libxcb-render.so.0" => "libxcb-render0",
        "libxcb-render-util.so.0" => "libxcb-render-util0",
        "libxcb-shape.so.0" => "libxcb-shape0",
        "libxcb-sync.so.1" => "libxcb-sync1",
        "libxcb-xfixes.so.0" => "libxcb-xfixes0",
        "libxcb-xkb.so.1" => "libxcb-xkb1",
        "libxkbcommon.so.0" => "libxkbcommon0",
        "libxkbcommon-x11.so.0" => "libxkbcommon-x11-0",
        // Wayland (WSLg / wayland hosts)
        "libwayland-client.so.0" => "libwayland-client0",
        "libwayland-cursor.so.0" => "libwayland-cursor0",
        "libwayland-egl.so.1" => "libwayland-egl1",
        "libwayland-server.so.0" => "libwayland-server0",
        // EGL/GL, in case a GL renderer path is linked
        "libEGL.so.1" => "libegl1",
        "libGL.so.1" => "libgl1",
        "libGLESv2.so.2" => "libgles2",
        // GTK/glib, if a gtk interop feature ever gets linked in
        "libglib-2.0.so.0" => "libglib2.0-0",
        "libgobject-2.0.so.0" => "libglib2.0-0",
        "libgtk-3-0.so.0" => "libgtk-3-0",
        // X session libraries
        "libSM.so.6" => "libsm6",
        "libICE.so.6" => "libice6",
        other => {
            eprintln!("dist: warning: no package mapping for {other}");
            return None;
        }
    })
}

/// Classify one `ldd` output line: a shared-library reference (its SONAME —
/// including `=> not found` entries, which the binary still needs, so they
/// must end up in `Depends`), a kernel-provided object (vdso/vvar — no
/// package), or anything else (the header line, blank lines).
enum LddLine<'a> {
    Lib(&'a str),
    KernelProvided,
    Other,
}

fn classify_ldd_line(line: &str) -> LddLine<'_> {
    let t = line.trim();
    if t.is_empty() || t.starts_with('/') {
        return LddLine::Other; // header: the binary path itself
    }
    let name = t.split_whitespace().next().unwrap_or(t);
    if name.starts_with("linux-vdso") || name == "[vdso]" || name == "[vvar]" {
        return LddLine::KernelProvided;
    }
    if name.ends_with(".so") || name.contains(".so.") {
        return LddLine::Lib(name);
    }
    LddLine::Other
}

/// The `Depends` list: every shared library `ldd` reports for the GUI binary,
/// mapped to package names (deduplicated, sorted). A library without a known
/// package name fails — see `lib_to_package`.
fn dep_packages(bin: &Path) -> Result<Vec<String>, String> {
    let out = Command::new("ldd")
        .arg(bin)
        .output()
        .map_err(|e| format!("ldd {}: {e}", bin.display()))?;
    if !out.status.success() {
        return Err(format!(
            "ldd {} failed:\n{}",
            bin.display(),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let mut pkgs: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let LddLine::Lib(lib) = classify_ldd_line(line) {
            if let Some(pkg) = lib_to_package(lib) {
                if !pkgs.iter().any(|p| p == pkg) {
                    pkgs.push(pkg.to_string());
                }
            } else {
                return Err(format!(
                    "ldd reports `{lib}`, which has no Debian/Ubuntu package mapping \
                     (extend lib_to_package in xtask/src/dist.rs)"
                ));
            }
        }
    }
    if pkgs.is_empty() {
        return Err("ldd reported no shared libraries for the GUI binary — unexpected".into());
    }
    pkgs.sort();
    Ok(pkgs)
}

/// The packages the GUI loads at run time, which `ldd` cannot see (delta a6
/// F2): rfd's Save/Open dialogs `dlopen` libdbus-1.so.3 to reach the desktop
/// portal (zenity is rfd's fallback; the control file Recommends both), and
/// jiff reads the system time-zone database under /usr/share/zoneinfo.
const DEB_RUNTIME_DEPENDS: [&str; 2] = ["libdbus-1-3", "tzdata"];

/// The control `Depends`: the `ldd` packages plus `DEB_RUNTIME_DEPENDS`,
/// deduplicated and sorted.
fn deb_depends(mut pkgs: Vec<String>) -> Vec<String> {
    for p in DEB_RUNTIME_DEPENDS {
        if !pkgs.iter().any(|q| q == p) {
            pkgs.push(p.to_string());
        }
    }
    pkgs.sort();
    pkgs
}

/// Where the .deb installs the desktop entry and the 512x512 icon (finding
/// 053): after `apt install` the app is in the desktop menu.
const DEB_DESKTOP: &str = "usr/share/applications/raptor-lite.desktop";
const DEB_ICON: &str = "usr/share/icons/hicolor/512x512/apps/raptor-lite.png";
/// The package's doc folder, which holds the `LICENSES/` folder (P6-X14: it
/// was staged at the deb's root, so `apt install` wrote /LICENSES/).
const DEB_DOC_DIR: &str = "usr/share/doc/raptor-lite";
const DEB_LICENSES: &str = "usr/share/doc/raptor-lite/LICENSES/THIRD_PARTY_LICENSES.html";

/// The Debian form of the workspace version (finding 053). Debian reads the
/// text after the last `-` as the package revision, so `1.0.0-rc.1` would
/// sort ABOVE `1.0.0` and the final release would look like a downgrade;
/// `~` sorts below everything. After the first `-` the dots go and a `~`
/// joins: `1.0.0-rc.1` → `1.0.0~rc1`. No `-` → unchanged. Only the control
/// `Version:` uses it: the .deb FILE name keeps the workspace version
/// (GitHub mangles `~` in asset names, and SHA256SUMS must match).
fn deb_version(v: &str) -> String {
    match v.split_once('-') {
        Some((base, pre)) => format!("{base}~{}", pre.replace('.', "")),
        None => v.to_string(),
    }
}

/// Stage the deb tree under `<out>/deb/` (DEBIAN/control, usr/bin, the
/// desktop entry and the icon) and build it with `dpkg-deb`. The control
/// `Version:` is `deb_version` of the workspace version. Never installed.
fn build_deb(
    root: &Path,
    out: &Path,
    gui_bin: &Path,
    cli_bin: &Path,
    version: &str,
) -> Result<PathBuf, String> {
    let stage = stage_deb_tree(root, out, gui_bin, cli_bin)?;
    let pkgs = deb_depends(dep_packages(&stage.join("usr/bin/rl-gui"))?);
    let installed_size = installed_size_kib(&stage)?;

    let control = std::fs::read_to_string(root.join("packaging/linux/deb/control"))
        .map_err(|e| format!("read deb control template: {e}"))?;
    let control = control
        .replace("@VERSION@", &deb_version(version))
        .replace("@INSTALLED_SIZE@", &installed_size.to_string())
        .replace("@DEPENDS@", &pkgs.join(", "));
    std::fs::write(stage.join("DEBIAN/control"), control)
        .map_err(|e| format!("write DEBIAN/control: {e}"))?;

    let deb = out.join(format!("raptor-lite_{version}_amd64.deb"));
    remove_stale(&deb)?;
    let tool = dpkg_deb()?;
    println!(
        "dist: dpkg-deb → {} (Version: {}, Depends: {})",
        deb.file_name().unwrap_or_default().to_string_lossy(),
        deb_version(version),
        pkgs.join(", ")
    );
    let st = Command::new(&tool)
        .args(["--build", "--root-owner-group"])
        .arg(&stage)
        .arg(&deb)
        .status()
        .map_err(|e| format!("dpkg-deb: {e}"))?;
    if !st.success() {
        return Err("dpkg-deb --build exited non-zero".into());
    }
    Ok(deb)
}

/// Stage the deb tree under `<out>/deb/raptor-lite/`, emptied first
/// (finding 320): usr/bin, the desktop entry, the icon and the licences
/// (DEBIAN/control is written by `build_deb`). Returns the tree.
fn stage_deb_tree(
    root: &Path,
    out: &Path,
    gui_bin: &Path,
    cli_bin: &Path,
) -> Result<PathBuf, String> {
    let stage = out.join("deb").join("raptor-lite");
    fresh_dir(&stage)?;
    std::fs::create_dir_all(stage.join("DEBIAN")).map_err(|e| e.to_string())?;
    copy_file(gui_bin, &stage.join("usr/bin/rl-gui"))?;
    copy_file(cli_bin, &stage.join("usr/bin/rl-cli"))?;
    let pkg = root.join("packaging/linux");
    copy_file(&pkg.join("raptor-lite.desktop"), &stage.join(DEB_DESKTOP))?;
    copy_file(&pkg.join("raptor-lite.png"), &stage.join(DEB_ICON))?;
    stage_licenses(root, &stage.join(DEB_DOC_DIR))?;
    Ok(stage)
}

/// Sum of the staged file sizes in KiB (the control `Installed-Size`).
fn installed_size_kib(stage: &Path) -> Result<u64, String> {
    let mut bytes: u64 = 0;
    walk(stage, &mut bytes)?;
    Ok(bytes.div_ceil(1024))
}

fn walk(dir: &Path, acc: &mut u64) -> Result<(), String> {
    for entry in std::fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let p = entry.path();
        if p.is_dir() {
            walk(&p, acc)?;
        } else {
            *acc += entry.metadata().map_err(|e| e.to_string())?.len();
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Windows (P6-B1b) — cross-built in WSL

/// Cross-builds both binaries for `x86_64-pc-windows-gnu`, packs them (with
/// the mingw runtime DLLs they need and the licenses) into a zip, builds the
/// NSIS installer from `packaging/windows/installer.nsi`, and smoke-runs the
/// unpacked `rl-cli.exe --version` through WSL interop. The GUI is never
/// launched and the installer is never run (the owner checks those by hand).
fn windows(opts: &DistOpts) -> Result<(), String> {
    let root = paths::repo_root()?;
    let version = workspace_version(&root)?;
    let publisher = workspace_publisher(&root)?;
    println!("dist windows: version {version}, publisher {publisher}");
    let (commit, build) = release_commit(&root, &version, true, opts)?;
    // The tag both re-checks want on HEAD (a release build only).
    let tag = (build == Build::Release).then(|| format!("v{version}"));
    // A release build must run the Windows smoke (fix-check a6 F4): no
    // Windows temp fails here, before the build, not after it.
    let win_temp = windows_smoke_temp(build, find_windows_temp())?;

    // 0. Licences first (P6-B2c): fail fast, before the expensive build.
    let target = crate::target_dir(&root)?;
    let out = out_dir(&target, build);
    std::fs::create_dir_all(&out).map_err(|e| format!("mkdir {}: {e}", out.display()))?;
    let _lock = lock_dist(&target)?;
    check_licenses(&root, &target)?;
    signing_preflight(true)?;
    let builder = builder_paths(&root, &target)?;
    let mut own_flags = remap_flags(&builder);
    own_flags.push(WINDOWS_STACK_FLAG.into());
    let rustflags = dist_rustflags(&process_env, &own_flags);
    let cflags = dist_cflags(&process_env, &builder)?;

    // 1. Cross-build both binaries with the dist profile. As on linux, only
    //    the two product bins — not rl-gui's ui_shots/gui_bench. `--locked`
    //    (P6-F008) as on linux: the release builds from the committed lock.
    //    Builder paths are remapped (finding 324; with `--target` the flags
    //    reach the target crates only, not build scripts).
    let bin_dir = target.join("x86_64-pc-windows-gnu").join("dist");
    println!(
        "dist: cargo build --profile dist --target x86_64-pc-windows-gnu --locked (build dir {}; \
         {REMAP_NOTE})",
        target.display()
    );
    let st = Command::new("cargo")
        .args([
            "build",
            "--profile",
            "dist",
            "--target",
            "x86_64-pc-windows-gnu",
            "--locked",
            "-p",
            "rl-gui",
            "--bin",
            "rl-gui",
            "-p",
            "rl-cli",
            "--bin",
            "rl-cli",
        ])
        .env("RL_BUILD_COMMIT", &commit)
        .env("CARGO_ENCODED_RUSTFLAGS", &rustflags)
        .env("CFLAGS", &cflags)
        .current_dir(&root)
        .status()
        .map_err(|e| format!("cargo build --profile dist: {e}"))?;
    if !st.success() {
        return Err(
            "cargo build --profile dist --target x86_64-pc-windows-gnu exited non-zero".into(),
        );
    }
    recheck_tree(&root, &commit, tag.as_deref())?;

    // 2. Sizes — printed for information only (no budget, nothing fails).
    let gui_bin = bin_dir.join("rl-gui.exe");
    let cli_bin = bin_dir.join("rl-cli.exe");
    for b in [&gui_bin, &cli_bin] {
        let n = fs_len(b).ok_or_else(|| format!("built binary missing: {}", b.display()))?;
        println!(
            "dist: {} {} ({n} bytes) — stripped, profile dist",
            b.file_name().unwrap_or_default().to_string_lossy(),
            human(n)
        );
    }

    // 2b. P6-M6: the GUI exe must be a GUI-subsystem exe — a console exe
    //     opens a console window full of diagnostics beside the app.
    check_gui_subsystem(&gui_bin)?;
    check_stack_reserve(&gui_bin)?;
    // 2c. P6-BRAND: rl-gui.exe carries the feather icon (build.rs's windres
    //     step, PLAN §9.6 exception) — without it Explorer, the taskbar and
    //     pinned shortcuts show the generic exe icon.
    check_exe_icon(&gui_bin)?;
    // 2d. P6-G19: the same .rc also embeds the exe's version information
    //     (resource type 16 — Windows' file-properties dialog), with the one
    //     publisher and the workspace version beside the icon; finding 326:
    //     read back under the declared translation's string table, as
    //     Windows does. (The staged exe is a byte copy of this one.)
    check_exe_version(&gui_bin, &version, &publisher)?;
    // 2e. Finding 324: no builder path (home dir, user name) left inside.
    let needles = builder_needles(&builder);
    for b in [&gui_bin, &cli_bin] {
        check_no_builder_paths(b, &needles)?;
    }

    // 3. Stage the zip contents under <out>/windows-stage/, emptied first
    //    (finding 320): exes, the LICENSES/ folder, and the installer icon —
    //    the icon is for makensis, not the zip.
    let stage = stage_windows(&root, &out, &gui_bin, &cli_bin)?;

    // 3b. Authenticode (optional, P6-G13): the staged exes, before they go
    //     into the zip and the installer.
    let authenticode = authenticode_sign(&[&stage.join("rl-gui.exe"), &stage.join("rl-cli.exe")])?;

    // 4. The mingw runtime DLLs the exes import (nothing, when the CRT is
    //    linked statically).
    let dlls = collect_runtime_dlls(&[gui_bin.clone(), cli_bin.clone()])?;
    for dll in &dlls {
        let src = find_mingw_dll(dll)?;
        let dst = stage.join(dll);
        strip_dll(&src, &dst)?;
        println!(
            "dist: bundling {dll} ({}; {} from {})",
            human(file_len(&dst)?),
            human(file_len(&src)?),
            src.display()
        );
    }

    // 5. The zip (then verify the LICENSES/ folder landed inside it).
    let zip = build_zip(&stage, &version)?;
    check_zip_licenses(&zip)?;

    // 6. The NSIS installer.
    let setup = build_setup(&makensis_tool()?, &root, &stage, &version, &publisher)?;
    // 6b. Authenticode: the installer itself.
    authenticode_sign(&[&setup])?;

    // 7. Smoke: unpack the zip into a scratch dir under the Windows user
    //    temp and run rl-cli.exe --version through WSL interop. Only a test
    //    build gets here with no temp (`windows_smoke_temp`).
    match &win_temp {
        Some(temp) => {
            let line = smoke_windows_cli(&zip, temp)?;
            println!("dist: smoke ok — Windows rl-cli.exe --version: {line}");
        }
        None => {
            println!(
                "dist: smoke skip — no Windows user temp dir found \
                 (running outside WSL?)"
            )
        }
    }

    // 8. SHA256SUMS-windows over every artifact this run produced (P6-B2c),
    //    once the tree is checked again: staging and makensis read the
    //    installer script and the licences from it (fix-check a6 F3).
    recheck_tree(&root, &commit, tag.as_deref())?;
    let sums = write_sha256sums(&out, &[&zip, &setup], "windows")?;
    println!(
        "dist: wrote {} ({} entries)",
        sums.display(),
        artifacts_count(&sums)?
    );

    // 9. minisign: the artifacts, then the checksum file (P6-G13).
    let minisign = minisign_release(&root, &target, "windows", &[&zip, &setup, &sums], build)?;

    print!(
        "{}",
        done_summary(
            build,
            &commit,
            &[&zip, &setup, &sums],
            &[&minisign, &authenticode]
        )
    );
    Ok(())
}

/// Stage the zip and installer contents under `<out>/windows-stage/`,
/// emptied first (finding 320): a DLL an earlier run bundled must not ride
/// along. The runtime DLLs and Authenticode come after. Returns the stage.
fn stage_windows(
    root: &Path,
    out: &Path,
    gui_bin: &Path,
    cli_bin: &Path,
) -> Result<PathBuf, String> {
    let stage = out.join("windows-stage");
    fresh_dir(&stage)?;
    copy_file(gui_bin, &stage.join("rl-gui.exe"))?;
    copy_file(cli_bin, &stage.join("rl-cli.exe"))?;
    copy_file(&root.join("LICENSE"), &stage.join("LICENSE"))?;
    stage_licenses(root, &stage)?;
    let icon = root.join("packaging/windows/raptor-lite.ico");
    copy_file(&icon, &stage.join("raptor-lite.ico"))?;
    Ok(stage)
}

/// Artifact names (the version goes in the file name, PLAN §11 P6-B1).
fn zip_name(version: &str) -> String {
    format!("raptor-lite-{version}-windows-x86_64.zip")
}

fn setup_name(version: &str) -> String {
    format!("raptor-lite-{version}-setup.exe")
}

/// P6-X138: the main thread's stack on Windows. Building the app's window takes
/// about 1.4 MB of it in a release build and mingw-ld reserves 2 MB; Linux gives
/// 8 MB. A reserve is address space, not memory.
const WINDOWS_STACK_BYTES: u32 = 8 << 20;
const WINDOWS_STACK_FLAG: &str = "-Clink-arg=-Wl,--stack,8388608";

/// PE optional-header `Subsystem` values (winnt.h `IMAGE_SUBSYSTEM_*`).
const PE_SUBSYSTEM_GUI: u16 = 2;
const PE_SUBSYSTEM_CONSOLE: u16 = 3;

/// How much of the exe `check_gui_subsystem` reads: the headers sit in the
/// first few hundred bytes (`e_lfanew` is 0x80 for mingw-ld output); a
/// header past this fails closed as truncated.
const PE_HEAD_BYTES: u64 = 4096;

fn le_u16(b: &[u8], at: usize) -> Option<u16> {
    let s = b.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn le_u32(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// The `Subsystem` field of a PE image (P6-M6): `e_lfanew` at 0x3C points at
/// the `PE\0\0` signature, the 20-byte COFF header follows, and `Subsystem`
/// sits 68 bytes into the optional header in both PE32 (magic 0x10b) and
/// PE32+ (0x20b).
fn pe_subsystem(b: &[u8]) -> Result<u16, String> {
    if b.get(0..2) != Some(b"MZ".as_slice()) {
        return Err("not a PE image (no MZ header)".into());
    }
    let pe = le_u32(b, 0x3c).ok_or("truncated DOS header")? as usize;
    if b.get(pe..pe.saturating_add(4)) != Some(b"PE\0\0".as_slice()) {
        return Err(format!("no PE signature at e_lfanew {pe:#x}"));
    }
    let opt = pe + 4 + 20;
    let magic = le_u16(b, opt).ok_or("truncated optional header")?;
    if magic != 0x10b && magic != 0x20b {
        return Err(format!("unknown optional-header magic {magic:#x}"));
    }
    le_u16(b, opt + 68).ok_or_else(|| "truncated optional header (no Subsystem)".into())
}

/// The low half of a PE image's `SizeOfStackReserve` (P6-X138): 72 bytes into the
/// optional header in both PE32 and PE32+ (little endian, so a PE32+ image's
/// eight bytes start with it).
fn pe_stack_reserve(b: &[u8]) -> Result<u32, String> {
    pe_subsystem(b)?; // MZ, the PE signature and a known magic
    let pe = le_u32(b, 0x3c).ok_or("truncated DOS header")? as usize;
    le_u32(b, pe + 4 + 20 + 72).ok_or_else(|| "truncated optional header (no stack size)".into())
}

/// `dist windows` step 2b (P6-X138): the exe reserves the stack it needs.
fn check_stack_reserve(exe: &Path) -> Result<(), String> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(exe)
        .and_then(|f| f.take(PE_HEAD_BYTES).read_to_end(&mut head))
        .map_err(|e| format!("read {}: {e}", exe.display()))?;
    let got = pe_stack_reserve(&head).map_err(|e| format!("{}: {e}", exe.display()))?;
    if got < WINDOWS_STACK_BYTES {
        return Err(format!(
            "{}: the main thread's stack is {got} bytes, expected {WINDOWS_STACK_BYTES} (P6-X138 — \
             {WINDOWS_STACK_FLAG} did not reach the linker)",
            exe.display()
        ));
    }
    println!("dist: main thread stack ok — {} MB", got >> 20);
    Ok(())
}

/// The verdict on rl-gui.exe's head: GUI (2) passes with the line `dist`
/// prints; console (3) or anything else fails.
fn gui_subsystem_verdict(name: &str, head: &[u8]) -> Result<String, String> {
    match pe_subsystem(head).map_err(|e| format!("{name}: {e}"))? {
        PE_SUBSYSTEM_GUI => Ok(format!(
            "dist: {name} subsystem ok — GUI ({PE_SUBSYSTEM_GUI}), no console window"
        )),
        PE_SUBSYSTEM_CONSOLE => Err(format!(
            "{name}: PE subsystem is console ({PE_SUBSYSTEM_CONSOLE}), expected GUI \
             ({PE_SUBSYSTEM_GUI}): the app would open a console window (P6-M6 — rl-gui's \
             windows_subsystem attribute)"
        )),
        other => Err(format!(
            "{name}: PE subsystem is {other}, expected GUI ({PE_SUBSYSTEM_GUI}) (P6-M6)"
        )),
    }
}

/// `dist windows` step 2b (P6-M6): the GUI exe opens no console window.
fn check_gui_subsystem(exe: &Path) -> Result<(), String> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(exe)
        .and_then(|f| f.take(PE_HEAD_BYTES).read_to_end(&mut head))
        .map_err(|e| format!("read {}: {e}", exe.display()))?;
    let name = exe
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    println!("{}", gui_subsystem_verdict(&name, &head)?);
    Ok(())
}

/// The resource type of an icon group (winuser.h `RT_GROUP_ICON`): the entry
/// Explorer reads for an exe's icon; `RT_ICON` (3) holds the images it names.
const PE_RT_GROUP_ICON: u32 = 14;

/// The type IDs at the root of a PE image's resource directory (P6-BRAND).
/// The optional header's data directory 2 gives the resource table's RVA;
/// the section table maps it to a file offset; the root
/// `IMAGE_RESOURCE_DIRECTORY` (16 bytes) is followed by its named entries,
/// then its ID entries (8 bytes each: the ID, then the offset). An image
/// without a resource table has no types; a malformed one is an error.
fn pe_resource_types(b: &[u8]) -> Result<Vec<u32>, String> {
    let Some(root) = pe_resource_root(b)? else {
        return Ok(Vec::new());
    };
    Ok(pe_resource_entries(b, root)?
        .into_iter()
        .filter(|(name, _)| name & 0x8000_0000 == 0) // ID entries, not named ones
        .map(|(id, _)| id & 0xffff)
        .collect())
}

/// The file offset of `rva`: the section that holds it maps it (its raw data
/// starts at `PointerToRawData`); `None` when no section does.
fn pe_rva_offset(b: &[u8], rva: u32) -> Option<usize> {
    let pe = le_u32(b, 0x3c)? as usize;
    let sections = usize::from(le_u16(b, pe + 6)?);
    let table = pe + 4 + 20 + usize::from(le_u16(b, pe + 20)?);
    (0..sections).find_map(|i| {
        let sh = table + 40 * i;
        let vsize = le_u32(b, sh + 8)?;
        let va = le_u32(b, sh + 12)?;
        let raw_size = le_u32(b, sh + 16)?;
        let raw = le_u32(b, sh + 20)?;
        let span = vsize.max(raw_size);
        (va <= rva && rva - va < span).then(|| raw as usize + (rva - va) as usize)
    })
}

/// The file offset of a PE image's resource table (data directory 2), or
/// `None` when the image has none; a table outside every section is an error.
fn pe_resource_root(b: &[u8]) -> Result<Option<usize>, String> {
    pe_subsystem(b)?; // MZ, the PE signature and a known magic
    let pe = le_u32(b, 0x3c).ok_or("truncated DOS header")? as usize;
    le_u16(b, pe + 6).ok_or("truncated COFF header")?;
    le_u16(b, pe + 20).ok_or("truncated COFF header")?;
    let opt = pe + 4 + 20;
    let (count_at, dirs_at) = match le_u16(b, opt) {
        Some(0x20b) => (opt + 108, opt + 112),
        _ => (opt + 92, opt + 96),
    };
    let count = le_u32(b, count_at).ok_or("truncated optional header")?;
    if count < 3 {
        return Ok(None);
    }
    let rva = le_u32(b, dirs_at + 16).ok_or("truncated data directories")?;
    let size = le_u32(b, dirs_at + 20).ok_or("truncated data directories")?;
    if rva == 0 || size == 0 {
        return Ok(None);
    }
    pe_rva_offset(b, rva)
        .map(Some)
        .ok_or_else(|| format!("resource table RVA {rva:#x} is in no section"))
}

/// The entries of the `IMAGE_RESOURCE_DIRECTORY` at file offset `dir` (16
/// bytes, then its named entries, then its ID entries, 8 bytes each: the name
/// or ID, then the offset), as (name-or-ID, offset) pairs.
fn pe_resource_entries(b: &[u8], dir: usize) -> Result<Vec<(u32, u32)>, String> {
    let named = usize::from(le_u16(b, dir + 12).ok_or("truncated resource directory")?);
    let ids = usize::from(le_u16(b, dir + 14).ok_or("truncated resource directory")?);
    (0..named + ids)
        .map(|i| {
            let e = dir + 16 + 8 * i;
            le_u32(b, e)
                .zip(le_u32(b, e + 4))
                .ok_or_else(|| "truncated resource directory entries".to_string())
        })
        .collect()
}

/// The bytes of the first resource of type `ty` (its first name, then its
/// first language), or `None` when the image has no such type. The name and
/// language levels are directories (the entry's offset has the high bit set
/// and counts from the table's start); the leaf is an
/// `IMAGE_RESOURCE_DATA_ENTRY`: the data's RVA, then its size.
fn pe_resource_data(b: &[u8], ty: u32) -> Result<Option<&[u8]>, String> {
    let Some(root) = pe_resource_root(b)? else {
        return Ok(None);
    };
    let Some(&(_, mut off)) = pe_resource_entries(b, root)?
        .iter()
        .find(|(id, _)| *id == ty)
    else {
        return Ok(None);
    };
    for level in ["name", "language"] {
        if off & 0x8000_0000 == 0 {
            return Err(format!(
                "resource type {ty}: its {level} level is not a directory"
            ));
        }
        let dir = root + (off & 0x7fff_ffff) as usize;
        let Some(&(_, next)) = pe_resource_entries(b, dir)?.first() else {
            return Err(format!("resource type {ty}: an empty {level} directory"));
        };
        off = next;
    }
    if off & 0x8000_0000 != 0 {
        return Err(format!(
            "resource type {ty}: a directory where its data entry belongs"
        ));
    }
    let leaf = root + off as usize;
    let rva = le_u32(b, leaf).ok_or("truncated resource data entry")?;
    let size = le_u32(b, leaf + 4).ok_or("truncated resource data entry")? as usize;
    let at = pe_rva_offset(b, rva)
        .ok_or_else(|| format!("resource type {ty}: data RVA {rva:#x} is in no section"))?;
    b.get(at..at.saturating_add(size))
        .map(Some)
        .ok_or_else(|| format!("resource type {ty}: its data runs past the end of the image"))
}

/// The verdict on rl-gui.exe's resources: an `RT_GROUP_ICON` passes with the
/// line `dist` prints; none fails.
fn exe_icon_verdict(name: &str, exe: &[u8]) -> Result<String, String> {
    let types = pe_resource_types(exe).map_err(|e| format!("{name}: {e}"))?;
    if types.contains(&PE_RT_GROUP_ICON) {
        Ok(format!(
            "dist: {name} icon ok — RT_GROUP_ICON in its resources (packaging/windows/raptor-lite.ico)"
        ))
    } else {
        Err(format!(
            "{name}: no RT_GROUP_ICON resource (resource types {types:?}): Explorer would show the \
             generic exe icon (P6-BRAND — rl-gui's build.rs embeds the .ico with \
             x86_64-w64-mingw32-windres; look for its cargo:warning)"
        ))
    }
}

/// `dist windows` step 2c (P6-BRAND): the GUI exe carries its icon.
fn check_exe_icon(exe: &Path) -> Result<(), String> {
    let bytes = std::fs::read(exe).map_err(|e| format!("read {}: {e}", exe.display()))?;
    let name = exe
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    println!("{}", exe_icon_verdict(&name, &bytes)?);
    Ok(())
}

/// The resource type of a version-information block (winuser.h `RT_VERSION`):
/// the `1 VERSIONINFO` build.rs's windres step embeds beside the icon (P6-G19)
/// — the company name Windows shows in the file-properties dialog.
const PE_RT_VERSION: u32 = 16;

/// One block of a `VS_VERSIONINFO` tree (winver.h): `wLength`,
/// `wValueLength`, `wType` (1 = text, whose value length counts UTF-16
/// units), a NUL-terminated UTF-16 key, padding to 32 bits, the value,
/// padding, then the child blocks up to `wLength`.
struct VerBlock<'a> {
    key: String,
    value: &'a [u8],
    children: Vec<VerBlock<'a>>,
}

impl<'a> VerBlock<'a> {
    fn child(&self, key: &str) -> Option<&VerBlock<'a>> {
        self.children.iter().find(|c| c.key == key)
    }
}

/// The deepest a version tree goes below its root: StringFileInfo → its
/// string table → a string.
const VER_DEPTH: usize = 3;

fn align4(n: usize) -> usize {
    n.saturating_add(3) & !3
}

/// The block at the start of `b` (32-bit aligned) and its `wLength`.
fn ver_block(b: &[u8], depth: usize) -> Result<(VerBlock<'_>, usize), String> {
    let head = |at| {
        le_u16(b, at)
            .map(usize::from)
            .ok_or("truncated version block")
    };
    let (len, value_len, text) = (head(0)?, head(2)?, head(4)? == 1);
    let b = b
        .get(..len)
        .filter(|_| len >= 6)
        .ok_or("a version block's length runs past its parent")?;
    let mut key = Vec::new();
    let mut at = 6;
    while let Some(c) = le_u16(b, at).filter(|&c| c != 0) {
        key.push(c);
        at += 2;
    }
    if le_u16(b, at).is_none() {
        return Err("a version block's key has no NUL".into());
    }
    let key = String::from_utf16(&key).map_err(|_| "a version block's key is not UTF-16")?;
    let start = align4(at + 2).min(len);
    let end = start
        .saturating_add(if text { value_len * 2 } else { value_len })
        .min(len);
    let mut children = Vec::new();
    let mut at = align4(end);
    while at < len && le_u16(b, at).is_some_and(|l| l != 0) {
        if depth == 0 {
            return Err(format!("version block `{key}` nests too deep"));
        }
        let (child, child_len) = ver_block(&b[at..], depth - 1)?;
        children.push(child);
        at = align4(at + child_len);
    }
    let value = &b[start..end];
    Ok((
        VerBlock {
            key,
            value,
            children,
        },
        len,
    ))
}

/// A text value: UTF-16 up to its NUL.
fn utf16z(v: &[u8]) -> String {
    let units: Vec<u16> = v
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&c| c != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// The strings Windows' file-properties dialog shows, found the way
/// `VerQueryValue` finds them (finding 326): the first `VarFileInfo` →
/// `Translation` pair (language, code page) names the string table in eight
/// hex digits (0x0409 / 1252 → `040904E4`). Returns that key and the table's
/// (name, value) strings.
fn version_strings(res: &[u8]) -> Result<(String, Vec<(String, String)>), String> {
    let (root, _) = ver_block(res, VER_DEPTH)?;
    if root.key != "VS_VERSION_INFO" {
        return Err(format!("the version resource's key is `{}`", root.key));
    }
    let tr = root
        .child("VarFileInfo")
        .and_then(|v| v.child("Translation"))
        .ok_or("no VarFileInfo\\Translation")?;
    let (Some(lang), Some(cp)) = (le_u16(tr.value, 0), le_u16(tr.value, 2)) else {
        return Err("an empty VarFileInfo\\Translation".into());
    };
    let want = format!("{lang:04X}{cp:04X}");
    let sfi = root.child("StringFileInfo").ok_or("no StringFileInfo")?;
    let Some(table) = sfi
        .children
        .iter()
        .find(|t| t.key.eq_ignore_ascii_case(&want))
    else {
        let keys: Vec<&str> = sfi.children.iter().map(|t| t.key.as_str()).collect();
        return Err(format!(
            "its strings sit under StringFileInfo {keys:?}, but the translation \
             {lang:#06x}/{cp} looks them up under `{want}`"
        ));
    };
    let strings = table
        .children
        .iter()
        .map(|s| (s.key.clone(), utf16z(s.value)))
        .collect();
    Ok((want, strings))
}

/// The verdict on rl-gui.exe's version information: its `RT_VERSION`
/// resource must hold, under the declared translation's string table
/// (finding 326), `CompanyName` = the one publisher and `ProductVersion` =
/// the workspace version; the line `dist` prints, or what is wrong.
fn exe_version_verdict(
    name: &str,
    exe: &[u8],
    version: &str,
    publisher: &str,
) -> Result<String, String> {
    let types = pe_resource_types(exe).map_err(|e| format!("{name}: {e}"))?;
    if !types.contains(&PE_RT_VERSION) {
        return Err(format!(
            "{name}: no RT_VERSION resource (resource types {types:?}): Windows would show \
             no product version (P6-G19 — rl-gui's build.rs embeds it with \
             x86_64-w64-mingw32-windres; look for its cargo:warning)"
        ));
    }
    let res = pe_resource_data(exe, PE_RT_VERSION)
        .map_err(|e| format!("{name}: {e}"))?
        .ok_or_else(|| format!("{name}: no RT_VERSION data"))?;
    let (key, strings) = version_strings(res).map_err(|e| {
        format!(
            "{name}: version info: {e}: Windows would show no product name or version \
             (finding 326 — rl-gui's build.rs .rc)"
        )
    })?;
    let get = |k: &str| {
        strings
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    };
    let wrong: Vec<String> = [("CompanyName", publisher), ("ProductVersion", version)]
        .into_iter()
        .filter(|&(field, want)| get(field) != Some(want))
        .map(|(field, want)| format!("{field} {:?}, expected `{want}`", get(field)))
        .collect();
    if !wrong.is_empty() {
        return Err(format!(
            "{name}: version strings under StringFileInfo\\{key}: {}",
            wrong.join("; ")
        ));
    }
    Ok(format!(
        "dist: {name} version info ok — StringFileInfo\\{key}: CompanyName `{publisher}`, \
         ProductVersion `{version}`"
    ))
}

/// `dist windows` step 2d (P6-G19, finding 326): the GUI exe carries its
/// version information where Windows reads it.
fn check_exe_version(exe: &Path, version: &str, publisher: &str) -> Result<(), String> {
    let bytes = std::fs::read(exe).map_err(|e| format!("read {}: {e}", exe.display()))?;
    let name = exe
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    println!(
        "{}",
        exe_version_verdict(&name, &bytes, version, publisher)?
    );
    Ok(())
}

// --- DLL imports

/// Parse one `objdump -p` line: a DLL import (`DLL Name: X`, lowercased) or
/// anything else (section headers, import tables, ...).
fn parse_dll_import(line: &str) -> Option<String> {
    let t = line.trim();
    let name = t.strip_prefix("DLL Name:")?.trim().to_lowercase();
    (!name.is_empty()).then_some(name)
}

/// A DLL that Windows itself provides (so the bundle never ships OS files).
/// Fail closed: anything not recognised here must be resolvable as a mingw
/// runtime DLL on the host or the build fails — same rule as the deb's
/// `Depends` table.
fn is_windows_system_dll(name: &str) -> bool {
    // UCRT / WinRT contracts resolve to OS libraries on every modern Windows.
    if name.starts_with("api-ms-win-") || name.starts_with("ext-ms-win-") {
        return true;
    }
    matches!(
        name,
        "kernel32.dll"
            | "kernelbase.dll"
            | "ntdll.dll"
            | "user32.dll"
            | "gdi32.dll"
            | "gdiplus.dll"
            | "advapi32.dll"
            | "ole32.dll"
            | "oleaut32.dll"
            | "combase.dll"
            | "shell32.dll"
            | "shcore.dll"
            | "shlwapi.dll"
            | "comctl32.dll"
            | "comdlg32.dll"
            | "ws2_32.dll"
            | "winmm.dll"
            | "wininet.dll"
            | "iphlpapi.dll"
            | "crypt32.dll"
            | "wintrust.dll"
            | "bcryptprimitives.dll"
            | "version.dll"
            | "dwmapi.dll"
            | "uxtheme.dll"
            | "opengl32.dll"
            | "dinput8.dll"
            | "dbghelp.dll"
            | "userenv.dll"
            | "msimg32.dll"
            | "dwrite.dll"
            | "imm32.dll"
            | "uiautomationcore.dll"
            | "d3d11.dll"
            | "dxgi.dll"
            // the legacy MS C runtime: shipped with every Windows, imported by
            // mingw cross builds
            | "msvcrt.dll"
    )
}

/// The `objdump -p` imports of one PE image, as parsed DLL names.
fn dll_imports(objdump: &Path, image: &Path) -> Result<Vec<String>, String> {
    let out = Command::new(objdump)
        .arg("-p")
        .arg(image)
        .output()
        .map_err(|e| format!("objdump {}: {e}", image.display()))?;
    if !out.status.success() {
        return Err(format!(
            "objdump {} failed:\n{}",
            image.display(),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let mut imports = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(name) = parse_dll_import(line) {
            imports.push(name);
        }
    }
    Ok(imports)
}

/// The mingw runtime DLLs an exe set needs: every `objdump -p` import that
/// is not a Windows system DLL — transitively, because a staged mingw DLL
/// has imports of its own (`libstdc++-6.dll` needs `libgcc_s_seh-1.dll` and
/// `libwinpthread-1.dll`), and a missing transitive DLL makes the process
/// hang at startup without any error (no dialog on WSL interop). Fail closed
/// as before: an import resolvable neither as a system DLL nor on the host
/// fails the build. Deduplicated and sorted (empty when the CRT is linked
/// statically and nothing C++ is in the tree).
fn collect_runtime_dlls(exes: &[PathBuf]) -> Result<Vec<String>, String> {
    let objdump = mingw_tool("x86_64-w64-mingw32-objdump")?;
    let mut dlls: Vec<String> = Vec::new();
    let mut queue: Vec<PathBuf> = exes.to_vec();
    while let Some(image) = queue.pop() {
        for name in dll_imports(&objdump, &image)? {
            if is_windows_system_dll(&name) || dlls.iter().any(|d| d == &name) {
                continue;
            }
            let host_dll = find_mingw_dll(&name)?;
            dlls.push(name);
            queue.push(host_dll);
        }
    }
    dlls.sort();
    Ok(dlls)
}

/// The size of a file in bytes.
fn file_len(path: &Path) -> Result<u64, String> {
    std::fs::metadata(path)
        .map(|m| m.len())
        .map_err(|e| format!("stat {}: {e}", path.display()))
}

/// Copy a mingw runtime DLL without its debug data (P6-X146: the host's
/// `libstdc++-6.dll` is 26.8 MB, of which 2.2 MB are loaded). Fail closed:
/// every other section must be the host DLL's byte for byte, so what Windows
/// loads and runs is unchanged. The PE time stamp stays the host DLL's
/// (`SOURCE_DATE_EPOCH`), so two builds give the same bytes.
fn strip_dll(src: &Path, dst: &Path) -> Result<(), String> {
    let read = |p: &Path| std::fs::read(p).map_err(|e| format!("read {}: {e}", p.display()));
    let before = read(src)?;
    let (stamp, loaded) =
        pe_loaded_sections(&before).map_err(|e| format!("{}: {e}", src.display()))?;
    let out = Command::new(mingw_tool("x86_64-w64-mingw32-strip")?)
        .env("SOURCE_DATE_EPOCH", stamp.to_string())
        .arg("-o")
        .arg(dst)
        .arg(src)
        .output()
        .map_err(|e| format!("strip {}: {e}", src.display()))?;
    if !out.status.success() {
        return Err(format!(
            "strip {} failed:\n{}",
            src.display(),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let (_, after) =
        pe_loaded_sections(&read(dst)?).map_err(|e| format!("{}: {e}", dst.display()))?;
    if after != loaded {
        return Err(format!(
            "strip changed a loaded section of {}: not bundling it",
            src.display()
        ));
    }
    Ok(())
}

/// One section of a PE image: name, virtual address, virtual size, raw bytes.
type PeSection = (String, u32, u32, Vec<u8>);

/// The COFF time stamp of a PE image and its sections without the debug ones.
/// Debug sections have names longer than 8 bytes, so the header holds `/n`
/// (an offset into the string table) for them.
fn pe_loaded_sections(image: &[u8]) -> Result<(u32, Vec<PeSection>), String> {
    let u32_at = |at: usize| -> Result<u32, String> {
        image
            .get(at..at + 4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_le_bytes)
            .ok_or_else(|| "cut-off PE image".to_owned())
    };
    let u16_at = |at: usize| -> Result<usize, String> { Ok((u32_at(at)? & 0xffff) as usize) };
    let pe = u32_at(0x3c)? as usize;
    if image.get(pe..pe + 4) != Some(b"PE\0\0".as_slice()) {
        return Err("not a PE image".to_owned());
    }
    let stamp = u32_at(pe + 8)?;
    let table = pe + 24 + u16_at(pe + 20)?;
    let mut sections = Vec::new();
    for i in 0..u16_at(pe + 6)? {
        let at = table + 40 * i;
        let name = image.get(at..at + 8).ok_or("cut-off section table")?;
        if name.starts_with(b"/") {
            continue;
        }
        let name = String::from_utf8_lossy(name)
            .trim_end_matches('\0')
            .to_owned();
        let (raw_len, raw_at) = (u32_at(at + 16)? as usize, u32_at(at + 20)? as usize);
        // `.bss` has a size in memory and no bytes in the file.
        let raw = if raw_at == 0 {
            &[][..]
        } else {
            image
                .get(raw_at..raw_at + raw_len)
                .ok_or("cut-off section")?
        };
        sections.push((name, u32_at(at + 12)?, u32_at(at + 8)?, raw.to_vec()));
    }
    Ok((stamp, sections))
}

/// Locate a `mingw-w64` cross tool on PATH.
fn mingw_tool(name: &str) -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join(name);
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    Err(format!(
        "{name} not found on PATH (install mingw-w64 and the x86_64-pc-windows-gnu target)"
    ))
}

/// The directories that hold the mingw-w64 runtime DLLs on this host:
/// `/usr/x86_64-w64-mingw32/lib` plus every gcc-cross version dir (and its
/// `-posix`/`-win32` subdirs) under `/usr/lib/gcc/x86_64-w64-mingw32`.
fn mingw_dll_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from("/usr/x86_64-w64-mingw32/lib")];
    let gcc_root = Path::new("/usr/lib/gcc/x86_64-w64-mingw32");
    if let Ok(entries) = std::fs::read_dir(gcc_root) {
        for entry in entries.flatten() {
            let d = entry.path();
            if !d.is_dir() {
                continue;
            }
            dirs.push(d.clone());
            if let Ok(subs) = std::fs::read_dir(&d) {
                for sub in subs.flatten() {
                    let p = sub.path();
                    if p.is_dir() {
                        dirs.push(p);
                    }
                }
            }
        }
    }
    dirs
}

/// Find a mingw runtime DLL on the host. Fail closed: an import that is
/// neither a Windows system DLL nor present on the host fails the build
/// rather than shipping a zip that cannot start.
fn find_mingw_dll(name: &str) -> Result<PathBuf, String> {
    for dir in mingw_dll_dirs() {
        let p = dir.join(name);
        if p.is_file() {
            return Ok(p);
        }
    }
    Err(format!(
        "the built exes import `{name}`, which is neither a Windows system DLL \
         nor found on this host ({:?}) — fix the dependency or extend is_windows_system_dll",
        mingw_dll_dirs()
    ))
}

// --- zip

/// Locate `python3` (the stdlib `zipfile` module writes the archive; this
/// host has no `zip` binary).
fn python3() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("python3");
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    let fallback = Path::new("/usr/bin/python3");
    if fallback.is_file() {
        return Ok(fallback.to_path_buf());
    }
    Err("python3 not found on PATH (needed to write the zip)".into())
}

/// Write the zip from the staged files, flat at the zip root so the contents
/// run straight from an unpack dir. Entry order is fixed: the two exes, the
/// DLLs (sorted), LICENSE, LICENSES/THIRD_PARTY_LICENSES.html. A small inline
/// `zipfile` script writes the archive — `python3 -m zipfile -c` would store
/// every entry under its basename and could not nest the LICENSES/ folder.
fn build_zip(stage: &Path, version: &str) -> Result<PathBuf, String> {
    let out = stage.parent().ok_or("stage dir has no parent")?;
    let zip = out.join(zip_name(version));
    remove_stale(&zip)?;
    let py = python3()?;
    let files = zip_entries(stage)?;
    // arcnames are the staged paths themselves (LICENSES/... nests in the zip).
    // Finding 324: every entry gets a fixed time (1980-01-01, the zip epoch)
    // and mode instead of the source file's, so one commit's zip can be
    // rebuilt byte for byte.
    let script = "import sys, zipfile\nout, names = sys.argv[1], sys.argv[2:]\nwith zipfile.ZipFile(out, \"w\", zipfile.ZIP_DEFLATED) as z:\n    for n in names:\n        i = zipfile.ZipInfo(n, (1980, 1, 1, 0, 0, 0))\n        i.compress_type = zipfile.ZIP_DEFLATED\n        i.create_system = 3\n        i.external_attr = 0o100644 << 16\n        with open(n, \"rb\") as f:\n            z.writestr(i, f.read())\n";
    let st = Command::new(&py)
        .arg("-c")
        .arg(script)
        .arg(&zip)
        .args(&files)
        .current_dir(stage)
        .status()
        .map_err(|e| format!("python3 zipfile: {e}"))?;
    if !st.success() || !zip.is_file() {
        return Err(format!(
            "python3 -m zipfile did not produce {}",
            zip.display()
        ));
    }
    println!(
        "dist: {} ({} entries)",
        zip.file_name().unwrap_or_default().to_string_lossy(),
        files.len()
    );
    Ok(zip)
}

/// The zip's entries in their fixed order: the two exes, the staged DLLs
/// (sorted), LICENSE, LICENSES/THIRD_PARTY_LICENSES.html.
fn zip_entries(stage: &Path) -> Result<Vec<String>, String> {
    let mut files: Vec<String> = vec!["rl-gui.exe".into(), "rl-cli.exe".into()];
    let extra = std::fs::read_dir(stage).map_err(|e| e.to_string())?;
    let mut dlls: Vec<String> = extra
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".dll"))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    dlls.sort();
    files.extend(dlls);
    files.push("LICENSE".into());
    let lic_entry = format!("{LICENSES_DIR}/{THIRD_PARTY_LICENSES}");
    if !stage.join(&lic_entry).is_file() {
        return Err(format!(
            "stage is missing {lic_entry} (stage_licenses failed?)"
        ));
    }
    files.push(lic_entry);
    Ok(files)
}

// --- NSIS installer

/// Locate `makensis` on PATH.
fn makensis_tool() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("makensis");
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    Err("makensis not found on PATH (install nsis)".into())
}

/// The numeric core of the workspace version as `a.b.c.0` (P6-G14): NSIS'
/// `VIProductVersion` takes exactly four dotted numbers, so a pre-release
/// suffix (`1.0.0-rc.1`) is trimmed and a short form zero-padded.
fn version_quad(version: &str) -> String {
    let core = version.split('-').next().unwrap_or(version);
    let mut nums: Vec<String> = Vec::new();
    for comp in core.split('.') {
        let digits: String = comp.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        nums.push(digits);
    }
    while nums.len() < 3 {
        nums.push("0".into());
    }
    format!("{}.{}.{}.0", nums[0], nums[1], nums[2])
}

/// Collect the staged files as backslash-separated relative names (depth
/// first) — the shape NSIS `File`/`Delete` paths need.
fn stage_rel_files(dir: &Path, prefix: &str, out: &mut Vec<String>) -> Result<(), String> {
    for entry in std::fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}\\{name}")
        };
        if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            stage_rel_files(&entry.path(), &rel, out)?;
        } else {
            out.push(rel);
        }
    }
    Ok(())
}

/// The NSIS file-list include (P6-G14, finding 050): `RL_INSTALL_FILES`
/// copies exactly the staged files (`SetOutPath` + one `File` each, sorted)
/// and `RL_UNINSTALL_FILES` removes exactly them (one `Delete` each, then
/// the `LICENSES` dir) — never a wildcard. A staged name containing `*`,
/// `?`, `"` or `..` is refused. Callers write it next to the stage, never
/// inside it (the zip is built from the stage).
fn nsis_file_list(stage: &Path) -> Result<String, String> {
    let mut files: Vec<String> = Vec::new();
    stage_rel_files(stage, "", &mut files)?;
    files.sort();
    for name in &files {
        if name.contains('*') || name.contains('?') || name.contains('"') || name.contains("..") {
            return Err(format!(
                "staged file name unsafe for the NSIS file list (glob or traversal): {name}"
            ));
        }
    }
    let mut text =
        String::from("; Generated by cargo xtask dist windows (P6-G14) — do not edit.\n");
    text.push_str("!macro RL_INSTALL_FILES\n");
    let mut last_dir: Option<&str> = None;
    for name in &files {
        let dir = name.rsplit_once('\\').map(|(d, _)| d).unwrap_or("");
        if last_dir != Some(dir) {
            let target = if dir.is_empty() {
                "$INSTDIR".to_string()
            } else {
                format!("$INSTDIR\\{dir}")
            };
            text.push_str(&format!("  SetOutPath \"{target}\"\n"));
            last_dir = Some(dir);
        }
        text.push_str(&format!("  File \"${{STAGE}}\\{name}\"\n"));
    }
    // Debian/Ubuntu's NSIS build spells the macro terminator `!macroend`
    // (upstream NSIS: `!endmacro`) — its own MUI2.nsh uses it.
    text.push_str("!macroend\n");
    text.push_str("!macro RL_UNINSTALL_FILES\n");
    for name in &files {
        text.push_str(&format!("  Delete \"$INSTDIR\\{name}\"\n"));
    }
    text.push_str("  RMDir \"$INSTDIR\\LICENSES\"\n");
    text.push_str("!macroend\n");
    Ok(text)
}

/// Build the per-user NSIS installer from `packaging/windows/installer.nsi`
/// (Start-menu shortcut + uninstaller, no admin rights needed). Never run.
/// P6-G14: the exact file list is generated next to the stage and passed as
/// `-DFILELIST`, with `-DVERSION_QUAD` (the numeric core of the version)
/// and `-DSIZE_KB` (the staged size in KiB) for the installer's version
/// resource and Uninstall key. Finding 320: the old installer is deleted
/// first and `tool` (makensis) must exit 0 and write the file.
fn build_setup(
    tool: &Path,
    root: &Path,
    stage: &Path,
    version: &str,
    publisher: &str,
) -> Result<PathBuf, String> {
    let out = stage.parent().ok_or("stage dir has no parent")?;
    let nsi = root.join("packaging/windows/installer.nsi");
    let setup = out.join(setup_name(version));
    remove_stale(&setup)?;
    let filelist = out.join("installer-files.nsh");
    let list = nsis_file_list(stage)?;
    std::fs::write(&filelist, &list).map_err(|e| format!("write {}: {e}", filelist.display()))?;
    let size_kb = installed_size_kib(stage)?;
    println!(
        "dist: makensis → {} ({} staged files, {size_kb} KiB)",
        setup.file_name().unwrap_or_default().to_string_lossy(),
        list.lines()
            .filter(|l| l.trim_start().starts_with("File "))
            .count()
    );
    let (code, stdout, stderr) = run_capture(
        Command::new(tool)
            .arg("-NOCD")
            .arg(format!("-DVERSION={version}"))
            .arg(format!("-DPUBLISHER={publisher}"))
            .arg(format!("-DSTAGE={}", stage.display()))
            .arg(format!("-DOUTFILE={}", setup.display()))
            .arg(format!("-DFILELIST={}", filelist.display()))
            .arg(format!("-DVERSION_QUAD={}", version_quad(version)))
            .arg(format!("-DSIZE_KB={size_kb}"))
            .arg(&nsi),
    )?;
    if code != 0 || !setup.is_file() {
        return Err(format!(
            "makensis failed (exit {code}) or did not produce {}:\n{stdout}\n{stderr}",
            setup.display()
        ));
    }
    Ok(setup)
}

// --- Windows smoke (WSL interop)

/// A profile dir under /mnt/c/Users that is a real user's (the smoke needs a
/// writable Windows temp): skip the template/public/sandbox profiles.
fn is_real_windows_profile(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    !(n.starts_with("default") || n.starts_with("public") || n.contains("sandbox"))
}

/// The Windows temp of the first real user profile mounted under /mnt/c
/// (None outside WSL, where the smoke soft-skips).
fn find_windows_temp() -> Option<PathBuf> {
    let users = Path::new("/mnt/c/Users");
    for entry in std::fs::read_dir(users).ok()?.flatten() {
        if !entry.file_type().ok()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_real_windows_profile(&name) {
            continue;
        }
        let temp = entry.path().join("AppData/Local/Temp");
        if temp.is_dir() {
            return Some(temp);
        }
    }
    None
}

/// Unpack the zip into a scratch dir under the Windows user temp and run
/// `rl-cli.exe --version` from there through WSL interop (a zero-second
/// exit would mean the exe never started). The scratch dir is removed on
/// every path. The GUI is not launched and the installer is not run.
fn smoke_windows_cli(zip: &Path, temp: &Path) -> Result<String, String> {
    let scratch = temp.join(format!("raptor-lite-dist-smoke-{}", std::process::id()));
    remove_dir(&scratch); // stale dir from an earlier crashed run
    std::fs::create_dir_all(&scratch).map_err(|e| e.to_string())?;

    let py = python3()?;
    let st = Command::new(&py)
        .arg("-m")
        .arg("zipfile")
        .arg("-e")
        .arg(zip)
        .arg(&scratch)
        .status()
        .map_err(|e| format!("python3 -m zipfile -e: {e}"))?;
    if !st.success() {
        remove_dir(&scratch);
        return Err("python3 -m zipfile -e (unpack for the smoke) exited non-zero".into());
    }

    let cli = scratch.join("rl-cli.exe");
    let (code, stdout, stderr) = run_capture(Command::new(&cli).arg("--version"))?;
    remove_dir(&scratch);
    if code != 0 {
        return Err(format!(
            "smoke: Windows rl-cli.exe --version exited {code}\n{stdout}\n{stderr}"
        ));
    }
    let line = stdout.lines().next().unwrap_or("").to_string();
    if line.is_empty() || !line.contains("rl-cli") {
        return Err(format!(
            "smoke: Windows rl-cli.exe --version printed an unexpected first line: `{line}`\n{stderr}"
        ));
    }
    Ok(line)
}

// ---------------------------------------------------------------------------
// smoke checks

/// Run the AppImage's `rl-cli --version` (extract-and-run; WSL has no FUSE).
/// Runs in the dist dir so the extracted `squashfs-root` lands there (and is
/// removed again) instead of polluting the repo tree.
fn smoke_cli(appimage: &Path) -> Result<String, String> {
    let cwd = appimage.parent().ok_or("AppImage has no parent dir")?;
    let mut cmd = Command::new(appimage);
    cmd.arg("rl-cli")
        .arg("--version")
        .env("APPIMAGE_EXTRACT_AND_RUN", "1")
        .current_dir(cwd);
    let (code, stdout, stderr) = run_capture(&mut cmd)?;
    remove_dir(cwd.join("squashfs-root"));
    if code != 0 {
        return Err(format!(
            "smoke: AppImage rl-cli --version exited {code}\n{stdout}\n{stderr}"
        ));
    }
    let line = stdout.lines().next().unwrap_or("").to_string();
    if line.is_empty() {
        return Err(format!(
            "smoke: AppImage rl-cli --version printed nothing\n{stderr}"
        ));
    }
    Ok(line)
}

/// Start the GUI from the AppImage and require it to stay up 10 s with no
/// error on stderr and to have booted (`smoke_gui_verdict` decides).
///
/// Isolation (P6-G15, finding 053): each attempt runs on a fresh, empty
/// `<out>/smoke-data-<pid>` as `RL_DATA_DIR` — never the builder's own data
/// dir, where it could open a real wallet — and the dir is removed after the
/// attempt (also when the run errors). A `timeout` kill at 10 s (124) alone
/// is no proof: the app must have written its chain folder into that dir
/// (`smoke_data_booted`), else the smoke fails "the GUI never booted".
/// `WAYLAND_DISPLAY` is dropped so the GUI uses the X `display` named here
/// (run dist under `xvfb-run` to keep the window off a desktop).
///
/// Two P6-G-F2 refinements, both keeping the 10 s and the scan intact:
/// - A dead mainnet seed in the committed seed list prints a per-peer
///   network line on EVERY start — normal operation (the driver rotates to
///   the next peer and the sync completes), not a GUI failure. The scan
///   (`smoke_line_fails`) exempts exactly the p2p layer's per-peer shapes.
/// - A clean early exit (code 0, no failing line) means someone closed the
///   window before 10 s: the GUI never closes its own window (the close
///   handler only runs on a close request). Under WSL the window appears
///   on the Windows desktop, and the early exits P6-G-F1-R and P6-G-F2 saw
///   were a stray human close click (the owner, 11-21), not a display fault.
///   The smoke tolerates one such close and retries the full 10 s run once;
///   any other early exit fails at once, and a second clean early exit
///   still fails (with both attempts' stderr).
///
/// Finding 321: a release build re-launches itself with its stderr on
/// `<data>/logs/rl-gui.log`, so the process `timeout` runs prints nothing.
/// The smoke reads that log (with the rotated `.1` part) before the data dir
/// is removed and scans it with the stderr rule; a missing log fails.
fn smoke_gui(appimage: &Path, display: &str) -> Result<(), String> {
    smoke_gui_for(appimage, display, SMOKE_GUI_SECS)
}

/// How long the GUI must stay up (`timeout`'s limit).
const SMOKE_GUI_SECS: u32 = 10;

/// The app's log under its data dir, and the rotated part: rl-gui's
/// `log_file::{LOG_DIR, LOG_FILE, ROTATED_FILE}` (the test
/// `smoke_log_names_match_rl_gui` keeps them equal).
const GUI_LOG: &str = "logs/rl-gui.log";
const GUI_LOG_ROTATED: &str = "logs/rl-gui.log.1";

/// The GUI smoke with `secs` as the stay-up time (`smoke_gui` uses 10 s;
/// the unit tests a short one).
fn smoke_gui_for(appimage: &Path, display: &str, secs: u32) -> Result<(), String> {
    let cwd = appimage.parent().ok_or("AppImage has no parent dir")?;
    let data = std::path::absolute(cwd.join(format!("smoke-data-{}", std::process::id())))
        .map_err(|e| format!("smoke data dir: {e}"))?;
    let mut early_stderr: Option<String> = None;
    for attempt in 1..=2 {
        if attempt == 2 {
            println!(
                "dist: smoke retry — the GUI window was closed before {secs} s \
                 (clean exit, no error on stderr or in its log); rerunning the {secs} s check"
            );
        }
        // Fresh and empty for every attempt; removed before any `?` below.
        remove_dir(&data);
        let run = std::fs::create_dir_all(&data)
            .map_err(|e| format!("mkdir {}: {e}", data.display()))
            .and_then(|()| {
                let mut cmd = Command::new("timeout");
                cmd.arg(secs.to_string())
                    .arg(appimage)
                    .env("APPIMAGE_EXTRACT_AND_RUN", "1")
                    .env("DISPLAY", display)
                    .env_remove("WAYLAND_DISPLAY")
                    .env("RL_DATA_DIR", &data)
                    .current_dir(cwd);
                run_capture(&mut cmd)
            });
        remove_dir(cwd.join("squashfs-root"));
        let booted = smoke_data_booted(&data);
        let log = smoke_log(&data);
        remove_dir(&data);
        let (code, _stdout, stderr) = run?;
        let Some(log) = log.map_err(|e| format!("{e}\nGUI stderr:\n{stderr}"))? else {
            return Err(format!(
                "smoke: the GUI wrote no log ({GUI_LOG} missing in its fresh data dir; exit \
                 {code}) — a release build sends its stderr there\nGUI stderr:\n{stderr}"
            ));
        };
        if !log.lines().any(smoke_log_start_line) {
            return Err(format!(
                "smoke: the GUI's log has no start line (`{GUI_LOG_START}<version> start …`, \
                 written by the release re-launch before the app runs; exit {code})\n\
                 GUI stderr:\n{stderr}\nGUI log ({GUI_LOG}):\n{log}"
            ));
        }
        let output = format!("GUI stderr:\n{stderr}\nGUI log ({GUI_LOG}):\n{log}");
        let scanned = format!("{stderr}\n{log}");
        let errors = smoke_bad_lines(&scanned);
        match smoke_gui_verdict(code, &errors, booted, attempt) {
            GuiSmoke::Pass => {
                println!(
                    "dist: smoke ok — GUI booted (chain folder written to a fresh data dir) \
                     and stayed up {secs} s on {display}, no error on stderr or in its log"
                );
                return Ok(());
            }
            GuiSmoke::Retry => early_stderr = Some(output),
            GuiSmoke::Fail(why) => {
                let extra = early_stderr
                    .as_deref()
                    .map(|s| format!("\nfirst attempt (clean early exit):\n{s}"))
                    .unwrap_or_default();
                return Err(format!("{why}\n{output}{extra}"));
            }
        }
    }
    Err("smoke: no attempt produced a verdict (unreachable)".into())
}

/// One GUI smoke attempt's verdict (`smoke_gui_verdict`).
#[derive(Debug, PartialEq, Eq)]
enum GuiSmoke {
    /// Killed by `timeout` at 10 s, booted, no failing stderr line.
    Pass,
    /// A clean code-0 early exit on attempt 1 (a closed window): rerun the
    /// full 10 s check once.
    Retry,
    /// The smoke fails, with the reason.
    Fail(String),
}

/// The GUI smoke's rules, pure (P6-G15). `code` is `timeout`'s exit code
/// (124 = still running at 10 s), `bad_lines` the failing stderr lines
/// (`smoke_bad_lines`), `booted` whether the app wrote its chain folder into
/// the fresh data dir (`smoke_data_booted`), `attempt` 1 or 2. Today's rules
/// stay (P6-G-F2): an error line fails, one clean code-0 early exit retries
/// once, any other early exit fails. New (finding 053): 124 passes only
/// when `booted` — an app hung before its Core starts is also killed at 10 s.
fn smoke_gui_verdict(code: i32, bad_lines: &[&str], booted: bool, attempt: u32) -> GuiSmoke {
    match code {
        124 if !bad_lines.is_empty() => GuiSmoke::Fail(format!(
            "smoke: GUI stderr or log reported errors:\n{}",
            bad_lines.join("\n")
        )),
        124 if !booted => GuiSmoke::Fail(
            "smoke: the GUI never booted — still running at 10 s, but it wrote no chain \
             folder into its fresh data dir"
                .into(),
        ),
        124 => GuiSmoke::Pass,
        0 if bad_lines.is_empty() && attempt == 1 => GuiSmoke::Retry,
        _ => GuiSmoke::Fail(format!(
            "smoke: GUI exited with code {code} before the 10 s mark"
        )),
    }
}

/// Did the GUI boot in `data`? Its Core opens a chain folder there at start:
/// a 10 s run on a fresh dir leaves `main/chain.sqlite` (64 KiB), with
/// `headers.dat`, `.lock` and `wallets/` beside it (mainnet, the default
/// with no gui.toml). Any chain folder holding a non-empty `chain.sqlite`
/// counts; an empty or missing dir does not.
fn smoke_data_booted(data: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(data) else {
        return false;
    };
    entries.flatten().any(|e| {
        std::fs::metadata(e.path().join("chain.sqlite")).is_ok_and(|m| m.is_file() && m.len() > 0)
    })
}

/// The app's own log in the smoke's data dir (finding 321): the rotated
/// part (when present) then `rl-gui.log`. Ok(None) when `rl-gui.log` is
/// missing; a log that exists but cannot be read (either part) is an error,
/// never an empty log (delta a6, GPT F5).
fn smoke_log(data: &Path) -> Result<Option<String>, String> {
    let read = |rel: &str| match std::fs::read(data.join(rel)) {
        Ok(b) => Ok(Some(String::from_utf8_lossy(&b).into_owned())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("smoke: cannot read the GUI's {rel}: {e}")),
    };
    let Some(current) = read(GUI_LOG)? else {
        return Ok(None);
    };
    let mut text = read(GUI_LOG_ROTATED)?.unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&current);
    Ok(Some(text))
}

/// The start of the line rl-gui's release re-launch writes into its log
/// before the app runs (`log_file::run_child`: `--- raptor-lite <version>
/// start (unix time <n>)`; the test `smoke_log_names_match_rl_gui` keeps the
/// two equal).
const GUI_LOG_START: &str = "--- raptor-lite ";

/// Is `line` the re-launch's start line? Its presence shows the smoke read
/// the log of this run's app, not an empty or unrelated file.
fn smoke_log_start_line(line: &str) -> bool {
    line.strip_prefix(GUI_LOG_START)
        .is_some_and(|rest| rest.contains(" start (unix time "))
}

/// The smoke scan (P6-G-F2): the lines of `stderr` that fail it.
fn smoke_bad_lines(stderr: &str) -> Vec<&str> {
    stderr.lines().filter(|l| smoke_line_fails(l)).collect()
}

/// One stderr line fails the smoke when it mentions `panic` (always — even
/// inside a per-peer line) or `error` (case-insensitive) without being one
/// of the p2p layer's per-peer network lines: a seed refusing a connect is
/// normal operation, while panics, Slint errors, start failures and failed
/// Core starts carry no per-peer shape and still fail.
fn smoke_line_fails(line: &str) -> bool {
    if line.contains("panic") {
        return true;
    }
    if !line.to_lowercase().contains("error") {
        return false;
    }
    !per_peer_network_line(line)
}

/// Is `line` one of the p2p layer's per-peer network lines? Each shape is
/// a concrete endpoint (`host:port`) right after a known per-peer head, as
/// printed by `rl-spv`'s sync driver and live pass: `live: {ep}: {err}`
/// (the handshake worker), `live: fork probe {ep}: {err}`, `batch: {ep} …
/// (… fetch failed: {err} — next peer)`, `extend: {ep}: … fetch failed (…)
/// — next peer`, `window: {ep}: … fetch failed (…) — next peer` and
/// `live scan: peer {ep}: {err}` / `live mempool: peer {ep}: {err}`.
fn per_peer_network_line(line: &str) -> bool {
    // The handshake worker's per-peer line: `live: {ep}: {err}`.
    if endpoint_after(line, "live: ") {
        return true;
    }
    // The fork-probe per-peer line: `live: fork probe {ep}: {err} — peer
    // casts no vote`.
    if endpoint_after(line, "live: fork probe ") {
        return true;
    }
    // Per-peer fetch failures in the sync driver / live extend / tip
    // window (`… fetch failed: {err} — next peer`).
    if line.contains("fetch failed")
        && (endpoint_after(line, "batch: ")
            || endpoint_after(line, "extend: ")
            || endpoint_after(line, "window: "))
    {
        return true;
    }
    // The live scan's / mempool's per-peer fetch line:
    // `live scan: peer {ep}: {err}`.
    endpoint_after(line, "live scan: peer ") || endpoint_after(line, "live mempool: peer ")
}

/// Is the first token right after `head` a concrete endpoint (`host:port`)?
/// A trailing `:` (the separator before the message body in
/// `live: {ep}: {err}`) is allowed.
fn endpoint_after(line: &str, head: &str) -> bool {
    let Some(rest) = line.strip_prefix(head) else {
        return false;
    };
    let Some(space) = rest.find(' ') else {
        return false;
    };
    let mut token = &rest[..space];
    if let Some(stripped) = token.strip_suffix(':') {
        token = stripped;
    }
    let Some((host, port)) = token.rsplit_once(':') else {
        return false;
    };
    !host.is_empty() && matches!(port.len(), 1..=5) && port.bytes().all(|b| b.is_ascii_digit())
}

/// `dpkg-deb --info` and `--contents`: the tree must carry both product
/// binaries, the licence list, the desktop entry and the icon
/// (`deb_contents_verdict`).
fn smoke_deb(deb: &Path) -> Result<(), String> {
    let tool = dpkg_deb()?;
    let mut info = Command::new(&tool);
    info.arg("--info").arg(deb);
    let (code, stdout, stderr) = run_capture(&mut info)?;
    if code != 0 {
        return Err(format!(
            "smoke: dpkg-deb --info exited {code}\n{stdout}\n{stderr}"
        ));
    }
    println!("dist: dpkg-deb --info:\n{}", indent(&stdout));

    let mut contents = Command::new(&tool);
    contents.arg("--contents").arg(deb);
    let (code, stdout, stderr) = run_capture(&mut contents)?;
    if code != 0 {
        return Err(format!(
            "smoke: dpkg-deb --contents exited {code}\n{stdout}\n{stderr}"
        ));
    }
    deb_contents_verdict(&stdout).map_err(|e| format!("{e}\n{stdout}"))?;
    println!(
        "dist: smoke ok — deb contents carry usr/bin/rl-gui, usr/bin/rl-cli (executable), \
         {DEB_LICENSES}, {DEB_DESKTOP} and {DEB_ICON}"
    );
    Ok(())
}

/// The deb's two product binaries.
const DEB_BINARIES: [&str; 2] = ["usr/bin/rl-gui", "usr/bin/rl-cli"];

/// A `dpkg-deb --contents` mode column for a regular file that owner, group
/// and others may run (`-rwxr-xr-x`): it lands in /usr/bin owned by root.
fn executable_mode(mode: &str) -> bool {
    let m = mode.as_bytes();
    m.len() == 10 && m[0] == b'-' && m[3] == b'x' && m[6] == b'x' && m[9] == b'x'
}

/// One `dpkg-deb --contents` line (tar's verbose listing: mode, owner/group,
/// size, date, time, member) as (mode, member path with `./` stripped). The
/// member is everything after the time column, spaces included, and a link
/// line keeps its ` -> target` / ` link to target` text, so it never reads
/// as its target.
fn deb_member(line: &str) -> Option<(&str, &str)> {
    let mut rest = line;
    let mut mode = "";
    for i in 0..5 {
        rest = rest.trim_start();
        let end = rest.find(char::is_whitespace)?;
        if i == 0 {
            mode = &rest[..end];
        }
        rest = &rest[end..];
    }
    let path = rest.trim_start();
    Some((mode, path.strip_prefix("./").unwrap_or(path)))
}

/// The `dpkg-deb --contents` check, pure (P6-G15): the listing must hold
/// `usr/bin/rl-gui`, `usr/bin/rl-cli`, the licence list (`DEB_LICENSES`), the
/// desktop entry (`DEB_DESKTOP`) and the icon (`DEB_ICON`), each at exactly
/// that path (delta a6, GPT F6: `./opt/usr/bin/rl-gui` is not
/// `usr/bin/rl-gui`). Err names every missing path. Finding 321: the two
/// binaries must also carry an executable mode.
fn deb_contents_verdict(listing: &str) -> Result<(), String> {
    let wanted = [
        DEB_BINARIES[0],
        DEB_BINARIES[1],
        DEB_LICENSES,
        DEB_DESKTOP,
        DEB_ICON,
    ];
    // A wanted member is a regular file at exactly that path (fix-check a6,
    // GPT F8: not a link whose target text, or a spaced name whose last
    // word, is the path).
    let line_for = |w: &str| {
        listing
            .lines()
            .find(|l| deb_member(l).is_some_and(|(mode, path)| mode.starts_with('-') && path == w))
    };
    let missing: Vec<&str> = wanted
        .into_iter()
        .filter(|w| line_for(w).is_none())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "smoke: deb contents incomplete, missing: {}",
            missing.join(", ")
        ));
    }
    let not_executable: Vec<String> = DEB_BINARIES
        .into_iter()
        .filter_map(|b| {
            let mode = line_for(b)?.split_whitespace().next().unwrap_or("");
            (!executable_mode(mode)).then(|| format!("{b} ({mode})"))
        })
        .collect();
    if not_executable.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "smoke: deb binaries are not executable: {}",
            not_executable.join(", ")
        ))
    }
}

fn indent(s: &str) -> String {
    s.lines().map(|l| format!("  {l}")).collect()
}

// ---------------------------------------------------------------------------
// unit tests (pure parts only — no cargo, no subprocess)

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn licence_compare_ignores_only_crlf() {
        assert!(same_modulo_line_endings(b"a\nb\n", b"a\r\nb\r\n"));
        assert!(same_modulo_line_endings(b"a\r\nb", b"a\nb"));
        assert!(same_modulo_line_endings(b"", b""));
        assert!(!same_modulo_line_endings(b"a\nb\n", b"a\nc\n"));
        assert!(!same_modulo_line_endings(b"a\nb\n", b"a\n\nb\n"));
        assert!(
            !same_modulo_line_endings(b"a\rb", b"a\nb"),
            "a lone CR is content"
        );
    }

    #[test]
    fn ldd_line_classification() {
        assert!(matches!(
            classify_ldd_line("\tlibc.so.6 => /usr/lib/x86_64-linux-gnu/libc.so.6 (0x00007f1)"),
            LddLine::Lib("libc.so.6")
        ));
        assert!(matches!(
            classify_ldd_line("linux-vdso.so.1 (0x00007ffd4d2fe000)"),
            LddLine::KernelProvided
        ));
        assert!(matches!(
            classify_ldd_line("\t[vvar] (0x00007ffd4d2fc000)"),
            LddLine::KernelProvided
        ));
        assert!(matches!(
            classify_ldd_line("/home/x/target/dist/rl-gui:"),
            LddLine::Other
        ));
        assert!(matches!(classify_ldd_line(""), LddLine::Other));
        assert!(matches!(
            classify_ldd_line("\tlibmissing.so.1 => not found"),
            LddLine::Lib("libmissing.so.1")
        ));
    }

    #[test]
    fn known_libraries_map_to_packages() {
        assert_eq!(lib_to_package("libc.so.6"), Some("libc6"));
        assert_eq!(lib_to_package("libstdc++.so.6"), Some("libstdc++6"));
        assert_eq!(lib_to_package("libgcc_s.so.1"), Some("libgcc-s1"));
        assert_eq!(lib_to_package("libfontconfig.so.1"), Some("libfontconfig1"));
        assert_eq!(
            lib_to_package("libwayland-client.so.0"),
            Some("libwayland-client0")
        );
        assert_eq!(lib_to_package("libX11.so.6"), Some("libx11-6"));
        assert_eq!(lib_to_package("libz.so.1"), Some("zlib1g"));
    }

    #[test]
    fn unknown_library_fails_closed() {
        assert_eq!(lib_to_package("libtotally-unknown.so.9"), None);
    }

    #[test]
    fn size_human_readable() {
        assert_eq!(human(0), "0.0 MiB");
        assert_eq!(human(1_048_576), "1.0 MiB");
        assert_eq!(human(47_561_781), "45.4 MiB");
    }

    #[test]
    fn version_parsing_from_workspace_toml() {
        // The parser shape exercised here is the same as deps-check uses on
        // real Cargo.toml files; pin the navigation path with a minimal doc.
        let doc = crate::toml::parse(
            "[workspace]\nmembers = [\"a\"]\n\n[workspace.package]\nversion = \"1.2.3\"\n",
        )
        .unwrap();
        let v = doc
            .get("workspace")
            .and_then(crate::toml::Val::as_tab)
            .and_then(|w| w.get("package"))
            .and_then(crate::toml::Val::as_tab)
            .and_then(|p| p.get("version"))
            .and_then(crate::toml::Val::as_str);
        assert_eq!(v, Some("1.2.3"));
    }

    #[test]
    fn workspace_publisher_is_the_one_constant() {
        // finding 051 split 3 (P6-G19): the root Cargo.toml's single
        // [workspace.package] authors entry is the ONE publisher.
        let root = paths::repo_root().unwrap();
        assert_eq!(workspace_publisher(&root).unwrap(), "6up Labs");
    }

    #[test]
    fn workspace_publisher_fails_closed_on_missing_or_plural_authors() {
        let dir = std::env::temp_dir().join(format!("xtask-pub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        assert!(workspace_publisher(&dir).unwrap_err().contains("authors"));
        std::fs::write(
            dir.join("Cargo.toml"),
            "[workspace]\n\n[workspace.package]\nauthors = [\"a\", \"b\"]\n",
        )
        .unwrap();
        assert!(
            workspace_publisher(&dir)
                .unwrap_err()
                .contains("ONE publisher")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn installer_nsi_reads_the_publisher_from_dist() {
        // The publisher is a makensis define dist passes (-DPUBLISHER), never
        // a hardcoded company string — and the old one is gone from the file.
        let nsi = std::fs::read_to_string(
            paths::repo_root()
                .unwrap()
                .join("packaging/windows/installer.nsi"),
        )
        .unwrap();
        assert!(
            nsi.contains(r#"!define PRODUCT_PUBLISHER "${PUBLISHER}""#),
            "the installer takes its publisher from the -DPUBLISHER define"
        );
        assert!(
            nsi.contains("!ifndef PUBLISHER"),
            "missing PUBLISHER must !error"
        );
        assert!(
            !nsi.contains("Raptoreum"),
            "the old publisher string is gone"
        );
    }

    #[test]
    fn dll_import_lines_parse() {
        assert_eq!(
            parse_dll_import("\tDLL Name: KERNEL32.DLL"),
            Some("kernel32.dll".to_string())
        );
        assert_eq!(
            parse_dll_import("DLL Name: libgcc_s_seh-1.dll"),
            Some("libgcc_s_seh-1.dll".to_string())
        );
        assert_eq!(parse_dll_import("Import Name Table"), None);
        assert_eq!(parse_dll_import(""), None);
        assert_eq!(parse_dll_import("DLL Name:"), None);
    }

    #[test]
    fn windows_system_dlls_are_recognised() {
        for sys in [
            "kernel32.dll",
            "user32.dll",
            "ws2_32.dll",
            "opengl32.dll",
            "combase.dll",
            "bcryptprimitives.dll",
            "uiautomationcore.dll",
            "imm32.dll",
            "msvcrt.dll",
            "api-ms-win-core-file-l1-1-0.dll",
            "ext-ms-win-ntuser-windowing-l1-1-0.dll",
        ] {
            assert!(is_windows_system_dll(sys), "{sys} must be a system DLL");
        }
        for rt in [
            "libgcc_s_seh-1.dll",
            "libwinpthread-1.dll",
            "libstdc++-6.dll",
        ] {
            assert!(!is_windows_system_dll(rt), "{rt} must bundle");
        }
    }

    fn tags(t: &[&str]) -> Vec<String> {
        t.iter().map(|s| s.to_string()).collect()
    }

    /// An unsigned run from a clean tree.
    const PLAIN: TreeState = TreeState {
        dirty: false,
        signing: false,
        allow_dirty: false,
    };

    #[test]
    fn release_version_gate() {
        let e = check_release_version("0.0.0", &[], PLAIN).unwrap_err();
        assert!(e.contains("refusing a 0.0.0 release"), "{e}");
        assert!(check_release_version("0.0.0", &tags(&["v0.0.0"]), PLAIN).is_err());
        let e = check_release_version("1.0.0-rc.1", &tags(&["v1.0.0-rc1"]), PLAIN).unwrap_err();
        assert!(e.contains("v1.0.0-rc1") && e.contains("1.0.0-rc.1"), "{e}");
        assert!(check_release_version("1.0.0-rc.1", &tags(&["1.0.0-rc.1"]), PLAIN).is_err());
        assert_eq!(
            check_release_version("1.0.0-rc.1", &tags(&["v1.0.0-rc.1"]), PLAIN),
            Ok(Build::Release)
        );
        assert!(check_release_version("1.0.0-rc.1", &[], PLAIN).is_err());
    }

    /// Finding 323: every tag on HEAD counts (the phase gate's own `phase-6`
    /// beside the release tag is ignored). Delta a6 F1 (Fable F1 + GPT F1):
    /// a dirty tree or an untagged HEAD is refused WITHOUT signing configured
    /// — the real release route, the key being off this box — unless
    /// `--allow-dirty` makes it a test build, which signing then refuses.
    #[test]
    fn release_gate_refuses_a_dirty_or_untagged_tree_whatever_the_signing() {
        let v = "1.0.0-rc.1";
        for order in [["phase-6", "v1.0.0-rc.1"], ["v1.0.0-rc.1", "phase-6"]] {
            assert_eq!(
                check_release_version(v, &tags(&order), PLAIN),
                Ok(Build::Release),
                "{order:?}"
            );
        }
        for wrong in [&["v0.9.0"][..], &["phase-6", "v0.9.0"][..]] {
            let e = check_release_version(v, &tags(wrong), PLAIN).unwrap_err();
            assert!(
                e.contains("v0.9.0") && e.contains("expected `v1.0.0-rc.1`"),
                "{e}"
            );
        }
        let dirty = TreeState {
            dirty: true,
            ..PLAIN
        };
        let signing = TreeState {
            signing: true,
            ..PLAIN
        };
        // Signing off (the off-box key) and signing on: refused alike.
        for (name, tree) in [
            ("unsigned", PLAIN),
            ("signing", signing),
            ("unsigned dirty", dirty),
            (
                "signing dirty",
                TreeState {
                    signing: true,
                    ..dirty
                },
            ),
        ] {
            let e = check_release_version(v, &tags(&["phase-6"]), tree).unwrap_err();
            assert!(
                e.contains("not a release tree")
                    && e.contains("HEAD has no tag `v1.0.0-rc.1`")
                    && e.contains("--allow-dirty"),
                "{name}: {e}"
            );
        }
        for tree in [
            dirty,
            TreeState {
                signing: true,
                ..dirty
            },
        ] {
            let e = check_release_version(v, &tags(&["v1.0.0-rc.1"]), tree).unwrap_err();
            assert!(
                e.contains("uncommitted or untracked changes") && !e.contains("no tag"),
                "{e}"
            );
        }
        // A clean tagged tree is a release, signed here or off the box.
        assert_eq!(
            check_release_version(v, &tags(&["phase-6", "v1.0.0-rc.1"]), signing),
            Ok(Build::Release)
        );
        // --allow-dirty: a test build of a dirty or untagged tree...
        let test = TreeState {
            allow_dirty: true,
            ..dirty
        };
        assert_eq!(check_release_version(v, &[], test), Ok(Build::Test));
        assert_eq!(
            check_release_version(v, &tags(&["v1.0.0-rc.1"]), test),
            Ok(Build::Test)
        );
        let untagged_test = TreeState {
            allow_dirty: true,
            ..PLAIN
        };
        assert_eq!(
            check_release_version(v, &[], untagged_test),
            Ok(Build::Test)
        );
        // ...a clean tagged tree is still a release with the flag...
        assert_eq!(
            check_release_version(v, &tags(&["v1.0.0-rc.1"]), untagged_test),
            Ok(Build::Release)
        );
        // ...a test build is never signed...
        let e = check_release_version(
            v,
            &[],
            TreeState {
                signing: true,
                ..test
            },
        )
        .unwrap_err();
        assert!(
            e.contains("refusing to sign a test build") && e.contains(ENV_MINISIGN_KEY),
            "{e}"
        );
        // ...and never a 0.0.0 workspace or a wrong version tag.
        assert!(check_release_version("0.0.0", &[], test).is_err());
        assert!(check_release_version(v, &tags(&["v0.9.0"]), test).is_err());
    }

    /// Fix-check a6, GPT F7 (P6-X14d): a version-shaped tag that is not
    /// `v{version}` fails even with the release tag beside it, in either
    /// order, with or without `--allow-dirty`; the phase tag still does not.
    #[test]
    fn a_conflicting_version_tag_fails_beside_the_release_tag() {
        let v = "1.0.0-rc.1";
        let flag = TreeState {
            allow_dirty: true,
            ..PLAIN
        };
        for tree in [PLAIN, flag] {
            for order in [["v1.0.0-rc.1", "v0.9.0"], ["v0.9.0", "v1.0.0-rc.1"]] {
                let e = check_release_version(v, &tags(&order), tree).unwrap_err();
                assert!(
                    e.contains("tag `v0.9.0`") && e.contains("expected `v1.0.0-rc.1`"),
                    "{order:?}: {e}"
                );
            }
            assert_eq!(
                check_release_version(v, &tags(&["v1.0.0-rc.1", "phase-6"]), tree),
                Ok(Build::Release)
            );
        }
    }

    /// Fix-check a6 F5 (Fable, P6-X14d): every release gate is wired into
    /// both entry points, in order. The gates are unit-tested as functions;
    /// this fails when a call is dropped, moved or loosened (`let _ =`
    /// drops the lock at once). Each needle is searched after the previous.
    /// P6-X14e: files go to `out_dir` (a test build's `dist/test/`), both
    /// builds take `lock_dist`, and the summary prints the files written there.
    #[test]
    fn linux_and_windows_wire_every_release_gate_in_order() {
        let src = include_str!("dist.rs");
        let body = |name: &str| -> &str {
            let head = format!("\nfn {name}(opts: &DistOpts) -> Result<(), String> {{\n");
            let start = src.find(&head).unwrap_or_else(|| panic!("no fn {name}"));
            let rest = &src[start + head.len()..];
            &rest[..rest
                .find("\n}\n")
                .unwrap_or_else(|| panic!("fn {name} has no end"))]
        };
        let in_order = |name: &str, needles: &[&str]| {
            let mut text = body(name);
            for n in needles {
                match text.find(n) {
                    Some(i) => text = &text[i + n.len()..],
                    None => panic!("fn {name}: `{n}` missing or out of order"),
                }
            }
        };
        in_order(
            "linux",
            &[
                "release_commit(&root, &version, false, opts)?",
                "gui_smoke_display(build, std::env::var(\"DISPLAY\").ok().as_deref())?",
                "let out = out_dir(&target, build);",
                "let _lock = lock_dist(&target)?;",
                "\"--locked\"",
                "recheck_tree(&root, &commit, tag.as_deref())?",
                "build_appimage(&root, &out,",
                "build_deb(&root, &out,",
                "smoke_cli(&appimage)?",
                "Some(d) => smoke_gui(&appimage, d)?",
                "smoke_deb(&deb)?",
                "check_appimage_licenses(&appimage)?",
                "recheck_tree(&root, &commit, tag.as_deref())?",
                "write_sha256sums(&out,",
                "minisign_release(&root, &target, \"linux\", &[&appimage, &deb, &sums], build)?",
                "done_summary(",
                "&[&appimage, &deb, &sums]",
            ],
        );
        in_order(
            "windows",
            &[
                "release_commit(&root, &version, true, opts)?",
                "windows_smoke_temp(build, find_windows_temp())?",
                "let out = out_dir(&target, build);",
                "let _lock = lock_dist(&target)?;",
                "\"--locked\"",
                "recheck_tree(&root, &commit, tag.as_deref())?",
                "stage_windows(&root, &out,",
                "build_zip(",
                "build_setup(",
                "smoke_windows_cli(&zip, temp)?",
                "recheck_tree(&root, &commit, tag.as_deref())?",
                "write_sha256sums(&out,",
                "minisign_release(&root, &target, \"windows\", &[&zip, &setup, &sums], build)?",
                "done_summary(",
                "&[&zip, &setup, &sums]",
            ],
        );
    }

    /// Delta a6 F1: a test build prints no signing commands, only that it is
    /// not a release; a release build without the key prints the off-box
    /// commands.
    #[test]
    fn a_test_build_gets_no_signing_commands() {
        let (a, s) = (
            Path::new("/t/dist/a.deb"),
            Path::new("/t/dist/SHA256SUMS-linux"),
        );
        let (line, text) = unsigned_report(Build::Test, &[a, s]);
        assert_eq!(line, "minisign: not signed (test build)");
        assert!(
            text.contains("NOT a release build: do not sign or publish"),
            "{text}"
        );
        for never in ["minisign -S", "Sign on the box", "verify-release", "a.deb"] {
            assert!(
                !text.contains(never),
                "a test build printed `{never}`:\n{text}"
            );
        }
        let (line, text) = unsigned_report(Build::Release, &[a, s]);
        assert!(line.contains("skipped"), "{line}");
        assert!(
            text.contains("Sign on the box that holds the key")
                && text.contains("minisign -S -s ~/.minisign/minisign.key -m a.deb")
                && text.contains("ED7C043C2A7A9F70"),
            "{text}"
        );
    }

    /// P6-X14c (the owner, 11-25): a release build with no display fails and
    /// names the xvfb-run command line; a test build skips the GUI check;
    /// with a display both run it.
    #[test]
    fn a_release_build_needs_a_display_for_the_gui_smoke() {
        for none in [None, Some("")] {
            let e = gui_smoke_display(Build::Release, none).unwrap_err();
            assert!(
                e.contains("no DISPLAY") && e.contains(XVFB_DIST_LINUX),
                "{e}"
            );
            assert_eq!(gui_smoke_display(Build::Test, none), Ok(None));
        }
        assert!(
            XVFB_DIST_LINUX.starts_with("xvfb-run -a ") && XVFB_DIST_LINUX.ends_with(" dist linux")
        );
        // The release notes give the same command line.
        let notes = include_str!("../../docs/RELEASE.md");
        assert!(
            notes.contains(&format!("`{XVFB_DIST_LINUX}`")),
            "docs/RELEASE.md"
        );
        for build in [Build::Release, Build::Test] {
            assert_eq!(
                gui_smoke_display(build, Some(":99")),
                Ok(Some(":99".into()))
            );
        }
    }

    /// Fix-check a6 F4 (P6-X14d): a Windows release build with no Windows
    /// temp (so no rl-cli.exe smoke) fails before the build; a test build
    /// skips the smoke; with a temp both run it.
    #[test]
    fn a_windows_release_build_needs_the_windows_smoke() {
        let e = windows_smoke_temp(Build::Release, None).unwrap_err();
        assert!(
            e.contains("release build must pass the Windows smoke") && e.contains("WSL"),
            "{e}"
        );
        assert_eq!(windows_smoke_temp(Build::Test, None), Ok(None));
        let temp = PathBuf::from("/mnt/c/Users/u/AppData/Local/Temp");
        for build in [Build::Release, Build::Test] {
            assert_eq!(
                windows_smoke_temp(build, Some(temp.clone())),
                Ok(Some(temp.clone()))
            );
        }
    }

    #[test]
    fn build_commit_marks_a_dirty_tree() {
        assert_eq!(build_commit("45f2ba8b", false), "45f2ba8b");
        assert_eq!(build_commit("45f2ba8b", true), "45f2ba8b-dirty");
    }

    #[test]
    fn dist_options() {
        assert_eq!(parse_opts(&[]), Ok(DistOpts { allow_dirty: false }));
        assert_eq!(
            parse_opts(&["--allow-dirty".into()]),
            Ok(DistOpts { allow_dirty: true })
        );
        let e = parse_opts(&["--sign".into()]).unwrap_err();
        assert!(e.contains("--sign"), "{e}");
    }

    /// Finding 323 against real git: `git tag --points-at HEAD` lists the
    /// annotated release tag AND the phase gate's lightweight tag (`git
    /// describe --exact-match` printed only one), and an untracked file
    /// makes the tree dirty.
    #[test]
    fn head_tags_reads_every_tag_and_status_sees_an_untracked_file() {
        let dir = std::env::temp_dir().join(format!("rl-dist-git-tags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "c"]);
        assert_eq!(head_tags(&dir), Ok(vec![]));
        git(&["tag", "-a", "-m", "rc", "v1.0.0-rc.1"]);
        git(&["tag", "phase-6"]);
        let found = head_tags(&dir).unwrap();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.contains(&"phase-6".to_string()), "{found:?}");
        assert!(found.contains(&"v1.0.0-rc.1".to_string()), "{found:?}");
        assert_eq!(
            check_release_version("1.0.0-rc.1", &found, PLAIN),
            Ok(Build::Release)
        );
        assert_eq!(tree_dirty(&dir), Ok(false));
        // The gate's commit, then the post-build re-check (delta a6, GPT
        // F2): an unchanged tree passes...
        let commit = build_commit(&head_commit(&dir).unwrap(), false);
        let tag = Some("v1.0.0-rc.1");
        assert_eq!(recheck_tree(&dir, &commit, tag), Ok(()));
        // Fix-check a6, GPT F3: the release tag deleted (or moved) during
        // the run fails the re-check although HEAD and the tree did not
        // change; a test build's re-check (no tag) does not look.
        git(&["tag", "-d", "v1.0.0-rc.1"]);
        let e = recheck_tree(&dir, &commit, tag).unwrap_err();
        assert!(e.contains("no longer carries `v1.0.0-rc.1`"), "{e}");
        assert_eq!(recheck_tree(&dir, &commit, None), Ok(()));
        git(&["tag", "-a", "-m", "rc", "v1.0.0-rc.1"]);
        assert_eq!(recheck_tree(&dir, &commit, tag), Ok(()));
        // ...and a builder config that hides untracked files from `git
        // status` (delta a6 F1, GPT F2) does not hide them from dist.
        git(&["config", "status.showUntrackedFiles", "no"]);
        std::fs::write(dir.join("new.rs"), b"x").unwrap();
        assert_eq!(tree_dirty(&dir), Ok(true));
        // A file that appeared during the build fails the re-check...
        let e = recheck_tree(&dir, &commit, tag).unwrap_err();
        assert!(
            e.contains("changed during the run") && e.contains("-dirty"),
            "{e}"
        );
        // ...and so does a commit made during it.
        std::fs::remove_file(dir.join("new.rs")).unwrap();
        git(&["commit", "-q", "--allow-empty", "-m", "c2"]);
        let e = recheck_tree(&dir, &commit, tag).unwrap_err();
        assert!(e.contains("changed during the run"), "{e}");
        // GPT F3: HEAD moved to the untagged c2 between the gate's tag read
        // (which saw the tag) and its commit read, so the gate's commit is
        // c2's: the re-check finds no release tag on it.
        let switched = build_commit(&head_commit(&dir).unwrap(), false);
        let e = recheck_tree(&dir, &switched, tag).unwrap_err();
        assert!(e.contains("no longer carries `v1.0.0-rc.1`"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Delta a6, GPT F3: a second dist run on the same build dir fails at
    /// once while the first holds the lock, and runs once it is released.
    #[test]
    fn one_dist_run_per_build_dir() {
        let dir = scratch("lock");
        let first = lock_dist(&dir).unwrap();
        let e = lock_dist(&dir).unwrap_err();
        assert!(e.contains("another dist run is using"), "{e}");
        drop(first);
        assert!(lock_dist(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X14e (fix-check a6 Fable F2 / GPT F4, the owner, 11-26 option a): a
    /// test build writes to `<target>/dist/test`, a release build to
    /// `<target>/dist`, so a test build never replaces a release run's files.
    #[test]
    fn a_test_build_writes_to_dist_test() {
        let t = Path::new("/b/target");
        assert_eq!(out_dir(t, Build::Release), Path::new("/b/target/dist"));
        assert_eq!(out_dir(t, Build::Test), Path::new("/b/target/dist/test"));
    }

    /// P6-X14e (release-day runbook check): the lock file sits beside the
    /// output folders, never in one, so `tools/verify-release.sh` on an
    /// output folder finds no unlisted lock file; an older dist's
    /// `dist/.dist.lock` is removed once the lock is held.
    #[test]
    fn the_dist_lock_stays_out_of_the_output_folders() {
        let target = scratch("lock-outside");
        let (rel, test) = (
            out_dir(&target, Build::Release),
            out_dir(&target, Build::Test),
        );
        std::fs::create_dir_all(&test).unwrap();
        std::fs::write(rel.join(".dist.lock"), "").unwrap();
        let lock = lock_dist(&target).unwrap();
        assert!(target.join("dist.lock").is_file());
        for d in [&rel, &test] {
            let names: Vec<String> = std::fs::read_dir(d)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                !names.iter().any(|n| n.contains("lock")),
                "{}: {names:?}",
                d.display()
            );
        }
        drop(lock);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// P6-X14e: the printed paths name the folder the run used. A test
    /// build's summary lists its `dist/test/` files and ends with the
    /// verdict; a release build's summary and off-box signing text list
    /// `dist/` files only.
    #[test]
    fn printed_paths_follow_the_output_dir() {
        let files = |b: Build| {
            let out = out_dir(Path::new("/b/target"), b);
            [out.join(zip_name("1.0.0")), out.join("SHA256SUMS-windows")]
        };
        let [zip, sums] = files(Build::Test);
        let status = ["minisign: not signed (test build)"];
        let text = done_summary(Build::Test, "0eac4c78-dirty", &[&zip, &sums], &status);
        assert!(
            text.contains("\n  /b/target/dist/test/raptor-lite-1.0.0-windows-x86_64.zip\n")
                && text.contains("\n  /b/target/dist/test/SHA256SUMS-windows\n"),
            "{text}"
        );
        assert!(
            text.ends_with(&format!("\ndist: {NOT_A_RELEASE}\n")),
            "{text}"
        );

        let [zip, sums] = files(Build::Release);
        let text = done_summary(Build::Release, "0eac4c78", &[&zip, &sums], &["minisign: x"]);
        assert!(!text.contains("NOT a release"), "{text}");
        let (_, offbox) = unsigned_report(Build::Release, &[&zip, &sums]);
        for s in [&text, &offbox] {
            assert!(
                s.contains(" /b/target/dist/raptor-lite-1.0.0-windows-x86_64.zip\n")
                    && s.contains(" /b/target/dist/SHA256SUMS-windows\n")
                    && !s.contains("dist/test"),
                "{s}"
            );
        }
    }

    #[test]
    fn windows_artifact_names() {
        assert_eq!(zip_name("0.0.0"), "raptor-lite-0.0.0-windows-x86_64.zip");
        assert_eq!(setup_name("0.0.0"), "raptor-lite-0.0.0-setup.exe");
    }

    #[test]
    fn windows_profile_filter() {
        assert!(is_real_windows_profile("micha"));
        assert!(!is_real_windows_profile("Default"));
        assert!(!is_real_windows_profile("Public"));
        assert!(!is_real_windows_profile("CodexSandboxOffline"));
    }

    #[test]
    fn about_slint_badge_check() {
        let with_badge =
            "import { AboutSlint } from \"std-widgets.slint\";\nbadge := AboutSlint {\n}\n";
        assert!(about_slint_present(with_badge));
        // import without the element: the badge is gone
        assert!(!about_slint_present(
            "import { AboutSlint } from \"std-widgets.slint\";\n"
        ));
        assert!(!about_slint_present("just a plain screen"));
    }

    #[test]
    fn royalty_free_text_check() {
        assert!(royalty_free_text_present(
            "Slint Royalty-free Desktop, Mobile, and Web Applications License v2.0"
        ));
        assert!(!royalty_free_text_present(
            "MIT License\nPermission is hereby granted..."
        ));
    }

    #[test]
    fn sha256sums_format() {
        let dir = std::env::temp_dir().join(format!("rl-dist-sums-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.bin");
        let b = dir.join("b.bin");
        std::fs::write(&a, b"hello").unwrap();
        std::fs::write(&b, b"world").unwrap();
        let sums = write_sha256sums(&dir, &[&a, &b], "linux").unwrap();
        // P6-G13: one checksum file per platform, never the shared name.
        assert_eq!(sums, dir.join("SHA256SUMS-linux"));
        assert!(!dir.join("SHA256SUMS").exists());
        let text = std::fs::read_to_string(&sums).unwrap();
        let mut lines = text.lines();
        let l1 = lines.next().unwrap();
        let l2 = lines.next().unwrap();
        assert!(lines.next().is_none());
        assert_eq!(
            l1,
            format!(
                "{}  a.bin",
                crate::sha256::hex(&crate::sha256::sha256(b"hello"))
            )
        );
        assert_eq!(
            l2,
            format!(
                "{}  b.bin",
                crate::sha256::hex(&crate::sha256::sha256(b"world"))
            )
        );
        // every line: 64 hex + two spaces + a bare file name
        for l in [l1, l2] {
            let (h, name) = l.split_at(66);
            assert_eq!(h.len(), 66);
            assert!(h.ends_with("  "));
            assert!(h[..64].chars().all(|c| c.is_ascii_hexdigit()));
            assert!(!name.contains('/'));
        }
        let win = write_sha256sums(&dir, &[&a], "windows").unwrap();
        assert_eq!(win, dir.join("SHA256SUMS-windows"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// P6-G13: no config → both signing steps skipped; configured → the exact
    /// argv per file, and no argument carries the password.
    #[test]
    fn signing_steps_skip_unset_and_never_pass_the_password() {
        let exe = Path::new("/r/raptor-lite-1.0.0-setup.exe");
        let sums = Path::new("/r/SHA256SUMS-windows");
        let files = [exe, sums];

        let unset = |_: &str| -> Option<String> { None };
        assert_eq!(
            signing_steps(&unset, &files).unwrap(),
            (Signing::Skipped, Signing::Skipped)
        );
        let blank = |_: &str| Some(String::new());
        assert_eq!(
            signing_steps(&blank, &files).unwrap(),
            (Signing::Skipped, Signing::Skipped)
        );

        // Throwaway files in a temp dir: no real key or certificate.
        let dir = std::env::temp_dir().join(format!("rl-dist-sign-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let password = "Kp4!zW9#mQ2x";
        let key = dir.join("throwaway.key");
        let pfx = dir.join("throwaway.pfx");
        let pass = dir.join("pass.txt");
        std::fs::write(&key, b"untrusted comment: throwaway, not a key\n").unwrap();
        std::fs::write(&pfx, b"not a certificate").unwrap();
        std::fs::write(&pass, password).unwrap();
        let (key_s, pfx_s, pass_s) = (
            key.display().to_string(),
            pfx.display().to_string(),
            pass.display().to_string(),
        );
        let lookup = |ts: Option<&str>| {
            let (k, p, q) = (key_s.clone(), pfx_s.clone(), pass_s.clone());
            let ts = ts.map(String::from);
            move |var: &str| match var {
                ENV_MINISIGN_KEY => Some(k.clone()),
                ENV_PFX => Some(p.clone()),
                ENV_PASS_FILE => Some(q.clone()),
                ENV_TIMESTAMP => ts.clone(),
                _ => None,
            }
        };
        let argvs = |s: Signing| match s {
            Signing::Steps(v) => v.into_iter().map(|s| s.argv).collect::<Vec<_>>(),
            Signing::Skipped => panic!("configured step reported skipped"),
        };
        let strs = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        let env = lookup(Some("http://ts.example"));
        let (mini, auth) = signing_steps(&env, &files).unwrap();
        let (mini, auth) = (argvs(mini), argvs(auth));
        assert_eq!(
            mini,
            vec![
                strs(&[
                    "minisign",
                    "-S",
                    "-s",
                    key_s.as_str(),
                    "-m",
                    "/r/raptor-lite-1.0.0-setup.exe"
                ]),
                strs(&[
                    "minisign",
                    "-S",
                    "-s",
                    key_s.as_str(),
                    "-m",
                    "/r/SHA256SUMS-windows"
                ]),
            ]
        );
        assert_eq!(
            auth,
            vec![strs(&[
                "osslsigncode",
                "sign",
                "-pkcs12",
                pfx_s.as_str(),
                "-readpass",
                pass_s.as_str(),
                "-n",
                "Raptor Lite",
                "-t",
                "http://ts.example",
                "-in",
                "/r/raptor-lite-1.0.0-setup.exe",
                "-out",
                "/r/raptor-lite-1.0.0-setup.exe.signing",
            ])],
            "Authenticode signs the .exe only"
        );
        for arg in mini.iter().chain(&auth).flatten() {
            assert!(!arg.contains(password), "argv carries the password: {arg}");
        }

        // No timestamp configured → no -t (and no network).
        let env = lookup(None);
        let auth = argvs(authenticode_steps(&env, &files).unwrap());
        assert!(!auth[0].iter().any(|a| a == "-t"));

        // Half a certificate config, or a named file that is missing, fails.
        let half = |var: &str| (var == ENV_PFX).then(|| pfx_s.clone());
        assert!(authenticode_steps(&half, &files).is_err());
        let gone = dir.join("gone.key").display().to_string();
        let missing = |var: &str| (var == ENV_MINISIGN_KEY).then(|| gone.clone());
        assert!(minisign_steps(&missing, &files).is_err());

        // Unset: the off-box text names each file's exact minisign command.
        let text = offbox_minisign_text(&files);
        assert!(
            text.contains(
                "minisign -S -s ~/.minisign/minisign.key -m raptor-lite-1.0.0-setup.exe\n"
            )
        );
        assert!(text.contains("minisign -S -s ~/.minisign/minisign.key -m SHA256SUMS-windows\n"));
        assert!(!text.contains(password));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn smoke_scan_rule_per_peer_passes_real_errors_fail() {
        // The dead-seed shape printed on every GUI start (the committed
        // crates/rl-p2p/seeds/mainnet.json).
        assert!(!smoke_line_fails(
            "live: 151.244.85.158:10226: frame error: I/O error: Connection refused (os error 111)"
        ));
        // Per-peer fetch failures in the sync driver.
        assert!(!smoke_line_fails(
            "batch: 151.244.85.158:10226 headers=0 bytes=0 ms=12 (fetch failed: frame error: I/O error: Connection refused (os error 111) — next peer)"
        ));
        assert!(!smoke_line_fails(
            "batch: lbdn.raptoreum.com:10226 headers=1 bytes=0 ms=30 (base-header fetch failed: I/O error: Connection timed out (os error 110) — next peer)"
        ));
        // Per-peer fetch failures in the live extend / tip window.
        assert!(!smoke_line_fails(
            "extend: 151.244.85.158:10226: anchor fetch failed (frame error: I/O error: Connection refused (os error 111)) — next peer"
        ));
        assert!(!smoke_line_fails(
            "window: 62.171.166.173:10226: batch fetch failed (I/O error: Connection reset by peer (os error 104) — 25 ms) — next peer"
        ));
        // The live scan's / mempool's per-peer fetch lines.
        assert!(!smoke_line_fails(
            "live scan: peer 151.244.85.158:10226: I/O error: Connection refused (os error 111)"
        ));
        assert!(!smoke_line_fails(
            "live mempool: peer 151.244.85.158:10226: frame error: I/O error: Connection refused (os error 111)"
        ));
        // A per-peer line without an error word never fails either.
        assert!(!smoke_line_fails(
            "live: 62.171.166.173:10226: handshake failed (see the worker's log line)"
        ));
        assert!(!smoke_line_fails("live: pass 1: handshaking 8 peers"));

        // Panics always fail — even in a per-peer shape.
        assert!(smoke_line_fails(
            "thread 'live-1' panicked at crates/rl-spv/src/live/mod.rs:1: task panicked"
        ));
        assert!(smoke_line_fails(
            "live: 151.244.85.158:10226: panic in the handshake worker"
        ));

        // Real errors still fail: a task join error (no endpoint after the
        // head), a local-store failure, startup and Slint errors, and a
        // line that only mentions a peer further in.
        assert!(smoke_line_fails(
            "live: a handshake task did not finish: task panicked at src/main.rs:42"
        ));
        assert!(smoke_line_fails(
            "live: phase-freshness: reading sync_tip failed: I/O error: interrupted (os error 4)"
        ));
        assert!(smoke_line_fails(
            "raptor-lite: bootstrap failed: Core start failed: I/O error: connection refused"
        ));
        assert!(smoke_line_fails(
            "failed to show the window: slint platform error"
        ));
        assert!(smoke_line_fails(
            "sync: warning: peer 151.244.85.158:10226 refused the fetch: I/O error"
        ));

        // The whole-scan helper agrees line by line.
        let stderr = "batch: ok line\nlive: 151.244.85.158:10226: frame error: I/O error: Connection refused (os error 111)\nraptor-lite: boot failed: error\n";
        let bad = smoke_bad_lines(stderr);
        assert_eq!(bad.len(), 1);
        assert!(bad[0].starts_with("raptor-lite:"));
    }

    #[test]
    fn deb_version_maps_a_pre_release_below_the_final() {
        assert_eq!(deb_version("1.0.0-rc.1"), "1.0.0~rc1");
        assert_eq!(deb_version("1.2.3-beta.2"), "1.2.3~beta2");
        assert_eq!(deb_version("1.0.0"), "1.0.0");
    }

    /// Debian's own ordering (`dpkg --compare-versions`): the mapped rc sorts
    /// below the final; the raw workspace version would sort above it (why
    /// the map exists). Skipped on a host without dpkg.
    #[test]
    fn deb_version_order_per_dpkg() {
        let lt = |a: &str, b: &str| -> Option<bool> {
            Command::new("dpkg")
                .args(["--compare-versions", a, "lt", b])
                .status()
                .ok()
                .map(|s| s.success())
        };
        let Some(mapped) = lt(&deb_version("1.0.0-rc.1"), &deb_version("1.0.0")) else {
            eprintln!("skip: dpkg not on PATH");
            return;
        };
        assert!(mapped, "1.0.0~rc1 must sort below 1.0.0");
        assert_eq!(
            lt("1.0.0-rc.1", "1.0.0"),
            Some(false),
            "the raw rc sorts above"
        );
    }

    /// One `dpkg-deb --contents` line per path, in its real shape (the
    /// usr/bin binaries executable, as `copy_file` stages them).
    fn deb_listing(paths: &[&str]) -> String {
        paths
            .iter()
            .map(|p| {
                let mode = match p.starts_with("usr/bin/") {
                    true => "-rwxr-xr-x",
                    false => "-rw-r--r--",
                };
                format!("{mode} root/root      1234 2026-11-23 10:00 ./{p}\n")
            })
            .collect()
    }

    /// Finding 321 (GPT): a deb whose binaries are 0644 (or owner-only)
    /// fails the contents check.
    #[test]
    fn deb_binaries_must_be_executable_by_all() {
        let all = deb_listing(&[
            "usr/bin/rl-gui",
            "usr/bin/rl-cli",
            DEB_LICENSES,
            DEB_DESKTOP,
            DEB_ICON,
        ]);
        assert_eq!(deb_contents_verdict(&all), Ok(()));
        let gui_line = "-rwxr-xr-x root/root      1234 2026-11-23 10:00 ./usr/bin/rl-gui";
        assert!(all.contains(gui_line));
        let plain = all.replace(gui_line, &gui_line.replace("-rwxr-xr-x", "-rw-r--r--"));
        let e = deb_contents_verdict(&plain).unwrap_err();
        assert!(e.contains("usr/bin/rl-gui (-rw-r--r--)"), "{e}");
        let cli_line = gui_line.replace("rl-gui", "rl-cli");
        let owner_only = all.replace(&cli_line, &cli_line.replace("-rwxr-xr-x", "-rwx------"));
        let e = deb_contents_verdict(&owner_only).unwrap_err();
        assert!(e.contains("usr/bin/rl-cli (-rwx------)"), "{e}");
        assert!(executable_mode("-rwxr-xr-x"));
        assert!(!executable_mode("drwxr-xr-x"));
        assert!(!executable_mode("lrwxrwxrwx"));
        assert!(!executable_mode(""));
    }

    /// Delta a6, GPT F6: every wanted path must be that exact member, not a
    /// path that only ends with it; and the licence list sits in the
    /// package's doc folder, not at the filesystem root (P6-X14).
    #[test]
    fn deb_contents_want_exact_paths() {
        let all = [
            "usr/bin/rl-gui",
            "usr/bin/rl-cli",
            DEB_LICENSES,
            DEB_DESKTOP,
            DEB_ICON,
        ];
        assert_eq!(deb_contents_verdict(&deb_listing(&all)), Ok(()));
        // Both binaries, executable, but under opt/usr/bin only.
        let moved = deb_listing(&all)
            .replace("./usr/bin/rl-gui", "./opt/usr/bin/rl-gui")
            .replace("./usr/bin/rl-cli", "./opt/usr/bin/rl-cli");
        assert!(
            moved.contains("-rwxr-xr-x root/root      1234 2026-11-23 10:00 ./opt/usr/bin/rl-gui")
        );
        let e = deb_contents_verdict(&moved).unwrap_err();
        assert!(e.contains("missing: usr/bin/rl-gui, usr/bin/rl-cli"), "{e}");
        // The licence list at the deb's root (the old staging) is not it.
        let lic_at_root = deb_listing(&[
            all[0],
            all[1],
            "LICENSES/THIRD_PARTY_LICENSES.html",
            all[3],
            all[4],
        ]);
        let e = deb_contents_verdict(&lic_at_root).unwrap_err();
        assert!(e.contains(DEB_LICENSES), "{e}");
        assert!(DEB_LICENSES.starts_with(&format!("{DEB_DOC_DIR}/{LICENSES_DIR}/")));
        // A listing without the `./` prefix reads the same.
        assert_eq!(
            deb_contents_verdict(&deb_listing(&all).replace(" ./", " ")),
            Ok(())
        );
    }

    /// Fix-check a6, GPT F8 (P6-X14d): the member path is everything after
    /// the time column, and a wanted member must be a regular file. A
    /// symlink whose target text is the wanted path, a hard link to it, or a
    /// file whose name has a space and only ends in the wanted path does not
    /// count.
    #[test]
    fn deb_contents_read_the_member_path_not_the_last_word() {
        let all = [
            "usr/bin/rl-gui",
            "usr/bin/rl-cli",
            DEB_LICENSES,
            DEB_DESKTOP,
            DEB_ICON,
        ];
        let good = deb_listing(&all);
        assert_eq!(deb_contents_verdict(&good), Ok(()));
        let desktop = format!("-rw-r--r-- root/root      1234 2026-11-23 10:00 ./{DEB_DESKTOP}\n");
        assert!(good.contains(&desktop));
        for fake in [
            format!(
                "lrwxrwxrwx root/root         0 2026-11-23 10:00 ./usr/share/x.desktop -> \
                 ./{DEB_DESKTOP}\n"
            ),
            format!(
                "hrw-r--r-- root/root         0 2026-11-23 10:00 ./usr/share/x.desktop link to \
                 ./{DEB_DESKTOP}\n"
            ),
            format!("lrwxrwxrwx root/root         0 2026-11-23 10:00 ./{DEB_DESKTOP} -> x\n"),
            format!("-rw-r--r-- root/root      1234 2026-11-23 10:00 ./my file ./{DEB_DESKTOP}\n"),
        ] {
            let listing = good.replace(&desktop, &fake);
            let e = deb_contents_verdict(&listing).unwrap_err();
            assert!(
                e.contains(&format!("missing: {DEB_DESKTOP}")),
                "{fake}: {e}"
            );
        }
        // An executable whose spaced name ends in the binary's path is not it.
        let gui = "-rwxr-xr-x root/root      1234 2026-11-23 10:00 ./usr/bin/rl-gui\n";
        let spaced = good.replace(
            gui,
            "-rwxr-xr-x root/root      1234 2026-11-23 10:00 ./opt/x ./usr/bin/rl-gui\n",
        );
        let e = deb_contents_verdict(&spaced).unwrap_err();
        assert!(e.contains("missing: usr/bin/rl-gui"), "{e}");
    }

    /// Delta a6 F2: the deb depends on what the GUI loads at run time, which
    /// `ldd` never shows (libdbus for the Save/Open dialogs, tzdata for local
    /// times), and recommends the portal or zenity.
    #[test]
    fn deb_depends_on_what_the_gui_loads_at_run_time() {
        let got = deb_depends(vec!["libxkbcommon0".into(), "libc6".into()]);
        assert_eq!(got, ["libc6", "libdbus-1-3", "libxkbcommon0", "tzdata"]);
        // No duplicate when ldd ever reports one of them.
        let got = deb_depends(vec!["tzdata".into(), "libc6".into()]);
        assert_eq!(got, ["libc6", "libdbus-1-3", "tzdata"]);
        let control =
            std::fs::read_to_string(repo_root().join("packaging/linux/deb/control")).unwrap();
        assert!(
            control.lines().any(|l| l == "Depends: @DEPENDS@"),
            "{control}"
        );
        assert!(
            control
                .lines()
                .any(|l| l == "Recommends: xdg-desktop-portal | zenity"),
            "{control}"
        );
    }

    #[test]
    fn deb_contents_need_the_launcher_and_icon() {
        let today = ["usr/bin/rl-gui", "usr/bin/rl-cli", DEB_LICENSES];
        let desktop = "usr/share/applications/raptor-lite.desktop";
        let icon = "usr/share/icons/hicolor/512x512/apps/raptor-lite.png";
        let no_desktop = deb_listing(&[today[0], today[1], today[2], icon]);
        assert!(
            deb_contents_verdict(&no_desktop)
                .unwrap_err()
                .contains("raptor-lite.desktop")
        );
        let no_icon = deb_listing(&[today[0], today[1], today[2], desktop]);
        assert!(
            deb_contents_verdict(&no_icon)
                .unwrap_err()
                .contains("512x512")
        );
        let all = deb_listing(&[today[0], today[1], today[2], desktop, icon]);
        assert_eq!(deb_contents_verdict(&all), Ok(()));
        // Today's three are still required.
        let no_cli = deb_listing(&[today[0], today[2], desktop, icon]);
        assert!(
            deb_contents_verdict(&no_cli)
                .unwrap_err()
                .contains("rl-cli")
        );
    }

    #[test]
    fn smoke_gui_verdict_needs_a_boot() {
        let none: &[&str] = &[];
        assert_eq!(smoke_gui_verdict(124, none, true, 1), GuiSmoke::Pass);
        assert_eq!(smoke_gui_verdict(124, none, true, 2), GuiSmoke::Pass);
        match smoke_gui_verdict(124, none, false, 1) {
            GuiSmoke::Fail(m) => assert!(m.contains("never booted"), "{m}"),
            other => panic!("124 with nothing written must fail, got {other:?}"),
        }
        let bad = &["raptor-lite: boot failed: error"][..];
        match smoke_gui_verdict(124, bad, true, 1) {
            GuiSmoke::Fail(m) => assert!(m.contains("boot failed"), "{m}"),
            other => panic!("an error line must fail, got {other:?}"),
        }
        // One clean early exit (a closed window) retries once, never twice.
        assert_eq!(smoke_gui_verdict(0, none, false, 1), GuiSmoke::Retry);
        assert!(matches!(
            smoke_gui_verdict(0, none, false, 2),
            GuiSmoke::Fail(_)
        ));
        // Any other early exit fails at once.
        assert!(matches!(
            smoke_gui_verdict(0, bad, true, 1),
            GuiSmoke::Fail(_)
        ));
        assert!(matches!(
            smoke_gui_verdict(101, none, true, 1),
            GuiSmoke::Fail(_)
        ));
    }

    #[test]
    fn smoke_boot_marker_is_a_written_chain_folder() {
        let dir = std::env::temp_dir().join(format!("xtask-smoke-boot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!smoke_data_booted(&dir), "missing dir");
        std::fs::create_dir_all(dir.join("main/wallets")).unwrap();
        assert!(!smoke_data_booted(&dir), "chain folder without its DB");
        std::fs::write(dir.join("main/chain.sqlite"), b"").unwrap();
        assert!(!smoke_data_booted(&dir), "empty chain.sqlite");
        std::fs::write(dir.join("main/chain.sqlite"), [0u8; 64]).unwrap();
        assert!(smoke_data_booted(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A minimal synthetic PE head (P6-M6): `MZ`, `e_lfanew` = 0x80, the PE
    /// signature, a zeroed COFF header, then the optional header's magic and
    /// `Subsystem` field.
    fn synthetic_pe(magic: u16, subsystem: u16) -> Vec<u8> {
        let pe = 0x80usize;
        let opt = pe + 4 + 20;
        let mut b = vec![0u8; opt + 96];
        b[0..2].copy_from_slice(b"MZ");
        b[0x3c..0x40].copy_from_slice(&(pe as u32).to_le_bytes());
        b[pe..pe + 4].copy_from_slice(b"PE\0\0");
        b[opt..opt + 2].copy_from_slice(&magic.to_le_bytes());
        b[opt + 68..opt + 70].copy_from_slice(&subsystem.to_le_bytes());
        b
    }

    /// P6-X138: the flag names the size the check asks for, and the check reads
    /// the header field.
    #[test]
    fn the_windows_stack_flag_and_check_agree() {
        assert!(WINDOWS_STACK_FLAG.ends_with(&format!(",{WINDOWS_STACK_BYTES}")));
        let dir = std::env::temp_dir().join(format!("xtask-stack-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("rl-gui.exe");
        for (magic, bytes, ok) in [
            (0x20b, 2_u32 << 20, false),
            (0x20b, WINDOWS_STACK_BYTES, true),
            (0x10b, WINDOWS_STACK_BYTES, true),
        ] {
            let mut b = synthetic_pe(magic, 2);
            let at = 0x80 + 24 + 72;
            b[at..at + 4].copy_from_slice(&bytes.to_le_bytes());
            std::fs::write(&exe, &b).unwrap();
            assert_eq!(check_stack_reserve(&exe).is_ok(), ok, "{magic:#x} {bytes}");
        }
        std::fs::write(&exe, &synthetic_pe(0x20b, 2)[..0x80 + 24 + 72]).unwrap();
        assert!(check_stack_reserve(&exe).unwrap_err().contains("stack"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pe_subsystem_reads_the_optional_header_field() {
        assert_eq!(pe_subsystem(&synthetic_pe(0x20b, 2)), Ok(2), "PE32+ GUI");
        assert_eq!(
            pe_subsystem(&synthetic_pe(0x20b, 3)),
            Ok(3),
            "PE32+ console"
        );
        assert_eq!(pe_subsystem(&synthetic_pe(0x10b, 2)), Ok(2), "PE32 GUI");
    }

    #[test]
    fn pe_subsystem_fails_closed_on_a_malformed_head() {
        let good = synthetic_pe(0x20b, 2);
        let mut no_mz = good.clone();
        no_mz[0] = b'X';
        assert!(pe_subsystem(&no_mz).unwrap_err().contains("MZ"));
        let mut no_sig = good.clone();
        no_sig[0x80] = b'X';
        assert!(pe_subsystem(&no_sig).unwrap_err().contains("PE signature"));
        let mut far = good.clone();
        far[0x3c..0x40].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(pe_subsystem(&far).is_err(), "e_lfanew past the end");
        assert!(
            pe_subsystem(&synthetic_pe(0x107, 2))
                .unwrap_err()
                .contains("magic")
        );
        assert!(
            pe_subsystem(&good[..0x80 + 24 + 68])
                .unwrap_err()
                .contains("Subsystem")
        );
        assert!(pe_subsystem(&good[..0x3d]).is_err(), "truncated DOS header");
        assert!(pe_subsystem(b"").is_err());
    }

    #[test]
    fn dist_refuses_a_console_gui_exe() {
        let ok = gui_subsystem_verdict("rl-gui.exe", &synthetic_pe(0x20b, 2)).unwrap();
        assert_eq!(
            ok,
            "dist: rl-gui.exe subsystem ok — GUI (2), no console window"
        );
        let e = gui_subsystem_verdict("rl-gui.exe", &synthetic_pe(0x20b, 3)).unwrap_err();
        assert!(
            e.starts_with("rl-gui.exe: PE subsystem is console (3)"),
            "{e}"
        );
        let e = gui_subsystem_verdict("rl-gui.exe", &synthetic_pe(0x20b, 10)).unwrap_err();
        assert!(e.contains("subsystem is 10"), "{e}");
        let e = gui_subsystem_verdict("rl-gui.exe", b"not an exe").unwrap_err();
        assert!(e.starts_with("rl-gui.exe: not a PE image"), "{e}");
    }

    /// A synthetic PE32+ image with one `.rsrc` section (P6-BRAND): the
    /// resource table at RVA 0x1000 (file offset 0x200), its root directory
    /// listing `types` as ID entries; `with_table` false leaves data
    /// directory 2 empty.
    fn synthetic_pe_with_resources(types: &[u32], with_table: bool) -> Vec<u8> {
        let mut b = synthetic_pe(0x20b, 2);
        b.resize(0x400, 0);
        let pe = 0x80;
        let opt = pe + 4 + 20;
        let opt_size: u16 = 112 + 16 * 8;
        b[pe + 6..pe + 8].copy_from_slice(&1u16.to_le_bytes()); // one section
        b[pe + 20..pe + 22].copy_from_slice(&opt_size.to_le_bytes());
        b[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes()); // 16 data dirs
        if with_table {
            b[opt + 112 + 16..opt + 112 + 20].copy_from_slice(&0x1000u32.to_le_bytes());
            b[opt + 112 + 20..opt + 112 + 24].copy_from_slice(&0x100u32.to_le_bytes());
        }
        let sh = opt + usize::from(opt_size);
        b[sh..sh + 5].copy_from_slice(b".rsrc");
        b[sh + 8..sh + 12].copy_from_slice(&0x100u32.to_le_bytes()); // VirtualSize
        b[sh + 12..sh + 16].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualAddress
        b[sh + 16..sh + 20].copy_from_slice(&0x200u32.to_le_bytes()); // SizeOfRawData
        b[sh + 20..sh + 24].copy_from_slice(&0x200u32.to_le_bytes()); // PointerToRawData
        let root = 0x200;
        b[root + 14..root + 16].copy_from_slice(&(types.len() as u16).to_le_bytes());
        for (i, t) in types.iter().enumerate() {
            let e = root + 16 + 8 * i;
            b[e..e + 4].copy_from_slice(&t.to_le_bytes());
            b[e + 4..e + 8].copy_from_slice(&(0x8000_0000u32 | 0x40).to_le_bytes());
        }
        b
    }

    #[test]
    fn exe_icon_check_wants_an_rt_group_icon() {
        let with = synthetic_pe_with_resources(&[3, 14, 16], true);
        assert_eq!(pe_resource_types(&with), Ok(vec![3, 14, 16]));
        let ok = exe_icon_verdict("rl-gui.exe", &with).unwrap();
        assert_eq!(
            ok,
            "dist: rl-gui.exe icon ok — RT_GROUP_ICON in its resources (packaging/windows/raptor-lite.ico)"
        );
        // Resources without an icon group (a version block only), no resource
        // table at all, or not an exe: each fails.
        let e =
            exe_icon_verdict("rl-gui.exe", &synthetic_pe_with_resources(&[16], true)).unwrap_err();
        assert!(
            e.starts_with("rl-gui.exe: no RT_GROUP_ICON resource"),
            "{e}"
        );
        let e =
            exe_icon_verdict("rl-gui.exe", &synthetic_pe_with_resources(&[14], false)).unwrap_err();
        assert!(e.contains("no RT_GROUP_ICON"), "{e}");
        let e = exe_icon_verdict("rl-gui.exe", b"not an exe").unwrap_err();
        assert!(e.starts_with("rl-gui.exe: not a PE image"), "{e}");
    }

    #[test]
    fn pe_resource_types_fails_closed_on_a_bad_table() {
        // The table's RVA in no section.
        let mut stray = synthetic_pe_with_resources(&[14], true);
        let dir2 = 0x80 + 24 + 112 + 16;
        stray[dir2..dir2 + 4].copy_from_slice(&0x9000u32.to_le_bytes());
        assert!(
            pe_resource_types(&stray)
                .unwrap_err()
                .contains("in no section")
        );
        // Entries past the end of the file.
        let full = synthetic_pe_with_resources(&[14], true);
        assert!(
            pe_resource_types(&full[..0x210]).is_err(),
            "truncated root directory"
        );
        let mut many = synthetic_pe_with_resources(&[14], true);
        many[0x200 + 14..0x200 + 16].copy_from_slice(&0x4000u16.to_le_bytes());
        assert!(pe_resource_types(&many).is_err(), "more entries than bytes");
    }

    #[test]
    fn check_exe_icon_reads_the_file() {
        let dir = std::env::temp_dir().join(format!("xtask-exe-icon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("rl-gui.exe");
        std::fs::write(&exe, synthetic_pe_with_resources(&[3, 14], true)).unwrap();
        assert_eq!(check_exe_icon(&exe), Ok(()));
        std::fs::write(&exe, synthetic_pe_with_resources(&[], true)).unwrap();
        assert!(check_exe_icon(&exe).is_err());
        assert!(check_exe_icon(&dir.join("missing.exe")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `VS_VERSIONINFO` block as windres lays it out (see `ver_block`).
    fn ver(key: &str, value: &[u8], text: bool, children: &[Vec<u8>]) -> Vec<u8> {
        let mut b = vec![0u8; 6];
        b.extend(key.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
        b.resize(b.len().next_multiple_of(4), 0);
        b.extend(value);
        for c in children {
            b.resize(b.len().next_multiple_of(4), 0);
            b.extend(c);
        }
        let len = u16::try_from(b.len()).unwrap();
        let value_len = u16::try_from(if text { value.len() / 2 } else { value.len() }).unwrap();
        b[0..2].copy_from_slice(&len.to_le_bytes());
        b[2..4].copy_from_slice(&value_len.to_le_bytes());
        b[4..6].copy_from_slice(&u16::from(text).to_le_bytes());
        b
    }

    fn ver_string(key: &str, val: &str) -> Vec<u8> {
        let v: Vec<u8> = val
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        ver(key, &v, true, &[])
    }

    /// rl-gui's version resource (0x0409 / 1252) with its strings under `table`.
    fn version_resource(table: &str, company: &str, product_version: &str) -> Vec<u8> {
        let strings = ver(
            table,
            &[],
            true,
            &[
                ver_string("CompanyName", company),
                ver_string("ProductName", "Raptor Lite"),
                ver_string("ProductVersion", product_version),
            ],
        );
        let sfi = ver("StringFileInfo", &[], true, &[strings]);
        let tr = ver("Translation", &[0x09, 0x04, 0xe4, 0x04], false, &[]);
        let vfi = ver("VarFileInfo", &[], true, &[tr]);
        ver("VS_VERSION_INFO", &[0u8; 52], false, &[sfi, vfi])
    }

    /// A PE image whose resource table holds one RT_VERSION resource (type 16
    /// → name 1 → language 0x409 → its data entry) with `res` as its data.
    fn synthetic_pe_with_version(res: &[u8]) -> Vec<u8> {
        let mut b = synthetic_pe_with_resources(&[], true);
        let opt = 0x80 + 4 + 20;
        let sh = opt + 112 + 16 * 8;
        b[opt + 112 + 20..opt + 112 + 24].copy_from_slice(&0x1000u32.to_le_bytes()); // table size
        b[sh + 8..sh + 12].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualSize
        b[sh + 16..sh + 20].copy_from_slice(&0x1000u32.to_le_bytes()); // SizeOfRawData
        b.resize(0x200 + 0x1000, 0);
        let root = 0x200;
        for (level, id) in [16u32, 1, 0x409].into_iter().enumerate() {
            let dir = root + 0x18 * level; // a 16-byte directory + one 8-byte entry
            let next = 0x18 * (u32::try_from(level).unwrap() + 1);
            let off = if level < 2 { 0x8000_0000 | next } else { next };
            b[dir + 14..dir + 16].copy_from_slice(&1u16.to_le_bytes());
            b[dir + 16..dir + 20].copy_from_slice(&id.to_le_bytes());
            b[dir + 20..dir + 24].copy_from_slice(&off.to_le_bytes());
        }
        let (leaf, data) = (root + 0x48, 0x60u32);
        b[leaf..leaf + 4].copy_from_slice(&(0x1000 + data).to_le_bytes());
        b[leaf + 4..leaf + 8].copy_from_slice(&u32::try_from(res.len()).unwrap().to_le_bytes());
        let at = root + data as usize;
        b[at..at + res.len()].copy_from_slice(res);
        b
    }

    const V: &str = "1.0.0-rc.1";
    const PUB: &str = "6up Labs";

    #[test]
    fn exe_version_check_wants_an_rt_version() {
        let with = synthetic_pe_with_version(&version_resource("040904E4", PUB, V));
        assert_eq!(pe_resource_types(&with), Ok(vec![16]));
        assert_eq!(
            exe_version_verdict("rl-gui.exe", &with, V, PUB).unwrap(),
            "dist: rl-gui.exe version info ok — StringFileInfo\\040904E4: CompanyName \
             `6up Labs`, ProductVersion `1.0.0-rc.1`"
        );
        // Icon-only resources (the pre-P6-G19 shape), no resource table at
        // all, or not an exe: each fails.
        let e = exe_version_verdict(
            "rl-gui.exe",
            &synthetic_pe_with_resources(&[14], true),
            V,
            PUB,
        )
        .unwrap_err();
        assert!(e.starts_with("rl-gui.exe: no RT_VERSION resource"), "{e}");
        let e = exe_version_verdict(
            "rl-gui.exe",
            &synthetic_pe_with_resources(&[], true),
            V,
            PUB,
        )
        .unwrap_err();
        assert!(e.contains("no RT_VERSION"), "{e}");
        let e = exe_version_verdict("rl-gui.exe", b"not an exe", V, PUB).unwrap_err();
        assert!(e.starts_with("rl-gui.exe: not a PE image"), "{e}");
    }

    #[test]
    fn exe_version_strings_sit_under_the_declared_translation() {
        // Finding 326: BLOCK "0409" with Translation 0x409, 1252 — Windows
        // looks under 040904E4 and finds nothing.
        let old = synthetic_pe_with_version(&version_resource("0409", PUB, V));
        let e = exe_version_verdict("rl-gui.exe", &old, V, PUB).unwrap_err();
        assert!(
            e.contains(r#"StringFileInfo ["0409"]"#) && e.contains("under `040904E4`"),
            "{e}"
        );
        // The hex digits' case does not matter.
        let lower = synthetic_pe_with_version(&version_resource("040904e4", PUB, V));
        assert!(exe_version_verdict("rl-gui.exe", &lower, V, PUB).is_ok());
        // The right table with a wrong company or version fails.
        let wrong = synthetic_pe_with_version(&version_resource("040904E4", "Someone", "0.9.0"));
        let e = exe_version_verdict("rl-gui.exe", &wrong, V, PUB).unwrap_err();
        assert!(
            e.contains(r#"CompanyName Some("Someone"), expected `6up Labs`"#)
                && e.contains(r#"ProductVersion Some("0.9.0"), expected `1.0.0-rc.1`"#),
            "{e}"
        );
        // No strings at all in the table.
        let empty = ver("040904E4", &[], true, &[]);
        let sfi = ver("StringFileInfo", &[], true, &[empty]);
        let tr = ver("Translation", &[0x09, 0x04, 0xe4, 0x04], false, &[]);
        let vfi = ver("VarFileInfo", &[], true, &[tr]);
        let res = ver("VS_VERSION_INFO", &[0u8; 52], false, &[sfi, vfi]);
        let e = exe_version_verdict("rl-gui.exe", &synthetic_pe_with_version(&res), V, PUB)
            .unwrap_err();
        assert!(
            e.contains("CompanyName None") && e.contains("ProductVersion None"),
            "{e}"
        );
    }

    #[test]
    fn version_resource_parser_fails_closed() {
        let good = version_resource("040904E4", PUB, V);
        assert!(version_strings(&good).is_ok());
        assert!(version_strings(&good[..4]).is_err(), "truncated head");
        assert!(
            version_strings(&good[..good.len() - 8]).is_err(),
            "length past the data"
        );
        let mut no_nul = ver("VS_VERSION_INFO", &[], false, &[]);
        no_nul.truncate(no_nul.len() - 4);
        let short = u16::try_from(no_nul.len()).unwrap();
        no_nul[0..2].copy_from_slice(&short.to_le_bytes());
        assert!(version_strings(&no_nul).unwrap_err().contains("no NUL"));
        let e = version_strings(&ver("VS_VERSION", &[0u8; 52], false, &[])).unwrap_err();
        assert!(e.contains("key is `VS_VERSION`"), "{e}");
        let no_tr = ver("VS_VERSION_INFO", &[0u8; 52], false, &[]);
        assert!(
            version_strings(&no_tr)
                .unwrap_err()
                .contains("no VarFileInfo")
        );
        // Deeper than VS_VERSION_INFO → StringFileInfo → table → string.
        let deep = ver(
            "a",
            &[],
            true,
            &[ver("b", &[], true, &[ver_string("c", "d")])],
        );
        let deep = ver(
            "VS_VERSION_INFO",
            &[0u8; 52],
            false,
            &[ver("x", &[], true, &[deep])],
        );
        assert!(
            version_strings(&deep)
                .unwrap_err()
                .contains("nests too deep")
        );
        // The resource tree: an empty name directory, data past the image.
        let mut pe = synthetic_pe_with_version(&good);
        pe[0x200 + 0x18 + 14..0x200 + 0x18 + 16].copy_from_slice(&0u16.to_le_bytes());
        let e = pe_resource_data(&pe, 16).unwrap_err();
        assert!(e.contains("empty name directory"), "{e}");
        let mut pe = synthetic_pe_with_version(&good);
        pe[0x200 + 0x48 + 4..0x200 + 0x48 + 8].copy_from_slice(&0x10_0000u32.to_le_bytes());
        let e = pe_resource_data(&pe, 16).unwrap_err();
        assert!(e.contains("past the end"), "{e}");
        assert_eq!(
            pe_resource_data(&synthetic_pe_with_version(&good), 14),
            Ok(None)
        );
    }

    #[test]
    fn rl_gui_rc_keys_its_strings_by_its_translation() {
        // build.rs's .rc text (Rust-escaped quotes): the StringFileInfo key
        // must be the Translation pair in hex (finding 326).
        let src = std::fs::read_to_string(repo_root().join("crates/rl-gui/build.rs")).unwrap();
        assert!(
            src.contains(r#"VALUE \"Translation\", 0x409, 1252\n"#),
            "translation moved"
        );
        assert!(
            src.contains(r#"BLOCK \"040904E4\"\n"#),
            "string table key is not 040904E4"
        );
        assert_eq!(format!("{:04X}{:04X}", 0x409, 1252), "040904E4");
    }

    #[test]
    fn check_exe_version_reads_the_file() {
        let dir = std::env::temp_dir().join(format!("xtask-exe-version-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("rl-gui.exe");
        std::fs::write(
            &exe,
            synthetic_pe_with_version(&version_resource("040904E4", PUB, V)),
        )
        .unwrap();
        assert_eq!(check_exe_version(&exe, V, PUB), Ok(()));
        assert!(check_exe_version(&exe, "1.0.0", PUB).is_err());
        std::fs::write(&exe, synthetic_pe_with_resources(&[14], true)).unwrap();
        assert!(check_exe_version(&exe, V, PUB).is_err());
        assert!(check_exe_version(&dir.join("missing.exe"), V, PUB).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_gui_subsystem_reads_the_file_head() {
        let dir = std::env::temp_dir().join(format!("xtask-pe-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let gui = dir.join("rl-gui.exe");
        let mut bytes = synthetic_pe(0x20b, 2);
        bytes.resize(PE_HEAD_BYTES as usize * 2, 0xcc); // more than the head read
        std::fs::write(&gui, &bytes).unwrap();
        assert_eq!(check_gui_subsystem(&gui), Ok(()));
        std::fs::write(&gui, synthetic_pe(0x20b, 3)).unwrap();
        assert!(
            check_gui_subsystem(&gui)
                .unwrap_err()
                .contains("console (3)")
        );
        assert!(check_gui_subsystem(&dir.join("missing.exe")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn installer_script_is_exact() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let text = std::fs::read_to_string(root.join("packaging/windows/installer.nsi"))
            .expect("read packaging/windows/installer.nsi");
        // P6-G14 (finding 050): no wildcard Delete — the old
        // `Delete "$INSTDIR\*.dll"` wiped every DLL in a user-chosen folder
        // (this line fails on main).
        assert!(
            !text.lines().any(|l| {
                let t = l.trim_start();
                t.starts_with("Delete") && l.contains('*')
            }),
            "a Delete with a wildcard survived:\n{text}"
        );
        // Uninstall registration: Settings → Apps lists the wallet.
        assert!(
            text.lines()
                .any(|l| l.contains("WriteRegStr") && l.contains("CurrentVersion\\Uninstall")),
            "no WriteRegStr on the CurrentVersion\\Uninstall key:\n{text}"
        );
        assert!(
            text.lines()
                .any(|l| l.contains("DeleteRegKey") && l.contains("CurrentVersion\\Uninstall")),
            "no DeleteRegKey for the CurrentVersion\\Uninstall key:\n{text}"
        );
        // Version resource of the installer itself.
        assert!(
            text.lines()
                .any(|l| l.trim_start().starts_with("VIProductVersion")),
            "no VIProductVersion:\n{text}"
        );
        // Directory-page leave function (an install never shares a foreign
        // folder).
        assert!(
            text.contains("MUI_PAGE_CUSTOMFUNCTION_LEAVE"),
            "no MUI_PAGE_CUSTOMFUNCTION_LEAVE:\n{text}"
        );
        // P6-G14-R: the folder check. lstrlenW's length goes to $R0 (`.R0`;
        // `.r0` is $0), equal -> tail check, shorter -> append, longer ->
        // tail check, and the backslash check falls through to the ":" check.
        for line in [
            r#"System::Call 'kernel32::lstrlenW(w "$INSTDIR") i .R0'"#,
            "IntCmpU $R0 11 RL_SUFFIX RL_APPEND RL_SUFFIX",
            r#"StrCmp $R4 "\" RL_KEEP 0"#,
        ] {
            assert!(
                text.lines().any(|l| l.trim() == line),
                "the folder check lacks {line:?}:\n{text}"
            );
        }
        // P6-W28: an NSIS jump of +1 is the next line, so `0 +1` guarded
        // nothing and a fresh install met "Raptor Lite is running". The
        // three guards jump past their line.
        assert!(
            !text.lines().any(|l| {
                let t = l.trim();
                t.starts_with("IfFileExists") && t.ends_with(" 0 +1")
            }),
            "an IfFileExists guard jumps +1 (guards nothing):\n{text}"
        );
        for line in [
            r#"IfFileExists "$INSTDIR\rl-gui.exe" 0 +2"#,
            r#"IfFileExists "$INSTDIR\Uninstall Raptor Lite.exe" 0 +2"#,
        ] {
            assert!(
                text.lines().any(|l| l.trim() == line),
                "the installer lacks {line:?}:\n{text}"
            );
        }
        // P6-X14b (Gemini a6 F2): a silent run (`/S`) answers a MessageBox
        // with its `/SD` button; one without `/SD` still shows and waits.
        // Both running-app prompts (install and uninstall) answer Cancel, so
        // a silent run with the app open aborts; Retry/Cancel are unchanged.
        let prompt = r#"MessageBox MB_RETRYCANCEL "Raptor Lite is running. Close it, then press Retry." /SD IDCANCEL IDRETRY RL_LOOP IDCANCEL RL_ABORT"#;
        assert_eq!(
            text.lines().filter(|l| l.trim() == prompt).count(),
            2,
            "both running-app prompts need {prompt:?}:\n{text}"
        );
        assert!(
            !text
                .lines()
                .any(|l| l.trim_start().starts_with("MessageBox") && !l.contains(" /SD ")),
            "a MessageBox without /SD blocks a silent (/S) run:\n{text}"
        );
        // The wallet-data notice on the uninstaller's finish page.
        assert!(
            text.contains("Your wallet data in %APPDATA%\\RaptorLite was not removed."),
            "no wallet-data notice on the uninstaller finish page:\n{text}"
        );
    }

    /// A two-section PE image: `.text` and a section with a long name (`/4`,
    /// debug data), both with their raw bytes.
    fn tiny_pe(text: &[u8], debug: &[u8]) -> Vec<u8> {
        let mut v = vec![0u8; 0x200];
        v[0x3c] = 0x80;
        v[0x80..0x84].copy_from_slice(b"PE\0\0");
        v[0x86] = 2; // two sections
        v[0x88..0x8c].copy_from_slice(&7u32.to_le_bytes()); // time stamp
        for (i, (name, bytes)) in [(&b".text"[..], text), (&b"/4"[..], debug)]
            .iter()
            .enumerate()
        {
            let at = 0x80 + 24 + 40 * i;
            let raw_at = v.len() as u32;
            v[at..at + name.len()].copy_from_slice(name);
            let len = (bytes.len() as u32).to_le_bytes();
            v[at + 8..at + 12].copy_from_slice(&len);
            v[at + 12..at + 16].copy_from_slice(&(0x1000 * (i as u32 + 1)).to_le_bytes());
            v[at + 16..at + 20].copy_from_slice(&len);
            v[at + 20..at + 24].copy_from_slice(&raw_at.to_le_bytes());
            v.extend_from_slice(bytes);
        }
        v
    }

    #[test]
    fn pe_loaded_sections_skips_debug_data_only() {
        let a = pe_loaded_sections(&tiny_pe(b"code", b"names")).unwrap();
        assert_eq!(a.0, 7, "the time stamp");
        let text = (".text".to_owned(), 0x1000, 4, b"code".to_vec());
        assert_eq!(a.1, vec![text]);
        let b = pe_loaded_sections(&tiny_pe(b"code", b"other names")).unwrap();
        assert_eq!(a.1, b.1, "debug data does not count");
        let c = pe_loaded_sections(&tiny_pe(b"c0de", b"names")).unwrap();
        assert_ne!(a.1, c.1, "a changed byte of code counts");
        assert!(pe_loaded_sections(b"MZ").is_err());
        let cut = tiny_pe(b"code", b"names");
        assert!(pe_loaded_sections(&cut[..cut.len() - 9]).is_err());
    }

    /// The host's own `libstdc++-6.dll`, when the mingw tools are there.
    #[test]
    fn strip_dll_keeps_what_windows_loads_and_is_reproducible() {
        let Ok(src) = find_mingw_dll("libstdc++-6.dll") else {
            return;
        };
        if mingw_tool("x86_64-w64-mingw32-strip").is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("rl-dist-strip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a.dll"), dir.join("b.dll"));
        strip_dll(&src, &a).unwrap();
        strip_dll(&src, &b).unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
        assert!(file_len(&a).unwrap() * 4 < file_len(&src).unwrap());
        let before = pe_loaded_sections(&std::fs::read(&src).unwrap()).unwrap();
        let after = pe_loaded_sections(&std::fs::read(&a).unwrap()).unwrap();
        assert_eq!(before, after, "time stamp and loaded sections");
        assert!(strip_dll(&dir.join("none.dll"), &b).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nsis_file_list_is_exact_per_file() {
        let dir = std::env::temp_dir().join(format!("rl-dist-nsis-{}", std::process::id()));
        let stage = dir.join("stage");
        std::fs::create_dir_all(stage.join("LICENSES")).unwrap();
        for name in [
            "rl-gui.exe",
            "rl-cli.exe",
            "libgcc_s_seh-1.dll",
            "libstdc++-6.dll",
            "LICENSE",
            "raptor-lite.ico",
        ] {
            std::fs::write(stage.join(name), b"x").unwrap();
        }
        std::fs::write(
            stage.join("LICENSES").join("THIRD_PARTY_LICENSES.html"),
            b"x",
        )
        .unwrap();
        let text = nsis_file_list(&stage).unwrap();
        let names = [
            "LICENSE",
            "LICENSES\\THIRD_PARTY_LICENSES.html",
            "libgcc_s_seh-1.dll",
            "libstdc++-6.dll",
            "raptor-lite.ico",
            "rl-cli.exe",
            "rl-gui.exe",
        ];
        for n in &names {
            assert!(
                text.contains(&format!("File \"${{STAGE}}\\{n}\"")),
                "missing File for {n}:\n{text}"
            );
            assert!(
                text.contains(&format!("Delete \"$INSTDIR\\{n}\"")),
                "missing Delete for {n}:\n{text}"
            );
        }
        // exactly one File and one Delete per staged file, no wildcards
        assert_eq!(text.matches("File \"${STAGE}\\").count(), names.len());
        assert_eq!(text.matches("Delete \"$INSTDIR\\").count(), names.len());
        assert!(
            !text
                .lines()
                .any(|l| l.trim_start().starts_with("File") && l.contains('*'))
        );
        assert!(
            !text
                .lines()
                .any(|l| l.trim_start().starts_with("Delete") && l.contains('*'))
        );
        // the LICENSES dir is removed after its files
        assert!(text.contains("RMDir \"$INSTDIR\\LICENSES\""));
        // a glob-like staged name is refused
        std::fs::write(stage.join("a*.dll"), b"x").unwrap();
        let err = nsis_file_list(&stage).unwrap_err();
        assert!(err.contains("a*.dll"), "err: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_quad_numeric_core() {
        assert_eq!(version_quad("1.0.0-rc.1"), "1.0.0.0");
        assert_eq!(version_quad("1.2.3"), "1.2.3.0");
        assert_eq!(version_quad("0.9"), "0.9.0.0");
    }

    #[test]
    fn installer_compiles_with_makensis() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let dir = std::env::temp_dir().join(format!("rl-dist-setup-{}", std::process::id()));
        let stage = dir.join("stage");
        std::fs::create_dir_all(stage.join("LICENSES")).unwrap();
        // MUI_ICON / MUI_UNICON need a real .ico.
        copy_file(
            &root.join("packaging/windows/raptor-lite.ico"),
            &stage.join("raptor-lite.ico"),
        )
        .unwrap();
        for name in ["rl-gui.exe", "rl-cli.exe", "libgcc_s_seh-1.dll", "LICENSE"] {
            std::fs::write(stage.join(name), b"x").unwrap();
        }
        std::fs::write(
            stage.join("LICENSES").join("THIRD_PARTY_LICENSES.html"),
            b"x",
        )
        .unwrap();
        let nsh = dir.join("installer-files.nsh");
        std::fs::write(&nsh, nsis_file_list(&stage).unwrap()).unwrap();
        let setup = dir.join("setup.exe");
        let tool = makensis_tool().unwrap_or_else(|e| panic!("{e}"));
        let out = Command::new(&tool)
            .arg("-NOCD")
            .arg("-DVERSION=1.0.0-rc.1")
            .arg("-DPUBLISHER=Test Publisher")
            .arg(format!("-DSTAGE={}", stage.display()))
            .arg(format!("-DOUTFILE={}", setup.display()))
            .arg(format!("-DFILELIST={}", nsh.display()))
            .arg("-DVERSION_QUAD=1.0.0.0")
            .arg("-DSIZE_KB=1")
            .arg(root.join("packaging/windows/installer.nsi"))
            .output()
            .map_err(|e| format!("run makensis: {e}"))
            .unwrap();
        assert!(
            out.status.success(),
            "makensis exited non-zero (install nsis to build the installer):\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(setup.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The repo root (the staging tests read the committed packaging files).
    fn repo_root() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()
    }

    /// A fresh scratch dir for one test.
    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rl-dist-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Finding 320: makensis or appimagetool failing (`false`, exit 1) or
    /// exiting 0 without writing (`true`) must fail the step, even with an
    /// earlier run's installer or AppImage at the same name.
    #[test]
    fn a_failed_packaging_tool_never_passes_a_stale_artifact() {
        let dir = scratch("stale-tool");
        let stage = dir.join("windows-stage");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("rl-gui.exe"), b"x").unwrap();
        let setup = dir.join(setup_name("1.0.0-rc.1"));
        let appdir = dir.join("appdir");
        std::fs::create_dir_all(&appdir).unwrap();
        let name = "raptor-lite-1.0.0-rc.1-x86_64.AppImage";
        let appimage = dir.join(name);
        for tool in ["false", "true"] {
            std::fs::write(&setup, b"an earlier run's installer").unwrap();
            match build_setup(
                Path::new(tool),
                repo_root(),
                &stage,
                "1.0.0-rc.1",
                "Test Publisher",
            ) {
                Err(e) => assert!(e.contains("makensis"), "{e}"),
                Ok(p) => panic!("makensis = {tool} passed the stale {}", p.display()),
            }
            assert!(!setup.exists(), "{tool}: the stale installer must be gone");
            std::fs::write(&appimage, b"an earlier run's image").unwrap();
            match pack_appimage(Path::new(tool), &appdir, &dir, name) {
                Err(e) => assert!(e.contains("appimagetool"), "{e}"),
                Ok(p) => panic!("appimagetool = {tool} passed the stale {}", p.display()),
            }
            assert!(
                !appimage.exists(),
                "{tool}: the stale AppImage must be gone"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Finding 320: a file an earlier run staged (a DLL the build no longer
    /// needs) is gone after staging again — not in the zip list, not in the
    /// NSIS list — and the same for the AppDir and the deb tree.
    #[test]
    fn restaging_drops_files_an_earlier_run_left() {
        let root = repo_root();
        let dir = scratch("restage");
        let bins = dir.join("bins");
        std::fs::create_dir_all(&bins).unwrap();
        for b in ["rl-gui", "rl-cli", "rl-gui.exe", "rl-cli.exe"] {
            std::fs::write(bins.join(b), b"x").unwrap();
        }
        let out = dir.join("out");
        let plant = |rel: &str| {
            let p = out.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"stale").unwrap();
            p
        };

        let old_dll = plant("windows-stage/old.dll");
        let stage = stage_windows(
            root,
            &out,
            &bins.join("rl-gui.exe"),
            &bins.join("rl-cli.exe"),
        )
        .unwrap();
        assert!(!old_dll.exists(), "windows-stage kept old.dll");
        let entries = zip_entries(&stage).unwrap();
        assert!(
            !entries.iter().any(|e| e.contains("old.dll")),
            "{entries:?}"
        );
        let nsis = nsis_file_list(&stage).unwrap();
        assert!(!nsis.contains("old.dll"), "{nsis}");
        assert!(nsis.contains("rl-gui.exe") && nsis.contains("THIRD_PARTY_LICENSES.html"));

        let old_lib = plant("appdir/raptor-lite/usr/lib/old.so");
        let appdir = stage_appdir(root, &out, &bins.join("rl-gui"), &bins.join("rl-cli")).unwrap();
        assert!(!old_lib.exists(), "the AppDir kept usr/lib/old.so");
        assert!(appdir.join("usr/bin/rl-gui").is_file() && appdir.join("AppRun").is_file());

        let old_lib = plant("deb/raptor-lite/usr/lib/old.so");
        let tree = stage_deb_tree(root, &out, &bins.join("rl-gui"), &bins.join("rl-cli")).unwrap();
        assert!(!old_lib.exists(), "the deb tree kept usr/lib/old.so");
        assert!(tree.join("usr/bin/rl-cli").is_file() && tree.join(DEB_ICON).is_file());
        // P6-X14: the licence list goes to the doc folder, not /LICENSES.
        assert!(tree.join(DEB_LICENSES).is_file(), "no {DEB_LICENSES}");
        assert!(
            !tree.join(LICENSES_DIR).exists(),
            "the deb still stages /LICENSES"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Finding 324: the zip's entries carry a fixed time, so re-zipping the
    /// same files with other mtimes gives the same bytes.
    #[test]
    fn zip_is_the_same_bytes_whatever_the_file_times() {
        let dir = scratch("zip-time");
        let stage = dir.join("windows-stage");
        std::fs::create_dir_all(stage.join(LICENSES_DIR)).unwrap();
        let names = [
            "rl-gui.exe",
            "rl-cli.exe",
            "libgcc_s_seh-1.dll",
            "LICENSE",
            "LICENSES/THIRD_PARTY_LICENSES.html",
        ];
        for n in names {
            std::fs::write(stage.join(n), n.as_bytes()).unwrap();
        }
        let first = std::fs::read(build_zip(&stage, "1.0.0-rc.1").unwrap()).unwrap();
        let then =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
        for n in names {
            let f = std::fs::File::options()
                .write(true)
                .open(stage.join(n))
                .unwrap();
            f.set_modified(then).unwrap();
        }
        let second = std::fs::read(build_zip(&stage, "1.0.0-rc.1").unwrap()).unwrap();
        assert!(
            first == second,
            "the zip's bytes follow the staged files' times"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stand-in "AppImage" for `smoke_gui_for`: it boots like the app (a
    /// chain.sqlite in `$RL_DATA_DIR`), writes `log` into the app's log when
    /// given — nothing on stderr, like a release build's re-launching parent —
    /// and stays up.
    #[cfg(unix)]
    fn smoke_stub(dir: &Path, log: Option<&str>) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let mut sh = String::from(
            "#!/bin/sh\nmkdir -p \"$RL_DATA_DIR/main\" \"$RL_DATA_DIR/logs\"\n\
             printf db > \"$RL_DATA_DIR/main/chain.sqlite\"\n",
        );
        if let Some(log) = log {
            sh.push_str(&format!(
                "cat > \"$RL_DATA_DIR/{GUI_LOG}\" <<'EOF'\n{log}\nEOF\n"
            ));
        }
        sh.push_str("exec sleep 30\n");
        let stub = dir.join("stub.AppImage");
        std::fs::write(&stub, sh).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        stub
    }

    /// Finding 321: the GUI smoke reads the app's own log — a panic there
    /// fails, a missing log fails, a normal start (the start line and a dead
    /// seed's per-peer line) passes. The three run side by side, 2 s each.
    #[cfg(unix)]
    #[test]
    fn smoke_gui_reads_the_apps_log() {
        let dir = scratch("smoke-log");
        let start = "--- raptor-lite 1.0.0-rc.1 start (unix time 1)";
        let panic_log =
            format!("{start}\nthread 'main' panicked at crates/rl-gui/src/main.rs:1:1:\nboom");
        let ok_log = format!(
            "{start}\nlive: 203.0.113.9:10226: connect error: Connection refused (os error 111)"
        );
        // Delta a6, GPT F5: a log without the re-launch's start line is not
        // this app's log.
        let no_start_log = "live: 203.0.113.9:10226: connect error: Connection refused";
        let panic = smoke_stub(&dir.join("panic"), Some(&panic_log));
        let none = smoke_stub(&dir.join("none"), None);
        let ok = smoke_stub(&dir.join("ok"), Some(&ok_log));
        let no_start = smoke_stub(&dir.join("nostart"), Some(no_start_log));
        let (r_panic, r_none, r_ok, r_no_start) = std::thread::scope(|s| {
            let a = s.spawn(|| smoke_gui_for(&panic, ":99", 2));
            let b = s.spawn(|| smoke_gui_for(&none, ":99", 2));
            let c = s.spawn(|| smoke_gui_for(&ok, ":99", 2));
            let d = s.spawn(|| smoke_gui_for(&no_start, ":99", 2));
            (
                a.join().unwrap(),
                b.join().unwrap(),
                c.join().unwrap(),
                d.join().unwrap(),
            )
        });
        let e = r_panic.expect_err("a panic in the app's log must fail the smoke");
        assert!(e.contains("panicked") && e.contains("errors"), "{e}");
        let e = r_none.expect_err("a missing log must fail the smoke");
        assert!(e.contains("wrote no log"), "{e}");
        assert_eq!(r_ok, Ok(()));
        let e = r_no_start.expect_err("a log without the start line must fail the smoke");
        assert!(e.contains("no start line"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Delta a6, GPT F5: a rotated log that exists but cannot be read is an
    /// error, not an empty part; an absent one is fine.
    #[test]
    fn smoke_log_fails_on_an_unreadable_rotated_part() {
        let data = scratch("smoke-log-read");
        assert_eq!(smoke_log(&data), Ok(None));
        std::fs::create_dir_all(data.join("logs")).unwrap();
        std::fs::write(
            data.join(GUI_LOG),
            "--- raptor-lite 1 start (unix time 1)\n",
        )
        .unwrap();
        let text = smoke_log(&data).unwrap().unwrap();
        assert!(text.lines().any(smoke_log_start_line), "{text}");
        // A directory where the rotated file belongs: read fails (EISDIR).
        std::fs::create_dir_all(data.join(GUI_LOG_ROTATED)).unwrap();
        let e = smoke_log(&data).unwrap_err();
        assert!(
            e.contains("cannot read") && e.contains("rl-gui.log.1"),
            "{e}"
        );
        assert!(!smoke_log_start_line("--- raptor-lite"));
        assert!(!smoke_log_start_line(
            "x --- raptor-lite 1 start (unix time 1)"
        ));
        let _ = std::fs::remove_dir_all(&data);
    }

    /// The smoke's log names are rl-gui's (xtask cannot depend on rl-gui).
    #[test]
    fn smoke_log_names_match_rl_gui() {
        let src =
            std::fs::read_to_string(repo_root().join("crates/rl-gui/src/log_file.rs")).unwrap();
        for (name, want) in [
            ("LOG_DIR", "logs"),
            ("LOG_FILE", "rl-gui.log"),
            ("ROTATED_FILE", "rl-gui.log.1"),
        ] {
            assert!(
                src.contains(&format!("pub const {name}: &str = \"{want}\";")),
                "rl-gui's {name} is no longer `{want}`: update GUI_LOG / GUI_LOG_ROTATED"
            );
        }
        assert_eq!(GUI_LOG, "logs/rl-gui.log");
        assert_eq!(GUI_LOG_ROTATED, "logs/rl-gui.log.1");
        // The re-launch's start line, which the smoke requires.
        assert!(
            src.contains("\"--- raptor-lite {} start (unix time {})\""),
            "rl-gui's log start line changed: update GUI_LOG_START / smoke_log_start_line"
        );
        assert!(smoke_log_start_line(
            "--- raptor-lite 1.0.0-rc.1 start (unix time 1764000000)"
        ));
    }

    fn builder(
        root: &str,
        target: &str,
        cargo: &str,
        sysroot: &str,
        home: Option<&str>,
    ) -> BuilderPaths {
        BuilderPaths {
            root: root.into(),
            target: target.into(),
            cargo_home: cargo.into(),
            sysroot: sysroot.into(),
            home: home.map(PathBuf::from),
        }
    }

    /// Finding 324: one flag per builder path, the build dir nested in the
    /// root after the root (rustc applies the last mapping that matches).
    #[test]
    fn remap_flags_put_a_nested_path_after_its_parent() {
        let p = builder(
            "/home/u/src/raptor-lite",
            "/home/u/src/raptor-lite/target",
            "/home/u/.cargo",
            "/home/u/.rustup/toolchains/1.95.0-x86_64-unknown-linux-gnu",
            Some("/home/u"),
        );
        assert_eq!(
            remap_flags(&p),
            [
                "--remap-path-prefix=/home/u/.cargo=/cargo",
                "--remap-path-prefix=/home/u/src/raptor-lite=.",
                "--remap-path-prefix=/home/u/src/raptor-lite/target=/target",
                "--remap-path-prefix=/home/u/.rustup/toolchains/1.95.0-x86_64-unknown-linux-gnu=/rust",
            ]
        );
    }

    #[test]
    fn dist_rustflags_keep_the_environments_flags() {
        let remap = vec!["--remap-path-prefix=/a b/c=.".to_string()];
        let none = |_: &str| -> Option<String> { None };
        assert_eq!(
            dist_rustflags(&none, &remap),
            "--remap-path-prefix=/a b/c=."
        );
        let rf = |k: &str| -> Option<String> {
            (k == "RUSTFLAGS").then(|| "-C target-cpu=x86-64-v2  -Dwarnings".into())
        };
        assert_eq!(
            dist_rustflags(&rf, &remap),
            "-C\x1ftarget-cpu=x86-64-v2\x1f-Dwarnings\x1f--remap-path-prefix=/a b/c=."
        );
        let enc = |k: &str| -> Option<String> {
            match k {
                "CARGO_ENCODED_RUSTFLAGS" => Some("-C\x1fopt-level=3".into()),
                "RUSTFLAGS" => Some("-Dwarnings".into()),
                _ => None,
            }
        };
        assert_eq!(
            dist_rustflags(&enc, &remap),
            "-C\x1fopt-level=3\x1f--remap-path-prefix=/a b/c=."
        );
    }

    /// Finding 324: the C side — rl-ghostrider's vendored C embeds
    /// `__FILE__` (the red build of 45f2ba8b held `<root>/crates/
    /// rl-ghostrider/vendor/src/cryptonote/slow-hash.c`), which only gcc's
    /// `-ffile-prefix-map` reaches.
    #[test]
    fn dist_cflags_map_the_same_prefixes_for_c() {
        let p = builder(
            "/home/u/src/raptor-lite",
            "/home/u/src/raptor-lite/target",
            "/home/u/.cargo",
            "/home/u/.rustup/toolchains/1.95.0",
            Some("/home/u"),
        );
        let none = |_: &str| -> Option<String> { None };
        assert_eq!(
            dist_cflags(&none, &p),
            Ok("-ffile-prefix-map=/home/u/.cargo=/cargo \
                -ffile-prefix-map=/home/u/src/raptor-lite=. \
                -ffile-prefix-map=/home/u/src/raptor-lite/target=/target \
                -ffile-prefix-map=/home/u/.rustup/toolchains/1.95.0=/rust"
                .to_string())
        );
        let own = |k: &str| -> Option<String> { (k == "CFLAGS").then(|| " -O1  -g0 ".into()) };
        let flags = dist_cflags(&own, &p).unwrap();
        assert!(
            flags.starts_with("-O1 -g0 -ffile-prefix-map=/home/u/.cargo=/cargo "),
            "{flags}"
        );
        let spaced = builder("/home/u/my src/rl", "/t/x", "/c/y", "/s/z", None);
        let e = dist_cflags(&none, &spaced).unwrap_err();
        assert!(e.contains("my src") && e.contains("space"), "{e}");
    }

    /// Finding 324: the dist step that fails on a builder path. The
    /// unremapped bytes have the shape the red build of 45f2ba8b showed (a
    /// registry panic location under the builder's home).
    #[test]
    fn builder_path_scan_finds_the_home_path() {
        let p = builder(
            "/home/u/src/raptor-lite",
            "/home/u/scratch/target-x",
            "/home/u/.cargo",
            "/home/u/.rustup/toolchains/1.95.0-x86_64-unknown-linux-gnu",
            Some("/home/u"),
        );
        let needles = builder_needles(&p);
        assert_eq!(needles.len(), 5, "{needles:?}");
        let unremapped: &[u8] =
            b"\0\0/home/u/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/\
              slint-1.18.1/src/lib.rs\0called `Option::unwrap()` on a `None` value\0";
        let found = builder_paths_in(unremapped, &needles);
        assert_eq!(found, ["/home/u", "/home/u/.cargo"], "{found:?}");
        let remapped: &[u8] = b"\0\0/cargo/registry/src/index.crates.io-1949cf8c6b5b557f/\
              slint-1.18.1/src/lib.rs\0./crates/rl-gui/src/main.rs\0/target/dist/build/x/out/a.rs\0";
        assert!(builder_paths_in(remapped, &needles).is_empty());
        // Too short to search without matching unrelated bytes.
        let short = builder("/src", "/target", "/cargo", "/rust", Some("/root"));
        assert!(builder_needles(&short).is_empty());

        let dir = scratch("builder-scan");
        let bin = dir.join("rl-cli");
        std::fs::write(&bin, unremapped).unwrap();
        let e = check_no_builder_paths(&bin, &needles).unwrap_err();
        assert!(e.contains("rl-cli") && e.contains("/home/u"), "{e}");
        std::fs::write(&bin, remapped).unwrap();
        assert_eq!(check_no_builder_paths(&bin, &needles), Ok(()));
        assert!(contains_bytes(b"abc", b"c"));
        assert!(!contains_bytes(b"abc", b""));
        assert!(!contains_bytes(b"ab", b"abc"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
