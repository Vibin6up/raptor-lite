//! Warm data-dir seeder (P5-T3 decision 3, Fable 044): builds the warm
//! data dir the GUI budget bench (`gui_bench`) measures against, in one
//! pass:
//!
//!   1. a wallet through `Core::create_wallet` (fixed test password — a
//!      throwaway literal, never a user secret; the one-time BIP39 words
//!      are captured and dropped, never printed), plus
//!   2. `rows` synthetic funding rows (default 5,000) through this
//!      crate's test-helper pattern (tests/api_gui.rs: `Ledger::open` +
//!      `apply(Mined)` + `apply(Tip)`).
//!
//! The seeder lives here (an rl-core example) because ledger writes sit
//! one layer below rl-core (rl-wallet): only rl-core may sit above that
//! edge (PLAN §4.3), so the rl-gui bench bin stays rl-core-only (P5-A0)
//! and invokes this binary as a subprocess.
//!
//! Idempotent: an already-seeded dir is verified (row count through
//! `Core::history`), not re-seeded. One status line goes to stdout —
//! never the words, never the password (AGENTS.md rule 8).
//!
//!     cargo run -p rl-core --example seed_warm_wallet -- <dir> [rows]

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rl_core::api::{Core, CoreConfig, CreateWallet, HistoryQuery, SecretString};
use rl_core::{Address, Chain, Params};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::ledger::{Ledger, LedgerEvent};

/// Row count of the warm data dir (PLAN §2.3: "5,000 rows"); `gui_bench`
/// passes it explicitly.
const DEFAULT_ROWS: u64 = 5_000;
/// Wallet name for the bench (ledger file `<dir>/regtest/wallets/w.sqlite`).
const WALLET_NAME: &str = "w";
/// Fixed test password for the bench wallet (throwaway literal, like the
/// `benchpw` of xtask bench; the dirs are scratch under `target/`).
const TEST_PASSWORD: &str = "Gb6!wK3#rNy8";
/// Regtest genesis time (Core chainparams) — the header-times base.
const GENESIS_TIME: i64 = 1_614_369_600;

const USAGE: &str = "usage: seed_warm_wallet <dir> [rows]";

fn parse_args(args: &[String]) -> Result<(PathBuf, u64), String> {
    let dir = args.first().ok_or_else(|| USAGE.to_string())?;
    if dir.is_empty() {
        return Err("dir must not be empty".into());
    }
    let rows = match args.get(1) {
        None => DEFAULT_ROWS,
        Some(r) => r
            .parse::<u64>()
            .map_err(|e| format!("rows `{r}` is not a number: {e}"))?,
    };
    if rows == 0 {
        return Err("rows must be >= 1".into());
    }
    Ok((PathBuf::from(dir), rows))
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("seed_warm_wallet: {e}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<(), String> {
    let (dir, rows) = parse_args(&std::env::args().skip(1).collect::<Vec<_>>())?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("build tokio runtime: {e}"))?;
    if ledger_path(&dir).is_file() {
        return verify(&rt, &dir, rows);
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    seed(&rt, &dir, rows)?;
    println!("seeded {}: {rows} ledger rows", dir.display());
    Ok(())
}

/// Already seeded: count the rows through `Core::history` and fail closed
/// on a mismatch (a dir seeded for a different row count is left alone —
/// remove it to re-seed).
fn verify(rt: &tokio::runtime::Runtime, dir: &Path, rows: u64) -> Result<(), String> {
    let n = rt
        .block_on(async {
            let core = Core::start(core_config(dir)).map_err(|e| format!("Core::start: {e}"))?;
            let rows = core
                .history(HistoryQuery {
                    limit: None,
                    ..HistoryQuery::default()
                })
                .await;
            core.shutdown().await;
            Ok::<_, String>(rows.len() as u64)
        })
        .map_err(|e| format!("history: {e}"))?;
    if n != rows {
        return Err(format!(
            "{} is already seeded with {n} rows (expected {rows}) — remove the dir to re-seed",
            dir.display()
        ));
    }
    println!("verified {}: {n} ledger rows", dir.display());
    Ok(())
}

/// Create the wallet (one `Core` handle), then seed the ledger directly
/// (a second phase, after `shutdown` — the api_gui.rs helper pattern).
fn seed(rt: &tokio::runtime::Runtime, dir: &Path, rows: u64) -> Result<(), String> {
    let addr = rt
        .block_on(async {
            let core = Core::start(core_config(dir)).map_err(|e| format!("Core::start: {e}"))?;
            let info = core
                .create_wallet(CreateWallet {
                    name: WALLET_NAME.into(),
                    password: SecretString::new(TEST_PASSWORD.to_string()),
                    passphrase: None,
                })
                .await
                .map_err(|e| format!("create_wallet: {e}"))?;
            let _ = info; // `.words` holds the one-time BIP39 words: dropped
            // here on purpose (AGENTS.md rule 8 — never logged, printed or
            // kept).
            let addr = core.receive_address(None).await;
            core.shutdown().await;
            Ok::<_, String>(addr)
        })
        .map_err(|e| format!("wallet phase: {e}"))?;
    let h160 = match addr {
        Address::P2pkh(h) => h,
        other => return Err(format!("P2PKH-only seeder: unexpected address {other:?}")),
    };

    // Every funding mined at its own height, one final tip covering all of
    // them, then header times one hour apart for varied subtitles.
    let mut ledger =
        Ledger::open(ledger_path(dir), Params::REGTEST).map_err(|e| format!("ledger open: {e}"))?;
    for i in 1..=rows {
        // Distinct amount per row: the funding txs share one input and one
        // output script, so the amount is the only field that keeps their
        // txids apart (a repeating pattern would collapse the rows).
        let amount = 10_000_000u64 + i * 1_000;
        let tx = synthetic_funding(h160, amount);
        ledger
            .apply(&LedgerEvent::Mined {
                tx,
                height: i,
                block_hash: Hash256::of(format!("bench-block-{i}").as_bytes()),
            })
            .map_err(|e| format!("apply Mined #{i}: {e}"))?;
    }
    ledger
        .apply(&LedgerEvent::Tip {
            height: rows,
            pow_verified_through: rows,
            chainlocked_height: None,
        })
        .map_err(|e| format!("apply Tip: {e}"))?;
    let times: Vec<(u64, i64)> = (1..=rows)
        .map(|h| (h, GENESIS_TIME + h as i64 * 3600))
        .collect();
    ledger
        .note_header_times(&times)
        .map_err(|e| format!("note_header_times: {e}"))?;
    drop(ledger);
    Ok(())
}

/// The wallet's ledger file (B1 layout: `<data>/<chain>/wallets/<name>.sqlite`).
fn ledger_path(data_dir: &Path) -> PathBuf {
    data_dir
        .join("regtest")
        .join("wallets")
        .join(format!("{WALLET_NAME}.sqlite"))
}

/// The bench dir is regtest-only (PLAN §2.3 GUI budgets).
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

/// A synthetic funding tx paying `addr` (P2PKH) — feeds the ledger without
/// a node (rl-core/tests/api_gui.rs `synthetic_funding`).
fn synthetic_funding(addr: Hash160, amount_sats: u64) -> RawTx {
    let mut script = vec![0x76u8, 0xa9, 0x14];
    script.extend_from_slice(addr.as_bytes());
    script.push(0x88);
    script.push(0xac);
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Txid::ZERO,
                vout: 0,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }],
        outputs: vec![TxOut {
            value: amount_sats,
            script,
        }],
        nlocktime: 0,
        extra_payload: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Strict args: a dir is required, rows must be a positive number.
    #[test]
    fn args_parse_strictly() {
        assert_eq!(
            parse_args(&["d".into()]).unwrap(),
            (PathBuf::from("d"), DEFAULT_ROWS)
        );
        assert_eq!(
            parse_args(&["d".into(), "7".into()]).unwrap(),
            (PathBuf::from("d"), 7)
        );
        assert!(parse_args(&[]).is_err());
        assert!(parse_args(&["".into()]).is_err());
        assert!(parse_args(&["d".into(), "0".into()]).is_err());
        assert!(parse_args(&["d".into(), "x".into()]).is_err());
    }

    /// The row counter is distinct per row (the ledger dedups by txid — a
    /// repeating amount pattern would collapse the rows).
    #[test]
    fn amounts_are_distinct_per_row() {
        let h = Hash160::from_stored([0x11u8; 20]);
        let mut amounts = std::collections::HashSet::new();
        for i in 1..=DEFAULT_ROWS {
            amounts.insert(10_000_000u64 + i * 1_000);
        }
        assert_eq!(amounts.len(), DEFAULT_ROWS as usize);
        // and the tx shape the ledger will dedup against is stable
        let a = synthetic_funding(h, 10_000_000 + 1_000);
        let b = synthetic_funding(h, 10_000_000 + 2_000);
        assert_ne!(a.outputs[0].value, b.outputs[0].value);
    }
}
