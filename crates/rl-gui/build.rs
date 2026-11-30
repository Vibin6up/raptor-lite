//! Slint build wiring (P0-01 stub started it; P5-B0-2 adds the cookbook module).
//!
//! `slint::include_modules!()` includes exactly one generated file — the one produced by
//! the LAST `slint_build::compile_with_config` call (each call sets `SLINT_INCLUDE_GENERATED`).
//! We compile `ui/app.slint` first (its imports stay tracked as build deps), then
//! `ui/cookbook/all.slint`, and then `ui/components/hosts.slint` (P5-B0-4), which
//! re-exports `App`, `Theme`, all twenty-five cookbook patterns, the kit 1 components
//! and its test host windows — one generated module carrying everything (PLAN §7.5).
//!
//! Debug info is always emitted: the `i-slint-backend-testing` element search
//! (`find_by_element_id`, `find_by_accessible_label`, `find_by_element_type_name`) needs
//! it — without it every find silently yields nothing — and slint-build names the testing
//! backend the primary consumer (PLAN §7: every screen ships headless UI tests). It is a
//! few KB of type-name/id strings per module. build.rs may only call slint_build (PLAN
//! §9.6), so this is a constant, not a release/debug switch.
//!
//! The one exception to that rule (PLAN §9.6, the owner, 11-22, P6-BRAND): for a Windows
//! target only, `windows_icon` embeds packaging/windows/raptor-lite.ico in the binaries
//! (mingw windres → a COFF object → the linker), so Explorer, the taskbar and shortcuts
//! show the feather. Any other target returns before it touches anything. xtask's §9.6
//! check accepts exactly the block between the two markers, nothing else.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = || slint_build::CompilerConfiguration::new().with_debug_info(true);
    slint_build::compile_with_config("ui/app.slint", config())?;
    slint_build::compile_with_config("ui/cookbook/all.slint", config())?;
    // P6-L0: the LAST compiled unit is the one `slint::include_modules!()`
    // picks up, so it alone carries the bundled translations — every
    // production screen (App, StartError, the two language screens and their
    // kit) lives in it. The .po files sit at lang/<code>/LC_MESSAGES/rl-gui.po
    // (domain = the crate name); `DefaultTranslationContext::None` keys a text
    // by its English words only (no component-name context), so the .po files
    // carry bare msgids and `crate::i18n` can parse the very same file for
    // the Rust texts. The other two units compile the same screens without a
    // table — there `@tr` lowers to a no-op returning the original string.
    slint_build::compile_with_config(
        "ui/components/hosts.slint",
        config()
            .with_bundled_translations("lang")
            .with_default_translation_context(slint_build::DefaultTranslationContext::None),
    )?;
    windows_icon()
}

// BEGIN windows-icon (PLAN §9.6 exception, the owner, 11-22)
fn windows_icon() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }
    let ico = std::fs::canonicalize("../../packaging/windows/raptor-lite.ico")?;
    println!("cargo:rerun-if-changed={}", ico.display());
    println!("cargo:rerun-if-env-changed=WINDRES");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR")?);
    let rc = out.join("raptor-lite-icon.rc");
    let obj = out.join("raptor-lite-icon.o");
    // P6-G19: beside the icon, the same .rc carries the exe's version
    // information (resource type 16, the Windows file-properties dialog):
    // the workspace version and the ONE publisher (CARGO_PKG_AUTHORS, "6up
    // Labs"), so the exe, the installer and the About page say the same
    // company — and the code-signing certificate matches it later.
    let major = std::env::var("CARGO_PKG_VERSION_MAJOR")?;
    let minor = std::env::var("CARGO_PKG_VERSION_MINOR")?;
    let patch = std::env::var("CARGO_PKG_VERSION_PATCH")?;
    let version = std::env::var("CARGO_PKG_VERSION")?;
    let publisher = std::env::var("CARGO_PKG_AUTHORS")?;
    // Finding 326: Windows looks the strings up under the Translation pair
    // as eight hex digits (language 0x0409, code page 1252 = 0x04E4), so the
    // string table's key is "040904E4"; a bare "0409" is never found.
    std::fs::write(
        &rc,
        format!(
            "1 ICON \"{}\"\n\
             1 VERSIONINFO\n\
             FILEVERSION {major},{minor},{patch},0\n\
             PRODUCTVERSION {major},{minor},{patch},0\n\
             BEGIN\n\
             BLOCK \"StringFileInfo\"\n\
             BEGIN\n\
             BLOCK \"040904E4\"\n\
             BEGIN\n\
             VALUE \"CompanyName\", \"{publisher}\"\n\
             VALUE \"FileVersion\", \"{version}\"\n\
             VALUE \"LegalCopyright\", \"Copyright (C) 2026 {publisher}\"\n\
             VALUE \"ProductName\", \"Raptor Lite\"\n\
             VALUE \"ProductVersion\", \"{version}\"\n\
             END\n\
             END\n\
             BLOCK \"VarFileInfo\"\n\
             BEGIN\n\
             VALUE \"Translation\", 0x409, 1252\n\
             END\n\
             END\n",
            ico.display()
        ),
    )?;
    let windres =
        std::env::var("WINDRES").unwrap_or_else(|_| "x86_64-w64-mingw32-windres".to_string());
    let status = std::process::Command::new(&windres)
        .arg("--input")
        .arg(&rc)
        .arg("--output-format=coff")
        .arg("--output")
        .arg(&obj)
        .status();
    match status {
        Ok(s) if s.success() => println!("cargo:rustc-link-arg-bins={}", obj.display()),
        Ok(s) => {
            println!("cargo:warning={windres} failed ({s}): no icon or version info in the exe")
        }
        Err(e) => {
            println!(
                "cargo:warning={windres} did not run ({e}): no icon or version info in the exe"
            )
        }
    }
    Ok(())
}
// END windows-icon
