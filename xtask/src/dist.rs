//! `cargo xtask dist <platform>` — packaging (PLAN §11 P6-B1).
//!
//! Builds `rl-gui` and `rl-cli` with `[profile.dist]` (inherits release: thin
//! LTO, one codegen unit, stripped — runtime speed is the goal) and writes,
//! under the build dir's `dist/`:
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
//! Licensing (P6-B2c, PLAN §7.6): before packaging, the committed
//! `THIRD_PARTY_LICENSES.html` is regenerated with `cargo about` and the run
//! fails if it changed without being committed (or the About screen lost its
//! `AboutSlint` badge, or the royalty-free text is missing). Every artifact
//! (AppImage, deb, Windows zip) carries a `LICENSES/` folder with the
//! license list, and dist verifies the folder landed inside the produced
//! artifacts. Verification is otherwise `tools/verify-release.sh <dir>`
//! (checksums, then minisign when a public key is present — the minisign
//! secret key stays off this box, D4).
//!
//! The stripped binary sizes are printed for information only: v1 has no
//! binary-size budget (PLAN §2.3 note, Michael 11-15) and nothing fails on
//! them. The .deb's `Depends` lists the shared libraries `ldd` shows the GUI
//! needs, mapped to Debian/Ubuntu package names via a static table — a library
//! outside the table fails the build (fail closed: a new dependency must not
//! silently drop a `Depends` entry). The Windows zip bundles the mingw
//! runtime DLLs the exes import (unless linked statically) — same fail-closed
//! rule: an import that is neither a Windows system DLL nor resolvable on the
//! host fails the build.
//!
//! The smoke checks run inside the command and fail it on failure:
//! the AppImage's `rl-cli --version` runs; the GUI starts on a display and
//! stays up 10 s with no error on stderr (`timeout`) and must boot: it runs
//! on a fresh throw-away `RL_DATA_DIR` (never the builder's wallet dir;
//! removed afterwards) and must write its chain folder there — a 124 kill
//! alone is no pass (P6-G15). Run dist under `xvfb-run`, or with no
//! `DISPLAY` (the GUI check is then skipped), so no window opens on a
//! desktop. `dpkg-deb --info` and `--contents` look right: both binaries,
//! the licences, the desktop entry and the icon. The deb's control
//! `Version:` is the Debian form (`1.0.0-rc.1` → `1.0.0~rc1`, so an rc
//! sorts below the final); the .deb file name keeps the workspace version.
//! The deb is never installed system-wide. For Windows, the zip is unpacked into a scratch dir under the
//! Windows user temp (via WSL interop) and `rl-cli.exe --version` runs from
//! there; the scratch dir is removed afterwards. The GUI is never launched
//! and the installer is never run here — Michael's hands-on check comes at
//! the end.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::paths;

/// `dist <platform>` — `linux` (P6-B1a) and `windows` (P6-B1b).
pub fn run(rest: &[String]) -> Result<(), String> {
    let platform = rest
        .first()
        .map(String::as_str)
        .ok_or("usage: cargo xtask dist <platform>")?;
    match platform {
        "linux" => linux(),
        "windows" => windows(),
        other => Err(format!(
            "dist: `{other}` is not supported (PLAN §11 P6-B1 builds linux and windows)"
        )),
    }
}

fn linux() -> Result<(), String> {
    let root = paths::repo_root()?;
    let version = workspace_version(&root)?;
    println!("dist linux: version {version}");
    check_release_version(&version, head_tag(&root).as_deref())?;
    let commit = head_commit(&root)?;

    // 0. Licences first (P6-B2c): fail fast, before the expensive build, if
    //    the committed THIRD_PARTY_LICENSES.html is stale/missing or the
    //    AboutSlint badge is gone.
    let target = crate::target_dir(&root)?;
    let out = target.join("dist");
    std::fs::create_dir_all(&out).map_err(|e| format!("mkdir {}: {e}", out.display()))?;
    check_licenses(&root, &target)?;
    signing_preflight(false)?;

    // 1. Build both binaries with the dist profile. Only the two product
    //    bins — not rl-gui's ui_shots/gui_bench — so the packaging build
    //    stays as small as it needs to be. `--locked` (P6-F008): a release
    //    must build from the committed Cargo.lock exactly — a stale or
    //    drifting lock fails the build instead of silently changing the
    //    dependency set.
    println!(
        "dist: cargo build --profile dist --locked (build dir {})",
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
        .current_dir(&root)
        .status()
        .map_err(|e| format!("cargo build --profile dist: {e}"))?;
    if !st.success() {
        return Err("cargo build --profile dist exited non-zero".into());
    }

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

    // 3. AppImage (stages the LICENSES/ folder; verified below).
    let appimage = build_appimage(&root, &out, &gui_bin, &cli_bin, &version)?;

    // 4. .deb (stages the LICENSES/ folder; verified by the smoke).
    let deb = build_deb(&root, &out, &gui_bin, &cli_bin, &version)?;

    // 5. Smoke: the AppImage's rl-cli --version must run.
    let version_out = smoke_cli(&appimage)?;
    println!("dist: smoke ok — AppImage rl-cli --version: {version_out}");

    // 6. Smoke: the GUI stays up 10 s on a display with no error on stderr.
    match std::env::var("DISPLAY") {
        Ok(d) if !d.is_empty() => smoke_gui(&appimage, &d)?,
        _ => println!("dist: smoke skip — no DISPLAY (GUI 10 s check needs a display)"),
    }

    // 7. Smoke: dpkg-deb --info and --contents look right.
    smoke_deb(&deb)?;

    // 8. Licences landed inside the produced artifacts (P6-B2c).
    check_appimage_licenses(&appimage)?;

    // 9. SHA256SUMS-linux over every artifact this run produced (P6-B2c).
    let sums = write_sha256sums(&out, &[&appimage, &deb], "linux")?;
    println!(
        "dist: wrote {} ({} entries)",
        sums.display(),
        artifacts_count(&sums)?
    );

    // 10. minisign: the artifacts, then the checksum file (P6-G13).
    let minisign = minisign_release(&root, &target, "linux", &[&appimage, &deb, &sums])?;

    println!("dist: done");
    println!("  {}", appimage.display());
    println!("  {}", deb.display());
    println!("  {}", sums.display());
    println!("  {minisign}");
    println!("  authenticode: n/a (linux)");
    Ok(())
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

/// The release version gate (finding 037), run before any build: a `0.0.0`
/// workspace never ships, and a tagged HEAD must carry exactly `v{version}`.
/// No tag is an untagged gate build (allowed).
fn check_release_version(version: &str, tag: Option<&str>) -> Result<(), String> {
    if version == "0.0.0" {
        return Err("dist: refusing a 0.0.0 release (set [workspace.package] version)".into());
    }
    match tag {
        Some(t) if t != format!("v{version}") => Err(format!(
            "dist: tag `{t}` does not match the workspace version `{version}` (expected `v{version}`)"
        )),
        Some(_) => Ok(()),
        None => {
            println!("dist: untagged build");
            Ok(())
        }
    }
}

/// The tag on HEAD exactly (`git describe --exact-match --tags HEAD`); any
/// error (no tag, no git) = None.
fn head_tag(root: &Path) -> Option<String> {
    paths::git(root, &["describe", "--exact-match", "--tags", "HEAD"])
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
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
    Ok(())
}

/// Recursively delete a dir tree (smoke cleanup: the extract-and-run
/// squashfs-root).
fn remove_dir(p: impl AsRef<Path>) {
    let _ = std::fs::remove_dir_all(p.as_ref());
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
    t.push_str("       (it must print key id ED7C043C2A7A9F70, the committed release key)\n");
    t
}

/// minisign over the release `files` (the artifacts, then the checksum file),
/// then `tools/verify-release.sh` must pass; without `RL_MINISIGN_KEY`, print
/// the off-box commands instead. Returns the status line for the summary.
fn minisign_release(
    root: &Path,
    target: &Path,
    platform: &str,
    files: &[&Path],
) -> Result<String, String> {
    // This run rebuilt the files: a signature left beside one no longer matches.
    for f in files {
        let _ = std::fs::remove_file(minisig_path(f));
    }
    match minisign_steps(&process_env, files)? {
        Signing::Skipped => {
            let line = format!("minisign: skipped ({ENV_MINISIGN_KEY} not set)");
            println!("dist: {line}. Sign on the box that holds the key:");
            print!("{}", offbox_minisign_text(files));
            Ok(line)
        }
        Signing::Steps(steps) => {
            run_sign_steps(&steps)?;
            verify_signed(root, target, platform, files)?;
            Ok("minisign: signed, verify-release ok".into())
        }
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
    let pkg = root.join("packaging/linux");
    let appdir = out.join("appdir").join("raptor-lite");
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

    let name = format!("raptor-lite-{version}-x86_64.AppImage");
    let tool = appimagetool()?;
    println!("dist: {} → {name}", tool.display());
    let mut cmd = Command::new(&tool);
    cmd.arg(&appdir)
        .arg(&name)
        .current_dir(out)
        .env("APPIMAGE_EXTRACT_AND_RUN", "1")
        .env("ARCH", "x86_64");
    let (_, stdout, stderr) = run_capture(&mut cmd)?;
    let appimage = out.join(&name);
    if !appimage.is_file() {
        return Err(format!(
            "appimagetool did not produce {}:\n{stdout}\n{stderr}",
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

/// Where the .deb installs the desktop entry and the 512x512 icon (finding
/// 053): after `apt install` the app is in the desktop menu.
const DEB_DESKTOP: &str = "usr/share/applications/raptor-lite.desktop";
const DEB_ICON: &str = "usr/share/icons/hicolor/512x512/apps/raptor-lite.png";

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
    let stage = out.join("deb").join("raptor-lite");
    std::fs::create_dir_all(stage.join("DEBIAN")).map_err(|e| e.to_string())?;
    copy_file(gui_bin, &stage.join("usr/bin/rl-gui"))?;
    copy_file(cli_bin, &stage.join("usr/bin/rl-cli"))?;
    let pkg = root.join("packaging/linux");
    copy_file(&pkg.join("raptor-lite.desktop"), &stage.join(DEB_DESKTOP))?;
    copy_file(&pkg.join("raptor-lite.png"), &stage.join(DEB_ICON))?;
    stage_licenses(root, &stage)?;

    let pkgs = dep_packages(&stage.join("usr/bin/rl-gui"))?;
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
/// launched and the installer is never run (Michael checks those by hand).
fn windows() -> Result<(), String> {
    let root = paths::repo_root()?;
    let version = workspace_version(&root)?;
    let publisher = workspace_publisher(&root)?;
    println!("dist windows: version {version}, publisher {publisher}");
    check_release_version(&version, head_tag(&root).as_deref())?;
    let commit = head_commit(&root)?;

    // 0. Licences first (P6-B2c): fail fast, before the expensive build.
    let target = crate::target_dir(&root)?;
    let out = target.join("dist");
    std::fs::create_dir_all(&out).map_err(|e| format!("mkdir {}: {e}", out.display()))?;
    check_licenses(&root, &target)?;
    signing_preflight(true)?;

    // 1. Cross-build both binaries with the dist profile. As on linux, only
    //    the two product bins — not rl-gui's ui_shots/gui_bench. `--locked`
    //    (P6-F008) as on linux: the release builds from the committed lock.
    let bin_dir = target.join("x86_64-pc-windows-gnu").join("dist");
    println!(
        "dist: cargo build --profile dist --target x86_64-pc-windows-gnu --locked (build dir {})",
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
        .current_dir(&root)
        .status()
        .map_err(|e| format!("cargo build --profile dist: {e}"))?;
    if !st.success() {
        return Err(
            "cargo build --profile dist --target x86_64-pc-windows-gnu exited non-zero".into(),
        );
    }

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
    // 2c. P6-BRAND: rl-gui.exe carries the feather icon (build.rs's windres
    //     step, PLAN §9.6 exception) — without it Explorer, the taskbar and
    //     pinned shortcuts show the generic exe icon.
    check_exe_icon(&gui_bin)?;
    // 2d. P6-G19: the same .rc also embeds the exe's version information
    //     (resource type 16 — Windows' file-properties dialog), with the one
    //     publisher and the workspace version beside the icon.
    check_exe_version(&gui_bin)?;

    // 3. Stage the zip contents under <out>/windows-stage/ (exes, the
    //    LICENSES/ folder, and the installer icon — the icon is for makensis,
    //    not the zip).
    let stage = out.join("windows-stage");
    std::fs::create_dir_all(&stage).map_err(|e| format!("mkdir {}: {e}", stage.display()))?;
    copy_file(&gui_bin, &stage.join("rl-gui.exe"))?;
    copy_file(&cli_bin, &stage.join("rl-cli.exe"))?;
    let license = root.join("LICENSE");
    copy_file(&license, &stage.join("LICENSE"))?;
    stage_licenses(&root, &stage)?;
    let icon = root.join("packaging/windows/raptor-lite.ico");
    copy_file(&icon, &stage.join("raptor-lite.ico"))?;

    // 3b. Authenticode (optional, P6-G13): the staged exes, before they go
    //     into the zip and the installer.
    let authenticode = authenticode_sign(&[&stage.join("rl-gui.exe"), &stage.join("rl-cli.exe")])?;

    // 4. The mingw runtime DLLs the exes import (nothing, when the CRT is
    //    linked statically).
    let dlls = collect_runtime_dlls(&[gui_bin.clone(), cli_bin.clone()])?;
    for dll in &dlls {
        let src = find_mingw_dll(dll)?;
        copy_file(&src, &stage.join(dll))?;
        println!("dist: bundling {dll} (from {})", src.display());
    }

    // 5. The zip (then verify the LICENSES/ folder landed inside it).
    let zip = build_zip(&stage, &version)?;
    check_zip_licenses(&zip)?;

    // 6. The NSIS installer.
    let setup = build_setup(&root, &stage, &version, &publisher)?;
    // 6b. Authenticode: the installer itself.
    authenticode_sign(&[&setup])?;

    // 7. Smoke: unpack the zip into a scratch dir under the Windows user
    //    temp and run rl-cli.exe --version through WSL interop.
    match find_windows_temp() {
        Some(temp) => {
            let line = smoke_windows_cli(&zip, &temp)?;
            println!("dist: smoke ok — Windows rl-cli.exe --version: {line}");
        }
        None => {
            println!(
                "dist: smoke skip — no Windows user temp dir found \
                 (running outside WSL?)"
            )
        }
    }

    // 8. SHA256SUMS-windows over every artifact this run produced (P6-B2c).
    let sums = write_sha256sums(&out, &[&zip, &setup], "windows")?;
    println!(
        "dist: wrote {} ({} entries)",
        sums.display(),
        artifacts_count(&sums)?
    );

    // 9. minisign: the artifacts, then the checksum file (P6-G13).
    let minisign = minisign_release(&root, &target, "windows", &[&zip, &setup, &sums])?;

    println!("dist: done");
    println!("  {}", zip.display());
    println!("  {}", setup.display());
    println!("  {}", sums.display());
    println!("  {minisign}");
    println!("  {authenticode}");
    Ok(())
}

/// Artifact names (the version goes in the file name, PLAN §11 P6-B1).
fn zip_name(version: &str) -> String {
    format!("raptor-lite-{version}-windows-x86_64.zip")
}

fn setup_name(version: &str) -> String {
    format!("raptor-lite-{version}-setup.exe")
}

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
    pe_subsystem(b)?; // MZ, the PE signature and a known magic
    let pe = le_u32(b, 0x3c).ok_or("truncated DOS header")? as usize;
    let sections = usize::from(le_u16(b, pe + 6).ok_or("truncated COFF header")?);
    let opt_size = usize::from(le_u16(b, pe + 20).ok_or("truncated COFF header")?);
    let opt = pe + 4 + 20;
    let (count_at, dirs_at) = match le_u16(b, opt) {
        Some(0x20b) => (opt + 108, opt + 112),
        _ => (opt + 92, opt + 96),
    };
    let count = le_u32(b, count_at).ok_or("truncated optional header")?;
    if count < 3 {
        return Ok(Vec::new());
    }
    let rva = le_u32(b, dirs_at + 16).ok_or("truncated data directories")?;
    let size = le_u32(b, dirs_at + 20).ok_or("truncated data directories")?;
    if rva == 0 || size == 0 {
        return Ok(Vec::new());
    }
    let table = opt + opt_size;
    let root = (0..sections)
        .find_map(|i| {
            let sh = table + 40 * i;
            let vsize = le_u32(b, sh + 8)?;
            let va = le_u32(b, sh + 12)?;
            let raw_size = le_u32(b, sh + 16)?;
            let raw = le_u32(b, sh + 20)?;
            let span = vsize.max(raw_size);
            if va <= rva && rva - va < span {
                Some(raw as usize + (rva - va) as usize)
            } else {
                None
            }
        })
        .ok_or_else(|| format!("resource table RVA {rva:#x} is in no section"))?;
    let named = usize::from(le_u16(b, root + 12).ok_or("truncated resource directory")?);
    let ids = usize::from(le_u16(b, root + 14).ok_or("truncated resource directory")?);
    (named..named + ids)
        .map(|i| {
            le_u32(b, root + 16 + 8 * i)
                .map(|id| id & 0xffff)
                .ok_or_else(|| "truncated resource directory entries".to_string())
        })
        .collect()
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

/// The verdict on rl-gui.exe's version information: an `RT_VERSION` passes
/// with the line `dist` prints; none fails.
fn exe_version_verdict(name: &str, exe: &[u8]) -> Result<String, String> {
    let types = pe_resource_types(exe).map_err(|e| format!("{name}: {e}"))?;
    if types.contains(&PE_RT_VERSION) {
        Ok(format!(
            "dist: {name} version info ok — RT_VERSION in its resources (the same \
             .rc's 1 VERSIONINFO: the one publisher and the workspace version)"
        ))
    } else {
        Err(format!(
            "{name}: no RT_VERSION resource (resource types {types:?}): Windows would show \
             no product version (P6-G19 — rl-gui's build.rs embeds it with \
             x86_64-w64-mingw32-windres; look for its cargo:warning)"
        ))
    }
}

/// `dist windows` step 2d (P6-G19): the GUI exe carries its version information.
fn check_exe_version(exe: &Path) -> Result<(), String> {
    let bytes = std::fs::read(exe).map_err(|e| format!("read {}: {e}", exe.display()))?;
    let name = exe
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    println!("{}", exe_version_verdict(&name, &bytes)?);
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
    let py = python3()?;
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
    // arcnames are the staged paths themselves (LICENSES/... nests in the zip);
    // source-file mtimes are carried into the entry headers.
    let script = "import sys, zipfile\nout, names = sys.argv[1], sys.argv[2:]\nwith zipfile.ZipFile(out, \"w\", zipfile.ZIP_DEFLATED) as z:\n    for n in names:\n        z.write(n, n)\n";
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
/// resource and Uninstall key.
fn build_setup(
    root: &Path,
    stage: &Path,
    version: &str,
    publisher: &str,
) -> Result<PathBuf, String> {
    let out = stage.parent().ok_or("stage dir has no parent")?;
    let nsi = root.join("packaging/windows/installer.nsi");
    let setup = out.join(setup_name(version));
    let tool = makensis_tool()?;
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
    let (_, stdout, stderr) = run_capture(
        Command::new(&tool)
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
    if !setup.is_file() {
        return Err(format!(
            "makensis did not produce {}:\n{stdout}\n{stderr}",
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
///   were a stray human close click (Michael, 11-21), not a display fault.
///   The smoke tolerates one such close and retries the full 10 s run once;
///   any other early exit fails at once, and a second clean early exit
///   still fails (with both attempts' stderr).
fn smoke_gui(appimage: &Path, display: &str) -> Result<(), String> {
    let cwd = appimage.parent().ok_or("AppImage has no parent dir")?;
    let data = std::path::absolute(cwd.join(format!("smoke-data-{}", std::process::id())))
        .map_err(|e| format!("smoke data dir: {e}"))?;
    let mut early_stderr: Option<String> = None;
    for attempt in 1..=2 {
        if attempt == 2 {
            println!(
                "dist: smoke retry — the GUI window was closed before 10 s \
                 (clean exit, no error on stderr); rerunning the 10 s check"
            );
        }
        // Fresh and empty for every attempt; removed before any `?` below.
        remove_dir(&data);
        let run = std::fs::create_dir_all(&data)
            .map_err(|e| format!("mkdir {}: {e}", data.display()))
            .and_then(|()| {
                let mut cmd = Command::new("timeout");
                cmd.arg("10")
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
        remove_dir(&data);
        let (code, _stdout, stderr) = run?;
        let errors = smoke_bad_lines(&stderr);
        match smoke_gui_verdict(code, &errors, booted, attempt) {
            GuiSmoke::Pass => {
                println!(
                    "dist: smoke ok — GUI booted (chain folder written to a fresh data dir) \
                     and stayed up 10 s on {display}, no error on stderr"
                );
                return Ok(());
            }
            GuiSmoke::Retry => early_stderr = Some(stderr),
            GuiSmoke::Fail(why) => {
                let extra = early_stderr
                    .as_deref()
                    .map(|s| format!("\nfirst attempt (clean early exit):\n{s}"))
                    .unwrap_or_default();
                return Err(format!("{why}\nGUI stderr:\n{stderr}{extra}"));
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
            "smoke: GUI stderr reported errors:\n{}",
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
        "dist: smoke ok — deb contents carry usr/bin/rl-gui, usr/bin/rl-cli, \
         {LICENSES_DIR}/{THIRD_PARTY_LICENSES}, {DEB_DESKTOP} and {DEB_ICON}"
    );
    Ok(())
}

/// The `dpkg-deb --contents` check, pure (P6-G15): the listing must hold
/// `usr/bin/rl-gui`, `usr/bin/rl-cli`, the licence list, the desktop entry
/// (`DEB_DESKTOP`) and the icon (`DEB_ICON`). Err names every missing path.
fn deb_contents_verdict(listing: &str) -> Result<(), String> {
    let lic = format!("{LICENSES_DIR}/{THIRD_PARTY_LICENSES}");
    let wanted = [
        "usr/bin/rl-gui",
        "usr/bin/rl-cli",
        lic.as_str(),
        DEB_DESKTOP,
        DEB_ICON,
    ];
    let missing: Vec<&str> = wanted
        .into_iter()
        .filter(|w| {
            let tail = format!("/{w}");
            !listing.lines().any(|l| l.trim_end().ends_with(&tail))
        })
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "smoke: deb contents incomplete, missing: {}",
            missing.join(", ")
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

    #[test]
    fn release_version_gate() {
        let e = check_release_version("0.0.0", None).unwrap_err();
        assert!(e.contains("refusing a 0.0.0 release"), "{e}");
        assert!(check_release_version("0.0.0", Some("v0.0.0")).is_err());
        let e = check_release_version("1.0.0-rc.1", Some("v1.0.0-rc1")).unwrap_err();
        assert!(e.contains("v1.0.0-rc1") && e.contains("1.0.0-rc.1"), "{e}");
        assert!(check_release_version("1.0.0-rc.1", Some("1.0.0-rc.1")).is_err());
        assert_eq!(
            check_release_version("1.0.0-rc.1", Some("v1.0.0-rc.1")),
            Ok(())
        );
        assert_eq!(check_release_version("1.0.0-rc.1", None), Ok(()));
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

    /// One `dpkg-deb --contents` line per path, in its real shape.
    fn deb_listing(paths: &[&str]) -> String {
        paths
            .iter()
            .map(|p| format!("-rw-r--r-- root/root      1234 2026-11-23 10:00 ./{p}\n"))
            .collect()
    }

    #[test]
    fn deb_contents_need_the_launcher_and_icon() {
        let lic = format!("{LICENSES_DIR}/{THIRD_PARTY_LICENSES}");
        let today = ["usr/bin/rl-gui", "usr/bin/rl-cli", lic.as_str()];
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

    #[test]
    fn exe_version_check_wants_an_rt_version() {
        let with = synthetic_pe_with_resources(&[14, 16], true);
        assert_eq!(pe_resource_types(&with), Ok(vec![14, 16]));
        let ok = exe_version_verdict("rl-gui.exe", &with).unwrap();
        assert_eq!(
            ok,
            "dist: rl-gui.exe version info ok — RT_VERSION in its resources (the same .rc's \
             1 VERSIONINFO: the one publisher and the workspace version)"
        );
        // Icon-only resources (the pre-P6-G19 shape), no resource table at
        // all, or not an exe: each fails.
        let e = exe_version_verdict("rl-gui.exe", &synthetic_pe_with_resources(&[14], true))
            .unwrap_err();
        assert!(e.starts_with("rl-gui.exe: no RT_VERSION resource"), "{e}");
        let e =
            exe_version_verdict("rl-gui.exe", &synthetic_pe_with_resources(&[], true)).unwrap_err();
        assert!(e.contains("no RT_VERSION"), "{e}");
        let e = exe_version_verdict("rl-gui.exe", b"not an exe").unwrap_err();
        assert!(e.starts_with("rl-gui.exe: not a PE image"), "{e}");
    }

    #[test]
    fn check_exe_version_reads_the_file() {
        let dir = std::env::temp_dir().join(format!("xtask-exe-version-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("rl-gui.exe");
        std::fs::write(&exe, synthetic_pe_with_resources(&[14, 16], true)).unwrap();
        assert_eq!(check_exe_version(&exe), Ok(()));
        std::fs::write(&exe, synthetic_pe_with_resources(&[14], true)).unwrap();
        assert!(check_exe_version(&exe).is_err());
        assert!(check_exe_version(&dir.join("missing.exe")).is_err());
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
        // The wallet-data notice on the uninstaller's finish page.
        assert!(
            text.contains("Your wallet data in %APPDATA%\\RaptorLite was not removed."),
            "no wallet-data notice on the uninstaller finish page:\n{text}"
        );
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
}
