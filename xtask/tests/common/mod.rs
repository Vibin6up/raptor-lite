//! Helpers the xtask test binaries share (P6-X51b: `gate_harden`,
//! `gate_enforcement` and `gate_regtest_env` each build scratch folders
//! named by pid and counter).

use std::path::PathBuf;

/// An empty folder at `d`. Whatever an old run left at this name (its pid
/// reused, the same counter) goes first: an old git repo there turned r3
/// and r4 red (P6-X51).
pub fn fresh_dir(d: PathBuf) -> PathBuf {
    if let Ok(m) = std::fs::symlink_metadata(&d) {
        if m.is_dir() {
            ok(std::fs::remove_dir_all(&d));
        } else {
            ok(std::fs::remove_file(&d));
        }
    }
    ok(std::fs::create_dir_all(&d));
    d
}

/// Fixture setup panics loudly on failure (workspace lints deny
/// unwrap/expect even in test files).
fn ok(r: std::io::Result<()>) {
    if let Err(e) = r {
        panic!("test fixture setup failed: {e}");
    }
}
