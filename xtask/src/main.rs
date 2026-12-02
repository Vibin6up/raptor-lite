#![forbid(unsafe_code)]
//! Raptor Lite gate & tooling dispatcher (P0-01; PLAN §9.5, §4.2, §10.2).
//!
//! Pure std on purpose: the tool that polices the dependency allowlist and the
//! machine-enforced rules should not itself depend on anything those rules
//! police.
//!
//! Subcommands:
//!   gate card --crate `<c>` --card `<ID>`   G0 for one crate + the card's owned files
//!   gate card … --static                  only the checks that take seconds (no clippy, no tests; not a G0)
//!   gate card --card `<ID>`               tools-only G0 (fmt/shellcheck/py-syntax + accept command)
//!   gate workspace                      G1: G0 for all crates + doc + deny + suites
//!   gate phase --phase N [--tag NAME]  G2: G1 + per-phase suites (fail closed;
//!                                       `--tag NAME` re-gates: tag NAME + reports/PHASE_NAME_REPORT.md)
//!   deps-check                          dependency allowlist + layering (PLAN §4.4, §4.3)
//!   unsafe-check                        FFI confinement + forbid(unsafe_code) (PLAN §9.6)
//!   amount-literals                     100_000_000 / 546 only in rl-primitives amount.rs (P6-V30)
//!   owned-check --card `<ID>`             changed files ⊆ .cards/`<ID>`.owns
//!   vectors lock | check                test-vectors/LOCK.sha256 (PLAN §9.2)
//!   regtest `<verb>`                      P0-05 wiring (skeleton until then)
//!   gen-checkpoints                     dispatch → rl-spv bin gen_checkpoints (P2-A5)
//!   gen-seeds                           dispatch → rl-p2p bin gen_seeds (P4-A2)
//!   hidden-list `<blocks dir>` `<end>`      heights of the mainnet blocks with a future or an asset tx (P6-X123)
//!   bench [--check]                     §2.3 budgets (P2)
//!   dist linux                        packaging: AppImage + .deb under the build dir's dist/ (P6-B1a)
//!   upstream-watch                      Appendix D watchlist (develop vs pinned 458a069)
//!   suite `<name>`                        tools/suites/`<name>`.sh (phase-gate suites)
//!   ui-shots [--screen `<name>`]           P5-T2: headless PNGs of every screen → ui-shots/ in the cargo build dir (target/ by default)
//!   i18n-table check | write                 P6-X163: rust-table.bin vs the 25 .po files (check drift / regenerate the table)

mod bench;
mod checks;
mod dispatch;
mod dist;
mod gate;
mod glob;
mod hidden_list;
mod paths;
mod regtest;
mod sha256;
mod toml;
mod upstream;

use std::path::{Path, PathBuf};
use std::process::Command;

// ---------------------------------------------------------------------------
// the cargo build dir (P6-E0)

/// The cargo build dir for `root`: `$CARGO_TARGET_DIR` if set (a relative
/// value is resolved against `root`), otherwise the `target_directory`
/// reported by `cargo metadata --format-version 1 --no-deps` run in `root`.
///
/// Every xtask tool that needs a build artifact (binaries, screenshots,
/// scratch dirs) resolves it through here — never by hand-joining `target/`,
/// so a per-GPU `CARGO_TARGET_DIR` (P6) is honoured everywhere.
pub(crate) fn target_dir(root: &Path) -> Result<PathBuf, String> {
    match std::env::var_os("CARGO_TARGET_DIR") {
        Some(v) if !v.is_empty() => Ok(resolve_target_dir(root, &v.to_string_lossy())),
        _ => metadata_target_dir(root),
    }
}

/// Resolve a `CARGO_TARGET_DIR` value against `root`: an absolute value is
/// used as-is, a relative one resolves against `root` (cargo's own
/// resolution base is the workspace root).
pub(crate) fn resolve_target_dir(root: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_relative() {
        root.join(p)
    } else {
        p.to_path_buf()
    }
}

/// Ask cargo itself where `root` builds to: the top-level `target_directory`
/// of `cargo metadata --format-version 1 --no-deps`.
fn metadata_target_dir(root: &Path) -> Result<PathBuf, String> {
    let out = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(root)
        .output()
        .map_err(|e| format!("cargo metadata in {}: {e}", root.display()))?;
    if !out.status.success() {
        return Err(format!(
            "cargo metadata failed in {}:\n{}",
            root.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    json_string_after(&text, "target_directory")
        .ok_or_else(|| "cargo metadata output has no target_directory".into())
        .map(PathBuf::from)
}

/// Extract a string field's value from `cargo metadata`'s JSON. Pure std
/// (xtask has no dependencies): find `"field":`, then decode the following
/// JSON string with the standard escape set.
fn json_string_after(text: &str, field: &str) -> Option<String> {
    let needle = format!("\"{field}\":");
    let at = text.find(&needle)?;
    let rest = &text[at + needle.len()..];
    let start = rest.find('"')?;
    let bytes = rest.as_bytes();
    let mut s = String::new();
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some(s),
            b'\\' => {
                i += 1;
                s.push(match *bytes.get(i)? {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\u{8}',
                    b'f' => '\u{c}',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'u' => {
                        let hex = std::str::from_utf8(&bytes[i + 1..i + 5]).ok()?;
                        let cp = u32::from_str_radix(hex, 16).ok()?;
                        char::from_u32(cp)?
                    }
                    _ => return None,
                });
            }
            _ => {
                // consume one whole UTF-8 char (paths may be non-ASCII)
                let ch = std::str::from_utf8(&bytes[i..]).ok()?.chars().next()?;
                s.push(ch);
                i += ch.len_utf8() - 1;
            }
        }
        i += 1;
    }
    None
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    run(&args)
}

/// Required flag: `--name value`.
pub fn flag<'a>(args: &'a [String], name: &str) -> Result<&'a str, String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            return args
                .get(i + 1)
                .map(String::as_str)
                .ok_or_else(|| format!("missing value for {name}"));
        }
        i += 1;
    }
    Err(format!("missing required flag {name}"))
}

/// Optional flag: `--name value`.
pub fn opt_flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            return args.get(i + 1).map(String::as_str);
        }
        i += 1;
    }
    None
}

fn run(args: &[String]) -> Result<(), String> {
    if args.is_empty() || args[0].as_str() == "help" {
        print_help();
        return Ok(());
    }
    let rest = &args[1..];
    match args[0].as_str() {
        "gate" => gate::run(rest),
        "deps-check" => {
            checks::deps_check()?;
            println!("deps-check: PASS");
            Ok(())
        }
        "amount-literals" => {
            checks::amount_literals_check()?;
            println!("amount-literals: PASS");
            Ok(())
        }
        "unsafe-check" => {
            checks::unsafe_check()?;
            println!("unsafe-check: PASS");
            Ok(())
        }
        "owned-check" => {
            let card = flag(rest, "--card")?;
            checks::owned_check(card)?;
            println!("owned-check {card}: PASS");
            Ok(())
        }
        "vectors" => match rest.first().map(String::as_str) {
            Some("lock") => {
                checks::vectors_lock()?;
                println!("vectors: LOCK.sha256 written");
                Ok(())
            }
            Some("check") => {
                checks::vectors_check()?;
                println!("vectors: PASS");
                Ok(())
            }
            _ => Err("usage: cargo xtask vectors lock|check".into()),
        },
        // P6-X163: the embedded Rust-side table and the `.po` files agree.
        "i18n-table" => match rest.first().map(String::as_str) {
            Some("check") => {
                checks::i18n_table_check()?;
                Ok(())
            }
            Some("write") => {
                checks::i18n_table_write()?;
                Ok(())
            }
            _ => Err("usage: cargo xtask i18n-table check|write".into()),
        },
        "regtest" => dispatch::regtest(rest),
        "gen-checkpoints" => dispatch::run_bin("rl-spv", "gen_checkpoints", rest),
        "gen-seeds" => dispatch::run_bin("rl-p2p", "gen_seeds", rest),
        "hidden-list" => hidden_list::run(rest),
        "bench" => dispatch::bench(rest),
        "dist" => dispatch::dist(rest),
        "upstream-watch" => {
            let _row = dispatch::upstream_watch()?;
            Ok(())
        }
        "suite" => dispatch::suite(rest),
        "ui-shots" => dispatch::ui_shots(rest),
        other => Err(format!(
            "unknown subcommand `{other}` — run `cargo xtask help`"
        )),
    }
}

fn print_help() {
    let about = std::include_str!("main.rs");
    // The doc comment above documents every subcommand; print the raw lines.
    for line in about.lines() {
        let t = line.trim();
        if t.starts_with("//!") && !t[3..].trim().is_empty() {
            println!("{}", t.trim_start_matches("//!").trim());
        } else if t.starts_with("//!") {
            println!();
        }
    }
}
