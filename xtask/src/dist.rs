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
//! ```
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
//! the AppImage's `rl-cli --version` runs; the GUI starts on a display
//! (WSLg) and stays up 10 s with no error on stderr (`timeout`);
//! `dpkg-deb --info` and `--contents` look right. The deb is never installed
//! system-wide. For Windows, the zip is unpacked into a scratch dir under the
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

    // 1. Build both binaries with the dist profile. Only the two product
    //    bins — not rl-gui's ui_shots/gui_bench — so the packaging build
    //    stays as small as it needs to be.
    let target = crate::target_dir(&root)?;
    println!(
        "dist: cargo build --profile dist (build dir {})",
        target.display()
    );
    let st = Command::new("cargo")
        .args([
            "build",
            "--profile",
            "dist",
            "-p",
            "rl-gui",
            "--bin",
            "rl-gui",
            "-p",
            "rl-cli",
            "--bin",
            "rl-cli",
        ])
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

    // 3. AppImage.
    let out = target.join("dist");
    let appimage = build_appimage(&root, &out, &gui_bin, &cli_bin, &version)?;

    // 4. .deb.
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

    println!("dist: done");
    println!("  {}", appimage.display());
    println!("  {}", deb.display());
    Ok(())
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

/// Stage the deb tree under `<out>/deb/` (DEBIAN/control + usr/bin) and build
/// it with `dpkg-deb`. Never installed.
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

    let pkgs = dep_packages(&stage.join("usr/bin/rl-gui"))?;
    let installed_size = installed_size_kib(&stage)?;

    let control = std::fs::read_to_string(root.join("packaging/linux/deb/control"))
        .map_err(|e| format!("read deb control template: {e}"))?;
    let control = control
        .replace("@VERSION@", version)
        .replace("@INSTALLED_SIZE@", &installed_size.to_string())
        .replace("@DEPENDS@", &pkgs.join(", "));
    std::fs::write(stage.join("DEBIAN/control"), control)
        .map_err(|e| format!("write DEBIAN/control: {e}"))?;

    let deb = out.join(format!("raptor-lite_{version}_amd64.deb"));
    let tool = dpkg_deb()?;
    println!(
        "dist: dpkg-deb → {} (Depends: {})",
        deb.file_name().unwrap_or_default().to_string_lossy(),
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
    println!("dist windows: version {version}");

    // 1. Cross-build both binaries with the dist profile. As on linux, only
    //    the two product bins — not rl-gui's ui_shots/gui_bench.
    let target = crate::target_dir(&root)?;
    let bin_dir = target.join("x86_64-pc-windows-gnu").join("dist");
    println!(
        "dist: cargo build --profile dist --target x86_64-pc-windows-gnu (build dir {})",
        target.display()
    );
    let st = Command::new("cargo")
        .args([
            "build",
            "--profile",
            "dist",
            "--target",
            "x86_64-pc-windows-gnu",
            "-p",
            "rl-gui",
            "--bin",
            "rl-gui",
            "-p",
            "rl-cli",
            "--bin",
            "rl-cli",
        ])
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

    // 3. Stage the zip contents under <out>/windows-stage/ (exes, licenses,
    //    and the installer icon — the icon is for makensis, not the zip).
    let out = target.join("dist");
    let stage = out.join("windows-stage");
    std::fs::create_dir_all(&stage).map_err(|e| format!("mkdir {}: {e}", stage.display()))?;
    copy_file(&gui_bin, &stage.join("rl-gui.exe"))?;
    copy_file(&cli_bin, &stage.join("rl-cli.exe"))?;
    let license = root.join("LICENSE");
    copy_file(&license, &stage.join("LICENSE"))?;
    let third_party = root.join("THIRD_PARTY_LICENSES");
    if third_party.is_file() {
        copy_file(&third_party, &stage.join("THIRD_PARTY_LICENSES"))?;
    }
    let icon = root.join("packaging/windows/raptor-lite.ico");
    copy_file(&icon, &stage.join("raptor-lite.ico"))?;

    // 4. The mingw runtime DLLs the exes import (nothing, when the CRT is
    //    linked statically).
    let dlls = collect_runtime_dlls(&[gui_bin.clone(), cli_bin.clone()])?;
    for dll in &dlls {
        let src = find_mingw_dll(dll)?;
        copy_file(&src, &stage.join(dll))?;
        println!("dist: bundling {dll} (from {})", src.display());
    }

    // 5. The zip.
    let zip = build_zip(&stage, &version)?;

    // 6. The NSIS installer.
    let setup = build_setup(&root, &stage, &version)?;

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

    println!("dist: done");
    println!("  {}", zip.display());
    println!("  {}", setup.display());
    Ok(())
}

/// Artifact names (the version goes in the file name, PLAN §11 P6-B1).
fn zip_name(version: &str) -> String {
    format!("raptor-lite-{version}-windows-x86_64.zip")
}

fn setup_name(version: &str) -> String {
    format!("raptor-lite-{version}-setup.exe")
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
/// DLLs (sorted), LICENSE, THIRD_PARTY_LICENSES (when present).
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
    if stage.join("THIRD_PARTY_LICENSES").is_file() {
        files.push("THIRD_PARTY_LICENSES".into());
    }
    let st = Command::new(&py)
        .arg("-m")
        .arg("zipfile")
        .arg("-c")
        .arg(&zip)
        .args(&files)
        .current_dir(stage)
        .status()
        .map_err(|e| format!("python3 -m zipfile: {e}"))?;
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

/// Build the per-user NSIS installer from `packaging/windows/installer.nsi`
/// (Start-menu shortcut + uninstaller, no admin rights needed). Never run.
fn build_setup(root: &Path, stage: &Path, version: &str) -> Result<PathBuf, String> {
    let out = stage.parent().ok_or("stage dir has no parent")?;
    let nsi = root.join("packaging/windows/installer.nsi");
    let setup = out.join(setup_name(version));
    let tool = makensis_tool()?;
    println!(
        "dist: makensis → {}",
        setup.file_name().unwrap_or_default().to_string_lossy()
    );
    let (_, stdout, stderr) = run_capture(
        Command::new(&tool)
            .arg("-NOCD")
            .arg(format!("-DVERSION={version}"))
            .arg(format!("-DSTAGE={}", stage.display()))
            .arg(format!("-DOUTFILE={}", setup.display()))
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
/// error on stderr (a `timeout` kill at 10 s is the pass).
fn smoke_gui(appimage: &Path, display: &str) -> Result<(), String> {
    let cwd = appimage.parent().ok_or("AppImage has no parent dir")?;
    let mut cmd = Command::new("timeout");
    cmd.arg("10")
        .arg(appimage)
        .env("APPIMAGE_EXTRACT_AND_RUN", "1")
        .env("DISPLAY", display)
        .current_dir(cwd);
    let (code, _stdout, stderr) = run_capture(&mut cmd)?;
    remove_dir(cwd.join("squashfs-root"));
    if code != 124 {
        return Err(format!(
            "smoke: GUI exited with code {code} before the 10 s mark\n{stderr}"
        ));
    }
    let errors: Vec<&str> = stderr
        .lines()
        .filter(|l| l.to_lowercase().contains("error") || l.contains("panic"))
        .collect();
    if !errors.is_empty() {
        return Err(format!(
            "smoke: GUI stderr reported errors:\n{}",
            errors.join("\n")
        ));
    }
    println!("dist: smoke ok — GUI stayed up 10 s on {display}, no error on stderr");
    Ok(())
}

/// `dpkg-deb --info` and `--contents`: both product binaries must be in the
/// tree at their usr/bin paths.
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
    let has_gui = stdout
        .lines()
        .any(|l| l.trim_end().ends_with("/usr/bin/rl-gui"));
    let has_cli = stdout
        .lines()
        .any(|l| l.trim_end().ends_with("/usr/bin/rl-cli"));
    if !has_gui || !has_cli {
        return Err(format!(
            "smoke: deb contents miss product binaries (gui={has_gui} cli={has_cli})\n{stdout}"
        ));
    }
    println!("dist: smoke ok — deb contents carry usr/bin/rl-gui and usr/bin/rl-cli");
    Ok(())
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
}
